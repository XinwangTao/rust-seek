# M2 · 闭环自适应 QoS（系统遥测 → 四档状态机）

> 验收门槛：高负载下自身 CPU ≤ 2%、前台耗时增幅 ≤ 3%、空闲自动加速合并；任何档位切换都有可观测原因。
> **口径分层（2026-12-09 裁决，见 §4.2）**：≤3% 适用于「**稳态增量巡 + 发布**」——日常反复发生的场景；
> 「**首次全盘建库 + 发布**」单独记一条**已知缺口**，当前实测 18.90%，不是「已接受」，也不拿它去改 3% 这条红线。
> 依赖：M1.4 `index::stats()`（暴露 qos 级别）；基线见 [baseline.md](./baseline.md)。

## 0. 原设计 vs 实际实现（2026-12-09 校对：`src/qos.rs` / `src/telemetry.rs` / `src/main.rs`）

> 本文件是**设计**文档。下表只记「设计写的」与「代码实际做的」的差异；§2.2 与 §4 已按实际实现改写。
> 行号会随实现变动，**常量名 / 函数名才是稳定锚点**。
> **第 3 / 4 / 5 条是设计稿残留**：照着设计稿去改代码，会把已经修好的行为改回去——改之前先看下表的「实际实现」列。

| # | 设计原文 | 实际实现 | 结论 |
|---|---|---|---|
| 1 | 采样 1–2 s 一次（T2.1） | `qos-sampler` 独立线程每 **1 s** 跑一次 `qos::tick()`（`main.rs`） | 比设计更快，无问题 |
| 2 | 每次采样/切换都落盘 | `publish_state_snapshot()` 被 `telemetry::state_persist_due` 节流到 **≤1 次/60 s** 写 `qos.json` / `stats.json`（`STATE_PERSIST_MIN_INTERVAL_MS=60_000`），内存侧仍 1 Hz | **原设计隐含 1 Hz 落盘正是写放大来源之一**，已改。读文件时注意最多滞后 60 s |
| 3 | 四档改变线程数（Turbo ≤8 / Eco 1–2 条） | 后台线程数与档位**无关**：`num_cpus/2` 夹 2–8（`RUST_SEEK_BG_THREADS` 可覆盖）；档位只改 pace 倍数与维护 stride | **与实现不符**，见 §2.2 |
| 4 | Eco「自身 I/O **延迟** EWMA > 15 ms」 | 实现的是自身**写吞吐** EWMA（`SelfIoMeter`，α=0.3）> 2 MB/s 且连续 ≥3 s，只降一档到 Eco、不进 Freeze | 指标换了，行为更保守 |
| 5 | Freeze「持续 10 s」才进 | 真全屏(QUNS 3/4) 与 CPU≥90 **立即**进；只有 `QUNS_BUSY`(2) 误判路径的「CPU>50」子条件需持续 5 s（`FREEZE_VALVE_CONFIRM_SECS`）；10 s 是**退出侧最低驻留**（`FREEZE_MIN_DWELL_SECS`） | 进出两侧各一条护栏，见 §2.2 |

## 1. 现状与证据

- `src/qos.rs` 是**静态**策略：`set_background()`/`set_polite()` 按线程降档（`qos.rs:26/42`），Windows 用 `THREAD_MODE_BACKGROUND_BEGIN` + `MEMORY_PRIORITY_VERY_LOW`（`qos.rs:104-128`），后台线程数固定 `num_cpus/2` 夹在 2–8（`qos.rs:130-140`），限速固定 30,000 dirs/s（`qos.rs:142-176`），发布间隔固定 120 s（`index.rs:1288`），全盘巡退避固定 300 s（`index.rs:1340`）。
- 没有任何系统状态输入：不知道用户是否在全屏游戏/视频会议、是否电池供电、磁盘是否已被别的进程打满、内存是否吃紧。
- 发布仍是整份缓存重写（M1.1 的 Delta 会大幅缓解；M2 负责「写盘节奏」本身）。
- 空闲/高负载时策略不变：空闲不加速（合并/校对拖到下一次查询）、高负载不主动退让到 0。
  > **2026-12-09 更正**：这一条描述的是「M2 开工前」的现状。现在已经有动态闭环（`qos.rs` 四档 + 遥测 + 自身 I/O 自省），实际行为见 §2.2；上面关于线程数/限速/间隔的常量也已被档位倍数（`pace_factor`）与维护 stride 取代。

## 2. 设计

### T2.1 系统遥测采样器（1–2 s 一次，零分配）
- CPU：`GetSystemTimes` 两次采样差分（全系统利用率）+ `NtQuerySystemInformation(SystemProcessorPerformanceInformation)`（可选，单核热点）。
- 内存：`GlobalMemoryStatusEx` 的 `ullAvailPhys`/装载率。
- 电源：`GetSystemPowerStatus` 的 `ACLineStatus`、`BatteryLifePercent`。
- 用户空闲：`GetLastInputInfo` → 距上次输入秒数。
- 场景：`SHQueryUserNotificationState`（`QUNS_RUNNING_D3D_FULL_SCREEN`、`QUNS_PRESENTATION_MODE`、`QUNS_BUSY` 等）。
- 自身 I/O 压力：读/写耗时 EWMA（`Instant` 包住 `ReadFile`/`WriteFile` 批量点），磁盘队列拥塞代理指标。
  > **实现偏差**：实际只做了「自身**写吞吐** EWMA」（`SelfIoMeter`，2 MB/s × 3 s），没有 `ReadFile`/`WriteFile` 耗时 EWMA，也没有读侧指标。见 §2.2。
- 采样线程本身固定最低优先级，单次采样 ≤ 50 µs；所有系统调用失败时保持上一档（fail-safe）。

### T2.2 四档状态机（滞回 + 驻留 + 自身 I/O 自省）

设计阶段只写了「四档 + 滞回」。**实际实现**（`qos.rs`，2026-12-09 核对）：

| 档位 | 实际触发（`telemetry::level_for` + `qos::effective_level`） | 实际行为 |
|---|---|---|
| Turbo | 接电 + 距上次输入 ≥60 s + CPU <15% | `pace_factor=0` ⇒ 后台巡盘**不限速**；维护 stride 1（30 s 一轮） |
| Balanced | 默认 | pace ×1（默认 30,000 dirs/s）；stride 1 |
| Eco | 非接电且电池 ≤30%；或 CPU ≥70%；或可用内存 <10%；**或自身写 I/O 过载**（见下） | pace ×10（≈3,000 dirs/s）；维护 stride 2（60 s 一轮） |
| Freeze | 全屏（QUNS 3=D3D 全屏 / 4=演示模式）或 CPU ≥90%；或 `QUNS_BUSY`(2) 误判路径下 idle<30 s / CPU>50% 且该子条件**持续 ≥5 s** | pace ×100；维护 stride 4（120 s 一轮）；监听与内存 delta 继续 |

注意：**档位不改变后台线程数**，只改变 pace 倍数与维护 stride（`main.rs` 的 `stride` 表 1/2/4）。线程数是核数决定的，见 §0 第 3 条。

必须一起读的三条护栏（设计文档原先没有，均为 2026-12-08 事故后补）：

- `FREEZE_MIN_DWELL_SECS = 10`：进 Freeze 后**至少驻留 10 s** 才允许退出。本机 `SHQueryUserNotificationState` 恒返回 `QUNS_BUSY`(2)，旧逻辑进出都只看 5 s 窗口 ⇒ 实测 eco↔freeze **每 6 s 翻一次**（`qos.json` 里 `freeze_enter`/`freeze_exit` 成对出现，cpu 在 34–60 漂移）。
- `FREEZE_VALVE_CONFIRM_SECS = 5`：只对 `QUNS_BUSY` 误判路径的「CPU>50 → Freeze」子条件要求持续 5 s，确认期内先按 Eco 让路。真全屏(3/4)、CPU≥90、idle<30 仍**立即**退让。
- `FREEZE_ESCAPE_SECS = 30 min` + `FREEZE_HOLDOFF_SECS = 5 min`：连续 Freeze 30 min 强制 Escape 到 Eco，之后 5 min 内不许再进 Freeze——防 QUNS 卡死把维护永久冻死（2026-12-08 的停滞形态就是「维护不再动，但 CPU/I-O 看着很低」）。另有 30 min 护栏兜底「假全屏」误判。

自身写 I/O 自省（`SelfIoMeter` + `self_io_tick`，`qos.rs`）：

- 数据源 `telemetry::process_write_bytes()`（本进程 `WriteTransferCount`）1 s 差分得瞬时写速率 → EWMA(α=0.3)；
- 连续 ≥3 s 超 **2 MB/s** 判过载 ⇒ 在既有档位**之上再降一档**（Turbo/Balanced → Eco），reason 记 `self_io_overload`，**绝不因此进 Freeze**（写放大是自己的问题，用降自己的节奏治，不能用停维护治）；
- 采样源不可用 ⇒ 视为「不过载」，绝不误降档。

滞回与强制：往保守切**立即**；往恢复激进切需连续 5 s（`HYSTERESIS_SECS`），退出 Freeze 还要过 10 s 驻留。`RUST_SEEK_QOS_FORCE=turbo|balanced|eco|freeze` 或 `qos::force()` 可锁定档位；强制下仍采样但不跑自动转换。

`qos.json`（`%LOCALAPPDATA%\rust-seek\qos.json`，`RUST_SEEK_STATE_DIR` 可覆盖）实际字段：

- `level` / `cpu_pct` / `mem_avail_pct` / `on_ac_power` / `battery_pct` / `idle_secs` / `fullscreen` / `quns_state` / `sampled_unix`；
- **`self_io_bps`**：自身写 I/O 的 EWMA（字节/秒）；**`self_io_overloaded`**：是否已判过载（这两个字段设计时没有）；
- `switches`：最近 8 条切换（环形缓冲保留 32 条），`reason` ∈ `freeze_enter` / `freeze_exit` / `conservative_immediate` / `eager_upgrade_5s` / `freeze_escape_30min` / `self_io_overload` / `force`。
- 文件落盘**≤1 次/60 s**：里面的数字最多滞后 60 s，「qos.json 没变」不等于「没在采样」。

- 环境变量覆盖（测试/排障）：`RUST_SEEK_QOS_FORCE=turbo|balanced|eco|freeze`（禁止与自动混用）。
- 每次切换写入环形诊断缓冲（最近 32 条：时间、档位、原因、遥测快照），由 stats/GUI 读取。

### T2.3 分块平滑发布（2026-12-10 已实现）
- `publish_to` 仍按 1 MB 块搬运（锁内只拷一块、锁外写），每 `PUBLISH_SYNC_BYTES` 一次 `flush+fsync`；块数 ≈ 缓存/1MB（766MB ≈ 730 块）。
- **忙时推迟**（`publish_pace_allows_start` → `publish_gate_decision`）：QoS = Eco/Freeze 时 `publish_cache` 直接 `return false` 并保持脏，**不碰缓存路径/发布租约**（零磁盘、零锁文件），下一轮维护再试；stats 增 `publish_deferred`。
- **块边界让出**（`publish_yield_at_chunk_boundary`）：仅在 Freeze 档每写完一块 sleep 一片（`RUST_SEEK_PUBLISH_PAUSE_MS`，默认 2 ms），单次发布累计让出硬上限 `RUST_SEEK_PUBLISH_MAX_PAUSE_MS`（默认 5000 ms），stats 记 `publish_paused_ms`。暂停发生在**索引锁外**（只持串行发布锁 + 跨进程发布租约），内容变了走既有 `CONTENT_GEN` stale 作废，原子性仍由「临时文件 + rename」保证。
- **有界不饿死**：连续推迟 ≥ `RUST_SEEK_PUBLISH_MAX_DEFER_SECS`（默认 600 s）后强制放行一次（`publish_deferred_bounded`）；维护轮 `persist_if_dirty` 增加重试入口，判据是「有被推迟的发布」（`PUBLISH_DEFER_PENDING`）而**不是**代数差——delta append 会把 `SAVED_GEN` 追平，但 base 文件可能压根没写出来。大表先过忙时门再 materialize/compaction，绝不把 700 MB 重写打在忙时。
- **回退开关**：`RUST_SEEK_PUBLISH_PACE=0|false|off` ⇒ 门恒放行、不暂停、不启用维护轮重试，行为等同旧实现。
- 发布仍受 `publish` 租约与跨进程 `publish-stamp` 约束（串行发布 / 代数一致 / 租约 / 临时文件+原子 rename 四条不变量均未改动）。
- **边界口径**（复核推演，2026-12-10 独立审查）：推迟上限保证「每 ≤600 s 至少放行一次尝试」，暂停上限保证「单次发布让出 ≤5 s（请求预算；实际 sleep 可能被调度器拖长，但记账用真实耗时、不会继续追加）」；两者叠加 ⇒ 缓存最长陈旧 ≈ 600 s + 120 s（`RUST_SEEK_PUBLISH_SECS` 定时发布下限）+ 30 s（维护轮节奏）。已知窄窗口：`BoundedProceed` 会把推迟链清零，若随后的租约获取失败，则下一次仍要再等一个推迟窗口（租约是短持有，实测未触发）；`publish_to` 成功会清 `PUBLISH_DEFER_PENDING`，若同进程另有线程在这次发布期间被推迟，标记会丢——但代数不等仍会让下一轮（≤120 s）补发，不构成饿死。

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
2. **干扰对照实验**（`scripts/acceptance/qos_interference.ps1`；本文件原引用的这条路径长期不存在，独立审计 2026-12-08 实测 `Test-Path=False`，2026-12-09 才补上）。**口径分两层，两种场景的差别就是「进程/索引是否已就绪」**：

   **2.1 稳态口径（红线，保留）：稳态增量巡 + 发布 ⇒ 编译耗时增幅 ≤ 3%。——2026-12-10 已实测 PASS。**
   这是日常真正反复发生的场景：进程已在跑、索引已建好，只处理增量变更 + 定期发布。脚本现已支持播种：`-SeedMode real-cache` 把一份**当前 exe 认的**收敛基座只读复制进隔离目录（真实缓存是 MAGIC v6、当前 exe 只认 v8/v7/v5/v4，所以脚本先只读探测、判废后自动派生基座，JSON 里写 `seed_source=derived-cache` + `seed_rejected=CACHE_MAGIC_V6_UNSUPPORTED`），再用 churn 目录走真实「目录变更 → journal → delta → 发布」链路。
   - 实测（同一 exe，`exe_sha256=88E12FCC…`）：`-Samples 5 -SeedMode real-cache` ⇒ `BASELINE_MS=3395.2` / `INTERFERENCE_MS=3381.9` / **`SLOWDOWN_PCT=-0.39`（exit 0，PASS）**，`STEADY_STATE=True`。
   - 独立复核（verifier，另一 exe `90F93418…`，2026-12-10 12:46）：`BASELINE_MS=3397.3`（n=10）/ `INTERFERENCE_MS=3313.9`（n=5）/ **`SLOWDOWN_PCT=-2.46`（exit 0，PASS）**，`STEADY_STATE=True`；连续两轮符号一致（都为负）。
   - **分辨率要求**：`-Samples <= 2` 分辨不出 3%。同一脚本 `-Samples 2 -SeedMode real-cache` 本轮实测 `BASELINE_MS=3853.0`（n=4）/ `INTERFERENCE_MS=3267.9`（n=2）/ `SLOWDOWN_PCT=-15.19`（假阴性）。判定 3% 必须 `-Samples >= 5`（基线两轮合并 n ≥ 10）。
   - 同时记下方法学上限：本 harness 的基线**相位间漂移**可达 ±10%（同轮 `baseline-pre` 中位数 ≈3607 ms、`baseline-post` ≈3199 ms），与控制组实测 0.26% / 8.38% 的量级同阶 ⇒ 3% 阈值仍处在噪声边缘，符号（负）可信、「通过幅度」不可精确引用。

   **2.2 首次全盘建库 + 发布（已知缺口，不是已接受）：2026-12-10 独立复跑仍超门槛。**
   - 2026-12-09 首次量到：`-Samples 3 -SkipBuild` ⇒ `BASELINE_MS=3377.1`（n=6）/ `INTERFERENCE_MS=4015.4` / `SLOWDOWN_PCT=18.90` ⇒ **exit 1**；三次样本随扫描推进单调上升（3600.8 → 4015.4 → 4409.8 ms），撤除干扰后基线回到 3348 / 3475 / 3325 ms ⇒ 拖慢是**真实干扰**。
   - 2026-12-10 归因装置补齐后两次独立复跑（`-Samples 5 -SeedMode none`，冷启动口径）：
     | 轮次 | BASELINE_MS (n) | INTERFERENCE_MS (n) | SLOWDOWN_PCT | exit | rs_cpu_cores（中位/峰值） | 整机读 vs 写 MB/s | 磁盘忙读 vs 忙写 % |
     |---|---:|---:|---:|---:|---|---|---|
     | t1（12:04，`88E12FCC…`） | 3266.5 (10) | 3950.5 (5) | 20.94 | 1 | 4.229 | 40.96 vs 1.402 | 210 vs 1.36 |
     | t3 第 1 次（12:43，`90F93418…`） | 3217.0 (10) | 3342.0 (5) | 3.89 | 1 | 1.97 / 4.30 | 11.84 vs 9.54 | 552 vs 3.18 |
     | t3 第 2 次（13:03，`90F93418…`） | 3252.9 (10) | 3609.2 (5) | 10.95 | 1 | 4.655 / 5.73 | 20.54 vs 0.93 | 153 vs 1.06 |
   - **归因结论（证据等级：实测，不是推断）**：拖慢来自维护侧**元数据 `stat` 巡的读 I/O + CPU**，不是发布写盘。三条证据同向：① 进程自身 `Read/WriteTransferCount` 差分 ≈ 0（`rs_read_mb_s` / `rs_write_mb_s` 中位数 0.000–0.006 MB/s）⇒ 读的不是文件正文、是元数据；② 整机磁盘**忙读** 153%–552% vs **忙写** 1.06%–3.18%，同阶段整机写盘只有 0.93–9.54 MB/s（大头还是夹具自己的 cargo 构建写）；③ 稳态口径（2.1）整机写盘反而更高（中位 8.33 MB/s）却零拖慢（-2.46%）⇒ 写盘量本身不构成干扰。
   - T2.3 发布节奏**已落地**（见 §2 T2.3 与 §3 任务卡 T2.3），但按上面的归因，它治的是「发布写盘抢 I/O」这条**次要**路径，**不声称修掉 20.94%/10.95%**；本轮门禁仍为 **exit 1（FAIL）**，数字如实保留，不改口径、不改测法。
   - 幅度的可复现性有限：三轮分别 20.94% / 3.89% / 10.95%（同一条命令、同一台 32 核机器），相位内单次冷构建极差 ≈1 s（≈±16%），且 `baseline-pre` 与 `baseline-post` 存在约 10% 的单向漂移 ⇒ 只能断言「**冷启动干扰显著大于 3%**」，不能把某一轮的百分比当作稳定值。
   - 控制组（`RUST_SEEK_QOS_FORCE=freeze`，维护侧 pace ×100）：t1 3.28%、t3 8.67% / 9.28%——freeze 不是硬暂停，巡盘只是被限速（CPU 4.6 核 → 1.5 核），干扰仍在 ⇒ 与「巡盘读 I/O + CPU 是主因」一致；控制组数字同时受相位漂移污染，只作诊断、不参与红线。
   - **下一条是产品决策，不是代码缺陷**：自动 QoS 在 32 核上要整机 CPU ≥70% 才进 Eco，而「冷启动全盘建库」在 32 核机器上只吃 13%–20% 整机 CPU ⇒ 自动档位在整个建库期停留在 Balanced，T2.3 的忙时门与块边界暂停都不会触发。要真正压掉这 3%–20%，需要决定：降低建库期自身节奏（例如建库期主动限速/串行化 stat）、或给「首次建库」单独设一档（不按整机 CPU 判定），或接受该缺口。**本轮不改任何 QoS 阈值。**
   - 退出码：0 通过、1 超红线、2 测不了（缺 cargo / 缺 exe / 夹具编不过 / GUI 起不来 / 隔离失败 / 干扰态几乎零 CPU 且零写盘 / 样本不足）。测不了一律打印 `SKIP_REASON=`，绝不假装跑过。
   - CPU：脚本默认**只打印** `CPU_PCT_MACHINE` / `CPU_CORES`，不硬判 2%。原因：干扰态是它自己的全盘建库，在这上面硬套 2% 会把「首次建库」误判成回归；「整机高负载时让不让路」由 `scripts/run-gate.ps1` 的静默采样负责。要按本文件门槛判 CPU 时加 `-CpuLimitPct 2.0`。
3. 高负载注入（16 线程忙循环 + 持续写盘）：3 s 内进入 Eco/Freeze；注入停止后 10 s 内恢复 Balanced/Turbo。
4. 空闲 60 s 后 30 s 内完成一次积压合并（stats 的 `delta_len` 回落到 < 5,000）。
5. 发布写盘总额：1000 次变更场景 ≤ 20 MB（与 M1.5 联合验收）。

### 4.1 逐条判定（2026-12-10，含独立复核）

| # | 条目 | 判定 | 依据 |
|---|---|---|---|
| 1 | 状态机全路径 + 采样器 + 分块发布暂停/恢复单测 | **PASS** | `cargo test --release --lib` = 456 passed / 0 failed / 29 ignored（t2 新增 8 个发布节奏用例，冻结分支由 `force(Freeze)` 真实驱动） |
| 2.1 | 稳态口径干扰 ≤ 3% | **PASS（符号一致）** | 两轮独立：-0.39%（t1）/ -2.46%（t3）；`STEADY_STATE=True`；限制：n≥5，且 3% 仍处相位漂移噪声边缘 |
| 2.2 | 首次全盘建库 + 发布 ≤ 3% | **FAIL（已知缺口）** | 20.94% / 3.89% / 10.95%，三轮均 exit 1；归因已证主因 = 元数据 stat 巡读 I/O + CPU（4.2–4.7 核），发布写盘不是主因 |
| 3 | 高负载 3 s 内进 Eco/Freeze、停止后 10 s 恢复 | PASS（前期轮次实测 3.1 s / 6.6 s，本轮未复测） | `FINAL-ACCEPTANCE.md` §39 |
| 4 | 空闲 30 s 内清空积压 | 条件性成立 | 持续外部写入下不成立（安静时可清零），见 §40 |
| 5 | 发布写盘总额 ≤ 20 MB | 沿用 M1.5 结论（未在本轮重测） | 见 M1 文档 |

**M2 结论**：2.1 稳态红线转绿并有两轮独立证据；2.2 首次建库仍红，且归因证明它属于「建库期自身节奏 + 自动 QoS 阈值（32 核需整机 CPU ≥70% 才进 Eco）」的产品决策，不是发布路径的代码缺陷。T2.3 已实现且可一键回退，但**不声称**修掉 2.2。
