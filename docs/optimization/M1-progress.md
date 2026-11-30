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

## 写者常驻开销（Lead 实测，2026-11-30 10:34）

- 已部署 v5.13.0 GUI：30 s 内 37.55 s CPU = **125% 单核**，WS 575–624 MB；缓存每 ~2 min 整份重写 460 MB（3.8 MB/s）；journal 2 min 涨到 666 KB；refresh-stamp 未动（非全盘巡）。
- 归因（待 M1.4 stats 证实）：高频增量刷新（每 30 s 一轮，脏目录多时重枚举子树 + O(N) 重建 items）+ 每 120 s 整份缓存发布。
- 因此 M1 的实际对手不止「刷新延迟」，还有「常驻 CPU 与写盘」。T1.1a（发布增量段）从 P1 升为 P0；T1.4 的 stats 必须能分别量化刷新/发布/巡盘三类开销。
- 新验收（写入 acceptance.md）：无新增文件时写者 CPU ≤ 2%；活跃使用时 publish_bytes ≤ 5 MB/min。

## 下一步（按风险从低到高）

1. ✅ T1.4 stats（已提交 7c9f90a）
2. ✅ T1.5 600 万合成基准（查询侧门槛 PASS）
3. T1.3 盘根对账（两处 `NEED_FULL_SCAN` 同改）
4. T1.1a 发布增量段（写盘放大，P0）→ T1.1b Delta 刷新（刷新 P95 ≤ 15 ms）→ T1.1c compaction + v8 兼容
5. T1.2 扩展名倒排（查询已达标，降为 P1）
6. M2 前置：写者常驻 CPU 归因（当前 110–125% 单核，主线程隐藏态自旋 97.5% 归 M4 T4.1）
