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
//! 本模块只做「采样 + 纯函数分类」，**不接线**到索引/刷新行为（那是 T2.2 的活）。

use std::sync::Mutex;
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

// ---------- 分类阈值（集中在这里，T2.2 调参只改常量） ----------

/// Freeze：CPU 利用率达到这个百分比（`>=`）。
pub const CPU_FREEZE_PCT: f32 = 90.0;
/// Eco：CPU 利用率达到这个百分比（`>=`）。
pub const CPU_ECO_PCT: f32 = 70.0;
/// Turbo：CPU 利用率必须低于这个百分比（`<`）。
pub const CPU_TURBO_BELOW_PCT: f32 = 15.0;
/// Eco：可用物理内存占比低于这个百分比（`<`）。
pub const MEM_ECO_BELOW_PCT: f32 = 10.0;
/// Eco：电池供电且电量不高于这个百分比（`<=`）。
pub const BATTERY_ECO_MAX_PCT: u8 = 30;
/// Turbo：距上次用户输入不短于这个秒数（`>=`）。
pub const IDLE_TURBO_MIN_SECS: u64 = 60;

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
    /// 可用物理内存占比 0–100（取不到时 100，避免误判成内存紧张）
    pub mem_avail_pct: f32,
    /// 是否接交流电（取不到时按 true，避免误判成电池供电而降档）
    pub on_ac_power: bool,
    /// 电池剩余百分比；无电池或读数未知为 None
    pub battery_pct: Option<u8>,
    /// 距上次用户输入秒数（取不到时 0）
    pub idle_secs: u64,
    /// 是否全屏 D3D / 演示模式 / 系统忙（取不到时为 false）
    pub fullscreen: bool,
    /// 采样时刻（进程内单调毫秒，仅供差分，不是墙钟）
    pub sampled_mono_ms: u64,
}

impl SystemSample {
    /// 单行 JSON（字段名与结构体同名；额外带一个派生字段 `level`）。
    pub fn to_json(&self) -> String {
        format!(
            concat!(
                "{{\"cpu_pct\":{:.1},\"mem_avail_pct\":{:.1},\"on_ac_power\":{},",
                "\"battery_pct\":{},\"idle_secs\":{},\"fullscreen\":{},",
                "\"sampled_mono_ms\":{},\"level\":\"{}\"}}"
            ),
            self.cpu_pct,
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
                "cpu_pct: {:.1}\nmem_avail_pct: {:.1}\non_ac_power: {}\n",
                "battery_pct: {}\nidle_secs: {}\nfullscreen: {}\n",
                "sampled_mono_ms: {}\nlevel: {}"
            ),
            self.cpu_pct,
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

/// 瞬时分类（纯函数）：优先级 Freeze > Eco > Turbo > Balanced。
///
/// - Freeze：全屏 D3D/演示/系统忙，或 CPU `>= 90%`
/// - Eco：电池供电且剩余 `<= 30%`，或 CPU `>= 70%`，或可用内存 `< 10%`
/// - Turbo：接电 + 空闲 `>= 60 s` + CPU `< 15%`
/// - 其余 Balanced
///
/// 注意这是**无滞回**的瞬时判定；T2.2 会在外面套「升级需持续 N 秒、降级立即」。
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
    if s.on_ac_power && s.idle_secs >= IDLE_TURBO_MIN_SECS && s.cpu_pct < CPU_TURBO_BELOW_PCT {
        return Level::Turbo;
    }
    // 4) 默认
    Level::Balanced
}

/// 上一次 CPU 累计时间（进程内全局）。首次采样没有基准，返回 CPU 0。
static LAST_CPU: Mutex<Option<CpuTimes>> = Mutex::new(None);

/// 采样一次。任何系统调用失败都会降级成默认值，绝不 panic。
///
/// 采样成本：约 6 次系统调用，无分配、无睡眠、无锁竞争（除 CPU 差分的一把
/// 短锁）；目标 < 50 µs/次。CPU 字段依赖上一次采样，同一进程里**第二次起**
/// 才有意义（`idle`/`kernel`/`user` 累计时间的差分）。
pub fn sample() -> SystemSample {
    let sampled_mono_ms = monotonic_ms();
    let cpu_pct = match win::cpu_times() {
        Some(cur) => update_cpu(cur),
        None => 0.0,
    };
    // 取不到内存信息时按 100% 可用处理：宁可少降档，也不误判成内存紧张
    let mem_avail_pct = win::mem_avail_pct().unwrap_or(100.0);
    // 取不到电源信息时按「接电、无电池」处理，原因同上
    let (on_ac_power, battery_pct) = win::power().unwrap_or((true, None));
    let idle_secs = win::idle_secs().unwrap_or(0);
    let fullscreen = win::fullscreen();
    SystemSample {
        cpu_pct,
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
/// `sample()` 的 `fullscreen` 已经把 2/3/4 折叠成一个 bool。T2.2 的状态机需要区分
/// `QUNS_BUSY(2)`（本机环境恒返回它，不一定代表真全屏）与
/// `QUNS_RUNNING_D3D_FULL_SCREEN(3)` / `QUNS_PRESENTATION_MODE(4)`，
/// 因此这里单独暴露原始值；它与 `sample()` 里的 `fullscreen` 判定同源同语义。
pub fn notification_state() -> Option<i32> {
    win::notification_state()
}

/// 更新进程内 CPU 基准并返回本次利用率。锁中毒不 panic：取回内部值继续用
/// （遥测不该因为别的线程 panic 一次就永久失效）。
fn update_cpu(cur: CpuTimes) -> f32 {
    let mut slot = LAST_CPU.lock().unwrap_or_else(|e| e.into_inner());
    let pct = match slot.as_ref() {
        Some(prev) => cpu_pct_delta(prev, &cur),
        None => 0.0,
    };
    *slot = Some(cur);
    pct
}

/// 进程内单调毫秒（`Instant` 保证不回绕；以首次调用为 0 点）。
fn monotonic_ms() -> u64 {
    static BASE: std::sync::OnceLock<Instant> = std::sync::OnceLock::new();
    BASE.get_or_init(Instant::now).elapsed().as_millis() as u64
}

// ---------- Windows 实现 ----------

#[cfg(windows)]
mod win {
    use super::CpuTimes;
    use windows_sys::Win32::Foundation::FILETIME;
    use windows_sys::Win32::System::Power::{GetSystemPowerStatus, SYSTEM_POWER_STATUS};
    use windows_sys::Win32::System::SystemInformation::{
        GetTickCount, GlobalMemoryStatusEx, MEMORYSTATUSEX,
    };
    use windows_sys::Win32::System::Threading::GetSystemTimes;
    use windows_sys::Win32::UI::Input::KeyboardAndMouse::{GetLastInputInfo, LASTINPUTINFO};
    use windows_sys::Win32::UI::Shell::{
        SHQueryUserNotificationState, QUERY_USER_NOTIFICATION_STATE, QUNS_BUSY,
        QUNS_PRESENTATION_MODE, QUNS_RUNNING_D3D_FULL_SCREEN,
    };

    /// `SYSTEM_POWER_STATUS::BatteryLifePercent` 的「未知」哨兵值
    const BATTERY_PCT_UNKNOWN: u8 = 255;
    /// `SYSTEM_POWER_STATUS::ACLineStatus` = 255：状态未知
    const AC_LINE_UNKNOWN: u8 = 255;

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

    /// 是否处于全屏 D3D / 演示模式 / 系统忙。API 失败一律 false（不误降档）。
    pub(super) fn fullscreen() -> bool {
        let mut state: QUERY_USER_NOTIFICATION_STATE = 0;
        // SAFETY: 出参指向本地 i32（该类型就是 i32）。
        let hr = unsafe { SHQueryUserNotificationState(&mut state) };
        if hr < 0 {
            return false;
        }
        matches!(
            state,
            QUNS_RUNNING_D3D_FULL_SCREEN | QUNS_PRESENTATION_MODE | QUNS_BUSY
        )
    }
}

// ---------- 非 Windows 兜底 ----------

#[cfg(not(windows))]
#[allow(dead_code)] // 非 Windows 上这些实现只用于保证可编译，没有调用者
mod win {
    use super::CpuTimes;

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
}

// ---------- 单测 ----------

#[cfg(test)]
mod tests {
    use super::*;

    /// 一个「四个条件都不触发」的中性样本：接电、无电池、CPU 0、内存 50%、空闲 0。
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
        // 接电 + 空闲 60s + CPU 14.9 → Turbo
        let mut s = neutral();
        s.idle_secs = 60;
        s.cpu_pct = 14.9;
        assert_eq!(level_for(&s), Level::Turbo);

        // 空闲 59s → 还没到 60s，Balanced
        s.idle_secs = 59;
        assert_eq!(level_for(&s), Level::Balanced);

        // CPU 恰好 15 → Turbo 要求「< 15」，Balanced
        s.idle_secs = 60;
        s.cpu_pct = 15.0;
        assert_eq!(level_for(&s), Level::Balanced);

        // 电池供电：再闲也不升 Turbo（避免拿电池去跑重活）
        s.cpu_pct = 5.0;
        s.on_ac_power = false;
        s.battery_pct = Some(80);
        assert_eq!(level_for(&s), Level::Balanced);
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
        assert_eq!(lines.lines().count(), 8, "{lines}");
        assert!(lines.starts_with("cpu_pct: "), "{lines}");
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

    /// 原始 QUNS 值与 fullscreen 折叠结果必须一致，且短窗口内重复采样稳定
    /// （T2.2 状态机据 QUNS_BUSY 区分「真全屏」与「本机恒返回 2 的假全屏」）。
    #[test]
    fn notification_state_matches_fullscreen_and_is_stable() {
        let q = notification_state();
        // 会话级状态，连续三次调用不该跳变
        assert_eq!(q, notification_state(), "三次连续 QUNS 采样不一致");
        assert_eq!(q, notification_state(), "三次连续 QUNS 采样不一致");
        let s = sample();
        match q {
            // 2 = QUNS_BUSY, 3 = RUNNING_D3D_FULL_SCREEN, 4 = PRESENTATION_MODE
            Some(2) | Some(3) | Some(4) => {
                assert!(s.fullscreen, "QUNS={q:?} 时 fullscreen 必须为 true")
            }
            _ => assert!(!s.fullscreen, "QUNS={q:?} 时 fullscreen 必须为 false"),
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
}
