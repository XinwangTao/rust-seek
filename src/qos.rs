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
use std::sync::atomic::{AtomicU8, Ordering};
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
    /// eager_upgrade_5s / freeze_escape_30min / force）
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

/// 状态机（可注入时间与样本，便于单测；全局只实例化一份）。
#[derive(Debug)]
struct Machine {
    level: Level,
    /// 正在等待确认「恢复激进」的候选档
    candidate: Option<Level>,
    candidate_since_ms: u64,
    /// 进入 Freeze 的时刻（单调毫秒）；不在 Freeze 时为 None
    freeze_since_ms: Option<u64>,
    /// 本时刻之前禁止进入 Freeze（30 分钟护栏 Escape 后的冷却）
    freeze_holdoff_until_ms: u64,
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
            freeze_holdoff_until_ms: 0,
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
        // 2) 冷却期内不许再进 Freeze（Eco = 「别真停」的保守解）
        if target == Level::Freeze && now_ms < self.freeze_holdoff_until_ms {
            target = Level::Eco;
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
            } else {
                "conservative_immediate"
            };
            self.switch_to(target, reason, sample, quns_state, now_ms, now_unix);
            return true;
        }

        // 4) 往恢复激进切：条件需连续满足 HYSTERESIS_MS（Freeze 退出同理）。
        match self.candidate {
            Some(c) if c == target => {
                if now_ms.saturating_sub(self.candidate_since_ms) >= HYSTERESIS_MS {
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
/// 最近一次采样到的「系统空闲秒数」（T1.1w：刷新节奏在用户离开时自动放慢）。
static LAST_IDLE_SECS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
static LEVEL_RANK: AtomicU8 = AtomicU8::new(1); // Balanced
/// 强制档位（RUST_SEEK_QOS_FORCE / force()）；FORCE_NONE = 自动。
static FORCED_RANK: AtomicU8 = AtomicU8::new(FORCE_NONE);
/// 状态机全局实例。
static STATE: Mutex<Machine> = Mutex::new(Machine::new());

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
/// T1.1w：最近一次采样到的系统空闲秒数（0 = 有人在用）。
pub fn cached_idle_secs() -> u64 {
    LAST_IDLE_SECS.load(Ordering::Relaxed)
}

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
    LAST_IDLE_SECS.store(sample.idle_secs, Ordering::Relaxed);
    let quns_state = telemetry::notification_state();
    let now_unix = now_unix();
    let level = {
        let mut st = state();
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
            "\"quns_state\":{},\"sampled_unix\":{},\"switches\":[{}]}}"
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
pub fn background_threads(desired: usize) -> usize {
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
pub fn pace(dirs: u64) {
    let factor = pace_factor();
    if factor == 0 || dirs == 0 {
        return;
    }
    imp::pace(dirs, factor as u64);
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
    fn freeze_exit_needs_5s() {
        let mut m = Machine::new();
        let (full, quns) = fullscreen_sample(3);
        let quiet = neutral();
        assert!(m.step(&full, quns, 0, 0));
        assert_eq!(m.level, Level::Freeze);
        // 条件消失后 4.999 s 仍留在 Freeze（用户可能马上又全屏）
        assert!(!m.step(&quiet, None, 1_000, 0));
        assert!(!m.step(&quiet, None, 5_999, 0));
        assert_eq!(m.level, Level::Freeze);
        assert!(m.step(&quiet, None, 6_000, 0));
        assert_eq!(m.level, Level::Balanced);
        assert_eq!(m.switches.back().unwrap().reason, "freeze_exit");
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
        // 每个周期：进 Freeze（立即）→ 等 5 s 退出，2 条切换/周期
        for _ in 0..20 {
            assert!(m.step(&full, quns, t, t));
            t += 1_000;
            assert!(!m.step(&quiet, None, t, t));
            t += 5_000;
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

    // --- qos.json 契约 ---

    #[test]
    fn snapshot_json_contract() {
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
}
