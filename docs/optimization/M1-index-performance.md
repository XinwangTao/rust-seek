# M1 · 索引与查询性能（Delta 层 + 二级预过滤）

> 验收门槛：热查询 P95 ≤ 30 ms、增量刷新 P95 ≤ 15 ms、冷启动 mmap ≤ 50 ms（700 万条目级）。
> 前置：基线见 [baseline.md](./baseline.md)；通用验收规范见 [acceptance.md](./acceptance.md)。

## 1. 现状与证据

索引内存布局（`src/index.rs`）：
- `Item`（32B，`index.rs:32` 附近常量 `ITEM_BYTES`）+ `blob: String` 顺序拼接路径，条目用 `path_off/path_len` 引用；目录表 `DirRec`(16B) + `dir_blob`。`Payload::Mapped` 用 mmap 零拷贝，`Payload::Owned` 供写者。
- 查询 `index::query_with`：全表线性扫描 `items`，逐条取 `name` 做正则/语法匹配。700 万条时没有任何预过滤，最坏情况恒为全表。
- 刷新 `refresh_in_place`（`index.rs:2965`）：重枚举脏目录后**整体重拼 items + blob**（文档实测 100–300 ms / 760 万条），并 `bump_content_gen`；发布 `publish_cache`（`index.rs:4358`）按 120 s 节流整份重写约 457–765 MB。
- 盘根直接增删（`index.rs:1789-1800`）：`is_drive_root_key` 命中时**放弃增量、置 `NEED_FULL_SCAN`**，退化到 300 s 最小间隔的全盘 stat 巡（`full_sweep_min_interval`，`index.rs:1340`）；盘根拖入一个文件就可能让整机索引最多滞后 5 分钟，并触发一次 17–22 s 巡盘。
- 监听/日志回放已有秒级新鲜度（`journal_overlay`，`index.rs:2137`），但写者自身的增量仍走 O(N) 重拼。
- 无统一指标端点：`RUST_SEEK_DEBUG` 只有零散 `eprintln`，无法机测 AC。

结论：**瓶颈不在磁盘（缓存 mmap 载入 ~33 ms）**，而在 (a) 每次增量 O(N) 重拼、(b) 查询无预过滤必须全表、(c) 盘根变更误触发全盘巡、(d) 缺指标。

## 2. 设计

### T1.1 内存增量层 Delta + 墓碑（核心）
- 新增 `struct Delta { added: Vec<Item>, added_blob: String, removed: HashSet<u32 /*base item idx*/>, replaced: HashMap<PathKey, Item> }`，`PathKey` 用路径 64-bit 哈希（冲突时回退全路径比较）。
- 刷新路径改为「**枚举脏子树 → 生成 diff → 写入 Delta**」，不再重拼 base；`refresh_in_place` 改名 `apply_delta`，O(变更量)。
- 查询：`query_with` 先扫 base（跳过 `removed` 位图 + 应用 `replaced`），再扫 Delta；用「base 索引位图 + 路径哈希集合」去重。
- 合并（compaction）：`delta.len() > 50_000` 或空闲档位（M2 Turbo）时，后台把 base+Delta 合并成新 base，监管发布；合并期间旧快照继续服务。
- 持久化：缓存格式 **v8**（`MAGIC` 升级），尾部追加 `delta` 段；读者 mmap base 后按尾部段构建同样的内存 Delta 视图；版本不符回退 v7 只读（无 Delta）路径。
- 不变式：Delta 与 base 必须同代发布（同一次 rename），禁止「旧 base + 新 Delta」；失败则整体作废重扫。
- 预期收益：单目录刷新 100–300 ms → < 5 ms；发布写盘从数百 MB → 数十 KB～数 MB；查询多一次 Delta 扫描（通常几千条，可忽略）。

### T1.2 二级预过滤（扩展名倒排 + 字面量 SIMD 快路径）
- **扩展名倒排**：加载时构建 `ext → posting list`（`Box<[u32]>`，u32 条目下标），约 4 B/条；`exts` 过滤时只扫并集，跳过其余 90%+。内存上限 30 MB，超限时按扩展名条目数降级为「只建 Top 200 扩展名」。
- **字面量快路径**：`FilePlan::Regex` 判为安全字面量（已存在 `index::safe_literal`）时，直接在 `blob` 上做 `memchr/memmem` 全局子串扫描，命中偏移二分定位条目，替代逐条正则；大小写不敏感用 ASCII 折叠后的并行扫描或将 blob 小写副本按需构建（仅在首次不敏感查询时懒构建，≤7.6M 字节）。
- **首字符类位掩码**（可选，T1.2b）：每条目 8-bit 字符类掩码（小写/大写/数字/CJK/其它），模式字面量可据此整条跳过；仅在基准显示有效时启用，避免过度设计。
- 语法查询（`ql.rs`）保持现有通用匹配器，不做预过滤（正确性优先）。

### T1.3 盘根非递归对账
- 新增 `reconcile_drive_root(drive)`：只枚举盘根**直接子项**（fastwalk depth=1，不递归），与索引中该盘根直接子项集合做 diff，生成 Delta。
- `refresh_with_mode` 遇到 `is_drive_root_key` 时调用该函数并清除 `NEED_FULL_SCAN`；不再以「盘根变了 → 全盘巡」处理。
- 仍需全盘巡的场景仅剩：盘数变化、缓存缺失/损坏、USN 不可用且监听溢出、条目上限截断。

### T1.4 指标端点（stats）
- `index::stats() -> IndexStats`：`entries, dirs, cache_bytes, built_unix, mode(writer|reader), delta_len, tombstone_len, last_refresh_us, last_query_us, full_scans, publish_count, publish_bytes, load_ms, qos_level`。
- 暴露面：MCP 工具 `index_stats`（M3.3 复用）、CLI `seek --stats --json`、GUI 状态胶囊（M4.6）。
- 单测：stats 字段在构建/刷新/发布后按预期变化；只读进程不出现写操作计数。

### T1.5 内容搜索（次优先，可切到 M1.5）
- `search_text` 候选集：整盘 + `exts` 时走扩展名倒排（已有 index 候选路径）；按 `mtime` 降序优先读近期文件；读取前用 8 字节魔数快速排除二进制/压缩包；命中达到上限立即 `WalkState::Quit`（已有）。
- 首结果流式返回（MCP 已按文件聚合，暂不做增量流；GUI 已有流式通道）。

## 3. 任务卡

| ID | 任务 | 文件 | 验收 | 风险/回滚 |
|---|---|---|---|---|
| T1.4 | stats 端点先落地（其它任务的度量依赖） | index.rs / mcp.rs / cli.rs | `seek --stats --json` 字段齐全；单测覆盖 writer/reader 两种 mode | 低危；独立 commit |
| T1.3 | 盘根非递归对账 | index.rs（`refresh_with_mode` + 新函数） | 盘根建/删文件后 `stats.full_scans` 不增、50 ms 内可见、单测覆盖 | 中危；保留环境变量回退旧行为一个版本 |
| T1.1 | Delta/墓碑 + v8 格式 | index.rs（Payload/刷新/查询/发布） | 刷新 P95 ≤ 15 ms；1000 次变更写盘 ≤ 20 MB；reader 1 s 内可见；v7 只读兼容单测 | 高危；格式升 MAGIC，独立分支，A/B 对照 |
| T1.2 | 扩展名倒排 + 字面量快路径 | index.rs（加载/查询） | 热查询 P95 ≤ 30 ms；`exts` 查询扫描条目数下降 ≥ 80%；结果与遍历一致 | 中危；内存超限自动降级 |
| T1.5 | 内容搜索候选裁剪 | mcp.rs / searcher.rs | 整盘 `exts` 搜索候选数下降 ≥ 90%，命中集不变 | 中危；保留 fresh 回退 |

## 4. 验收（M1 出口条件）

1. `cargo test --lib` 全绿；新增单测覆盖 Delta 应用、删除墓碑、盘根对账、扩展名倒排、v7→v8 兼容、stats。
2. `scripts/acceptance/verify.ps1 -Milestone M1` 输出 PASS：热查询 P95 ≤ 30 ms、零命中 P95 ≤ 30 ms、增量刷新 P95 ≤ 15 ms、load_ms ≤ 50 ms。
3. 变更 1000 次（`tests/fixtures` 合成树）后：写盘 ≤ 20 MB，reader 进程 1 s 内命中新文件，`git diff` 无行为回归。
4. 索引结果与全盘遍历结果在 5000 文件合成树上完全一致（含目录、隐藏项、剪枝规则）。
5. 峰值 RSS 增量 ≤ 80 MB；无新增后台线程在空闲时唤醒（采样 5 分钟 CPU 时间）。

## 5. compaction 持锁对查询延迟的实测（2026-12-09 复核）

### 5.1 为什么要量
`compact_and_publish_to_inner` 在**持 `INDEX` 锁期间**调用 `materialize_overlay`
（函数名见 `src/index.rs`；就是「把内存覆盖层原地合并回 base 条目表」那一步）。
旧文档凭经验估它 100–300 ms，这期间所有查询都卡在 `INDEX.lock()` 上
（`query_with` 里的 `STATS_QUERY_LOCK_US/MAX_US` 就是为量这一段加的）。
本节把两件事分开量清楚：**单次持锁多久**、**多久发生一次** —— 后者决定要不要为它改核心锁。

### 5.2 怎么量（可复现）
只读探针，**不进仓库**（临时 `#[ignore]` 测试，跑完即删；数据写 `C:\tmp\rust-seek-index\`）：

1. 复制真实缓存到隔离目录：`%LOCALAPPDATA%\rust-seek\index-v1.bin` + `index-v1.delta` →
   `C:\tmp\rust-seek-index\home\rust-seek\`，探针里把 `LOCALAPPDATA` 指向该副本并设 `RUST_SEEK_READONLY=1`。
   读者模式才会载入 base **+ delta 覆盖层**；写者模式只载 base，覆盖层为空，量不到 `materialize_overlay`。
2. `try_load()` 后先调一次 `items_mut()`，把 mmap→Owned 的一次性拷贝付掉（见 5.3 最后一行），不计入稳态。
3. 顺序发 200 条同一查询（`\.rs$`，root `D:/`，`max=20`，budget 200 ms）当**窗口外基线**。
4. 循环 20 轮量持锁：`lock()` → 用保存的覆盖层重置 `index.overlay` → `materialize_overlay` 计时 → 解锁。
   每轮在**加锁前**向一条「尾随查询」线程发令牌：它的延迟就是「用户此刻搜索会被挡多久」。
5. 量频次：不注入任何操作，每 30 s 读一次真实 `%LOCALAPPDATA%\rust-seek\stats.json`，
   记录 `compactions` / `delta_compactions` / `overlay_entries`，连续 10 分钟。

### 5.3 实测数字（2026-12-09 00:30–00:57，真实缓存 422 MB / 2,711,397 条目 / 7.6 万目录）
| 指标 | 实测 |
|---|---|
| 窗口外查询 P50 / P95 / P99 / max | **4.50 / 7.27 / 7.61 / 7.82 ms** |
| `materialize_overlay` 持锁（20 轮，覆盖层 4,535 条） | **P50 52.8 ms，49.1–112.8 ms**（重载采样 61–265 ms） |
| 持锁期间发起的尾随查询 | **P50 57.7 / P95 62.7 / P99 117.6 ms**（20/20 轮 > 50 ms） |
| base compaction（`compactions`）10 分钟增量 | **0**（原写者会话累计 1 次，早于窗口；重启后的新写者也是 0） |
| delta 自压缩（`delta_compactions`）10 分钟增量 | 1（**不碰** `materialize_overlay`：持锁只是把覆盖层拷成 ops（毫秒级 `O(overlay)`），编码/写盘/rename 全在锁外；全程实测 8–9 ms） |
| 覆盖层增长（`overlay_entries`） | 9,762 → 10,206 / 9 分钟（**+49 条/分钟**，含开发者本机编译 churn；纯空闲时接近 0） |
| 一次性 mmap→Owned 拷贝（仅读者进程首次 compaction） | 210–487 ms（一次性，生产写者索引本来就是 Owned，无此开销） |

### 5.4 结论
- 50 ms 级持锁尖峰**属实**：相对 P99 7.6 ms 是 ~8–15 倍、绝对 +50~110 ms，落在窗口里的查询会被挡到 ~57–120 ms。
- 但它是 **base compaction 专属**，触发条件是覆盖层超过 `OVERLAY_COMPACT_ENTRIES_DEFAULT = 50_000`。
  按实测 churn（+49 条/分钟）从 ~1 万条涨到 5 万条需 **≈14 小时**；纯空闲时覆盖层几乎不涨、更久。
  ⇒ 发生频率是**小时～天级**，不是「每数分钟一次」。打字/搜索的间隔远小于这个量级。
- 因此**不为此改核心锁**（明确决策，不是遗漏）：收益是每几小时一次、~50 ms 的排队；
  代价是 1.8 万行文件里最核心的 `Mutex<Option<Box<Index>>>` 语义变更。真要收敛，唯一不违反
  「不许克隆整份 400 MB Index」的路线是双缓冲 / 写时复制（结构级改造，需另立任务）。
- 注意口径：上表持锁时长是在**覆盖层 4.5k 条**时量的；到 50k 触发时追加/归并部分会略增，
  但主项是「O(2.7M 条目) 原地重建」，量级不变。
