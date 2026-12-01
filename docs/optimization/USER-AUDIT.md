# 用户视角问题清单（2026-12-01 审查，v6.1.0）

审查方式：我自己跑真实命令 + 独立只读评审（file:line 取证）。以下每条都有实测或代码位置。

## P0-1（引擎级不一致，我实测复现）同一文件，索引路径说「没有」，遍历路径说「有」

文件：`F:/cache/temp/t11-audit-user/visible_to_user_9f3a.txt`（确实存在）

| 路径 | 结果 |
|---|---|
| 索引路径（GUI 默认 / CLI 默认 / MCP `fresh=false`） | `count=0`、`index_complete=true`、`source=index` → 看起来是**权威的「不存在」** |
| 遍历路径（CLI `--fresh` / MCP `fresh=true`） | `count=1`、`source=walk` → **找到了** |

原因：T1.1q 把「temp/cache 排除」加进了 `searcher::path_in_noise_dir`（searcher.rs:491-495），
但 **MCP/CLI 的遍历回调只判 `path_is_system_root` + `skip_dirs`，没有调用 `path_in_noise_dir`**（mcp.rs:1071-1077）；
而 GUI 的遍历回调调用了它（app.rs:2169-2171）。所以：
- GUI：索引=无、遍历=无（一致，一致地搜不到）
- CLI/MCP：索引=无、遍历=有（**不一致**）

影响：① 用户与 AI Agent 都会得到一个「完整索引、零命中」的错误确定性结论；
② `fresh=true` 的语义变成「换一套覆盖面」，而文档只说「跳过索引、永远最新」（README:231 附近未提覆盖面差异）。

**建议**：让遍历侧也走同一排除口径（一致），并提供显式逃生口（CLI `--include-excluded` / MCP `include_excluded`）；
同时在零结果里带上 `excluded_hint`，告诉用户「有 N 个目录默认不搜」。

## P0-2（我实测）开机自启的实际状态，与代码、与 README 三方不一致

| 来源 | 说法 |
|---|---|
| 代码 | 创建计划任务 `RustSeek`（`schtasks /SC ONLOGON /RL HIGHEST`），并**删除** HKCU Run（integration.rs:731-826） |
| README | 「注册表 HKCU Run，可随时关闭」（README:167） |
| **本机实际** | `schtasks /Query /TN RustSeek` → **找不到任务**（exit 1）；HKCU Run **存在** `"...rust-seek.exe" --hidden` |

后果（真实用户可见）：当前是**普通权限**自启 → 读 NTFS USN 变更日志需要管理员 →
增量刷新拿不到 USN，只能靠监听 + 全盘巡兜底（这正是「索引落后、pending 涨、偶尔慢」的一类来源）。
而托盘里的「开机自启」勾选框是 `task_exists() || legacy_run_present()`（integration.rs:769-772），
所以**显示已勾选，但实际没拿到管理员权限** —— 用户看到的是「正常」，实际是降级运行。

**建议**：① 启动时检测「自启存在但不是计划任务」→ 状态胶囊给一条可点击的修复提示；② 明确 README 写法（计划任务 + 失败回退 Run）；
③ 在 `--stats` 暴露 `usn_trusted` 与 `autostart_mode`。

## P1-1 排除目录造成的「静默假阴性」没有出口

- 实测零结果时 `suggestion` / `hint` 均为空，`index_complete=true`。
- GUI 只在 `incomplete_dirs` 为真时提示「部分目录未同步」，**排除目录不会置该标志**（index.rs:6043 附近）。
- 排除清单只在 README:96 一句，GUI/CLI 都没有可视化或 `--stats` 字段暴露（`--stats` 39 个字段里无相关项，我逐个核过）。

**建议**：零结果文案区分「确实没有」与「有目录默认不搜」；`--stats` 加 `excluded_prefixes`；GUI 设置页给只读展示 + 开关。**（零结果文案 + GUI 设置页已在 P2 收尾轮实现；`--stats` 字段仍未做）**

## P1-2 README 与实现不符（我逐条核实）

| README | 实际 |
|---|---|
| README:140 `Respects .gitignore` | **错**：fastwalk.rs:379-380 显式 `.git_ignore(false).ignore(false)`，靠硬编码名单（searcher.rs:363-382） |
| README:128 「整机与单盘都走索引（0.1s 量级）」 | 首次无缓存时是遍历 20–40 s；README 全文没提「首次启动要建整机索引」 |
| README:452 退出码只写 0/1/2 的搜索语义 | `--install-mcp` 无客户端时也返回 **2**（实测 exit=2），脚本会误判「失败」 |
| README:521 「Unzip and double-click — that's it」 | release.yml 无签名步骤（静态推断），SmartScreen 拦截未被说明；**拦截弹窗我未能实测** |
| README:562-574 架构树只有 8 个文件 | src 实际 23 个 `.rs`（缺 cli/mcp_install/lease/qos/telemetry/frecency/preview/updater/usn…） |
| README:24 「same engine powering ripgrep」 | 遍历是自研 fastwalk.rs，`ignore` 仅非 Windows 兜底；应写「同款 regex 引擎 + 自研并行遍历」 |

## P1-3 新用户路径缺失（评审结论，我抽查确认）

- README 610 行，**没有 Quick Start、没有 TOC**；`Download & Run` 在 515 行，开头 34–132 行是两版发布说明。
- 首次启动是**贴底无边框面板 + 失焦 300 ms 自动收起**（app.rs:324-326 / 2455-2465），README 只写「打开搜索窗口」。
- CLI 段（README:436-457）**没写「默认只搜当前目录」**（cli.rs:191-197），用户 `seek --search foo` 搜不到别处文件会困惑。
- `seek --search "*.mp4"` 报英文 `invalid regex`，且建议文案用的是 MCP 参数名（`regex:false`），不教 CLI 的 `--literal/--syntax`（cli.rs:227-230、mcp.rs:2623/315）。

## P2 建议（不阻塞）

- `RUST_SEEK_INDEX_TEMP` / `RUST_SEEK_EXCLUDE` 只有环境变量入口：Windows 用户要 `setx` + 重启 GUI，建议进 GUI 设置页并落到 prefs.json。**（P2 收尾轮已实现：GUI 设置面板可改 + `exclusion.json` 文件化，见下方「修复记录」表）**
- 自动更新已能正确识别 v6.1.0（update.log: `已是最新（本地 v6.1.0，远端 v6.1.0）`）。
- `--install-mcp --dry-run` 在本机 4 个客户端全部「未找到配置文件」，exit=2 是既有设计（README:64 有说明，但文案可以更明确）。

## 我的优先建议（如果要动手）

1. **修 P0-1**（一致性 bug，我引入的）：遍历侧统一排除口径 + 显式逃生口 + 零结果提示。工作量小、影响判定正确性。
2. **修 P0-2**（自启降级）：检测 + 提示 + 文档三方对齐。工作量小、直接影响「为什么索引不新鲜」。
3. 补齐 README 的 6 处错误 + Quick Start/TOC。纯文档。

---

## 已处理（2026-12-01，README 文档修复）

- **P1-2 全部 6 条 README 事实错误已改**：`.gitignore` 口径（改为内置跳过名单、明确不读 .gitignore）、首次建索引耗时（Quick Start + Features 各补一句）、`--install-mcp` 无客户端返回 2 的退出码说明、架构树补齐 24 个模块（按职责分组表）、`ripgrep` 表述（同款 regex 引擎 + 自研并行遍历）、开机自启改计划任务口径（`schtasks /SC ONLOGON /RL HIGHEST`，并说明读 USN 需管理员）。
- **P1-3 文档部分已补**：文件顶部新增 Quick Start（含 SmartScreen 提示）+ 10 条 TOC；CLI 段补「默认只搜当前目录（整机要 `--machine` / `--roots`）」；正则默认与 `--syntax` / `--literal` 提示纠正（说明错误文案里的 `regex:false` 是 MCP 参数名）。
- **P0-1 文档侧已补**：新增「默认排除口径与逃生口」段，写明 `RUST_SEEK_INDEX_TEMP` / `RUST_SEEK_EXCLUDE` 与单次查询开关 `--include-excluded` / `include_excluded: true`（开关代码由另一路同时实现）。
- 本轮只改文档（README.md + 本文件），未改代码、测试、CI；GUI 零命中提示已在后续 P2 收尾轮补上（见下方「修复记录」表），`--stats` 排除字段（P1-1）仍未做。
## 修复记录（2026-12-01，三方复核后）

### 已修并实测（提交 6871e65 + 后续）

| 问题 | 修复 | 实测 |
|---|---|---|
| P0-1 索引/遍历口径不一致 | `mcp.rs` 抽出 `walk_prune_step()`，`search_files`/`search_text`/`recent_modified_files` 统一走同一排除口径 | 同一文件：index=0、fresh=0（**修前 fresh=1**）、`--include-excluded`=1 |
| 逃生口缺失 | CLI `--include-excluded`、MCP `include_excluded`（三工具 schema 均有） | 真机 4 条路径一致 |
| 零命中无提示 | 加性字段 `excluded_hint`（`schema_version` 仍 3），且**只在 roots 与排除前缀有交集时**出现 | 机器范围=true；`F:/projects/...` 无关根=false |
| 显式根被误剪 | `relax_excluded_for_roots()`：把被排除目录**本身**当根时该前缀对本次搜索失效 | 显式根=1、祖先根 `F:/cache`=0 |
| `--no-prune` 顺带放开临时目录 | 两层策略解耦（系统目录受 `prune_system`；临时/缓存受 `include_excluded`） | `--no-prune` 仍=0 |
| 自启降级不可见 | `AutostartMode` + 状态栏橙色可点击警示 + 失败时给 cmd/PowerShell 两套正确命令 | 本机 LegacyRun ⇒ 警示条件成立；`schtasks` 探测确认任务不存在 |
| README 6 处不符 + 无 Quick Start | 全部修正 + Quick Start/TOC + 排除口径章节 | 逐条对代码核实 |
| P2 逃生口只有 env（GUI 看不到也改不了） | 文件化配置 `%LOCALAPPDATA%\rust-seek\exclusion.json`（`index_temp` + `extra`）+ GUI 设置面板三个控件（只读清单 / `索引临时/缓存目录（重启生效）` 复选框 / `额外排除路径（分号分隔）` 输入框 + 保存）；优先级 **env > `exclusion.json` > 内置默认** | 逐条对 `searcher.rs` / `app.rs` / `index.rs` 实现核对（只读清单取 `excluded_prefix_snapshot`、保存走 `save_exclusion_config` 原子写；索引侧 `exclusion-stamp` 指纹不符即作废旧缓存、重启后按新清单重建）；cargo 测试与 UI 实跑不在本切片 |

### 仍未闭环（需用户/管理员动作，非代码问题）

- 本机自启仍是 `HKCU\Run`（普通权限）。**建 `/RL HIGHEST` 计划任务需要管理员**：实测非提权 `schtasks /Create` → `ERROR: Access is denied.`。GUI 现在会显示警示并给出可复制的命令，需要用户以管理员身份执行一次。
- 自启修复的 PowerShell 版命令已单独生成（cmd 版的 `\"` 转义在 PS 里会被再分词）；两版未做「自动化实跑验证」，因为都需要管理员。

### 测试与门禁

- `cargo test --lib` **401 passed / 0 failed**（修复前 385；新增 16 条覆盖一致性/逃生口/hint 作用域/自启分类/命令引号）。
- release 构建无 warning；部署 sha `96e70cbe…`；门禁 ×3 **4/4 PASS**（hot 20.16 / 16.94 / 15.60 ms、zero 20.28 / 8.69 / 7.64 ms）。
### 复核后追加修复（第二、三轮）

| 问题 | 来源 | 修复 | 验证 |
|---|---|---|---|
| **指纹错章**：stamp 实时读文件、剪枝用进程内快照 ⇒ GUI 保存新配置后若重启前发生过发布，stamp 写成新口径而索引是旧的 ⇒ **配置静默不生效**（最长 7 天） | 复核 P1 | `exclusion_fingerprint_of(snapshot)`，指纹与剪枝同源；stamp 升到 `exclusion-v2` | 改配置→重启确实重建（3,395,401 ↔ 2,531,234 条目） |
| GUI 未套用「显式根放宽」⇒ 选被排除目录为范围时 GUI 0 命中、CLI 1 命中 | 复核 P2 | GUI 遍历按本次 roots 求 relax 快照 | 三端口径一致 |
| README 称 GUI 不拦截相对路径（实现已拦截） | 复核 P2 | 文档改为「拒绝保存并指出哪几条」 | 逐条核对 |
| MCP `include_excluded` 不抬高 walk 预算 | 复核 P3 | 与 `fresh=true` 同档放宽 | 代码核对 |
| 零命中提示说「N 个目录」实为规则数（4 盘×3 条） | 复核 P3 | 改为「排除规则生效 N 条」 | 单测断言更新 |
| `--stats` 看不到排除清单 | 初轮 P1-1 遗留 | 新增 `excluded_rules`（与剪枝同一快照） | `--stats` 实测 `excluded_rules: 12` |

**当前状态**：`cargo test --lib` **412 passed / 0 failed**；部署 `66823CFD`；门禁 ×3 **4/4 PASS**（hot 15.55 / 14.75 / 17.59 ms）。
仍未做：`--install-mcp` 真写 e2e（本机无客户端配置文件）、GUI 端到端手测（无显示环境）、自启升级到计划任务（需管理员）。