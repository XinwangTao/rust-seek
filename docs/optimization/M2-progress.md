# M2 · T2.1 系统遥测采样器 — 进度

> 切片：T2.1（系统遥测采样器 + CLI 暴露）。依赖设计见 [M2-adaptive-qos.md](./M2-adaptive-qos.md)。
> 结论：**T2.1 完成**；本切片不接线，qos/index 行为未改变（接线是 T2.2）。
> Lead 复核（2026-11-30 13:5x）：`cargo test --lib` 108 passed；`seek --telemetry --json` 三次实测 CPU 95.6/99.6/99.2% vs PowerShell 97.5/98.7/98.3%，内存 59.3/59.6/59.5% vs 63.3%（同窗口）、电池 96% vs 96%，量级一致。
> **Lead 补修一处**：单次 `sample()` 在短命进程里 `cpu_pct` 恒为 0（无上一次基准），`--telemetry` 因此不可机测；已新增 `sample_over(window_ms)`（阻塞 ~250 ms 取两次）并在 CLI 使用，正常长驻路径仍用 `sample()`。
> **Lead 发现的设计风险（必须进 T2.2）**：本机 `SHQueryUserNotificationState` 持续返回 **2 = QUNS_BUSY**（全屏应用或演示模式），因此 `level_for` 恒判 `freeze`。若 T2.2 直接按 Freeze 停维护，这台机器上索引会**永久停摆**。T2.2 必须加逃生阀：Freeze 连续 ≥30 分钟且期间无输入/无鼠标键盘活动时降级为 Eco 并保留低频维护；或对 fullscreen 做二次确认（`GetForegroundWindow` 的窗口矩形 == 显示器矩形 且前景进程非本机常驻进程）。

## 1. 切片状态

| 项 | 状态 |
|---|---|
| 采样器 `src/telemetry.rs` | 完成（零新依赖，Windows 全字段实测通过） |
| 纯函数分类 `level_for` / `cpu_pct_delta` | 完成（单测覆盖阈值边界） |
| CLI `seek --telemetry [--json]` | 完成（单行 JSON / 逐行 key:value，退出码 0） |
| 单测 | 12 条 telemetry 用例，整库 108 passed / 0 failed / 15 ignored |
| T2.2 状态机 + 接线 | 未开始（本切片刻意不碰 `qos.rs` / `index.rs`） |

## 2. 实现要点

- **零新依赖**：`Cargo.toml` 只在既有 `windows-sys 0.59` 的 feature 列表追加
  `Win32_System_SystemInformation`、`Win32_System_Power`、`Win32_UI_Shell`、
  `Win32_UI_Input_KeyboardAndMouse`；没有新增任何 crate。
- **CPU**：`GetSystemTimes` 的 idle/kernel/user 累计时间差分。Windows 口径里
  `kernel` **已含 idle**，故 总增量 = kernel增量 + user增量，忙时间 = 总增量 − idle增量。
  上次采样存在进程内 `Mutex<Option<CpuTimes>>`；**首次无基准返回 0**（不瞎猜、不自旋）；
  同一时刻两次采样（增量为 0）返回 0，不做除零。
- **内存**：`GlobalMemoryStatusEx` 的 `ullAvailPhys` / `ullTotalPhys`。
- **电源**：`GetSystemPowerStatus`；`ACLineStatus` == 255（未知）按「接电」处理，
  `BatteryLifePercent` == 255（未知）映射为 `None`（否则 0 会被误读成「电量耗尽」）。
- **空闲**：`GetLastInputInfo` + `GetTickCount`，用 `wrapping_sub` 处理
  `GetTickCount` 的 32 位 / 约 49.7 天回绕。
- **全屏**：`SHQueryUserNotificationState`，命中 `QUNS_RUNNING_D3D_FULL_SCREEN(3)`、
  `QUNS_PRESENTATION_MODE(4)`、`QUNS_BUSY(2)` 为真；HRESULT < 0（失败）一律 false。
- **fail-safe**：任何系统调用失败都降级为默认值，**绝不 panic**；CPU 锁中毒时取回内部值继续用。
  默认值刻意选「少降档」方向：内存取不到按 100% 可用、电源取不到按接电、全屏取不到按 false。
- **成本**：单次采样约 6 次系统调用，零分配、不循环、不 sleep。实测本机 ~306–343 µs/次，
  超出 50 µs 设计目标（系统调用本身占满，见 §5.5 与限制 9）；1–2 s 节奏下 CPU 占用 ≤0.03%。
- **非 Windows**：全部返回默认值（cpu 0 / mem 100 / ac true / battery None / idle 0 / fullscreen false），
  只保证可编译。
- **CLI**：`src/cli.rs` 新增 `Mode::Telemetry`（沿用现有 Mode 枚举风格），
  `run_if_requested` 的 CLI 意图列表加入 `--telemetry`（因此会设置
  `RUST_SEEK_READONLY=1`、接管控制台），`run()` 里**不 try_load、不 ensure_ready**，
  完全不碰索引/租约/落盘，是纯只读短命进程。

## 3. API（src/telemetry.rs）

```rust
pub struct CpuTimes { pub idle: u64, pub kernel: u64, pub user: u64 }

/// 两次 GetSystemTimes 的差分 → 全系统 CPU 利用率 0–100（纯函数）
pub fn cpu_pct_delta(prev: &CpuTimes, cur: &CpuTimes) -> f32

pub struct SystemSample {
    pub cpu_pct: f32,            // 0–100，首次 0
    pub mem_avail_pct: f32,      // 0–100
    pub on_ac_power: bool,
    pub battery_pct: Option<u8>, // 无电池/未知 = None
    pub idle_secs: u64,
    pub fullscreen: bool,
    pub sampled_mono_ms: u64,    // 进程内单调毫秒
}
impl SystemSample { pub fn to_json(&self) -> String; pub fn to_lines(&self) -> String; }

pub fn sample() -> SystemSample;
/// 阻塞版：先建基准 → sleep → 再采样，返回带真实 CPU 值的样本（给短命 CLI 用）
pub fn sample_over(window_ms: u64) -> SystemSample;

pub enum Level { Turbo, Balanced, Eco, Freeze }
impl Level { pub fn as_str(self) -> &'static str } // "turbo" / "balanced" / "eco" / "freeze"
pub fn level_for(s: &SystemSample) -> Level;        // 瞬时分类，无滞回
```

JSON 字段名与结构体同名，另带派生字段 `level`；示例见 §5。阈值全部具名常量，T2.2 调参只改常量：
`CPU_FREEZE_PCT=90.0`、`CPU_ECO_PCT=70.0`、`CPU_TURBO_BELOW_PCT=15.0`、
`MEM_ECO_BELOW_PCT=10.0`、`BATTERY_ECO_MAX_PCT=30`、`IDLE_TURBO_MIN_SECS=60`。

## 4. 分类阈值表（level_for，优先级 Freeze > Eco > Turbo > Balanced）

| 档位 | 触发条件（满足其一即命中该档） |
|---|---|
| **Freeze** | `fullscreen` 为真；或 `cpu_pct >= 90` |
| **Eco** | 未接电且 `battery_pct <= Some(30)`；或 `cpu_pct >= 70`；或 `mem_avail_pct < 10` |
| **Turbo** | 接电 且 `idle_secs >= 60` 且 `cpu_pct < 15` |
| **Balanced** | 以上都不满足 |

边界语义（单测已钉住）：cpu 90.0→Freeze / 89.9→Eco；cpu 70.0→Eco / 69.9→Balanced；
battery 30→Eco / 31→Balanced；idle 60→Turbo / 59→Balanced；cpu 15.0 不满足 Turbo（严格小于）；
mem 9.9→Eco / 10.0→Balanced（严格小于）；无电池读数时不会仅凭「未接电」降 Eco。

## 5. 验证

### 5.1 单测（`cargo test --lib --target-dir F:\projects\rust-seek\target\verify-t21-dev`）

```
test result: ok. 108 passed; 0 failed; 15 ignored; 0 measured; 0 filtered out; finished in 0.86s
```

telemetry 子集单跑：`test result: ok. 12 passed; 0 failed`（用例：cpu_pct_delta 3 组——idle 100/总 200 → 50%、
全 idle → 0、同刻/回绕 → 0 不除零；level_for 四档各 2+ 边界，见 §4；JSON/逐行输出契约——8 字段 + `level`、
无电池为 `null`；`sample()` 冒烟——范围合法、连采两次不 panic、单调时间不倒退；800 ms 间隔二次采样；
100 次采样成本冒烟）。整库 108 条含并行切片新增的 index/fastwalk 用例。

### 5.2 构建

```
cargo build --release --target-dir F:\projects\rust-seek\target\verify-t21 --bins
    Finished release profile [optimized] target(s) in 1m 51s
```

产物：`target\verify-t21\release\seek.exe`（mtime 2026-11-30 11:19）与同目录 `rust-seek.exe`。

### 5.3 CLI（连续 3 次 `seek --telemetry --json`，三次输出完全一致）

```json
{"cpu_pct":0.0,"mem_avail_pct":61.6,"on_ac_power":true,"battery_pct":96,"idle_secs":36,"fullscreen":true,"sampled_mono_ms":0,"level":"freeze"}
{"cpu_pct":0.0,"mem_avail_pct":61.6,"on_ac_power":true,"battery_pct":96,"idle_secs":36,"fullscreen":true,"sampled_mono_ms":0,"level":"freeze"}
{"cpu_pct":0.0,"mem_avail_pct":61.6,"on_ac_power":true,"battery_pct":96,"idle_secs":36,"fullscreen":true,"sampled_mono_ms":0,"level":"freeze"}
```

退出码均为 0；不带 `--json` 时同一数据输出 8 行 `key: value`。`sampled_mono_ms` 恒 0 是因为每个 CLI 进程只采一次（进程内单调起点）。

### 5.4 与系统工具对照

| 指标 | 本采样器 | PowerShell / 系统工具 | 偏差 | 结论 |
|---|---|---|---|---|
| 可用内存占比 | `mem_avail_pct=61.6` | `Win32_OperatingSystem`：FreePhysicalMemory/TotalVisibleMemorySize = 60.5%（同分钟测量） | +1.1 pp | 对齐（容差 ±2 pp） |
| 电池 | `battery_pct=96, on_ac_power=true` | `Win32_Battery`：EstimatedChargeRemaining=96、BatteryStatus=2（接电） | 0 | 对齐 |
| 空闲秒数 | `idle_secs=36` | `GetLastInputInfo`+GetTickCount（PowerShell P/Invoke）=45（稍后测量） | 相差 9 s | 对齐（两次测量本身间隔数秒，同向递增） |
| 全屏 | `fullscreen=true` | `SHQueryUserNotificationState` 原始值 = 2（`QUNS_BUSY`，HRESULT=0x0） | 0 | 与 API 一致；见限制 2 |
| CPU | `cpu_pct=0.0`（单次进程） | `Get-Counter '\Processor(_Total)\% Processor Time'` 4 个 1 s 样本：42.4 / 41.1 / 47.9 / 40.8 | 不可比 | 首次差分无基准（见限制 1）；同进程 800 ms 后二次采样 = **40.5**，落在对照区间（40.8–47.9）内 |

CPU 差分补充证据（预热用例单跑、同时跑 Get-Counter）：

```
telemetry warmup: first_cpu_pct=0.0 second_cpu_pct=40.5 (second covers ~800ms)
GetCounter_cpu_pct=42.4 / 41.1 / 47.9 / 40.8
```

### 5.5 采样成本（单次 `sample()`）

用 C# 空循环各跑 2000 次（避开 PowerShell 每次调用的 ~40 µs 开销），再按同样的顺序拼成一次完整采样：

| 系统调用 | 实测（本机） |
|---|---|
| `GetSystemTimes` | ≈66 µs |
| `SHQueryUserNotificationState` | ≈138 µs |
| `GlobalMemoryStatusEx` | ≈0.5 µs |
| `GetSystemPowerStatus` | ≈0.5 µs |
| `GetLastInputInfo` + `GetTickCount` | ≈0.1 µs |
| 完整一次采样（C# 同序列） | ≈355 µs |
| 完整一次采样（Rust `sample()`，100 次均值） | 306 µs（debug）/ 343 µs（release） |

结论：成本几乎全部在系统调用本身（**GetSystemTimes 66 µs + SHQuery… 138 µs**），Rust 侧
零分配、无循环、无额外开销。**50 µs/次 的设计目标在本机不可达**；按 1 Hz 采样折算约
0.03% 单核 CPU（远低于 M2 的 0.5% 预算），见限制 9 的降频建议。

## 6. 已知限制

1. **首次 CPU 恒 0**：差分需要上一次累计时间。单次 CLI 进程永远读到 0；T2.2 的采样线程应
   预热（丢弃第一次样本）或保证间隔 ≥ 采样周期。不要在 CLI 里加 sleep 换取「好看的数字」。
2. **全屏判定依赖 SHQueryUserNotificationState 的环境语义**：本机实测恒返回
   `QUNS_BUSY(2)`（文档语义：有全屏应用或启用了演示设置；远程/VM 环境也可能报 BUSY）。
   按本切片规格 BUSY 计入 fullscreen，于是本机 `level_for` 恒为 freeze。
   **T2.2 需要决策**：是否把 `QUNS_BUSY` 单独降级为 Eco 加重项、只让
   `QUNS_RUNNING_D3D_FULL_SCREEN`/`QUNS_PRESENTATION_MODE` 触发 Freeze；
   或叠加「持续 N 秒」+ CPU 对照后再判 Freeze，避免误冻结索引。
3. **哨兵值**：AC=255（未知）按接电、电池=255（未知）按 None，不会误触发 Eco。
4. **采样粒度**：本模块只提供单次采样；1–2 s 节奏与差分窗口由 T2.2 采样线程决定
   （建议窗口 ~1 s，与 Get-Counter 默认一致）。空闲/内存是瞬时值，无平滑。
5. **GetTickCount 回绕**：32 位毫秒约 49.7 天回绕，已用 `wrapping_sub`；回绕窗口内正确。
6. **非 Windows 未实现**：只返回默认值保证编译，`sample()` 在 macOS 上恒为「空闲、接电、无全屏」。
7. **只覆盖当前交互会话**：GetLastInputInfo / SHQuery... 都是会话级；其他用户/服务会话不可见。
8. **未接线**：qos.rs / index.rs 零改动，`stats()` 目前没有 qos 级别字段（留给 T2.2）。
9. **采样成本超设计目标**：本机实测 306 µs（debug）/ 343 µs（release）/ 355 µs（C# 同序列）。
   根因是系统调用本身贵，不是我们的代码：C# 空循环拆分测得 `GetSystemTimes` ≈66 µs、
   `SHQueryUserNotificationState` ≈138 µs，其余 4 个 <1 µs。50 µs 目标在本机不可达；
   T2.2 若必须压成本，可把场景查询降频（如每 3–5 次采样查一次 `fullscreen` 并缓存），
   或只在状态机切换评估时查场景。1 Hz 采样下 0.03% CPU，远低于 M2 的 0.5% 预算。

## 7. 下一步（T2.2）

- 采样线程：固定最低优先级、1–2 s 一次；**预热丢弃首个 CPU 样本**；失败保持上一档（fail-safe）。
- 状态机：升级需持续 5 s、降级立即；Freeze 退出需连续 5 s 低于阈值；驻留时间与环形诊断缓冲
  （最近 32 条：时间、档位、原因、遥测快照），供 `stats()` / GUI 读。
- `RUST_SEEK_QOS_FORCE=turbo|balanced|eco|freeze` 覆盖（测试/排障，禁止与自动混用）。
- 先决策限制 2（QUNS_BUSY 的处理），再接线 `qos.rs`（档位 → 线程数/限速/发布节奏）与
  `index.rs`（发布间隔、全盘巡退避、Freeze 下暂停发布）。
- 验收沿用 M2 出口条件：mock 采样输入下四档全路径、实机 10 分钟无 panic、自身 CPU 开销可忽略。

## 8. 改动文件

- 新增 `src/telemetry.rs`（采样器 + 分类 + 12 条单测）
- `src/lib.rs`：注册 `pub mod telemetry;`
- `src/cli.rs`：`Mode::Telemetry` / `--telemetry` / usage
- `Cargo.toml`：windows-sys 追加 4 个 feature（无新依赖）
- 新增 `docs/optimization/M2-progress.md`（本文）
- 未改：`src/qos.rs`、`src/index.rs`、`src/mcp.rs`、`src/app.rs`（T2.2 再接）
