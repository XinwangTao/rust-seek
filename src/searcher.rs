use anyhow::Result;
use encoding_rs::{GBK, UTF_16BE, UTF_16LE, WINDOWS_1252};
use memmap2::Mmap;
use regex::Regex;
use std::fs::File;
use std::path::Path;
use std::sync::Arc;

pub struct Match {
    pub line_num: usize,
    pub line: String,
    pub ranges: Vec<(usize, usize)>,
    pub context_before: Option<Arc<String>>,
    pub context_after: Option<Arc<String>>,
}

pub struct SearchResult {
    pub path: String,
    pub win_path: String,
    pub icon: &'static str,
    pub matches: Vec<Match>,
    pub file_size: u64,
    pub modified: Option<std::time::SystemTime>,
}

#[allow(dead_code)]
pub fn search_filename(path: &Path, pattern: &Regex) -> Option<SearchResult> {
    search_filename_meta(path, pattern, || {
        std::fs::metadata(path).ok().map(|m| (m.len(), m.modified().ok()))
    })
}

/// 大小/修改时间用闭包延迟获取：**只有文件名命中时才去取**。
///
/// 遍历时给每个条目取元数据（walkdir 的 `metadata()` 走 `symlink_metadata`）在整机
/// 250 万条目上就是 250 万次系统调用，而命中通常只有几十个。走 [`crate::fastwalk`]
/// 时枚举本身已经带回大小和时间，闭包直接给出、一次系统调用都不用。
pub fn search_filename_meta<F>(
    path: &Path,
    pattern: &Regex,
    meta: F,
) -> Option<SearchResult>
where
    F: FnOnce() -> Option<(u64, Option<std::time::SystemTime>)>,
{
    search_filename_meta_path(path, pattern, false, meta)
}

/// 同 [`search_filename_meta`]，`match_path=true` 时拿完整路径去匹配。
///
/// 用户经常直接粘贴一个完整路径（`D:/a/b/c.html`）而不是文件名；只比
/// `file_name` 的话这种输入永远 0 命中，看着就是「搜不到」。
pub fn search_filename_meta_path<F>(
    path: &Path,
    pattern: &Regex,
    match_path: bool,
    meta: F,
) -> Option<SearchResult>
where
    F: FnOnce() -> Option<(u64, Option<std::time::SystemTime>)>,
{
    let (display_path, win_path) = make_paths(path);
    let name = path.file_name()?.to_string_lossy();
    let target = if match_path { display_path.as_str() } else { name.as_ref() };
    let mut ranges = Vec::new();
    for m in pattern.find_iter(target) {
        ranges.push((m.start(), m.end()));
    }
    // 粘贴的是反斜杠路径：正斜杠形式匹配不上时再试原生形式（两者长度一致，偏移可复用）
    if ranges.is_empty() && match_path {
        for m in pattern.find_iter(win_path.as_str()) {
            ranges.push((m.start(), m.end()));
        }
    }
    if ranges.is_empty() {
        return None;
    }
    let icon = file_icon(&display_path);
    let (file_size, modified) = meta().unwrap_or((0, None));
    let line = if match_path { display_path.clone() } else { name.into_owned() };
    Some(SearchResult {
        icon, win_path, path: display_path, file_size, modified,
        matches: vec![Match {
            line_num: 0, line, ranges,
            context_before: None, context_after: None,
        }],
    })
}

/// 用任意命中判定构造搜索结果（Everything 风格语法查询的遍历路径用）。
///
/// `hit(name, display_path)` 返回是否命中；命中区间留空——语法查询是
/// AND/OR/通配符的组合，逐段标黄意义不大，反而不如整行清晰。
pub fn search_filename_with<F, M>(path: &Path, hit: F, meta: M) -> Option<SearchResult>
where
    F: FnOnce(&str, &str) -> bool,
    M: FnOnce() -> Option<(u64, Option<std::time::SystemTime>)>,
{
    let (display_path, win_path) = make_paths(path);
    let name = path.file_name()?.to_string_lossy().into_owned();
    if !hit(&name, &display_path) {
        return None;
    }
    let icon = file_icon(&display_path);
    let (file_size, modified) = meta().unwrap_or((0, None));
    Some(SearchResult {
        icon,
        win_path,
        path: display_path,
        file_size,
        modified,
        matches: vec![Match {
            line_num: 0,
            line: name,
            ranges: Vec::new(),
            context_before: None,
            context_after: None,
        }],
    })
}

/// 搜索模式清洗：粘贴来的文件名常带 BOM / 零宽字符 / 首尾空白，
/// 按字面匹配就永远 0 命中（看着就是「搜不到」）。
/// 返回 `(清洗后的模式, 去掉的字符数)`。
pub fn clean_pattern(s: &str) -> (String, usize) {
    const INVISIBLE: &[char] = &['\u{feff}', '\u{200b}', '\u{200c}', '\u{200d}', '\u{2060}', '\u{00a0}'];
    let mut out = String::with_capacity(s.len());
    let mut removed = 0usize;
    for ch in s.chars() {
        if INVISIBLE.contains(&ch) {
            removed += 1;
        } else {
            out.push(ch);
        }
    }
    let trimmed = out.trim().to_string();
    removed += out.chars().count() - trimmed.chars().count();
    (trimmed, removed)
}

/// 模式里带路径分隔符 ⇒ 用户粘的是路径片段，应按完整路径匹配。
/// 粘的是路径片段时按完整路径匹配。
///
/// 关键：`\` 在正则里是转义符（`\.` `\d` `\w`），不能一见到反斜杠就当路径 ——
/// 否则 `^Cargo\.toml$` 这类锚定文件名的正则会变成对绝对路径匹配，静默 0 命中。
/// 正则模式下只认明确形态（`X:\`、UNC `\\server`）；非正则模式才把任意反斜杠当分隔符。
pub fn looks_like_path(s: &str, is_regex: bool) -> bool {
    if s.contains('/') {
        return true;
    }
    let b = s.as_bytes();
    let drive_abs = b.len() >= 3
        && b[0].is_ascii_alphabetic()
        && b[1] == b':'
        && (b[2] == b'\\' || b[2] == b'/');
    if drive_abs || s.starts_with("\\\\") {
        return true;
    }
    !is_regex && s.contains('\\')
}

const MAX_LINE_LEN: usize = 512;
/// 单个文件最多收集多少条匹配行。`collect_matches` 会为每条匹配挂上下文行，
/// 10MB 全命中日志（几十万行）在 16 个线程上能把内存吃到 GB 级；调用方
/// （MCP `max_matches_per_file` 默认 5、上限 50）远小于这个数，这里只是兜底上限。
const MAX_MATCHES_PER_FILE: usize = 500;
const BINARY_CHECK_LEN: usize = 1024;

pub fn search_file(path: &Path, pattern: &Regex, max_filesize: u64) -> Result<Option<SearchResult>> {
    let metadata = std::fs::metadata(path)?;
    let file_len = metadata.len();
    if file_len == 0 || file_len > max_filesize { return Ok(None); }

    let matches = if file_len < 4096 {
        let bytes = std::fs::read(path)?;
        if is_binary(&bytes, bytes.len().min(BINARY_CHECK_LEN)) { return Ok(None); }
        let s = decode(&bytes);
        collect_matches(&s, pattern)
    } else {
        let file = File::open(path)?;
        let mmap = unsafe { Mmap::map(&file)? };
        if is_binary(&mmap, BINARY_CHECK_LEN) { return Ok(None); }
        let s = decode(&mmap);
        collect_matches(&s, pattern)
    };

    if matches.is_empty() { return Ok(None); }
    let (display_path, win_path) = make_paths(path);
    let icon = file_icon(&display_path);
    let modified = metadata.modified().ok();
    Ok(Some(SearchResult { path: display_path, win_path, icon, matches, file_size: file_len, modified }))
}

/// Compute both display path (forward slash) and win_path (backslash) in one pass
fn make_paths(path: &Path) -> (String, String) {
    let raw = path.to_string_lossy();
    if raw.contains('\\') {
        (raw.replace('\\', "/"), raw.into_owned())
    } else {
        (raw.clone().into_owned(), raw.into_owned())
    }
}

fn is_binary(data: &[u8], check_len: usize) -> bool {
    // 带 BOM 的 UTF-16 文本（PowerShell .ps1、.reg、部分 .ini）高字节恒为 0x00，
    // 按「含 NUL 即二进制」判会整类漏掉，先认 BOM。
    if data.starts_with(&[0xFF, 0xFE]) || data.starts_with(&[0xFE, 0xFF]) {
        return false;
    }
    // 无 BOM 的 UTF-16 同样高字节为 0：PowerShell `>` 重定向、`reg query` /
    // `typeperf` / `wmic` 的输出、部分 .log/.csv 都是这种。只按「含 NUL」判会把
    // 整类文本当成二进制跳过，搜什么都是 0 命中。
    if sniff_utf16(data).is_some() {
        return false;
    }
    data[..data.len().min(check_len)].contains(&0)
}

/// 无 BOM UTF-16 嗅探：返回 `Some(true)` = LE，`Some(false)` = BE，`None` = 不是。
///
/// 判据取前 4KB：UTF-16 的 ASCII 文本里，LE 的**奇数位**几乎全是 0、偶数位基本非 0；
/// BE 相反。要求 90% 以上的零位占比，二进制文件不会误判。
fn sniff_utf16(data: &[u8]) -> Option<bool> {
    let n = data.len().min(4096) & !1;
    if n < 16 {
        return None;
    }
    let pairs = n / 2;
    let mut le_zeros = 0usize; // 奇数位为 0
    let mut le_text = 0usize; // 偶数位非 0
    let mut be_zeros = 0usize; // 偶数位为 0
    let mut be_text = 0usize; // 奇数位非 0
    for i in (0..n).step_by(2) {
        if data[i + 1] == 0 {
            le_zeros += 1;
        }
        if data[i] != 0 {
            le_text += 1;
        }
        if data[i] == 0 {
            be_zeros += 1;
        }
        if data[i + 1] != 0 {
            be_text += 1;
        }
    }
    if le_zeros * 10 >= pairs * 9 && le_text * 2 >= pairs {
        return Some(true);
    }
    if be_zeros * 10 >= pairs * 9 && be_text * 2 >= pairs {
        return Some(false);
    }
    None
}

/// 把一段字节按「BOM → 无 BOM 的 UTF-16 → UTF-8 → GBK → windows-1252」解成文本。
///
/// 公开给预览面板复用：预览原来直接用 `String::from_utf8_lossy`（+ 一个二进制嗅探），
/// 结果 **GBK 中文 txt 和 UTF-16LE 文本都被判成「二进制文件」**，而搜索侧明明能解。
pub fn decode_text(bytes: &[u8]) -> String {
    decode(bytes)
}

/// Detect encoding from a small sample, then decode the full buffer once
fn decode(bytes: &[u8]) -> String {
    if bytes.starts_with(&[0xFF, 0xFE]) {
        let (cow, _, _) = UTF_16LE.decode(bytes);
        return cow.into_owned();
    }
    if bytes.starts_with(&[0xFE, 0xFF]) {
        let (cow, _, _) = UTF_16BE.decode(bytes);
        return cow.into_owned();
    }
    // 无 BOM 的 UTF-16（见 sniff_utf16）：不按 UTF-16 解就会得到一堆替换符
    if let Some(le) = sniff_utf16(bytes) {
        let (cow, _, _) = if le { UTF_16LE.decode(bytes) } else { UTF_16BE.decode(bytes) };
        return cow.into_owned();
    }
    if std::str::from_utf8(bytes).is_ok() {
        // SAFETY: just validated above
        let text = unsafe { std::str::from_utf8_unchecked(bytes) };
        // Windows 记事本 / VS 默认给 UTF-8 文件写 BOM。BOM 留在正文里会让首行
        // 带一个 U+FEFF：`^# 标题` 这类锚定正则永远匹配不到（实测必空）。
        return text.strip_prefix('\u{feff}').unwrap_or(text).to_owned();
    }
    let (cow, _, gbk_had_errors) = GBK.decode(bytes);
    let text = cow.into_owned();
    if !gbk_had_errors && !text.contains('\u{FFFD}') {
        return text;
    }
    // GBK 解不动的字节：cp1252 / Latin-1 单字节文本很常见（旧软件日志、欧洲语言文件）。
    // windows-1252 每个字节都有映射，用它兜底总比留一堆替换符、让非 ASCII 关键词
    // 全部 0 命中好。
    let (west, _, _) = WINDOWS_1252.decode(bytes);
    west.into_owned()
}

fn collect_matches(content: &str, pattern: &Regex) -> Vec<Match> {
    let mut matches = Vec::new();
    // 上一行的**原文**（借自 content，不分配）。只有它真要当 `context_before` 时才
    // 截断成 String —— 原先每行进循环就 `Arc::new(truncate(line))`，一个 20 万行、
    // 零命中的文件会白做 40 万次「String + Arc」分配（实测内容搜索 P50 106 ms 的
    // 大部分开销在这里）。渲染输出逐字节不变：truncate 是纯函数，延迟调用等价。
    let mut prev: Option<&str> = None;
    let mut lines_iter = content.lines().enumerate().peekable();

    while let Some((i, line)) = lines_iter.next() {
        // 兜底上限：避免「全命中」的超大日志把内存吃光（详见 MAX_MATCHES_PER_FILE）
        if matches.len() >= MAX_MATCHES_PER_FILE {
            break;
        }
        if pattern.find(line).is_none() {
            prev = Some(line);
            continue;
        }
        // 长行（压缩后的 js/css、单行 JSON、大日志）照样要匹配：以前整行丢弃，
        // 等于对这些文件静默返回 0 命中。命中区间设上限，避免单行刷出百万条。
        let display = truncate(line);
        // ranges 要按**展示用**的 display 算，不能拿未截断行的偏移：
        // display 被截断并追加了 "…"，长行上命中点可能落在被裁掉的部分或 "…" 中间，
        // GUI 按 &display[start..end] 切片会直接 panic（实测可稳定复现）。
        let mut ranges: Vec<(usize, usize)> = pattern
            .find_iter(&display)
            .take(100)
            .map(|m| (m.start(), m.end()))
            .collect();
        // 命中全落在被截断的部分：夹一个可见区间，别把这条丢弃。
        if ranges.is_empty() {
            if let Some(m) = pattern.find(line) {
                let start = clamp_char_boundary(&display, m.start());
                ranges.push((start, display.len()));
            }
        }
        let context_before = prev.map(|l| Arc::new(truncate(l)));
        let context_after = lines_iter
            .peek()
            .map(|(_, next)| Arc::new(truncate(next)));
        matches.push(Match {
            line_num: i + 1,
            line: display,
            ranges,
            context_before,
            context_after,
        });
        prev = Some(line);
    }
    matches
}

fn truncate(line: &str) -> String {
    if line.len() > MAX_LINE_LEN {
        let end = line.char_indices().nth(MAX_LINE_LEN).map(|(i, _)| i).unwrap_or(line.len());
        line[..end].to_string() + "…"
    } else {
        line.to_string()
    }
}

/// 把字节偏移夹到 `s` 的字符边界（向内收）；越界返回 `s.len()`。
/// 展示行被截断后，未截断行算出来的高亮区间可能落在 UTF-8 / "…" 中间。
fn clamp_char_boundary(s: &str, mut i: usize) -> usize {
    if i >= s.len() {
        return s.len();
    }
    while i > 0 && !s.is_char_boundary(i) {
        i -= 1;
    }
    i
}

// ---------- 目录剪枝 ----------

/// 整机搜索 / 建索引时整棵跳过的目录名（任意层级，不分大小写）。
/// 这些目录里的文件 Agent 基本不会要，却常常占掉整盘一半条目。
pub const SKIP_DIRS: &[&str] = &[
    "$recycle.bin",
    // NTFS 元数据目录：普通权限枚举不了，USN 里还会把被删项挂到这里
    "$extend",
    "system volume information",
    "winsxs",
    "node_modules",
    ".git",
    ".hg",
    ".svn",
    "target",
    "__pycache__",
    ".venv",
    "venv",
    ".tox",
    ".cache",
    ".gradle",
    ".next",
    ".nuxt",
];

/// 整机搜索时整棵跳过的系统目录名（任意层级）：回收站、系统还原、WinSxS。
pub fn is_noise_dir_name(name: &str) -> bool {
    matches!(
        name.to_ascii_lowercase().as_str(),
        "$recycle.bin" | "system volume information" | "winsxs" | "recovery"
    )
}

/// `~/Library` 下高频抖动、几乎不承载用户文件的目录（macOS）。
///
/// 这些目录（缓存/容器/日志/窗口状态）在系统运行时每秒都有写入；把它们收进索引，
/// FSEvents 会持续产生脏目录、索引刷新变成永动机。它们也不是文件搜索的目标，
/// 与 node_modules / WinSxS 同属「噪声」，默认整棵剪掉。
#[cfg(target_os = "macos")]
pub fn path_is_user_library_noise(path: &Path) -> bool {
    let Some(home) = home_dir_cached() else {
        return false;
    };
    let Ok(rest) = path.strip_prefix(home.join("Library")) else {
        return false;
    };
    matches!(
        rest.components()
            .next()
            .and_then(|c| c.as_os_str().to_str()),
        Some("Caches" | "Containers" | "Group Containers" | "Logs" | "Saved Application State")
    )
}

/// `dirs::home_dir()` 可能走 getpwuid；FSEvents 回调里每条事件都调一次太贵。
#[cfg(target_os = "macos")]
fn home_dir_cached() -> Option<&'static std::path::Path> {
    static HOME: std::sync::OnceLock<Option<std::path::PathBuf>> = std::sync::OnceLock::new();
    HOME.get_or_init(dirs::home_dir).as_deref()
}

#[cfg(not(target_os = "macos"))]
pub fn path_is_user_library_noise(_path: &Path) -> bool {
    false
}

// ---------- 路径级「用户缓存」排除（Windows，T1.1s） ----------
//
// 与 SKIP_DIRS 的分工：SKIP_DIRS 是「目录名、任意层级」匹配（排 `.rustup` 就整棵剪掉，
// `.rustup\toolchains` 里的 rust-src 也没了）；这一层按「根 + 相对路径组件」判定，只排
// 持续被写入的缓存子树，保留 `.rustup\toolchains`、`go\pkg\mod` 源码、`%APPDATA%\Code\User`。
//
// 为什么挂在 `path_in_noise_dir*` 而不是另起调用点：journal 入口（index.rs 的
// `dir_key_is_pruned`）与遍历/建库共用这两个判定，挂在这里才能一处改、三处生效。
// 实测的残余成本（2026-12-11：churn 窗口 ~400 事件/秒，CPU +0.11 核）正落在
// 「watcher 事件摄取 + 逐事件剪枝判定」上，入口剪掉是唯一能治本的位置。

/// 用户缓存噪声的三个根。显式传入而不是在判定函数里读 env：
/// 单测用合成根（如 `C:\Users\x`）即可，不依赖本机真实 home / 盘符
/// （与 `compose_prefixes` 的 drives 参数同一取舍）。
#[cfg(windows)]
#[derive(Clone, Debug, Default)]
pub(crate) struct UserCacheRoots {
    pub home: Option<std::path::PathBuf>,
    pub local_app_data: Option<std::path::PathBuf>,
    pub app_data: Option<std::path::PathBuf>,
}

/// 相对 `%USERPROFILE%` 的缓存子树（每段小写，匹配时大小写不敏感）。
#[cfg(windows)]
const HOME_CACHE_RULES: &[&[&str]] = &[
    // rustup 的解包临时目录 / 组件下载缓存；**toolchains 保留**（含 rust-src）
    &[".rustup", "tmp"],
    &[".rustup", "downloads"],
    // Go module 下载缓存；`go\pkg\mod` 下的源码保留
    &["go", "pkg", "mod", "cache"],
    // bun 包缓存；`.bun\install` 其余（bin 等）保留
    &[".bun", "install", "cache"],
    // crate 源码/索引缓存（.cargo\bin 等保留）
    &[".cargo", "registry"],
    // npm 内容寻址缓存
    &[".npm", "_cacache"],
];

/// 相对 `%LOCALAPPDATA%` 的缓存子树。
#[cfg(windows)]
const LOCAL_APP_DATA_CACHE_RULES: &[&[&str]] = &[&["temp"], &["npm-cache"], &["pip", "cache"]];

/// 相对 `%APPDATA%` 的缓存子树：VS Code 的缓存与日志；`Code\User`（设置/键位）保留。
#[cfg(windows)]
const APP_DATA_CACHE_RULES: &[&[&str]] = &[
    &["code", "cache"],
    // 注意是 `CachedData`（Cached+Data，**两个 d**），小写即 `cacheddata`。
    &["code", "cacheddata"],
    &["code", "logs"],
];

/// 两个路径组件是否「Windows 语义相等」：大小写不敏感。
#[cfg(windows)]
fn component_eq_ci(a: &std::path::Component<'_>, b: &std::path::Component<'_>) -> bool {
    match (a, b) {
        (std::path::Component::Prefix(x), std::path::Component::Prefix(y)) => {
            x.as_os_str().eq_ignore_ascii_case(y.as_os_str())
        }
        (std::path::Component::RootDir, std::path::Component::RootDir) => true,
        (std::path::Component::CurDir, std::path::Component::CurDir) => true,
        (std::path::Component::Normal(x), std::path::Component::Normal(y)) => {
            x.eq_ignore_ascii_case(y)
        }
        _ => false,
    }
}

/// 路径若以 `base` 为**组件前缀**（大小写不敏感），返回剩余组件迭代器。
/// `C:\a\TempX` 不会被 `C:\a\Temp` 命中——比较按组件边界，不做字符串前缀。
#[cfg(windows)]
fn strip_prefix_ci<'a>(path: &'a Path, base: &Path) -> Option<std::path::Components<'a>> {
    let mut rest = path.components();
    for want in base.components() {
        let got = rest.next()?;
        if !component_eq_ci(&got, &want) {
            return None;
        }
    }
    Some(rest)
}

/// 剩余路径的前 4 段（规则最长 4 段；`None` = 段数不足或非 UTF-8 ⇒ 保守按不命中）。
#[cfg(windows)]
fn rel_head4(mut rest: std::path::Components<'_>) -> [Option<&str>; 4] {
    let mut head: [Option<&str>; 4] = [None; 4];
    for slot in head.iter_mut() {
        match rest.next() {
            Some(std::path::Component::Normal(s)) => match s.to_str() {
                Some(s) => *slot = Some(s),
                None => break,
            },
            _ => break,
        }
    }
    head
}

/// 相对路径段是否以 `rule` 开头（组件边界；规则必须被完整覆盖，`TempX` 不能命中 `Temp`）。
#[cfg(windows)]
fn rel_starts_with(head: &[Option<&str>; 4], rule: &[&str]) -> bool {
    rule.len() <= head.len()
        && rule
            .iter()
            .zip(head.iter())
            .all(|(want, got)| got.is_some_and(|got| got.eq_ignore_ascii_case(want)))
}

/// 纯逻辑：相对路径段是否命中任一规则。
#[cfg(windows)]
fn rel_matches_rules(head: &[Option<&str>; 4], rules: &[&[&str]]) -> bool {
    rules.iter().any(|rule| rel_starts_with(head, rule))
}

/// 纯逻辑：`path` 是否落在给定三根下的用户缓存噪声子树（大小写不敏感、按组件边界）。
#[cfg(windows)]
pub(crate) fn user_cache_noise_under_roots(path: &Path, roots: &UserCacheRoots) -> bool {
    let under = |base: Option<&Path>, rules: &[&[&str]]| {
        base.and_then(|base| strip_prefix_ci(path, base))
            .is_some_and(|rest| rel_matches_rules(&rel_head4(rest), rules))
    };
    under(roots.home.as_deref(), HOME_CACHE_RULES)
        || under(roots.local_app_data.as_deref(), LOCAL_APP_DATA_CACHE_RULES)
        || under(roots.app_data.as_deref(), APP_DATA_CACHE_RULES)
}

/// 真实用户缓存根（进程内缓存一次：`dirs::home_dir()` 走 OS API，热路径每事件调太贵）。
/// `LOCALAPPDATA` / `APPDATA` 优先读环境变量（与 `state_dir` 同一取舍），缺失时退回 dirs。
#[cfg(all(windows, not(test)))]
fn user_cache_roots() -> &'static UserCacheRoots {
    static ROOTS: std::sync::OnceLock<UserCacheRoots> = std::sync::OnceLock::new();
    ROOTS.get_or_init(|| UserCacheRoots {
        home: dirs::home_dir(),
        local_app_data: std::env::var_os("LOCALAPPDATA")
            .map(std::path::PathBuf::from)
            .or_else(dirs::data_local_dir),
        app_data: std::env::var_os("APPDATA")
            .map(std::path::PathBuf::from)
            .or_else(dirs::config_dir),
    })
}

/// 环境变量 RUST_SEEK_INDEX_USER_CACHE=1：关掉「用户缓存」这一层排除
/// （与 exclusion.json 的 `index_user_cache=true` 等价，同 `RUST_SEEK_INDEX_TEMP` 风格）。
fn env_index_user_cache() -> bool {
    #[cfg(test)]
    {
        // 单测实时读：env 守卫用例要求「设了就立刻生效」，且 OnceLock 缓存首值后
        // 后续用例无法再验证（沿用 index.rs 的 EnvGuard 惯例）。
        std::env::var_os("RUST_SEEK_INDEX_USER_CACHE").is_some_and(|v| v == "1")
    }
    #[cfg(not(test))]
    {
        static CACHED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
        *CACHED.get_or_init(|| {
            std::env::var_os("RUST_SEEK_INDEX_USER_CACHE").is_some_and(|v| v == "1")
        })
    }
}

/// 这一层是否被显式关掉（true = 用户缓存目录也索引；与 `index_temp=true` 同向）。
fn user_cache_layer_disabled() -> bool {
    if env_index_user_cache() {
        return true;
    }
    user_cache_disabled_by_cfg()
}

/// 单测不读真实 exclusion.json（与 `excluded_prefixes` 同一护栏）：配置层恒 false。
#[cfg(test)]
fn user_cache_disabled_by_cfg() -> bool {
    false
}

#[cfg(not(test))]
fn user_cache_disabled_by_cfg() -> bool {
    static CFG: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    // 与排除前缀一样是「进程启动时定格」：改 exclusion.json 需要重启才生效。
    *CFG.get_or_init(|| load_exclusion_config().index_user_cache)
}

/// 路径是否落在「用户缓存噪声」子树（Windows）：
/// `~/.rustup/{tmp,downloads}`、`~/go/pkg/mod/cache`、`~/.bun/install/cache`、
/// `~/.cargo/registry`、`~/.npm/_cacache`、`%LOCALAPPDATA%\Temp`、
/// `%LOCALAPPDATA%\npm-cache`、`%LOCALAPPDATA%\pip\cache`、
/// `%APPDATA%\Code\{Cache,CachedData,logs}`。
///
/// 保留：`.rustup\toolchains`、`go\pkg\mod` 源码、`%APPDATA%\Code\User` 等。
/// 关闭：`RUST_SEEK_INDEX_USER_CACHE=1` 或 exclusion.json 的 `index_user_cache=true`。
#[cfg(windows)]
pub fn path_is_user_cache_noise(path: &Path) -> bool {
    if user_cache_layer_disabled() {
        return false;
    }
    #[cfg(test)]
    {
        // 单测默认关掉这一层（否则 %TEMP% 夹具会被真实 %LOCALAPPDATA%\Temp 剪掉）：
        // 只有显式 set_test_user_cache_roots 才生效。
        TEST_USER_CACHE.with(|c| {
            c.borrow()
                .as_ref()
                .is_some_and(|roots| user_cache_noise_under_roots(path, roots))
        })
    }
    #[cfg(not(test))]
    {
        user_cache_noise_under_roots(path, user_cache_roots())
    }
}

#[cfg(not(windows))]
pub fn path_is_user_cache_noise(_path: &Path) -> bool {
    false
}

#[cfg(all(test, windows))]
thread_local! {
    /// 单测专用：本线程内开启用户缓存层并指定三根（默认 None = 关闭）。
    static TEST_USER_CACHE: std::cell::RefCell<Option<UserCacheRoots>> =
        std::cell::RefCell::new(None);
}

/// 单测专用：guard 存活期间本线程「用户缓存层生效并使用注入的根」。
#[cfg(all(test, windows))]
pub(crate) struct TestUserCacheRootsGuard;

#[cfg(all(test, windows))]
impl Drop for TestUserCacheRootsGuard {
    fn drop(&mut self) {
        TEST_USER_CACHE.with(|c| *c.borrow_mut() = None);
    }
}

/// 单测专用：打开用户缓存层，并用**合成根**判定（不碰本机真实 home）。
#[cfg(all(test, windows))]
pub(crate) fn set_test_user_cache_roots(
    home: &str,
    local_app_data: &str,
    app_data: &str,
) -> TestUserCacheRootsGuard {
    TEST_USER_CACHE.with(|c| {
        *c.borrow_mut() = Some(UserCacheRoots {
            home: Some(std::path::PathBuf::from(home)),
            local_app_data: Some(std::path::PathBuf::from(local_app_data)),
            app_data: Some(std::path::PathBuf::from(app_data)),
        });
    });
    TestUserCacheRootsGuard
}

/// 单测专用：env 守卫用例与注入用例共用一把锁，避免并发跑时互相污染。
#[cfg(all(test, windows))]
pub(crate) fn user_cache_test_lock() -> &'static std::sync::Mutex<()> {
    static LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
    &LOCK
}

// ---------- T1.1q 排除清单：文件化配置（<state_dir>/exclusion.json） ----------
//
// 现场：`F:/cache/temp` 被 remotion/puppeteer 反复重写（9k+ 目录/分钟），索引它会让
// 写者 CPU 长期 3–14%、journal 涨到十几 MB、读者回放变慢，且这些文件从来不是搜索目标。
// 默认只排除「盘根下 cache/temp、cache/tmp、cache/.temp」；用户可在 GUI 设置里关掉默认规则
// （index_temp）或追加任意绝对路径（extra），环境变量仍可覆盖。
//
// 配置从「只能靠环境变量」升级成「文件 + 环境变量」两层：
//   <state_dir>/exclusion.json = {"index_temp": false, "index_user_cache": false, "extra": ["D:/scratch"]}
// index_temp=true 等价于 RUST_SEEK_INDEX_TEMP=1（整体关掉默认规则，临时目录也索引）；
// index_user_cache=true 等价于 RUST_SEEK_INDEX_USER_CACHE=1（关掉「用户缓存子树」那一层，
// 见 path_is_user_cache_noise）；extra 是用户额外排除的绝对路径（前缀语义，含后代）；
// 环境变量 RUST_SEEK_EXCLUDE 仍然生效且优先级最高（追加在最后，不受 index_temp 影响）。
//
// **改了这个文件需要重启进程才生效**：排除前缀在进程内用 OnceLock 缓存（索引建库、
// 索引查询与遍历读同一份），文件只在启动时读一次；index_user_cache 这一位同样
// 在用户缓存层首次判定时 OnceLock 定格。
//
// 重启后索引会按新清单重建：写者每次发布索引缓存（index-v1.bin）时把本进程的
// 排除清单指纹写进缓存同目录的 exclusion-stamp（见 index.rs），下次启动发现指纹
// 不符 ⇒ 旧缓存作废，重新建库/遍历。否则放宽排除（index_temp=true）会持续缺文件、
// 收紧排除会继续搜出旧口径的目录，两者都是「设置看起来没生效」的假象。

/// <state_dir>/exclusion.json 的结构。
///
/// 缺省 / 文件不存在 / JSON 损坏 一律视为 [`ExclusionConfig::default`]
/// （= 默认清单全部生效：index_temp=false、index_user_cache=false、extra 为空）：
/// 配置坏了继续按默认清单排除（最多是搜不到临时文件），绝不能变成整机乱搜。
#[derive(Clone, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct ExclusionConfig {
    /// true = 关掉「盘根 cache/{temp,tmp,.temp}」这条默认排除（= RUST_SEEK_INDEX_TEMP=1）。
    #[serde(default)]
    pub index_temp: bool,
    /// true = 关掉「用户缓存子树」这一层排除（= RUST_SEEK_INDEX_USER_CACHE=1）：
    /// `~/.rustup/{tmp,downloads}`、`~/go/pkg/mod/cache`、`%LOCALAPPDATA%\Temp`、
    /// `~/.cargo/registry` 等。默认 false = 这一层生效（这些目录不索引/不搜索）。
    ///
    /// `#[serde(default)]`：旧 exclusion.json 没有这个键 ⇒ 读成 false（默认口径），
    /// 升级不会因为缺键而报错，也不会把整盘索引白作废一次。
    #[serde(default)]
    pub index_user_cache: bool,
    /// 用户额外排除的绝对路径（/ 分隔、去尾斜杠后做前缀匹配，含后代）。
    #[serde(default)]
    pub extra: Vec<String>,
}
/// 排除清单的状态目录：RUST_SEEK_STATE_DIR > %LOCALAPPDATA%/rust-seek > 系统本地数据目录。
///
/// 与 app.rs 的 prefs.json、main.rs 的 qos.json / stats.json 同一套解析规则：
/// 用户/验收只需要认一个 RUST_SEEK_STATE_DIR 就能整体搬家。
pub fn state_dir() -> Option<std::path::PathBuf> {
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

/// <state_dir>/exclusion.json 的完整路径。
///
/// 隔离验收实例（RUST_SEEK_TEST_ISOLATED=1）与 prefs.json 同约定：绝不读写真实用户配置，
/// 否则「清空配置看默认行为」这种验收会污染用户机器。
pub fn exclusion_config_path() -> Option<std::path::PathBuf> {
    if crate::integration::test_isolated() {
        let dir = std::env::var_os("RUST_SEEK_STATE_DIR")
            .map(std::path::PathBuf::from)
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or_else(|| {
                std::env::temp_dir().join(format!("rust-seek-test-{}", std::process::id()))
            });
        return Some(dir.join("exclusion.json"));
    }
    Some(state_dir()?.join("exclusion.json"))
}

/// 读当前生效的排除配置（文件缺失 / 半截 / 非法 JSON ⇒ 默认值，不报错）。
///
/// 进程启动后只在 excluded_prefixes 初始化时读一次；GUI 设置面板打开时另读一次
/// （读文件值填控件，不是每帧 IO）。
pub fn load_exclusion_config() -> ExclusionConfig {
    exclusion_config_path()
        .map(|p| load_exclusion_config_from(&p))
        .unwrap_or_default()
}

/// 从显式路径读（单测用临时目录，绝不碰真实 %LOCALAPPDATA%）。
pub fn load_exclusion_config_from(path: &Path) -> ExclusionConfig {
    std::fs::read_to_string(path)
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_default()
}

/// 原子写回 exclusion.json（半截 JSON 等于用户配置丢失，与 prefs.json 同处理）。
pub fn save_exclusion_config(cfg: &ExclusionConfig) -> std::io::Result<()> {
    let path = exclusion_config_path()
        .ok_or_else(|| std::io::Error::new(std::io::ErrorKind::NotFound, "找不到状态目录"))?;
    save_exclusion_config_to(&path, cfg)
}

/// 写到显式路径（单测用临时目录；目录不存在会自动建）。
pub fn save_exclusion_config_to(path: &Path, cfg: &ExclusionConfig) -> std::io::Result<()> {
    if let Some(dir) = path.parent() {
        if !dir.as_os_str().is_empty() {
            std::fs::create_dir_all(dir)?;
        }
    }
    let s = serde_json::to_string_pretty(cfg)
        .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;
    let tmp = path.with_extension("json.tmp");
    std::fs::write(&tmp, s)?;
    if let Err(e) = std::fs::rename(&tmp, path) {
        let _ = std::fs::remove_file(&tmp);
        return Err(e);
    }
    Ok(())
}

/// 归一化单条排除前缀：去首尾空白、反斜杠转正斜杠、去尾斜杠；空串返回 None。
///
/// 不做大小写归一（匹配时双方都 lowercase），也**不解析相对路径**——相对路径无法与
/// 绝对搜索路径比较，调用方（GUI / 文档）应要求填绝对路径。
pub fn normalize_exclusion_prefix(raw: &str) -> Option<String> {
    let p = raw.trim().replace('\\', "/");
    let p = p.trim_end_matches('/');
    if p.is_empty() {
        return None;
    }
    // 只接受绝对路径：相对路径（`scratch`、`./tmp`）在不同进程的 CWD 下含义不同，
    // 静默无效比报错更糟 —— GUI 会把它标红并拒绝保存。
    let is_abs = p.len() >= 2 && p.as_bytes()[1] == b':'  // Windows 盘符
        || p.starts_with('/');                            // Unix
    if !is_abs {
        return None;
    }
    Some(p.to_string())
}

/// 纯函数：按「默认规则 → index_temp 关掉默认 → extra → env」的顺序拼出排除前缀。
///
/// - index_temp = true：不生成盘根 cache/{temp,tmp,.temp}（= 临时目录也索引）；
/// - extra：exclusion.json 里的用户额外排除（绝对路径）；
/// - env_extra：RUST_SEEK_EXCLUDE 拆出来的列表，**最后追加**（优先级最高）；
/// - drives：盘符列表（如 ["C:", "F:"]；Unix 为 ["/"]），由调用方传入，
///   因此单测不依赖真实机器盘符 / 真实 %LOCALAPPDATA%。
///
/// 结果按大小写不敏感去重（保留首次出现的写法），保证同一输入永远得到同一列表。
pub fn compose_prefixes(
    index_temp: bool,
    extra: &[String],
    env_extra: &[String],
    drives: &[String],
) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    let mut seen: std::collections::HashSet<String> = std::collections::HashSet::new();
    let mut push = |s: String| {
        if seen.insert(s.to_ascii_lowercase()) {
            out.push(s);
        }
    };
    if !index_temp {
        // 盘根下的 cache/{temp,tmp,.temp}（remotion / puppeteer 这类工具的落点）
        for drive in drives {
            let d = drive.trim_end_matches(|c| c == '/' || c == '\\');
            for name in ["temp", "tmp", ".temp"] {
                push(format!("{d}/cache/{name}"));
            }
        }
    }
    for raw in extra.iter().chain(env_extra.iter()) {
        if let Some(p) = normalize_exclusion_prefix(raw) {
            push(p);
        }
    }
    out
}

/// 环境变量 RUST_SEEK_EXCLUDE（分号分隔的绝对路径）拆成列表；空项丢掉。
fn env_extra_prefixes() -> Vec<String> {
    std::env::var_os("RUST_SEEK_EXCLUDE")
        .and_then(|v| v.into_string().ok())
        .map(|s| {
            s.split(';')
                .map(|p| p.trim().to_string())
                .filter(|p| !p.is_empty())
                .collect()
        })
        .unwrap_or_default()
}

/// 环境变量 RUST_SEEK_INDEX_TEMP=1（与 exclusion.json 的 index_temp 等价）。
fn env_index_temp() -> bool {
    std::env::var_os("RUST_SEEK_INDEX_TEMP").is_some_and(|v| v == "1")
}

/// 当前进程生效的排除清单**语义指纹**（供索引缓存一致性判定）。
///
/// 只把「配置输入」（index_temp / index_user_cache / exclusion.json 的 extra /
/// RUST_SEEK_EXCLUDE）算进去，**不包含盘符列表、也不展开 home 路径**：默认前缀虽然
/// 按盘符生成、用户缓存层按当前 home 展开，但插拔 U 盘 / 换 home 就换指纹会让整盘
/// 索引白重建一次——那是另一类问题，不该由本指纹承担。
pub fn exclusion_fingerprint() -> String {
    exclusion_fingerprint_of(
        &excluded_prefix_snapshot(false),
        user_cache_layer_disabled(),
    )
}

/// 由**生效中的前缀快照**派生指纹（不是重新读配置文件）。
///
/// 为什么必须这样：建库/查询剪枝用的是 `excluded_prefixes()` 的 OnceLock 快照（进程启动时定格）。
/// 如果指纹去实时读 `exclusion.json`，用户在 GUI 保存新配置后（文件已变、进程还在用旧快照），
/// 恰好发生一次 base 发布（compaction / 全盘重建），stamp 就会被写成「新配置」而索引是旧口径；
/// 下次启动 stamp 匹配 ⇒ **新配置静默不生效**（最长可拖到缓存 7 天过期）。
/// 现在 stamp 与剪枝同源：配置一变，进程内快照仍是旧的 ⇒ stamp 仍旧 ⇒ 下次启动必然重建。
///
/// `index_user_cache` 是「用户缓存层是否被关掉」的**语义位**（true = 这一层不生效，
/// 缓存目录也索引），由调用方从进程内生效状态传入（[`user_cache_layer_disabled`]）。
/// 与磁盘/盘符/home 无关：同一口径在不同机器上必须算出同一串指纹。
pub fn exclusion_fingerprint_of(prefixes: &[String], index_user_cache: bool) -> String {
    // 默认规则是「按当前盘符展开」出来的（<盘>/cache/{temp,tmp,.temp}）。
    // **绝不能把它逐条算进指纹**：插一个 U 盘 / `subst` 一个盘符，前缀条数就变，
    // 指纹跟着变 ⇒ 388 MB 整盘索引被白作废、下次启动重建 30 s（实测复现：subst G: 后
    // entries 立刻 253 万 → 0）。默认规则改用一个语义位表示「存在/不存在」。
    // 识别「默认规则」用**形状**，不用当前盘符列表：
    // `<单字母>:/cache/{temp,tmp,.temp}`。这样指纹既不受本机盘符影响，也不依赖
    // 调用时刻的 `local_drives()`（`subst`/插拔 U 盘都不会改它）。
    fn is_default_rule_shape(lower: &str) -> bool {
        let b = lower.as_bytes();
        if b.len() < 8 || b[1] != b':' || !b[0].is_ascii_alphabetic() {
            return false;
        }
        // `lower[..2]` = 「盘符 + 冒号」（如 `c:`）
        ["temp", "tmp", ".temp"].iter().any(|n| {
            lower == format!("{}/cache/{n}", &lower[..2])
        })
    }
    let mut configured: Vec<String> = Vec::new();
    let mut has_default_rule = false;
    for p in prefixes {
        let Some(norm) = normalize_exclusion_prefix(p) else { continue };
        let lower = norm.to_ascii_lowercase();
        let is_default = is_default_rule_shape(&lower);
        if is_default {
            has_default_rule = true;
        } else {
            configured.push(lower);
        }
    }
    configured.sort();
    configured.dedup();
    // has_default_rule=false 等价于「index_temp 生效」：语义必须进指纹，否则
    // 「排除临时目录」与「索引临时目录」两种口径会算出同一个指纹。
    // index_user_cache 同理：用户缓存层开/关必须换指纹，否则旧索引会继续缺/多那批目录。
    // v3 → v4：这一版新增用户缓存层，旧 stamp 一律作废重建（只发生一次）。
    format!(
        "exclusion-v4|index_temp={}|index_user_cache={}|extra={}",
        !has_default_rule,
        index_user_cache,
        configured.join("|")
    )
}

/// 纯函数：归一（空白/反斜杠/尾斜杠/大小写）+ 排序去重后的稳定指纹。
///
/// 同一语义必须永远得到同一串：配置项顺序、大小写、尾斜杠都不算「变了」。
pub fn compose_fingerprint(index_temp: bool, extra: &[String], env_extra: &[String]) -> String {
    fn norm_list(items: &[String]) -> String {
        let mut v: Vec<String> = items
            .iter()
            .filter_map(|s| normalize_exclusion_prefix(s))
            .map(|s| s.to_ascii_lowercase())
            .collect();
        v.sort();
        v.dedup();
        // 0x1f（单元分隔符）避免「a,b」与「a」+「,b」拼接歧义
        v.join("\u{1f}")
    }
    format!(
        "exclusion-v1|index_temp={}|extra={}|env={}",
        index_temp,
        norm_list(extra),
        norm_list(env_extra)
    )
}

/// T1.1q：**持续 churn 的临时/缓存子树默认不索引**（进程级 OnceLock，改配置需重启）。
///
/// 构造顺序见 compose_prefixes：默认规则 → index_temp 关掉默认 → exclusion.json
/// 的 extra → 环境变量 RUST_SEEK_EXCLUDE（最高优先级）。
fn excluded_prefixes() -> &'static Vec<String> {
    static PREFIXES: std::sync::OnceLock<Vec<String>> = std::sync::OnceLock::new();
    PREFIXES.get_or_init(|| {
        // 单测的临时目录就在 %TEMP%（本机 = F:/cache/temp）：测试环境默认不排除，
        // 否则 19 个用临时目录搭夹具的用例全被剪掉。需要验证排除逻辑的用例显式设
        // RUST_SEEK_EXCLUDE/RUST_SEEK_INDEX_TEMP（或走 thread_local 覆盖）。
        // 护栏必须在读 exclusion.json 之前：单测绝不读真实用户配置。
        if cfg!(test) && std::env::var_os("RUST_SEEK_EXCLUDE").is_none() {
            return Vec::new();
        }
        // 单测里显式设了 RUST_SEEK_EXCLUDE 的用例也只测 env 层：不读真实用户配置，保证确定性。
        let cfg = if cfg!(test) {
            ExclusionConfig::default()
        } else {
            load_exclusion_config()
        };
        let index_temp = cfg.index_temp || env_index_temp();
        compose_prefixes(
            index_temp,
            &cfg.extra,
            &env_extra_prefixes(),
            &crate::integration::local_drives(),
        )
    })
}


/// T1.1q：这个路径是否属于「默认不索引」的临时/缓存子树（走遍历时同样剪掉，口径一致）。
pub fn is_excluded_path(path: &Path) -> bool {
    in_excluded_prefix(path)
}

/// 路径是否落在「不索引前缀」里（大小写不敏感的前缀比较；调用方传的是 `/` 分隔路径）。
fn in_excluded_prefix(path: &Path) -> bool {
    let Some(s) = path.to_str() else { return false };
    let lower = s.replace('\\', "/").to_ascii_lowercase();
    // 单测可线程内覆盖前缀：保证 is_excluded_path 与 excluded_prefix_snapshot 同口径可测。
    #[cfg(test)]
    if let Some(v) = test_excluded_snapshot() {
        return path_matches_prefixes(&lower, &v);
    }
    path_matches_prefixes(&lower, excluded_prefixes())
}

/// 纯逻辑：`/` 分隔、小写化的路径是否命中任一前缀（自身或后代，大小写不敏感）。
fn path_matches_prefixes(path_lower: &str, prefixes: &[String]) -> bool {
    prefixes.iter().any(|p| {
        let pl = p.to_ascii_lowercase();
        !pl.is_empty() && (path_lower == pl || path_lower.starts_with(&(pl + "/")))
    })
}

// ---------- T1.1q 排除口径：遍历侧 / 零结果提示 共用 ----------

/// 一次查询内「默认不搜」前缀的快照（遍历回调与零结果提示必须用同一份）。
///
/// include_excluded = true 是显式逃生口：返回空集合 ⇒ 遍历与索引查询都不再套用排除。
/// 其余情况返回当前默认前缀（<盘>/cache/{temp,tmp,.temp} + RUST_SEEK_EXCLUDE）。
///
/// 遍历线程不读全局状态：快照在调用线程取好后按值传进遍历回调，避免中途环境变化
/// 让同一趟遍历前后口径不一。
pub fn excluded_prefix_snapshot(include_excluded: bool) -> Vec<String> {
    if include_excluded {
        return Vec::new();
    }
    #[cfg(test)]
    if let Some(v) = test_excluded_snapshot() {
        return v;
    }
    excluded_prefixes().clone()
}

/// 纯逻辑：路径是否落在给定前缀集合内（/ 分隔、大小写不敏感、整段匹配）。
///
/// 与 is_excluded_path 同口径，但不读全局状态：遍历侧用查询开始时的快照判定。
pub fn path_in_excluded_prefixes(path: &Path, prefixes: &[String]) -> bool {
    let Some(s) = path.to_str() else { return false };
    path_matches_prefixes(&s.replace('\\', "/").to_ascii_lowercase(), prefixes)
}

/// T1.1q 零结果的加性提示：本次查询确实有目录被默认排除时才给（否则 None）。
///
/// 不给提示的三种情况：有命中（不需要解释）、include_excluded=true（用户已显式要搜）、
/// 排除列表为空（RUST_SEEK_INDEX_TEMP=1 或单测环境）。
/// 显式把某个被排除目录当作搜索根时，**该前缀对这一趟搜索失效**。
///
/// 道理与 `relax_for_explicit_roots`（系统目录）一致：用户/Agent 明确指定了
/// `--roots F:/cache/temp/build`，就是想搜这里，不该再被「默认不搜」拦一次
/// （否则会出现「我指定了目录还 0 命中」这种最令人困惑的形态）。
/// 只对「root 落在该前缀内部」生效；root 是前缀的祖先时仍然排除（`F:/cache` 里的 temp 照旧不搜）。
pub fn relax_excluded_for_roots(prefixes: Vec<String>, roots: &[String]) -> Vec<String> {
    if prefixes.is_empty() || roots.is_empty() {
        return prefixes;
    }
    let norm = |s: &str| s.replace('\\', "/").trim_end_matches('/').to_ascii_lowercase();
    let roots_n: Vec<String> = roots.iter().map(|r| norm(r)).collect();
    prefixes
        .into_iter()
        .filter(|p| {
            let pl = norm(p);
            !roots_n
                .iter()
                .any(|r| !r.is_empty() && (r == &pl || r.starts_with(&(pl.clone() + "/"))))
        })
        .collect()
}

/// 零命中提示的「受影响判定」：本次搜索的 roots 与排除前缀有交集时返回前缀条数。
///
/// 早期实现「前缀非空就提示」，导致搜 `F:/projects`（与排除目录毫无关系）也会说
/// 「12 个目录默认不搜」，属于噪音。这里要求 roots 里存在一个与某前缀「相等/祖先/后代」
/// 的路径，才认为这次搜索**可能**被排除影响（[excluded_hint_for_roots] 与 GUI 的
/// [excluded_hint_for_roots_gui] 共用这一份判定，避免两处文案用不同口径）。
pub fn excluded_count_for_roots(prefixes: &[String], roots: &[String]) -> Option<usize> {
    if prefixes.is_empty() || roots.is_empty() {
        return None;
    }
    let affected = roots.iter().any(|r| {
        let rl = r.replace('\\', "/").to_ascii_lowercase();
        let rl = rl.trim_end_matches('/');
        prefixes.iter().any(|p| {
            let pl = p.to_ascii_lowercase();
            rl == pl
                || rl.starts_with(&(pl.to_string() + "/"))
                || pl.starts_with(&(rl.to_string() + "/"))
                || rl.is_empty()
        })
    });
    affected.then_some(prefixes.len())
}

/// 零命中提示（CLI / MCP 文案）：判定见 [excluded_count_for_roots]。
pub fn excluded_hint_for_roots(prefixes: &[String], roots: &[String]) -> Option<String> {
    excluded_count_for_roots(prefixes, roots)?;
    excluded_hint(prefixes)
}

/// 零命中提示（GUI 状态栏短文案）：与 [excluded_hint_for_roots] 同一判定，只是措辞
/// 面向图形界面（指向「设置」，不提 CLI 参数）。
pub fn excluded_hint_for_roots_gui(prefixes: &[String], roots: &[String]) -> Option<String> {
    let n = excluded_count_for_roots(prefixes, roots)?;
    Some(format!("默认排除规则生效 {n} 条（涉及 <盘符>/cache/{{temp,tmp,.temp}} 等目录），可在设置里调整"))
}

pub fn excluded_hint(prefixes: &[String]) -> Option<String> {
    if prefixes.is_empty() {
        return None;
    }
    Some(format!(
        "默认排除规则生效 {} 条（<盘符>/cache/{{temp,tmp,.temp}}，另可在设置里加额外排除）；传 include_excluded=true / --include-excluded，或在设置里调整排除清单，或设 RUST_SEEK_INDEX_TEMP=1 可搜",
        prefixes.len()
    ))
}

#[cfg(test)]
thread_local! {
    /// 单测专用：本线程内把「默认不搜」前缀替换成指定集合。
    ///
    /// 用 thread_local 而不是进程级 env/锁：cargo test 每个用例一个线程，
    /// 这样既不需要 RUST_SEEK_EXCLUDE（它在 OnceLock 里缓存了首值、且会污染并发用例），
    /// 也不会影响同进程其它用例。
    static TEST_EXCLUDED: std::cell::RefCell<Option<Vec<String>>> =
        std::cell::RefCell::new(None);
}

#[cfg(test)]
fn test_excluded_snapshot() -> Option<Vec<String>> {
    TEST_EXCLUDED.with(|c| c.borrow().clone())
}

/// 单测专用：guard 存活期间本线程「排除生效」。
#[cfg(test)]
pub(crate) struct ExcludedPrefixGuard;

#[cfg(test)]
impl Drop for ExcludedPrefixGuard {
    fn drop(&mut self) {
        TEST_EXCLUDED.with(|c| *c.borrow_mut() = None);
    }
}

/// 单测专用：打开排除，前缀按 is_excluded_path 的口径规范化（小写、/ 分隔、去尾斜杠）。
#[cfg(test)]
pub(crate) fn set_test_excluded_prefixes(prefixes: &[&str]) -> ExcludedPrefixGuard {
    let norm: Vec<String> = prefixes
        .iter()
        .map(|p| p.replace('\\', "/").trim_end_matches('/').to_ascii_lowercase())
        .filter(|p| !p.is_empty())
        .collect();
    TEST_EXCLUDED.with(|c| *c.borrow_mut() = Some(norm));
    ExcludedPrefixGuard
}

/// 路径中任意一段是整机噪声目录：回收站/系统还原/WinSxS，以及 node_modules、
/// .git、target 等常见构建/依赖目录；macOS 另加 `~/Library` 的抖动目录，
/// Windows 另加「用户缓存」路径级噪声（见 [`path_is_user_cache_noise`]）。
///
/// 口径必须与索引建库（`index::is_pruned`）一致：否则同一台机器的文件名搜索，
/// 走索引和走遍历会返回不同结果集。
/// 同 [`path_in_noise_dir`]，但**不套用「临时/缓存排除前缀」**（T1.1q 那一层）。
///
/// 存在的理由：`prune_system` 开关的语义只是「盘符下的系统大头目录剪不剪」，
/// 而临时/缓存排除是独立的一层策略（由 `include_excluded` / `RUST_SEEK_INDEX_TEMP` 控制）。
/// 两者混在一个判断里会让 `--no-prune` 顺带把临时目录也搜出来，与文档/帮助不符。
pub fn path_in_noise_dir_ignoring_excluded(path: &Path) -> bool {
    path_is_user_library_noise(path)
        // T1.1s：Windows 用户缓存（~/.rustup/tmp、%LOCALAPPDATA%\Temp 等）是路径级
        // 噪声，不属于 T1.1q 的前缀排除层，挂在这里 ⇒ journal 入口自动生效。
        || path_is_user_cache_noise(path)
        || path.components().any(|c| match c {
            std::path::Component::Normal(s) => s.to_str().map_or(false, |n| {
                is_noise_dir_name(n) || SKIP_DIRS.iter().any(|d| n.eq_ignore_ascii_case(d))
            }),
            _ => false,
        })
}

pub fn path_in_noise_dir(path: &Path) -> bool {
    // T1.1q：临时/缓存子树（持续 churn 源）默认不索引、不搜索
    if in_excluded_prefix(path) {
        return true;
    }
    path_is_user_library_noise(path)
        // T1.1s：用户缓存路径级噪声（与 ignoring_excluded 同一判定，只是多了前缀层）
        || path_is_user_cache_noise(path)
        || path.components().any(|c| match c {
            std::path::Component::Normal(s) => s.to_str().map_or(false, |n| {
                is_noise_dir_name(n) || SKIP_DIRS.iter().any(|d| n.eq_ignore_ascii_case(d))
            }),
            _ => false,
        })
}

/// 卷根下第一层的大头目录（Windows 的 `C:\Windows`、`C:\Program Files`；
/// macOS 的 `/System`、`/Library`、`/private` 等）。
///
/// 只认「卷根 + 目录名」这两段，绝不按任意层级匹配：项目里常有 `src\windows`、
/// `web\Program Files` 这类同名目录，整层剪掉会直接搜不到代码。
///
/// macOS 上 `local_drives()` 返回 `/`，整盘索引会把 `/System`（约占目录 70%、
/// 文件 61%）、`/Library`、`/usr`、`/private` 全部收进来：本机实测 141.8 万文件 /
/// 41.1 万目录 / 290MB 缓存。这些目录与 Windows 的系统目录同义，必须同样剪掉，
/// 否则每次全量巡/兜底遍历都在扫系统文件，弱机器上直接卡死。
pub fn path_is_system_root(path: &Path) -> bool {
    let mut comps = path.components();
    match comps.next() {
        // Windows：`C:\Windows` 的组件是 [Prefix, RootDir, Normal]，RootDir 要跳过
        Some(std::path::Component::Prefix(_)) => comps
            .filter(|c| !matches!(c, std::path::Component::RootDir))
            .next()
            .and_then(|c| match c {
                std::path::Component::Normal(s) => s.to_str(),
                _ => None,
            })
            .map_or(false, is_system_root_name),
        // Unix/macOS：`/System` 的组件是 [RootDir, Normal]
        Some(std::path::Component::RootDir) => match comps.next() {
            Some(std::path::Component::Normal(s)) => {
                s.to_str().map_or(false, is_unix_system_root_name)
            }
            _ => false,
        },
        _ => false,
    }
}

/// macOS 卷根下的系统目录（大小写敏感，按实际名字精确匹配）。
#[cfg(target_os = "macos")]
fn is_unix_system_root_name(name: &str) -> bool {
    matches!(
        name,
        "System" | "Library" | "private" | "usr" | "bin" | "sbin" | "dev" | "cores"
    )
}

/// 其他 Unix 卷根下的系统目录（保守列表：只含明确不该出现在搜索结果里的）。
#[cfg(all(unix, not(target_os = "macos")))]
fn is_unix_system_root_name(name: &str) -> bool {
    matches!(
        name,
        "proc" | "sys" | "dev" | "usr" | "bin" | "sbin" | "lib" | "lib64" | "boot"
    )
}

/// Windows 上没有 Unix 风格的卷根系统目录；保留函数让匹配分支保持穷举。
#[cfg(windows)]
fn is_unix_system_root_name(_name: &str) -> bool {
    false
}

fn is_system_root_name(name: &str) -> bool {
    matches!(
        name.to_ascii_lowercase().as_str(),
        "windows"
            | "windows.old"
            | "program files"
            | "program files (x86)"
            | "programdata"
            | "perflogs"
            | "msocache"
            | "config.msi"
            | "recovery"
            | "$windows.~bt"
            | "$windows.~ws"
            | "$extend"
            | "$winreagent"
    )
}

pub fn file_icon(path: &str) -> &'static str {
    let ext = path.rsplit('.').next().unwrap_or("").to_ascii_lowercase();
    match ext.as_str() {
        "exe" | "msi"                          => "⚙",
        "bat" | "cmd" | "ps1" | "sh"           => "⚙",
        "rs" | "py" | "js" | "ts" | "go"
        | "c" | "cpp" | "java" | "cs" | "rb"  => "📝",
        "toml" | "json" | "yaml" | "yml"
        | "xml" | "ini" | "cfg" | "env"        => "🔧",
        "md" | "txt" | "log"                   => "📄",
        "png" | "jpg" | "jpeg" | "gif"
        | "svg" | "ico" | "bmp" | "webp"       => "🖼",
        "mp4" | "mkv" | "avi" | "mov"          => "🎬",
        "mp3" | "wav" | "flac" | "ogg"         => "🎵",
        "zip" | "rar" | "7z" | "tar" | "gz"   => "📦",
        "pdf"                                  => "📕",
        "doc" | "docx"                         => "📘",
        "xls" | "xlsx"                         => "📗",
        "ppt" | "pptx"                         => "📙",
        "lnk"                                  => "🔗",
        "db" | "sqlite" | "sql"                => "🗄",
        _                                      => "📄",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(target_os = "macos")]
    #[test]
    fn macos_volume_root_system_dirs_are_pruned() {
        for p in [
            "/System",
            "/System/Volumes/Data",
            "/Library/Application Support",
            "/private/var/log",
            "/usr/local/bin",
            "/bin",
            "/sbin",
            "/dev",
            "/cores",
        ] {
            assert!(path_is_system_root(Path::new(p)), "{p} 应被剪掉");
        }
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn macos_user_and_app_dirs_are_not_pruned() {
        for p in [
            "/",
            "/Users/Zhuanz2/Documents/System",
            "/Users/Zhuanz2/Library/Application Support",
            "/Applications/Xcode.app",
            "/opt/homebrew/bin",
            "System/Library", // 相对路径：不是卷根下第一层
        ] {
            assert!(!path_is_system_root(Path::new(p)), "{p} 不应被剪掉");
        }
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn noise_dirs_still_apply_at_any_depth() {
        assert!(path_in_noise_dir(Path::new(
            "/Users/a/project/node_modules/pkg/index.js"
        )));
        assert!(!path_in_noise_dir(Path::new(
            "/Users/a/project/src/main.rs"
        )));
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn macos_user_library_noise_is_pruned_but_user_data_is_not() {
        let home = dirs::home_dir().expect("home");
        for p in [
            "Caches",
            "Containers",
            "Group Containers",
            "Logs",
            "Saved Application State",
        ] {
            assert!(
                path_in_noise_dir(&home.join("Library").join(p).join("x")),
                "~/Library/{p} 应被剪掉"
            );
        }
        assert!(!path_in_noise_dir(
            &home.join("Library/Application Support/app/data.db")
        ));
        assert!(!path_in_noise_dir(&home.join("Downloads/Library/Caches/x")));
    }

    #[cfg(windows)]
    #[test]
    fn windows_drive_root_system_dirs_are_pruned() {
        assert!(path_is_system_root(Path::new("C:\\Windows\\System32")));
        assert!(path_is_system_root(Path::new("D:\\Program Files\\App")));
        assert!(!path_is_system_root(Path::new("C:\\Users\\a\\Windows")));
        assert!(!path_is_system_root(Path::new("C:\\")));
    }

    /// 回归：文本模式 + 超过 MAX_LINE_LEN 的长行，高亮区间必须落在展示行的
    /// 字符边界内。以前 ranges 用的是未截断行的偏移，而展示行截断后又追加了 "…"，
    /// GUI 按 `&line[start..end]` 切片会 panic（byte index is not a char boundary）。
    #[test]
    fn long_line_ranges_stay_inside_display() {
        let re = Regex::new("NEEDLE").unwrap();
        // 命中点紧贴截断点之后：最容易切到 "…" 中间
        let content = format!("{}NEEDLE{}", "a".repeat(600), "b".repeat(20));
        let ms = collect_matches(&content, &re);
        assert_eq!(ms.len(), 1, "长行命中不能整行丢弃");
        let m = &ms[0];
        assert!(m.line.ends_with('…'), "展示行应被截断");
        for &(s, e) in &m.ranges {
            assert!(s <= e && e <= m.line.len(), "区间越界: {s}..{e} / {}", m.line.len());
            assert!(m.line.is_char_boundary(s), "起点不在字符边界: {s}");
            assert!(m.line.is_char_boundary(e), "终点不在字符边界: {e}");
        }
    }

    /// 回归：命中完全落在被截断的部分时，仍要给出一个可见区间，不能把这条吞掉。
    #[test]
    fn long_line_match_beyond_truncation_keeps_visible_range() {
        let re = Regex::new("NEEDLE").unwrap();
        let content = format!("{}NEEDLE", "a".repeat(800));
        let ms = collect_matches(&content, &re);
        assert_eq!(ms.len(), 1);
        let m = &ms[0];
        assert!(!m.ranges.is_empty(), "命中在截断点之外也应保留可见区间");
        assert!(m.line.is_char_boundary(m.ranges[0].0));
        assert!(m.line.is_char_boundary(m.ranges[0].1));
    }

    /// 回归：UTF-8 BOM 必须剥掉，否则首行 `^` 锚定正则永远匹配不到。
    #[test]
    fn utf8_bom_is_stripped_before_matching() {
        let text = decode(b"\xEF\xBB\xBF# heading");
        assert_eq!(text, "# heading");
        let re = Regex::new("^# heading$").unwrap();
        assert!(re.is_match(&text), "剥掉 BOM 后首行锚定应命中");
    }

    fn utf16_bytes(s: &str, le: bool) -> Vec<u8> {
        let mut out = Vec::new();
        for u in s.encode_utf16() {
            let b = u.to_le_bytes();
            if le {
                out.extend_from_slice(&b);
            } else {
                out.extend_from_slice(&[b[1], b[0]]);
            }
        }
        out
    }

    /// 回归：**无 BOM** 的 UTF-16LE 文本（PowerShell 重定向输出）不能被判成二进制，
    /// 也不能按 UTF-8/GBK 硬解——否则整类文件搜什么都是 0 命中。
    #[test]
    fn utf16le_without_bom_is_text_and_decodes() {
        let bytes = utf16_bytes("hello typeperf output", true);
        assert!(!bytes.starts_with(&[0xFF, 0xFE]));
        assert!(!is_binary(&bytes, BINARY_CHECK_LEN), "无 BOM 的 UTF-16LE 被误判二进制");
        assert_eq!(decode(&bytes), "hello typeperf output");
    }

    /// 无 BOM 的 UTF-16BE 同理。
    #[test]
    fn utf16be_without_bom_is_text_and_decodes() {
        let bytes = utf16_bytes("hello wmic output", false);
        assert!(!is_binary(&bytes, BINARY_CHECK_LEN), "无 BOM 的 UTF-16BE 被误判二进制");
        assert_eq!(decode(&bytes), "hello wmic output");
    }

    /// cp1252 / Latin-1 单字节文本：GBK 解不动时要用 windows-1252 兜底，
    /// 否则非 ASCII 关键词（café 之类）永远 0 命中。
    #[test]
    fn cp1252_text_decodes_without_replacement_chars() {
        let bytes = b"caf\xE9 au lait\nsecond line\n";
        assert!(!is_binary(bytes, BINARY_CHECK_LEN));
        assert_eq!(decode(bytes), "café au lait\nsecond line\n");
    }

    /// cp1252 文件用非 ASCII 关键词也能命中（decode 兜底 + 正则匹配整条链）。
    #[test]
    fn cp1252_file_matches_accented_pattern() {
        let dir = std::env::temp_dir().join(format!(
            "rust-seek-cp1252-{}-{}",
            std::process::id(),
            MAX_MATCHES_PER_FILE
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("a.txt");
        std::fs::write(&path, b"caf\xE9 au lait\n").unwrap();
        let re = Regex::new("café").unwrap();
        let hit = search_file(&path, &re, 1024 * 1024).expect("读文件");
        assert!(hit.is_some(), "cp1252 文件应能用 café 命中");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 普通二进制（PNG 头 + 随机字节）不能被嗅探误判成 UTF-16 文本。
    #[test]
    fn binary_data_is_not_mistaken_for_utf16() {
        let mut bytes = vec![0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A];
        for i in 0..1024u32 {
            bytes.push((i.wrapping_mul(37) % 251) as u8);
        }
        assert!(is_binary(&bytes, BINARY_CHECK_LEN), "真正的二进制应仍被判为二进制");
        assert!(sniff_utf16(&bytes).is_none());
    }

    /// 全命中大日志的单文件匹配条数必须有上限（否则上下文行能把内存吃到 GB 级）。
    #[test]
    fn collect_matches_is_capped_per_file() {
        let re = Regex::new("hit").unwrap();
        let content = (0..10_000).map(|i| format!("hit line {i}")).collect::<Vec<_>>().join("\n");
        let ms = collect_matches(&content, &re);
        assert!(ms.len() <= MAX_MATCHES_PER_FILE, "单文件匹配条数没有上限");
        assert_eq!(ms.len(), MAX_MATCHES_PER_FILE);
    }

    /// 优化前逐字保留的参考实现（每行无条件 `Arc::new(truncate(line))`）。
    /// 只用于证明优化后的惰性截断输出**完全一致**——任何字段不同都说明语义被改了。
    fn collect_matches_legacy_reference(content: &str, pattern: &Regex) -> Vec<Match> {
        let mut matches = Vec::new();
        let mut prev: Option<Arc<String>> = None;
        let mut lines_iter = content.lines().enumerate().peekable();
        while let Some((i, line)) = lines_iter.next() {
            if matches.len() >= MAX_MATCHES_PER_FILE {
                break;
            }
            if pattern.find(line).is_none() {
                prev = Some(Arc::new(truncate(line)));
                continue;
            }
            let display = truncate(line);
            let mut ranges: Vec<(usize, usize)> = pattern
                .find_iter(&display)
                .take(100)
                .map(|m| (m.start(), m.end()))
                .collect();
            if ranges.is_empty() {
                if let Some(m) = pattern.find(line) {
                    let start = clamp_char_boundary(&display, m.start());
                    ranges.push((start, display.len()));
                }
            }
            let context_before = prev.clone();
            let context_after = lines_iter.peek().map(|(_, next)| Arc::new(truncate(next)));
            matches.push(Match {
                line_num: i + 1,
                line: display,
                ranges,
                context_before,
                context_after,
            });
            prev = Some(Arc::new(truncate(line)));
        }
        matches
    }

    fn assert_matches_equivalent(content: &str, pat: &str) {
        let re = Regex::new(pat).unwrap();
        let got = collect_matches(content, &re);
        let want = collect_matches_legacy_reference(content, &re);
        assert_eq!(
            got.len(),
            want.len(),
            "命中条数不一致（pattern={pat:?}, content_len={}）",
            content.len()
        );
        for (g, w) in got.iter().zip(want.iter()) {
            assert_eq!(g.line_num, w.line_num, "line_num 不一致");
            assert_eq!(g.line, w.line, "line 展示文本不一致");
            assert_eq!(g.ranges, w.ranges, "ranges 不一致（pattern={pat:?}）");
            assert_eq!(
                g.context_before.as_deref().map(String::as_str),
                w.context_before.as_deref().map(String::as_str),
                "context_before 不一致（line_num={}）",
                g.line_num
            );
            assert_eq!(
                g.context_after.as_deref().map(String::as_str),
                w.context_after.as_deref().map(String::as_str),
                "context_after 不一致（line_num={}）",
                g.line_num
            );
        }
    }

    /// 惰性截断（优化）必须与逐行分配（旧实现）**逐字段等价**。
    #[test]
    fn lazy_context_materialization_is_equivalent_to_eager() {
        let long = "x".repeat(MAX_LINE_LEN + 100);
        let long_cjk = "中".repeat(MAX_LINE_LEN + 50);
        let cases: Vec<(String, &str)> = vec![
            (String::new(), "hit"),
            ("no match here\nat all\n".to_string(), "hit"),
            ("hit first line\nthen\n".to_string(), "hit"),
            ("a\nhit\nhit\nhit\nz\n".to_string(), "hit"),
            (format!("{long}\nhit after long\n"), "hit"),
            (format!("head\n{long_cjk}\nhit\n"), "hit"),
            (format!("hit\n{long}\n"), "hit"),
            ("line\r\nhit here\r\nnext\r\n".to_string(), "hit"),
            ("one two\nthree hit\nfour\nfive hit six\n".to_string(), "hit"),
            // 命中只落在被截断的部分：ranges 走 clamp 分支
            (format!("a\n{}hit\n", "z".repeat(MAX_LINE_LEN + 10)), "hit"),
            // 大写/大小写不敏感
            ("Cargo\nHIT\nhit\n".to_string(), "(?i)hit"),
            // 锚定与空匹配
            ("alpha\nbeta\n".to_string(), "^a"),
            ("alpha\nbeta\n".to_string(), "a*"),
            // 多命中行（ranges 取前 100）
            (format!("{}\n", "term ".repeat(200)), "term"),
        ];
        for (content, pat) in cases {
            assert_matches_equivalent(&content, pat);
        }
    }
}
#[cfg(test)]
mod t11q_tests {
    use super::*;

    /// T1.1q：不索引前缀只按「整段路径前缀」匹配，绝不吃掉同名前缀（temp2 不能被 temp 吃掉）。

    /// 指纹**不能**随盘符增减而变：默认规则是按当前盘符展开的，插 U 盘 / subst 新盘
    /// 会让前缀条数变化。若把它算进指纹，整盘索引会被白作废（实测：subst G: 后 entries 253 万 → 0）。
    #[test]
    fn fingerprint_ignores_drive_letters_but_tracks_index_temp() {
        let two_drives = vec![
            "C:/cache/temp".to_string(),
            "C:/cache/tmp".to_string(),
            "C:/cache/.temp".to_string(),
            "F:/cache/temp".to_string(),
            "F:/cache/tmp".to_string(),
            "F:/cache/.temp".to_string(),
        ];
        let three_drives = {
            let mut v = two_drives.clone();
            v.push("G:/cache/temp".to_string());
            v.push("G:/cache/tmp".to_string());
            v.push("G:/cache/.temp".to_string());
            v
        };
        // 本机盘符无关：加一个盘仍然同指纹（默认规则用语义位表示）
        assert_eq!(
            exclusion_fingerprint_of(&two_drives, false),
            exclusion_fingerprint_of(&three_drives, false),
            "盘符增减不得改变指纹"
        );
        // index_temp 生效（默认规则为空）必须是**不同**指纹，否则两种口径混用同一份缓存
        assert_ne!(
            exclusion_fingerprint_of(&two_drives, false),
            exclusion_fingerprint_of(&[], false),
            "index_temp 开关必须改变指纹"
        );
        assert!(exclusion_fingerprint_of(&[], false).contains("index_temp=true"));
        assert!(exclusion_fingerprint_of(&two_drives, false).contains("index_temp=false"));
        // 用户自定义额外排除仍然进指纹
        let with_extra = {
            let mut v = two_drives.clone();
            v.push("D:/scratch".to_string());
            v
        };
        assert_ne!(
            exclusion_fingerprint_of(&two_drives, false),
            exclusion_fingerprint_of(&with_extra, false)
        );
        assert!(exclusion_fingerprint_of(&with_extra, false).contains("d:/scratch"));
    }

    /// T1.1s：用户缓存层必须用**语义位**进指纹：
    /// - 开/关必须算出不同指纹（否则口径混用同一份索引缓存）；
    /// - 同一语义位在不同盘符 / 不同 home 布局下必须算出**同一串**（不许把 home 路径展开进去，
    ///   否则换用户名/换机器 / 插拔盘就白作废整盘索引——见 exclusion_fingerprint_of 的注释）。
    #[test]
    fn fingerprint_user_cache_bit_is_semantic_and_home_independent() {
        // 同一台机器多盘（默认规则按盘符展开）⇒ 不同机器/home 的近似：语义位相同就必须同指纹
        let c_home = vec![
            "C:/cache/temp".to_string(),
            "D:/cache/temp".to_string(),
            "D:/work/scratch".to_string(),
        ];
        let f_home = vec![
            "F:/cache/temp".to_string(),
            "G:/cache/temp".to_string(),
            "D:/work/scratch".to_string(),
        ];
        assert_eq!(
            exclusion_fingerprint_of(&c_home, false),
            exclusion_fingerprint_of(&f_home, false),
            "盘符/homes 差异不得改变指纹"
        );
        assert_eq!(
            exclusion_fingerprint_of(&c_home, true),
            exclusion_fingerprint_of(&f_home, true),
            "盘符/homes 差异不得改变指纹（层被关掉时同样）"
        );
        // 语义位必须真的进指纹
        assert_ne!(
            exclusion_fingerprint_of(&c_home, false),
            exclusion_fingerprint_of(&c_home, true),
            "用户缓存层开/关必须改变指纹"
        );
        assert!(exclusion_fingerprint_of(&c_home, false).contains("index_user_cache=false"));
        assert!(exclusion_fingerprint_of(&c_home, true).contains("index_user_cache=true"));
        // 指纹里绝不能出现任何展开后的 home 路径片段
        let fp = exclusion_fingerprint_of(&c_home, false);
        assert!(!fp.contains("users/"), "指纹不许展开 home 路径: {fp}");
    }
    #[test]
    fn excluded_prefix_matches_whole_path_segment_only() {
        let p = vec!["f:/cache/temp".to_string()];
        assert!(path_matches_prefixes("f:/cache/temp", &p), "自身要命中");
        assert!(path_matches_prefixes("f:/cache/temp/a/b", &p), "后代要命中");
        assert!(!path_matches_prefixes("f:/cache/temp2", &p), "同名前缀不许误吃");
        assert!(!path_matches_prefixes("f:/cache/tempfile/x", &p));
        assert!(!path_matches_prefixes("g:/cache/temp/x", &p));
        assert!(!path_matches_prefixes("f:/cache/temp", &[]));
    }
}

#[cfg(test)]
mod t11q_include_excluded_tests {
    use super::*;

    /// 逃生口语义：include_excluded=true ⇒ 两侧（遍历/索引）都不套用排除；默认仍要提示。
    #[test]
    fn snapshot_and_hint_follow_include_excluded() {
        let _g = set_test_excluded_prefixes(&["F:/cache/temp"]);
        assert_eq!(
            excluded_prefix_snapshot(false),
            vec!["f:/cache/temp".to_string()],
            "默认必须返回排除前缀"
        );
        assert!(
            excluded_prefix_snapshot(true).is_empty(),
            "include_excluded=true ⇒ 不得再套用排除"
        );
        let hint = excluded_hint(&excluded_prefix_snapshot(false)).expect("排除生效时零命中应有提示");
        assert!(hint.contains("生效 1 条"), "提示要带排除规则条数: {hint}");
        assert!(hint.contains("include_excluded=true"), "提示要给出 MCP 逃生口: {hint}");
        assert!(hint.contains("--include-excluded"), "提示要给出 CLI 逃生口: {hint}");
        assert!(hint.contains("RUST_SEEK_INDEX_TEMP=1"), "提示要给出环境变量逃生口: {hint}");
        assert!(excluded_hint(&excluded_prefix_snapshot(true)).is_none(), "显式要搜时不该再提示");
        assert!(excluded_hint(&[]).is_none());
    }

    /// 遍历侧口径 = is_excluded_path 口径：整段前缀、大小写与分隔符不敏感、不吃同名前缀。
    #[test]
    fn path_in_excluded_prefixes_is_whole_segment_only() {
        let p = vec!["f:/cache/temp".to_string()];
        assert!(path_in_excluded_prefixes(Path::new("F:/cache/temp/a.txt"), &p));
        assert!(path_in_excluded_prefixes(Path::new("F:\\cache\\TEMP\\a.txt"), &p));
        assert!(!path_in_excluded_prefixes(Path::new("F:/cache/temp2/a.txt"), &p), "同名前缀不许误吃");
        assert!(!path_in_excluded_prefixes(Path::new("F:/cache/tempx"), &p));
        assert!(!path_in_excluded_prefixes(Path::new("F:/cache/temp/a.txt"), &[]));
        // 与 is_excluded_path 用同一套前缀时结果必须一致（否则索引/遍历又分叉）
        let _g = set_test_excluded_prefixes(&["F:/cache/temp"]);
        for probe in ["F:/cache/temp/x", "F:/cache/temp", "F:/cache/temp2/x", "F:/cache/x"] {
            assert_eq!(
                path_in_excluded_prefixes(Path::new(probe), &excluded_prefix_snapshot(false)),
                is_excluded_path(Path::new(probe)),
                "{probe} 快照口径与 is_excluded_path 不一致"
            );
        }
    }

    /// 单测环境默认前缀为空（否则 %TEMP% 夹具会被误剪）：不该凭空产生提示。
    #[test]
    fn default_test_env_has_no_exclusions_and_no_hint() {
        if std::env::var_os("RUST_SEEK_EXCLUDE").is_some() {
            return; // 外部显式注入排除时跳过（那是另一套配置）
        }
        let snapshot = excluded_prefix_snapshot(false);
        assert!(snapshot.is_empty(), "单测环境默认不排除: {snapshot:?}");
        assert!(excluded_hint(&snapshot).is_none());
    }
}

#[cfg(test)]
mod exclusion_config_tests {
    use super::*;

    fn v(items: &[&str]) -> Vec<String> {
        items.iter().map(|s| s.to_string()).collect()
    }

    /// 默认规则：每个盘符三条 <盘>/cache/{temp,tmp,.temp}，顺序稳定可预期。
    #[test]
    fn compose_default_prefixes_per_drive() {
        assert_eq!(
            compose_prefixes(false, &[], &[], &v(&["C:", "F:"])),
            v(&[
                "C:/cache/temp",
                "C:/cache/tmp",
                "C:/cache/.temp",
                "F:/cache/temp",
                "F:/cache/tmp",
                "F:/cache/.temp",
            ])
        );
    }

    /// index_temp=true：默认规则整体消失（临时目录也索引），但 extra / env 照旧生效。
    #[test]
    fn compose_index_temp_drops_only_defaults() {
        assert_eq!(
            compose_prefixes(true, &v(&["D:/scratch"]), &v(&["E:/build"]), &v(&["C:"])),
            v(&["D:/scratch", "E:/build"])
        );
        assert!(
            compose_prefixes(true, &[], &[], &v(&["C:"])).is_empty(),
            "index_temp=true ⇒ 不得再生成默认排除"
        );
    }

    /// 顺序 = 默认 → extra → env：env 最高优先级，追加在最后且不受 index_temp 影响。
    #[test]
    fn compose_order_is_default_extra_env() {
        let out = compose_prefixes(false, &v(&["D:/scratch"]), &v(&["E:/build"]), &v(&["C:"]));
        assert_eq!(
            out,
            v(&[
                "C:/cache/temp",
                "C:/cache/tmp",
                "C:/cache/.temp",
                "D:/scratch",
                "E:/build",
            ])
        );
        assert_eq!(out.last().map(String::as_str), Some("E:/build"), "env 必须最后追加");
    }

    /// 归一：首尾空白、反斜杠、尾斜杠、空项、大小写不敏感去重。
    #[test]
    fn compose_normalizes_and_dedupes() {
        let out = compose_prefixes(
            true,
            &v(&["  D:\\scratch\\  ", "", "   "]),
            &v(&["d:/SCRATCH", "E:/build/"]),
            &[],
        );
        assert_eq!(
            out,
            v(&["D:/scratch", "E:/build"]),
            "要归一 + 大小写不敏感去重: {out:?}"
        );
        assert_eq!(normalize_exclusion_prefix("  "), None);
        assert_eq!(normalize_exclusion_prefix("F:\\"), Some("F:".to_string()));
    }

    /// 拼出来的前缀与遍历/索引共用同一套匹配口径（整段、大小写不敏感）。
    #[test]
    fn composed_prefixes_match_same_way_as_walk() {
        let out = compose_prefixes(false, &[], &[], &v(&["F:"]));
        assert!(path_in_excluded_prefixes(Path::new("F:/cache/TEMP/x.txt"), &out));
        assert!(path_in_excluded_prefixes(Path::new("F:\\cache\\tmp"), &out));
        assert!(!path_in_excluded_prefixes(Path::new("F:/cache/temp2/x"), &out), "同名前缀不许误吃");
        assert!(!path_in_excluded_prefixes(Path::new("F:/projects/x"), &out));
    }

    /// exclusion.json 往返：写出去能原样读回；缺失 / 损坏一律退回默认（宁多排不少排）。
    #[test]
    fn exclusion_config_roundtrip_missing_and_corrupt_default() {
        let dir = std::env::temp_dir().join(format!("rust-seek-excl-{}", std::process::id()));
        let path = dir.join("exclusion.json");
        let _ = std::fs::remove_dir_all(&dir);

        assert_eq!(
            load_exclusion_config_from(&path),
            ExclusionConfig::default(),
            "文件缺失必须退回默认"
        );

        let cfg = ExclusionConfig {
            index_temp: true,
            index_user_cache: true,
            extra: v(&["D:/scratch", "E:/build"]),
        };
        save_exclusion_config_to(&path, &cfg).expect("写 exclusion.json 应成功");
        assert_eq!(load_exclusion_config_from(&path), cfg, "写入后可原样读回");

        std::fs::write(&path, "{ 半截 json").unwrap();
        assert_eq!(
            load_exclusion_config_from(&path),
            ExclusionConfig::default(),
            "损坏配置必须退回默认"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 旧 exclusion.json（只有 index_temp / extra，没有 index_user_cache）必须能读：
    /// `#[serde(default)]` ⇒ index_user_cache=false（默认口径），不报错、不 panic。
    /// 反向（新写出去多一个键）旧版本读回也只会忽略未知键——这里用 serde 自带的
    /// 「不认识就跳过」语义验证新 JSON 能被同结构再次解析（round-trip 兼容）。
    #[test]
    fn exclusion_config_user_cache_field_is_backward_compatible() {
        let old = r#"{"index_temp":false,"extra":["D:/scratch"]}"#;
        let cfg: ExclusionConfig = serde_json::from_str(old).expect("旧 JSON 必须能解析");
        assert!(!cfg.index_user_cache, "缺字段必须取默认值 false（这一层默认生效）");
        assert!(!cfg.index_temp);
        assert_eq!(cfg.extra, v(&["D:/scratch"]));

        // 旧 → 新序列化 → 再解析：新键写出且取值稳定，不 panic。
        let json = serde_json::to_string(&cfg).expect("序列化必须成功");
        assert!(
            json.contains("\"index_user_cache\":false"),
            "新版本必须把该键写出来: {json}"
        );
        let back: ExclusionConfig = serde_json::from_str(&json).expect("新 JSON 必须能解析");
        assert_eq!(back, cfg, "round-trip 后配置必须不变");

        // 缺整个文件 / 全部缺键的 `{}` 也按默认值解析。
        assert_eq!(
            serde_json::from_str::<ExclusionConfig>("{}").expect("空对象必须能解析"),
            ExclusionConfig::default()
        );
    }

    /// 指纹只随「配置语义」变化：顺序/大小写/尾斜杠/反斜杠不算变，index_temp 与 extra 算变。
    #[test]
    fn exclusion_fingerprint_is_normalized_and_stable() {
        let a = compose_fingerprint(false, &v(&["D:/scratch", "E:/build"]), &v(&["F:/x/"]));
        let b = compose_fingerprint(false, &v(&["e:\\BUILD", " d:/scratch\\ "]), &v(&["F:/X"]));
        assert_eq!(a, b, "同一语义必须同一指纹: {a} vs {b}");
        assert_ne!(a, compose_fingerprint(true, &v(&["D:/scratch", "E:/build"]), &v(&["F:/x"])));
        assert_ne!(a, compose_fingerprint(false, &v(&["D:/scratch"]), &v(&["F:/x"])));
        assert_ne!(a, compose_fingerprint(false, &v(&["D:/scratch", "E:/build"]), &[]));
        // 不同 split 组合不能拼出同一个串
        assert_ne!(
            compose_fingerprint(false, &v(&["D:/a", "D:/b"]), &[]),
            compose_fingerprint(false, &v(&["D:/a", "D:/b,D:/c"]), &[])
        );
    }

    /// GUI 短提示与 CLI 长提示同源：roots 与排除目录无交集时都不提示。
    #[test]
    fn gui_and_cli_hints_share_the_same_affected_check() {
        let prefixes = v(&["f:/cache/temp"]);
        let unrelated = v(&["F:/projects"]);
        let related = v(&["F:/cache"]);
        assert!(excluded_hint_for_roots_gui(&prefixes, &unrelated).is_none());
        assert!(excluded_hint_for_roots(&prefixes, &unrelated).is_none());
        assert_eq!(
            excluded_hint_for_roots_gui(&prefixes, &related).as_deref(),
            Some("默认排除规则生效 1 条（涉及 <盘符>/cache/{temp,tmp,.temp} 等目录），可在设置里调整")
        );
        assert!(excluded_hint_for_roots(&prefixes, &related).is_some());
    }
}

/// T1.1s：Windows 用户缓存路径级排除的单测。
///
/// 全部用**合成根**（`C:\Users\x` …）而不是本机真实 home/`%LOCALAPPDATA%`：
/// 机器无关、可复现，也不会因为本机恰好有 `.rustup` 而误判。
#[cfg(all(test, windows))]
mod user_cache_noise_tests {
    use super::*;

    const HOME: &str = r"C:\Users\x";
    const LOCAL: &str = r"C:\Users\x\AppData\Local";
    const ROAM: &str = r"C:\Users\x\AppData\Roaming";

    fn roots() -> UserCacheRoots {
        UserCacheRoots {
            home: Some(std::path::PathBuf::from(HOME)),
            local_app_data: Some(std::path::PathBuf::from(LOCAL)),
            app_data: Some(std::path::PathBuf::from(ROAM)),
        }
    }

    fn hit(p: &str) -> bool {
        user_cache_noise_under_roots(Path::new(p), &roots())
    }

    /// env 守卫：用例结束恢复原值（并发用例不能互相污染；用 `user_cache_test_lock` 串行化）。
    struct EnvGuard(&'static str, Option<std::ffi::OsString>);

    impl EnvGuard {
        fn set(key: &'static str, val: &str) -> EnvGuard {
            let old = std::env::var_os(key);
            std::env::set_var(key, val);
            EnvGuard(key, old)
        }
    }

    impl Drop for EnvGuard {
        fn drop(&mut self) {
            match &self.1 {
                Some(v) => std::env::set_var(self.0, v),
                None => std::env::remove_var(self.0),
            }
        }
    }

    /// brief 列出的每个缓存路径都要命中；对应「有搜索价值」的路径必须**保留**。
    /// 这是本层存在的理由：SKIP_DIRS 的目录名匹配做不到「只排 .rustup\tmp、留 toolchains」。
    #[test]
    fn user_cache_paths_hit_and_toolchain_sources_are_kept() {
        for p in [
            r"C:\Users\x\.rustup\tmp\rustc-tmp-abc",
            r"C:\Users\x\.rustup\tmp", // 缓存目录自身也要剪
            r"C:\Users\x\.rustup\downloads\dist\2026-01-01\toolchain.tar.gz",
            r"C:\Users\x\go\pkg\mod\cache\download\github.com\pkg\@v\v1.0.0.zip",
            r"C:\Users\x\.bun\install\cache\foo-1.0.0.tgz",
            r"C:\Users\x\AppData\Local\Temp\build-1\out.txt",
            r"C:\Users\x\AppData\Local\Temp", // 目录自身
            r"C:\Users\x\AppData\Local\npm-cache\_cacache\content-v2\sha512",
            r"C:\Users\x\AppData\Local\pip\cache\http\abc",
            r"C:\Users\x\AppData\Roaming\Code\Cache\abc",
            r"C:\Users\x\AppData\Roaming\Code\CachedData\abc",
            r"C:\Users\x\AppData\Roaming\Code\logs\20260101T000000",
            r"C:\Users\x\.cargo\registry\cache\index.crates.io",
            r"C:\Users\x\.npm\_cacache\content-v2\sha512\abc",
        ] {
            assert!(hit(p), "{p} 必须命中用户缓存噪声");
        }
        // 保留：这些目录虽然也在 home 下（或与缓存目录同前缀），但有搜索价值。
        for p in [
            r"C:\Users\x\.rustup\toolchains\stable-x86_64-pc-windows-msvc\lib\rustlib\src\rust\library\core\src\lib.rs",
            r"C:\Users\x\.rustup\toolchains",
            r"C:\Users\x\.rustup", // 父目录本身不能剪（否则 toolchains 一起没了）
            r"C:\Users\x\go\pkg\mod\github.com\foo\bar@v1.0.0\main.go",
            r"C:\Users\x\go\pkg\mod", // 源码目录
            r"C:\Users\x\.bun\install\bin\bun.exe", // .bun\install 其余保留
            r"C:\Users\x\AppData\Roaming\Code\User\settings.json",
            r"C:\Users\x\AppData\Roaming\Code", // Code 根目录不剪
            r"C:\Users\x\.cargo\bin\cargo.exe",
            r"C:\Users\x", // home 自身
            LOCAL,          // %LOCALAPPDATA% 自身不剪
            ROAM,           // %APPDATA% 自身不剪
        ] {
            assert!(!hit(p), "{p} 必须保留（不在缓存子树里）");
        }
    }

    /// 组件边界：`TempX` / `.rustup\tmpx` / `Users\x2` 都不能被同名前缀误吃。
    #[test]
    fn user_cache_component_boundary_is_respected() {
        for p in [
            r"C:\Users\x\AppData\Local\TempX\a.txt",
            r"C:\Users\x\AppData\Local\Temp2",
            r"C:\Users\x\.rustup\tmpx",
            r"C:\Users\x\.rustup\downloads2\x",
            r"C:\Users\x\.cargo\registry2\x",
            r"C:\Users\x\.npm\_cacache2\x",
            r"C:\Users\x\go\pkg\mod\cachex\x",
            r"C:\Users\x\.bun\install\cache2\x",
            r"C:\Users\x\AppData\Roaming\Code\CachedDataX\x",
            r"C:\Users\x\AppData\Roaming\Code\logs2\x",
            r"C:\Users\x2\.rustup\tmp\a",     // 根的组件边界：x2 ≠ x
            r"C:\Users\xy\AppData\Local\Temp", // 同上
        ] {
            assert!(!hit(p), "{p} 不许命中（组件边界）");
        }
    }

    /// Windows 语义大小写不敏感：盘符/用户名/缓存目录任意大小写都要命中。
    #[test]
    fn user_cache_match_is_case_insensitive() {
        for p in [
            r"c:\users\X\appdata\local\temp",
            r"C:\USERS\X\.RUSTUP\TMP\a",
            r"C:\Users\x\AppData\Roaming\CODE\CACHEDDATA",
            r"C:\Users\x\GO\PKG\MOD\CACHE\download\x",
            r"c:\users\x\.NPM\_CACACHE\content-v2",
        ] {
            assert!(hit(p), "{p} 必须按 Windows 语义命中（大小写不敏感）");
        }
    }

    /// 开关接线：`path_is_user_cache_noise` 生效后两个 noise 判定自动带上这一层；
    /// `RUST_SEEK_INDEX_USER_CACHE=1` 必须整层关掉（与 index_temp 同风格的逃生口）。
    #[test]
    fn user_cache_layer_reaches_noise_pruning_and_respects_env_off() {
        let _lock = user_cache_test_lock()
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let _g = set_test_user_cache_roots(HOME, LOCAL, ROAM);

        let cache_file = Path::new(r"C:\Users\x\.rustup\tmp\rustc-tmp");
        let cache_dir = Path::new(r"C:\Users\x\AppData\Local\Temp\build");
        let keep = Path::new(
            r"C:\Users\x\.rustup\toolchains\stable-x86_64-pc-windows-msvc\lib\rustlib\src",
        );
        assert!(path_is_user_cache_noise(cache_file));
        assert!(path_in_noise_dir(cache_dir), "path_in_noise_dir 必须自动带上这一层");
        assert!(
            path_in_noise_dir_ignoring_excluded(cache_dir),
            "ignoring_excluded（journal 入口用的那层）必须自动带上"
        );
        assert!(!path_is_user_cache_noise(keep));
        assert!(!path_in_noise_dir(keep));
        assert!(!path_in_noise_dir_ignoring_excluded(keep));

        // 逃生口：设了环境变量 ⇒ 整层立刻消失（含两个 noise 判定）。
        let env = EnvGuard::set("RUST_SEEK_INDEX_USER_CACHE", "1");
        assert!(
            !path_is_user_cache_noise(cache_file),
            "RUST_SEEK_INDEX_USER_CACHE=1 必须关掉这一层"
        );
        assert!(!path_in_noise_dir(cache_dir));
        assert!(!path_in_noise_dir_ignoring_excluded(cache_dir));
        drop(env);
        // 撤掉后立刻恢复（env 在单测里是实时读的）。
        assert!(path_is_user_cache_noise(cache_file), "env 撤掉后必须恢复");
    }

    /// 护栏：**单测默认关掉这一层**。否则 %TEMP% 夹具（本机 = %LOCALAPPDATA%\Temp）
    /// 会被真实根剪掉，19 个用临时目录搭夹具的既有用例会集体失效。
    #[test]
    fn user_cache_layer_is_off_by_default_in_tests() {
        let _lock = user_cache_test_lock()
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let Some(local) = std::env::var_os("LOCALAPPDATA").map(std::path::PathBuf::from) else {
            return; // 环境没给 LOCALAPPDATA 的机器跳过（没有真实根可测）
        };
        let probe = local.join("Temp").join("rust-seek-user-cache-probe");
        assert!(
            !path_is_user_cache_noise(&probe),
            "单测默认必须关掉用户缓存层，否则临时目录夹具会被误剪: {}",
            probe.display()
        );
    }
}
