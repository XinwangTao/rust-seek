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
    let mut prev: Option<Arc<String>> = None;
    let mut lines_iter = content.lines().enumerate().peekable();

    while let Some((i, line)) = lines_iter.next() {
        // 兜底上限：避免「全命中」的超大日志把内存吃光（详见 MAX_MATCHES_PER_FILE）
        if matches.len() >= MAX_MATCHES_PER_FILE {
            break;
        }
        if pattern.find(line).is_none() {
            // Reuse allocation via Rc — context_before of next match shares this
            prev = Some(Arc::new(truncate(line)));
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
        let context_before = prev.clone();
        let context_after = lines_iter.peek()
            .map(|(_, next)| Arc::new(truncate(next)));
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


/// T1.1q：**持续 churn 的临时/缓存子树默认不索引**。
///
/// 现场：`F:/cache/temp` 被 remotion/puppeteer 反复重写（9k+ 目录/分钟），索引它会让
/// 写者 CPU 长期 3–14%、journal 涨到十几 MB、读者回放变慢，且这些文件从来不是搜索目标。
/// 这里按「盘根下 cache/temp、cache/tmp」+ 系统临时目录两类前缀排除，
/// `RUST_SEEK_INDEX_TEMP=1` 可整体关掉（需要搜临时文件的人仍能开）。
fn excluded_prefixes() -> &'static Vec<String> {
    static PREFIXES: std::sync::OnceLock<Vec<String>> = std::sync::OnceLock::new();
    PREFIXES.get_or_init(|| {
        let mut out: Vec<String> = Vec::new();
        // 单测的临时目录就在 `%TEMP%`（本机 = F:/cache/temp）：测试环境默认不排除，
        // 否则 19 个用临时目录搭夹具的用例全被剪掉。需要验证排除逻辑的用例显式设
        // RUST_SEEK_EXCLUDE/RUST_SEEK_INDEX_TEMP。
        if cfg!(test) && std::env::var_os("RUST_SEEK_EXCLUDE").is_none() {
            return out;
        }
        let keep_temp = std::env::var_os("RUST_SEEK_INDEX_TEMP").is_some_and(|v| v == "1");
        if !keep_temp {
            // 盘根下的 cache/temp 与 cache/tmp（remotion / puppeteer 这类工具的落点）
            for drive in crate::integration::local_drives() {
                let d = drive.trim_end_matches('/');
                out.push(format!("{d}/cache/temp"));
                out.push(format!("{d}/cache/tmp"));
                out.push(format!("{d}/cache/.temp"));
            }
        }
        // 用户显式追加（分号分隔，绝对路径）
        if let Some(extra) = std::env::var_os("RUST_SEEK_EXCLUDE") {
            if let Some(s) = extra.to_str() {
                for part in s.split(';') {
                    let p = part.trim();
                    if !p.is_empty() {
                        out.push(p.replace('\\', "/").trim_end_matches('/').to_string());
                    }
                }
            }
        }
        out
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

/// 零命中提示：**只有当本次搜索的 roots 与排除前缀有交集时才提示**。
///
/// 早期实现「前缀非空就提示」，导致搜 `F:/projects`（与排除目录毫无关系）也会说
/// 「12 个目录默认不搜」，属于噪音。这里要求 roots 里存在一个与某前缀「相等/祖先/后代」
/// 的路径，才认为这次搜索**可能**被排除影响。
pub fn excluded_hint_for_roots(prefixes: &[String], roots: &[String]) -> Option<String> {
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
    if !affected {
        return None;
    }
    excluded_hint(prefixes)
}

pub fn excluded_hint(prefixes: &[String]) -> Option<String> {
    if prefixes.is_empty() {
        return None;
    }
    Some(format!(
        "{} 个目录默认不搜（<盘符>/cache/{{temp,tmp,.temp}} 与系统临时目录）；传 include_excluded=true / --include-excluded，或设 RUST_SEEK_INDEX_TEMP=1 可搜",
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
/// .git、target 等常见构建/依赖目录；macOS 另加 `~/Library` 的抖动目录。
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
}
#[cfg(test)]
mod t11q_tests {
    use super::*;

    /// T1.1q：不索引前缀只按「整段路径前缀」匹配，绝不吃掉同名前缀（temp2 不能被 temp 吃掉）。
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
        assert!(hint.starts_with("1 个目录"), "提示要带目录数: {hint}");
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
