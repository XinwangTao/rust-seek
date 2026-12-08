# rust-seek 当日应急修复：对抗性审查 + 第一性原理审计

| 项 | 值 |
|---|---|
| 审计对象 | 分支 `perf/idle-write-amplification`，HEAD `f715953`（2026-12-08 20:04:58 提交的 journal 压缩补丁） |
| 行号基准 | **全部 `file:line` 均为 HEAD `f715953` 的行号**（用 `git show HEAD:src/…` 的**字面串匹配**逐条核出，见 §8.1；不依赖工作树，因为审计期间另一写者持续改动 `src/`）。`qos.rs`/`telemetry.rs` 的 HEAD 行号在正文中另标「HEAD」 |
| 审计时工作树 | 开始审计时（20:06）干净；复查时（20:16）已被另一写者改动成 6 个 modified + 2 个 untracked（`src/index.rs`、`src/main.rs`、`src/qos.rs`、`src/searcher.rs`、`src/telemetry.rs`、`src/usn.rs`、`scripts/run-gate.ps1`、`.github/workflows/ci-gate.yml`），见 §8.3 |
| 证据采集窗口 | 2026-12-08 20:06–20:20（Asia/Shanghai） |
| 证据性质 | **只读**：静态阅读 + `Select-String` + 读 `%LOCALAPPDATA%\rust-seek\` 下的 stats/qos/lease 文件 + 只读进程探针；未改 `src/`、未跑 `cargo`、未改动用户索引数据 |
| 标注约定 | 【实测】= 本次采集的机器事实；【推断】= 由源码结构必然导出的结论；【无法判定】= 现有证据不足，写明缺哪条 |

---

## 0. 结论摘要（TL;DR）

1. **补丁修对了症状，但把系统推进了一个不可恢复的坏态**：压缩判据改成几何台阶后，一旦「去重后的脏目录集合」让基线 `base` 超过 `cap/1.5 = 5,592,406 B`，压缩触发点就永远落在 8MB 硬上限**之后**，而 cap 检查（`index.rs:4016`）在压缩判定（`index.rs:4024`）之前 —— 日志必然卡死。本次现场就是这个形态：文件 **8,391,075 B**，比 cap 多 **2,467 B**。
2. **「CPU 从 165% 降到 26%/0.1%」不是修复，是停摆**【实测】：`pending_dirty` 70 秒内 4,790 → 5,901 → 7,385 **单调上涨**，`built_unix` 冻结在 19:52:55，`delta` 冻结在 18:45:18，`full_scans=0`，`publish_count=0`。
3. **根因不是租约、不是锁、不是忙等**：两把 lease 实测均无人持有（可独占打开）；进程 19 线程全部 park（0.93% 单核 / 0.06% 整机）——是**没有任何工作被允许执行**的结构性活锁，不是线程阻塞。
4. **活锁的三个闸门互相依赖**：journal 超 cap → `NEED_FULL_SCAN=true`（`index.rs:4016-4019`）；`NEED_FULL_SCAN=true` 时脏队列**唯一**的消费点被跳过（`index.rs:3448` 的 `if !NEED_FULL_SCAN` 包住 `3450` 的 `take_dirty`）；清 `NEED_FULL_SCAN` 的唯一后台通道被积压/退避静默拒绝（`index.rs:3262`、`3281`）。
5. **补丁的判据与「谁在写 journal」错配**：监听线程把**永不进索引**的目录也写进 journal —— `collect_changes`（`index.rs:4740`/`4753`）没有复用 `note_dirty_batch` 里的 `is_pruned` 过滤（`index.rs:4456`）。实测 journal 里 `F:/cache/temp` 占 **94,712 行**，这正是「去重集合本身 4.4MB→8.19MB」的来源。
6. **门禁 pourquoi 漏检**：M2 文档 §4.2 引用的 `scripts/acceptance/qos_interference.ps1` **不存在**（实测 `Test-Path=False`）；M4 红线只测「主线程」，而本次 CPU 花在监听/维护线程；新写的 `run-gate.ps1`（未提交）用「stats 连续 3 次不变」判稳态 —— 当前停滞态**恰好满足**，会报 SETTLED 然后 PASS。

---

## 1. 应急补丁 `f715953` 的缺陷（对抗视角）

补丁内容：`static JOURNAL_LAST_COMPACT_LEN: AtomicU64`（`index.rs:3974`），判据改为 `base + max(base/2, 256KB)`（`index.rs:4024-4036`），压缩/重置写盘后回写基线（`index.rs:4074`、`4147`）。

### D1 · 进程级全局 static 被任意 path 的调用污染（必现，测试面）
- 代码：`compact_journal_at(path, …)`（`index.rs:4051`）与 `reset_journal_at(path, …)`（`index.rs:4123`）都是 **path 参数化** 的，但回写的是一个**进程级** static（`index.rs:4074`、`4147`），二者之间没有任何 path/base 绑定关系。
- 触发条件：任何以「临时路径」调用它们的代码路径。仓里已经存在：`index.rs:11427`（`compact_journal_at(&path, 42, …)`，path 是 `temp_dir()`）、`index.rs:13954`、`13978`、`13998`（`reset_journal_at(&path, …)`，均为临时目录）。同一测试二进制里这些用例先跑，就会把临时文件长度写进 `JOURNAL_LAST_COMPACT_LEN`，之后生产路径拿到的是**别人的基线**。
- 【实测】`Select-String 'JOURNAL_LAST_COMPACT_LEN'` 全仓只有 2 处 store，均在这两个函数内 ⇒ 没有「按 cache 根区分」的机制。
- 另有更隐蔽的一处脱钩：首次写分支（`index.rs:4001-4013`）在头部不匹配时**整份重写**了 journal，却**不**更新基线 ⇒ 基线与磁盘文件从此不一致（可偏大也可偏小，偏差方向决定是「永不压缩」还是「每次压缩」）。
- 影响分级：生产单进程单 cache 根时，影响 = 一次错误压缩判定；但这是**测试可观察、生产不可解释**的类型 —— 未来任何多根（多 `LOCALAPPDATA`、便携模式、测试隔离）都会直接变成写放大或永不压缩。

### D2 · 重启后 `base=0` 失忆（每次冷启动退化）
- 代码：`index.rs:4028-4029`，`base==0` 时阈值退回绝对 `JOURNAL_COMPACT_BYTES = 1MB`。
- 触发条件：**每次进程启动**的第一次 append。现场 journal 的「去重后稳定体积」是 MB 级（本次 8.19MB、补丁前 4.4MB），必然 > 1MB ⇒ 冷启动后**第一笔 append 就触发一次全量读+排序+重写**（O(体积)），之后才回到几何台阶。
- 【推断】基线没有持久化：它不在 journal 头部（`index.rs:3975` 只定义 `#rust-seek-journal v1`），也没有伴随文件（grep 无第二处 store）⇒ 重启必然归零。
- 影响：单次成本不算大，但它证明补丁的「相对判据」只在**进程生命周期内**成立，工程上不闭环。

### D3 · 无时间/次数冷却 + 几何台阶与 cap 数学冲突（**本次卡死的直接原因**）
- 代码：`trigger = base + max(base/2, 256KB)`（`index.rs:4031`）；cap 检查在 **`index.rs:4016`，早于** 压缩判定。
- 触发条件与算术：当 `base ≥ 5,592,406 B` 时 `trigger = 1.5×base ≥ 8,388,609 B > cap(8,388,608 B)` ⇒ **压缩触发点永远落在 cap 之后，永不触发**；而 cap 检查会先命中并 `return`。因此 **`base` 一旦 ≥ 5.33 MiB，系统进入永久 trap**。
- 且 `compact_journal_at` 对**产出体积没有任何上限检查**（`index.rs:4063-4071` 直接写 `body`）：去重集合超过 5.33 MiB 时，**这一次压缩本身就把 journal 送进 trap**。
- 【实测】`journal-v1.txt = 8,391,075 B`，cap `= 8,388,608 B`，超出 **2,467 B**，mtime `19:41:32`。补丁前分支走「每次 append 都压缩」，不可能出现 >cap 的结果（`4016` 会拦住 append）；因此这次 `19:41:32` 的写入**只能是压缩产出**，而它写出了超 cap 的文件 ⇒ 与上述算术完全吻合。
- 无冷却的次生问题：几何台阶按「涨幅」触发，突发一轮带来 >50% 增量时会背靠背压缩（每次 O(体积)）；补丁没有「最小间隔」也没有「单轮只压一次」的节流。

### D4 · 撞 cap 后 `journal_append` 提前 return 的降级后果（把 bug 升级成不可恢复态）
- 代码：`index.rs:4016-4019` —— `len > JOURNAL_MAX_BYTES` 就 `NEED_FULL_SCAN.store(true)` 然后 `return`。
- 降级后果（三条，全部可验证）：
  1. **自武装**：写者每收到一批监听事件就调 `journal_append_dirty`（`index.rs:4753`），在 `F:/cache/temp` churn 下每秒数十次 ⇒ `NEED_FULL_SCAN` 被**每秒数十次**重新置真，没有任何「一次性」语义。
  2. **不可恢复**：能把日志缩小的路径只有 `reset_journal_at`，而它的两个调用点条件都很硬 —— `reset_journal_after_delta`（`index.rs:4117`→`2708`、`10690`，条件 `DeltaAppend::Ok`）与 `reset_journal_for`（`index.rs:8905`，条件**整份发布成功且 cache 路径相同**）。**没有任何路径能在 >cap 状态下修剪日志**；重启也不行（头部匹配后同样在 `4016` 返回）。
  3. **读者失去快路径**：`journal_replay_at` 对 `len > cap` 直接 `None`（`index.rs:4163-4165`）⇒ 所有只读 MCP 读者丢掉「毫秒级 overlay 回放」，零命中退回整盘遍历（这正是 T1.1a 花大力气消掉的 7.7 s 路径）。
- 一句话：补丁把「写放大」换成了「永久全扫 + 读者退化」，而且没有逃生门。

### D5 · 判据与写入方错配：给「永不进索引」的目录记账
- 代码：`collect_changes` 把每个变动目录 push 进 `batch`（`index.rs:4740`）并直接 `journal_append_dirty(&batch)`（`index.rs:4753`）；而 `note_dirty_batch` 在入队前有 `is_pruned` 过滤（`index.rs:4456`）。journal 写入点**没有**这道过滤。
- 【实测】journal 行分布：`F:/cache/temp` 94,712 行、`F:/projects/social-auto-upload` 14,127 行、`C:/Windows/WinSxS` 6,807 行。这些路径按 `src/searcher.rs` 的排除策略（`index.rs:6493-6497` 引用 `is_excluded_path`）永远进不了索引。
- 后果：journal 的去重集合被永久垃圾撑大 ⇒ 更快撞 D3 的 5.33 MiB 台阶；同时每次压缩都在排序/重写这些永不消费的行。
- 这是**根因级**失配：补丁把阈值改相对了，但没有先问「这些字节本来该不该存在」。

### D6 · 原子性/可见性细节
- `Ordering::Relaxed`（`index.rs:4026` load、`4074` store）：基线与文件内容之间没有 happens-before 保障；多线程 append 都走 `JOURNAL_LOCK`（`index.rs:4087`），所以**当前**不出错，但这是靠外层锁兜住的隐式契约，不是这个 static 自身的正确性。
- 压缩在 `JOURNAL_LOCK` 内做「整份读 + `sort_unstable` + 整份写」（`index.rs:4053-4071`），而读者 `journal_replay` 也要这把锁（`index.rs:4155`）⇒ 大日志压缩期间**所有读者被挡**；压缩成本从「写者自己的开销」扩散成「读者可见性抖动」。
- `compact_journal_at` 写失败时（`index.rs:4069` 的 `write` 失败分支）只删临时文件、**不回写基线**，但调用方已经 `return`（`index.rs:4035`）——本轮 dirty 集合丢失，且没有任何计数。dirty 集合的丢失只靠「journal 里已有目录」兜底，而这里恰好是「日志已超 cap」的场景。

---

## 2. 当前停滞的根因（为什么「CPU 降了」是假象）

### 2.1 实测状态快照（两次相隔 70 秒的独立采样）

| 指标 | 20:08:32 | 20:09:42 | 判读 |
|---|---|---|---|
| `pending_dirty` | 5,901 | 7,385 | **单调上涨 ~21 个/秒**，从未被消费 |
| `refresh_rounds` | 1,013 | 1,018 | 刷新在跑，但**不产出进度** |
| `built_unix` | 1796730775 | 1796730775 | 冻结 = 19:52:55（约 17 分钟前） |
| `full_scans` | 0 | 0 | 进程启动（18:33）以来**零次**全盘 stat 巡 |
| `sweeps_deferred` | 144 | 144 | 冻结（当前卡在**静默**退避闸，不计数） |
| `publish_count` / `publish_bytes` | 0 / 0 | 0 / 0 | 从未成功发布 |
| `journal-v1.txt` | 8,391,075 B (mtime 19:41:32) | 同 | **> cap 2,467 B** |
| `index-v1.delta` | 299,047 B (mtime 18:45:18) | 同 | 冻结 |

其它实测：`entries=2,667,733`、`dirs=371,390`、`cache_bytes=414,981,992`、`overlay_entries=1,902`、`delta_segments=46`、`last_sweep_ms=158,540`、`last_refresh_us=92,393`。
进程实时占用（5 秒差分，16 逻辑核）：**0.93% 单核 / 0.06% 整机**；进程 19 线程，状态分布 `Wait, UserRequest=11`、`Wait, Executive=4`、`Wait, Unknown=3`、`Wait, EventPairLow=1` —— **没有任何热线程/自旋线程**。

### 2.2 证据链（A→G，逐跳带 `file:line`）

- **A｜journal 超 cap**（实测 8,391,075 > 8,388,608）：由 D3 的压缩产出造成。
- **B｜每次事件 → 重新武装 `NEED_FULL_SCAN`**：`collect_changes`→`journal_append_dirty`（`index.rs:4753`）→`journal_append`→`index.rs:4016-4019`。
- **C｜脏队列唯一的消费点被跳过**：`refresh_with_mode` 开头 `if !NEED_FULL_SCAN`（`index.rs:3448`）才执行 `take_dirty_with_names`（`index.rs:3450`）。`NEED_FULL_SCAN=true` ⇒ 脏目录**只进不出**（`pending_dirty` 单调涨即实证）。
- **D｜兜底 USN 增量不可用**：`NEED_FULL_SCAN` 分支会尝试 USN（`index.rs:3541`），成功则清标记（`3556`）。【推断】本进程读卷日志需要卷句柄（`src/usn.rs:321-334` 注释明确「= 有没有管理员权限」），非提权常驻 GUI 拿不到 ⇒ 每轮落到 `allow_full_sweep=false`（快刷 `index.rs:4568`）→ `index.rs:3570-3571` 直接 `return (false,false)`。
- **E｜唯一能清标记的后台通道被三重闸拒绝**：`refresh_now_mode` 在 `ok=false && needs_full_scan()` 时调 `spawn_refresh_async`（`index.rs:3246-3251`）；`spawn_refresh_async` 依次被：①1800 s 全盘巡退避（`index.rs:3262`，`full_sweep_min_interval`＝1800，`index.rs:2840-2845`，**静默 return、不计数**）②启动宽限（`index.rs:3269`）③积压 > 1000（`index.rs:3281`，`SWEEP_DEFER_BACKLOG=1000`，`index.rs:3729`，计入 `sweeps_deferred`）挡住。
- **F｜于是自锁**：C 使积压涨 → ③ 拒绝；退避①到期后仍被 ③ 拒绝；`sweeps_deferred` 冻结在 144 说明**当前正卡在①**（19:50:16 刚巡过一次，下一次窗口 20:20:16）。
- **G｜delta/journal 都无法前进**：delta 只在刷新成功后写（`flush_after_refresh`，`index.rs:10682`；`persist_if_dirty`，`index.rs:2700`）；刷新不产出净变化 ⇒ delta 停（实测 mtime 18:45:18）。journal 收敛又依赖 delta 成功（`index.rs:4117`/`10690`）或发布成功（`index.rs:8905`）⇒ 环路闭合。

### 2.3 时间线重建（与全部实测数字自洽）

1. **19:41:32** —— 某次压缩把「去重集合」写成 8,391,075 B（超 cap 2,467 B）；`base` 随之变成 8.19MB ⇒ trigger=12.3MB ⇒ 再也不会压缩。journal 自此**只读不写**（`4016` 提前 return）。【推断，依据：该时刻 mtime + cap 边界 + D3 算术】
2. **19:50:16** —— 后台分片巡盘真的启动过一次（`heavy-io.lease` 内 pid=43268 的写入时刻；`LAST_FULL_SWEEP_UNIX` 在此刻置位，`index.rs:3287`）。
3. **19:52:55** —— 该轮巡盘结束：`last_sweep_ms=158,540`（158.5 s，与 19:50:16→19:52:55 完全吻合）；因为扫描未发现脏目录，走 `index.rs:3350-3360` 分支：`built_unix=now`（=**19:52:55**，与实测 `built_unix` 逐秒吻合）、`NEED_FULL_SCAN=false`、**不写 delta、不重置 journal**。
4. **19:52:55 之后 1 秒内** —— 下一批监听事件（`F:/cache/temp` churn）→ `journal_append` → 超 cap → `NEED_FULL_SCAN=true`。**刚清干净的标记被瞬间重新武装**，此后 17 分钟没有第二次机会。
5. **20:08–20:20** —— 静止：`pending_dirty` 每天涨、`delta`/`built_unix`/`publish_count` 冻结、CPU 0.06% 整机。**这就是被误读成「修好了」的状态。**

### 2.4 租约排查结论：**不是租约**（附三个真实缺陷）
- 【实测】用 `[System.IO.File]::Open(path,'Open','Read','None')`（不写入、不修改）独占打开 `heavy-io.lease` 与 `publish.lease` **均成功** ⇒ 当前**没有任何进程持有**它们。
- 【源码】`lease.rs` 的设计本来就不靠文件存在性：凭据是 `share_mode(0)` 的内核句柄（`lease.rs:104-114`），进程崩溃即释放；`Drop` 只清理进程内清单，**从不删文件**（`lease.rs:58-66`）。所以「`.lease` 文件存在 / mtime 很旧」**只说明上一次成功 acquire 的时刻**，与「是否被持有」无关。本次现场 `publish.lease` mtime 18:45:18、内容 pid=43268，极易被误读成 stale-lease 挂死 —— 但它是**误判**。
- 三个真实缺陷（与本次卡死无关，但会咬人）：
  1. **无超时不是缺陷，但 fail-open 是**：`try_acquire` 对任何非争用错误都返回 `AlreadyMine`（`lease.rs:161-166`）＝「放行」。目录不可写/路径异常时，整机可能同时多个进程全盘巡。
  2. **无法诊断**：文件常驻 + pid 陈旧 + 无续租时间戳，`Get-Content` 看不出持有者死活（本次实测就差点走错）。
  3. **`haavy-io` 持有期没有上限**：巡盘在 `spawn_refresh_async` 里 158 s 全程持有（`index.rs:3300`，而 `_lease` 活到线程结束），期间其它进程的巡全被拒 ⇒ 后者的「清 NEED_FULL_SCAN」也被拒。

### 2.5 为什么 delta 停在 18:45:18 ——【无法判定】加缺什么证据
- 可确定：18:45:18 是**最后一次成功 `PUBLISH` 租约 acquire** 的同一秒（`publish.lease` 的 pid 写入时刻），也是 delta 最后一次写入；`publish_count=0` 说明那不是一次成功的整份发布。
- 无法判定：那一秒究竟是 `append_delta_segment`（`index.rs:10559`）、`self_compact_delta`（`index.rs:10532`）还是发布路径（`index.rs:8686`/`9646`）在抢租约；也无法判定 18:45~19:41 之间刷新是否还有净变化（`delta_segments` 只有 46，看不出时间分布）。
- 缺的证据：`RUST_SEEK_DEBUG=1` 的 `[debug] lease …` 与 `[debug] usn dirty=…` 日志（`index.rs:3542-3548`）、或 `GetProcessIoCounters().WriteTransferCount` 的 1 分钟粒度时序。**建议把这三类事件入 stats.json**（见 §6-5）。

### 2.6 活锁判据（回答 Lead Q3：是否会形成活锁）
**会，而且是结构性活锁**，判据三条（全部可机测）：
1. **复位条件互依**：`cap 检查`→`NEED_FULL_SCAN`→（跳过脏队列消费）→`积压高`→`拒绝巡盘`→`NEED_FULL_SCAN` 不清→journal 不缩。每一环的复位都依赖另一环完成。
2. **前进型计数零变化、失败型计数单调增**：100 s 窗口内 `built_unix`/`delta`/`publish_count`/`full_scans` 全冻结，只有 `pending_dirty` 涨。这是判定「停滞 ≠ 稳态」的通用口径，建议直接写成门禁断言。
3. **逃生口不缩小问题**：`DIRTY_DIRS_MAX=20,000` 溢出时 `q.dirs.clear()`（`index.rs:3823-3830`）只把积压清零并置 `NEED_FULL_SCAN`，**不会缩小 journal**；1800 s 退避到期后又会撞上同一个 cap。所以循环形态可重复，不会自愈。
- 额外风险：溢出清空会**丢弃**已入队的脏目录（`index.rs:3824-3827`），此后只靠 `NEED_FULL_SCAN`。若巡盘仍被推迟，这批变更没有任何记录 —— 查询侧靠整盘兜底不产生假阴性，但**维护面等于丢数据**。这个「清空」既是逃生口也是数据丢失窗口，需要重新设计（至少要把「已丢弃批次的目录键」落盘）。

---

## 3. 全仓「单次事件代价 ∝ 总量」与「周期整份重写」清单

审计范围：`src/index.rs`、`src/telemetry.rs`、`src/frecency.rs`、`src/qos.rs`、`src/lease.rs`、`src/main.rs`（HEAD 版本；`qos.rs`/`telemetry.rs` 行号取 HEAD，工作树正在改动）。

| # | 位置 | 类型 | 单次代价 | 触发频率 | 判断 |
|---|---|---|---|---|---|
| 1 | `index.rs:4753`（→`3986`） | journal 追加 | 1 次 `metadata()` + 写入；**超 cap 时退化为 stat + 置位** | 每批监听见解，churn 下数十次/秒 | 热点；且未过滤 pruned |
| 2 | `index.rs:4024-4036`+`4051-4071` | journal 压缩 | **读全文 + 排序去重 + 全量重写** = O(去重集合) | 几何台阶（原 ~33 次/秒） | 由 O(n)/事件 → O(1) 摊还，但触发点算错（D3） |
| 3 | `index.rs:4063-4071` | 压缩产出写 | O(集合)，**无 cap 检查** | 同上 | 缺陷来源 |
| 4 | `index.rs:3996-4000` | 首次追加 | **读整份 journal** 只为比头部 | 每进程 1 次 | 冷启动 O(体积) |
| 5 | `index.rs:4123-4149` | journal 重置 | 重写「头部 + pending」= O(pending) | 每个成功 delta 段 | 正常但可放大 |
| 6 | `index.rs:4104` | 重置前取 pending | **`q.dirs.clone()` 克隆整个脏队列** = O(backlog) | 每个成功 delta 段 | 隐性 O(n)/事件 |
| 7 | `index.rs:4176-4195` | journal 回放（读者） | 读整份 journal（≤8MB）+ 逐行 `normalize_dir_key` | **每个只读查询的零命中** | 读者延迟尖峰 |
| 8 | `index.rs:8681`/`8710-8907` | 整份发布 | 重写整份缓存（实测 `cache_bytes=414,981,992` ≈ 396 MB）+ `sync_data` | ≥120 s（`index.rs:2750-2755`） | 已节流，仍是周期全量写 |
| 9 | `index.rs:9644`（`compact_and_publish_to_inner`） | 覆盖层合并发布 | 合并 overlay 后整份重写 base | overlay 超限/档位触发（`index.rs:605-624`） | 周期全量写 |
| 10 | `index.rs:10398`→`10405-10435` | delta 自压缩 | **整份重写 delta** | 64 段或 4 MB（`index.rs:8994-8995`） | 周期全量写 |
| 11 | `index.rs:10356-10369` | delta 追加 | O(ops) 追加 + `sync_data` | 每次刷新 | **正确形态**（应作为其它写点的样板） |
| 12 | `index.rs:105`（`mark_dirty_pending`） | dirty-since 标记 | 小文件整写 | ≤1 次/秒 | 可接受 |
| 13 | `index.rs:2792`/`2988` | publish/refresh 戳 | 小文件原子写 | 低频 | 可接受 |
| 14 | `index.rs:8237` | 排除清单戳 | 小文件写 | 每次发布 | 可接受 |
| 15 | `main.rs:39-43`（`publish_state_snapshot`） | qos.json + stats.json | **2 份 JSON 全量重写 + rename** | **1 Hz**（`main.rs:110-114`） | 元数据热点；60 s 节流器在 HEAD **不存在**（工作树新增未提交） |
| 16 | `frecency.rs:131-145` | frecency 保存 | 全量重写（0.1 KB） | 事件驱动 + 防抖（`app.rs:3717-3742`） | 可接受 |
| 17 | `telemetry.rs`（HEAD 全文） | **无任何写盘** | — | — | 干净 |
| 18 | `lease.rs:154` | 租约 pid 写 | O(1) 单次写 | 每次 acquire | 可接受；但文件永不删除 |
| 19 | `index.rs:5162-5187`（mac） | fsevent-id 落盘 | 小文件 | 低频 | 仅 macOS |
| 20 | `index.rs:5002-5027`（mac） | journal flush 轮询 | 每 500 ms 排序去重一批 | 仅 macOS | 仅 macOS |

**第一性原理结论**：真正 O(体积)/事件的只有 #2/#3/#6/#7，且都围绕「journal 用去重全量重写来控体积」这一设计。日志语义上只需要「哪些目录变了」，**去重是拿写放大换体积**；只要承认「同目录重复行无意义」，正确形态是「按目录哈希分桶的多文件 journal + 顶层小索引」（写入 O(1)，体积天然不重复），而不是周期性全量 sort+rewrite。

---

## 4. 高频自旋 / 忙等清单

| 位置 | 形态 | 生产/测试 | 是否自旋 | 备注 |
|---|---|---|---|---|
| `index.rs:4543-4570`（dirty-fast-refresh） | `condvar.wait` 阻塞等 + 分段 `sleep(≤1000ms)` | 写者生产 | 否 | 无事件时纯阻塞 |
| `index.rs:4669-4699`（`watch_volume`） | `ReadDirectoryChangesW` 阻塞读 | 写者生产 | 否 | 正确用法 |
| `index.rs:4561-4566` | `sleep(wait.min(1000))` 分段等待 | 写者生产 | 轮询 1 s 粒度 | 可接受 |
| `index.rs:3127-3135` | idle reaper `sleep(60s)` | 生产 | 否 | 低频 |
| `index.rs:8003` | 后台校验 `sleep(delay)` | 生产 | 否 | 30 s 级（`background_verify_delay_ms`） |
| `main.rs:110-114`（qos-sampler） | `loop { tick(); publish_state_snapshot(); sleep(1s) }` | 写者生产 | 1 Hz 轮询 | **每次都写 2 个文件**（§3-#15） |
| `main.rs:118-172`（index-keeper） | 30 s / 1 s 轮次；`167-170` 等 maint 线程 `sleep(10s)` | 写者生产 | 否 | 非自旋 |
| `index.rs:1471-1480`（搜索 worker） | `loop`（有 `stop`/`budget` 上界） | 生产 | 有界循环 | 非自旋 |
| `index.rs:4906-4910`、`4915-4919`（mac） | `while !READY { sleep(5ms) }` ×2 | **仅 macOS** | **5 ms 忙等** | 启动期最多数百次 |
| `index.rs:5005-5006`（mac） | `flush_loop` 500 ms | **仅 macOS** | 轮询 | — |
| `index.rs:15196-15197` | 10 ms 轮询 | **`#[cfg(test)]`** | 测试专用 | 不在生产路径，仅记录以免误判 |
| `index.rs:10823` | 测试内 sleep | `#[cfg(test)]` | 测试专用 | 同上 |
| `app.rs:623-629` | `sleep(CAPSULE_INTERVAL/2)` ×2 | GUI | 轮询 | 已在 UI 线程外 |
| `app.rs:2456` | `loop`（UI 事件循环） | GUI | 否 | egui 常规 |
| `telemetry.rs:224-228`（HEAD 226） | `sample_over` 阻塞采样 | **仅短命 CLI** | — | 常驻进程不用 |
| `integration.rs:416` | `WaitForSingleObject(h, INFINITE)` | 生产 | 阻塞 | 正确 |

**扫描结论**：全仓**未发现** `WaitForSingleObject(..., 0)` 零超时轮询（仅 `integration.rs:416` 一处 `INFINITE`）；Windows 生产路径上没有忙等循环。**本次停滞与自旋无关** —— 19 线程全部 park、CPU 0.06% 整机，正是「因为没有工作被允许执行」而非「在空转」。这一点必须写进结论，否则「CPU 降了 = 修好了」的误读会复发。

---

## 5. M2 QoS / M4 门为什么没兜住

### 5.1 文档红线 vs 实际实现（对照）

| 文档要求 | 位置 | 实际 |
|---|---|---|
| 隐藏态主线程 CPU ≤ 2% | `M4-idle-cpu-finding.md` §6；`acceptance.md:55` | 测的是**主线程**（`.CPU` 差分，97.5% 单核口径）。本次 CPU 花在**监听/维护线程**，主线程正常 ⇒ 该门天然看不见 |
| 高负载下自身 CPU ≤ 2% | `M2-adaptive-qos.md` 验收 2；`acceptance.md:42` | 脚本 `scripts/acceptance/qos_interference.ps1` **不存在**【实测 `Test-Path=False`】 |
| 写者常驻 CPU ≤ 2% | `acceptance.md:37` | 无自动断言；口径（整机/单核）未写 |
| 空闲 30 s 内完成一次积压合并（`delta_len < 5,000`） | `M2-adaptive-qos.md` 验收 4 | 无脚本 |
| 发布写盘 ≤ 20 MB/1000 次变更 | `M2-adaptive-qos.md` 验收 5 | 无脚本 |

### 5.2 `qos.rs` 对哪类开销是盲的（HEAD `src/qos.rs`）

1. **对「自身写字节」完全盲**：HEAD 的采样只有整机 CPU/内存/电源/空闲/全屏（`telemetry.rs:196-217` HEAD），没有任何「本进程写了多少」的计量。`process_write_bytes`/`PersistThrottle`/`self_io_overload` 全部是**工作树未提交**的新增（见 §8.3）。
2. **对「写放大」没有执行器**：`journal_append`/`compact_journal_at`（`index.rs:3986-4076`）**完全不看档位**；Freeze 也照写。档位只影响后台线程数、巡盘节奏、compaction 决策（`index.rs:605-624`、`626-679`）。也就是说：即使 QoS 正确识别了「我在写 374 MB/s」，它**没有手可以刹车**。
3. **对元数据旁路 1 Hz 写盘没有统计**：`main.rs:39-43` 每秒重写两份 JSON；`telemetry.rs`（HEAD）里连节流函数都还没有，更谈不上计数。
4. **只看整机信号 ⇒ 被无关负载劫持**：【实测】当前整机 CPU 24%（`Get-Counter` 3 次采样）而 rust-seek 自身 0.06% 整机；`qos.json` 记录的 `cpu_pct=38.2–58.5` 里绝大部分是**别的进程**（本机正在跑多 agent/工具链）。QoS 把「别人忙」当成「用户在全屏玩游戏」，于是把自己的维护停掉。

### 5.3 eco↔freeze 每 ~6 秒翻转：滞回为什么没挡住（回答 Lead Q4）

- 【实测】`qos.json` 的 `switches`：8 条记录全成对，`freeze_enter`→`freeze_exit` 间隔 **3 / 27 / 8 / 9 / 6 / 3 / 11 秒**，`cpu_pct` 在 **38.2–58.5** 之间漂移；同时 `fullscreen:true`、`quns_state:2`、`idle_secs≈4460`（机器已空闲 74 分钟）——**用户不在全屏游戏**。
- 【源码】`effective_level`（HEAD `qos.rs:169-186`）：当 `quns_state == Some(2)`（`QUNS_BUSY`，`qos.rs:59`）时，判据退化为「`idle_secs < 30 || cpu_pct > QUNS_BUSY_CPU_PCT(50.0)`（`qos.rs:63/178`）⇒ **Freeze**，否则 Eco」。本机 `SHQueryUserNotificationState` 恒返回 2（`qos.rs:20-25` 的「已知陷阱」注释 + 实测 `quns_state=2` 双重确认）⇒ 实际判据只剩「整机 CPU 是否 > 50%」。
- 为什么滞回不挡：滞回是**不对称**的 —— 往更安静的方向切**立即生效**（`qos.rs:298-307`），往激进方向才要求连续 5 s（`HYSTERESIS_SECS=5`，`qos.rs:47`/`308`）。当信号在阈值附近做**慢漂移**（几十秒周期）时，每次「超过 50」都立即进 Freeze，每次「低于 50 持续 5 s」又退出 ⇒ 天然的 6–10 s 极限环。**5 s 滞回只能滤掉高频抖动，挡不住慢漂移**；这里需要的是「进入 Freeze 也要持续满足 N 秒」+「Freeze 最低驻留」。
- 工作树里正在加的 `FREEZE_MIN_DWELL_SECS=10`（未提交，`git diff src/qos.rs`）承认了这一点，注释原文即「先止住抖动；根治手段…待决策」。**但它只是把周期从 5 s 抬到 10 s，没解决「用整机 CPU 当用户活动信号」这个根**。
- `fullscreen:true` 的来源：**可判定，不是「无法判定」**——`telemetry.rs`（HEAD）`fullscreen()` 把 `QUNS_RUNNING_D3D_FULL_SCREEN | QUNS_PRESENTATION_MODE | QUNS_BUSY` 三者都折叠成 `true`（HEAD `telemetry.rs:370-381` 的 `matches!`），而本机恒返回 `QUNS_BUSY(2)`。所以 `fullscreen:true` 是**假全屏**，语义上等于「系统认为自己"忙"」，不等于「用户在玩全屏游戏」。

### 5.4 「自身 CPU ≤ 2%」的两套口径：为什么会被误读，门禁该用哪套（回答 Lead Q5）

同一份事实的两种说法：**165% 单核 = 10.3% 整机**（16 逻辑核）。换算关系 `整机% = 单核% / 逻辑核数`。

- **单核口径**（`GetProcessTimes`/`TotalProcessorTime` 差分 ÷ 墙钟 × 100）：165% 表示「1.65 个核在烧」。这是 M4 文档里用的口径（97.5%），也是人直觉上「吃了一个核」的说法。
- **整机口径**（再 ÷ 逻辑核数）：10.3%。这是 `run-gate.ps1:346-348` 用的口径（`$cpuSecs / $sampleSecs * 100.0 / $cores`），断言 `<= 2.0`。

**误读风险（两个方向）**：
1. **整机口径会随核数稀释**：16 核上「2% 整机」= 0.32 个核长期烧；32 核上 = 0.64 个核。同一个绝对值阈值，在更强机器上**更宽松**，门禁结果依赖硬件 ⇒ 不可移植。
2. **单核口径会吓人**：一个正常的单线程维护线程满载就是 100%，看起来「超标 50 倍」，但它对整机几乎无感；单核口径适合判「有没有把某个核占死」，不适合判「用户会不会卡」。

**建议门禁断言（三条同时成立，`scripts/run-gate.ps1` 现在只做了后两条的一半）**：
1. **整机归一 CPU** ≤ 2%（用户体感口径，保留现断言），**并且**
2. **绝对 CPU 秒/墙钟** ≤ 0.10 核（即 `cpuSecs/sampleSecs ≤ 0.10`）—— 一条与核数无关的硬上限，防止「核数稀释」后仍有半核常驻；
3. **写 I/O** ≤ 0.5 MB/s（现断言，`run-gate.ps1:377`）—— 注意 `\Process(...)\IO Write Bytes/sec` 统计的是**逻辑写字节**（含文件系统缓存），正是 374 MB/s 这一类写放大的正确度量，**不要**换成物理磁盘计数器。

**另外两个门禁缺陷（必须一起修，否则门会「假绿」）**：
- **稳态判定会被停滞骗过**【实测】：`run-gate.ps1:268-298` 用 `entries|built_unix|publish_count|publish_bytes` **连续 3 次不变**判 `SETTLED`。当前停滞态恰好 = 这四个全不变 ⇒ 脚本会立刻 SETTLED，随后采到 CPU 0.06% / I/O 0 MB/s ⇒ **GATE PASSED，而应用是坏的**。必须补**前进性断言**：采样窗口内 `built_unix` 或 `delta_bytes` 必须推进，且 `pending_dirty` 不得单调上涨。
- **门禁脚本本身没进仓**：`git status` 显示 `?? scripts/run-gate.ps1`（未跟踪）。在它被提交并挂进验收流程之前，「可自动跑的断言」依然不存在。

---

## 6. 按影响排序的修复建议（≤6 条，不写实现）

1. **先让 >cap 状态可恢复（止血，最高优先）**：根因是「cap 检查在压缩之前 + 压缩产出无上限 + >cap 无任何修剪路径」。修法方向：`journal_append` 发现超 cap 时**强制收敛**（保留头部 + 当前批，其余丢弃并置 `NEED_FULL_SCAN`，让读者走一次全扫），而不是只置标记返回；`compact_journal_at` 必须自带 cap 与硬截断。
2. **把压缩触发挪到 cap 之前，并与 cap 解耦**：`trigger = min(1.5×base, cap − 安全余量)`，且 `base` 一旦接近 cap/1.5 就升级为「重建 journal」而不是「再压一次」。长期方向见 §3 结语：日志不该用「去重全量重写」控体积。
3. **journal 写入点统一过滤**：`collect_changes` 的 `batch` 入 journal 前必须复用 `note_dirty_batch` 的 `is_pruned`（`index.rs:4456`）；否则系统永远在为「永不进索引」的 9.4 万条 `F:/cache/temp` 记账。
4. **解活锁：让「消费脏队列」与「全盘巡」解耦**：`NEED_FULL_SCAN=true` 时仍允许消费脏队列（只是不推进 `built_unix`/不发布），或让积压闸在 `>1000` 时选择「消费」而非「什么都不做」；并对每次 defer 做单调升级（defer 次数越多，阈值越松/退避越短），保证不会永久自锁。
5. **可观测性补齐（本次最大的工程缺口）**：`stats.json` 增加 `need_full_scan`、`journal_bytes`/`journal_cap`、`journal_base`、`sweep_defer_reason`（三选一：backoff/grace/backlog）、`dirty_dropped_total`。现在这三个关键状态**一个都看不到**，导致「停滞」被误读成「修好」。
6. **门禁与 QoS 判据改造**：门禁按 §5.4 三条断言 + 前进性断言写；QoS 不要再用「整机 CPU」当用户活动信号（改用 `idle_secs` + 自身 CPU 份额 + 自身写字节），并给「自身写放大」真正的执行器（如 journal 写入速率上限），而不是只降后台线程数。同时把 M2 文档里引用但不存在的 `qos_interference.ps1` 补上或删掉引用。

---

## 7. Lead 追加问题 → 本报告出处（逐条不略过）

| 问题 | 结论一句话 | 详见 |
|---|---|---|
| Q1 `full_scans=0`/`sweeps_deferred=144`/`last_sweep_ms=158540` 说明什么，`sweeps_deferred` 在哪递增 | 说明**分片后台巡盘跑过一次（158.5 s，19:50:16→19:52:55）但从未走「同步全盘巡」路径**；`full_scans` 只在 `refresh_in_place(hint=None)` 时递增（`index.rs:6120-6122`），后台分片巡走的是 `dirs_only` hint，所以不计入。`sweeps_deferred` 只在 `index.rs:3270`（启动宽限）与 `index.rs:3282`（积压 > 1000）递增；当前冻结在 144 说明卡在**不计数**的 1800 s 退避闸（`index.rs:3262`） | §2.2-E、§2.3 |
| Q2 `publish_count=0` 意味着两个 reset 从未执行？什么条件才调？有没有只靠 delta 推进的路？ | `reset_journal_for` 只在「整份发布成功且 cache 路径相同」时调（`index.rs:8905`），`publish_count=0` ⇒ 从未执行；`reset_journal_after_delta` 只在 delta 段追加成功时调（`index.rs:2708`、`10690`）。**存在只靠 delta 推进的路（不需要发布）**，但它要求刷新先产出净变化；而刷新产出净变化要求 `NEED_FULL_SCAN=false` ⇒ 仍被 journal cap 卡住，所以这条路在当前态也是死的 | §2.2-G、§1-D4 |
| Q3 溢出→清空→要求全盘重扫会不会活锁，判据 | **会**。判据三条：复位条件互依、前进型计数零变化 ∥ 失败型计数单调增、逃生口不缩小问题。另指出清空本身是**数据丢失窗口**（`index.rs:3824-3827` 丢弃已入队脏目录） | §2.6 |
| Q4 每 6 秒 eco↔freeze，滞回为什么没挡住；fullscreen 来源 | 滞回只在「往激进方向」生效且需 5 s，进入 Freeze 是立即的（`qos.rs` HEAD `298`/`308`/`47`），遇上阈值附近**慢漂移**必然 6–10 s 极限环；判据只剩「整机 CPU > 50」（HEAD `qos.rs:169-186`）。`fullscreen:true` 来源**可判定**：`fullscreen()` 把 `QUNS_BUSY(2)` 折叠成 true（HEAD `telemetry.rs:370-381`），本机恒返回 2 ⇒ 假全屏 | §5.3 |
| Q5 两套 CPU 口径容易被误读的地方，门禁该用哪个 | 整机口径随核数稀释（16 核 2% = 0.32 核），单核口径不可移植；建议三条断言（整机 ≤2% + 绝对 ≤0.10 核 + 写 ≤0.5MB/s）。**并指出 `run-gate.ps1` 的稳态判定会被当前停滞态骗成 PASS**，且该脚本未提交 | §5.4 |

---

## 8. 证据来源、分类与不确定项

### 8.1 本次实际执行的核对命令（可复现）
- `git log/show f715953`、`git status --short`、`git diff --stat`、`git show HEAD:src/qos.rs|telemetry.rs`
- **行号核对脚本**（本文件 129 处引用全部过这一关）：`SELECT-String` 定位构造函数后，用 `git show HEAD:src/<f>` 取 HEAD 全文、对「签名/注释字面串」做 `IndexOf` 求行号，逐条比对（例：`if std::fs::metadata(&path).map_or(false, |m| m.len() > JOURNAL_MAX_BYTES)` ⇒ `index.rs:4016`；`if pending_backlog() > SWEEP_DEFER_BACKLOG` ⇒ `index.rs:3281`；`reset_journal_for(published_built);` ⇒ `index.rs:8905`）。凡 HEAD 中找不到或行号不符的引用一律改写/删除，未保留任何未核对的行号。
- 读 `%LOCALAPPDATA%\rust-seek\{stats.json,qos.json,journal-v1.txt,index-v1.delta,*.lease,*-stamp,dirty-since}`（只读）
- 两次 `stats.json` 采样（间隔 70 s）以判定「停滞 vs 稳态」
- 租约探针：`[System.IO.File]::Open(path,'Open','Read','None')`（FileShare.None **只读**打开，不写入、不删除）
- 进程探针：`Get-Process` 的 `TotalProcessorTime` 差分（5 s，16 逻辑核）、`Threads | Group ThreadState,WaitReason`、`Get-Counter '\Processor(_Total)\% Processor Time'`

### 8.2 不确定项（明确标「无法判定」）
1. **18:45:18 那一刻 delta/租约到底是谁在写**（§2.5）：缺 `RUST_SEEK_DEBUG` 日志与写字节时序。
2. **USN 增量为何不可用**（§2.2-D）：`can_attempt/refresh_with_mode` 走的实际分支未在本进程内观测到；缺一条 `[debug] usn dirty=…` 日志。若 USN 其实可用，则 §2.2 的 D→E 跳需要重写（但实测 17 分钟零进度与该推断一致）。
3. **19:41:32 的压缩是哪个调用点触发**：只能从「写入体积 > cap」反推是 `compact_journal_at`（append 路径不可能写出 >cap 文件），无法确定是监听线程还是巡盘线程触发（两者都调 `journal_append_dirty`：`index.rs:4753` 与 `3335`）。
4. **`last_refresh_us=92,393`** 属于「最近一轮」，无法据此判断历史各轮耗时分布。

### 8.3 并发写者声明（重要）
审计期间工作树**被另一个写者持续修改**：开始审计时（20:06）`git status` 干净；20:16 复查时已是
`M src/index.rs / M src/main.rs / M src/qos.rs / M src/searcher.rs / M src/telemetry.rs / M src/usn.rs` +
`?? scripts/run-gate.ps1`、`?? .github/workflows/ci-gate.yml`。因此：
- 本报告**所有 `file:line` 一律锚定 HEAD `f715953`**（§8.1 的字面串核对脚本），不跟随工作树漂移。读到的「当前工作树」内容（如 `journal_append` 正在被改写成带冷却 + pending 去重的版本、`FREEZE_MIN_DWELL`、`SelfIoMeter`、`PersistThrottle`）只作为**未提交改动**陈述，**不计入**审计结论。
- 由此推论一条对 Lead 的风险提示：**审计基线（HEAD）与待验收代码（工作树/未来提交）已不是同一份代码**。§1 指出的 D3（几何台阶 vs cap）、D4（超 cap 不可恢复）是否已被那批未提交改动修掉，必须在新提交上**重新核一遍**，不要拿本报告的行号去读工作树（`index.rs` 的 `journal_append` 区段已被改动，行号已错位）。
- 建议：合并前跑一次 §8.1 的核对脚本，并确认 `run-gate.ps1` 与 `ci-gate.yml` 入库（现在两者都未跟踪，门禁等于没有接线）。
