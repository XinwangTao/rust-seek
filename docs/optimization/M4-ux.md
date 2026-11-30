# M4 · 用户友好与易用性方案

> 验收门槛：UI 单帧 P95 ≤ 16 ms（60fps）且搜索/预览不阻塞主线程；纯键盘完成「呼出→输入→预览→打开/复制」；拼音与路径缩写用例表 100% 命中；核心排序/匹配逻辑有单测。
> 依赖：M2 四档 QoS（三档预设映射）、M1.4 `index::stats()`（状态胶囊、qos_level）；基线 [baseline.md](./baseline.md)，验收规范 [acceptance.md](./acceptance.md)。
> 状态（2026-11-30）：M1/M2/M3 均未实施。T4.1–T4.5、T4.7 不依赖 M1/M2，可立即开工；T4.6 在 M2 落地前用现有 qos 静态旋钮降级并如实标注。

## 1. 现状与证据

### 1.1 窗口形态与系统集成（`src/main.rs` / `src/integration.rs`）

- 主窗口 900×600、最小 600×400（main.rs:97-101）；底栏面板模式 720×560（integration.rs:17-18），停靠在主屏工作区底边居中（`bottom_center_position`，integration.rs:139-155）；工具窗口 + 无边框由 Win32 样式直接改（`win_set_tool_window` / `win_set_frameless` / `ensure_panel_style`，integration.rs:230-268）。
- 全局热键 3 个预设 `Alt+Space / Ctrl+Alt+Space / Ctrl+Alt+S`（`hotkey_presets`，integration.rs:393-400）；启动时尝试抢占 Win+S（integration.rs:427-429）；剪切板历史热键 `Ctrl+Shift+V`，被占用降级 `Ctrl+Alt+V`（integration.rs:431-444）。
- 托盘菜单：显示/隐藏、剪切板历史、暂停记录、开机自启、隐藏任务栏搜索框、退出（`setup_tray`，integration.rs:496-528）。
- 单实例：命名互斥体 + 唤出事件（`notify_existing_or_claim` / `spawn_show_watcher`，integration.rs:336-388）；开机自启走计划任务（最高权限，读 USN 需要），integration.rs:736-793。
- 面板行为：失焦 300 ms 自动收起（app.rs:1620-1642）；`Esc` 搜索中取消、否则收起（app.rs:1612-1618）；窗口隐藏后 repaint 停摆，靠 Win32 直呼出恢复（app.rs:2200-2204）。

### 1.2 搜索面板结构（`App::update`，app.rs:1458-2205）

- **顶部工具栏** `TopBottomPanel::top("toolbar")`（app.rs:1767-2010）：
  - 第一行：搜索框（宽 230 px）+ 历史下拉（app.rs:1822-1833）+ `🔍 搜索 / ⏹ 取消 / ⏬ 深搜`（1835-1848）+ `Aa`（忽略大小写）/ `F`（纯文本）/ `🔤`（Everything 语法）三个 checkbox（1851-1873）+ 模式切换 `🗂 文件名 / 📄 文本`（1878-1888）。
  - 第二行：范围 `整机 / 各盘 / 目录`（1892-1930）+ 目录路径输入框与 📁 选择（1931-1960）+ 类型 ComboBox（文档/图片/视频/音频/代码/压缩包，1963-1979）+ 后缀输入框（1981-2000）。
  - 正则错误/路径错误以彩色小字内联显示（app.rs:2003-2008）。
- **底部状态栏** `TopBottomPanel::bottom("status")`（app.rs:2013-2034）：spinner + 一个自由文本 `self.status` + 收起/剪切板/设置按钮 + 当前热键标签。
- **结果区** `CentralPanel`（app.rs:2037-2198）：
  - 空态提示（2038-2043）；结果工具条：文本模式全部展开/折叠、复制全部路径、已选 N 条与复制/导出/清除、截断告警、`显示 x/y`（2046-2079）；过滤框 + 排序键 `路径/修改时间/大小` + 升降序（2081-2115）。
  - 列表用 `ScrollArea::vertical().show` 逐行构建（app.rs:2126-2153），每行 `render_result`（app.rs:2394-2543）：图标 + 文件名链接 + 父目录 + 大小 + 修改时间；普通点击 `open::that` 打开（2448-2458）；Ctrl/Shift 多选；文件名模式行内高亮（2461-2466）；右键菜单：在文件夹中显示 / 打开 / 复制路径 / 复制文件夹路径 / 选中 / 复制选中路径 / 导出（2468-2496）。
- **键盘操作**：`↑/↓` 移动选中（1689-1710）；`Ctrl+A` 全选可见（1718-1727）；`Ctrl+C` 复制选中路径（1728-1742）；`Enter` 打开选中项、无结果时触发搜索（1743-1764）；`Esc` 取消/收起；文件名模式输入即搜（150 ms 防抖，整机范围需索引就绪，app.rs:1644-1664）。
- **设置窗口** `show_settings_window`（app.rs:2209-2376）只有「系统集成」类设置（热键、Bing 结果、搜索突出显示、开机自启、隐藏任务栏搜索框、系统目录剪枝、停靠面板）；排序/语法/后缀/类型/范围等其它 prefs 分散在各控件里「改动即写」（如 app.rs:2097-2113、1973-1979、1989-1994），没有统一设置页。
- **剪切板面板**（独立帧 `update_clipboard`，app.rs:777-1006）：顶部过滤/暂停/返回，列表已用 `show_rows` 虚拟化（app.rs:921），缩略图纹理与失败缓存 `failed_thumbs`。

### 1.3 已知摩擦（每条对应 §3 任务）

| # | 摩擦 | 证据 | 任务 |
|---|---|---|---|
| F1 | 无预览：结果行只有一行元数据，文本模式只显示命中行 ±1 行上下文（app.rs:2499-2540；上下文来自 searcher.rs:9-15 的 `Match.context_before/after`），无法直接看整个文件/图片/目录子项，必须外部打开 | 上述行号 | T4.2 |
| F2 | 无 frecency/置顶：`Prefs` 无使用频率字段（app.rs:255-289）；`SortKey` 只有 路径/修改时间/大小（app.rs:98-104、164）；打开文件不记录 | 同上 | T4.3 |
| F3 | 无拼音/模糊：匹配计划只有 `FilePlan::Regex` 与 `FilePlan::Syntax`（app.rs:109-112），无拼音模块（lib.rs:5-19） | 同上 | T4.4 |
| F4 | 状态语义不清：一个 `self.status` 字符串同时承载「搜索中/结果统计/索引可信度后缀/操作反馈」（app.rs:1549-1565、1292-1301、1739-1741）；索引可信度只在完成那一刻拼进文本，之后不可见 | 同上 | T4.6 |
| F5 | 设置分散：见 §1.2 最后两条；用户找不到排序/复制语义/性能档 | 同上 | T4.6 / T4.5 |
| F6 | 结果列表未虚拟化：`MAX_RESULTS = 2000`（app.rs:92），结果区每帧逐行构建至多 2000 行控件（app.rs:2126-2153），而同一窗口的剪切板面板已用 `show_rows`（app.rs:921） | 同上 | T4.1 |
| F7 | 无帧耗时观测：`update` 内无帧计时/埋点，acceptance.md 的「UI 单帧 ≤16 ms」当前无法机测 | 同上 | T4.1 / T4.8 |
| F8 | 动作能力靠右键：打开/所在目录/复制路径等只有右键可达（app.rs:2468-2496）；`Ctrl+C` 固定复制路径（1728-1742），不能把文件对象粘到资源管理器 | 同上 | T4.5 |

### 1.4 可直接复用的底座

- `SearchResult`（searcher.rs:17-24）：`path / win_path / icon / matches / file_size / modified`；`Match`（searcher.rs:9-15）含 `ranges` 与上下文。
- 图片解码/缩放：`clipboard::load_png_rgba`（clipboard.rs:649）、`downscale_rgba`（clipboard.rs:788）、`set_clipboard_text/image`（clipboard.rs:329/360）；Cargo 已有 `png` 0.18，无通用 image 解码。
- 剪贴板面板的虚拟化/缩略图/LRU 失败缓存模式（app.rs:917-1006）可直接套用到预览抽屉。
- 设置持久化：`Prefs` + 原子写（app.rs:255-321），加带 `serde(default)` 的字段向后兼容。
- 高亮渲染 `render_highlighted`（app.rs:2556）可直接用于预览命中行。

## 2. 设计

### 2.1 预览抽屉（T4.2）

- 右侧 `SidePanel("preview")`，宽 300–520 px 可拖拽；`Space` 或工具栏「眼睛」按钮开关；选中项变化即刷新。内容按类型：

| 类型 | 内容 | 上限 |
|---|---|---|
| 文本/代码 | 前 200 行 monospace + 命中行高亮（复用 `render_highlighted`） | 读 256 KB |
| 图片 | 缩略图（最长边 320 px） | 解码 ≤ 64 M 像素 |
| 目录 | 前 200 个直接子项（名称/大小/类型） | 200 项 |
| 其他/二进制 | 元数据卡片 + 不可预览原因 | — |

- **异步**：新增 `src/preview.rs`，worker 线程 + mpsc；请求带 `generation`，选中变化 ++gen，旧响应丢弃；LRU 缓存 16 项（key = path + mtime + size），内存上限 8 MB。UI 线程只查缓存/发请求，**零文件 I/O**。
- 图片解码：PNG 走 `clipboard::load_png_rgba`；JPEG/BMP/WEBP/ICO 走 Windows Shell `IShellItemImageFactory`（Cargo.toml 给 windows-sys 增加 `Win32_UI_Shell`、`Win32_Graphics_Gdi` feature），失败则回退「元数据 + 图标 + 原因」，不静默。缩略图以 `egui::TextureHandle` 缓存（生命周期同 `ClipUi.textures`）。
- 不阻塞：worker 完成后 `ctx.request_repaint()` 一次；预览打开时每帧成本只与可见项数量相关。

### 2.2 Frecency 排序与置顶（T4.3）

- 新增 `src/frecency.rs`：`Entry { score: f32, last_unix: u64, count: u32, pinned: bool }`；`FrecencyStore { version, enabled, entries: HashMap<String, Entry> }`；JSON 存 `%LOCALAPPDATA%\rust-seek\frecency.json`（与 prefs 同目录，`dirs::data_local_dir()`）。
- 纯函数计分（可注入 clock）：每次打开 `score += weight(now - last_visit)`，权重按 1h=100 / 1d=70 / 1w=40 / 1mo=10 分桶；`score` clamp 10000；容量 ≤ 5000 条，超限按 score 升序淘汰（pinned 永不淘汰）。
- 记录时机：打开（Enter/双击/右键打开）与「在文件夹中显示」；不记录纯搜索命中（避免污染）。
- 写入防抖 5 s + 原子写（复用 prefs 的 tmp+rename 模式，app.rs:316-321）。
- 排序：新增 `SortKey::Relevance`（默认）：`score = 匹配质量（与 M3 同名规则）+ frecency_boost + 时近性`；pinned 强制置顶（▷ 图标）。显式选「路径/时间/大小」仍按旧逻辑（app.rs:550-573）。设置项：记录开关（默认开）、清空记录、恢复默认排序。
- 隐私：文件本地明文；清空即删除文件；关闭开关后不读写、不参与排序。

### 2.3 拼音首字母 + 路径缩写（T4.4）

- 新增 `src/fuzzy.rs` + `src/pinyin_table.rs`（只读数据表）：`pinyin_initial(c) -> Option<char>` 二分查表（GB2312 6763 常用字，约 34 KB 静态表，由 `tools/gen_pinyin_table.py` 离线生成并记录数据来源/许可证；表未生成时功能关闭，不影响现有匹配）。
- **匹配模式互斥表（按顺序判定，避免语义漂移）**：

| 条件（自上而下首个命中） | 匹配方式 |
|---|---|
| `🔤` 语法开 | 走 `ql.rs`，拼音/缩写不可用（开关置灰） |
| `F` 未勾（正则模式） | 正则，不启用拼音/缩写 |
| 模式含 `/` 或 `\` | 路径段缩写：按段子串顺序匹配，最后一段匹配文件名（忽略扩展名） |
| 拼音开关开且不含路径分隔符 | 文件名首字母序列匹配（CJK 取首字母、ASCII 保留原字）或原字面子串，二者 OR |
| 其余 | 现状子串匹配 |

- 示例：`zs` → 中搜/助手；`gz` → 工作/规则；`rs/src/app` → `rust-seek/src/app.rs`。明确**不做全拼**（歧义大，留给后续）。
- 统一实现：`fuzzy::matches_name(name, pattern, opts)` 供 GUI、MCP/CLI 共用；先抽取既有两处重复的 `FilePlan/FilePlanMatcher`（app.rs:109-134 与 mcp.rs:279-309）到 searcher/ql 层再接线，禁止再复制一份。

### 2.4 动作面板（T4.5）

- 结果区底部（或选中行下方）出现动作条，全部有快捷键；`?` 打开快捷键表：

| 动作 | 快捷键 | 实现 |
|---|---|---|
| 打开 | `Enter` / 双击 | 现状 `open::that`（app.rs:1758、2456） |
| 在文件夹中显示并选中 | `Ctrl+Enter` | 现状 `reveal_in_explorer`（app.rs:2671） |
| 复制路径（多行） | `Ctrl+Shift+C` | 现状 `selected_paths_text`（app.rs:589-595） |
| **复制文件对象** | **`Ctrl+C`** | 新增 `clipboard::set_clipboard_files(&[String])`（CF_HDROP：DROPFILES + UTF-16 路径列表 + 双 \0 结尾；参考 `set_clipboard_text` 的 Win32 句柄写法，clipboard.rs:329-360） |
| 复制文件内容（文本 ≤1 MB） | `Ctrl+Alt+C` | 复用 searcher 解码 |
| 在终端打开 | `Ctrl+T` | `wt.exe -d <dir>`，失败回退 `powershell -NoExit -Command Set-Location` |
| 预览开关 | `Space` | T4.2 |
| 置顶/取消置顶 | `Ctrl+P` | T4.3 |

- `Ctrl+C` 语义变更（复制路径 → 复制文件对象）须在状态栏与 README 明示，并给兼容开关 `prefs.copy_path_on_ctrl_c`（默认 false = 新语义）。这是本里程碑唯一有意破坏的操作语义。

### 2.5 状态胶囊 + 三档性能预设（T4.6）

- **状态胶囊**（底部左侧；保留 transient 消息，替换 status 里的「索引可信度」部分）三态 + 档位徽标：
  - 实时：索引 ready 且 age < 5 min（或监听可信）；
  - 稍旧：age ≥ 5 min 或 `index::maybe_stale` / `incomplete_dirs` / reader 且写者心跳停；
  - 降级：`index::status()` 为 idle/building，或本轮结果为 walk。
  - 数据源：M1.4 `index::stats()` 优先；未落地时用 `index::status / current_age_secs / incomplete_dirs / maybe_stale / reader_mode`（index.rs:1019/1398/1412/1008/1101）兜底；tooltip 展开条目数/年龄/发布字节/最近刷新。
- **三档预设**（设置 → 性能）：省电 / 均衡 / 性能 / 自动。映射：省电=Eco、均衡=Balanced、性能=Turbo、自动=跟随 M2 遥测（M2 文档 §2.2）。
- M2 未落地时的降级：映射到现有静态旋钮 `RUST_SEEK_BG_THREADS / RUST_SEEK_BG_DIRS_PER_SEC / RUST_SEEK_PUBLISH_SECS / RUST_SEEK_SWEEP_SECS`；但这些目前都是 `OnceLock` 只读一次（qos.rs:130-152；index.rs:1288/1340），因此需在 qos.rs 增加 `set_preset(Preset)` 写原子量覆盖初值——否则「切预设不生效」。
- 验收：预设切换后 `index_stats.qos_level`（M2 落地）或 `qos::background_threads()` 返回值（M2 前）变化且可观测；重启后保持。

### 2.6 首次启动 3 步引导（T4.7）

- 空结果区展示非模态引导卡（可跳过）：① 索引预热进度（`index::is_ready / is_building / status`，就绪打勾）② 热键试用（显示当前热键与 Win+S 接管状态，来自 `HotkeySetup`）③ 示例查询按钮（插入 `Cargo.toml` 并触发搜索）。
- 持久化：`prefs.onboarding_version: u32`（0=未完成），完成/跳过写 1；升版本不重弹（要新版引导再升版本号）。引导不阻塞搜索与输入。

### 2.7 帧计时与可测性（T4.1 前置）

- `App::update` 首尾取 `Instant`，600 帧环形缓冲；`RUST_SEEK_FRAME_LOG=<file>` 时异步追加 CSV（`frame,ms,long_reason`，`long_reason` ∈ idle/searching/preview/results_scroll）。采样脚本读 CSV 算 P95，作为 M4 全部验收的统一度量；长帧（>32 ms）必须带 reason。

## 3. 任务卡

| ID | 任务 | 文件（函数） | 依赖 | 优先级 |
|---|---|---|---|---|
| T4.1 | 帧计时 + 搜索结果列表虚拟化 | app.rs（`update` 首尾、CentralPanel 2126-2153 改 `show_rows`，参考剪贴板 921）；新增 `src/perf.rs` | 无 | P0 |
| T4.2 | 预览抽屉（异步 worker） | 新增 `src/preview.rs`；app.rs（SidePanel + `Space`）；Cargo.toml（windows-sys feature） | T4.1 | P0 |
| T4.3 | Frecency 排序/置顶 | 新增 `src/frecency.rs`；app.rs（`sort_results` 550、打开动作 1758/2456、设置项） | 无 | P1 |
| T4.4 | 拼音首字母 + 路径缩写 | 新增 `src/fuzzy.rs`、`src/pinyin_table.rs`；app.rs（`start_search_ex` 的 FilePlan 1179-1183）；searcher/ql 抽取共用匹配 | 无 | P1 |
| T4.5 | 动作面板 + 文件对象复制 | app.rs（`render_result` 右键菜单 2468、`RowAction` 2379）；clipboard.rs（`set_clipboard_files`） | T4.2 | P1 |
| T4.6 | 状态胶囊 + 三档预设 | app.rs（状态栏 2013-2034）；qos.rs（`set_preset`）；M2 档位、M1.4 stats | M2/M1.4（可降级） | P1 |
| T4.7 | 首启 3 步引导 | app.rs（空态 2038-2043）；Prefs（`onboarding_version`） | T4.6（展示索引态） | P2 |
| T4.8 | 纯键盘链路 + 脚本化验收 | app.rs（键盘处理 1612-1764 收敛为 `handle_keys`）；新增 `tools/ui-keyboard.ps1`、`tools/frame-p95.ps1` | T4.1–T4.5 | P0 |

### T4.1 帧计时 + 结果列表虚拟化

> **Lead 实测补注（2026-11-30，P0）**：已部署 GUI 在隐藏、无人操作时主线程持续 97.5% CPU（整进程 110–125% 单核），确认存在「隐藏态持续重绘 + 大列表全量布局」缺陷。T4.1 必须同时交付：帧计时（P50/P95/max）、隐藏窗口抑制（不请求重绘、暂停/取消实时搜索、停动画/光标闪烁）、结果列表 `show_rows` 虚拟化；验收改为「隐藏且无输入 60 s，主线程 CPU ≤2%」。详见 [M4-idle-cpu-finding.md](./M4-idle-cpu-finding.md)。

- 改动：`perf::FrameTimer`（update 首尾、600 帧环、CSV 落盘）；结果区 `ScrollArea::vertical().show`（app.rs:2126）改为 `show_rows(ui, row_h, visible.len())`，文件名模式固定行高 22–24 px；文本模式按「文件头 + 展开的匹配行」预计算行高表后虚拟化（每文件展开 ≤5 行）。
- 验收：① 2000 条结果填满列表，滚动/输入时帧 P95 ≤ 16 ms（frame log 采样 60 s，`tools/frame-p95.ps1` 退出码 0）；② 滚到底部行数与 `显示 x/y` 一致、无空白/错位；③ 多选高亮、右键菜单、深浅色下虚拟化渲染正确（手测清单）。
- 验证命令：`RUST_SEEK_FRAME_LOG=target/frames.csv target/release/rust-seek.exe`，脚本化操作后 `powershell -File tools/frame-p95.ps1 -Csv target/frames.csv -MaxP95 16`。
- 风险/回滚：可变行高估算错误导致重叠 → 文本模式先保留非虚拟化（单列开关），文件名模式先达标；回滚恢复 `ScrollArea::show`。

### T4.2 预览抽屉

- 改动：新增 `src/preview.rs`（`PreviewWorker / PreviewData / LRU`）；app.rs 预览面板 + `Space`；Cargo.toml 增加 Shell 缩略图所需 feature。
- 验收：① 帧 P95 ≤ 16 ms（预览打开 + 连续 `↓` 浏览 200 个不同文件）；② UI 线程零文件 I/O（代码审查 + 结构保证：read 只在 worker）；③ 文本前 200 行 / 图片缩略图 / 目录前 200 子项 / 其他元数据四类各有 fixture；④ 二进制、无权限、>10 MB、损坏图片显示原因且不卡死；⑤ 选中切换 100 ms 内更新或显示「读取中」。
- 验证命令：`cargo test --lib preview`；`powershell -File tools/frame-p95.ps1 -Csv target/frames.csv -MaxP95 16`（同 T4.1 场景）。
- 风险/回滚：缩略图解码卡住 worker → 每项解码超时 500 ms 放弃并缓存失败；回滚删除面板与 `Space` 绑定。

### T4.3 Frecency

- 改动：新增 `src/frecency.rs`（纯函数 + `FrecencyStore::load/save`）；app.rs 打开动作记录、`sort_results` 接入、设置项（开关/清空）；Prefs 增 `frecency_enabled`。
- 验收：① 单测覆盖衰减权重（1h/1d/1w/1mo 桶）、score clamp、5000 条淘汰、pinned 不淘汰、开关关闭不读写；② 固定 clock 下打开 A 三次后 A 排序前移；③ 清空后回默认排序且文件被删除；④ 置顶条目恒在首位。
- 验证命令：`cargo test --lib frecency`；手测：同一文件打开 3 次后排序变化。
- 风险/回滚：隐私争议 → 默认开但可一键清空、可关闭；回滚删 `SortKey::Relevance` 分支即回旧排序。

### T4.4 拼音/路径缩写

- 改动：新增 `src/fuzzy.rs` + `src/pinyin_table.rs`（生成脚本 `tools/gen_pinyin_table.py`）；app.rs `start_search_ex` 增加 `FilePlan::Fuzzy` 分支（app.rs:1179-1183）；把重复的 `FilePlan/FilePlanMatcher` 抽到 searcher/ql 供 MCP/CLI 复用。
- 验收：① 用例表 ≥20 条（`cargo test --lib fuzzy`）：`zs`→中搜、`gz`→工作、路径段缩写、大小写、扩展名忽略、空模式、单字母、命中高亮范围一致；② 冲突规则表驱动测试：`🔤` 开/正则/`F` 勾/含 `/` 各分支互斥；③ GUI 索引路径与遍历路径结果一致（5000 文件 fixture）；④ 拼音关闭时与 v5.14 行为逐字节一致（golden 用例）。
- 验证命令：`cargo test --lib fuzzy`；`cargo test --lib searcher`（回归）。
- 风险/回滚：拼音表体积/许可证 → 表 ≤40 KB 且记录来源；功能受开关控制，关闭即回旧行为。

### T4.5 动作面板 + 复制文件对象

- 改动：app.rs 新增动作条组件 + 快捷键映射（与 1612-1764 键盘块合并为 `handle_keys`）；clipboard.rs 新增 `set_clipboard_files`（CF_HDROP 构造，多选一次写入）。
- 验收：① 纯键盘完成 7 个动作（Enter/Ctrl+Enter/Ctrl+C/Ctrl+Shift+C/Ctrl+Alt+C/Ctrl+T/Ctrl+P），状态栏有反馈；② `Ctrl+C` 后资源管理器可粘贴出文件：`Get-Clipboard -Format FileDropList` 断言路径集合；③ 单测覆盖 1 个/多个/含空格中文路径；④ 1000 条选择 <50 ms。
- 验证命令：`cargo test --lib clipboard`；`powershell -File tools/ui-keyboard.ps1 -Scenario copy-files`。
- 风险/回滚：`Ctrl+C` 语义变更 → `prefs.copy_path_on_ctrl_c` 兼容开关；回滚恢复 `Ctrl+C`=复制路径，动作面板保留。

### T4.6 状态胶囊 + 三档预设

- 改动：app.rs 状态栏左侧胶囊组件（三态 + 档位徽标 + tooltip）；qos.rs 新增 `Preset { Powersave, Balanced, Performance, Auto }` + `set_preset`（原子量覆盖 OnceLock 初值）；Prefs 增 `perf_preset`。
- 验收：① 胶囊三态用可注入的 `IndexHealth` 纯函数单测（ready/age 大/idle）；② 切换预设后 `qos::background_threads()` / `qos::pace` 目标值变化（M2 落地后改断言 `index_stats.qos_level`）；③ 重启后预设保持；④ M2/M1.4 未落地时显示「索引状态未知」而非误导性「实时」。
- 验证命令：`cargo test --lib qos::preset`；`tools/mcp-query.ps1 -Tool index_stats -Json '{}'`（M1.4 后核对 qos_level）。
- 风险/回滚：预设影响后台吞吐 → 默认「自动」，仅显式档位覆盖；回滚删预设 API，胶囊保留。

### T4.7 首启 3 步引导

- 改动：app.rs 空态区引导卡；Prefs 增 `onboarding_version`（serde default=0）。
- 验收：① 清空 prefs 后首次启动显示 3 步；② 完成/跳过后写 1，重启不再显示；③ 纯键盘可走完（Tab/Enter）；④ 引导显示时输入框仍可聚焦、搜索可用。
- 验证命令：`powershell -File tools/ui-keyboard.ps1 -Scenario onboarding`（清 prefs → 启动 → 断言 3 步可见 → 跳过 → 重启不显示）。
- 风险/回滚：引导卡遮挡结果 → 非模态、可关闭；回滚删卡片判断。

### T4.8 纯键盘链路 + 脚本化验收

- 改动：app.rs 键盘处理收敛到 `handle_keys`（1612-1764 现有逻辑 + T4.2/T4.5 快捷键）；新增 `tools/ui-keyboard.ps1`（SendInput 驱动热键/输入/方向键/Enter/Esc，断言窗口可见性、剪贴板、`显示 x/y` 文案）与 `tools/frame-p95.ps1`。
- 验收：① 脚本化「热键呼出 → 输入 `cargo` → `↓` 选中 → `Space` 预览 → Enter 打开 / Ctrl+C 复制 → Esc 收起」全流程 PASS（连续 3 轮 3/3）；② 全程无鼠标事件；③ 失败时截图/日志写入 `target/acceptance/`。
- 验证命令：`powershell -NoProfile -ExecutionPolicy Bypass -File tools/ui-keyboard.ps1 -Scenario full-keyboard-flow`。
- 风险/回滚：UI 自动化对时序敏感 → 每步以条件等待（窗口可见/结果数量）而非固定 sleep；回滚改为人工清单。

## 4. 验收（M4 出口条件）

1. `cargo test --lib` 全绿；新增单测覆盖 frecency、fuzzy（含冲突规则）、preview 截断/淘汰/超时、qos 预设、clipboard 文件对象。
2. **UI 单帧 ≤16 ms（60fps）**：`RUST_SEEK_FRAME_LOG` 采样 60 s（2000 条结果 + 滚动 + 预览打开）P95 ≤ 16；搜索与预览都在 worker 线程，UI 线程无文件 I/O（代码审查 + 帧日志无 >32 ms 长帧，长帧须有归属 reason）。
3. **纯键盘全流程**：`tools/ui-keyboard.ps1` 3/3 通过；Esc 关闭；剪贴板断言（`Get-Clipboard -Format FileDropList`）。
4. **拼音/路径缩写命中表 100%**：≥20 条用例在 `cargo test --lib fuzzy` 全绿，且与 `🔤`/正则/含 `/` 的互斥规则有独立测试。
5. **核心排序/匹配单测**：Frecency 衰减/淘汰/置顶、文件名相关度、路径段缩写逐条覆盖；GUI 索引路径与遍历路径结果一致（继承 M1 红线）。
6. 三档预设与 M2 档位映射一致（M2 落地后 `index_stats.qos_level` 随预设变化）；M2 前以 `qos::background_threads()` 目标值为准并标注降级。
7. 设置项可发现性：性能预设、frecency 开关/清空、复制语义、引导重置集中在「设置」窗口；README 的 Features/Interface 小节同步新交互与快捷键表。
8. 稳定性与缩放：字号缩放 125%/150% 下工具栏不重叠（手测）；预览/动作面板在停靠模式 720×560 下可用。

## 5. 不变量与回滚

- **结果口径唯一**：拼音/缩写/相关度只影响「匹配与排序」，不得改变既有精确/正则/语法的命中集合（旧用例 golden 对比）。
- **写者唯一**：GUI 仍是索引唯一写者；frecency/prefs 是 GUI 私有小文件，不得触碰缓存目录（`reader_mode()` 语义与 M3 只读约束不变）。
- **交互兼容**：除 `Ctrl+C` 语义（有开关）外不改既有快捷键；新快捷键不与系统热键冲突（Win+S/Alt+Space 由 integration.rs 管理）。
- 每任务独立 commit，T4.1/T4.8 先行保证可测；性能回退 >10% 或 UI 帧 P95 >16 ms 阻塞合并。
