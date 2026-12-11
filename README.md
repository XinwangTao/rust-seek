# 🔍 Rust Seek

> **A blazing-fast file & text search tool built with Rust — searches millions of lines in milliseconds, with a clean native GUI.**

![Rust](https://img.shields.io/badge/built%20with-Rust-orange?logo=rust)
![Platform](https://img.shields.io/badge/platform-Windows-blue?logo=windows)
![License](https://img.shields.io/badge/license-MIT-green)
![Version](https://img.shields.io/badge/version-6.1.0-brightgreen)

## 🚀 Quick Start（30 秒上手）

1. 到 [Releases](../../releases) 下载 `rust-seek_<version>_windows_x64.zip`（ARM 机器选 `arm64`）
2. 解压到任意目录——单文件绿色版，无需安装、无运行时依赖
3. 双击 `rust-seek.exe`；首次启动会在后台建整机索引（约几分钟），期间搜索走遍历、比较慢
4. 按 `Alt+Space` 呼出/隐藏搜索面板，输入即搜（`Win+S` 可接管系统搜索，见[系统底栏集成](#-系统底栏集成windows)）
5. 给 AI 用：`rust-seek.exe --mcp`，或 `rust-seek.exe --install-mcp` 一键接入（见 [MCP Server](#-mcp-server给-ai-agent-用)）

> **SmartScreen 提示**：程序未做代码签名，首次运行可能弹「Windows 已保护你的电脑」——点「更多信息」→「仍要运行」即可。

## 🧭 目录

- [Quick Start](#-quick-start30-秒上手)
- [三种使用方式](#-三种使用方式)
- [搜索能力（Features）](#-features)
- [系统底栏集成（Windows）](#-系统底栏集成windows)
- [剪切板历史](#-剪切板历史)
- [MCP Server（给 AI Agent）](#-mcp-server给-ai-agent-用)
- [默认排除口径与逃生口](#-默认排除口径与逃生口)
- [下载与运行（Download & Run）](#-download--run)
- [性能（Performance）](#-performance)
- [License](#-license)

---

## 🎬 演示视频

<a href="docs/media/rust-seek-promo.mp4"><img src="docs/media/promo-poster.jpg" width="340" alt="Rust Seek 90 秒演示"></a>

90 秒讲清楚：为什么要写它、它怎么把「文件名 + 内容」一起搜掉。点封面直接播放，或下载 [MP4](docs/media/rust-seek-promo.mp4)（约 2.8 MB，竖屏 1080p）。

---

## ✨ Why Rust Seek?

Most search tools are either too slow, too complex, or require a runtime environment. **Rust Seek** is a single `.exe` file — no installation, no dependencies, no configuration. Just open it and search.

- ⚡ **Parallel search engine** — 同款 Rust `regex` 引擎（`ripgrep` 用的也是这套）+ 自研并行目录遍历（`src/fastwalk.rs`，Win32 `FindFirstFileExW`），吃满所有 CPU 核
- 🗺️ **Memory-mapped I/O** — reads large files without loading them fully into RAM
- 🎯 **Full regex support** — powered by Rust's battle-tested `regex` crate
- 🖥️ **Native GUI** — built with `egui`, renders at 60fps with zero web bloat
- 📦 **Zero dependencies for the user** — one `.exe`, runs anywhere on Windows

---

---

## 🚀 v6.0.0：性能与 AI 友好的全面升级

> 基于真实生产环境实测（360 万条目 / 590 MB 索引）。完整验收记录见 [docs/optimization/FINAL-ACCEPTANCE.md](docs/optimization/FINAL-ACCEPTANCE.md)。

### 相对 v5.14.0 的量化收益

| 指标 | v5.14.0 | v6.0.0 |
|---|---:|---:|
| 写者空闲 CPU | 110–125% 单核 | **1.60%**（约 70×） |
| 冷启动载入 | 91–108 ms（冷页） | **0 ms** |
| 单轮增量刷新 | 165–967 ms | **17–36 ms** |
| 缓存整份重写 | 每 ~2 分钟 460 MB | **0**（追加式 delta） |
| 带后缀查询扫描条目 | 362 万 | **4.1 万（−98.9%）** |
| 内存占用 | 575–624 MB | **176–191 MB** |
| 隐藏窗口 CPU | 97.5%（UI 自旋） | **0%** |

### 新增能力

- **索引架构（缓存格式 v8）**：base 冻结 + 只追加 delta 段 + 覆盖层/墓碑；delta 自压缩（64 段 / 4 MB）；覆盖层上限 5 万条触发后台 base compaction；查询按 roots 前缀二分。
- **冷启动解耦**：写者声明「可信 UTF-8」+ 写入内容哈希，读者跳过全量校验、后台哈希兜底（不匹配则重建，绝不返回坏数据）。**v8 缓存不能被 5.14 及更早版本读取。**
- **增量刷新提速**：监听器拿到的文件名直接用于定点 stat（不再整棵重枚举热目录）；归并式净变化计算；自适应去抖窗口；repack / compaction 移出刷新路径。
- **扩展名倒排**：带 `exts` 的查询只扫命中条目。
- **闭环自适应 QoS**：Turbo / Balanced / Eco / Freeze 四档 + 5 s 滞回 + 全屏/电池感知；维护步长 30/60/120 s；`seek --telemetry --json` 可读整机状态。Turbo 进/出用**双阈值迟滞**（默认 `<10%` 进、`>=18%` 出，`RUST_SEEK_QOS_TURBO_ENTER_PCT` / `RUST_SEEK_QOS_TURBO_EXIT_PCT` 可调）+ 进档后 30 s 最短驻留，避免整机 CPU 在阈值附近抖动导致「后台巡盘限速被反复松开」。
- **AI 友好（MCP 6 工具）**：`search_files` / `search_text` / `list_drives` / `index_stats` / `read_snippet` / `recent_modified_files`；compact 输出（目录前缀树，最坏分布省 **62%**）、`max_output_chars` 硬上限 + `next_cursor` 分页、相关性排序、结构化错误（`code/hint/suggestion`）。
- **一键接入**：`seek --install-mcp`（支持 dry-run、幂等、自动备份）。
- **用户友好**：右侧预览抽屉、中文拼音首字母/全拼/路径缩写容错、`Ctrl+K` 动作面板、通俗状态胶囊 + 三档性能预设、首次启动引导、结果列表虚拟化。

### 升级注意

- 缓存格式升到 **v8**：升级后索引会重建一次；**回滚到 5.x 也会重建**。
- `--install-mcp` 只对已存在配置文件的客户端生效（不会替你创建客户端目录）。

### v6.0.1 补丁（2026-12-01）

全量验证（375 单测 ×10 轮、门禁 ×3、MCP 34 项、600 万条目规模基准、发布物 SHA 复核）中定位并修复 3 个问题：

- **delta 快路径可能返回脏结果**：自压缩用 tmp+rename 换掉整份 delta 时，若新旧长度相同且时间戳落在同一刻度，仅靠「长度+mtime」会误判为未变，覆盖层会保留旧路径历史。现在快路径要求**长度 + 时间戳 + 内容指纹（首尾 32 B 哈希）**三者一致。
- **重启/升级后首个零命中变慢（实测 7.5 s）**：刚启动时 delta 尚未建立，判定逻辑要求 delta 已加载才可信，于是退回全盘遍历。现在「base 新鲜 + 写者心跳存活」同样视为可信（实测降至 98 ms）。
- 两处墙钟硬断言导致的测试偶发失败（并发测试会写全局统计、并行构建会拖长墙钟）。

无兼容性变更：v8 缓存格式与 6.0.0 完全一致，可原地升级。

### v6.1.0（2026-12-01，21 轮自迭代累积）

以「零感知负载 + 稳定低延迟」为目标的一轮系统性加固。**兼容性：v8 缓存格式不变，可原地升级（无需重建索引）。**

| 指标 | v6.0.1 | **v6.1.0** |
|---|---:|---:|
| 热查询 P95（真实写入环境） | 26–31 ms | **16–27 ms（门禁 4/4 PASS ×3）** |
| 零命中 P95 | 6–12 ms | **6–21 ms** |
| 热查询 P95（600 万条目） | 14.85 ms | **10.01 ms** |
| 零命中 P95（600 万条目） | 17.55 ms | **11.85 ms** |
| 索引条目 / 缓存 | 3.77M / 617 MB | **2.53M / 389 MB（−33% / −37%）** |
| 写者空闲 CPU | 2.6–6%（随 churn 大幅摆动） | **2.06–2.9%（安静）**，随外部写入量上升 |
| 单轮刷新 | 12–800 ms（偶发） | **~50 ms**（预算封顶） |
| 全盘巡 | 7.6–25 s 打满盘（巡盘期 q_max 478 ms） | **30 分钟一次 + 分片低线程（q_max 54 ms）** |
| QoS 降档 / 升档 | 18.8 s / >20 s | **3.1 s / 6.6 s** |

**主要改动**

- **刷新路径**：墙钟预算（前台 300 ms / 后台 80 ms，连续打断指数放大）+ 单目录进展保证，杜绝「每轮被打断零进展」空转；全盘巡默认 30 分钟一次、分片（20k 目录/片、2 线程、片间 500 ms 让路）、启动后 120 s 宽限期内不巡。
- **事件摄取**：批量入队（一次加锁/唤醒）、排除目录在入口直接丢弃、脏队列长度改无锁镜像。
- **覆盖率口径**：默认不索引 `<盘>/cache/{temp,tmp,.temp}`（`RUST_SEEK_INDEX_TEMP=1` 可恢复），可用 `RUST_SEEK_EXCLUDE=<分号分隔路径>` 追加自定义排除（后续已改为 GUI 设置里也能改、落到 `exclusion.json`，见「默认排除口径与逃生口」）。这是「覆盖完整度 vs 功耗」的显式取舍，见 `docs/optimization/FINAL-ACCEPTANCE.md` §30/§36。
- **可观测性**：`--stats` / MCP `index_stats` 新增 `pending_dirty`、`refresh_rounds`、`drain_rounds`、`last_window_ms`、`keeper_wakes`、`slot_busy`、`refresh_skipped`、`rate_limited`、`churn_cooling`、`sweeps_deferred`、`query_lock_us`、`query_lock_max_us`。
- **QoS**：采样与维护节奏解耦（1 s 采样），高负载降档 / 恢复升档进入秒级。

**已知取舍**：写者 CPU 与外部真实写入量成正比（索引实时性的固有成本）；临时/缓存子树默认不可搜；**首次全盘建库期间对前台编译的干扰仍未达标**（实测 3.89%–20.94%，红线 3%，归因是元数据 `stat` 巡的读 I/O + CPU，不是发布写盘；稳态增量场景已实测 −0.39%/−2.46% 达标）。详见 `docs/optimization/M2-adaptive-qos.md` §4 与 `FINAL-ACCEPTANCE.md` §42。

---

## 🎯 三种使用方式

同一个 `rust-seek.exe`，按你的习惯选一种（或全都要）：

| 形态 | 入口 | 适合谁 |
|------|------|--------|
| **纯软件端** | 双击 `rust-seek.exe` 打开搜索窗口 | 手动找文件/内容，点开即用 |
| **系统集成** | 开机后台常驻，`Alt+Space` / `Win+S` 呼出，接管任务栏搜索 | 当系统自带搜索用，随手呼出 |
| **AI Agent（MCP）** | `rust-seek.exe --mcp`，Claude Code / Cursor 直接调用 | 让 AI 调用你的整机搜索 |

三种形态共用同一套搜索引擎与整盘索引——索引建一次，处处受益。
下文分别展开：搜索能力见 [Features](#-features)，系统集成见 [系统底栏集成](#-系统底栏集成windows)，AI 调用见 [MCP Server](#-mcp-server给-ai-agent-用)。

---

## 🚀 Features

### Search
- **Plain-text filenames by default** — 文件名模式默认按纯文本匹配（`F` 默认勾选），粘贴带 `( ) + . [ ]` 的标题/文件名直接能搜到；要正则就取消 `F`
- **Paste cleanup** — 搜索前自动去掉 BOM / 零宽字符 / 首尾空白（从网页、文档、Obsidian 复制文件名时最容易带上），状态栏提示「已忽略 N 个不可见字符」
- **Path matching when you paste a path** — 模式里含 `/` 或 `\` 就按完整路径匹配，否则只比文件名（粘贴 `D:/a/b/c.html` 这种路径也能直接命中）
- **Regex search in text mode** — 文本内容模式默认按正则匹配（`F` 默认不勾），可用任意合法正则
- **Literal string mode** (`F` checkbox) — 当前模式的覆盖开关：勾上 = 纯文本，取消 = 正则；切换模式或重启会回到该模式的默认
- **Case-insensitive mode** (`Aa` checkbox) — match regardless of letter case
- **Search scope** — 整机（所有本地磁盘，默认）/ 单个磁盘（`C:` `D:` …）/ 指定目录，顶部一键切换；整机与单盘都走索引（**索引就绪后** 0.1s 量级），指定目录走遍历。**首次启动（无缓存）会在后台建整机索引（约几分钟），此期间搜索走遍历、20–40s 量级**，建完即恢复 0.1s
- **File type filter** — 按「类型」分组过滤（文档 / 图片 / 视频 / 音频 / 代码 / 压缩包），或直接在「后缀」框输入 `rs,toml`（自定义后缀优先于类型）
- **Live search** — 文件名模式下输入即出结果（150ms 防抖），无需按回车；整机范围改为回车触发，避免全盘反复空扫
- **Sort results** — 按路径 / 修改时间（最新在前）/ 大小（最大在前）
- **Search-stage pruning** — 类型/后缀在遍历阶段就剪枝，整机搜索不会去读无关文件
- **System dir pruning** — 整机搜索默认跳过盘符下的 `Windows` / `Program Files` / `ProgramData` / 回收站等系统目录（设置里可开关，只认盘符根下两层，不会误伤项目里的同名文件夹）
- **Whole-drive index (MCP)** — MCP server 常驻内存的文件名索引 + 磁盘缓存，整盘搜索从 19s 降到 0.1s，见 [整盘索引](#整盘索引)
- **Incremental index refresh** — 靠「目录自身 LastWriteTime 变了才重扫」做增量刷新，全盘 620 万文件里通常只有几十个脏目录，刷新耗时几十毫秒；新建文件不用等整盘重建就能搜到
- **Keyboard navigation** — ↑/↓ 选中结果、Enter 直接打开（无结果时 Enter 触发搜索）
- **Modified time & size** — 每条文件结果显示修改时间和大小
- **Binary file detection** — automatically skips binary files, no garbage output
- **Large file protection** — files over 10 MB are skipped to keep searches instant
- **Built-in skip list (not `.gitignore`)** — 按内置名单跳过 `node_modules`、`target`、`.git`、`__pycache__`、`WinSxS` 等噪声目录；**不读 `.gitignore`**（自研遍历显式关闭了 ignore/gitignore 语义，名单见 `src/searcher.rs` 的 `SKIP_DIRS`）

### Results
- **Real-time streaming** — results appear as they're found, no waiting for completion
- **All matches highlighted** — every occurrence on a line is highlighted in yellow, not just the first
- **Line numbers** — every match shows its exact line number in green
- **Sorted output** — results are always sorted by file path for consistent, readable output
- **Click to open** — click any file path to open it instantly in your default editor
- **Match count** — each file shows how many matches were found

### Interface
- **Folder picker** — click 📁 to browse for a directory, or type the path directly
- **Press Enter to search** — no need to reach for the mouse
- **Status bar** — shows total matches, files searched, and time elapsed；零命中且可能有目录被默认排除时，多一句提示告诉你怎么放开
- **Resizable window** — drag to any size that fits your workflow

### 默认排除口径与逃生口

为控制功耗，**临时/缓存子树默认既不建索引、也不参与搜索**（GUI / CLI / MCP 同一份口径）：

- 默认排除 `<盘>/cache/temp`、`<盘>/cache/tmp`、`<盘>/cache/.temp`（例如 `F:/cache/temp`；remotion / puppeteer 这类工具会在这里高频重写，索引它们会让写者 CPU 长期 3–14%）
- **用户缓存子树（v6.2.0 起，路径级而非目录名级）**：`~/.rustup/{tmp,downloads}`、`~/go/pkg/mod/cache`、`~/.bun/install/cache`、`~/.cargo/registry`、`~/.npm/_cacache`、`%LOCALAPPDATA%\Temp`、`%LOCALAPPDATA%\npm-cache`、`%LOCALAPPDATA%\pip\cache`、`%APPDATA%\Code\{Cache,CachedData,logs}`。
  **只排持续被写入的缓存子树**，同前缀下有搜索价值的目录一律保留：`.rustup\toolchains`（含 rust-src）、`go\pkg\mod` 源码、`%APPDATA%\Code\User`（设置/键位）、`~/.cargo/bin`、`~/.bun/install/bin`。
  用 `RUST_SEEK_INDEX_USER_CACHE=1` 或 `exclusion.json` 的 `index_user_cache: true` 整层关掉（与 `RUST_SEEK_INDEX_TEMP` 同风格）。
  > 这些目录每秒被写数百次却永远不会被搜到；入口剪掉它们是「常驻 CPU 从 0.9 核降到 0.01 核」的关键（`docs/optimization/M6-deployed-staleness.md`）。
- **GUI 里可见可改**：设置（面板右下角 **⚙**）→「默认不搜的目录」：一行只读「当前生效：…（共 N 条）」+ 两个控件：
  - `索引临时/缓存目录（重启生效）` 复选框——勾上 = 恢复索引临时/缓存目录（与 `RUST_SEEK_INDEX_TEMP=1` 等价）；
  - `额外排除路径（分号分隔）` 输入框——如 `D:\scratch;E:\build-cache`，**必须绝对路径**（相对路径在别的进程工作目录下含义不同，GUI 会**拒绝保存并指出是哪几条**，不会静默丢掉）；
  - 点「保存」写入 `%LOCALAPPDATA%\rust-seek\exclusion.json`（`RUST_SEEK_STATE_DIR` 可整体改状态目录），文件内容为 `{"index_temp": false, "index_user_cache": false, "extra": ["D:/scratch"]}`，也可直接手改；**重启 GUI 才生效**——改配置后首次启动会按新口径重建索引，期间搜索走遍历、较慢
- **优先级（高 → 低）：环境变量 > `exclusion.json` > 内置默认**（环境变量能强制恢复/追加，不会被文件里更弱的设置压掉）：
  - `RUST_SEEK_INDEX_TEMP=1` —— 恢复索引临时/缓存目录（同勾选复选框；文件里 `index_temp` 仍是 false 也照样生效）；
  - `RUST_SEEK_INDEX_USER_CACHE=1` —— 恢复索引用户缓存子树（`.rustup/tmp`、`go/pkg/mod/cache`、`AppData\Local\Temp` 等，见上一条）；
  - `RUST_SEEK_EXCLUDE=D:\scratch;E:\build-cache` —— 额外排除清单（分号分隔，绝对路径），与 GUI 里填的额外排除**取并集**，不是替换。
- **单次查询放开**：CLI 加 `--include-excluded`，MCP 传 `include_excluded: true`（只影响本次查询，不改全局配置）
- 排除清单只有一份（`searcher.rs` 的 `excluded_prefixes`）：索引与遍历都按它剪枝，单次查询开关也只对这一份清单生效

> **零命中提示**（同一判断的三种形态）：① GUI 状态栏在「未找到结果…」后追加一句「有 N 个目录默认不搜，可在设置里调整」；② CLI 纯文本模式在 stderr 打一行「提示: N 个目录默认不搜（…）」；③ MCP / `--json` 结果带一条加性字段 `excluded_hint`（`schema_version` 仍为 3）。只在「零命中且本次 `roots` 与排除前缀有交集」时出现，命中或有结果时不会出现。`--no-prune` 只关「系统大头目录」剪枝，**不会**顺带放开临时/缓存排除（那是 `--include-excluded` 的职责）。

---

## 🧩 系统底栏集成（Windows）

Rust Seek 把系统底栏（任务栏）的搜索接管过来，以「系统式面板」形态运行——看不到任何"软件"：

- **系统式面板** — 呼出时是**无边框**搜索面板，从任务栏上方居中浮现；**不进任务栏、不进 Alt+Tab**；**点到别处自动收起**（300ms），与系统自带搜索行为一致
- **Win+S 接管** — 启动时尝试抢占系统搜索热键 `Win+S`，成功后按 Win+S 直接呼出（被占用时自动降级，设置里显示状态）
- **全局热键呼出** — 默认 `Alt+Space`，任意界面按下即呼出/隐藏（预设：`Alt+Space` / `Ctrl+Alt+Space` / `Ctrl+Alt+S`）
- **隐藏原生任务栏搜索框** — 一键隐藏 Windows 自带搜索框；会记录你原来的显示方式，取消勾选即恢复
- **接管系统搜索设置** — 对应「设置 → 隐私和安全性 → 搜索」：禁用开始/搜索框的 Bing 网络结果、关闭「搜索突出显示」
- **开机自启** — 通过计划任务 `RustSeek`（`schtasks /SC ONLOGON /RL HIGHEST`）在登录时以**最高权限**启动，后台隐藏运行、不占任务栏；提权是为了读 NTFS USN 变更日志做增量索引。托盘可随时关闭；旧版本写的 HKCU\Run 条目会在启用时迁移删除（迁移失败则退回普通权限，增量索引降级）
- **托盘常驻** — 左键图标呼出/隐藏，右键菜单：显示/隐藏、开机自启、隐藏搜索框、退出
- **单实例** — 重复启动会自动唤出已运行的搜索窗
- **Esc 隐藏** — 呼出的搜索窗按 Esc 即回到后台

> 说明：Windows 不允许第三方替换任务栏搜索框本身的 UI（SearchHost 为闭源组件，无搜索提供程序接口），
> 热键接管 + 原生框隐藏 + 无边框面板是系统层面的极限做法，最终体验与系统搜索一致。

设置入口：面板右下角 **⚙**。隐藏搜索框需重启资源管理器（设置里有按钮）生效；排除清单也在设置里改，重启后生效。

---

## 📋 剪切板历史

同一个面板、同一套键盘操作，按 `Ctrl+Shift+V` 切换到「剪切板历史」，把复制过的文本和截图找回来：

- **自动记录** — 监听系统剪贴板，文本与图片（截图/复制的图片）都入库；连续复制同一内容只留 1 条
- **搜索过滤** — 面板顶部输入框按关键字过滤历史，图片按「图片 / image / 宽高」匹配
- **选中即复制** — ↑/↓ 选择，`Enter` 把内容写回系统剪贴板（**不自动粘贴**），到目标程序 `Ctrl+V` 即可
- **单条删除** — `Del` 删除选中条目（图片连文件一起删），重启后仍生效
- **暂停记录** — 面板内「暂停记录」勾选框 / 托盘同名菜单项，一键停止入库（隐私场景）
- **容量自限** — 文本 500 条、图片 200 张，超出淘汰最旧；`history.json` + `images/*.png` 存于 `%LOCALAPPDATA%\rust-seek\clipboard\`，原子写、可直接查看清理
- **热键兜底** — `Ctrl+Shift+V` 被占用时自动降级 `Ctrl+Alt+V`（托盘菜单显示实际热键）；热键失效也能从托盘「剪切板历史」进入

> 关闭面板：`Esc` 或点别处（与搜索面板一致，300ms 失焦收起）。

---

## 🤖 MCP Server（给 AI Agent 用）

同一个 `rust-seek.exe`，加 `--mcp` 就变成 MCP server（stdio + JSON-RPC 2.0），
让 Claude Code / Cursor / 任意 MCP 客户端直接调用本机搜索能力：

```bash
rust-seek.exe --mcp
```

接入 Claude Code：

```bash
claude mcp add rust-seek -- "F:\path\to\rust-seek.exe" --mcp
```

其他客户端的 JSON 配置同理：

```json
{
  "mcpServers": {
    "rust-seek": {
      "command": "F:\\path\\to\\rust-seek.exe",
      "args": ["--mcp"]
    }
  }
}
```

### 工具

| 工具 | 作用 | 关键参数 |
|------|------|----------|
| `search_files` | 按文件名/路径找文件，返回绝对路径 + 大小 + 修改时间 | `pattern`、`roots`、`exts`、`max_results`（默认 100）、`use_index`、`refresh_index`、`fresh` |
| `search_text` | 按内容找（ripgrep 语义，并行、跳二进制、跳大文件） | `pattern`、`roots`、`exts`、`max_files`（默认 50）、`max_matches_per_file`、`use_index` |
| `list_drives` | 列出可搜索的本地磁盘 | — |

`roots` 省略时搜索 MCP server 的工作目录（客户端通常把它设成当前项目），
传 `["C:/","D:/",…]` 才是整盘；`pattern` 默认按正则解释，`regex: false` 走纯文本子串。
默认排除 `<盘>/cache/{temp,tmp,.temp}`；单次查询要放开传 `include_excluded: true`
（对应 CLI 的 `--include-excluded`）。全局开关在 GUI 设置里改（落 `exclusion.json`，重启生效），
优先级与细节见[默认排除口径与逃生口](#-默认排除口径与逃生口)。

`pattern` 的处理跟 GUI 完全一致：先去掉 BOM / 零宽字符 / 首尾空白；
含 `/` 或 `\` 时**按完整路径匹配**（否则只比文件名）。

### 整盘索引

整盘遍历受磁盘元数据 I/O 限制，本机 250 万条目约 **19s**，而且**第二遍一样慢**
（Windows 不会把全部目录元数据留在缓存里）。所以 MCP server 会在首次整盘查询时
在后台建一份文件名索引，之后的同类查询直接走内存：

| 场景 | 耗时 |
|------|------|
| 首次整盘查询（索引在建，本次走遍历） | 受 `budget_ms` 限制，默认 10s 返回部分结果 |
| 索引就绪后，同进程再查 | **0.08–0.12s**（160 万条目全扫） |
| 进程重启后首次查询（从磁盘缓存载入） | **0.12s** |
| 项目内查询（不走索引） | < 10ms |

- 缓存位置：Windows `%LOCALAPPDATA%\rust-seek\index-v1.bin`；macOS/Linux `~/Library/Caches/rust-seek/index-v1.bin`（约 60–590MB，随条目数变化），**每 2 分钟没刷新过就先做一次增量刷新**，24 小时以上才排一次后台整盘重建，7 天后强制重建
- 剪枝只在「卷根下一层」生效：Windows 剪 `C:\Windows`、`Program Files` 等，macOS 剪 `/System`、`/Library`、`/private`、`/usr` 等；项目里的同名目录不受影响
- 常驻内存约 800MB（620 万条）；只存文件（目录只存“路径 + mtime” 用于增量刷新），剪枝规则和普通搜索一致，所以结果集相同

### 增量刷新（v5.0.0）

索引是快照，旧的做法要么整盘重建（19–38s）要么容忍快照变旧（新建文件搜不到）。现在改成**目录级增量刷新**：

- 建索引时顺手记下每个目录自己的 `LastWriteTime`（全盘 30 万目录，约 10MB）
- 刷新时只看目录：**mtime 没变就整棵子树原样复用**，不再枚举、不再逐文件 stat；mtime 变了的目录才重新列一遍
- 全盘 620 万文件 / 30 万目录，脏目录通常几十个，所以一次刷新是**几毫秒到 1 秒**，而不是 19–38 秒

### 目录变更监听（v5.0.0）

光靠 stat 巡还不够：本机 31.7 万个目录，单次 stat 约 30µs（NVMe 上也是这个量级，
主要是文件系统过滤器的成本），全量一轮 ≈ **10s**。挂在搜索路径上不可接受，
而「新建文件要等 10s 才能搜到」在用户看来仍然是「搜不到」。

所以每个本地盘开一个 `ReadDirectoryChangesW` 监听线程（**普通用户权限，不需要管理员**），
系统把增删改名事件直接推过来，只记「哪个目录变了」；查询前的刷新只重枚举这几个目录：

| 场景 | 耗时 |
|------|------|
| 常态：查一个已存在的文件 | **0.04–0.08s**（618 万条目分段并行扫描） |
| 刚新建/删除的文件，立刻再查 | **0.1–0.3s**（事件驱动，无需等待） |
| 新进程（新的一次 AI 会话）首次查询 | **~0.9s**（回放变更日志，见下） |
| 同上，但变更日志缺失/停机过久 | **10–17s**（退回全量 stat 对账，一次性） |

- 监听缓冲区溢出（超忙的盘）或盘数量变化 → 标记需要重新对账，退回全量 stat 巡，保证最终一致
- 监听可信时索引就是当前文件系统的权威视图，零命中直接回「没有」，
  不必再花 20–50s 走一遍全盘遍历

### macOS：FSEvents

macOS 没有 `ReadDirectoryChangesW`，改用原生 FSEvents 做同一套增量维护：

- **目录级事件 + 0.5s 合并**（不开启 `FileEvents`、不轮询），只记「哪个目录变了」
- `FSEventStreamSetExclusionPaths` 在**内核侧**排除 `/System`、`/Library`、`/private`、`/usr`
  以及 `~/Library/{Caches,Containers,Group Containers,Logs,Saved Application State}`；
  系统噪声不会进入用户态，也不会把索引刷新变成永动机
- 持久化 `FSEventStreamEventId`，新进程用 `sinceWhen` 回放停机期间的事件；
  回放完成前不信任索引，只有丢事件（`MustScanSubDirs` 等）才退回一次全量 stat 巡
- 首次升级 / 事件 ID 丢失 / 换启动卷：做一次后台对账（本机 43k 目录，约 0.5–1s），
  随后把当前事件 ID 落盘；此后不再全量巡
- 监听、索引构建/刷新线程降到 `QOS_CLASS_BACKGROUND` + `IOPOL_THROTTLE`，
  用户搜索线程保持前台优先级：后台维护不抢 I/O，搜索速度不变
- 本机实测（8GB Intel）：索引 192,312 文件 / 43,022 目录 / 35MB；
  停机新建的文件重启后 **0.43s** 命中、全程零全量巡；零命中查询 **0.2s** 返回（不再兜底遍历）
- 剪枝口径：Windows 剪盘根 `C:\Windows`、`Program Files` 等；macOS 剪卷根
  `/System`、`/Library`、`/private`、`/usr` 等，外加 `~/Library` 抖动目录；项目内同名目录不受影响

### Windows：后台 I/O 降级

Windows 没有 macOS 那样的 I/O 档位，之前 `qos::set_background()` 在 Windows 上是空实现，
索引巡盘用满 16–32 条线程、按正常 I/O 优先级打盘。机械盘 / 装了杀毒过滤驱动的机器上，
一次整盘巡（31.7 万目录）就能把磁盘队列堆到几十深，整机 I/O 全卡在它后面。

现在 Windows 侧补齐（v5.6.0）：

- **后台线程进「后台处理模式」**：`SetThreadPriority(THREAD_MODE_BACKGROUND_BEGIN)`
  把 CPU 调度优先级降到最低，同时把线程 I/O 优先级降到 Very Low
  （实测 `IoPriorityNormal(2)` → `IoPriorityVeryLow(0)`）；再叠一层
  `ThreadMemoryPriority = MEMORY_PRIORITY_VERY_LOW`，后台扫出来的页缓存不挤前台工作集
- **后台并发封顶**：核数一半、2–8 条（`RUST_SEEK_BG_THREADS` 可调）。队列越浅，前台越不容易被饿死
- **限速**：后台每枚举一个目录按目标速率让出磁盘（`RUST_SEEK_BG_DIRS_PER_SEC`，默认 30000/秒，0 关闭）
- **缓存发布限流**：整份索引约 765MB，之前「有脏目录就每 30 秒重写一次」= 常驻 25MB/s 写盘；
  现在定时发布最小间隔 120 秒（`RUST_SEEK_PUBLISH_SECS` 可调），建库完成仍立即落盘
- **发布节奏（T2.3）**：QoS 进 Eco/Freeze 时**推迟整份发布**（保持脏、零磁盘），Freeze 时每写完
  1 MB 就在块边界让出 2 ms（单次发布累计 ≤ 5 s，`RUST_SEEK_PUBLISH_PAUSE_MS` /
  `RUST_SEEK_PUBLISH_MAX_PAUSE_MS`）；连续推迟 ≥ 600 s 后强制放行一次，保证不饿死
  （`RUST_SEEK_PUBLISH_MAX_DEFER_SECS`）；`RUST_SEEK_PUBLISH_PACE=0` 一键回退旧行为
- **首次建库期限速（v6.2.0）**：`BUILD_PHASE` 期间后台遍历线程封顶 2 条
  （`RUST_SEEK_BUILD_THREADS`）、pace 倍数至少 2（30k → 15k dirs/s，
  `RUST_SEEK_BUILD_PACE_FACTOR`）；建库结束或 panic 自动复位，`RUST_SEEK_BUILD_PACE=0` 回退。
  实测把建库期自身 CPU 从 4.18 核压到 1.72 核（−59%），代价是建库时间约 2×（73 s → 142 s，一次性）
- **前台搜索（含 MCP 与 IDE 触发）**：只降到 `THREAD_PRIORITY_BELOW_NORMAL`，
  并发封顶 16 条——机器保持可用，搜索速度基本不变
- **维护心跳不中断**：维护工作放到独立的后台线程，主循环在它干活期间每 10 秒跳一次心跳，
  避免「全盘巡 + 落盘」被降档后耗时超过 60 秒，被只读进程误判写者已死、各自全量建库

### Windows：后台 I/O 受控化（v5.7.0）

降档只解决「优先级」，不解决「同时有几份重活」。v5.7.0 把「重活」本身收敛到全机唯一：

- **跨进程租约**（`src/lease.rs`）：用独占打开的锁文件表示「本机此刻有人在做重活」，
  Windows `share_mode(0)`、macOS `flock`。进程崩溃 / 被杀由内核**立即**释放句柄——
  没有心跳过期窗口，也不需要续租。两把：`heavy-io`（全盘 stat 巡 / 全量建库）、
  `publish`（整份缓存落盘）。抢不到就跳过这一轮，读者继续用 mmap 快照。
- **全盘 stat 巡一律后台化**：查询线程不再同步做 10–20s 的全盘巡（那会持索引锁、
  用 16 条正常 I/O 线程），改为锁外扫描 + 锁内合并的后台线程，本次先用快照作答。
- **巡盘退避**：监听缓冲区持续溢出时不再「巡 20s / 歇 10s」无限打盘，
  两次全盘巡最小间隔 300 秒（`RUST_SEEK_SWEEP_SECS` 可调）。
- **有界脏页**：发布每写 16MB 就 `flush + fsync` 一次。后台 I/O 优先级只约束
  **本线程发出的** I/O；只 write 不 fsync 时，几百 MB 脏页仍由系统按正常优先级刷盘，
  降档等于白降。
- **建库/巡盘并发降到核数一半、上限 8 条**（用户主动整盘搜索仍是 16 条）。
- **缓存临时文件自清理**覆盖目录下所有 `*.tmp`（原来只认缓存自己的临时文件）。
- 实测：v5.7.0 安装版启动预热完成后稳态 **磁盘 0.9%（峰值 2%）、队列 0.03**，
  后台维护不再出现「磁盘 100%」。

### 搜索正确性（v5.8.0）

- **目录也进索引条目表**（缓存格式 v7）：以前只把文件写进 `items`，目录仅进 `dirs`
  表（供增量判断），于是整盘/单盘按文件名搜索**永远搜不到文件夹**——而走遍历的
  路径能找到，两条路径结果集分叉。现在目录与遍历口径一致，`size` 恒为 0，
  最高位当「这是目录」标记（不把 32 字节的 `Item` 撑大）；MCP 结果带 `is_dir`，
  GUI 用 📁 图标；带后缀筛选（`exts` / GUI 类型下拉）时目录不参与匹配。
- **「有未发布变更」标记**：写者把变更应用进内存后写 `dirty-since` 时间戳，
  发布成功才清掉。只读读者拿它和缓存快照的 `built_unix` 比，就知道
  「写者活着 ≠ 缓存是新的」——快照之后有没发布的增删改名时，零命中不再当权威结论
  （写者定时发布有 120s 下限，以前这段时间读者会静默回「没有」）。
- **兜底遍历有界**：索引完整但可能过期的零命中，MCP 侧整盘兜底遍历限 20 秒
  （原来 60 秒），超时如实返回 `timed_out` / `index_stale`；要绝对最新可显式
  `fresh:true` + 更大 `budget_ms`。
- **无 BOM 的 UTF-16 文本**（PowerShell 重定向输出、`reg query` / `typeperf` /
  `wmic` 的产物、部分 .log/.csv）不再被判成二进制：按「奇数位大量 0」嗅探 LE/BE
  再解码，整类文件从「搜什么都是 0 命中」变成可搜。
- **单文件匹配条数上限 500**：全命中的超大日志以前会把每条匹配都挂上下文行，
  内存能到 GB 级；现在收集阶段就封顶（调用方默认只要 5 条/文件）。
- 实测：安装版本索引条目 2,152,090 → 2,607,235（+455k 目录），
  `search_files{pattern:"^cache$",roots:["F:/"]}` 68ms 返回 5 个 `is_dir:true` 目录；
  新建目录在写者发布后可从索引命中，删除后同一发布周期内消失。

### 只读进程的秒级新鲜度：journal 回放（v5.9.0）

写者（GUI）定时发布有 120s 下限，只读进程（`--mcp`）只 mmap 旧缓存，于是
「新建文件 2 分钟内查不到」是默认形态，零命中只能退回整盘遍历（20s+）。

- **写者日志生命周期修复**：`journal-v1.txt` 原本在发布时被删，但进程内
  `JOURNAL_READY` 没复位 → 后续 append 写出**没有头部**的日志，读侧 `journal_replay`
  永远头部对不上，每个新进程都白做一次全盘 stat 巡。现在发布成功后把日志头
  重置为这份缓存的 `built_unix`，下一次 append 会写回正确头部。
- **reader journal 回放**（`index::journal_overlay`）：日志里就是「这份缓存写就之后
  哪些目录变过」。只读进程在「索引可能过期」时先枚举这几十个目录（限 2000 个、
  按查询 roots 过滤、剪枝/隐藏目录跳过），几百毫秒内补上新建/改名结果，
  结果标 `source:"index+journal"`、`index_stale:true`。只有日志不可用时才退回
  有界整盘遍历（20s）。
- 实测：新建目录后写者一刷新，reader 查询即从 `index+journal` 命中（不再等 120s
  发布、也不再付 20s 整盘遍历）。

### 输入即搜（v5.10.0）

- **整机范围也能输入即搜**：以前整机必须按回车（全盘按 150ms 重扫只会空跑）。
  现在整机查询走内存索引（几十到几百毫秒），索引预热完成后开启实时搜索；
  索引还没就绪（刚启动 / 无缓存）时仍维持回车触发，避免退化成整盘遍历。
- **stale-while-revalidate**：实时搜索保留上一轮结果直到新结果到达，不再每敲一个字
  结果区闪一次空白。
- **实时搜索绝不触发整盘遍历**：索引可能过期时只回放写者日志里变过的目录（几十毫秒），
  给「索引快照 / 索引+变更日志」标记；只有显式搜索（回车 / 点按钮）才做深度兜底。

### 正确性与 MCP 健壮性（v5.10.0）

- **`use_index` 的根没被索引覆盖**（隐藏目录 / 被剪枝的树 / 索引撞上限）：结果标
  `index_complete:false` 并回退遍历补齐。以前会回「0 条 + complete:true」的假权威。
- **不可读根**（权限 / 系统卷）：MCP 结果新增 `unreadable_roots`，不再静默给 0 条。
- **`search_text` 遍历兜底结果**补齐 `index_complete` / `index_stale` / `index_maybe_stale`
  字段，调用方能区分「索引结论」和「遍历结果」。
- **cp1252 / Latin-1 文本**：GBK 解不动时用 windows-1252 兜底，非 ASCII 关键词
  （café 之类）不再整类 0 命中。
- **MCP 服务端健壮性**：stdin 出现非法 UTF-8 时按字节读 + lossy 解码，不再**静默退出**
  （PowerShell 管道按控制台代码页写就会踩到）；支持 JSON-RPC 批量数组请求。

### 多选与导出（v5.11.0）

- **多选**（Everything 式）：`Ctrl+点击` 切换选中、`Shift+点击` 从锚点选区间、
  `Ctrl+A` 全选可见结果、`Ctrl+C` 复制选中路径；选中行高亮，工具栏显示「已选 N 条」。
- **导出**：工具栏 / 右键菜单可导出选中结果（无选中时导出全部显示结果）为
  **CSV / TSV / JSON**（按保存文件名的扩展名决定），CSV 字段做标准转义。
- **排序方向**：排序按钮旁新增「↑ 升序 / ↓ 降序」切换（路径默认升序，
  时间/大小默认降序），方向写进 prefs 持久化。

### Everything 风格查询语法（v5.12.0）

工具条新增 **🔤** 开关（仅「文件名」模式）；MCP `search_files` 传 `syntax: true`
使用同一套语法：

- **空格 = AND**：`cargo lock` 要求文件名/路径同时含两个词；
  **`|` = OR**：`LICENSE | README`；
  **`!` 或 `-` 前缀 = NOT**：`*.toml !Cargo`；
  **`"a b"`** 引号短语保留空格；
  **`*` / `?`** 通配符（整串锚定、不跨 `/`）：`*.toml`、`report?.docx`。
- 无通配符的词是**子串匹配**（大小写默认不敏感）；含 `/` 或 `\` 的词匹配**完整路径**
  （`src/main.rs`）。
- **字段宏**（v5.13.0）：
  - `ext:rs` / `ext:rs,toml` —— 按扩展名过滤（不含点、大小写不敏感、逗号并列；
    可与其他条件组合，如 `foo ext:rs`、`ext:log !tmp`）；
  - `name:docs` —— 强制只匹配文件名（不因含 `/` 被当成路径）；
  - `path:docs/report` —— 强制匹配完整路径。
  - `C:\x`、`C:/x` 这类盘符路径不会被误判成字段；引号里的 `"ext:rs"` 按字面量处理。
- 简单字面量（单组、单正项、无通配/路径/字段宏）自动退化成单正则，仍走索引的字面量快路径；
  其余组合走通用匹配器，索引扫描 / 日志回放 / 遍历三处共用同一份判定。
- 单测 18 项（引号、未闭合引号、通配符锚定/不跨分隔符、OR、否定、路径词、大小写、
  字段宏、as_simple_literal 降级规则、孤立算子容错等）。

### 命令行搜索 `seek.exe`（v6.0.0，ES.exe 风格）

发布包里除 `rust-seek.exe`（GUI/托盘）外还有 **`seek.exe`**：**console 子系统**，
PowerShell / cmd 会正常等待、能捕获 stdout、退出码可判断，适合脚本与 Agent。

```powershell
seek --search "Cargo.toml" --roots F:/projects --json
seek --search "*.rs !test" --syntax --machine --max 20
seek --search "ext:log" --syntax --count
seek --grep "fn main" --roots F:/projects/rust-seek --exts rs
seek --machine --search "*.mp4" --syntax --json
```

- 与 GUI / MCP **同一套索引与搜索实现**：语法、`exts`、预算、`source` /
  `index_stale` / `index_complete` 等可信度字段完全一致。
- **默认只搜当前目录**：`--search` / `--grep` 不传 `--roots` 和 `--machine` 时，搜索根就是进程的工作目录；要整机加 `--machine`，要指定范围加 `--roots F:/projects,D:/work`。
- 默认按**正则**解释 pattern；`*.mp4`、`报告?.docx` 这类通配符要加 `--syntax`（Everything 语法）或 `--literal`，否则会报 `invalid regex`（错误提示里的 `regex:false` 是 MCP 参数名，CLI 对应 `--literal`）。
- 默认排除口径见[默认排除口径与逃生口](#-默认排除口径与逃生口)；单次查询要搜被排除的目录，加 `--include-excluded`。该开关**强制走遍历**（索引里没有这些目录），比索引慢，所以没显式传 `--budget` 时默认预算自动从 10 s 放宽到 **30 s**；需要更久再加 `--budget <毫秒>`。
- 退出码：**0 = 有结果 / 成功，1 = 无结果，2 = 用法或搜索错误**。注意 **`--install-mcp` 在没有可用客户端配置时同样返回 2**（表示「没有可写目标」，不是搜索失败），脚本不要把 2 一律当成执行出错。
- 默认输出一行一个路径（可管道）；`--json` 输出完整 payload；`--count` 只输出数量。
- CLI 进程**只读**（`RUST_SEEK_READONLY`）：绝不会变成索引写者、不会在退出时留下
  半成品缓存文件；GUI 在跑时直接 mmap 共享索引，整盘查询约 1 秒。
- `rust-seek.exe` 也接受同样参数，但它是 `/SUBSYSTEM:WINDOWS`：PowerShell 直接调用
  不会等待、拿不到退出码（脚本请用 `seek.exe`）。


### 变更日志（v5.0.0）

监听只在进程活着时有效。新进程启动时，「上次退出到现在」发生了什么并不知道——
旧做法是启动后做一次全量 stat 对账（31.7 万目录约 10–15s），于是**每次新开会话的第一次搜索都要等十几秒**。

现在把监听收到的变更顺手记进一个小日志（`%LOCALAPPDATA%\rust-seek\journal-v1.txt`）：

- 文件头记着「对应哪一份缓存」（缓存的 `built_unix`）；每行一个变过的目录
- 新进程载入缓存后直接**回放日志**，只重枚举这几个目录，代价毫秒级 → 首次查询 **10–17s → 0.9s**
- 只追加不重写：整批事件一次 `write`，代价与变更量成正比、与索引规模无关（实测 2100 条 / 159KB）
- 缓存重建时日志自动删除（新缓存意味着空窗归零），头部对不上也自动作废
- **只信任「头部匹配 + 最近 120s 内还被写过」的日志**：否则说明这段空窗没有进程在看盘，
  直接退回全量对账——宁可多花 10s，也不给假阴性
- 日志里若出现盘符根（`D:`），说明盘根下直接有增删，回放它等于重扫整盘，同样退回全量对账
- 秒级 mtime 有“同一秒内新建又删除”的盲区，所以 mtime 距本次刷新不足 2s 的目录一律重新枚举（宁可多枚举一个目录，不漏一个文件）
- 新路径只往路径池尾部追加，旧偏移全部保留，不重拷 590MB 文本；被删条目留下的空洞累计超 25% 才整理一次
- 刷新丢掉超过 20% 条目时判定枚举出了系统性问题（盘没就绪 / 权限），直接放弃本次刷新、继续用旧快照
- **索引有条目上限（默认 800 万，`RUST_SEEK_MAX_ENTRIES` 可调）**：超大机器撞上限时索引只能覆盖一部分目录，
  响应里 `index_complete: false`。此时整盘查询会自动回退真实遍历并合并两边结果（`source: "index+walk"`），
  不会把「索引里没有」当成「文件不存在」；回调没显式给 `budget_ms` 时这条兜底遍历的预算放宽到 60s。
  想把上限调小省内存（每 100 万条约 75MB）就设 `RUST_SEEK_MAX_ENTRIES`。
- 条目按路径排序，子目录查询用二分定位区间，只扫那一段：`use_index: true` 可让任意大目录也走索引
- 扫描按 64k 条目切块、多线程并行（块数远大于线程数，天然负载均衡）；
  截断时先按路径排序再取前 N 条，保证同一查询的结果集稳定可复现
- **整盘内容搜索也走索引**：`search_text` 的 `roots` 是盘符根且带 `exts` 时，先从索引取候选文件
  （按扩展名筛，通常只剩几千个），再并行读这些文件，跳过十几秒的目录遍历。
  实测 F 盘搜 `.tex` 内容：遍历 **12.0s** → 索引 **0.32s**（92 个候选文件）
- GUI 的「整机 / 单盘 + 文件名」搜索同样走索引（状态栏标「· 索引」）；指定目录仍走遍历
  （索引建库时剪掉了系统与噪声目录，所以只有同样剪枝的口径能走索引；单盘走索引后
  `D:` 盘实测 **28.6s → 0.1s**。如果你关掉「跳过系统目录」开关，会自动降级回遍历以保持结果集一致）
- `refresh_index: true` 强制重建，本次调用仍走遍历
- 响应里的 `source`（`index` / `index+walk` / `walk`）、`index_age_ms`、`index_built_at`、`index_entries`、`index_complete`、`index_incomplete_dirs` 说明数据来源、新鲜度与覆盖范围

### 为速度做的取舍

- **命中上限一到就掐断遍历**：`max_results` / `max_files` 满足后返回 `Step::Quit`，不等全盘走完
- **整棵剪枝**：默认跳过 `node_modules`、`.git`、`target`、`__pycache__`、`WinSxS`、回收站等，可用 `skip_dirs` 追加
- **系统目录默认剪掉**：盘符下的 `C:\Windows`、`Program Files`、`ProgramData` 等大头目录整棵跳过，`prune_system: false` 可关闭
- **不跟随符号链接**：碰到失效 junction 不会卡在 SMB 超时上
- **时间预算**：`budget_ms`（默认 10000，0 为不限）到期返回部分结果并标 `timed_out: true`，不让 Agent 干等
- 响应自带 `scanned` / `elapsed_ms` / `truncated`，模型能判断结果是否被截断

实测（本机 4 盘、约 250 万条目）：源目录内 `search_text` 约 **7ms**；F 盘搜文件名取 3 条 **236ms**（扫 8.4 万条后提前退出）；
整盘索引就绪后任意文件名查询 **0.1s 量级**；整盘无索引冷启扫描约 **19s**。

---

## 📸 Screenshot

![Rust Seek 主界面：文件名/内容一起搜，结果按文件分组、命中行高亮](docs/media/screenshot.png)

同一次搜索里比对文件名与文本内容，命中的行就地高亮；结果按文件分组，可按路径、修改时间、大小排序。

---

## 📥 Download & Run

1. Go to [Releases](../../releases)
2. Download the zip for your machine:
   - `rust-seek_<version>_windows_x64.zip` — Intel / AMD 64-bit (most PCs)
   - `rust-seek_<version>_windows_arm64.zip` — Windows on ARM (Snapdragon 等)
3. Unzip and double-click `rust-seek.exe` — that's it. 首次启动会在后台建整机索引（约几分钟），期间搜索走遍历、较慢
4. 脚本 / AI 用包里的 `seek.exe`（console 子系统，能给 stdout 和退出码），用法见下文「命令行搜索 `seek.exe`」

> **SmartScreen**：发布包未做代码签名，首次运行可能弹「Windows 已保护你的电脑」。点**更多信息 → 仍要运行**即可；企业环境可用 SmartScreen/AppLocker 白名单放行。

Releases are built automatically by GitHub Actions on every `v*` tag, with the app icon and version info embedded in the executable.

### 自动更新（v5.1.2）

程序启动 30 秒后会在后台读取一次 GitHub Releases 上的 `latest.json`（只在启动时查，不轮询）：

- 只比较版本号，不上传任何本地信息；
- 发现新版本弹系统对话框，只有点「是」才下载；点「否」记住该版本，同一版本不再打扰；点 X 只算这次不问；
- 下载后按清单里的 SHA-256 校验，新 exe 先落到同目录临时名再原子替换，写到一半失败会自动回滚旧版；
- 替换完成后主动释放单实例锁并直接拉起新进程，更新后程序会自己回到托盘；
- 清单里缺本机架构时不会弹窗打扰；
- 替换后若程序自报版本仍是旧的（发布包版本号漏改），同一版本不再重复下载。

每次检查、决策和失败都会追加到 `%LOCALAPPDATA%\rust-seek\update.log`，「到底有没有在检查」可以直接看日志。

更新流程见 [docs/archify/auto_update_workflow.html](docs/archify/auto_update_workflow.html)。可用环境变量 `RUST_SEEK_NO_UPDATE=1` 关闭检查。

> ✅ No .NET, no Java, no Python, no Visual C++ Redistributable required.
> Works on Windows 10 and above.

---

## 🛠️ Build from Source

Requires [Rust](https://rustup.rs/) (stable toolchain).

```bash
git clone https://github.com/yourname/rust-seek
cd rust-seek
cargo build --release
# Binary at: target/release/rust-seek.exe
```

The release build enables full LTO and maximum optimization (`opt-level = 3`), producing a small, fast binary. On Windows, `build.rs` embeds `assets/rust-seek.ico` plus version metadata into the executable via `winresource`.

Icon assets are generated by `assets/make_icon.py` (requires Pillow): `python assets/make_icon.py` rewrites the `.ico` / `.png` files; commit them together.

---

## 🏗️ Architecture

`src/` 共 24 个模块，按职责分组（全部在 `src/` 下）：

| 分组 | 模块 | 职责 |
|------|------|------|
| **入口 / GUI** | `main.rs` | 进程入口、窗口装配 |
| | `lib.rs` | 导出可被 `seek.exe` 与单测复用的库接口 |
| | `app.rs` | egui 界面、搜索编排、结果渲染、索引维护主循环 |
| | `preview.rs` | 右侧预览抽屉的内容读取器（UI 线程零文件 I/O） |
| | `clipboard.rs` | 剪切板历史：Win32 监听 + 本地存储 + 回填 |
| | `frecency.rs` | 常用度（frecency）排序与置顶 |
| | `fuzzy.rs` | 文件名容错：拼音首字母/全拼/路径缩写/子序列 |
| | `icon.rs` | 编译期嵌入的应用图标 → 窗口 / 托盘 RGBA |
| | `perf.rs` | 轻量帧计时（隐藏态空闲 CPU / 帧 P95 的可机测验收） |
| **搜索 / 索引** | `searcher.rs` | 核心搜索引擎：mmap I/O、regex 匹配、二进制探测、目录剪枝名单 |
| | `fastwalk.rs` | 并行目录遍历（Win32 `FindFirstFileExW` + `FIND_FIRST_EX_LARGE_FETCH`） |
| | `index.rs` | 整机文件名索引 + 磁盘缓存 + 增量刷新 + journal 回放 |
| | `usn.rs` | NTFS USN 变更日志（拿不到管理员权限时回退全盘 stat 巡） |
| | `ql.rs` | Everything 风格查询语法（AND/OR/NOT/通配/字段宏） |
| | `rank.rs` | 相关性排序（纯函数、无 I/O） |
| **CLI / MCP** | `cli.rs` | `--search` / `--grep` / `--stats` / `--install-mcp` 等 CLI 入口 |
| | `mcp.rs` | MCP server（`--mcp`）：stdio JSON-RPC、工具 schema、遍历编排 |
| | `mcp_output.rs` | MCP 输出契约 v3 渲染（结果集 → 文本，可单测） |
| | `mcp_install.rs` | `--install-mcp`：把 rust-seek 注册进各 AI 客户端配置（幂等/备份） |
| **系统集成 / 运行时** | `integration.rs` | 全局热键、托盘、开机自启（计划任务）、任务栏搜索接管 |
| | `lease.rs` | 跨进程「重型 I/O 租约」（全盘巡/发布同一时刻只允许一份） |
| | `qos.rs` | 后台 I/O 优先级 + 自适应 QoS 状态机（Turbo/Balanced/Eco/Freeze） |
| | `telemetry.rs` | 系统遥测采样（CPU/内存/供电/空闲/全屏） |
| | `updater.rs` | 自动更新：查 Releases → 确认 → 下载 + SHA-256 校验 → 替换重启 |

| Component | Technology | Why |
|-----------|-----------|-----|
| GUI framework | `egui` / `eframe` | Immediate-mode, native, no Electron |
| Directory traversal | Win32 `FindFirstFileExW` (fallback: `ignore`) | 一条记录不再一次系统调用，文件名/大小/时间一次带回 |
| Whole-drive index | `std::sync` + flat string arena | 常驻进程重复整盘搜索从 19s 降到 0.1s |
| File reading | `memmap2` | OS-level memory mapping for large files |
| Pattern matching | `regex` | Rust's standard regex engine, DFA-based, very fast |
| Folder dialog | `rfd` | Native OS file picker |

---

## ⚡ Performance

Rust Seek 用与 `ripgrep` 同款的 Rust `regex` 引擎做匹配，但目录遍历是自研的并行实现（`src/fastwalk.rs`，逐条记录不再一次系统调用）——足以对标最快的搜索工具。On a modern machine:

- Searches a **100,000-file codebase** in under **2 seconds**
- Handles **files up to 10 MB** with memory-mapped I/O
- Scales linearly with CPU cores — the more cores, the faster

---

## 🗺️ Roadmap

- [ ] Context lines (show N lines before/after each match)
- [x] Search scope & file type filter (整机 / 单盘 / 指定目录 + 文档·图片·视频·音频·代码·压缩包 / 自定义后缀)
- [x] MCP server (`--mcp`) so AI agents can drive the same search engine
- [ ] Replace mode (find & replace across files)
- [ ] Search history
- [ ] Dark / light theme toggle

---

## 📄 License

MIT © 2024 XinwangTao · 完整条款见 [LICENSE](LICENSE)
