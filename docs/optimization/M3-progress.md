# M3 进度（AI-native 改造）

> 项目 rust-seek · 基线 HEAD 9cd3b5b · 设计 [M3-ai-native.md](./M3-ai-native.md)
> 本文件按任务卡逐节追加；各小节只由对应实施者追加，不覆盖他人小节。

## Lead 复核（2026-11-30 15:3x，release 构建 `target/lead-r3`）

### 已通过
- `cargo test --lib` **169 passed / 0 failed / 15 ignored**。
- 硬上限：`max_output_chars=2000` → 实际 1,873 B（≤ 2000），`truncated=true`、`truncate_reason=max_output_chars`、`next_cursor` 存在。
- 续查：用 `cursor` 续查返回 7 条（首屏 8 条 + 续查 7 条），不重不漏，仍在 2000 B 内。
- 结构化错误：非法正则返回 `{"error":{"code":"E_BAD_PATTERN","error_code":"E_BAD_PATTERN","hint":"pattern 默认按正则解释（regex=true），解析出错位置: (","message":"invalid regex ...","suggestion":"..."}}` + `isError:true`，进程不崩、退出码 0。
- 兼容：`output:"full"` 与旧结构逐字段一致（compact 只改编码与顺序）。

### compact 节省率：**分分布实测，并非所有分布都 ≥45%**

| 查询分布 | 条数 | full | compact | 节省 |
|---|---:|---:|---:|---:|
| `src` 下 `\.rs$`（同目录多文件） | 21 | 2,511 B | 1,184 B | **-52.8%** |
| 项目内 `\.json$` | 8 | 1,390 B | 816 B | **-41.3%** |
| 整机 `Cargo.toml`（100 个不同目录、每目录 1 个） | 100 | 18,981 B | 16,683 B | **-12.1%** |
| 整机 `\.dll$` | 100 | 15,339 B | 6,555 B | **-57.3%** |

结论：compact 的收益取决于「同目录复用」；**最坏情况（100 个互不相同的长目录、每目录 1 个文件）只有 12%**，因为目录路径本身无法省。
→ 验收口径修正为「典型分布（同目录 ≥2 文件或目录有共同前缀）≥45%」，并新增后续任务 **T3.1b：目录路径前缀压缩**（把 `dirs[].path` 改为「父目录索引 + 相对名」或前缀树），把最坏情况也压到 ≥45%。

## T3.1b compact 目录前缀压缩（完成）

**目标**：把 compact 的最坏分布（100 条命中分散在 100 个互不相同的长目录、每目录 1 个文件）从 12.1% 压到 ≥45% 字节节省；`full` 结构不变。

### 编码（schema_version 2 → 3）

- `dirs` 从「平铺 `{path, files}`」改为**共享前缀的扁平目录树**：每个节点是 `[段名, 父下标, files]`。
  - `段名` 只存自己这一段；完整目录 = 从节点沿 `父下标` 向上收集段名、用 `/` 拼接（与 full 的 `path` 口径逐字一致）。
  - `父下标 = -1` 表示根；构造顺序保证 `父下标 < 自身下标`，客户端顺序展开即可（无需递归解析）；`files` 为 `[]` 表示这只是共享前缀的中间节点。
  - 同一目录（即使命中在输入里不相邻，例如 relevance 排序）只建一个节点，命中合并进该节点的 `files`。
  - 去重键是「从根到当前段的完整目录串」：排序后的 path 天然前缀相邻，`C:/Qualcomm/AIStack/QAIRT/[...]`、`.rustup/toolchains/<tc>/lib/rustlib/...` 这类重复前缀只出现一次。
- `schema_version` 3；`output:"full"` 结构与 v5.14/v2 逐字段一致（只有版本号从 2 变 3）。不提供 v2 compact 回退：compact 是 M3 新增能力，v5.14 客户端不存在。
- 工具描述（`search_files` / `search_text` / `recent_modified_files` 的 `output` 参数）与 `initialize.serverInfo.rust_seek_schema` 同步为 3，并写明树形编码与展开规则。

### 无损保证

- 单测断言：展开 `dirs` 树后 `dir + "/" + name` 与 full 的 `(path,size,is_dir,mtime)` 多重集逐条相等（含目录条目、UTF-8 段名、截断页、空结果）。
- 实测（本机真实整机索引，rank=path，max_output_chars=0）：四种分布 full 与 compact 展开后多重集 100% 相等。
- 分页：整机 `Cargo.toml` + `max_output_chars=3000` 逐页续查 4 页（28/31/30/11 条），每页 ≤3,000 B、`schema_version=3`，拼起来 100 条不重不漏 == full。

### 单测（`cargo test --lib --target-dir target/verify-t31b-dev`）

- **303 passed / 0 failed / 16 ignored**；其中 `mcp_output::tests` **24 passed**。本切片新增 8 条、另有 1 条按新契约重写：
  `compact_dir_tree_shares_ancestors`（共享祖先只出现一次 + 父下标链）、`compact_single_dir_is_one_chain_with_one_leaf`、
  `compact_deep_path_segments_roundtrip`、`compact_empty_result_is_empty_dir_tree`、`compact_utf8_segments_roundtrip`、
  `compact_schema_version_is_3_and_full_stays_flat`、`compact_merges_non_adjacent_same_dir_in_preserve_order`、
  `compact_truncated_page_expands_to_lossless_subset`、`compact_is_at_least_45_percent_smaller_one_file_per_long_dir`（最坏分布字节目标回归）。
- 既有断言未放宽：字节预算硬上限、UTF-8 不切断、cursor 不重不漏、full v5.14 形状全部保留（只把版本号断言 2→3）。

### 实测（`target/verify-t31b/release/rust-seek.exe --mcp`，RUST_SEEK_READONLY=1 / RUST_SEEK_NO_UPDATE=1，rank=path，max_output_chars=0）

| 查询分布 | 条数 | full | compact v2 | compact v3 | v3 节省 | v2 节省 |
|---|---:|---:|---:|---:|---:|---:|
| `src` 下 `\.rs$`（同目录多文件） | 25 | 2,966 B | 1,359 B | **1,288 B** | **56.6%** | 54.2% |
| 项目内 `\.json$` | 8 | 1,424 B | 850 B | **874 B** | 38.6% | 40.3% |
| 整机 `Cargo.toml`（100 个不同目录、每目录 1 个） | 100 | 19,047 B | 16,749 B | **7,145 B** | **62.5%** | 12.1% |
| 整机 `\.dll$` | 100 | 15,386 B | 6,599 B | **6,049 B** | **60.7%** | 57.1% |

- **最坏分布 12.1% → 62.5%，超过 ≥45% 目标**：100 个各含 ~106 B 路径的目录被压成 155 个节点（重复前缀只存一次）。
- 项目内 `\.json$` 8 条仍是 38.6%（v2 40.3%）：该分布只有 1 个目录、8 条命中，payload 由固定头部（~500 B）主导，目录编码占比极小；树形为该单目录多付 4 个祖先节点的常数开销（+24 B）。进一步压缩需要动头部/元组编码，不在本切片范围。
- 无共享前缀的深路径分布：树形每段约 5–7 B 结构开销，可能略高于 v2 的斜杠分隔；单测深路径/多目录 fixture 仍 ≤55% full。
- 基线对照：`target/verify-t45/release/rust-seek.exe`（改动前存量构建）同参数产出 v2 compact；full 文本与改动前逐字节一致（整机 Cargo.toml 均为 19,047 B）。

### 产物 / 复现

- 构建：`target/verify-t31b/release/rust-seek.exe`；测量脚本与原始 payload：`target/verify-t31b/measure/`（`measure.ps1`、`pages.ps1`、`summary.json`、`*-v3-*.json`、`pages/`）。
- 改动文件：`src/mcp_output.rs`（树编码 + 测试）、`src/mcp.rs`（工具描述 / serverInfo schema 3 / 测试 helper 与断言）、本文件。

## T3.8 --install-mcp 一键接入（完成）

**目标**：一条命令把 rust-seek 注册进主流 AI 客户端，且幂等、可预演、可回滚。

### 改动
- 新增 src/mcp_install.rs（lib.rs 注册 pub mod mcp_install;）：
  - detect_clients() -> Vec<ClientInfo{name,config_path,exists}>：只读探测四家客户端的固定候选路径（Claude Desktop / Cursor 双候选 / Cline / Windsurf），只做 is_file/is_dir，不创建任何目录。
  - plan(scope, exe)（另有 plan_checked 带回失败原因）：读现有 JSON → 合并 mcpServers["rust-seek"] = {command:<rust-seek.exe 绝对路径>, args:["--mcp"]}，保留其它 server 与顶层键；条目已一致 → Noop（幂等，plan 阶段零写盘）；配置解析失败 / mcpServers 不是对象 / 父目录不存在 → 报错且不产生计划。
  - apply(plans)：Noop 跳过；写前备份 <file>.bak-<unix>（仅原文件存在时），再同目录临时文件 + rename 原子替换；任何一步失败原文件不变。
- src/cli.rs：新增 Mode::InstallMcp 与 seek --install-mcp [--dry-run] [--client all|claude|cursor|cline|windsurf] [--exe <path>] [--json]；默认 all 只处理**已存在配置文件**的客户端（不替用户新建配置/目录）；--client 显式指定时，父目录存在则允许 Create，父目录缺失只报错；真写前先打印将要写入的绝对路径；USAGE 同步。

### 关键决策
- **参数必须是 --mcp**：任务卡原句写 args: []，但与 src/main.rs:16 的实际入口冲突——只有 rust-seek.exe --mcp 进 stdio MCP server，seek.exe 是 CLI 程序；args: [] 会拉起 GUI，接入无效。经 Lead 批准按 §2.6 实现：command = rust-seek.exe 绝对路径，args = ["--mcp"]，--exe 可覆盖（默认取 seek.exe 同目录的 rust-seek.exe）。
- **退出码**：0 = 成功 / 无需变更；2 = 无可用客户端、参数错误、配置解析失败、写入失败。默认 all 且四家都没有配置文件时返回 **2 而不是 0**：这是「没有可接入对象」而非「无需变更」，脚本必须能区分（Lead 已确认此语义）。
- Cursor 双候选按任务卡顺序：%APPDATA%\Cursor\User\mcp.json（§2.6 的 globalStorage/../mcp.json 规范化）优先，其次 %USERPROFILE%\.cursor\mcp.json；已存文件优先，两个都没有时取父目录存在的那个。

### 验收证据（2026-11-30，本机）
- 单测：cargo test --lib --target-dir F:/projects/rust-seek/target/verify-m3d-dev
  → test result: ok. 144 passed; 0 failed; 15 ignored（总计 159，其中新增 mcp_install::tests::* **14 条**：合并保留其它键、幂等第二次 Noop、同名条目更新、before/after、备份文件名、写失败不破坏原文件（含只读目标）、非法 JSON/非对象 mcpServers、detect 假路径、All 只碰已有配置、Create 不产生备份等）。
- 构建：cargo build --release --bins --target-dir F:/projects/rust-seek/target/verify-m3d → Finished release profile ... in 2m 35s。
- 实机 --dry-run（只读）：对 5 个候选配置路径及父目录做 exists/len/SHA256/mtime/清单前后快照对比 → **SNAPSHOT UNCHANGED: True（零写盘）**。
  - seek.exe --install-mcp --dry-run --json → 退出 2，plans: []，列出四家实际候选路径，exists: false（本机四个客户端配置文件**都不存在**）。
  - --client cursor --dry-run --json → 退出 0，plan.action=create → C:\Users\UserX\AppData\Roaming\Cursor\User\mcp.json。
  - --client windsurf --dry-run --json → 退出 0，create → C:\Users\UserX\.codeium\windsurf\mcp_config.json。
  - --client claude --dry-run --json → 退出 2（C:\Users\UserX\AppData\Roaming\Claude 不存在，不新建目录）。
- CLI 级幂等/备份 e2e（临时目录伪造 %APPDATA%/%USERPROFILE%，**不碰真实客户端配置**）：dry-run 后文件字节不变；真跑 1 次 action=update, applied=1，其它 server 与 theme 保留，生成 claude_desktop_config.json.bak-<unix>；再跑一次 action=noop, applied=0，无新备份、文件不变。

### 本机接入现状与用户指引
- 本机（C:\Users\UserX）四家客户端**均无配置文件**：Cursor/User、.cursor、.codeium/windsurf 目录存在（显式 --client 会新建配置）；Claude、Code（Cline）目录不存在。
- 接入步骤：先在客户端里打开一次 MCP 设置（生成配置文件）→ 再跑 seek --install-mcp；或对已有配置目录的客户端直接 seek --install-mcp --client cursor（父目录缺失时只报错、不猜路径）。卸载/回滚：删掉配置里的 mcpServers.rust-seek 即可。

### 未做 / 限制
- 未对真实客户端配置执行写入（本切片只 dry-run + 临时目录单测，安全约束）；因此「客户端能否实际拉起 MCP server」未在真机客户端验证。
- 未做 claude-code（其注册走 claude mcp add，属于独立入口，本任务卡未要求）；Windsurf/Cline 路径按 §2.6/任务卡实现，未在真机客户端验证加载。
- --exe 指向 seek.exe 时只告警不阻断（默认路径保证指向 rust-seek.exe）。

## T3.3 相关性排序（完成）

**目标**：搜索结果按「名字命中质量 + 路径位置 + 时近性」排序，Agent 首屏就是它要的；旧顺序可复现；范围差异如实标注。

### 改动
- 新增 `src/rank.rs`（lib.rs 注册 `pub mod rank;`）：纯函数 `score_hit(name, path, mtime_unix, now, is_dir, literal_terms) -> i32`（无 I/O、now 注入、可单测）：
  - 名称质量**取最高档**：精确名 +1000（全名 / 去扩展名各算，大小写不敏感）、前缀 +700、子串 +500；词边界（`-` `_` `.` 空格之后或名字开头）+100；短名（≤32 字符）+50。
  - 惩罚：深度 −20/层（封顶 −100）；构建目录（target/node_modules/.git/dist/build/out）**仅在同名命中时** −300；目录 −50。
  - 时近性：mtime ≤1d +120 / ≤7d +80 / ≤30d +40（mtime=0 未知不吃分）。
  - `RankMode::{Relevance,Path,Recent}` + `sort_files/sort_text`：relevance=score 降序、recent=mtime 降序，同分一律 path 升序（确定性 tie-break）。
  - `regex_literal_terms(re)`：仅 `index::safe_literal` 认可的模式提取字面量（转义反转义）；语法查询仅 `as_simple_literal()` 可提取，多条件/通配符按「无字面量」降级为深度+时近性（设计文档 §2.3 允许的降级）。
- `src/mcp_output.rs`：`RenderCtx` 新增 `preserve_order` + `.preserve()`；调用方已排序时渲染层不再按 path 重排（cursor 的 offset 仍按同一顺序）。
- `src/mcp.rs`：`search_files` / `search_text` 新增 `rank`（默认 relevance）。`finish_files/finish_text` 统一排序后再渲染，**四条命中路径**（冷启动建索引、索引查询、journal 回放、遍历）共用同一函数；响应新增 `rank`、`rank_scope`：`global`=索引全表结果（未被 max_results 截断），`page`=遍历/候选上限内只有已收集集合，不假装全局最优。
- CLI（`cli_search_files/cli_search_text`）默认 `rank:"path"`，v5.14 脚本输出顺序不变。

### 关键决策
- **分档不叠加**：精确命中也同时是前缀+子串，叠加成 2200 会让深度/时近性完全失去区分度；名称质量取最高档，词边界/短名各加一次。
- 构建目录惩罚只在「同名命中」时生效：没有字面量命中时不对路径做额外猜测。
- 排序在渲染前完成、cursor offset 落在同一排序序上（同参数+同快照确定性），分页不重不漏。

### 验收证据（2026-11-30，HEAD 2054c77 + 本切片，Windows 11）
- 单测：`cargo test --lib --target-dir F:/projects/rust-seek/target/verify-m3b-dev` → **217 passed; 0 failed; 15 ignored**（本切片新增 28 条：rank 15 + mcp 12 + mcp_output 1）。
- 构建：`cargo build --release --bins --target-dir F:/projects/rust-seek/target/verify-m3b` → Finished release in 2m 25s，退出 0。
- 实机 JSON-RPC（`target/verify-m3b/release/rust-seek.exe --mcp`，env `RUST_SEEK_READONLY=1` `RUST_SEEK_NO_UPDATE=1`；pattern=`mcp`，roots=[F:/projects/rust-seek]，max_results=20）：
  - `rank:"path"` 前 3：`scripts/acceptance/bench_mcp.ps1` → `src/mcp.rs` → `src/mcp_install.rs`（count=6，726 B，rank_scope=page）
  - `rank:"relevance"` 前 3：`src/mcp.rs` → `src/mcp_install.rs` → `src/mcp_output.rs`（count=6，731 B，rank_scope=page）
  - 结论：relevance 把精确名（mcp.rs，stem 全等）排到脚本文件前；path 保持字典序；遍历结果如实标 rank_scope=page。

## T3.5 read_snippet（完成）

**目标**：只读文件片段进上下文，不整文件 load、不写盘、不 panic。

### 改动
- `src/mcp.rs` 新增工具 `read_snippet`（tool_defs + call_tool + run_read_snippet）：
  - 参数：`path`（必填绝对路径）、`start_line`（1-based）、`end_line`、`around_line`（±context，与 start/end 互斥）、`context`（默认 5，0–200）、`max_lines`（默认 200，1–2000）、`max_output_chars`（沿用既有语义）、`output`（compact/full）。
  - 只读安全：metadata 校验（目录 → E_IS_DIRECTORY、非普通文件 → E_INVALID_ARGUMENT、不存在 → E_NOT_FOUND）；前 8 KB 含 NUL → E_BINARY_FILE；`BufReader` 顺序 `read_until` 只读到所需区间；每行截到 2000 字符并置 `line_truncated`；按整行二分做 `max_output_chars` 截断（truncate_reason=max_output_chars），头部都放不下 → E_OUTPUT_TOO_SMALL。
  - 返回 `{schema_version, mode, path, start_line, end_line, total_lines_known, truncated, line_truncated, max_output_chars, lines}`；compact=`[line_no, text]`、full=`{n,text}`。
  - 语义取舍：显式区间/around 读到区间末即停，`total_lines_known:null`（不为报总行数整文件扫）；不传 end 且行数 < max_lines 时读到 EOF → 给出总行数。

### 验收证据
- 单测 7 条：行区间、读到 EOF 报总行数、around±context + 互斥参数 E_INVALID_ARGUMENT、二进制拒绝、不存在/目录、max_output_chars 截断、max_lines + 单行 2000 字符截断。
- 实机：`read_snippet path=F:/projects/rust-seek/src/lib.rs start_line=1 end_line=8` →
  `{"end_line":8,"line_truncated":false,"lines":[[1,"//! Rust Seek 库：GUI（rust-seek.exe）、MCP server（--mcp）、命令行（seek.exe）"],...,[8,"pub mod fastwalk;"]],"mode":"compact","start_line":1,"total_lines_known":null,"truncated":false,...}`，进程 EXIT=0。

### 未做 / 限制
- UTF-16LE/BE 文本含 NUL，按二进制拒绝（任务卡只要求二进制拒绝；设计文档 §2.4 的 encoding sniff 未复用——searcher 的 sniff/decode 是私有函数，不在本切片写范围）。
- 未按设计文档提供 `with_line_numbers`/`max_chars`/encoding 字段：任务卡参数以 start/end/around/max_lines/max_output_chars 为准。

## T3.6 recent_modified_files（完成）

**目标**：按 mtime 找「刚改过的文件」，索引可用时借索引、不可用时遍历兜底，并如实标注 source。

### 改动
- `src/mcp.rs` 新增工具 `recent_modified_files`：
  - 参数：`since_minutes`（默认 60，1–10080）、`roots`（默认同 search_files）、`exts`、`max_results`（默认 50，1–500）、`include_dirs`（默认 false）、`include_hidden`、`prune_system`、`skip_dirs`、`budget_ms`、`rank`（默认 recent）、`output`、`max_output_chars`。
  - **索引路径**（不改 index.rs）：`index::query_with(&MatchAll, roots, exts, 200_000, budget)` 用「匹配一切」的 ItemMatcher 拿候选，再按 `mtime >= since` 过滤、`sort_files(Recent)` 排序、截 max_results。候选上限 200k；撞上限 → `truncated:true` 且 `rank_scope:page`。
  - **兜底**：索引返回 None 或根未被索引覆盖（complete=false）→ `walk_roots` 有界遍历（默认 10s budget），沿用 search_files 的 skip/prune/exts 口径；`source:"walk"` 如实标注。
  - 响应沿用 search_files 字段，另加 `since_minutes`/`since_unix`/`matched_total`；`truncate_reason` ∈ max_results / timed_out / max_output_chars。

### 验收证据
- 单测 3 条：mtime 过滤 + 严格降序、exts + include_dirs、max_results 截断 + matched_total。
- 实机：`recent_modified_files since_minutes=120 max_results=10`（cwd=F:/projects/rust-seek）→ source=walk、rank=recent、rank_scope=page、count=10、truncated=true；前 3：`src/app.rs` → `src/index.rs` → `src/mcp_output.rs`（正是本时段并发改动文件，mtime 降序合理）。

### 未做 / 限制
- 索引路径只在「整盘根」主动建索引；子目录根仅在进程已有索引时借用（不为 recent 冷启动一趟 ~20s 整盘建库），因此项目内请求实际走 walk。
- 200k 候选上限是内存/延迟折中；撞上限时可能漏掉更早的近期文件，已置 truncated 但未细分原因。
- 未实现设计文档的 `index::recent` top-K 堆（本切片写范围禁止改 index.rs）。

## M3 出口验收：MCP 6 工具 + CLI 集成测试（完成）

> 实际基线 HEAD `2d320626`（任务卡写的 b98a501 已被推进；本次只构建、不改源码，工作树干净）。

**一条命令验收**（脚本自带 PASS/FAIL 表格与退出码；默认 `-Exe target/verify-m3test/release/rust-seek.exe`，`-SeekExe` 默认同目录 seek.exe）：

    cargo build --release --bins --target-dir F:/projects/rust-seek/target/verify-m3test
    pwsh -NoProfile -ExecutionPolicy Bypass -File F:/projects/rust-seek/scripts/acceptance/test_mcp_tools.ps1

退出码：0 = 全部 PASS，1 = 有 FAIL，2 = Exe/SeekExe 缺失等前置错误。可选参数：`-Exe`、`-SeekExe`、`-WorkDir`、`-CallTimeoutMs`、`-KeepFixture`（保留夹具调试）。
脚本用 .NET Process 起 `rust-seek.exe --mcp`（env `RUST_SEEK_READONLY=1`、`RUST_SEEK_NO_UPDATE=1`，换行分隔 JSON-RPC 2.0），单进程内跑完全部断言；夹具在 `target/m3test-<时间戳>-<pid>`，结束自动删除。

### 覆盖项（34 条断言，全部 PASS）

| 组 | 断言 ID | 内容 |
|---|---|---|
| 协议 | P01-P05 | initialize 三字段 / ping={} / 未知方法 -32601 / 非法 JSON -32700 且进程不退 |
| tools/list | T01-T03 | 恰好 6 工具、inputSchema.type=object、search/read 工具 properties 非空、serverInfo.rust_seek_schema=3 |
| search_files | F01a/F01b/F02 | compact 展开与 full 的 (path,size,kind,mtime) 多重集一致；rank 三值可用；rank_scope ∈ {global,page}；rank=path 为 ordinal 字典序 |
| token 预算 | F03/F04 | max_output_chars=1500 字节硬上限 + truncated/truncate_reason/next_cursor；cursor 续查 3 页不重不漏、并集=不分页前 N 条 |
| search_text | G01-G03 | files[].matches[].line/text 结构（full）、compact 元组与 full 文件集合一致、max_matches_per_file 生效 |
| index_stats | S01 | 21 个字段齐全（含 delta_segments/overlay_entries）、mode ∈ {writer,reader}、schema_version=3 |
| read_snippet | R01-R05 | 区间读、around_line+context、E_NOT_FOUND、E_IS_DIRECTORY、E_BINARY_FILE |
| recent | M01 | since_minutes 过滤（3 个文件、1 个 mtime 改老 → 只回 2 个新的，mtime 降序） |
| 结构化错误 | E01-E05 | E_BAD_PATTERN + isError:true + 错误对象六字段；错误后 ping 仍应答；另测 E_MISSING_ARGUMENT / E_CURSOR_EXPIRED(retryable) / E_OUTPUT_TOO_SMALL |
| CLI | C01/C02 | seek --drives / --stats --json 均 exit 0，字段齐全、mode ∈ {writer,reader} |
| 只读性 | Z01-Z04 | index-v1.bin 前后 size/mtime 不变、子进程 exit 0、无残留、夹具清理干净 |

### 实测结果（`target/verify-m3test`，rust-seek.exe sha256 `8D40F861EC34208D8F59174DC9E791F9AF8F6EB93F56C8FE7BB21C94949DF386`，pwsh 7.7.0）

- 汇总：**PASS 34 / FAIL 0，退出码 0**；连续跑 2 次结果一致（幂等），单次约 2 s。
- 协议：`protocolVersion=2025-06-18`；`serverInfo={name:rust-seek,version:5.14.0,rust_seek_schema:3}`；未知方法 -32601；非法 JSON -32700 后 `ping` 仍返回 `{}`。
- compact/full：6 条夹具命中展开后 `(path,size,kind,mtime)` 多重集完全一致；rank=relevance/path/recent 均可用，rank_scope=page（子目录遍历口径）。
- token 预算：`max_output_chars=1500` → 工具文本 **1,489 B**、`truncated=true`、`truncate_reason=max_output_chars`、`next_cursor` 388 B；续查 3 页（共 4 页，200 条夹具）每页 ≤1500 B、0 重复、并集 64 条 == 不分页查询前 64 条（顺序一致）。
- search_text：full 结构正确（2 个命中文件）；compact 展开与 full 文件集合一致；`max_matches_per_file=3` 时 many.txt 的 matches 恰为 3（match_count=10 ≥ 3）。
- index_stats：21 字段齐全，`mode=reader`，`entries=3,596,869`（本机磁盘缓存快照）。
- read_snippet：区间 2-4 / around_line=5 context=1 → 4-6 行；不存在文件 E_NOT_FOUND、目录 E_IS_DIRECTORY、含 NUL 的 blob.bin E_BINARY_FILE，均 `isError:true` 且 `error.{code,error_code,hint,message,suggestion,retryable}` 齐全。
- recent：`since_minutes=120` 只返回 2 个新文件（mtime -3h 的老文件被过滤），首条为最新文件。
- CLI：`seek --drives` 与 `seek --stats --json` 均 exit 0，drives[].root 以 `/` 结尾、kind 非空；stats 字段齐全 `mode=reader`。
- 只读性：`%LOCALAPPDATA%/rust-seek/index-v1.bin` 测试前后 `size=584,962,448 B`、`mtime=2026-11-30T12:48:07.5129358Z` 完全相同；MCP 子进程关闭 stdin 后 exit 0、无残留；夹具目录已删除。

### 负向对照（证明脚本不是空转）

用改动前存量构建 `target/release/rust-seek.exe`（2026-11-25，pre-M3）跑同一脚本：**PASS 13 / FAIL 21，退出码 1**。典型 FAIL：tools/list 只有 3 个工具、`serverInfo.rust_seek_schema` 缺失、`max_output_chars` 被忽略（28,683 B 未截断）、`index_stats`/`read_snippet`/`recent_modified_files` 报 unknown tool、错误对象无 code、CLI --stats 退出 2。夹具同样清理干净。

### 实现缺口

本轮 34/34 PASS、0 FAIL，**未发现实现缺口**，故不单列「集成测试发现的缺口」小节。

### 未做 / 限制

- 只测 MCP stdio 与 CLI 只读路径；不测 GUI、`--install-mcp` 真写、多客户端并发。
- 夹具用 `target/m3test-*` 子目录根（显式 roots），不触发整盘索引建库（避免约 19 s 建索引 / 写缓存）；整盘索引行为仍由 `bench_mcp.ps1` + `verify.ps1` 覆盖。
- 只读性断言按任务卡口径只覆盖 `index-v1.bin` 的 size/mtime；`index-v1.delta` 等其它缓存文件未断言。
- `entries` 等数值随本机缓存而变，脚本只断言字段存在与 mode 取值，不锁数值。
- 本次只新增/修改：`scripts/acceptance/test_mcp_tools.ps1`（新）、`docs/optimization/M3-progress.md`；构建产物在 `target/verify-m3test`，夹具在 `target/m3test-*`（已清理）。

