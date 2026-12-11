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

/// 自身写 I/O 的 EWMA 平滑系数（0.3 ≈ 3 个采样点收敛，单次突发不致降档）。
pub const SELF_IO_EWMA_ALPHA: f64 = 0.3;
/// 自身写 I/O 过载阈值：2 MB/s（M2 红线：自身 I/O 压力要进 EWMA 并参与降档）。
pub const SELF_IO_OVERLOAD_BPS: f64 = 2.0 * 1024.0 * 1024.0;
/// 过载要**持续**这么久才降档（防一次突发抖动）。
pub const SELF_IO_SUSTAIN_MS: u64 = 3_000;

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
    pub fn to_json(&self) -> String {
        format!(
            concat!(
                "{{\"unix\":{},\"mono_ms\":{},\"from\":\"{}\",\"to\":\"{}\",",
                "\"reason\":\"{}\",\"cpu_pct\":{:.1},\"mem_avail_pct\":{:.1},",
                "\"idle_secs\":{},\"fullscreen\":{},\"quns_state\":{}}}"
            ),
            self.unix,
            self.mono_ms,
            self.from.as_str(),
            self.to.as_str(),
            self.reason,
            self.sample.cpu_pct,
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
const NO_SAMPLE: SystemSample = SystemSample {
    cpu_pct: 0.0,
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

/// Turbo 退出的**纯判定**（表驱动单测用）：返回 `true` 表示「本轮继续留在 Turbo」。
///
/// 规则（双阈值迟滞 + 最短驻留，方向与 Freeze 的入口/驻留防护相反）：
/// - 目标为 Freeze（真全屏 / CPU≥90）：安全让路优先，永不 hold；
/// - 仅因 CPU 回到迟滞带内（`enter <= cpu < exit`，且接电 + 空闲仍达标）得到的
///   Balanced：留在 Turbo——带内「既不进也不出」；
/// - 因 CPU 上升（`cpu >= exit`，或 CPU 直接顶到 Eco 的 `>= 70%`）得到的
///   Balanced/Eco：进入 Turbo 未满 [`TURBO_MIN_DWELL_SECS`] 时留在 Turbo；
/// - 其它原因（用户结束空闲、电池、内存、QUNS 假全屏、自身写 I/O 过载）：
///   立即降档，不受驻留限制。
fn turbo_should_hold(
    sample: &SystemSample,
    target: Level,
    enter_pct: f32,
    exit_pct: f32,
    turbo_since_ms: Option<u64>,
    now_ms: u64,
) -> bool {
    // 安全让路优先：真全屏 / CPU≥90 的 Freeze 立即生效。
    if target == Level::Freeze {
        return false;
    }
    // 「晋升条件全部满足，只差 CPU 不够闲」——只有这种样本才能把降档归因到 CPU。
    let idle_and_ac = sample.on_ac_power && sample.idle_secs >= telemetry::IDLE_TURBO_MIN_SECS;
    // 1) 迟滞带：CPU 只是回到 enter..exit 之间，并没有真的忙起来 → 不退出。
    if target == Level::Balanced
        && idle_and_ac
        && sample.cpu_pct >= enter_pct
        && sample.cpu_pct < exit_pct
    {
        return true;
    }
    // 2) CPU 确实上升：未满最短驻留 → 先留在 Turbo（拒绝这一次尖峰）。
    let cpu_rise_exit = (target == Level::Balanced && idle_and_ac && sample.cpu_pct >= exit_pct)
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
            let (enter_pct, exit_pct) = telemetry::turbo_thresholds();
            if turbo_should_hold(
                sample,
                target,
                enter_pct,
                exit_pct,
                self.turbo_since_ms,
                now_ms,
            ) {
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
    /// 是否已判定过载（连续超标 ≥ SELF_IO_SUSTAIN_MS）
    overloaded: bool,
}

impl SelfIoMeter {
    pub const fn new() -> Self {
        Self {
            last_bytes: None,
            last_ms: None,
            ewma_bps: 0.0,
            over_since_ms: None,
            overloaded: false,
        }
    }

    /// 喂一次累计写字节数 + 单调毫秒，返回此刻是否判过载。
    /// 第一次调用只建基准（无速率可算）返回 false；dt=0 不更新速率。
    pub fn observe(&mut self, write_bytes_total: u64, now_ms: u64) -> bool {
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
            }
        }
        self.last_bytes = Some(write_bytes_total);
        self.last_ms = Some(now_ms);
        if self.ewma_bps > SELF_IO_OVERLOAD_BPS {
            match self.over_since_ms {
                Some(since) => {
                    self.overloaded = now_ms.saturating_sub(since) >= SELF_IO_SUSTAIN_MS
                }
                None => {
                    self.over_since_ms = Some(now_ms);
                    self.overloaded = false;
                }
            }
        } else {
            // 回落到阈值以下立即解除，不残留「曾经超标」
            self.over_since_ms = None;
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
/// 字段：level, cpu_pct, mem_avail_pct, on_ac_power, battery_pct, idle_secs,
/// fullscreen, quns_state, sampled_unix, switches（最近 SNAPSHOT_SWITCHES 条，旧 → 新）。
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
            "{{\"level\":\"{}\",\"cpu_pct\":{:.1},\"mem_avail_pct\":{:.1},",
            "\"on_ac_power\":{},\"battery_pct\":{},\"idle_secs\":{},\"fullscreen\":{},",
            "\"quns_state\":{},\"sampled_unix\":{},\"switches\":[{}],",
            "\"self_io_bps\":{:.0},\"self_io_overloaded\":{}}}"
        ),
        st.level.as_str(),
        s.cpu_pct,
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
    fn neutral() -> SystemSample {
        SystemSample {
            cpu_pct: 0.0,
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
    #[test]
    fn turbo_should_hold_table() {
        let enter = telemetry::CPU_TURBO_ENTER_BELOW_PCT;
        let exit = telemetry::CPU_TURBO_EXIT_ABOVE_PCT;
        // (cpu_pct, idle_secs, target, turbo_since_ms, now_ms, 期望 hold)
        let cases: [(f32, u64, Level, Option<u64>, u64, bool); 8] = [
            (12.0, 120, Level::Balanced, Some(0), 60_000, true), // 带内：留
            (19.0, 120, Level::Balanced, Some(0), 1_000, true),  // CPU 升 + 驻留未满
            (
                19.0,
                120,
                Level::Balanced,
                Some(0),
                TURBO_MIN_DWELL_MS,
                false, // 满驻留：走
            ),
            (19.0, 0, Level::Balanced, Some(0), 1_000, false), // 用户活动：立即走
            (19.0, 120, Level::Freeze, Some(0), 1_000, false), // 安全让路：不走留
            (72.0, 120, Level::Eco, Some(0), 1_000, true),    // CPU 顶到 Eco：驻留内留
            (72.0, 120, Level::Eco, Some(0), TURBO_MIN_DWELL_MS, false),
            (5.0, 120, Level::Eco, Some(0), 1_000, false), // 内存/电池等非 CPU 原因：立即走
        ];
        for (cpu, idle, target, since, now, expected) in cases {
            let mut s = turbo_sample();
            s.cpu_pct = cpu;
            s.idle_secs = idle;
            assert_eq!(
                turbo_should_hold(&s, target, enter, exit, since, now),
                expected,
                "cpu={cpu} idle={idle} target={target:?} now={now}"
            );
        }
        // 没有驻留起点（强制档残留）：宁可退出，不把 Turbo 卡死
        let mut s = turbo_sample();
        s.cpu_pct = 19.0;
        assert!(!turbo_should_hold(&s, Level::Balanced, enter, exit, None, 1_000));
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
