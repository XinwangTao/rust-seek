# M5 · 卡顿排查速查表（stats.json / qos.json 观测项）

> 用途：下次「rust-seek 又卡了 / 又吃 CPU 了 / 看起来安静但其实死了」时，按这份表两分钟内判方向。
> 事实来源：2026-12-09 对照 `src/index.rs`（`IndexStats`、`journal_compact_due`、`JournalState`）、
> `src/qos.rs`（`snapshot_json`、`SelfIoMeter`）、`src/main.rs`（`publish_state_snapshot`）逐项核对。
> 行号会变，**字段名与函数名才是锚点**。

## 0. 文件在哪、多久更新（先读这一节，否则一定误判）

- 状态目录：`%LOCALAPPDATA%\rust-seek\`；验收/隔离时用 `RUST_SEEK_STATE_DIR` 整体覆盖，`LOCALAPPDATA` 亦可覆盖。
- `stats.json` / `qos.json` 由 GUI 写者进程写（`main.rs::publish_state_snapshot`），内存侧 1 s 更新一次，
  但**落盘被节流到 ≤1 次/60 s**（`telemetry::STATE_PERSIST_MIN_INTERVAL_MS=60_000`）。
  ⇒ 「文件里数分钟没变」**不能**当成「进程没在动」；也可能只是没到落盘点。
- `journal-v1.txt` / `index-v1.delta` / `index-v1.bin` / `publish-stamp` 是**实时文件**，判前进性优先看它们的 size/mtime。
- 2026-12-08 事故的教训：当时 stats 三连不变被当成「已收敛」，实际是**维护停摆**。

## 1. stats.json 新增字段（本次为排查而加，`IndexStats`）

| 字段 | 含义 | 正常 | 出问题的样子 / 下一步 |
|---|---|---|---|
| `journal_bytes` | `journal-v1.txt` 当前字节数 | 远小于 `journal_cap`，且随压缩回落 | **贴着 `journal_cap` 不再回落** = 压缩没发生或压缩完仍超限 ⇒ 看 `compactions` 是否增长、`journal_base` 是否跟着涨 |
| `journal_cap` | journal 硬上限，固定 `8 MiB = 8,388,608 B` | 恒定 8388608 | 若 `journal_bytes > journal_cap`（曾实测 8,391,075 B，超 2,467 B）= 已越过上限 ⇒ 旧实现的「溢出即 NEED_FULL_SCAN + return」把日志溢出升级成整盘重扫 |
| `journal_base` | 该日志的**压缩基线**（上次压缩/重置后的长度；进程首次接触时取磁盘现长，重启不失忆） | 与 `journal_bytes` 同步台阶式上移 | `journal_bytes - journal_base` 长期只涨不落 = 这一轮在持续膨胀；基线不走 = 压缩判定没触发 |
| `need_full_scan` | 索引自认**不完整**。true ⇒ 零命中查询会走兜底全盘遍历 | 大部分时间为 `false` | **长期 true** = 增量通道（监听/journal/delta）不可信；此时即使仍会消费脏队列，零命中查询也会明显变慢。和 `journal_bytes` 卡顶一起出现 = 2026-12-08 那种死锁形态 |
| `dirty_dropped_total` | 因排除前缀 / 系统目录 / 噪声目录名被丢弃的脏事件**累计数** | 缓慢增长无所谓 | 只做观测、不参与判定。**>0 说明入口过滤在生效**（好事）；它涨得快通常意味着 churn 很大，结合 `rate_limited` / `churn_cooling` 看 |
| `dirty_overflowed_total` | 脏队列**溢流被折叠**的新事件累计数 | 0 或极少 | 增长 ⇒ 监听已丢事件，靠全盘巡兜底；通常与 `need_full_scan=true` 同时出现 |

配套旧字段（同一次事故里最有用的四个）：`pending_dirty`（积压脏目录数，长期 >5000 = 追不上）、
`publish_count` / `publish_bytes`（长时间不涨 = 没发布）、`compactions`（长时间不涨但 journal 卡顶 = 压缩没跑）、
`sweeps_deferred` / `rate_limited` / `churn_cooling`（都涨 = 维护在自我退避）。

## 2. journal 压缩判据（决定「写放大」还回不回来）

`journal_compact_due(len, base_len, last_compact)`：三个条件同时满足才压缩。

1. `len > 1 MiB`（`JOURNAL_COMPACT_BYTES`，绝对下限）；
2. `len >= base + max(base/2, 256 KiB)`（**相对增长**，摊到每次 append 就是 O(新增)）；
3. 距上次压缩 ≥ **30 s**（`JOURNAL_COMPACT_COOLDOWN`，防突发 churn 一秒内连跨多级台阶）。

触发阈值上界被 `cap - 64 KiB` 夹住（`compact_trigger_ceiling`）——否则 `base` 接近上限时
「永远等不到 trigger」会与「撞上限」叠成永久 trap。撞上限时**先压缩再继续**，不再提前 return。

看盘上是否正常：`journal_bytes` 应在接近阈值后**成台阶回落**；只有单调上涨且 `compactions` 不动 = 判据没生效。

## 3. qos.json（为什么降档 / 为什么没降档）

- `level`：`turbo` / `balanced` / `eco` / `freeze`；`quns_state`：`SHQueryUserNotificationState` 原始值
  （**本机恒为 2=QUNS_BUSY，所以 `fullscreen=true` 不代表真全屏**；真全屏是 3、演示模式是 4）。
- `self_io_bps`：自身写 I/O 的 EWMA（B/s）；`self_io_overloaded`：是否已判过载。
  判据：EWMA > **2 MB/s** 连续 **≥3 s** ⇒ 在既有档位之上再降一档到 Eco（绝不进 Freeze）。
  这两个字段就是「写放大时 QoS 有没有看见自己」的直接证据。
- `switches[]`：最近 8 条切换，`reason` ∈ `freeze_enter` / `freeze_exit` / `conservative_immediate` /
  `eager_upgrade_5s` / `freeze_escape_30min` / `self_io_overload` / `force`。
  短时间成对出现 `freeze_enter`→`freeze_exit` = 档位抖动（2026-12-08 实测每 6 s 一次）；`self_io_overload` 反复出现 = 写放大被自省抓到。
- 注意落盘节流同为 60 s：档位可能已经变了，文件里还是旧的。

## 4. 三步判方向

1. **高 CPU / 高写盘**：看 `journal_bytes`、`journal_bytes - journal_base`、`compactions`、`publish_bytes`。
   差值持续涨 + `compactions` 不涨 = 写放大 / 压缩判据失效。
2. **低 CPU / 低写盘**：**不要当正常**。看 `need_full_scan`、`pending_dirty`、`publish_count` 是否增长，
   以及 journal / delta / publish-stamp 的 mtime 是否在动。都不动 = 停摆（比高占用更坏，因为门会误判成 PASS）。
3. **要结论**：别靠肉眼，跑门禁——`pwsh -NoProfile -File scripts/run-gate.ps1 -SkipBuild`
   （整机 CPU ≤2%、≤0.10 核、写 ≤0.5 MB/s、三条静默 + 前进性 + journal 增长收敛；0 通过 / 1 不通过 / 2 测不了）。
   实验性的干扰对照见 `scripts/acceptance/qos_interference.ps1`（M2 §4）。

## 5. 已知的判读陷阱

- `stats.json` 是**诊断旁路，不是实时指标**（≤60 s 一次）；判前进性用实时文件。
- `qos.json` 的 `fullscreen=true` 在本机几乎恒真（QUNS_BUSY 恒返回 2），不能当「用户在全屏」的证据。
- `dirty_dropped_total` 增长是**过滤生效**，不是故障；真正的故障信号是 `dirty_overflowed_total` 增长。
- `need_full_scan` 长期 true 时「不写 journal / 不发布」不等于省电模式，是增量通道失效。

## 6. 已知失效引用清单（只报告，本任务不修；下次整理知识库时处理）

全 `docs/**/*.md` 扫描 `scripts/…` / `docs/…` 路径后，仅以下 6 条不存在（2026-12-09 核对）：

- `scripts/acceptance/run-gate-t11j.ps1` ← `FINAL-ACCEPTANCE.md`（唯一带目录的失效引用；`scripts/acceptance/qos_interference.ps1` 已于本次补上）
- `run-t41-isolated.ps1` ← `FINAL-ACCEPTANCE.md`；`run-bootcheck.ps1` / `run-e2e-q.ps1` ← `M4-progress.md`；`measure.ps1` / `pages.ps1` ← `M3-progress.md`
- `docs/archify/*_workflow.html`（8 个 ≈700 KB 过程产物）**不引用任何仓库路径**，故不在清单内；它们与上述过程文档均**不改不删**。
