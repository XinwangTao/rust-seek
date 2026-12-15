//! 后台任务优先级 + 自适应 QoS 状态机（M2 · T2.2）。
//!
//! 本模块有两条**互相独立**的线：
//!
//! 1. **线程级降档**（静态策略，既有能力）：索引构建/刷新这类「可以慢、但不能抢
//!    前台」的线程，在 macOS 上降到后台 QoS + 磁盘 I/O throttle；在 Windows 上降到
//!    「后台处理模式」（CPU 最低 + I/O 优先级 Very Low + 内存优先级最低），并把后台
//!    并发压到「核数一半、2～8 条」、按目标速率给扫盘限速。用户查询线程不受影响：
//!    它们最多降到「礼貌」档（CPU 次低），I/O 保持正常。
//!
//! 2. **整机级四档状态机**（T2.2）：把 crate::telemetry 的采样喂给带滞回的
//!    Turbo / Balanced / Eco / Freeze 状态机，输出当前档位、最近切换记录（环形 32 条），
//!    并把档位折算成 pace() 的限速倍数——这是本切片唯一的真实行为接线点。
//!
//! 状态机**不自己起线程**：采样节奏由调用方驱动（GUI 的 index-keeper 维护循环每轮
//! 调一次 tick()）。全局状态只用 AtomicU8 + Mutex，任何输入都不会 panic。
//!
//! ## 已知陷阱：本机 SHQueryUserNotificationState 恒返回 QUNS_BUSY(2)
//!
//! 那会让 telemetry::sample() 的 fullscreen 恒为 true，直接套 level_for 就**永远判
//! Freeze**，这台机器上的索引维护会永久停摆。因此状态机内置两道逃生阀：
//!
//! - **QUNS_BUSY 逃生阀**（见 effective_level）：fullscreen 若来自 QUNS_BUSY
//!   （而不是 QUNS_RUNNING_D3D_FULL_SCREEN(3) / QUNS_PRESENTATION_MODE(4)），
//!   还必须「idle_secs < 30 或 cpu_pct > 50」才判 Freeze，否则只降到 Eco；
//! - **30 分钟硬护栏**：连续处于 Freeze ≥ 30 分钟强制转 Eco 并记一条
//!   freeze_escape_30min；随后 FREEZE_HOLDOFF_SECS 内禁止再进 Freeze
//!   （否则下一秒又冻回去，护栏等于没写）。
//!
//! ## 滞回
//!
//! 档位按「保守程度」排序：Turbo(0) < Balanced(1) < Eco(2) < Freeze(3)，
//! 数字越大越省电/越安静。**往大切立即生效**（安全优先，用户在全屏/高负载时马上让路）；
//! **往小切需连续 HYSTERESIS_SECS 秒满足条件**（避免在阈值附近抖动，
//! Freeze 退出同样要 5 s）。
//!
//! Turbo 另有两道**方向相反**的防护，缺一道就还是单边迟滞：进 Turbo 后
//! [`TURBO_MIN_DWELL_SECS`] 内不因 CPU 上升而退出（挡尖峰），离开 Turbo 后
//! [`TURBO_EXIT_COOLDOWN_SECS`] 内不因 CPU 变闲而晋升（挡「短尖峰刚走就回去」）。
//! 两者都只作用于「因 CPU 变化」这一条来源，Freeze 的安全让路永远立即生效。
//!
//! ## 已知陷阱：Turbo 档会把自己踢出去（自激极限环，2026-12-15）
//!
//! Turbo 的 `pace_factor = 0`（后台巡盘完全不限速，设计决定，不改），所以进 Turbo
//! 之后**自家的维护**会把整机 CPU 从 6% 抬到 18~30%。旧判据用**整机** CPU 判「是否
//! 忙起来了」，于是形成闭环：进 Turbo → 自家抬高整机到 ≥18% → 退出 → 自家降速 →
//! 整机回落 → 冷却到期再进。实测 v6.2.4 在 8.4 分钟里切换 8 次（比上一版更快），
//! 出→回间隔 65/71/90 s 恰好压在「60 s 冷却 + 5 s 滞回」地板上——周期由门限节拍
//! 决定而不是由负载决定，这是极限环的标志。
//!
//! 修法：判据改用**外部 CPU**（整机读数 − [`SystemSample::self_cpu_pct`]）。自家把
//! CPU 抬高是 Turbo 档的预期行为，不该成为退出理由；外部进程真忙时两者同步上升，
//! 判定不受影响。`self_cpu_pct` 取不到时为 0.0 ⇒ 判据严格等于改动前（保守退化）。

use std::cell::Cell;
use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};
use std::sync::OnceLock;
use std::sync::Mutex;

use crate::telemetry::{self, Level, SystemSample};

// ---------- 自适应档位：常量（调参只改这里） ----------

/// 往「恢复激进」方向切（Freeze → Eco → Balanced → Turbo）：条件需连续满足这么久。
pub const HYSTERESIS_SECS: u64 = 5;
const HYSTERESIS_MS: u64 = HYSTERESIS_SECS * 1_000;

/// 连续处于 Freeze 这么久 → 强制 Escape 到 Eco（防 QUNS 卡死导致维护永久停摆）。
pub const FREEZE_ESCAPE_SECS: u64 = 30 * 60;
const FREEZE_ESCAPE_MS: u64 = FREEZE_ESCAPE_SECS * 1_000;

/// Escape 之后这么久内禁止再次进入 Freeze。
pub const FREEZE_HOLDOFF_SECS: u64 = 5 * 60;
const FREEZE_HOLDOFF_MS: u64 = FREEZE_HOLDOFF_SECS * 1_000;

/// 进入 Freeze 后的**最低驻留**：这段时间内不允许退出 Freeze。
///
/// 动机（2026-12-08 实测 qos.json）：本机 `SHQueryUserNotificationState` 恒返回
/// QUNS_BUSY(2)，于是 `fullscreen` 恒 true，`effective_level` 的逃生阀退化成
/// 「CPU > 50 就 Freeze、否则 Eco」。CPU 在 34~60 之间漂移时，进出口都只有 5 s
/// 判定窗口：进 Freeze 立即、退 Freeze 只需候选 5 s，于是约每 6 秒 eco↔freeze 翻一次。
/// 驻留下限把「进 → 出」的最短周期抬到 10 s；入口侧再由
/// `FREEZE_VALVE_CONFIRM_SECS` 要求持续满足（见 step()），两侧合力止住抖动。
pub const FREEZE_MIN_DWELL_SECS: u64 = 10;
const FREEZE_MIN_DWELL_MS: u64 = FREEZE_MIN_DWELL_SECS * 1_000;

/// QUNS_BUSY 逃生阀的「CPU > 50 → Freeze」子条件需**持续**这么久才真正切 Freeze。
///
/// 仅作用于 `quns_state == Some(2)` 的误判路径：真全屏(3)/演示(4)、CPU≥90、
/// 以及 idle<30（用户确实在动）仍是立即退让，不受此门槛影响。
pub const FREEZE_VALVE_CONFIRM_SECS: u64 = 5;
const FREEZE_VALVE_CONFIRM_MS: u64 = FREEZE_VALVE_CONFIRM_SECS * 1_000;

/// 进入 Turbo 后的**最低驻留**：这段时间内不因 CPU 上升而退出 Turbo。
///
/// 动机（2026-12-11，`docs/optimization/M6-deployed-staleness.md` §5.3）：现场
/// `qos.json` 的 `switches` 每分钟翻转数次（`balanced→turbo` 14.3%、
/// `turbo→balanced` 15.4% / 27.2%）。Turbo 的 `pace_factor=0`（后台巡盘**完全不
/// 限速**），每抖一次就把限速松开一次，所以退出侧要挡住「刚进就被一次 CPU 尖峰
/// 顶出去」。双阈值迟滞（[`telemetry::CPU_TURBO_ENTER_BELOW_PCT`] /
/// [`telemetry::CPU_TURBO_EXIT_ABOVE_PCT`]）挡带内抖动，驻留下限挡尖峰。
///
/// 安全让路优先：目标是 Freeze（真全屏 / CPU≥90）时**不受**这条限制；非 CPU
/// 原因（用户结束空闲、电池低电、可用内存紧张、自身写 I/O 过载）也照旧立即降档。
pub const TURBO_MIN_DWELL_SECS: u64 = 30;
const TURBO_MIN_DWELL_MS: u64 = TURBO_MIN_DWELL_SECS * 1_000;

/// 退出 Turbo 后的**冷却**：这段时间内不得「因 CPU 变闲」重新晋升 Turbo。
///
/// 动机（2026-12-15 生产实测，32 分钟 8 次切换）：上面的驻留下限只保证「进 Turbo
/// 后别急着出」，**不保证「出了之后别急着回」**。现场 `#3` 在 `cpu=19.6`（≥ 退出
/// 阈值 18）合法退出 Turbo，**6 秒后** `cpu=5.7` 又满足进入条件立刻升回，一次短
/// 尖峰就换来一次「放开限速 → 重新限速」的往返。冷却把「出 → 回」的最短周期抬到
/// [`TURBO_EXIT_COOLDOWN_SECS`]，与 30 s 驻留一起把迟滞做成双边。
///
/// 边界：
/// - 真全屏 / `CPU>=90` 的 **Freeze** 路径不受影响（安全让路优先，见
///   [`switch_to`](Machine::switch_to) 的降档分支）；
/// - 冷却只拦「因 CPU 变闲而晋升」这一条来源，其它晋升来源（若将来出现）不拦；
/// - 冷却期结束**不**强制晋升，只是重新允许（候选计时从那一刻重新开始）。
pub const TURBO_EXIT_COOLDOWN_SECS: u64 = 60;

/// 自身写 I/O 的 EWMA 平滑系数（0.3 ≈ 3 个采样点收敛，单次突发不致降档）。
pub const SELF_IO_EWMA_ALPHA: f64 = 0.3;
/// 自身写 I/O 过载阈值：2 MB/s（M2 红线：自身 I/O 压力要进 EWMA 并参与降档）。
pub const SELF_IO_OVERLOAD_BPS: f64 = 2.0 * 1024.0 * 1024.0;
/// 过载要**持续**这么久才降档（防一次突发抖动）。
pub const SELF_IO_SUSTAIN_MS: u64 = 3_000;
/// 过载确认所需的**连续超阈值采样数**（进 Eco 前的加确认）。
///
/// 动机（同上，现场 `#6`/`#7`）：`SELF_IO_EWMA_ALPHA=0.3` 意味着**单个**采样点的
/// 大突发就能把 EWMA 顶过 2 MB/s，而 EWMA 衰减又很慢（512 MB/s 的尖峰要 ~15 个
/// 采样点才落回阈值以下），于是「一次发布 ⇒ 进 Eco 20 秒后自己再出来」。
/// 只按 EWMA 判就守不住这种单点尖峰；改成要求「EWMA 连续 N 个采样点超阈值
/// **且当前采样点的原始写速率也超阈值**」才算过载：单点尖峰（写已经停了、只剩
/// 衰减尾巴）被滤掉，**持续**写放大仍照旧降档（见 [`SelfIoMeter::observe`]）。
///
/// 降档方向是「更省资源」，加确认只会更保守；但持续超载时必须仍能进 Eco，
/// 所以这是**采样计数**而不是「永不降档」。`1` = 关掉加确认（回到旧行为）。
pub const SELF_IO_OVERLOAD_CONFIRM_SAMPLES: u32 = 3;

/// QUNS_BUSY 的原始值（SHQueryUserNotificationState，见 telemetry）。
pub const QUNS_BUSY: i32 = 2;
/// QUNS_BUSY 引起的 fullscreen 还要「距上次输入 < 30 s」才判 Freeze。
pub const QUNS_BUSY_IDLE_SECS: u64 = 30;
/// 或者「整机 CPU > 50%」（用户确实在用机器）才判 Freeze。
pub const QUNS_BUSY_CPU_PCT: f32 = 50.0;

/// 切换记录环形缓冲保留条数。
pub const SWITCH_RING: usize = 32;
/// qos.json 里携带的最近切换条数。
const SNAPSHOT_SWITCHES: usize = 8;

// ---------- 调参 env 逃生口（与 RUST_SEEK_QOS_TURBO_ENTER_PCT 同风格） ----------
//
// 两个新旋钮都只影响「降档有多谨慎」，不影响安全让路：非法值一律回退默认，绝不 panic。

/// 覆盖 [`TURBO_EXIT_COOLDOWN_SECS`]（秒；`0` = 关掉冷却，回到 v6.2.3 行为）。
pub const ENV_TURBO_EXIT_COOLDOWN_SECS: &str = "RUST_SEEK_QOS_TURBO_EXIT_COOLDOWN_SECS";
/// 覆盖 [`SELF_IO_OVERLOAD_CONFIRM_SAMPLES`]（采样点数；`1` = 关掉加确认，回到旧行为）。
pub const ENV_SELF_IO_CONFIRM: &str = "RUST_SEEK_QOS_SELF_IO_CONFIRM";
/// 冷却秒数的合法上限（1 小时）：再长就等于把 Turbo 永久关掉，按误配回退默认。
pub const TURBO_EXIT_COOLDOWN_SECS_MAX: u64 = 3_600;
/// 过载确认采样数的合法上限。
pub const SELF_IO_CONFIRM_SAMPLES_MAX: u32 = 100;

/// 纯函数：解析冷却秒数（`None` = 未设置 → 默认；越界/非数字 → 默认，不 panic）。
fn parse_turbo_exit_cooldown_secs(v: Option<&str>) -> u64 {
    v.and_then(|text| text.trim().parse::<u64>().ok())
        .filter(|n| *n <= TURBO_EXIT_COOLDOWN_SECS_MAX)
        .unwrap_or(TURBO_EXIT_COOLDOWN_SECS)
}

/// 纯函数：解析过载确认采样数（`1` = 关闭加确认，即旧行为；越界/非数字 → 默认）。
fn parse_self_io_confirm_samples(v: Option<&str>) -> u32 {
    v.and_then(|text| text.trim().parse::<u32>().ok())
        .filter(|n| (1..=SELF_IO_CONFIRM_SAMPLES_MAX).contains(n))
        .unwrap_or(SELF_IO_OVERLOAD_CONFIRM_SAMPLES)
}

/// 当前生效的 Turbo 退出冷却（秒）：`RUST_SEEK_QOS_TURBO_EXIT_COOLDOWN_SECS`，默认 60。
pub fn turbo_exit_cooldown_secs() -> u64 {
    static SECS: OnceLock<u64> = OnceLock::new();
    *SECS.get_or_init(|| {
        parse_turbo_exit_cooldown_secs(std::env::var(ENV_TURBO_EXIT_COOLDOWN_SECS).ok().as_deref())
    })
}

/// 当前生效的 Turbo 退出冷却（毫秒）。
fn turbo_exit_cooldown_ms() -> u64 {
    turbo_exit_cooldown_secs().saturating_mul(1_000)
}

/// 当前生效的过载确认采样数：`RUST_SEEK_QOS_SELF_IO_CONFIRM`，默认 3。
pub fn self_io_confirm_samples() -> u32 {
    static N: OnceLock<u32> = OnceLock::new();
    *N.get_or_init(|| {
        parse_self_io_confirm_samples(std::env::var(ENV_SELF_IO_CONFIRM).ok().as_deref())
    })
}

/// 纯函数：这个样本是否属于「因 CPU 变闲而晋升 Turbo」（冷却唯一要拦的来源）。
///
/// 与 [`telemetry::level_for`] 的 Turbo 分支同构：接电 + 空闲 ≥ 60 s + CPU 低于进入
/// 阈值 + 非全屏。显式写出来而不是「target == Turbo 就算」，是为了让冷却的语义
/// 可表驱动单测，也保证将来若多出别的晋升来源不会被冷却误拦。
fn is_cpu_idle_promotion(sample: &SystemSample, enter_pct: f32) -> bool {
    sample.on_ac_power
        && sample.idle_secs >= telemetry::IDLE_TURBO_MIN_SECS
        && !sample.fullscreen
        && sample.cpu_pct < enter_pct
}

/// 保守程度：数字越大越省电/越安静（Turbo 0 < Balanced 1 < Eco 2 < Freeze 3）。
fn rank(level: Level) -> u8 {
    match level {
        Level::Turbo => 0,
        Level::Balanced => 1,
        Level::Eco => 2,
        Level::Freeze => 3,
    }
}

fn level_from_rank(r: u8) -> Level {
    match r {
        0 => Level::Turbo,
        2 => Level::Eco,
        3 => Level::Freeze,
        // 1 与任何非法值都退到默认档：宁可不动，也不误判成省电档
        _ => Level::Balanced,
    }
}

/// FORCED_RANK 的「未强制」哨兵（四档 rank 只占 0–3）。
const FORCE_NONE: u8 = 0xFF;

/// 解析档位字符串（RUST_SEEK_QOS_FORCE / CLI 用）。大小写不敏感。
pub fn parse_level(text: &str) -> Option<Level> {
    match text.trim().to_ascii_lowercase().as_str() {
        "turbo" => Some(Level::Turbo),
        "balanced" => Some(Level::Balanced),
        "eco" => Some(Level::Eco),
        "freeze" => Some(Level::Freeze),
        _ => None,
    }
}

/// 一次档位切换（诊断用；Copy，无堆分配）。
#[derive(Clone, Copy, Debug)]
pub struct SwitchRecord {
    /// 墙钟时间（unix 秒）
    pub unix: u64,
    /// 进程内单调毫秒（采样时间轴）
    pub mono_ms: u64,
    /// 切换前档位
    pub from: Level,
    /// 切换后档位
    pub to: Level,
    /// 原因（稳定短串：freeze_enter / freeze_exit / conservative_immediate /
    /// eager_upgrade_5s / freeze_escape_30min / self_io_overload / force）
    pub reason: &'static str,
    /// 触发这次切换的采样快照
    pub sample: SystemSample,
    /// 触发时的原始 QUNS 值（None = 调用失败）
    pub quns_state: Option<i32>,
}

impl SwitchRecord {
    /// 单行 JSON 对象（qos.json 的 switches 数组元素）。字段全是短串/数字，无需转义。
    ///
    /// `self_cpu_pct` 是 2026-12-15 加的自激极限环诊断字段：`cpu_pct - self_cpu_pct`
    /// 就是切换那一刻的**外部** CPU，事后据此判定这次退出 Turbo 是外部忙还是自家忙。
    pub fn to_json(&self) -> String {
        format!(
            concat!(
                "{{\"unix\":{},\"mono_ms\":{},\"from\":\"{}\",\"to\":\"{}\",",
                "\"reason\":\"{}\",\"cpu_pct\":{:.1},\"self_cpu_pct\":{:.1},",
                "\"mem_avail_pct\":{:.1},",
                "\"idle_secs\":{},\"fullscreen\":{},\"quns_state\":{}}}"
            ),
            self.unix,
            self.mono_ms,
            self.from.as_str(),
            self.to.as_str(),
            self.reason,
            self.sample.cpu_pct,
            self.sample.self_cpu_pct,
            self.sample.mem_avail_pct,
            self.sample.idle_secs,
            self.sample.fullscreen,
            match self.quns_state {
                Some(q) => q.to_string(),
                None => "null".to_string(),
            },
        )
    }
}

/// 还没采过样时的占位样本（JSON 里 cpu=0 / mem=100 / 无电池 / 非全屏；
/// sampled_unix == 0 就是「没采过样」的标记，不用再造一个 Option）。
/// `self_cpu_pct = 0.0` 与「取不到自身 CPU」同义（不扣减 ⇒ 旧行为）。
const NO_SAMPLE: SystemSample = SystemSample {
    cpu_pct: 0.0,
    self_cpu_pct: 0.0,
    mem_avail_pct: 100.0,
    on_ac_power: true,
    battery_pct: None,
    idle_secs: 0,
    fullscreen: false,
    sampled_mono_ms: 0,
};

/// 瞬时目标档（纯函数）：telemetry::level_for + QUNS_BUSY 逃生阀。
///
/// - fullscreen == false：完全等同于 telemetry::level_for；
/// - fullscreen == true 且 quns_state == Some(2)（QUNS_BUSY）：本机该值恒定，
///   只有「idle_secs < 30 或 cpu_pct > 50」才判 Freeze，否则降为 Eco；
/// - fullscreen == true 且其它 QUNS 值（3 = D3D 全屏、4 = 演示模式，或 None = 调用
///   失败但样本被注入了 fullscreen）：按真全屏处理，判 Freeze。
pub fn effective_level(sample: &SystemSample, quns_state: Option<i32>) -> Level {
    // fullscreen 单独判：先摘掉，避免 level_for 里的「fullscreen → Freeze」抢先。
    let mut base_input = *sample;
    base_input.fullscreen = false;
    let base = telemetry::level_for(&base_input);
    if !sample.fullscreen {
        return base;
    }
    if quns_state == Some(QUNS_BUSY) {
        if sample.idle_secs < QUNS_BUSY_IDLE_SECS || sample.cpu_pct > QUNS_BUSY_CPU_PCT {
            Level::Freeze
        } else {
            Level::Eco
        }
    } else {
        Level::Freeze
    }
}

/// 「外部」CPU：整机读数扣掉本进程自身的贡献（下限 0）。
///
/// `self_cpu_pct` 取不到时恒为 0.0 ⇒ 这里 **恒等于** `sample.cpu_pct`，于是所有判据
/// 严格退化成加入自身测量之前的旧行为（保守退化，绝不因为「测不到」而多留 Turbo）。
#[inline]
fn external_cpu_pct(sample: &SystemSample) -> f32 {
    (sample.cpu_pct - sample.self_cpu_pct).max(0.0)
}

/// Turbo 退出的**纯判定**（表驱动单测用）：返回 `true` 表示「本轮继续留在 Turbo」。
///
/// 规则（双阈值迟滞 + 最短驻留，方向与 Freeze 的入口/驻留防护相反）：
/// - 目标为 Freeze（真全屏 / CPU≥90）：安全让路优先，永不 hold；
/// - 目标为 Balanced 且「晋升条件其余全部仍满足」、**外部** CPU 低于退出阈值：
///   留在 Turbo。「其余全部满足」= 接电 + 空闲 ≥ 60 s，所以「用户回来了（idle=0）」
///   不会被这一条误留（那条路径必须当轮退出）；
/// - 外部 CPU 确实上升（`external >= exit`，或整机 CPU 直接顶到 Eco 的 `>= 70%`）：
///   进入 Turbo 未满 [`TURBO_MIN_DWELL_SECS`] 时留在 Turbo（挡尖峰）；
/// - 其它原因（用户结束空闲、电池、内存、QUNS 假全屏、自身写 I/O 过载）：
///   立即降档，不受驻留限制。
///
/// **为什么用「外部」而不是整机 CPU（2026-12-15 现场自激极限环）**：Turbo 档
/// `pace_factor = 0` 表示后台巡盘完全不限速，于是自家的维护会把自己这台机器的整机
/// CPU 从 6% 抬到 18~30%——恰好越过退出阈值 18%。旧判据把这当成「外部忙起来了」而
/// 退出 Turbo，退出后自身降速、整机回落、冷却到期再进，构成一个周期由门限节拍
/// （60 s 冷却 + 5 s 滞回）而非负载决定的极限环（实测 8 次切换 / 8.4 min，比上一版
/// 0.25 次/分钟更快）。自身抬高 CPU 是 Turbo 档的**预期行为**，不该是退出理由；
/// 只有外部进程真的忙起来才该让路。外部忙时 `external` 与整机读数同步上升，
/// 判定完全不受影响（见单测 `external_busy_still_exits_turbo`）。
fn turbo_should_hold(
    sample: &SystemSample,
    target: Level,
    exit_pct: f32,
    turbo_since_ms: Option<u64>,
    now_ms: u64,
) -> bool {
    // 安全让路优先：真全屏 / CPU≥90 的 Freeze 立即生效。
    if target == Level::Freeze {
        return false;
    }
    // 「晋升条件全部满足，只差 CPU 不够闲」——只有这种样本才能把降档归因到 CPU。
    // idle/ac 同时是「用户还在离场」的守卫：idle=0（用户回来）永远走不进下面两条。
    let idle_and_ac = sample.on_ac_power && sample.idle_secs >= telemetry::IDLE_TURBO_MIN_SECS;
    let external_pct = external_cpu_pct(sample);
    // 1) 外部 CPU 没真的忙起来（< 退出阈值）：继续留在 Turbo。
    //
    //    这一条同时覆盖旧的「迟滞带 enter..exit」与新增的「自家把整机抬过 enter」：
    //    两种情形都只说明「我们自己的维护在跑」，不说明外部负载上来了。可达状态下
    //    这一段与旧式 `enter <= cpu < exit` 恒等——因为 target 为 Balanced 且
    //    idle_and_ac 时必有 `cpu >= enter`（否则 level_for 早就判 Turbo 了），
    //    所以在 self_cpu_pct == 0 时行为逐位相同。
    if target == Level::Balanced && idle_and_ac && external_pct < exit_pct {
        return true;
    }
    // 2) 外部 CPU 确实上升：未满最短驻留 → 先留在 Turbo（拒绝这一次尖峰）。
    //    Eco 分支仍按**整机** CPU 判：Eco 是资源让路的兜底档，不能因为「主要是自己在忙」
    //    就赖在 Turbo 上，宁可让 30 s 驻留把真实高负载的让路延迟限制住。
    let cpu_rise_exit = (target == Level::Balanced && idle_and_ac && external_pct >= exit_pct)
        || (target == Level::Eco && sample.cpu_pct >= telemetry::CPU_ECO_PCT);
    if cpu_rise_exit {
        return match turbo_since_ms {
            Some(since) => now_ms.saturating_sub(since) < TURBO_MIN_DWELL_MS,
            // 没有起点（强制档残留/测试直接置位）：宁可退出，也不把 Turbo 卡死。
            None => false,
        };
    }
    false
}

/// 状态机（可注入时间与样本，便于单测；全局只实例化一份）。
#[derive(Debug)]
struct Machine {
    level: Level,
    /// 正在等待确认「恢复激进」的候选档
    candidate: Option<Level>,
    candidate_since_ms: u64,
    /// 进入 Freeze 的时刻（单调毫秒）；不在 Freeze 时为 None
    freeze_since_ms: Option<u64>,
    /// 进入 Turbo 的时刻（单调毫秒）；不在 Turbo 时为 None（用于最短驻留）
    turbo_since_ms: Option<u64>,
    /// 本时刻之前禁止「因 CPU 变闲」重新晋升 Turbo（离开 Turbo 后的冷却终点）
    turbo_exit_cooldown_until_ms: u64,
    /// 测试/排障：覆盖 `RUST_SEEK_QOS_TURBO_EXIT_COOLDOWN_SECS`（None = 用 env/默认值）。
    /// 生产路径恒为 None；单测靠它把「修复前 / 修复后」两套参数喂给同一个时间线。
    turbo_exit_cooldown_override_ms: Option<u64>,
    /// 本时刻之前禁止进入 Freeze（30 分钟护栏 Escape 后的冷却）
    freeze_holdoff_until_ms: u64,
    /// 本轮「自身写 I/O 过载」判定（tick() 每轮写入；单测可直接注入，默认 false）。
    /// 只作为**在既有档位判定之上再降一档**的理由，不改变 effective_level 语义。
    self_io_overload: bool,
    /// QUNS_BUSY 逃生阀「CPU>50 判 Freeze」这条子条件连续成立起点（未成立为 None）
    valve_freeze_since_ms: Option<u64>,
    switches: VecDeque<SwitchRecord>,
    /// 最近一次采样（qos.json 用）
    last: Option<SystemSample>,
    last_quns: Option<i32>,
    last_unix: u64,
}

impl Machine {
    const fn new() -> Self {
        Self {
            level: Level::Balanced,
            candidate: None,
            candidate_since_ms: 0,
            freeze_since_ms: None,
            turbo_since_ms: None,
            turbo_exit_cooldown_until_ms: 0,
            turbo_exit_cooldown_override_ms: None,
            freeze_holdoff_until_ms: 0,
            self_io_overload: false,
            valve_freeze_since_ms: None,
            switches: VecDeque::new(),
            last: None,
            last_quns: None,
            last_unix: 0,
        }
    }

    /// 真正切档并落一条环形记录（唯一改 level 的地方）。
    fn switch_to(
        &mut self,
        to: Level,
        reason: &'static str,
        sample: &SystemSample,
        quns_state: Option<i32>,
        now_ms: u64,
        now_unix: u64,
    ) {
        let from = self.level;
        self.level = to;
        self.candidate = None;
        self.freeze_since_ms = if to == Level::Freeze {
            Some(now_ms)
        } else {
            None
        };
        // Turbo 的最短驻留起点：只有真正切进 Turbo 才重置（与 Freeze 同风格）
        self.turbo_since_ms = if to == Level::Turbo {
            Some(now_ms)
        } else {
            None
        };
        // 离开 Turbo 的冷却起点：驻留管「进 → 出」，冷却管「出 → 回」（双边迟滞）。
        // 进 Turbo 不清冷却——冷却期内能进 Turbo 说明是别的原因（安全让路），
        // 那就已经不算「因 CPU 变闲」了，清不清都一样。
        if from == Level::Turbo && to != Level::Turbo {
            let cooldown_ms = self.turbo_exit_cooldown_ms();
            self.turbo_exit_cooldown_until_ms = now_ms.saturating_add(cooldown_ms);
        }
        if self.switches.len() >= SWITCH_RING {
            self.switches.pop_front();
        }
        self.switches.push_back(SwitchRecord {
            unix: now_unix,
            mono_ms: now_ms,
            from,
            to,
            reason,
            sample: *sample,
            quns_state,
        });
    }

    /// 采样一次并推进状态机；返回这次是否发生了切换。
    fn step(
        &mut self,
        sample: &SystemSample,
        quns_state: Option<i32>,
        now_ms: u64,
        now_unix: u64,
    ) -> bool {
        self.last = Some(*sample);
        self.last_quns = quns_state;
        self.last_unix = now_unix;

        // 1) 30 分钟硬护栏先于一切：任何 QUNS 卡死都不许把维护永久冻住。
        if self.level == Level::Freeze {
            if let Some(since) = self.freeze_since_ms {
                if now_ms.saturating_sub(since) >= FREEZE_ESCAPE_MS {
                    self.freeze_holdoff_until_ms = now_ms.saturating_add(FREEZE_HOLDOFF_MS);
                    self.switch_to(
                        Level::Eco,
                        "freeze_escape_30min",
                        sample,
                        quns_state,
                        now_ms,
                        now_unix,
                    );
                    return true;
                }
            }
        }

        let mut target = effective_level(sample, quns_state);
        // 2.2) QUNS_BUSY 逃生阀的**入口**防护（只限这条误判路径）：
        //      QUNS_BUSY 不是真全屏（本机恒返回 2），「CPU > 50 就把假全屏判成 Freeze」
        //      会在 CPU 于 50 上下漂移时每 5~6 s 翻一次档。因此这条子条件要求
        //      **持续 ≥5 s** 才真正进 Freeze；确认期间先按 Eco 让路。
        //      边界：真 D3D 全屏(3)/演示模式(4)、CPU≥90、以及 idle<30（用户确实在动）
        //      全部保持立即，不受此门槛影响。
        let valve_cpu_freeze = sample.fullscreen
            && quns_state == Some(QUNS_BUSY)
            && sample.idle_secs >= QUNS_BUSY_IDLE_SECS
            && sample.cpu_pct > QUNS_BUSY_CPU_PCT
            && sample.cpu_pct < telemetry::CPU_FREEZE_PCT;
        if valve_cpu_freeze {
            self.valve_freeze_since_ms.get_or_insert(now_ms);
        } else {
            self.valve_freeze_since_ms = None;
        }
        if target == Level::Freeze && valve_cpu_freeze {
            let confirmed = self
                .valve_freeze_since_ms
                .is_some_and(|since| now_ms.saturating_sub(since) >= FREEZE_VALVE_CONFIRM_MS);
            if !confirmed {
                target = Level::Eco;
            }
        }
        // 2) 冷却期内不许再进 Freeze（Eco = 「别真停」的保守解）
        if target == Level::Freeze && now_ms < self.freeze_holdoff_until_ms {
            target = Level::Eco;
        }
        // 2.5) 自身写 I/O 过载：在既有判定之上再降一档（Turbo/Balanced → Eco）。
        //      写放大是我们自己的问题，用「降低自己的节奏」治，不用 Freeze 停维护；
        //      已是 Eco/Freeze 时不再叠加（绝不因此进 Freeze）。
        let mut io_downgraded = false;
        if self.self_io_overload && rank(target) < rank(Level::Eco) {
            target = Level::Eco;
            io_downgraded = true;
        }
        // 2.6) Turbo 双阈值迟滞 + 最短驻留（与 Freeze 的入口门槛/驻留对称）。
        //      Turbo 的 pace_factor=0 表示后台巡盘完全不限速，所以退出不能只看瞬时
        //      判定：迟滞带内不出、刚进 30 s 内不因 CPU 上升而退。目标为 Freeze
        //      （真全屏 / CPU≥90）与非 CPU 原因不受影响（见 turbo_should_hold）。
        if self.level == Level::Turbo && rank(target) > rank(Level::Turbo) {
            let (_, exit_pct) = telemetry::turbo_thresholds();
            if turbo_should_hold(sample, target, exit_pct, self.turbo_since_ms, now_ms) {
                target = Level::Turbo;
            }
        }

        if target == self.level {
            self.candidate = None;
            if self.level != Level::Freeze {
                self.freeze_since_ms = None;
            }
            return false;
        }

        if rank(target) > rank(self.level) {
            // 3) 往更省电/更安静切：立即生效（安全优先）。
            let reason = if target == Level::Freeze {
                "freeze_enter"
            } else if io_downgraded {
                "self_io_overload"
            } else {
                "conservative_immediate"
            };
            self.switch_to(target, reason, sample, quns_state, now_ms, now_unix);
            return true;
        }

        // 4) 往恢复激进切：需连续满足 HYSTERESIS_MS；退出 Freeze 还要满足最低驻留。
        // 4.1) Turbo 退出冷却：离开 Turbo 后的冷却期内，不得因 CPU 变闲重新晋升。
        //      候选计时直接清零——冷却结束**不**强制晋升，只是重新允许（下一个采样
        //      点开始重新凑满 5 s 滞回），否则冷却一到期就会立刻跳回去。
        if target == Level::Turbo && self.turbo_cooldown_blocks(sample, now_ms) {
            self.candidate = None;
            return false;
        }
        match self.candidate {
            Some(c) if c == target => {
                let sustained = now_ms.saturating_sub(self.candidate_since_ms) >= HYSTERESIS_MS;
                if sustained && self.freeze_dwell_ok(now_ms) {
                    let reason = if self.level == Level::Freeze {
                        "freeze_exit"
                    } else {
                        "eager_upgrade_5s"
                    };
                    self.switch_to(target, reason, sample, quns_state, now_ms, now_unix);
                    return true;
                }
            }
            _ => {
                self.candidate = Some(target);
                self.candidate_since_ms = now_ms;
            }
        }
        false
    }

    /// 生效的 Turbo 退出冷却（毫秒）：单测可覆盖，生产读 env（默认 60 s）。
    fn turbo_exit_cooldown_ms(&self) -> u64 {
        self.turbo_exit_cooldown_override_ms
            .unwrap_or_else(turbo_exit_cooldown_ms)
    }

    /// 冷却是否**拦住**这次 Turbo 晋升。
    ///
    /// 只有「冷却期内 + 因 CPU 变闲」同时成立才拦：真全屏 / CPU≥90 的 Freeze 是
    /// 降档方向，根本不走这里；其它晋升来源（若将来出现）由
    /// [`is_cpu_idle_promotion`] 放行。
    fn turbo_cooldown_blocks(&self, sample: &SystemSample, now_ms: u64) -> bool {
        let until = self.turbo_exit_cooldown_until_ms;
        if until == 0 || now_ms >= until {
            return false;
        }
        let (enter_pct, _) = telemetry::turbo_thresholds();
        is_cpu_idle_promotion(sample, enter_pct)
    }

    /// 退出 Freeze 的最低驻留检查（其它档位恒 true，不增加任何延迟）。
    /// 没有起点（异常/强制档残留）时放行：宁可退出一次，也不要把维护永久冻住。
    fn freeze_dwell_ok(&self, now_ms: u64) -> bool {
        if self.level != Level::Freeze {
            return true;
        }
        match self.freeze_since_ms {
            Some(since) => now_ms.saturating_sub(since) >= FREEZE_MIN_DWELL_MS,
            None => true,
        }
    }

    /// 最近 limit 条切换（旧 → 新）。
    fn recent(&self, limit: usize) -> Vec<SwitchRecord> {
        let take = limit.min(self.switches.len());
        self.switches
            .iter()
            .rev()
            .take(take)
            .rev()
            .copied()
            .collect()
    }
}

/// 当前生效档位的无锁镜像（pace_factor 等热路径只读它）。
static LEVEL_RANK: AtomicU8 = AtomicU8::new(1); // Balanced
/// 强制档位（RUST_SEEK_QOS_FORCE / force()）；FORCE_NONE = 自动。
static FORCED_RANK: AtomicU8 = AtomicU8::new(FORCE_NONE);
/// 状态机全局实例。
static STATE: Mutex<Machine> = Mutex::new(Machine::new());
/// 自身写 I/O 计量器（全局一份；tick() 每轮更新）。
static SELF_IO: Mutex<SelfIoMeter> = Mutex::new(SelfIoMeter::new());

/// 测试专用：`force()` 改的是**进程全局**档位，任何依赖 `level()` 的用例
/// （M2 T2.3 的发布节奏用例）都要与这里的 force 测试互斥，否则并行跑时
/// 一边 force(Freeze) 一边 force(None) 会把断言随机搅黄。
/// `cfg(test)` 只影响测试构建，生产代码不存在这把锁。
#[cfg(test)]
pub(crate) static FORCE_TEST_LOCK: Mutex<()> = Mutex::new(());

/// 测试专用：`BUILD_PHASE` / `build_pace_*` 也是**进程全局**态（建库期限速用例会置位、
/// 复位），凡断言线程数 / pace 倍数的用例都要先拿这把锁，否则并行跑时互相搅黄。
/// 与 [`FORCE_TEST_LOCK`] 同时需要时先拿 FORCE 再拿 BUILD（固定顺序，不会死锁）。
#[cfg(test)]
pub(crate) static BUILD_PHASE_TEST_LOCK: Mutex<()> = Mutex::new(());

// ---------- 自身写 I/O 自省（M2 红线：自身 I/O 压力 EWMA） ----------
// 既有判定只看整机状态，不看「自己在写多少盘」；而现场写放大恰恰出在自己身上
//（qos.json/stats.json 1 Hz 重写）。这里补一条独立判据：WriteTransferCount 差分
// 得到瞬时写速率 → EWMA(α=0.3) → 连续 ≥3 s 超 2 MB/s 判过载 → 在既有档位之上
// 再降一档（只到 Eco，绝不因此进 Freeze）。effective_level/level/tick 签名不变。

/// 自身写 I/O 计量器：EWMA（字节/秒）+ 持续过载判定（计数器与时钟均可注入）。
#[derive(Debug, Default)]
pub struct SelfIoMeter {
    last_bytes: Option<u64>,
    last_ms: Option<u64>,
    ewma_bps: f64,
    /// EWMA 首次超过阈值的时刻（未超标为 None）
    over_since_ms: Option<u64>,
    /// **原始**写速率连续超阈值的采样点数（加确认用；EWMA 衰减不算）
    over_streak: u32,
    /// 测试/排障：覆盖 `RUST_SEEK_QOS_SELF_IO_CONFIRM`（None = 用 env/默认值）。
    /// 生产路径恒为 None；`Some(1)` 即「关掉加确认」，回到 v6.2.3 的纯时间判定。
    confirm_override: Option<u32>,
    /// 是否已判定过载（EWMA 持续超标 ≥ SELF_IO_SUSTAIN_MS 且连续采样数达标）
    overloaded: bool,
}

impl SelfIoMeter {
    pub const fn new() -> Self {
        Self {
            last_bytes: None,
            last_ms: None,
            ewma_bps: 0.0,
            over_since_ms: None,
            over_streak: 0,
            confirm_override: None,
            overloaded: false,
        }
    }

    /// 生效的过载确认采样数（单测可覆盖，生产读 env，默认 3）。
    fn confirm_samples(&self) -> u32 {
        self.confirm_override
            .unwrap_or_else(self_io_confirm_samples)
    }

    /// 加确认：**连续 N 个采样点 EWMA 超阈值** 且 **当前采样点的原始速率也超阈值**。
    ///
    /// 后半句是关键：`SELF_IO_EWMA_ALPHA=0.3` 让单次尖峰在 EWMA 上要拖十几个采样点
    /// 才落回阈值以下，只按 EWMA 判就分不清「真的还在写」和「尖峰的尾巴」；要求当前
    /// 原始速率仍在阈值之上，单点尖峰才真的不会被判过载。
    ///
    /// `confirm_samples() <= 1` ⇒ 关掉加确认（回到 v6.2.3 的纯 EWMA 判定）。
    fn confirm_ok(&self, instant_bps: Option<f64>) -> bool {
        let need = self.confirm_samples();
        if need <= 1 {
            return true;
        }
        let writing_now = instant_bps.is_some_and(|r| r > SELF_IO_OVERLOAD_BPS);
        writing_now && self.over_streak >= need
    }

    /// 喂一次累计写字节数 + 单调毫秒，返回此刻是否判过载。
    /// 第一次调用只建基准（无速率可算）返回 false；dt=0 不更新速率。
    pub fn observe(&mut self, write_bytes_total: u64, now_ms: u64) -> bool {
        let mut instant_bps = None;
        if let (Some(prev_bytes), Some(prev_ms)) = (self.last_bytes, self.last_ms) {
            let dt_ms = now_ms.saturating_sub(prev_ms);
            if dt_ms > 0 {
                let rate =
                    (write_bytes_total.saturating_sub(prev_bytes)) as f64 * 1_000.0 / dt_ms as f64;
                // 首个有效速率直接作为初值，避免从 0 渐近导致「迟迟不达标」
                self.ewma_bps = if self.ewma_bps <= 0.0 {
                    rate
                } else {
                    SELF_IO_EWMA_ALPHA * rate + (1.0 - SELF_IO_EWMA_ALPHA) * self.ewma_bps
                };
                instant_bps = Some(rate);
            }
        }
        self.last_bytes = Some(write_bytes_total);
        self.last_ms = Some(now_ms);
        if self.ewma_bps > SELF_IO_OVERLOAD_BPS {
            self.over_streak = self.over_streak.saturating_add(1);
            match self.over_since_ms {
                Some(since) => {
                    let sustained = now_ms.saturating_sub(since) >= SELF_IO_SUSTAIN_MS;
                    self.overloaded = sustained && self.confirm_ok(instant_bps);
                }
                None => {
                    self.over_since_ms = Some(now_ms);
                    self.overloaded = false;
                }
            }
        } else {
            // 回落到阈值以下立即解除，不残留「曾经超标」
            self.over_since_ms = None;
            self.over_streak = 0;
            self.overloaded = false;
        }
        self.overloaded
    }

    /// 当前 EWMA（字节/秒）。
    pub fn ewma_bps(&self) -> f64 {
        self.ewma_bps
    }

    /// 当前是否判定「自身写 I/O 过载」。
    pub fn overloaded(&self) -> bool {
        self.overloaded
    }

    /// 丢掉持续计时（采样源不可用时：无新证据就不保持降档）。
    pub fn clear_overload(&mut self) {
        self.over_since_ms = None;
        self.over_streak = 0;
        self.overloaded = false;
    }
}

/// 采样一次自身写 I/O 并推进过载判定；采样源不可用按「不过载」处理（绝不误降档）。
fn self_io_tick(now_ms: u64) -> bool {
    let mut meter = SELF_IO.lock().unwrap_or_else(|e| e.into_inner());
    match telemetry::process_write_bytes() {
        Some(bytes) => meter.observe(bytes, now_ms),
        None => {
            meter.clear_overload();
            false
        }
    }
}

/// 取全局状态锁；锁中毒（别的线程 panic 过）也取回内部值继续用——QoS 不该因此失效。
fn state() -> std::sync::MutexGuard<'static, Machine> {
    STATE.lock().unwrap_or_else(|e| e.into_inner())
}

/// unix 秒（失败退化为 0；只用于诊断时间戳，不参与状态判定）。
fn now_unix() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// 首次调用时读一次 RUST_SEEK_QOS_FORCE（测试/排障用）。之后 force() 可以覆盖。
fn init_force_from_env() {
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| {
        if let Ok(text) = std::env::var("RUST_SEEK_QOS_FORCE") {
            if let Some(level) = parse_level(&text) {
                FORCED_RANK.store(rank(level), Ordering::Relaxed);
                LEVEL_RANK.store(rank(level), Ordering::Relaxed);
            }
        }
    });
}

/// 当前生效档位（还没 tick 过时是 Balanced；被强制时是强制值）。
pub fn level() -> Level {
    init_force_from_env();
    level_from_rank(LEVEL_RANK.load(Ordering::Relaxed))
}

/// 当前档位的稳定小写标签（turbo / balanced / eco / freeze）。
pub fn level_label() -> &'static str {
    level().as_str()
}

/// 采样一次 → 推进状态机 → 落档；返回当前档位。
///
/// 采样只做系统调用（约 0.3 ms），必须由调用方按自己的节奏调（维护循环每轮一次），
/// 本函数**不建线程、不睡眠**。强制档位下仍然采样（供 qos.json 诊断），但不跑自动转换。
pub fn tick() -> Level {
    init_force_from_env();
    let forced = FORCED_RANK.load(Ordering::Relaxed);
    let sample = telemetry::sample();
    let quns_state = telemetry::notification_state();
    let now_unix = now_unix();
    // 自身写 I/O 自省：只看本进程的 WriteTransferCount（失败按「不过载」处理）。
    // 用整机采样同一时间轴，保证 EWMA 的 dt 就是真实采样间隔。
    let self_io_overload = self_io_tick(sample.sampled_mono_ms);
    let level = {
        let mut st = state();
        st.self_io_overload = self_io_overload;
        if forced == FORCE_NONE {
            st.step(&sample, quns_state, sample.sampled_mono_ms, now_unix);
        } else {
            let forced_level = level_from_rank(forced);
            st.last = Some(sample);
            st.last_quns = quns_state;
            st.last_unix = now_unix;
            if st.level != forced_level {
                st.switch_to(
                    forced_level,
                    "force",
                    &sample,
                    quns_state,
                    sample.sampled_mono_ms,
                    now_unix,
                );
            } else if forced_level == Level::Freeze && st.freeze_since_ms.is_none() {
                // 强制 Freeze 期间也要有起点，否则 30 分钟护栏没有基准
                st.freeze_since_ms = Some(sample.sampled_mono_ms);
            }
        }
        st.level
    };
    LEVEL_RANK.store(rank(level), Ordering::Relaxed);
    level
}

/// 强制档位（测试/排障）：Some 锁定，None 恢复自动。
///
/// RUST_SEEK_QOS_FORCE=turbo|balanced|eco|freeze 会在首次 tick() / force() 时
/// 自动调用本函数；显式 force(None) 之后即使环境变量还在也不再强制。
pub fn force(level: Option<Level>) {
    init_force_from_env();
    match level {
        Some(l) => {
            FORCED_RANK.store(rank(l), Ordering::Relaxed);
            LEVEL_RANK.store(rank(l), Ordering::Relaxed);
            let mut st = state();
            if st.level != l {
                let (sample, quns, mono) = match st.last {
                    Some(s) => (s, st.last_quns, s.sampled_mono_ms),
                    None => (NO_SAMPLE, None, 0),
                };
                let unix = now_unix();
                st.switch_to(l, "force", &sample, quns, mono, unix);
            } else if l == Level::Freeze && st.freeze_since_ms.is_none() {
                st.freeze_since_ms = Some(st.last.map_or(0, |s| s.sampled_mono_ms));
            }
        }
        None => FORCED_RANK.store(FORCE_NONE, Ordering::Relaxed),
    }
}

/// 最近一条切换记录（没有切换过时为 None）。
pub fn last_switch() -> Option<SwitchRecord> {
    state().switches.back().copied()
}

/// 最近 limit 条切换记录（旧 → 新）。
pub fn recent_switches(limit: usize) -> Vec<SwitchRecord> {
    state().recent(limit)
}

/// 环形缓冲当前条数（≤ SWITCH_RING；诊断/单测用）。
pub fn switch_count() -> usize {
    state().switches.len()
}

/// 档位 → pace 限速倍数：Turbo 0（不限速）、Balanced 1、Eco 10、Freeze 100。
pub fn pace_factor() -> u32 {
    factor_for(level())
}

fn factor_for(level: Level) -> u32 {
    match level {
        Level::Turbo => 0,
        Level::Balanced => 1,
        Level::Eco => 10,
        Level::Freeze => 100,
    }
}

/// 写者侧状态快照（单行 JSON，由 GUI 写进 %LOCALAPPDATA%\rust-seek\qos.json）。
///
/// 字段：level, cpu_pct, self_cpu_pct, mem_avail_pct, on_ac_power, battery_pct,
/// idle_secs, fullscreen, quns_state, sampled_unix,
/// switches（最近 SNAPSHOT_SWITCHES 条，旧 → 新）。
/// sampled_unix == 0 表示本进程还没采样过，其余字段是占位值。
pub fn snapshot_json() -> String {
    // 先取自身 I/O 诊断值，再取状态机锁（避免两把锁嵌套）。
    let (self_io_bps, self_io_overloaded) = {
        let io = SELF_IO.lock().unwrap_or_else(|e| e.into_inner());
        (io.ewma_bps(), io.overloaded())
    };
    let st = state();
    let s = st.last.unwrap_or(NO_SAMPLE);
    let switches: Vec<String> = st
        .recent(SNAPSHOT_SWITCHES)
        .iter()
        .map(SwitchRecord::to_json)
        .collect();
    format!(
        concat!(
            "{{\"level\":\"{}\",\"cpu_pct\":{:.1},\"self_cpu_pct\":{:.1},",
            "\"mem_avail_pct\":{:.1},",
            "\"on_ac_power\":{},\"battery_pct\":{},\"idle_secs\":{},\"fullscreen\":{},",
            "\"quns_state\":{},\"sampled_unix\":{},\"switches\":[{}],",
            "\"self_io_bps\":{:.0},\"self_io_overloaded\":{}}}"
        ),
        st.level.as_str(),
        s.cpu_pct,
        s.self_cpu_pct,
        s.mem_avail_pct,
        s.on_ac_power,
        match s.battery_pct {
            Some(b) => b.to_string(),
            None => "null".to_string(),
        },
        s.idle_secs,
        s.fullscreen,
        match st.last_quns {
            Some(q) => q.to_string(),
            None => "null".to_string(),
        },
        st.last_unix,
        switches.join(","),
        self_io_bps,
        self_io_overloaded,
    )
}

// ---------- 线程级优先级（静态策略；与上面的整机状态机互不影响） ----------

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Priority {
    Foreground = 0,
    Polite = 1,
    Background = 2,
}

thread_local! {
    static LEVEL: Cell<Priority> = const { Cell::new(Priority::Foreground) };
}

/// 把**当前线程**降到后台档（每个线程只生效一次）。
pub fn set_background() {
    let changed = LEVEL.with(|l| {
        if l.get() >= Priority::Background {
            false
        } else {
            l.set(Priority::Background);
            true
        }
    });
    if changed {
        imp::apply(Priority::Background);
    }
}

/// 把**当前线程**降到「礼貌」档：CPU 让给前台，I/O 仍按正常优先级。
/// 用于用户主动发起、但会整盘遍历的搜索——要快，但别把整机 I/O 队列压满。
pub fn set_polite() {
    let changed = LEVEL.with(|l| {
        if l.get() >= Priority::Polite {
            false
        } else {
            l.set(Priority::Polite);
            true
        }
    });
    if changed {
        imp::apply(Priority::Polite);
    }
}

/// 当前线程是否已经降到后台档。后台线程里派生的遍历要继承这个身份
/// （遍历线程是新线程，opts.background 不一定带得过来）。
pub fn is_background() -> bool {
    LEVEL.with(|l| l.get()) == Priority::Background
}

/// 后台扫盘的线程数上限。Windows 上按「核数一半、2～8 条」封顶：
/// 索引巡盘是随机元数据读，队列越深越挤占前台（机械盘上还会退化成寻道抖动），
/// 8 条以上吞吐基本不再涨，只是把磁盘队列堆得更深。
/// 可用 RUST_SEEK_BG_THREADS 覆盖（1～64）。
///
/// **建库期例外**（第 18 轮）：`BUILD_PHASE` 期间改按 [`build_threads_cap`]
/// （RUST_SEEK_BUILD_THREADS，默认 2）封顶——首次全盘建库要连扫几十万目录，
/// 8 条线程 + 30k dirs/s 的元数据 stat 会把前台编译干扰顶到 +3.89%/+10.95%。
pub fn background_threads(desired: usize) -> usize {
    if build_pace_applies(build_pace_enabled(), is_build_phase()) {
        return threads_for_build(desired, build_threads_cap());
    }
    imp::background_threads(desired)
}

/// 前台搜索的线程数上限：16。再多的并发只会把磁盘队列堆深，吞吐基本不涨，
/// 前台应用反而更卡；16 条已经能跑满常见 SSD。
pub fn foreground_threads() -> usize {
    num_cpus::get().clamp(1, 16)
}

/// 索引维护 / 建库 / 全盘 stat 巡的线程数上限：8。
///
/// 这类活有人等结果（用户或 Agent），不能降到「后台档」慢慢磨，但也不该像用户
/// 主动发起的整盘搜索那样开满 16 条：它们中间会夹着 400MB 缓存落盘，线程越多
/// 脏页堆积越快。本机实测 8 条以上的吞吐基本不再涨，只是把磁盘队列堆得更深。
pub fn interactive_threads() -> usize {
    num_cpus::get().clamp(1, 8)
}

/// 后台遍历每枚举 dirs 个目录调用一次：按目标速率休眠，给前台留出磁盘。
/// 速率用 RUST_SEEK_BG_DIRS_PER_SEC 覆盖，0 表示不限速；再乘上当前 QoS 档位的
/// pace_factor（Turbo 不限速、Balanced ×1、Eco ×10、Freeze ×100）。
///
/// **建库期例外**（第 18 轮）：倍数取 `max(档位倍数, build_pace_factor())`
/// （RUST_SEEK_BUILD_PACE_FACTOR，默认 2 ⇒ 30k dirs/s 降到 15k dirs/s）。
/// 见 [`effective_pace_factor`]。
pub fn pace(dirs: u64) {
    let factor = effective_pace_factor();
    if factor == 0 || dirs == 0 {
        return;
    }
    imp::pace(dirs, factor as u64);
}

// ---------- 建库期主动限速（第 18 轮；可回退） ----------
//
// 背景：首次全盘建库要连扫几十万目录，实测自身占用 ~4.2 核、~30k dirs/s 元数据 stat，
// 冷启动对前台编译的干扰 +3.89%/+10.95%（门槛 3%），而稳态增量已经 PASS。
// 产品决策：**建库期主动让路**，稳态路径一点不动：
//   1) 遍历线程封顶 `RUST_SEEK_BUILD_THREADS`（默认 2，1..=16）；
//   2) pace 倍数至少 `RUST_SEEK_BUILD_PACE_FACTOR`（默认 2）。
// 建库结束 / panic 展开由 RAII 守卫自动复位；`RUST_SEEK_BUILD_PACE=0|false|off`
// 整套回退旧行为（线程、倍数都不动），方便现场对比与回滚。

/// 建库期标志（进程级）。只由 [`enter_build_phase`] 的守卫翻，`Relaxed` 足够：
/// 它只影响「用几条线程 / 睡多久」这类启发式，不需要与其它内存操作排序。
static BUILD_PHASE: AtomicBool = AtomicBool::new(false);

/// 建库期遍历线程上限的默认值（2 条：把自身占用压到 ~1 核）。
pub const BUILD_THREADS_DEFAULT: usize = 2;
/// 建库期遍历线程上限的合法区间（越界按默认值处理，别让误配把建库拖成几小时）。
pub const BUILD_THREADS_RANGE: std::ops::RangeInclusive<usize> = 1..=16;
/// 建库期 pace 倍数下限的默认值（2 ⇒ 默认 30k dirs/s 降到 15k dirs/s）。
pub const BUILD_PACE_FACTOR_DEFAULT: u32 = 2;

/// 进入建库期，返回的守卫在 Drop 时把标志写回**进入前的值**（panic 展开也会 Drop）。
///
/// 写回原值而不是无条件 false：万一将来出现嵌套（或测试里手工 `set_build_phase(true)`
/// 再套一层守卫），内层结束不会把外层还需要的限速提前撤掉。
pub fn enter_build_phase() -> BuildPhaseGuard {
    let prev = BUILD_PHASE.swap(true, Ordering::Relaxed);
    BuildPhaseGuard { prev }
}

/// 直接置位/复位建库期（诊断与单测用；生产走 [`enter_build_phase`] 的守卫）。
pub fn set_build_phase(on: bool) {
    BUILD_PHASE.store(on, Ordering::Relaxed);
}

/// 当前是否处于建库期。
pub fn is_build_phase() -> bool {
    BUILD_PHASE.load(Ordering::Relaxed)
}

/// 建库期守卫：Drop 复位 BUILD_PHASE（panic 安全）。
#[must_use = "守卫一创建就被丢掉的话限速等于没开"]
pub struct BuildPhaseGuard {
    /// 进入前的值（嵌套安全，见 [`enter_build_phase`]）。
    prev: bool,
}

impl Drop for BuildPhaseGuard {
    fn drop(&mut self) {
        BUILD_PHASE.store(self.prev, Ordering::Relaxed);
    }
}

/// 建库期限速总开关：`RUST_SEEK_BUILD_PACE=0|false|off`（大小写不敏感）关掉，
/// 其余（含未设置）为开。关掉 = 线程与倍数都完全回到旧行为。
pub fn build_pace_enabled() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| {
        parse_build_pace_switch(std::env::var("RUST_SEEK_BUILD_PACE").ok().as_deref())
    })
}

fn parse_build_pace_switch(v: Option<&str>) -> bool {
    match v {
        None => true,
        Some(text) => !matches!(
            text.trim().to_ascii_lowercase().as_str(),
            "0" | "false" | "off"
        ),
    }
}

/// 建库期遍历线程上限：`RUST_SEEK_BUILD_THREADS`（默认 2，1..=16；非法/越界回退默认）。
pub fn build_threads_cap() -> usize {
    static CAP: OnceLock<usize> = OnceLock::new();
    *CAP.get_or_init(|| {
        parse_build_threads(std::env::var("RUST_SEEK_BUILD_THREADS").ok().as_deref())
    })
}

fn parse_build_threads(v: Option<&str>) -> usize {
    v.and_then(|text| text.trim().parse::<usize>().ok())
        .filter(|n| BUILD_THREADS_RANGE.contains(n))
        .unwrap_or(BUILD_THREADS_DEFAULT)
}

/// 建库期 pace 倍数下限：`RUST_SEEK_BUILD_PACE_FACTOR`（默认 2，>=1；非法回退默认）。
pub fn build_pace_factor() -> u32 {
    static FACTOR: OnceLock<u32> = OnceLock::new();
    *FACTOR.get_or_init(|| {
        parse_build_pace_factor(std::env::var("RUST_SEEK_BUILD_PACE_FACTOR").ok().as_deref())
    })
}

fn parse_build_pace_factor(v: Option<&str>) -> u32 {
    v.and_then(|text| text.trim().parse::<u32>().ok())
        .filter(|n| *n >= 1)
        .unwrap_or(BUILD_PACE_FACTOR_DEFAULT)
}

/// 建库期限速此刻是否真的生效（总开关开 且 处于建库期）。
pub fn is_build_paced() -> bool {
    build_pace_applies(build_pace_enabled(), is_build_phase())
}

/// 限速是否适用于当前时刻（纯函数，便于单测覆盖「回退开关」与「非建库期」两种不生效）。
fn build_pace_applies(enabled: bool, in_build: bool) -> bool {
    enabled && in_build
}

/// 建库期线程数封顶（纯函数）：至少 1 条，至多 `cap` 条。
fn threads_for_build(desired: usize, cap: usize) -> usize {
    desired.clamp(1, cap.max(1))
}

/// 建库期把 pace 倍数抬到 `max(基础倍数, min_factor)`：
/// 纯函数，四档（Turbo 0 / Balanced 1 / Eco 10 / Freeze 100）都能直接单测。
fn elevate_for_build(base: u32, min_factor: u32, enabled: bool, in_build: bool) -> u32 {
    if build_pace_applies(enabled, in_build) {
        base.max(min_factor)
    } else {
        base
    }
}

/// 当前**生效**的 pace 倍数（档位倍数 + 建库期抬高）。观测/单测用；
/// 非建库期恒等于 [`pace_factor`]。
pub fn effective_pace_factor() -> u32 {
    elevate_for_build(
        pace_factor(),
        build_pace_factor(),
        build_pace_enabled(),
        is_build_phase(),
    )
}

// ---------- Windows ----------

#[cfg(windows)]
mod imp {
    use super::Priority;
    use std::cell::Cell;
    use std::sync::OnceLock;
    use std::time::Duration;
    use windows_sys::Win32::System::Threading::{
        GetCurrentThread, SetThreadInformation, SetThreadPriority, ThreadMemoryPriority,
        MEMORY_PRIORITY_VERY_LOW, THREAD_MODE_BACKGROUND_BEGIN, THREAD_PRIORITY_BELOW_NORMAL,
    };

    pub fn apply(level: Priority) {
        unsafe {
            let h = GetCurrentThread();
            match level {
                // THREAD_MODE_BACKGROUND_BEGIN：CPU 调度优先级降到最低，
                // 同时把线程的 I/O 优先级降到 Very Low——磁盘调度器会先服务前台 I/O，
                // 索引巡盘再重也不会让整机卡住。
                Priority::Background => {
                    SetThreadPriority(h, THREAD_MODE_BACKGROUND_BEGIN);
                    // 内存优先级也压到最低：后台扫出来的页缓存别把前台工作集挤出去
                    let prio: u32 = MEMORY_PRIORITY_VERY_LOW;
                    SetThreadInformation(
                        h,
                        ThreadMemoryPriority,
                        &prio as *const u32 as *const core::ffi::c_void,
                        std::mem::size_of::<u32>() as u32,
                    );
                }
                Priority::Polite => {
                    SetThreadPriority(h, THREAD_PRIORITY_BELOW_NORMAL);
                }
                Priority::Foreground => {}
            }
        }
    }

    pub fn background_threads(desired: usize) -> usize {
        static CAP: OnceLock<usize> = OnceLock::new();
        let cap = *CAP.get_or_init(|| {
            std::env::var("RUST_SEEK_BG_THREADS")
                .ok()
                .and_then(|v| v.trim().parse::<usize>().ok())
                .filter(|n| (1..=64).contains(n))
                .unwrap_or_else(|| (num_cpus::get() / 2).clamp(2, 8))
        });
        desired.clamp(1, cap)
    }

    fn nanos_per_dir() -> u64 {
        static NS: OnceLock<u64> = OnceLock::new();
        *NS.get_or_init(|| {
            let per_sec = std::env::var("RUST_SEEK_BG_DIRS_PER_SEC")
                .ok()
                .and_then(|v| v.trim().parse::<u64>().ok())
                .unwrap_or(30_000);
            1_000_000_000u64.checked_div(per_sec).unwrap_or(0)
        })
    }

    /// factor 是 QoS 档位倍数（Balanced 1 / Eco 10 / Freeze 100）。
    pub fn pace(dirs: u64, factor: u64) {
        let ns = nanos_per_dir().saturating_mul(factor);
        if ns == 0 || dirs == 0 {
            return;
        }
        // 攒够 1ms 再睡：Windows 的定时器粒度是 ~15ms，逐目录睡反而更慢
        const SLICE_NS: u64 = 1_000_000;
        thread_local! {
            static DEBT_NS: Cell<u64> = const { Cell::new(0) };
        }
        let sleep_ms = DEBT_NS.with(|d| {
            let debt = d.get().saturating_add(dirs.saturating_mul(ns));
            if debt >= SLICE_NS {
                d.set(debt % SLICE_NS);
                debt / SLICE_NS
            } else {
                d.set(debt);
                0
            }
        });
        if sleep_ms > 0 {
            std::thread::sleep(Duration::from_millis(sleep_ms));
        }
    }
}

// ---------- macOS ----------

#[cfg(target_os = "macos")]
mod imp {
    use super::Priority;

    pub fn apply(level: Priority) {
        if level != Priority::Background {
            // macOS 的「礼貌」档没有单独的系统调用：CPU 调度本来就会先跑前台线程
            return;
        }
        unsafe {
            libc::pthread_set_qos_class_self_np(libc::qos_class_t::QOS_CLASS_BACKGROUND, 0);
            // 再叠一层磁盘 I/O throttle：把本线程的 I/O 压到最低档
            setiopolicy_np(IOPOL_TYPE_DISK, IOPOL_SCOPE_THREAD, IOPOL_THROTTLE);
        }
    }

    pub fn background_threads(desired: usize) -> usize {
        desired
    }

    pub fn pace(_dirs: u64, _factor: u64) {}

    extern "C" {
        fn setiopolicy_np(iotype: i32, scope: i32, policy: i32) -> i32;
    }

    const IOPOL_TYPE_DISK: i32 = 0;
    const IOPOL_SCOPE_THREAD: i32 = 1;
    const IOPOL_THROTTLE: i32 = 3;
}

// ---------- 其它平台 ----------

#[cfg(not(any(windows, target_os = "macos")))]
mod imp {
    use super::Priority;

    pub fn apply(_level: Priority) {}

    pub fn background_threads(desired: usize) -> usize {
        desired
    }

    pub fn pace(_dirs: u64, _factor: u64) {}
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 三档条件都不触发的中性样本：接电、无电池、CPU 0、内存 50%、空闲 0、非全屏。
    /// `self_cpu_pct = 0.0` ⇒ **旧行为**（不扣减自身贡献），既有用例因此保持原语义。
    fn neutral() -> SystemSample {
        SystemSample {
            cpu_pct: 0.0,
            self_cpu_pct: 0.0,
            mem_avail_pct: 50.0,
            on_ac_power: true,
            battery_pct: Some(100),
            idle_secs: 0,
            fullscreen: false,
            sampled_mono_ms: 0,
        }
    }

    /// 「真全屏」样本（D3D / 演示模式语义，非 QUNS_BUSY）。
    fn fullscreen_sample(quns: i32) -> (SystemSample, Option<i32>) {
        let mut s = neutral();
        s.fullscreen = true;
        s.idle_secs = 120;
        s.cpu_pct = 20.0;
        (s, Some(quns))
    }

    // --- 滞回 ---

    #[test]
    fn conservative_switch_is_immediate() {
        let mut m = Machine::new();
        let mut s = neutral();
        s.cpu_pct = 70.0; // level_for → Eco
        assert!(m.step(&s, None, 1_000, 1_000));
        assert_eq!(m.level, Level::Eco, "进入 Eco 必须立即生效");
        assert_eq!(m.switches.back().unwrap().reason, "conservative_immediate");
    }

    #[test]
    fn eager_upgrade_needs_5s_continuous() {
        let mut m = Machine::new();
        m.level = Level::Eco;
        let s = neutral();
        // 第一次满足：只记候选，不切
        assert!(!m.step(&s, None, 1_000, 0));
        assert_eq!(m.level, Level::Eco);
        assert_eq!(m.candidate, Some(Level::Balanced));
        // 4.999 s 还不够
        assert!(!m.step(&s, None, 5_999, 0));
        assert_eq!(m.level, Level::Eco);
        // 候选被打断（又回到 Eco 条件）→ 计时清零、重新开始
        let mut eco = neutral();
        eco.cpu_pct = 70.0;
        assert!(!m.step(&eco, None, 6_000, 0));
        assert_eq!(m.candidate, None);
        assert!(!m.step(&s, None, 6_100, 0));
        assert_eq!(m.candidate, Some(Level::Balanced));
        assert!(!m.step(&s, None, 11_099, 0)); // 4.999 s
        assert_eq!(m.level, Level::Eco);
        assert!(m.step(&s, None, 11_100, 0)); // 满 5 s
        assert_eq!(m.level, Level::Balanced);
        assert_eq!(m.switches.back().unwrap().reason, "eager_upgrade_5s");
    }

    #[test]
    fn freeze_exit_needs_candidate_and_min_dwell() {
        let mut m = Machine::new();
        let (full, quns) = fullscreen_sample(3);
        let quiet = neutral();
        assert!(m.step(&full, quns, 0, 0));
        assert_eq!(m.level, Level::Freeze);
        // 条件消失后 5 s 只够满足候选滞回，但还不够 FREEZE_MIN_DWELL_SECS(10 s)：
        // 退出 Freeze 要「候选连续 5 s」和「驻留 ≥10 s」同时满足（防 6 秒级抖动）。
        assert!(!m.step(&quiet, None, 1_000, 0));
        assert!(!m.step(&quiet, None, 5_999, 0));
        assert!(!m.step(&quiet, None, 9_999, 0));
        assert_eq!(m.level, Level::Freeze);
        // 满 10 s 驻留（且候选已持续 5 s）→ 退出
        assert!(m.step(&quiet, None, 10_000, 0));
        assert_eq!(m.level, Level::Balanced);
        assert_eq!(m.switches.back().unwrap().reason, "freeze_exit");
    }

    /// 入口防护：QUNS_BUSY(2) 那条「CPU>50→Freeze」子条件必须持续 ≥5 s。
    /// 60 s 内 CPU 每 6 s 在 50 上下往返 → 切档 ≤1 次；持续 >5 s 才真进 Freeze。
    #[test]
    fn quns_busy_valve_freeze_needs_5s_sustain() {
        let mut m = Machine::new();
        let mut s = neutral();
        s.fullscreen = true; // QUNS_BUSY 导致的假全屏
        s.idle_secs = 120; // 用户早已离开键盘：走「CPU>50」这条误判路径
        let quns = Some(QUNS_BUSY);
        // 每 6 s 往返：3 s cpu=53（>50）、3 s cpu=36（<50；持续不足 5 s）
        for i in 0..60u64 {
            s.cpu_pct = if i % 6 < 3 { 53.0 } else { 36.0 };
            m.step(&s, quns, i * 1_000, i * 1_000);
        }
        let trace: Vec<_> = m
            .recent(SWITCH_RING)
            .iter()
            .map(|r| (r.mono_ms, r.from.as_str(), r.to.as_str(), r.reason))
            .collect();
        assert!(m.switches.len() <= 1, "60 s 内切换 {:?}（应 ≤1 次）", trace);
        assert_ne!(m.level, Level::Freeze, "持续不足 5 s 不许进 Freeze");

        // 同一路径持续 >5 s：确认后必须真的进 Freeze（门槛不是「永不 Freeze」）
        for i in 60..67u64 {
            s.cpu_pct = 53.0;
            m.step(&s, quns, i * 1_000, i * 1_000);
        }
        assert_eq!(m.level, Level::Freeze, "持续超标 ≥5 s 必须进 Freeze");
        assert_eq!(m.switches.back().unwrap().reason, "freeze_enter");
    }

    /// 真全屏（QUNS_RUNNING_D3D_FULL_SCREEN=3 / 演示模式=4）必须**首轮立即** Freeze，
    /// 不受 QUNS_BUSY 入口门槛影响（用户真在打游戏/放 PPT，退让要立刻生效）。
    #[test]
    fn real_fullscreen_enters_freeze_immediately() {
        for quns in [3, 4] {
            let mut m = Machine::new();
            let (full, _) = fullscreen_sample(quns);
            assert!(
                m.step(&full, Some(quns), 0, 1_700_000_000),
                "真全屏 quns={quns} 首轮就必须切档"
            );
            assert_eq!(m.level, Level::Freeze, "真全屏 quns={quns} 必须立即 Freeze");
            assert_eq!(m.switches.back().unwrap().reason, "freeze_enter");
            assert_eq!(m.switches.len(), 1, "真全屏 quns={quns} 只该有 1 次切换");
        }
    }

    /// 旧现场症状（入口门槛 + 驻留双重防护下仍须成立）：fullscreen 恒 true（QUNS_BUSY）
    /// + CPU 在 50 上下反复穿越时，12 s 内切换 <3 次。
    #[test]
    fn freeze_does_not_oscillate_when_cpu_crosses_50() {
        let mut m = Machine::new();
        let mut s = neutral();
        s.fullscreen = true; // 本机形态：QUNS_BUSY 导致的假全屏
        s.idle_secs = 120; // 用户其实早离开键盘（实测 4486 s）
        let quns = Some(QUNS_BUSY);
        // 每秒一个采样：cpu 在 50 两侧反复穿越（1 s 尖峰 + 6 s 低谷）
        let pattern = [53.0, 36.0, 36.0, 36.0, 36.0, 36.0, 36.0, 53.0, 36.0, 36.0, 36.0, 53.0];
        for (i, cpu) in pattern.iter().enumerate() {
            s.cpu_pct = *cpu;
            let now_ms = i as u64 * 1_000;
            m.step(&s, quns, now_ms, now_ms);
        }
        let trace: Vec<_> = m
            .recent(SWITCH_RING)
            .iter()
            .map(|r| (r.mono_ms, r.from.as_str(), r.to.as_str(), r.reason))
            .collect();
        assert!(m.switches.len() < 3, "12 s 内切换 {:?}（≥3 次即抖动）", trace);
    }

    // --- Turbo 双阈值迟滞 + 最短驻留 ---

    /// 满足晋升条件的样本：接电 + 空闲 120 s + CPU 5%（低于进入阈值 10%）。
    fn turbo_sample() -> SystemSample {
        let mut s = neutral();
        s.idle_secs = 120;
        s.cpu_pct = 5.0;
        s
    }

    /// Balanced → Turbo：候选需连续 HYSTERESIS_SECS；返回进入 Turbo 的时刻。
    fn enter_turbo(m: &mut Machine) -> u64 {
        let s = turbo_sample();
        assert!(!m.step(&s, None, 0, 0), "第一次只记候选，不切档");
        assert_eq!(m.candidate, Some(Level::Turbo));
        assert!(m.step(&s, None, HYSTERESIS_MS, 0), "候选满 5 s 必须晋升");
        assert_eq!(m.level, Level::Turbo);
        HYSTERESIS_MS
    }

    /// **等价性证明**（任务验收第 5 条）：`self_cpu_pct == 0.0`（取不到自身 CPU）时，
    /// 新判据与改动前的判据在**所有可达状态**上逐点相同。
    ///
    /// 做法：把改动前的 `turbo_should_hold` 原样抄一份 `legacy`，在
    /// `cpu × idle × target × 驻留` 的网格上逐点对比。唯一允许出现的分歧点是
    /// `target == Balanced && idle_and_ac && cpu < enter`（旧式返回 false、新式返回 true），
    /// 而这一点**不可达**：`level_for` 在同样条件下早就判 Turbo 了——测试顺便用
    /// `telemetry::level_for` 把这个不可达性钉死，而不是只靠注释声明。
    #[test]
    fn self_zero_is_bit_identical_to_legacy_judgement() {
        let exit = telemetry::CPU_TURBO_EXIT_ABOVE_PCT;
        let enter = telemetry::CPU_TURBO_ENTER_BELOW_PCT;
        let dwell = TURBO_MIN_DWELL_MS;

        // 改动前的判据（原样抄录；只在单测里存在，用于差分对比）
        fn legacy(
            s: &SystemSample,
            target: Level,
            enter: f32,
            exit: f32,
            since: Option<u64>,
            now: u64,
        ) -> bool {
            if target == Level::Freeze {
                return false;
            }
            let idle_and_ac = s.on_ac_power && s.idle_secs >= telemetry::IDLE_TURBO_MIN_SECS;
            if target == Level::Balanced
                && idle_and_ac
                && s.cpu_pct >= enter
                && s.cpu_pct < exit
            {
                return true;
            }
            let rise = (target == Level::Balanced && idle_and_ac && s.cpu_pct >= exit)
                || (target == Level::Eco && s.cpu_pct >= telemetry::CPU_ECO_PCT);
            if rise {
                return match since {
                    Some(t0) => now.saturating_sub(t0) < TURBO_MIN_DWELL_MS,
                    None => false,
                };
            }
            false
        }

        let cpus = [
            0.0, 5.0, 9.9, 10.0, 12.0, 17.9, 18.0, 18.1, 19.0, 40.0, 69.9, 70.0, 72.0, 90.0,
        ];
        let idles = [0u64, 59, 60, 120];
        let targets = [Level::Balanced, Level::Eco, Level::Freeze];
        let clocks = [
            (Some(0u64), 1_000u64),
            (Some(0), dwell - 1),
            (Some(0), dwell),
            (None, 1_000),
        ];
        let mut diverged = 0usize;
        let mut compared = 0usize;
        for cpu in cpus {
            for idle in idles {
                for target in targets {
                    for (since, now) in clocks {
                        let mut s = neutral();
                        s.cpu_pct = cpu;
                        s.self_cpu_pct = 0.0; // 取不到自身 CPU
                        s.idle_secs = idle;
                        let got = turbo_should_hold(&s, target, exit, since, now);
                        let want = legacy(&s, target, enter, exit, since, now);
                        compared += 1;
                        if got != want {
                            diverged += 1;
                            // 唯一允许的分歧：旧式说「走」、新式说「留」，且这个 target
                            // 根本不可能由分类器给出（否则 level_for 会判 Turbo）
                            assert!(got && !want, "方向反了: cpu={cpu} idle={idle} {target:?}");
                            assert!(
                                target == Level::Balanced && idle >= 60 && cpu < enter,
                                "出现未预期的分歧: cpu={cpu} idle={idle} {target:?}"
                            );
                            assert_ne!(
                                telemetry::level_for(&s),
                                Level::Balanced,
                                "这个分歧点其实可达（level_for 就是 Balanced），等价性不成立: \
                                 cpu={cpu} idle={idle}"
                            );
                        }
                    }
                }
            }
        }
        println!("等价性网格：比较 {compared} 点，分歧 {diverged} 点（全部为不可达态）");
        assert!(compared > 500, "网格太小: {compared}");
        // 分歧点确实存在（否则这条测试没在证明什么），但都必须是不可达的：
        // 3 个低于 enter 的 cpu（0 / 5 / 9.9）× 2 个满足 idle 的取值（60 / 120）× 4 个时钟
        assert_eq!(
            diverged, 24,
            "分歧点数变了（应恒为 24 个不可达点：cpu<enter × idle≥60 × 4 组时钟）"
        );
    }

    /// ① 迟滞带 (enter, exit) 内：Balanced 侧不晋升、Turbo 侧不退出。
    #[test]
    fn turbo_hysteresis_band_holds_both_ways() {
        let mut in_band = turbo_sample();
        in_band.cpu_pct = 12.0; // 落在默认迟滞带 (10, 18) 内
        // Balanced 侧：目标始终是 Balanced，候选窗口再长也不得晋升
        let mut m = Machine::new();
        for t in [0u64, HYSTERESIS_MS, 60_000] {
            assert!(!m.step(&in_band, None, t, 0));
        }
        assert_eq!(m.level, Level::Balanced, "带内 12% 不得晋升 Turbo");
        // Turbo 侧：不因 CPU 回到带内而退出（双阈值迟滞的关键方向）
        let mut m = Machine::new();
        let since = enter_turbo(&mut m);
        for t in [since + 1_000, since + 60_000] {
            assert!(!m.step(&in_band, None, t, 0));
            assert_eq!(m.level, Level::Turbo, "带内 12% 不得退出 Turbo");
        }
        assert_eq!(m.switches.len(), 1, "只应有「进入 Turbo」那一次切换");
    }

    /// ② CPU 低于进入阈值且空闲足够 ⇒ 晋升 Turbo。
    #[test]
    fn turbo_enters_below_enter_threshold() {
        let mut m = Machine::new();
        let since = enter_turbo(&mut m);
        assert_eq!(m.turbo_since_ms, Some(since), "晋升时必须记录驻留起点");
        assert_eq!(m.switches.back().unwrap().reason, "eager_upgrade_5s");
    }

    /// ③ 进 Turbo 后 CPU 19% 但未满 30 s 驻留 ⇒ 不退。
    #[test]
    fn turbo_exit_blocked_before_min_dwell() {
        let mut m = Machine::new();
        let since = enter_turbo(&mut m);
        let mut busy = turbo_sample();
        busy.cpu_pct = 19.0; // >= 退出阈值 18
        assert!(!m.step(&busy, None, since + 1_000, 0));
        assert_eq!(m.level, Level::Turbo, "未满 30 s 驻留时 CPU 19% 不得退出");
        assert!(!m.step(&busy, None, since + TURBO_MIN_DWELL_MS - 1, 0));
        assert_eq!(m.level, Level::Turbo, "差 1 ms 满驻留也不许退出");
    }

    /// ④ 满驻留后 CPU 19% ⇒ 立即退出（conservative_immediate）。
    #[test]
    fn turbo_exits_after_min_dwell() {
        let mut m = Machine::new();
        let since = enter_turbo(&mut m);
        let mut busy = turbo_sample();
        busy.cpu_pct = 19.0;
        assert!(m.step(&busy, None, since + TURBO_MIN_DWELL_MS, 0));
        assert_eq!(m.level, Level::Balanced, "满 30 s 驻留后 CPU 19% 必须退出");
        assert_eq!(m.switches.back().unwrap().reason, "conservative_immediate");
        assert_eq!(m.turbo_since_ms, None);
    }

    /// ⑤（阈值校验在 telemetry 的单测里）与本模块的纯判定表驱动。
    ///
    /// `self` 一列是**自身 CPU 占比**：`self = 0.0` 的行就是加入自身测量之前的旧判据，
    /// 必须逐行保持原有的期望值（这就是「测不到自身 CPU 时行为等于改动前」的证据）；
    /// `self > 0` 的行则是本次修复新增的语义。
    #[test]
    fn turbo_should_hold_table() {
        let exit = telemetry::CPU_TURBO_EXIT_ABOVE_PCT;
        // (cpu_pct, self_cpu_pct, idle_secs, target, turbo_since_ms, now_ms, 期望 hold)
        let cases: [(f32, f32, u64, Level, Option<u64>, u64, bool); 15] = [
            // ---- 旧行为（self == 0）：与修复前逐行一致 ----
            // 带内：留
            (12.0, 0.0, 120, Level::Balanced, Some(0), 60_000, true),
            // CPU 升 + 驻留未满
            (19.0, 0.0, 120, Level::Balanced, Some(0), 1_000, true),
            // 满驻留：走
            (
                19.0,
                0.0,
                120,
                Level::Balanced,
                Some(0),
                TURBO_MIN_DWELL_MS,
                false,
            ),
            // 用户活动：立即走
            (19.0, 0.0, 0, Level::Balanced, Some(0), 1_000, false),
            // 安全让路：不留
            (19.0, 0.0, 120, Level::Freeze, Some(0), 1_000, false),
            // CPU 顶到 Eco：驻留内留
            (72.0, 0.0, 120, Level::Eco, Some(0), 1_000, true),
            // CPU 顶到 Eco：满驻留后走
            (
                72.0,
                0.0,
                120,
                Level::Eco,
                Some(0),
                TURBO_MIN_DWELL_MS,
                false,
            ),
            // 内存/电池等非 CPU 原因：立即走
            (5.0, 0.0, 120, Level::Eco, Some(0), 1_000, false),
            // ---- 自激极限环：整机越过 exit，但都是自己抬上去的 → 必须留 ----
            // 外部 3%
            (23.0, 20.0, 336, Level::Balanced, Some(0), 60_000, true),
            // 外部 5.4%
            (18.4, 13.0, 480, Level::Balanced, Some(0), 60_000, true),
            // 外部 4%
            (30.0, 26.0, 654, Level::Balanced, Some(0), 120_000, true),
            // 自身占比 ≥ 整机（异常输入，例如刚切换档位时自家测量滞后）→ 外部按 0 算，留
            (20.0, 25.0, 300, Level::Balanced, Some(0), 120_000, true),
            // ---- 外部真的忙：必须走（不许退化成「永不退出」） ----
            // 外部 38%
            (40.0, 2.0, 600, Level::Balanced, Some(0), 120_000, false),
            // 外部恰好 18% = 退出阈值
            (26.0, 8.0, 600, Level::Balanced, Some(0), 120_000, false),
            // 外部忙但刚进 Turbo（未满驻留）：仍按尖峰拒绝一次
            (40.0, 2.0, 600, Level::Balanced, Some(0), 1_000, true),
        ];
        for (cpu, self_pct, idle, target, since, now, expected) in cases {
            let mut s = turbo_sample();
            s.cpu_pct = cpu;
            s.self_cpu_pct = self_pct;
            s.idle_secs = idle;
            assert_eq!(
                turbo_should_hold(&s, target, exit, since, now),
                expected,
                "cpu={cpu} self={self_pct} idle={idle} target={target:?} now={now}"
            );
        }
        // 没有驻留起点（强制档残留）：宁可退出，不把 Turbo 卡死
        let mut s = turbo_sample();
        s.cpu_pct = 19.0;
        assert!(!turbo_should_hold(&s, Level::Balanced, exit, None, 1_000));
    }

    /// ⑥ 真全屏 / CPU≥90 的 Freeze 路径不受驻留限制（安全让路优先）。
    #[test]
    fn turbo_dwell_does_not_block_freeze() {
        // 真全屏：刚进 Turbo 1 s 也立即 Freeze
        let mut m = Machine::new();
        let since = enter_turbo(&mut m);
        let (full, quns) = fullscreen_sample(3);
        assert!(m.step(&full, quns, since + 1_000, 0));
        assert_eq!(m.level, Level::Freeze);
        assert_eq!(m.switches.back().unwrap().reason, "freeze_enter");
        // CPU 90：同上
        let mut m = Machine::new();
        let since = enter_turbo(&mut m);
        let mut hot = turbo_sample();
        hot.cpu_pct = telemetry::CPU_FREEZE_PCT;
        assert!(m.step(&hot, None, since + 1_000, 0));
        assert_eq!(m.level, Level::Freeze);
        assert_eq!(m.switches.back().unwrap().reason, "freeze_enter");
    }

    /// 非 CPU 原因退出 Turbo 不受驻留限制（用户活动 / 内存紧张）。
    #[test]
    fn turbo_exits_immediately_for_non_cpu_reasons() {
        // 用户结束空闲：即使 CPU 低、驻留未满，也立即退出（Turbo 不限速要马上收回）
        let mut m = Machine::new();
        let since = enter_turbo(&mut m);
        let mut active = neutral();
        active.cpu_pct = 5.0;
        active.idle_secs = 0;
        assert!(m.step(&active, None, since + 500, 0));
        assert_eq!(m.level, Level::Balanced);
        // 可用内存紧张 → 立即 Eco
        let mut m = Machine::new();
        let since = enter_turbo(&mut m);
        let mut tight = turbo_sample();
        tight.mem_avail_pct = 5.0;
        assert!(m.step(&tight, None, since + 500, 0));
        assert_eq!(m.level, Level::Eco);
    }

    /// CPU 顶到 Eco 阈值（70%）也属于「CPU 上升」：驻留内先不退 Turbo。
    #[test]
    fn turbo_eco_from_cpu_rise_respects_dwell() {
        let mut m = Machine::new();
        let since = enter_turbo(&mut m);
        let mut hot = turbo_sample();
        hot.cpu_pct = 72.0;
        assert!(!m.step(&hot, None, since + 1_000, 0));
        assert_eq!(m.level, Level::Turbo, "未满驻留时不得因 CPU 70%+ 转 Eco");
        assert!(m.step(&hot, None, since + TURBO_MIN_DWELL_MS, 0));
        assert_eq!(m.level, Level::Eco);
    }

    // --- Turbo 退出冷却（抖动 1：冷却只拦「因 CPU 变闲而晋升」） ---

    /// 走一遍「进 Turbo → 满驻留 → CPU 19% 退出」，返回**离开 Turbo**的时刻。
    fn cooldown_start(m: &mut Machine) -> u64 {
        let since = enter_turbo(m);
        let mut busy = turbo_sample();
        busy.cpu_pct = 19.0; // >= 退出阈值 18
        let exit_ms = since + TURBO_MIN_DWELL_MS;
        assert!(m.step(&busy, None, exit_ms, 0), "满驻留后 CPU 19% 必须退出 Turbo");
        assert_eq!(m.level, Level::Balanced);
        exit_ms
    }

    /// 现场 `#3`→`#4`：退出 Turbo 6 s 后 CPU 掉到 5.7% 就又升回去。
    /// 冷却期内必须挡住；冷却到期也只是「允许」，仍要走满 5 s 滞回。
    #[test]
    fn turbo_exit_cooldown_blocks_cpu_idle_promotion() {
        let mut m = Machine::new();
        let exit_ms = cooldown_start(&mut m);
        let idle = turbo_sample(); // 接电 + 空闲 120 s + CPU 5%
        // 6 s 后真的变闲了：仍不许回到 Turbo（这就是那次抖动）
        assert!(!m.step(&idle, None, exit_ms + 6_000, 0));
        assert_eq!(m.level, Level::Balanced, "冷却期内不得因 CPU 变闲重回 Turbo");
        assert_eq!(m.candidate, None, "被冷却拦下的晋升不该留下候选计时");
        // 差 1 ms 满冷却：仍不许
        assert!(!m.step(&idle, None, exit_ms + TURBO_EXIT_COOLDOWN_SECS * 1_000 - 1, 0));
        assert_eq!(m.level, Level::Balanced, "冷却没满不许晋升");
        // 冷却结束：只是允许，不强制——第一个采样点只记候选
        let expired = exit_ms + TURBO_EXIT_COOLDOWN_SECS * 1_000;
        assert!(!m.step(&idle, None, expired, 0), "冷却到期也仍要凑满 5 s 滞回");
        assert_eq!(m.candidate, Some(Level::Turbo));
        assert!(m.step(&idle, None, expired + HYSTERESIS_MS, 0));
        assert_eq!(m.level, Level::Turbo, "冷却结束后正常的晋升必须还能发生");
    }

    /// 冷却只拦「晋升」，绝不拦「更省资源」的降档：真全屏 / CPU≥70 必须立即让路。
    #[test]
    fn turbo_exit_cooldown_does_not_block_downgrades() {
        // 真全屏（QUNS 3）：冷却期内也必须首轮立即 Freeze
        let mut m = Machine::new();
        let exit_ms = cooldown_start(&mut m);
        let (full, quns) = fullscreen_sample(3);
        assert!(m.step(&full, quns, exit_ms + 1_000, 0));
        assert_eq!(m.level, Level::Freeze, "真全屏不受冷却影响（安全让路优先）");
        assert_eq!(m.switches.back().unwrap().reason, "freeze_enter");
        // CPU 持续 ≥70%：冷却期内也必须立即进 Eco
        let mut m = Machine::new();
        let exit_ms = cooldown_start(&mut m);
        let mut hot = turbo_sample();
        hot.cpu_pct = 72.0;
        assert!(m.step(&hot, None, exit_ms + 1_000, 0));
        assert_eq!(m.level, Level::Eco, "冷却只拦晋升，不许拦降档");
        assert_eq!(m.switches.back().unwrap().reason, "conservative_immediate");
    }

    /// 冷却的判据是「因 CPU 变闲而晋升」，不是「target 恰好是 Turbo」：
    /// 其它来源（用户回来、CPU 不够闲、电池、全屏）即使落在冷却期内也不该被拦。
    #[test]
    fn turbo_cooldown_only_blocks_cpu_idle_source() {
        let enter = telemetry::CPU_TURBO_ENTER_BELOW_PCT;
        let idle = turbo_sample(); // 接电 + 空闲 120 s + CPU 5%
        assert!(is_cpu_idle_promotion(&idle, enter), "满足进入条件就是 CPU 变闲");
        // 用户回来了（idle < 60）
        let mut active = idle;
        active.idle_secs = 0;
        assert!(!is_cpu_idle_promotion(&active, enter));
        // CPU 恰好等于进入阈值：level_for 要求严格小于
        let mut borderline = idle;
        borderline.cpu_pct = enter;
        assert!(!is_cpu_idle_promotion(&borderline, enter));
        // 电池供电 / 全屏：都不是「因 CPU 变闲」
        let mut battery = idle;
        battery.on_ac_power = false;
        assert!(!is_cpu_idle_promotion(&battery, enter));
        let mut full = idle;
        full.fullscreen = true;
        assert!(!is_cpu_idle_promotion(&full, enter));

        // 状态机侧：冷却期内只有「CPU 变闲」被拦，其它样本放行
        let mut m = Machine::new();
        let exit_ms = cooldown_start(&mut m);
        assert!(m.turbo_cooldown_blocks(&idle, exit_ms + 1), "CPU 变闲必须被拦");
        assert!(!m.turbo_cooldown_blocks(&active, exit_ms + 1), "用户回来不该被拦");
        assert!(!m.turbo_cooldown_blocks(&idle, exit_ms + 60_000), "冷却外不拦");
        // 逃生口关掉冷却（RUST_SEEK_QOS_TURBO_EXIT_COOLDOWN_SECS=0）：立刻放行
        let mut off = Machine::new();
        off.turbo_exit_cooldown_override_ms = Some(0);
        let exit_ms = cooldown_start(&mut off);
        assert!(!off.turbo_cooldown_blocks(&idle, exit_ms + 1), "冷却=0 必须回到旧行为");
    }

    /// 冷却秒数的解析：默认 60，`0` = 关掉，越界/非数字回退默认（不 panic）。
    #[test]
    fn turbo_exit_cooldown_parsing() {
        assert_eq!(TURBO_EXIT_COOLDOWN_SECS, 60, "默认冷却必须是 60 s");
        assert_eq!(parse_turbo_exit_cooldown_secs(None), 60, "未设置 = 默认");
        assert_eq!(parse_turbo_exit_cooldown_secs(Some(" 0 ")), 0, "0 = 关掉冷却");
        assert_eq!(parse_turbo_exit_cooldown_secs(Some("15")), 15);
        assert_eq!(parse_turbo_exit_cooldown_secs(Some("3600")), 3600);
        for bad in ["3601", "99999", "-1", "abc", "", "1.5"] {
            assert_eq!(
                parse_turbo_exit_cooldown_secs(Some(bad)),
                60,
                "非法值必须回退默认: {bad}"
            );
        }
        // 真实 env 读取路径：只验证「不 panic 且落在合法区间」，不动 env（并行会污染）
        assert!(turbo_exit_cooldown_secs() <= TURBO_EXIT_COOLDOWN_SECS_MAX);
    }

    // --- 自激极限环（v6.2.4 生产时间线：8 次 / 504 s，用户全程离场） ---

    /// v6.2.4 生产 `qos.json` 的 switches，**本次要修的那条**时间线。
    ///
    /// `(相对时刻 ms, 该次切换时的整机 cpu_pct, idle_secs)`。原样抄录自现场 8 条记录
    /// （`gap` 62/65/79/71/103/90/34 s 换算成相对时刻）。判读：
    /// - `≤60 s` 往返 0 处（冷却生效），但 8.4 min 内 8 次切换 = 0.95 次/分钟（更差了）；
    /// - 出 Turbo → 回 Turbo 的间隔 65/71/90 s 正好压在 `60+5=65` 地板上；
    /// - 4/4 次退出 Turbo 时整机 cpu 都 ≥18%（23.0 / 18.4 / 30.0 / 24.4）；
    /// - idle 274→778 单调上升，`idle=0` 一次都没出现（用户不在）。
    ///
    /// 8 行依次为 `#0 balanced→turbo` / `#1 turbo→balanced` / `#2 balanced→turbo` /
    /// `#3 turbo→balanced` / `#4 balanced→turbo` / `#5 turbo→balanced` /
    /// `#6 balanced→turbo` / `#7 turbo→balanced`（偶数行进 Turbo，奇数行出）。
    const SELF_EXCITE_TIMELINE: [(u64, f32, u64); 8] = [
        (0, 6.0, 274),
        (62_000, 23.0, 336),
        (127_000, 7.3, 401),
        (206_000, 18.4, 480),
        (277_000, 6.5, 552),
        (380_000, 30.0, 654),
        (470_000, 7.5, 744),
        (504_000, 24.4, 778),
    ];

    /// 折线插值：相邻两条实测读数之间线性过渡（1 Hz 采样），末段之后保持不变。
    fn self_excite_reading(t: u64) -> (f32, f32) {
        let pts = SELF_EXCITE_TIMELINE;
        let last = pts[pts.len() - 1];
        if t <= pts[0].0 {
            return (pts[0].1, pts[0].2 as f32);
        }
        for w in pts.windows(2) {
            let (t0, c0, i0) = w[0];
            let (t1, c1, i1) = w[1];
            if t <= t1 {
                let span = (t1 - t0).max(1) as f32;
                let f = (t - t0) as f32 / span;
                return (c0 + (c1 - c0) * f, i0 as f32 + (i1 as f32 - i0 as f32) * f);
            }
        }
        (last.1, last.2 as f32)
    }

    /// 按 1 Hz 重放上面那条时间线（尾部再跑 120 s 让候选/冷却结算）。
    ///
    /// `self_turbo` / `self_rest`：分别在 Turbo 与非 Turbo 档下**自身 CPU 占整机**的
    /// 估计值。取 `0.0` 就是「没有自身测量」= 修复前的判据；取数据推出的合理区间
    /// （Turbo 下约 15~25%，见 [`self_estimate_from_idle_baseline`]）就是修复后。
    fn replay_self_excite(self_turbo: f32, self_rest: f32) -> Machine {
        let mut m = Machine::new();
        let end = SELF_EXCITE_TIMELINE[SELF_EXCITE_TIMELINE.len() - 1].0 + 120_000;
        let mut t = 0u64;
        while t <= end {
            let (cpu, idle) = self_excite_reading(t);
            let mut s = neutral();
            s.cpu_pct = cpu;
            s.idle_secs = idle as u64;
            // 自身占比取决于**当前**档位（Turbo 不限速 ⇒ 自身跑得更凶）
            s.self_cpu_pct = if m.level == Level::Turbo {
                self_turbo
            } else {
                self_rest
            };
            s.sampled_mono_ms = t;
            m.step(&s, None, t, t / 1_000);
            t += 1_000;
        }
        m
    }

    /// 从数据本身反推「Turbo 下自身 CPU 占比」的合理区间。
    ///
    /// 用户全程离场、机器空闲，进入 Turbo 前的整机读数就是**外部基线**（6.0~7.5%）；
    /// 退出 Turbo 时的整机读数 18.4~30.0% 里，除基线以外的增量只可能来自我们自己的
    /// 无限制维护（这正是极限环的机制）。于是 `self ≈ cpu_exit − baseline`：
    /// 11.9 ~ 23.5 个百分点。取区间下沿再打一点折 → 12.0，上沿 → 23.5。
    ///
    /// 这是一个**上界推导**（假设外部负载在离场期间没有变化），所以单测同时给出
    /// 灵敏度边界（[`self_excite_fix_sensitivity_boundary`]），不把结论建立在最优点上。
    fn self_estimate_from_idle_baseline() -> (f32, f32) {
        let baseline = 6.5f32; // 进入 Turbo 前的整机读数均值（6.0/7.3/6.5/7.5）
        let exits = [23.0f32, 18.4, 30.0, 24.4];
        let lo = exits
            .iter()
            .fold(f32::MAX, |a, b| a.min(*b - baseline))
            .max(0.0);
        let hi = exits
            .iter()
            .fold(f32::MIN, |a, b| a.max(*b - baseline))
            .max(0.0);
        (lo, hi)
    }

    /// 切换计数：`(进 Turbo 次数, 出 Turbo 次数)`。
    fn turbo_transitions(m: &Machine) -> (usize, usize) {
        let mut entries = 0;
        let mut exits = 0;
        for r in m.recent(SWITCH_RING) {
            if r.to == Level::Turbo {
                entries += 1;
            }
            if r.from == Level::Turbo {
                exits += 1;
            }
        }
        (entries, exits)
    }

    /// **本轮最关键的测试**：同一条生产时间线，只改「有没有自身 CPU 测量」这一件事。
    ///
    /// - 修复前（`self = 0.0`，即整机判据）：必须复现现场那 4 次「自己把自己踢出去」；
    /// - 修复后（`self` 取数据推导的区间）：进出次数 ≤2，自激消除；
    /// - 两种跑法用**同一份** cpu/idle 读数，唯一变量是 `self_cpu_pct`。
    #[test]
    fn self_excite_replay_removes_the_self_induced_limit_cycle() {
        // ---- 修复前：没有自身测量（self_cpu_pct = 0.0） ----
        let legacy = replay_self_excite(0.0, 0.0);
        let (legacy_in, legacy_out) = turbo_transitions(&legacy);
        println!(
            "[修复前] 切换 {} 次，Turbo 进 {legacy_in} / 出 {legacy_out}:\n{:#?}",
            legacy.switches.len(),
            switch_trace(&legacy)
        );
        assert_eq!(
            legacy.switches.len(),
            8,
            "修复前必须复现现场 8 次切换: {:?}",
            switch_trace(&legacy)
        );
        assert_eq!((legacy_in, legacy_out), (4, 4), "修复前是 4 进 4 出");
        assert!(
            legacy
                .switches
                .iter()
                .all(|r| r.reason == "eager_upgrade_5s" || r.reason == "conservative_immediate"),
            "修复前只应出现这两种原因: {:?}",
            switch_trace(&legacy)
        );

        // ---- 修复后：self 取数据推导区间的中段/上沿 ----
        let (lo, hi) = self_estimate_from_idle_baseline();
        assert!(
            (lo - 11.9).abs() < 0.01 && (hi - 23.5).abs() < 0.01,
            "自身占比推断区间变了: ({lo}, {hi})"
        );
        for self_pct in [13.0, 16.0, 20.0, hi] {
            let fixed = replay_self_excite(self_pct, 4.0);
            let (fin, fout) = turbo_transitions(&fixed);
            println!(
                "[修复后 self={self_pct:.1}%] 切换 {} 次，Turbo 进 {fin} / 出 {fout}:\n{:#?}",
                fixed.switches.len(),
                switch_trace(&fixed)
            );
            assert!(
                fin + fout <= 2,
                "self={self_pct:.1}% 时 10.4 min 内 Turbo 进出 {:?}（要求 ≤2）: {:?}",
                (fin, fout),
                switch_trace(&fixed)
            );
            assert_eq!(
                fixed.switches.len(),
                1,
                "self={self_pct:.1}% 应只剩「进 Turbo」那一次切换: {:?}",
                switch_trace(&fixed)
            );
            assert_eq!(fixed.level, Level::Turbo, "离场期间应稳定停在 Turbo");
        }

        // ---- 保守下沿（11.9%）：只比灵敏度边界高 0.1 个百分点，仍会残留 1 次退出。
        //      不掩盖：这就是「自身占比估低了」时的真实表现，仍比修复前的 8 次好 2.6 倍。
        let edge = replay_self_excite(lo, 4.0);
        let (ein, eout) = turbo_transitions(&edge);
        println!(
            "[保守下沿 self={lo:.1}%] 切换 {} 次，Turbo 进 {ein} / 出 {eout}:\n{:#?}",
            edge.switches.len(),
            switch_trace(&edge)
        );
        assert_eq!(
            (ein, eout),
            (2, 1),
            "自身占比取最保守下沿时应只剩 1 次自激往返: {:?}",
            switch_trace(&edge)
        );
    }

    /// 灵敏度边界（诚实声明，见任务「步骤 4」）：这条时间线要压住自激，
    /// Turbo 档自身占比必须 **> 12 个百分点**——#5 的整机 30% 距退出阈值 18% 的差。
    /// 低于这个值说明整机 30% 里确实有 ≥18 个点是外部贡献，那**应该**退出。
    #[test]
    fn self_excite_fix_sensitivity_boundary() {
        // 恰好 12.0：30.0 − 12.0 = 18.0，仍踩在退出阈值上 → 还会退一次
        let borderline = replay_self_excite(12.0, 4.0);
        let (bin, bout) = turbo_transitions(&borderline);
        println!(
            "[边界 self=12.0%] Turbo 进 {bin} / 出 {bout}:\n{:#?}",
            switch_trace(&borderline)
        );
        assert_eq!(
            bout, 1,
            "self 恰好 12% 时外部正好 18%，仍会退出一次（诚实边界）"
        );
        // 13.0：外部 17.0 < 18 → 不再退出
        let above = replay_self_excite(13.0, 4.0);
        assert_eq!(
            turbo_transitions(&above),
            (1, 0),
            "self 跨过 12% 后不应再被自己顶出 Turbo: {:?}",
            switch_trace(&above)
        );
    }

    /// 外部**真的**忙起来（例如用户开视频会议）：整机 40%、自身只占 2%、
    /// 空闲 600 s ⇒ 必须退出 Turbo。这条防的是「把自激修成永不退出」。
    #[test]
    fn external_busy_still_exits_turbo() {
        let mut m = Machine::new();
        let since = enter_turbo(&mut m);
        let mut busy = turbo_sample();
        busy.cpu_pct = 40.0;
        busy.self_cpu_pct = 2.0;
        busy.idle_secs = 600;
        // 驻留内：仍按「尖峰」拒绝一次（尖峰防护没被削弱）
        assert!(!m.step(&busy, None, since + TURBO_MIN_DWELL_MS - 1, 0));
        assert_eq!(m.level, Level::Turbo);
        // 满驻留：立即退出，让出资源
        assert!(m.step(&busy, None, since + TURBO_MIN_DWELL_MS, 0));
        assert_eq!(m.level, Level::Balanced, "外部 38% 必须退出 Turbo");
        assert_eq!(m.switches.back().unwrap().reason, "conservative_immediate");
        assert_eq!(m.turbo_since_ms, None);

        // 阈值边界：外部恰好 18% 也算「忙起来了」
        let mut m = Machine::new();
        let since = enter_turbo(&mut m);
        let mut edge = busy;
        edge.cpu_pct = 26.0;
        edge.self_cpu_pct = 8.0; // 外部 18.0
        assert!(m.step(&edge, None, since + TURBO_MIN_DWELL_MS, 0));
        assert_eq!(m.level, Level::Balanced);
    }

    /// 用户回来了（idle=0）：即使整机 CPU 全是自己占的（外部 0），也必须当轮退出。
    /// 「外部 CPU 很低」不能成为留恋 Turbo 的理由——Turbo 不限速要立刻收回。
    #[test]
    fn user_return_exits_turbo_even_when_all_cpu_is_ours() {
        let mut m = Machine::new();
        let since = enter_turbo(&mut m);
        let mut back = turbo_sample();
        back.cpu_pct = 24.0;
        back.self_cpu_pct = 24.0; // 外部 = 0
        back.idle_secs = 0;
        assert!(m.step(&back, None, since + 1_000, 0));
        assert_eq!(
            m.level,
            Level::Balanced,
            "idle=0 必须当轮退出，不受冷却/驻留影响"
        );
        assert_eq!(m.switches.back().unwrap().reason, "conservative_immediate");
    }

    /// 安全让路不吃自身扣减：整机 ≥90% / 真全屏仍然立即 Freeze，
    /// 即使这些百分比「全是自己的」（安全阈值始终看整机读数）。
    #[test]
    fn freeze_thresholds_ignore_self_deduction() {
        // 整机 95%、自报 90% ⇒ 外部 5%，仍然必须 Freeze（安全让路优先）
        let mut m = Machine::new();
        let since = enter_turbo(&mut m);
        let mut hot = turbo_sample();
        hot.cpu_pct = telemetry::CPU_FREEZE_PCT + 5.0;
        hot.self_cpu_pct = telemetry::CPU_FREEZE_PCT;
        assert!(m.step(&hot, None, since + 1_000, 0));
        assert_eq!(m.level, Level::Freeze, "CPU≥90 的 Freeze 不受自身扣减影响");
        assert_eq!(m.switches.back().unwrap().reason, "freeze_enter");

        // 真全屏：同上
        let mut m = Machine::new();
        let since = enter_turbo(&mut m);
        let (mut full, quns) = fullscreen_sample(3);
        full.self_cpu_pct = 20.0;
        assert!(m.step(&full, quns, since + 1_000, 0));
        assert_eq!(m.level, Level::Freeze);
    }

    // --- 真实时间线重放（2026-12-15 生产 qos.json，32 分钟 8 次切换） ---

    /// 生产实测的切换时间线：`(相对时刻 ms, cpu_pct, idle_secs)`。
    ///
    /// 原样抄录自 `%LOCALAPPDATA%\rust-seek\qos.json` 的 `switches`（相邻两次的
    /// `gap` 秒数换算成相对时刻）。1 Hz 重放：每段内 CPU/空闲保持该段起点的读数。
    const PROD_TIMELINE: [(u64, f32, u64); 8] = [
        (0, 4.1, 55_922),      // #0 balanced → turbo   eager_upgrade_5s
        (210_000, 9.2, 0),     // #1 turbo → balanced  conservative_immediate
        (315_000, 5.0, 65),    // #2 balanced → turbo   eager_upgrade_5s
        (545_000, 19.6, 294),  // #3 turbo → balanced  conservative_immediate
        (551_000, 5.7, 300),   // #4 balanced → turbo   ← 抖动（距 #3 只有 6 s）
        (1_718_000, 6.0, 0),   // #5 turbo → balanced  conservative_immediate
        (1_897_000, 15.8, 50), // #6 balanced → eco     self_io_overload
        (1_917_000, 27.9, 5),  // #7 eco → balanced     ← 抖动（距 #6 只有 20 s）
    ];

    /// 一次发布的写放大：`t = 1895 s` 起**单次** 512 MB 突发（只占一个 EWMA 采样点）。
    const PUBLISH_BURST_AT_MS: u64 = 1_895_000;
    const PUBLISH_BURST_BYTES: u64 = 512 * 1024 * 1024;

    /// 按生产时间线 1 Hz 重放，返回推进完的状态机。
    ///
    /// 两个参数就是两个逃生口：`cooldown_ms = 0` + `confirm_samples = 1` 复现
    /// v6.2.3 行为；默认值（60 s / 3）是修复后。
    fn replay_production_timeline(cooldown_ms: u64, confirm_samples: u32) -> Machine {
        let mut m = Machine::new();
        m.turbo_exit_cooldown_override_ms = Some(cooldown_ms);
        let mut meter = SelfIoMeter::new();
        meter.confirm_override = Some(confirm_samples);
        let end = PROD_TIMELINE[PROD_TIMELINE.len() - 1].0 + 120_000;
        let mut t = 0u64;
        while t <= end {
            let idx = PROD_TIMELINE.iter().rposition(|r| r.0 <= t).unwrap_or(0);
            let mut s = neutral();
            s.cpu_pct = PROD_TIMELINE[idx].1;
            s.idle_secs = PROD_TIMELINE[idx].2;
            s.sampled_mono_ms = t;
            let bytes = if t >= PUBLISH_BURST_AT_MS {
                PUBLISH_BURST_BYTES
            } else {
                0
            };
            m.self_io_overload = meter.observe(bytes, t);
            m.step(&s, None, t, t / 1_000);
            t += 1_000;
        }
        m
    }

    /// 抖动判据：≤60 s 内「同一对档位来回」（A→B 之后又 B→A）。
    fn short_round_trips(m: &Machine) -> Vec<String> {
        let sw = m.recent(SWITCH_RING);
        sw.windows(2)
            .filter(|w| {
                w[0].to == w[1].from
                    && w[1].to == w[0].from
                    && w[1].mono_ms.saturating_sub(w[0].mono_ms) <= 60_000
            })
            .map(|w| {
                format!(
                    "{}→{}→{}（间隔 {} ms）",
                    w[0].from,
                    w[0].to,
                    w[1].to,
                    w[1].mono_ms - w[0].mono_ms
                )
            })
            .collect()
    }

    fn switch_trace(m: &Machine) -> Vec<String> {
        m.recent(SWITCH_RING)
            .iter()
            .map(|r| format!("{}ms {}→{} {}", r.mono_ms, r.from, r.to, r.reason))
            .collect()
    }

    /// **最有说服力的那条**：把生产 32 分钟的 CPU/空闲时间线原样重放。
    ///
    /// - 修复前（冷却 0 / 确认 1 = v6.2.3）必须复现 `#3→#4` 与 `#6→#7` 两处抖动；
    /// - 修复后同一时间线**一次 ≤60 s 的档位往返都不许有**；
    /// - 同时证明不过度保守：`#0→#1`（idle=0 用户回来了）仍然当轮立即退出 Turbo。
    #[test]
    fn real_timeline_replay_removes_both_jitter_patterns() {
        // ---- 修复前 = v6.2.3（两个逃生口都关掉） ----
        let legacy = replay_production_timeline(0, 1);
        let legacy_trips = short_round_trips(&legacy);
        println!(
            "[修复前] 切换 {} 次:\n{:#?}",
            legacy.switches.len(),
            switch_trace(&legacy)
        );
        println!(
            "[修复前] ≤60 s 往返 {} 处: {:#?}",
            legacy_trips.len(),
            legacy_trips
        );
        assert_eq!(
            legacy.switches.len(),
            8,
            "重放必须复现生产时间线的 8 次切换: {:?}",
            switch_trace(&legacy)
        );
        assert!(
            legacy_trips.len() >= 2,
            "修复前必须复现 #3→#4 与 #6→#7 两处抖动: {legacy_trips:?}"
        );
        assert!(
            legacy_trips
                .iter()
                .any(|p| p.contains("turbo→balanced→turbo")),
            "缺 #3→#4（turbo 6 s 往返）: {legacy_trips:?}"
        );
        assert!(
            legacy_trips
                .iter()
                .any(|p| p.contains("balanced→eco→balanced")),
            "缺 #6→#7（eco 20 s 往返）: {legacy_trips:?}"
        );

        // ---- 修复后 = 默认值（冷却 60 s + 确认 3 个采样点） ----
        let fixed = replay_production_timeline(
            TURBO_EXIT_COOLDOWN_SECS * 1_000,
            SELF_IO_OVERLOAD_CONFIRM_SAMPLES,
        );
        let fixed_trips = short_round_trips(&fixed);
        println!(
            "[修复后] 切换 {} 次:\n{:#?}",
            fixed.switches.len(),
            switch_trace(&fixed)
        );
        println!("[修复后] ≤60 s 往返 {} 处", fixed_trips.len());
        assert!(
            fixed_trips.is_empty(),
            "修复后不许再有 ≤60 s 的档位往返: {fixed_trips:?}\n{:?}",
            switch_trace(&fixed)
        );
        // 真实切换次数下降（8 → 6）：两处抖动被合并掉，其它切换全部保留
        assert_eq!(
            fixed.switches.len() + 2,
            legacy.switches.len(),
            "修复后应只少掉那两次抖动: {:?}",
            switch_trace(&fixed)
        );

        // ---- 不过度保守：用户回来（idle=0）必须当轮立即退出 Turbo ----
        let back = fixed
            .switches
            .iter()
            .find(|r| r.mono_ms == 210_000)
            .unwrap_or_else(|| panic!("idle=0 那轮必须切档: {:?}", switch_trace(&fixed)));
        assert_eq!((back.from, back.to), (Level::Turbo, Level::Balanced));
        assert_eq!(
            back.reason, "conservative_immediate",
            "用户回来必须立即让路，不能被冷却/滞回拖住"
        );
    }

    // --- QUNS_BUSY 逃生阀 ---

    #[test]
    fn quns_busy_escape_valve() {
        // 本机形态：fullscreen 恒 true 来自 QUNS_BUSY，但用户已空闲 → 只到 Eco（不到 Freeze）
        let mut idle = neutral();
        idle.fullscreen = true;
        idle.idle_secs = 120;
        idle.cpu_pct = 20.0;
        assert_eq!(effective_level(&idle, Some(QUNS_BUSY)), Level::Eco);

        // 用户正在动（idle < 30 s）→ Freeze
        let mut active = idle;
        active.idle_secs = 5;
        assert_eq!(effective_level(&active, Some(QUNS_BUSY)), Level::Freeze);

        // 机器被压满（CPU > 50%）→ Freeze
        let mut busy = idle;
        busy.cpu_pct = 60.0;
        assert_eq!(effective_level(&busy, Some(QUNS_BUSY)), Level::Freeze);

        // 真全屏（D3D 3 / 演示 4）→ 无条件 Freeze
        assert_eq!(effective_level(&idle, Some(3)), Level::Freeze);
        assert_eq!(effective_level(&idle, Some(4)), Level::Freeze);

        // 无 QUNS 值但 fullscreen=true（注入/异常）→ 按真全屏 Freeze
        assert_eq!(effective_level(&idle, None), Level::Freeze);

        // fullscreen=false 时 QUNS_BUSY 不产生任何影响
        let mut quiet = neutral();
        quiet.idle_secs = 120;
        quiet.cpu_pct = 40.0;
        assert_eq!(effective_level(&quiet, Some(QUNS_BUSY)), Level::Balanced);

        // CPU 90（与 fullscreen 无关的高负载）仍是 Freeze
        let mut hot = neutral();
        hot.cpu_pct = 95.0;
        assert_eq!(effective_level(&hot, Some(QUNS_BUSY)), Level::Freeze);
    }

    #[test]
    fn quns_busy_valve_only_downgrades_freeze() {
        // QUNS_BUSY + 空闲：状态机从 Balanced 到 Eco 是「立即」而不是 Freeze
        let mut m = Machine::new();
        let mut s = neutral();
        s.fullscreen = true;
        s.idle_secs = 120;
        assert!(m.step(&s, Some(QUNS_BUSY), 0, 0));
        assert_eq!(m.level, Level::Eco);
        assert_eq!(m.switches.back().unwrap().reason, "conservative_immediate");

        // 同条件下 idle 短 → 真的 Freeze
        s.idle_secs = 5;
        assert!(m.step(&s, Some(QUNS_BUSY), 0, 0));
        assert_eq!(m.level, Level::Freeze);
        assert_eq!(m.switches.back().unwrap().reason, "freeze_enter");
    }

    // --- 30 分钟硬护栏 ---

    #[test]
    fn freeze_escape_after_30_minutes() {
        let mut m = Machine::new();
        let (full, quns) = fullscreen_sample(3);
        assert!(m.step(&full, quns, 1_000, 1_000));
        assert_eq!(m.level, Level::Freeze);
        // 差 1 ms 满 30 分钟：还在 Freeze
        assert!(!m.step(&full, quns, 1_000 + FREEZE_ESCAPE_MS - 1, 2_000));
        assert_eq!(m.level, Level::Freeze);
        // 满 30 分钟 → 强制 Escape 到 Eco
        let escaped_at = 1_000 + FREEZE_ESCAPE_MS;
        assert!(m.step(&full, quns, escaped_at, 3_000));
        assert_eq!(m.level, Level::Eco);
        assert_eq!(m.switches.back().unwrap().reason, "freeze_escape_30min");
        // 冷却期内：即使仍是真全屏也不许再进 Freeze
        assert!(!m.step(&full, quns, escaped_at + 1_000, 4_000));
        assert_eq!(m.level, Level::Eco);
        // 冷却结束 → 允许重新 Freeze（否则护栏等于把 Freeze 永久禁掉）
        assert!(m.step(&full, quns, escaped_at + FREEZE_HOLDOFF_MS + 1, 5_000));
        assert_eq!(m.level, Level::Freeze);
    }

    // --- 环形切换记录 ---

    #[test]
    fn switch_ring_keeps_last_32() {
        let mut m = Machine::new();
        let (full, quns) = fullscreen_sample(3);
        let quiet = neutral();
        let mut t = 0u64;
        // 每个周期：进 Freeze（立即）→ 等 10 s（候选 5 s + 最短驻留 10 s）退出
        for _ in 0..20 {
            assert!(m.step(&full, quns, t, t));
            t += 1_000;
            assert!(!m.step(&quiet, None, t, t));
            t += 9_000; // 到入场 +10 s：满驻留才允许退出
            assert!(m.step(&quiet, None, t, t));
            t += 1_000;
        }
        assert_eq!(m.switches.len(), SWITCH_RING);
        let recent = m.recent(8);
        assert_eq!(recent.len(), 8);
        assert!(
            recent.windows(2).all(|w| w[0].mono_ms <= w[1].mono_ms),
            "recent 必须是旧 → 新"
        );
        // 环形缓冲里第一条切换一定是「进 Freeze」
        assert_eq!(m.switches.front().unwrap().reason, "freeze_enter");
    }

    // --- 强制档位 / 档位标签 / 限速倍数 ---

    #[test]
    fn force_overrides_and_clears() {
        // 全局档位：与依赖 level() 的发布节奏用例互斥（否则并行时被清掉强制态）。
        let _g = FORCE_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        force(Some(Level::Freeze));
        assert_eq!(level(), Level::Freeze);
        assert_eq!(level_label(), "freeze");
        assert_eq!(tick(), Level::Freeze, "强制档下 tick 不得改变档位");
        force(None);
        // 恢复自动：下一次 tick 的结果应立刻成为对外档位（具体档位取决于真机状态）
        let auto = tick();
        assert_eq!(auto, level());
        assert!(["turbo", "balanced", "eco", "freeze"].contains(&level_label()));
    }

    #[test]
    fn pace_factor_is_monotonic() {
        assert_eq!(factor_for(Level::Turbo), 0, "Turbo 必须不限速");
        assert!(factor_for(Level::Balanced) > 0);
        assert!(factor_for(Level::Balanced) < factor_for(Level::Eco));
        assert!(factor_for(Level::Eco) < factor_for(Level::Freeze));
    }

    #[test]
    fn level_rank_roundtrip() {
        for level in [Level::Turbo, Level::Balanced, Level::Eco, Level::Freeze] {
            assert_eq!(level_from_rank(rank(level)), level);
        }
        assert_eq!(level_from_rank(0xFF), Level::Balanced, "非法值退默认档");
        assert_eq!(parse_level(" FREeze "), Some(Level::Freeze));
        assert_eq!(parse_level("nope"), None);
    }

    // --- 自身写 I/O 自省（M2 红线：自身 I/O 压力 EWMA） ---

    /// 过载判据：EWMA 连续 >3 s 超 2 MB/s 才降档，停写后能自行解除。
    #[test]
    fn self_io_meter_needs_3s_sustained_overload() {
        const MB: u64 = 1024 * 1024;
        let mut meter = SelfIoMeter::new();
        // 第一次采样只建基准：不判过载（和 CPU 首次采样同理）
        assert!(!meter.observe(0, 0));
        assert!(!meter.observe(3 * MB, 1_000), "刚超标一个采样点不算过载");
        assert!(meter.ewma_bps() > SELF_IO_OVERLOAD_BPS);
        assert!(!meter.observe(6 * MB, 3_999), "2.999 s 还不够 3 s");
        assert!(meter.observe(9 * MB, 4_000), "连续超标满 3 s 必须判过载");
        assert!(meter.overloaded());
        // 停写 → EWMA 衰减到阈值以下即自动解除（否则会永久卡在降档）
        let mut t = 4_000;
        assert!(
            (0..20).any(|_| {
                t += 1_000;
                !meter.observe(9 * MB, t)
            }),
            "停写后必须能自行解除过载（EWMA 衰减）"
        );
        // 采样源不可用：清掉计时，按「不过载」处理，绝不误降档
        meter.observe(9 * MB, t + 500);
        meter.clear_overload();
        assert!(!meter.overloaded());
    }

    /// 过载 → Balanced 必须被压到 Eco 并记 self_io_overload；绝不因此进 Freeze。
    #[test]
    fn self_io_overload_downgrades_to_eco_and_records_reason() {
        let s = neutral();
        let mut m = Machine::new();
        m.self_io_overload = true;
        assert!(m.step(&s, None, 1_000, 1_700_000_000));
        assert_eq!(m.level, Level::Eco, "自身写 I/O 过载必须把 Balanced 压到 Eco");
        assert_eq!(m.switches.back().unwrap().reason, "self_io_overload");
        // Turbo 同样被压到 Eco（写放大时不该继续全速扫盘），仍不进 Freeze
        let mut turbo = neutral();
        turbo.idle_secs = 120;
        turbo.cpu_pct = 5.0;
        assert_eq!(effective_level(&turbo, None), Level::Turbo);
        let mut m = Machine::new();
        m.level = Level::Turbo;
        m.self_io_overload = true;
        assert!(m.step(&turbo, None, 1_000, 0));
        assert_eq!(m.level, Level::Eco);
        // 已是 Freeze：过载不改变档位
        let mut m = Machine::new();
        m.level = Level::Freeze;
        m.freeze_since_ms = Some(0);
        m.self_io_overload = true;
        assert!(!m.step(&s, None, 1_000, 0));
        assert_eq!(m.level, Level::Freeze);
        // 过载解除后按既有滞回（候选 5 s）恢复 Balanced
        let mut m = Machine::new();
        m.level = Level::Eco;
        assert!(!m.step(&s, None, 0, 0));
        assert!(m.step(&s, None, 5_000, 0));
        assert_eq!(m.level, Level::Balanced);
        assert_eq!(m.switches.back().unwrap().reason, "eager_upgrade_5s");
    }

    /// 抖动 2（现场 `#6`→`#7`）：**单次**大突发（512 MB 占一个采样点）不再降档。
    ///
    /// 旧行为（`RUST_SEEK_QOS_SELF_IO_CONFIRM=1`）在同一份数据上 3 s 持续一到就判
    /// 过载 —— 那正是「一次发布 ⇒ 进 Eco 20 秒后自己再出来」的来源。
    #[test]
    fn self_io_single_burst_no_longer_overloads() {
        const MB: u64 = 1024 * 1024;
        // 1 s 一个采样点：t=0 静默，t=1000 突发 512 MB（= 512 MB/s），之后停写。
        // 停写后 EWMA 要 ~15 个采样点才衰减回阈值以下，正是它把旧判据撑住的。
        //
        // 修复后（默认 3 个采样点确认）：单点尖峰永远凑不满 → 不降档
        let mut fixed = SelfIoMeter::new();
        assert!(!fixed.observe(0, 0), "首次采样只建基准");
        assert!(
            !fixed.observe(512 * MB, 1_000),
            "单个采样点不算过载（3 s 持续还没到）"
        );
        assert!(
            fixed.ewma_bps() > SELF_IO_OVERLOAD_BPS,
            "尖峰确实把 EWMA 顶过阈值（旧判据挡不住的就是这里）"
        );
        // 停写后 EWMA 仍在阈值之上挂很久，但原始速率已经回到 0 → 确认永远凑不满
        for i in 2..25u64 {
            assert!(
                !fixed.observe(512 * MB, i * 1_000),
                "停写后的衰减尾巴不得判过载: i={i} ewma={}",
                fixed.ewma_bps()
            );
        }

        // 逃生口 RUST_SEEK_QOS_SELF_IO_CONFIRM=1 = 旧行为：3 s 持续一到就降档
        let mut legacy = SelfIoMeter::new();
        legacy.confirm_override = Some(1);
        let mut legacy_at = None;
        for i in 0..25u64 {
            let bytes = if i >= 1 { 512 * MB } else { 0 };
            if legacy.observe(bytes, i * 1_000) {
                legacy_at.get_or_insert(i * 1_000);
            }
        }
        assert_eq!(
            legacy_at,
            Some(4_000),
            "旧行为下 3 s 持续一到就判过载（这是要修的抖动）"
        );
    }

    /// 加确认 ≠ 「永不降档」：**持续**写放大（每秒 8 MB）必须仍然进 Eco。
    #[test]
    fn self_io_sustained_write_still_overloads() {
        const MB: u64 = 1024 * 1024;
        let mut meter = SelfIoMeter::new();
        let mut overloaded_at = None;
        for i in 0..10u64 {
            if meter.observe(i * 8 * MB, i * 1_000) {
                overloaded_at.get_or_insert(i * 1_000);
            }
        }
        let at = overloaded_at.expect("持续写放大必须判过载（否则真过载时永远进不了 Eco）");
        assert!(at <= 4_000, "确认窗口不该超过 ~3 个采样点，实测 {at} ms");
        // 接到状态机上：Balanced → Eco，reason 仍是 self_io_overload
        let mut m = Machine::new();
        m.self_io_overload = true;
        assert!(m.step(&neutral(), None, at, 0));
        assert_eq!(m.level, Level::Eco, "持续超载必须仍能进 Eco");
        assert_eq!(m.switches.back().unwrap().reason, "self_io_overload");
    }

    /// 确认采样数的解析：默认 3，`1` = 关掉，越界/非数字回退默认（不 panic）。
    #[test]
    fn self_io_confirm_samples_parsing() {
        assert_eq!(
            SELF_IO_OVERLOAD_CONFIRM_SAMPLES, 3,
            "默认确认必须是 3 个采样点"
        );
        assert_eq!(parse_self_io_confirm_samples(None), 3, "未设置 = 默认");
        assert_eq!(
            parse_self_io_confirm_samples(Some("1")),
            1,
            "1 = 关掉加确认（旧行为）"
        );
        assert_eq!(parse_self_io_confirm_samples(Some(" 5 ")), 5);
        assert_eq!(
            parse_self_io_confirm_samples(Some("100")),
            SELF_IO_CONFIRM_SAMPLES_MAX
        );
        for bad in ["0", "101", "-3", "abc", ""] {
            assert_eq!(
                parse_self_io_confirm_samples(Some(bad)),
                3,
                "非法值必须回退默认: {bad}"
            );
        }
        // 真实 env 读取路径：只验证「不 panic 且落在合法区间」，不动 env（并行会污染）
        assert!((1..=SELF_IO_CONFIRM_SAMPLES_MAX).contains(&self_io_confirm_samples()));
    }

    // --- qos.json 契约 ---

    #[test]
    fn snapshot_json_contract() {
        // 读全局档位：与 force / 发布节奏用例互斥，避免「tick 后、快照前被别人改档」。
        let _g = FORCE_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let reported = tick(); // 真实采样一次
        let text = snapshot_json();
        let v: serde_json::Value = serde_json::from_str(&text)
            .unwrap_or_else(|e| panic!("qos.json 必须是合法 JSON: {e}: {text}"));
        for key in [
            "level",
            "cpu_pct",
            "self_cpu_pct",
            "mem_avail_pct",
            "on_ac_power",
            "battery_pct",
            "idle_secs",
            "fullscreen",
            "quns_state",
            "sampled_unix",
            "switches",
            "self_io_bps",
            "self_io_overloaded",
        ] {
            assert!(v.get(key).is_some(), "缺字段 {key}: {text}");
        }
        assert_eq!(v["level"], reported.as_str());
        assert!(v["switches"].is_array(), "{text}");
        assert!(v["sampled_unix"].as_u64().unwrap_or(0) > 0, "{text}");
        if let Some(q) = v["quns_state"].as_i64() {
            assert!((-1..=8).contains(&q), "quns 值异常: {text}");
        }
    }

    #[test]
    fn switch_record_json_is_parseable() {
        let (full, quns) = fullscreen_sample(3);
        let mut m = Machine::new();
        m.step(&full, quns, 42, 1_700_000_000);
        let rec = m.switches.back().copied().unwrap();
        let text = rec.to_json();
        let v: serde_json::Value = serde_json::from_str(&text)
            .unwrap_or_else(|e| panic!("切换记录 JSON 非法: {e}: {text}"));
        assert_eq!(v["from"], "balanced");
        assert_eq!(v["to"], "freeze");
        assert_eq!(v["reason"], "freeze_enter");
        assert_eq!(v["quns_state"], 3);
        assert_eq!(v["unix"], 1_700_000_000u64);
    }

    // --- 既有线程级行为（保留） ---

    #[test]
    fn background_threads_never_returns_zero() {
        assert!(background_threads(0) >= 1);
        assert!(background_threads(1) >= 1);
    }

    #[test]
    fn background_threads_caps_on_windows() {
        let n = background_threads(1024);
        #[cfg(windows)]
        assert!((1..=64).contains(&n));
        assert!(n >= 1);
    }

    /// 实机校验：后台档必须真的把线程的 CPU 优先级压到最低。
    /// （I/O 优先级由 THREAD_MODE_BACKGROUND_BEGIN 一并降到 Very Low，未单独断言。）
    #[cfg(windows)]
    #[test]
    fn background_really_lowers_thread_priority() {
        let prio = std::thread::spawn(|| {
            use windows_sys::Win32::System::Threading::{
                GetCurrentThread, GetThreadPriority, THREAD_PRIORITY_LOWEST,
            };
            let before = unsafe { GetThreadPriority(GetCurrentThread()) };
            set_background();
            let after = unsafe { GetThreadPriority(GetCurrentThread()) };
            (before, after, THREAD_PRIORITY_LOWEST)
        })
        .join()
        .unwrap();
        let (before, after, lowest) = prio;
        assert!(before > lowest, "普通线程本应是普通优先级，实测 {before}");
        assert!(
            after <= lowest,
            "后台档没有降优先级：before={before} after={after} lowest={lowest}"
        );
    }

    #[test]
    fn level_transitions_are_monotonic() {
        std::thread::spawn(|| {
            assert!(!is_background());
            set_polite();
            assert!(!is_background());
            set_background();
            assert!(is_background());
        })
        .join()
        .unwrap();
    }

    // ---------- 建库期主动限速（第 18 轮） ----------

    /// 守卫：进入即置位、Drop 复位；嵌套时内层结束不得撤掉外层限速。
    #[test]
    fn build_phase_guard_sets_and_restores() {
        let _g = BUILD_PHASE_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        set_build_phase(false);
        assert!(!is_build_phase());
        assert!(!is_build_paced(), "没进建库期时不能报告限速生效");
        {
            let _outer = enter_build_phase();
            assert!(is_build_phase(), "进入建库期必须置位");
            assert_eq!(is_build_paced(), build_pace_enabled(), "生效判定 = 开关 && 建库期");
            {
                let _inner = enter_build_phase();
                assert!(is_build_phase());
            }
            assert!(is_build_phase(), "内层守卫结束不得提前撤掉外层限速");
        }
        assert!(!is_build_phase(), "守卫 Drop 必须复位 BUILD_PHASE");
    }

    /// panic 展开同样复位（RAII；建库线程 panic 不能把限速永久留在进程里）。
    #[test]
    fn build_phase_guard_restores_on_panic_unwind() {
        let _g = BUILD_PHASE_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        set_build_phase(false);
        let boom = std::panic::catch_unwind(|| {
            let _guard = enter_build_phase();
            assert!(is_build_phase(), "panic 前必须已经在建库期");
            panic!("模拟建库期 panic");
        });
        assert!(boom.is_err(), "用例本身要真的 panic 才能验证展开路径");
        assert!(!is_build_phase(), "panic 展开也必须复位 BUILD_PHASE");
    }

    /// 回退开关解析：只有 0/false/off（大小写不敏感）关；未设置默认开。
    #[test]
    fn build_pace_switch_parsing() {
        assert!(parse_build_pace_switch(None), "未设置 = 开（默认限速）");
        for off in ["0", "false", "off", " OFF ", "False"] {
            assert!(!parse_build_pace_switch(Some(off)), "必须关闭: {off}");
        }
        for on in ["1", "true", "on", "yes", ""] {
            assert!(parse_build_pace_switch(Some(on)), "不该关闭: {on}");
        }
    }

    /// 线程上限：默认 2，1..=16 生效，非法/越界回退默认。
    #[test]
    fn build_threads_cap_parsing() {
        assert_eq!(BUILD_THREADS_DEFAULT, 2);
        assert_eq!(parse_build_threads(None), 2, "默认必须是 2 条");
        assert_eq!(parse_build_threads(Some(" 1 ")), 1);
        assert_eq!(parse_build_threads(Some("16")), 16);
        for bad in ["0", "17", "999", "-1", "abc", ""] {
            assert_eq!(parse_build_threads(Some(bad)), 2, "非法值必须回退默认: {bad}");
        }
        assert!(
            BUILD_THREADS_RANGE.contains(&build_threads_cap()),
            "生效值必须在 1..=16: {}",
            build_threads_cap()
        );
    }

    /// 倍数下限：默认 2，>=1 生效，0/负数/非法回退默认。
    #[test]
    fn build_pace_factor_parsing() {
        assert_eq!(BUILD_PACE_FACTOR_DEFAULT, 2);
        assert_eq!(parse_build_pace_factor(None), 2, "默认必须是 2（30k → 15k dirs/s）");
        assert_eq!(parse_build_pace_factor(Some("1")), 1);
        assert_eq!(parse_build_pace_factor(Some(" 7 ")), 7);
        for bad in ["0", "-2", "x", ""] {
            assert_eq!(parse_build_pace_factor(Some(bad)), 2, "非法值必须回退默认: {bad}");
        }
        assert!(build_pace_factor() >= 1, "生效值必须 >= 1");
    }

    /// 建库期线程封顶：32 核（desired 远大于上限）与 1 核都成立；
    /// 非建库期 / 回退开关下完全不封顶，复位后恢复原值。
    #[test]
    fn build_phase_caps_threads_only_while_building() {
        let _g = BUILD_PHASE_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        set_build_phase(false);
        let baseline = background_threads(32); // 32 核默认 8
        let base_huge = background_threads(1024);
        assert!(baseline >= 1 && baseline <= 1024);

        let cap = build_threads_cap();
        let guard = enter_build_phase();
        let capped = background_threads(32);
        let one = background_threads(1);
        let huge = background_threads(1024);
        drop(guard);
        let restored = background_threads(32);
        let restored_huge = background_threads(1024);

        if build_pace_enabled() {
            assert_eq!(capped, 32.min(cap), "建库期必须压到 RUST_SEEK_BUILD_THREADS（默认 2）");
            assert_eq!(huge, cap, "核数再多也不超过建库期上限");
            assert_eq!(one, 1, "1 核不会被抬到建库期上限");
            if cap < baseline {
                assert!(capped < baseline, "建库期必须比后台档更紧：{capped} vs {baseline}");
            }
        } else {
            assert_eq!(capped, baseline, "RUST_SEEK_BUILD_PACE=0 必须回到旧行为（线程不变）");
            assert_eq!(huge, base_huge, "回退开关下不受建库期上限约束");
            assert_eq!(one, 1);
        }
        assert_eq!(restored, baseline, "复位后线程数必须恢复原值");
        assert_eq!(restored_huge, base_huge, "复位后核数上限也必须恢复");
    }

    /// 建库期倍数 = max(档位倍数, RUST_SEEK_BUILD_PACE_FACTOR)：四档都要成立。
    #[test]
    fn build_pace_factor_is_max_of_level_and_build_floor() {
        // Turbo 0 → 2、Balanced 1 → 2、Eco 10 → 10、Freeze 100 → 100
        for (level, expected) in [
            (Level::Turbo, 2u32),
            (Level::Balanced, 2),
            (Level::Eco, 10),
            (Level::Freeze, 100),
        ] {
            let base = factor_for(level);
            assert_eq!(elevate_for_build(base, 2, true, true), expected, "{level:?}");
            assert_eq!(
                elevate_for_build(base, 2, false, true),
                base,
                "回退开关必须不改倍数（{level:?}）"
            );
            assert_eq!(
                elevate_for_build(base, 2, true, false),
                base,
                "非建库期必须不改倍数（{level:?}）"
            );
        }
        // 倍数下限可配（>=1）：只抬不降
        assert_eq!(elevate_for_build(0, 5, true, true), 5);
        assert_eq!(elevate_for_build(10, 5, true, true), 10);
        assert_eq!(elevate_for_build(0, 1, true, true), 1, "下限 1 = 只保证 Turbo 不乱限速");
    }

    /// 生效倍数接进全局态：建库期被抬高、复位后回到档位倍数；
    /// 回退开关关闭时建库期倍数不变。（与 force 用例互斥：先 FORCE 后 BUILD。）
    #[test]
    fn effective_pace_factor_follows_build_phase() {
        let _fg = FORCE_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let _bg = BUILD_PHASE_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        set_build_phase(false);
        force(Some(Level::Balanced));
        let base = effective_pace_factor();
        assert_eq!(base, pace_factor(), "非建库期生效倍数必须等于档位倍数");
        assert_eq!(base, 1, "Balanced 基础倍数必须是 1");

        let guard = enter_build_phase();
        let paced = effective_pace_factor();
        drop(guard);
        let restored = effective_pace_factor();
        force(None);

        if build_pace_enabled() {
            assert_eq!(
                paced,
                build_pace_factor().max(1),
                "建库期倍数必须至少 RUST_SEEK_BUILD_PACE_FACTOR"
            );
            assert!(paced >= 2, "默认必须抬到 2（30k → 15k dirs/s）");
            assert!(paced > base, "建库期必须真的比档位更慢");
        } else {
            assert_eq!(paced, base, "RUST_SEEK_BUILD_PACE=0 时倍数不得改变");
        }
        assert_eq!(restored, base, "复位后倍数必须恢复");
    }
}
