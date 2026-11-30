# M2 · 闭环自适应 QoS（系统遥测 → 四档状态机）

> 验收门槛：高负载下自身 CPU ≤ 2%、前台耗时增幅 ≤ 3%、空闲自动加速合并；任何档位切换都有可观测原因。
> 依赖：M1.4 `index::stats()`（暴露 qos 级别）；基线见 [baseline.md](./baseline.md)。

## 1. 现状与证据

- `src/qos.rs` 是**静态**策略：`set_background()`/`set_polite()` 按线程降档（`qos.rs:26/42`），Windows 用 `THREAD_MODE_BACKGROUND_BEGIN` + `MEMORY_PRIORITY_VERY_LOW`（`qos.rs:104-128`），后台线程数固定 `num_cpus/2` 夹在 2–8（`qos.rs:130-140`），限速固定 30,000 dirs/s（`qos.rs:142-176`），发布间隔固定 120 s（`index.rs:1288`），全盘巡退避固定 300 s（`index.rs:1340`）。
- 没有任何系统状态输入：不知道用户是否在全屏游戏/视频会议、是否电池供电、磁盘是否已被别的进程打满、内存是否吃紧。
- 发布仍是整份缓存重写（M1.1 的 Delta 会大幅缓解；M2 负责「写盘节奏」本身）。
- 空闲/高负载时策略不变：空闲不加速（合并/校对拖到下一次查询）、高负载不主动退让到 0。

## 2. 设计

### T2.1 系统遥测采样器（1–2 s 一次，零分配）
- CPU：`GetSystemTimes` 两次采样差分（全系统利用率）+ `NtQuerySystemInformation(SystemProcessorPerformanceInformation)`（可选，单核热点）。
- 内存：`GlobalMemoryStatusEx` 的 `ullAvailPhys`/装载率。
- 电源：`GetSystemPowerStatus` 的 `ACLineStatus`、`BatteryLifePercent`。
- 用户空闲：`GetLastInputInfo` → 距上次输入秒数。
- 场景：`SHQueryUserNotificationState`（`QUNS_RUNNING_D3D_FULL_SCREEN`、`QUNS_PRESENTATION_MODE`、`QUNS_BUSY` 等）。
- 自身 I/O 压力：读/写耗时 EWMA（`Instant` 包住 `ReadFile`/`WriteFile` 批量点），磁盘队列拥塞代理指标。
- 采样线程本身固定最低优先级，单次采样 ≤ 50 µs；所有系统调用失败时保持上一档（fail-safe）。

### T2.2 四档状态机（带滞回与驻留）
| 档位 | 触发（满足 2 项持续 5 s） | 行为 |
|---|---|---|
| Turbo | 插电 + 空闲 ≥ 60 s + CPU < 15% + 无全屏场景 | 后台线程 ≤ 8、不限速、允许 compaction/全盘校对/发布 |
| Balanced | 默认 | 后台 2–4 线程、30k dirs/s、发布 120 s、Very Low I/O |
| Eco | 电池 < 30% 或 CPU > 70% 或自身 I/O 延迟 EWMA > 15 ms | 1–2 线程、3k dirs/s、暂停发布（仅内存 Delta）、延迟全盘巡 |
| Freeze | 全屏 D3D/演示模式/CPU > 90% 持续 10 s | 停止巡盘与发布（监听继续收事件，内存 Delta 允许增长到上限），负载回落 5 s 后回到上一档 |

- 滞回：升级需持续 5 s、降级立即（安全优先）；Freeze 退出需连续 5 s 低于阈值。
- 环境变量覆盖（测试/排障）：`RUST_SEEK_QOS_FORCE=turbo|balanced|eco|freeze`（禁止与自动混用）。
- 每次切换写入环形诊断缓冲（最近 32 条：时间、档位、原因、遥测快照），由 stats/GUI 读取。

### T2.3 分块平滑发布
- `publish_cache` 已按 1 MB 分块；扩展为 4 MB 块 + 块间让出（`sleep(2ms)` 或 `YieldProcessor` 批量），每 `N` 块 fsync 一次；Freeze 档在块边界暂停（原子性由「临时文件 + rename」保证，暂停不破坏一致性）。
- 发布总量由 M1.1 Delta 降到 KB–MB 级后，本任务主要是「节奏」而非「体积」。
- 发布必须仍受 `publish` 租约与跨进程 `publish-stamp` 约束。

### T2.4 内存自适应
- 可用物理内存 < 15% 或自身 WS > 阈值（如 1.2 GB）时：主动 `EmptyWorkingSet` 释放 mmap 页、清理已合并的 Delta 冗余、缩短空闲回收时间（现有 `idle_release_secs`）；内存恢复后回正常。
- 不为「省内存」牺牲正确性：释放后按需重映射缓存文件。

## 3. 任务卡

| ID | 任务 | 文件 | 验收 | 风险/回滚 |
|---|---|---|---|---|
| T2.1 | 遥测采样器 + 单测（可用注入假数据） | qos.rs（新 telemetry 子模块） | 采样函数在 mock 输入下输出确定档位；实机采样 10 分钟无 panic、CPU < 0.5% | 低危 |
| T2.2 | 状态机 + 滞回 + 诊断缓冲 | qos.rs / index.rs | 单测覆盖 4 档 × 边界 × 滞回；`stats.qos_level` 反映当前档 | 中危；`QOS_FORCE` 可关闭 |
| T2.3 | 分块发布节奏 | index.rs `publish_cache` | 发布期间单次写 ≤ 4 MB、块间让出；Freeze 下可在块边界暂停且缓存不损坏（单测 + 手工断点） | 中危；保留旧写路径开关 |
| T2.4 | 内存自适应 | index.rs / qos.rs | 模拟低内存（`RUST_SEEK_FORCE_LOWMEM=1`）下 WS 下降 ≥ 200 MB，查询仍正确 | 低危 |

## 4. 验收（M2 出口条件）

1. 单测：状态机全路径（含滞回、fail-safe、强制档位）、采样器解析、分块发布的暂停/恢复。
2. **干扰对照实验**（脚本 `scripts/acceptance/qos_interference.ps1`）：同一 `cargo build` 冷构建 3 次，分别在「rust-seek 空闲」「rust-seek 全盘巡 + 发布」下执行，编译耗时增幅 ≤ 3%；同时采样 rust-seek 进程 CPU（`GetProcessTimes` 差分）平均 ≤ 2% 总量。
3. 高负载注入（16 线程忙循环 + 持续写盘）：3 s 内进入 Eco/Freeze；注入停止后 10 s 内恢复 Balanced/Turbo。
4. 空闲 60 s 后 30 s 内完成一次积压合并（stats 的 `delta_len` 回落到 < 5,000）。
5. 发布写盘总额：1000 次变更场景 ≤ 20 MB（与 M1.5 联合验收）。
