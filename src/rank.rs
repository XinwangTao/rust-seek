//! T3.3 相关性排序：纯函数、无 I/O、可注入 `now`，同一输入永远同一顺序。
//!
//! 设计口径见 docs/optimization/M3-ai-native.md §2.3：
//!
//! | 项 | 规则 | 分值 |
//! |---|---|---|
//! | 精确名 | 文件名 / 去掉扩展名后 case-insensitive 全等 | +1000 |
//! | 前缀 | 文件名以字面量开头 | +700 |
//! | 子串 | 文件名包含字面量 | +500 |
//! | 词边界 | 命中落在 `-` `_` `.` 空格之后（或名字开头） | +100 |
//! | 短名 | 文件名 ≤ 32 字符 | +50 |
//! | 深度惩罚 | 每多一层 −20（最多 −100） | − |
//! | 构建目录 | 路径含 target/node_modules/.git/dist/build/out 且**同名命中** | −300 |
//! | 目录 | is_dir | −50 |
//! | 时近性 | mtime ≤1d +120 / ≤7d +80 / ≤30d +40 | + |
//!
//! 名称质量按**档位取最高**（精确 > 前缀 > 子串），不叠加，避免一个精确命中同时
//! 吃 1000+700+500；词边界与短名在此基础上各加一次。
//!
//! 无字面量（正则含元字符 / 语法查询取不到词）时名称质量记 0，只剩深度与时近性，
//! 这是设计文档 §2.3 明确允许的降级。

use crate::mcp_output::{FileEntry, TextEntry};
use regex::Regex;
use serde_json::Value;

pub const EXACT_NAME: i32 = 1000;
pub const PREFIX_NAME: i32 = 700;
pub const SUBSTRING_NAME: i32 = 500;
pub const WORD_BOUNDARY: i32 = 100;
pub const SHORT_NAME: i32 = 50;
pub const DEPTH_STEP: i32 = 20;
pub const DEPTH_MAX: i32 = 100;
pub const BUILD_DIR_PENALTY: i32 = -300;
pub const DIR_PENALTY: i32 = -50;

pub const RECENT_1D: i32 = 120;
pub const RECENT_7D: i32 = 80;
pub const RECENT_30D: i32 = 40;

pub const SHORT_NAME_MAX_CHARS: usize = 32;
const SECS_PER_DAY: u64 = 86_400;

/// 构建产物目录（小写比较，按路径段全等）。设计文档 §2.3 的固定清单。
pub const BUILD_DIRS: &[&str] = &["target", "node_modules", ".git", "dist", "build", "out"];

/// `search_files` / `search_text` / `recent_modified_files` 的排序模式。
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub enum RankMode {
    /// 相关性：score 降序，同分 path 升序（默认）。
    #[default]
    Relevance,
    /// 纯路径升序：复现 v5.14 的 `sort_by(path)` 行为（逃生口）。
    Path,
    /// 纯 mtime 降序，同分 path 升序。
    Recent,
}

impl RankMode {
    /// 缺省 / 未知值都按 `relevance`（schema_version 2 的默认形态）。
    pub fn parse(v: Option<&Value>) -> RankMode {
        match v.and_then(Value::as_str).map(str::trim) {
            Some(s) if s.eq_ignore_ascii_case("path") => RankMode::Path,
            Some(s) if s.eq_ignore_ascii_case("recent") => RankMode::Recent,
            _ => RankMode::Relevance,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            RankMode::Relevance => "relevance",
            RankMode::Path => "path",
            RankMode::Recent => "recent",
        }
    }
}

/// 路径里文件/目录名部分（最后一个 `/` 之后）。
pub fn file_name(path: &str) -> &str {
    match path.rfind('/') {
        Some(i) => &path[i + 1..],
        None => path,
    }
}

/// 去掉最后一个扩展名；隐藏文件（`.gitignore`）与无扩展名文件返回原名。
fn stem(name: &str) -> &str {
    match name.rfind('.') {
        Some(i) if i > 0 => &name[..i],
        _ => name,
    }
}

/// 路径层级深度：绝对路径里「根之外的目录层数」。
///
/// `F:/projects/rust-seek/src/mcp.rs` → 3；`F:/a.txt` → 0；`/home/a/x.rs` → 2。
/// 深度用于惩罚深层路径（同分时浅路径更可能是入口文件）。
pub fn path_depth(path: &str) -> usize {
    let slashes = path.matches('/').count();
    let rooted = path.starts_with('/')
        || (path.len() >= 2
            && path.as_bytes()[0].is_ascii_alphabetic()
            && path.as_bytes()[1] == b':');
    if rooted {
        slashes.saturating_sub(1)
    } else {
        slashes
    }
}

/// 路径里是否含构建产物目录段（仅用于「同名命中」的降权）。
pub fn is_build_dir(path: &str) -> bool {
    path.split('/').any(|seg| {
        let seg = seg.trim();
        BUILD_DIRS.iter().any(|b| seg.eq_ignore_ascii_case(b))
    })
}

/// 命中位置前一个字符是否是词边界（名字开头也算）。
fn at_word_boundary(s: &str, pos: usize) -> bool {
    if pos == 0 {
        return true;
    }
    s[..pos]
        .chars()
        .next_back()
        .map_or(false, |c| matches!(c, '-' | '_' | '.' | ' '))
}

/// 名称质量：返回（分值, 是否有任何字面量命中名字）。
fn name_quality(name: &str, terms: &[String]) -> (i32, bool) {
    if terms.is_empty() {
        return (0, false);
    }
    let name_l = name.to_lowercase();
    let stem_l = stem(name).to_lowercase();
    let mut best = 0i32;
    let mut boundary = false;
    for term in terms {
        let t = term.trim().to_lowercase();
        if t.is_empty() {
            continue;
        }
        let tier = if name_l == t || stem_l == t {
            EXACT_NAME
        } else if name_l.starts_with(&t) || stem_l.starts_with(&t) {
            PREFIX_NAME
        } else if name_l.contains(&t) || stem_l.contains(&t) {
            SUBSTRING_NAME
        } else {
            continue;
        };
        best = best.max(tier);
        if stem_l.starts_with(&t) || name_l.starts_with(&t) {
            boundary = true;
        }
        if let Some(pos) = name_l.find(&t) {
            if at_word_boundary(&name_l, pos) {
                boundary = true;
            }
        }
    }
    if best == 0 {
        return (0, false);
    }
    let mut q = best;
    if boundary {
        q += WORD_BOUNDARY;
    }
    if name.chars().count() <= SHORT_NAME_MAX_CHARS {
        q += SHORT_NAME;
    }
    (q, true)
}

/// 相关性评分（全确定、无随机；`now` 注入便于单测）。
///
/// - `name`：文件名（不含路径）；
/// - `path`：正斜杠完整路径；
/// - `mtime_unix`：0 表示时间未知（不吃时近性分）；
/// - `literal_terms`：正则/语法查询解析出的字面量词（可为空）。
pub fn score_hit(
    name: &str,
    path: &str,
    mtime_unix: u64,
    now: u64,
    is_dir: bool,
    literal_terms: &[String],
) -> i32 {
    let (name_q, name_hit) = name_quality(name, literal_terms);
    let mut score = name_q;
    // 深度惩罚：每层 −20，最多 −100。
    score -= (path_depth(path) as i32 * DEPTH_STEP).min(DEPTH_MAX);
    // 构建目录惩罚只在「同名命中」时生效：target/ 下一个同名产物不该压过源码。
    if name_hit && is_build_dir(path) {
        score += BUILD_DIR_PENALTY;
    }
    if is_dir {
        score += DIR_PENALTY;
    }
    if mtime_unix > 0 {
        let age = now.saturating_sub(mtime_unix);
        score += if age <= SECS_PER_DAY {
            RECENT_1D
        } else if age <= 7 * SECS_PER_DAY {
            RECENT_7D
        } else if age <= 30 * SECS_PER_DAY {
            RECENT_30D
        } else {
            0
        };
    }
    score
}

/// 按排序模式就地排序文件命中；同分一律 path 升序（确定性 tie-break）。
pub fn sort_files(entries: &mut [FileEntry], mode: RankMode, now: u64, terms: &[String]) {
    match mode {
        RankMode::Path => entries.sort_by(|a, b| a.path.cmp(&b.path)),
        RankMode::Recent => entries
            .sort_by(|a, b| b.mtime_unix.cmp(&a.mtime_unix).then_with(|| a.path.cmp(&b.path))),
        RankMode::Relevance => entries.sort_by_cached_key(|e| {
            (
                std::cmp::Reverse(score_hit(
                    file_name(&e.path),
                    &e.path,
                    e.mtime_unix,
                    now,
                    e.is_dir,
                    terms,
                )),
                e.path.clone(),
            )
        }),
    }
}

/// 同上，用于 `search_text` 的文件级命中（内容命中不参与名称质量）。
pub fn sort_text(entries: &mut [TextEntry], mode: RankMode, now: u64, terms: &[String]) {
    match mode {
        RankMode::Path => entries.sort_by(|a, b| a.path.cmp(&b.path)),
        RankMode::Recent => entries
            .sort_by(|a, b| b.mtime_unix.cmp(&a.mtime_unix).then_with(|| a.path.cmp(&b.path))),
        RankMode::Relevance => entries.sort_by_cached_key(|e| {
            (
                std::cmp::Reverse(score_hit(
                    file_name(&e.path),
                    &e.path,
                    e.mtime_unix,
                    now,
                    false,
                    terms,
                )),
                e.path.clone(),
            )
        }),
    }
}

/// 从正则里提取「纯字面量」词：只有 `index::safe_literal` 认可的模式才提取，
/// 否则返回空（正则含元字符 / 字符类 / 锚点时不猜语义）。
pub fn regex_literal_terms(re: &Regex) -> Vec<String> {
    if !crate::index::safe_literal(re) {
        return Vec::new();
    }
    let src = re.as_str();
    let mut out = String::with_capacity(src.len());
    let mut chars = src.chars();
    while let Some(c) = chars.next() {
        if c == '\\' {
            if let Some(escaped) = chars.next() {
                out.push(escaped);
            }
        } else {
            out.push(c);
        }
    }
    if out.trim().is_empty() {
        Vec::new()
    } else {
        vec![out]
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn terms(words: &[&str]) -> Vec<String> {
        words.iter().map(|s| s.to_string()).collect()
    }

    fn entry(path: &str, mtime: u64) -> FileEntry {
        FileEntry {
            path: path.to_string(),
            size: 1,
            is_dir: path.ends_with('/'),
            mtime_unix: mtime,
        }
    }

    #[test]
    fn exact_name_beats_build_dir_copy() {
        let now = 1_700_000_000;
        let src = score_hit("Cargo.toml", "F:/projects/rust-seek/Cargo.toml", 0, now, false, &terms(&["Cargo.toml"]));
        let build = score_hit("Cargo.toml", "F:/projects/rust-seek/target/debug/Cargo.toml", 0, now, false, &terms(&["Cargo.toml"]));
        assert!(src > build, "source {src} 应高于构建产物 {build}");
        // 精确名 1000 + 词边界 100 + 短名 50 - 深度 2×20 = 1110
        assert_eq!(src, 1110);
        // 构建目录多两层（-80）再吃 -300 构建目录惩罚
        assert_eq!(build, 1150 - 80 - 300);
    }

    #[test]
    fn prefix_and_substring_tiers_are_exclusive() {
        let now = 1_000_000;
        let p = score_hit("cargo_main.rs", "F:/a/cargo_main.rs", 0, now, false, &terms(&["cargo"]));
        let s = score_hit("my_cargo.rs", "F:/a/my_cargo.rs", 0, now, false, &terms(&["cargo"]));
        // 前缀 700 + 词边界(开头) 100 + 短名 50 - 深度 20 = 830
        assert_eq!(p, 830);
        // 子串 500 + 词边界(_ 后) 100 + 短名 50 - 深度 20 = 630
        assert_eq!(s, 630);
        assert!(p > s);
    }

    #[test]
    fn word_boundary_bonus_applies_after_separators() {
        let now = 1_000_000;
        let boundary = score_hit("my_foo.rs", "F:/a/my_foo.rs", 0, now, false, &terms(&["foo"]));
        let mid = score_hit("myfoo.rs", "F:/a/myfoo.rs", 0, now, false, &terms(&["foo"]));
        assert_eq!(boundary - mid, WORD_BOUNDARY);
    }

    #[test]
    fn short_name_bonus_only_for_short_names() {
        let now = 1_000_000;
        // 两者都是子串命中、都在 '_' 边界后，只差名字长度
        let short = score_hit("my_mid.rs", "F:/a/my_mid.rs", 0, now, false, &terms(&["mid"]));
        let long_name = format!("{}_mid.rs", "a".repeat(40));
        let long = score_hit(&long_name, &format!("F:/a/{long_name}"), 0, now, false, &terms(&["mid"]));
        assert_eq!(short - long, SHORT_NAME);
    }

    #[test]
    fn depth_penalty_is_capped() {
        assert_eq!(path_depth("F:/x.txt"), 0);
        assert_eq!(path_depth("F:/a/x.txt"), 1);
        assert_eq!(path_depth("F:/a/b/c/d/e/f/x.txt"), 6);
        let now = 1_000_000;
        let shallow = score_hit("x.txt", "F:/a/x.txt", 0, now, false, &[]);
        let deep = score_hit("x.txt", "F:/a/b/c/d/e/f/g/x.txt", 0, now, false, &[]);
        // 浅层已吃 1 层 -20，深层封顶 -100，差值 100-20
        assert_eq!(shallow - deep, DEPTH_MAX - DEPTH_STEP, "深度惩罚封顶 -100");
    }

    #[test]
    fn build_dir_penalty_requires_name_hit() {
        let now = 1_000_000;
        let hit = score_hit("foo.rs", "F:/p/target/foo.rs", 0, now, false, &terms(&["foo"]));
        let plain = score_hit("foo.rs", "F:/p/foo.rs", 0, now, false, &terms(&["foo"]));
        assert_eq!(plain - hit, 300 + DEPTH_STEP);
        // 没有字面量命中时不吃构建目录惩罚（只吃深度）
        let no_terms = score_hit("foo.rs", "F:/p/target/foo.rs", now, now, false, &[]);
        let no_terms_plain = score_hit("foo.rs", "F:/p/foo.rs", now, now, false, &[]);
        assert_eq!(no_terms_plain - no_terms, DEPTH_STEP);
    }

    #[test]
    fn directory_penalty_applies() {
        let now = 1_000_000;
        let f = score_hit("foo", "F:/p/foo", 0, now, false, &terms(&["foo"]));
        let d = score_hit("foo", "F:/p/foo", 0, now, true, &terms(&["foo"]));
        assert_eq!(f - d, -DIR_PENALTY);
    }

    #[test]
    fn recency_tiers_are_monotonic() {
        let now = 1_700_000_000u64;
        let day = |age: u64| score_hit("x.txt", "F:/x.txt", now - age, now, false, &[]);
        assert_eq!(day(60), RECENT_1D);
        assert_eq!(day(3 * SECS_PER_DAY), RECENT_7D);
        assert_eq!(day(20 * SECS_PER_DAY), RECENT_30D);
        assert_eq!(day(400 * SECS_PER_DAY), 0);
        // mtime 未知（0）时不吃时近性分
        assert_eq!(score_hit("x.txt", "F:/x.txt", 0, now, false, &[]), 0);
    }

    #[test]
    fn empty_terms_degrade_to_depth_and_recency() {
        let now = 1_700_000_000u64;
        let a = score_hit("anything.rs", "F:/a/anything.rs", now - 10, now, false, &[]);
        let b = score_hit("other.rs", "F:/a/other.rs", now - 10, now, false, &[]);
        assert_eq!(a, b, "无字面量时名称不参与打分");
        assert_eq!(a, RECENT_1D - DEPTH_STEP);
    }

    #[test]
    fn case_insensitive_and_cjk_exact_match() {
        let now = 1_000_000;
        let upper = score_hit("CARGO.TOML", "F:/a/CARGO.TOML", 0, now, false, &terms(&["cargo.toml"]));
        let exact = score_hit("cargo.toml", "F:/a/cargo.toml", 0, now, false, &terms(&["cargo.toml"]));
        assert_eq!(upper, exact);
        // 中文文件名按字符计长度，全等命中
        let cn = score_hit("测试文件.txt", "F:/a/测试文件.txt", 0, now, false, &terms(&["测试文件"]));
        assert_eq!(cn, EXACT_NAME + WORD_BOUNDARY + SHORT_NAME - DEPTH_STEP);
    }

    #[test]
    fn tie_breaks_on_path_ascending() {
        let now = 1_700_000_000u64;
        let mut files = vec![
            entry("F:/b/same.rs", now),
            entry("F:/a/same.rs", now),
            entry("F:/c/same.rs", now),
        ];
        sort_files(&mut files, RankMode::Relevance, now, &terms(&["same"]));
        let paths: Vec<&str> = files.iter().map(|f| f.path.as_str()).collect();
        assert_eq!(paths, vec!["F:/a/same.rs", "F:/b/same.rs", "F:/c/same.rs"]);
    }

    #[test]
    fn recent_mode_is_strict_mtime_desc_with_path_tiebreak() {
        let now = 1_700_000_000u64;
        let mut files = vec![
            entry("F:/b/old.rs", now - 500),
            entry("F:/a/new.rs", now),
            entry("F:/a/old.rs", now - 500),
        ];
        sort_files(&mut files, RankMode::Recent, now, &[]);
        let paths: Vec<&str> = files.iter().map(|f| f.path.as_str()).collect();
        assert_eq!(paths, vec!["F:/a/new.rs", "F:/a/old.rs", "F:/b/old.rs"]);
    }

    #[test]
    fn path_mode_is_plain_lexical_order() {
        let now = 1_700_000_000u64;
        let mut files = vec![entry("F:/b.rs", now), entry("F:/a.rs", now)];
        sort_files(&mut files, RankMode::Path, now, &terms(&["a"]));
        assert_eq!(files[0].path, "F:/a.rs");
        assert_eq!(files[1].path, "F:/b.rs");
    }

    #[test]
    fn rank_mode_parsing_is_lenient() {
        assert_eq!(RankMode::parse(None), RankMode::Relevance);
        assert_eq!(RankMode::parse(Some(&Value::String("PATH".to_string()))), RankMode::Path);
        assert_eq!(RankMode::parse(Some(&Value::String("recent".to_string()))), RankMode::Recent);
        assert_eq!(RankMode::parse(Some(&Value::String("garbage".to_string()))), RankMode::Relevance);
    }

    #[test]
    fn regex_literal_extraction_only_for_safe_literals() {
        let plain = Regex::new("cargo").unwrap();
        assert_eq!(regex_literal_terms(&plain), vec!["cargo".to_string()]);
        let escaped = Regex::new("main\\.rs").unwrap();
        assert_eq!(regex_literal_terms(&escaped), vec!["main.rs".to_string()]);
        let meta = Regex::new("cargo|other").unwrap();
        assert!(regex_literal_terms(&meta).is_empty());
        let wild = Regex::new("car.*").unwrap();
        assert!(regex_literal_terms(&wild).is_empty());
    }
}
