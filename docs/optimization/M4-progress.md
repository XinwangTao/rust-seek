# M4 · T4.1 隐藏态空闲 CPU 修复 + 帧计时 + 列表虚拟化 — 进度

> 缺陷来源：[M4-idle-cpu-finding.md](./M4-idle-cpu-finding.md)（Lead 实测：已部署 v5.14.0 隐藏窗口主线程 97.5%，整进程 110–125% 单核）。
> 结论：**T4.1 修复已验证通过**（隔离实例隐藏 30 s 实测 CPU 0.0%），并证明「隐藏 → 外部呼出 → 恢复渲染」链路未被打断。

## 1. 交付内容

| 项 | 位置 | 说明 |
|---|---|---|
| 帧计时 | `src/perf.rs`（新） | 1024 帧环形缓冲、nearest-rank P50/P95/max；`RUST_SEEK_FRAME_LOG=<path>` 时才记录并每 2 s 原子写 JSON；未设变量时零额外行为 |
| 隐藏态抑制 | `src/app.rs` | `prepare_frame()` 判定隐藏后走 `on_hidden_frame()`：取消在跑的实时搜索、不请求重绘、不布局结果列表 |
| 结果列表虚拟化 | `src/app.rs` | `ScrollArea::show_viewport` + 行高估算 + 首尾 `add_space` 占位，只为可见行建控件（原来是 2000 行全量） |
| 隔离测试模式 | `src/integration.rs` / `src/app.rs` | `RUST_SEEK_INSTANCE_SUFFIX` 给互斥体/唤出事件加后缀；`RUST_SEEK_TEST_ISOLATED=1` 时不注册热键、不起托盘、不起剪贴板监听 |

## 2. 实测（Lead 亲自跑）

### 2.1 隐藏态 CPU（核心验收）

| 场景 | 二进制 | 30 s CPU | 帧数 |
|---|---|---:|---|
| 隐藏 + 无人操作（修复前） | 已部署 v5.14.0（PID 15936） | **110–125% 单核**（主线程 97.5%） | 持续跑帧 |
| 隐藏 + 无人操作（修复后） | `target/lead-verify/release/rust-seek.exe`，隔离实例 | **0.0% 单核** | 启动 3 帧后停止（`frames=3, hidden_frames=2`） |

隔离实例启动参数：`RUST_SEEK_INSTANCE_SUFFIX=lead-t41 RUST_SEEK_TEST_ISOLATED=1 RUST_SEEK_READONLY=1 RUST_SEEK_NO_UPDATE=1 RUST_SEEK_FRAME_LOG=<json>` + `--hidden`。
复跑脚本：`target/acceptance/run-t41-isolated.ps1`（结束后按 PID 杀掉自身实例，不碰用户实例）。

**独立复测（实施 agent 自测，与 Lead 数字一致）**：隔离实例隐藏 30 s，进程 CPU 增量 250 ms / 30 s = **0.83%**；同法对照部署中的旧构建 PID 15936 = 30,984 ms / 30 s = **103.3%**（WS 594 MB）；帧数 3 → 3（30 s 内零新增），Win32 唤出后 3 → 5，再隐藏 25 s 零新增。`cargo test --lib` 当时 121 passed / 0 failed / 15 ignored。

### 2.2 唤醒链路未被打断（回归）

| 步骤 | 观测 |
|---|---|
| 隐藏实例静置 6 s | `frames=3, hidden_frames=2, uptime=157ms`（不再有新帧） |
| 启动第二个同名实例（触发 ShowEvent） | 第二个实例 exit=0；主实例窗口 `IsWindowVisible=True` |
| 呼出后 3 s | `frames=5, hidden_frames=3, uptime=5790ms`（帧循环恢复） |

帧统计 JSON 字段：`frames / hidden_frames / frame_p50_us / frame_p95_us / frame_max_us / hidden_total_us / uptime_ms`。

## 3. 单测

- `perf::tests`：percentile 边界（p=0/50/95/100、空样本）、环形缓冲覆盖、`is_hidden` 纯函数。
- `integration::tests`：`with_suffix` 默认名保持不变（否则用户实例认不出来会起两份）、后缀追加、空白后缀按无后缀处理。
- 全库：`cargo test --lib` **108 passed / 0 failed / 15 ignored**（Lead 复跑，exit 0）。

## 3.5 部署验证（2026-11-30 14:00，已替换用户安装位）

- 安装位：`F:\整理\03-Rust项目\rust-seek\target\release\rust-seek.exe`，备份 `rust-seek.exe.bak-20261130-135956`（回滚：停进程 → 备份改名回 `rust-seek.exe` → 以 `--hidden` 启动）。
- 新 exe：9,840,640 B，sha256 `3B5C863E…497`，fileVersion 5.14.0。
- 实测（真实用户实例，`--hidden`，窗口 `IsWindowVisible=False`）：
  | 指标 | 修复前（旧构建） | 修复后（新构建） |
  |---|---:|---:|
  | 空闲 CPU（30 s 差分） | 110–125% 单核 | **11.6%**（启动初期 15.4%，含索引预热） |
  | 主线程热点 | 97.5% | 6.1%（索引维护线程，非 UI） |
  | WorkingSet | 575–624 MB | 542 MB |
- 功能回归：`seek --search Cargo.toml --roots F:/projects/rust-seek` 正常返回；启动第二个实例只唤醒不新增进程（单实例正常）。
- 结论：**UI 自旋已消除**；剩余 11.6% 来自索引维护（每约 2 分钟整份重写 437–450 MB 缓存 + journal 涨到 ~666 KB），属于 M1.1a（增量发布）与 M2（档位节流）的目标，不再是 T4.1 的范围。

## 4. 已知限制 / 待办

1. **可见态帧 P95 未系统测量**：虚拟化后的「可见行 ≤ 60 时 P95 ≤ 16 ms」需要打开窗口并滚动测量；隐藏态已达标，可见态建议下一步用帧日志配合自动化滚动脚本补齐。
2. 行高是估算值（文本模式的上下文行按固定 16 px 计）；尾部用真实渲染高度回算，故不会留空白或截断，但滚动条位置与内容有像素级误差。
3. 隔离实例仍会加载真实索引缓存（只读 mmap），验收时记录了缓存 size/mtime 前后一致。
4. 本切片未改托盘/热键/剪贴板语义；`RUST_SEEK_TEST_ISOLATED` 仅测试用。

## 5. 复现命令

```powershell
cargo test --lib --target-dir F:\projects\rust-seek\target\lead-check
cargo build --release --bins --target-dir F:\projects\rust-seek\target\lead-verify
pwsh -NoProfile -File F:\projects\rust-seek\target\acceptance\run-t41-isolated.ps1
pwsh -NoProfile -File F:\projects\rust-seek\target\acceptance\run-t41-resume.ps1
```

---

# T4.2 预览抽屉 + T4.3 Frecency（2026-11-30，子切片 t42-preview-frecency）

> 写范围：src/preview.rs（新）、src/frecency.rs（新）、src/app.rs、本文件。未改 lib.rs / Cargo.toml，未新增依赖，未 commit。
> 设计文档数值与任务卡不一致时**按任务卡**（更保守、不改默认行为）实现，见 §8.1。

## 6. T4.2 快速预览抽屉

### 6.1 交付

| 项 | 位置 | 说明 |
|---|---|---|
| 读取器 | `src/preview.rs`（新） | `read_preview(path)` 纯函数 + `Worker` 后台线程（std::sync::mpsc；每帧 try_recv）。本模块不依赖 egui，可直接单测 |
| 抽屉 UI | `src/app.rs` | 右侧 `SidePanel`（可拖拽，宽 320–420 px，默认 360）；结果区「👁 预览」按钮；左上角 ✕ |
| 快捷键 | `src/app.rs` | `Space` 开关预览；`Esc` 优先级：取消搜索 > 关预览 > 收起窗口（预览打开时 Esc 不会关窗） |
| 异步/防抖 | `src/app.rs` | 选中变化 120 ms 后才发读取；同一路径不重复读；旧 generation 响应丢弃；加载期每帧 `request_repaint_after(16ms)` |
| 状态可见 | `src/app.rs` | 状态栏显示「预览读取中…」/「预览失败：…」；面板内也有同样的加载/错误提示 |
| UI 线程零 I/O | 结构保证 | 文件读取/PNG 解码/降采样全部在 preview worker；UI 只 `ctx.load_texture` 与渲染 |

内容分支（全部有界）：

- 文本/代码：读前 **64 KB**，最多 **60 行**，行号 + 等宽，超限显示「已截断」；
- PNG：`png` 0.18 解码（normalize_to_color8，解码前按 64 M 像素拒绝超大图），worker 内最近邻降采样到最长边 ≤ **512 px**，UI 只上传纹理；
- 目录：前 **20** 个直接子项（名称 + 目录/文件 + 文件大小，按名称排序）；
- 其它图片（jpg/webp/gif/…）：显示「仅支持 PNG 预览」原因（无通用图片解码依赖，不加依赖）；
- 二进制（前 8 KB 有 NUL 或替换/控制字符占比 >10%）/ 其它：显示大小、修改时间、完整路径与原因；
- 不存在/无权限：`Error` 原因，不 panic。

### 6.2 Space 键位细节（避免和输入框抢空格）

- 用户正在输入查询（文本输入控件有焦点）时：`Space` 仍是普通空格，不切预览；
- 列表导航模式（刚按过 ↑/↓，或 Ctrl 点选过结果）时：`Space` 归预览，并**消费该按键事件**（`InputState::consume_key` + 去掉 `Event::Text(" ")`），避免同一个空格既开预览又插进搜索框；
- 鼠标/工具栏「👁 预览」按钮始终可用。

### 6.3 单测（11 条，`cargo test --lib preview` 全绿）

文本行截断与 CRLF、64 KB 前缀截断、二进制判定（NUL / 控制字符 / UTF-8 中文）、二进制 → Other、目录 20 项上限与排序、PNG → RGBA、PNG 降采样 ≤512、非 PNG 图片不支持、缺失路径 → Error、worker 通道往返、旧 generation 丢弃。

### 6.4 实机（隔离实例，见 §8.2）

窗口隐藏启动 → Win32 `ShowWindow`+`SetForegroundWindow` 显示（`foreground_ok=True`）→ 每 20–25 ms 投递 `WM_MOUSEMOVE` 驱动帧（窗口事件驱动，静止时本来就不重绘，T4.1 同口径）→ 读帧日志：

| 场景（最终 `target/verify-t42` 构建） | frames | P50 | P95 | max |
|---|---:|---:|---:|---:|
| 可见、空结果（基线） | 671 | 91 µs | **154 µs** | 104,048 µs |
| 可见 + 预览抽屉打开（空结果） | 1166 | 103 µs | **154 µs** | 104,048 µs |
| 可见 + live search 结果 **97 条**（输入 `seek`，范围目录 F:/projects/rust-seek，后缀 exe） | 702 | 437 µs | **654 µs** | 108,426 µs |
| 同日更早几次运行（同口径，供参考） | 854–1495 | 80–120 µs | 138–177 µs | 94–109 ms |

- P95 均 **≪ 16 ms**（最差 0.654 ms）。max 的 ~100 ms 来自「隐藏→显示」那一次切换帧（T4.1 的历史日志同样有 ~100 ms max），P95 在样本 >20 后不受其影响。
- 截图证据：`target/acceptance/t42-results-seek.png`（97 条结果 + 新「常用」排序 chip 可见）、`t42-preview.png` / `t42-visible.png`（右侧预览抽屉已打开）。
- **未测**：预览面板带内容（文本/图片）时的帧耗时。用 `SendInput/SendKeys` 注入键盘时受系统中文 IME 候选框干扰，未能稳定走到「选中结果 → Space」；预览内容各分支由 §6.3 单测覆盖，UI 渲染 60 行/1 张 ≤512px 纹理的边际成本很小。
- 隔离实例未写真实缓存：`RUST_SEEK_READONLY=1` + `RUST_SEEK_FRECENCY_PATH` 指向 target/acceptance（本次无打开动作，文件未生成），结束后按 PID 杀掉自建实例，未触碰用户实例。

## 7. T4.3 Frecency（常用/智能排序 + 置顶）

### 7.1 交付

| 项 | 位置 | 说明 |
|---|---|---|
| 存储/计分 | `src/frecency.rs`（新） | `{version, entries:[{path, opens, last_open_unix, pinned}]}`；`score = 2.0*min(opens,20) + 1.0*decay(age)`；decay 分段 ≤1h=100 / ≤1d=60 / ≤7d=30 / ≤30d=10 / 其它=0（纯函数，单测锁定边界） |
| 持久化 | 同上 | `%LOCALAPPDATA%/rust-seek/frecency.json`；tmp+rename 原子写；损坏 JSON → 空表不 panic；容量 **2000**，超出淘汰「最久未打开」的非 pinned 项（pinned 永不淘汰） |
| 覆盖路径 | 同上 | `RUST_SEEK_FRECENCY_PATH` 覆盖文件路径；`RUST_SEEK_TEST_ISOLATED=1` 时自动落进程级临时目录（验收绝不读写真实用户记录） |
| 排序 | `src/app.rs` | `SortKey::Frecency`，UI 标签「常用」（tooltip：打开次数+最近打开，置顶恒最前）；**默认排序仍是「路径」**，不改既有行为 |
| 置顶 | `src/app.rs` | `Ctrl+P` 切换当前选中项置顶；右键菜单「📌 置顶/取消置顶」；结果行显示 📌 徽标；pinned 在「常用」排序下恒排最前，同 pinned 内按分数 |
| 记录 | `src/app.rs` | 打开动作：Enter、鼠标点击文件名、右键「打开」成功后 `record_open(path)`；写盘 1 s 防抖（最多每秒合并写一次） |
| 隐私 | `src/app.rs` | 设置窗口「常用文件（Frecency）」：开关（关=不读不写、不参与排序）+「清空常用记录」（删文件、清内存）+ 记录条数 + 本地明文说明 |

### 7.2 单测（9 条，`cargo test --lib frecency` 全绿）

decay 分段边界（含 1h/1d/7d/30d 精确闭区间与时钟回拨）、opens 封顶与权重、record_open 累加/刷新、pinned 优先于高分常用项、toggle pin 创建条目并保留置顶、容量 2000 淘汰最久未打开但保留 pinned、损坏 JSON 容错（5 种坏输入 + 缺字段老格式 + 文件不存在）、原子写往返且不残留 tmp、清空。

### 7.3 未做/限制

- 设计稿 M4-ux.md §2.2 的「默认 Relevance 排序」未采用：任务卡要求默认排序不变，Frecency 是**可选**排序键（默认仍是路径）。
- pinned 只在「常用」排序下强制置顶；路径/时间/大小排序保持旧语义（避免默认行为突变）。
- 不记录「在文件夹中显示」（设计稿有，任务卡只要求打开动作，避免污染常用度）。
- 「可见态带结果」P95 已测（见 §6.4，654 µs）；预览**带内容**的 P95 未测（原因见 §6.4）。

## 8. T4.4 拼音首字母 / 全拼 / 路径段缩写容错

### 8.1 交付

| 项 | 位置 | 说明 |
|---|---|---|
| 拼音表 | `src/fuzzy.rs`（新，内嵌） | GB2312 全部 **6763** 个汉字，按「音节 → 汉字」分组存成 `&'static str`（400 个音节，约 22 KB），`OnceLock<HashMap<char,&str>>` 首次使用时建表；**零第三方依赖**（不引 pypinyin，表由 pypinyin 0.55 离线生成，MIT） |
| 首字母 | `fuzzy::pinyin_initials` | CJK 取首字母、ASCII/数字小写原样、其它字符原样；`项目文档.docx` → `xmwd.docx` |
| 全拼 | `fuzzy::pinyin_full` | CJK 转无声明全拼（ü→v），表外汉字回退原字符；`项目文档.docx` → `xiangmuwendang.docx` |
| 路径缩写 | `fuzzy::path_segment_abbrev_match` | 模式按 `/`（或 `\`）分段，每段必须是路径中某一段的**子序列**且保持先后；最后一段同时按去扩展名的文件名比对；`pj/rs` → `projects/rust-seek` |
| 打分 | `fuzzy::fuzzy_score` | 首个命中的档位即分数（见 8.2），大小写不敏感，空模式/不命中返回 `None` |
| 挂载 | `src/app.rs` | `#[path = "fuzzy.rs"] pub mod fuzzy;` —— 与 perf/preview/frecency 相同做法，**不改 lib.rs** |
| 匹配计划 | `src/app.rs` | 新增 `FilePlan::Fuzzy { re, match_path, pattern }`：`FilePlanMatcher` 判定 = 字面量正则 **OR** `fuzzy_score`；`hit_to_result` 先走字面量（带命中区间/行内高亮），未命中再走 `search_filename_with`（ranges 留空） |
| 启用条件 | `src/app.rs`（`fuzzy_active`） | `开关开启 && 文件名模式 && 纯文本（F 勾选） && !🔤 语法模式`；文本内容模式、正则模式、语法模式一律不启用 |
| 排序 | `src/app.rs`（`sort_results`） | 容错查询时：**字面量命中（ranges 非空）> 容错分数（1000/800/600/500/400/200）> 用户排序键 > 路径**；非容错查询 `fuzzy_pattern = None`，排序与旧版一致（tie-break 为空操作） |
| 开关 | `src/app.rs` | `Prefs.fuzzy_enabled`（`serde(default = "default_true")`，默认开），设置窗口「文件名容错」勾选项 + 状态提示 |

### 8.2 分数档位（严格递减，单测锁定）

| 分数 | 规则 | 例子（输入 → 目标） |
|---|---|---|
| 1000 | 字面量：输入就是完整文件名（含/不含扩展名） | `Cargo` → `Cargo.toml` |
| 800 | 前缀：文件名（去扩展名）以输入开头 | `car` → `Cargo.toml` |
| 600 | 拼音首字母包含 | `xmwd` → `项目文档.docx` |
| 500 | 全拼包含 | `xiangmu` → `项目文档.docx` |
| 400 | 路径段缩写（输入含 `/` 或 `\`） | `pj/rs` → `projects/rust-seek` |
| 200 | 子序列（字符按顺序出现） | `src` → `source.rs` |
| — | 不命中 | `qqqq` → `项目文档.docx` = `None` |

说明：字面量子串（如 `文档` → `项目文档.docx`）由「字面量正则」直接判中并按 1000 参与排序；`fuzzy_score` 自己只在正则未命中时兜底，所以 1000 档留给「输入即文件名」这种最高置信情形。

### 8.3 单测（24 条，`cargo test --lib fuzzy` 全绿）

`fuzzy.rs` 19 条：首字母（项目文档→xmwd、中英混合、纯 ASCII 小写、标点/数字透传）、全拼（项目文档→xiangmuwendang、音节中段 hong⊂zhong、表外字符回退）、路径缩写（正例/多段/反例乱序/反例无此段/空模式/大小写与反斜杠）、`fuzzy_score` 六档优先级 + 档位严格递减 + 13 组用例表 + 大小写 + 空白 + 无扩展名目录 + 首字符预筛；`app.rs` 5 条（`fuzzy_gate_tests`）：启用条件互斥、拼音首字母/全拼命中、路径缩写正反例、**正则模式不启用**、**字面量带区间 / 拼音命中 ranges 为空**（排序分层依据）。

### 8.4 命中用例表（单元级，`acceptance_table` 逐条断言）

| # | 输入 | 目标文件名 / 路径 | 命中 | 分数 |
|---|---|---|---|---|
| 1 | `xmwd` | `项目文档.docx` | ✅ | 600 |
| 2 | `zs` | `中搜助手.exe` | ✅ | 600 |
| 3 | `gz` | `工作规则.md` | ✅ | 600 |
| 4 | `xiangmu` | `项目文档.docx` | ✅ | 500 |
| 5 | `gongzuo` | `工作规则.md` | ✅ | 500 |
| 6 | `pj/rs` | `F:/projects/rust-seek` | ✅ | 400 |
| 7 | `rs/src/app` | `F:/projects/rust-seek/src/app.rs` | ✅ | 400 |
| 8 | `Cargo` | `Cargo.toml` | ✅ | 1000 |
| 9 | `car` | `Cargo.toml` | ✅ | 800 |
| 10 | `src` | `source.rs` | ✅ | 200 |
| 11 | `qqqq` | `项目文档.docx` | ❌ | — |
| 12 | `zz/qq` | `F:/projects/rust-seek` | ❌ | — |

### 8.5 未做 / 限制

- 拼音表内嵌在 `fuzzy.rs`（未单独建 `src/pinyin_table.rs`）：本切片可写范围只有 `src/fuzzy.rs` / `src/app.rs` / 本文件，故表与逻辑同文件；GB2312 全集（6763 字）已覆盖，GBK 扩展区（约 2 万字）未收录，表外汉字回退原字符。
- 设计稿 M4-ux.md §2.3 写「明确不做全拼」，任务卡明确要求全拼（500 档），本切片**按任务卡**实现全拼。
- 默认开启：文件名 + 纯文本模式下默认结果集会新增「拼音/缩写/子序列」兜底命中；它们按 8.2 的分数排在字面量命中之后（MAX_RESULTS 2000 截断不影响字面量优先）。关闭设置开关即回 v5.14 行为（`FilePlan::Regex` 分支不变）。
- 未做「命中高亮范围与拼音一致」：拼音命中无连续区间，`ranges` 留空（结果行不着色），与语法查询现状一致。
- 未做 GUI 手测（本切片只做单元级证据）；release 构建通过。
- 性能：容错计划让索引查询放弃「字面量连续扫描」快路径（返回的命中集合必须含拼音项，不能只信字面量），改为逐条 `matches`；为此 `fuzzy_score` 加了「首字符必要预筛」+ `Cow` 归一化（已是小写/无反斜杠时零分配），非命中条目通常几十 ns 内返回。未在 250 万条目上做独立压测（会写真实缓存目录，任务卡禁止），如实标注。
- 不 commit（按任务卡）。

### 8.6 验证命令与结果

    cargo test --lib --target-dir F:/projects/rust-seek/target/verify-t44-dev
    # test result: ok. 263 passed; 0 failed; 16 ignored（含并行切片的用例）
    cargo test --lib fuzzy --target-dir F:/projects/rust-seek/target/verify-t44-dev
    # test result: ok. 24 passed; 0 failed
    cargo build --release --bins --target-dir F:/projects/rust-seek/target/verify-t44
    # Finished `release` profile

## 9. 决策、边界与复现

### 9.1 与设计稿数值的差异（按任务卡实现）

| 项 | M4-ux.md 设计稿 | 本切片（任务卡） |
|---|---|---|
| 文本预览 | 200 行 / 256 KB | **60 行 / 64 KB** |
| 抽屉宽度 | 300–520 px | **320–420 px**，默认 360 |
| 缩略图 | 最长边 320 px | **最长边 512 px** |
| 目录子项 | 200 | **20** |
| 图片格式 | PNG + Shell 缩略图（需加 Cargo feature） | **仅 PNG**（不加依赖、不改 Cargo.toml） |
| Frecency 容量 | 5000 | **2000** |
| 默认排序 | 新增 Relevance 为默认 | **默认不变**，Frecency 为可选「常用」 |
| 计分 | 每次打开累加分、clamp 10000 | **opens 计数式**：2.0*min(opens,20)+1.0*decay（任务卡公式） |

### 9.2 隔离验收环境（复现）

隔离实例（绝不碰用户实例 / 真实缓存）：

    RUST_SEEK_INSTANCE_SUFFIX=lead-t42
    RUST_SEEK_TEST_ISOLATED=1
    RUST_SEEK_READONLY=1
    RUST_SEEK_NO_UPDATE=1
    RUST_SEEK_FRAME_LOG=F:/projects/rust-seek/target/acceptance/frames-t42.json
    RUST_SEEK_FRECENCY_PATH=F:/projects/rust-seek/target/acceptance/frecency-t42.json
    target/verify-t42/release/rust-seek.exe --hidden

脚本放在仓库外 `F:/cache/temp/run-t42-acceptance.ps1`（避免越过本切片写范围）：ShowWindow+SetForegroundWindow → WM_MOUSEMOVE 驱动帧 → 读 frames-t42.json 的 p50/p95 → `Stop-Process -Id <自建 PID>`。截图：`target/acceptance/t42-*.png`。

### 9.3 命令

    cargo test --lib --target-dir F:/projects/rust-seek/target/verify-t42-dev
    cargo build --release --bins --target-dir F:/projects/rust-seek/target/verify-t42

## 10. T4.6 状态胶囊 + 三档性能预设（2026-11-30）

> 设计：M4-ux.md §2.5；任务卡（T4.6）。本切片只改 `src/app.rs`（未改 `src/qos.rs`：读侧解析与文案映射全在 app.rs，qos 已有的 `level()` / `force()` / `parse_level()` 够用）。

### 10.1 交付内容

| 项 | 位置 | 说明 |
|---|---|---|
| 状态胶囊 | app.rs（状态栏右侧） | 小圆点 + 通俗文案：turbo=空闲加速中 / balanced=常规运行 / eco=省电模式 / freeze=已让出资源；stats 可读时前缀条目数（如「292 万文件 · 省电模式」），读不到 qos.json 时显示「索引就绪」。悬停 tooltip：档位原因（qos.json.switches 最后一条 reason 的中文映射）、索引条目、最近刷新耗时、delta 段数/大小、发布次数 |
| 胶囊数据读取 | app.rs（`CapsuleReader`） | 独立线程每 2 s 读一次 `qos.json` + `stats.json`（状态目录与 main.rs 写者一致：RUST_SEEK_STATE_DIR > `LOCALAPPDATA%\rust-seek`），UI 线程只取 Arc 快照（零文件 I/O）；文件缺失/半截/非法 JSON 静默降级，读到哪半用哪半 |
| 三档性能预设 | app.rs（设置窗口「性能模式」） | 省电优先→`qos::force(Eco)`；平衡（自动）→`qos::force(None)`；性能优先→`qos::force(Turbo)`；选择写 `Prefs.perf_preset`（None=自动），重启时 `App::new` 按 prefs 调一次 `qos::force`；设置页显示进程内实时档位 + 自动/手动锁定 |
| 设置页滚动 | app.rs（show_settings_window） | 设置项增多后整页高度超过 600 px 面板，整页包进竖向 ScrollArea；否则最底部「性能模式」会被裁掉、用户点不到 |
| 单测 | app.rs（`capsule_preset_tests`） | 8 条：四档文案映射、条目数格式化、qos/stats 解析容错（空/半截/非法/非对象/目录缺失）、半截文件只缺那一半、reason 中文映射、Preset→Level 与 as_pref 往返、Prefs 往返 + 旧版缺字段兼容 |

### 10.2 实测

| 验收项 | 命令 / 环境 | 结果 |
|---|---|---|
| 单测 | `cargo test --lib --target-dir F:/projects/rust-seek/target/verify-t46-dev` | 271 passed; 0 failed; 16 ignored（`--lib capsule_preset` → 8 passed） |
| release 构建 | `cargo build --release --bins --target-dir F:/projects/rust-seek/target/verify-t46` | Finished release profile |
| 隔离实例稳定性 | `RUST_SEEK_INSTANCE_SUFFIX=t46-final2` + `RUST_SEEK_TEST_ISOLATED=1` + `RUST_SEEK_READONLY=1` + `RUST_SEEK_STATE_DIR=F:/cache/temp/t46-final2-state` + `RUST_SEEK_FRAME_LOG=F:/cache/temp/t46-final2-frames.json`（最终构建） | 进程存活 ~30 s 无崩溃、ws 489 MB；`qos.json`/`stats.json` 落在临时状态目录；真实 `prefs.json`、`index-v1.bin` 未被改动 |
| 帧 P95 | 同一隔离实例（第二个同名进程触发 ShowEvent 显示窗口），WM_MOUSEMOVE 驱动 20 s | `frames=2490, frame_p50_us=137, frame_p95_us=202`（0.202 ms ≤ 16 ms），`uptime_ms=28609`，进程存活 |
| 胶囊渲染 | 同一实例截图 `F:/cache/temp/t46-final2-capsule.png` | 右下显示「● 0 文件 · 省电模式」（该轮 qos.json 实测 level=eco），圆点在文案左侧；右侧 ⚙/📋/▾ 按钮不受影响 |
| 排障开关回归 | 同一构建 + `RUST_SEEK_QOS_FORCE=turbo`（不写 prefs） | `qos.json` 实测 `level=turbo, reason=force`；证明「自动」启动不再把环境变量强制清掉 |

隐藏态单帧最大 105 ms 是启动首帧（索引映射 + 首帧布局），之后隐藏态停止重绘（T4.1 既有行为）；P95 取 1024 帧环形窗口，可见驱动 2500+ 帧后启动长帧已被挤出窗口。

### 10.3 决策与差异

- **胶囊位置/形态**：设计稿 §2.5 写「底部左侧三态（实时/稍旧/降级）」；任务卡明确「状态栏右侧、小圆点 + 短文案 + 悬停详情、四档文案」，按任务卡实现。
- **数据来源走文件旁路**：任务卡要求读 `qos.json`/`stats.json`；GUI 本身是写者，但按任务卡走文件（读者侧将来 MCP/排障同源）。代价：`qos.json` 由 index-keeper 每轮（≥30 s）落盘，胶囊档位最多滞后一个维护轮；设置页的「当前生效档位」用进程内 `qos::level()`，切预设后立即可见。
- **qos.rs 未改**：读侧解析、文案映射都在 app.rs；任务卡允许「仅在必要时加只读接口」，实测无必要（未越界改 qos.rs，写范围允许）。
- **默认行为不变**：`Prefs.perf_preset` 默认 None 时启动**不调** `qos::force`（自动档完全交给状态机），因此 `RUST_SEEK_QOS_FORCE` 排障开关仍生效（已实测回归）；只有用户显式选「省电优先/性能优先」才强制，设置里改回「平衡（自动）」时才显式 `force(None)` 解除锁定。不改索引/搜索/排序语义。
- **半截文件**：main.rs 写状态是「同目录临时文件 + rename」原子写，正常不会读到半截；但进程被强杀/磁盘异常仍可能留下，解析失败一律降级（有单测覆盖）。

### 10.4 未做 / 限制

- **设置页未做 GUI 手测截图**：本机环境下 `PostMessage(WM_LBUTTONDOWN/UP)` 合成的点击不被 eframe/winit 接收（同坐标点「Aa」复选框截图逐字节不变），无法自动点开设置窗口；「性能模式」一节仅编译 + 单测级验证。建议 Lead 手测一次：点 ⚙ → 滚到底部「性能模式」三选一，确认档位文案与实时值刷新。
- **预设切换的后台吞吐效果未量化**：单测覆盖 Preset→`qos::force` 映射，`qos::force` 行为由既有 `qos::tests::force_overrides_and_clears` 覆盖；「切省电后 background_threads/pace 变化」的端到端测量需要写真实 prefs 或驱动 GUI 点击，本切片未做。
- 悬停 tooltip 的排版/换行未截图验证（字段与中文文案由 `capsule_tooltip_lines` 单测覆盖）。
- 不 commit（任务卡）。

### 10.5 复现命令

    cargo test --lib --target-dir F:/projects/rust-seek/target/verify-t46-dev
    cargo test --lib capsule_preset --target-dir F:/projects/rust-seek/target/verify-t46-dev
    cargo build --release --bins --target-dir F:/projects/rust-seek/target/verify-t46

隔离实例（PowerShell，结束后按 PID 杀掉；不碰用户实例）：

    $env:RUST_SEEK_INSTANCE_SUFFIX='t46-final'
    $env:RUST_SEEK_TEST_ISOLATED='1'
    $env:RUST_SEEK_READONLY='1'
    $env:RUST_SEEK_NO_UPDATE='1'
    $env:RUST_SEEK_STATE_DIR='F:/cache/temp/t46-state-final'
    $env:RUST_SEEK_FRAME_LOG='F:/cache/temp/t46-frames-final.json'
    F:/projects/rust-seek/target/verify-t46/release/rust-seek.exe --hidden

帧 P95 需可见窗口：再起一个 `RUST_SEEK_INSTANCE_SUFFIX` 相同的实例触发 ShowEvent（或按热键），用 WM_MOUSEMOVE 驱动 ~20 s 后读 frames JSON 的 `frame_p95_us`。

## 11. T4.5 结果动作面板（Ctrl+K，2026-11-30）

> 设计：M4-ux.md §2.4；任务卡 T4.5。只改 \`src/app.rs\`。

### 11.1 交付内容

| 项 | 位置 | 说明 |
|---|---|---|
| 动作枚举 | app.rs（\`ResultAction\`） | 7 个动作的唯一来源：打开 / 在文件夹中显示 / 复制路径 / 复制文件名 / 复制文件内容 / 在终端打开所在目录 / 复制为 Markdown 链接。\`ALL\` 顺序固定且「打开」恒为第 0 项（默认动作，Enter/双击语义不变）；\`label()\`/\`hint()\` 单一来源，面板与右键菜单共用 |
| 动作 → 命令映射 | app.rs（\`plan_action\` / \`terminal_spec\` / \`native_path\` / \`parent_dir_of\` / \`file_url\` / \`markdown_link\`） | 纯函数：\`explorer.exe /select, <原生路径>\`（沿用既有两参数规则）；终端优先 \`wt.exe -d <目录>\`，PATH 无 \`wt.exe\` 时回退 \`powershell.exe -NoExit -Command Set-Location -LiteralPath '<目录>'\`（路径内 \`'\` 转义为 \`''\`）；Markdown 链接对非 ASCII/空格/\`#\`/\`(\`/\`)\` 百分号编码，保留盘符冒号与 \`/\` |
| 复制文件内容 | app.rs（\`read_text_for_copy\` / \`decode_text\`） | 上限 \`COPY_CONTENT_MAX_BYTES = 256 KB\`（超限在读之前按 metadata 拒绝并给 KB 数）；目录 / 含 NUL 的二进制 / 非 UTF-8 一律拒绝并给中文原因；支持 UTF-16LE BOM |
| 动作面板 | app.rs（\`show_action_panel\`） | 居中 \`egui::Window\`：7 项 + 当前光标高亮 + 底部快捷键提示；↑↓ 循环、Enter 执行、Esc 关闭、Ctrl+K 再按一次也关闭；结果区工具栏另有「⚡ 动作 (Ctrl+K)」按钮供鼠标 |
| 快捷键接线 | app.rs（\`update_visible\` 键盘段） | \`Ctrl+K\` 打开（无结果时写状态栏提示，不静默）；\`Ctrl+Enter\` = 在文件夹中显示（设计稿 §2.4）；面板打开期间 ↑↓/Enter/Esc 全部 \`consume_key\` 掉，避免同帧又移动结果列表选中项；Esc 优先级改为 关面板 > 取消搜索 > 关预览 > 收起窗口 |
| 统一执行路径 | app.rs（\`execute_action\` / \`RowAction::Act\`） | 右键菜单与动作面板走同一个 \`execute_action\`（\`RowAction::Act(ResultAction, path)\` 回到结果区统一执行），新增动作只改枚举；右键菜单原有「复制文件夹路径 / 置顶 / 多选 / 导出」保留 |
| 失败可见 | app.rs（\`copy_action_text\` 等） | 复制成功写状态栏；系统剪贴板被占用时退回 egui 剪贴板并说明原因；打开/Explorer/终端失败都写 \`self.status\`（新增 \`reveal_in_explorer_checked\` 返回 Err 供状态栏用） |
| 单测 | app.rs（\`action_onboarding_tests\`） | 10 条：枚举顺序与标签唯一、Reveal→explorer 参数（中文/空格路径）、打开与三项复制映射、Markdown 百分号编码、wt/PowerShell 两分支 + 单引号转义、终端目标 = 父目录（裸文件名回退 \`.\`）、复制内容 UTF-8/UTF-16、二进制拒绝、256 KB 上限、↑↓ 光标循环 |

### 11.2 实测

| 验收项 | 命令 / 环境 | 结果 |
|---|---|---|
| 单测 | \`cargo test --lib --target-dir F:/projects/rust-seek/target/verify-t45-dev\` | **295 passed; 0 failed; 16 ignored**（\`--lib action_onboarding\` → 15 passed，含 10 条 T4.5） |
| release 构建 | \`cargo build --release --bins --target-dir F:/projects/rust-seek/target/verify-t45\` | Finished release profile |
| 隔离实例冒烟 | \`LOCALAPPDATA=target/verify-t45-smoke/lappdata\` + \`RUST_SEEK_INSTANCE_SUFFIX=t45-final\` + \`RUST_SEEK_TEST_ISOLATED=1\` + \`RUST_SEEK_READONLY=1\` + \`RUST_SEEK_STATE_DIR=target/verify-t45-smoke/state\`，可见 15 s | 进程存活、ws 122 MB、frames=585，**p50=148 µs / p95=221 µs（0.221 ms ≤ 16 ms）**、max=104.5 ms（启动首帧）；真实 \`prefs.json\` 的 SHA256 与 mtime 前后一致 |
| 面板渲染 | 输入 \`app\` 后 Ctrl+K，截图 \`target/verify-t45-smoke/h2-panel.png\` | 「⚡ 动作 · app.rs」+ 7 项全部可见，首项「▶ 打开」高亮，底部「↑↓ 选择 · Enter 执行 · Esc 关闭 · Ctrl+K 再次打开」 |
| Enter 执行默认动作 | 面板打开后按 Enter | 面板关闭、状态栏「已打开 app.rs」（截图 \`p6-after-copy.png\`） |
| Esc 关闭面板 | 面板打开后按 Esc | 面板消失、窗口不收起（截图哈希与打开态不同） |

### 11.3 决策与差异

- **复制走系统剪贴板**：\`clipboard::set_clipboard_text\` 写 CF_UNICODETEXT，资源管理器/编辑器可直接粘贴；被占用时降级到 egui 剪贴板并提示。
- **未实现「复制文件对象 CF_HDROP」**：设计稿 §2.4 的 \`Ctrl+C\` 语义变更不属于本次 brief 的 7 个动作清单，且需要改 \`src/clipboard.rs\`（写范围外）。因此 \`Ctrl+C\` **保持旧语义（复制路径）**，动作清单里给显式「复制路径」——有意收敛，不破坏既有习惯。
- **面板用 Window 而非行内动作条**：任务卡要求「egui 弹窗、键盘可操作」，居中 Window 能容纳 7 项且不挤压结果列表。
- **Ctrl+Enter 复用 Reveal**：设计稿列出的快捷键，与面板同一 \`execute_action\`，一行成本；不改 Enter 默认语义。
- **失败一律可见**：所有分支都写 \`self.status\`（打开/Explorer/终端失败、剪贴板被占用、二进制拒绝、超限），没有仅 \`eprintln\` 的静默路径。

### 11.4 未做 / 限制

- **脚本化键盘 ↑↓ 未跑通**：本机非交互会话下合成方向键（\`SendKeys\` / \`keybd_event\` / 扫描码 \`SendInput\`）在中文输入法与焦点切换后不稳定，无法稳定把面板光标移到第 3 项再断言剪贴板。光标循环已抽成纯函数 \`action_cursor_step\`（含边界/空列表单测）；Enter 执行路径已用真实按键验证（默认项「打开」生效）。**建议 Lead 手测一次**：Ctrl+K → ↓↓ → Enter，确认剪贴板为选中文件路径。
- **右键菜单项未逐项点击**：菜单项全部改走 \`RowAction::Act\`（与面板同一路径），编译期保证一致；鼠标点击自动化同样受限。
- **终端动作未真启动**：本机 \`wt.exe\` 存在（WindowsApps 别名），两分支参数由单测锁定；为避免弹出终端影响用户会话未做真实 spawn。
- 不 commit（任务卡）；T4.5/T4.7 主体已随 \`4e7b4b2\` 由 Lead 提交，之后只追加「光标纯函数 + 单测」一小段（未提交）。

## 12. T4.7 首次启动 3 步引导（2026-11-30）

> 设计：M4-ux.md §2.6；任务卡 T4.7。只改 \`src/app.rs\`。

### 12.1 交付内容

| 项 | 位置 | 说明 |
|---|---|---|
| 版本号 | app.rs（\`Prefs.onboarding_version: u32\` + \`#[serde(default)]\`） | 0 = 未完成（显示引导），\`ONBOARDING_VERSION = 1\` = 完成/跳过（不再自动出现）；升常量才会对老用户重弹；旧版 prefs 缺字段按 0 处理 |
| 状态机 | app.rs（\`OnboardingState\`） | \`for_version()\` 决定可见性，\`next()/prev()/is_last()/skip()\`；3 步 = \`ONBOARDING_STEPS\`。纯数据，单测不碰真实配置文件 |
| 引导条 | app.rs（\`show_onboarding_banner\`） | \`TopBottomPanel::top("onboarding_banner")\` 在搜索面板上方：非模态、不抢焦点、不阻塞搜索；左侧「新手引导 N/3」，右侧「◀ 上一步」「下一步 ▶」/「知道了」、「跳过」 |
| 三步文案 | app.rs（\`onboarding_step_text\`） | ① 呼出热键：显示 prefs 里实际生效的 \`hotkey_label()\`；② 索引状态：\`index::stats()\` 的 \`entries\`/\`load_ms\` 通俗化，\`entries == 0\`（首启未建好）时改说「索引准备中」，不显示误导性的 0；③ 完成：提示 Ctrl+K / Space / Ctrl+P 与「设置里可重新显示」 |
| 持久化 | app.rs（\`finish_onboarding\`） | 「知道了」与「跳过」同一函数：隐藏 + 版本号写 1 + \`save_prefs()\` + 状态栏反馈；重启不再出现 |
| 重新显示 | app.rs（设置窗口「新手引导」） | 「重新显示新手引导」把版本号清 0 并重建状态机，关闭设置后引导条再现 |
| 索引快照 | app.rs（\`onboarding_index\`） | 进入第 2 步时取一次 \`index::stats()\`（entries, load_ms），UI 线程不每帧读索引/状态文件 |
| 隔离安全 | app.rs（\`prefs_path\`） | \`RUST_SEEK_TEST_ISOLATED=1\` 时 prefs 落 \`RUST_SEEK_STATE_DIR/prefs.json\`（未设则进程级临时目录），验收实例绝不读写真实用户 prefs；正常启动路径不变 |
| 单测 | app.rs（\`action_onboarding_tests\`） | 5 条：3 步状态机（0→1→2→\`next()\` 在末步返回 false→\`prev()\`）、版本号门控、（真实热键 / 准备中不出现 0 / 就绪带条目数与 ms / 末步提 Ctrl+K）、\`Prefs\` 往返 + 旧 prefs 缺字段兼容 |

### 12.2 实测

| 验收项 | 环境 / 截图 | 结果 |
|---|---|---|
| 首启显示 3 步 | 隔离实例 + \`onboarding_version=0\`，\`smoke/i1-step1.png\` \`i2-step2.png\` \`i3-step3.png\` | 依次显示「新手引导 1/3」（实际热键文案）、「2/3」（索引准备中）、「3/3」（完成提示 + 「知道了」）；三帧哈希两两不同 |
| 引导不阻塞搜索 | 第 2 步显示期间输入 \`app\`（\`q6-panel.png\`） | 引导条与结果列表同时可见，搜索框可聚焦输入 |
| 跳过写版本号 | 点「跳过」后读 \`<STATE_DIR>/prefs.json\` | \`onboarding_version\` **0 → 1**，引导条消失（\`m1-banner.png\` ≠ \`m2-skipped.png\`） |
| 重启不再显示 | 同状态目录重启；另以预置 version=1 启动（\`smoke/v1-boot.png\`） | 无「新手引导」行，工具栏直接贴搜索框上方（对比 version=0 的 \`i1-step1.png\`） |
| 真实 prefs 不受影响 | 冒烟 + e2e 全程 | 真实 \`%LOCALAPPDATA%\rust-seek\prefs.json\` SHA256 与 mtime 前后一致；隔离 prefs 落在 \`--state-dir\` |
| 单测 / 构建 | 同 §11.2 | 295 passed / 0 failed；release 构建通过 |

### 12.3 决策与差异

- **上方引导条而非空态卡**：任务卡明确「搜索面板上方、可关闭、非模态、不阻塞搜索」，故用 \`TopBottomPanel\`；设计稿 §2.6 的「空结果区引导卡」是更早形态，未采用。
- **第 3 步用「知道了」显式收尾**：完成动作必须显式触发才写版本号，避免没读完就被判完成；「跳过」任何一步可点。
- **索引数据只取一次**：进入第 2 步快照 \`index::stats()\`，不破坏 T4.1「UI 线程零文件 IO」红线。
- **隔离 prefs 重定向**：没有这条就无法安全验收「清空 prefs → 首启」；仅在 \`RUST_SEEK_TEST_ISOLATED=1\` 下生效。
- **版本号语义**：只比较 \`< ONBOARDING_VERSION\`，未来升版本即可重弹，不需要第二套 flag。

### 12.4 未做 / 限制

- **「知道了」按钮的自动点击未断言**：脚本里最终按钮坐标受布局影响，点击会落到相邻按钮；「跳过」路径已验证写版本号 1（同一 \`finish_onboarding\`，单测覆盖状态机）。建议 Lead 手测「走完 3 步 → 知道了 → 重启不再出现」。
- **纯键盘走完引导（Tab/Enter）未验证**：egui Tab 焦点链在隔离实例里同样受合成输入限制；按钮均可鼠标点击，且引导条不抢输入焦点。
- **设置页「重新显示新手引导」未点击验证**：与清 0 同一路径（单测覆盖 \`for_version(0).visible\`）。
- 不 commit，产物只落 \`target/verify-t45*\`。

### 12.5 复现命令

    cargo test --lib --target-dir F:/projects/rust-seek/target/verify-t45-dev
    cargo test --lib action_onboarding --target-dir F:/projects/rust-seek/target/verify-t45-dev
    cargo build --release --bins --target-dir F:/projects/rust-seek/target/verify-t45

隔离实例（PowerShell；结束按 PID 杀掉，不碰用户实例）：

    $env:LOCALAPPDATA='F:/projects/rust-seek/target/verify-t45-smoke/lappdata'
    $env:RUST_SEEK_INSTANCE_SUFFIX='t45-final'
    $env:RUST_SEEK_TEST_ISOLATED='1'
    $env:RUST_SEEK_READONLY='1'
    $env:RUST_SEEK_NO_UPDATE='1'
    $env:RUST_SEEK_STATE_DIR='F:/projects/rust-seek/target/verify-t45-smoke/state'
    $env:RUST_SEEK_FRAME_LOG='F:/projects/rust-seek/target/verify-t45-smoke/frames.json'
    # 首启引导：state 目录里放 {"onboarding_version":0,...} 的 prefs.json；不想看引导就写 1
    F:/projects/rust-seek/target/verify-t45/release/rust-seek.exe

成套冒烟脚本（取窗口/置顶/截图/真实 prefs 前后 SHA256 比对/按 PID 收尾）：\`target/verify-t45-smoke/run-smoke.ps1\`、\`run-e2e-q.ps1\`、\`run-bootcheck.ps1\`（均在 \`target/\` 下，不入库）。



## 13. T4.8 可见态带结果帧耗时 + 纯键盘链路验收（2026-12-01）

> 任务卡 T4.8（M4 出口条件）。本切片只新增 `scripts/acceptance/test_ui_frames.ps1`；**未改 `src/`、未改 Cargo.toml、未 commit、未加依赖**。产物在 `target/verify-t48/`（不入库）。

### 13.1 交付

| 项 | 位置 | 说明 |
|---|---|---|
| 验收脚本 | `scripts/acceptance/test_ui_frames.ps1`（新） | 起隔离实例 → 置可见 → 驱动出结果 → 读 `RUST_SEEK_FRAME_LOG` 断言 `frame_p95_us <= 16000`；纯键盘链路源码级断言（输出行号）；PASS/FAIL/SKIP 表 + 退出码；失败打印帧日志/进程状态诊断；结束只按自己的 PID 杀实例 |
| 产物 | `target/verify-t48/` | `frames.json`（帧日志）、`shots/results-empty.png` / `results-ok.png`（结果截图证据）、`state/prefs.json`（隔离 prefs）、`lappdata/`（隔离 LOCALAPPDATA） |

### 13.2 驱动「带结果」的可行路径（先试任务卡给的两条，再退到替身）

| 路径 | 结论 | 源码证据 |
|---|---|---|
| P1 预置 prefs 让面板打开即带查询 | **不可行** | `Prefs`（app.rs:317）共 18 个字段，**没有 pattern 字段**；pattern 初值恒为 `String::new()`（app.rs:1124）。prefs 只能恢复 last_path / scope / last_mode / sort / ext 等 |
| P2 用 `--search` 预置 GUI | **不可行** | main.rs:48 先跑 `cli::run_if_requested()` 并 `std::process::exit`，`eframe::run_native` 在 main.rs:169；`--search` 由 cli.rs:310 处理，是无窗口的 headless CLI 通道 |
| P3 替身（已采用）：向**隔离实例自己的 HWND** 投递 `WM_KEYDOWN + WM_CHAR + WM_KEYUP` | **可行，已实测** | 搜索框首帧自动聚焦（app.rs:2731），投递后触发 live search（app.rs:2487-2503）。**不用全局 SendInput、不抢焦点、不经过中文 IME 组合链**；每条字符的 3 条消息必须相邻入队（winit KeyEventBuilder 用 PeekMessage 把 WM_CHAR 并进前一条 KEYDOWN） |
| 交叉计数（「直接调用查询」） | 可行 | `seek --search rs --roots F:/projects/rust-seek --count` → **26**（CLI 是文件名**字面量**口径；GUI 侧默认开容错、含子序列命中，所以打到 2000 上限。两者口径不同但都 >0） |

**启动方式偏离（如实记录）**：任务卡写「起隔离实例（`--hidden`）→ Win32 `ShowWindow(SW_SHOW)` 让它可见」。实测在本构建上 `--hidden` 启动后 App 用 `ViewportCommand::Visible(false)` 自隐，**此后投递给该 HWND 的 WM_* 消息不再被处理**（帧计数冻结；连 `WM_SYSCOMMAND/SC_MINIMIZE` 都不生效，可反过来当「消息是否被派发」的判据）。故改为**直接可见启动**（不带 `--hidden`），随后仍执行 `ShowWindow(SW_SHOW)` + `SetWindowPos(SWP_SHOWWINDOW)` + `SetForegroundWindow`。隔离度不变：独立 `RUST_SEEK_INSTANCE_SUFFIX` / `RUST_SEEK_STATE_DIR` / `LOCALAPPDATA`，`RUST_SEEK_TEST_ISOLATED=1`、`RUST_SEEK_READONLY=1`、`RUST_SEEK_NO_UPDATE=1`。

**踩坑（已写进脚本注释）**：
- **不要补发 Enter「兜底」**：结果已存在时 Enter = 打开选中文件（app.rs:2651-2666 `open::that`），实测会拉起默认程序 / OpenWith 对话框，并**卡住后续 `PrintWindow` 截图**（本轮曾因此把脚本挂死 5 分钟）。「目录」范围已开 live search，不必按 Enter。
- `PrintWindow(PW_RENDERFULLCONTENT)` 对 GL 窗口是可靠的截图证据，但**同步跨线程**：窗口忙碌/被系统对话框挡住时可能长时间阻塞，所以轮询截图次数要克制。
- 隔离 prefs 里把 `dock_bottom` 置 `false`：否则「失焦 300 ms 自动收起」（app.rs:2462-2481）在非交互会话（`SetForegroundWindow` 失败）下会把窗口收走，测量口径失效。

### 13.3 断言清单与实跑结果

exe：`target/lead-r14/release/rust-seek.exe`，sha256 `E343D62EDC8C37EF…`，mtime 2026-11-30T17:09:24Z（>= 最后一次 src 提交 `dc276c2` @ 17:02:08Z）；git HEAD `8528488`。

| # | 断言 | 结果 |
|---|---|---|
| 1 | 构建新鲜度：exe 不早于最后一次 src 提交 | PASS |
| 2 | P1「预置 prefs 自动搜索」确实做不到（PASS = 结论成立、如实报告） | PASS（app.rs:317 / app.rs:1124） |
| 3 | P2 `--search` 是 CLI 前置通道，不能预置 GUI 查询 | PASS（main.rs:48 < main.rs:169） |
| 4 | `Space` → 预览切换 | PASS（app.rs:2593 `key_pressed(Key::Space)`；`toggle_preview` app.rs:3241） |
| 5 | `Esc` → 关闭链路 | PASS（app.rs:1551） |
| 6 | `Esc` **优先关预览**（不是先收窗口） | PASS（预览分支 app.rs:2452 → `preview.close()` app.rs:2453 **早于** 收起窗口 app.rs:2455） |
| 7 | `Ctrl+K` → 动作面板 | PASS（app.rs:2548 `Key::K && modifiers.ctrl`） |
| 8 | `↑/↓` → 结果选择 | PASS（ArrowUp app.rs:1628 / ArrowDown app.rs:1629；导航逻辑 app.rs:2565-2588） |
| 9 | `Enter` → 打开选中项 | PASS（Enter app.rs:1630；`open::that(&win)` app.rs:2666） |
| 10 | 搜索框首帧自动聚焦（注入文本的前提） | PASS（app.rs:2731 `pat_resp.request_focus()`） |
| 11 | 隔离实例启动 + 窗口可见 | PASS（`fg_now=False`：非交互会话前台锁，已用 `dock_bottom=false` 规避） |
| 12 | 帧日志建立 | PASS |
| 13 | 结果列表已填充（结果区亮像素占比：空 0.21% → **3.37%**，阈值 1.2% / 4×空基线；`results-ok.png` 可见「显示 2000/2000」「找到 2000+ 个文件（已截断）」、搜索框为 `rs`） | PASS（第 1 次注入即成功） |
| 14 | 帧样本量 ≥ 200，且测量期间 `hidden_frames` 不增长 | PASS（Δframes=716，hiddenΔ=0） |
| 15 | **可见态单帧 P95 ≤ 16000 µs（16 ms）** | **PASS：p95 = 620 µs** |
| 16 | CLI 交叉计数 > 0 | PASS（26） |
| 17 | 启动前已存在的 rust-seek 实例全部仍在（未误杀用户实例） | PASS（pid 51864） |
| 18 | 真实用户 `prefs.json` 未被写 | PASS（mtime/大小前后一致） |

合计 **PASS=21 FAIL=0 SKIP=0 WARN=1**（WARN = `SetForegroundWindow` 未生效），**退出码 0**。

### 13.4 T4.8 帧耗时实测与瓶颈

同一构建多次复跑（每次 6 s 测量窗口，鼠标移动驱动 ~100-125 次）：

| 轮次 | GUI 结果数 | frames（测量期 Δ） | P50 | P95 | max | 可见行数估计 |
|---|---:|---:|---:|---:|---:|---:|
| 1（首次 PASS） | 1740 | 1202 | 353 µs | 401 µs | 1.40 ms | ~19 |
| 2 | 2000（上限） | 916 | 348 µs | 395 µs | 7.42 ms | ~19 |
| 3（最终） | 2000（上限） | 716 | 366 µs | **620 µs** | 6.97 ms | ~19 |

- **结论：可见态带结果的 P95 = 0.40–0.62 ms，远低于 16 ms（60 fps），M4 单帧出口条件达标**。任务卡要求「仅当 P95 超 16 ms 才写瓶颈定位、且本切片不改源码」——未超限，无需改源码。
- 口径：帧计时来自 `src/perf.rs`（1024 帧环形窗口，nearest-rank P95）；egui 是事件驱动、静止不重绘，故用 `WM_MOUSEMOVE` 指针移动驱动重绘（与既有 T4.1/T4.2 口径一致）；读 JSON 前等过 2 s 落盘周期再补两帧，确保读到最新快照。
- `max` 的 1.4–7.4 ms 落在「搜索启动 + 结果批量落地」的那几帧（排序 / 行高预计算），不在 P95（1024 帧窗口）的代表性区间内；P95 稳定 < 1 ms。
- **若将来超 16 ms，按这三处定位**：① 可见行数 = 结果区高度 / 行高（文件名模式 22 pt，`result_row_height` app.rs:1457-1462），本窗约 19 行，文本模式/预览展开会变高；② 每帧重算行高向量 + 可视区域布局（`show_viewport` app.rs:3114，行高预计算 app.rs:3099-3115）；③ 结果批量落地时的 `sort_results` 与「⚠ 结果已截断」分支。本轮未观察到每帧重建 GPU 纹理（未触发图片纹理路径）。
- 可见行数只有 ~19 行：2000 条结果**不等于**每帧渲染 2000 行——虚拟化生效，这也是 P95 能 <1 ms 的主因。

### 13.5 M4 出口验收（本切片覆盖部分）

- [x] **UI 单帧 ≤ 16 ms（帧计时埋点，可见态 + 结果列表已填充）**：P95 = 0.62 ms（样本 Δ716 帧；另两轮 0.40 / 0.40 ms）
- [x] **纯键盘链路（源码级证据）**：Space / Esc（优先关预览）/ Ctrl+K / ↑↓ / Enter 均有 `key_pressed` 处理，行号见 §13.3
- [x] 隔离与安全：未写真实 prefs / 索引缓存；未 kill 用户实例；按 PID 收尾
- [ ] **未覆盖 / 未自动化（如实标注）**：
  - 预览**带内容**（Space 后的文本/图片纹理）帧耗时；`Ctrl+K` 动作面板**打开期间**的帧耗时；结果列表**滚动**（滚轮 / ↑↓ 到列表深处）帧耗时——本轮只用指针移动驱动，未做滚动压力。
  - 键盘链路的**行为**验证只到「源码级 + 打字注入」：真实按键的 Space / Esc / Ctrl+K / ↑↓ / Enter 端到端未自动化（合成方向键/组合键在中文 IME + 焦点切换下不稳定，T4.5 已记录同一限制）；「Esc 优先关预览」只有代码顺序证据，未实跑。
  - 非交互会话 `SetForegroundWindow` 失败 → **失焦自动收起**路径未验证；真实中文 IME 输入未覆盖。
  - 隐藏态空闲 CPU 属 T4.1（`target/acceptance/run-t41-isolated.ps1` 已有）。

### 13.6 复跑命令

    # 默认：自动取 target 下最新 release 构建（多切片并行时会给出 WARN 并记录所选 exe）
    pwsh scripts/acceptance/test_ui_frames.ps1

    # 验收留证推荐：显式固定二进制
    pwsh scripts/acceptance/test_ui_frames.ps1 -ExePath F:/projects/rust-seek/target/lead-r14/release/rust-seek.exe

    # 其它可选参数：-Pattern rs -SearchRoot F:/projects/rust-seek -MeasureSec 6 -P95LimitUs 16000 -NoDrive

退出码：0 = 无 FAIL；1 = 有 FAIL。产物：`target/verify-t48/frames.json`、`target/verify-t48/shots/{results-empty,results-ok}.png`、`target/verify-t48/state/prefs.json`。脚本幂等（每次清自己的 frames/prefs 后重跑），不写真实用户目录。
