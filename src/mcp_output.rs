//! M3（T3.1 / T3.2）MCP 输出契约 v2 的渲染层。
//!
//! 这一层只做「结果集合 → 文本」的纯变换，不碰索引与文件系统，所以能单测：
//!
//! - **两种编码**：`compact`（按父目录分组，文件名用短元组）与 `full`（v5.14 结构，
//!   逐字段兼容的逃生口）；顶层统一带 `schema_version: 2` 与 `mode`。
//! - **字节预算**：`max_output_chars` 硬上限，按完整条目/完整目录分组裁切，绝不切断
//!   UTF-8 字符或 JSON；被裁时带 `truncated: true`、`truncate_reason` 与 `next_cursor`。
//! - **无状态游标**：`next_cursor` = base64url(JSON{v, tool, offset, n_total_hint,
//!   params_fp, issued_unix, q})，服务端不存分页状态，300 s 过期。
//!
//! 兼容口径见 docs/optimization/M3-ai-native.md `2.0/`2.1/`2.2。

use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};
use std::time::{Duration, UNIX_EPOCH};

/// 输出契约版本（顶层 `schema_version`）。
pub const SCHEMA_VERSION: u64 = 2;
/// 游标有效期（秒）。超过即 `E_CURSOR_EXPIRED`。
pub const CURSOR_TTL_SECS: u64 = 300;
/// `max_output_chars` 的硬上限；`0` 表示不限（仅调试用）。
pub const MAX_OUTPUT_CHARS: usize = 200_000;

// ---------- 输出模式 ----------

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum OutputMode {
    Compact,
    Full,
}

impl OutputMode {
    /// 缺省 / 未知值都按 `compact`（schema_version 2 的默认形态）。
    pub fn parse(v: Option<&Value>) -> OutputMode {
        match v.and_then(Value::as_str) {
            Some(s) if s.eq_ignore_ascii_case("full") => OutputMode::Full,
            _ => OutputMode::Compact,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            OutputMode::Compact => "compact",
            OutputMode::Full => "full",
        }
    }
}

// ---------- 中立条目（mcp.rs 只负责把索引/遍历命中转成这两类） ----------

/// `search_files` 的一条命中。`mtime_unix == 0` 表示时间未知（full 里 `modified: null`）。
#[derive(Clone, Debug)]
pub struct FileEntry {
    pub path: String,
    pub size: u64,
    pub is_dir: bool,
    pub mtime_unix: u64,
}

/// `search_text` 的一条命中。
#[derive(Clone, Debug)]
pub struct TextEntry {
    pub path: String,
    pub size: u64,
    pub mtime_unix: u64,
    pub match_count: usize,
    /// `(1-based 行号, 行文本)`，长度不超过 max_matches_per_file。
    pub matches: Vec<(usize, String)>,
}

// ---------- 渲染上下文 ----------

#[derive(Clone, Debug)]
pub struct RenderCtx<'a> {
    pub mode: OutputMode,
    /// UTF-8 字节上限；`0` = 不限。
    pub max_chars: usize,
    /// 本次从第几条（按 path 排序后的 0-based 下标）开始输出；cursor 续查时非 0。
    pub start: usize,
    pub tool: &'a str,
    pub params_fp: &'a str,
    pub issued_unix: u64,
    /// 写入 next_cursor 的规范化查询参数（续查时以 token 内为准）。
    pub query: Option<&'a Value>,
    /// 调用方已知的截断（max_results / timed_out / budget）；预算截断优先级更高。
    pub force_truncated: bool,
    pub force_reason: Option<&'a str>,
    /// 本次查询与 cursor 记录的命中总数不同（索引在两次调用间刷新）。
    pub snapshot_changed: bool,
    /// 调用方已按业务排序（T3.3 relevance/recent）排好序：渲染层不再按 path 重排。
    pub preserve_order: bool,
}

impl<'a> RenderCtx<'a> {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        tool: &'a str,
        mode: OutputMode,
        max_chars: usize,
        start: usize,
        params_fp: &'a str,
        issued_unix: u64,
        query: Option<&'a Value>,
    ) -> Self {
        RenderCtx {
            mode,
            max_chars,
            start,
            tool,
            params_fp,
            issued_unix,
            query,
            force_truncated: false,
            force_reason: None,
            snapshot_changed: false,
            preserve_order: false,
        }
    }

    /// 保持调用方给定的条目顺序（T3.3 相关性/时近性排序），渲染层不再按 path 重排。
    pub fn preserve(mut self) -> Self {
        self.preserve_order = true;
        self
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RenderError {
    /// 头部（含游标）占满预算，连一条条目也放不下。
    TooSmall {
        cap: usize,
        header_len: usize,
        min_needed: usize,
    },
}

// ---------- 顶层渲染 ----------

/// 渲染 `search_files` 结果（compact → `dirs`，full → `files`）。
pub fn render_files(
    head: &Map<String, Value>,
    entries: &[FileEntry],
    ctx: &RenderCtx,
) -> Result<String, RenderError> {
    let mut sorted: Vec<FileEntry> = entries.to_vec();
    if !ctx.preserve_order {
        sorted.sort_by(|a, b| a.path.cmp(&b.path));
    }
    render(head, &sorted, ctx, |items: &[FileEntry], s: usize, e: usize| match ctx.mode {
        OutputMode::Full => ("files", Value::Array(items[s..e].iter().map(full_file_value).collect())),
        OutputMode::Compact => (
            "dirs",
            group_compact(&items[s..e], |f| f.path.as_str(), compact_file_tuple),
        ),
    })
}

/// 渲染 `search_text` 结果（compact/full 都用 `files` 字段名）。
pub fn render_text(
    head: &Map<String, Value>,
    entries: &[TextEntry],
    ctx: &RenderCtx,
) -> Result<String, RenderError> {
    let mut sorted: Vec<TextEntry> = entries.to_vec();
    if !ctx.preserve_order {
        sorted.sort_by(|a, b| a.path.cmp(&b.path));
    }
    render(head, &sorted, ctx, |items: &[TextEntry], s: usize, e: usize| match ctx.mode {
        OutputMode::Full => ("files", Value::Array(items[s..e].iter().map(full_text_value).collect())),
        OutputMode::Compact => (
            "dirs",
            group_compact(&items[s..e], |t| t.path.as_str(), compact_text_tuple),
        ),
    })
}

/// 渲染骨架：先尝试整页，超预算则在条目边界上二分出最大可放下的前缀。
fn render<T, F>(head: &Map<String, Value>, sorted: &[T], ctx: &RenderCtx, body: F) -> Result<String, RenderError>
where
    F: Fn(&[T], usize, usize) -> (&'static str, Value),
{
    let total = sorted.len();
    let start = ctx.start.min(total);

    let assemble = |end: usize, truncated: bool, cursor: Option<String>, reason: Option<&str>| -> String {
        let (key, value) = body(sorted, start, end);
        let mut m = head.clone();
        m.insert("schema_version".to_string(), json!(SCHEMA_VERSION));
        m.insert("mode".to_string(), json!(ctx.mode.as_str()));
        m.insert("count".to_string(), json!(end - start));
        m.insert("total_count".to_string(), json!(total));
        m.insert("truncated".to_string(), json!(truncated));
        if let Some(r) = reason {
            m.insert("truncate_reason".to_string(), json!(r));
        }
        m.insert(
            "next_cursor".to_string(),
            cursor.map(Value::String).unwrap_or(Value::Null),
        );
        if ctx.snapshot_changed {
            m.insert("cursor_snapshot_changed".to_string(), json!(true));
        }
        m.insert(key.to_string(), value);
        Value::Object(m).to_string()
    };

    let page_cursor = |end: usize| {
        encode_cursor(
            ctx.tool,
            end,
            total,
            ctx.params_fp,
            ctx.issued_unix,
            ctx.query,
        )
    };

    // 预算不限：整页输出。
    if ctx.max_chars == 0 {
        return Ok(assemble(
            total,
            ctx.force_truncated,
            None,
            ctx.force_reason,
        ));
    }

    // 整页放得下：不截断。
    let full = assemble(total, ctx.force_truncated, None, ctx.force_reason);
    if full.len() <= ctx.max_chars {
        return Ok(full);
    }

    // 需要按预算裁：截断页必然带 next_cursor（尾部更长），在 [start+1, total-1] 上长度单调。
    if total > start {
        let mut lo = start + 1;
        let mut hi = total.saturating_sub(1);
        let mut best: Option<usize> = None;
        while lo <= hi {
            let mid = lo + (hi - lo) / 2;
            let probe = assemble(
                mid,
                true,
                Some(page_cursor(mid)),
                Some("max_output_chars"),
            );
            if probe.len() <= ctx.max_chars {
                best = Some(mid);
                lo = mid + 1;
            } else if mid <= start {
                break;
            } else {
                hi = mid - 1;
            }
        }
        if let Some(end) = best {
            return Ok(assemble(
                end,
                true,
                Some(page_cursor(end)),
                Some("max_output_chars"),
            ));
        }
    }

    // 连「头部 / 一条条目」都放不下：结构化 E_OUTPUT_TOO_SMALL 由调用方映射。
    let header_len = assemble(start, ctx.force_truncated, None, ctx.force_reason).len();
    let probe_end = (start + 1).min(total);
    let min_needed = assemble(
        probe_end,
        true,
        Some(page_cursor(probe_end)),
        Some("max_output_chars"),
    )
    .len();
    Err(RenderError::TooSmall {
        cap: ctx.max_chars,
        header_len,
        min_needed,
    })
}

// ---------- 条目 → JSON ----------

fn split_parent(path: &str) -> (&str, &str) {
    match path.rfind('/') {
        Some(i) => (&path[..i], &path[i + 1..]),
        None => ("", path),
    }
}

/// 完整路径还原口径：`dir.path + "/" + name`（与 searcher 的显示路径一致，正斜杠）。
pub fn join_parent(dir: &str, name: &str) -> String {
    if dir.is_empty() {
        name.to_string()
    } else {
        format!("{dir}/{name}")
    }
}

fn full_file_value(f: &FileEntry) -> Value {
    json!({
        "path": f.path,
        "size": f.size,
        "is_dir": f.is_dir,
        "modified": fmt_mtime_unix(f.mtime_unix),
    })
}

fn compact_file_tuple(f: &FileEntry) -> Value {
    let (_, name) = split_parent(&f.path);
    json!([
        name,
        f.size,
        f.mtime_unix,
        if f.is_dir { "d" } else { "f" }
    ])
}

fn full_text_value(t: &TextEntry) -> Value {
    let matches: Vec<Value> = t
        .matches
        .iter()
        .map(|(line, text)| json!({ "line": line, "text": text }))
        .collect();
    json!({
        "path": t.path,
        "match_count": t.match_count,
        "matches": matches,
    })
}

fn compact_text_tuple(t: &TextEntry) -> Value {
    let (_, name) = split_parent(&t.path);
    let matches: Vec<Value> = t
        .matches
        .iter()
        .map(|(line, text)| json!([line, text]))
        .collect();
    json!([name, t.size, t.mtime_unix, t.match_count, matches])
}

/// 按父目录分组（输入必须已按 path 升序）：目录前缀只出现一次。
fn group_compact<T, P, V>(items: &[T], path: P, mk: V) -> Value
where
    P: Fn(&T) -> &str,
    V: Fn(&T) -> Value,
{
    let mut groups: Vec<(String, Vec<Value>)> = Vec::new();
    for it in items {
        let (dir, _) = split_parent(path(it));
        match groups.last_mut() {
            Some((d, files)) if d.as_str() == dir => files.push(mk(it)),
            _ => groups.push((dir.to_string(), vec![mk(it)])),
        }
    }
    let dirs: Vec<Value> = groups
        .into_iter()
        .map(|(p, files)| json!({ "path": p, "files": files }))
        .collect();
    Value::Array(dirs)
}

/// mtime（unix 秒，0=未知）→ v5.14 full 里的本地时间字符串。
pub fn fmt_mtime_unix(secs: u64) -> Option<String> {
    if secs == 0 {
        return None;
    }
    let t = UNIX_EPOCH + Duration::from_secs(secs);
    let dt: chrono::DateTime<chrono::Local> = t.into();
    Some(dt.format("%Y-%m-%d %H:%M").to_string())
}

// ---------- 无状态游标 ----------

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CursorError {
    /// base64url / JSON 结构不合法（含被篡改的字段）。
    Malformed,
    /// token 是别的工具的。
    WrongTool,
    /// 超过 CURSOR_TTL_SECS。
    Expired,
    /// token 内的查询指纹与本次参数不一致（由调用方判定后使用）。
    FingerprintMismatch,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CursorData {
    pub offset: usize,
    pub n_total_hint: usize,
    pub params_fp: String,
    pub issued_unix: u64,
    /// 自包含的规范化查询参数（存在时续查完全以 token 为准）。
    pub query: Option<Value>,
}

/// `params_fp`：规范化查询参数的 SHA-256 前 8 字节 hex。
pub fn params_fingerprint(canonical: &str) -> String {
    let mut h = Sha256::new();
    h.update(canonical.as_bytes());
    let digest = h.finalize();
    digest[..8].iter().map(|b| format!("{b:02x}")).collect()
}

/// 编码分页游标（base64url，无填充；无状态，服务端不需要存任何分页状态）。
pub fn encode_cursor(
    tool: &str,
    offset: usize,
    n_total_hint: usize,
    params_fp: &str,
    issued_unix: u64,
    query: Option<&Value>,
) -> String {
    let mut m = Map::new();
    m.insert("v".to_string(), json!(1));
    m.insert("tool".to_string(), json!(tool));
    m.insert("offset".to_string(), json!(offset));
    m.insert("n_total_hint".to_string(), json!(n_total_hint));
    m.insert("params_fp".to_string(), json!(params_fp));
    m.insert("issued_unix".to_string(), json!(issued_unix));
    if let Some(q) = query {
        m.insert("q".to_string(), q.clone());
    }
    let text = Value::Object(m).to_string();
    b64url_encode(text.as_bytes())
}

/// 解码并校验分页游标（结构 / 工具名 / 300 s 有效期；指纹比对由调用方做）。
pub fn decode_cursor(token: &str, tool: &str, now_unix: u64) -> Result<CursorData, CursorError> {
    if token.len() > 64 * 1024 {
        return Err(CursorError::Malformed);
    }
    let raw = b64url_decode(token.trim()).ok_or(CursorError::Malformed)?;
    let text = String::from_utf8(raw).map_err(|_| CursorError::Malformed)?;
    let v: Value = serde_json::from_str(&text).map_err(|_| CursorError::Malformed)?;
    if v.get("v").and_then(Value::as_u64) != Some(1) {
        return Err(CursorError::Malformed);
    }
    if v.get("tool").and_then(Value::as_str) != Some(tool) {
        return Err(CursorError::WrongTool);
    }
    let offset = v
        .get("offset")
        .and_then(Value::as_u64)
        .ok_or(CursorError::Malformed)? as usize;
    let n_total_hint = v
        .get("n_total_hint")
        .and_then(Value::as_u64)
        .ok_or(CursorError::Malformed)? as usize;
    let params_fp = v
        .get("params_fp")
        .and_then(Value::as_str)
        .ok_or(CursorError::Malformed)?
        .to_string();
    let issued_unix = v
        .get("issued_unix")
        .and_then(Value::as_u64)
        .ok_or(CursorError::Malformed)?;
    if now_unix.saturating_sub(issued_unix) > CURSOR_TTL_SECS {
        return Err(CursorError::Expired);
    }
    Ok(CursorData {
        offset,
        n_total_hint,
        params_fp,
        issued_unix,
        query: v.get("q").cloned(),
    })
}

const B64URL: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";

fn b64url_encode(data: &[u8]) -> String {
    let mut out = String::with_capacity((data.len() + 2) / 3 * 4);
    for chunk in data.chunks(3) {
        let b0 = chunk[0] as u32;
        let b1 = chunk.get(1).copied().unwrap_or(0) as u32;
        let b2 = chunk.get(2).copied().unwrap_or(0) as u32;
        out.push(B64URL[(b0 >> 2) as usize] as char);
        out.push(B64URL[(((b0 & 0b11) << 4) | (b1 >> 4)) as usize] as char);
        if chunk.len() > 1 {
            out.push(B64URL[(((b1 & 0b1111) << 2) | (b2 >> 6)) as usize] as char);
        }
        if chunk.len() > 2 {
            out.push(B64URL[(b2 & 0b111111) as usize] as char);
        }
    }
    out
}

fn b64url_decode(s: &str) -> Option<Vec<u8>> {
    let mut out = Vec::with_capacity(s.len() / 4 * 3 + 3);
    let mut acc: u32 = 0;
    let mut bits: u32 = 0;
    for ch in s.bytes() {
        let val = match ch {
            b'A'..=b'Z' => ch - b'A',
            b'a'..=b'z' => ch - b'a' + 26,
            b'0'..=b'9' => ch - b'0' + 52,
            b'-' => 62,
            b'_' => 63,
            _ => return None,
        } as u32;
        acc = (acc << 6) | val;
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push(((acc >> bits) & 0xFF) as u8);
        }
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixed_mtime(i: u64) -> u64 {
        // 2025-11-30 附近，秒级；本地时区格式化后 full 的 modified 可还原。
        1_764_400_000 + i * 60
    }

    fn file_fixture() -> Vec<FileEntry> {
        let mut v = Vec::new();
        for dir in ["F:/projects/rust-seek", "F:/projects/rust-seek/src"] {
            for i in 0..5u64 {
                v.push(FileEntry {
                    path: format!("{dir}/file{i}.rs"),
                    size: 100 + i,
                    is_dir: false,
                    mtime_unix: fixed_mtime(i),
                });
            }
        }
        v.push(FileEntry {
            path: "F:/projects/rust-seek/src/bin".to_string(),
            size: 0,
            is_dir: true,
            mtime_unix: fixed_mtime(9),
        });
        // 故意打乱顺序：渲染层必须自己按 path 排序。
        v.reverse();
        v
    }

    fn head() -> Map<String, Value> {
        json!({
            "pattern": "file",
            "roots": ["F:/projects/rust-seek"],
            "source": "walk",
            "timed_out": false,
            "elapsed_ms": 1,
        })
        .as_object()
        .cloned()
        .unwrap()
    }

    fn ctx(mode: OutputMode, max_chars: usize) -> RenderCtx<'static> {
        RenderCtx::new(
            "search_files",
            mode,
            max_chars,
            0,
            "0123456789abcdef",
            1_764_500_000,
            None,
        )
    }

    /// 把 compact 的 dirs 展开回 (path,size,is_dir,mtime)。
    fn expand_compact(doc: &Value) -> Vec<(String, u64, bool, u64)> {
        let mut out = Vec::new();
        for dir in doc["dirs"].as_array().expect("dirs") {
            let d = dir["path"].as_str().unwrap();
            for f in dir["files"].as_array().unwrap() {
                let name = f[0].as_str().unwrap();
                out.push((
                    join_parent(d, name),
                    f[1].as_u64().unwrap(),
                    f[3].as_str() == Some("d"),
                    f[2].as_u64().unwrap(),
                ));
            }
        }
        out
    }

    /// 把 full 的 files 展开回 (path,size,is_dir,modified)。
    fn expand_full(doc: &Value) -> Vec<(String, u64, bool, String)> {
        let mut out = Vec::new();
        for f in doc["files"].as_array().expect("files") {
            out.push((
                f["path"].as_str().unwrap().to_string(),
                f["size"].as_u64().unwrap(),
                f["is_dir"].as_bool().unwrap(),
                f["modified"].as_str().unwrap_or("").to_string(),
            ));
        }
        out
    }

    #[test]
    fn compact_and_full_are_lossless() {
        let files = file_fixture();
        let compact_doc: Value = serde_json::from_str(
            &render_files(&head(), &files, &ctx(OutputMode::Compact, 0)).unwrap(),
        )
        .unwrap();
        let full_doc: Value =
            serde_json::from_str(&render_files(&head(), &files, &ctx(OutputMode::Full, 0)).unwrap())
                .unwrap();
        assert_eq!(compact_doc["schema_version"], json!(2));
        assert_eq!(compact_doc["mode"], json!("compact"));
        assert_eq!(full_doc["schema_version"], json!(2));
        assert_eq!(full_doc["mode"], json!("full"));

        let compact = expand_compact(&compact_doc);
        let full = expand_full(&full_doc);
        assert_eq!(compact.len(), full.len());
        assert_eq!(compact_doc["count"], json!(files.len()));
        assert_eq!(compact_doc["total_count"], json!(files.len()));

        let mut a: Vec<_> = compact
            .iter()
            .map(|(p, s, d, m)| (p.clone(), *s, *d, fmt_mtime_unix(*m).unwrap_or_default()))
            .collect();
        let mut b: Vec<_> = full
            .iter()
            .map(|(p, s, d, m)| (p.clone(), *s, *d, m.clone()))
            .collect();
        a.sort();
        b.sort();
        assert_eq!(a, b, "compact 展开后必须与 full 的多重集完全相等");
    }

    #[test]
    fn compact_groups_by_parent_dir() {
        let files = file_fixture();
        let doc: Value = serde_json::from_str(
            &render_files(&head(), &files, &ctx(OutputMode::Compact, 0)).unwrap(),
        )
        .unwrap();
        let dirs = doc["dirs"].as_array().unwrap();
        let paths: Vec<&str> = dirs.iter().map(|d| d["path"].as_str().unwrap()).collect();
        assert_eq!(
            paths,
            vec!["F:/projects/rust-seek", "F:/projects/rust-seek/src"],
            "同一父目录必须只出现一次且按 path 顺序"
        );
        assert_eq!(dirs[0]["files"].as_array().unwrap().len(), 5);
        assert_eq!(dirs[1]["files"].as_array().unwrap().len(), 6);
        // 目录也进结果集：kind = "d"
        let kinds: Vec<&str> = dirs[1]["files"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|f| f[3].as_str())
            .collect();
        assert!(kinds.contains(&"d"));
    }

    #[test]
    fn text_compact_and_full_are_lossless() {
        let mut entries = Vec::new();
        for i in 0..6u64 {
            entries.push(TextEntry {
                path: format!("F:/p/src/m{i}.rs"),
                size: 10 * i,
                mtime_unix: fixed_mtime(i),
                match_count: (i + 1) as usize,
                matches: vec![(i as usize + 1, format!("let x = {i};"))],
            });
        }
        let compact_doc: Value = serde_json::from_str(
            &render_text(&head(), &entries, &ctx(OutputMode::Compact, 0)).unwrap(),
        )
        .unwrap();
        let full_doc: Value =
            serde_json::from_str(&render_text(&head(), &entries, &ctx(OutputMode::Full, 0)).unwrap())
                .unwrap();

        let mut compact = Vec::new();
        for dir in compact_doc["dirs"].as_array().unwrap() {
            let d = dir["path"].as_str().unwrap();
            for f in dir["files"].as_array().unwrap() {
                let matches: Vec<(u64, String)> = f[4]
                    .as_array()
                    .unwrap()
                    .iter()
                    .map(|m| (m[0].as_u64().unwrap(), m[1].as_str().unwrap().to_string()))
                    .collect();
                compact.push((
                    join_parent(d, f[0].as_str().unwrap()),
                    f[1].as_u64().unwrap(),
                    f[2].as_u64().unwrap(),
                    f[3].as_u64().unwrap(),
                    matches,
                ));
            }
        }
        let mut full = Vec::new();
        for f in full_doc["files"].as_array().unwrap() {
            let matches: Vec<(u64, String)> = f["matches"]
                .as_array()
                .unwrap()
                .iter()
                .map(|m| (m["line"].as_u64().unwrap(), m["text"].as_str().unwrap().to_string()))
                .collect();
            full.push((
                f["path"].as_str().unwrap().to_string(),
                f["match_count"].as_u64().unwrap(),
                matches,
            ));
        }
        assert_eq!(compact.len(), full.len());
        for (i, (path, size, mtime, count, matches)) in compact.iter().enumerate() {
            assert_eq!(path, full[i].0.as_str());
            assert_eq!(*count, full[i].1);
            assert_eq!(matches, &full[i].2);
            assert_eq!(*size, 10 * i as u64);
            assert_eq!(*mtime, fixed_mtime(i as u64));
        }
    }

    fn many_files(n: usize, dirs: usize) -> Vec<FileEntry> {
        let mut v = Vec::new();
        for i in 0..n {
            let d = i % dirs;
            v.push(FileEntry {
                path: format!("F:/projects/rust-seek/crates/crate{d}/src/file_{i}.rs"),
                size: (i * 37) as u64,
                is_dir: false,
                mtime_unix: fixed_mtime(i as u64),
            });
        }
        v
    }

    #[test]
    fn compact_is_at_least_45_percent_smaller_same_dir() {
        let files = many_files(100, 1);
        let full = render_files(&head(), &files, &ctx(OutputMode::Full, 0)).unwrap();
        let compact = render_files(&head(), &files, &ctx(OutputMode::Compact, 0)).unwrap();
        assert!(
            compact.len() * 100 <= full.len() * 55,
            "同目录 100 条: full={} compact={}，目标 <=55%",
            full.len(),
            compact.len()
        );
    }

    #[test]
    fn compact_is_at_least_45_percent_smaller_multi_dir() {
        let files = many_files(105, 15);
        let full = render_files(&head(), &files, &ctx(OutputMode::Full, 0)).unwrap();
        let compact = render_files(&head(), &files, &ctx(OutputMode::Compact, 0)).unwrap();
        assert!(
            compact.len() * 100 <= full.len() * 55,
            "15 目录: full={} compact={}，目标 <=55%",
            full.len(),
            compact.len()
        );
    }


    #[test]
    fn compact_is_at_least_45_percent_smaller_deep_paths() {
        // 深路径 + 同目录（设计验收第三组 fixture）：前缀再长也只在 dirs.path 出现一次。
        let mut files = Vec::new();
        for i in 0..50u64 {
            files.push(FileEntry {
                path: format!(
                    "F:/projects/rust-seek/crates/very-long-crate-name/src/very/deep/nested/module/tree/deep_file_{i}.rs"
                ),
                size: 1000 + i,
                is_dir: false,
                mtime_unix: fixed_mtime(i),
            });
        }
        let full = render_files(&head(), &files, &ctx(OutputMode::Full, 0)).unwrap();
        let compact = render_files(&head(), &files, &ctx(OutputMode::Compact, 0)).unwrap();
        assert!(
            compact.len() * 100 <= full.len() * 55,
            "深路径 50 条: full={} compact={}，目标 <=55%",
            full.len(),
            compact.len()
        );
    }

    #[test]
    fn byte_budget_is_never_exceeded() {
        let files = many_files(5000, 40);
        for cap in [512usize, 2048, 12000] {
            let text = match render_files(&head(), &files, &ctx(OutputMode::Compact, cap)) {
                Ok(t) => t,
                Err(RenderError::TooSmall { header_len, .. }) => {
                    // 512 时头部（含游标）可能独占预算，属于合法降级；其余必须成功。
                    assert_eq!(cap, 512, "cap={cap} 不应触发 E_OUTPUT_TOO_SMALL (header={header_len})");
                    continue;
                }
            };
            assert!(text.len() <= cap, "cap={cap} 但输出 {} 字节", text.len());
            let doc: Value = serde_json::from_str(&text).expect("JSON 必须可解析");
            assert_eq!(doc["truncated"], json!(true));
            assert_eq!(doc["truncate_reason"], json!("max_output_chars"));
            assert!(doc["next_cursor"].is_string());
        }
    }

    #[test]
    fn byte_budget_does_not_split_utf8() {
        let mut files = Vec::new();
        for i in 0..200 {
            files.push(FileEntry {
                path: format!("F:/项目/子目录{i}/文件名_{i}_测试.rs"),
                size: i as u64,
                is_dir: false,
                mtime_unix: fixed_mtime(i as u64),
            });
        }
        let text = render_files(&head(), &files, &ctx(OutputMode::Compact, 700)).unwrap();
        assert!(text.len() <= 700);
        let doc: Value = serde_json::from_str(&text).expect("UTF-8 / JSON 完整");
        assert!(doc["next_cursor"].is_string());
        // 反序列化后再序列化必须仍等长（证明没有被切断的码点）
        assert_eq!(serde_json::to_string(&doc).unwrap().len(), text.len());
    }

    #[test]
    fn budget_zero_means_unlimited() {
        let files = many_files(500, 10);
        let text = render_files(&head(), &files, &ctx(OutputMode::Compact, 0)).unwrap();
        let doc: Value = serde_json::from_str(&text).unwrap();
        assert_eq!(doc["count"], json!(500));
        assert!(doc["next_cursor"].is_null());
        assert_eq!(doc["truncated"], json!(false));
    }

    #[test]
    fn cursor_roundtrip() {
        let q = json!({"pattern": "cargo", "roots": ["F:/"]});
        let tok = encode_cursor("search_files", 42, 1000, "deadbeefdeadbeef", 1_764_500_000, Some(&q));
        let cd = decode_cursor(&tok, "search_files", 1_764_500_100).unwrap();
        assert_eq!(cd.offset, 42);
        assert_eq!(cd.n_total_hint, 1000);
        assert_eq!(cd.params_fp, "deadbeefdeadbeef");
        assert_eq!(cd.query.unwrap(), q);
        // 别的工具 / 超时 / 篡改都必须被拒
        assert_eq!(
            decode_cursor(&tok, "search_text", 1_764_500_100),
            Err(CursorError::WrongTool)
        );
        assert_eq!(
            decode_cursor(&tok, "search_files", 1_764_500_000 + CURSOR_TTL_SECS + 1),
            Err(CursorError::Expired)
        );
        let mut tampered = tok.clone();
        tampered.push('A');
        assert!(decode_cursor(&tampered, "search_files", 1_764_500_100).is_err());
    }

    #[test]
    fn fingerprint_is_stable_and_sensitive() {
        assert_eq!(params_fingerprint("a\nb"), params_fingerprint("a\nb"));
        assert_ne!(params_fingerprint("a\nb"), params_fingerprint("a\nc"));
        assert_eq!(params_fingerprint("a\nb").len(), 16);
    }

    /// 逐页续查：拼起来的条目集合必须与一次性大预算完全一致（不重不漏）。
    #[test]
    fn cursor_pagination_covers_everything_once() {
        let files = many_files(300, 12);
        let all = render_files(&head(), &files, &ctx(OutputMode::Compact, 0)).unwrap();
        let all_doc: Value = serde_json::from_str(&all).unwrap();
        let mut expected: Vec<String> = expand_compact(&all_doc).into_iter().map(|r| r.0).collect();
        expected.sort();

        let q = json!({"pattern": "file"});
        let mut collected: Vec<String> = Vec::new();
        let mut start = 0usize;
        for _ in 0..1000 {
            let c = RenderCtx::new(
                "search_files",
                OutputMode::Compact,
                900,
                start,
                "fingerprint",
                1_764_500_000,
                Some(&q),
            );
            let text = render_files(&head(), &files, &c).unwrap();
            assert!(text.len() <= 900);
            let doc: Value = serde_json::from_str(&text).unwrap();
            collected.extend(expand_compact(&doc).into_iter().map(|r| r.0));
            match doc["next_cursor"].as_str() {
                None => break,
                Some(tok) => {
                    let cd = decode_cursor(tok, "search_files", 1_764_500_100).unwrap();
                    assert!(cd.offset > start, "游标必须前进");
                    start = cd.offset;
                }
            }
        }
        collected.sort();
        assert_eq!(collected, expected, "分页拼起来必须不重不漏");
    }

    #[test]
    fn too_small_budget_is_a_typed_error() {
        let files = many_files(100, 5);
        let err = render_files(&head(), &files, &ctx(OutputMode::Compact, 40)).unwrap_err();
        match err {
            RenderError::TooSmall {
                cap,
                header_len,
                min_needed,
            } => {
                assert_eq!(cap, 40);
                assert!(header_len >= cap);
                assert!(min_needed > cap);
            }
        }
    }

    #[test]
    fn full_mode_keeps_v514_shape() {
        let files = file_fixture();
        let doc: Value =
            serde_json::from_str(&render_files(&head(), &files, &ctx(OutputMode::Full, 0)).unwrap())
                .unwrap();
        assert!(doc["dirs"].is_null());
        let first = &doc["files"][0];
        for key in ["path", "size", "is_dir", "modified"] {
            assert!(first.get(key).is_some(), "full 必须保留 v5.14 字段 {key}");
        }
        assert_eq!(doc["pattern"], json!("file"));
        assert_eq!(doc["roots"], json!(["F:/projects/rust-seek"]));
        assert_eq!(doc["source"], json!("walk"));
        assert_eq!(doc["timed_out"], json!(false));
    }

    #[test]
    fn unknown_mtime_stays_null_in_full() {
        let mut files = file_fixture();
        files.push(FileEntry {
            path: "F:/projects/rust-seek/unknown.txt".to_string(),
            size: 1,
            is_dir: false,
            mtime_unix: 0,
        });
        let doc: Value =
            serde_json::from_str(&render_files(&head(), &files, &ctx(OutputMode::Full, 0)).unwrap())
                .unwrap();
        let entry = doc["files"]
            .as_array()
            .unwrap()
            .iter()
            .find(|f| f["path"] == json!("F:/projects/rust-seek/unknown.txt"))
            .unwrap();
        assert!(entry["modified"].is_null());
    }

    /// T3.3：调用方已按 relevance/recent 排好序时，渲染层必须原样保留（不再按 path 重排），
    /// 否则相关性排序在输出阶段被静默丢弃。
    #[test]
    fn preserve_order_keeps_caller_order() {
        let files = vec![
            FileEntry {
                path: "F:/projects/rust-seek/z_last.rs".to_string(),
                size: 1,
                is_dir: false,
                mtime_unix: fixed_mtime(1),
            },
            FileEntry {
                path: "F:/projects/rust-seek/a_first.rs".to_string(),
                size: 2,
                is_dir: false,
                mtime_unix: fixed_mtime(2),
            },
        ];
        let preserved: Value = serde_json::from_str(
            &render_files(&head(), &files, &ctx(OutputMode::Full, 0).preserve()).unwrap(),
        )
        .unwrap();
        let order: Vec<&str> = preserved["files"]
            .as_array()
            .unwrap()
            .iter()
            .map(|f| f["path"].as_str().unwrap())
            .collect();
        assert_eq!(order, vec!["F:/projects/rust-seek/z_last.rs", "F:/projects/rust-seek/a_first.rs"]);
        // 未显式 preserve 时仍是确定性的 path 升序（旧行为）
        let sorted: Value =
            serde_json::from_str(&render_files(&head(), &files, &ctx(OutputMode::Full, 0)).unwrap())
                .unwrap();
        let order: Vec<&str> = sorted["files"]
            .as_array()
            .unwrap()
            .iter()
            .map(|f| f["path"].as_str().unwrap())
            .collect();
        assert_eq!(order, vec!["F:/projects/rust-seek/a_first.rs", "F:/projects/rust-seek/z_last.rs"]);
    }
}

