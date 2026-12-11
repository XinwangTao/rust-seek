use crate::clipboard::{self, ClipKind, ClipSummary};
use crate::fastwalk::{self, Step};
use crate::index;
use crate::integration;
use crate::qos;
use crate::searcher::{
    clean_pattern, looks_like_path, path_is_system_root, search_file,
    search_filename_meta_path, search_filename_with, SearchResult,
};
use eframe::egui;
use egui::{Color32, RichText, ScrollArea, TextEdit, Ui};
use crate::telemetry::Level;
use regex::{Regex, RegexBuilder};
use std::collections::HashSet;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

// 帧计时（M4/T4.1 验收基础设施）。用 `#[path]` 声明是因为 lib.rs 不在本切片的
// 可写范围：`src/perf.rs` 作为 app 模块的子模块挂载，验收构建与单测同样可见。
#[path = "perf.rs"]
pub mod perf;

// T4.2/T4.3 新增模块：预览读取器与 Frecency 存储。同样用 #[path] 挂到 app 下，
// 避免改 lib.rs（并行 worker 正在改它）。
#[path = "preview.rs"]
pub mod preview;
#[path = "frecency.rs"]
pub mod frecency;
// T4.4 新增模块：中文拼音首字母 / 全拼 / 路径段缩写容错。同样用 #[path] 挂到 app 下，
// 避免改 lib.rs；只在「文件名 + 纯文本（F 勾选）+ 开关开启」时参与匹配。
#[path = "fuzzy.rs"]
pub mod fuzzy;

enum SearchMsg {
    Result(SearchResult),
    /// 中途状态提示（如「索引零命中，正在深度扫描」）
    Status(String),
    /// 结束：耗时、遍历到的条目数、实际搜索范围（便于看清整机到底搜了哪些盘），
    /// 以及零命中时的「有目录默认不搜」提示（T1.1q：与 CLI/MCP 同一判定，GUI 只在
    /// 零命中且本次 roots 与排除前缀确有交集时显示）。
    Done {
        ms: u128,
        visited: u64,
        scope: String,
        excluded_hint: Option<String>,
    },
}

/// 主面板视图：文件搜索 / 剪切板历史（Ctrl+Shift+V 直接进入后者）
#[derive(PartialEq, Clone, Copy)]
enum PanelView {
    Search,
    Clipboard,
}

/// 剪切板面板的 UI 状态（历史本体在监听线程的 Store 里）
struct ClipUi {
    store: Arc<Mutex<clipboard::Store>>,
    rx: Receiver<()>,
    summaries: Vec<ClipSummary>,
    textures: std::collections::HashMap<u64, egui::TextureHandle>,
    /// 解码失败的缩略图：不缓存的话每帧都会重新开文件解析一遍
    failed_thumbs: std::collections::HashSet<u64>,
    filter: String,
    selected: usize,
    status: String,
    focus_filter: bool,
    /// 搜索框是否持有焦点（持有时 Del 不删条目，避免和文本编辑冲突）
    filter_focused: bool,
}

/// 剪切板面板的延迟动作（在 UI 闭包内收集、闭包外执行）
enum ClipAction {
    Restore(u64),
    Delete(u64),
}

impl ClipUi {
    fn refresh(&mut self) {
        if let Ok(store) = self.store.lock() {
            self.summaries = store.summaries();
        }
        if self.selected >= self.summaries.len() {
            self.selected = self.summaries.len().saturating_sub(1);
        }
        // 丢掉已删除条目的缩略图纹理
        self.textures.retain(|id, _| self.summaries.iter().any(|s| s.id == *id));
    }

    /// 过滤后的列表下标（图片条目按「图片」关键字匹配）
    fn visible(&self) -> Vec<usize> {
        let q = self.filter.trim().to_lowercase();
        if q.is_empty() {
            return (0..self.summaries.len()).collect();
        }
        self.summaries
            .iter()
            .enumerate()
            .filter(|(_, s)| match s.kind {
                ClipKind::Text => s.preview.to_lowercase().contains(&q),
                ClipKind::Image => "图片 image png".contains(&q) || format!("{}x{}", s.width, s.height).contains(&q),
            })
            .map(|(i, _)| i)
            .collect()
    }
}

#[derive(PartialEq, Clone, Copy, serde::Serialize, serde::Deserialize)]
enum SearchMode { Text, Filename }

const MAX_HISTORY: usize = 20;
const COLLAPSE_THRESHOLD: usize = 5;
/// Cap results to avoid rendering tens of thousands of items
const MAX_RESULTS: usize = 2000;

fn default_true() -> bool { true }

/// 结果排序方式
#[derive(PartialEq, Clone, Copy, serde::Serialize, serde::Deserialize, Default)]
enum SortKey {
    #[default]
    Path,
    Modified,
    Size,
    /// 常用/智能：按 Frecency（打开次数 + 最近打开程度）+ pinned 置顶排序。
    /// 默认排序仍是 Path，不改变既有行为。
    Frecency,
}

/// 一次文件名查询的匹配计划：已有的正则路径，或 Everything 风格语法查询。
///
/// 语法查询的「简单字面量」会退化成单正则（继续吃索引的字面量连续扫描快路径），
/// 其余情况走通用匹配器（AND/OR/否定/通配符组合）。
enum FilePlan {
    Regex { re: Regex, match_path: bool },
    Syntax(crate::ql::Query),
    /// 文件名模式 + 纯文本（F 勾选）+ 容错开关开启（T4.4）：
    /// 先按字面量正则判定（保持既有快路径与命中高亮），未命中再按
    /// 拼音首字母 / 全拼 / 路径段缩写 / 子序列兜底。
    Fuzzy {
        re: Regex,
        match_path: bool,
        pattern: String,
    },
}

/// 把匹配计划包装成 `index::ItemMatcher`：索引扫描与日志回放共用同一份判定。
struct FilePlanMatcher<'a>(&'a FilePlan);

impl crate::index::ItemMatcher for FilePlanMatcher<'_> {
    fn matches(&self, name: &str, path: &str) -> bool {
        match self.0 {
            FilePlan::Regex { re, match_path } => {
                re.is_match(if *match_path { path } else { name })
            }
            FilePlan::Syntax(q) => q.matches(name, path),
            FilePlan::Fuzzy { re, match_path, pattern } => {
                let target = if *match_path { path } else { name };
                re.is_match(target) || fuzzy::fuzzy_score(pattern, name, path).is_some()
            }
        }
    }
    fn fast_literal(&self) -> Option<&Regex> {
        match self.0 {
            FilePlan::Regex { re, match_path } if !*match_path && crate::index::safe_literal(re) => {
                Some(re)
            }
            _ => None,
        }
    }
}

/// 命中条目 → 结果行（索引命中 / 日志回放 / 遍历共用）。
fn hit_to_result(
    plan: &FilePlan,
    path: &std::path::Path,
    size: u64,
    modified: Option<std::time::SystemTime>,
) -> Option<SearchResult> {
    match plan {
        FilePlan::Regex { re, match_path } => {
            search_filename_meta_path(path, re, *match_path, || Some((size, modified)))
        }
        FilePlan::Syntax(q) => {
            search_filename_with(path, |name, full| q.matches(name, full), || {
                Some((size, modified))
            })
        }
        // 字面量正则优先：命中时保留命中区间（行内高亮）；没命中才用容错分数兜底，
        // 此时 ranges 为空 —— 排序阶段据此区分「字面量命中」与「拼音/缩写命中」。
        FilePlan::Fuzzy { re, match_path, pattern } => search_filename_meta_path(
            path,
            re,
            *match_path,
            || Some((size, modified)),
        )
        .or_else(|| {
            search_filename_with(
                path,
                |name, full| fuzzy::fuzzy_score(pattern, name, full).is_some(),
                || Some((size, modified)),
            )
        }),
    }
}


impl SortKey {
    fn label(self) -> &'static str {
        match self {
            SortKey::Path => "路径",
            SortKey::Modified => "修改时间",
            SortKey::Size => "大小",
            SortKey::Frecency => "常用",
        }
    }
    const ALL: [SortKey; 4] = [SortKey::Path, SortKey::Modified, SortKey::Size, SortKey::Frecency];
}

/// 容错（拼音/路径缩写）是否对本次查询生效（T4.4）。
///
/// 判定表（自上而下，互斥）：Everything 语法模式 / 正则模式 / 文本内容模式 一律不启用；
/// 只有「文件名模式 + 纯文本（F 勾选）+ 设置开关开启」三者同时成立才启用。
fn fuzzy_active(
    mode: SearchMode,
    fixed_string: bool,
    syntax_enabled: bool,
    fuzzy_enabled: bool,
) -> bool {
    fuzzy_enabled && matches!(mode, SearchMode::Filename) && fixed_string && !syntax_enabled
}

/// 搜索范围
#[derive(PartialEq, Clone, Debug, serde::Serialize, serde::Deserialize, Default)]
enum Scope {
    /// 整机：所有本地磁盘
    #[default]
    Machine,
    /// 单个磁盘，如 "F:"
    Drive(String),
    /// 自定义目录（路径输入框 / 拖入的文件夹）
    Folder,
}

impl Scope {
    fn label(&self) -> String {
        match self {
            Scope::Machine => "整机".to_string(),
            Scope::Drive(d) => format!("{d} 盘"),
            Scope::Folder => "指定目录".to_string(),
        }
    }
}

/// 文件类型筛选（按扩展名分组，作用于搜索阶段，避免整机搜索读取无关文件）
#[derive(PartialEq, Clone, Copy, serde::Serialize, serde::Deserialize, Default)]
enum FileKind {
    #[default]
    All,
    Doc,
    Image,
    Video,
    Audio,
    Code,
    Archive,
}

impl FileKind {
    fn label(self) -> &'static str {
        match self {
            FileKind::All => "全部类型",
            FileKind::Doc => "文档",
            FileKind::Image => "图片",
            FileKind::Video => "视频",
            FileKind::Audio => "音频",
            FileKind::Code => "代码",
            FileKind::Archive => "压缩包",
        }
    }

    const ALL: [FileKind; 7] = [
        FileKind::All,
        FileKind::Doc,
        FileKind::Image,
        FileKind::Video,
        FileKind::Audio,
        FileKind::Code,
        FileKind::Archive,
    ];

    fn exts(self) -> &'static [&'static str] {
        match self {
            FileKind::All => &[],
            FileKind::Doc => &[
                "pdf", "doc", "docx", "xls", "xlsx", "ppt", "pptx", "txt", "md", "rtf",
                "csv", "odt", "ods", "odp", "epub", "mobi",
            ],
            FileKind::Image => &[
                "png", "jpg", "jpeg", "gif", "bmp", "webp", "svg", "ico", "tif", "tiff",
                "heic", "raw", "cr2", "nef", "psd",
            ],
            FileKind::Video => &[
                "mp4", "mkv", "avi", "mov", "wmv", "flv", "webm", "m4v", "ts", "rmvb", "mpg",
            ],
            FileKind::Audio => &[
                "mp3", "wav", "flac", "ogg", "aac", "m4a", "wma", "ape", "opus", "mid",
            ],
            FileKind::Code => &[
                "rs", "py", "js", "ts", "tsx", "jsx", "go", "c", "cpp", "cc", "h", "hpp",
                "java", "cs", "rb", "php", "sh", "bat", "ps1", "json", "toml", "yaml", "yml",
                "xml", "html", "css", "scss", "sql", "lua", "kt", "swift", "vue",
            ],
            FileKind::Archive => &[
                "zip", "rar", "7z", "tar", "gz", "bz2", "xz", "tgz", "iso", "cab",
            ],
        }
    }
}

#[derive(Default, serde::Serialize, serde::Deserialize)]
struct Prefs {
    path_history: Vec<String>,
    pattern_history: Vec<String>,
    last_path: String,
    last_mode: Option<SearchMode>,
    #[serde(default)]
    hotkey_preset: usize,
    /// 呼出时停靠在屏幕底部（任务栏上方居中），Esc 隐藏
    #[serde(default = "default_true")]
    dock_bottom: bool,
    /// 隐藏任务栏搜索框之前 SearchboxTaskbarMode 的原值（None = 原先没有该值）
    #[serde(default)]
    searchbox_prev: Option<Option<u32>>,
    /// 结果排序方式
    #[serde(default)]
    sort_key: SortKey,
    /// 排序方向：None = 各键的自然方向（路径升序 / 时间·大小降序）；Some(true)=升序
    #[serde(default)]
    sort_asc: Option<bool>,
    /// 文件名模式启用 Everything 风格查询语法（空格=AND、| =OR、! 取反、* ? 通配符）
    #[serde(default)]
    syntax: bool,
    /// 后缀筛选（逗号分隔，如 "rs,toml"）
    #[serde(default)]
    ext_filter: String,
    /// 搜索范围（整机 / 指定磁盘 / 指定目录），默认整机
    #[serde(default)]
    scope: Scope,
    /// 文件类型筛选
    #[serde(default)]
    file_kind: FileKind,
    /// 整机搜索时跳过系统大头目录（Windows / Program Files / ProgramData…）
    #[serde(default = "default_true")]
    prune_system: bool,
    /// 记录打开过的文件（Frecency「常用」排序的数据来源）；默认开、可一键关闭/清空
    #[serde(default = "default_true")]
    frecency_enabled: bool,
    /// 拼音首字母 / 全拼 / 路径段缩写容错（仅文件名模式 + 纯文本 F 勾选时生效）
    #[serde(default = "default_true")]
    fuzzy_enabled: bool,
    /// T4.6 三档性能预设：None = 平衡（自动）；"powersave" = 省电优先；
    /// "performance" = 性能优先。只改进程内 QoS 档位，不改变索引/搜索语义。
    #[serde(default)]
    perf_preset: Option<String>,
    /// T4.7 首次启动 3 步引导的版本号：0 = 未完成（显示引导条），
    /// 1 = 已完成/已跳过（不再自动出现）。升 ONBOARDING_VERSION 才会对老用户再弹一次。
    #[serde(default)]
    onboarding_version: u32,
}

impl Prefs {
    fn load() -> Self {
        prefs_path()
            .and_then(|p| std::fs::read_to_string(p).ok())
            .and_then(|s| serde_json::from_str(&s).ok())
            .unwrap_or_default()
    }
    #[allow(dead_code)]
    fn save(&self) {
        if let Some(p) = prefs_path() {
            if let Ok(s) = serde_json::to_string(self) {
                let _ = std::fs::create_dir_all(p.parent().unwrap());
                write_prefs_file(&p, &s);
            }
        }
    }
}

fn prefs_path() -> Option<std::path::PathBuf> {
    // 隔离验收实例（RUST_SEEK_TEST_ISOLATED=1）绝不碰真实用户 prefs：
    // 与 frecency（进程级临时目录）和 RUST_SEEK_STATE_DIR 的隔离约定一致，
    // 验收里「清空 prefs 看首启引导」才能安全地真的清空。
    if crate::integration::test_isolated() {
        let dir = std::env::var_os("RUST_SEEK_STATE_DIR")
            .map(std::path::PathBuf::from)
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or_else(|| {
                std::env::temp_dir().join(format!("rust-seek-test-{}", std::process::id()))
            });
        return Some(dir.join("prefs.json"));
    }
    Some(dirs::data_local_dir()?.join("rust-seek").join("prefs.json"))
}

/// 原子写配置：先写同目录临时文件再 rename。
/// 搜索线程与输入框会并发触发保存，直接 `fs::write` 截断重写可能留下半截 JSON，
/// 而 `Prefs::load` 解析失败会静默回退默认值 —— 等于用户配置被清空。
fn write_prefs_file(p: &std::path::Path, s: &str) {
    let tmp = p.with_extension(format!("json.{}.tmp", std::process::id()));
    if std::fs::write(&tmp, s).is_ok() && std::fs::rename(&tmp, p).is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
}

// ============================================================================
// T4.7：首次启动 3 步引导（非模态引导条）
// ============================================================================
//
// 设计约束（M4-ux.md §2.6 + 任务卡 T4.7）：
// - 首次启动（prefs.onboarding_version < ONBOARDING_VERSION）在搜索面板上方显示
//   可关闭的引导条：不是模态窗、不抢输入焦点、不阻塞搜索与输入；
// - 3 步：① 呼出热键（显示 prefs 里实际生效的热键）→ ② 索引状态
//   （index::stats() 的 entries / load_ms，通俗文案）→ ③ 完成（写版本号 1）；
// - 「跳过」在任何一步都写版本号；设置面板可把版本号清 0 重新显示。

/// 引导版本号：升到 2 才会对老用户再弹一次（0 = 未完成）。
const ONBOARDING_VERSION: u32 = 1;
/// 引导步数（任务卡要求 3 步）。
const ONBOARDING_STEPS: u8 = 3;

/// 引导条状态机（纯数据，可单测）。
///
/// 步进只改内存状态；版本号只在「完成 / 跳过」时由 `App::finish_onboarding`
/// 写入 prefs —— 单测因此不需要触碰任何真实配置文件。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct OnboardingState {
    visible: bool,
    step: u8,
}

impl OnboardingState {
    /// 按已持久化的版本号决定是否显示（< ONBOARDING_VERSION 才显示）。
    fn for_version(version: u32) -> Self {
        Self {
            visible: version < ONBOARDING_VERSION,
            step: 0,
        }
    }

    /// 当前是否最后一步。
    fn is_last(&self) -> bool {
        self.step + 1 >= ONBOARDING_STEPS
    }

    /// 前进一步；已在最后一步返回 false（调用方据此显示「知道了」）。
    fn next(&mut self) -> bool {
        if self.is_last() {
            return false;
        }
        self.step += 1;
        true
    }

    fn prev(&mut self) {
        self.step = self.step.saturating_sub(1);
    }

    /// 跳过 / 完成：本进程内不再显示（版本号由调用方持久化）。
    fn skip(&mut self) {
        self.visible = false;
    }
}

/// 某一步的通俗文案。
///
/// `entries` / `load_ms` 来自 `index::stats()`；`entries == 0` 是首次启动
/// 索引还没建好时的常态，此时不显示「0 个文件」这种误导性数字。
fn onboarding_step_text(step: u8, hotkey_label: &str, entries: usize, load_ms: u64) -> String {
    match step {
        0 => format!(
            "① 随时呼出：按 {hotkey_label} 打开搜索面板（也可点任务栏托盘图标）。\
输入关键词即搜，↑↓ 选中，Enter 打开，Esc 收起。"
        ),
        1 => {
            if entries == 0 {
                "② 索引准备中：首次启动会在后台为整机建立索引（通常几分钟，期间照常可搜、只是稍慢）；建好后整机搜索是毫秒级，新文件会自动纳入。"
                    .to_string()
            } else {
                format!(
                    "② 索引就绪：已收录 {entries} 个文件/文件夹（载入耗时 {load_ms} ms），\
整机搜索是毫秒级，新文件会自动纳入。"
                )
            }
        }
        _ => "③ 完成：Ctrl+K 打开动作面板（复制路径/文件名/内容、在终端打开、复制 Markdown 链接），\
Space 预览，Ctrl+P 置顶。设置里可重新显示本引导。"
            .to_string(),
    }
}

// ============================================================================
// T4.6：状态胶囊（qos.json / stats.json 只读视图）+ 三档性能预设
// ============================================================================
//
// 设计约束（docs/optimization/M4-ux.md §2.5 + 任务卡）：
// - 胶囊显示的是**写者进程落盘**的 qos.json / stats.json，不直接读索引与 QoS 全局状态；
//   两个小文件每 2 s 读一次，放在独立线程里——UI 线程零文件 I/O。
// - 文件缺失 / 半截 / 非法 JSON 一律静默降级成「索引就绪」，绝不把解析错误显示给用户。
// - 三档预设只调 qos::force（进程内档位，不需要跨进程），不改变任何索引/搜索语义；
//   默认 None = 平衡（自动），与既有行为完全一致。

/// 胶囊刷新节奏（任务卡要求每 2 s 一次）。
const CAPSULE_INTERVAL: Duration = Duration::from_secs(2);

/// qos.json 的 UI 侧只读视图（只取胶囊要显示的字段）。
#[derive(Clone, Debug, Default, PartialEq)]
struct QosView {
    level: Option<Level>,
    /// switches 最后一条的 reason（稳定短串，见 qos::SwitchRecord）
    last_reason: Option<String>,
}

/// stats.json 的 UI 侧只读视图（只取 tooltip 要显示的字段）。
#[derive(Clone, Debug, Default, PartialEq)]
struct StatsView {
    entries: Option<u64>,
    last_refresh_us: Option<u64>,
    delta_segments: Option<u32>,
    delta_bytes: Option<u64>,
    publish_count: Option<u64>,
}

/// 胶囊数据：两个文件各自解析、各自容错（任一失败只缺那一半）。
#[derive(Clone, Debug, Default)]
struct CapsuleData {
    qos: Option<QosView>,
    stats: Option<StatsView>,
}

/// 解析 qos.json。缺失/半截/非法 JSON/不是对象 → None（调用方显示「索引就绪」）。
fn parse_qos_view(bytes: &[u8]) -> Option<QosView> {
    let value: serde_json::Value = serde_json::from_slice(bytes).ok()?;
    let obj = value.as_object()?;
    let level = obj
        .get("level")
        .and_then(|v| v.as_str())
        .and_then(qos::parse_level);
    // switches 是「旧 → 新」数组：最后一条就是最近一次切换。
    let last_reason = obj
        .get("switches")
        .and_then(|v| v.as_array())
        .and_then(|a| a.last())
        .and_then(|v| v.get("reason"))
        .and_then(|v| v.as_str())
        .map(str::to_string);
    Some(QosView { level, last_reason })
}

/// 解析 stats.json。缺失/半截/非法 JSON/不是对象 → None（tooltip 显示「暂不可读」）。
fn parse_stats_view(bytes: &[u8]) -> Option<StatsView> {
    let value: serde_json::Value = serde_json::from_slice(bytes).ok()?;
    let obj = value.as_object()?;
    let u64_of = |key: &str| obj.get(key).and_then(|v| v.as_u64());
    Some(StatsView {
        entries: u64_of("entries"),
        last_refresh_us: u64_of("last_refresh_us"),
        delta_segments: u64_of("delta_segments").map(|v| v.min(u32::MAX as u64) as u32),
        delta_bytes: u64_of("delta_bytes"),
        publish_count: u64_of("publish_count"),
    })
}

/// 从状态目录读一次：两个文件各自容错，读不到就是 None，不报错、不 panic。
fn read_capsule_data(dir: &std::path::Path) -> CapsuleData {
    let qos = std::fs::read(dir.join("qos.json"))
        .ok()
        .and_then(|bytes| parse_qos_view(&bytes));
    let stats = std::fs::read(dir.join("stats.json"))
        .ok()
        .and_then(|bytes| parse_stats_view(&bytes));
    CapsuleData { qos, stats }
}

/// 读侧状态目录，必须与 main.rs 的写者侧一致：
/// RUST_SEEK_STATE_DIR > %LOCALAPPDATA%\rust-seek > 系统本地数据目录。
fn capsule_state_dir() -> Option<std::path::PathBuf> {
    if let Some(dir) = std::env::var_os("RUST_SEEK_STATE_DIR") {
        let p = std::path::PathBuf::from(dir);
        if !p.as_os_str().is_empty() {
            return Some(p);
        }
    }
    let base = std::env::var_os("LOCALAPPDATA")
        .map(std::path::PathBuf::from)
        .or_else(dirs::data_local_dir)?;
    Some(base.join("rust-seek"))
}

/// 后台读线程：每 2 s 读一次状态文件；UI 线程只取 Arc 快照（无分配、无文件 I/O）。
struct CapsuleReader {
    shared: Arc<Mutex<Arc<CapsuleData>>>,
    stop: Arc<AtomicBool>,
}

impl CapsuleReader {
    fn spawn(dir: Option<std::path::PathBuf>) -> Self {
        let shared = Arc::new(Mutex::new(Arc::new(CapsuleData::default())));
        let stop = Arc::new(AtomicBool::new(false));
        if let Some(dir) = dir {
            let slot = shared.clone();
            let stop_flag = stop.clone();
            let _ = thread::Builder::new()
                .name("capsule-reader".into())
                .spawn(move || {
                    while !stop_flag.load(Ordering::Relaxed) {
                        let data = Arc::new(read_capsule_data(&dir));
                        if let Ok(mut guard) = slot.lock() {
                            *guard = data;
                        }
                        // 分两段睡：Drop 后最多 1 s 就退出，不拖住进程收尾。
                        for _ in 0..2 {
                            if stop_flag.load(Ordering::Relaxed) {
                                break;
                            }
                            thread::sleep(CAPSULE_INTERVAL / 2);
                        }
                    }
                });
        }
        Self { shared, stop }
    }

    /// 最近一次读取结果（首次读取完成前是空快照）。
    fn snapshot(&self) -> Arc<CapsuleData> {
        self.shared
            .lock()
            .map(|guard| Arc::clone(&guard))
            .unwrap_or_default()
    }
}

impl Drop for CapsuleReader {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
    }
}

/// 档位 → 通俗中文（任务卡的文案映射；None = 数据不可读）。
fn capsule_level_text(level: Option<Level>) -> &'static str {
    match level {
        Some(Level::Turbo) => "空闲加速中",
        Some(Level::Balanced) => "常规运行",
        Some(Level::Eco) => "省电模式",
        Some(Level::Freeze) => "已让出资源",
        None => "索引就绪",
    }
}

/// 档位圆点颜色（None = 读不到 qos.json，灰）。
fn capsule_level_color(level: Option<Level>) -> Color32 {
    match level {
        Some(Level::Turbo) => Color32::from_rgb(110, 200, 120),
        Some(Level::Balanced) => Color32::from_rgb(110, 165, 220),
        Some(Level::Eco) => Color32::from_rgb(230, 170, 60),
        Some(Level::Freeze) => Color32::from_rgb(140, 140, 150),
        None => Color32::GRAY,
    }
}

/// 条目数 → 「292 万文件」这类短文案。
fn format_entries(n: u64) -> String {
    if n >= 10_000 {
        let wan = n as f64 / 10_000.0;
        if wan >= 100.0 {
            format!("{wan:.0} 万文件")
        } else {
            format!("{wan:.1} 万文件")
        }
    } else {
        format!("{n} 文件")
    }
}

/// 胶囊短文案：条目数 + 档位；文件读不到时如实说「状态不可读」。
///
/// 以前 qos.json 读不到就退回「索引就绪」——**明明没索引也这么说**，用户会以为已经建好、
/// 于是把「整机搜索很慢」当成 bug。现在按数据可读性分开表述。
fn capsule_label(data: &CapsuleData) -> String {
    let entries = data.stats.as_ref().and_then(|s| s.entries);
    let Some(level) = data.qos.as_ref().and_then(|q| q.level) else {
        return match entries {
            Some(n) if n > 0 => format!("{} · 状态不可读", format_entries(n)),
            _ => "索引准备中 / 状态不可读".to_string(),
        };
    };
    let level_text = capsule_level_text(Some(level));
    match entries {
        Some(n) if n > 0 => format!("{} · {}", format_entries(n), level_text),
        Some(_) => format!("索引准备中 · {}", level_text),
        None => level_text.to_string(),
    }
}

/// 档位原因（switches 最后一条 reason）→ 中文说明。
fn capsule_reason_text(reason: Option<&str>) -> &'static str {
    match reason {
        Some("force") => "手动指定档位",
        Some("freeze_enter") => "检测到全屏/高负载，主动让出资源",
        Some("freeze_exit") => "回到前台，恢复正常运行",
        Some("conservative_immediate") => "检测到 CPU/内存压力，主动降档",
        Some("eager_upgrade_5s") => "连续 5 秒空闲，自动提速",
        Some("freeze_escape_30min") => "让出资源过久，自动恢复",
        Some(_) => "自动调整",
        None => "自动（暂无切换记录）",
    }
}

/// 耗时（µs → 人读）。stats.json 的 last_refresh_us 单位是微秒。
fn format_refresh_us(us: u64) -> String {
    if us >= 1_000_000 {
        format!("{:.1} s", us as f64 / 1_000_000.0)
    } else if us >= 1_000 {
        format!("{:.1} ms", us as f64 / 1_000.0)
    } else {
        format!("{us} µs")
    }
}

/// 字节数（B/KB/MB）。
fn format_bytes(bytes: u64) -> String {
    const KB: f64 = 1024.0;
    let b = bytes as f64;
    if b >= KB * KB {
        format!("{:.1} MB", b / (KB * KB))
    } else if b >= KB {
        format!("{:.1} KB", b / KB)
    } else {
        format!("{bytes} B")
    }
}

/// delta 大小文案：优先「N 段 / 大小」，缺字段时退化成单值。
fn format_delta(stats: &StatsView) -> String {
    match (stats.delta_segments, stats.delta_bytes) {
        (Some(segments), Some(bytes)) => format!("{segments} 段 / {}", format_bytes(bytes)),
        (Some(segments), None) => format!("{segments} 段"),
        (None, Some(bytes)) => format_bytes(bytes),
        (None, None) => "—".to_string(),
    }
}

/// tooltip 内容（每行一条；缺失项显示「—」，避免悬停时布局跳动）。
fn capsule_tooltip_lines(data: &CapsuleData) -> Vec<String> {
    let level = data.qos.as_ref().and_then(|q| q.level);
    let reason = data.qos.as_ref().and_then(|q| q.last_reason.as_deref());
    let mut lines = Vec::with_capacity(6);
    lines.push(format!(
        "档位：{}（{}）",
        capsule_level_text(level),
        level.map(Level::as_str).unwrap_or("未知")
    ));
    lines.push(format!("原因：{}", capsule_reason_text(reason)));
    match data.stats.as_ref() {
        Some(stats) => {
            lines.push(format!(
                "索引条目：{}",
                stats.entries.map(format_entries).unwrap_or_else(|| "—".into())
            ));
            lines.push(format!(
                "最近刷新：{}",
                stats.last_refresh_us.map(format_refresh_us).unwrap_or_else(|| "—".into())
            ));
            lines.push(format!("delta：{}", format_delta(stats)));
            lines.push(format!(
                "发布次数：{}",
                stats.publish_count.map(|n| n.to_string()).unwrap_or_else(|| "—".into())
            ));
        }
        None => lines.push("索引统计：暂不可读".to_string()),
    }
    lines
}

/// 状态栏右侧的胶囊：小圆点 + 短文案，悬停显示详情。
fn render_capsule(ui: &mut Ui, data: &CapsuleData) {
    let level = data.qos.as_ref().and_then(|q| q.level);
    let color = capsule_level_color(level);
    // 右对齐布局（right_to_left）里「先加的文字在右、后加的圆点在左」，
    // 所以先放文字再画圆点，视觉上才是「● 文案」。
    ui.label(RichText::new(capsule_label(data)).color(color).small())
        .on_hover_ui(|ui| {
            for line in capsule_tooltip_lines(data) {
                ui.label(RichText::new(line).small());
            }
        });
    let (rect, response) = ui.allocate_exact_size(egui::vec2(10.0, 10.0), egui::Sense::hover());
    ui.painter().circle_filled(rect.center(), 3.5, color);
    response.on_hover_ui(|ui| {
        for line in capsule_tooltip_lines(data) {
            ui.label(RichText::new(line).small());
        }
    });
}

/// T4.6 三档性能预设（Prefs 里存字符串，容忍手改/旧值）。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PerfPreset {
    /// 平衡（自动）：交给 QoS 状态机（默认值）
    Balanced,
    /// 省电优先 → qos::force(Eco)
    Powersave,
    /// 性能优先 → qos::force(Turbo)
    Performance,
}

impl PerfPreset {
    /// 从 Prefs.perf_preset 解析；缺省 / 未知值一律回到「平衡（自动）」。
    fn from_pref(raw: Option<&str>) -> Self {
        match raw.map(str::trim).map(str::to_ascii_lowercase).as_deref() {
            Some("powersave" | "power_save" | "eco") => Self::Powersave,
            Some("performance" | "perf" | "turbo") => Self::Performance,
            _ => Self::Balanced,
        }
    }

    /// 写回 Prefs 的值（平衡 = None = 自动，保持「默认不强制」）。
    fn as_pref(self) -> Option<&'static str> {
        match self {
            Self::Balanced => None,
            Self::Powersave => Some("powersave"),
            Self::Performance => Some("performance"),
        }
    }

    /// 映射到 qos::force 的入参（平衡 = None = 自动）。
    fn forced_level(self) -> Option<Level> {
        match self {
            Self::Balanced => None,
            Self::Powersave => Some(Level::Eco),
            Self::Performance => Some(Level::Turbo),
        }
    }

    fn label(self) -> &'static str {
        match self {
            Self::Balanced => "平衡（自动）",
            Self::Powersave => "省电优先",
            Self::Performance => "性能优先",
        }
    }

    fn hint(self) -> &'static str {
        match self {
            Self::Balanced => "跟随整机状态自动升降档（默认）",
            Self::Powersave => "索引维护降到省电档：最安静、最省电，建库更慢",
            Self::Performance => "索引维护不限速：建库/刷新最快，占用更多 CPU 与磁盘",
        }
    }
}

/// 预览抽屉的 UI 侧状态（内容读取在 preview::Worker 线程里，UI 线程零文件 I/O）。
struct PreviewUi {
    open: bool,
    /// 面板宽度（可拖拽，限制 320–420 px）；下次打开沿用上次宽度
    width: f32,
    /// 懒创建的读取线程：不开预览就不会起线程、不会碰文件
    worker: Option<preview::Worker>,
    data: Option<preview::PreviewData>,
    texture: Option<egui::TextureHandle>,
    texture_seq: u64,
    loading: bool,
    error: Option<String>,
    /// 防抖：选中变化后 120 ms 才真正发读取请求（连续 ↓ 浏览不反复读盘）
    due: Option<(String, Instant)>,
    /// 已发出请求的路径（同一路径不重复读）
    requested: Option<String>,
    /// 上一帧的选中路径（检测选中变化）
    last_target: Option<String>,
}

/// 预览防抖间隔：选中变化 120 ms 后才发读取请求。
const PREVIEW_DEBOUNCE: Duration = Duration::from_millis(120);

impl Default for PreviewUi {
    fn default() -> Self {
        Self {
            open: false,
            width: 360.0,
            worker: None,
            data: None,
            texture: None,
            texture_seq: 0,
            loading: false,
            error: None,
            due: None,
            requested: None,
            last_target: None,
        }
    }
}

impl PreviewUi {
    fn ensure_worker(&mut self) {
        if self.worker.is_none() {
            self.worker = Some(preview::Worker::new());
        }
    }

    fn close(&mut self) {
        self.open = false;
        self.loading = false;
        self.due = None;
        self.error = None;
    }
}

pub struct App {
    pattern: String,
    search_path: String,
    ignore_case: bool,
    fixed_string: bool,
    mode: SearchMode,
    results: Vec<SearchResult>,
    total_matches: usize,   // incremental, avoids O(n) sum each frame
    result_capped: bool,    // true when MAX_RESULTS was hit
    collapsed: HashSet<String>,
    expanded: HashSet<String>,
    status: String,
    live_count: usize,
    live_matches: usize,
    path_error: Option<String>,
    regex_error: Option<String>,
    last_pat: String,       // cache key: pattern
    last_ic: bool,          // cache key: ignore_case
    last_fs: bool,          // cache key: fixed_string
    filter: String,         // post-search filter on results
    searching: bool,
    /// 实时搜索：新结果到达前先留着上一轮结果（避免每敲一个字结果区闪空）
    pending_clear: bool,
    rx: Option<Receiver<SearchMsg>>,
    cancel: Option<Arc<AtomicBool>>,
    last_repaint: Instant,
    prefs: Prefs,
    needs_focus: bool,
    // —— 搜索增强 ——
    sort: SortKey,              // 当前排序
    ext_filter: String,         // 后缀筛选输入框内容
    selected_path: Option<String>, // 键盘导航选中 / 最后点选的那条
    /// 多选集合（Ctrl 点选切换、Shift 点选区间）；普通点击仍是「打开」
    selected_paths: HashSet<String>,
    /// Shift 区间选择的锚点
    select_anchor: Option<String>,
    /// 排序方向：None = 自然方向；Some(true) = 升序
    sort_asc: Option<bool>,
    /// 文件名模式启用 Everything 风格查询语法
    syntax_enabled: bool,
    live_typed: String,         // 实时搜索已触发的关键词
    live_prev: String,          // 上一帧的关键词（检测新输入）
    live_edit: Instant,         // 最近一次输入时间（防抖）
    searched_pattern: String,   // 最近一次搜索的关键词
    // —— 搜索范围 / 类型筛选 ——
    scope: Scope,               // 整机 / 指定磁盘 / 指定目录
    file_kind: FileKind,        // 类型筛选（文档/图片/…）
    drives: Vec<String>,        // 本地磁盘列表（启动时枚举）
    research_at: Option<Instant>, // 类型/后缀改动后的延迟重搜计时
    // —— 系统集成状态 ——
    force_quit: bool,
    /// eframe 首帧后强制显示窗口（防白闪），`--hidden` 启动需在第二帧再隐藏
    hide_on_start: bool,
    first_frame_done: bool,
    /// 面板样式低频校正计时
    last_style_check: Option<Instant>,
    /// 失焦自动隐藏的计时（系统式面板行为）
    unfocused_since: Option<Instant>,
    /// 与热键/托盘/唤出线程共享的桥接状态
    bridge: Arc<integration::Bridge>,
    hotkey: Option<integration::HotkeySetup>,
    active_hotkey_preset: usize,
    hotkey_error: Option<String>,
    tray: Option<integration::TraySetup>,
    /// 勾选框/托盘用的「已启用」布尔（任一自启机制存在即真）
    autostart: bool,
    /// 自启实际机制（None/Task/LegacyRun/Both）。探测要跑 schtasks 子进程，
    /// 只在构造与显式刷新（点 ⚙ / 改勾选 / 点修复 / 托盘改动）时做，不进渲染循环。
    autostart_mode: integration::AutostartMode,
    /// 自启修复失败的详细原因 + 可执行步骤（与 hotkey_error 同类的错误展示位，在设置面板显示）
    autostart_error: Option<String>,
    show_settings: bool,
    // —— T1.1q 排除清单（exclusion.json）GUI 编辑态 ——
    /// 「索引临时/缓存目录」勾选值（= exclusion.json 的 index_temp；勾选=索引，不排除）
    exclusion_index_temp: bool,
    /// 「额外排除路径（分号分隔）」输入框原文
    exclusion_extra: String,
    /// 本次打开设置面板是否已从 exclusion.json 读过值（防止每帧文件 IO）
    exclusion_loaded: bool,
    explorer_confirm: bool,
    /// 当前面板视图（搜索 / 剪切板历史）
    view: PanelView,
    /// 剪切板历史面板状态
    clip: ClipUi,
    /// 帧计时（默认关闭；RUST_SEEK_FRAME_LOG 时才记录）
    perf: perf::FrameStats,
    // —— T4.2 预览抽屉 ——
    preview: PreviewUi,
    /// 最近一次交互是否在结果列表里导航（键盘 ↑/↓ 或鼠标点选行）。
    /// 用于让 Space 在「列表导航模式」下切换预览（并吃掉空格事件，避免同时插入搜索框），
    /// 而用户正在输入查询时 Space 仍正常输入空格。
    list_nav: bool,
    // —— T4.3 Frecency 常用度（可关闭；关闭后不读不写、不参与排序）——
    frecency: frecency::Store,
    frecency_path: Option<std::path::PathBuf>,
    frecency_dirty: bool,
    frecency_save_at: Option<Instant>,
    // —— T4.4 拼音/路径缩写容错 ——
    /// 容错开关（设置面板；默认开、可关闭，关闭后与 v5.14 行为一致）
    fuzzy_enabled: bool,
    /// 当前查询的容错模式（None = 本轮不启用；Some(pattern) = 按它算容错分数参与排序）
    fuzzy_pattern: Option<String>,
    // —— T4.6 状态胶囊 ——
    /// 后台读 qos.json / stats.json 的只读快照（每 2 s 一次，UI 线程零文件 I/O）
    capsule: CapsuleReader,
    // —— T4.7 首次启动引导 ——
    /// 引导条状态机（版本号在 prefs 里，步进只在内存）
    onboarding: OnboardingState,
    /// 进入「索引状态」那一步时取的 index::stats() 快照（entries, load_ms）。
    /// 只取一次，避免引导条每帧在 UI 线程读索引/stat 文件。
    onboarding_index: Option<(usize, u64)>,
    // —— T4.5 动作面板（Ctrl+K）——
    action_panel: Option<ActionPanelState>,
}

impl App {
    pub fn new(start_hidden: bool) -> Self {
        let prefs = Prefs::load();
        let prefs_sort_key = prefs.sort_key;
        let prefs_sort_asc = prefs.sort_asc;
        let frecency_enabled = prefs.frecency_enabled;
        let fuzzy_enabled = prefs.fuzzy_enabled;
        // T4.6：性能预设（None = 平衡/自动）在构造 App 前解析好，启动时立刻生效
        let perf_preset = PerfPreset::from_pref(prefs.perf_preset.as_deref());
        let prefs_syntax = prefs.syntax;
        let prefs_ext = prefs.ext_filter.clone();
        let prefs_onboarding_version = prefs.onboarding_version;
        let cwd = if prefs.last_path.is_empty() {
            std::env::current_dir().unwrap_or_default()
                .to_string_lossy().replace('\\', "/")
        } else {
            prefs.last_path.clone()
        };
        let drives = integration::local_drives();
        // 上次选的磁盘已不存在（U 盘拔出等）时回落到整机
        let scope = match &prefs.scope {
            Scope::Drive(d) if !drives.iter().any(|x| x == d) => Scope::Machine,
            s => s.clone(),
        };
        let file_kind = prefs.file_kind;
        // 匹配口径（2026-10-31 确认）：文件名模式默认纯文本——文件名里的 ( ) + . [ ] 很常见，
        // 按正则解释会静默搜不到（如「新机器做库（新库 + 入库审核）…」）；文本内容模式仍默认正则。
        // F 不写进 prefs，每次启动按当前模式回到该模式的默认值。
        let start_mode = prefs.last_mode.unwrap_or(SearchMode::Filename);

        // 隔离测试模式（RUST_SEEK_TEST_ISOLATED=1）：不注册全局热键、不起托盘图标、
        // 不起剪切板监听，只用于验收；正常启动（无该变量）行为完全不变。
        let isolated = integration::test_isolated();
        // 与热键/托盘/唤出线程共享的桥
        let clip_paused = Arc::new(AtomicBool::new(false));
        let bridge = Arc::new(integration::Bridge::new(clip_paused.clone()));
        bridge.panel.store(prefs.dock_bottom, Ordering::Relaxed);
        // 全局热键（呼出/隐藏）
        let (hotkey, hotkey_error) = if isolated {
            // 隔离实例不抢用户正在用的热键（Alt+Space / Win+S）
            (None, None)
        } else {
            match integration::setup_hotkey(prefs.hotkey_preset, bridge.clone()) {
                Ok(h) => (Some(h), None),
                Err(e) => (None, Some(e)),
            }
        };
        // 托盘常驻
        let hotkey_label = hotkey.as_ref().map(|h| h.label).unwrap_or("Rust Seek");
        let clip_label = hotkey.as_ref().and_then(|h| h.clip_label);
        let tray = if isolated {
            // 隔离实例不起第二个托盘图标
            None
        } else {
            integration::setup_tray(hotkey_label, clip_label, bridge.clone()).ok()
        };
        // 其他实例唤出事件
        integration::spawn_show_watcher(bridge.clone());

        // 剪切板历史：监听线程 + 持久化存储（目录不可用时降级为临时目录，功能仍在）。
        // 隔离测试模式不监听剪切板：否则测试期间的复制会写进真实历史。
        let (clip_store, clip_rx) = if isolated {
            let tmp = std::env::temp_dir()
                .join(format!("rust-seek-clipboard-test-{}", std::process::id()));
            let (_tx, rx) = mpsc::channel();
            (Arc::new(Mutex::new(clipboard::Store::open(tmp))), rx)
        } else {
            match clipboard::default_dir() {
                Some(dir) => {
                    let listener = clipboard::spawn(dir, clip_paused.clone());
                    (listener.store, listener.rx)
                }
                None => {
                    let tmp = std::env::temp_dir().join("rust-seek-clipboard");
                    let (_tx, rx) = mpsc::channel();
                    (Arc::new(Mutex::new(clipboard::Store::open(tmp))), rx)
                }
            }
        };
        let mut clip = ClipUi {
            store: clip_store,
            rx: clip_rx,
            summaries: Vec::new(),
            textures: std::collections::HashMap::new(),
            failed_thumbs: std::collections::HashSet::new(),
            filter: String::new(),
            selected: 0,
            status: String::new(),
            focus_filter: false,
            filter_focused: false,
        };
        clip.refresh();

        // T4.3：Frecency 存储懒加载——关闭开关时不读不写，内存里也是空表。
        // 隔离验收实例由 frecency::store_path() 自动落到临时目录，绝不碰真实用户记录。
        let frecency_path = frecency::store_path();
        let frecency = if frecency_enabled {
            frecency_path
                .as_deref()
                .map(frecency::Store::load_from)
                .unwrap_or_default()
        } else {
            frecency::Store::default()
        };

        // T4.6：按 prefs 恢复三档性能预设（qos::force 是进程内状态，不需要跨进程）。
        // 只有显式选择「省电优先/性能优先」才强制；默认 None = 自动时**不调** force，
        // 否则会把 RUST_SEEK_QOS_FORCE 排障开关当作「显式 force(None)」清掉，
        // 等于悄悄改变既有诊断行为。
        if let Some(level) = perf_preset.forced_level() {
            qos::force(Some(level));
        }
        // 状态胶囊的数据源是写者进程落盘的 qos.json / stats.json：独立线程每 2 s 读一次，
        // UI 线程只取 Arc 快照（零文件 I/O、读取失败静默降级）。
        let capsule = CapsuleReader::spawn(capsule_state_dir());

        // 开机自启实际机制：构造时探测一次（此后只在显式刷新时重探，渲染循环不跑子进程）。
        let autostart_mode = integration::autostart_mode();

        Self {
            pattern: String::new(),
            search_path: cwd,
            ignore_case: true,
            fixed_string: start_mode == SearchMode::Filename,
            mode: start_mode,
            results: Vec::new(),
            total_matches: 0,
            result_capped: false,
            collapsed: HashSet::new(),
            expanded: HashSet::new(),
            status: String::from("就绪"),
            live_count: 0,
            live_matches: 0,
            path_error: None,
            regex_error: None,
            last_pat: String::new(),
            last_ic: false,
            last_fs: false,
            filter: String::new(),
            searching: false,
            pending_clear: false,
            rx: None,
            cancel: None,
            last_repaint: Instant::now(),
            prefs,
            needs_focus: true,
            sort: prefs_sort_key,
            ext_filter: prefs_ext,
            selected_path: None,
            selected_paths: HashSet::new(),
            select_anchor: None,
            sort_asc: prefs_sort_asc,
            syntax_enabled: prefs_syntax,
            live_typed: String::new(),
            live_prev: String::new(),
            live_edit: Instant::now(),
            searched_pattern: String::new(),
            scope,
            file_kind,
            drives,
            research_at: None,
            force_quit: false,
            hide_on_start: start_hidden,
            first_frame_done: false,
            last_style_check: None,
            unfocused_since: None,
            bridge,
            hotkey,
            active_hotkey_preset: 0,
            hotkey_error,
            tray,
            autostart: autostart_mode.enabled(),
            autostart_mode,
            autostart_error: None,
            show_settings: false,
            exclusion_index_temp: false,
            exclusion_extra: String::new(),
            exclusion_loaded: false,
            explorer_confirm: false,
            view: PanelView::Search,
            clip,
            perf: perf::FrameStats::from_env(),
            preview: PreviewUi::default(),
            list_nav: false,
            frecency,
            frecency_path,
            frecency_dirty: false,
            frecency_save_at: None,
            fuzzy_enabled,
            fuzzy_pattern: None,
            capsule,
            onboarding: OnboardingState::for_version(prefs_onboarding_version),
            onboarding_index: None,
            action_panel: None,
        }
        .with_active_preset()
    }

    /// 记录实际生效的热键预设（注册成功与否都同步，避免每次重绘反复尝试）
    fn with_active_preset(mut self) -> Self {
        self.active_hotkey_preset = self.prefs.hotkey_preset;
        self
    }

    fn hotkey_label(&self) -> String {
        integration::hotkey_presets()
            .get(self.prefs.hotkey_preset)
            .map(|(l, _)| l.to_string())
            .unwrap_or_else(|| "未知".to_string())
    }

    fn save_prefs(&self) {
        if let Some(p) = prefs_path() {
            if let Ok(s) = serde_json::to_string(&self.prefs) {
                let _ = std::fs::create_dir_all(p.parent().unwrap());
                write_prefs_file(&p, &s);
            }
        }
    }

    /// 按当前排序方式重排结果。
    ///
    /// 自然方向：路径升序 / 修改时间与大小降序（沿用旧行为）；用户点箭头后
    /// `sort_asc` 变成 Option<bool> 的显式方向。
    fn sort_results(&mut self) {
        let asc = self.sort_asc.unwrap_or(self.sort == SortKey::Path);
        // T4.4：容错搜索（拼音首字母 / 全拼 / 路径缩写）时，按「字面量命中 > 容错分数」
        // 排前面。分数表只算一次，比较器里 O(1) 查；非容错搜索时 ranks 为 None，
        // 排序行为与旧版逐字节一致。
        let ranks: Option<std::collections::HashMap<String, i32>> =
            self.fuzzy_pattern.as_ref().map(|pat| {
                self.results
                    .iter()
                    .map(|r| {
                        // 字面量正则命中带命中区间；拼音/缩写兜底命中的 ranges 为空，
                        // 二者在排序里必须严格分层（字面量永远优先）。
                        let literal = r.matches.iter().any(|m| !m.ranges.is_empty());
                        let name = r.matches.first().map(|m| m.line.as_str()).unwrap_or("");
                        let score = if literal {
                            fuzzy::SCORE_LITERAL
                        } else {
                            fuzzy::fuzzy_score(pat, name, &r.path).unwrap_or(0)
                        };
                        (r.path.clone(), score)
                    })
                    .collect()
            });
        let rank = |p: &str| -> i32 {
            ranks.as_ref().and_then(|m| m.get(p).copied()).unwrap_or(0)
        };
        match self.sort {
            SortKey::Path => self.results.sort_unstable_by(|a, b| {
                rank(&b.path)
                    .cmp(&rank(&a.path))
                    .then_with(|| if asc { a.path.cmp(&b.path) } else { b.path.cmp(&a.path) })
            }),
            SortKey::Modified => self.results.sort_unstable_by(|a, b| {
                let primary = if asc {
                    a.modified.cmp(&b.modified)
                } else {
                    b.modified.cmp(&a.modified)
                };
                primary
                    .then_with(|| rank(&b.path).cmp(&rank(&a.path)))
                    .then_with(|| a.path.cmp(&b.path))
            }),
            SortKey::Size => self.results.sort_unstable_by(|a, b| {
                let primary = if asc {
                    a.file_size.cmp(&b.file_size)
                } else {
                    b.file_size.cmp(&a.file_size)
                };
                primary
                    .then_with(|| rank(&b.path).cmp(&rank(&a.path)))
                    .then_with(|| a.path.cmp(&b.path))
            }),
            SortKey::Frecency => {
                // 先算一次分数表（避免比较器里反复查表 O(n log n) 次查找）。
                // pinned 永远排最前；同组内按分数（默认降序，点箭头变升序）；
                // 再按 T4.4 容错分数；最后路径兜底。
                let now = frecency::now_unix();
                let fre_ranks: std::collections::HashMap<String, (bool, f64)> = self
                    .results
                    .iter()
                    .map(|r| (r.path.clone(), self.frecency.rank_key(&r.path, now)))
                    .collect();
                self.results.sort_unstable_by(|a, b| {
                    let (pa, sa) = fre_ranks.get(&a.path).copied().unwrap_or((false, 0.0));
                    let (pb, sb) = fre_ranks.get(&b.path).copied().unwrap_or((false, 0.0));
                    pb.cmp(&pa)
                        .then_with(|| {
                            if asc {
                                sa.partial_cmp(&sb).unwrap_or(std::cmp::Ordering::Equal)
                            } else {
                                sb.partial_cmp(&sa).unwrap_or(std::cmp::Ordering::Equal)
                            }
                        })
                        .then_with(|| rank(&b.path).cmp(&rank(&a.path)))
                        .then_with(|| a.path.cmp(&b.path))
                });
            }
        }
    }

    /// 当前排序键的自然方向（用于箭头显示）
    fn sort_is_asc(&self) -> bool {
        self.sort_asc.unwrap_or(self.sort == SortKey::Path)
    }

    /// 多选：Ctrl/Shift 点选后「选中集合」里的路径（按结果顺序）。
    fn selected_ordered(&self) -> Vec<&SearchResult> {
        self.results
            .iter()
            .filter(|r| self.selected_paths.contains(&r.path))
            .collect()
    }

    /// 把多选路径按行拼接（复制到剪贴板用）。
    fn selected_paths_text(&self) -> String {
        self.selected_ordered()
            .iter()
            .map(|r| r.path.as_str())
            .collect::<Vec<_>>()
            .join("\n")
    }

    /// 导出选中结果（无选中时导出全部可见结果）。按扩展名决定 CSV/TSV/JSON。
    fn export_results(&mut self) {
        let rows: Vec<(String, u64, Option<String>)> = if self.selected_paths.is_empty() {
            self.results
                .iter()
                .map(|r| (r.path.clone(), r.file_size, r.modified.map(fmt_time)))
                .collect()
        } else {
            self.selected_ordered()
                .iter()
                .map(|r| (r.path.clone(), r.file_size, r.modified.map(fmt_time)))
                .collect()
        };
        if rows.is_empty() {
            self.status = "没有可导出的结果".to_string();
            return;
        }
        let Some(path) = rfd::FileDialog::new()
            .add_filter("CSV", &["csv"])
            .add_filter("TSV", &["tsv"])
            .add_filter("JSON", &["json"])
            .set_file_name("rust-seek-results.csv")
            .save_file()
        else {
            return;
        };
        let ext = path
            .extension()
            .and_then(|e| e.to_str())
            .unwrap_or("csv")
            .to_ascii_lowercase();
        let body = match ext.as_str() {
            "json" => {
                let mut out = String::from("[\n");
                for (i, (p, size, mtime)) in rows.iter().enumerate() {
                    if i > 0 {
                        out.push_str(",\n");
                    }
                    out.push_str(&format!(
                        "  {{\"path\": {}, \"size\": {}, \"modified\": {}}}",
                        json_string(p),
                        size,
                        mtime.as_deref().map(json_string).unwrap_or_else(|| "null".to_string())
                    ));
                }
                out.push_str("\n]\n");
                out
            }
            "tsv" => {
                let mut out = String::from("path\tsize\tmodified\n");
                for (p, size, mtime) in &rows {
                    out.push_str(&format!(
                        "{}\t{}\t{}\n",
                        p.replace('\t', " "),
                        size,
                        mtime.clone().unwrap_or_default()
                    ));
                }
                out
            }
            _ => {
                let mut out = String::from("path,size,modified\n");
                for (p, size, mtime) in &rows {
                    out.push_str(&format!(
                        "{},{},{}\n",
                        csv_escape(p),
                        size,
                        csv_escape(mtime.as_deref().unwrap_or(""))
                    ));
                }
                out
            }
        };
        match std::fs::write(&path, body) {
            Ok(()) => {
                self.status = format!("已导出 {} 条结果 → {}", rows.len(), path.display());
            }
            Err(e) => self.status = format!("导出失败: {e}"),
        }
    }

    /// 按当前排序方式重排结果
    /// （实现见上方 `fn sort_results`：自然方向 + Option<bool> 显式方向）
    /// 解析后缀筛选输入（"rs, toml" → ["rs", "toml"]）
    fn ext_list(&self) -> Vec<String> {
        self.ext_filter
            .split([',', ';', ' '])
            .map(|s| s.trim().trim_start_matches('.').to_ascii_lowercase())
            .filter(|s| !s.is_empty())
            .collect()
    }

    /// 实际生效的扩展名筛选：自定义后缀优先，否则用「类型」分组
    fn ext_filter_active(&self) -> Vec<String> {
        let custom = self.ext_list();
        if !custom.is_empty() {
            return custom;
        }
        self.file_kind.exts().iter().map(|s| s.to_string()).collect()
    }

    /// 本次搜索的根路径列表（整机 = 所有本地磁盘根）
    fn search_roots(&self) -> Vec<String> {
        match &self.scope {
            Scope::Machine if self.drives.is_empty() => vec![self.search_path.clone()],
            Scope::Machine => self.drives.iter().map(|d| format!("{d}/")).collect(),
            Scope::Drive(d) => vec![format!("{d}/")],
            Scope::Folder => vec![self.search_path.clone()],
        }
    }

    /// 单条结果是否通过「路径过滤 + 后缀筛选」
    fn result_visible(&self, r: &SearchResult, exts: &[String], filter_lc: &str) -> bool {
        if !filter_lc.is_empty() && !r.path.to_lowercase().contains(filter_lc) {
            return false;
        }
        if !exts.is_empty() {
            let name = r.path.rsplit('/').next().unwrap_or("");
            let ext = name.rsplit_once('.').map(|(_, e)| e.to_ascii_lowercase());
            match ext {
                Some(e) if exts.iter().any(|x| *x == e) => {}
                _ => return false,
            }
        }
        true
    }

    /// 估算一条结果的行高（虚拟化布局用）。
    ///
    /// 文件名模式行高固定；文本模式 = 文件头 + 展开的匹配行（含上下文行）+ 分隔。
    /// 只需「接近真实高度」：可见区间内的行按真实高度顺序布局，误差只影响滚轮跳转的
    /// 落点（尾部的 `add_space` 会把内容总高补回精确值，不会出现空白或错位）。
    fn result_row_height(&self, r: &SearchResult) -> f32 {
        const ROW_H: f32 = 22.0; // 文件头：图标 + 文件名 + 大小/时间
        const LINE_H: f32 = 16.0; // 等宽 14px 文本行
        const SEP_H: f32 = 8.0; // 行间分隔
        if self.mode != SearchMode::Text {
            return ROW_H;
        }
        let collapsed = self.collapsed.contains(&r.path);
        let expanded = self.expanded.contains(&r.path);
        let shown = if collapsed {
            0
        } else if expanded {
            r.matches.len()
        } else {
            r.matches.len().min(COLLAPSE_THRESHOLD)
        };
        let mut h = ROW_H + SEP_H;
        if !collapsed {
            for m in r.matches.iter().take(shown) {
                if m.context_before.is_some() {
                    h += LINE_H;
                }
                h += LINE_H;
                if m.context_after.is_some() {
                    h += LINE_H;
                }
                h += 2.0;
            }
            if !expanded && r.matches.len() > COLLAPSE_THRESHOLD {
                h += 20.0; // 「显示另外 N 处匹配」按钮
            }
        }
        h
    }

    fn sync_tray_checks(&mut self) {
        if let Some(tray) = self.tray.as_ref() {
            tray.autostart_item.set_checked(self.autostart);
            tray.hide_search_item.set_checked(integration::taskbar_search_hidden());
        }
    }

    /// 重新探测开机自启的实际机制（会跑一次 schtasks，别在渲染循环里调）。
    /// 勾选框与托盘状态一律以真实机制为准，不保留「点过就算」的乐观值。
    fn refresh_autostart(&mut self) {
        self.autostart_mode = integration::autostart_mode();
        self.autostart = self.autostart_mode.enabled();
    }

    /// 状态栏 / 设置面板的「点此修复」：重建「登录触发 + 最高权限」计划任务，
    /// 并删掉 HKCU\Run 的普通权限条目（set_autostart(true) 内部已做）。
    ///
    /// 非管理员进程建 /RL HIGHEST 任务会被 schtasks 拒绝（Access is denied），
    /// 这时不假装修好了：把等价命令复制到剪贴板，并在设置面板给出可执行步骤。
    fn fix_autostart(&mut self, ctx: &egui::Context) {
        match integration::set_autostart(true) {
            Ok(()) => {
                self.autostart_error = None;
                self.status = "已修复：开机自启改为管理员计划任务（增量索引可用）".to_string();
            }
            Err(e) => self.record_autostart_failure(ctx, &e),
        }
        self.refresh_autostart();
        self.sync_tray_checks();
    }

    /// 自启修复失败：错误原因 + 两条可执行做法，并把等价命令放进剪贴板。
    /// 展示位与 hotkey_error 同类（设置面板里的小号橙色文字）。
    fn record_autostart_failure(&mut self, ctx: &egui::Context, err: &std::io::Error) {
        // 只复制 **cmd 版**：它的转义在 cmd 里已验证正确；PowerShell 需要另一套引号，
        // 混着贴会建出错误任务（实测 /TR 被拆成多段）。两条都给，但剪贴板只放 cmd 版。
        let cmd = integration::autostart_repair_command();
        let ps = integration::autostart_repair_command_powershell();
        ctx.copy_text(cmd.clone());
        self.autostart_error = Some(format!(
            "开机自启修复失败（需要管理员权限）：{err}\n做法 1：右键 rust-seek.exe → 以管理员身份运行，再点此修复。\n做法 2：把已复制的命令粘到「管理员 cmd」执行：\n{cmd}\n（若用 PowerShell，改为：\n{ps}）"
        ));
        self.status = "自启修复失败（需要管理员）：修复步骤见设置窗口，命令已复制到剪贴板".to_string();
        // 失败必须让用户看到怎么修：直接把设置窗口打开（里面是完整原因 + 两条做法）。
        self.show_settings = true;
    }

    fn hide_window(&mut self, _ctx: &egui::Context) {
        // 与呼出对称走 Win32 直隐：本窗口样式/显示由 Win32 接管（热键 SW_SHOW 直调），
        // ViewportCommand::Visible 经 winit 的内部状态与真实窗口脱节，实测不生效
        let hwnd = self.bridge.hwnd.load(Ordering::Relaxed);
        if hwnd != 0 {
            integration::win_hide(hwnd);
        }
    }

    /// 消费外部事件（热键/托盘/其他实例）设置的桥接标志。
    /// 显示/隐藏本身由处理器用 Win32 直接完成，这里只做 egui 侧的善后。
    fn poll_bridge_events(&mut self) {
        // 托盘菜单刚改过「开机自启」：重探实际机制（托盘处理器不持有 App，
        // 且非管理员点「开启」会失败——界面不能只信托盘勾选态）。
        if self.bridge.autostart_dirty.swap(false, Ordering::Relaxed) {
            self.refresh_autostart();
            self.sync_tray_checks();
        }
        // 剪切板热键/托盘优先：切到剪切板面板并刷新历史。
        // 先于 pending_show 判断——同一批事件里两者都置位时，不能先按 pending_show
        // 清空关键词/结果再切视图，否则用户正在进行的搜索会被冲掉。
        if self.bridge.clip_pending.swap(false, Ordering::Relaxed) {
            self.bridge.pending_show.store(false, Ordering::Relaxed);
            self.open_clipboard_view();
            return;
        }
        // 窗口刚被外部呼出：清空上一次查询，聚焦输入框
        if self.bridge.pending_show.swap(false, Ordering::Relaxed) {
            self.cancel_search();
            self.pattern.clear();
            self.results.clear();
            self.total_matches = 0;
            self.result_capped = false;
            self.filter.clear();
            self.status = "就绪".to_string();
            self.needs_focus = true;
            self.view = PanelView::Search;
        }
    }

    /// 打开剪切板历史面板（Ctrl+Shift+V / 托盘菜单 / 状态栏按钮）
    fn open_clipboard_view(&mut self) {
        self.cancel_search();
        self.clip.refresh();
        self.clip.filter.clear();
        self.clip.selected = 0;
        self.clip.status.clear();
        self.clip.focus_filter = true;
        self.view = PanelView::Clipboard;
    }

    /// 剪切板面板的一帧：顶部搜索 + 中间列表 + 底部提示。
    fn update_clipboard(&mut self, ctx: &egui::Context) {
        // 监听线程有新条目：刷新快照（历史本体在 store 里，UI 只拿摘要）
        while self.clip.rx.try_recv().is_ok() {
            self.clip.refresh();
        }

        if ctx.input(|i| i.key_pressed(egui::Key::Escape)) {
            self.hide_window(ctx);
            return;
        }

        // 与搜索面板一致的失焦自动收起
        if self.prefs.dock_bottom {
            let hwnd = self.bridge.hwnd.load(Ordering::Relaxed);
            let window_visible = hwnd != 0 && integration::win_is_visible(hwnd);
            if window_visible {
                if integration::foreground_window() != hwnd {
                    let since = *self.unfocused_since.get_or_insert_with(Instant::now);
                    if since.elapsed() >= Duration::from_millis(300) {
                        self.unfocused_since = None;
                        self.hide_window(ctx);
                        return;
                    }
                } else {
                    self.unfocused_since = None;
                }
                ctx.request_repaint_after(Duration::from_millis(200));
            } else {
                self.unfocused_since = None;
            }
        }

        // 顶部：搜索 / 暂停记录 / 返回搜索
        let mut back_to_search = false;
        egui::TopBottomPanel::top("clip_toolbar").show(ctx, |ui| {
            ui.add_space(6.0);
            ui.horizontal(|ui| {
                ui.label(RichText::new("📋 剪切板历史").strong());
                let resp = ui.add(
                    TextEdit::singleline(&mut self.clip.filter)
                        .hint_text("搜索历史…")
                        .desired_width(240.0),
                );
                if self.clip.focus_filter {
                    resp.request_focus();
                    self.clip.focus_filter = false;
                }
                self.clip.filter_focused = resp.has_focus();
                if resp.changed() {
                    self.clip.selected = 0;
                }
                if !self.clip.filter.is_empty() && ui.small_button("✕").clicked() {
                    self.clip.filter.clear();
                    self.clip.selected = 0;
                }
                ui.separator();
                let mut paused = self.bridge.clip_paused.load(Ordering::Relaxed);
                if ui.checkbox(&mut paused, "暂停记录").changed() {
                    self.bridge.clip_paused.store(paused, Ordering::Relaxed);
                    if let Some(tray) = self.tray.as_ref() {
                        tray.clip_pause_item.set_checked(paused);
                    }
                }
                if paused {
                    ui.label(RichText::new("记录已暂停").color(Color32::from_rgb(255, 150, 0)).small());
                }
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if ui.small_button("🗂 返回搜索").on_hover_text("也可以按 Alt+Space").clicked() {
                        back_to_search = true;
                    }
                });
            });
            ui.add_space(4.0);
        });
        if back_to_search {
            self.view = PanelView::Search;
            self.needs_focus = true;
            return;
        }

        // 过滤后的下标表 + 键盘导航
        let visible = self.clip.visible();
        let (up, down, enter, del) = ctx.input(|i| (
            i.key_pressed(egui::Key::ArrowUp),
            i.key_pressed(egui::Key::ArrowDown),
            i.key_pressed(egui::Key::Enter),
            i.key_pressed(egui::Key::Delete),
        ));
        if !visible.is_empty() && (up || down) {
            if self.clip.selected >= visible.len() {
                self.clip.selected = visible.len() - 1;
            }
            self.clip.selected = if down {
                (self.clip.selected + 1).min(visible.len() - 1)
            } else {
                self.clip.selected.saturating_sub(1)
            };
        }
        let mut action: Option<ClipAction> = None;
        if enter && !visible.is_empty() {
            let pos = self.clip.selected.min(visible.len() - 1);
            action = Some(ClipAction::Restore(self.clip.summaries[visible[pos]].id));
        } else if del && (!self.clip.filter_focused || self.clip.filter.is_empty()) && !visible.is_empty() {
            let pos = self.clip.selected.min(visible.len() - 1);
            action = Some(ClipAction::Delete(self.clip.summaries[visible[pos]].id));
        }

        // 底部：状态与快捷键提示
        egui::TopBottomPanel::bottom("clip_status").show(ctx, |ui| {
            ui.horizontal(|ui| {
                let msg = if self.clip.status.is_empty() {
                    format!(
                        "共 {} 条 · ↑/↓ 选择 · Enter 复制回剪贴板 · Del 删除 · Esc 关闭",
                        self.clip.summaries.len()
                    )
                } else {
                    self.clip.status.clone()
                };
                ui.label(RichText::new(msg).color(Color32::GRAY).small());
            });
        });

        // 中间：历史列表（只渲染可见行，图片缩略图按需解码）
        egui::CentralPanel::default().show(ctx, |ui| {
            if self.clip.summaries.is_empty() {
                ui.centered_and_justified(|ui| {
                    ui.label(
                        RichText::new("还没有历史：复制一段文本或一张图片后，按 Ctrl+Shift+V 回来")
                            .color(Color32::GRAY),
                    );
                });
                return;
            }
            if visible.is_empty() {
                ui.centered_and_justified(|ui| {
                    ui.label(RichText::new("没有匹配的历史条目").color(Color32::GRAY));
                });
                return;
            }

            let row_h = 62.0;
            let mut click_select: Option<usize> = None;
            let mut double_restore: Option<u64> = None;
            let mut row_delete: Option<u64> = None;
            ScrollArea::vertical().auto_shrink(false).show_rows(ui, row_h, visible.len(), |ui, range| {
                for pos in range {
                    let summary = self.clip.summaries[visible[pos]].clone();
                    let is_selected = pos == self.clip.selected;
                    let fill = if is_selected {
                        ui.visuals().selection.bg_fill.gamma_multiply(0.35)
                    } else {
                        Color32::TRANSPARENT
                    };
                    let inner = egui::Frame::default()
                        .fill(fill)
                        .inner_margin(egui::Margin::symmetric(6, 4))
                        .show(ui, |ui| {
                            ui.set_width(ui.available_width());
                            ui.horizontal(|ui| {
                                let kind_tag = match summary.kind {
                                    ClipKind::Text => "文本",
                                    ClipKind::Image => "图片",
                                };
                                ui.label(RichText::new(kind_tag).color(Color32::GRAY).small());
                                if summary.kind == ClipKind::Image {
                                    if let Some(tex) = self.ensure_clip_texture(ctx, &summary) {
                                        ui.image((tex, egui::vec2(48.0, 48.0)));
                                    }
                                }
                                ui.vertical(|ui| {
                                    ui.set_max_width((ui.available_width() - 40.0).max(120.0));
                                    let preview = if summary.preview.is_empty() {
                                        "（空）".to_string()
                                    } else {
                                        summary.preview.clone()
                                    };
                                    ui.label(RichText::new(preview).size(13.0));
                                    ui.label(
                                        RichText::new(format!(
                                            "{} · {}",
                                            fmt_time_short(summary.created),
                                            fmt_size(summary.bytes)
                                        ))
                                        .color(Color32::GRAY)
                                        .small(),
                                    );
                                });
                                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                                    if ui.small_button("🗑").on_hover_text("删除这条").clicked() {
                                        row_delete = Some(summary.id);
                                    }
                                });
                            });
                        });
                    // Frame 自带的 response 只有 hover 语义，这里补一个可点击区域
                    let row_resp = ui.interact(
                        inner.response.rect,
                        ui.id().with(("clip_row", summary.id)),
                        egui::Sense::click(),
                    );
                    if row_resp.clicked() {
                        click_select = Some(pos);
                    }
                    if row_resp.double_clicked() {
                        double_restore = Some(summary.id);
                    }
                    ui.separator();
                }
            });

            if let Some(pos) = click_select {
                self.clip.selected = pos;
            }
            if let Some(id) = double_restore {
                action = Some(ClipAction::Restore(id));
            }
            if let Some(id) = row_delete {
                action = Some(ClipAction::Delete(id));
            }
        });

        match action {
            Some(ClipAction::Restore(id)) => self.restore_clip(ctx, id),
            Some(ClipAction::Delete(id)) => self.delete_clip(id),
            None => {}
        }
    }

    /// 缩略图纹理：按需解码 + 降采样，避免把 4K 截图整张贴成 GPU 纹理。
    fn ensure_clip_texture(&mut self, ctx: &egui::Context, summary: &ClipSummary) -> Option<egui::TextureId> {
        if let Some(tex) = self.clip.textures.get(&summary.id) {
            return Some(tex.id());
        }
        // 解不出来的图（缺失/损坏/非 8 位 PNG）记下来，别每帧重试
        if self.clip.failed_thumbs.contains(&summary.id) {
            return None;
        }
        let path = summary.image_path.clone()?;
        let decoded = clipboard::load_png_rgba(&path);
        let Some((rgba, w, h)) = decoded else {
            self.clip.failed_thumbs.insert(summary.id);
            return None;
        };
        let (rgba, w, h) = clipboard::downscale_rgba(&rgba, w, h, 128);
        // 再自检一次：ColorImage::from_rgba_unmultiplied 对长度不符会直接 panic
        if rgba.len() != (w as usize) * (h as usize) * 4 || w == 0 || h == 0 {
            self.clip.failed_thumbs.insert(summary.id);
            return None;
        }
        let image = egui::ColorImage::from_rgba_unmultiplied([w as usize, h as usize], &rgba);
        let tex = ctx.load_texture(format!("clip-thumb-{}", summary.id), image, egui::TextureOptions::LINEAR);
        let id = tex.id();
        self.clip.textures.insert(summary.id, tex);
        Some(id)
    }

    /// 回填选中条目：只写回系统剪贴板，不自动粘贴。
    fn restore_clip(&mut self, ctx: &egui::Context, id: u64) {
        let Some(summary) = self.clip.summaries.iter().find(|s| s.id == id).cloned() else {
            return;
        };
        let result = match summary.kind {
            ClipKind::Text => {
                let text = self.clip.store.lock().ok().and_then(|s| s.text_of(id));
                match text {
                    Some(t) => clipboard::set_clipboard_text(&t),
                    None => Err("文本已不在历史中".to_string()),
                }
            }
            ClipKind::Image => match summary.image_path.clone().and_then(|p| clipboard::load_png_rgba(&p)) {
                Some((rgba, w, h)) => clipboard::set_clipboard_image(&rgba, w, h),
                None => Err("图片文件缺失".to_string()),
            },
        };
        match result {
            Ok(()) => {
                self.clip.status = "已复制到剪贴板，到目标程序按 Ctrl+V 粘贴".to_string();
                if self.prefs.dock_bottom {
                    self.hide_window(ctx);
                }
            }
            Err(e) => self.clip.status = format!("回填失败：{e}"),
        }
    }

    fn delete_clip(&mut self, id: u64) {
        if let Ok(mut store) = self.clip.store.lock() {
            store.delete(id);
        }
        self.clip.textures.remove(&id);
        self.clip.refresh();
        self.clip.status = "已删除".to_string();
    }

    /// record_history=false 用于实时搜索的中间态，避免刷爆历史记录
    fn start_search(&mut self, record_history: bool) {
        self.start_search_ex(record_history, false);
    }

    /// force_walk=true：跳过索引直接遍历整机（保证最新，约 20-40 秒）
    fn start_search_ex(&mut self, record_history: bool, force_walk: bool) {
        if self.pattern.is_empty() { return; }
        // 粘贴来的模式常带 BOM / 零宽字符 / 首尾空白：不清洗就永远 0 命中，
        // 用户看到的就是「搜不到」。清洗结果直接回写到输入框（反正看不见）。
        let (clean, invisible) = clean_pattern(&self.pattern);
        if clean.is_empty() { return; }
        if invisible > 0 {
            self.pattern = clean;
        }
        // 注意：不要在这里做 Path::exists()。网络盘 / 刚拔掉的移动盘上它是同步
        // 网络 IO，会把整个 UI 线程卡几十秒（窗口「未响应」）。存在性检查挪到
        // 搜索线程里做（见 thread::spawn 开头）。
        let roots: Vec<String> = self.search_roots();
        if roots.is_empty() {
            self.path_error = Some(format!("没有可搜索的路径：{}", self.scope.label()));
            return;
        }
        let scope_label = match &self.scope {
            Scope::Machine => format!(
                "整机（{}）",
                roots.iter()
                    .map(|r| r.trim_end_matches('/'))
                    .collect::<Vec<_>>()
                    .join(" ")
            ),
            Scope::Drive(d) => format!("{d} 盘"),
            Scope::Folder => format!("目录 {}", self.search_path),
        };
        self.path_error = None;
        self.cancel_search();
        self.searched_pattern = self.pattern.clone();
        self.selected_path = None;
        self.list_nav = false;
        self.research_at = None;

        if record_history {
            if self.scope == Scope::Folder {
                push_history(&mut self.prefs.path_history, self.search_path.clone());
            }
            push_history(&mut self.prefs.pattern_history, self.pattern.clone());
        }
        self.prefs.last_path = self.search_path.clone();
        self.prefs.last_mode = Some(self.mode);
        self.prefs.scope = self.scope.clone();
        self.prefs.file_kind = self.file_kind;
        // Save prefs async to avoid blocking UI
        let prefs_clone = serde_json::to_string(&self.prefs).ok();
        thread::spawn(move || {
            if let (Some(p), Some(s)) = (prefs_path(), prefs_clone) {
                let _ = std::fs::create_dir_all(p.parent().unwrap());
                write_prefs_file(&p, &s);
            }
        });

        // —— 匹配计划：正则（老路径）或 Everything 风格语法查询 ——
        let syntax_on = self.syntax_enabled && self.mode == SearchMode::Filename;
        // T4.4：容错只在「文件名 + 纯文本（F 勾选）」下启用；语法模式/正则模式/文本模式
        // 一律不走，保证既有语义与命中集合不变。fuzzy_pattern 供排序阶段算容错分数。
        let fuzzy_on = fuzzy_active(
            self.mode,
            self.fixed_string,
            self.syntax_enabled,
            self.fuzzy_enabled,
        );
        self.fuzzy_pattern = fuzzy_on.then(|| self.pattern.clone());
        let plan = if syntax_on {
            // Everything 语法：空格=AND、| =OR、! 前缀=NOT、引号短语、* ? 通配符
            let q = match crate::ql::Query::parse(&self.pattern, !self.ignore_case) {
                Some(q) => q,
                None => {
                    self.status = "查询语法为空（输入关键词）".to_string();
                    return;
                }
            };
            match q.as_simple_literal() {
                // 简单字面量退化成单正则：继续吃索引的字面量连续扫描快路径
                Some(lit) => {
                    let re = match RegexBuilder::new(&regex::escape(&lit))
                        .case_insensitive(self.ignore_case)
                        .unicode(true)
                        .build()
                    {
                        Ok(r) => r,
                        Err(e) => {
                            self.status = format!("无效查询: {e}");
                            return;
                        }
                    };
                    FilePlan::Regex { re, match_path: false }
                }
                None => FilePlan::Syntax(q),
            }
        } else {
            // Fixed string: always escape. Otherwise treat as regex.
            let pat = if self.fixed_string {
                regex::escape(&self.pattern)
            } else {
                self.pattern.clone()
            };
            let re = match RegexBuilder::new(&pat)
                .case_insensitive(self.ignore_case)
                .unicode(true)
                .build()
            {
                Ok(r) => r,
                Err(e) => {
                    self.status = format!("无效的正则: {e}");
                    return;
                }
            };
            // 粘的是路径片段（含 / 或 \）时按完整路径匹配，否则只看文件名。
            // 正则模式下反斜杠是转义符，不能当路径分隔符（见 searcher::looks_like_path）。
            let match_path = looks_like_path(&self.pattern, !self.fixed_string);
            if fuzzy_on {
                // 字面量正则仍然先跑（索引快路径 + 行内高亮），没命中才用容错兜底
                FilePlan::Fuzzy {
                    re,
                    match_path,
                    pattern: self.pattern.clone(),
                }
            } else {
                FilePlan::Regex { re, match_path }
            }
        };

        if record_history {
            self.reset_results();
            self.pending_clear = false;
        } else {
            // 实时搜索（输入中间态）：保留上一轮结果直到新结果到达，
            // 整机「输入即搜」才不会每敲一个字就闪一次空白。
            self.pending_clear = true;
        }
        self.searching = true;
        self.status = if invisible > 0 {
            format!("搜索中…（已忽略 {invisible} 个不可见字符）")
        } else {
            "搜索中…".to_string()
        };

        let (tx, rx): (Sender<SearchMsg>, Receiver<SearchMsg>) = mpsc::channel();
        let cancelled = Arc::new(AtomicBool::new(false));
        self.rx = Some(rx);
        self.cancel = Some(cancelled.clone());

        let threads = crate::qos::foreground_threads();
        let mode = self.mode;
        let exts = self.ext_filter_active();
        // 剪掉系统大头目录（Windows/Program Files/回收站/WinSxS）
        let prune_noise = self.prefs.prune_system;
        // 索引建库时就剪掉了这些目录，所以只有「同样剪枝」的口径能走索引，否则会少结果。
        // 单盘也要走索引：不然每次搜索都是 20–30s 裸遍历（实测 D: 盘 28.6s）。
        let indexable_scope = matches!(self.scope, Scope::Machine | Scope::Drive(_));
        let prune_system = prune_noise && indexable_scope;
        let use_index = !force_walk
            && prune_system
            && matches!(mode, SearchMode::Filename)
            && indexable_scope;
        // 与 use_index 同口径，但不管本次是否绕过索引：走完遍历后都值得回填索引
        let indexable = prune_system && matches!(mode, SearchMode::Filename) && indexable_scope;
        let walk_roots: Vec<std::path::PathBuf> =
            roots.iter().map(std::path::PathBuf::from).collect();
        // 实时输入（边打字边搜）不在搜索路径上刷新索引：先出结果，变更交给后台补。
        let realtime = !record_history;
        // T1.1q：本次搜索的排除前缀快照（OnceLock 只读）。UI 线程取好传进工作线程，
        // 建库与查询/遍历因此始终是同一份口径；也用于零命中提示的判定。
        let excluded_prefixes = crate::searcher::excluded_prefix_snapshot(false);

        thread::spawn(move || {
            let start = Instant::now();
            // 根的存在性在工作线程里判断：UI 线程上碰网络盘会整窗假死。
            // 剔除已断开/已拔掉的根，一个都不剩时如实报错，而不是假装「没有结果」。
            let roots: Vec<String> = roots
                .into_iter()
                .filter(|p| std::path::Path::new(p.as_str()).exists())
                .collect();
            if roots.is_empty() {
                let _ = tx.send(SearchMsg::Status(
                    "没有可搜索的路径（盘或网络位置可能已断开）".to_string(),
                ));
                let _ = tx.send(SearchMsg::Done {
                    ms: start.elapsed().as_millis(),
                    visited: 0,
                    scope: scope_label.clone(),
                    excluded_hint: None,
                });
                return;
            }
            // T1.1q：零命中时把「默认排除规则生效 N 条，可在设置里调整」带回 UI。
            // 判定与 CLI/MCP 共用 excluded_count_for_roots：roots 与排除前缀无交集就不提示
            // （否则搜 F:/projects 也会被一句无关提示打扰）。
            let excluded_hint =
                crate::searcher::excluded_hint_for_roots_gui(&excluded_prefixes, &roots);

            // 索引命中已发出的路径：索引不完整时下面遍历补齐要去重
            let seen: Arc<std::sync::Mutex<HashSet<String>>> =
                Arc::new(std::sync::Mutex::new(HashSet::new()));

            // 常驻索引：整机 250 万条目 19s → 0.1s。没建过就先同步载入磁盘缓存
            // （约 0.2s）；仍然没有就照常遍历，遍历结束后再在后台建。
            if use_index && (index::is_ready() || index::try_load()) {
                // 索引是快照：先做一次目录级增量刷新（只重扫 mtime 变了的子树，
                // 通常几十毫秒），新建文件才不会被漏掉。
                if realtime {
                    index::ensure_fresh_quick(index::auto_refresh_secs());
                } else {
                    index::ensure_fresh(index::auto_refresh_secs());
                }
                let ext_set: HashSet<String> =
                    exts.iter().map(|e| e.to_ascii_lowercase()).collect();
                let planner = FilePlanMatcher(&plan);
                if let Some((hits, _, age, _, complete)) =
                    index::query_with(&planner, &roots, &ext_set, MAX_RESULTS + 1, None)
                {
                    {
                        let mut sg = seen.lock().unwrap();
                        sg.extend(hits.iter().map(|h| h.path.clone()));
                    }
                    for h in &hits {
                        if cancelled.load(Ordering::Relaxed) {
                            break;
                        }
                        let path = std::path::Path::new(&h.path);
                        let Some(mut result) = hit_to_result(&plan, path, h.size, h.modified())
                        else {
                            continue;
                        };
                        // 索引 v7 起目录也是搜索结果条目：给文件夹单独图标，
                        // 否则会被当成「未知扩展名文件」显示（大小 0 已自动不显示）。
                        if h.is_dir {
                            result.icon = "📁";
                        }
                        if tx.send(SearchMsg::Result(result)).is_err() {
                            break;
                        }
                    }
                    // 索引是建立那一刻的快照：完整索引却零命中，且索引不是刚建好的，
                    // 说明可能有之后新建的文件没进索引（本例：16:02 建的文件查不到）。
                    // 这时不能直接下「没有结果」，继续遍历补齐。
                    let stale = index::suspicious_miss(hits.len(), age, complete);
                    if complete && !stale {
                        // 索引快照可能不含刚建的文件：状态栏如实标注，别让用户误以为搜全了
                        let suffix = if index::incomplete_dirs() {
                            "索引（部分目录未同步）"
                        } else if index::usn_trusted() {
                            // USN 增量已把「关机期间的变化」补齐：结论可信，不必再兜底
                            "索引 · 变更已同步"
                        } else if index::maybe_stale(age) {
                            "索引快照（可能不含新建文件）"
                        } else {
                            "索引"
                        };
                        let _ = tx.send(SearchMsg::Done {
                            ms: start.elapsed().as_millis(),
                            visited: hits.len() as u64,
                            scope: format!("{scope_label} · {suffix}"),
                            excluded_hint: excluded_hint.clone(),
                        });
                        return;
                    }
                    if stale {
                        if !record_history {
                            // 实时搜索（打字中间态）：只回放写者日志里变过的目录（几十毫秒），
                            // 绝不为一次键入触发整盘遍历——那正是「后台扫盘」的来源。
                            let overlay = index::journal_overlay_with(
                                &planner,
                                &roots,
                                &ext_set,
                                MAX_RESULTS + 1,
                                None,
                            );
                            if let Some((extra, _complete, _dirty)) = overlay {
                                let mut seen2 = seen.lock().unwrap();
                                for h in extra {
                                    if !seen2.insert(h.path.clone()) {
                                        continue;
                                    }
                                    let path = std::path::Path::new(&h.path);
                                    let Some(mut result) =
                                        hit_to_result(&plan, path, h.size, h.modified())
                                    else {
                                        continue;
                                    };
                                    if h.is_dir {
                                        result.icon = "📁";
                                    }
                                    if tx.send(SearchMsg::Result(result)).is_err() {
                                        return;
                                    }
                                }
                                drop(seen2);
                                let _ = tx.send(SearchMsg::Done {
                                    ms: start.elapsed().as_millis(),
                                    visited: hits.len() as u64,
                                    scope: format!("{scope_label} · 索引+变更日志"),
                                    excluded_hint: excluded_hint.clone(),
                                });
                                return;
                            }
                            // 日志不可用：也只为中间态给索引快照，不发整盘遍历。
                            let _ = tx.send(SearchMsg::Status(
                                "索引快照（可能不含刚建的文件；回车可深度扫描）".to_string(),
                            ));
                            let _ = tx.send(SearchMsg::Done {
                                ms: start.elapsed().as_millis(),
                                visited: hits.len() as u64,
                                scope: format!("{scope_label} · 索引快照"),
                                excluded_hint: excluded_hint.clone(),
                            });
                            return;
                        }
                        let _ = tx.send(SearchMsg::Status(
                            "索引无命中（可能是新建文件未收录），正在深度扫描…".to_string(),
                        ));
                        // 显式搜索（回车/点按钮）：保持原来的深度兜底遍历
                    }
                    // 索引被条目上限截断，或零命中但索引可能过期：继续遍历补齐剩余目录
                }
            }

            let opts = fastwalk::Options {
                include_hidden: false,
                threads,
                // 用户主动搜索：保持前台优先级
                background: false,
            };
            // 文本内容搜索走正则（语法模式只作用于文件名）
            let text_re: Option<&Regex> = match &plan {
                FilePlan::Regex { re, .. } => Some(re),
                // 语法 / 容错计划只作用于文件名，文本内容模式不会走到这两支
                FilePlan::Syntax(_) | FilePlan::Fuzzy { .. } => None,
            };
            let seen_walk = seen.clone();
            // T1.1q 一致性：GUI 也必须套用「显式根放宽」规则 —— 用户把某个默认不搜的目录
            // （如 F:/cache/temp/build）选成搜索范围时，CLI/MCP 会照常搜，GUI 却 0 命中，
            // 三端不一致比「搜不到」更糟。这里用与 mcp.rs 同一个 relax 函数按本次 roots 求快照。
            let roots_norm: Vec<String> = walk_roots
                .iter()
                .map(|p| p.to_string_lossy().replace('\\', "/"))
                .collect();
            let excluded_snapshot = crate::searcher::relax_excluded_for_roots(
                crate::searcher::excluded_prefix_snapshot(false),
                &roots_norm,
            );
            let visited = fastwalk::walk(&walk_roots, &opts, &cancelled, |path, info| {
                // 回收站 / 系统还原 / WinSxS，以及盘符下的 Windows、Program Files 等大头目录：
                // 命中的是目录就整棵剪掉，否则这些目录会被逐条遍历，白白拖慢整机搜索。
                // depth == 0 是用户给的根，不剪。
                // T1.1q 之后的**两层解耦**（与 MCP 侧 walk_prune_step 同口径）：
                //   1. 临时/缓存排除前缀：由 include_excluded（本 GUI 恒为 false）/ RUST_SEEK_INDEX_TEMP 控制，
                //      **不受 prune_system 影响** —— 否则用户取消勾选「剪系统目录」会顺带搜出 F:/cache/temp，
                //      与「索引里没有这些目录」再次分叉；
                //   2. 系统大头目录 + 噪声目录：才受 prune_system 控制。
                let excluded_hit = info.depth > 0
                    && crate::searcher::path_in_excluded_prefixes(path, &excluded_snapshot);
                let noise_hit = prune_system
                    && info.depth > 0
                    && (crate::searcher::path_in_noise_dir_ignoring_excluded(path)
                        || path_is_system_root(path));
                if excluded_hit || noise_hit {
                    return if info.is_dir { Step::Skip } else { Step::Continue };
                }
                // 类型/后缀预筛：在读取文件之前剪枝，整机搜索才不会白读全盘
                if !exts.is_empty() {
                    let ext = path.extension().and_then(|e| e.to_str()).unwrap_or("");
                    if !exts.iter().any(|e| e.eq_ignore_ascii_case(ext)) {
                        return Step::Continue;
                    }
                }
                let result = match mode {
                    // 大小/时间直接用目录枚举带回的，命中时零系统调用
                    SearchMode::Filename => hit_to_result(&plan, path, info.size, info.modified),
                    SearchMode::Text => {
                        if info.is_dir {
                            return Step::Continue;
                        }
                        // 文本模式不走语法查询（plan 必为 Regex）；取不到就跳过
                        let Some(re) = text_re else { return Step::Continue };
                        search_file(path, re, 10 * 1024 * 1024).ok().flatten()
                    }
                };
                if let Some(r) = result {
                    // 索引种子阶段已经展示过的路径不再重复
                    {
                        let mut sg = seen_walk.lock().unwrap();
                        if !sg.insert(r.path.clone()) {
                            return Step::Continue;
                        }
                    }
                    if tx.send(SearchMsg::Result(r)).is_err() {
                        return Step::Quit;
                    }
                }
                Step::Continue
            });
            // 整机遍历走完（含「深搜」绕过索引的情况）就后台回填索引：
            // 有节流；用户取消或结果已满时不回填，避免用不完整的结果覆盖索引。
            if indexable && !cancelled.load(Ordering::Relaxed) {
                index::ensure_ready();
                index::refresh_after_full_walk();
            }
            let _ = tx.send(SearchMsg::Done {
                ms: start.elapsed().as_millis(),
                visited,
                scope: scope_label,
                excluded_hint,
            });
        });
    }

    /// 清空结果区与计数（保留输入框 / 范围 / 排序）。
    fn reset_results(&mut self) {
        self.results.clear();
        self.total_matches = 0;
        self.result_capped = false;
        self.collapsed.clear();
        self.expanded.clear();
        self.live_count = 0;
        self.live_matches = 0;
        self.selected_paths.clear();
        self.select_anchor = None;
    }

    fn cancel_search(&mut self) {
        if let Some(c) = self.cancel.take() { c.store(true, Ordering::Relaxed); }
        self.rx = None;
        self.searching = false;
    }

}

impl eframe::App for App {
    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        // 帧计时：默认关闭（未设 RUST_SEEK_FRAME_LOG 时 begin 返回 None，正常启动零额外行为）
        let frame_start = self.perf.begin_frame();
        let hidden = self.prepare_frame(ctx);
        if hidden {
            // 隐藏态抑制：不请求重绘、不布局结果列表，从根上停掉「隐藏窗口仍跑帧」的自旋。
            // 外部唤出（热键/托盘/其他实例）由 integration 的 Win32 ShowWindow 直接显示窗口，
            // 可见后 winit 恢复派发帧，下一帧走正常路径消费 pending_show（现有机制不变）。
            self.on_hidden_frame();
        } else {
            self.update_visible(ctx);
        }
        self.perf.end_frame(frame_start, hidden);
    }
}

impl App {
    /// 每帧公共前置：解析主窗口 HWND、`--hidden` 启动时延迟隐藏。
    /// 返回 true 表示主窗口当前隐藏（走隐藏态抑制分支）。
    fn prepare_frame(&mut self, ctx: &egui::Context) -> bool {
        let hwnd_now = self.bridge.hwnd.load(Ordering::Relaxed);
        if hwnd_now == 0 {
            let hwnd = integration::find_main_hwnd();
            if hwnd != 0 {
                self.bridge.hwnd.store(hwnd, Ordering::Relaxed);
            }
        }

        // eframe 首帧渲染后会强制 set_visible(true)，`--hidden` 启动时在第二帧隐藏回来
        if self.hide_on_start {
            if self.first_frame_done {
                self.hide_on_start = false;
                ctx.send_viewport_cmd(egui::ViewportCommand::Visible(false));
            } else {
                self.first_frame_done = true;
                ctx.request_repaint();
            }
        }

        let hwnd = self.bridge.hwnd.load(Ordering::Relaxed);
        perf::is_hidden(hwnd, integration::win_is_visible(hwnd))
    }

    /// 隐藏态抑制：只做「停止自旋」必须做的事，绝不请求重绘。
    ///
    /// 隐藏后没有任何人看得到结果：还在跑的搜索线程持续产出结果、下一帧的
    /// `got` 分支又会 `request_repaint()`，隐藏窗口就会一直跑帧——这正是实测
    /// 主线程 97.5% CPU 的自旋链路。这里复用 Esc 的取消路径把搜索停掉，
    /// 并把失焦计时清零，避免下次显示时立刻触发自动收起。
    fn on_hidden_frame(&mut self) {
        if self.searching || self.rx.is_some() || self.cancel.is_some() {
            self.cancel_search();
        }
        self.unfocused_since = None;
    }

    /// 可见态的一帧（原 `update` 主体）。隐藏时整段都不执行，因此下面所有
    /// `request_repaint*` 都不会被调度。
    fn update_visible(&mut self, ctx: &egui::Context) {
        // 面板样式：首帧应用 + 每 2 秒校正（winit/系统可能重设样式）
        let need_check = self
            .last_style_check
            .map_or(true, |t| t.elapsed() >= Duration::from_secs(2));
        if need_check {
            self.last_style_check = Some(Instant::now());
            let hwnd = self.bridge.hwnd.load(Ordering::Relaxed);
            if hwnd != 0 {
                integration::ensure_panel_style(hwnd, self.prefs.dock_bottom);
            }
        }

        // 消费外部呼出事件（Win32 显示已完成，这里做 egui 侧善后）
        self.poll_bridge_events();

        // T4.3：Frecency 延迟落盘（打开动作最多 1 秒合并写一次；关闭开关时零写盘）
        self.frecency_tick(ctx);

        // 关闭窗口 = 隐藏到托盘（托盘菜单“退出”才真正退出）
        if ctx.input(|i| i.viewport().close_requested()) {
            if self.force_quit {
                return;
            }
            ctx.send_viewport_cmd(egui::ViewportCommand::CancelClose);
            self.hide_window(ctx);
            return;
        }

        // 剪切板面板：独立的一帧（不复用搜索流程，避免键盘/搜索状态互相干扰）
        if self.view == PanelView::Clipboard {
            self.update_clipboard(ctx);
            return;
        }

        // Drain results
        if self.rx.is_some() {
            let mut done = false;
            let mut got = false;
            loop {
                match self.rx.as_ref().unwrap().try_recv() {
                    Ok(SearchMsg::Result(r)) => {
                        // 实时搜索：第一条新结果到达时才清掉上一轮（stale-while-revalidate）
                        if self.pending_clear {
                            self.reset_results();
                            self.pending_clear = false;
                        }
                        if self.results.len() < MAX_RESULTS {
                            self.live_matches += r.matches.len();
                            self.results.push(r);
                            self.live_count += 1;
                        } else if !self.result_capped {
                            // 达到上限就停止遍历：整机搜索没必要把全盘走完
                            self.result_capped = true;
                            if let Some(c) = self.cancel.as_ref() {
                                c.store(true, Ordering::Relaxed);
                            }
                        }
                        got = true;
                    }
                    Ok(SearchMsg::Status(s)) => {
                        self.status = s;
                    }
                    Ok(SearchMsg::Done { ms, visited, scope, excluded_hint }) => {
                        if self.pending_clear {
                            self.reset_results();
                            self.pending_clear = false;
                        }
                        self.sort_results();
                        // 结果集变了：剔掉已不存在的选中项（否则「已选 N」会虚高）
                        if !self.selected_paths.is_empty() {
                            let existing: std::collections::HashSet<&str> =
                                self.results.iter().map(|r| r.path.as_str()).collect();
                            self.selected_paths.retain(|p| existing.contains(p.as_str()));
                        }
                        self.total_matches = self.live_matches; // already incremental
                        // 搜索线程先发过一条「为什么没结果」的原因（盘拔出 / 目录不存在 / 无权限），
                        // 紧接着的 Done 会把它覆写成「未找到结果（0ms，扫描 0 项）」—— 用户永远看不到
                        // 真实原因。这里把那条原因留住，拼在结论前面。
                        let prior = self.status.clone();
                        let prior_reason = if self.results.is_empty()
                            && !prior.starts_with("未找到结果")
                            && !prior.is_empty()
                        {
                            Some(prior)
                        } else {
                            None
                        };
                        self.status = if self.results.is_empty() {
                            // 零命中可能是「有目录默认不搜」造成的：提示只在本轮 roots 与
                            // 排除前缀确有交集时出现，拼在状态栏末尾（避免无关噪音）。
                            let base = format!(
                                "未找到结果（{}ms，扫描 {} 项）· 范围 {}",
                                ms, visited, scope
                            );
                            let base = match prior_reason {
                                Some(r) => format!("{r} · {base}"),
                                None => base,
                            };
                            match excluded_hint {
                                Some(h) if !h.is_empty() => format!("{base} · {h}"),
                                _ => base,
                            }
                        } else if self.mode == SearchMode::Filename {
                            if self.result_capped {
                                format!("找到 {}+ 个文件（已截断）({}ms) · 范围 {}", MAX_RESULTS, ms, scope)
                            } else {
                                format!("找到 {} 个文件 ({}ms) · 范围 {}", self.results.len(), ms, scope)
                            }
                        } else {
                            format!(
                                "{} 处匹配，共 {} 个文件 ({}ms) · 范围 {}",
                                self.total_matches,
                                self.results.len(),
                                ms,
                                scope
                            )
                        };
                        self.searching = false;
                        self.cancel = None;
                        done = true;
                        break;
                    }
                    Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                        // 工作线程已经结束（取消、panic，或某条路径漏发 Done）。
                        // 必须在这里复位，否则界面会永久卡在「搜索中…」，
                        // 连回车都不再触发搜索。
                        self.searching = false;
                        self.cancel = None;
                        done = true;
                        break;
                    }
                    Err(std::sync::mpsc::TryRecvError::Empty) => break,
                }
            }
            if done { self.rx = None; }
            if got {
                self.status = if self.mode == SearchMode::Filename {
                    format!("搜索中… 已找到 {} 个文件{}", self.live_count,
                        if self.result_capped { "（已达上限）" } else { "" })
                } else {
                    format!("搜索中… {} 处匹配 / {} 个文件", self.live_matches, self.live_count)
                };
                let now = Instant::now();
                if now.duration_since(self.last_repaint) >= Duration::from_millis(100) {
                    self.last_repaint = now;
                    ctx.request_repaint();
                }
            }
        }

        // Accept folder drag-and-drop onto the window
        ctx.input(|i| {
            if let Some(dropped) = i.raw.dropped_files.first() {
                if let Some(ref p) = dropped.path {
                    let s = p.to_string_lossy().replace('\\', "/");
                    self.search_path = s;
                    self.scope = Scope::Folder;
                    self.path_error = None;
                }
            }
        });

        // Esc 优先级：关闭动作面板 > 取消搜索 > 关闭预览 > 收起窗口。
        // 预览打开时 Esc 必须先关预览（不能把整个面板收掉），这是 T4.2 的明确要求；
        // 动作面板（T4.5）打开时 Esc 只关面板，不取消搜索、不收起窗口。
        let esc_pressed = ctx.input(|i| i.key_pressed(egui::Key::Escape));
        if esc_pressed && self.action_panel.is_some() {
            self.close_action_panel();
            ctx.input_mut(|i| {
                i.consume_key(egui::Modifiers::NONE, egui::Key::Escape);
            });
        } else if self.searching && esc_pressed {
            self.cancel_search();
            self.status = "已取消".to_string();
        } else if esc_pressed && self.preview.open && !self.show_settings {
            self.preview.close();
            self.status = "已关闭预览（Esc 再按一次收起窗口）".to_string();
        } else if esc_pressed && self.prefs.dock_bottom && !self.show_settings {
            self.hide_window(ctx);
        }

        // —— 失焦自动隐藏：像系统搜索面板一样，点到别处即收起 ——
        // 前台判定直接用 Win32（winit 的 focused 事件在热键 Win32 呼出路径下不可靠）；
        // 面板可见期间保活低频重绘，否则 egui 事件驱动模式下没人醒来复查 300ms 计时。
        if self.prefs.dock_bottom && !self.show_settings {
            let hwnd = self.bridge.hwnd.load(Ordering::Relaxed);
            let visible = hwnd != 0 && integration::win_is_visible(hwnd);
            if visible {
                let focused = integration::foreground_window() == hwnd;
                if !focused {
                    let since = *self.unfocused_since.get_or_insert_with(Instant::now);
                    if since.elapsed() >= Duration::from_millis(300) {
                        self.unfocused_since = None;
                        self.cancel_search();
                        self.hide_window(ctx);
                    }
                } else {
                    self.unfocused_since = None;
                }
                ctx.request_repaint_after(Duration::from_millis(250));
            } else {
                self.unfocused_since = None;
            }
        }

        // —— 实时搜索（文件名模式，150ms 防抖，输入即出结果）——
        // 整机范围以前不实时搜索：全盘按 150ms 节奏反复重扫只会空跑，改为回车触发。
        // 现在整机查询走内存索引（几十到几百毫秒），索引预热完成后开启「输入即搜」；
        // 索引还没就绪（刚启动 / 无缓存）时仍维持回车触发，避免退化成整盘遍历。
        let live_enabled = self.mode == SearchMode::Filename
            && (!matches!(self.scope, Scope::Machine) || index::is_ready());
        if self.pattern != self.live_prev {
            self.live_prev = self.pattern.clone();
            self.live_edit = Instant::now();
            if live_enabled {
                ctx.request_repaint_after(Duration::from_millis(150));
            }
        } else if live_enabled
            && !self.pattern.is_empty()
            && self.pattern != self.live_typed
            && !self.searching
            && self.live_edit.elapsed() >= Duration::from_millis(150)
        {
            self.live_typed = self.pattern.clone();
            self.start_search(false);
        }

        // —— 类型/后缀改动后延迟重搜（筛选在搜索阶段生效，只改显示不够）——
        if let Some(t) = self.research_at {
            if t.elapsed() < Duration::from_millis(300) {
                ctx.request_repaint_after(Duration::from_millis(300));
            } else if self.searching {
                ctx.request_repaint_after(Duration::from_millis(200));
            } else {
                self.research_at = None;
                if !self.pattern.is_empty() && self.searched_pattern == self.pattern {
                    self.start_search(false);
                }
            }
        }

        // —— 结果可见性：路径过滤 + 后缀筛选 ——
        let filter_lc = self.filter.to_lowercase();
        let exts = self.ext_filter_active();
        let vis_flags: Vec<bool> = self.results.iter()
            .map(|r| self.result_visible(r, &exts, &filter_lc))
            .collect();
        let visible: Vec<usize> = (0..self.results.len()).filter(|&i| vis_flags[i]).collect();

        // —— T4.5 动作面板：Ctrl+K 打开；打开期间 ↑/↓/Enter/Esc 全部归面板 ——
        if self.action_panel.is_some() {
            self.handle_action_panel_keys(ctx);
        } else {
            // Ctrl+Enter：在文件夹中显示（动作面板里同一动作的快捷键）
            let ctrl_enter = ctx.input(|i| {
                i.key_pressed(egui::Key::Enter) && (i.modifiers.ctrl || i.modifiers.command)
            });
            if ctrl_enter && !self.show_settings && self.view == PanelView::Search {
                ctx.input_mut(|i| {
                    i.consume_key(egui::Modifiers::CTRL, egui::Key::Enter);
                });
                let targets = self.action_targets(&visible);
                if let Some(path) = targets.first().cloned() {
                    self.execute_action(ctx, ResultAction::Reveal, &[path]);
                } else {
                    self.status = "先选中一条结果再按 Ctrl+Enter".to_string();
                }
            }
            // Ctrl+K：打开动作面板（无结果时给可见提示，不静默）
            let ctrl_k = ctx.input(|i| {
                i.key_pressed(egui::Key::K) && (i.modifiers.ctrl || i.modifiers.command)
            });
            if ctrl_k && !self.show_settings && self.view == PanelView::Search {
                ctx.input_mut(|i| {
                    i.consume_key(egui::Modifiers::CTRL, egui::Key::K);
                });
                let targets = self.action_targets(&visible);
                if targets.is_empty() {
                    self.status = "先搜索并选中一条结果，再按 Ctrl+K 打开动作面板".to_string();
                } else {
                    self.action_panel = Some(ActionPanelState { targets, cursor: 0 });
                    self.status =
                        "动作面板：↑↓ 选择 · Enter 执行 · Esc 关闭".to_string();
                }
            }
        }

        // —— 键盘导航：↑/↓ 选中，Enter 打开（无结果时 Enter 触发搜索）——
        let (down, up, enter) = ctx.input(|i| (
            i.key_pressed(egui::Key::ArrowDown),
            i.key_pressed(egui::Key::ArrowUp),
            i.key_pressed(egui::Key::Enter),
        ));
        if !visible.is_empty() && (down || up) {
            let cur = visible.iter().position(|&i| {
                Some(self.results[i].path.as_str()) == self.selected_path.as_deref()
            });
            let next = match (cur, down) {
                (Some(p), true) => (p + 1).min(visible.len() - 1),
                (Some(p), false) => p.saturating_sub(1),
                (None, true) => 0,
                (None, false) => visible.len() - 1,
            };
            let path = self.results[visible[next]].path.clone();
            // 键盘移动 = 单选（清掉多选集合）
            self.selected_paths.clear();
            self.selected_paths.insert(path.clone());
            self.select_anchor = Some(path.clone());
            self.selected_path = Some(path);
            self.list_nav = true;
        }
        // Space 开关预览：
        // - 列表导航模式（刚按过 ↑/↓ 或点选过结果）：Space 归预览，并吃掉空格事件，
        //   避免同一个空格又被输入框插入（键盘链路：输入 -> ↓ 选中 -> Space 预览）；
        // - 否则仅在输入框没有焦点时响应，用户打字时空格仍是普通空格。
        let space_pressed = ctx.input(|i| i.key_pressed(egui::Key::Space));
        let space_allowed = space_pressed
            && !self.show_settings
            && self.view == PanelView::Search
            && (self.list_nav || !ctx.wants_keyboard_input());
        if space_allowed {
            ctx.input_mut(|i| {
                i.events.retain(|e| !matches!(e, egui::Event::Text(t) if t == " "));
                i.consume_key(egui::Modifiers::NONE, egui::Key::Space);
            });
            self.toggle_preview();
        }
        // Ctrl+P：切换当前选中项的置顶（Everything 式 pin；纯键盘可达）
        let pin_pressed = ctx.input(|i| {
            i.key_pressed(egui::Key::P) && (i.modifiers.ctrl || i.modifiers.command)
        });
        if pin_pressed && !self.show_settings {
            if let Some(path) = self.selected_path.clone() {
                self.toggle_pin(&path);
            } else if let Some(&idx) = visible.first() {
                let path = self.results[idx].path.clone();
                self.toggle_pin(&path);
            } else {
                self.status = "先选中一条结果再按 Ctrl+P 置顶".to_string();
            }
        }
        // Ctrl+A 全选可见结果；Ctrl+C 复制选中（无选中则复制全部可见）
        let (select_all, copy_sel) = ctx.input(|i| {
            (
                i.key_pressed(egui::Key::A) && (i.modifiers.ctrl || i.modifiers.command),
                i.key_pressed(egui::Key::C) && (i.modifiers.ctrl || i.modifiers.command),
            )
        });
        if select_all && !visible.is_empty() {
            self.selected_paths = visible
                .iter()
                .map(|&i| self.results[i].path.clone())
                .collect();
            self.select_anchor = visible
                .first()
                .map(|&i| self.results[i].path.clone());
            self.status = format!("已选中 {} 条（Ctrl+C 复制路径）", self.selected_paths.len());
        }
        if copy_sel {
            let text = if self.selected_paths.is_empty() {
                visible
                    .iter()
                    .map(|&i| self.results[i].path.as_str())
                    .collect::<Vec<_>>()
                    .join("\n")
            } else {
                self.selected_paths_text()
            };
            if !text.is_empty() {
                ctx.copy_text(text);
                self.status = "已复制路径到剪贴板".to_string();
            }
        }
        if enter && !self.searching {
            if self.results.is_empty() || visible.is_empty() {
                if !self.pattern.is_empty() {
                    self.start_search(true);
                }
            } else {
                let target = self
                    .selected_path
                    .clone()
                    .or_else(|| self.results.get(visible[0]).map(|r| r.path.clone()));
                if let Some(win) = target
                    .as_deref()
                    .and_then(|p| self.results.iter().find(|r| r.path == p))
                    .map(|r| r.win_path.clone())
                {
                    if open::that(&win).is_ok() {
                        if let Some(p) = target.as_deref() {
                            self.record_open(p);
                        }
                    }
                    if self.prefs.dock_bottom {
                        self.hide_window(ctx);
                    }
                }
            }
        }

        // T4.7：首次启动 3 步引导条（非模态，位于搜索面板上方，不阻塞搜索）
        self.show_onboarding_banner(ctx);

        // Toolbar
        egui::TopBottomPanel::top("toolbar").show(ctx, |ui| {
            ui.add_space(6.0);
            ui.horizontal(|ui| {
                ui.label("搜索:");
                let pat_id = ui.make_persistent_id("pat_popup");
                let hint = match (self.mode, &self.scope) {
                    (SearchMode::Filename, Scope::Machine) => {
                        // 索引就绪后整机也能输入即搜；没就绪（刚启动/无缓存）仍按回车
                        if index::is_ready() {
                            "文件名…（整机 · 输入即搜）"
                        } else {
                            "文件名…（整机：按回车）"
                        }
                    }
                    (SearchMode::Filename, _) => "文件名…",
                    (SearchMode::Text, _) => "关键词…",
                };
                let pat_resp = ui.add(
                    TextEdit::singleline(&mut self.pattern)
                        .hint_text(hint)
                        .desired_width(230.0),
                );

                // Live regex validation — only re-check when pattern/flags change
                if self.pattern != self.last_pat
                    || self.ignore_case != self.last_ic
                    || self.fixed_string != self.last_fs
                {
                    self.last_pat = self.pattern.clone();
                    self.last_ic = self.ignore_case;
                    self.last_fs = self.fixed_string;
                    let pat_for_check = if self.fixed_string {
                        regex::escape(&self.pattern)
                    } else {
                        self.pattern.clone()
                    };
                    self.regex_error = if self.pattern.is_empty() {
                        None
                    } else {
                        RegexBuilder::new(&pat_for_check)
                            .case_insensitive(self.ignore_case)
                            .build()
                            .err()
                            .map(|e| format!("{e}"))
                    };
                }

                // Auto-focus on first frame
                if self.needs_focus {
                    pat_resp.request_focus();
                    self.needs_focus = false;
                }

                // 只在用户主动点进输入框时弹历史；获得焦点（含呼出面板时的自动聚焦）不弹，
                // 否则下拉会盖住下面的「范围 / 类型 / 后缀」那一行
                if pat_resp.clicked() && !self.prefs.pattern_history.is_empty() {
                    ui.memory_mut(|m| m.open_popup(pat_id));
                }
                egui::popup_below_widget(ui, pat_id, &pat_resp, egui::PopupCloseBehavior::CloseOnClickOutside, |ui| {
                    ui.set_min_width(240.0);
                    for h in self.prefs.pattern_history.clone() {
                        if ui.selectable_label(false, &h).clicked() {
                            self.pattern = h;
                            ui.memory_mut(|m| m.close_popup());
                        }
                    }
                });

                if self.searching {
                    if ui.button("⏹ 取消").on_hover_text("也可按 Esc").clicked() {
                        self.cancel_search();
                        self.status = "已取消".to_string();
                    }
                } else if ui.button("🔍 搜索").clicked() {
                    self.start_search(true);
                } else if ui
                    .button("⏬ 深搜")
                    .on_hover_text("跳过索引，遍历整机（约 20-40 秒），保证包含刚新建的文件")
                    .clicked()
                {
                    self.start_search_ex(true, true);
                }

                ui.separator();
                ui.checkbox(&mut self.ignore_case, "Aa").on_hover_text("忽略大小写");
                ui.checkbox(&mut self.fixed_string, "F").on_hover_text("纯文本（不使用正则）");
                // Everything 风格查询语法开关（仅文件名模式生效）
                let mut syntax = self.syntax_enabled;
                if ui
                    .checkbox(&mut syntax, "🔤")
                    .on_hover_text(
                        "Everything 查询语法：空格=AND、| =OR、! 或 - 前缀=取反、\"短语\"、* ? 通配符（仅文件名模式）",
                    )
                    .changed()
                {
                    self.syntax_enabled = syntax;
                    self.prefs.syntax = syntax;
                    self.save_prefs();
                    // 开关改变匹配语义：清掉旧结果，避免误读
                    self.results.clear();
                    self.searched_pattern.clear();
                    self.status = if syntax {
                        "已启用查询语法：空格=AND、| =OR、! 取反、* ? 通配符".to_string()
                    } else {
                        "已关闭查询语法（回到纯文本/正则）".to_string()
                    };
                }

                ui.separator();
                // Mode toggle — switching clears results
                let prev_mode = self.mode;
                ui.selectable_value(&mut self.mode, SearchMode::Filename, "🗂 文件名")
                    .on_hover_text("按文件/文件夹名搜索");
                ui.selectable_value(&mut self.mode, SearchMode::Text, "📄 文本")
                    .on_hover_text("搜索文件内容");
                if self.mode != prev_mode {
                    // 切模式复位 F 为该模式默认：文件名 → 纯文本，文本内容 → 正则
                    self.fixed_string = self.mode == SearchMode::Filename;
                    self.results.clear();
                    self.cancel_search();
                    self.status = "就绪".to_string();
                }
            });

            // 范围（整机 / 指定磁盘 / 指定目录）+ 类型 + 后缀
            ui.horizontal_wrapped(|ui| {
                ui.label("范围:");
                let mut new_scope: Option<Scope> = None;
                if ui
                    .selectable_label(matches!(self.scope, Scope::Machine), "整机")
                    .on_hover_text("搜索所有本地磁盘")
                    .clicked()
                {
                    new_scope = Some(Scope::Machine);
                }
                for d in self.drives.clone() {
                    let selected = matches!(&self.scope, Scope::Drive(x) if x.as_str() == d.as_str());
                    if ui
                        .selectable_label(selected, d.as_str())
                        .on_hover_text(format!("只搜索 {d} 盘"))
                        .clicked()
                    {
                        new_scope = Some(Scope::Drive(d));
                    }
                }
                if ui
                    .selectable_label(matches!(self.scope, Scope::Folder), "目录")
                    .on_hover_text("只搜索指定文件夹")
                    .clicked()
                {
                    new_scope = Some(Scope::Folder);
                }
                if let Some(s) = new_scope {
                    if s != self.scope {
                        self.scope = s;
                        self.prefs.scope = self.scope.clone();
                        self.save_prefs();
                        self.results.clear();
                        self.cancel_search();
                        self.research_at = None;
                        self.status = format!("范围：{}", self.scope.label());
                    }
                }

                if self.scope == Scope::Folder {
                    let path_id = ui.make_persistent_id("path_popup");
                    let path_resp = ui.add(
                        TextEdit::singleline(&mut self.search_path)
                            .desired_width(200.0)
                            .text_color(if self.path_error.is_some() {
                                Color32::from_rgb(255, 100, 100)
                            } else {
                                ui.visuals().text_color()
                            }),
                    );
                    if path_resp.gained_focus() && !self.prefs.path_history.is_empty() {
                        ui.memory_mut(|m| m.open_popup(path_id));
                    }
                    egui::popup_below_widget(ui, path_id, &path_resp, egui::PopupCloseBehavior::CloseOnClickOutside, |ui| {
                        ui.set_min_width(240.0);
                        for h in self.prefs.path_history.clone() {
                            if ui.selectable_label(false, &h).clicked() {
                                self.search_path = h;
                                ui.memory_mut(|m| m.close_popup());
                            }
                        }
                    });
                    if ui.button("📁").on_hover_text("选择文件夹").clicked() {
                        if let Some(p) = rfd::FileDialog::new().pick_folder() {
                            self.search_path = p.to_string_lossy().replace('\\', "/");
                            self.path_error = None;
                        }
                    }
                }

                ui.separator();
                ui.label("类型:");
                let mut kind = self.file_kind;
                egui::ComboBox::from_id_salt("file_kind")
                    .selected_text(kind.label())
                    .width(84.0)
                    .show_ui(ui, |ui| {
                        for k in FileKind::ALL {
                            ui.selectable_value(&mut kind, k, k.label());
                        }
                    });
                if kind != self.file_kind {
                    self.file_kind = kind;
                    self.prefs.file_kind = kind;
                    self.save_prefs();
                    self.selected_path = None;
                    self.research_at = Some(Instant::now());
                }

                ui.label("后缀:");
                let e = ui
                    .add(
                        TextEdit::singleline(&mut self.ext_filter)
                            .hint_text("如 rs,toml")
                            .desired_width(110.0),
                    )
                    .on_hover_text("逗号分隔多个后缀；填写后优先于「类型」");
                if e.changed() {
                    self.selected_path = None;
                    self.prefs.ext_filter = self.ext_filter.clone();
                    self.save_prefs();
                    self.research_at = Some(Instant::now());
                }
                if !self.ext_filter.is_empty() && ui.small_button("✕").clicked() {
                    self.ext_filter.clear();
                    self.prefs.ext_filter.clear();
                    self.save_prefs();
                    self.research_at = Some(Instant::now());
                }
            });

            if let Some(ref err) = self.path_error {
                ui.label(RichText::new(err).color(Color32::from_rgb(255, 100, 100)).small());
            }
            if let Some(ref err) = self.regex_error {
                ui.label(RichText::new(format!("正则错误: {err}")).color(Color32::from_rgb(255, 140, 0)).small());
            }
            ui.add_space(4.0);
        });

        // Status bar
        egui::TopBottomPanel::bottom("status").show(ctx, |ui| {
            ui.horizontal(|ui| {
                if self.searching { ui.spinner(); }
                ui.label(RichText::new(&self.status).color(Color32::GRAY).small());
                // T4.2：预览加载中/失败必须可见（不静默）
                if self.preview.open {
                    let hint = if let Some(err) = &self.preview.error {
                        Some((format!("预览失败：{err}"), Color32::from_rgb(255, 130, 130)))
                    } else if self.preview.loading {
                        Some(("预览读取中…".to_string(), Color32::GRAY))
                    } else {
                        None
                    };
                    if let Some((text, color)) = hint {
                        ui.label(RichText::new(text).color(color).small());
                    }
                }
                // 开机自启降级警示（只在真降级时出现，正常/没开都不打扰）：
                // HKCU\Run 残留 ⇒ 登录时普通权限启动 ⇒ 读不到 NTFS USN 增量日志。
                // 点击尝试重建管理员计划任务；非管理员会失败并给修复步骤，不假装修好。
                if self.autostart_mode.degraded() {
                    let warn = Color32::from_rgb(255, 140, 0);
                    let clicked = ui
                        .add(
                            egui::Label::new(
                                RichText::new("⚠ 自启为普通权限（无 USN 增量，索引更旧）· 点此修复")
                                    .color(warn)
                                    .small(),
                            )
                            .sense(egui::Sense::click()),
                        )
                        .on_hover_text(
                            "当前开机自启只挂在 HKCU\\Software\\Microsoft\\Windows\\CurrentVersion\\Run：登录时以普通权限启动。\n读 NTFS USN 变更日志需要管理员，所以增量刷新降级为「目录监听 + 定期全盘巡兜底」：索引会更旧、偶尔更慢。\n点击尝试改为「登录时触发、最高权限」计划任务；非管理员进程会被系统拒绝，届时会把修复命令复制到剪贴板。",
                        )
                        .clicked();
                    if clicked {
                        self.fix_autostart(ctx);
                    }
                }
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if ui.small_button("▾").on_hover_text("收起（Esc / 热键 / 点其他地方）").clicked() {
                        self.hide_window(ctx);
                    }
                    if ui.small_button("📋").on_hover_text("剪切板历史 (Ctrl+Shift+V)").clicked() {
                        self.open_clipboard_view();
                    }
                    if ui.small_button("⚙").on_hover_text("系统集成设置（热键 / 开机自启 / 隐藏任务栏搜索框）").clicked() {
                        self.show_settings = !self.show_settings;
                        // 托盘菜单可能改过注册表，打开设置时以系统实际状态为准
                        self.refresh_autostart();
                    }
                    if let Some(ref hk) = self.hotkey {
                        ui.label(RichText::new(format!("热键: {}", hk.label)).color(Color32::DARK_GRAY).small());
                    }
                    // T4.6：状态胶囊（圆点 + 通俗档位/条目数；悬停看原因与索引刷新指标）。
                    // 数据来自后台读线程的快照，这一行不碰磁盘。
                    let capsule_data = self.capsule.snapshot();
                    render_capsule(ui, &capsule_data);
                });
            });
        });

        // T4.2：右侧预览抽屉。先跑 tick（收后台结果 + 防抖发请求），再渲染面板；
        // 面板必须在 CentralPanel 之前加入，才能把右侧空间让出来。
        self.preview_tick(ctx);
        if self.preview.open {
            self.show_preview_panel(ctx);
        }

        // Results
        egui::CentralPanel::default().show(ctx, |ui| {
            if self.results.is_empty() && !self.searching {
                ui.centered_and_justified(|ui| {
                    ui.label(RichText::new("输入关键词后按回车或点击搜索").color(Color32::GRAY));
                });
                return;
            }

            // Toolbar above results
            if !self.results.is_empty() {
                ui.horizontal(|ui| {
                    if self.mode == SearchMode::Text {
                        if ui.small_button("▼ 全部展开").clicked() { self.collapsed.clear(); }
                        if ui.small_button("▶ 全部折叠").clicked() {
                            for r in &self.results { self.collapsed.insert(r.path.clone()); }
                        }
                    }
                    if ui.small_button("📋 复制全部路径").clicked() {
                        let all = self.results.iter().map(|r| r.path.as_str()).collect::<Vec<_>>().join("\n");
                        ctx.copy_text(all);
                    }
                    if ui
                        .small_button(if self.preview.open { "👁 关闭预览" } else { "👁 预览" })
                        .on_hover_text("Space 切换预览（Esc 只关预览，不关窗口）")
                        .clicked()
                    {
                        self.toggle_preview();
                    }
                    // T4.5：动作面板入口（鼠标用户；键盘 Ctrl+K）
                    if ui
                        .small_button("⚡ 动作 (Ctrl+K)")
                        .on_hover_text("打开动作面板：↑↓ 选择 · Enter 执行 · Esc 关闭")
                        .clicked()
                    {
                        let targets = self.action_targets(&visible);
                        if targets.is_empty() {
                            self.status = "先选中一条结果再打开动作面板".to_string();
                        } else {
                            self.action_panel = Some(ActionPanelState { targets, cursor: 0 });
                        }
                    }
                    let sel_n = self.selected_paths.len();
                    if sel_n > 0 {
                        ui.label(RichText::new(format!("✅ 已选 {sel_n} 条")).color(Color32::from_rgb(120, 200, 255)).small());
                        if ui.small_button("📋 复制选中").clicked() {
                            ctx.copy_text(self.selected_paths_text());
                            self.status = format!("已复制 {sel_n} 条路径");
                        }
                        if ui.small_button("📤 导出选中…").clicked() {
                            self.export_results();
                        }
                        if ui.small_button("✕ 清除选择").clicked() {
                            self.selected_paths.clear();
                            self.select_anchor = None;
                        }
                    }
                    if self.result_capped {
                        ui.label(RichText::new(format!("⚠ 结果已截断至 {} 条", MAX_RESULTS)).color(Color32::YELLOW).small());
                    }
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        ui.label(RichText::new(format!("显示 {}/{}", visible.len(), self.results.len())).color(Color32::GRAY).small());
                    });
                });
                // 过滤 / 排序（类型与后缀在顶部工具栏）
                ui.horizontal(|ui| {
                    ui.label(RichText::new("过滤:").small());
                    let f = ui.add(TextEdit::singleline(&mut self.filter)
                        .hint_text("路径包含…")
                        .desired_width(120.0));
                    if f.changed() { self.selected_path = None; }
                    if !self.filter.is_empty() && ui.small_button("✕").clicked() {
                        self.filter.clear();
                    }
                    ui.separator();
                    ui.label(RichText::new("排序:").small());
                    for k in SortKey::ALL {
                        let hint = match k {
                            SortKey::Path => "按路径",
                            SortKey::Modified => "按修改时间",
                            SortKey::Size => "按文件大小",
                            SortKey::Frecency => "常用/智能：按打开次数 + 最近打开程度排序，置顶项恒在最前",
                        };
                        if ui.selectable_label(self.sort == k, k.label())
                            .on_hover_text(hint)
                            .clicked()
                        {
                            self.sort = k;
                            self.prefs.sort_key = k;
                            self.sort_results();
                            self.save_prefs();
                        }
                    }
                    // 升 / 降序切换（Everything 式点列头，这里用一个小箭头）
                    let asc = self.sort_is_asc();
                    if ui
                        .small_button(if asc { "↑ 升序" } else { "↓ 降序" })
                        .on_hover_text("切换排序方向")
                        .clicked()
                    {
                        self.sort_asc = Some(!asc);
                        self.prefs.sort_asc = self.sort_asc;
                        self.sort_results();
                        self.save_prefs();
                    }
                });
                ui.separator();
            }

            let mut toggle_collapse: Option<String> = None;
            let mut toggle_expand: Option<String> = None;
            let mut select_toggle: Option<String> = None;
            let mut select_range: Option<String> = None;
            let mut copy_selection = false;
            let mut export_selection = false;
            let mut opened_path: Option<String> = None;
            let mut pin_toggle: Option<String> = None;
            // T4.5：右键菜单选中的动作（面板外统一执行，避免在行内直接改 self）
            let mut row_action: Option<(ResultAction, String)> = None;

            // —— 结果列表虚拟化 ——
            // 只对落在视口内的行调用 render_result，跳过的部分用 add_space 占位。
            // 交互（点击打开 / Ctrl·Shift 多选 / 右键菜单 / 展开匹配）都在行内，
            // 行为与全量渲染一致；区别只是不再为屏幕外的 2000 行建立控件。
            let row_heights: Vec<f32> = visible
                .iter()
                .map(|&idx| self.result_row_height(&self.results[idx]))
                .collect();
            let total_height: f32 = row_heights.iter().sum();
            let mut row_tops: Vec<f32> = Vec::with_capacity(row_heights.len() + 1);
            {
                let mut y = 0.0;
                row_tops.push(y);
                for h in &row_heights {
                    y += *h;
                    row_tops.push(y);
                }
            }

            ScrollArea::vertical().auto_shrink(false).show_viewport(ui, |ui, viewport| {
                let row_count = row_heights.len();
                ui.set_height(total_height);
                if row_count == 0 {
                    return;
                }
                // 视口内第一行（top 落在该行内）与最后一行（top 在视口下沿之上）
                let first = row_tops
                    .partition_point(|&top| top <= viewport.min.y)
                    .saturating_sub(1)
                    .min(row_count - 1);
                let last = row_tops
                    .partition_point(|&top| top < viewport.max.y)
                    .saturating_sub(1)
                    .max(first)
                    .min(row_count - 1);

                // ↑/↓ 选中要把选中行滚进视口：否则超过一屏后 selected_path 指到屏幕外，
                // 用户按 Enter 打开的是「看不见的那条」。这里只在选中行完全在视口外时滚动，
                // 已经在视口内就完全不动（避免每帧抢占用户的滚轮）。
                if let Some(sel) = self.selected_path.as_deref() {
                    if let Some(pos) = visible
                        .iter()
                        .position(|&i| self.results[i].path == sel)
                    {
                        let top = row_tops[pos];
                        let bottom = row_tops[pos + 1];
                        if top < viewport.min.y {
                            ui.scroll_to_rect(
                                egui::Rect::from_min_size(
                                    egui::pos2(viewport.min.x, top),
                                    egui::vec2(1.0, bottom - top),
                                ),
                                Some(egui::Align::Min),
                            );
                        } else if bottom > viewport.max.y {
                            ui.scroll_to_rect(
                                egui::Rect::from_min_size(
                                    egui::pos2(viewport.min.x, top),
                                    egui::vec2(1.0, bottom - top),
                                ),
                                Some(egui::Align::Max),
                            );
                        }
                    }
                }
                // 顶部不可见行一次性占位（不逐行 add_space，避免 O(2000) 次调用）
                ui.add_space(row_tops[first]);
                let start_y = ui.cursor().top();
                for pos in first..=last {
                    let result = &self.results[visible[pos]];
                    let is_selected = self.selected_paths.contains(result.path.as_str())
                        || self.selected_path.as_deref() == Some(result.path.as_str());
                    let is_pinned = self.frecency.is_pinned(&result.path);
                    let is_collapsed = self.collapsed.contains(&result.path);
                    let is_expanded = self.expanded.contains(&result.path);
                    let shown = if self.mode == SearchMode::Text && !is_collapsed {
                        if is_expanded { result.matches.len() } else { result.matches.len().min(COLLAPSE_THRESHOLD) }
                    } else { 0 };
                    let has_more = self.mode == SearchMode::Text
                        && !is_collapsed
                        && result.matches.len() > COLLAPSE_THRESHOLD
                        && !is_expanded;

                    match render_result(ui, result, self.mode, is_collapsed, shown, has_more, ctx, is_selected, is_pinned) {
                        RowAction::ToggleCollapse(p) => toggle_collapse = Some(p),
                        RowAction::ToggleExpand(p)   => toggle_expand = Some(p),
                        RowAction::SelectToggle(p)   => select_toggle = Some(p),
                        RowAction::SelectRange(p)    => select_range = Some(p),
                        RowAction::CopySelection     => copy_selection = true,
                        RowAction::ExportSelection   => export_selection = true,
                        RowAction::Opened(p)         => opened_path = Some(p),
                        RowAction::TogglePin(p)      => pin_toggle = Some(p),
                        RowAction::Act(a, p)         => row_action = Some((a, p)),
                        RowAction::None => {}
                    }
                }
                // 尾部占位用「真实渲染高度」回算：行高估算误差不会留空白或截断内容
                let rendered = ui.cursor().top() - start_y;
                ui.add_space((total_height - row_tops[first] - rendered).max(0.0));
            });

            if let Some(p) = toggle_collapse {
                if self.collapsed.contains(&p) { self.collapsed.remove(&p); } else { self.collapsed.insert(p); }
            }
            if let Some(p) = toggle_expand {
                self.expanded.insert(p);
            }
            if let Some(p) = select_toggle {
                self.list_nav = true;
                if !self.selected_paths.remove(&p) {
                    self.selected_paths.insert(p.clone());
                }
                self.selected_path = Some(p.clone());
                self.select_anchor = Some(p);
                self.status = format!("已选中 {} 条", self.selected_paths.len());
            }
            if let Some(p) = select_range {
                self.list_nav = true;
                // 从锚点到当前行的区间（按可见顺序）
                let anchor = self.select_anchor.clone().unwrap_or_else(|| p.clone());
                let pos = |path: &str| visible.iter().position(|&i| self.results[i].path == path);
                if let (Some(a), Some(b)) = (pos(&anchor), pos(&p)) {
                    let (lo, hi) = if a <= b { (a, b) } else { (b, a) };
                    self.selected_paths.clear();
                    for &i in &visible[lo..=hi] {
                        self.selected_paths.insert(self.results[i].path.clone());
                    }
                    self.selected_path = Some(p.clone());
                    self.select_anchor = Some(anchor);
                    self.status = format!("已选中 {} 条（Shift 区间）", self.selected_paths.len());
                }
            }
            if let Some(path) = opened_path {
                // 鼠标点击打开也要计入 Frecency（键盘 Enter 已在上面单独记录）
                self.list_nav = false;
                self.record_open(&path);
            }
            if let Some(path) = pin_toggle {
                self.toggle_pin(&path);
            }
            if copy_selection {
                let text = if self.selected_paths.is_empty() {
                    String::new()
                } else {
                    self.selected_paths_text()
                };
                if !text.is_empty() {
                    ctx.copy_text(text);
                    self.status = format!("已复制 {} 条路径", self.selected_paths.len());
                }
            }
            if export_selection {
                self.export_results();
            }
            // T4.5：右键菜单动作 → 与 Ctrl+K 面板同一条执行路径
            if let Some((action, path)) = row_action {
                self.execute_action(ctx, action, &[path]);
            }
        });

        // T4.5：动作面板（Ctrl+K）
        self.show_action_panel(ctx);

        // 系统集成设置窗口
        self.show_settings_window(ctx);

        // 窗口隐藏后 winit 停止派发重绘，帧循环自然停摆；
        // 热键/托盘通过 Win32 直接显示窗口，可见后帧循环自动恢复。
    }
}

// ---------- T4.2/T4.3：预览抽屉与 Frecency ----------

impl App {
    /// 预览抽屉开关（Space / 结果区工具栏按钮）。打开时给当前选中项安排一次防抖读取。
    fn toggle_preview(&mut self) {
        if self.preview.open {
            self.preview.close();
            self.status = "已关闭预览".to_string();
            return;
        }
        self.preview.open = true;
        self.preview.ensure_worker();
        let Some(path) = self.selected_path.clone() else {
            return;
        };
        self.preview.last_target = Some(path.clone());
        if self.preview.data.as_ref().map(|d| d.path.as_str()) != Some(path.as_str()) {
            self.preview.data = None;
            self.preview.texture = None;
            self.preview.requested = None;
            self.preview.error = None;
            self.preview.loading = true;
            self.preview.due = Some((path, Instant::now()));
        }
    }

    /// 预览的一帧：收后台结果（try_recv）+ 选中变化防抖 + 到点发请求。全程不阻塞 UI。
    fn preview_tick(&mut self, ctx: &egui::Context) {
        if !self.preview.open {
            return;
        }
        self.preview.ensure_worker();

        // 1) 收结果：先在局部拿 worker，避免与 self.preview 其它字段的借用打架
        let mut got = None;
        if let Some(mut worker) = self.preview.worker.take() {
            got = worker.try_recv();
            self.preview.worker = Some(worker);
        }
        if let Some(data) = got {
            if self.selected_path.as_deref() == Some(data.path.as_str()) {
                self.preview.loading = false;
                self.preview.error = match &data.kind {
                    preview::PreviewKind::Error { message } => Some(message.clone()),
                    _ => None,
                };
                self.preview.texture = None;
                if let preview::PreviewKind::Png { rgba, width, height } = &data.kind {
                    let expected = (*width as usize) * (*height as usize) * 4;
                    if *width > 0 && *height > 0 && rgba.len() == expected {
                        self.preview.texture_seq += 1;
                        let name = format!(
                            "preview-thumb-{}-{}",
                            std::process::id(),
                            self.preview.texture_seq
                        );
                        let image = egui::ColorImage::from_rgba_unmultiplied(
                            [*width as usize, *height as usize],
                            rgba,
                        );
                        self.preview.texture = Some(ctx.load_texture(
                            name,
                            image,
                            egui::TextureOptions::LINEAR,
                        ));
                    }
                }
                self.preview.data = Some(data);
            }
        }

        // 2) 选中变化：清掉旧内容并进入 120 ms 防抖
        if self.selected_path != self.preview.last_target {
            self.preview.last_target = self.selected_path.clone();
            self.preview.data = None;
            self.preview.texture = None;
            self.preview.requested = None;
            self.preview.error = None;
            self.preview.loading = self.selected_path.is_some();
            self.preview.due = self.selected_path.clone().map(|p| (p, Instant::now()));
        }

        // 3) 防抖到点：发请求（同一路径不重复读）
        if let Some((path, since)) = self.preview.due.clone() {
            if since.elapsed() >= PREVIEW_DEBOUNCE {
                self.preview.due = None;
                if self.preview.requested.as_deref() != Some(path.as_str()) {
                    self.preview.requested = Some(path.clone());
                    self.preview.loading = true;
                    if let Some(mut worker) = self.preview.worker.take() {
                        worker.request(&path);
                        self.preview.worker = Some(worker);
                    }
                }
            } else {
                ctx.request_repaint_after(PREVIEW_DEBOUNCE - since.elapsed());
            }
        }

        // 4) 结果还在路上：低频唤醒（仅加载期，最多几帧），保证后台读完尽快上屏
        if self.preview.loading && self.preview.due.is_none() {
            ctx.request_repaint_after(Duration::from_millis(16));
        }
    }

    /// 右侧预览面板（宽 320–420 px，可拖拽；左上角 ✕ 关闭）。
    fn show_preview_panel(&mut self, ctx: &egui::Context) {
        let mut close = false;
        let width = self.preview.width;
        let resp = egui::SidePanel::right("preview_drawer")
            .resizable(true)
            .default_width(width)
            .width_range(320.0..=420.0)
            .show(ctx, |ui| {
                ui.add_space(4.0);
                ui.horizontal(|ui| {
                    ui.label(RichText::new("👁 快速预览").strong());
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if ui
                            .small_button("✕")
                            .on_hover_text("Esc 关闭预览（不会关窗）")
                            .clicked()
                        {
                            close = true;
                        }
                    });
                });
                ui.separator();
                self.preview_content_ui(ui);
            });
        self.preview.width = resp.response.rect.width();
        if close {
            self.preview.close();
            self.status = "已关闭预览".to_string();
        }
    }

    fn preview_content_ui(&mut self, ui: &mut egui::Ui) {
        let Some(data) = self.preview.data.as_ref() else {
            if let Some(err) = &self.preview.error {
                ui.label(
                    RichText::new(format!("预览失败：{err}"))
                        .color(Color32::from_rgb(255, 130, 130)),
                );
            } else if self.preview.loading {
                ui.horizontal(|ui| {
                    ui.spinner();
                    ui.label(RichText::new("读取中…（后台线程，不阻塞界面）").color(Color32::GRAY));
                });
            } else if self.selected_path.is_some() {
                ui.label(RichText::new("按 Space 或稍候…").color(Color32::GRAY));
            } else {
                ui.label(RichText::new("在左侧选中一条结果，按 Space 预览").color(Color32::GRAY));
            }
            return;
        };

        let name = data.path.rsplit('/').next().unwrap_or(&data.path).to_string();
        let parent = data
            .path
            .rsplit_once('/')
            .map(|(p, _)| p.to_string())
            .unwrap_or_default();
        ui.label(RichText::new(name).strong());
        if !parent.is_empty() {
            ui.label(RichText::new(parent).color(Color32::DARK_GRAY).small());
        }
        ui.label(
            RichText::new(format!(
                "{} · {}",
                fmt_size(data.size),
                data.modified.map(fmt_time).unwrap_or_else(|| "修改时间未知".to_string())
            ))
            .color(Color32::GRAY)
            .small(),
        );
        ui.add_space(4.0);

        match &data.kind {
            preview::PreviewKind::Text { lines, truncated } => {
                if lines.is_empty() {
                    ui.label(RichText::new("（空文件）").color(Color32::GRAY));
                } else {
                    egui::ScrollArea::vertical()
                        .auto_shrink([false, false])
                        .show(ui, |ui| {
                            for (i, line) in lines.iter().enumerate() {
                                ui.horizontal(|ui| {
                                    ui.label(
                                        RichText::new(format!("{:>4}", i + 1))
                                            .color(Color32::DARK_GRAY)
                                            .monospace()
                                            .small(),
                                    );
                                    ui.add(
                                        egui::Label::new(RichText::new(line.as_str()).monospace())
                                            .wrap(),
                                    );
                                });
                            }
                            if *truncated {
                                ui.add_space(4.0);
                                ui.label(
                                    RichText::new("已截断：仅显示前 60 行 / 前 64 KB")
                                        .color(Color32::from_rgb(255, 180, 60))
                                        .small(),
                                );
                            }
                        });
                }
            }
            preview::PreviewKind::Png { width, height, .. } => {
                if let Some(tex) = self.preview.texture.as_ref() {
                    let max_w = ui.available_width().max(64.0);
                    let scale = (max_w / *width as f32).min(1.0);
                    let size = egui::vec2(*width as f32 * scale, *height as f32 * scale);
                    ui.image((tex.id(), size));
                    ui.label(
                        RichText::new(format!("{width}×{height} px 缩略图（最长边 ≤512）"))
                            .color(Color32::GRAY)
                            .small(),
                    );
                } else {
                    ui.label(RichText::new("图片纹理未就绪").color(Color32::GRAY));
                }
            }
            preview::PreviewKind::Dir { entries } => {
                if entries.is_empty() {
                    ui.label(RichText::new("（空目录）").color(Color32::GRAY));
                } else {
                    for e in entries {
                        ui.horizontal(|ui| {
                            ui.label(if e.is_dir { "📁" } else { "📄" });
                            ui.label(RichText::new(&e.name).small());
                            if !e.is_dir {
                                ui.label(
                                    RichText::new(fmt_size(e.size))
                                        .color(Color32::DARK_GRAY)
                                        .small(),
                                );
                            }
                        });
                    }
                    ui.add_space(4.0);
                    ui.label(
                        RichText::new(format!("仅显示前 {} 项", preview::MAX_DIR_ENTRIES))
                            .color(Color32::GRAY)
                            .small(),
                    );
                }
            }
            preview::PreviewKind::Other { reason } => {
                ui.label(
                    RichText::new("不可预览")
                        .strong()
                        .color(Color32::from_rgb(255, 170, 0)),
                );
                ui.label(RichText::new(reason).small());
                ui.add_space(6.0);
                ui.label(
                    RichText::new(format!("大小：{}", fmt_size(data.size)))
                        .color(Color32::GRAY)
                        .small(),
                );
                ui.label(
                    RichText::new(format!(
                        "修改时间：{}",
                        data.modified.map(fmt_time).unwrap_or_else(|| "未知".to_string())
                    ))
                    .color(Color32::GRAY)
                    .small(),
                );
                ui.label(RichText::new(&data.path).color(Color32::DARK_GRAY).small());
            }
            preview::PreviewKind::Error { message } => {
                ui.label(
                    RichText::new(format!("预览失败：{message}"))
                        .color(Color32::from_rgb(255, 130, 130))
                        .strong(),
                );
                ui.label(RichText::new(&data.path).color(Color32::DARK_GRAY).small());
            }
        }
    }

    // ---------- T4.3 Frecency ----------

    /// Frecency 延迟落盘：打开动作最多 1 秒合并写一次，避免每次打开都写盘。
    fn frecency_tick(&mut self, ctx: &egui::Context) {
        if !self.frecency_dirty || !self.prefs.frecency_enabled {
            return;
        }
        let elapsed = self
            .frecency_save_at
            .map(|t| t.elapsed())
            .unwrap_or(Duration::from_secs(10));
        if elapsed >= Duration::from_millis(1000) {
            self.save_frecency_now();
        } else {
            ctx.request_repaint_after(Duration::from_millis(1000) - elapsed);
        }
    }

    fn save_frecency_now(&mut self) {
        if !self.prefs.frecency_enabled {
            self.frecency_dirty = false;
            self.frecency_save_at = None;
            return;
        }
        if let Some(path) = self.frecency_path.as_deref() {
            // 原子写；失败静默（记录是辅助功能，坏盘/无权限不该打断搜索）
            let _ = self.frecency.save_to(path);
        }
        self.frecency_dirty = false;
        self.frecency_save_at = None;
    }

    /// 记录一次「打开文件」。关闭开关时零读写。
    fn record_open(&mut self, path: &str) {
        if !self.prefs.frecency_enabled || path.is_empty() {
            return;
        }
        if self.frecency.record_open(path, frecency::now_unix()) {
            self.frecency_dirty = true;
            if self.frecency_save_at.is_none() {
                self.frecency_save_at = Some(Instant::now());
            }
        }
    }

    /// 切换置顶（Ctrl+P / 右键菜单）；立即落盘并（常用排序下）重排。
    fn toggle_pin(&mut self, path: &str) {
        if !self.prefs.frecency_enabled {
            self.status = "常用记录已关闭：先在设置里开启才能置顶".to_string();
            return;
        }
        let pinned = self.frecency.toggle_pinned(path, frecency::now_unix());
        self.status = if pinned {
            format!("已置顶（常用排序下恒在最前）：{path}")
        } else {
            format!("已取消置顶：{path}")
        };
        self.save_frecency_now();
        if self.sort == SortKey::Frecency {
            self.sort_results();
        }
    }

    /// 清空常用记录：内存 + 磁盘文件一起删除（隐私入口）。
    fn clear_frecency(&mut self) {
        self.frecency.clear();
        if let Some(path) = self.frecency_path.as_deref() {
            let _ = std::fs::remove_file(path);
        }
        self.frecency_dirty = false;
        self.frecency_save_at = None;
        if self.sort == SortKey::Frecency {
            self.sort_results();
        }
    }
}

impl App {
    // ---------------- T4.5：动作面板执行层 ----------------

    /// 当前动作面板的目标：优先多选集合，其次键盘/点击选中的那条，最后可见首条。
    fn action_targets(&self, visible: &[usize]) -> Vec<String> {
        if !self.selected_paths.is_empty() {
            let picked: Vec<String> = self
                .results
                .iter()
                .filter(|r| self.selected_paths.contains(&r.path))
                .map(|r| r.path.clone())
                .collect();
            if !picked.is_empty() {
                return picked;
            }
        }
        if let Some(path) = self.selected_path.clone() {
            if self.results.iter().any(|r| r.path == path) {
                return vec![path];
            }
        }
        visible
            .first()
            .map(|&i| vec![self.results[i].path.clone()])
            .unwrap_or_default()
    }

    /// 关闭动作面板（Esc / 再次 Ctrl+K / 执行完）。
    fn close_action_panel(&mut self) {
        if self.action_panel.take().is_some() {
            self.status = "已关闭动作面板".to_string();
        }
    }

    /// 面板打开时的键盘：↑↓ 移光标、Enter 执行、Esc/Ctrl+K 关闭。
    /// 这些键一律从 egui 事件队列消费掉，避免同一帧又移动结果列表选中项。
    fn handle_action_panel_keys(&mut self, ctx: &egui::Context) {
        let (up, down, enter, esc, ctrl_k) = ctx.input(|i| {
            (
                i.key_pressed(egui::Key::ArrowUp),
                i.key_pressed(egui::Key::ArrowDown),
                i.key_pressed(egui::Key::Enter),
                i.key_pressed(egui::Key::Escape),
                i.key_pressed(egui::Key::K) && (i.modifiers.ctrl || i.modifiers.command),
            )
        });
        ctx.input_mut(|i| {
            for key in [
                egui::Key::ArrowUp,
                egui::Key::ArrowDown,
                egui::Key::Enter,
                egui::Key::Escape,
            ] {
                i.consume_key(egui::Modifiers::NONE, key);
            }
            i.consume_key(egui::Modifiers::CTRL, egui::Key::K);
        });
        if esc || ctrl_k {
            self.close_action_panel();
            return;
        }
        let n = ResultAction::ALL.len();
        let chosen = {
            let Some(panel) = self.action_panel.as_mut() else {
                return;
            };
            panel.cursor = action_cursor_step(panel.cursor, up, down, n);
            if enter {
                Some(ResultAction::ALL[panel.cursor])
            } else {
                None
            }
        };
        if let Some(action) = chosen {
            let targets = self
                .action_panel
                .as_ref()
                .map(|p| p.targets.clone())
                .unwrap_or_default();
            self.action_panel = None;
            self.execute_action(ctx, action, &targets);
        }
    }

    /// 执行一个结果动作（右键菜单与 Ctrl+K 面板唯一执行路径）。
    /// 任何失败都写 self.status，绝不静默。
    fn execute_action(&mut self, ctx: &egui::Context, action: ResultAction, paths: &[String]) {
        let Some(first) = paths.first().cloned() else {
            self.status = "没有可操作的结果".to_string();
            return;
        };
        match action {
            ResultAction::CopyPath => {
                self.copy_action_text(
                    ctx,
                    paths.join("\n"),
                    format!("已复制 {} 条路径", paths.len()),
                );
            }
            ResultAction::CopyFileName => {
                let text = paths
                    .iter()
                    .map(|p| file_name_of(p))
                    .collect::<Vec<_>>()
                    .join("\n");
                self.copy_action_text(ctx, text, format!("已复制 {} 个文件名", paths.len()));
            }
            ResultAction::CopyMarkdownLink => {
                let text = paths
                    .iter()
                    .map(|p| markdown_link(p))
                    .collect::<Vec<_>>()
                    .join("\n");
                self.copy_action_text(
                    ctx,
                    text,
                    format!("已复制 {} 条 Markdown 链接", paths.len()),
                );
            }
            ResultAction::CopyContent => {
                if paths.len() > 1 {
                    self.status = "复制文件内容一次只能选一个文件".to_string();
                    return;
                }
                match read_text_for_copy(&first, COPY_CONTENT_MAX_BYTES) {
                    Ok(text) => {
                        let bytes = text.len() as u64;
                        self.copy_action_text(
                            ctx,
                            text,
                            format!("已复制文件内容（{}）", fmt_size(bytes)),
                        );
                    }
                    Err(e) => self.status = e,
                }
            }
            ResultAction::Open => {
                let ActionPlan::OpenFile(win) = plan_action(action, &first, false) else {
                    return;
                };
                match open::that(&win) {
                    Ok(()) => {
                        self.record_open(&first);
                        self.status = format!("已打开 {}", file_name_of(&first));
                        if self.prefs.dock_bottom {
                            self.hide_window(ctx);
                        }
                    }
                    Err(e) => self.status = format!("打开失败：{e}"),
                }
            }
            ResultAction::Reveal => match reveal_in_explorer_checked(&first) {
                Ok(()) => {
                    self.status = format!("已在资源管理器中选中 {}", file_name_of(&first));
                }
                Err(e) => self.status = e,
            },
            ResultAction::OpenTerminal => {
                let ActionPlan::Spawn(spec) = plan_action(action, &first, wt_available()) else {
                    return;
                };
                match spec.command().spawn() {
                    Ok(_) => {
                        self.status = format!("已在终端打开 {}", parent_dir_of(&first));
                    }
                    Err(e) => self.status = format!("打开终端失败：{e}"),
                }
            }
        }
    }

    /// 写系统剪贴板并给状态栏反馈；系统剪贴板被占用时退回 egui 剪贴板并说明原因。
    fn copy_action_text(&mut self, ctx: &egui::Context, text: String, ok_status: String) {
        if text.is_empty() {
            self.status = "没有可复制的内容".to_string();
            return;
        }
        match crate::clipboard::set_clipboard_text(&text) {
            Ok(()) => self.status = ok_status,
            Err(e) => {
                ctx.copy_text(text);
                self.status = format!("系统剪贴板被占用，已改用界面剪贴板：{e}");
            }
        }
    }

    // ---------------- T4.7：首启引导条 ----------------

    /// 搜索面板上方的 3 步引导条（非模态、可关闭、不阻塞搜索）。
    fn show_onboarding_banner(&mut self, ctx: &egui::Context) {
        if !self.onboarding.visible {
            return;
        }
        let step = self.onboarding.step;
        // 「索引状态」那一步只取一次 index::stats() 快照（UI 线程不做每帧文件 I/O）
        if step == 1 && self.onboarding_index.is_none() {
            let stats = index::stats();
            self.onboarding_index = Some((stats.entries, stats.load_ms));
        }
        let (entries, load_ms) = self.onboarding_index.unwrap_or((0, 0));
        let hotkey = self.hotkey_label();
        let text = onboarding_step_text(step, &hotkey, entries, load_ms);
        let last = self.onboarding.is_last();
        let mut next = false;
        let mut prev = false;
        let mut finish = false;
        let mut skip = false;
        egui::TopBottomPanel::top("onboarding_banner").show(ctx, |ui| {
            ui.add_space(2.0);
            ui.horizontal_wrapped(|ui| {
                ui.label(
                    RichText::new(format!("新手引导 {}/{}", step + 1, ONBOARDING_STEPS))
                        .strong()
                        .small(),
                );
                ui.separator();
                ui.label(RichText::new(text).small());
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if ui
                        .small_button("跳过")
                        .on_hover_text("不再显示；设置里可重新打开")
                        .clicked()
                    {
                        skip = true;
                    }
                    if last {
                        if ui.button("知道了").clicked() {
                            finish = true;
                        }
                    } else if ui.small_button("下一步 ▶").clicked() {
                        next = true;
                    }
                    if step > 0 && ui.small_button("◀ 上一步").clicked() {
                        prev = true;
                    }
                });
            });
            ui.add_space(2.0);
        });
        if skip {
            self.finish_onboarding("已跳过新手引导（设置里可重新显示）");
        } else if finish {
            self.finish_onboarding("新手引导已完成");
        } else if next {
            self.onboarding.next();
            self.onboarding_index = None;
            self.status = format!(
                "新手引导 {}/{}",
                self.onboarding.step + 1,
                ONBOARDING_STEPS
            );
        } else if prev {
            self.onboarding.prev();
            self.onboarding_index = None;
        }
    }

    /// 引导「完成 / 跳过」：隐藏并持久化版本号（重启不再出现）。
    fn finish_onboarding(&mut self, status: &str) {
        self.onboarding.skip();
        self.prefs.onboarding_version = ONBOARDING_VERSION;
        self.save_prefs();
        self.status = status.to_string();
    }

    // ---------------- T4.5：动作面板 UI ----------------

    fn show_action_panel(&mut self, ctx: &egui::Context) {
        let Some(panel) = self.action_panel.clone() else {
            return;
        };
        let mut chosen: Option<ResultAction> = None;
        let title = if panel.targets.len() == 1 {
            format!("⚡ 动作 · {}", file_name_of(&panel.targets[0]))
        } else {
            format!("⚡ 动作 · 已选 {} 项", panel.targets.len())
        };
        egui::Window::new(title)
            .collapsible(false)
            .resizable(false)
            .anchor(egui::Align2::CENTER_CENTER, egui::vec2(0.0, 0.0))
            .show(ctx, |ui| {
                ui.set_min_width(320.0);
                for (i, action) in ResultAction::ALL.iter().enumerate() {
                    let selected = i == panel.cursor;
                    let label = format!(
                        "{}{}",
                        if selected { "▶ " } else { "   " },
                        action.label()
                    );
                    if ui
                        .selectable_label(selected, label)
                        .on_hover_text(action.hint())
                        .clicked()
                    {
                        chosen = Some(*action);
                    }
                }
                ui.separator();
                ui.label(
                    RichText::new("↑↓ 选择 · Enter 执行 · Esc 关闭 · Ctrl+K 再次打开")
                        .weak()
                        .small(),
                );
            });
        if let Some(action) = chosen {
            self.action_panel = None;
            self.execute_action(ctx, action, &panel.targets);
        }
    }

    fn show_settings_window(&mut self, ctx: &egui::Context) {
        if !self.show_settings {
            return;
        }
        // T1.1q：打开设置面板时从 exclusion.json 读一次当前值填控件（不是每帧 IO）。
        // 进程内真正生效的前缀仍是启动时的 OnceLock 快照：保存后要重启才生效。
        if !self.exclusion_loaded {
            let cfg = crate::searcher::load_exclusion_config();
            self.exclusion_index_temp = cfg.index_temp;
            self.exclusion_extra = cfg.extra.join("; ");
            self.exclusion_loaded = true;
        }
        let hotkey_label = self.hotkey_label();
        // Window::open 持有 bool 的可变借用，需用局部变量中转，避免与内部闭包冲突
        let mut settings_open = self.show_settings;
        egui::Window::new("⚙ 系统集成")
            .open(&mut settings_open)
            .show(ctx, |ui| {
                // T4.6：设置项变多后整页高度超过 600 px 的面板，不滚动的话最底部的
                // 「性能模式」会被裁掉、用户点不到；统一放进竖向滚动区。
                egui::ScrollArea::vertical()
                    .max_height((ctx.screen_rect().height() - 100.0).max(240.0))
                    .show(ui, |ui| {
                ui.label(RichText::new(
                    "把系统底栏（任务栏）搜索替换为 Rust Seek：热键随时呼出，窗口停靠在任务栏上方。")
                    .weak());
                ui.add_space(6.0);

                // 全局热键
                ui.horizontal(|ui| {
                    ui.label("全局热键:");
                    egui::ComboBox::from_id_salt("hotkey_preset")
                        .selected_text(&hotkey_label)
                        .show_ui(ui, |ui| {
                            for (i, (label, _)) in integration::hotkey_presets().iter().enumerate() {
                                ui.selectable_value(&mut self.prefs.hotkey_preset, i, *label);
                            }
                        });
                });
                if let Some(ref err) = self.hotkey_error {
                    ui.label(RichText::new(err).color(Color32::from_rgb(255, 140, 0)).small());
                }
                if self.prefs.hotkey_preset != self.active_hotkey_preset {
                    // 必须先释放旧管理器：GlobalHotKeyManager 的 Drop 才注销热键，
                    // 旧管理器还活着时新管理器注册 Ctrl+Shift+V 会因「被自己占用」失败并降级，
                    // 随后旧管理器被替换 drop，剪切板热键就此整体失效。
                    self.hotkey = None;
                    match integration::setup_hotkey(self.prefs.hotkey_preset, self.bridge.clone()) {
                        Ok(h) => {
                            if let Some(tray) = self.tray.as_ref() {
                                tray.show_item.set_text(format!("显示 / 隐藏 ({})", h.label));
                            }
                            self.hotkey = Some(h);
                            self.hotkey_error = None;
                        }
                        Err(e) => self.hotkey_error = Some(e),
                    }
                    self.active_hotkey_preset = self.prefs.hotkey_preset;
                    self.save_prefs();
                }
                // Win+S 接管状态
                if let Some(hk) = self.hotkey.as_ref() {
                    if hk.win_s_ok {
                        ui.label(RichText::new("✅ Win+S 已接管：按 Win+S（系统搜索热键）直接呼出 Rust Seek")
                            .color(Color32::from_rgb(100, 200, 100)).small());
                    } else {
                        ui.label(RichText::new(
                            "Win+S 暂被系统搜索占用；开机自启后 Rust Seek 抢先注册可能接管成功。当前仍可用上方热键呼出。")
                            .weak().small());
                    }
                }

                ui.separator();

                // 接管 Windows 自带搜索（对应 设置 → 隐私和安全性 → 搜索）
                ui.label(RichText::new("Windows 自带搜索（设置 → 隐私和安全性 → 搜索）").strong().small());
                let mut bing = integration::bing_disabled();
                if ui.checkbox(&mut bing, "禁用开始/搜索框的 Bing 网络结果").changed() {
                    match integration::set_bing_disabled(bing) {
                        Ok(()) => self.status = if bing { "已禁用 Bing 网络结果".into() } else { "已恢复 Bing 网络结果".into() },
                        Err(e) => self.status = format!("设置失败: {e}"),
                    }
                }
                let mut hl = integration::highlights_enabled();
                if ui.checkbox(&mut hl, "关闭「搜索突出显示」").changed() {
                    match integration::set_highlights_enabled(hl) {
                        Ok(()) => self.status = if hl { "已开启搜索突出显示".into() } else { "已关闭搜索突出显示".into() },
                        Err(e) => self.status = format!("设置失败: {e}"),
                    }
                }
                ui.label(RichText::new("改动即刻写入系统；原生搜索框行为可能在重启资源管理器后完全刷新。")
                    .weak().small());

                ui.separator();

                // 开机自启
                if ui.checkbox(&mut self.autostart, "开机自启（后台隐藏运行，不占任务栏）").changed() {
                    let want = self.autostart;
                    match integration::set_autostart(want) {
                        Ok(()) => self.status = if want { "已开启开机自启".into() } else { "已关闭开机自启".into() },
                        // 非管理员建 /RL HIGHEST 任务必被拒绝：给出可执行步骤并复制等价命令
                        Err(e) => self.record_autostart_failure(ctx, &e),
                    }
                    // 成功/失败都以实际机制为准：失败时勾选态回退，不留假的「已勾选」
                    self.refresh_autostart();
                    self.sync_tray_checks();
                }
                // 自启降级说明 + 修复入口（与 hotkey_error 同类的小号橙色文字）
                if self.autostart_mode.degraded() {
                    ui.label(
                        RichText::new("⚠ 当前自启为普通权限：没有管理员权限读不到 NTFS USN 变更日志，增量刷新降级为「目录监听 + 定期全盘巡兜底」（索引更旧、偶尔更慢）。")
                            .color(Color32::from_rgb(255, 140, 0))
                            .small(),
                    );
                    ui.horizontal(|ui| {
                        if ui
                            .small_button("尝试改为管理员计划任务")
                            .on_hover_text("重建「登录时触发 + 最高权限」计划任务并删除 HKCU\\Run 条目；非管理员会失败并给出修复命令")
                            .clicked()
                        {
                            self.fix_autostart(ctx);
                        }
                        if ui
                            .small_button("复制修复命令")
                            .on_hover_text("粘贴到「管理员」cmd 或 PowerShell 执行一次即可")
                            .clicked()
                        {
                            ctx.copy_text(integration::autostart_repair_command());
                            self.status = "修复命令已复制：粘贴到管理员 cmd / PowerShell 执行".to_string();
                        }
                    });
                }
                if let Some(ref err) = self.autostart_error {
                    ui.label(RichText::new(err).color(Color32::from_rgb(255, 140, 0)).small());
                }

                ui.separator();

                // 隐藏任务栏搜索框
                let mut hidden_ui = integration::taskbar_search_hidden();
                if ui.checkbox(&mut hidden_ui, "隐藏 Windows 任务栏搜索框（用 Rust Seek 替代）").changed() {
                    if hidden_ui {
                        self.prefs.searchbox_prev = integration::hide_taskbar_search();
                        self.status = "已隐藏任务栏搜索框；重启资源管理器后生效".into();
                    } else {
                        let prev = self.prefs.searchbox_prev.take().flatten();
                        integration::restore_taskbar_search(prev);
                        self.status = "已恢复任务栏搜索框；重启资源管理器后生效".into();
                    }
                    self.save_prefs();
                    self.sync_tray_checks();
                }
                ui.label(RichText::new(
                    "取消勾选或通过托盘菜单可随时恢复原状（会记录并还原你之前的显示方式）。")
                    .weak().small());
                ui.horizontal(|ui| {
                    if ui.small_button("重启资源管理器（立即生效）").clicked() {
                        if self.explorer_confirm {
                            integration::restart_explorer();
                            self.explorer_confirm = false;
                            self.status = "正在重启资源管理器…".into();
                        } else {
                            self.explorer_confirm = true;
                        }
                    }
                    if self.explorer_confirm {
                        ui.label(RichText::new("再次点击确认：会短暂黑屏并关闭资源管理器窗口")
                            .color(Color32::YELLOW).small());
                        if ui.small_button("取消").clicked() {
                            self.explorer_confirm = false;
                        }
                    }
                });

                ui.separator();

                if ui.checkbox(&mut self.prefs.prune_system,
                    "整机搜索时跳过系统目录（Windows / Program Files / ProgramData / 回收站…）").changed()
                {
                    self.save_prefs();
                    self.status = if self.prefs.prune_system {
                        "已开启：整机搜索将跳过系统目录".into()
                    } else {
                        "已关闭：整机搜索会遍历整个系统盘（明显更慢）".into()
                    };
                }
                ui.label(RichText::new(
                    "只跳过盘符根下的系统目录，项目里的同名文件夹不受影响；仅对「整机」范围生效。")
                    .weak().small());

                ui.separator();

                // T1.1q：默认不搜的目录（exclusion.json；GUI 可见、可改，重启生效）
                ui.label(RichText::new("默认不搜的目录").strong().small());
                // 列出当前进程实际生效的前缀（启动时快照）：改了文件要重启才会变。
                let prefixes = crate::searcher::excluded_prefix_snapshot(false);
                let total = prefixes.len();
                let head: Vec<&str> = prefixes.iter().take(4).map(String::as_str).collect();
                let list_text = if total == 0 {
                    "当前生效：无（临时/缓存目录也会被索引）".to_string()
                } else if total > head.len() {
                    format!("当前生效：{} … 共 {total} 条", head.join("、"))
                } else {
                    format!("当前生效：{}（共 {total} 条）", head.join("、"))
                };
                ui.label(RichText::new(list_text).weak().small());
                ui.checkbox(
                    &mut self.exclusion_index_temp,
                    "索引临时/缓存目录（重启生效）",
                )
                .on_hover_text(
                    "默认不索引 <盘>/cache/{temp,tmp,.temp}；勾选后连这些目录一起索引（持续写入会更慢、更耗电）",
                );
                ui.horizontal(|ui| {
                    ui.label("额外排除路径（分号分隔）:");
                    ui.add(
                        TextEdit::singleline(&mut self.exclusion_extra)
                            .desired_width(320.0)
                            .hint_text("D:/scratch;F:/cache/tmp"),
                    );
                    if ui
                        .button("保存")
                        .on_hover_text("写入 exclusion.json；重启后生效（索引会按新清单重建）")
                        .clicked()
                    {
                        // 逐条校验：**只接受绝对路径**。
                        // 相对路径在别的进程 CWD 下含义不同（静默不生效比报错更糟），所以拒绝保存并
                        // 明确指出是哪几条，避免用户以为「已经排除了」而实际没生效。
                        let raw: Vec<String> = self
                            .exclusion_extra
                            .split(';')
                            .map(|s| s.trim().to_string())
                            .filter(|s| !s.is_empty())
                            .collect();
                        let mut extra: Vec<String> = Vec::with_capacity(raw.len());
                        let mut bad: Vec<String> = Vec::new();
                        for item in &raw {
                            match crate::searcher::normalize_exclusion_prefix(item) {
                                Some(p) => extra.push(p),
                                None => bad.push(item.clone()),
                            }
                        }
                        if !bad.is_empty() {
                            self.status = format!(
                                "未保存：这些不是绝对路径（请写成 D:/xxx 或 /xxx）：{}",
                                bad.join("、")
                            );
                        } else {
                        let cfg = crate::searcher::ExclusionConfig {
                            index_temp: self.exclusion_index_temp,
                            index_user_cache: crate::searcher::load_exclusion_config().index_user_cache,
                            extra,
                        };
                        // 无变化就不写盘：写文件会刷新 mtime，让下次启动白重建一次整盘索引。
                        if crate::searcher::load_exclusion_config() == cfg {
                            self.status =
                                "排除清单没有变化（未写盘，索引不会因此重建）".to_string();
                        } else {
                            self.status = match crate::searcher::save_exclusion_config(&cfg) {
                                Ok(()) => {
                                    "已保存，重启生效（索引会按新清单重建）".to_string()
                                }
                                Err(e) => format!("保存排除清单失败：{e}"),
                            };
                        }
                        }
                    }
                });
                ui.label(RichText::new(
                    "默认排除 <盘>/cache/{temp,tmp,.temp}：这些目录持续被写入，收进索引会拖慢建库、增加耗电。改动写入 exclusion.json，重启后生效（索引会按新清单重建，首次整机搜索可能较慢）；额外路径请填绝对路径（分号分隔）；环境变量 RUST_SEEK_EXCLUDE / RUST_SEEK_INDEX_TEMP=1 仍然优先。")
                    .weak().small());

                ui.separator();

                if ui.checkbox(&mut self.prefs.dock_bottom,
                    "系统式面板（停靠屏幕底部、无边框、不进任务栏，失焦自动收起）").changed()
                {
                    self.save_prefs();
                    let dock = self.prefs.dock_bottom;
                    self.bridge.panel.store(dock, Ordering::Relaxed);
                    let hwnd = self.bridge.hwnd.load(Ordering::Relaxed);
                    if hwnd != 0 {
                        integration::ensure_panel_style(hwnd, dock);
                    }
                }
                ui.separator();

                // T4.3：常用文件记录（Frecency）——默认开、可关闭、可一键清空
                ui.label(RichText::new("常用文件（Frecency）").strong().small());
                let mut frecency_on = self.prefs.frecency_enabled;
                if ui
                    .checkbox(&mut frecency_on, "记录打开过的文件（本地保存，用于「常用」排序）")
                    .changed()
                {
                    self.prefs.frecency_enabled = frecency_on;
                    self.save_prefs();
                    if frecency_on {
                        self.frecency = self
                            .frecency_path
                            .as_deref()
                            .map(frecency::Store::load_from)
                            .unwrap_or_default();
                        self.status = "已开启常用文件记录".into();
                    } else {
                        self.frecency.clear();
                        self.frecency_dirty = false;
                        self.frecency_save_at = None;
                        self.status = "已关闭常用文件记录（不读不写，不再参与排序）".into();
                    }
                    if self.sort == SortKey::Frecency {
                        self.sort_results();
                    }
                }
                ui.horizontal(|ui| {
                    if ui.small_button("清空常用记录").clicked() {
                        self.clear_frecency();
                        self.status = "已清空常用记录（frecency.json 已删除）".into();
                    }
                    ui.label(
                        RichText::new(format!("当前记录 {} 条", self.frecency.len()))
                            .weak()
                            .small(),
                    );
                });
                ui.label(
                    RichText::new("只在本机保存路径 / 打开次数 / 最近打开时间，不上传；关闭后不读不写。")
                        .weak()
                        .small(),
                );

                ui.separator();
                // T4.4：拼音首字母 / 全拼 / 路径段缩写容错（仅文件名 + 纯文本生效）
                ui.label(RichText::new("文件名容错").strong().small());
                let mut fuzzy_on = self.fuzzy_enabled;
                if ui
                    .checkbox(&mut fuzzy_on, "拼音/缩写容错（xmwd → 项目文档、xiangmu、proj/rs）")
                    .on_hover_text(
                        "仅「文件名」+「F 纯文本」模式生效；正则与查询语法（🔤）模式不受影响",
                    )
                    .changed()
                {
                    self.fuzzy_enabled = fuzzy_on;
                    self.prefs.fuzzy_enabled = fuzzy_on;
                    self.save_prefs();
                    self.status = if fuzzy_on {
                        "已开启拼音/缩写容错".to_string()
                    } else {
                        "已关闭拼音/缩写容错（回到字面量匹配）".to_string()
                    };
                }
                ui.label(
                    RichText::new("拼音首字母、全拼、路径段缩写、子序列；关闭后与旧版匹配一致。")
                        .weak()
                        .small(),
                );

                ui.separator();
                // T4.6：三档性能预设（省电优先 / 平衡（自动） / 性能优先）
                ui.label(RichText::new("性能模式").strong().small());
                let current = PerfPreset::from_pref(self.prefs.perf_preset.as_deref());
                let mut selected = current;
                ui.horizontal(|ui| {
                    for preset in [
                        PerfPreset::Powersave,
                        PerfPreset::Balanced,
                        PerfPreset::Performance,
                    ] {
                        if ui
                            .selectable_label(selected == preset, preset.label())
                            .on_hover_text(preset.hint())
                            .clicked()
                        {
                            selected = preset;
                        }
                    }
                });
                if selected != current {
                    // 只改进程内档位；持久化后重启时 App::new 会再调一次 qos::force。
                    self.prefs.perf_preset = selected.as_pref().map(str::to_string);
                    qos::force(selected.forced_level());
                    self.save_prefs();
                    self.status = format!(
                        "已切换性能模式：{}（当前生效：{}）",
                        selected.label(),
                        capsule_level_text(Some(qos::level()))
                    );
                }
                let live_level = qos::level();
                ui.label(
                    RichText::new(format!(
                        "当前生效档位：{}（{}）{}",
                        capsule_level_text(Some(live_level)),
                        live_level.as_str(),
                        if current == PerfPreset::Balanced { " · 自动" } else { " · 手动锁定" }
                    ))
                    .weak()
                    .small(),
                );
                ui.label(
                    RichText::new("只影响后台建库/刷新节奏（线程数、限速、维护间隔），不改变搜索与排序语义；选择重启后保持。")
                        .weak()
                        .small(),
                );

                ui.separator();
                // T4.7：重新显示新手引导（把版本号清 0，关闭设置后引导条重新出现）
                ui.label(RichText::new("新手引导").strong().small());
                if ui
                    .small_button("重新显示新手引导")
                    .on_hover_text("把引导版本号清 0；首次启动的 3 步提示会再次显示")
                    .clicked()
                {
                    self.prefs.onboarding_version = 0;
                    self.onboarding = OnboardingState::for_version(0);
                    self.onboarding_index = None;
                    self.save_prefs();
                    self.status = "已重新开启新手引导（关闭设置后可见）".to_string();
                }
                ui.label(
                    RichText::new(
                        "首次启动的 3 步提示（热键 / 索引状态 / 完成）；跳过或完成后不再出现。",
                    )
                    .weak()
                    .small(),
                );

                ui.add_space(4.0);
                ui.label(RichText::new(
                    "关闭窗口 = 隐藏到托盘；完全退出请用托盘图标右键 → 退出。")
                    .weak().small());
                    });
            });
        self.show_settings = settings_open;
        if !settings_open {
            // 下次打开重新读文件：用户可能在外部改了 exclusion.json
            self.exclusion_loaded = false;
        }
    }
}

// ============================================================================
// T4.5：结果动作面板（Ctrl+K）—— 动作枚举、命令映射、复制内容读取
// ============================================================================
//
// 设计约束（M4-ux.md §2.4 + 任务卡 T4.5）：
// - 右键菜单与动作面板共用 ResultAction 一套枚举 + plan_action 一份映射，
//   新增动作只改枚举，避免两处逻辑分叉；
// - 所有动作失败都要写 self.status（可见提示），不许静默失败；
// - 动作 → 命令参数 / 复制文本 / 内容读取都是纯函数，单测不驱动窗口。

/// 复制文件内容的最大字节数（任务卡：文本文件 ≤ 256 KB）。
const COPY_CONTENT_MAX_BYTES: usize = 256 * 1024;

/// 结果动作（动作面板与右键菜单共用）。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ResultAction {
    Open,
    Reveal,
    CopyPath,
    CopyFileName,
    CopyContent,
    OpenTerminal,
    CopyMarkdownLink,
}

impl ResultAction {
    /// 动作面板 / 右键菜单的固定顺序（默认动作「打开」永远在最前）。
    const ALL: [ResultAction; 7] = [
        ResultAction::Open,
        ResultAction::Reveal,
        ResultAction::CopyPath,
        ResultAction::CopyFileName,
        ResultAction::CopyContent,
        ResultAction::OpenTerminal,
        ResultAction::CopyMarkdownLink,
    ];

    /// 菜单/面板文案（同一份，避免两处不一致）。
    fn label(self) -> &'static str {
        match self {
            ResultAction::Open => "▶  打开",
            ResultAction::Reveal => "📂  在文件夹中显示",
            ResultAction::CopyPath => "📋  复制路径",
            ResultAction::CopyFileName => "📋  复制文件名",
            ResultAction::CopyContent => "📋  复制文件内容",
            ResultAction::OpenTerminal => "💻  在终端打开所在目录",
            ResultAction::CopyMarkdownLink => "🔗  复制为 Markdown 链接",
        }
    }

    fn hint(self) -> &'static str {
        match self {
            ResultAction::Open => "Enter / 双击（默认动作）",
            ResultAction::Reveal => "在资源管理器中选中该文件（Ctrl+Enter 亦可）",
            ResultAction::CopyPath => "复制完整路径（多选按行）",
            ResultAction::CopyFileName => "只复制文件名，不含目录",
            ResultAction::CopyContent => "复制文本文件内容（≤ 256 KB；二进制拒绝并提示）",
            ResultAction::OpenTerminal => {
                "在该文件所在目录打开 Windows Terminal；没有 wt.exe 时回退 PowerShell"
            }
            ResultAction::CopyMarkdownLink => "复制 [文件名](file:///路径) 形式的链接",
        }
    }
}

/// 外部命令（程序 + 参数），单测可直接断言参数而不真的启动进程。
#[derive(Clone, Debug, PartialEq, Eq)]
struct CommandSpec {
    program: String,
    args: Vec<String>,
}

impl CommandSpec {
    fn command(&self) -> std::process::Command {
        let mut cmd = std::process::Command::new(&self.program);
        cmd.args(&self.args);
        cmd
    }
}

/// 动作的纯映射结果（执行层据此复制文本 / 起进程 / 打开文件）。
#[derive(Clone, Debug, PartialEq, Eq)]
enum ActionPlan {
    /// 用系统关联程序打开（Windows 原生路径）
    OpenFile(String),
    /// 启动外部命令（Explorer / 终端）
    Spawn(CommandSpec),
    /// 复制给定文本
    CopyText(String),
    /// 读取文件内容再复制（路径为结果里的原始正斜杠路径）
    CopyContent(String),
}

/// 结果路径（正斜杠）→ Windows 原生反斜杠路径。
fn native_path(path: &str) -> String {
    path.replace('/', "\\")
}

/// 路径里的文件名（无目录部分）。
fn file_name_of(path: &str) -> &str {
    path.rsplit('/').next().unwrap_or(path)
}

/// 路径所在目录（原样正斜杠形态；无目录时返回空串）。
fn parent_dir_of(path: &str) -> &str {
    path.rsplit_once('/').map(|(dir, _)| dir).unwrap_or("")
}

/// 文件 URL：百分号编码。非 ASCII（中文）与空格 / # / ? / ( / ) 等全部编码，
/// 编辑器/浏览器点开都能定位；盘符后的冒号与路径分隔符保留。
fn file_url(path: &str) -> String {
    let mut out = String::with_capacity(path.len() + 8);
    out.push_str("file:///");
    for &b in path.as_bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~' | b'/' | b':' => {
                out.push(b as char);
            }
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

/// Markdown 链接：[文件名](file:///百分号编码后的路径)。
fn markdown_link(path: &str) -> String {
    format!("[{}]({})", file_name_of(path), file_url(path))
}

/// 终端打开：优先 Windows Terminal（wt.exe -d <dir>），不可用回退 PowerShell。
/// wt_available 作为参数注入，单测两个分支都能覆盖。
fn terminal_spec(dir: &str, wt_available: bool) -> CommandSpec {
    // 无目录部分（裸文件名结果）时在进程当前目录打开终端，别传空参数
    let native = if dir.is_empty() {
        ".".to_string()
    } else {
        native_path(dir)
    };
    if wt_available {
        CommandSpec {
            program: "wt.exe".to_string(),
            args: vec!["-d".to_string(), native],
        }
    } else {
        // PowerShell 单引号字符串里 ' 要写成 ''（Windows 文件名允许单引号）
        let literal = native.replace('\'', "''");
        CommandSpec {
            program: "powershell.exe".to_string(),
            args: vec![
                "-NoExit".to_string(),
                "-Command".to_string(),
                format!("Set-Location -LiteralPath '{literal}'"),
            ],
        }
    }
}

/// 动作 → 执行计划。多选时执行层对复制类动作逐项拼接，这里只负责单项映射。
fn plan_action(action: ResultAction, path: &str, wt_available: bool) -> ActionPlan {
    match action {
        ResultAction::Open => ActionPlan::OpenFile(native_path(path)),
        ResultAction::Reveal => ActionPlan::Spawn(CommandSpec {
            program: "explorer.exe".to_string(),
            args: vec!["/select,".to_string(), native_path(path)],
        }),
        ResultAction::CopyPath => ActionPlan::CopyText(path.to_string()),
        ResultAction::CopyFileName => ActionPlan::CopyText(file_name_of(path).to_string()),
        ResultAction::CopyContent => ActionPlan::CopyContent(path.to_string()),
        ResultAction::OpenTerminal => {
            ActionPlan::Spawn(terminal_spec(parent_dir_of(path), wt_available))
        }
        ResultAction::CopyMarkdownLink => ActionPlan::CopyText(markdown_link(path)),
    }
}

/// 系统里是否有 wt.exe（PATH 扫描；WindowsApps 别名目录也在 PATH 里）。
/// 只查 PATH、不启动进程，避免每次动作都等 where.exe。
fn wt_available() -> bool {
    let Some(path) = std::env::var_os("PATH") else {
        return false;
    };
    std::env::split_paths(&path).any(|dir| dir.join("wt.exe").is_file())
}

/// 读文本文件内容（≤ max_bytes）。二进制 / 超限 / 读失败都返回中文原因，
/// 由调用方写进状态栏（不许静默）。
fn read_text_for_copy(path: &str, max_bytes: usize) -> Result<String, String> {
    let native = native_path(path);
    let p = std::path::Path::new(&native);
    let meta = std::fs::metadata(p).map_err(|e| format!("读取失败：{e}"))?;
    if meta.is_dir() {
        return Err("这是文件夹，没有可复制的文本内容".to_string());
    }
    if meta.len() > max_bytes as u64 {
        return Err(format!(
            "文件 {} KB 超过 {} KB 上限，未复制",
            (meta.len() + 1023) / 1024,
            max_bytes / 1024
        ));
    }
    let bytes = std::fs::read(p).map_err(|e| format!("读取失败：{e}"))?;
    decode_text(&bytes)
}

/// 文本解码：带 BOM 的 UTF-16LE 与 UTF-8；含 NUL 的一律当二进制拒绝。
fn decode_text(bytes: &[u8]) -> Result<String, String> {
    if is_utf16_le_bom(bytes) {
        let units: Vec<u16> = bytes[2..]
            .chunks_exact(2)
            .map(|c| u16::from_le_bytes([c[0], c[1]]))
            .collect();
        return String::from_utf16(&units).map_err(|_| "UTF-16 文本损坏，未复制".to_string());
    }
    if bytes.iter().take(8192).any(|&b| b == 0) {
        return Err("二进制文件（含 NUL 字节），未复制".to_string());
    }
    String::from_utf8(bytes.to_vec())
        .map_err(|_| "不是 UTF-8/UTF-16 文本（疑似二进制），未复制".to_string())
}

fn is_utf16_le_bom(bytes: &[u8]) -> bool {
    bytes.len() >= 2 && bytes[0] == 0xFF && bytes[1] == 0xFE
}

/// Ctrl+K 动作面板的打开态：目标路径（多选时多项）+ 键盘光标。
#[derive(Clone, Debug)]
struct ActionPanelState {
    targets: Vec<String>,
    cursor: usize,
}

/// ↑/↓ 在动作列表里循环移动光标（纯函数，便于单测）。
fn action_cursor_step(cursor: usize, up: bool, down: bool, len: usize) -> usize {
    if len == 0 {
        return 0;
    }
    let mut c = cursor.min(len - 1);
    if down {
        c = (c + 1) % len;
    }
    if up {
        c = (c + len - 1) % len;
    }
    c
}

enum RowAction {
    None,
    /// T4.5：执行一个结果动作（右键菜单与动作面板共用同一执行路径）
    Act(ResultAction, String),
    ToggleCollapse(String),
    ToggleExpand(String),
    /// Ctrl+点击：切换多选
    SelectToggle(String),
    /// Shift+点击：从锚点到该行区间选择
    SelectRange(String),
    /// 复制所有选中路径
    CopySelection,
    /// 导出选中结果
    ExportSelection,
    /// 鼠标打开成功（用于记录 Frecency；打开失败不记录）
    Opened(String),
    /// 切换置顶 / 取消置顶（右键菜单）
    TogglePin(String),
}

#[allow(clippy::too_many_arguments)]
fn render_result(
    ui: &mut Ui,
    result: &SearchResult,
    mode: SearchMode,
    is_collapsed: bool,
    shown_matches: usize,
    has_more: bool,
    ctx: &egui::Context,
    is_selected: bool,
    pinned: bool,
) -> RowAction {
    let mut action = RowAction::None;

    // 键盘选中行：先铺底色，控件随后绘制其上
    if is_selected {
        let rect = egui::Rect::from_min_size(
            ui.cursor().min,
            egui::vec2(ui.available_width(), ui.spacing().interact_size.y),
        );
        ui.painter().rect_filled(rect.expand2(egui::vec2(4.0, 2.0)), 3.0, Color32::from_rgb(45, 85, 140));
    }

    // File header row
    ui.horizontal(|ui| {
        // T4.3：置顶徽标（pinned 在「常用」排序下恒排最前）
        if pinned {
            ui.label(RichText::new("📌")).on_hover_text("已置顶（Ctrl+P 取消）");
        }
        if mode == SearchMode::Text {
            let arrow = if is_collapsed { "▶" } else { "▼" };
            if ui.small_button(arrow).clicked() {
                action = RowAction::ToggleCollapse(result.path.clone());
            }
        }

        ui.label(result.icon);

        let link = if mode == SearchMode::Filename {
            let file_name = result.path.rsplit('/').next().unwrap_or(&result.path);
            let parent = result.path.rsplit_once('/').map(|(p, _)| p).unwrap_or("");
            let l = ui.link(RichText::new(file_name).color(Color32::from_rgb(100, 180, 255)).strong());
            if !parent.is_empty() {
                ui.label(RichText::new(parent).color(Color32::DARK_GRAY).small());
            }
            if result.file_size > 0 {
                ui.label(RichText::new(fmt_size(result.file_size)).color(Color32::DARK_GRAY).small());
            }
            if let Some(m) = result.modified {
                ui.label(RichText::new(fmt_time(m)).color(Color32::DARK_GRAY).small());
            }
            l
        } else {
            let l = ui.link(RichText::new(&result.path).color(Color32::from_rgb(100, 180, 255)).strong());
            if !is_collapsed {
                ui.label(RichText::new(format!("({} 处匹配)", result.matches.len())).color(Color32::GRAY).small());
            }
            l
        };

        if link.clicked() {
            // 普通点击打开；Ctrl 点选切换；Shift 点选区间（Everything 式多选）
            let mods = ui.input(|i| i.modifiers);
            if mods.ctrl || mods.command {
                action = RowAction::SelectToggle(result.path.clone());
            } else if mods.shift {
                action = RowAction::SelectRange(result.path.clone());
            } else if open::that(&result.win_path).is_ok() {
                action = RowAction::Opened(result.path.clone());
            }
        }

        // Filename mode: inline highlight
        if mode == SearchMode::Filename {
            if let Some(m) = result.matches.first() {
                ui.add_space(4.0);
                render_highlighted(ui, &m.line, &m.ranges, false);
            }
        }

        link.context_menu(|ui| {
            // T4.5：菜单动作与 Ctrl+K 动作面板共用 ResultAction 枚举 + 同一执行路径，
            // 标签与失败提示不会两处分叉；默认动作仍是「打开」。
            for a in [ResultAction::Open, ResultAction::Reveal] {
                if ui.button(a.label()).on_hover_text(a.hint()).clicked() {
                    action = RowAction::Act(a, result.path.clone());
                    ui.close_menu();
                }
            }
            if ui.button(if pinned { "📌  取消置顶（Ctrl+P）" } else { "📌  置顶（Ctrl+P）" }).clicked() {
                action = RowAction::TogglePin(result.path.clone());
                ui.close_menu();
            }
            ui.separator();
            for a in [
                ResultAction::CopyPath,
                ResultAction::CopyFileName,
                ResultAction::CopyContent,
                ResultAction::OpenTerminal,
                ResultAction::CopyMarkdownLink,
            ] {
                if ui.button(a.label()).on_hover_text(a.hint()).clicked() {
                    action = RowAction::Act(a, result.path.clone());
                    ui.close_menu();
                }
            }
            if ui.button("📋  复制文件夹路径").clicked() {
                let p = result.path.rsplit_once('/').map(|(p,_)| p).unwrap_or("").to_string();
                ctx.copy_text(p); ui.close_menu();
            }
            ui.separator();
            if ui.button("✅  选中 / 取消选中（Ctrl+点击）").clicked() {
                action = RowAction::SelectToggle(result.path.clone());
                ui.close_menu();
            }
            if ui.button("📋  复制选中路径").clicked() {
                action = RowAction::CopySelection;
                ui.close_menu();
            }
            if ui.button("📤  导出选中结果…").clicked() {
                action = RowAction::ExportSelection;
                ui.close_menu();
            }
        });
    });

    // Text mode: match lines with context
    if mode == SearchMode::Text && !is_collapsed {
        let mut last_shown_line: Option<usize> = None;
        for m in result.matches.iter().take(shown_matches) {
            // Context before — skip if already shown as previous match's after
            let before_line_num = m.line_num.saturating_sub(1);
            if let Some(ref before) = m.context_before {
                if last_shown_line != Some(before_line_num) {
                    ui.horizontal(|ui| {
                        ui.label(RichText::new(format!("{:>4}  ", before_line_num)).color(Color32::DARK_GRAY).monospace());
                        ui.label(RichText::new(before.as_str()).color(Color32::DARK_GRAY).monospace());
                    });
                }
            }
            // Match line
            ui.horizontal_wrapped(|ui| {
                ui.spacing_mut().item_spacing.x = 0.0;
                ui.label(RichText::new(format!("{:>4}: ", m.line_num)).color(Color32::from_rgb(100, 200, 100)).monospace());
                render_highlighted(ui, &m.line, &m.ranges, true);
            });
            last_shown_line = Some(m.line_num);
            // Context after
            if let Some(ref after) = m.context_after {
                ui.horizontal(|ui| {
                    ui.label(RichText::new(format!("{:>4}  ", m.line_num + 1)).color(Color32::DARK_GRAY).monospace());
                    ui.label(RichText::new(after.as_str()).color(Color32::DARK_GRAY).monospace());
                });
                last_shown_line = Some(m.line_num + 1);
            }
            ui.add_space(2.0);
        }

        if has_more {
            let remaining = result.matches.len() - shown_matches;
            if ui.small_button(
                RichText::new(format!("  ↓ 显示另外 {} 处匹配", remaining)).color(Color32::GRAY).small()
            ).clicked() {
                action = RowAction::ToggleExpand(result.path.clone());
            }
        }
        ui.add(egui::Separator::default().spacing(6.0));
    }

    action
}

/// 把字节偏移夹到 `s` 的字符边界（向内收）；越界返回 `s.len()`。
fn boundary_at_or_before(s: &str, mut i: usize) -> usize {
    if i >= s.len() {
        return s.len();
    }
    while i > 0 && !s.is_char_boundary(i) {
        i -= 1;
    }
    i
}

fn render_highlighted(ui: &mut egui::Ui, line: &str, ranges: &[(usize, usize)], monospace: bool) {
    use egui::text::{LayoutJob, TextFormat};
    use egui::FontId;

    let mut job = LayoutJob::default();
    let font = if monospace {
        FontId::monospace(14.0)
    } else {
        FontId::proportional(12.0)
    };
    let normal_color = if monospace { Color32::LIGHT_GRAY } else { Color32::GRAY };

    let mut cursor = 0;
    for &(start, end) in ranges {
        // 防御性夹取：区间来自「未截断行」时可能越界或落在 UTF-8/"…" 中间，
        // &line[start..end] 会直接 panic（文本模式 + >512 字符长行实测可复现）。
        let start = boundary_at_or_before(line, start.min(line.len()));
        let end = boundary_at_or_before(line, end.min(line.len()));
        let start = start.max(cursor);
        if end <= cursor {
            continue;
        }
        if start > cursor {
            if let Some(seg) = line.get(cursor..start) {
                job.append(seg, 0.0, TextFormat {
                    font_id: font.clone(),
                    color: normal_color,
                    ..Default::default()
                });
            }
        }
        if start < end {
            if let Some(seg) = line.get(start..end) {
                job.append(seg, 0.0, TextFormat {
                    font_id: font.clone(),
                    color: Color32::BLACK,
                    background: Color32::from_rgb(255, 200, 0),
                    ..Default::default()
                });
            }
        }
        cursor = end;
    }
    if cursor < line.len() {
        if let Some(seg) = line.get(cursor..) {
            job.append(seg, 0.0, TextFormat {
                font_id: font.clone(),
                color: normal_color,
                ..Default::default()
            });
        }
    }
    ui.label(job);
}

fn fmt_size(bytes: u64) -> String {
    if bytes < 1024 { format!("{} B", bytes) }
    else if bytes < 1024 * 1024 { format!("{:.1} KB", bytes as f64 / 1024.0) }
    else { format!("{:.1} MB", bytes as f64 / 1024.0 / 1024.0) }
}

fn fmt_time(t: std::time::SystemTime) -> String {
    let dt: chrono::DateTime<chrono::Local> = t.into();
    dt.format("%Y-%m-%d %H:%M").to_string()
}

/// CSV 字段转义：含逗号 / 引号 / 换行时用双引号包起来，内部引号翻倍。
fn csv_escape(s: &str) -> String {
    if s.contains([',', '"', '\n', '\r']) {
        format!("\"{}\"", s.replace('"', "\"\""))
    } else {
        s.to_string()
    }
}

/// JSON 字符串转义（导出结果用；不引 serde 以免把 Value 生命周期搞复杂）。
fn json_string(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('"');
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => out.push_str(&format!("\\u{:04x}", c as u32)),
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

/// 剪切板条目的相对时间（今天只显示时分，跨天带日期）
fn fmt_time_short(unix: i64) -> String {
    let Some(dt) = chrono::DateTime::from_timestamp(unix, 0) else {
        return String::new();
    };
    let local: chrono::DateTime<chrono::Local> = dt.with_timezone(&chrono::Local);
    let now = chrono::Local::now();
    if local.date_naive() == now.date_naive() {
        local.format("%H:%M").to_string()
    } else {
        local.format("%m-%d %H:%M").to_string()
    }
}

fn explorer_reveal_command(path: &str) -> std::process::Command {
    let native = path.replace('/', "\\");
    let mut cmd = std::process::Command::new("explorer.exe");
    cmd.arg("/select,").arg(native);
    cmd
}

/// 「在文件夹中显示」的可报错版本：失败原因交给调用方写进状态栏（T4.5 要求失败可见）。
fn reveal_in_explorer_checked(path: &str) -> Result<(), String> {
    explorer_reveal_command(path)
        .spawn()
        .map(|_| ())
        .map_err(|e| format!("无法在文件夹中显示 {path}: {e}"))
}

// 说明（T4.5）：Explorer 的解析不是普通 argv 语义：`/select,` 必须单独一项，
// 路径是下一项。合成 `/select,C:\a\b` 一个参数时，进程能启动、甚至返回退出码 1，
// 但目录不会打开。索引结果使用正斜杠，explorer_reveal_command 里归一成原生形式。

#[cfg(test)]
mod explorer_reveal_tests {
    #[test]
    #[ignore]
    fn live_reveal_opens_real_explorer() {
        super::reveal_in_explorer_checked(
            "C:/Users/Administrator/rust-seek/target/release/rust-seek.exe",
        )
        .expect("live reveal");
    }

    #[test]
    fn select_switch_and_native_path_are_separate_arguments() {
        let cmd = super::explorer_reveal_command("D:/a folder/report.md");
        let args: Vec<_> = cmd.get_args().map(|s| s.to_string_lossy().into_owned()).collect();
        assert_eq!(args, ["/select,", r"D:\a folder\report.md"]);
    }

    /// 导出 CSV 的转义：逗号/引号/换行必须被包起来，否则 Excel/脚本解析错列。
    #[test]
    fn csv_escape_quotes_special_fields() {
        assert_eq!(super::csv_escape("a/b/c.txt"), "a/b/c.txt");
        assert_eq!(super::csv_escape("D:/a,b.txt"), "\"D:/a,b.txt\"");
        assert_eq!(super::csv_escape("say \"hi\""), "\"say \"\"hi\"\"\"");
        assert_eq!(super::csv_escape("line\nbreak"), "\"line\nbreak\"");
    }

    /// 导出 JSON 的字符串转义：路径里的反斜杠/引号必须转义成合法 JSON。
    #[test]
    fn json_string_escapes_path_bytes() {
        assert_eq!(super::json_string("D:/a.txt"), "\"D:/a.txt\"");
        assert_eq!(super::json_string(r"D:\a\b"), "\"D:\\\\a\\\\b\"");
        assert_eq!(super::json_string("say \"hi\""), "\"say \\\"hi\\\"\"");
        // 输出必须能被 serde_json 解析回原字符串
        let s = super::json_string("中文 \"x\" \\ y");
        let back: String = serde_json::from_str(&s).expect("合法 JSON");
        assert_eq!(back, "中文 \"x\" \\ y");
    }
}

/// T4.4 容错（拼音/路径缩写）的启用条件与组合 matcher 单测。
///
/// 这些用例直接跑 `FilePlanMatcher` / `hit_to_result`（GUI 搜索线程与索引扫描共用
/// 同一份判定），不需要驱动窗口，覆盖 brief 要求的「关闭开关不生效」「正则模式不启用」。
#[cfg(test)]
mod fuzzy_gate_tests {
    use super::*;
    use crate::index::ItemMatcher;

    fn fuzzy_plan(pattern: &str, match_path: bool) -> super::FilePlan {
        super::FilePlan::Fuzzy {
            re: RegexBuilder::new(&regex::escape(pattern))
                .case_insensitive(true)
                .build()
                .expect("escaped literal regex"),
            match_path,
            pattern: pattern.to_string(),
        }
    }

    #[test]
    fn gate_requires_filename_pure_text_and_switch() {
        assert!(super::fuzzy_active(SearchMode::Filename, true, false, true));
        // 关闭开关：回到字面量匹配
        assert!(!super::fuzzy_active(SearchMode::Filename, true, false, false));
        // 正则模式（F 未勾）：不启用
        assert!(!super::fuzzy_active(SearchMode::Filename, false, false, true));
        // 文本内容模式：不启用
        assert!(!super::fuzzy_active(SearchMode::Text, true, false, true));
        // Everything 语法模式（🔤）：不启用
        assert!(!super::fuzzy_active(SearchMode::Filename, true, true, true));
    }

    #[test]
    fn fuzzy_plan_matches_pinyin_initials_and_full_pinyin() {
        let p = fuzzy_plan("xmwd", false);
        assert!(FilePlanMatcher(&p).matches("项目文档.docx", "F:/a/项目文档.docx"));
        let p = fuzzy_plan("xiangmu", false);
        assert!(FilePlanMatcher(&p).matches("项目文档.docx", "F:/a/项目文档.docx"));
        let p = fuzzy_plan("qqqq", false);
        assert!(!FilePlanMatcher(&p).matches("项目文档.docx", "F:/a/项目文档.docx"));
    }

    #[test]
    fn fuzzy_plan_matches_path_abbrev() {
        let p = fuzzy_plan("proj/rs", true);
        assert!(FilePlanMatcher(&p).matches("rust-seek", "F:/projects/rust-seek"));
        let p = fuzzy_plan("zz/qq", true);
        assert!(!FilePlanMatcher(&p).matches("rust-seek", "F:/projects/rust-seek"));
    }

    #[test]
    fn regex_plan_does_not_enable_fuzzy() {
        // F 未勾（正则模式）时同一个关键词不得命中拼音兜底
        let re = RegexBuilder::new(&regex::escape("xmwd"))
            .case_insensitive(true)
            .build()
            .unwrap();
        let p = super::FilePlan::Regex {
            re,
            match_path: false,
        };
        assert!(!FilePlanMatcher(&p).matches("项目文档.docx", "F:/a/项目文档.docx"));
    }

    #[test]
    fn fuzzy_hit_ranges_empty_but_literal_hit_has_ranges() {
        // 排序阶段靠 ranges 是否为空区分「字面量命中」与「拼音兜底命中」：
        // 字面量必须带区间（行内高亮 + 最高优先级），拼音命中留空。
        let p = fuzzy_plan("xmwd", false);
        let r = super::hit_to_result(&p, std::path::Path::new("F:/a/项目文档.docx"), 0, None)
            .expect("拼音首字母应命中");
        assert!(r.matches[0].ranges.is_empty());
        let p = fuzzy_plan("项目", false);
        let r = super::hit_to_result(&p, std::path::Path::new("F:/a/项目文档.docx"), 0, None)
            .expect("字面量应命中");
        assert!(!r.matches[0].ranges.is_empty());
    }
}

fn push_history(history: &mut Vec<String>, value: String) {
    history.retain(|h| h != &value);
    history.insert(0, value);
    history.truncate(MAX_HISTORY);
}

/// T4.6 状态胶囊 + 三档性能预设的单测。
///
/// 全部不驱动窗口、不读真实用户状态目录：解析函数直接喂字节，读目录的用例只用
/// 进程级临时目录（文件名带 PID），覆盖任务卡要求的四档文案、qos/stats 解析容错、
/// 预设 → 档位映射、prefs 往返。
#[cfg(test)]
mod capsule_preset_tests {
    use super::*;
    use crate::telemetry::Level;

    /// 与 qos::snapshot_json 同形的合法 qos.json（一条切换记录）。
    fn qos_bytes(level: &str, reason: &str) -> Vec<u8> {
        format!(
            concat!(
                "{{\"level\":\"{}\",\"cpu_pct\":3.0,\"mem_avail_pct\":52.0,",
                "\"on_ac_power\":true,\"battery_pct\":null,\"idle_secs\":120,",
                "\"fullscreen\":false,\"quns_state\":null,\"sampled_unix\":1730000000,",
                "\"switches\":[{{\"unix\":1,\"mono_ms\":2,\"from\":\"balanced\",",
                "\"to\":\"{}\",\"reason\":\"{}\",\"cpu_pct\":3.0,",
                "\"mem_avail_pct\":52.0,\"idle_secs\":120,\"fullscreen\":false,",
                "\"quns_state\":null}}]}}"
            ),
            level, level, reason
        )
        .into_bytes()
    }

    /// 与 index::IndexStats::to_json 同形的合法 stats.json。
    fn stats_bytes() -> Vec<u8> {
        br#"{"entries":2920000,"dirs":180000,"cache_bytes":450000000,"built_unix":1730000000,"mode":"writer","delta_len":0,"tombstone_len":0,"last_refresh_us":12345,"last_query_us":900,"last_scanned":42,"full_scans":3,"publish_count":7,"publish_bytes":123456789,"load_ms":880,"delta_segments":4,"delta_bytes":1048576,"delta_degraded":false,"compactions":1}"#
            .to_vec()
    }

    fn capsule_with(level: &str, reason: &str) -> CapsuleData {
        CapsuleData {
            qos: parse_qos_view(&qos_bytes(level, reason)),
            stats: parse_stats_view(&stats_bytes()),
        }
    }

    // --- 胶囊文案映射 ---

    #[test]
    fn capsule_label_maps_all_four_levels() {
        assert_eq!(capsule_label(&capsule_with("turbo", "eager_upgrade_5s")), "292 万文件 · 空闲加速中");
        assert_eq!(capsule_label(&capsule_with("balanced", "force")), "292 万文件 · 常规运行");
        assert_eq!(capsule_label(&capsule_with("eco", "conservative_immediate")), "292 万文件 · 省电模式");
        assert_eq!(capsule_label(&capsule_with("freeze", "freeze_enter")), "292 万文件 · 已让出资源");
    }

    #[test]
    /// 读不到 qos.json 时**不能**再谎称「索引就绪」：要按 stats 里是否真有条目分开说。
    /// （实测审计：完全没有索引时胶囊也显示「索引就绪」，用户会以为建好了。）
    fn capsule_label_is_honest_without_qos_json() {
        let only_stats = CapsuleData {
            qos: None,
            stats: parse_stats_view(&stats_bytes()),
        };
        let with_entries = capsule_label(&only_stats);
        assert!(with_entries.contains("万文件") || with_entries.contains("文件"), "应显示条目数: {with_entries}");
        assert!(with_entries.contains("状态不可读"), "应如实说状态不可读: {with_entries}");
        assert!(!with_entries.contains("索引就绪"), "不得谎称就绪: {with_entries}");
        // 什么都没有：既没有 qos 也没有 stats
        assert_eq!(capsule_label(&CapsuleData::default()), "索引准备中 / 状态不可读");
        // qos.json 存在但 level 不合法：同样按「状态不可读 + 条目数」表述，不显示错误串
        let bad_level = CapsuleData {
            qos: parse_qos_view(br#"{"level":"warp-speed"}"#),
            stats: None,
        };
        assert_eq!(capsule_label(&bad_level), "索引准备中 / 状态不可读");
    }

    // --- qos.json / stats.json 解析容错 ---

    #[test]
    fn qos_view_tolerates_missing_half_and_invalid_json() {
        assert!(parse_qos_view(b"").is_none(), "空文件");
        assert!(parse_qos_view(br#"{"level":"eco""#).is_none(), "半截 JSON");
        assert!(parse_qos_view(b"not json").is_none(), "非法 JSON");
        assert!(parse_qos_view(b"[1,2,3]").is_none(), "不是对象");
        // 合法 JSON：档位与最后一条 reason 都要读到
        let view = parse_qos_view(&qos_bytes("eco", "conservative_immediate")).expect("合法 qos.json");
        assert_eq!(view.level, Some(Level::Eco));
        assert_eq!(view.last_reason.as_deref(), Some("conservative_immediate"));
        // 状态目录不存在：读不到就是空快照，不 panic 不报错
        let missing = std::env::temp_dir().join(format!(
            "rust-seek-capsule-missing-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |d| d.as_nanos())
        ));
        let data = read_capsule_data(&missing);
        assert!(data.qos.is_none() && data.stats.is_none());
    }

    #[test]
    fn stats_view_tolerates_half_and_invalid_json() {
        assert!(parse_stats_view(b"{").is_none(), "半截 JSON");
        assert!(parse_stats_view(b"{} trailing").is_none(), "尾部垃圾");
        assert!(parse_stats_view(b"42").is_none(), "不是对象");
        let view = parse_stats_view(&stats_bytes()).expect("合法 stats.json");
        assert_eq!(view.entries, Some(2_920_000));
        assert_eq!(view.last_refresh_us, Some(12_345));
        assert_eq!(view.delta_segments, Some(4));
        assert_eq!(view.delta_bytes, Some(1_048_576));
        assert_eq!(view.publish_count, Some(7));
    }

    /// 半截文件是真实存在过的形态（进程被强杀时只剩写了一半的临时/半截 JSON），
    /// 要求「只缺那一半」而不是整块胶囊失效。
    #[test]
    fn capsule_reads_half_written_state_files() {
        let dir = std::env::temp_dir().join(format!(
            "rust-seek-capsule-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |d| d.as_nanos())
        ));
        std::fs::create_dir_all(&dir).expect("临时目录");
        std::fs::write(dir.join("qos.json"), qos_bytes("eco", "force")).expect("写 qos.json");
        let full = stats_bytes();
        std::fs::write(dir.join("stats.json"), &full[..full.len() / 2]).expect("写半截 stats.json");
        let data = read_capsule_data(&dir);
        assert_eq!(data.qos.as_ref().and_then(|q| q.level), Some(Level::Eco));
        assert!(data.stats.is_none(), "半截 stats.json 必须静默降级");
        assert_eq!(capsule_label(&data), "省电模式", "缺 stats 只少条目数，档位照常显示");
        let _ = std::fs::remove_dir_all(&dir);
    }

    // --- 测试辅助函数 / tooltip 文案 ---

    #[test]
    fn capsule_reason_and_format_helpers_stay_chinese() {
        assert_eq!(capsule_reason_text(Some("force")), "手动指定档位");
        assert_eq!(capsule_reason_text(Some("freeze_enter")), "检测到全屏/高负载，主动让出资源");
        assert_eq!(capsule_reason_text(None), "自动（暂无切换记录）");
        assert_eq!(format_entries(2_920_000), "292 万文件");
        assert_eq!(format_entries(9_999), "9999 文件");
        assert_eq!(format_bytes(1_048_576), "1.0 MB");
        assert_eq!(format_refresh_us(12_345), "12.3 ms");
        // tooltip 六行：档位 / 原因 / 条目 / 最近刷新 / delta / 发布次数
        let lines = capsule_tooltip_lines(&capsule_with("eco", "freeze_exit"));
        assert_eq!(lines.len(), 6);
        assert!(lines[1].contains("回到前台"));
        assert!(lines[2].contains("292 万文件"));
    }

    // --- 三档性能预设 ---

    #[test]
    fn preset_maps_to_forced_level_and_pref_value() {
        assert_eq!(PerfPreset::from_pref(None), PerfPreset::Balanced);
        assert_eq!(PerfPreset::from_pref(Some("balanced")), PerfPreset::Balanced);
        assert_eq!(PerfPreset::from_pref(Some("  POWERSave ")), PerfPreset::Powersave);
        assert_eq!(PerfPreset::from_pref(Some("eco")), PerfPreset::Powersave);
        assert_eq!(PerfPreset::from_pref(Some("performance")), PerfPreset::Performance);
        assert_eq!(PerfPreset::from_pref(Some("weird-value")), PerfPreset::Balanced);
        assert_eq!(PerfPreset::Balanced.forced_level(), None);
        assert_eq!(PerfPreset::Powersave.forced_level(), Some(Level::Eco));
        assert_eq!(PerfPreset::Performance.forced_level(), Some(Level::Turbo));
        assert_eq!(PerfPreset::Balanced.as_pref(), None);
        assert_eq!(PerfPreset::Powersave.as_pref(), Some("powersave"));
        assert_eq!(PerfPreset::Performance.as_pref(), Some("performance"));
        // as_pref → from_pref 往返稳定
        for preset in [PerfPreset::Balanced, PerfPreset::Powersave, PerfPreset::Performance] {
            assert_eq!(PerfPreset::from_pref(preset.as_pref()), preset);
        }
    }

    #[test]
    fn prefs_roundtrip_keeps_perf_preset() {
        let mut prefs = Prefs::default();
        assert_eq!(prefs.perf_preset, None, "默认必须是自动（平衡）");
        prefs.perf_preset = Some("powersave".to_string());
        let text = serde_json::to_string(&prefs).expect("序列化 prefs");
        assert!(text.contains("\"perf_preset\":\"powersave\""));
        let back: Prefs = serde_json::from_str(&text).expect("反序列化 prefs");
        assert_eq!(back.perf_preset.as_deref(), Some("powersave"));
        assert_eq!(PerfPreset::from_pref(back.perf_preset.as_deref()), PerfPreset::Powersave);
        // 旧版 prefs（没有 perf_preset 字段）必须落到默认 None = 自动
        let legacy: Prefs = serde_json::from_str(
            r#"{"path_history":[],"pattern_history":[],"last_path":""}"#,
        )
        .expect("旧 prefs 兼容");
        assert_eq!(legacy.perf_preset, None);
    }
}

/// T4.5 / T4.7 单测：动作枚举 → 命令参数映射（含 Windows 路径转义）、
/// 复制内容大小上限与二进制拒绝、引导步骤状态机、版本号持久化往返。
///
/// 全部不驱动窗口、不写真实用户目录：需要文件的用例只落进程级临时目录，
/// 引导/版本号用例只用纯状态机与 serde 往返。
#[cfg(test)]
mod action_onboarding_tests {
    use super::*;

    fn forward(p: &std::path::Path) -> String {
        p.to_string_lossy().replace('\\', "/")
    }

    fn temp_file(tag: &str, bytes: &[u8]) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "rust-seek-t45-{}-{}-{}",
            std::process::id(),
            tag,
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |d| d.as_nanos())
        ));
        std::fs::create_dir_all(&dir).expect("临时目录");
        let p = dir.join("sample.txt");
        std::fs::write(&p, bytes).expect("写临时文件");
        p
    }

    // --- T4.5 动作枚举 → 命令参数映射 ---

    #[test]
    fn action_enum_order_starts_with_open_and_labels_unique() {
        assert_eq!(ResultAction::ALL.len(), 7);
        assert_eq!(
            ResultAction::ALL[0],
            ResultAction::Open,
            "默认动作必须是「打开」，Enter/双击语义不变"
        );
        let mut labels: Vec<&str> = ResultAction::ALL.iter().map(|a| a.label()).collect();
        labels.sort_unstable();
        labels.dedup();
        assert_eq!(labels.len(), 7, "动作标签不能重复（面板/菜单共用）");
    }

    #[test]
    fn reveal_maps_to_explorer_select_with_native_path() {
        match plan_action(ResultAction::Reveal, "D:/项目/报告 1.md", false) {
            ActionPlan::Spawn(spec) => {
                assert_eq!(spec.program, "explorer.exe");
                assert_eq!(spec.args, ["/select,", r"D:\项目\报告 1.md"]);
            }
            other => panic!("Reveal 必须是 Spawn，得到 {other:?}"),
        }
    }

    #[test]
    fn open_and_copy_actions_map_to_expected_values() {
        assert_eq!(
            plan_action(ResultAction::Open, "C:/a/b c.txt", false),
            ActionPlan::OpenFile(r"C:\a\b c.txt".to_string())
        );
        assert_eq!(
            plan_action(ResultAction::CopyPath, "C:/a/b c.txt", false),
            ActionPlan::CopyText("C:/a/b c.txt".to_string())
        );
        assert_eq!(
            plan_action(ResultAction::CopyFileName, "C:/a/b c.txt", false),
            ActionPlan::CopyText("b c.txt".to_string())
        );
        assert_eq!(
            plan_action(ResultAction::CopyContent, "D:/a b/x.txt", false),
            ActionPlan::CopyContent("D:/a b/x.txt".to_string())
        );
    }

    #[test]
    fn markdown_link_percent_encodes_spaces_hash_and_chinese() {
        assert_eq!(
            markdown_link("D:/a b/报告 #1(终稿).md"),
            "[报告 #1(终稿).md](file:///D:/a%20b/%E6%8A%A5%E5%91%8A%20%231%28%E7%BB%88%E7%A8%BF%29.md)"
        );
        // 纯 ASCII 路径不被多编码（盘符冒号保留、空格编码）
        assert_eq!(markdown_link("C:/x/y.txt"), "[y.txt](file:///C:/x/y.txt)");
    }

    #[test]
    fn terminal_prefers_wt_and_falls_back_to_powershell() {
        assert_eq!(
            terminal_spec("D:/a b", true),
            CommandSpec {
                program: "wt.exe".to_string(),
                args: vec!["-d".to_string(), r"D:\a b".to_string()],
            }
        );
        assert_eq!(
            terminal_spec("D:/a b", false),
            CommandSpec {
                program: "powershell.exe".to_string(),
                args: vec![
                    "-NoExit".to_string(),
                    "-Command".to_string(),
                    r"Set-Location -LiteralPath 'D:\a b'".to_string(),
                ],
            }
        );
    }

    #[test]
    fn terminal_fallback_escapes_single_quote_in_path() {
        let spec = terminal_spec("D:/it's", false);
        assert_eq!(spec.args[2], r"Set-Location -LiteralPath 'D:\it''s'");
    }

    #[test]
    fn terminal_action_opens_parent_directory() {
        match plan_action(ResultAction::OpenTerminal, "D:/a b/c.txt", true) {
            ActionPlan::Spawn(spec) => {
                assert_eq!(spec.program, "wt.exe");
                assert_eq!(spec.args, ["-d", r"D:\a b"]);
            }
            other => panic!("OpenTerminal 必须是 Spawn，得到 {other:?}"),
        }
        // 裸文件名（无目录部分）回退到当前目录，别传空参数
        match plan_action(ResultAction::OpenTerminal, "c.txt", true) {
            ActionPlan::Spawn(spec) => assert_eq!(spec.args, ["-d", "."]),
            other => panic!("OpenTerminal 必须是 Spawn，得到 {other:?}"),
        }
    }

    // --- T4.5 复制文件内容：大小上限 / 二进制拒绝 / 编码 ---

    #[test]
    fn copy_content_reads_utf8_and_utf16_bom_text() {
        let p = temp_file("utf8", "hello 世界\n".as_bytes());
        assert_eq!(
            read_text_for_copy(&forward(&p), COPY_CONTENT_MAX_BYTES).expect("UTF-8 文本"),
            "hello 世界\n"
        );
        let mut utf16 = vec![0xFF, 0xFE];
        for unit in "hi".encode_utf16() {
            utf16.extend_from_slice(&unit.to_le_bytes());
        }
        let p2 = temp_file("utf16", &utf16);
        assert_eq!(
            read_text_for_copy(&forward(&p2), COPY_CONTENT_MAX_BYTES).expect("UTF-16LE 文本"),
            "hi"
        );
    }

    #[test]
    fn copy_content_rejects_binary_with_visible_reason() {
        // 含 NUL（如 PE/压缩包）→ 明确提示二进制
        let p = temp_file("bin", &[0x50, 0x4B, 0x00, 0x01, 0x02]);
        let err = read_text_for_copy(&forward(&p), COPY_CONTENT_MAX_BYTES).unwrap_err();
        assert!(err.contains("二进制"), "二进制必须拒绝并说明原因，得到：{err}");
        // 非法 UTF-8（无 NUL）也不能静默复制乱码
        let p2 = temp_file("latin", &[0xC3, 0x28, 0xA0]);
        let err2 = read_text_for_copy(&forward(&p2), COPY_CONTENT_MAX_BYTES).unwrap_err();
        assert!(err2.contains("文本"), "{err2}");
    }

    #[test]
    fn copy_content_rejects_oversize_before_reading() {
        let big = vec![b'a'; 300 * 1024];
        let p = temp_file("big", &big);
        let err = read_text_for_copy(&forward(&p), COPY_CONTENT_MAX_BYTES).unwrap_err();
        assert!(err.contains("256 KB"), "超限要说清上限，得到：{err}");
        // 上限之下照常可复制
        let p2 = temp_file("small", &vec![b'b'; 1024]);
        assert!(read_text_for_copy(&forward(&p2), COPY_CONTENT_MAX_BYTES).is_ok());
    }


    // --- T4.5 动作面板键盘光标 ---

    #[test]
    fn action_cursor_wraps_in_both_directions() {
        let n = ResultAction::ALL.len();
        assert_eq!(action_cursor_step(0, false, true, n), 1, "↓ 前进一项");
        assert_eq!(action_cursor_step(n - 1, false, true, n), 0, "↓ 到底回绕到首项");
        assert_eq!(action_cursor_step(0, true, false, n), n - 1, "↑ 从首项回绕到末项");
        assert_eq!(action_cursor_step(2, true, false, n), 1);
        assert_eq!(action_cursor_step(1, false, false, n), 1, "没按方向键不动");
        assert_eq!(action_cursor_step(9, false, false, n), n - 1, "越界光标夹回末项");
        assert_eq!(action_cursor_step(3, false, false, 0), 0, "空列表不出 panic");
        // 默认动作仍是「打开」：光标初始 0 时 Enter = 打开，不改变既有语义
        assert_eq!(ResultAction::ALL[0], ResultAction::Open);
    }

    // --- T4.7 引导状态机与文案 ---

    #[test]
    fn onboarding_state_machine_walks_three_steps() {
        let mut s = OnboardingState::for_version(0);
        assert!(s.visible);
        assert_eq!(s.step, 0);
        assert!(s.next());
        assert_eq!(s.step, 1);
        assert!(s.next());
        assert_eq!(s.step, 2);
        assert!(s.is_last());
        assert!(!s.next(), "最后一步显示「知道了」，不能再前进");
        assert_eq!(s.step, 2);
        s.prev();
        assert_eq!(s.step, 1);
        s.skip();
        assert!(!s.visible, "跳过/完成后本进程不再显示");
    }

    #[test]
    fn onboarding_version_gates_visibility() {
        assert!(OnboardingState::for_version(0).visible, "0 = 首启显示");
        assert!(!OnboardingState::for_version(ONBOARDING_VERSION).visible);
        assert!(!OnboardingState::for_version(ONBOARDING_VERSION + 1).visible);
        // 「重新显示新手引导」= 版本号清 0
        assert!(OnboardingState::for_version(0).visible);
    }

    #[test]
    fn onboarding_text_uses_real_hotkey_and_index_numbers() {
        let t0 = onboarding_step_text(0, "Ctrl+Alt+S", 0, 0);
        assert!(t0.contains("Ctrl+Alt+S"), "必须显示 prefs 里的实际热键：{t0}");
        let t1_preparing = onboarding_step_text(1, "Ctrl+Alt+S", 0, 0);
        assert!(t1_preparing.contains("索引准备中"), "{t1_preparing}");
        assert!(!t1_preparing.contains("0 个文件"), "没建好时不显示误导性的 0：{t1_preparing}");
        let t1_ready = onboarding_step_text(1, "Ctrl+Alt+S", 1_234_567, 880);
        assert!(t1_ready.contains("1234567"), "{t1_ready}");
        assert!(t1_ready.contains("880"), "必须带 load_ms：{t1_ready}");
        let t2 = onboarding_step_text(2, "Ctrl+Alt+S", 0, 0);
        assert!(t2.contains("Ctrl+K"), "{t2}");
    }

    #[test]
    fn prefs_roundtrip_keeps_onboarding_version() {
        let mut prefs = Prefs::default();
        assert_eq!(prefs.onboarding_version, 0, "默认未完成 → 首启显示引导");
        prefs.onboarding_version = ONBOARDING_VERSION;
        let text = serde_json::to_string(&prefs).expect("序列化 prefs");
        assert!(text.contains("\"onboarding_version\":1"), "{text}");
        let back: Prefs = serde_json::from_str(&text).expect("反序列化 prefs");
        assert_eq!(back.onboarding_version, ONBOARDING_VERSION);
        assert!(!OnboardingState::for_version(back.onboarding_version).visible);
        // 旧版 prefs（没有该字段）落到 0 = 会显示引导
        let legacy: Prefs = serde_json::from_str(
            r#"{"path_history":[],"pattern_history":[],"last_path":""}"#,
        )
        .expect("旧 prefs 兼容");
        assert_eq!(legacy.onboarding_version, 0);
        assert!(OnboardingState::for_version(legacy.onboarding_version).visible);
    }
}


