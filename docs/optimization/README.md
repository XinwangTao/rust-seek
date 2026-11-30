# rust-seek 优化路线图（M1–M4）

> 状态：**规划定稿，M1 待实施**。基线数据见 [baseline.md](./baseline.md)，验收规范见 [acceptance.md](./acceptance.md)。
> 目标版本：v5.14.0 → v6.x。所有指标以 `scripts/acceptance/` 的机测结果为准，不接受自述。

## 1. 北极星指标

| 维度 | 指标 | 阈值 | 机测方式 |
|---|---|---|---|
| 搜索性能 | 整机文件名热查询 P95（**≥600 万条目合成索引**；真实 288 万索引仅作护栏） | ≤ 30 ms | `bench_scale.ps1`（6,000,000 条合成，见 scale-bench.md）；`bench_mcp.ps1`（真实索引护栏） |
| 搜索性能 | 零命中查询 P95（全表扫描最坏情况） | ≤ 30 ms | 同上 |
| 搜索性能 | 冷启动索引 mmap 载入 | ≤ 50 ms | `index_stats.load_ms`（M1 新增） |
| 搜索性能 | 单目录增量刷新 | ≤ 15 ms | `index_stats.last_refresh_ms` |
| 系统干扰 | 后台维护期自身 CPU 占用 | ≤ 2%（高负载时 0%） | `index_stats.qos_*` + 进程采样 |
| 系统干扰 | 并发编译/拷贝时前台耗时增幅 | ≤ 3% | M2 对照实验 |
| 写盘 | 增量发布写盘 | 变更 1000 次 ≤ 20 MB | 进程 I/O 计数（M1.4） |
| 内存 | 增量层 + 扩展名表额外 RSS | ≤ +80 MB | WS 采样 |
| AI 友好 | compact 输出字节数 | 较默认 −45% | M3 单测/脚本 |
| 用户体验 | UI 单帧耗时 | ≤ 16 ms | 帧计时埋点（M4） |

## 2. 里程碑与依赖

| 里程碑 | 主题 | 关键交付 | 依赖 | 文档 |
|---|---|---|---|---|
| M1 | 索引与查询性能 | Delta/墓碑层、扩展名倒排、盘根非递归对账、stats 端点、字面量 SIMD 快路径 | 基线 | [M1-index-performance.md](./M1-index-performance.md) |
| M2 | 闭环自适应 QoS | 系统遥测采样器、四档状态机、分块平滑发布、内存自适应回收 | M1.4 stats | [M2-adaptive-qos.md](./M2-adaptive-qos.md) |
| M3 | AI 友好（MCP/CLI） | compact/token 预算、相关性排序、index_stats/read_snippet/recent_modified、结构化错误、一键接入 | M1.4、M1.1 | [M3-ai-native.md](./M3-ai-native.md) |
| M4 | 用户友好（GUI） | 预览抽屉、Frecency、拼音/路径容错、动作面板、状态胶囊 + 三档预设、首启引导 | M2 档位、M3 stats | [M4-ux.md](./M4-ux.md) |

推进规则：**一次只推进一个里程碑的一个切片（≤3 个任务）**；每片完成后跑 `verify.ps1` + `cargo test` + 结果一致性检查，全绿才进入下一片。任何指标回退 >10% 视为失败，回滚该切片。

## 3. 迭代闭环（Playbook）

1. **定基线**：`scripts/acceptance/bench_mcp.ps1` + `bench_cli.ps1`，产物存 `target/acceptance/<日期>/`。
2. **写验收**：先在 `docs/optimization/acceptance.md` 登记本切片 AC（可机测、有阈值、有命令）。
3. **实施**：按任务卡改代码；新增行为必须有单测；不改变 CLI/MCP/GUI 三条路径的结果口径。
4. **自测**：`cargo test --lib`、`cargo clippy -- -D warnings`（存量告警单列白名单）、`verify.ps1`。
5. **对照**：新旧二进制同机同缓存 A/B（旧二进制留档在 `target/acceptance/bin/`）。
6. **一致性**：索引路径 vs 全盘遍历路径，在 `tests/fixtures/` 合成树（≥5000 文件）上比对结果集，必须完全一致（0 假阴性）。
7. **留痕**：更新 `baseline.md` 的实测列、Obsidian `02_项目文档/rust-seek/` 当日归档、CHANGELOG。
8. **回滚点**：每片一个 commit；破坏性缓存格式变更必须升 `MAGIC` 并保留旧格式只读兼容。

## 4. 工程约束（硬）

- **唯一写者**：GUI 为写者、MCP/CLI 只读（`RUST_SEEK_READONLY=1` 强制）；不得破坏 `lease.rs` 的 `heavy-io`/`publish` 租约语义。
- **缓存格式**：任何 `Item`/`DirRec`/`MAGIC` 变更必须同步 `ITEM_BYTES`/`DIR_BYTES` 编译期断言与单测。
- **降级安全**：任何新索引结构不可用（版本不符、解析失败、内存不足）都必须回退全盘遍历，禁止假阴性。
- **零后台写盘**：只读进程不得写缓存目录（`reader_mode()` 不变量）。
- **结果一致性**：GUI / MCP / CLI 共用 `searcher`/`index::query*`，新增匹配语义只允许一处实现。

## 5. 当前状态（2026-11-30）

- 工作树 v5.14.0 未提交（lib 拆分 + `seek.exe` CLI + `RUST_SEEK_READONLY`），`cargo test --lib` 76 passed / 14 ignored。
- 运行中 GUI 为已部署 v5.13.0 构建（`F:\整理\03-Rust项目\rust-seek`），索引缓存约 457 MB（`index-v1.bin`）。
- 基线实测（2026-11-30，Lead 复跑）：288 万条目下 hit P95 13.36 ms / zero P95 8.94 ms（已过 30 ms，需在 ≥600 万合成口径复验）；首次 search 104 ms（代理，含启动）；CLI 冷启 163 ms。详见 [baseline.md](./baseline.md)。
- M1 首批任务：T1.4（stats 端点）→ T1.3（盘根对账）→ T1.5（≥600 万合成基准）→ T1.2（扩展名倒排）→ T1.1a/b/c（发布增量段 / Delta 刷新 / compaction）。
