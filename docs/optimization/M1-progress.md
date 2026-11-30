# M1 实施进度与实测（滚动更新）

> 本文件只记录**已发生的事实**：改了什么、怎么验的、数字多少。规划见 [M1-index-performance.md](./M1-index-performance.md)，验收规范见 [acceptance.md](./acceptance.md)。

## 基线（v5.14.0 工作树，2026-11-30 实测，Lead 已复跑）

来源 [baseline.md](./baseline.md)；原始数据 `target/acceptance/baseline-*.json`，门禁 `verify.txt`。**Lead 独立复跑**：`verify.ps1` exit 1（3 PASS / 1 FAIL），`bench_mcp.ps1 -Iterations 3` 复现同量级（hit p50 14.88 ms、zero p50 17.24 ms、首次 search 105.6 ms）。

| 指标 | 实测（run1 / run2） | 当前门槛 | 判定 |
|---|---|---|---|
| MCP 命中查询 wall P95 | 13.36 / 14.43 ms | ≤ 30 ms | PASS（余量 2.1×） |
| MCP 零命中 wall P95 | 8.94 / 23.62 ms（含 1 次 44 ms 离群） | ≤ 30 ms | PASS |
| 首次 search（载入代理，含进程启动 ~46–50 ms + 首查询 ~10 ms） | 104.24 / 95.10 ms | ≤ 50 ms（load_ms 口径） | **FAIL（代理口径，非 load_ms）** |
| seek.exe 冷启动 P50 | 163.20 / 155.91 ms | ≤ 500 ms | PASS |
| 索引规模 | 条目 **2,876,511**、目录 461,951、缓存 472,284,328 B | — | 参考 |
| 增量刷新 P95 / 写盘放大 | **未测**（无 stats、无写者场景） | 15 ms / 20 MB | ⬜ 待 T1.4 度量 |

### 基线带来的三点规划修正（必须遵守）

1. **热查询门槛在 288 万条目下已满足，不能直接当作 M1 的“优化成果”**。M1 出口必须补「≥600 万条目合成索引」的全表口径基准（T1.5），在该口径上验证 P95 ≤ 30 ms；真实 288 万索引只作回归护栏（不得比基线慢 10% 以上）。
2. **载入门槛的代理口径偏大**：95–104 ms 含进程启动 46–50 ms 与首查询 ~10 ms；`load_ms` 应是「mmap + 两段 UTF-8 校验（372 MB）」。T1.4 落地后以官方字段复测；若仍 > 50 ms，再决定「放宽门槛」还是「校验/复制优化」，**不得用代理数字冒充 load_ms**。
3. **刷新与写盘两项今天完全无度量**：T1.4 的 stats 必须包含 `last_refresh_us` / `publish_bytes` / `publish_count` / `full_scans`，并用「写者模式」单测或 `fixtures` 合成树先量出基线，再谈 Delta 收益。

## T1.4 指标端点（index::stats）

- 状态：⏳ 待实施
- 目标：`entries/dirs/cache_bytes/built_unix/mode/delta_len/tombstone_len/last_refresh_us/last_query_us/full_scans/publish_count/publish_bytes/load_ms/qos_level`
- 暴露：`seek --stats --json`、MCP `index_stats`、GUI 状态胶囊
- 验收：字段齐全；writer/reader 两种 mode 单测；只读进程 `publish_count` 恒 0
- 实测：⬜

## T1.3 盘根非递归对账

- 状态：⏳ 待实施（方案已随本文件修订）
- **关键事实（推翻规划初稿的假设）**：`build()`（index.rs:3693）在枚举盘根时**本来就只取直接子项**——每个盘根是一个独立工作根，`depth: 0` 的条目进索引、子目录入队，盘根本身不产生 Item（索引里没有 "D:/" 这一条）。
- 因此 `subtree_prefix("D:/") == "D:/"` 的区间 = 该盘根直接子项 + 全部后代，**并不等于盘根子项集**；对账必须用「盘根下的条目数 / 直接子项集合」，不能直接用 `prefix_bounds`。
- 设计（修订版）：
  1. `reconcile_drive_root(drive)`：fastwalk depth=1 精准枚举（`fastwalk::Options` 增加 `max_depth: Option<usize>`），得到直接子项集合 S。
  2. 索引侧取「该盘根的直接子项」：从 `items` 中按前缀二分，仅保留**不含额外 '/'**的路径（`path[d.len()..] .find('/').is_none()`），得集合 I。
  3. diff(S, I) → Delta（新增/删除/元数据变更）；不触碰后代。
  4. 盘根本身的 mtime 变化仍只作为「可能变了」的提示，不再置 `NEED_FULL_SCAN`。
- 顺带发现（同类问题）：`index.rs:3010-3012` 在增量 hint 路径遇到盘根键时同样置 `NEED_FULL_SCAN`（`refresh_in_place` 内），与 `refresh_with_mode:1793` 是两处，T1.3 必须同时改，否则监听推进来的盘根变更仍会触发全盘巡。
- 验收：盘根建/删 1 个文件后 `stats.full_scans` 不增、50 ms 内可见；盘根拖入 1000 个文件（目录）时对账 ≤ 200 ms；单测覆盖 S/I diff 与剪枝路径、隐藏项。
- 实测：⬜

## T1.1 Delta + 墓碑（O(变更量)）

- 状态：⏳ 待实施
- **关键事实**：`refresh_in_place`（index.rs:2965）不是简单「整体重拼」——它已按区间复用旧表（`copy_gaps` + 路径追加到 blob 尾部），成本主要在：区间计算、`enumer_sub`/`keep_sub` 的 `prefix_bounds` 二分、以及**发布时整份缓存重写**（`publish_to`，1 MB 分块 + 有界 fsync）。
- 因此本任务实际要解决两件事，不能混为一谈：
  1. **刷新成本**：实测 100–300 ms（文档口径）来自 760 万条的区间拼接与排序；Delta 化后目标 < 15 ms。注意条目表必须保持路径升序（`prefix_bounds` 依赖有序），所以 Delta **不能破坏 base 有序性**：增量条目要么作为独立有序段（`Vec<Item>` 局部排序 + 归并视图），要么改动查询层的区间定位逻辑。
  2. **发布成本**：整份 457 MB 重写是写盘放大的唯一来源；Delta 追加段（`index-v1.delta`，只追加 + 定期 compaction 合并）可把常态写盘降到 KB–MB。
- 依赖前序事实：`copy_gaps` / `prefix_bounds_raw` / `subtree_prefix` 的语义必须在 Delta 视图下保持不变，否则 `prefix_covered`（index.rs:766）会误判「根未被索引覆盖」，导致零命中回退遍历（假阴性风险的反向——变成慢路径）。
- 子切片建议（降低单次风险）：
  - T1.1a：发布侧增量段（不动查询）——写盘放大先降下来，风险最低。
  - T1.1b：刷新侧 Delta（有序段 + 查询合并视图）——性能目标；必须配「索引结果 == 遍历结果」5000 文件合成树对照。
  - T1.1c：compaction（空闲/阈值触发）+ v8 格式与旧格式只读兼容。
- 验收：刷新 P95 ≤ 15 ms；1000 次变更写盘 ≤ 20 MB；reader 1 s 内可见；v7 缓存只读可用。
- 实测：⬜

## T1.2 二级预过滤

- 状态：⏳ 待实施；**已完成代码复核，结论如下**
- 已存在的快路径（不要重复实现）：`ItemMatcher::fast_literal` + `scan_literal_chunk`（index.rs:598）——纯字面量、非路径匹配时，把 chunk 内名字拼成一块连续缓冲再全局子串扫描，已避开逐条正则。
- 真实缺口：
  1. `exts` 过滤发生在**命中判定之后**（`match_item_with`，index.rs:793）：带后缀的查询仍要全表匹配名字。扩展名倒排（或首位字母/扩展名合并掩码）可把候选缩到 1/N。
  2. 语法查询（`ql.rs`，含 AND/OR/否定）没有快路径，逐条匹配；`fast_literal` 只覆盖「单个安全字面量」。
  3. 大小写不敏感字面量：`safe_literal` 对 `case_insensitive` 正则的处理需在实施前复核（`safe_literal` 单测 index.rs:4890 起）。
- 设计：扩展名倒排（u32 posting，4 B/条，≤30 MB；超限降级 Top 200 扩展名）+ 对 `exts` 非空查询先求并集区间；字面量快路径扩展为「子串定位 → 二分取条目」时再评估是否值得（当前 chunk 拼接已足够）。
- 验收：`exts` 查询扫描条目数下降 ≥ 80%（`stats.last_scanned` 对照）；结果与遍历一致；内存增量 ≤ 30 MB。
- 实测：⬜

## 下一步（按风险从低到高）

1. T1.4 stats（无行为变更，纯度量）
2. T1.3 盘根对账（两处 `NEED_FULL_SCAN` 同改）
3. T1.2 扩展名倒排
4. T1.1a 发布增量段 → T1.1b Delta 刷新 → T1.1c compaction + v8
