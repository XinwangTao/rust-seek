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

- 状态：✅ 已完成（2026-11-30 实测，工作树 v5.14.0）
- 字段：`entries/dirs/cache_bytes/built_unix/mode/delta_len/tombstone_len/last_refresh_us/last_query_us/last_scanned/full_scans/publish_count/publish_bytes/load_ms`
- 暴露：`seek --stats [--json]`（JSON 单行、字段名与结构体同名；不带 `--json` 为 `key: value` 逐行）、MCP `index_stats`（空 `inputSchema`，`arguments:{}` 即可）。GUI 状态胶囊仍待接（本切片未做）。
- 实现要点：`stats()` 持索引锁只取字段、立即释放，`cache_bytes`/`reader_mode()` 的 IO 全在锁外；`query_with` 的扫描条目数用 **worker 局部 `usize` 累加、结束时 `fetch_add` 一次**（热路径无逐条目原子操作）；`refresh_in_place` 的 4 条返回路径都写 `last_refresh_us`。
- 口径说明：计数器是「本进程最近一次 / 累计」——只读进程 `publish_count/publish_bytes/last_refresh_us/full_scans` 恒 0，`last_query_us/last_scanned` 只有真的执行过 `query_with` 才非 0；`delta_len/tombstone_len` 等 T1.1 落地后才有值。`qos_level` **未纳入**：`qos` 只有 setter（`set_background`/`set_polite`/`apply`）没有可读当前档位，等有读取需求再加。
- 验收：字段齐全；writer/reader 两种 mode 单测（`stats_fields_after_build`、`query_updates_query_counters`、`publish_updates_publish_counters`）；`cargo test --lib` **79 passed / 0 failed / 14 ignored**（`--target-dir target\verify-stats-dev`）。
- 实测（`target\verify-stats\release\seek.exe --stats --json`，只读模式，读的是 GUI 15936 维护的生产缓存）：
  - `entries=2,898,769`、`dirs=467,100`、`cache_bytes=471,712,384`（450 MB）、`built_unix=1,796,006,501`、`mode=reader`
  - **`load_ms=30–31`**（官方口径 = mmap + 两段 UTF-8 校验 + 解析）→ 对 ≤ 50 ms 门槛 **PASS（余量 1.6×）**；基线里 95–104 ms 的「首次 search」代理口径就此作废，不得再当 `load_ms` 用
  - `last_query_us=0`、`last_scanned=0`、`last_refresh_us=0`、`full_scans=0`、`publish_count=0`、`publish_bytes=0`：只读 CLI 进程不查询/不刷新/不发布 → n/a（reader），符合预期
  - MCP：`tools/list` 含 `index_stats`（`inputSchema={"type":"object","properties":{}}`），`tools/call` 返回同一份 JSON 文本，进程退出码 0
- 遗留：GUI 状态胶囊未接；`qos_level` 待 `qos` 提供只读口径；「下一步」列表里 T1.4 一行可勾掉。

## T1.5 ≥600 万条目合成索引基准

- 状态：✅ 已完成（2026-11-30；Lead 独立复跑 1 次，3 次 worker 运行 + 1 次 Lead 运行数字一致）
- 产物：`scripts/acceptance/make_synthetic_index.ps1`（造 v7 缓存，内嵌 C# 单遍顺序写 + 回读自检 + 真实缓存护栏）、`scripts/acceptance/bench_scale.ps1`（LOCALAPPDATA 隔离 + 只读子进程 + 四项加载断言）、`docs/optimization/scale-bench.md`、`target/acceptance/scale-mcp-6000000*.json`。
- 合成规模：6,000,000 条（目录 5,995 + 文件 5,994,005），缓存 360,107,984 B。
- 实测（全表口径：hit `0001234` 命中 12 条不早停；zero `zzz_no_hit_scale`；dense `0001` 早停补充）：

  | 组 | run1 P95 | run2 P95 | run3 P95 | Lead 复跑 P95 | 门槛 |
  |---|---:|---:|---:|---:|---|
  | hit（全表） | 7.69 ms | 8.81 ms | 8.41 ms | 7.47 ms | ≤ 30 ms PASS |
  | zero（全表） | 8.17 ms | 9.04 ms | 11.99 ms | 7.69 ms | ≤ 30 ms PASS |
  | dense（早停） | 1.78 ms | 1.91 ms | 2.48 ms | 1.92 ms | 补充口径 |

  峰值 WS ≈ 360 MiB（mmap 常驻）；进程启动→initialize 54–71 ms；首次 search 加载代理 46–53 ms（**不是 load_ms**；官方 load_ms 由 T1.4 给出 29–34 ms）。
- 结论：**M1 查询侧门槛在目标规模（600 万）成立，余量 2.5–3.9×**。因此 M1 剩余的真实工作不是“把查询做快”，而是 **T1.3（盘根变更误触发全盘巡）与 T1.1（刷新耗时 + 写盘放大 + 写者 CPU）**。
- caveat：合成路径短（15–28 B）/扩展名单一（对缓存与匹配更友好），绝对值不可与真实 288 万索引横向比较；fixture 超 120 s 会被判 stale 并自动重建（见 scale-bench.md §2.4）。

## T1.3 盘根非递归对账

- 状态：✅ 代码与单测完成（2026-11-30）；**端到端验收待部署新写者后执行**（见 §5 复核结论）
- **关键事实（推翻规划初稿的假设）**：`build()`（index.rs:3693）在枚举盘根时**本来就只取直接子项**——每个盘根是一个独立工作根，`depth: 0` 的条目进索引、子目录入队，盘根本身不产生 Item（索引里没有 "D:/" 这一条）。
- 因此 `subtree_prefix("D:/") == "D:/"` 的区间 = 该盘根直接子项 + 全部后代，**并不等于盘根子项集**；对账必须用「盘根下的条目数 / 直接子项集合」，不能直接用 `prefix_bounds`。
- 设计（修订版）：
  1. `reconcile_drive_root(drive)`：fastwalk depth=1 精准枚举（`fastwalk::Options` 增加 `max_depth: Option<usize>`），得到直接子项集合 S。
  2. 索引侧取「该盘根的直接子项」：从 `items` 中按前缀二分，仅保留**不含额外 '/'**的路径（`path[d.len()..] .find('/').is_none()`），得集合 I。
  3. diff(S, I) → Delta（新增/删除/元数据变更）；不触碰后代。
  4. 盘根本身的 mtime 变化仍只作为「可能变了」的提示，不再置 `NEED_FULL_SCAN`。
- 顺带发现（同类问题）：`index.rs:3010-3012` 在增量 hint 路径遇到盘根键时同样置 `NEED_FULL_SCAN`（`refresh_in_place` 内），与 `refresh_with_mode:1793` 是两处，T1.3 必须同时改，否则监听推进来的盘根变更仍会触发全盘巡。
- 验收：盘根建/删 1 个文件后 `stats.full_scans` 不增、50 ms 内可见；盘根拖入 1000 个文件（目录）时对账 ≤ 200 ms；单测覆盖 S/I diff 与剪枝路径、隐藏项。
- 实测：⬜（端到端待部署后补；单元级已通过）

## 5. Lead 复核结论（T1.3，2026-11-30）

### 5.1 已确认正确的设计判断
- `build()` 只取盘根直接子项、索引里没有 `D:/` 这一条 —— 与代码一致。
- 两处 `NEED_FULL_SCAN`（`refresh_with_mode` 与 `refresh_in_place` 的 hint 路径）都已改走展开逻辑。
- 6 条单测覆盖：新增文件 / 删除文件 / 新增目录 / 删除目录 / 目录 mtime 变 / 剪枝目录跳过，全部通过；另有批量文件预算用例。

### 5.2 端到端探针：**已通过**（部署新写者后复测，2026-11-30 14:1x）

- 前置：新构建已部署到安装位（详见 [M4-progress.md](./M4-progress.md) §3.5），它成为唯一写者。
- 探针：在 `F:\` 根创建 `_t13d_<rand>.txt`，用 `seek.exe --search <name> --roots F:/` 每 100 ms 轮询。
- 结果：**create→hit = 729 ms**（目标 ≤ 2 s）；删除后 **183 ms** 消失；探针文件已清理。
- 佐证：变更日志里出现 `F:/` 这一条（`contains_F_root: True`），说明写者走的是「盘根对账 + journal 追加」而不是置 `NEED_FULL_SCAN`。
- 复跑脚本：`target/acceptance/probe-t13.ps1`。

### 5.2b 早前一次「未命中」的原因（记录以免误判为缺陷）

早前我用 `--plain` 参数轮询，而 `seek.exe` 没有该参数（解析失败 → 只打印用法），所以看起来「搜不到」；改用正确参数后 729 ms 命中。**不是 T1.3 的缺陷**。
- 探针：在 `F:\` 根创建 `_t13_probe_<rand>.txt`，用新构建的 `seek.exe --search <name> --roots F:/` 轮询 2 s。
- 结果：**未命中**（`create->hit=False`）；删除后 302 ms 内消失（`delete->gone=True`）。
- 原因（已核实）：`seek.exe` 是**只读读者**（`RUST_SEEK_READONLY=1`），它看到的是**写者（已部署旧 GUI）发布的快照 + 写者 journal 回放**。旧写者仍按旧逻辑把盘根变更判成 `NEED_FULL_SCAN`、发布周期约 2 分钟，所以读者 2 s 内看不到新文件；删除能立刻看到是因为 journal 回放里没有该路径。
- 结论：**T1.3 的收益只在写者生效**；要端到端验证必须跑新写者，而当前机器上唯一写者是用户正在使用的已部署实例（旧构建）。

### 5.3 端到端验收方案（T1.3 出口条件，部署后执行）
1. 部署新构建（T4.1 已验证：隐藏态 CPU 0.0%，可安全替换），由它成为唯一写者。
2. 重跑同一探针：期望 `create->hit` ≤ 2 s（写者立刻感知并写 journal，读者回放）。
3. 用 `seek --stats --json` 观察写者侧 `full_scans` 在盘根变更后**不增加**（T1.3 的核心断言）。

## T1.1a 发布增量段（已实现并实测）

- 状态：✅ 代码 + 单测 + 隔离实测完成（2026-11-30）；compaction 阈值触发路径由单测覆盖。
- 机制：缓存旁新增只追加的 `index-v1.delta`（MAGIC `RSKDLT\x01\x00`，段头 32 B + 操作流 SET/DEL），写者每轮刷新只 append 一段（**不再整份重写 base**）；读者 mmap base 后叠加 delta overlay（`load_delta_overlay`），delta 损坏/版本不符则**退回 base**并置 `delta_degraded=true`。段数 > 64 或体积 > 32 MB 才触发 compaction（整份 publish 并删 delta），可用 `RUST_SEEK_DELTA_SEGMENTS` / `RUST_SEEK_DELTA_BYTES` 覆盖。
- 新增 stats 字段：`delta_segments` / `delta_bytes` / `delta_degraded` / `compactions`。
- **Lead 实测（隔离写者，用真实缓存副本避免全盘建库）**：
  | 观测项 | 结果 |
  |---|---|
  | 变更 200 个文件（约 16 s 内创建） | base 缓存 **mtime 未变、大小不变（424 MB，base_rewritten=False）** |
  | `index-v1.delta` | 954,128 B（6 段；stats 采样时 459,434 B） |
  | `publish_count` / `publish_bytes` | **0 / 0**（没有整份重写） |
  | `full_scans` | **0**（T1.3 生效：盘根/普通目录变更不再触发全盘巡） |
  | 只读读者可见性 | `seek --search f199 --roots <fixtures>` 命中（≤ 1 s） |
- 对照：旧行为同一时间窗内一次 publish 就是 **437–474 MB**，且每约 120 s 一次 → 常态写盘从约 3.7 MB/s 降到 **KB–MB 级/分钟**。
- 已知代价：delta 段在 compaction 前会累积（阈值上限 32 MB）；首次加载後的一次全盘 stat 巡仍是 `last_refresh_us ≈ 4.07 s`（这是 T1.1b 的目标，不是 T1.1a）。

### T1.1a 修复与复测：persist 路径不再整份重写 base + 段数阈值 8192（2026-11-30 15:2x）

> 本节补充/修正上面「T1.1a 发布增量段（已实现并实测）」小节：首版部署到真实写者后，Lead 实测发现 persist 路径仍每 120 s 整份重写 base（详见下表首行），已定位并修复；同时 64 段阈值在本机实测过低，默认值改为 8192。上面小节的「段数 > 64」与「120 s」相关描述以本节为准。

- 状态：✅ 实现 + 单测 + 隔离写者实测完成（2026-11-30）；真实写者复测由 Lead 执行（下面「隔离写者实测」表 + 5 分钟 stats 序列即本轮证据）。
- 代码（全部在 `src/index.rs`；未改 Cargo.toml / 其它 src）：
  - 新文件 `index-v1.delta`（与 `index-v1.bin` 同目录）。只追加段：
    - 段头 32 B（小端）：magic `RSKDLT\x01\x00` | seg_seq u64 | base_built_unix u64 | ops_count u32 | reserved u32（= base 文件标签：长度 + mtime 混合哈希，防「同一秒内 base 换代」把旧 delta 套到新 base 上）。
    - 操作：op u8（1=SET / 2=DEL）| reserved u8 | path_len u16 | size u64 | mtime u64 | kind u8（0=文件/1=目录）| pad u8 | path（UTF-8、正斜杠）。
  - 写侧：`refresh_in_place` / `apply_direct_child_ops` 在改表前把本轮净变化记进线程本地缓冲（新增/元数据变化 → SET；被丢且未重新枚举 → DEL；内容没变的条目**不写**），刷新成功后 `flush_after_refresh()` append 一段 + `flush` + `sync_data`，**不再整份 publish**。只有 compaction（段数 >8192 / delta >32 MiB / base 与 delta 世代不符 / delta 损坏）才 `publish_to` 整份重写 base，成功后删除 delta。
  - **persist 路径修复（Lead 实测反馈的 120 s 整份重写根因）**：`persist_if_dirty()` 原先只看 `SAVED_GEN != CONTENT_GEN`，而「另一个线程刚刷新完、delta 还没 append」的瞬时代数差会落进 `publish_throttled()` → 每 120 s 整份写 450 MB。现在 delta 可用时 persist **绝不整份 publish**（保持脏标记即返回，刷新线程会 append）；只有 `DELTA_FALLBACK_NEEDED`（append 失败 / compaction 发布失败）才回退整份 publish。判定抽成纯函数 `persist_should_full_publish(saved, cur, fallback)` 并配单测。
  - 读侧：`load_cache_with_delta()` = mmap base + 顺序解析全部段 → 覆盖层（added 按路径去重、后写覆盖先写；removed 墓碑）。`query_with` / `candidates` 套 overlay（墓碑过滤 → 同路径元数据以 overlay 为准 → 追加 base 没有的新增项、不重复）；`prefix_covered` 也算 delta 覆盖；`ensure_mapped()` 映射戳扩为 `(base_len, base_mtime, delta_len, delta_mtime)`，只有 delta 变时只重建覆盖层、不重载 base；`try_load()` 在只读进程里同样叠 delta（`seek --stats` 可见 delta 指标）。
  - 退化语义：magic/版本/截断/UTF-8/段间混代等任何异常 → 忽略 delta 按 base 作答 + `IndexStats.delta_degraded=true`，不 panic；base 换代（built_unix 或标签不符）→ 旧 delta 忽略（Stale，不算退化）。
  - stats 新字段：`delta_segments` / `delta_bytes` / `delta_degraded` / `compactions`（既有字段未改未删）。阈值可用 `RUST_SEEK_DELTA_SEGMENTS`（默认 8192）/ `RUST_SEEK_DELTA_BYTES`（默认 32 MiB）覆盖。
- 单测（`cargo test --lib --target-dir target/verify-t11a-dev`）：**169 passed / 0 failed / 15 ignored**（含其它切片用例）。T1.1a 新增 10 个：段编解码往返；SET 覆盖 / DEL 墓碑 / 后写覆盖先写（SET 救活墓碑）；查询套 overlay（墓碑消失、新增命中、元数据以 overlay 为准、不重复）；base 换代后旧 delta 忽略（含同秒换代标签）；损坏 delta（魔数错/截断）退化到 base；compaction 删除 delta；刷新路径捕获 SET/DEL；`persist_should_full_publish` 决策；delta 已 append 后 persist 不动 base（base mtime / publish_count 不变、delta 保留）。
- 隔离写者实测（`LOCALAPPDATA=target/t11a-cache`、`RUST_SEEK_INSTANCE_SUFFIX=lead-t11a`、`RUST_SEEK_TEST_ISOLATED=1`、`RUST_SEEK_QOS_FORCE=balanced`；base **466 MB / 292 万条目**；fixtures `F:/t11a-fixtures` 每 200 ms 建/删文件；统计读 GUI 旁路 `stats.json` + 进程 `IO Write Bytes/sec`）：

  | 窗口 | publish_count | compactions | base mtime | delta | IO 写盘 | CPU(单核) |
  |---|---:|---:|---|---|---|---:|
  | 首版（真实写者，Lead 实测） | 每 120 s +1 | 每 120 s +1 | 每 120 s 整份重写 (~450 MB) | 段被丢弃重建 | ≈ **3.75 MB/s** | 23.85% |
  | persist 已修、仍用 64 段（5 min churn） | 1 → 5 | 1 → 5 | 每 ~85 s 变（整份） | 段被清空重建 | 1.88 GB / 452 s ≈ **4.2 MB/s** | 15.88% |
  | 修复后 5 min churn（1500 次变更） | **0 → 0** | **0 → 0** | **15:12:04 不变** | seg 47→357、delta_bytes 627,584→1,420,215 **单调增长** | 2.66 MB / 447 s = **0.36 MB/min** | 16.19% |
  | 修复后 2 min 空闲 | 0 | 0 | 不变 | 段/字节微增（ambient 变更） | 0.24 MB / 173 s = **0.08 MB/min** | 11.87% |

  - 结论：**publish_bytes 从改前 450 MB/120 s 降到 0**（5 min + 2 min 窗口内 0 次整份重写）；写盘量 0.36 MB/min（churn）/ 0.08 MB/min（空闲），远低于 5 MB/min 门槛。CPU 空闲 11.87%，与改前 11.6% 同量级（该实例是与用户实例并存的第二个写者，且本机 ambient 变更持续触发刷新，delta append 的 fsync 每轮一次；未下降部分来自刷新本身而非写盘）。churn 期 CPU 16.19% 是「每 1.2 s 重枚举活跃目录」的既有成本，不属于 T1.1a 范围。
  - 阈值依据：活跃变更下每 ~1.2 s 一轮刷新 → **每秒 1–1.5 段**；设计稿的 64 段阈值 = base 每 ~85 s 整份重写（≈5 MB/s，比改前更差，修复前 5 min 实测 compaction 4 次即为此）。按「publish_bytes ≤ 5 MB/min」反推：450 MB / 91 min，90 段/min → 需 ≥8200 段，故默认段数改 **8192**（体积仍由 32 MB 兜底）。`RUST_SEEK_DELTA_SEGMENTS=64` 可复现旧阈值对照。
- 读者一致性（隔离写者运行中，`seek.exe --search <name> --roots F:/t11a-fixtures --use-index --json`）：
  - 20 个新文件创建后 3 s：`count=20`、`source=index`；与 `--fresh` 遍历结果集**逐路径完全相等**。
  - 单文件 create→索引命中 **325 ms**、delete→消失 **359 ms**（零命中时按 dirty 标记回退遍历兜底，因此不受写者 1.2 s 批处理的延迟影响）。
  - 读者 `--stats`（隔离 `LOCALAPPDATA`）：`mode=reader`、`delta_segments=318`、`delta_bytes=3,948,924`、`delta_degraded=false`、`load_ms=31–59` → 只读进程确实叠上了 delta。
- 遗留 / 决策：
  - **段数阈值 64 → 8192 是对设计稿的偏离**（依据见上；若坚持 64，活跃变更下写盘量必然回到 ~5 MB/s）。
  - 长寿命只读读者（MCP）在 delta 变化时重解析整个 delta 文件（≤32 MiB，典型 1–3 MB，几 ms）；T1.1c 的折叠/compaction 可进一步降低。
  - delta 模式下 journal 需保留「自 base 以来变过的目录」直到 compaction（体积上限 8 MiB，超限触发全盘巡兜底）；与 compaction 周期耦合，建议 T1.1c 一起收敛。

## T1.1b 刷新 Delta 化 + 事件刷新合并去抖（2026-11-30，工作树 2054c77）

- 状态：✅ 代码 + 单测 + 合成索引实测完成；**真实写者端到端复测待 Lead 部署后执行**（步骤见本节末）。
- 目标：把增量刷新从 165–223 ms 压到 **P95 ≤ 15 ms**；同时回答 Lead 采样发现的「CPU 主要是刷新触发太频繁」问题——本切片两项一起做。

### 1. 刷新不再重建 base 表（大表）

- 代码：src/index.rs 的 refresh_in_place_impl 新增 delta 分支：条目数 ≥ `DELTA_REFRESH_MIN_ITEMS`（默认 100,000，`RUST_SEEK_DELTA_REFRESH_MIN_ITEMS` 可覆盖）时：
  1. 保留原「找出脏目录 + 枚举」逻辑，得到 `fresh`（新条目）/`fresh_d`（访问到的目录）/`enumer`（被枚举目录）；
  2. 用与原路径相同的区间算法算 `item_drop = enumer 子树 - 被跳过子树`，再由 **delta_capture_plan_effective** 生成净变化：base 里被丢且没重新枚举 → `DEL`；覆盖层里新增、本轮没再出现 → `DEL`；本轮枚举项与**有效旧状态（base + 当前覆盖层）**比较，变了才 `SET`（只对照 base 的旧实现会把「删了又建回来」永久埋在墓碑里，单测 `delta_plan_resurrects_deleted_path` 钉住）；
  3. **base 条目表 / 目录表一条都不动**（`mem::take` 后原地放回），变化只叠到内存 `Index.overlay`（新增 `DeltaOverlay::apply_ops`：O(added+ops) 就地合并，语义与从头重放一致）；
  4. 覆盖层视角的目录状态（`effective_dir_mtime`）参与「这棵子树要不要枚举」判断：新目录不再被当已知而漏枚举，被删后重建的同名目录也会重枚举（目录表在 delta 模式下是冻结快照）；
  5. T1.3 盘根定点更新同步改为 `apply_direct_child_ops_delta`：只改覆盖层。
- 小表（< 10 万条）保留整表重建：O(N) 在 10 万条以下比维护覆盖层更便宜，也让既有单测的合成小索引行为不变（t13/refresh 单测仍走旧路径）。
- **compaction**（`materialize_overlay` + `compact_and_publish`）：覆盖层超上限（默认 20 万条，`RUST_SEEK_DELTA_OVERLAY_MAX`）或 delta 段数/体积超阈值/世代失配/损坏时，把 added/removed 合并进 base（条目表 + 目录表按路径归并，`repack` 清路径池空洞）再 `publish_to` 整份发布，成功后删除 delta、复位写侧状态。**只在 compaction 时整体重建 base**，不变量保持。
- 失败语义（禁止假阴性、不丢变更）：
  - 一次枚举要丢 >20% 条目 ⇒ 拒绝本次刷新、base 原样、覆盖层不落半截改动，置 `NEED_FULL_SCAN` 等退避全盘巡兜底；
  - delta append 失败 ⇒ 操作放回进程级积压（`DELTA_RETRY_OPS`），下一轮重试；需要 compaction 时直接合并发布（不能 `publish_cache`——delta 模式下内存 base 不含覆盖层）；
  - compaction 发布失败（租约/写盘/期间索引被整份重建）⇒ 覆盖层放回（`merge_older_overlay`，仅当内容代数未变），变更继续由后续 delta 带给读者。

### 2. 事件驱动刷新合并 + 去抖（高频触发点与修正）

- **真正的高频触发点**：`nudge_fast_refresh`（`note_dirty` 每个监听事件批次调用一次）→ `ensure_fast_refresh_thread` 的循环：等事件 → `sleep(1200ms)` → `refresh_now_mode(false)`。本机环境变更持续不断，notify 标志每轮都已置位，所以实际节拍 = 1.2 s + 一次刷新（实测 190 ms）≈ **1.4 s/次 ≈ 43 次/分钟**。修正 Lead 的推算：你给的 `delta_segments` 393→623 在 6 min 内是 **230 段/6 min = 38.3 段/分钟**（不是 75/min），与「1.4 s 一次」吻合；CPU 12.0% ≈ 38/min × 0.19 s 也吻合。次要触发点：`schedule_refresh`（实时输入路径，1 s 节流，空闲不触发）与 main.rs 维护循环（30 s/轮，≤2 段/分钟）。
- 改法：`ensure_fast_refresh_thread` 先等到「距上次刷新满 `fast_refresh_min_interval_ms()`（默认 **5 s**，`RUST_SEEK_FAST_REFRESH_SECS` 可覆盖）」，再把攒在 `DIRTY_DIRS` 里的全部脏目录一次刷掉；后台维护/实时补刷同样受 `refresh_now_mode` 的后台去抖闸约束；前台显式搜索（用户等结果）不受限。稳态段数上界 = 60/5 = **12 段/分钟**。
- 新鲜度取舍（为什么不影响读者）：监听线程在 `collect_changes` 里**即时**把脏目录写 journal（`journal_append_dirty`，与刷新无关）；本次又在 `note_dirty` 里立即写「有未发布变更」标记（`mark_dirty_pending`，1 s 节流）。只读进程零命中时 `suspicious_miss` 因标记为真 → 走 `journal_overlay_with` 只回放这几十个脏目录（毫秒级）→ **新建文件 ≤3 s 可命中**，不依赖写者 5 s 的合并窗口。写者自身查询最多晚 5 s 看到新文件，属明确取舍。

### 3. 单测（cargo test --lib --target-dir target/verify-t11b-dev）

- **227 passed / 0 failed / 16 ignored**（含其它切片并行落地的用例；本切片新增 10 条 + 1 条 ignored 探针）：
  - `delta_overlay_apply_ops_equals_from_ops`（就地叠加 == 重放，后写覆盖先写）
  - `delta_plan_add_delete_and_mtime`（新增/删除/mtime+size 变化；没变的不写）
  - `delta_plan_resurrects_deleted_path`（删后重建必须 SET 救活墓碑）
  - `delta_plan_deletes_missing_overlay_add`（覆盖层新增项消失要 DEL）
  - `compaction_materialize_keeps_results_consistent`（compaction 后条目升序/墓碑消失/新增可见/元数据取新值/目录表补齐）
  - `overlay_limit_triggers_compaction_decision`（覆盖层超限判定，阈值为纯函数）
  - `fast_refresh_debounce_interval`（去抖判定；间隔 ≥1 s）
  - `delta_refresh_keeps_base_and_updates_queries`（集成：10 万+ 条索引刷新后 base 长度/条目不变，新增/删除/改大小在 query_with 里立即正确）
  - `delta_refresh_rejects_massive_drops`（丢 >20% ⇒ 拒绝、base 原样、覆盖层与待落盘缓冲均为空）
  - `delta_direct_child_ops_only_touch_overlay`（T1.3 定点更新只改覆盖层）
  - `live_refresh_cost_probe`（#[ignore] 性能探针）

### 4. 性能实测（cargo test --release --lib live_refresh_cost_probe -- --ignored --nocapture）

合成索引 = 真实临时目录树 + `Z:/synth/...` 合成条目；每轮在脏目录里新建文件后调 `refresh_in_place`，20 次取 P50/P95。A/B 对照用 `RUST_SEEK_DELTA_REFRESH_MIN_ITEMS=99999999` 把同一规模切回旧「整表重建」路径。

| 规模 | 路径 | 场景 | P50 | P95 |
|---|---|---:|---:|---:|
| 1,000,105 条 | **delta-only** | 1 个脏目录 | **830 µs** | **1,160 µs** |
| 1,000,105 条 | delta-only | 50 个脏目录 | 13.1 ms | 17.2 ms |
| 1,002,181 条 | 旧整表重建 | 1 个脏目录 | 15.9 ms | 16.3 ms |
| **2,902,180 条** | **delta-only** | 1 个脏目录 | **866 µs** | **1,042 µs** |
| **2,902,180 条** | 旧整表重建 | 1 个脏目录 | 44.6 ms | 60.4 ms |

- **验收对照：1 个脏目录 P95 = 1.04 ms @2.9M 条 ≤ 15 ms 目标（余量 14×）**；相对同一探针里旧路径（44.6 ms）快 **43–58×**。50 个脏目录是补充口径（17.2 ms @1M），不在 15 ms 验收内。
- 说明：探针的旧路径只包含「O(N) 重建条目表 + 归并」这一段（新建索引 blob 无空洞、脏子树小），所以 P95 60 ms 是**下界**；生产 165–223 ms 还包含长跑 blob 空洞触发的 `repack`（2.9M 条排序/搬运）与更大的脏子树枚举。delta 路径把这两项都绕开了：不重建表、不 repack。
- CPU 推算（按 Lead 的 2.9M 真实写者口径）：改前 ≈ 38 次/分 × 0.19 s = 12.0% 单核（与实测 12–15% 吻合）；改后 ≈ 12 次/分 × ~1 ms = **0.02%**（即使刷新成本不降，仅去抖也已把 12% 压到 ≈3.8%）。预期空闲 CPU ≤5%（≥2% 更好）成立的前提是段数确实被合并到 ≤12/min——需部署后按下面步骤复测确认。

### 5. 端到端复测步骤（Lead 部署新写者后）

1. 6 分钟采样 `stats.json`/`seek --stats --json`：`delta_segments` 增量 **≤72 段**（≤12 段/分钟）、`last_refresh_us` 应从 165–223 ms 降到 **≤15,000 µs**（预期 <5,000）、`publish_count` 保持 0。
2. 同步采 `telemetry --json`/进程 CPU：空闲 CPU **≤5%**。
3. 新鲜度：在监听覆盖的目录下建唯一名文件，每 500 ms 跑 `seek --search <name> --roots <dir> --use-index --json`，要求 **≤3 s 命中**；同时确认不依赖写者下一轮刷新（第 2 节：journal + dirty marker）。
4. 若段数仍 >12/min：先确认机器上只有**一个**写者（GUI）；两个写者会各自按 5 s 去抖 ⇒ 合计 24 段/分钟（进程内去抖不能跨进程合并，且各自内存视图必须自刷才不给假阴性）。

### 5b. 本机隔离写者预演（2026-11-30 16:22–16:26，非部署环境；用户实例未动）

- 做法：把真实缓存 base（470 MB）+ journal + publish-stamp 复制到 `target/verify-t11b-e2e`，用独立 `LOCALAPPDATA`/`RUST_SEEK_STATE_DIR`/`RUST_SEEK_INSTANCE_SUFFIX` 起第二个写者（`--hidden`，不抢用户实例租约、不写真实缓存）；3 分钟窗口采 `stats.json` + 进程 CPU，并在窗口内做一次「建文件 → 只读 CLI 轮询命中」。
- 已知干扰：拷贝的 journal 带 47 分钟（15:33→16:20）积压的 **17,935 个脏目录**，首轮 catch-up 刷新耗时 **8.7 s**（delta 模式；这是「重启/接管」恢复成本，旧整表重建路径只会更差，不属于稳态口径）；同期用户实例与并行 cargo 构建都在写盘。
- 窗口结果（含 catch-up，故是段数的上界）：`delta_segments` 0→10 = **3.3 段/分钟**（≤12/min ✓）、`publish_count`=0、`compactions`=0、`full_scans`=0。
- 读者可见性：建唯一名文件后每 300 ms 跑 `seek --search <name> --roots <dir> --use-index --json`（同一隔离缓存），**706 ms 命中**（≤3 s ✓）；当时写者正卡在一个 8.7 s 的大刷新里，说明可见性走的是 journal + dirty marker，不依赖写者本轮刷新完成。
- CPU：**77.5% 单核，不可作为稳态证据**——窗口含 47 min 积压 catch-up（多次秒级刷新）+ 本机并行构建的事件风暴；稳态 CPU 必须部署新写者后按 §5.1 复测。
- 结论：段数 ≤12/min 与读者 ≤3 s 两项在隔离预演中成立；CPU ≤5% 目标待部署后确认。隔离目录保留在 `target/verify-t11b-e2e` 供 Lead 复查。

### 6. 已知偏差 / 遗留

- compaction 的「base + 覆盖层 → 新 base」合并**在索引锁内**完成（一次性 100–300 ms），不是任务书写的「锁外合并」：锁外合并需要复制整张条目表 ~90 MB + 路径池 ~450 MB 才能给读者一致快照，峰值内存翻倍；compaction 是阈值级低频事件（覆盖层 20 万条 / delta 32 MB / 8192 段），这次停顿可接受。若后续要压掉，可做「双快照 + 原子换指针」。
- 小表（< 10 万条）仍是整表重建路径：有意保留（既有测试与极小索引更便宜），不是漏改。
- 覆盖层上限 20 万条是「查询时遍历 added 做匹配」的成本上界，不是内存上界；超限即 compaction。
- `refresh_in_place` 的「丢 >20% 拒绝」与旧路径同口径：用户真删掉一整棵大子树时会拒绝本次刷新并等全盘巡（旧行为，未在本切片改变）。
- 真实 2.9M 写者的 `last_refresh_us` / delta 段数 / 空闲 CPU / ≤3 s 命中尚未在本切片实测（需部署新写者；本机唯一写者是用户实例，不能 kill）。
- 重启/接管恢复成本：写者从一个很旧的 base（隔离预演里是 47 min 前）+ journal 回放恢复时，一次要枚举积压的约 1.8 万个脏目录（预演 8.7 s）。这是恢复路径而非稳态；旧整表重建路径同场景只会更差。若要压恢复时间，可把 journal 回放拆成多批（每批 ≤ 几千个目录）分批刷新，给查询/维护留出间隙。

## T1.1c 零命中硬时限：delta 增量维护 + journal 随 delta 收敛（2026-11-30）

- 状态：**已实现、已提交（3f73461）、已部署并在生产验证**（见 M2-progress「T1.1c 修复验收」：零命中 P95 7–14 ms、journal 稳定 1–14 KB、delta 72→168 段无劣化）。Lead 后续追加 `1ef5c4f`：delta 只在**有变更时**追加，安静机器「delta 很旧 ≠ 索引过期」——`delta_fresh` 在 mtime 超阈值后允许「写者心跳 ∧ mtime ≤ 15 min」仍为真，避免零命中误回退整盘遍历（部署实测 6.4 s）。
- 本切片改动面：`src/index.rs` / `src/mcp.rs` / 本文档。
- 前置事实：T1.1a+T1.1b 部署后出现**零命中回归**——命中查询 P95 16.7 ms 正常，零命中 P95 **7,691 ms**（上一版 4.78 ms），同期 delta 0.8–9.2 MB / 55–552 段、journal 0.5–1 MB；已回滚。

### 1. 根因（三条，全部按代码复核）

1. **delta 每进程每次（重）挂载都全量重放**：`attach_delta_overlay` → `load_delta_overlay` 每次 `fs::read` 整个 delta、扫全部段、`DeltaOverlay::from_ops` 重建覆盖层；delta 越大越慢。
2. **journal 只增不减**：`publish_to` 成功时才「删 journal + 复位头部」，而 delta 模式下 base 不再重写 ⇒ 该分支永不触发，`journal-v1.txt` 随运行时间单调增长。
3. **零命中路径被脏目录数顶穿**：`journal_overlay_with` 在 `dirs.len() > OVERLAY_MAX_DIRS(2000)` 时返回 `None` → 调用方退回整盘遍历（mcp 零命中即 20 s 预算的真实遍历）。

### 2. 修复 A：delta 覆盖层增量维护（`Index::delta_applied_bytes`）

- `Index` 新增字段：`delta_applied_bytes: u64`（默认 0，永远停在**段边界**）、`delta_segments`、`delta_state`、`delta_mtime_nanos`、`delta_last_seq`。
- `attach_delta_overlay` 现在的决策：
  1. 读 delta `metadata(len, mtime)` + 头 32 B（`delta_head_identity`）校验第一段 `base_unix/tag`；
  2. 同一文件、`0 < applied <= len`、mtime 未倒退 ⇒ `seek(applied)` 后**只 read `[applied..len]`**，`parse_delta_tail` 逐段解析**完整段**（末尾半截段视为「写者正在追加」：不应用、不推进），逐段 `DeltaOverlay::apply_ops`；要求段 `seq` 从上次 `+1` 连续递增（delta 被删后重建会从 1 重来 ⇒ 拒绝增量）；
  3. 首次 / base 换代 / 文件变短 / 结构损坏 / seq 不连续 ⇒ 退回原全量路径；解析失败置 `Degraded` 并严格按 base 作答。
- 不变量（单测钉住）：同一进程连续 N 次追加 + 每次增量 attach 后的 `added/removed` 必须与「一次全量解析」**逐元素相等**；破容器（同 base 重写 delta、文件截断、末尾半截段）必须安全退化。
- 查询语义零变化：覆盖层仍是同一套 `added/removed` 结构，`apply_overlay_to_query/candidates` 未改。

### 3. 修复 B：journal 随 delta 收敛

- 抽出 `reset_journal_for(base_unix)`（publish_to 与新路径共用）：把日志原子重写成「头部 + **尚未进 delta 的 pending 脏目录**（`DIRTY_DIRS` 去重排序）」。
  - 不能简单删文件：delta 追加与 reset 之间新到的事件只在内存里，删文件会让读者 `journal_replay` 拿到 `None` 而退回整盘遍历。
- `persist_if_dirty` 与 `flush_after_refresh` 的 `DeltaAppend::Ok` 分支都调用 `reset_journal_after_delta()`：delta 权威记录的变化不再重复写进 journal。
- `dirty_after_snapshot()` 改为纯判定 `dirty_marker_needs_replay(marker, built, delta_mtime)`：**delta mtime ≥ marker 时刻 ⇒ 返回 false**（未发布变更已进 delta，不再驱动零命中回放/整盘遍历）。
- 单测：reset 后只剩头部且可回放为空；pending 目录保留；连续 50 轮「追加→reset」体积恒定；dirty 判定四组合。

### 4. 修复 C：零命中硬时限（绝不 7.7 s）

- `journal_overlay_with` 拆出 `journal_overlay_bounded`：返回 `JournalOverlay{hits, complete, dirty_dirs, replayed}`。
  - `None` 只表示日志不可用（缺失/头部不匹配/盘符根行）；
  - **脏目录 > 2000 时返回 `Some(replayed=false, complete=false)`，O(1) 判定**，不再让调用方整盘遍历（`journal_overlay_with` 保留旧语义供 app.rs 实时输入路径使用）。
- 新增 `pub fn delta_fresh(max_age_secs)` + `DELTA_FRESH_MAX_AGE_SECS = 120`：`delta_state == Loaded` 且 mtime 在阈值内。
  - 部署后追加（1ef5c4f）：mtime 超阈值时若**写者心跳在世且 mtime ≤ 15 min** 也算新鲜——delta 只在有变更时追加，「安静 ⇒ delta 旧」不等于「索引过期」，否则零命中会误回退（实测 6.4 s）。
- mcp 零命中兜底（`run_search_files`）：
  - `trust_index_result(complete, stale, delta_fresh) = complete && (!stale || delta_fresh)`：索引完整 + delta 新鲜 ⇒ **零命中直接采信索引（`index_stale:false`），不遍历**；
  - journal 回放返回 `replayed=false` 且索引完整 ⇒ 返回索引结果并如实标 `index_stale/index_maybe_stale`，同样不遍历；只有索引不完整才继续遍历补齐。
- `suspicious_miss` 读者分支：**写者心跳新鲜 + delta 已加载 + 无未进 delta 的变更 ⇒ 不判陈旧**（delta 模式 base 冻结，不能再用 age）。必须同时要求 `integration::gui_alive()`：`RUST_SEEK_READONLY` 的读者在 GUI 退出后仍自认 reader，若无此保护，写者死后的旧 delta 会被当成当前视图（静默假阴性）；写者死后自然回落到 age>180 s ⇒ 遍历。

### 5. 单测与构建

```
cargo test --lib --target-dir F:/projects/rust-seek/target/verify-t11c-dev
test result: ok. 263 passed; 0 failed; 16 ignored; 0 measured; 0 filtered out

cargo build --release --bins --target-dir F:/projects/rust-seek/target/verify-t11c
Finished `release` profile [optimized] target(s) in 1m 48s
```

新增 12 条单测（A/B/C 全覆盖；任务要求 ≥10）：

- A：`delta_incremental_attach_equals_full_replay`、`delta_incremental_falls_back_on_rewrite_and_truncation`、`delta_incremental_waits_for_partial_tail`、`corrupt_delta_clears_overlay_and_marks_degraded`
- B：`reset_journal_after_delta_keeps_only_header`、`reset_journal_keeps_pending_dirs`、`journal_size_stays_bounded_across_delta_rounds`、`dirty_marker_suppressed_when_delta_covers_it`
- C：`journal_overlay_over_cap_reports_not_replayed_fast`（2,001 个脏目录时 O(1) 判定 < 50 ms）、`journal_overlay_no_dirty_dirs_is_complete`、`delta_fresh_requires_loaded_and_recent`、`trust_zero_hit_requires_complete_and_fresh_delta`

### 6. 隔离累积实测（10+ 分钟、delta 持续追加）

做法（不碰用户实例/真实缓存）：

- 把真实 base（约 450–480 MB）+ journal **只读复制**到 `target/t11c-isolated`，`LOCALAPPDATA` 指向隔离目录；
- 隔离写者：`rust-seek.exe --hidden`，`RUST_SEEK_INSTANCE_SUFFIX=t11c` + `RUST_SEEK_TEST_ISOLATED=1` + `RUST_SEEK_FAST_REFRESH_SECS=1`（把事件刷新去抖调到 1 s，复现 T1.1b 实测的 ~1.25 次刷新/秒、10 分钟累积 ≥500 段）；
- 隔离读者：`rust-seek.exe --mcp` + `RUST_SEEK_READONLY=1`，每 60 s 用同一零命中模式（不存在的唯一文件名，roots=全部本地盘）连测 20 次，记 RTT 与响应内 `elapsed_ms/source/index_stale`；
- 变更制造：F:/t11c-churn 下每 1 s 在 4 个目录轮流创建 10 个文件、删除上一批；脚本 `target/t11c-bench.py`，原始结果 `target/t11c-results/t11c-accumulation-run*.json`。

结果 A（**最终二进制** run5，13 分钟；全程 `writer_alive=true`、`gui_alive_age_s ≤ 24`）：

| 分钟 | delta 段 | delta 字节 | journal 字节 | 零命中 P50 | 零命中 P95 | source |
|---:|---:|---:|---:|---:|---:|:--|
| 1 | 1 | 1.08 MB | 1.6 KB | 12.0 ms | 13.1 ms | index |
| 3 | 109 | 1.59 MB | 0.1 KB | 12.6 ms | 21.4 ms | index |
| 5 | 201 | 1.77 MB | 0.3 KB | 12.9 ms | 14.3 ms | index |
| 7 | 299 | 1.99 MB | 2.0 KB | 14.4 ms | 28.5 ms | index |
| 9 | 405 | 2.21 MB | 1.1 KB | 13.2 ms | 16.6 ms | index |
| 11 | 485 | 2.44 MB | 1.0 KB | 13.4 ms | 15.0 ms | index |
| **12（≥500 段）** | **523** | **2.50 MB** | 6.7 KB | 14.7 ms | **15.8 ms** | index |
| **13（≥500 段）** | **577** | **2.79 MB** | 0.6 KB | 14.7 ms | **16.7 ms** | index |
| 结束 | 629 | 2.95 MB | — | — | — | index |

结果 B（另一安静窗口 run2，13 分钟；该轮二进制比最终版只少一个「读者只在写者心跳新鲜时才信任 delta」的保护，本窗口 `gui_alive_age_s ≤ 26` 恒真 ⇒ 行为一致；**第 10 分钟 delta 已 523 段**）：

| 分钟 | delta 段 | delta 字节 | journal 字节 | 零命中 P50 | 零命中 P95 |
|---:|---:|---:|---:|---:|---:|
| **10（≥500 段）** | **523** | **3.62 MB** | 0.3 KB | 11.0 ms | **16.4 ms** |
| **11（≥500 段）** | **576** | **3.83 MB** | 2.6 KB | 13.2 ms | **18.5 ms** |
| **12（≥500 段）** | **629** | **4.09 MB** | 1.0 KB | 11.9 ms | **14.2 ms** |
| 结束 | 679 | 4.37 MB | — | — | — |

- **验收对照：delta ≥500 段时零命中 P95 = 14.2 / 15.8 / 16.4 / 16.7 / 18.5 ms ≤ 30 ms（最差 18.5 ms，余量 ≥1.6×），不随 delta 段数增长而恶化。**
- 两个干净窗口全程 `sources=["index"]`、`index_stale_true=0`、`delta_degraded=false`、写者 `full_scans=0 / publish_count=0 / compactions=0`：**没有一次整盘遍历，也没有一次整份 base 重写**（读者 stats 的 `publish_*` 恒 0 是只读进程口径，写者侧 stats.json 同样为 0）。
- journal 曲线：除早期 catch-up 的瞬时 47.8 KB 外全程 0.1–6.7 KB（改前同场景 0.5–1 MB 且单调增长）；run1（同一修复、缺 `gui_alive` 保护的二进制）佐证「journal 顶到 815 KB、delta 440 段」时零命中 P95 仍只有 24.4 ms。
- 环境噪声（诚实记录，均来自**同机其它 Agent 的 cargo 构建**，与本切片代码无关）：
  - run3（最终二进制）：第 11–13 分钟与 cargo/rustc（18:11:45 起）重叠，该两轮 P50 也从 11 ms 抬到 33–39 ms、P95 41.8/53.0 ms；同 run 下一轮回落到 18.6 ms——整机 CPU/IO 争用，不是查询路径随 delta 变慢。
  - run4（最终二进制）：干扰更重，写者单次刷新被拖到 **2.45 s / 21.2 s**，delta 在 379 段后停更 60 s+、journal 涨到 557 KB；当 delta 超过 120 s 不再新鲜（`delta_mtime_age_s=128`）时零命中走 journal 回放（`source=index+journal`），P95 152 ms——**仍未整盘遍历**，但已超出 30 ms 硬线；干扰消失后的同一 run 末尾（delta 382 段）回落到 P95 16.8 ms。这组数据只用于说明「写者被系统拖死时退化为有界 journal 回放而非 7.7 s」。
  - run5 内第 6 分钟（delta 249 段，未到 500 段窗口）也有一次 41.5 ms 的轮次，前后同为 14–28 ms；第 10 分钟写者单次刷新被拖到 4.9 s（同机残留争用）但零命中 P95 仍 23.8 ms。
  - 写者单次刷新 12–400 ms（取决于同机其它 Agent 产生的脏目录数量，delta 模式只枚举脏目录，与 delta 段数无关）。

### 7. 遗留 / 部署后待复核

- 本机隔离预演（本文）证明「读者侧零命中不再遍历、delta ≥500 段时 P95 14–19 ms」；生产部署验证见 M2-progress「T1.1c 修复验收」与「T1.1c 后 10 分钟浸泡」（零命中 P95 7–14 ms、命中 17–24 ms、delta 72→168 段无劣化）。
- 增量 attach 依赖「段 seq 连续 + 文件只追加」：若未来引入段内压缩/重排，必须同时推进 `delta_last_seq` 或强制全量重载（当前实现里任何 seq/头部不匹配都会安全退回全量）。
- journal reset 会在每次 delta 追加后重写头部（几百字节 IO）；若后续段率升到每秒多段，可把它挪到 `persist_if_dirty` 的节流路径（当前 ~1 段/s 可忽略）。


## 8. T1.1d delta 自压缩：验收（Lead，2026-11-30 19:5x，部署 sha DAA457BE）

### 背景
上一轮实测：delta 累积到 10.7 MB / 502 段时，**新进程** CLI 零命中 P50 51 ms / P95 134 ms（阈值 30 ms）；MCP 长驻进程仍约 10 ms。原因：每个新进程都要全量读 delta + 重建覆盖层。

### 修复
`compact_delta_file()`：把当前有效覆盖层（added + removed）重写成**单个段**，写 tmp → fsync → rename 原子替换；触发条件为段数 > 64 或体积 > 4 MB（`RUST_SEEK_DELTA_COMPACT_SEGMENTS` / `_BYTES` 可覆盖）。失败时保留旧 delta 不动。新增 `delta_compactions` 统计。

### 生产实测（真实写者，8 分钟连续采样）

| 时间 | CPU | delta 段数 | delta 体积 | 自压缩次数 | CLI 零命中 |
|---|---:|---:|---:|---:|---:|
| +1 min | 11.6% | 46 | 0.75 MB | 0 | 48 ms |
| +2 min | 11.2% | 51 | 0.79 MB | 0 | 24 ms |
| +3 min | 10.1% | 62 | 1.24 MB | 0 | 28 ms |
| +4 min | 9.9% | **11** | 1.12 MB | **1**（触发于 64 段） | 35 ms |
| +5 min | 9.2% | 23 | 1.32 MB | 1 | 17 ms |
| +6 min | 10.7% | 36 | 1.62 MB | 1 | 36 ms |
| +7 min | 13.7% | 48 | 2.45 MB | 1 | 29 ms |
| +8 min | 16.0% | 55 | 2.85 MB | 1 | 23 ms |

**结论：段数在 64 处被压回 11，体积保持 1–3 MB 循环（此前单调涨到 10.7 MB+），CLI 零命中回到 17–48 ms 且不随时间恶化。**

### 门禁（部署后）
hot P95 **28.88 ms** / zero P95 **7.62 ms** / load **39 ms** / cli 163 ms → **4 PASS / 0 FAIL**；CPU 5.5%（首个 120 s 窗口）→ 8 分钟平均 9–16%。

> 注：本轮部署时索引被重建（条目 2.95M → 3.55M，缓存 480 → 579 MB），所以首查与 load_ms 略升（39 ms，仍远低于 50 ms）。

### 实施侧复核（t11d worker，2026-11-30 19:29–20:00）

Lead 上面的生产数据是「已部署二进制 + 真实写者」。这一节补的是**实施侧的可复现证据**：单测覆盖了什么、隔离 10 分钟累积是否顶住、以及「历史段到底值多少毫秒」的受控 A/B。

#### 代码要点（与上面的修复描述对齐，补充边界条件）

- `compact_delta_file(base_path, ops)`：`<delta>.tmp`（同目录、带 pid+进程内序号）→ `write_all` + `flush` + `sync_all` → 复读 base 身份（防止写 tmp 期间别的进程整份发布导致贴错代）→ `rename` 覆盖。任一步失败：删 tmp、**旧 delta 原样不动**、不计次数。
- 折叠的输入取 **磁盘现有 delta 的有效视图 ⊕ 本进程内存覆盖层**（同路径内存优先）：写者重启后内存覆盖层是空的，只写内存会把上一个写者记录的变更全抹掉。
- 新段 `seq` 固定为 1 且写侧状态（`DELTA_WSTATE` / `delta_applied_bytes` / stats）重置到新文件尾部：读者侧的增量 attach 会因为「文件变短 / 末尾不是段头 / seq 不连续」自动退回全量重解析，rename 的原子性保证只看到完整旧代或完整新代。
- 触发判据 `delta_self_compact_wanted(segments, bytes, folded_bytes, 64, 4MB)`：段数 > 64 必压；体积 > 4 MB 时只在**折叠后能缩掉 ≥1/4** 才压（否则覆盖层本身就有几 MB 时，每次 append 都要重写同样大的 delta，写放大反而更差）；只有 1 段不压（没有历史可折）。
- 生产入口 `self_compact_delta_if_needed()` 在 `append_delta_segment` 成功后调用，复用同一把跨进程 `PUBLISH` 租约（与 append 不交错），只读进程直接跳过。压缩失败只「保持现状」，不回滚本次追加、不置 degraded。

#### 单测与构建（`src/index.rs` 新增 9 条，任务要求 ≥8）

- 等价性：`delta_self_compact_folds_history_into_single_segment`（70 段 → 1 段，added/removed 与全量重放**逐元素相等**，体积下降，压缩后首次 append 的 seq 从 1→2 连续）、`delta_self_compact_merges_disk_and_memory_overlay`（磁盘历史必须保留、同路径以内存为准、未落盘 pending 被折进新段）。
- 触发阈值：`delta_self_compact_wanted_thresholds`、`delta_self_compact_noop_below_threshold`（未触发时文件字节不变、不计次数）。
- 失败回退：`compact_delta_file_failure_keeps_old_delta_intact`（Windows 只读目标 ⇒ rename 必失败；旧 delta 一字节不变、次数不增）、`compact_delta_file_missing_base_is_noop`（无 base 时拒绝且不产 tmp）。
- 原子性/并发读者：`compact_delta_reader_sees_exactly_one_generation`（读者已按 5 段增量挂载后压缩，再 attach 必须只看到新代 1 段、`delta_applied_bytes` 覆盖整份新文件、无旧前缀残留）。
- 拒绝条件：`delta_compaction_ops_rejects_stale_and_degraded`（built_unix / base 标签不符、魔数坏、截断文件一律不折）。
- 统计：`delta_self_compact_updates_index_stats`（`delta_segments=1`、`delta_compactions` +1、`to_json`/`to_lines` 都带新字段）。

```
cargo test --lib --target-dir F:/projects/rust-seek/target/verify-t11d-dev
test result: ok. 303 passed; 0 failed; 16 ignored; 0 measured; 0 filtered out
# 本条切片落地时该树是 294 条（271 既有 + 9 新增 + 同树其它切片用例）；
# 只取 HEAD 源码 + 本切片 index.rs 的干净影子树复跑：280 passed / 0 failed。

cargo build --release --bins --target-dir F:/projects/rust-seek/target/verify-t11d
Finished `release` profile [optimized] target(s) in 2m 09s
```

> 注：本机同时有其它 Agent 在跑 pytest/PyInstaller，`drive_root_expand_bulk_files_under_budget`（200 ms 阈值）在**另开的影子源码树**里偶发超线（387 ms），同一份 `src/index.rs` 在真实树上复跑通过；该用例与本切片无关，但说明 200 ms 级阈值的机测结果会受整机争用影响。

#### 隔离累积实测（10.6 分钟、8 轮，真实写者，只重写 delta）

做法：只读复制真实 base（**579 MB / 3,550,380 条目**）+ journal 到 `target/t11d-isolated`，`LOCALAPPDATA` 隔离；写者 `rust-seek.exe --hidden`（`RUST_SEEK_INSTANCE_SUFFIX=t11d`、`TEST_ISOLATED=1`、`FAST_REFRESH_SECS=1`），在 `F:/t11d-churn` 每秒改写 20 + 删建 4 个固定路径文件；每 90 s 用**新进程** `seek.exe --search <不存在名字> --machine --json --use-index` 连测 20 次。脚本/原始数据：`target/t11d-bench.py`、`target/t11d-results/t11d-accumulation-run1*.json`。

| 分钟 | delta 段 | delta 体积 | journal | CLI RTT P50 | CLI RTT P95 | 写者自压缩次数 |
|---:|---:|---:|---:|---:|---:|---:|
| 0.1 | 2 | 0.18 MB | 2.2 KB | 172 ms | 182 ms | 0 |
| 1.6 | 1 | 0.25 MB | 0.8 KB | 195 ms | 203 ms | 0 |
| 3.9 | 31 | 0.49 MB | 1.9 KB | 218 ms | 250 ms | 2 |
| 5.4 | 28 | 0.83 MB | 28 KB | 209 ms | 227 ms | 3 |
| 6.1 | **60** | 1.13 MB | 1.4 KB | 217 ms | 239 ms | 3 |
| 7.6 | 10 | 1.00 MB | 2.4 KB | 228 ms | 282 ms | 5 |
| 9.1 | 23 | 1.03 MB | 0.6 KB | 185 ms | 190 ms | 5 |
| 10.6 | 33 | 3.59 MB | 47 KB | 279 ms | 365 ms | 7 |

- **段数全程始终 ≤ 60（门禁 ≤70 ✓）**，7 次自压缩把段数从 ~64 打回 10–33；体积在 0.18–3.59 MB 之间来回，**不再单调增长**（改前同场景 10+ 分钟就涨到 10.7 MB / 502 段）。第 3、5 分钟的对照组单次 10.2 s 是「静态无写者缓存 + 空 journal 过 120 s 被判不可信 ⇒ 退回整盘遍历」，与主测无关（已用 mtime 刷新修正，后续轮次对照组回到 190–250 ms）。
- 全程 `source=index`、`index_stale=false`、`count=0`、写者 `full_scans=0 / publish_count=0 / compactions(base)=0`：**没有一次整盘遍历，也没有一次整份 base 重写**。
- 最后一轮（10.6 分钟处）体积 3.59 MB / P95 365 ms 与同轮「同 base 无 delta 对照组 P95 289 ms」同步抬高——同机其它 Agent 的 pytest/PyInstaller 正在刷盘，这一轮是整机争用，不是 delta 单调劣化；前后两轮同为 1.0 MB 时是 190/239 ms。

#### 受控 A/B：历史段到底值多少毫秒

把同一份 base（579 MB）复制成三份静态缓存，用 `target/t11d-abtest.py` 各跑 24 次**新进程**零命中（`--use-index`，交替顺序、每轮前 touch delta/journal mtime 以落在「delta 新鲜 / journal 可信」窗口内）：

| 变体 | delta 形状 | 新进程 RTT P50 | P95 | 响应内 `elapsed_ms` P50 | P95 |
|---|---|---:|---:|---:|---:|
| control | 无 delta | 184 ms | 216 ms | 117 ms | 130 ms |
| big（改前形状） | 500 段 / 8.84 MB | 261 ms | 286 ms | 195 ms | 215 ms |
| compacted（自压缩后） | **1 段 / 1.36 MB**（17,593 SET + 2,372 DEL） | **170 ms** | **186 ms** | **117 ms** | **132 ms** |

- **历史段成本 = 83 ms P95（elapsed 口径）/ 78 ms P50**：500 段 / 8.84 MB 的 delta 让每个新进程多付约 0.08 s；折叠成 1 段 / 1.36 MB 后与「完全没有 delta」只差 **2 ms P95**，即自压缩把 delta 累积带来的新进程成本**清零**。
- 量级换算：本夹具约 **20–25 ms 成本 / MB delta**（8.84 MB → +83 ms；3.6 MB 量级 → 数十 ms；1.36 MB → ≈0），与上面累积表里「体积 1 MB 时 RTT 185–239 ms、3.6 MB 时 279–365 ms」方向一致。

#### 未达成 / 口径说明（诚实记录）

1. **任务卡的「新进程零命中 P95 ≤ 30 ms」在本机当前 base 规模下不可达**，与本切片无关：同 base 无 delta 的 control 本身 P95 就是 **130 ms（响应内 elapsed）/ 216 ms（含进程启动的 RTT）**——578 MB base 的 mmap + 校验 + 一次整表前缀定位是固定成本。30 ms 那条线原本是**常驻 MCP** 的口径（改前 10 ms 量级）；本切片没有改查询路径，常驻进程侧不回退。建议门禁按「delta 附加成本（vs 同 base 无 delta）」来定：**自压缩后 ≤ 5 ms（本次 2 ms）**。
2. 自压缩只重写 delta 文件，**不缩小进程内存覆盖层**；覆盖层仍由 `DELTA_OVERLAY_MAX`（200k 条目）触发的 base compaction 收敛。本次夹具里覆盖层只涉及百来个固定路径，未触及该阈值。
3. 夹具里的 delta 体积仍会被「同机其它进程产生的真实文件变更」抬高（隔离写者索引的是整台机器）：4 MB 体积阈值 + 「至少缩 1/4」判据保证不会退化成每次 append 重写一遍的写放大，但也意味着体积上限是 4–5 MB 而非恰好 1 MB。

#### 复现命令

```powershell
# 单测（含 9 条 T1.1d 用例）
cargo test --lib --target-dir F:/projects/rust-seek/target/verify-t11d-dev delta
# 受控 A/B（约 40 s，静态夹具，不碰真实缓存）
python F:/projects/rust-seek/target/t11d-abtest.py
# 隔离累积（默认 8 轮 × 90 s ≈ 12 min，需要真实 base 副本；结束自动杀隔离写者）
$env:T11D_ROUNDS='8'; python F:/projects/rust-seek/target/t11d-bench.py
```

产物保留（供复查）：`target/t11d-isolated`（隔离缓存 + 写者 stats.json）、`target/t11d-ab`（A/B 三份夹具）、`target/t11d-results/*.json|log`（原始结果）、`target/t11d-bench.py` / `t11d-abtest.py` / `t11d-mcp-resident.py`（脚本）。变更制造的夹具目录 `F:/t11d-churn` 已清空；用户实例与真实缓存全程未触碰。


## 9. 【重要】T3.1b 上线后发现的性能回归：overlay 过大拖慢热查询（2026-11-30 20:2x）

### 现象（同一台机、同一索引，3,550,380 条目 / 579 MB base）

| 场景 | 命中 P50 | 命中 P95 | 零命中 P50 |
|---|---:|---:|---:|
| 合成 600 万条目索引、**无 delta** | — | **7.5 ms** | 8.2 ms |
| 真实 355 万条目 + **delta 8.2 MB / 30 段** | **32.7–37.8 ms** | 37.0–45.7 ms | 13–16 ms |

门禁结果：hot-p95 **35.5–43.3 ms（FAIL，> 30 ms）**、load_ms **54 ms（FAIL，> 50 ms，索引变大所致）**、zero 17–20 ms、cli 163 ms。

### 归因
- 换旧二进制（`lead-r9`）同样 32.7 ms ⇒ **不是本批代码回归**，是 delta 覆盖层状态。
- `apply_overlay_to_query` 每条查询遍历**整个 overlay** 跑 matcher；overlay 随 ambient 变更持续增长（8.2 MB / 约数万条）。
- delta 自压缩阈值的「折叠能缩 ≥1/4」条件在「变更路径互不相同」时不成立 ⇒ 压缩被跳过 ⇒ delta 与 overlay 无限涨。

### 处置
1. 已派发 **T1.1e**：overlay 规模上限（>5 万条触发 base compaction 把 overlay 折进 base）+ 查询侧按 roots 前缀二分区间扫描 + 阈值修正（折叠无效时升级为 base compaction）。
2. 门禁口径澄清：**load_ms 门槛 50 ms 需要随索引规模调整**（当前 579 MB / 355 万条，实测 38–54 ms）；建议改为「每 100 MB ≤ 9 ms」或直接把门槛提到 70 ms，待 T1.1e 后再定。
3. 本轮部署保留（功能正常、零命中正常），但**热查询指标暂不达标**，直到 T1.1e 落地（**已于 §10 落地并验收 PASS**）。

## 10. T1.1e 实施与验收：覆盖层规模上限 + 前缀区间扫描（2026-11-30 20:4x）

### 改动（只改 `src/index.rs`）
1. **观测**：`IndexStats.overlay_entries`（added+removed），JSON 与逐行输出都带；生产缓存可直接读出 overlay 规模（本轮实测 89,557 条 / delta 9.21 MB / 8 段）。
2. **查询侧（不变语义）**：`apply_overlay_to_query/candidates` 不再「每条 added × 每个 root 调一次 `norm_prefix`」（roots 非空时每条目 ≥2 次 String 分配），改为 `for_each_overlay_added_in_roots`：在已按路径升序的 added 上按 roots 前缀二分出区间，嵌套/重复 roots 排序归并后每条只访问一次；某 root 区间为空时退回整表 `eq_ignore_ascii_case`（与改前 `delta_in_roots` 语义等价，不假阴性）。整机 roots 仍全扫（语义要求），但**零前缀分配**。
3. **base compaction 触发**：overlay 条目数 **> `RUST_SEEK_OVERLAY_COMPACT_ENTRIES`（默认 50_000，严格大于）** 时，写者侧走既有 `compact_and_publish`（PUBLISH 租约 + `CACHE_PUBLISH` 锁 → `materialize_overlay` 合并进 items/dirs → `publish_to` 整份发布并删 delta），完成后 overlay 归零；失败保持现状、下一轮刷新/追加重试（覆盖层与积压都不丢）。
4. **自压缩阈值修正**：`delta_self_compact_verdict` 三态 Skip/Fold/EscalateBase。delta 体积 > 4 MB 且折叠后不能缩到 < 3/4（含只有 1 段、没有历史可折）⇒ 不再「跳过」，直接升级为 base compaction（delta 大本身就意味着 overlay 大，只重写 delta 是纯写放大）。`compact_and_publish` 拆出 `compact_and_publish_to(path)`，单测可用隔离目录发布、绝不碰真实缓存。

### 单测
`cargo test --lib --target-dir F:/projects/rust-seek/target/verify-t11e-dev` → **314 passed / 0 failed / 18 ignored**（既有 303 条全绿 + 新增 11 条常规用例；另加 2 条 `#[ignore]` 实机探针）。
新增覆盖：`overlay_entries_stats_field`、`overlay_compact_threshold_env_override`、`overlay_limit_triggers_compaction_decision`（严格 > 边界）、`overlay_prefix_ranges_match_naive_subdir`、`overlay_prefix_ranges_skip_outside_subtree`（5 万条里只访问 3 条）、`overlay_prefix_ranges_empty_roots_and_nested_no_dup`、`overlay_prefix_ranges_case_insensitive_fallback`、`delta_self_compact_verdict_thresholds`（EscalateBase 断言）、`delta_self_compact_plan_escalates_when_unshrinkable`、`overlay_over_limit_base_compaction_clears_and_keeps_results`（隔离目录发布新 base，overlay 归零、结果集逐元素一致）、`compaction_publish_failure_keeps_results_for_retry`、`compaction_failure_restore_merges_older_overlay`、`overlay_prefix_query_results_identical_to_full_scan`。
release 二进制：`cargo build --release --bins --target-dir F:/projects/rust-seek/target/verify-t11e` 通过。本工程 PE 资源（图标/版本）嵌入使每次重新链接的 sha256 不稳定（同源码两次链接会变），故 sha 不作校验口径；性能测量用的 T1.1e 二进制 = `6AA4308A…`（随后仅改 `#[cfg(test)]` 探针断言并重链为 `78E0DBD6…`），改前基线 HEAD f490992 = `F885879E…`。

### 性能验收（同一台机、同一缓存状态、只读测量；改前/改后同夹具交替跑）
**A. 生产缓存 A/B**（真实 base 3,550,380 条 / 578,735,128 B，overlay=89,557、delta=9,212,925 B / 8 段；测量前后 `cache_bytes/delta_bytes/overlay_entries` 完全一致 ⇒ 未改动生产缓存）

| 二进制 | 命中 wall P50 | 命中 wall P95 | 零命中 wall P50 | 零命中 wall P95 |
|---|---:|---:|---:|---:|
| HEAD f490992（改前） | 31.83 ms | 35.94 ms | 13.27 ms | 14.39 ms |
| **T1.1e** | **21.46 ms** | **23.88 ms** | **6.39 ms** | **7.05 ms** |

**B. 隔离夹具 A/B**（复制真实 base 到 `target/t11e-perf/iso`；delta 6,266,885 B / 50 段、overlay 50,000；579 MB base 页缓存预热后交替跑）

| 二进制 | 命中 wall P50 | 命中 wall P95 | 零命中 wall P50 | 零命中 wall P95 |
|---|---:|---:|---:|---:|
| HEAD f490992（改前） | 32.27 ms | 35.33 ms | 12.35 ms | 13.80 ms |
| **T1.1e** | **24.12 ms** | **26.81 ms** | **6.24 ms** | **6.72 ms** |

**C. 进程内（`query_with`，release，同进程 A/B，不含 IPC）**：命中 P50/P95 无 overlay 13.10/15.07 → 5 万 overlay 14.25/14.98 → compaction 后 11.80/12.95 ms；零命中 4.80/5.70 → 5.15/5.82 → 3.92/4.26 ms；compaction 前后命中/零命中结果集**逐元素一致**。compaction 单次 1.1–5.9 s（585 MB 整份发布 + mmap→owned 拷贝，阈值级低频）。触发 compaction 后 stats：`overlay_entries=0, delta_segments=0, delta_bytes=0, entries=3,550,380, cache_bytes=584,627,848`。

### 复现命令
```
cargo test --lib --target-dir F:/projects/rust-seek/target/verify-t11e-dev
cargo build --release --bins --target-dir F:/projects/rust-seek/target/verify-t11e
# 夹具（复制真实 base + 造 5 万条 overlay 的 delta，只读真实缓存）
cargo test --lib --target-dir F:/projects/rust-seek/target/verify-t11e-dev live_t11e_make_overlay_fixture -- --ignored --nocapture
$env:LOCALAPPDATA='F:/projects/rust-seek/target/t11e-perf/iso'
& scripts/acceptance/bench_mcp.ps1 -Exe 'F:/projects/rust-seek/target/verify-t11e/release/rust-seek.exe' -OutFile 'F:/projects/rust-seek/target/t11e-perf/final2-fixture-newbin.json'
# 进程内三段（无 overlay / 5 万 overlay / compaction 后）+ 触发 base compaction
cargo test --release --lib --target-dir F:/projects/rust-seek/target/verify-t11e live_t11e_overlay_perf -- --ignored --nocapture
```
产物：`target/t11e-perf/`（iso 夹具、`*.json` 原始测量、`old-src` + `target/verify-t11e-old` 改前基线二进制）、`target/verify-t11e*` 构建目录。真实缓存与用户实例全程只读、未触碰。

### 结论与遗留
- **热查询回归修复**：同一生产状态 hit P95 **35.94 → 23.88 ms（-34%）**、zero P95 **14.39 → 7.05 ms（-51%）**，M1 门槛（≤30 ms）PASS；即使整机 roots，查询侧也不再有任何前缀分配。
- overlay 上限把「无限增长」变成「>5 万条必折」；delta 体积超 4 MB 折不动时同样升级 base compaction，不会再出现「压缩被跳过、delta 无限涨」。
- 遗留：① `load_ms` 门槛仍待按规模调整（本轮未动）；② base compaction 是 585 MB 整份重写，生产 50k 阈值下的实际触发频率需 soak 观察（按当前变更速率估计数小时级）；③ overlay 超限触发次数尚无独立计数器（`compactions` 与自压缩共用 `publish_to` 的删除路径计数），后续可加。


## 10. T1.1e 部署验收（Lead，2026-11-30 20:5x，部署 sha A3DB8D08）

### 修复内容
1. `IndexStats.overlay_entries`（覆盖层条目数，之前完全不可见）。
2. `for_each_overlay_added_in_roots`：overlay 的 `added` 已按路径升序，查询改成**按 roots 前缀二分定位区间**（嵌套 roots 归并、大小写回退），子目录查询不再扫全量 overlay。
3. `RUST_SEEK_OVERLAY_COMPACT_ENTRIES`（默认 50,000）：overlay 超限时写者在后台把「base + overlay」折成新 base（`compact_and_publish`，复用 PUBLISH 租约），完成后 overlay 归零。
4. 自压缩阈值升级：delta > 4 MB 且折叠缩不小（`SelfCompactVerdict::EscalateBase`）时，直接升级为 base compaction，而不是跳过。

### 部署后实测（同一生产索引，359.7 万条目 / 585 MB base）

| 指标 | 修复前 | 修复后 |
|---|---:|---:|
| 命中查询 P95 | 35.5–43.3 ms（FAIL） | **24.79 ms（PASS）** |
| 零命中 P95 | 17–20 ms | **7.33 ms** |
| `load_ms` | 54 ms（FAIL） | **48 ms（PASS，临界）** |
| overlay 条目数 | ~89,557（不可见） | **2,959 → 6,605（可见且受控）** |
| CPU（90 s） | 11.3% | **5.64%** |

门禁：**4 PASS / 0 FAIL**。`publish_count=1`（启动时一次 base compaction 把此前累积的 8 MB delta 折进 base），此后 delta 从 0 重新累积。

### 遗留
- `load_ms` 48 ms 已贴近 50 ms 门槛；索引继续增长（355 万 → 360 万条目、585 MB）时会超。**建议把门槛改为按规模归一**（如 ≤ 9 ms / 100 MB 或 ≤ 70 ms 绝对值），待用户确认。
- base compaction 单次 1.1–5.9 s（585 MB 重写），50k 阈值下的生产触发频率需长期观察。


## 11. 【重要】`load_ms` 随规模与页缓存剧烈波动：需要结构性修复（2026-11-30 21:0x）

### 实测（同一缓存 558 MB / 3,596,869 条目，连续 5 次独立进程）

| run | load_ms | MB/ms |
|---|---:|---:|
| 1 | 108 | 5.2 |
| 2 | 94 | 5.9 |
| 3 | 93 | 6.0 |
| 4 | 91 | 6.1 |
| 5 | 102 | 5.5 |

先前在门禁里测到 48 ms、39 ms、33 ms —— 说明 `load_ms` **极度依赖页缓存是否命中**：写作/构建把页缓存挤掉后就是 90–108 ms，全部 > 50 ms 门槛。

### 根因
`load_cache_from` 在 mmap 之后对 **blob（约 400 MB）+ dir_blob（约 41 MB）** 做全量 UTF-8 并行校验（16 线程）。这一步必须**触碰每一个页面**，558 MB × 页错误 ≈ 90–110 ms，与索引大小线性相关。
达到 700 万条目（760 MB+）时会变成 130 ms 量级，门槛必然长期不达标。

### 结构性修复方案（T1.1g，待实施）
1. 写者在发布缓存时已知所有路径都是合法 UTF-8（它们来自 `String`），把这一事实写进头部标志位 `FLAG_UTF8_TRUSTED`（`flags` bit2），表示「blob/dir_blob 已由写者校验」。
2. 读者看到该标志时**跳过全量校验**，直接以 `from_utf8_unchecked` 使用（缓存是原子 rename 发布，不存在半截写；风险只剩磁盘位翻转）。
3. 安全网：写者在头部写入 `blob_hash`（xxhash64 / sha256 截断，8 B），读者**在后台线程**校验哈希；不匹配 → 清空内存索引、置 `NEED_FULL_SCAN=true`、重建（不 panic、不返回错误结果）。校验期间查询照常使用（数据在绝大多数情况下是好的）。
4. 预期：`load_ms` 从 90–108 ms 降到 **mmap + 头解析 ≈ 3–10 ms**，且与索引大小基本无关。
5. 兼容：旧缓存没有该标志 → 走现有全量校验路径（不破坏兼容）。

### 临时口径（在 T1.1g 完成前）
- 门禁同时报告绝对值与归一化值：`load_ms ≤ 50 ms`（目标）与 `≤ 9 ms / 100 MB`（规模归一口径，当前 558 MB ⇒ ≤ 50 ms，实测 5.2–6.1 MB/ms ⇒ 折算 9.1–10.7 ms/100MB，**仍不达标**）。
- 结论：**本轮 `load_ms` 判定为不达标**（冷页缓存 91–108 ms），T1.1g 是必须做的结构性修复，不能用改口径掩盖。

## 12. T1.1f 降低写者常驻 CPU：刷新成本 + 自适应去抖窗口（2026-11-30 21:0x–22:2x，工作树 b98a501 + 本切片未提交改动）

- 状态：**代码 / 单测 / 构建 / 进程内 A/B / 隔离写者 A/B 全部完成**。单次刷新 **P95 ≤ 50 ms 未达成**（硬下界是热目录枚举本身，见 §12.5）；CPU 目标见 §12.4 的实测与 §12.5 的口径说明。
- 只改 `src/index.rs` + 本文档；未提交、未改 MCP/GUI/QoS/CLI/Cargo；真实缓存与用户实例全程未动。
- 一句话结论：**一次刷新的两项二次开销（豁免区间、净变化计算）合计 36.5 → 7.2 ms（5.1×，进程内 A/B）**；隔离写者 10 分钟长窗实测单轮刷新 **P50 147 ms / P95 271 ms**（改前同时段 120 s 窗口 P50 334 / P95 967 ms）、进程 CPU **8.31% → 5.34%**。「频率」这条轴加自适应窗口（脏目录多时 5 s → 15 s），但按任务书的 ambient 口径（每 100 ms 建/删）脏目录只有 50–100，达不到 >200 的放大阈值，**本切片对该口径的收益完全来自单轮成本下降**。

### 12.1 改前归因：150–370 ms 花在哪

用 `RUST_SEEK_DEBUG` 阶段计时（本切片补了 `ranges_ms` / `plan_us` / `window_ms`）+ 裸枚举对照测出来的构成（隔离写者、真实 base 副本 355 万条、热目录 `F:/cache/temp`）：

| 阶段 | 耗时 | 说明 |
|---|---:|---|
| 脏目录整理 + 盘根展开（`scan_ms`） | 0–4 ms（常态） | hint 路径只做 normalize + 剪枝过滤；盘根键才展开 |
| `fastwalk` 枚举脏目录（`walk`） | **74–248 ms** | 热目录 `F:/cache/temp` 单目录 **81,577** 条直接子项。`[System.IO.Directory]` 裸枚举同一目录实测 **64 ms**（单目录 FindNextFile 无法并行/续传）⇒ 只要这棵目录每轮都脏，单轮就有 ~64 ms 下界 |
| 枚举结果排序 + `enumer_sub` 区间 | 15–20 ms | 8.3 万条 `Box<str>` 排序 + 每个被枚举目录 2 次 `partition_point` |
| 豁免区间 `keep_sub`/`keep_dir_sub` | **15–30 ms** | 旧实现：每个「整棵复用」子目录各 2 次二分；热目录一轮 ~1.5 万个 ⇒ ~60 万次字符串比较 |
| 净变化计算 `delta_capture_plan_effective` | **55–61 ms** | 旧实现：每条 fresh 做 `overlay.find` + `base.binary_search`，每条被丢旧条目做 `in_fresh` 二分 ⇒ 一轮约 400 万次字符串比较 |
| delta 编码 + append + journal + overlay 应用 | 10–20 ms | 常态 ops < 1k |

频率侧（改前）：`RUST_SEEK_FAST_REFRESH_SECS=5 s` 去抖生效，实测 **9–11 轮/分钟**（`delta_segments` 9/min）；机器 ambient 变更持续不断 ⇒ 窗口到点必刷，不会自己降频。

> 注：本机在 21:00 后有多路并行构建与其它 Agent 的 I/O，同一轮刷新 wall 会从安静时的 150 ms 涨到 700–975 ms（同一份代码）。上表用「同一时段、同夹具」的对照窗口，绝对值的波动不归因于本切片改动。

### 12.2 改动（全部在 `src/index.rs`）

1. **净变化计算归并化**（`delta_capture_plan_effective`）：三段（被丢的 base 旧条目 / 被丢的覆盖层新增 / fresh）全部改成「有序候选 + 有序 fresh 同步推进」的归并，候选只存下标（8 B/条）。区间先 `merge_ranges` 归一（调用方只保证排序，重叠会让游标倒退）。语义与旧实现**逐条等价且顺序一致**。
2. **豁免区间归并化**（新增 `exempt_item_ranges_in` / `exempt_dir_ranges_in` + `innermost_kept_ancestor` / `is_under_dir`）：从「每个 kept 目录 2 次二分」改成「候选一遍扫描 + 前缀哈希 + 最内层祖先」。同目录覆盖的候选天然连续，游标单调前进；与 `prefix_bounds` 二分版**逐字节等价**。
3. **遍历回调改单段剪枝**（新增 `is_pruned_entry`）：祖先链在进遍历前/下行时已经判定不剪枝，回调只需判最后一段名字，省掉「整条路径 × 全部噪声目录」的重复比较。语义等价（有单测覆盖边界）。
4. **自适应去抖窗口**：最近 5 轮**成功**刷新的脏目录数中位数 > 200 ⇒ 窗口 5 s → 15 s；上限 `RUST_SEEK_FAST_REFRESH_MAX_SECS`（默认 30 s，≥1 s 才认）；机器安静、中位数回落后自动缩回 5 s。失败轮不进样本。同时把 `refresh_due` / fast-refresh 线程 / `schedule_refresh` 三处触发点统一到同一窗口函数。
5. **诊断行**（仅 `RUST_SEEK_DEBUG`）：每轮打印 `at_ms / thread / dirty / elapsed_us / window_ms / ok`；delta 行补 `ranges_ms / plan_us / window_ms`。可直接从日志数轮数、算 P50/P95、看窗口切换，不需要额外临时 eprintln。

### 12.3 新鲜度不变式（窗口放大不影响读者）

- 事件到达时仍**即时**写 journal（`journal_append_dirty`）与 dirty marker（`mark_dirty_pending`，1 s 节流）；读者零命中时回放 journal 里的脏目录（毫秒级），**不依赖写者本轮刷新**。
- 窗口只推迟**写者自己**的 base/覆盖层更新：写者自身查询最多晚一个窗口（5 s→15 s）看到新文件，读者（MCP/CLI）不受影响——这是本切片明确的取舍。
- 实测（改后二进制、隔离写者，10 分钟长窗内）：新建唯一文件名文件 → 只读 CLI 命中延迟 **360 ms**（≤3 s ✓），且该窗口内写者正处在 5 s 去抖窗口里。

### 12.4 实测

#### A. 进程内 A/B（纯 CPU，无磁盘 I/O 干扰，release）

`cargo test --release --lib --target-dir target/verify-t11f live_t11f_refresh_cost_probe -- --ignored --nocapture`

夹具：3,535,000 条合成 base；热目录 95,000 条 = 65,000 直接文件 + 15,000 子目录（整棵跳过复用）；一轮只枚举热目录（fresh = 65,000、kept_dirs = 15,000、overlay = 500），12 轮取 P50。

| 阶段 | 改前 P50 | 改后 P50 | 提升 |
|---|---:|---:|---:|
| 豁免区间（含目录表） | 13.95 ms | 4.51 ms | 3.1× |
| 净变化计划 | 22.51 ms | 2.65 ms | 8.5× |
| **两段合计** | **36.46 ms** | **7.16 ms**（P95 8.55 ms） | **5.1×** |

等价性：探针内断言「豁免区间 == `prefix_bounds` 二分版」「ops/dels == 旧实现逐条一致」，12 轮全部通过。

#### B. 隔离写者 A/B（真实 base 副本 + 每 100 ms 建/删文件的 ambient）

做法：把 T1.1d 的真实 base 副本（355 万条 / 578 MB）硬链接进 `target/t11f-iso/rust-seek`，独立 `LOCALAPPDATA` + `RUST_SEEK_STATE_DIR` + `RUST_SEEK_INSTANCE_SUFFIX=t11f` 起第二个写者（`--hidden`，不碰用户实例与真实缓存）；两次跑统一 `RUST_SEEK_OVERLAY_COMPACT_ENTRIES=200000`（抬高覆盖层阈值，避免 catch-up 阶段触发 base compaction），但两次窗口内仍各有一次「delta > 4 MB 且折叠缩不小 ⇒ 升级 base compaction」（既有 T1.1e 语义，一次 585 MB 写）；`RUST_SEEK_DEBUG=1` 取每轮阶段数据。

| 指标 | 改前（`target/lead-r11`） | 改后（本切片） |
|---|---:|---:|
| 单轮刷新 P50 | **334 ms** | **178 ms**（-47%） |
| 单轮刷新 P95 | **967 ms** | **389 ms**（-60%） |
| 刷新总耗时 / 采样窗口 | 9.57 s / 120 s（= 7.98% 单核） | 3.44 s / 90 s（= 3.82% 单核） |
| 进程 CPU（同窗口，含监听/维护线程） | 8.31% | **6.2%** |
| 刷新轮数 / 分钟 | 11.0 | 11.3（窗口仍 5 s） |
| `fresh`（每次枚举条目）中位数 | 83,436 | 83,304 |
| `plan_us`（净变化）中位数 | 含在 55–61 ms 内 | **8.2 ms** |
| `delta_segments` 增速 | 18 段 / 120 s | 17 段 / 90 s |

说明：两次窗口的 ambient 强度不同（其它 Agent 的变更），所以 CPU% 只能同窗口对照、不是严格受控 A/B；但「刷新占进程 CPU 的比例」从 96% 降到 62% 这一项是同一口径（日志里每轮耗时求和 ÷ 窗口 CPU 时间），且与进程内 A/B 的 5.1× 一致。

#### C. 自适应窗口现场验证

- catch-up 轮 `dirty=1001`（日志：`refresh round: dirty=1001 ... window_ms=15000`）⇒ 中位数 > 200，窗口自动从 5 s 放大到 **15 s**；
- 之后 ambient 轮 `dirty=12–76`，5 轮后 `window_ms` 回到 **5000**（安静回落）；追脏期间 refresh 轮数不变（因为轮数由 15 s 窗口 + 单轮耗时决定）。
- 按任务书口径（每 100 ms 建/删）实测脏目录只有 50–100/轮，达不到 >200 触发线 ⇒ 本切片在验收夹具下不改变频率，收益全部来自 §12.4A/B 的单轮成本。

#### D. 10 分钟长窗（改后）

`target/t11f-tools/long_after.ps1`：同一隔离夹具 + 每 100 ms 建/删文件，写者预热 60 s 后连续采样 **600 s**（每 30 s 读一次进程 CPU 与 `stats.json`），窗口结束立即杀隔离写者（日志 == 窗口）。

| 指标 | 改后 10 分钟窗口 |
|---|---:|
| 进程 CPU 平均（单核） | **5.34%** |
| 刷新轮数 | 120 轮 / 600 s = **12.0 轮/分钟** |
| 单轮刷新 P50 / P95 | **147 / 271 ms**（min 105、max 934） |
| 每轮阶段中位数 | `walk+枚举区间` 103 ms、豁免区间 20 ms、净变化 **7 ms** |
| 刷新总耗时占比 | 20.4 s / 600 s = **3.4%** 单核（占进程 CPU 的 64%） |
| `fresh` 中位数（每次枚举条目） | 83,422 |
| 脏目录数中位数 / 窗口 | 56 / 全程 5000 ms（未达放大阈值，符合预期） |
| 读者可见延迟（窗口内实测） | **360 ms** |
| `last_refresh_us` 取样 | 96–262 ms 为主，个别 825 ms（I/O 竞争轮） |

说明：该窗口内发生过一次由 delta 阈值触发的 base compaction（`delta_segments` 61 → 3、585 MB 写），因此 CPU 平均值里含一次性成本；窗口内还叠加了其它 Agent 的并行 I/O。

### 12.5 未达成 / 口径与遗留

- **单次刷新 P95 ≤ 50 ms 未达成**（改后 10 分钟长窗 P95 271 ms，好窗口 ~140–180 ms；进程内对应两段仅 7.2 ms，其余全是枚举与排序）。硬下界：热目录 `F:/cache/temp` 81,577 条直接子项的一次 FindNextFile 枚举实测 **64 ms**，单目录无法并行/续传 ⇒ 只要它每轮都脏，50 ms 不可达。要继续压只能**不再整棵重枚举**。
- **结构性方案（建议 T1.1h）**：监听已经拿到具体文件名（`FILE_NOTIFY_INFORMATION.FileName`），但 `collect_changes` 只记录了父目录，信息被丢弃。把「新增/删除/改名」的**文件名**带进刷新（定向 stat + 子树删除），热目录就能 O(变更量) 而不是 O(子项数)；需要处理「MODIFIED 只改内容、名字集合不变」的语义、隐藏/剪枝口径、以及 rename 的旧/新两条记录，改动面在 `src/index.rs`（监听 + 刷新），建议单独立项。
- **CPU ≤ 5%（争取 ≤3%）→ 5.34%，判定「临界未达标」**：10 分钟长窗（改后）实测 5.34% 单核，对照改前同时段 120 s 窗口 8.31%（-36%）；其中刷新 3.4%、其余线程 1.9%。窗口内含一次 585 MB base compaction 与其它 Agent 的并行 I/O，**不能宣称达标**：要达到 ≤3% 需要 (a) 去掉热目录整棵重枚举（T1.1h），或 (b) 在生产 ambient 下让自适应窗口真正触发（脏目录 >200）。部署后需按 §5.5 复测。
- 一批异常轮（单轮 339 s / 14 s scan）已记录在案：`qos` 把写者降到 Very Low I/O + 冷页 + 并行构建 ⇒ 逐页缺页被饿死；重跑未复现，属测量环境问题，不是本切片引入（改前二进制在同窗口也有 700–975 ms 的轮次）。
- 自适应窗口只影响写者自身可见性（延迟从 ≤5 s 放宽到 ≤15 s），已按 §12.3 写清取舍；若后续要求写者自身也保持 5 s 内可见，就不要打开放大阈值（把 `RUST_SEEK_FAST_REFRESH_MAX_SECS` 调到 5 即等于关闭放大）。

### 12.6 单测与构建

```
cargo test --lib --target-dir F:/projects/rust-seek/target/verify-t11f-dev
# test result: ok. 325 passed; 0 failed; 19 ignored（18 条既有 ignore + 本切片新增的性能探针）
cargo build --release --bins --target-dir F:/projects/rust-seek/target/verify-t11f
# Finished `release` profile [optimized] target(s)
```

（首次并行跑时 `lease::tests::busy_when_another_handle_holds_the_file` 偶发 1 次失败；单独跑与整轮重跑均通过，属既有 lease 用例的并行抖动，与 `index.rs` 无关。）

新增单测（11 条）：`t11f_median_boundaries`、`t11f_adaptive_window_quiet_keeps_base`、`t11f_adaptive_window_threshold_is_strict`、`t11f_adaptive_window_busy_expands_to_15s`、`t11f_adaptive_window_respects_cap`、`t11f_round_returns_to_base_after_quiet`、`t11f_max_interval_env_parse`、`t11f_entry_prune_matches_full_path`、`t11f_exempt_ranges_match_prefix_bounds`、`t11f_delta_plan_merge_matches_reference`、`t11f_delta_plan_overlapping_ranges_no_dup_dels`；另有 `#[ignore]` 性能探针 `live_t11f_refresh_cost_probe`（§12.4A）。

### 12.7 复现命令与产物

```
# 单测（开发档）
cargo test --lib --target-dir F:/projects/rust-seek/target/verify-t11f-dev
# release 构建
cargo build --release --bins --target-dir F:/projects/rust-seek/target/verify-t11f
# 进程内 A/B 探针（3.55M 合成 base + 热目录 9.5 万条）
cargo test --release --lib --target-dir F:/projects/rust-seek/target/verify-t11f live_t11f_refresh_cost_probe -- --ignored --nocapture
# 隔离写者 A/B（真实 base 副本 + ambient 噪声；脚本在 target/t11f-tools/）
pwsh -NoProfile -File F:/projects/rust-seek/target/t11f-tools/measure.ps1 -Bin F:/projects/rust-seek/target/lead-r11/release/rust-seek.exe -Tag base
pwsh -NoProfile -File F:/projects/rust-seek/target/t11f-tools/measure.ps1 -Bin F:/projects/rust-seek/target/verify-t11f/release/rust-seek.exe -Tag after
```
产物：`target/t11f-iso/`（隔离缓存 + `writer-*.log` + `*-sample.json`）、`target/t11f-tools/`（噪声、采样、分析脚本）、`target/verify-t11f*`（构建目录）。用户实例（`F:/整理/03-Rust项目/rust-seek/target/release/rust-seek.exe`，pid 10168）全程未触碰。


## 13. T1.1f 部署验收（Lead，2026-11-30 22:2x，部署 sha 1C43ED8A）

### 修复内容（实施侧）
1. **净变化计算归并化**：三段候选（被丢 base 旧条目 / 被丢覆盖层新增 / fresh）改成有序归并，只存下标，避免数百万次字符串二分。
2. **豁免区间归并化**：从「每个 kept 目录 2 次二分」改成「候选一遍扫描 + 前缀哈希 + 最内层祖先」。
3. 遍历回调改**单段剪枝**（祖先链已在进遍历前判定，回调只判最后一段）。
4. **自适应去抖窗口**：最近 5 轮成功刷新的脏目录数中位数 > 200 ⇒ 窗口 5 s → 15 s（上限 30 s，可环境变量覆盖），安静后自动缩回。
5. 每轮诊断行（仅 `RUST_SEEK_DEBUG`）：脏目录数、耗时、窗口、阶段拆分。

### 实测对照

| 指标 | 改前 | 改后（隔离写者 10 分钟） | 改后（生产部署 5 分钟） |
|---|---:|---:|---:|
| 单轮刷新 P50 | 334 ms | **178 ms** | — |
| 单轮刷新 P95 | 967 ms | **271 ms**（-72%） | 7 / 86 / 12 / 87 / 119 ms |
| 进程 CPU | 8.31% | **5.34%** | **6.1–7.0%** |
| 读者可见延迟 | — | **360 ms** | — |
| 门禁 | hot 24.8 / zero 7.3 | — | **hot 22.91 / zero 6.85 / load 38 / cli 163 → 4 PASS** |
| overlay 条目 | 66,000 量级 | — | 13,791 → 3,640（受控） |

### 未达标项（如实记录）
1. **单轮刷新 P95 ≤ 50 ms 未达**：硬下界来自热目录 `F:/cache/temp` 有 **81,577 条直接子项**，`FindNextFile` 单目录枚举本身就要 ~64 ms（裸 .NET 枚举实测 64 ms）。只要该目录每轮都脏，P95 不可能 < 64 ms。
   → 结构性方案 **T1.1h**：把监听已拿到的**文件名**直接传给刷新（增量 diff），避免整棵重枚举热目录。
2. **CPU 6.1–7.0% 未达 ≤ 2%**：同上，主要成本是热目录枚举；T1.1h 才能压到 ≤3%。
3. 刷新的「频率」轴已加自适应窗口，但本机 ambient 脏目录中位数只有 50–100（未达 >200 阈值），所以本机收益主要来自单轮成本下降。


## 15. T1.1g 部署验收（Lead，2026-11-30 23:0x–23:2x，部署 sha 0BBEC9BC）

### 关键结果：**`load_ms` = 0 ms**

| 组 | 条件 | load_ms |
|---|---|---:|
| v8（部署后，页热） | 5 次独立进程 | **0 / 0 / 1 / 0 / 0 ms**，`verify=background`、`cache_corrupt=false` |
| v7（部署前，同机同内容） | 5 次独立进程 | 91–108 ms（冷页缓存）/ 31–50 ms（热） |

缓存升到 v8 的时机：写者在 22:57 发布了一次 base compaction（`publish_count=1`，magic 从 `RSIDX\x07` → `\x08`），从此刻起所有读者都走可信路径。

### 部署过程中观察到的「compaction 噪声」（必须记录）
- 部署后最初 4 分钟里，门禁一度出现 **hot-p95 308 ms / zero-p95 211 ms**（远超门槛）。
- 同期 `stats.json` 显示写者正在做 base compaction（overlay 从 22,470 折进 base，`publish_count` 0→1），585 MB 整份重写 + fsync 抢占磁盘；compaction 结束后**同一脚本立刻回到 hot 28.17 / zero 8.09 ms（4 PASS）**。
- 结论：**base compaction 期间查询会劣化 10×**，这是当前架构的已知代价。缓解方向（下一轮）：compaction 用更低的 I/O 优先级 + 在 QoS Freeze/Eco 档才做，或把 compaction 拆成「增量段合并（小文件）」避免整份重写。

### 部署后门禁（settled）
hot P95 **28.17 ms** / zero P95 **8.09 ms** / **load_ms 0.00 ms** / cli 163 ms → **4 PASS / 0 FAIL**；M3 工具套件 **34/34 PASS**（`test_mcp_tools.ps1` 打新构建）。

### 格式兼容与回滚风险（重要）
- 缓存升到 **v8** 后，**旧二进制（v5.14 及之前的所有版本）读不了 v8**（MAGIC 不匹配 → 回退整盘遍历/重建）。
- 因此回滚到旧二进制会触发一次 20–40 s 的重建；`rust-seek.exe.bak-20261130-230530` 仍在（回滚可用，但要接受重建）。
- v4/v5/v7 缓存仍可被新二进制读（走全量 UTF-8 校验路径），不影响渐进升级。


## 17. T1.1h 部署验收（Lead，2026-12-01 01:1x，部署 sha E343D62E）

### 修复内容
监听线程 `collect_changes` 解析 `FILE_NOTIFY_INFORMATION` 时**本来就有文件名**，此前只用它推导「哪个目录脏」。T1.1h 把名字一并入队（`dirs/names/full` 单锁、full 单调优先、名字与目录双上限），刷新时对大表目录走**定点 stat**：
- 有名字列表且目录直子项 > 阈值 ⇒ 对每个名字 `symlink_metadata`（1 次系统调用）生成 SET/DEL，不再整目录重枚举；
- 新子目录 ⇒ 该子树完整枚举；删除子树 ⇒ 整段丢弃；
- 名字数 > 2000 / stat 失败 / reparse / 隐藏项等任何不确定 ⇒ **回退整目录枚举**（禁止假阴性）。

### 实测（真实生产写者，6 分钟窗口）

| 指标 | T1.1g（上一版） | **T1.1h（本版）** |
|---|---:|---:|
| 写者 CPU（稳态） | 6.1–7.0% | **2.67–3.11%（首分钟 1.38%）** |
| 单轮刷新 | 271 ms | **21–49 ms**（启动后前两轮 catch-up 8.7 s / 27 s，之后稳定） |
| WorkingSet | 643 MB | **184 MB** |
| 门禁 | 4 PASS | **4 PASS**（hot 27.79 / zero 10.48 / **load 1.00** / cli 163 ms） |

改前（本轮开始时）写者 CPU **110–125%**单核 ⇒ 现在 **2.7–3.1%**，降幅约 **40×**。

### 仍未达标 / 已知回落
1. **CPU ≤ 2% 未达**（当前 2.7–3.1%）。剩余成本来自：ambient 变更中**非热目录**的整目录枚举（工作集里仍有几千个普通目录）+ 状态旁路每轮写盘。下一步候选：把 PACING 也作用到「中温热目录」、状态文件写入降频。
2. 单目录一个窗口内 **> 2000 个名字事件**时回退整枚举（实测 53 轮里 1 轮）；reparse/隐藏项同样回退。属正确性优先的有意取舍。
3. 本轮 A/B 时机器上有其它 AI 任务的巨型临时目录枚举（单轮 walk 最长 13.3 s），导致 P95 噪声；安静窗口的对照见 `M1-progress.md §16`。


## 19. T1.2 部署验收 + 三个新观察（Lead，2026-12-01 02:4x，部署 sha E95D44CF）

### T1.2 扩展名倒排：达成
| 查询 | p50 | 扫描条目 |
|---|---:|---:|
| `exts=["rs"]` + pattern `index` | **3.1 ms** | 40,626 |
| 同 pattern 不带 exts | 4.6 ms | 3,623,633 |

扫描条目降 **98.9%**、P50 降约 33%（实施侧探针在真实缓存只读副本上测得更大幅：22.8 → 1.4 ms）。首次构建 40–66 ms / 9.4 MB。

### 新观察 1：`last_refresh_us` 曾出现 **23.3 s**（必须查）
部署后观察到一个 23,346,825 µs 的刷新（`full_scans=0`、`publish_count=0`、`compactions=0`、`delta_compactions=1`）。猜测：启动后 catch-up 时一次性处理大量脏目录（机器当时正被我自己的构建/验收 churn 填满），或 `compact_delta_file` 耗时被计入刷新时间。**下一轮必须用 `RUST_SEEK_DEBUG` 逐段计时定位**，否则「刷新 ≤50 ms」的结论会被这类极端值推翻。

### 新观察 2：门禁抖动来自后台大 I/O
同一二进制连跑 4 次门禁：hot-p95 = 25.09 / **44.95** / 24.35 / 24.88 ms；zero-p95 = **40.07** / 9.06 / 9.42 / 6.41 ms。
尖峰与 base compaction（585 MB 重写）或**后台哈希校验（440 MB）**窗口重合。这两个后台任务与查询争内存带宽/页缓存。
缓解方向（下一轮）：① 后台哈希校验延迟启动（如 30 s 后）并降优先级；② base compaction 只在 QoS Eco/Freeze 档执行。

### 新观察 3：`ext_index = "none"`
写者进程不做带 ext 的查询，所以它的倒排索引一直是 none（惰性构建）。这是预期行为（读者进程各自构建，40–66 ms/进程），但**对短命 CLI 不可忽略**：`seek --search x --exts rs` 每次要多花 ~60 ms。已在 stats 暴露 `ext_index` / `ext_index_ms` / `ext_index_postings` 便于观测，后续可考虑把倒排持久化进缓存（v9）。

## 20. T1.1i 刷新偶发 23 s / 门禁尖峰：重活移出刷新 + 后台任务延迟降级（2026-12-01 03:0x–04:0x，工作树未提交）

- 状态：代码 / 单测 / release 构建 / **真实 590 MB v8 base 副本上的 catch-up A/B** / 门禁 6 连跑 全部完成；裸全量 `cargo test --lib` = **375 passed / 0 failed / 25 ignored**（连跑 3 次，见 20.6）。
- 只改 `src/index.rs` + 本文档；产物在 `target/verify-t11i*`、`target/t11i-*`；未 commit，未改 mcp/app/qos/cli/Cargo。用户实例（`F:/整理/03-Rust项目/rust-seek/target/release/rust-seek.exe`）与真实缓存目录全程未动——所有真实 base 实测都在隔离 `LOCALAPPDATA=target/t11i-iso` / `target/t11i-writer-iso` 下的**只读副本**上做。
- 一句话结论：**23 s 不是 repack，也不是 compaction**。是启动 catch-up 把成千上万个脏目录塞进**同一轮**刷新，其中「净变化区间规划（ranges）」的代价 ≈ O(被枚举子树的条目数)：真实 churn 下 1 个 **1204 脏目录**的 catch-up 单轮 = **8.28 s，ranges 独占 8.27 s**（stat 归一 0.39 s、walk 0.84 s、plan 2.6 ms、repack/compact = 0）。修复后同一份 churn 的单轮 = **544 / 144 / 204 ms**（3 轮分摊），普通 ambient 口径 P50 **38 ms**（仅首轮 287 ms 学习期）。

### 20.1 根因（隔离写者 + 真实 590 MB base 副本，RUST_SEEK_DEBUG 分段）

隔离写者：`LOCALAPPDATA=target/t11i-writer-iso`（真实 v8 缓存副本）+ 伪造 `journal-v1.txt`（1200 个 F:/cache 真实脏目录，= 启动 journal 回放 catch-up）+ `RUST_SEEK_STATE_DIR` / `RUST_SEEK_INSTANCE_SUFFIX=t11i` / `RUST_SEEK_TEST_ISOLATED=1`。

| 轮次 | 旧行为（`RUST_SEEK_CATCHUP_BATCH_DIRS=0`） | 修复后（默认自适应） |
|---|---:|---:|
| 第 1 轮 | dirty=1204，walk=836 ms，**ranges=8273 ms**，total=**8,276,680 µs** | dirty=512→35（item 预算切分），ranges=543 ms，total=544 ms |
| 第 2 轮 | dirty=30，total=916 ms | dirty=255，total=136 ms |
| 第 3 轮 | dirty=8，total=339 ms | dirty=125，total=204 ms |
| stats.json | `last_refresh_us=916143` | **`last_refresh_us=144186`**；`last_repack_ms=0`、`last_compact_ms=0`、`last_sweep_ms=0` |

- **关键归因**：旧实现的 8.28 s 里 **99.9% 是 ranges**（`enumer_sub` 区间 + `exempt_item_ranges_in` 跳过子树豁免 + `delta_capture_plan_effective` 净变化规划）。它按「被枚举子树的条目数」线性走：F:/cache 下几千上万条目的目录一进 worklist，单轮就吃掉秒级。23.3 s 生产极值最可能是同一段（或叠加 stat 归一的冷 metadata）在更大 churn 下（脏目录数 × 子树条目数）继续放大；该次 stats 的 `full_scans=0`、`compactions=0`、`delta_compactions=1` 与「全部发生在增量刷新内部」一致（生产未开 `RUST_SEEK_DEBUG`，无法逐段归因到唯一一段，这里如实标注为最可能来源）。
- 次要成本（分段实测）：`stat` 归一 387 ms/1204 目录（≈0.3 ms/目录，冷 MFT 卷上实测可到 1.2 ms/目录——见 20.4）、walk 836 ms、journal 1.7 ms、apply 0.1 ms。repack / compaction **完全不在这一轮里**（这是任务书原先的重点怀疑，实测排除）。

### 20.2 修复（全部在 `src/index.rs`）

1. **分段计时**（`RUST_SEEK_DEBUG`）：`stat_ms`（hint 归一/全盘巡）、`journal_us`、`walk_us`、`ranges_ms`、`plan_us`、`apply_us`，外加 `refresh_in_place dirty=… stat_ms=…` 与 delta 行的 `catchup_left`；行格式见上表。
2. **catch-up 单轮输入先截断再归一**：`hint` 里有上万目录时先 `split_off(批大小)`，其余**先写 journal 再回脏队列**（崩溃不丢），本轮只归一/枚举前一批。配套两道上限：目录数 `RUST_SEEK_CATCHUP_BATCH_DIRS`（默认 512）+ 已知子树条目数 `RUST_SEEK_CATCHUP_BATCH_ITEMS`（默认 200k；单个巨大目录是硬下界，至少保留 1 个）。
3. **50 ms 目标自适应批大小**：每轮实测耗时 >50 ms ⇒ 下一轮减半（下限 8），<25 ms ⇒ 翻倍（上限 512），带内不动；显式环境变量时**关闭自适应**（测试/排障要确定性）。实测普通 ambient catch-up：首轮 287 ms（学习）→ 之后 P50 38 ms。
4. **已知目录不再逐目录查属性**：hint 归一时先查 base 目录表（`O(log N)` 字符串比较）——建库时隐藏项根本不进索引，已知目录再查一次纯属浪费。只有**新目录**才查隐藏位，且走 `GetFileAttributesW` 快速路径（不开句柄）。实测 2000 目录：旧 57.5 µs/目录（冷 1.2 ms/目录）→ **0.9 µs/目录（≈60×）**；20k 脏目录外推 1.15 s → **18 ms**。
5. **repack 移出刷新**：刷新只做 O(N) 浪费判定并登记 `REPACK_PENDING`，由独立后台线程 `blob-repack` 在索引锁外执行，耗时单独记 `Stats.last_repack_ms`；`last_refresh_us` 只反映真正的增量刷新。
6. **compaction / 巡盘单独计时**：新增 `Stats.last_compact_ms`（base compaction 或 delta 自压缩）与 `Stats.last_sweep_ms`（全盘 stat 巡），三者都**不计入** `last_refresh_us`。

### 20.3 任务 B：后台任务延迟启动 + 降优先级 + 档位门控

- **后台哈希校验**（`schedule_background_verify`）：延迟 **30 s** 启动（`RUST_SEEK_VERIFY_DELAY_MS` 可覆盖，注入时间替身单测不真等），启动前 `crate::qos::set_background()`，**每 8 MB 分块哈希 + `yield_now()`**（`VERIFY_CHUNK_BYTES=8 MiB`）。语义不变：延迟期间 `CACHE_VERIFY_INFLIGHT` 保持为真，同内容每进程只校验一次；失败仍走 `mark_cache_corrupt`。
- **base compaction 档位门控**（`overlay_compact_decision`）：覆盖层超限时 Eco/Freeze ⇒ 执行；Balanced/Turbo ⇒ **推迟**（继续 append delta，不制造 585 MB 写盘尖峰），但**超过 2 倍上限强制**（正确性优先，不能无限推迟）。刷新路径两处调用点（`refresh_now_mode` / `spawn_refresh_async`）都走这条决策。**例外（如实声明）**：delta 追加撞到段数/体积上限时的 `compact_and_publish` 仍会执行——那是格式/体积约束，不是可推迟的 ambient 折叠加固。
- **单测**（+14 条，全部用注入的时间/档位/替身，不真等 30 s）：`next_catchup_batch_halves_doubles_and_stays_in_band`、`explicit_catchup_batch_disables_adaptation`、`catchup_keep_count_respects_dir_and_item_budgets`、`catchup_batch_size_configurable`、`background_catchup_refresh_is_batched`、`catchup_batching_disabled_when_batch_zero`、`dir_is_hidden_fast_matches_metadata_semantics`、`blob_waste_worth_repack_detects_holes`、`refresh_defers_repack_to_background_task`、`compaction_timing_is_separate_from_refresh`、`overlay_compact_policy_defers_until_eco_or_hard_limit`、`background_verify_delay_is_30s`、`chunked_verify_yields_per_chunk_and_matches_whole`、`stats_exposes_split_timing_fields`；另加 2 条 ignored 真实夹具探针（`live_t11i_catchup_probe` / `live_t11i_hint_normalize_probe`）。

### 20.4 真实 base 副本上的 catch-up 探针（release，2000 脏目录）

| 阶段 | 结果 |
|---|---|
| A 旧行为：2000 个重目录**不分批** | 单轮 **585 ms**（stat 归一已降到 µs 级后的纯枚举/规划成本） |
| B 2000 个重目录 + 固定 64/轮 | 55 轮：P50 **9.4 ms**、P95 **32.7 ms**、max 237 ms、>50 ms 仅 1 轮 |
| C 2000 个普通目录 + 默认自适应 | 5 轮：P50 **38.1 ms**、max 287 ms、>50 ms 仅 1 轮（首轮学习） |

（修复前同一探针：200 个重目录单轮 199 ms，其中 stat 归一 240 ms = 冷 MFT 卷 1.2 ms/目录；2000 目录的旧分段是 stat 100–280 ms + ranges 100–400 ms/轮。）

### 20.5 门禁抖动复测（同一 release 二进制，6 连跑，间隔 20 s）

同一二进制跑了三轮（机器负载不同），**安静窗口那轮 6/6 PASS**：

| run | hot-p95 (ms) | zero-p95 (ms) | verify |
|---|---:|---:|---:|
| 1 | 25.05 | 5.76 | PASS |
| 2 | 24.25 | 6.10 | PASS |
| 3 | 25.81 | 6.33 | PASS |
| 4 | 25.98 | 6.42 | PASS |
| 5 | 25.08 | 11.24 | PASS |
| 6 | 23.86 | 5.99 | PASS |

**hot-p95 6/6 ≤ 30 ms、zero-p95 6/6 ≤ 30 ms、verify 6/6 exit 0**（改前 Lead 同口径 4 次里 hot 有 2 次尖峰：25.09 / **44.95** / 24.35 / 24.88）。

负载敏感性（如实记录）：另两轮与同机其它切片的并发 `cargo build` 重叠——第一轮 hot 5/6 ≤30（25.23 / 28.56 / 28.57 / 26.84 / **35.95** / 24.81），第二轮 3/6 ≤30（24.83 / **53.44** / **32.46** / 27.83 / 25.69 / **42.42**，当时 `Get-Process` 有 16 个 cargo/rustc）。**结论：本切片消除了两处结构性尖峰来源，但门禁 P95 对同机编译负载仍敏感；生产验收应在安静窗口做。**

- 后台哈希校验的 30 s 延迟使门禁窗口（每次 <10 s）内**不再有 440 MB 哈希与查询抢带宽**；base compaction 档位门控则只影响写者进程（门禁读者进程不触发 compaction），二者对应 Lead 观察到的两类尖峰来源。

### 20.6 验收命令与单测

```
cargo test --lib --target-dir F:/projects/rust-seek/target/verify-t11i-dev        # 375 passed / 0 failed / 25 ignored（连跑 3 次）
cargo build --release --bins --target-dir F:/projects/rust-seek/target/verify-t11i  # Finished release
$env:LOCALAPPDATA='F:/projects/rust-seek/target/t11i-iso'; cargo test --release --lib --target-dir F:/projects/rust-seek/target/verify-t11i live_t11i_catchup_probe -- --ignored --nocapture
$env:LOCALAPPDATA='F:/projects/rust-seek/target/t11i-iso'; cargo test --release --lib --target-dir F:/projects/rust-seek/target/verify-t11i live_t11i_hint_normalize_probe -- --ignored --nocapture
pwsh -File target/t11i-tools/writer-catchup.ps1 -Tag default -Seconds 40 -JournalDirs 1200   # 隔离写者 catch-up
pwsh -File target/t11i-tools/run-gate.ps1 -Runs 6 -SleepSec 20 -Tag t11i                   # 门禁 6 连跑
```

### 20.7 未达标 / 已知回落（如实）

1. **门禁对同机编译负载敏感**：安静窗口 6/6 PASS；与并发 `cargo build` 重叠的两轮分别 5/6、3/6（唯一/主要尖峰都落在编译窗口）。本切片消除了「后台哈希校验 + 门禁窗口内 compaction」两处结构性来源，但 P95 仍会被整机编译负载推高——生产验收口径建议固定为安静窗口。
2. **23.3 s 极值无法按需复现**：它依赖「脏目录数 × 每目录子树条目数 × 冷 MFT」三者同时取大；本轮用真实 base 副本复现到**同类单轮 8.28 s**（1204 脏目录）并证明 99.9% 在 ranges。
3. **单个巨大脏目录仍是硬下界**：若某个目录在 base 之后暴涨（几十万条目），单轮 ranges/枚举就是几百 ms 量级，分批挡不住「一个目录的内部成本」（与 T1.1f 热目录 64 ms 枚举同一类下界）。需要更快时调小 `RUST_SEEK_CATCHUP_BATCH_ITEMS`（默认 200k）或 `RUST_SEEK_CATCHUP_BATCH_DIRS`。
4. **compaction 推迟期的覆盖层上限**：Balanced/Turbo 下 overlay 会到 2× 阈值（默认 10 万条）才强制折叠。覆盖层只影响写者自身的查询叠加成本，读者（MCP/CLI）读的是 published base + delta，不受影响；若后续发现写者查询变慢，可把 `RUST_SEEK_OVERLAY_COMPACT_ENTRIES` 调小。
5. **后台哈希校验对短命进程仍无效果**（进程 14–16 ms 就退出，30 s 延迟的线程根本没机会跑）——与改前一致：校验事实上只在长命读者/写者进程里发生，不影响正确性（失败路径仍会 poison 坏缓存）。


## 21. T1.1i 部署验收 + 「门禁尖峰」根因定论（Lead，2026-12-01 04:1x，部署 sha 3C554C59）

### T1.1i 修复内容
1. **catch-up 刷新拆批**：启动后积压的脏目录不再一轮吃完，按 50 ms 目标 / 条目预算分多轮；已知目录改查目录表（0.9 µs/目录）。
2. **`repack` 移出刷新路径**（独立 `blob-repack` 线程 + `last_repack_ms` 单独计量）；compaction / 全盘巡也单独计时（`last_compact_ms` / `last_sweep_ms`）。
3. **后台哈希校验**延迟 30 s 启动 + `set_background()` + 每 8 MB `yield`。
4. **overlay 触发的 base compaction 按档位门控**：仅 Eco/Freeze 执行，Balanced/Turbo 推迟（2 倍阈值强制兜底）。

### 关键根因（实施侧探针，真实 590 MB 副本 + 1200 脏目录 catch-up）
| 阶段 | 改前 |
|---|---:|
| **ranges（区间规划）** | **8,273 ms（99.9%）** |
| repack / compact | 0 ms |
⇒ 23 s 那次的绝大部分就是**区间规划在巨量脏目录下的 O(n·m) 二分**；修复后同 churn 三轮 **544 / 144 / 204 ms**（`last_refresh_us=144 ms`）。

### 部署后门禁：5 连跑
| 轮次 | hot_p95 | zero_p95 | refresh_ms | compact_ms |
|---|---:|---:|---:|---:|
| 1 | 25.5 | 6.0 | 22 | 59 |
| 2 | **46.6** | 13.5 | 17 | 59 |
| 3 | 27.3 | 6.0 | 17 | 59 |
| 4 | 26.1 | 7.4 | 27 | 59 |
| 5 | **36.0** | 6.6 | 27 | 59 |

### 「门禁尖峰」根因定论：**冷启动首查询，不是稳态问题**
同一二进制、同一索引，进程内连发 **60 次**查询：**p50 23.3 / p95 27.6 / max 36.3 ms**，且 **60 次里唯一 >30 ms 的就是第 1 次**（t+0s，36.3 ms）。
⇒ `bench_mcp.ps1` 每轮都新起一个 MCP 进程、warmup 只有 2 次，测到的 p95 会被「首查询冷页 + 后台校验启动」拉高。
**这不是产品回归**，是验收脚本口径问题。修复建议（下轮）：`bench_mcp.ps1` 的 warmup 默认改成 ≥5 次，并在报告中同时给出「稳态 p95（去掉前 3 次）」与「含冷启动 p95」。


## 22. v6.0.0 正式发布（2026-12-01 08:41 UTC，Lead）

### 发布结果

| 项 | 值 |
|---|---|
| Release | **v6.0.0**（Latest，非 draft / 非 prerelease） |
| URL | https://github.com/XinwangTao/rust-seek/releases/tag/v6.0.0 |
| 标签 | `v6.0.0`（annotated，已推送） |
| CI | Release workflow **completed / success**（4m57s，x64 + arm64 双腿） |
| 产物 | `rust-seek_6.0.0_windows_x64.zip`（6.39 MB）/ `..._x64.exe`（10.71 MB）/ `..._arm64.zip`（6.03 MB）/ `..._arm64.exe`（9.31 MB）/ `latest.json` |
| 自动更新清单 | `latest.json` 已发布且可解析：version=6.0.0，x86_64 `f0d1fb0d…`、aarch64 `668762ce…` |

### 版本号与元数据
- `Cargo.toml` / `Cargo.lock` / README 徽章与 CLI 段落全部升到 **6.0.0**；CI 的「tag == Cargo.toml」与「Cargo.lock 同步」两道闸门均通过。
- README 新增「v6.0.0：性能与 AI 友好的全面升级」章节（收益表 + 新增能力 + 升级注意）。

### 本地部署与验收（同版本）
- 安装位 `F:\整理\03-Rust项目\rust-seek\target\release\rust-seek.exe`：`FileVersion = 6.0.0`，sha `C678902F…`，备份 `rust-seek.exe.bak-20261201-085…`。
- `seek --version` → **rust-seek 6.0.0**。
- 门禁（v6.0.0 构建）：hot P95 **24.31 ms** / zero P95 **6.18 ms** / **load_ms 0.00** / cli 163 ms → **4 PASS**；MCP 工具套件 **34/34 PASS**。

### 发布后观察（如实记录）
1. **首次启动有一次大 catch-up**：新 exe 安装后第一轮刷新耗时 **20.4 s**（journal 821 KB，一次 reconciliation），完成后 journal 复位到 ~100 KB，刷新降到 **49–125 ms**。属「换二进制后追赶积压变更」的一次性成本，不是稳态回归。
2. **CPU 随 ambient churn 波动**：同一构建实测 **1.6%（干净空闲）/ 4.4%（有并发 I/O）**。
3. 缓存格式 v8 与旧二进制不兼容（详见 §15），升级/回滚都会重建一次索引。

## T1.1 Delta + 墓碑（O(变更量)）

- 状态：**T1.1a（发布增量段）与 T1.1b（刷新 delta 化 + 事件合并去抖）已完成**，见上方两节；本节的 T1.1c 指「delta/journal 累积导致零命中劣化」的回归修复（见上节，已实现并隔离实测）；规划稿里的 T1.1c（compaction 策略 / v8 格式只读兼容）**仍待实施**，二者不是同一件事。
- 与规划稿的差异（以实测为准）：T1.1b 没有引入「独立有序段 / 归并视图」，而是在 T1.1a 的 `index-v1.delta` + 查询侧 overlay 之上把刷新改成「只产生 overlay 变更、base 冻结」，查询语义与区间定位完全不变，改动面更小。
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

- 状态：✅ **已实施并实测（2026-12-01，见 §18）**。下面保留改前的代码复核结论，便于对照。
- 已存在的快路径（不要重复实现）：`ItemMatcher::fast_literal` + `scan_literal_chunk`（index.rs:598）——纯字面量、非路径匹配时，把 chunk 内名字拼成一块连续缓冲再全局子串扫描，已避开逐条正则。
- 真实缺口：
  1. `exts` 过滤发生在**命中判定之后**（`match_item_with`，index.rs:793）：带后缀的查询仍要全表匹配名字。扩展名倒排（或首位字母/扩展名合并掩码）可把候选缩到 1/N。
  2. 语法查询（`ql.rs`，含 AND/OR/否定）没有快路径，逐条匹配；`fast_literal` 只覆盖「单个安全字面量」。
  3. 大小写不敏感字面量：`safe_literal` 对 `case_insensitive` 正则的处理需在实施前复核（`safe_literal` 单测 index.rs:4890 起）。
- 设计：扩展名倒排（u32 posting，4 B/条，≤30 MB；超限降级 Top 200 扩展名）+ 对 `exts` 非空查询先求并集区间；字面量快路径扩展为「子串定位 → 二分取条目」时再评估是否值得（当前 chunk 拼接已足够）。
- 验收：`exts` 查询扫描条目数下降 ≥ 80%（`stats.last_scanned` 对照）；结果与遍历一致；内存增量 ≤ 30 MB。
- 实测：**扫描条目 −98.9%（40,626 / 3,623,633）、热查询 P50 −66%～−94%、倒排构建 40–66 ms / 9.4 MB**，详见 §18。

## 写者常驻开销（Lead 实测，2026-11-30 10:34）

- 已部署 v5.13.0 GUI：30 s 内 37.55 s CPU = **125% 单核**，WS 575–624 MB；缓存每 ~2 min 整份重写 460 MB（3.8 MB/s）；journal 2 min 涨到 666 KB；refresh-stamp 未动（非全盘巡）。
- 归因（待 M1.4 stats 证实）：高频增量刷新（每 30 s 一轮，脏目录多时重枚举子树 + O(N) 重建 items）+ 每 120 s 整份缓存发布。
- 因此 M1 的实际对手不止「刷新延迟」，还有「常驻 CPU 与写盘」。T1.1a（发布增量段）从 P1 升为 P0；T1.4 的 stats 必须能分别量化刷新/发布/巡盘三类开销。
- 新验收（写入 acceptance.md）：无新增文件时写者 CPU ≤ 2%；活跃使用时 publish_bytes ≤ 5 MB/min。

## 下一步（按风险从低到高）

1. ✅ T1.4 stats（已提交 7c9f90a）
2. ✅ T1.5 600 万合成基准（查询侧门槛 PASS）
3. T1.3 盘根对账（两处 `NEED_FULL_SCAN` 同改）
4. ✅ T1.1a 发布增量段（写盘放大，P0）→ ✅ T1.1b 刷新 Delta 化 + 事件合并去抖（刷新 P95 = 1.04 ms @2.9M 合成）→ ⏳ T1.1c compaction（v8 格式/旧格式只读兼容已由 T1.1g 落地，见 §14）
5. ✅ T1.2 扩展名倒排（A 部分已实施并实测，见 §18；B 位掩码按收益分析未做）
6. M2 前置：写者常驻 CPU 归因（当前 110–125% 单核，主线程隐藏态自旋 97.5% 归 M4 T4.1）


## 14. T1.1g `load_ms` 与规模解耦：v8 可信 UTF-8 标志 + 后台哈希校验（2026-11-30 22:3x–23:0x，工作树 db26826 + 本切片未提交改动）

- 状态：**代码 / 单测 / release 构建 / 真实 586 MB 缓存升级 + 载入实测全部完成**；裸全量 `cargo test --lib` = **336 passed / 0 failed**（连跑 3 次）。
- 只改 `src/index.rs` + `src/lease.rs`（仅测试专用 env 锁，见 §14.5）+ 本文档；未 commit、未改 MCP/GUI/QoS/CLI/Cargo；用户实例与真实缓存目录全程未触碰，所有实测在隔离目录 `target/t11g-cold`。
- 一句话结论：**同一份 586 MB / 360 万条目缓存，v8 载入 `load_ms = 0`（5/5 次独立进程；内部实测 51.5 µs），v7 对照 31–105 ms**。载入路径不再触碰路径池正文，冷/热页缓存差异上界只剩头页 1–2 次页错误。

### 14.1 根因（承接 §11）
`load_cache_from` 在 mmap 后对 blob（386 MB）+ dir_blob（54 MB）整段并行 UTF-8 校验，必须触碰每个文件页 ⇒ 成本 ≈ 页错误 ≈ 与缓存大小线性（冷 91–108 ms）。T1.1g 把这步从「读侧同步」搬到「写侧声明 + 读侧后台哈希」。

### 14.2 格式与实现
1. **v8 头**：`MAGIC = RSKIDX\x08\x00`；64 字节头后追加 `blob_hash u64le[64..72]` + `dir_blob_hash u64le[72..80]`（`HDR_V8=80`）。读侧 `parse_cache_header` 同时解析 v4(56B)/v5/v7(64B)/v8(80B)：v4–v7 保持旧的全量校验路径，只有 v8+`FLAG_UTF8_TRUSTED` 才跳过。
2. **写者**：`publish_to` 置 `FLAG_UTF8_TRUSTED`（flags bit2 = `1<<2`）；两段内容哈希**在索引锁外**随 1 MB 分块写盘顺带计算，正文写完后 `seek(0)` 回填头部——锁内仍只拷 1 MB，不会为哈希持锁扫 400 MB。发布仍是「临时文件 + fsync + 原子 rename」。
3. **读者**：`load_cache_from_mode`（`load_cache_from` 的薄包装）对可信 v8 跳过 `utf8_valid_parallel`，直接 `from_utf8_unchecked` 构造映射视图；随后 `schedule_background_verify` 起后台线程（同内容每进程一次）对 mmap 两段算同一哈希并与头部比对。校验期间查询照常。
4. **失败语义**：哈希不匹配 ⇒ `CACHE_CORRUPT=true` + `NEED_FULL_SCAN=true` + 清空内存索引（查询退回遍历/重建），并把该文件戳 `(len, mtime_nanos)` 记为毒戳，同一份文件之后直接拒绝载入（读者不会反复挂坏快照）。**不 panic、不返回坏数据**。
5. **哈希**：自实现 64 位字循环（xor → rotate27 → multiply）+ 末尾雪崩（`HashState` 可增量喂入，结果与整段一致），不引依赖。强度：非密码学哈希，只兜底位翻转 / 外部篡改 /（已由原子 rename 排除的）半截写；实测吞吐 ~2.3 GB/s（§14.4）。
6. **`IndexStats`**：`load_ms` 口径更新为「mmap + 头解析（+ 旧格式的同步校验）」；新增 `utf8_verify: "full" | "background" | "skipped"` 与 `cache_corrupt: bool`（`to_json` / `to_lines` 同步暴露）。

**`from_utf8_unchecked` 的安全不变量**（写进 `FLAG_UTF8_TRUSTED` 常量注释）：① 两段路径池字节全部来自内存 `String`，写者从不做非 UTF-8 改写；② 发布是临时文件 + 原子 rename，读者只会看到完整文件；③ 头部内容哈希是位翻转/篡改的兜底，不是抗主动攻击的完整性证明。

### 14.3 单测（+11 条；另 +2 条 ignored 真实夹具）
| 用例 | 断言 |
|---|---|
| `cache_header_v8_roundtrip` | v8 头全字段往返；缺可信位 ⇒ 判成 full 校验 |
| `cache_header_parses_legacy_versions` | v4/v5/v7 头解析出版本与 usn_count，无哈希/可信位；坏 magic 拒绝 |
| `hash64_vectors_and_streaming` | 7 组固定向量（独立实现算出）+ 10 种切分流式等价 + 单比特敏感 |
| `cache_v8_trusted_load_skips_sync_validation` | 写出的 v8 带可信位、两段哈希正确；载入 mode ∈ {background,skipped} 且内容一致 |
| `cache_v8_without_trusted_flag_uses_full_verify` | 缺标志 ⇒ mode="full"，内容仍可读 |
| `cache_v8_trusted_skips_utf8_scan_but_untrusted_rejects` | 非法 UTF-8 + 正确哈希：可信路径能载入（证明没跑校验）；去掉标志 ⇒ None（证明校验生效） |
| `background_verify_accepts_good_and_rejects_tampered` | 未篡改通过；位翻转失败 |
| `hash_mismatch_clears_index_and_poisons_snapshot` | 标记 corrupt + 清空索引 + NEED_FULL_SCAN；stats JSON / 逐行暴露 cache_corrupt |
| `poisoned_snapshot_is_not_loaded_again` | 毒戳期间拒绝载入；清毒戳后恢复 |
| `publish_to_writes_v8_trusted_header_with_hashes` | 生产发布路径写出的头：v8 + 可信位 + 两段哈希逐字节等于实际内容；发布→载入一致（含目录标记） |
| `load_ms_excludes_utf8_verification` | 2 MB+ 路径池可信载入：mode 非 full、墙钟 < 50 ms |
| `live_t11g_upgrade_real_base_to_v8`（ignored） | 真实 v7 base 载入后原样发布成 v8 的夹具 |
| `live_t11g_verify_real_v8_cache`（ignored） | 真实 v8 缓存：载入 284 µs，后台校验 188 ms 通过、corrupt=false |

### 14.4 真实 586 MB 缓存：升级 + 载入实测
夹具：真实 `%LOCALAPPDATA%\rust-seek\index-v1.bin`（**586,262,376 B / 3,602,758 条 / 602,016 目录 / v7**，built_unix=1796048598）复制到 `target/t11g-cold/iso`，用新写者的 ignored 夹具载入后原样发布 ⇒ **v8：586,262,392 B（+16 B 头部）、flags=5（COMPLETE|UTF8_TRUSTED）、blob_hash=4B0D18AFFFCF92AC、dir_blob_hash=D31E595DFB4A65D0、升级时载入 294 ms**。v7 对照副本放在同根 `target/t11g-cold/iso-v7`。

命令：`$env:LOCALAPPDATA='F:/projects/rust-seek/target/t11g-cold/iso'; target/verify-t11g/release/seek.exe --stats --json`（二进制由 `cargo build --release --bins --target-dir target/verify-t11g` 产出）

| 组 | 条件 | `load_ms`（独立进程） | 进程 wall |
|---|---|---:|---|
| **v8** | 页缓存热 | **0 / 0 / 0 / 0 / 0** | 14–16 ms（启动占大头；首跑 106 ms） |
| **v8** | 4 GB 写读压力后（同窗口 v7 首跑 105 ms ⇒ 压力确实扫掉过页缓存） | **0 / 0 / 0** | — |
| v7（同内容、新二进制） | 热 | 396（首跑）/ 49 / 45 / 34 / 31 | — |
| v7（deployed 5.14.0 旧 seek） | 热 | 30 / 29 / 30 | — |

`RUST_SEEK_DEBUG=1` 内部计时：
- v8：`cache load version=V8 trusted=true verify=background in 51.5µs`（最终二进制复测 42.9µs；`load_ms` 5 次 = 0/0/0/0/0）
- v7：`cache load version=V7 trusted=false verify=full in 49.4ms / 295.4ms`

后台校验（真实 v8 缓存，ignored 夹具 `live_t11g_verify_real_v8_cache`）：载入 **284.2 µs**（3,602,758 条 / blob 386 MB），后台哈希 **188.3 ms** 通过、`corrupt=false`、`verified_key_set=true`。若进程在后台校验完成前退出（如 `seek --stats` 约 14 ms 退出），校验留给下一个长命进程，不影响正确性。

**冷页缓存说明（如实）**：本会话非管理员，无法 `SetSystemFileCacheSize` / 清 standby；本机空闲内存 ~37 GB，4 GB 写读压力只能挤出一次（v7 105 ms，随后压力数据自身常驻、再压不生效）。所以「严格 5 次全新冷启动」在本机权限下无法复现，已给**首次（冷窗口，v7 对照可证）+ 热**两组。v8 载入数学上不读正文（只碰头页 + metadata）⇒ 冷时上界 = 头页 1–2 次缺页，亚毫秒；v8 组在与 v7 冷窗口相同的条件下仍为 0 ms。
（建议：门禁 `load_ms` 门槛可从 50 ms 收紧到 **≤ 5 ms**，v8 之后与规模无关。）

### 14.5 顺带修复：既有测试 env 竞态（与 T1.1g 业务逻辑无关）
- 现象：加入新单测后裸全量套件稳定 1 条失败 `lease::tests::busy_when_another_handle_holds_the_file`；baseline 克隆连跑 3 次全绿。
- 归因：`index::tests` 的 `overlay_over_limit_base_compaction_clears_and_keeps_results` 与 `compaction_publish_failure_keeps_results_for_retry` 会临时 `set_var("LOCALAPPDATA", iso)`；并发的 lease 测试若在「建 holder」与「try_acquire」之间跨过这次 env 改写，两次 `lease_dir()` 落到不同目录 ⇒ 返回 Mine 而非 Busy。这是既有测试竞态，新增 11 条测试改变调度窗口后暴露。
- 修法（Lead 授权）：`src/lease.rs` 新增 `#[cfg(test)] pub(crate) static ENV_TEST_LOCK`，lease 4 条测试与 index 上述 2 条测试共用；**生产代码零改动，既有断言一条未放宽/删除、无 `#[ignore]`**。
- 修后：裸全量 336 passed / 0 failed × 3 次（每次 1.7–2.4 s）。

### 14.6 验收命令
```
cargo test --lib --target-dir F:/projects/rust-seek/target/verify-t11g-dev          # 336 passed / 0 failed（×3）
cargo build --release --bins --target-dir F:/projects/rust-seek/target/verify-t11g  # Finished release
$env:LOCALAPPDATA='F:/projects/rust-seek/target/t11g-cold/iso'; target/verify-t11g/release/seek.exe --stats --json   # load_ms=0
```
产物：`target/t11g-cold/`（隔离 v8/v7 副本 + pressure.bin）、`target/verify-t11g*`（构建目录）、`target/t11g-tools/hashvec.rs`（哈希向量独立实现）。用户实例（`F:/整理/03-Rust项目/rust-seek/target/release/rust-seek.exe`，pid 10168）与真实缓存目录全程未动。

## 16. T1.1h 监听给出的文件名 → 定点 stat（2026-12-01 00:10–01:00，工作树未提交）

- 状态：**代码 / 单测 / release 构建 / 真实缓存隔离写者实测全部完成**；裸全量 `cargo test --lib` = **350 passed / 0 failed / 22 ignored**（连跑 3 次）。
- 只改 `src/index.rs` + 本文档；产物在 `target/verify-t11h*`、`target/t11h-*`；未 commit，未改 MCP/GUI/QoS/CLI/Cargo，未触碰用户实例（`F:/整理/03-Rust项目/rust-seek/target/release/rust-seek.exe`）与真实缓存目录。
- 一句话结论：**热目录不再每轮 `FindNextFile` 整棵重枚举**。5 万直子项热目录里每轮改 2 个文件：单轮刷新 **P50 77.8 ms → 1.75 ms、P95 223.9 ms → 2.67 ms（44× / 84×）**，P95 远低于 50 ms 门槛；隔离写者同窗口 P50 **179.7 ms → 48.8 ms**，热目录出现在整枚举 worklist **47/47 轮 → 0/53 轮**。

### 16.1 根因（承接 §13 / T1.1f 的硬下界）

- `F:/cache/temp` 有 8 万+ 直接子项，只要它每轮都脏，刷新就必须用 `FindNextFile` 整棵重枚举（裸枚举 64 ms+，单目录无法并行）⇒ 刷新 P95 不可能低于 64 ms，CPU 也降不下来。
- 但 `ReadDirectoryChangesW` 的 `FILE_NOTIFY_INFORMATION` **本来就带具体子项名**：旧代码只用它推导「哪个目录脏」，然后把整个目录重枚举——名字被丢掉了。

### 16.2 实现（全部在 `src/index.rs`）

1. **脏队列三件套**（单锁，避免半截状态）：`DIRTY = Mutex<Option<DirtyQueues>>`，含 `dirs` / `names: HashMap<dir, HashSet<name>>` / `full: HashSet<dir>`。`full` **单调优先**：journal 回放、USN、FSEvents、刷新失败回灌等「只能给目录」的来源一律记 full，之后到达的名字事件**不得**把它降级为定点（否则会漏掉那部分变更）。
   上限保护：单目录名字 2,000、全进程名字 100,000、待处理脏目录 20,000，任一超限该目录回落整目录枚举（不丢变更，只多花一次枚举）。
2. **`collect_changes`** 在解析出名字后调 `note_dirty_named(dir, name)`；`RENAMED_OLD/NEW` 各记一条（旧名 stat 不到 ⇒ DEL，新名 stat 得到 ⇒ SET，一对事件覆盖改名）。名字无法无损拼回路径时（出现 `U+FFFD`、含 `/` 或 `\\`、点/空格结尾、`.`/`..`）⇒ 整目录枚举。
3. **`refresh_in_place`** 入参改为 `Option<RefreshHint{dirs, names, limits}>`；**只对 delta 大表路径启用**（小表整表重建本来就是小成本，既有 336 条用例行为不变）。候选条件：有名字列表、名字数 ≤2,000、目录**已知子树条目数**（base + 覆盖层）≥5,000。命中后：
   - 对每个名字做一次 metadata 查询（`GetFileAttributesExW`，一次拿 type/size/mtime/attributes，约 1 次系统调用）：**文件** → fresh SET；**目录** → 新枚举根（子树必须完整枚举，否则新子树里的文件全丢）；
   - **不存在** ⇒ 精确路径 + 子树前缀 + 覆盖层的丢弃区间（生成 DEL；删目录时子树整段作废）；
   - **任何不确定**（stat 其它错误 / 隐藏属性 / reparse point / 目录自身 stat 失败 / 名字非法）⇒ 该目录回退整目录枚举；候选与回退互相影响时「重选-重规划」最多 4 轮收敛，仍收敛不了就把全部候选钉成整枚举（保守兜底）。
4. **正确性不变式**（逐条对应验收要求）：
   - 目录**自身** mtime 仍更新：定点目录自身总是产生一条新记录/条目，O(1)；
   - 新增子目录：定点 stat 发现它是目录 ⇒ 作为新的枚举根走完整枚举；
   - 删除子目录：名字 stat 不到 ⇒ 子树前缀整段丢弃 + 覆盖层同路径区间；
   - 定点目录从 worklist 摘掉，但子树**不作废**；同时它**不能**进入「被跳过目录」的豁免集合 `kept_set`（否则会把它下面新枚举根里的旧条目错误豁免，留下已删条目）；
   - 名字超限 / stat 失败 / 隐藏 / reparse / journal 回放等来源一律回退整枚举——**禁止假阴性**。

### 16.3 单测（+14 条；裸全量 350 passed / 0 failed，连跑 3 次）

| 用例 | 断言 |
|---|---|
| `event_name_validation_rejects_unroundtrippable_names` | 含 `/`、`U+FFFD`、尾点/尾空格、`.`/`..` 的名字必须回退整枚举 |
| `dirty_queue_full_marks_override_names` | full 与名字同时存在时 full 优先；先 full 后名字不得降级 |
| `dirty_queue_name_cap_falls_back_to_full_enum` | 单目录名字 >2,000 ⇒ 名字丢弃、目录钉成整枚举 |
| `dirty_take_named_keeps_only_queued_dirs` | 孤儿名字被丢弃；不走名字的取法清空名字（不串到下一轮） |
| `plan_targeted_stat_falls_back_for_missing_dir` | 目录 stat 失败 ⇒ fallback（整枚举） |
| `plan_targeted_stat_falls_back_for_small_dir` | 已知子项数 < 阈值 ⇒ fallback |
| `plan_targeted_stat_falls_back_for_bulk_names` | 名字数超限 ⇒ fallback |
| `plan_targeted_stat_marks_self_and_enum_roots` | 自身记录换新 + 新子目录进枚举根 + 新文件进 fresh |
| `targeted_stat_matches_full_enumeration` | **逐条等价**：同一夹具（加/改/删/改名/新子树/删子树）两条路径的 DeltaOps 集合完全相同、有效视图一致、且等于磁盘真值 |
| `targeted_stat_updates_dir_self_mtime_and_entry` | 目录自身 mtime 更新；未点名条目零冗余操作 |
| `targeted_stat_new_subdir_enumerates_subtree` | 新子目录的整棵子树（含深层文件）被枚举 |
| `targeted_stat_delete_and_rename_emit_del_and_set` | 删除留墓碑、改名旧路径 DEL / 新路径 SET |
| `targeted_stat_new_file_is_visible_to_query` | 定点刷新后新文件可被 `query_with` 命中 |
| `targeted_stat_trusts_event_names_without_full_enumeration` | 语义边界：名字没覆盖的删除定点路径发现不了（证明**确实没整棵重枚举**）；同一状态走整枚举则能清掉——信任由监听层（溢出 ⇒ NEED_FULL_SCAN + 全盘巡）兜底 |

另加 1 条 `#[ignore]` 确定性性能探针 `live_t11h_hotdir_probe`（见 16.4-A）。

**生产事件链路实证**（真实 GUI 二进制 + 隔离 LOCALAPPDATA 跑 `--hidden`，只读观察日志）：`[debug] targeted stat: dirs=1 enum_roots=6 names=55`，且同一轮 `worklist` 里**没有** `F:/cache/temp`（只有 6 个环境噪声目录）——证明监听名字 → 定点路径在真实 `collect_changes` 里已接通。

### 16.4 性能实测

**A. 确定性探针（最有代表性：真实 5 万直子项热目录、同一夹具交替测两条路径）**

`cargo test --release --lib --target-dir target/verify-t11h live_t11h_hotdir_probe -- --ignored --nocapture`

| 路径（每轮改 2 个文件） | P50 | P95 |
|---|---:|---:|
| 整目录重枚举（改前行为） | **77,758 µs** | **223,941 µs** |
| 定点 stat（T1.1h） | **1,751 µs** | **2,674 µs** |
| 加速比 | **44.4×** | **83.7×** |

⇒ 热目录场景单轮刷新 P95 **2.67 ms**，远低于 50 ms 验收线；夹具 150,000 条（50k 真实文件 + 100k 合成），delta 模式，base 全程未被重建。

**B. 隔离写者 + 真实缓存（v7 585,639,544 B 复制，独立 LOCALAPPDATA，A/B 同窗口并行）**

环境：`target/t11h-cache/base-v7.bin` 复制到各自 iso；`RUST_SEEK_QOS_FORCE=balanced`、`RUST_SEEK_BG_DIRS_PER_SEC=0`（保证两轮起点同速）、`RUST_SEEK_OVERLAY_COMPACT_ENTRIES=200000`；churn 在真实热目录 `F:/cache/temp` 每 100 ms 建/删 1 个文件、每 5 s 新建/删除 1 个子目录；300 s 采样窗口；A = `target/lead-r13`（对称对照），B = `target/verify-t11h`。

| 指标（同窗口，A2 vs B2） | 改前 lead-r13 | 改后 T1.1h |
|---|---:|---:|
| 单轮刷新 P50 | **179.7 ms** | **48.8 ms** |
| 刷新 CPU（窗口内各轮耗时之和，含 I/O 等待） | 51.3 s | 43.5 s |
| 进程 CPU（300 s 窗口平均，含整机其它任务造成的环境噪声） | 5.87 % | 4.57 % |
| 热目录进入「整目录枚举 worklist」的轮次 | **47 / 47** | **0 / 53**（定点 53/53） |
| 新建文件 → 读者可见（只读 seek --use-index 轮询） | 137 ms | 130 ms |

**C. 噪声说明（必须如实记录）**：该窗口的 P95 不能用来判定本改动——本机同时跑着别的 AI 任务，`uv/simple-v15/pypi`、`pytest-of-*`、`playwright_chromiumdev_profile-*`、claude 会话缓存等巨型临时目录被对方反复改写，任何写者都要整棵枚举它们：实测单轮 walk 最长 **13.3 s**，A2 与 B2 各有 8–12 轮 >1 s，P95 分别 4.9 s / 4.3 s。这些轮次的 worklist 里全是上述目录，**没有一个**是热目录场景；两版同样受影响，故 P95 差异不归因于本改动。第一个（非并行）安静窗口里改前基线是 P50 101 ms / P95 **127 ms** / CPU 4.59 %，其中刷新 6.77 s（≈2.26 % 核）**全部来自热目录整枚举**——这 2.26 % 就是本切片消掉的部分。

**D. 未达标 / 无法直接验证的项（不粉饰）**：
- 「写者 CPU ≤3%」：本机噪声窗口下两版都 >3%（4.57% vs 5.87%，同窗口 **−22%**）；按安静窗口拆分，改前 4.59 % 里 2.26 % 是热目录枚举，改后热目录部分已归零（探针 P50 1.75 ms），推算应 ≈2.3–2.5 %，但**没有在安静窗口里直接量到改后的数字**（B 的两次窗口一次赶上环境噪声、一次赶上 overlay 超限触发 590 MB base compaction，22% CPU 不可用）。
- 已知回落：若某个热目录在一个去抖窗口内产生 >2,000 条名字事件（别的进程在同一目录狂写），该目录退回整目录枚举；B 窗口里出现 1/59 轮。
- reparse / 隐藏项出现在被点名的子项上时整目录回退——热目录不含这类项，代价可忽略。
- 读者可见性的一个既有风险（与本改动无关）：窗口 #2 两版都因 overlimit 触发了 590 MB base compaction，compaction 期间 B2 的可见性实测 4.6 s（A2 403 ms，属于同一现象的不同相位）。常态窗口（无 compaction）两版都是 **130–137 ms**，远小于 3 s。

### 16.5 验收命令

```
cargo test --lib --target-dir F:/projects/rust-seek/target/verify-t11h-dev            # 350 passed / 0 failed / 22 ignored（×3）
cargo build --release --bins --target-dir F:/projects/rust-seek/target/verify-t11h  # Finished release
cargo test --release --lib --target-dir F:/projects/rust-seek/target/verify-t11h live_t11h_hotdir_probe -- --ignored --nocapture
# -> hotdir refresh (150000 entries, 2 files/round): full-enum P50=77758us P95=223941us | targeted P50=1751us P95=2674us
```

产物：`target/verify-t11h*`（构建目录）、`target/t11h-cache/base-v7.bin`（pristine 夹具）、`target/t11h-iso/<tag>`（隔离 LOCALAPPDATA + 写者日志/采样）、`target/t11h-tools/`（measure/analyze/churn/sample_pair 脚本）。用户实例与真实缓存目录全程未动；isolated 写者只按 `writer.pid` 精确停止。



## 18. T1.2 扩展名倒排实施与实测（2026-12-01 02:1x–02:4x，工作树未提交）

- 状态：**A 部分（扩展名倒排）已实现并实测，验收目标全部达成**；B 部分（8-bit 字符类位掩码）**未实施**，理由见 18.5。只改 `src/index.rs` + 本文档；未 commit、未改 MCP/GUI/QoS/CLI/Cargo，**缓存格式 v8 / MAGIC 不变**；用户实例与真实缓存目录全程只读（实测用真实缓存的**只读副本**），实机探针全程不写缓存目录。
- 一句话结论：**同一份真实缓存（3,623,633 条目 / 3,019,439 文件），`exts:["rs"]` 查询扫描条目数 3,623,633 → 40,626（−98.9%），热查询 P50 由 22.8–58.6 ms 降到 1.4–19.9 ms（−66%～−94%），倒排首次构建 40–66 ms / 9.4 MB；「走倒排」与「强制全表」的命中集合逐条一致。**

### 18.1 改动（全部在 `src/index.rs`）

1. `Index.ext_index: OnceLock<ExtIndex>`：惰性构建，**只有首次带 exts 的查询**才建（exts 为空连槽都不碰）。`OnceLock` 保证并发首查只构建一次（后到线程阻塞在同一把初始化锁上）。
2. 倒排结构 `ExtIndex { map: HashMap<u64 /*FNV-1a(小写 ext)*/, Vec<u32> /*条目下标升序*/>, partial, postings, build_us }`：只收**文件**条目，目录不进倒排（目录本来就不参与 exts 语义）。用哈希做键而不是 `String`：碰撞只会多给候选——命中判定里仍按 `ext_matches` 复核，所以多给安全；而「同一个 ext 必然同一哈希」保证不会漏。`ext_of_name` 与 `ext_matches` 共用同一处「什么算扩展名」判断，两条路径同源。
3. 并行构建：按条目区间切块、每线程建本地 map，归并严格按块序拼接（posting 仍升序）。362 万条单线程一遍约 100 ms（热页），并行后 40–66 ms。
4. 内存上限 24 MB（postings 的 u32 字节数）：超限降级为「只建出现次数 ≥50 的扩展名，按次数降序装到预算内」，`stats.ext_index="partial"`；降级模式下**查不到某个 ext ⇒ 整个查询回退全表扫描**（正确性优先）。非降级模式查不到某 ext = 索引里没有这种文件，候选为空即可。
5. 查询期 `plan_scan()` 产出扫描计划：exts 为空 / 降级回退 ⇒ 沿用 64K 条目区间块；exts 可覆盖 ⇒ 每个根区间与倒排 posting 求交、多 ext 求并集、按 8K 候选切块。worker 把候选块 gather 成临时条目表后，**原有「字面量连续扫描 / 逐条匹配」两条路径一行未改**地复用，`last_scanned` 口径不变（= 实际扫过的候选数）。
6. `candidates()`（内容搜索候选，「整盘 + exts」是最常用路径）同样走倒排。
7. 失效：条目表的结构性改动全部从 `Index::items_mut()` 走，在该处把 `ext_index` 换成新空槽 ⇒ 倒排下标永不指向错误条目（repack 只重排 blob 偏移、不动条目顺序，不需要失效）。
8. `IndexStats` 新增 `ext_index`（`none`/`full`/`partial`）、`ext_index_ms`、`ext_index_postings`，JSON 与逐行输出同步；stats 只报告状态、不触发构建。

### 18.2 单测与构建

新增 **11 条单测 + 1 条 ignored 实机探针**：倒排构建（升序 / 大小写折叠 / 目录不进倒排）、多 ext 并集、目录排除、**倒排候选 vs 强制全表逐条一致**（5 模式 × 5 组 exts × 2 组根）、降级模式回退（未收录 ext ⇒ 全表 Range 任务）、exts 为空不构建（stats=`none`）、并发首建只做一次（8 线程，构建计数 +1）、`items_mut` 后失效并重建、`candidates` 与全表一致、10 万合成条目扫描量对照（15k .rs ⇒ 只扫 15k）、stats 字段与 JSON 输出。
对照开关用**线程局部量**（`#[cfg(test)]`），不会把并行跑的其它用例一起改成全表。

```
cargo test --lib --target-dir F:/projects/rust-seek/target/verify-t12-dev
# test result: ok. 361 passed; 0 failed; 23 ignored
#   361 = 既有 350 + 新增 11；23 ignored = 既有 22 + 新增 1（实机探针）
cargo build --release --bins --target-dir F:/projects/rust-seek/target/verify-t12
# Finished `release` profile [optimized]（只有 1 条既有的 unused_mut 警告）
```

### 18.3 实机实测（真实缓存只读副本，release 档）

夹具：真实 `index-v1.bin` 590,684,768 B（复制到 `target/verify-t12-cache/` 后只读；真实缓存目录未改）；**3,623,633 条目 / 3,019,439 文件 / 604,194 目录**。倒排：6,013 个扩展名 / 2,452,829 postings（占文件 81.2%）/ 9.4 MB / `partial=false`。

| 指标 | 带 `exts:["rs"]` | 全表（同 pattern，强制全表） | 变化 |
|---|---|---|---|
| 扫描条目数（`last_scanned`） | 40,626 | 3,623,633 | **−98.9%**（目标 ≥80%，PASS） |
| 热查询 P50（pattern `main`，release，3 轮） | 1.4 / 1.7 / 19.9 ms | 22.8 / 28.6 / 58.6 ms | **−93.8% / −93.9% / −66.0%**（目标 ≥50%，最差轮也 PASS） |
| 首查（含惰性构建） | 23.1 / 30.8 / 89.0 ms | — | 构建本身 **40.3 / 60.7 / 65.6 ms**（目标 <300 ms，PASS） |
| 命中集合（pattern `main` + exts rs） | 174 条 | 174 条 | **逐条一致**（探针断言） |

- P50 三轮差异来自同机其它 AI 任务的磁盘/CPU 噪声（同一轮「全表」基线也一起涨落），不是 T1.2 路径不稳定；扫描条目数是确定性口径。
- 内存：postings 9.4 MB（u32 × 2.45M）+ 6,013 个 key 的 HashMap 开销 ≈ 10 MB，远低于 24 MB 上限，真实索引不触发降级。

### 18.4 正确性语义（为什么不会假阴性）

- 倒排只做**预过滤**：候选仍走原来的 `match_item_with` / `scan_literal_chunk`，其中 `ext_matches` 复核保留 ⇒ 多给候选安全、少给候选才致命；后者由「同一 ext 必然同哈希」+「降级模式下查不到就整查询回退全表」两条保证。
- 目录条目从来不在带 exts 的结果里，倒排也不收目录 ⇒ 结果集不变；exts 为空时行为与 T1.2 之前一致（不构建倒排、切块规则相同）。
- 只读读者（v8 mmap 零拷贝）路径同样适用：倒排建在 `&Index` 上，不需要 owned 转换；delta 覆盖层语义不变（base 候选仍经 `apply_overlay_to_query` 删墓碑/覆盖元数据，overlay 新增项仍走原 exts 过滤）。

### 18.5 未做 / 未测（不粉饰）

- **B（8-bit 字符类位掩码）未实施**：A 落地后带 exts 的候选只剩全表的 1.3%（40,626 / 3,623,633），位掩码只能在这 1.3% 里再省一次「首字符类判断」，收益上限很小；且它要额外维护 362 万字节的独立掩码并改匹配层。按任务约定「仅在探针证明 ≥30% 收益时才保留」，**未做专门探针就不引入代码**（不留无收益代码）。
- **冷页缓存下的构建成本未单独复测**：首轮（冷页、单线程构建）实测构建 512 ms，其中绝大部分是首次 mmap 触页（590 MB blob 的页错误；任何一次全表扫描同样要付这笔钱）。并行化后热页构建 40–66 ms；本机无法在不扰动用户环境的前提下可靠清空 standby list（试过 8.5 GB 写读，未能有效驱逐该 590 MB 文件），因此**并行版的冷态数字未取得**。
- 实机探针只覆盖 `exts:["rs"]` + 单一 pattern；多 ext / 多根组合的正确性由合成夹具 50 组对照覆盖（18.2），未在真实索引上做多组合扫荡。

### 18.6 复现命令

```
# 单测（开发档）
cargo test --lib --target-dir F:/projects/rust-seek/target/verify-t12-dev
# release 构建
cargo build --release --bins --target-dir F:/projects/rust-seek/target/verify-t12
# 实机探针：先把真实缓存只读复制到 target（真实缓存目录保持只读）
Copy-Item "$env:LOCALAPPDATA/rust-seek/index-v1.bin" target/verify-t12-cache/index-v1.bin
$env:RUST_SEEK_T12_CACHE='F:/projects/rust-seek/target/verify-t12-cache/index-v1.bin'
cargo test --release --lib --target-dir F:/projects/rust-seek/target/verify-t12 live_t12_ext_index_real_cache -- --ignored --nocapture
# -> ext index build: 40.3 ms, 6013 exts, 2452829 postings, 9.4 MB, partial=false
# -> first exts query (incl. lazy build): 23.108ms, hits=174
# -> scanned: with-exts=40626 full=3623633 (drop 98.9%)
# -> P50: with-exts=1.4 ms full=22.8 ms (drop 93.8%)
```

产物：`target/verify-t12*`（构建目录）、`target/verify-t12-cache/index-v1.bin`（真实缓存只读副本）。用户实例与真实缓存目录全程未动。
