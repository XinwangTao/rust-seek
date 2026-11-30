# M3 · AI 友好（MCP / CLI）升级方案

> 验收门槛：compact 输出较默认 −45% 且路径可无损还原；6 个工具 schema 100% 通过、异常输入返回标准错误且进程不崩；`max_output_chars` 硬截断 + `next_cursor` 续查可用；只读工具零写盘。
> 依赖：M1.4 `index::stats()`（M3.4 字段来源；未落地时按 §2.6 降级）；M1.1 Delta（stats 的 delta 字段可选）。基线 [baseline.md](./baseline.md)，通用验收规范 [acceptance.md](./acceptance.md)。
> 状态（2026-11-30）：M1/M2 未实施。本方案的 T3.1–T3.3、T3.5–T3.8 不依赖 M1.4，可立即开工；T3.4 以「字段存在则透出、缺失则省略」口径先行。

## 1. 现状与证据

### 1.1 服务端骨架与工具面（`src/mcp.rs`）

- stdio + 行分隔 JSON-RPC 2.0，`PROTOCOL_VERSION = "2025-06-18"`（mcp.rs:29）；`run()`（mcp.rs:34）逐行读、按字节再 lossy 解码（非 UTF-8 不自杀），支持批量请求；`handle_one()`（mcp.rs:84）只认 `initialize` / `ping` / `tools/list` / `tools/call`：未知方法 −32601、解析失败 −32700（mcp.rs:54-65、98）、未知工具 −32602（mcp.rs:203）。
- `tools/list` 现有 3 个工具（mcp.rs:122-191）：`search_files`、`search_text`、`list_drives`。**实测响应 7515 B**（release 构建 2026-11-25，同 `tools/mcp-query.ps1` 链路）：description 1851 + 966 + 83 B，inputSchema 2568 + 1831 + 33 B。会话开始时即固定消耗。
- `search_files`（mcp.rs:311）参数面：`pattern`（必填）、`regex`=true、`syntax`、`case_sensitive`、`roots`、`exts`、`max_results`=100（1–2000）、`include_hidden`、`prune_system`=true、`budget_ms`=10000（≤600000，0=不限）、`skip_dirs`、`refresh_index`、`use_index`、`fresh`。
- `search_files` 返回（索引路径 mcp.rs:226-273 / 遍历路径 mcp.rs:622-653）：`pattern, roots, source, journal_overlay, index_entries, index_age_ms, index_state, index_complete, index_stale, index_maybe_stale, index_built_at, index_incomplete_dirs, elapsed_ms, truncated, timed_out, count, files[{path,size,is_dir,modified}]`；遍历/合并路径另有 `scanned, unreadable_roots, seeded_from_index`。`modified` 是本地时区格式化字符串（`YYYY-MM-DD HH:MM`，mcp.rs:1080-1083）。
- `search_text`（mcp.rs:656）参数面：`pattern`（必填）、`case_sensitive`、`roots`、`exts`、`max_files`=50（1–500）、`max_matches_per_file`=5、`max_file_size_mb`=10、`include_hidden`、`prune_system`、`budget_ms`、`skip_dirs`、`use_index`、`fresh`；返回 `files[{path, match_count, matches[{line,text}]}]`，另有 `index_fallback, recent_only, unreadable_roots`（mcp.rs:734-858）。
- `list_drives`（mcp.rs:215）：`{"drives":[{"root":"C:/","kind":"fixed"}]}`。
- 工具错误只包成 `{"content":[{"type":"text","text":"error: <msg>"}],"isError":true}`（mcp.rs:206-212）；参数缺失、正则非法、根不存在都只有一句英文/中文混合 message（mcp.rs:312、994-1026、1031-1038），没有 `error_code`/提示/建议。
- 结果排序：索引、遍历、内容三条路径统一 `sort_by(path)`（mcp.rs:250-251、618、724、830），无相关度、无置顶/近期权重。
- 预算与截断：`budget_ms` 只截遍历墙钟（整盘兜底自动放宽到 60s、零命中过期兜底 20s，mcp.rs:527-535、780-784）；`truncated` 是布尔，没有续查游标——被截断后只能「加大 max_results/预算重跑」。
- **实测体量**：17 条 `search_files` 命中（`roots:["F:/projects/rust-seek/src"]`，pattern `\.rs$`）→ payload 2011 B，其中 `files` 1767 B（88%），单条约 104 B。默认 `max_results=100` 时纯元数据即 10–12 KB，加上 7.5 KB `tools/list`，一次会话的固定 token 成本已经可观。

### 1.2 CLI 面（`src/cli.rs`）

- 入口 `run_if_requested()`（cli.rs:89）：识别到 CLI 意图后先置 `RUST_SEEK_READONLY=1`、接管父控制台（cli.rs:328-378），再走 `run()`（cli.rs:113）。
- 参数面：`--search/--grep/--drives/--help/--version`、`--syntax/--literal/--case/--roots/--machine/--exts/--max/--budget/--fresh/--use-index/--hidden/--no-prune/--json/--count`（cli.rs:16-52、237-312）。
- 输出：plain 一行一路径（状态提示走 stderr）、`--json` 打印完整 MCP payload、`--count` 只打印数量（cli.rs:189-235）；退出码 0 有结果 / 1 无结果 / 2 用法或错误。
- 与 MCP 共用 `mcp::cli_search_files / cli_search_text / cli_list_drives`（mcp.rs:1131-1141），参数名映射在 cli.rs:150-171。**结论：输出契约只要在 mcp.rs 收敛一处，CLI 即同步获得**；CLI 侧只需补参数与 install 子命令。

### 1.3 已可用于 Agent 判读的字段（新增字段必须与它们同构，不另造口径）

| 字段 | 含义 | 出处 |
|---|---|---|
| `source` | `index` / `index+journal` / `index+walk` / `walk` | 两个搜索工具 |
| `index_state` | `idle` / `building` / `ready` | mcp.rs:260、626 |
| `index_complete` | 索引是否在条目上限处被截断 | mcp.rs:261、648 |
| `index_stale` / `index_maybe_stale` | 零命中兜底 / 快照可能旧 | mcp.rs:262-263、743 |
| `index_age_ms` / `index_built_at` / `index_entries` | 快照年龄、建立时刻、条目数 | mcp.rs:258-264 |
| `index_incomplete_dirs` | 有目录读不到（结果可能滞后） | mcp.rs:265 |
| `timed_out` / `truncated` / `scanned` / `elapsed_ms` | 预算是否耗尽、是否截断 | 两个搜索工具 |
| `unreadable_roots` | 存在但读不了的根（权限/掉盘） | mcp.rs:632、856 |
| `journal_overlay` / `seeded_from_index` / `index_fallback` / `recent_only` | 兜底路径来源 | mcp.rs:257、651、843-844 |

### 1.4 缺口（每条对应 §3 的任务）

| # | 缺口 | 证据 | 任务 |
|---|---|---|---|
| G1 | 无 token 预算 | 默认 100 条 ≈ 10–12 KB；`max_results` 只管条数，不管字节 | T3.2 |
| G2 | 无紧凑输出 | `files` 每条重复 4 字段 + 完整 path 前缀，占 payload 88% | T3.1 |
| G3 | 无相关性排序 | 三条路径都按 path 字典序 | T3.3 |
| G4 | 无健康自检 | 索引状态只能从每次搜索响应侧推；无 `index_stats` | T3.4 |
| G5 | 无上下文切片 | `search_text` 只回命中行；无「按行读文件片段」工具 | T3.5（+T3.6） |
| G6 | 错误非结构化 | 只有 `error: text` + `isError`，无 code/hint/suggestion | T3.7 |
| G7 | 接入要手写配置 | README:132-149 手贴 JSON；无 `--install-mcp` | T3.8 |
| G8 | 无分页续查 | `truncated` 为布尔，截断即丢剩余结果 | T3.2 |

## 2. 设计

### 2.0 输出契约 v2（schema 版本化）

- 每个工具结果顶层增加 `schema_version: 2`；`initialize` 的 `capabilities` 保持 `{"tools":{}}`、`protocolVersion` 不变；`serverInfo` 增加 `rust_seek_schema: 2`。旧客户端忽略未知字段即可。
- 所有新参数可选：`output: "compact" | "full"`（默认 `compact`，`full` 复现 v5.14 结构）、`max_output_chars`、`cursor`、`rank: "relevance" | "path" | "recent"`（默认 `relevance`，`path` 复现旧顺序）。默认形态切换随 `schema_version:2` 声明；`output:"full"` + `rank:"path"` 是 T3.1 验收里的**逐字节兼容逃生口**。
- 兼容性口径：结果**集合**永不改变（只改顺序与编码）；`truncated`、`timed_out`、`index_*` 语义不变；不新增 `capabilities` 能力声明（避免客户端能力协商失败）。

### 2.1 compact 输出（T3.1）

按父目录分组、目录前缀只出现一次；文件名用短元组数组。`search_files`：

```json
{
  "schema_version": 2, "mode": "compact", "pattern": "cargo", "source": "index",
  "index": {"state":"ready","entries":6200000,"age_ms":12000,"complete":true,
            "stale":false,"maybe_stale":false,"incomplete_dirs":false},
  "dirs": [
    {"path":"F:/projects/rust-seek", "files":[["Cargo.toml",1138,1764408000,"f"],
                                              ["Cargo.lock",136609,1764408000,"f"]]},
    {"path":"F:/projects/rust-seek/src", "files":[["app.rs",119011,1764504000,"f"],
                                                   ["bin",0,1764504000,"d"]]}
  ],
  "count": 4, "truncated": false, "next_cursor": null,
  "max_output_chars": 12000, "elapsed_ms": 2
}
```

- 元组定义：`[name, size, mtime_unix_sec, kind]`，`kind` ∈ `"f" | "d"`；`mtime` 为 0 表示未知。**无损规则**：`dir.path + "/" + name` 还原完整路径；size/kind/mtime 与 full 模式逐项相等（mtime 精度到秒，full 的本地格式化字符串可由此还原）。
- `search_text` 的 compact：`files` 元组为 `[name, size, mtime_unix_sec, match_count, [[line, text], ...]]`，`line` 为 1-based 行号；`matches` 长度不超过 `max_matches_per_file`。
- 字节目标：同目录 100 条典型用例 full ≈ 10.4 KB、compact ≈ 3.0 KB（−71%）；多目录 15×7 用例 ≈ −55%。验收取保守下限 **−45%**，用三组固定 fixture 断言 `len(compact) ≤ 0.55 × len(full)`。
- 不改变结果集：单测对同一索引快照，展开 compact 后与 full 的 `(path,size,is_dir,mtime)` 多重集完全相等（含目录、隐藏项、截断页）。

### 2.2 max_output_chars 硬约束 + next_cursor（T3.2）

- `max_output_chars`：整数，作用于工具文本结果的 UTF-8 字节数。默认 `search_files=12000`、`search_text=20000`，上限 200000，`0` 表示不限（仅调试用）。
- 截断策略：**按条目边界裁**（完整文件/完整 dir 分组），绝不切断 UTF-8 字符或 JSON；被裁后必带 `truncated:true`、`truncate_reason:"max_output_chars"`（另有 `max_results` / `timed_out` / `budget`）与 `next_cursor`。若头部自身超过上限（<512 B 的极端情况）→ 结构化错误 `E_OUTPUT_TOO_SMALL`。
- `next_cursor` 为无状态自包含 token：`base64url(JSON{v:1, tool, offset, n_total_hint, params_fp, issued_unix})`；`params_fp` = 规范化参数（pattern/roots/exts/rank/case/syntax/include_hidden/prune_system/skip_dirs）的 SHA-256 前 8 字节 hex。服务端不存分页状态。
- 续查：同一工具传 `cursor` 时忽略其余查询参数（以 token 内为准），从 `offset` 继续输出；相同参数 + 相同索引快照下结果**确定性**，因此不重不漏。fingerprint 不符或 token 超过 300 s → `E_CURSOR_EXPIRED`（hint：重新执行原查询）；索引在两次调用间刷新导致条目变化时，允许少量新增/消失，响应带 `cursor_snapshot_changed:true` 如实说明。
- 硬保证：成功响应文本长度 ≤ `max_output_chars`（错误响应 ≤ 1 KB），由 `render_result_bytes()` 单点断言，单测直接断言字节数。

### 2.3 相关性排序（T3.3）

评分函数 `score(hit) = 名称质量 + 路径位置 + 时近性 + 惩罚`，全确定、无随机：

| 项 | 规则 | 分值 |
|---|---|---|
| 精确名 | 文件名（不含扩展名与全名各算）case-insensitive 全等 | +1000 |
| 前缀 | 文件名以 pattern 字面量开头 | +700 |
| 子串 | 文件名包含 | +500 |
| 词边界 | 命中落在 `[-_. ]` 边界后 | +100 |
| 短名 | 文件名 ≤ 32 字符 | +50 |
| 深度惩罚 | 每多一层 −20（最多 −100） | − |
| 构建目录惩罚 | 路径含 `target/node_modules/.git/dist/build/out`（仅显式 `skip_dirs` 放行时可能出现） | −300 |
| 目录惩罚 | `is_dir` 且同分 | −50 |
| 时近性 | mtime ≤1d +120 / ≤7d +80 / ≤30d +40 | + |
| 时间排序 | `rank:"recent"`：纯 mtime 降序，无匹配分 | — |

- 同分 tie-break 一律 path 升序（确定性可复现）；`rank:"path"` 复现 v5.14 的 `sort_by(path)`。
- 范围差异如实标注：索引路径可对全表排序（全局最优）；`walk` 路径仍在 `max_results` 处 `Step::Quit`（mcp.rs:612-614），是「已收集集合内」排序。响应 `rank_scope:"global"|"page"` 标注；文档明确整盘搜索应优先索引路径（`source:"index*"`）。
- `syntax=true` 时用解析后的字面量项做名称质量分（无字面量则按 0 分 + 深度/时近性）。

### 2.4 新增工具（T3.4 / T3.5 / T3.6）

**`index_stats`**（空参数，只读）：返回 `schema_version, state(idle/building/ready), mode(writer|reader), reader_mode, entries, dirs, cache_bytes, built_unix, built_at, age_ms, incomplete_dirs, qos_level, delta_len, tombstone_len, load_ms, last_refresh_us, publish_count, publish_bytes`。前 8 个字段用现有 API 立即实现（`index::status/built_unix/current_age_secs/incomplete_dirs/reader_mode`，index.rs:1019/1406/1398/1412/1101）；其余字段随 M1.4 `index::stats()` 到位后填充，未实现字段**省略而非填 0**，避免 Agent 误判。

**`read_snippet`**（读文件片段）：参数 `path`（必填）、`start_line`（1-based，默认 1）、`max_lines`（默认 60，≤400）、`max_chars`（默认 8000，≤64000）、`with_line_numbers`（默认 true）。返回 `{path, encoding, start_line, end_line, lines:[{n,text}], truncated, binary:false}`；`encoding` ∈ `utf-8|utf-16le|utf-16be|gbk|windows-1252`（复用 searcher.rs 现有 sniff/decode 逻辑，searcher.rs:223-289）。错误：`E_FILE_NOT_FOUND/E_IS_DIRECTORY/E_FILE_TOO_LARGE(>10MB)/E_BINARY_FILE/E_NOT_UTF8`。只读，不落盘。

**`recent_modified_files`**（近期改动）：参数 `roots`、`exts`、`since_unix`（默认 now−7d）、`max_results`（默认 50，≤500）、`include_dirs`（默认 false）。实现：索引就绪时新增 `index::recent(roots, exts, since_unix, max) -> Vec<Hit>`（对 items 的 mtime 做 top-K 堆选，O(N) 但零分配于每项），否则走 `walk_roots` + 有界堆；返回结构与 `search_files` 的 compact/full 同构，并带 `index_*` 字段。mtime 全在索引里（`Item.mtime`，index.rs:171-179），无需额外 stat。

### 2.5 结构化错误（T3.7）

工具级失败统一为文本 JSON + `isError:true`：

```json
{"schema_version":2,"error":{"error_code":"E_INVALID_REGEX","message":"regex parse error: ...",
 "hint":"pattern 默认按正则解释","suggestion":"传 regex:false 或 --literal，或转义特殊字符","retryable":false}}
```

- `error_code` 封闭枚举：`E_MISSING_ARGUMENT, E_INVALID_ARGUMENT, E_INVALID_REGEX, E_EMPTY_QUERY, E_NO_ROOTS, E_ROOT_NOT_FOUND, E_CURSOR_EXPIRED, E_OUTPUT_TOO_SMALL, E_FILE_NOT_FOUND, E_IS_DIRECTORY, E_FILE_TOO_LARGE, E_BINARY_FILE, E_ENCODING_UNSUPPORTED, E_INDEX_UNAVAILABLE, E_INTERNAL`。
- 协议层保持标准 JSON-RPC：parse error −32700、unknown method −32601、unknown tool −32602、invalid params −32602。工具内部错误**不再**返回 JSON-RPC error（避免客户端把可恢复错误当协议故障）。
- 全部工具处理体包 `std::panic::catch_unwind`（`AssertUnwindSafe`），panic → `E_INTERNAL`，进程继续服务（随后 `ping` 必须回 `{}`）。
- 成功响应附 `warnings:[{code,hint}]`（如 `W_INDEX_STALE`、`W_TIMED_OUT`、`W_UNREADABLE_ROOTS`、`W_CURSOR_SNAPSHOT_CHANGED`），不改变 `index_*` 原字段。

### 2.6 `--install-mcp` 一键接入（T3.8）

- 新增 CLI 模式 `--install-mcp`：`seek --install-mcp --client claude|cursor|cline [--exe <path>] [--dry-run] [--yes] [--force]`。
- **目标必须指向 `rust-seek.exe`**（`--mcp` 分支在 main.rs:16；`seek.exe` 是 CLI 程序，不能当 MCP server）。`--exe` 缺省取 `current_exe()` 同目录的 `rust-seek.exe`；不存在则 `E_EXE_NOT_FOUND` 且打印应填路径。
- 客户端配置位置（先校验父目录存在，否则 `E_CLIENT_NOT_FOUND` 并只打印配置片段）：

| client | 文件 | 顶层键 |
|---|---|---|
| claude（Desktop） | `%APPDATA%\Claude\claude_desktop_config.json` | `mcpServers` |
| claude-code | 若 PATH 有 `claude` 则执行 `claude mcp add rust-seek -- "<exe>" --mcp`；否则 `%USERPROFILE%\.claude.json` | `mcpServers` |
| cursor | `%USERPROFILE%\.cursor\mcp.json` | `mcpServers` |
| cline | `%APPDATA%\Code\User\globalStorage\saoudrizwan.claude-dev\settings\cline_mcp_settings.json` | `mcpServers` |

- 步骤：读现有 JSON（解析失败 → 报错不覆盖）→ 合并 `mcpServers["rust-seek"] = {command, args:["--mcp"], env:{}}`（保留其他 server）→ 内容无变化则输出 `already configured` 并退出 0（幂等）→ 有变化先备份 `<file>.bak.<unix>` 再临时文件 + rename 原子写。`--dry-run` 只打印目标路径与最终 JSON 片段，0 写盘。
- 不做隐蔽系统改动：不写注册表、不改 PATH、不重启客户端；`--yes` 仅跳过「是否确认」提示（非交互模式下默认 `--dry-run`）。

### 2.7 工具清单（M3 完成后共 6 个）

| 工具 | 只读 | 新增参数 | 返回增量 |
|---|---|---|---|
| `search_files` | 是 | `output, max_output_chars, cursor, rank` | `schema_version, mode, dirs(compact), next_cursor, truncate_reason, rank_scope, warnings` |
| `search_text` | 是 | 同上 | 同上（元组含 matches） |
| `list_drives` | 是 | — | `schema_version` |
| `index_stats` | 是 | — | 索引/健康快照 |
| `read_snippet` | 是 | — | 行区间 + 编码 |
| `recent_modified_files` | 是 | — | 近期文件列表 |

## 3. 任务卡

| ID | 任务 | 文件（函数） | 依赖 | 优先级 |
|---|---|---|---|---|
| T3.1 | 输出契约 v2 + compact 分组 | mcp.rs（`files_index_result`/遍历结果构造 → 统一 `render_result`）；新增 `src/mcp_output.rs` | 无 | P0 |
| T3.2 | `max_output_chars` + `next_cursor` | mcp_output.rs（`truncate_to_budget`/`encode_cursor`/`decode_cursor`）；mcp.rs 参数解析 | T3.1 | P0 |
| T3.3 | 相关性排序 | mcp_output.rs 或 `src/rank.rs`（`score_hit`）；mcp.rs 三条排序点 | 无 | P0 |
| T3.4 | `index_stats` 工具 | mcp.rs（tool_defs/call_tool）；M1.4 `index::stats()` | 字段降级可先做 | P1 |
| T3.5 | `read_snippet` 工具 | mcp.rs + searcher.rs（`read_lines_range`） | 无 | P1 |
| T3.6 | `recent_modified_files` | mcp.rs + index.rs（`recent`） | 无 | P1 |
| T3.7 | 结构化错误 + 诊断 + panic 兜底 | mcp.rs（`call_tool` 错误路径、参数解析）；新增 `ToolError` | T3.1 | P0 |
| T3.8 | `--install-mcp` + CLI 参数对齐 | cli.rs（`parse_args`/`run`）；新增 `src/mcp_install.rs` | T3.1 | P1 |

### T3.1 输出契约 v2 + compact

- 改动：把 mcp.rs 里两处结果拼装（`files_index_result` mcp.rs:226、遍历分支 mcp.rs:622-653、`run_search_text` 的 mcp.rs:734-858）收敛到 `mcp_output::render_files_result()` 一个函数；`output:"full"` 分支必须与 v5.14 字段/顺序**逐字节一致**（除新增 `schema_version`）。
- 验收：① 三组 fixture（同目录 100 条 / 15 目录×7 条 / 深路径 50 条）下 `bytes(compact) ≤ 0.55 × bytes(full)`；② 展开 compact 后的 `(path,size,is_dir,mtime)` 多重集 == full；③ `output:"full"` 旧 payload 回归测试（保存 v5.14 样本作 golden）。
- 验证命令：`cargo test --lib mcp_output`；`cargo test --lib mcp::`。
- 风险/回滚：LLM 客户端可能按旧结构解析 → 保留 `output:"full"` 一整个版本并在 README 写明；回滚删除 `output` 分支即可回到旧渲染（单 commit 可逆）。

### T3.2 max_output_chars + next_cursor

- 改动：`mcp_output::truncate_to_budget(bytes, cap) -> (bytes, next_cursor, truncate_reason)`，只按完整条目/分组裁；`encode_cursor/decode_cursor` 用 `base64url` + serde_json（不引新依赖：手写 base64 或复用现有编码；若引依赖需在 Cargo.toml 单列评审）。
- 验收：① 对 5000 文件 fixture 用 `max_output_chars ∈ {512, 2048, 12000}`，响应字节 ≤ cap 且 JSON 可解析；② 带 `next_cursor` 连续取页，拼接后的路径集合 == 一次性大预算结果（无重复、无遗漏）；③ 篡改 fingerprint / 超 300 s 的 token → `E_CURSOR_EXPIRED`；④ `truncated:true` 必带 `next_cursor`（除非 `max_results` 截断）。
- 验证命令：`cargo test --lib mcp_output::cursor`；`powershell -NoProfile -ExecutionPolicy Bypass -File tools/mcp-smoke.ps1`（仍须 PASS，脚本追加 cursor 断言）。
- 风险/回滚：分页期间索引刷新导致条目漂移 → 用 `cursor_snapshot_changed` 标注，不承诺强一致；回滚：`max_output_chars=0` 且忽略 cursor 参数即回旧行为。

### T3.3 相关性排序

- 改动：新增纯函数 `score_hit(name, path, is_dir, mtime_unix, pattern_literal, now) -> i32`（无 I/O、可注入 `now`）；mcp.rs 三处 `sort_by(path)` 改为 `sort_by(rank)`，tie-break path。
- 验收：① 用例：精确名 `Cargo.toml` 排在 `target/debug/.../Cargo.toml` 前；`rank:"path"` 与 v5.14 输出顺序逐字节一致；② 同一输入重复 10 次顺序稳定；③ `rank:"recent"` 严格 mtime 降序；④ 目录不因同分压过文件；⑤ 单测覆盖空 pattern、CJK、大小写、深层路径。
- 验证命令：`cargo test --lib rank`；`tools/mcp-query.ps1 -Tool search_files -Json '{"pattern":"cargo","roots":["F:/projects"],"max_results":5}'` 人工核对顺序。
- 风险/回滚：Agent 依赖路径稳定顺序做 diff → `rank:"path"` 逃生口；回滚改回 `sort_by(path)`。

### T3.4 index_stats

- 改动：`tool_defs()` 增加第 4 个工具（空 `inputSchema`）；`call_tool` 分支 `index_stats` → `index::stats()`（M1.4）字段过滤 + 现有 API 兜底。**只读**：不调用 `ensure_ready/rebuild/try_load` 以外任何写入路径（`refresh_index:true` 不存在于本工具）。
- 验收：① `tools/list` 含 6 个工具、每个 `inputSchema.type=="object"` 且 `name` 唯一；② 冷进程（无索引）返回 `state:"idle"`、字段可解析；③ writer/reader 两种进程分别断言 `mode`；④ 调 20 次后缓存目录文件哈希不变（零写盘）。
- 验证命令：`cargo test --lib mcp::tool_defs`；`tools/mcp-query.ps1 -Tool index_stats -Json '{}'`。
- 风险/回滚：M1.4 未落地时字段缺失 → 已按「省略不填 0」设计；回滚删除工具需同步 README/验收表。

### T3.5 read_snippet

- 改动：`searcher.rs` 新增 `read_lines_range(path, start_line, max_lines, max_chars) -> Result<LineRange, SnippetError>`（复用 `sniff_utf16/decode/is_binary`，searcher.rs:204-289）；mcp.rs 包工具 + 错误映射。
- 验收：① 行号 1-based 且 `end_line - start_line + 1 ≤ max_lines`；② 字符预算按 UTF-8 边界截断、`truncated:true`；③ 二进制/超大/不存在/目录 → 对应 `error_code`；④ 不写盘（文件 mtime/哈希不变）；⑤ 单测覆盖 UTF-16LE/BE、GBK、空文件、末尾无换行。
- 验证命令：`cargo test --lib searcher::snippet`；`tools/mcp-query.ps1 -Tool read_snippet -Json '{"path":"F:/projects/rust-seek/Cargo.toml","max_lines":10}'`。
- 风险/回滚：读大文件耗时 → 上限 10 MB + 先 1 KB 二进制嗅探；回滚删除工具不影响既有工具。

### T3.6 recent_modified_files

- 改动：`index.rs` 新增 `pub fn recent(roots, exts, since_unix, max, include_dirs) -> Vec<Hit>`（对 `items` 做 `BinaryHeap` top-K，只读）；mcp.rs 工具：索引不可用/超时 → `walk_roots` 兜底并标注 `source:"walk"`。
- 验收：① 返回严格 mtime 降序、`mtime ≥ since_unix`；② `exts`/roots/剪枝口径与 search_files 一致；③ 索引路径结果 == 同参数遍历路径结果（fixture 5000 文件）；④ 只读。
- 验证命令：`cargo test --lib index::recent`；`tools/mcp-query.ps1 -Tool recent_modified_files -Json '{"roots":["F:/projects/rust-seek"],"max_results":10}'`。
- 风险/回滚：索引 mtime 为秒精度 → 文档注明；回滚删除工具。

### T3.7 结构化错误 + panic 兜底

- 改动：`mcp.rs` 新增 `enum ToolError + impl ToolError { code(&self) -> &'static str, hint, suggestion }`；`call_tool` 的 `Err(String)` 路径（mcp.rs:206-212）全部改为 `ToolError`；`handle_one` 的 `tools/call` 分支包 `catch_unwind`。
- 验收：① 输入矩阵 12 条（缺 pattern、非法正则、空 roots、不存在 roots、坏 cursor、负值/超界整数、错误类型参数、未知工具、超长 pattern、非法 UTF-8 字节、超大 max、空 syntax 查询）每条都返回 `isError:true` 且 `error.error_code` 在枚举内；② 每轮之后同一进程 `ping` 返回 `{}`（不崩）；③ 旧客户端只读 `message` 时仍有信息。
- 验证命令：`cargo test --lib mcp::errors`；新增 `tools/mcp-fuzz.ps1`（12 条矩阵，逐条断言，输出 PASS/FAIL JSON）。
- 风险/回滚：客户端可能把 `isError` 当致命错误 → 保持 JSON-RPC result 层不变；回滚只需恢复 `format!("error: {msg}")`。

### T3.8 --install-mcp + CLI 对齐

- 改动：`cli.rs` 新增 `Mode::InstallMcp` 与参数解析；`src/mcp_install.rs` 实现 §2.6 合并/备份/幂等/dry-run；`cli.rs` 增加 `--stats`（转调 index_stats）、`--compact`、`--max-output-chars`、`--cursor`、`--rank`。
- 验收：① `--install-mcp --client cursor --dry-run` 退出 0，stdout 是合法 JSON 片段且含 `"command"`/`"args":["--mcp"]`；② dry-run 后目标文件字节不变；③ 对 fixture 配置（含其他 server）合并后其他键保留、`rust-seek` 键正确；④ 第二次执行输出 `already configured` 且不产生新备份；⑤ 已有文件被修改时生成 `.bak.<unix>`；⑥ 配置解析失败 → 报错且不写。
- 验证命令：`cargo test --lib mcp_install`；`target/debug/seek.exe --install-mcp --client cursor --dry-run`；`target/debug/seek.exe --stats --json`。
- 风险/回滚：客户端配置路径随版本变化 → 父目录不存在时只打印片段、不猜路径；最坏情况用户手工删 `mcpServers.rust-seek` 即可回滚。

## 4. 验收（M3 出口条件）

1. `cargo test --lib` 全绿；新增单测覆盖 compact 无损、字节比、cursor 断点续查、排序确定性、snippet 编码、recent、错误矩阵、install 合并/幂等。
2. 6 个工具 `tools/list` schema 校验 100%：名称唯一、`inputSchema.type=="object"`、必填项存在；`tools/mcp-smoke.ps1` 扩到 6 工具并通过。
3. 异常输入返回标准结构化错误（`error_code` 枚举）且进程不崩：12 条矩阵逐条断言，末条之后 `ping` 成功。
4. `max_output_chars` 硬约束：任意 `cap ∈ {512,2048,12000,200000}` 下响应字节 ≤ cap，且 `next_cursor` 续查拼接结果无重无漏。
5. compact 字节：三组 fixture 均 ≤ 0.55 × full；`output:"full"` 与 v5.14 golden 逐字节一致。
6. 只读工具零写盘：`RUST_SEEK_READONLY=1` 下跑完全部 6 工具，`%LOCALAPPDATA%\rust-seek` 目录文件清单+哈希前后一致；`index_stats.publish_bytes` 不增。
7. `--install-mcp --dry-run` 输出合法配置片段、目标文件零变化；重复执行幂等。
8. README「MCP Server」小节更新：6 工具表、schema v2、compact 示例、安装命令；CLI 帮助（`cli.rs USAGE`，cli.rs:16）同步新参数。

## 5. 不变量与回滚

- **结果口径唯一**：排序/压缩只改编码与顺序，集合必须与遍历路径一致（同 M1 的「结果一致性」红线）。
- **只读**：MCP/CLI 进程不得变成索引写者（`reader_mode()` 不变量，index.rs:1101）；新增工具不得调用 `rebuild / refresh_* / publish_*`。
- **协议稳定**：`capabilities`/方法集不变；新增字段只增不改；错误分层（JSON-RPC vs 工具错误）不得混用。
- 每任务独立 commit；T3.1/T3.2/T3.7 为 P0，T3.3 可与 T3.1 并行；任一指标回退 >10% 即阻塞合并。
