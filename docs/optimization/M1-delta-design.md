# M1.1 增量发布与 Delta 刷新：设计定稿（待实施）

> 前置实测（Lead，2026-11-30）：写者常驻 CPU 110–125% 单核；缓存每约 2 分钟整份重写 460 MB（≈3.8 MB/s）；journal 2 分钟涨 666 KB；`refresh-stamp` 未动 → 开销来自高频增量刷新 + 整份发布，而非全盘巡。
> 微基准（`refresh_in_place` 在 290 万条目索引 + 1 个脏目录的耗时）尚未测，T1.1b 第一步必须先补这个数字。

## 1. 为什么拆成 a/b/c

| 子切片 | 解决的问题 | 改动面 | 风险 | 依赖 |
|---|---|---|---|---|
| T1.1a 发布增量段 | 写盘放大（460 MB/2 min） | `publish_to` / `load_cache_from` / 文件布局 | 中（格式变更，但可整段回退） | 无 |
| T1.1b 刷新 Delta | 刷新耗时（100–300 ms → ≤15 ms）与刷新期 CPU | `refresh_in_place` / `query_with` / 区间定位 | 高（排序不变量） | T1.1a 落地后更好做 |
| T1.1c compaction + v8 | 长期收敛、格式演进 | 合并线程 / MAGIC | 中 | a+b |

## 2. T1.1a：增量发布段（P0）

### 2.1 现状
- `publish_to`（index.rs:4387）把 blob/items/dir_blob/dirs 四段整份搬到临时文件再 rename；460 MB × 每 2 分钟是常驻写盘。
- 增量刷新只往 blob 尾部**追加**路径、items 表按区间增删（`copy_gaps`），也就是说：**旧条目字节大部分没变**，整份重写纯属浪费。

### 2.2 设计
- 缓存目录新增 `index-v1.delta`：只追加的段文件，每段 = 头（magic `RSKDLT\x01`、base_built_unix、段序号、条目数、blob 字节数、flags）+ 若干「操作」：
  - `SET(path, size, mtime, is_dir)`：插入或覆盖该路径的条目；
  - `DEL(path)`：墓碑删除。
- 写者每轮刷新后：把 diff（新增/删除/元数据变更路径，而不是整表）编码成一段追加到 delta 文件并 `fsync`；**不重写 base**。段数或体积超过阈值（如 256 段 / 32 MB）才触发一次 base 重写（= compaction）。
- 读者：mmap base + 顺序读 delta 全部段 → 在内存里构建 overlay（`HashMap<PathHash, Item>` + `HashSet<PathHash>` 墓碑），查询时 base 结果逐条过滤/覆盖，再并上 overlay 的新增项。overlay 条目数通常 < 5 万，代价可忽略。
- 兼容：base 仍是 v7 格式，无 delta 时行为与现在完全一致；delta 文件损坏/版本不符 → 丢弃 delta 并按 base 作答（宁可旧，不可错），同时后台触发 compaction。
- 顺序保证：同一进程内 delta 追加与 base 重写互斥（复用 `PUBLISH` 租约 + 现有 `CACHE_PUBLISH` 锁）；段格式自带 base_built_unix，base 一变旧 delta 全部作废（rename 原子性保证）。

### 2.3 验收
- 1000 次文件变更（隔离 `fixtures` 树 + 合成 Index）累计写盘 ≤ 20 MB（现状为整份 460 MB × N 次）。
- reader 进程在写者追加 delta 后 ≤ 1 s 看到新文件（`ensure_mapped` 需要识别 delta 变化：按 (base mtime/len, delta len/seq) 组合 stamp）。
- delta 损坏（截断/魔数错）时：查询结果等于 base 快照结果，不 panic，`stats.delta_len=0` 且有 `delta_degraded=true` 标记。
- 单测：编码/解码往返、SET 覆盖 DEL、墓碑过滤、base 换代后 delta 作废、段数阈值触发 compaction。

## 3. T1.1b：刷新 Delta（P1，a 之后）

- 目标：单脏目录刷新 ≤ 15 ms（当前未测，先补基准），且刷新期不再重建 290 万条 items 表。
- 关键不变量：**条目表按路径升序**，`prefix_bounds_raw` / `subtree_prefix` / `prefix_covered` 都依赖它。因此 base 表不可就地乱序插入；Delta 必须作为「有序覆盖层」并由查询层合并，或采用「base 分代 + 段内有序」的多段结构（类似 LSM 的 L0），查询时按段二分。
- 推荐路径（风险最低）：把 T1.1a 的 overlay 从「发布侧」扩展到「内存侧」——刷新只产生 diff 写 overlay，`query_with` 在 base 扫描结果上套用 overlay（过滤 + 覆盖 + 追加）。这样刷新 = O(diff)，且完全不碰 base 表。
- 代价：查询多一次 overlay 过滤（通常 < 5 万条），对 600 万条目全表扫描的影响 < 1%；需要基准复测确认。
- 验收：单脏目录刷新 P95 ≤ 15 ms；600 万合成索引 hit/zero P95 回退 ≤ 10%；「索引结果 == 遍历结果」在 5000 文件 fixtures 树上 0 差异。

## 4. 顺序与回滚

1. 先补微基准（`#[test] #[ignore]` 探针：290 万条目 + 1 脏目录刷新耗时）→ 写进 M1-progress。
2. T1.1a 实现 + 门槛机测；一个独立 commit，出问题 revert 即回到整份发布。
3. T1.1b 在 a 稳定后再做；query 层改动必须配一致性测试。
4. T1.1c compaction 与 v8 格式最后做，负责把 delta 折叠回 base。