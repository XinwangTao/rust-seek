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
