//! 系统遥测采样器（M2 · T2.1）。
//!
//! 每 1–2 秒采一次「整机状态」，给 T2.2 的四档状态机（Turbo/Balanced/Eco/Freeze）
//! 提供输入：CPU 利用率、可用内存占比、供电状态、电池、用户空闲时长、全屏场景。
//!
//! 设计约束（见 docs/optimization/M2-adaptive-qos.md）：
//! - **零新依赖**：只用 `windows-sys` 里已有的 Win32 API；非 Windows 返回默认值。
//! - **绝不 panic**：任何系统调用失败都降级为默认值（fail-safe 到「不降档」）。
//! - **零分配、不睡眠**：单次采样只做几次系统调用（目标 < 50 µs），不循环、
//!   不 sleep、不建线程——节奏由调用方（T2.2 的采样线程）控制。
//! - CPU 首次采样没有基准，返回 0（而不是瞎猜）；同一进程第二次起才有意义。
//! - 采样只读：不碰索引、不落盘、不申请租约。
//!
//! ## 全屏判定为什么要交叉校验（2026-12-09 实测）
//!
//! 本机 `SHQueryUserNotificationState` **恒返回 `QUNS_BUSY(2)`**：机器空闲 5 小时、
//! 前台只是普通 Chrome 窗口（`20,20,1300,920` / 显示器 `0,0,2560,1440`）时也照样返回 2。
//! 只看 QUNS 值会把「用户正常写代码」折叠成 `fullscreen = true`，进而让 qos 状态机
//! 在 Eco↔Freeze 之间每 6 秒翻转。因此 `fullscreen` 只用 QUNS 做**第一道**信号：
//! - `QUNS_RUNNING_D3D_FULL_SCREEN(3)` / `QUNS_PRESENTATION_MODE(4)` 是真信号，直接认定；
//! - `QUNS_BUSY(2)` 必须再由前台窗口几何**交叉校验**（窗口矩形覆盖它所在监视器的
//!   `rcMonitor`，且不是 `Progman`/`WorkerW`/`Shell_TrayWnd` 这类 shell 窗口，
//!   也不是普通最大化窗口）才认定为全屏；
//! - 其余值、以及任何取不到几何信息的失败路径，一律 fail-safe 到「不是全屏」。
//!
//! 实测对照：真 borderless 全屏窗口（`0,0,2560,1440`）⇒ QUNS 仍是 2 但几何覆盖 → 判全屏；
//! 普通最大化窗口（`-8,-8,2568,1400`，`IsZoomed=1`）⇒ 不覆盖显示器 → 不判全屏。
//!
//! 本模块只做「采样 + 纯函数分类」，**不接线**到索引/刷新行为（那是 T2.2 的活）。

use std::sync::Mutex;
use std::sync::OnceLock;
use std::time::Instant;

/// CPU 累计时间（Windows `GetSystemTimes` 的 100 ns tick；非 Windows 不采样，
/// 该类型仍保留给纯函数单测用）。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct CpuTimes {
    /// 空闲累计（Windows 口径里它**已经含在** `kernel` 内）
    pub idle: u64,
    /// 内核态累计（含 idle）
    pub kernel: u64,
    /// 用户态累计
    pub user: u64,
}

/// 由两次 `GetSystemTimes` 采样算全系统 CPU 利用率（0–100，纯函数，可单测）。
///
/// `kernel` 已包含 `idle`，所以总时间增量 = `kernel` 增量 + `user` 增量，
/// **不能**再加一次 `idle`；忙时间 = 总增量 − `idle` 增量。
/// 两次采样间隔为 0（同一时刻）时返回 0，不做除零。
pub fn cpu_pct_delta(prev: &CpuTimes, cur: &CpuTimes) -> f32 {
    let idle = cur.idle.saturating_sub(prev.idle);
    let kernel = cur.kernel.saturating_sub(prev.kernel);
    let user = cur.user.saturating_sub(prev.user);
    let total = kernel.saturating_add(user);
    if total == 0 {
        return 0.0;
    }
    // idle 增量不可能大于总增量；防御性截断，避免异常输入算出负数/超 100
    let busy = total.saturating_sub(idle);
    let pct = (busy as f64 * 100.0) / total as f64;
    pct.clamp(0.0, 100.0) as f32
}

/// 两次 `GetSystemTimes` 采样之间的**总时间增量**（kernel+user，100 ns tick）。
///
/// 这个量就是「墙钟 × 逻辑核数」的机器口径：`GetSystemTimes` 的 `kernel` 已含 idle，
/// 且是**所有处理器累加**的，所以它既是整机 CPU 的分母，也是「自身占整机」的分母。
/// 用同一个分母，`cpu_pct - self_cpu_pct` 才是自洽的减法（两套不同分母相减会失真）。
pub fn cpu_total_delta(prev: &CpuTimes, cur: &CpuTimes) -> u64 {
    cur.kernel
        .saturating_sub(prev.kernel)
        .saturating_add(cur.user.saturating_sub(prev.user))
}

/// 进程**自身** CPU 累计时间（Windows `GetProcessTimes` 的 100 ns tick）。
///
/// 与 [`CpuTimes`] 的口径差异：这里的 `kernel` **不含** idle（没有「进程空闲时间」
/// 这种量），所以自身忙时间就是 `kernel + user`。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ProcCpuTimes {
    /// 内核态累计（不含 idle）
    pub kernel: u64,
    /// 用户态累计
    pub user: u64,
    /// 采样时刻（进程内单调毫秒），只用于诊断/差分追溯，不参与占比计算
    pub mono_ms: u64,
}

impl ProcCpuTimes {
    /// 自身累计 CPU 时间（kernel + user，100 ns tick）。
    pub fn busy_ticks(&self) -> u64 {
        self.kernel.saturating_add(self.user)
    }
}

/// 纯函数：自身 CPU 时间增量 ÷ 整机总时间增量 → 自身占整机百分比（0–100）。
///
/// 等价于「进程 user+kernel 差分 ÷ 墙钟 ÷ 核数 × 100」：`GetSystemTimes` 的总增量
/// 就是墙钟 × 逻辑核数（见 [`cpu_total_delta`]），解析解相同，但直接复用整机 CPU
/// 的**同一个分母**，不会因为两套独立计时口径引入系统偏差。
///
/// 边界：分母为 0（同一时刻两次采样 / 首次采样）或增量倒退（API 异常）一律返回 0.0
/// —— **0 表示「不扣减」**，恰好退化成没有自身 CPU 这个概念时的旧行为，绝不 panic、
/// 也绝不因为测不到就误判成「外部很忙」或「外部很闲」。
pub fn self_cpu_pct_from_ticks(prev: &ProcCpuTimes, cur: &ProcCpuTimes, total_ticks: u64) -> f32 {
    if total_ticks == 0 {
        return 0.0;
    }
    let busy = cur.busy_ticks().saturating_sub(prev.busy_ticks());
    if busy == 0 {
        return 0.0;
    }
    let pct = (busy as f64 * 100.0) / total_ticks as f64;
    pct.clamp(0.0, 100.0) as f32
}

/// 逻辑核数（首次调用缓存；取不到按 1 处理——只用于纯文档/诊断口径，不参与判定）。
pub fn cpu_cores() -> u32 {
    static CORES: OnceLock<u32> = OnceLock::new();
    *CORES.get_or_init(|| {
        std::thread::available_parallelism()
            .map(|n| n.get() as u32)
            .unwrap_or(1)
            .max(1)
    })
}

// ---------- 分类阈值（集中在这里，T2.2 调参只改常量） ----------

/// Freeze：CPU 利用率达到这个百分比（`>=`）。
pub const CPU_FREEZE_PCT: f32 = 90.0;
/// Eco：CPU 利用率达到这个百分比（`>=`）。
pub const CPU_ECO_PCT: f32 = 70.0;
/// Turbo **进入**阈值：从 Balanced 晋升 Turbo 要求 CPU 低于这个百分比（`<`）。
///
/// 现场证据（2026-12-11，`docs/optimization/M6-deployed-staleness.md` §5.3）：
/// `CPU_TURBO_BELOW_PCT = 15` 是单点阈值、无迟滞，`qos.json` 的 `switches` 实测
/// 每分钟翻转数次（14.3% 进、15.4% 出、13.0% 再进）。而在场机器的整机 CPU 由
/// 第三方进程主导，本进程并不产生这些读数，于是档位在阈值附近抖动——Turbo 的
/// `pace_factor=0`（后台巡盘完全不限速）意味着每抖一次就松一次限速。
///
/// 因此与 [`CPU_TURBO_EXIT_ABOVE_PCT`] 组成迟滞带 `[10%, 18%)`：带内**既不进也不出**。
pub const CPU_TURBO_ENTER_BELOW_PCT: f32 = 10.0;
/// Turbo **退出**阈值：已处于 Turbo 时，CPU 达到这个百分比（`>=`）才算真的忙起来。
///
/// 必须严格大于进入阈值（由 [`resolve_turbo_thresholds`] 强制）；相等或倒挂会
/// 把迟滞带缩回单点、抖动照旧，故按配置错误处理（回退默认，不 panic）。
pub const CPU_TURBO_EXIT_ABOVE_PCT: f32 = 18.0;
/// 旧单阈值常量（**已废弃**）：只表达「晋升」一侧，语义等同
/// [`CPU_TURBO_ENTER_BELOW_PCT`]，仅为兼容历史引用而保留。
///
/// 新代码不要再用它——单点阈值正是要修掉的抖动来源，退出侧请用
/// [`CPU_TURBO_EXIT_ABOVE_PCT`]。
#[deprecated(
    note = "改用 CPU_TURBO_ENTER_BELOW_PCT / CPU_TURBO_EXIT_ABOVE_PCT 的双阈值迟滞"
)]
pub const CPU_TURBO_BELOW_PCT: f32 = CPU_TURBO_ENTER_BELOW_PCT;
/// Eco：可用物理内存占比低于这个百分比（`<`）。
pub const MEM_ECO_BELOW_PCT: f32 = 10.0;
/// Eco：电池供电且电量不高于这个百分比（`<=`）。
pub const BATTERY_ECO_MAX_PCT: u8 = 30;
/// Turbo：距上次用户输入不短于这个秒数（`>=`）。
pub const IDLE_TURBO_MIN_SECS: u64 = 60;

// ---------- Turbo 双阈值的 env 覆盖 ----------

/// 覆盖 Turbo 进入阈值的环境变量（百分比，如 `12`）。
pub const ENV_TURBO_ENTER_PCT: &str = "RUST_SEEK_QOS_TURBO_ENTER_PCT";
/// 覆盖 Turbo 退出阈值的环境变量（百分比，如 `20`）。
pub const ENV_TURBO_EXIT_PCT: &str = "RUST_SEEK_QOS_TURBO_EXIT_PCT";

/// 阈值合法区间：有限值且严格落在 `(0, 100)` 内。
fn is_valid_pct(v: f32) -> bool {
    v.is_finite() && v > 0.0 && v < 100.0
}

/// 纯函数：校验并规整一对 Turbo 阈值（可表驱动单测，不读 env）。
///
/// - 任一侧缺失/非法（NaN / ∞ / `<= 0` / `>= 100`）→ 该侧回退默认值；
/// - **强制 `enter < exit`**：规整后仍不满足（配错或相等）就两侧整体回退默认，
///   绝不 panic，也绝不把迟滞带缩成单点。
pub fn resolve_turbo_thresholds(enter: Option<f32>, exit: Option<f32>) -> (f32, f32) {
    let enter = enter
        .filter(|v| is_valid_pct(*v))
        .unwrap_or(CPU_TURBO_ENTER_BELOW_PCT);
    let exit = exit
        .filter(|v| is_valid_pct(*v))
        .unwrap_or(CPU_TURBO_EXIT_ABOVE_PCT);
    if enter < exit {
        (enter, exit)
    } else {
        (CPU_TURBO_ENTER_BELOW_PCT, CPU_TURBO_EXIT_ABOVE_PCT)
    }
}

/// 从 env 读一个百分比；缺失/解析失败返回 None（交给 resolve 回退默认）。
fn env_pct(name: &str) -> Option<f32> {
    std::env::var(name).ok()?.trim().parse::<f32>().ok()
}

/// 当前生效的 Turbo 双阈值 `(enter_below_pct, exit_above_pct)`，保证 `enter < exit`。
///
/// 首次调用读一次 env（[`ENV_TURBO_ENTER_PCT`] / [`ENV_TURBO_EXIT_PCT`]），之后缓存；
/// 非法/倒挂配置回退默认（见 [`resolve_turbo_thresholds`]），不会 panic。
pub fn turbo_thresholds() -> (f32, f32) {
    static RESOLVED: OnceLock<(f32, f32)> = OnceLock::new();
    *RESOLVED.get_or_init(|| {
        resolve_turbo_thresholds(env_pct(ENV_TURBO_ENTER_PCT), env_pct(ENV_TURBO_EXIT_PCT))
    })
}

// ---------- `SHQueryUserNotificationState` 的原始值（`QUERY_USER_NOTIFICATION_STATE`） ----------
//
// 只列出判定用得到的几个；数值定义按 Windows SDK（与 `qos::QUNS_BUSY` 同值同义）。
// 不直接用 `windows_sys` 的常量，是为了让纯函数 `is_real_fullscreen` 在非 Windows
// 构建下也能编译/单测（那些常量只出现在 `#[cfg(windows)]` 的 win 模块里）。

/// 系统忙（本机恒返回它，**单独出现不代表全屏**）。
const QUNS_BUSY: i32 = 2;
/// 正在跑 D3D 全屏应用——真信号。
const QUNS_RUNNING_D3D_FULL_SCREEN: i32 = 3;
/// 演示模式（PROJECT / 复制屏幕）——真信号。
const QUNS_PRESENTATION_MODE: i32 = 4;

/// 四档工作模式。T2.2 的状态机在此基础上加滞回/驻留，本模块只做瞬时分类。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Level {
    Turbo,
    Balanced,
    Eco,
    Freeze,
}

impl Level {
    /// CLI/JSON 用的稳定小写字符串。
    pub fn as_str(self) -> &'static str {
        match self {
            Level::Turbo => "turbo",
            Level::Balanced => "balanced",
            Level::Eco => "eco",
            Level::Freeze => "freeze",
        }
    }
}

impl std::fmt::Display for Level {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// 一次采样得到的整机状态快照（`Copy`，无堆分配）。
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct SystemSample {
    /// 全系统 CPU 利用率 0–100（首次采样无基准时为 0）
    pub cpu_pct: f32,
    /// **本进程自身** CPU 占整机的百分比 0–100（与 [`cpu_pct`](Self::cpu_pct) 同一口径、
    /// 同一分母，因此 `cpu_pct - self_cpu_pct` 就是「外部进程占用」）。
    ///
    /// 为什么要这个字段（2026-12-15 生产 `qos.json` 实测）：Turbo 档 `pace_factor = 0`
    /// 意味着后台巡盘/维护**完全不限速**，于是「进 Turbo → 自身把整机抬到 18~30% →
    /// 按整机 CPU 判「忙起来了」→ 退出 Turbo → 自身降速 → 整机回落 → 冷却到期再进」
    /// 构成自激极限环。把自家贡献从判据里扣掉，才能让「外部是否真的忙」成为唯一依据。
    ///
    /// 取不到时恒为 **0.0**（保守：0 表示「不扣减」，行为退化成没有这个字段的旧实现）。
    pub self_cpu_pct: f32,
    /// 可用物理内存占比 0–100（取不到时 100，避免误判成内存紧张）
    pub mem_avail_pct: f32,
    /// 是否接交流电（取不到时按 true，避免误判成电池供电而降档）
    pub on_ac_power: bool,
    /// 电池剩余百分比；无电池或读数未知为 None
    pub battery_pct: Option<u8>,
    /// 距上次用户输入秒数（取不到时 0）
    pub idle_secs: u64,
    /// 是否**真的**在全屏（D3D 全屏 / 演示模式，或 `QUNS_BUSY` + 前台窗口铺满监视器）；
    /// 取不到时 / 交叉校验失败时为 false（宁可少退让，不误判演示模式）
    pub fullscreen: bool,
    /// 采样时刻（进程内单调毫秒，仅供差分，不是墙钟）
    pub sampled_mono_ms: u64,
}

impl SystemSample {
    /// 单行 JSON（字段名与结构体同名；额外带一个派生字段 `level`）。
    pub fn to_json(&self) -> String {
        format!(
            concat!(
                "{{\"cpu_pct\":{:.1},\"self_cpu_pct\":{:.1},\"mem_avail_pct\":{:.1},",
                "\"on_ac_power\":{},\"battery_pct\":{},\"idle_secs\":{},\"fullscreen\":{},",
                "\"sampled_mono_ms\":{},\"level\":\"{}\"}}"
            ),
            self.cpu_pct,
            self.self_cpu_pct,
            self.mem_avail_pct,
            self.on_ac_power,
            match self.battery_pct {
                Some(b) => b.to_string(),
                None => "null".to_string(),
            },
            self.idle_secs,
            self.fullscreen,
            self.sampled_mono_ms,
            level_for(self).as_str(),
        )
    }

    /// `key: value` 逐行（CLI 不带 `--json` 时的输出）。
    pub fn to_lines(&self) -> String {
        format!(
            concat!(
                "cpu_pct: {:.1}\nself_cpu_pct: {:.1}\nmem_avail_pct: {:.1}\non_ac_power: {}\n",
                "battery_pct: {}\nidle_secs: {}\nfullscreen: {}\n",
                "sampled_mono_ms: {}\nlevel: {}"
            ),
            self.cpu_pct,
            self.self_cpu_pct,
            self.mem_avail_pct,
            self.on_ac_power,
            match self.battery_pct {
                Some(b) => b.to_string(),
                None => "null".to_string(),
            },
            self.idle_secs,
            self.fullscreen,
            self.sampled_mono_ms,
            level_for(self),
        )
    }
}

/// 纯判定：把 QUNS 原始值与前台窗口的几何事实**交叉校验**成「用户是否真在看全屏内容」。
///
/// 这是本模块唯一决定 `SystemSample::fullscreen` 语义的判定，抽成纯函数是为了能对
/// 真值表单测（现场值受机器状态影响，不能拿来当断言）。
///
/// - `QUNS_RUNNING_D3D_FULL_SCREEN(3)` / `QUNS_PRESENTATION_MODE(4)`：系统给出的真信号，
///   直接认定（不看几何，也不看窗口类名——全屏游戏/PPT 放映本身就该退让）；
/// - `QUNS_BUSY(2)`：本机恒返回，**不再单独**构成全屏。只有前台窗口矩形确实覆盖它
///   所在监视器的整个 `rcMonitor`（含任务栏区域，即真全屏而非最大化）**且**该窗口不是
///   shell/桌面窗口时才算；
/// - 其余值（含 1/5/6/7 与异常值）：一律 false。
///
/// 失败/信息不足一律 false（fail-safe：宁可少退让，不把用户正常工作误判成演示模式）。
fn is_real_fullscreen(quns_state: i32, fg_covers_monitor: bool, fg_is_shell: bool) -> bool {
    match quns_state {
        QUNS_RUNNING_D3D_FULL_SCREEN | QUNS_PRESENTATION_MODE => true,
        QUNS_BUSY => fg_covers_monitor && !fg_is_shell,
        _ => false,
    }
}

/// 瞬时分类（纯函数）：优先级 Freeze > Eco > Turbo > Balanced。
///
/// - Freeze：真的在全屏（D3D/演示/几何校验过的 QUNS_BUSY），或 CPU `>= 90%`
/// - Eco：电池供电且剩余 `<= 30%`，或 CPU `>= 70%`，或可用内存 `< 10%`
/// - Turbo：接电 + 空闲 `>= 60 s` + CPU `< 进入阈值`（默认 10%，env 可覆盖）
/// - 其余 Balanced
///
/// 注意这是**无滞回**的瞬时判定；「退出 Turbo 要 CPU 回到退出阈值以上」这类
/// 迟滞由 T2.2 的 `qos::Machine` 负责（它同时读 [`turbo_thresholds`]）。
pub fn level_for(s: &SystemSample) -> Level {
    // 1) Freeze：用户正在全屏游戏/演示，或机器已经压满
    if s.fullscreen || s.cpu_pct >= CPU_FREEZE_PCT {
        return Level::Freeze;
    }
    // 2) Eco：电池快没电，或 CPU/内存已经吃紧
    if !s.on_ac_power && s.battery_pct.map_or(false, |b| b <= BATTERY_ECO_MAX_PCT) {
        return Level::Eco;
    }
    if s.cpu_pct >= CPU_ECO_PCT {
        return Level::Eco;
    }
    if s.mem_avail_pct < MEM_ECO_BELOW_PCT {
        return Level::Eco;
    }
    // 3) Turbo：插电 + 用户长时间没动 + CPU 闲着
    if s.on_ac_power
        && s.idle_secs >= IDLE_TURBO_MIN_SECS
        && s.cpu_pct < turbo_thresholds().0
    {
        return Level::Turbo;
    }
    // 4) 默认
    Level::Balanced
}

/// 上一次 CPU 累计时间（进程内全局）。首次采样没有基准，返回 CPU 0。
static LAST_CPU: Mutex<Option<CpuTimes>> = Mutex::new(None);

/// 上一次「自身 CPU 累计时间」（进程内全局）。首次采样没有基准，返回 0。
static LAST_PROC_CPU: Mutex<Option<ProcCpuTimes>> = Mutex::new(None);

/// 采样一次。任何系统调用失败都会降级成默认值，绝不 panic。
///
/// 采样成本：约 7 次系统调用，无分配、无睡眠、无锁竞争（除 CPU 差分的两把短锁）；
/// 目标 < 50 µs/次。CPU 字段依赖上一次采样，同一进程里**第二次起**才有意义
/// （`idle`/`kernel`/`user` 累计时间的差分），`self_cpu_pct` 同理。
pub fn sample() -> SystemSample {
    let sampled_mono_ms = monotonic_ms();
    // (整机 CPU, 整机总时间增量): 后者是 self_cpu_pct 的分母，必须与 cpu_pct 同源。
    let (cpu_pct, system_total_ticks) = match win::cpu_times() {
        Some(cur) => update_cpu(cur),
        None => (0.0, 0),
    };
    // 取不到内存信息时按 100% 可用处理：宁可少降档，也不误判成内存紧张
    let mem_avail_pct = win::mem_avail_pct().unwrap_or(100.0);
    // 取不到电源信息时按「接电、无电池」处理，原因同上
    let (on_ac_power, battery_pct) = win::power().unwrap_or((true, None));
    let idle_secs = win::idle_secs().unwrap_or(0);
    let fullscreen = win::fullscreen();
    let self_cpu_pct = match win::process_cpu_times() {
        // 整机分母不可用（首次采样 / GetSystemTimes 失败）时**不扣减**：此时 cpu_pct
        // 本身也必然是 0，若还给出非零 self 就会算出「外部 = 0」而把 Turbo 卡住。
        Some(cur) if system_total_ticks > 0 => update_self_cpu(cur, system_total_ticks),
        Some(cur) => {
            // 只更新基准（避免下一轮用太旧的差分），本轮按「不扣减」上报
            *LAST_PROC_CPU.lock().unwrap_or_else(|e| e.into_inner()) = Some(cur);
            0.0
        }
        None => 0.0,
    };
    SystemSample {
        cpu_pct,
        self_cpu_pct,
        mem_avail_pct,
        on_ac_power,
        battery_pct,
        idle_secs,
        fullscreen,
        sampled_mono_ms,
    }
}

/// 带 CPU 采样的阻塞版本：先取基准、等 `window_ms`、再取一次，返回带**真实**
/// CPU 利用率的样本。给「短命 CLI 进程」用——进程刚启动时 `sample()` 没有上一次
/// 基准，`cpu_pct` 必然是 0，那样 `--telemetry` 就失去了可机测性。
///
/// 长驻进程仍应直接用 `sample()`（每秒调用一次自然就有差分），不要走这个阻塞版。
pub fn sample_over(window_ms: u64) -> SystemSample {
    let _ = sample(); // 建立基准（同时把其它字段先填一遍，失败也不影响）
    std::thread::sleep(std::time::Duration::from_millis(window_ms.max(50)));
    sample()
}

/// 原始 `SHQueryUserNotificationState` 值（QUNS_* 数值）；非 Windows 或调用失败返回 None。
///
/// `sample()` 的 `fullscreen` 是从这个值 **加上前台窗口几何交叉校验** 得到的：
/// `QUNS_RUNNING_D3D_FULL_SCREEN(3)` / `QUNS_PRESENTATION_MODE(4)` 折叠成 true，
/// 而 `QUNS_BUSY(2)`（本机环境恒返回它，不代表真全屏）只有前台窗口真的铺满监视器
/// 时才折叠成 true。T2.2 的状态机需要区分这条路径，所以这里单独暴露原始值；
/// 判定逻辑见 `is_real_fullscreen`。
pub fn notification_state() -> Option<i32> {
    win::notification_state()
}

/// 本进程**累计**写盘字节数（Windows `GetProcessIoCounters().WriteTransferCount`）。
///
/// 给「自身写放大」自省用（M2 红线：自身 I/O 压力要进 EWMA，而不是只看整机）。
/// 注意返回的是累计值，调用方必须按时间做差分；非 Windows 或调用失败返回 None，
/// 调用方应保持原档（不因为「测不到」而误降档）。
pub fn process_write_bytes() -> Option<u64> {
    win::process_write_bytes()
}

// ---------- 元数据旁路落盘节流 ----------
//
// 现场证据（2026-12-01）：`%LOCALAPPDATA%\rust-seek\` 下 qos.json / stats.json 被
// GUI 的采样线程以 1 Hz 重写，一天里叠加成 journal 写放大。这两个文件只是给
// 验收脚本/排障读的**旁路**，稳态下没有 1 Hz 的新信息价值：读侧本来就应走内存
// （`qos::level()` / `index::stats()`），不依赖文件新鲜度。
//
// 本模块只提供**判定**、不碰文件：真正的写入点是 GUI 的
// `main.rs::publish_state_snapshot()`；把 `state_persist_due(now_ms)` 挂在写入之前，
// 就能把这三个文件降到一个间隔最多一次。时钟由调用方注入，便于单测。

/// 元数据旁路的落盘最小间隔：60 s（红线：稳态 ≤ 1 次/60 s）。
pub const STATE_PERSIST_MIN_INTERVAL_MS: u64 = 60_000;

/// 可注入时钟的落盘节流器（纯逻辑：不持文件句柄、不做 I/O，不自己取时钟）。
#[derive(Debug)]
pub struct PersistThrottle {
    min_interval_ms: u64,
    last_persist_ms: Option<u64>,
}

impl PersistThrottle {
    /// `min_interval_ms = 0` 表示每次都放行。
    pub const fn new(min_interval_ms: u64) -> Self {
        Self {
            min_interval_ms,
            last_persist_ms: None,
        }
    }

    /// 现在该不该落盘？放行时**记录本次时刻**（调用方随即写盘）。
    ///
    /// 时间轴回退（`now < last`）也放行一次：宁可多写一次，也不要因为时钟异常
    /// 把状态文件永久锁死在「再也不落盘」。
    pub fn due(&mut self, now_ms: u64) -> bool {
        let due = match self.last_persist_ms {
            None => true,
            Some(last) if now_ms < last => true,
            Some(last) => now_ms - last >= self.min_interval_ms,
        };
        if due {
            self.last_persist_ms = Some(now_ms);
        }
        due
    }

    /// 上次放行的时刻（从未放行过为 None）。
    pub fn last_persist_ms(&self) -> Option<u64> {
        self.last_persist_ms
    }

    /// 复位：下一次调用必放行（落盘失败后调用方可立刻重试）。
    pub fn reset(&mut self) {
        self.last_persist_ms = None;
    }
}

/// 全局落盘节流器（本进程一份；GUI 采样线程 1 Hz 调用 `state_persist_due`）。
static STATE_PERSIST: Mutex<PersistThrottle> =
    Mutex::new(PersistThrottle::new(STATE_PERSIST_MIN_INTERVAL_MS));

/// 元数据旁路（qos.json / stats.json）现在是否该落盘。
///
/// `now_ms` 由调用方给（任意单调毫秒，例如 `sample().sampled_mono_ms`）——本模块
/// 不自己取时钟，单测才能注入。「只更新内存、不落盘」由调用方在返回 false 时完成，
/// 本函数本身零副作用（除记录放行时刻）。
pub fn state_persist_due(now_ms: u64) -> bool {
    STATE_PERSIST
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .due(now_ms)
}

/// 更新进程内 CPU 基准并返回 `(本次利用率, 本次整机总时间增量)`。锁中毒不 panic：
/// 取回内部值继续用（遥测不该因为别的线程 panic 一次就永久失效）。
fn update_cpu(cur: CpuTimes) -> (f32, u64) {
    let mut slot = LAST_CPU.lock().unwrap_or_else(|e| e.into_inner());
    let (pct, total) = match slot.as_ref() {
        Some(prev) => (cpu_pct_delta(prev, &cur), cpu_total_delta(prev, &cur)),
        None => (0.0, 0),
    };
    *slot = Some(cur);
    (pct, total)
}

/// 更新「自身 CPU」基准并返回本次自身占整机百分比（0–100）。
///
/// `total_ticks` 必须是与 `cpu_pct` 同源的整机总时间增量（见 [`cpu_total_delta`]）；
/// 调用方保证它 > 0。锁中毒同样不 panic。
fn update_self_cpu(cur: ProcCpuTimes, total_ticks: u64) -> f32 {
    let mut slot = LAST_PROC_CPU.lock().unwrap_or_else(|e| e.into_inner());
    let pct = match slot.as_ref() {
        Some(prev) => self_cpu_pct_from_ticks(prev, &cur, total_ticks),
        None => 0.0,
    };
    *slot = Some(cur);
    pct
}

/// 进程内单调毫秒（`Instant` 保证不回绕；以首次调用为 0 点）。
///
/// 公开它是为了给「元数据旁路落盘节流」这类**只关心间隔**的调用方一个统一时间轴
/// （`state_persist_due(monotonic_ms())`），避免各处自建基准导致节流判断不一致。
pub fn monotonic_ms() -> u64 {
    static BASE: std::sync::OnceLock<Instant> = std::sync::OnceLock::new();
    BASE.get_or_init(Instant::now).elapsed().as_millis() as u64
}

// ---------- Windows 实现 ----------

#[cfg(windows)]
mod win {
    use super::{
        is_real_fullscreen, monotonic_ms, CpuTimes, ProcCpuTimes, QUNS_BUSY,
        QUNS_PRESENTATION_MODE, QUNS_RUNNING_D3D_FULL_SCREEN,
    };
    use windows_sys::Win32::Foundation::{BOOL, FILETIME, HWND, RECT};
    use windows_sys::Win32::System::Power::{GetSystemPowerStatus, SYSTEM_POWER_STATUS};
    use windows_sys::Win32::System::SystemInformation::{
        GetTickCount, GlobalMemoryStatusEx, MEMORYSTATUSEX,
    };
    use windows_sys::Win32::System::Threading::{
        GetCurrentProcess, GetProcessIoCounters, GetProcessTimes, GetSystemTimes, IO_COUNTERS,
    };
    use windows_sys::Win32::UI::Input::KeyboardAndMouse::{GetLastInputInfo, LASTINPUTINFO};
    use windows_sys::Win32::UI::Shell::{SHQueryUserNotificationState, QUERY_USER_NOTIFICATION_STATE};
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        GetClassNameW, GetForegroundWindow, GetWindowRect, IsWindowVisible, IsZoomed,
    };

    /// `SYSTEM_POWER_STATUS::BatteryLifePercent` 的「未知」哨兵值
    const BATTERY_PCT_UNKNOWN: u8 = 255;
    /// `SYSTEM_POWER_STATUS::ACLineStatus` = 255：状态未知
    const AC_LINE_UNKNOWN: u8 = 255;
    /// `MonitorFromWindow` 的兜底标志：取最近的监视器（不可靠输入也不返回 NULL 以外的东西）
    const MONITOR_DEFAULTTONEAREST: u32 = 2;
    /// 类名长度上限（Win32 类名最长 256，这里取 64 足够覆盖 shell 类名）
    const WINDOW_CLASS_MAX: usize = 64;

    /// `MONITORINFO`（Win32 `MONITORINFO`：cbSize + rcMonitor + rcWork + dwFlags）。
    #[repr(C)]
    struct MonitorInfo {
        cb_size: u32,
        rc_monitor: RECT,
        rc_work: RECT,
        dw_flags: u32,
    }

    // `MonitorFromWindow` / `GetMonitorInfoW` 在 `windows-sys` 里属于 `Win32_Graphics_Gdi`
    // feature（本 crate 未启用，且本切片不允许改 Cargo.toml）。这里是纯 user32 导出，
    // 按 Win32 ABI 直接声明，做法与 `src/integration.rs` 的「免额外依赖」声明一致。
    extern "system" {
        fn MonitorFromWindow(hwnd: HWND, flags: u32) -> *mut core::ffi::c_void;
        fn GetMonitorInfoW(hmonitor: *mut core::ffi::c_void, lpmi: *mut MonitorInfo) -> BOOL;
    }

    /// `RECT` 的 POD 零值（避免对 `windows_sys` 结构体用 `mem::zeroed` 的 unsafe）。
    const ZERO_RECT: RECT = RECT {
        left: 0,
        top: 0,
        right: 0,
        bottom: 0,
    };

    #[inline]
    fn filetime_to_u64(ft: FILETIME) -> u64 {
        ((ft.dwHighDateTime as u64) << 32) | ft.dwLowDateTime as u64
    }

    /// `GetSystemTimes` 累计时间；失败返回 None（调用方保留 CPU 0）。
    pub(super) fn cpu_times() -> Option<CpuTimes> {
        let mut idle = FILETIME {
            dwLowDateTime: 0,
            dwHighDateTime: 0,
        };
        let mut kernel = idle;
        let mut user = idle;
        // SAFETY: 三个出参都是本地栈上、长度正确的 FILETIME。
        let ok = unsafe { GetSystemTimes(&mut idle, &mut kernel, &mut user) };
        if ok == 0 {
            return None;
        }
        Some(CpuTimes {
            idle: filetime_to_u64(idle),
            kernel: filetime_to_u64(kernel),
            user: filetime_to_u64(user),
        })
    }

    /// 可用物理内存占比；失败返回 None（调用方按 100% 可用处理）。
    pub(super) fn mem_avail_pct() -> Option<f32> {
        // SAFETY: MEMORYSTATUSEX 是 POD；先清零再填 dwLength，结构体约定如此。
        let mut m: MEMORYSTATUSEX = unsafe { std::mem::zeroed() };
        m.dwLength = std::mem::size_of::<MEMORYSTATUSEX>() as u32;
        // SAFETY: 出参指向正确大小的本地结构体，dwLength 已按约定填好。
        let ok = unsafe { GlobalMemoryStatusEx(&mut m) };
        if ok == 0 || m.ullTotalPhys == 0 {
            return None;
        }
        let pct = (m.ullAvailPhys as f64 * 100.0) / m.ullTotalPhys as f64;
        Some(pct.clamp(0.0, 100.0) as f32)
    }

    /// `(是否接交流电, 电池剩余)`；失败返回 None（调用方按接电、无电池处理）。
    pub(super) fn power() -> Option<(bool, Option<u8>)> {
        // SAFETY: 出参是本地 POD 结构体，长度正确。
        let mut st: SYSTEM_POWER_STATUS = unsafe { std::mem::zeroed() };
        let ok = unsafe { GetSystemPowerStatus(&mut st) };
        if ok == 0 {
            return None;
        }
        // ACLineStatus: 0=电池, 1=交流电, 255=未知；未知按接电处理（少降档）
        let on_ac = st.ACLineStatus != 0;
        let battery = if st.BatteryLifePercent == BATTERY_PCT_UNKNOWN {
            None
        } else {
            Some(st.BatteryLifePercent.min(100))
        };
        Some((on_ac || st.ACLineStatus == AC_LINE_UNKNOWN, battery))
    }

    /// 距上次用户输入秒数；失败返回 None（调用方按 0 处理）。
    pub(super) fn idle_secs() -> Option<u64> {
        let mut lii = LASTINPUTINFO {
            cbSize: std::mem::size_of::<LASTINPUTINFO>() as u32,
            dwTime: 0,
        };
        // SAFETY: 出参指向正确大小、cbSize 已填的本地结构体。
        let ok = unsafe { GetLastInputInfo(&mut lii) };
        if ok == 0 {
            return None;
        }
        // SAFETY: GetTickCount 无副作用，返回自开机以来的毫秒数。
        let now = unsafe { GetTickCount() };
        // GetTickCount 是 32 位、约 49.7 天回绕一次：wrapping_sub 得到正确增量
        let idle_ms = now.wrapping_sub(lii.dwTime);
        Some((idle_ms / 1000) as u64)
    }

    /// 原始 QUNS 值；API 失败返回 None（调用方按「非全屏」处理）。
    ///
    /// 与 fullscreen() 同源：后者就是把这个值折叠成 2/3/4 → true。
    pub(super) fn notification_state() -> Option<i32> {
        let mut state: QUERY_USER_NOTIFICATION_STATE = 0;
        // SAFETY: 出参指向本地 i32（该类型就是 i32）。
        let hr = unsafe { SHQueryUserNotificationState(&mut state) };
        if hr < 0 {
            None
        } else {
            Some(state)
        }
    }

    /// 进程自身累计写字节数（`GetProcessIoCounters`）；失败返回 None。
    pub(super) fn process_write_bytes() -> Option<u64> {
        // SAFETY: IO_COUNTERS 是 POD；出参是本地栈结构，GetCurrentProcess() 返回的
        // 伪句柄恒有效且无需关闭。
        let mut counters: IO_COUNTERS = unsafe { std::mem::zeroed() };
        let ok = unsafe { GetProcessIoCounters(GetCurrentProcess(), &mut counters) };
        if ok == 0 {
            None
        } else {
            Some(counters.WriteTransferCount)
        }
    }

    /// 进程自身累计 CPU 时间（`GetProcessTimes` 的 kernel+user）；失败返回 None。
    ///
    /// 给「自家维护把自己踢出 Turbo」这个自激极限环用（见 `SystemSample::self_cpu_pct`）。
    /// `GetProcessTimes` 给的是**绝对 CPU 时间**（100 ns tick），与睿频/降频无关——
    /// 这正是它适合做占比、而不适合用墙钟反推的原因。返回的是累计值，调用方必须差分。
    pub(super) fn process_cpu_times() -> Option<ProcCpuTimes> {
        let zero = FILETIME {
            dwLowDateTime: 0,
            dwHighDateTime: 0,
        };
        let mut creation = zero;
        let mut exit = zero;
        let mut kernel = zero;
        let mut user = zero;
        // SAFETY: 四个出参都是本地栈上、长度正确的 FILETIME；
        // GetCurrentProcess() 返回的伪句柄恒有效，无需关闭。
        let ok = unsafe {
            GetProcessTimes(
                GetCurrentProcess(),
                &mut creation,
                &mut exit,
                &mut kernel,
                &mut user,
            )
        };
        if ok == 0 {
            return None;
        }
        Some(ProcCpuTimes {
            kernel: filetime_to_u64(kernel),
            user: filetime_to_u64(user),
            mono_ms: monotonic_ms(),
        })
    }

    /// 前台窗口的几何事实：`(是否铺满所在监视器, 是否 shell/桌面窗口)`。
    ///
    /// 返回 `None` = 取不到可信信息（无前台窗口 / 窗口不可见 / 任一 API 失败）。
    /// 调用方必须按「不是全屏」处理（fail-safe）。
    ///
    /// 「铺满」指窗口矩形**覆盖监视器的整个 `rcMonitor`**（含任务栏区域）——真全屏窗口
    /// 才是这个形状；普通最大化窗口只到 `rcWork`（任务栏之上），还要额外用 `IsZoomed`
    /// 排除「任务栏自动隐藏时最大化窗口也会铺满」的情况。
    pub(super) fn foreground_covers_monitor() -> Option<(bool, bool)> {
        // SAFETY: 无参调用，返回当前前台窗口句柄（可能为 NULL，下面立即检查）。
        let hwnd = unsafe { GetForegroundWindow() };
        if hwnd.is_null() {
            return None;
        }
        // 不可见（最小化/隐藏/桌面切换中）的窗口不构成「用户在看全屏内容」。
        // SAFETY: hwnd 是刚取到的前台窗口句柄，只读查询。
        if unsafe { IsWindowVisible(hwnd) } == 0 {
            return None;
        }

        // shell/桌面窗口不算全屏：Progman/WorkerW 是桌面（它本来就铺满整个屏幕），
        // Shell_TrayWnd/Shell_SecondaryTrayWnd 是任务栏。
        let mut class_buf = [0u16; WINDOW_CLASS_MAX];
        // SAFETY: 缓冲区长度已按 u16 元素个数传入；API 至多写 nmaxcount-1 个字符。
        let class_len =
            unsafe { GetClassNameW(hwnd, class_buf.as_mut_ptr(), WINDOW_CLASS_MAX as i32) };
        let class_name = if class_len > 0 {
            let len = (class_len as usize).min(WINDOW_CLASS_MAX - 1);
            String::from_utf16_lossy(&class_buf[..len])
        } else {
            String::new()
        };
        let is_shell = matches!(
            class_name.as_str(),
            "Progman" | "WorkerW" | "Shell_TrayWnd" | "Shell_SecondaryTrayWnd"
        );

        // 普通最大化窗口：任务栏未隐藏时它只覆盖 rcWork（本来就不会被判成覆盖 rcMonitor），
        // 但任务栏自动隐藏时它会铺满整个 rcMonitor，所以这里显式排除。
        // SAFETY: 只读查询窗口状态。
        if unsafe { IsZoomed(hwnd) } != 0 {
            return Some((false, is_shell));
        }

        // 窗口矩形（物理像素；本进程由 eframe/winit 声明为 per-monitor DPI aware，
        // 与 GetMonitorInfoW 的物理像素口径一致）。
        let mut rect = ZERO_RECT;
        // SAFETY: 出参是本地栈上的正确大小 RECT。
        if unsafe { GetWindowRect(hwnd, &mut rect) } == 0 {
            return None;
        }
        // SAFETY: hwnd/标志合法；返回该窗口最近/所在的监视器句柄（可能为 NULL）。
        let hmon = unsafe { MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST) };
        if hmon.is_null() {
            return None;
        }
        let mut mi = MonitorInfo {
            cb_size: std::mem::size_of::<MonitorInfo>() as u32,
            rc_monitor: ZERO_RECT,
            rc_work: ZERO_RECT,
            dw_flags: 0,
        };
        // SAFETY: cb_size 已按 Win32 约定填好，出参指向正确大小的本地结构体。
        if unsafe { GetMonitorInfoW(hmon, &mut mi) } == 0 {
            return None;
        }
        // 覆盖判定：窗口矩形包含监视器的整个 rcMonitor（允许越界，真全屏常见 ±8px 边框）。
        let covers = rect.left <= mi.rc_monitor.left
            && rect.top <= mi.rc_monitor.top
            && rect.right >= mi.rc_monitor.right
            && rect.bottom >= mi.rc_monitor.bottom;
        Some((covers, is_shell))
    }

    /// 是否真的处于全屏（D3D 全屏 / 演示模式 / 几何校验通过的 QUNS_BUSY）。
    ///
    /// 现场证据（2026-12-09）：本机 QUNS 恒为 2，前台只是普通 Chrome 窗口
    /// （`20,20,1300,920` vs 显示器 `0,0,2560,1440`）时也返回 2 —— 只看 QUNS 会
    /// 把正常工作误判成演示模式。因此 2 必须由前台窗口几何交叉校验；任何失败
    /// （含 `SHQueryUserNotificationState` 调用失败）一律 false（不误降档）。
    pub(super) fn fullscreen() -> bool {
        let Some(state) = notification_state() else {
            return false;
        };
        match state {
            // 真信号：直接认定，不依赖窗口几何（失败也不能漏掉真全屏）
            QUNS_RUNNING_D3D_FULL_SCREEN | QUNS_PRESENTATION_MODE => true,
            // 本机恒返回的「系统忙」：只有前台窗口真的铺满监视器才算全屏
            QUNS_BUSY => match foreground_covers_monitor() {
                Some((covers, is_shell)) => is_real_fullscreen(state, covers, is_shell),
                None => false,
            },
            _ => false,
        }
    }
}

// ---------- 非 Windows 兜底 ----------

#[cfg(not(windows))]
#[allow(dead_code)] // 非 Windows 上这些实现只用于保证可编译，没有调用者
mod win {
    use super::{CpuTimes, ProcCpuTimes};

    pub(super) fn cpu_times() -> Option<CpuTimes> {
        None
    }
    pub(super) fn mem_avail_pct() -> Option<f32> {
        None
    }
    pub(super) fn power() -> Option<(bool, Option<u8>)> {
        None
    }
    pub(super) fn idle_secs() -> Option<u64> {
        None
    }
    pub(super) fn fullscreen() -> bool {
        false
    }
    pub(super) fn notification_state() -> Option<i32> {
        None
    }
    /// 非 Windows 没有 Win32 窗口几何：一律「取不到」（调用方 fail-safe 到非全屏）。
    pub(super) fn foreground_covers_monitor() -> Option<(bool, bool)> {
        None
    }
    pub(super) fn process_write_bytes() -> Option<u64> {
        None
    }
    /// 非 Windows 没有 `GetProcessTimes`：返回 None ⇒ `self_cpu_pct` 恒 0.0
    /// ⇒ 退出判据退化成「只看整机 CPU」的旧行为（保守，不 panic）。
    pub(super) fn process_cpu_times() -> Option<ProcCpuTimes> {
        None
    }
}

// ---------- 单测 ----------

#[cfg(test)]
mod tests {
    use super::*;

    /// 一个「四个条件都不触发」的中性样本：接电、无电池、CPU 0、内存 50%、空闲 0。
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

    // --- cpu_pct_delta：3 组边界 ---
    #[test]
    fn cpu_delta_half_busy() {
        // 已知增量：idle 100 / 总时间 200 → 忙 100 → 50%
        let prev = CpuTimes {
            idle: 0,
            kernel: 0,
            user: 0,
        };
        let cur = CpuTimes {
            idle: 100,
            kernel: 100, // kernel 含 idle，所以总时间 = kernel + user = 200
            user: 100,
        };
        let pct = cpu_pct_delta(&prev, &cur);
        assert!((pct - 50.0).abs() < 0.01, "got {pct}");
    }

    #[test]
    fn cpu_delta_all_idle_is_zero() {
        let prev = CpuTimes {
            idle: 0,
            kernel: 0,
            user: 0,
        };
        let cur = CpuTimes {
            idle: 200,
            kernel: 200,
            user: 0,
        };
        assert_eq!(cpu_pct_delta(&prev, &cur), 0.0);
    }

    #[test]
    fn cpu_delta_no_time_elapsed_is_zero() {
        let t = CpuTimes {
            idle: 100,
            kernel: 100,
            user: 100,
        };
        // 同一时刻两次采样：total 增量为 0，不得除零
        assert_eq!(cpu_pct_delta(&t, &t), 0.0);
        // 计数器回绕/异常（cur 比 prev 小）：同样退化为 0，不能出负数
        let older = CpuTimes {
            idle: 50,
            kernel: 50,
            user: 50,
        };
        assert_eq!(cpu_pct_delta(&t, &older), 0.0);
    }

    // --- 自身 CPU 占比（自激极限环的前提测量） ---

    /// `cpu_total_delta` 必须等于「kernel 增量 + user 增量」，且**不**重复加 idle。
    #[test]
    fn cpu_total_delta_excludes_idle_double_count() {
        let prev = CpuTimes {
            idle: 1_000,
            kernel: 2_000, // 含 idle
            user: 500,
        };
        let cur = CpuTimes {
            idle: 1_500,
            kernel: 2_800, // 增量 800（其中 idle 增量 500）
            user: 900,     // 增量 400
        };
        // 总时间增量 = kernel 800 + user 400 = 1200（**不能**再 + idle 的 500）
        assert_eq!(cpu_total_delta(&prev, &cur), 1_200);
        // 与 cpu_pct_delta 的分母一致：忙 700 / 总 1200
        let pct = cpu_pct_delta(&prev, &cur);
        assert!((pct - 58.333).abs() < 0.01, "got {pct}");
    }

    /// 纯函数真值表：自身占比 = 自身增量 ÷ 整机总增量，等价于「÷ 墙钟 ÷ 核数」。
    #[test]
    fn self_cpu_pct_truth_table() {
        let prev = ProcCpuTimes {
            kernel: 0,
            user: 0,
            mono_ms: 1_000,
        };
        // 10 个核、1 s 墙钟 ⇒ 整机总增量 = 1 s × 10 核 = 10^7 × 10 tick…
        // 用「1 s 墙钟 × 4 核」这个口径直接算：10e6 tick × 4 = 4e7。
        let total_1s_4c: u64 = 10_000_000 * 4;
        // 自身用了 1 s CPU（= 整机的 1/4）→ 25%
        let cur = ProcCpuTimes {
            kernel: 7_000_000,
            user: 3_000_000,
            mono_ms: 2_000,
        };
        let pct = self_cpu_pct_from_ticks(&prev, &cur, total_1s_4c);
        assert!((pct - 25.0).abs() < 0.01, "got {pct}");
        // 同一组数按「墙钟 ÷ 核数」解析解：1e7 / (1e6 tick/100ms?) 等价性交叉验证
        let wall_ticks = 10_000_000u64; // 1 s
        let cores = 4u64;
        let by_wall = (10_000_000f64 * 100.0) / (wall_ticks * cores) as f64;
        assert!((pct as f64 - by_wall).abs() < 1e-6, "{pct} vs {by_wall}");

        // 自身用满 4 核 1 s = 整机 100%
        let full = ProcCpuTimes {
            kernel: 30_000_000,
            user: 10_000_000,
            mono_ms: 2_000,
        };
        assert!((self_cpu_pct_from_ticks(&prev, &full, total_1s_4c) - 100.0).abs() < 0.01);

        // 边界：分母 0（首次采样/同一时刻）、自身增量为 0、计数器倒退 → 一律 0.0
        assert_eq!(self_cpu_pct_from_ticks(&prev, &cur, 0), 0.0);
        assert_eq!(self_cpu_pct_from_ticks(&prev, &prev, total_1s_4c), 0.0);
        assert_eq!(self_cpu_pct_from_ticks(&cur, &prev, total_1s_4c), 0.0);

        // 自身增量 > 分母（异常输入，例如分母按错误的核数算）：截断到 100，不出界
        let huge = ProcCpuTimes {
            kernel: 100_000_000,
            user: 0,
            mono_ms: 2_000,
        };
        let pct = self_cpu_pct_from_ticks(&prev, &huge, total_1s_4c);
        assert_eq!(pct, 100.0);
        assert!((0.0..=100.0).contains(&pct));
    }

    /// 真实采样冒烟：`self_cpu_pct` 在 0–100，且不会超过整机 CPU（同一分母的必然结果）。
    #[test]
    fn sample_self_cpu_is_bounded_and_below_machine() {
        let _ = sample(); // 建基准
        std::thread::sleep(std::time::Duration::from_millis(300));
        let s = sample();
        println!(
            "self_cpu smoke: cpu_pct={:.1} self_cpu_pct={:.1} cores={}",
            s.cpu_pct,
            s.self_cpu_pct,
            cpu_cores()
        );
        assert!(
            (0.0..=100.0).contains(&s.self_cpu_pct),
            "self_cpu_pct 越界: {}",
            s.self_cpu_pct
        );
        // 同一分母 ⇒ 自身占比不可能超过整机忙占比（并行测试下留 5 个点的抖动余量：
        // 两次采样之间 CPU 可能刚好掉下去，属于测量噪声，不是语义错误）
        assert!(
            s.self_cpu_pct <= s.cpu_pct + 5.0,
            "自身 {:?} 不可能远超整机 {:?}",
            s.self_cpu_pct,
            s.cpu_pct
        );
    }

    /// 实测「自身 CPU」确实能测出来：本进程烧 300 ms CPU（单线程，32 核机器上约 1/32
    /// ≈ 3%），两次采样之间必须出现**非零**自身占比。
    ///
    /// 这条测的是「测量链路真的通」——如果 `GetProcessTimes` 拿错字段（例如把 creation
    /// time 当 CPU 时间）或者差分算错，占比会恒为 0，那整个修复就会静默失效。
    /// 断言取下限 0.2%（远低于 3%，留足并行测试的噪声余量），只证明「非零且有量级」。
    #[test]
    fn sample_self_cpu_detects_own_cpu_burn() {
        // 先建基准：首次采样没有差分可用（也顺便证明「首次为 0」这条不变量）
        let _ = sample();
        // 烧 300 ms：单线程空转，只消耗本进程 user 时间
        let t0 = std::time::Instant::now();
        let mut acc: u64 = 0;
        while t0.elapsed() < std::time::Duration::from_millis(300) {
            for i in 0..10_000u64 {
                acc = acc.wrapping_add(i ^ acc.rotate_left(7));
            }
        }
        let s = sample();
        println!(
            "self_cpu burn: cpu_pct={:.1} self_cpu_pct={:.1} cores={} (acc={})",
            s.cpu_pct,
            s.self_cpu_pct,
            cpu_cores(),
            acc & 1
        );
        assert!(
            s.self_cpu_pct > 0.2,
            "本进程烧了 300 ms CPU，自身占比却是 {}（测量链路失效）",
            s.self_cpu_pct
        );
        assert!((0.0..=100.0).contains(&s.self_cpu_pct));
    }

    // --- level_for：四档各 2 个边界 ---

    #[test]
    fn freeze_fullscreen_and_cpu_90() {
        let mut s = neutral();
        s.fullscreen = true;
        assert_eq!(level_for(&s), Level::Freeze);
        // 全屏优先于一切：哪怕在电池低电状态下也是 Freeze
        s.on_ac_power = false;
        s.battery_pct = Some(5);
        assert_eq!(level_for(&s), Level::Freeze);

        let mut s = neutral();
        s.cpu_pct = 90.0; // 恰好 90 → Freeze
        assert_eq!(level_for(&s), Level::Freeze);
        s.cpu_pct = 89.9; // 差一点 → Eco（不是 Freeze）
        assert_eq!(level_for(&s), Level::Eco);
    }

    #[test]
    fn eco_battery_and_cpu_and_mem() {
        // 电池 30 且未接电 → Eco；31 → 不因电池进 Eco
        let mut s = neutral();
        s.on_ac_power = false;
        s.battery_pct = Some(30);
        assert_eq!(level_for(&s), Level::Eco);
        s.battery_pct = Some(31);
        assert_eq!(level_for(&s), Level::Balanced);
        // 没电池读数时不能仅凭「未接电」降档
        s.battery_pct = None;
        assert_eq!(level_for(&s), Level::Balanced);

        // CPU 70 → Eco；69.9 → Balanced（接电、空闲 0、内存充足）
        let mut s = neutral();
        s.cpu_pct = 70.0;
        assert_eq!(level_for(&s), Level::Eco);
        s.cpu_pct = 69.9;
        assert_eq!(level_for(&s), Level::Balanced);

        // 可用内存 9.9% → Eco；恰好 10% → Balanced（阈值是「低于」）
        let mut s = neutral();
        s.mem_avail_pct = 9.9;
        assert_eq!(level_for(&s), Level::Eco);
        s.mem_avail_pct = 10.0;
        assert_eq!(level_for(&s), Level::Balanced);
    }

    #[test]
    fn turbo_needs_ac_idle_and_low_cpu() {
        // 接电 + 空闲 60s + CPU 低于进入阈值（默认 10%）→ Turbo
        let mut s = neutral();
        s.idle_secs = 60;
        s.cpu_pct = 9.9;
        assert_eq!(level_for(&s), Level::Turbo);

        // 空闲 59s → 还没到 60s，Balanced
        s.idle_secs = 59;
        assert_eq!(level_for(&s), Level::Balanced);

        // CPU 恰好等于进入阈值（默认 10）→ 要求「< 10」，Balanced（进入态的确切边界）
        s.idle_secs = 60;
        s.cpu_pct = CPU_TURBO_ENTER_BELOW_PCT;
        assert_eq!(level_for(&s), Level::Balanced);

        // 12% 落在迟滞带 (10,18) 内：瞬时判定既不晋升，也不构成本模块的退出条件
        s.cpu_pct = 12.0;
        assert_eq!(level_for(&s), Level::Balanced);

        // 电池供电：再闲也不升 Turbo（避免拿电池去跑重活）
        s.cpu_pct = 5.0;
        s.on_ac_power = false;
        s.battery_pct = Some(80);
        assert_eq!(level_for(&s), Level::Balanced);
    }

    /// 进入/退出阈值必须严格递增，否则迟滞带退化成单点。
    #[test]
    fn turbo_thresholds_are_ordered_and_valid() {
        assert!(CPU_TURBO_ENTER_BELOW_PCT < CPU_TURBO_EXIT_ABOVE_PCT);
        #[allow(deprecated)]
        {
            assert_eq!(CPU_TURBO_BELOW_PCT, CPU_TURBO_ENTER_BELOW_PCT);
        }
    }

    /// 表驱动：env 值的校验/回退规则（不碰真实 env，纯函数）。
    #[test]
    fn resolve_turbo_thresholds_table() {
        let def = (CPU_TURBO_ENTER_BELOW_PCT, CPU_TURBO_EXIT_ABOVE_PCT);
        // (enter 输入, exit 输入, 期望)
        let cases: [(Option<f32>, Option<f32>, (f32, f32)); 11] = [
            (None, None, def),
            (Some(12.0), Some(20.0), (12.0, 20.0)), // 合法覆盖
            (Some(12.0), None, (12.0, def.1)),      // 只覆盖一侧
            (Some(f32::NAN), Some(20.0), (def.0, 20.0)),
            (Some(f32::INFINITY), Some(20.0), (def.0, 20.0)),
            (Some(0.0), Some(20.0), (def.0, 20.0)),
            (Some(-5.0), Some(20.0), (def.0, 20.0)),
            (Some(12.0), Some(100.0), (12.0, def.1)),
            // 配错：enter >= exit → 两侧整体回退默认，不 panic
            (Some(20.0), Some(12.0), def),
            (Some(18.0), Some(18.0), def),
            (Some(99.0), Some(99.0), def),
        ];
        for (enter, exit, expected) in cases {
            assert_eq!(
                resolve_turbo_thresholds(enter, exit),
                expected,
                "enter={enter:?} exit={exit:?}"
            );
        }
    }

    /// 真实 env 读取路径：只验证「不 panic 且返回合法有序对」。
    /// 不动 env 变量（并行测试里改 env 会污染其它用例），也不断言具体数值。
    #[test]
    fn turbo_thresholds_from_env_is_sane() {
        let (enter, exit) = turbo_thresholds();
        assert!(enter > 0.0 && enter < 100.0, "enter={enter}");
        assert!(exit > enter && exit <= 100.0, "enter={enter} exit={exit}");
    }

    #[test]
    fn balanced_is_the_default() {
        // 中性样本 + 一个「接近但不够 Turbo」的边界
        assert_eq!(level_for(&neutral()), Level::Balanced);
        let mut s = neutral();
        s.idle_secs = 3_600;
        s.cpu_pct = 40.0; // CPU 不够闲，不升 Turbo；也没到 Eco
        assert_eq!(level_for(&s), Level::Balanced);
    }

    // --- 序列化 / CLI 输出契约 ---

    #[test]
    fn json_exposes_all_fields_and_level() {
        let s = SystemSample {
            cpu_pct: 12.34,
            self_cpu_pct: 3.21,
            mem_avail_pct: 42.0,
            on_ac_power: true,
            battery_pct: Some(88),
            idle_secs: 5,
            fullscreen: false,
            sampled_mono_ms: 1234,
        };
        let v: serde_json::Value = serde_json::from_str(&s.to_json()).expect("valid json");
        for key in [
            "cpu_pct",
            "self_cpu_pct",
            "mem_avail_pct",
            "on_ac_power",
            "battery_pct",
            "idle_secs",
            "fullscreen",
            "sampled_mono_ms",
            "level",
        ] {
            assert!(v.get(key).is_some(), "JSON 缺字段 {key}: {}", s.to_json());
        }
        assert_eq!(v["on_ac_power"], true);
        assert_eq!(v["battery_pct"], 88);
        // 自身 CPU 必须真的出现在 qos.json 里（事后判定自激极限环的唯一依据）
        assert_eq!(v["self_cpu_pct"], 3.2); // 序列化保留 1 位小数
        assert_eq!(v["level"], level_for(&s).as_str());
        assert_eq!(v["level"], "balanced");

        // 无电池时必须是 null，不能是 0（0 会被误读成「电池耗尽」）
        let mut no_batt = s;
        no_batt.battery_pct = None;
        let v: serde_json::Value = serde_json::from_str(&no_batt.to_json()).expect("valid json");
        assert!(v["battery_pct"].is_null());
    }

    #[test]
    fn lines_have_key_value_pairs() {
        let s = neutral();
        let lines = s.to_lines();
        assert_eq!(lines.lines().count(), 9, "{lines}");
        assert!(lines.starts_with("cpu_pct: "), "{lines}");
        assert!(lines.contains("\nself_cpu_pct: 0.0\n"), "{lines}");
        assert!(lines.contains("\nlevel: balanced"), "{lines}");
    }

    // --- 冒烟：真实采样不 panic、字段范围合法 ---

    #[test]
    fn sample_smoke_ranges() {
        let a = sample();
        assert!(
            (0.0..=100.0).contains(&a.cpu_pct),
            "cpu_pct 越界: {}",
            a.cpu_pct
        );
        assert!(
            (0.0..=100.0).contains(&a.mem_avail_pct),
            "mem_avail_pct 越界: {}",
            a.mem_avail_pct
        );
        if let Some(b) = a.battery_pct {
            assert!(b <= 100, "battery 越界: {b}");
        }
        // GetTickCount 是 32 位毫秒、约 49.7 天回绕；正常工作日不会超过一天。
        assert!(a.idle_secs < 86_400 * 30, "idle 不合理: {}", a.idle_secs);

        // 连续两次采样：不 panic，且单调时间不倒退
        let b = sample();
        assert!(b.sampled_mono_ms >= a.sampled_mono_ms);
        assert!((0.0..=100.0).contains(&b.cpu_pct));
        assert!((0.0..=100.0).contains(&b.mem_avail_pct));
    }

    /// 真实差分冒烟：首次采样没有基准（API 成功时也必须给 0，不能瞎猜），
    /// 隔一段时间再采第二次才是真实利用率。这里不断言阈值（受并行测试和
    /// 机器负载影响），只用 --nocapture 打印实测值，供和 Get-Counter 人工对照。
    #[test]
    fn sample_cpu_warmup_differential() {
        let first = sample();
        std::thread::sleep(std::time::Duration::from_millis(800));
        let second = sample();
        assert!(
            (0.0..=100.0).contains(&second.cpu_pct),
            "第二次采样 CPU 越界: {}",
            second.cpu_pct
        );
        println!(
            "telemetry warmup: first_cpu_pct={:.1} second_cpu_pct={:.1} (second covers ~800ms)",
            first.cpu_pct, second.cpu_pct
        );
    }

    /// 真值表：QUNS 原始值 × 前台窗口几何 → 是否真全屏。
    ///
    /// 最关键的一行是 `(2, false, *) → false`：本机 `SHQueryUserNotificationState`
    /// 恒返回 `QUNS_BUSY(2)`，但前台只是普通窗口（不铺满监视器），旧实现把它折叠成
    /// `fullscreen = true`，导致 qos 在 Eco↔Freeze 间每 6 秒翻转。这里把「QUNS 值
    /// 本身不是全屏证据」钉成契约，同时保证真信号（3/4）与真几何（2 + 铺满）仍判定为真。
    #[test]
    fn is_real_fullscreen_truth_table() {
        // (quns, fg_covers_monitor, fg_is_shell, expected)
        let cases = [
            // --- QUNS_BUSY：必须由窗口几何决定，绝不单独构成全屏 ---
            (2, false, false, false), // 本机现场：QUNS=2 + 普通窗口 ⇒ 不是全屏
            (2, false, true, false),  // 桌面/shell 未铺满：不是全屏
            (2, true, false, true),   // QUNS=2 + 前台真的铺满监视器 ⇒ 全屏（borderless 视频等）
            (2, true, true, false),   // 铺满的是 shell/桌面窗口 ⇒ 不算全屏
            // --- 真信号：D3D 全屏(3) / 演示模式(4) 直接认定，不受几何/类名影响 ---
            (3, false, false, true),
            (3, true, true, true),
            (4, false, false, true),
            (4, true, true, true),
            // --- 其余 QUNS 值即使窗口铺满也不代表全屏 ---
            (1, true, false, false), // QUNS_NOT_PRESENT
            (5, true, false, false), // QUNS_ACCEPTS_NOTIFICATIONS
            (6, true, false, false), // QUNS_QUIET_TIME
            (7, true, false, false), // QUNS_APP
            (0, false, false, false),
            (-1, true, false, false), // 异常值：fail-safe 到非全屏
        ];
        for (quns, covers, shell, want) in cases {
            assert_eq!(
                is_real_fullscreen(quns, covers, shell),
                want,
                "is_real_fullscreen(quns={quns}, covers={covers}, shell={shell}) 应为 {want}"
            );
        }
    }

    /// 原始 QUNS 值与 fullscreen 判定必须一致，且短窗口内重复采样稳定。
    ///
    /// 新语义（2026-12-09 起）：`QUNS_BUSY(2)` 不再单独等于全屏，`fullscreen` 必须等于
    /// 「`is_real_fullscreen(2, 当前前台窗口几何)`」；真信号 3/4 仍直接为 true。
    /// 本机现场回归也在这里：QUNS=2 且前台窗口没铺满监视器时，`fullscreen` 必须是 false。
    #[test]
    fn notification_state_matches_fullscreen_and_is_stable() {
        let q = notification_state();
        // 会话级状态，连续三次调用不该跳变
        assert_eq!(q, notification_state(), "三次连续 QUNS 采样不一致");
        assert_eq!(q, notification_state(), "三次连续 QUNS 采样不一致");
        // 几何事实与样本尽量紧挨着取（同一前台窗口，缩小竞态窗口）
        let geo = win::foreground_covers_monitor();
        let s = sample();
        let expected = match q {
            // 真信号：D3D 全屏 / 演示模式直接认定
            Some(QUNS_RUNNING_D3D_FULL_SCREEN) | Some(QUNS_PRESENTATION_MODE) => true,
            // 本机恒返回 2：由前台窗口几何交叉校验决定，取不到几何就是「不是全屏」
            Some(QUNS_BUSY) => match geo {
                Some((covers, is_shell)) => is_real_fullscreen(QUNS_BUSY, covers, is_shell),
                None => false,
            },
            _ => false,
        };
        assert_eq!(
            s.fullscreen, expected,
            "QUNS={q:?} geo={geo:?} 时 fullscreen 判定与实际不符"
        );
        // 本机现场回归：QUNS=2 且前台窗口明确没铺满监视器 ⇒ 绝不能判全屏
        if let Some((false, false)) = geo {
            assert!(
                !s.fullscreen,
                "QUNS_BUSY 且前台窗口未铺满其监视器时不得判全屏（假全屏回归）"
            );
        }
    }

    /// 采样成本冒烟：单次采样必须极便宜（设计目标 < 50 µs）。阈值放宽到
    /// 1000 µs 只为避免并行测试/CI 抖动误报，实际值用 --nocapture 打印。
    #[test]
    fn sample_cost_is_microseconds() {
        const N: u32 = 100;
        let t0 = std::time::Instant::now();
        for _ in 0..N {
            let _ = sample();
        }
        let per_call = t0.elapsed().as_secs_f64() * 1e6 / N as f64;
        println!("sample cost: {per_call:.2} us/call over {N} calls");
        assert!(per_call < 1000.0, "单次采样过贵: {per_call:.2} us");
    }

    // --- 元数据旁路落盘节流（稳态 ≤ 1 次/60 s） ---

    /// 头号验收：1 Hz 的调用方在 5 分钟里只能真的写 5 次（t=0/60/120/180/240 s）。
    /// 用注入时钟，不睡觉、不碰磁盘。
    #[test]
    fn persist_gate_keeps_1hz_caller_to_one_write_per_minute() {
        let mut gate = PersistThrottle::new(STATE_PERSIST_MIN_INTERVAL_MS);
        let mut written: Vec<u64> = Vec::new();
        for sec in 0..300u64 {
            let now_ms = sec * 1_000;
            // 模拟 main.rs::publish_state_snapshot()：只有放行时才真的落盘。
            if gate.due(now_ms) {
                written.push(now_ms);
            }
        }
        assert_eq!(
            written,
            vec![0, 60_000, 120_000, 180_000, 240_000],
            "1 Hz 调用方必须被压到每分钟最多 1 次落盘"
        );
    }

    /// 60 s 窗口内重复调用落盘判定只放行一次；满 60 s 才放行第二次。
    #[test]
    fn persist_throttle_allows_once_per_60s() {
        let mut gate = PersistThrottle::new(STATE_PERSIST_MIN_INTERVAL_MS);
        let mut writes = 0u32;
        for t_ms in (0..60_000).step_by(1_000) {
            if gate.due(t_ms) {
                writes += 1;
            }
        }
        assert_eq!(writes, 1, "60 s 内每秒调用一次也只能落盘一次");
        // 恰好满 60 s：放行第二次
        assert!(gate.due(60_000));
        // 之后 59.999 s 内全部拒绝
        assert!(!gate.due(119_999));
        assert!(gate.due(120_000));
        assert_eq!(gate.last_persist_ms(), Some(120_000));
    }

    /// 时钟回退/复位：宁可多写一次，也不能把状态文件永久锁死在「再也不落盘」。
    #[test]
    fn persist_throttle_survives_clock_rollback_and_reset() {
        let mut gate = PersistThrottle::new(60_000);
        assert!(gate.due(1_000_000));
        assert!(!gate.due(1_030_000));
        // 时间轴回退（异常时钟/不同基准）→ 放行一次
        assert!(gate.due(5));
        // 落盘失败后复位 → 下一次必放行
        gate.reset();
        assert_eq!(gate.last_persist_ms(), None);
        assert!(gate.due(5));
    }

    /// 间距为 0 的节流器等价于「不节流」（调用方显式关掉时不能反而不写）。
    #[test]
    fn persist_throttle_zero_interval_always_allows() {
        let mut gate = PersistThrottle::new(0);
        for t in [0u64, 0, 1, 1] {
            assert!(gate.due(t));
        }
    }

    /// 自身写 I/O 计数器冒烟：Windows 上必须拿得到一个单调不减的累计值。
    #[test]
    fn process_write_bytes_is_monotonic_when_available() {
        let Some(a) = process_write_bytes() else {
            println!("process_write_bytes: 不可用（非 Windows 或 API 失败），按设计返回 None");
            return;
        };
        let b = process_write_bytes().unwrap_or(a);
        assert!(b >= a, "累计写字节数不得倒退: {a} -> {b}");
    }
}
