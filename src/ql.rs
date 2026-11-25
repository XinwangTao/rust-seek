//! Everything 风格查询语法：
//! - 空格 = AND（同一组内全部命中）
//! - `|`  = OR（任一组命中即可）
//! - `!term` / `-term` = NOT（该组内排除）
//! - `"a b"` = 短语（引号内的空格不分组）
//! - `*` / `?` = 通配符（整个词按名称/路径完全匹配；无通配符 = 子串匹配）
//! - 大小写默认不敏感（构造参数控制）

use std::borrow::Cow;

use regex::{Regex, RegexBuilder};

#[derive(Debug)]
pub struct Query {
    groups: Vec<Group>,
}

#[derive(Debug)]
struct Group {
    /// 组内必须全部命中的正向项（AND）
    positives: Vec<Term>,
    /// 组内命中任一即整组失败（NOT）
    negatives: Vec<Term>,
}

#[derive(Debug)]
enum Term {
    /// 无通配符：子串匹配。`lower` 预存小写形式，避免每个条目重复分配小写串。
    Literal {
        needle: String,
        lower: Option<String>,
        /// 含路径分隔符 → 匹配完整 path；否则只匹配 name
        path: bool,
    },
    /// 有通配符：编译成 `^...$` 正则，对目标串整体匹配。
    Pattern { re: Regex, path: bool },
    /// `ext:rs,toml`：按扩展名过滤（不含点、大小写不敏感）。
    Ext(Vec<String>),
}

/// `ext:` / `name:` / `path:` 字段前缀（Everything 宏的最小集）。
#[derive(Clone, Copy, PartialEq, Eq)]
enum Field {
    None,
    Ext,
    /// 强制只匹配文件名（跳过「含 / 就当路径」的推断）
    Name,
    /// 强制匹配完整路径
    Path,
}

/// 识别 `ext:` / `name:` / `path:` 前缀（仅限未加引号的词）。
/// 只认这三个已知前缀：`C:\x`、`C:/x` 这类盘符路径不会被误判成字段。
fn split_field(text: &str) -> (Field, &str) {
    if let Some(rest) = text.strip_prefix("ext:") {
        (Field::Ext, rest)
    } else if let Some(rest) = text.strip_prefix("name:") {
        (Field::Name, rest)
    } else if let Some(rest) = text.strip_prefix("path:") {
        (Field::Path, rest)
    } else {
        (Field::None, text)
    }
}

impl Query {
    /// 解析查询。空串/只有空白 → None。`case_sensitive` 控制匹配大小写。
    pub fn parse(input: &str, case_sensitive: bool) -> Option<Query> {
        if input.trim().is_empty() {
            return None;
        }
        let mut groups = Vec::new();
        for tokens in tokenize(input) {
            if tokens.is_empty() {
                continue; // 空组（如 `foo || bar` 的中间段）直接丢弃
            }
            let mut group = Group {
                positives: Vec::new(),
                negatives: Vec::new(),
            };
            for RawToken { neg, text, quoted } in tokens {
                // 引号内一律按字面量：`"ext:rs"` 找的就是带 ext: 前缀的名字
                let (field, body) = if quoted {
                    (Field::None, text.as_str())
                } else {
                    split_field(&text)
                };
                // `ext:rs,toml`：按扩展名过滤（不含点、大小写不敏感）
                if field == Field::Ext {
                    if let Some(term) = make_ext_term(body) {
                        if neg {
                            group.negatives.push(term);
                        } else {
                            group.positives.push(term);
                        }
                        continue;
                    }
                    // `ext:` 后面为空：当成被忽略的算子
                    continue;
                }
                // 含任一种分隔符就视为路径项；name:/path: 前缀可强制覆盖。
                let force_path = match field {
                    Field::Name => Some(false),
                    Field::Path => Some(true),
                    _ => None,
                };
                let is_path = force_path
                    .unwrap_or_else(|| body.contains('/') || body.contains('\\'));
                let text = if is_path { body.replace('\\', "/") } else { body.to_string() };
                // 引号内的内容一律按字面量处理：`"*.txt"` 找的就是带星号的文件名
                let wildcard = !quoted && (text.contains('*') || text.contains('?'));
                let term = make_term(text, wildcard, is_path, case_sensitive);
                if neg {
                    group.negatives.push(term);
                } else {
                    group.positives.push(term);
                }
            }
            // 只有被忽略的算子（单独的 `!`）不算一组
            if group.positives.is_empty() && group.negatives.is_empty() {
                continue;
            }
            groups.push(group);
        }
        if groups.is_empty() {
            None
        } else {
            Some(Query { groups })
        }
    }

    /// 查询是否为空（没有任何正向条件）。
    #[allow(dead_code)] // GUI/MCP 接线后使用；保留给调用方做「无正向条件」校验
    pub fn is_empty(&self) -> bool {
        self.groups.iter().all(|g| g.positives.is_empty())
    }

    /// 「能否退化成单条纯字面量子串查询」：只有一个组、一个非否定项、该项不含
    /// `*`/`?`/路径分隔符。返回该字面量，调用方可走已有的快速字面量索引路径。
    pub fn as_simple_literal(&self) -> Option<String> {
        if self.groups.len() != 1 {
            return None;
        }
        let group = &self.groups[0];
        if !group.negatives.is_empty() || group.positives.len() != 1 {
            return None;
        }
        match &group.positives[0] {
            // 引号短语里的 `*`/`?` 是字面量，但对「快速字面量路径」的调用方仍是通配符，
            // 为免误判，这类项一律不降级。
            Term::Literal { needle, path, .. }
                if !*path && !needle.contains('*') && !needle.contains('?') =>
            {
                Some(needle.clone())
            }
            _ => None,
        }
    }

    /// 判断一个条目是否命中。`name` 是文件名（不含路径），`path` 是正斜杠完整路径。
    /// 规则：不含路径分隔符（`/` 或 `\`）的项匹配 `name`；含分隔符的项匹配 `path`。
    /// 否定项：该组内命中任一否定项即整组失败。任一组（OR）通过即整体命中。
    pub fn matches(&self, name: &str, path: &str) -> bool {
        let mut ctx = MatchCtx {
            name,
            path,
            path_norm: None,
        };
        for group in &self.groups {
            if group.matches(&mut ctx) {
                return true;
            }
        }
        false
    }
}

impl Group {
    fn matches(&self, ctx: &mut MatchCtx<'_>) -> bool {
        for term in &self.negatives {
            if term.matches(ctx) {
                return false;
            }
        }
        for term in &self.positives {
            if !term.matches(ctx) {
                return false;
            }
        }
        true
    }
}

impl Term {
    fn matches(&self, ctx: &mut MatchCtx<'_>) -> bool {
        match self {
            Term::Literal {
                needle,
                lower,
                path,
            } => {
                let hay: &str = if *path {
                    ctx.normalized_path()
                } else {
                    ctx.name
                };
                match lower {
                    Some(lower) => contains_ci(hay, lower),
                    None => hay.contains(needle.as_str()),
                }
            }
            Term::Pattern { re, path } => {
                let hay: &str = if *path {
                    ctx.normalized_path()
                } else {
                    ctx.name
                };
                re.is_match(hay)
            }
            Term::Ext(exts) => {
                // 扩展名一律大小写不敏感（Windows 语义），与整体 case_sensitive 无关
                let Some((_, ext)) = ctx.name.rsplit_once('.') else {
                    return false;
                };
                let ext = ext.to_ascii_lowercase();
                exts.iter().any(|e| e == &ext)
            }
        }
    }
}

/// 匹配上下文：`path` 归一化是惰性的，纯名称查询完全不分配。
struct MatchCtx<'a> {
    name: &'a str,
    path: &'a str,
    path_norm: Option<Cow<'a, str>>,
}

impl<'a> MatchCtx<'a> {
    fn normalized_path(&mut self) -> &str {
        if self.path_norm.is_none() {
            self.path_norm = Some(if self.path.contains('\\') {
                Cow::Owned(self.path.replace('\\', "/"))
            } else {
                Cow::Borrowed(self.path)
            });
        }
        self.path_norm.as_deref().unwrap_or(self.path)
    }
}

/// 大小写不敏感的子串查找。ASCII 走字节窗口零分配；
/// 非 ASCII 才退回 Unicode 小写比较（代价可接受，且只发生在查询本身含非 ASCII 时）。
#[inline]
fn contains_ci(hay: &str, needle_lower: &str) -> bool {
    let needle = needle_lower.as_bytes();
    if needle.is_empty() {
        return true;
    }
    if needle_lower.is_ascii() {
        let hay = hay.as_bytes();
        if needle.len() > hay.len() {
            return false;
        }
        hay.windows(needle.len())
            .any(|w| w.eq_ignore_ascii_case(needle))
    } else {
        hay.to_lowercase().contains(needle_lower)
    }
}

fn make_term(text: String, wildcard: bool, path: bool, case_sensitive: bool) -> Term {    if wildcard {
        if let Some(re) = build_wildcard(&text, !case_sensitive) {
            return Term::Pattern { re, path };
        }
        // 正则构造失败（理论上不会发生）→ 退化成字面子串，绝不 panic
    }
    let lower = if case_sensitive {
        None
    } else {
        Some(text.to_lowercase())
    };
    Term::Literal {
        needle: text,
        lower,
        path,
    }
}

/// `ext:rs,toml` → 扩展名过滤项。空值（`ext:`）返回 None（当成被忽略的算子）。
/// 值里允许带前导点（`.rs`），分隔符支持逗号和分号。
fn make_ext_term(body: &str) -> Option<Term> {
    let mut exts: Vec<String> = body
        .split([',', ';'])
        .map(|s| s.trim().trim_start_matches('.').to_ascii_lowercase())
        .filter(|s| !s.is_empty())
        .collect();
    if exts.is_empty() {
        return None;
    }
    exts.sort_unstable();
    exts.dedup();
    Some(Term::Ext(exts))
}

/// 通配符 → 锚定正则。`*`/`?` 用 `[^/]` 系字符类，保证不跨越路径分隔符。
fn build_wildcard(pattern: &str, insensitive: bool) -> Option<Regex> {    let mut re = String::with_capacity(pattern.len() + 8);
    re.push('^');
    for ch in pattern.chars() {
        match ch {
            '*' => re.push_str("[^/]*"),
            '?' => re.push_str("[^/]"),
            _ => {
                let mut buf = [0u8; 4];
                re.push_str(&regex::escape(ch.encode_utf8(&mut buf)));
            }
        }
    }
    re.push('$');
    RegexBuilder::new(&re)
        .case_insensitive(insensitive)
        .build()
        .ok()
}

#[derive(Debug)]
struct RawToken {
    neg: bool,
    text: String,
    /// 来自引号短语：不再解释 `*`/`?`
    quoted: bool,
}

/// 一次扫描同时完成「按 `|` 分组」和「按空白切词」，避免先切分再重组的二次解析。
/// 引号是唯一能压住空白与 `|` 的状态；未闭合引号把剩余内容当最后一个词（宽容）。
fn tokenize(input: &str) -> Vec<Vec<RawToken>> {
    let mut groups: Vec<Vec<RawToken>> = vec![Vec::new()];
    let mut word = String::new();
    let mut phrase = String::new();
    let mut in_quote = false;
    let mut quote_neg = false;
    for ch in input.chars() {
        if in_quote {
            if ch == '"' {
                in_quote = false;
                push_phrase(groups.last_mut(), &mut phrase, quote_neg);
                quote_neg = false;
            } else {
                phrase.push(ch);
            }
            continue;
        }
        match ch {
            '"' => {
                // `!"a b"` 的 `!` 要否定整个短语，所以先不把它当独立词收走
                if word == "!" || word == "-" {
                    quote_neg = true;
                    word.clear();
                } else {
                    push_word(groups.last_mut(), &mut word);
                }
                in_quote = true;
                phrase.clear();
            }
            '|' => {
                push_word(groups.last_mut(), &mut word);
                groups.push(Vec::new());
            }
            c if c.is_whitespace() => push_word(groups.last_mut(), &mut word),
            _ => word.push(ch),
        }
    }
    push_word(groups.last_mut(), &mut word);
    if in_quote {
        push_phrase(groups.last_mut(), &mut phrase, quote_neg);
    }
    groups
}

fn push_word(group: Option<&mut Vec<RawToken>>, word: &mut String) {
    if let Some(group) = group {
        if word.is_empty() {
            return;
        }
        let text = std::mem::take(word);
        let (neg, body) = split_negation(&text);
        if body.is_empty() {
            return; // 单独的 `!`/`-`：没有可排除的内容，直接忽略
        }
        group.push(RawToken {
            neg,
            text: body.to_string(),
            quoted: false,
        });
    }
}

fn push_phrase(group: Option<&mut Vec<RawToken>>, phrase: &mut String, neg: bool) {
    if let Some(group) = group {
        let text = std::mem::take(phrase);
        if !text.is_empty() {
            group.push(RawToken {
                neg,
                text,
                quoted: true,
            });
        }
    }
}

fn split_negation(text: &str) -> (bool, &str) {
    if let Some(rest) = text.strip_prefix('!') {
        (true, rest)
    } else if let Some(rest) = text.strip_prefix('-') {
        (true, rest)
    } else {
        (false, text)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn q(s: &str) -> Query {
        Query::parse(s, false).expect("查询应可解析")
    }

    fn hit(query: &str, name: &str) -> bool {
        q(query).matches(name, "")
    }

    #[test]
    fn phrase_keeps_inner_spaces() {
        let query = q("\"foo bar\"");
        assert!(query.matches("my foo bar.txt", ""));
        // 短语不跨 `_`，而空格 AND 可以
        assert!(!query.matches("foo_bar.txt", ""));
        assert!(q("foo bar").matches("foo_bar.txt", ""));
        // 引号内的 `|` 不是分组
        assert!(q("\"a|b\"").matches("x a|b y", ""));
        assert!(!q("\"a|b\"").matches("x a y", ""));
    }

    #[test]
    fn phrase_unterminated_and_nested_quotes() {
        let query = Query::parse("\"foo bar", false).expect("未闭合引号也要能解析");
        assert!(query.matches("a foo bar", ""));
        // 嵌套引号只是被切成多个词，不 panic
        assert!(Query::parse("\"a \"b\" c\"", false).is_some());
        assert!(Query::parse("\"\"", false).is_none());
    }

    #[test]
    fn wildcard_star_and_question() {
        assert!(hit("report*.pdf", "report2024.pdf"));
        assert!(hit("report*.pdf", "report.pdf"));
        assert!(hit("report*.pdf", "REPORT2024.PDF"));
        assert!(!hit("report*.pdf", "xreport2024.pdf"));
        assert!(!hit("report*.pdf", "report2024.pdf.bak"));

        assert!(hit("a?c.txt", "abc.txt"));
        assert!(!hit("a?c.txt", "ac.txt"));
        assert!(!hit("a?c.txt", "abbc.txt"));

        // 正则元字符按字面量转义
        assert!(hit("a+b*.txt", "a+b1.txt"));
        assert!(!hit("a+b*.txt", "aab1.txt"));
    }

    #[test]
    fn wildcard_anchors_whole_string() {
        assert!(hit("*mid*", "xmidy"));
        // 无通配符走子串，仍然命中
        assert!(hit("mid", "xmidy"));
        assert!(q("*.md").matches("README.md", ""));
        assert!(!q("*.md").matches("README.md.bak", ""));
        // `*` 不跨 `/`
        assert!(!q("*.md").matches("a/b.md", ""));
        // `?` 不跨 `/`
        assert!(!q("a?c").matches("a/c", ""));
    }

    #[test]
    fn wildcard_case_insensitive_by_default() {
        assert!(q("*.TXT").matches("a.txt", ""));
        assert!(!Query::parse("*.TXT", true)
            .unwrap()
            .matches("a.txt", ""));
    }

    #[test]
    fn or_groups() {
        let query = q("foo bar | baz");
        assert!(query.matches("fooXbar", ""));
        assert!(query.matches("baz", ""));
        assert!(!query.matches("fooX", ""));
        assert!(!query.matches("bar", ""));
        assert!(!query.matches("qux", ""));
    }

    #[test]
    fn negation_bang_and_dash_are_equivalent() {
        let bang = q("!tmp");
        let dash = q("-tmp");
        for name in ["a.txt", "mytmp.log", "Tmp.md", "totally.txt"] {
            assert_eq!(bang.matches(name, ""), dash.matches(name, ""));
        }
        assert!(bang.matches("a.txt", ""));
        assert!(!bang.matches("mytmp.log", ""));
        assert!(!bang.matches("Tmp.md", ""));
    }

    #[test]
    fn negation_with_wildcard() {
        let query = q("!tmp *.log");
        assert!(query.matches("app.log", ""));
        assert!(!query.matches("tmp.log", ""));
        assert!(!query.matches("app.txt", ""));
        // 前缀否定作用于整短语
        assert!(!q("!\"foo bar\"").matches("a foo bar b", ""));
        assert!(q("!\"foo bar\"").matches("a foo b", ""));
    }

    #[test]
    fn negation_only_group_matches_everything_else() {
        let query = q("!tmp");
        assert!(query.matches("a.txt", ""));
        assert!(!query.matches("tmp", ""));
        assert!(query.is_empty());
    }

    #[test]
    fn whitespace_and_empty_input() {
        assert!(Query::parse("", false).is_none());
        assert!(Query::parse("   ", false).is_none());
        assert!(Query::parse("\t\n", false).is_none());
        assert!(Query::parse("|", false).is_none());
        assert!(Query::parse("  |  | ", false).is_none());

        let query = q("  foo\t\tbar   baz  ");
        assert!(query.matches("xfooxbarxbazx", ""));
        assert!(!query.matches("xfooxbazx", ""));
    }

    #[test]
    fn case_sensitivity_flag() {
        assert!(q("foo.txt").matches("Foo.TXT", ""));
        assert!(Query::parse("Foo", true).unwrap().matches("xFooY", ""));
        assert!(!Query::parse("Foo", true).unwrap().matches("foo", ""));
        assert!(!Query::parse("foo", true).unwrap().matches("Foo", ""));
    }

    #[test]
    fn as_simple_literal_rules() {
        assert_eq!(
            Query::parse("Cargo.toml", false)
                .unwrap()
                .as_simple_literal(),
            Some("Cargo.toml".to_string())
        );
        assert_eq!(
            Query::parse("*.toml", false).unwrap().as_simple_literal(),
            None
        );
        assert_eq!(
            Query::parse("foo bar", false).unwrap().as_simple_literal(),
            None
        );
        assert_eq!(
            Query::parse("!foo", false).unwrap().as_simple_literal(),
            None
        );
        assert_eq!(
            Query::parse("a/b", false).unwrap().as_simple_literal(),
            None
        );
        assert_eq!(
            Query::parse("foo | foo", false)
                .unwrap()
                .as_simple_literal(),
            None
        );
        assert_eq!(
            Query::parse("foo !bar", false)
                .unwrap()
                .as_simple_literal(),
            None
        );
        assert_eq!(
            Query::parse("\"foo bar\"", false)
                .unwrap()
                .as_simple_literal(),
            Some("foo bar".to_string())
        );
    }

    #[test]
    fn path_terms_match_full_path() {
        let query = q("docs/report");
        assert!(query.matches("report.md", "D:/x/docs/report.md"));
        // 名称字段不参与路径项匹配
        assert!(!query.matches("docs/report", "D:/x/other.md"));

        // 反斜杠写法与正斜杠等价
        assert!(q(r"docs\report").matches("report.md", "D:/x/docs/report.md"));

        let neg = q("!node_modules/");
        assert!(!neg.matches("x.js", "D:/p/node_modules/x.js"));
        assert!(neg.matches("x.js", "D:/p/src/x.js"));
    }

    #[test]
    fn path_wildcard_does_not_cross_separator() {
        let query = q("a/*.md");
        assert!(query.matches("x.md", "a/x.md"));
        assert!(!query.matches("x.md", "a/x/y.md"));
        // 整条路径锚定，不做子串匹配
        assert!(!query.matches("x.md", "D:/a/x.md"));
    }

    #[test]
    fn lone_operators_are_tolerated() {
        assert!(Query::parse("!", false).is_none());
        assert!(Query::parse("-", false).is_none());
        assert!(Query::parse("! | -", false).is_none());

        let query = q("foo | !");
        assert!(query.matches("foo", ""));
        assert!(!query.matches("bar", ""));

        // 多余的 `!` 当字面量参与取反：`!!` = NOT "!"，不 panic
        assert!(q("!!").matches("ab", ""));
        assert!(!q("!!").matches("a!b", ""));
    }

    #[test]
    fn empty_groups_are_ignored() {
        let query = q("foo || bar");
        assert!(query.matches("foo", ""));
        assert!(query.matches("bar", ""));
        assert!(!query.matches("baz", ""));
        assert_eq!(q("| foo |").as_simple_literal(), Some("foo".to_string()));
    }

    /// `ext:` 宏：按扩展名过滤（不含点、大小写不敏感、可逗号并列）。
    #[test]
    fn ext_field_filters_by_extension() {
        let query = q("ext:rs");
        assert!(query.matches("main.rs", ""));
        assert!(query.matches("MAIN.RS", ""), "扩展名过滤应大小写不敏感");
        assert!(!query.matches("main.txt", ""));
        assert!(!query.matches("noext", ""), "没有扩展名不应命中");
        // 多扩展名 + 前导点容错
        let query = q("ext:.rs,toml");
        assert!(query.matches("a.rs", ""));
        assert!(query.matches("a.toml", ""));
        assert!(!query.matches("a.md", ""));
        // 与其他条件组合：文件名含 foo 且扩展名 rs
        let query = q("foo ext:rs");
        assert!(query.matches("foo.rs", ""));
        assert!(!query.matches("foo.md", ""));
        assert!(!query.matches("bar.rs", ""));
        // 取反
        let query = q("ext:log !tmp");
        assert!(query.matches("app.log", ""));
        assert!(!query.matches("tmp.log", ""));
        // `ext:` 空值当成被忽略的算子
        assert_eq!(q("foo ext:").as_simple_literal(), Some("foo".to_string()));
        // as_simple_literal 不降级扩展名过滤
        assert_eq!(q("ext:rs").as_simple_literal(), None);
    }

    /// `name:` / `path:` 宏：强制匹配文件名或完整路径。
    #[test]
    fn name_and_path_field_prefixes() {
        let name_forced = q("name:docs");
        assert!(name_forced.matches("docs", "D:/x/other/docs2? no"));
        assert!(!name_forced.matches("other.txt", "D:/docs/other.txt"));

        let path_forced = q("path:docs/report");
        assert!(path_forced.matches("report.md", "D:/x/docs/report.md"));
        assert!(!path_forced.matches("docs_report", "D:/x/docs_report"));

        // 盘符路径不能被误判成字段
        let drive = q("C:/x/y");
        assert!(drive.matches("y", "C:/x/y"));

        // 引号里不当字段解析
        let quoted = q("\"ext:rs\"");
        assert!(quoted.matches("ext:rs", ""));
        assert!(!quoted.matches("a.rs", ""));
    }
}

impl crate::index::ItemMatcher for Query {
    fn matches(&self, name: &str, path: &str) -> bool {
        Query::matches(self, name, path)
    }
}
