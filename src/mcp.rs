//! 最小 MCP（Model Context Protocol）服务端。
//!
//! 用 `rust-seek.exe --mcp` 启动，走 stdio + 换行分隔的 JSON-RPC 2.0，供 AI Agent
//! 直接调用搜索能力。和 GUI 共用同一个 `searcher`，所以是同一套匹配语义。
//!
//! 为 Agent 场景做的取舍：
//! - 达到 `max_results` 立即 `WalkState::Quit` 掐断整棵遍历，不等全盘走完
//! - 默认用 `WalkState::Skip` 整棵剪掉 node_modules/.git/target/WinSxS 之类目录
//! - 盘符下的 Windows / Program Files / ProgramData 等系统大头目录默认也整棵剪掉
//!   （`prune_system: false` 可关闭）
//! - 结果按路径排序后返回，便于模型稳定引用；响应自带 scanned/elapsed_ms 便于判断是否截断

use crate::fastwalk::{self, Step};
use crate::index;
use crate::mcp_output::{self, FileEntry, OutputMode, RenderCtx, TextEntry};
use crate::rank::{self, RankMode};
use crate::integration;
use crate::searcher::{
    path_is_system_root, path_is_user_library_noise, search_file, search_filename_meta_path,
    SKIP_DIRS,
};
use regex::{Regex, RegexBuilder};
use serde_json::{json, Value};
use std::collections::HashSet;
use std::io::{self, BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

const PROTOCOL_VERSION: &str = "2025-06-18";

/// 默认整机搜索时整棵跳过的目录（小写比较）。Agent 场景下这些目录只会拖慢搜索。
const DEFAULT_SKIP: &[&str] = SKIP_DIRS;

pub fn run() -> io::Result<()> {
    let stdin = io::stdin();
    let stdout = io::stdout();
    let mut out = stdout.lock();
    // 按字节读、再 lossy 解码：客户端可能发非 UTF-8（PowerShell 管道按控制台代码页写、
    // 旧客户端用 GBK）。以前用 `lines()`，遇到非法 UTF-8 直接 Err -> break，
    // 服务器**静默退出**、调用方只看到「no response」。协议要求 UTF-8，但不该因此自杀。
    let mut reader = io::BufReader::new(stdin.lock());
    let mut buf: Vec<u8> = Vec::with_capacity(4096);
    loop {
        buf.clear();
        let n = reader.read_until(b'\n', &mut buf)?;
        if n == 0 {
            break;
        }
        let line = String::from_utf8_lossy(&buf);
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        let req: Value = match serde_json::from_str(line) {
            Ok(v) => v,
            Err(e) => {
                let msg = json!({
                    "jsonrpc": "2.0", "id": Value::Null,
                    "error": { "code": -32700, "message": format!("parse error: {e}") }
                });
                if !write_msg(&mut out, msg)? {
                    break;
                }
                continue;
            }
        };
        // JSON-RPC 批量请求：数组里逐条处理（以前整条被当通知丢掉，客户端会挂住）
        if let Some(batch) = req.as_array() {
            for item in batch {
                if !handle_one(item, &mut out)? {
                    return Ok(());
                }
            }
            continue;
        }
        if !handle_one(&req, &mut out)? {
            break;
        }
    }
    Ok(())
}

/// 处理一条 JSON-RPC 请求。返回 false 表示对端已关闭管道。
fn handle_one(req: &Value, out: &mut impl Write) -> io::Result<bool> {
    // 通知（没有 id）不需要回应
    let Some(id) = req.get("id").cloned() else { return Ok(true) };
    let method = req.get("method").and_then(Value::as_str).unwrap_or("").to_string();

    let result = match method.as_str() {
        "initialize" => Ok(json!({
            "protocolVersion": PROTOCOL_VERSION,
            "capabilities": { "tools": {} },
            "serverInfo": { "name": "rust-seek", "version": env!("CARGO_PKG_VERSION"), "rust_seek_schema": 3 }
        })),
        "ping" => Ok(json!({})),
        "tools/list" => Ok(json!({ "tools": tool_defs() })),
        "tools/call" => {
            let params = req.get("params").cloned().unwrap_or(Value::Null);
            match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| call_tool(&params))) {
                Ok(result) => result,
                Err(_) => Ok(tool_error_result(&ToolError::internal("tool handler panicked"))),
            }
        }
        other => Err((-32601i64, format!("unknown method: {other}"))),
    };

    let msg = match result {
        Ok(v) => json!({ "jsonrpc": "2.0", "id": id, "result": v }),
        Err((code, message)) => json!({
            "jsonrpc": "2.0", "id": id,
            "error": { "code": code, "message": message }
        }),
    };
    write_msg(out, msg)
}

/// 写一行 JSON-RPC 消息。返回 false 表示对端已关闭管道，调用方应正常退出。
fn write_msg(out: &mut impl Write, msg: Value) -> io::Result<bool> {
    match writeln!(out, "{msg}").and_then(|_| out.flush()) {
        Ok(()) => Ok(true),
        Err(e) if e.kind() == io::ErrorKind::BrokenPipe => Ok(false),
        Err(e) => Err(e),
    }
}

// ---------- 工具定义 ----------

fn tool_defs() -> Value {
    json!([
        {
            "name": "search_files",
            "description": "Search the local machine for files by name/path. Returns absolute paths with size and mtime. \
The pattern is cleaned first (BOM / zero-width chars / surrounding whitespace are stripped); if it contains '/' or '\\\\' it is matched against the full path, otherwise only against the file name. \
Traversal stops as soon as max_results matches are collected or budget_ms expires. Whole-drive queries without an explicit budget_ms may run up to ~60s (fresh, or index fallback); pass budget_ms to cap it. \
roots defaults to the server's working directory (normally your project); pass roots like [\"C:/\",\"D:/\"] to search elsewhere or the whole machine. \
node_modules/.git/target/WinSxS and drive-root system directories are pruned by default. \
Whole-drive searches are served from an in-memory name index: the first such query builds it in a single ~19s pass (answering the query in the same walk) instead of running a competing background walk; once built, repeat queries come back in ~0.1-0.5s with source:\"index\". \
The index is kept current by a directory-mtime based incremental refresh (sub-second: only subtrees whose directory LastWriteTime changed are re-enumerated), so newly created files are normally found without a full rebuild. \
The result carries index_complete; if the index hit its entry cap on a very large machine, the call automatically falls back to a real walk and merges both result sets (source:\"index+walk\", index_complete:false) instead of returning a false negative. \
A zero-hit index query, or one against an index that could not be refreshed for over a minute, also falls back to a real walk (source:\"index+walk\", index_stale:true) so files created after the snapshot are still found. \
index_maybe_stale:true means the result is usable but files created/renamed after the index snapshot may be missing; pass fresh:true to force a fresh walk. A zero-hit result additionally carries excluded_hint when the default temp/cache exclusions applied; pass include_excluded:true (forces a filesystem walk) to search those directories too.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "pattern": { "type": "string", "description": "Regex over the file name (or a plain substring when regex=false). When syntax=true, this is an Everything-style query string instead." },
                    "regex": { "type": "boolean", "default": true, "description": "Treat pattern as a regular expression. Set false for literal substring matching. Ignored when syntax=true." },
                    "syntax": { "type": "boolean", "default": false, "description": "Parse pattern as Everything-style query syntax: whitespace = AND, '|' = OR, leading '!' or '-' = NOT, \"quoted phrase\" keeps spaces, '*' / '?' are wildcards (do not cross path separators); without wildcards a term is a substring match. Terms containing '/' or '\\' match the full path. 'regex' is ignored in this mode." },
                    "case_sensitive": { "type": "boolean", "default": false },
                    "roots": { "type": "array", "items": { "type": "string" }, "description": "Directories to search, e.g. [\"F:/\", \"C:/Users/me/proj\"]. Defaults to the server's working directory (usually the current project); pass [\"C:/\",\"D:/\",...] for a whole-machine search." },
                    "exts": { "type": "array", "items": { "type": "string" }, "description": "Only keep these extensions (without dot), e.g. [\"rs\",\"toml\"]." },
                    "max_results": { "type": "integer", "default": 100, "description": "Hard cap on returned files (1-2000). Traversal quits once reached." },
                    "include_hidden": { "type": "boolean", "default": false },
                    "prune_system": { "type": "boolean", "default": true, "description": "Skip whole-machine noise: C:\\Windows, Program Files, ProgramData, $Recycle.Bin and similar directories directly under a drive root. Set false to traverse them (much slower)." },
                    "include_excluded": { "type": "boolean", "default": false, "description": "Also search the temp/cache subtrees that are skipped by default (<drive>/cache/{temp,tmp,.temp}, plus any extra paths configured in the GUI settings or RUST_SEEK_EXCLUDE). Default false keeps the index and traversal result sets identical (a zero-hit result then carries excluded_hint). Setting true forces a filesystem walk, because the name index never contains those directories." },
                    "budget_ms": { "type": "integer", "default": 10000, "description": "Wall-clock budget for the traversal in ms (0 = unlimited). On expiry the partial result comes back with timed_out:true." },
                    "skip_dirs": { "type": "array", "items": { "type": "string" }, "description": "Extra directory names to prune, on top of the defaults." },
                    "refresh_index": { "type": "boolean", "default": false, "description": "Rebuild the whole-drive name index (takes ~20s in the background) instead of querying it. Results for this call come from a normal walk." },
                    "use_index": { "type": "boolean", "default": false, "description": "Also serve large subdirectory roots from the name index (whole-drive roots already do). Much faster but results may lag the index by up to 4h, so newly created files can be missing." },
                    "fresh": { "type": "boolean", "default": false, "description": "Skip the name index entirely and walk the filesystem (always up to date; whole-drive searches take ~20-40s)." },
                    "output": { "type": "string", "enum": ["compact", "full"], "default": "compact", "description": "compact (default, schema_version 3): hits in a prefix-shared directory tree. dirs is a flat node list [segment_name, parent_index, file_tuples]; a node stores only its own path segment and parent_index -1 marks a root, so the full directory is the ancestor segments joined with \"/\" (repeated prefixes such as C:/Qualcomm/AIStack/QAIRT/... are stored once). file_tuples are [name,size,mtime_unix,kind]. full: v5.14 one-object-per-file shape (structure unchanged)." },
                    "max_output_chars": { "type": "integer", "default": 12000, "description": "Hard cap on this tool text in UTF-8 bytes (default 12000, max 200000, 0 = unlimited). Truncation happens at entry boundaries; the response then carries truncated/truncate_reason/next_cursor." },
                    "cursor": { "type": "string", "description": "Opaque next_cursor from a previous truncated response. Continues from its offset; the token embeds the query, so other query params are ignored (if resent they must match the fingerprint)." },
                    "rank": { "type": "string", "enum": ["relevance", "path", "recent"], "default": "relevance", "description": "Result ordering: relevance (default; exact/prefix/substring name hit, shallower path, fresher mtime, build dirs demoted) | path (v5.14 lexical path order) | recent (mtime desc). Ties always break on path asc. rank_scope tells whether ordering was global (index) or only within the collected page (walk)." }
                },
                "required": ["pattern"]
            }
        },
        {
            "name": "search_text",
            "description": "Search file contents with a regex (ripgrep semantics: parallel walk, binary files and huge files skipped). \
Returns one entry per file with line numbers and matching lines. \
When roots are drive roots and exts is given, candidates come from the name index and only those files are read (source:\"index\"), skipping the ~19s whole-drive walk. \
The index is a snapshot: a zero-hit index scan also falls back to a walk that reads only files modified after the index snapshot (source:\"walk\", index_fallback:true, recent_only:true), so files created after the index was built are still found. Files renamed after the snapshot without a new mtime can still be missed — pass fresh:true to walk everything (raise budget_ms if a whole-drive content scan needs more than the default ~60s). \
Without an explicit budget_ms, a fallback walk may run up to ~60s; pass budget_ms to cap it. \
index_maybe_stale:true means candidates may miss files created/renamed after the index snapshot. A zero-hit result additionally carries excluded_hint when the default temp/cache exclusions applied; pass include_excluded:true (forces a filesystem walk) to search those directories too.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "pattern": { "type": "string", "description": "Regex matched against file contents." },
                    "case_sensitive": { "type": "boolean", "default": false },
                    "roots": { "type": "array", "items": { "type": "string" }, "description": "Directories to search. Defaults to the server's working directory (usually the current project); pass [\"C:/\",\"D:/\",...] for a whole-machine search." },
                    "exts": { "type": "array", "items": { "type": "string" }, "description": "Only read files with these extensions (without dot). Strongly recommended for speed." },
                    "max_files": { "type": "integer", "default": 50, "description": "Hard cap on returned files (1-500). Traversal quits once reached." },
                    "max_matches_per_file": { "type": "integer", "default": 5, "description": "Cap on matches reported per file (1-50)." },
                    "max_file_size_mb": { "type": "integer", "default": 10, "description": "Skip files larger than this (1-200 MB)." },
                    "include_hidden": { "type": "boolean", "default": false },
                    "prune_system": { "type": "boolean", "default": true, "description": "Skip whole-machine noise: C:\\Windows, Program Files, ProgramData, $Recycle.Bin and similar directories directly under a drive root. Set false to traverse them (much slower)." },
                    "include_excluded": { "type": "boolean", "default": false, "description": "Also search the temp/cache subtrees that are skipped by default (<drive>/cache/{temp,tmp,.temp}, plus any extra paths configured in the GUI settings or RUST_SEEK_EXCLUDE). Default false keeps the index and traversal result sets identical (a zero-hit result then carries excluded_hint). Setting true forces a filesystem walk, because the name index never contains those directories." },
                    "budget_ms": { "type": "integer", "default": 10000, "description": "Wall-clock budget for the traversal in ms (0 = unlimited). On expiry the partial result comes back with timed_out:true." },
                    "skip_dirs": { "type": "array", "items": { "type": "string" } },
                    "use_index": { "type": "boolean", "default": false, "description": "Also serve subdirectory roots from the name index (drive roots already do, when exts is given). Much faster but newly created files can be missing until the index refreshes." },
                    "fresh": { "type": "boolean", "default": false, "description": "Skip the name index entirely and walk the filesystem (always up to date; much slower on whole drives)." },
                    "output": { "type": "string", "enum": ["compact", "full"], "default": "compact", "description": "compact (default, schema_version 3): hits in a prefix-shared directory tree (dirs entries [segment_name,parent_index,file_tuples], see search_files); file_tuples are [name,size,mtime_unix,match_count,[[line,text],...]]. full: v5.14 shape." },
                    "max_output_chars": { "type": "integer", "default": 20000, "description": "Hard cap on this tool text in UTF-8 bytes (default 20000, max 200000, 0 = unlimited). Truncation happens at entry boundaries; the response then carries truncated/truncate_reason/next_cursor." },
                    "cursor": { "type": "string", "description": "Opaque next_cursor from a previous truncated response. Continues from its offset; the token embeds the query, so other query params are ignored (if resent they must match the fingerprint)." },
                    "rank": { "type": "string", "enum": ["relevance", "path", "recent"], "default": "relevance", "description": "Result ordering for the returned files: relevance (default) | path (v5.14 lexical order) | recent (mtime desc). Ties break on path asc." }
                },
                "required": ["pattern"]
            }
        },
        {
            "name": "list_drives",
            "description": "List local drives available for searching (letters and whether fixed or removable).",
            "inputSchema": { "type": "object", "properties": {} }
        },
        {
            "name": "index_stats",
            "description": "Index metrics snapshot (read-only, no side effects): entries / dirs / cache_bytes / built_unix / mode / delta_len / tombstone_len / last_refresh_us / last_query_us / last_scanned / full_scans / publish_count / publish_bytes / load_ms. Counters are per-process (\"most recent\" / \"since start\"), so a reader process reports publish_count=0 and last_refresh_us=0. Loads the cache snapshot first (a plain file read) so the numbers are not all zero.",
            "inputSchema": { "type": "object", "properties": {} }
        },
        {
            "name": "read_snippet",
            "description": "Read a line range from one text file (read-only; never indexes, never writes). Returns 1-based line numbers with their text. Binary files (NUL in the first 8 KB) are refused with E_BINARY_FILE; missing files E_NOT_FOUND; directories E_IS_DIRECTORY. Only the requested range is read (sequential BufReader), so huge files are fine. Lines longer than 2000 chars are truncated and flagged by line_truncated.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "path": { "type": "string", "description": "Absolute path of the file to read." },
                    "start_line": { "type": "integer", "description": "First line to return (1-based). Defaults to 1. Mutually exclusive with around_line." },
                    "end_line": { "type": "integer", "description": "Last line to return (inclusive). Mutually exclusive with around_line." },
                    "around_line": { "type": "integer", "description": "Center line: return it plus/minus context lines. Mutually exclusive with start_line/end_line." },
                    "context": { "type": "integer", "default": 5, "description": "Lines before/after around_line (0-200, default 5). Only used with around_line." },
                    "max_lines": { "type": "integer", "default": 200, "description": "Hard cap on returned lines (1-2000, default 200)." },
                    "max_output_chars": { "type": "integer", "default": 12000, "description": "Hard cap on this tool text in UTF-8 bytes (default 12000, max 200000, 0 = unlimited). Truncation drops whole trailing lines and sets truncated/truncate_reason." },
                    "output": { "type": "string", "enum": ["compact", "full"], "default": "compact", "description": "compact (default): lines as [line_no, text] pairs; full: [{n, text}] objects." }
                },
                "required": ["path"]
            }
        },
        {
            "name": "recent_modified_files",
            "description": "List files modified within the last N minutes (read-only). Defaults rank to recent (strict mtime descending). Served from the name index when it is available, otherwise from a bounded filesystem walk (source: index|walk tells which). All search_files filter/prune parameters apply: roots, exts, include_hidden, prune_system, skip_dirs, include_excluded. max_results caps the returned files. A zero-hit result additionally carries excluded_hint when the default temp/cache exclusions applied.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "since_minutes": { "type": "integer", "default": 60, "description": "Only files with mtime >= now - N minutes (1-10080, default 60)." },
                    "roots": { "type": "array", "items": { "type": "string" }, "description": "Directories to scan. Defaults to the server's working directory (usually the current project); pass [\"C:/\",\"D:/\"] for whole-drive." },
                    "exts": { "type": "array", "items": { "type": "string" }, "description": "Only keep these extensions (without dot), e.g. [\"rs\",\"toml\"]." },
                    "max_results": { "type": "integer", "default": 50, "description": "Hard cap on returned files (1-500)." },
                    "include_dirs": { "type": "boolean", "default": false, "description": "Also return directories (default false: files only)." },
                    "include_hidden": { "type": "boolean", "default": false },
                    "prune_system": { "type": "boolean", "default": true, "description": "Skip whole-machine noise under drive roots (C:\\Windows, Program Files, ...)." },
                    "skip_dirs": { "type": "array", "items": { "type": "string" }, "description": "Extra directory names to prune, on top of the defaults." },
                    "include_excluded": { "type": "boolean", "default": false, "description": "Also list files inside the temp/cache subtrees that are skipped by default (<drive>/cache/{temp,tmp,.temp}, plus any extra paths configured in the GUI settings or RUST_SEEK_EXCLUDE). Default false keeps the index and traversal result sets identical (a zero-hit result then carries excluded_hint). Setting true forces a filesystem walk, because the name index never contains those directories." },
                    "budget_ms": { "type": "integer", "default": 10000, "description": "Wall-clock budget for the walk fallback in ms (0 = unlimited)." },
                    "rank": { "type": "string", "enum": ["recent", "relevance", "path"], "default": "recent", "description": "Ordering: recent (default, mtime desc) | relevance | path." },
                    "output": { "type": "string", "enum": ["compact", "full"], "default": "compact", "description": "compact (default, schema_version 3): same prefix-shared directory tree as search_files; full: v5.14 one-object-per-file shape." },
                    "max_output_chars": { "type": "integer", "default": 12000, "description": "Hard cap on this tool text in UTF-8 bytes (default 12000, max 200000, 0 = unlimited)." }
                }
            }
        }
    ])
}

// ---------- 结构化错误（T3.7 最小部分） ----------

/// 工具级错误：JSON-RPC 仍是正常 result，文本内 JSON + isError:true。
/// 字段同时给 error_code（设计文档 2.5 口径）与 code（M3 任务卡口径），
/// 旧客户端只读 message 时也仍有足够信息。
#[derive(Debug, Clone)]
struct ToolError {
    code: &'static str,
    message: String,
    hint: String,
    suggestion: String,
    retryable: bool,
}

impl ToolError {
    fn new(code: &'static str, message: impl Into<String>) -> Self {
        ToolError {
            code,
            message: message.into(),
            hint: String::new(),
            suggestion: String::new(),
            retryable: false,
        }
    }

    fn with_hint(mut self, hint: impl Into<String>) -> Self {
        self.hint = hint.into();
        self
    }

    fn with_suggestion(mut self, suggestion: impl Into<String>) -> Self {
        self.suggestion = suggestion.into();
        self
    }

    fn missing_argument(name: &str) -> Self {
        ToolError::new("E_MISSING_ARGUMENT", format!("missing required argument: {name}"))
            .with_hint(format!("{name} 是必填参数"))
            .with_suggestion(format!("在 arguments 里补上 {name}（字符串）"))
    }

    /// 非法正则：hint 指出出错位置（regex crate 的 Display 自带源码行 + 指示符）。
    fn bad_pattern(pattern: &str, detail: &str) -> Self {
        let pos = detail
            .lines()
            .map(str::trim)
            .filter(|l| !l.is_empty())
            .find(|l| {
                !l.starts_with("regex parse error")
                    && !l.starts_with("error:")
                    && !l.chars().all(|c| c == '^' || c == ' ')
            })
            .map(str::to_string);
        let hint = match pos {
            Some(p) => format!("pattern 默认按正则解释（regex=true），解析出错位置: {p}"),
            None => "pattern 默认按正则解释（regex=true）；详情见 message".to_string(),
        };
        ToolError::new(
            "E_BAD_PATTERN",
            format!("invalid regex for pattern {pattern:?}: {detail}"),
        )
        .with_hint(hint)
        .with_suggestion("传 regex:false 做字面量匹配，或 syntax:true 用 Everything 语法，或转义正则特殊字符")
    }

    fn empty_query() -> Self {
        ToolError::new("E_EMPTY_QUERY", "empty query (syntax mode)")
            .with_hint("syntax=true 时 pattern 解析后没有任何可匹配项")
            .with_suggestion("给出非空 pattern，或改用 regex:true")
    }

    fn no_roots(raw: &[String]) -> Self {
        let shown: Vec<&str> = raw.iter().take(8).map(String::as_str).collect();
        ToolError::new(
            "E_NO_ROOTS",
            format!("none of the given roots exist: {}", shown.join(", ")),
        )
        .with_hint("roots 全部不存在或不可访问（盘已卸载 / 路径拼写错 / 权限不足）")
        .with_suggestion("检查盘符路径；整机搜索传 roots:[\"C:/\",\"D:/\"]，或省略 roots 用工作目录")
    }

    fn cursor_expired(reason: &str) -> Self {
        ToolError::new("E_CURSOR_EXPIRED", format!("cursor rejected: {reason}"))
            .with_hint("cursor 是 300 s 内有效的无状态分页 token；工具名不符、指纹不符或已过期都会拒绝")
            .with_suggestion("去掉 cursor 重新执行原查询，拿新的 next_cursor 再续查")
    }

    fn output_too_small(cap: usize, header_len: usize, min_needed: usize) -> Self {
        ToolError::new(
            "E_OUTPUT_TOO_SMALL",
            format!("max_output_chars={cap} 太小：头部 {header_len} B，放下一条结果需要 {min_needed} B"),
        )
        .with_hint("max_output_chars 是本工具文本结果的 UTF-8 字节上限，头部（含 next_cursor）也计入")
        .with_suggestion(format!(
            "把 max_output_chars 提到 >= {min_needed}（默认 12000 / 20000；0 = 不限，上限 200000）"
        ))
    }

    fn from_render(e: mcp_output::RenderError) -> Self {
        match e {
            mcp_output::RenderError::TooSmall {
                cap,
                header_len,
                min_needed,
            } => ToolError::output_too_small(cap, header_len, min_needed),
        }
    }

    fn from_cursor(tool: &str, e: mcp_output::CursorError) -> Self {
        let reason = match e {
            mcp_output::CursorError::Malformed => "token 结构非法或已被篡改".to_string(),
            mcp_output::CursorError::WrongTool => format!("token 属于其它工具（当前是 {tool}）"),
            mcp_output::CursorError::Expired => "超过 300 s 有效期".to_string(),
            mcp_output::CursorError::FingerprintMismatch => "查询参数指纹与 token 不符".to_string(),
        };
        let mut err = ToolError::cursor_expired(&reason);
        err.retryable = true;
        err
    }

    fn internal(detail: &str) -> Self {
        ToolError::new("E_INTERNAL", format!("internal error: {detail}"))
            .with_hint("工具处理体 panic，已被 catch_unwind 捕获，进程继续服务")
            .with_suggestion("重试一次；若持续失败请记录参数与版本")
    }

    fn invalid_argument(message: impl Into<String>, hint: impl Into<String>, suggestion: impl Into<String>) -> Self {
        ToolError::new("E_INVALID_ARGUMENT", message)
            .with_hint(hint)
            .with_suggestion(suggestion)
    }

    fn file_not_found(path: &str) -> Self {
        ToolError::new("E_NOT_FOUND", format!("file not found: {path}"))
            .with_hint("path 不存在、拼写错误，或盘符/目录不可访问")
            .with_suggestion("先用 search_files 确认绝对路径（正斜杠可直接用），再重试")
    }

    fn is_directory(path: &str) -> Self {
        ToolError::new("E_IS_DIRECTORY", format!("path is a directory, not a file: {path}"))
            .with_hint("read_snippet 只能读普通文件")
            .with_suggestion("用 search_files 在该目录下找具体文件；读取目录请传文件路径")
    }

    fn binary_file(path: &str, at: usize) -> Self {
        ToolError::new(
            "E_BINARY_FILE",
            format!("binary file refused (NUL byte at offset {at} in the first 8 KB): {path}"),
        )
        .with_hint("read_snippet 只读文本；前 8 KB 含 NUL 即判定为二进制（含 UTF-16 文本）")
        .with_suggestion("改用 search_text 做内容检索，或换成对应的文本/UTF-8 文件")
    }

    fn to_text(&self) -> String {
        json!({
            "schema_version": mcp_output::SCHEMA_VERSION,
            "error": {
                "error_code": self.code,
                "code": self.code,
                "message": self.message,
                "hint": self.hint,
                "suggestion": self.suggestion,
                "retryable": self.retryable,
            }
        })
        .to_string()
    }
}

fn tool_ok_result(text: String) -> Value {
    json!({ "content": [{ "type": "text", "text": text }] })
}

fn tool_error_result(e: &ToolError) -> Value {
    json!({
        "content": [{ "type": "text", "text": e.to_text() }],
        "isError": true
    })
}

// ---------- 工具调用 ----------

fn call_tool(params: &Value) -> Result<Value, (i64, String)> {
    let name = params.get("name").and_then(Value::as_str).unwrap_or("");
    let args = params.get("arguments").cloned().unwrap_or_else(|| json!({}));

    // 未识别的参数名**不能静默忽略**：`rootss` 这种拼错会让搜索范围悄悄退回工作目录，
    // 调用方看到的却是「正常结果」。在结果里加一条加性警告（不改既有字段/退出语义）。
    let unknown_args = unknown_argument_names(name, &args);
    let body: Result<String, ToolError> = match name {
        "search_files" => run_search_files(&args),
        "search_text" => run_search_text(&args),
        "read_snippet" => run_read_snippet(&args),
        "recent_modified_files" => run_recent_modified_files(&args),
        "list_drives" => Ok(list_drives()),
        "index_stats" => {
            // 指标是「本进程最近一次」口径：先只读载入快照（不建库、不落盘），
            // 否则 entries / load_ms 恒为 0。
            let _ = index::try_load();
            let mut v: Value =
                serde_json::from_str(&index::stats().to_json()).unwrap_or_else(|_| json!({}));
            if let Some(o) = v.as_object_mut() {
                o.insert("schema_version".to_string(), json!(mcp_output::SCHEMA_VERSION));
            }
            Ok(v.to_string())
        }
        other => {
            return Err((
                -32602,
                format!(
                    "unknown tool: {other}. Available: search_files, search_text, read_snippet, recent_modified_files, list_drives, index_stats"
                ),
            ))
        }
    };

    Ok(match body {
        Ok(text) => tool_ok_result(with_unknown_arg_warning(text, &unknown_args)),
        Err(e) => tool_error_result(&e),
    })
}

/// 该工具的合法参数名（与 tools/list 的 inputSchema 对齐）。
fn known_argument_names(tool: &str) -> &'static [&'static str] {
    match tool {
        "search_files" => &[
            "pattern", "roots", "regex", "syntax", "exts", "max_results", "max_output_chars",
            "include_hidden", "prune_system", "skip_dirs", "rank", "fresh", "use_index",
            "include_excluded", "cursor", "output",
        ],
        "search_text" => &[
            "pattern", "roots", "exts", "max_files", "max_matches_per_file", "max_output_chars",
            "include_hidden", "prune_system", "skip_dirs", "use_index", "include_excluded",
            "cursor", "output", "budget_ms", "case_sensitive",
        ],
        "read_snippet" => &[
            "path", "start_line", "max_lines", "max_output_chars", "output",
        ],
        "recent_modified_files" => &[
            "minutes", "max_results", "roots", "exts", "include_hidden", "prune_system",
            "skip_dirs", "include_excluded", "max_output_chars", "cursor", "output",
        ],
        "index_stats" | "list_drives" => &[],
        _ => &[],
    }
}

fn unknown_argument_names(tool: &str, args: &Value) -> Vec<String> {
    let known = known_argument_names(tool);
    if known.is_empty() {
        return Vec::new();
    }
    let Some(obj) = args.as_object() else { return Vec::new() };
    let mut out: Vec<String> = obj
        .keys()
        .filter(|k| !known.contains(&k.as_str()))
        .cloned()
        .collect();
    out.sort();
    out
}

/// 把「未识别参数」以加性字段塞进结果 JSON 顶层（`ignored_arguments`），
/// 解析失败就原样返回 —— 绝不能因为加警告而破坏正常响应。
fn with_unknown_arg_warning(text: String, unknown: &[String]) -> String {
    if unknown.is_empty() {
        return text;
    }
    let Ok(mut v) = serde_json::from_str::<Value>(&text) else {
        return text;
    };
    let Some(obj) = v.as_object_mut() else { return text };
    obj.insert(
        "ignored_arguments".to_string(),
        json!({
            "names": unknown,
            "hint": "这些参数名不是该工具的合法参数（已被忽略）；拼错会让搜索范围/过滤条件悄悄失效",
        }),
    );
    v.to_string()
}

// ---------- 工具结果渲染（T3.1 / T3.2 收口） ----------

const DEFAULT_MAX_CHARS_FILES: usize = 12_000;
const DEFAULT_MAX_CHARS_TEXT: usize = 20_000;

fn list_drives() -> String {
    let drives: Vec<Value> = integration::local_drives_detailed()
        .into_iter()
        .map(|(d, kind)| json!({ "root": format!("{d}/"), "kind": kind }))
        .collect();
    json!({
        "schema_version": mcp_output::SCHEMA_VERSION,
        "drives": drives,
    })
    .to_string()
}

/// T1.1c 零命中信任判定：索引完整且（结果不可疑 或 delta 新鲜）⇒ 采信索引结果、
/// 不再整盘遍历。delta 新鲜意味着 base 之后的变更已被覆盖层权威记录。
fn trust_index_result(complete: bool, stale: bool, delta_fresh: bool) -> bool {
    complete && (!stale || delta_fresh)
}

/// 索引元数据的统一口径（search_files 的所有索引来源共用同一组字段）。
fn index_extras(entries: u64, age_ms: u128, complete: bool, stale: bool, source: &str) -> Value {
    json!({
        "source": source,
        "journal_overlay": source == "index+journal",
        "index_entries": entries,
        "index_age_ms": age_ms,
        "index_state": index::status(),
        "index_complete": complete,
        "index_stale": stale,
        "index_maybe_stale": stale || index::maybe_stale(age_ms),
        "index_built_at": fmt_time(UNIX_EPOCH + Duration::from_secs(index::built_unix())),
        "index_incomplete_dirs": index::incomplete_dirs(),
    })
}

fn file_entry(h: &index::Hit) -> FileEntry {
    FileEntry {
        path: h.path.clone(),
        size: h.size,
        is_dir: h.is_dir,
        mtime_unix: h.mtime,
    }
}

fn mtime_secs(t: Option<SystemTime>) -> u64 {
    t.and_then(|t| t.duration_since(UNIX_EPOCH).ok().map(|d| d.as_secs()))
        .unwrap_or(0)
}

fn snapshot_changed(cursor: Option<&mcp_output::CursorData>, total: usize) -> bool {
    cursor.map_or(false, |c| c.n_total_hint != total)
}

#[allow(clippy::too_many_arguments)]
fn finish_files(
    ctx: &RenderCtx,
    start: Instant,
    pattern: &str,
    roots: &[String],
    extras: Value,
    mut entries: Vec<FileEntry>,
    timed_out: bool,
    truncated: bool,
    truncate_reason: Option<&'static str>,
    snapshot_changed: bool,
    rank_mode: RankMode,
    rank_scope: &'static str,
    literals: &[String],
    // 本次查询生效的「默认不搜」前缀快照（空 = 没排除 / 走了逃生口）。
    excluded: &[String],
) -> Result<String, ToolError> {
    rank::sort_files(&mut entries, rank_mode, now_unix_secs(), literals);
    let mut head = extras.as_object().cloned().unwrap_or_default();
    head.insert("pattern".to_string(), json!(pattern));
    head.insert("roots".to_string(), json!(roots));
    head.insert("rank".to_string(), json!(rank_mode.as_str()));
    head.insert("rank_scope".to_string(), json!(rank_scope));
    head.insert("timed_out".to_string(), json!(timed_out));
    head.insert("elapsed_ms".to_string(), json!(start.elapsed().as_millis()));
    if entries.is_empty() {
        // 零命中 + 本次 roots 确实可能被排除影响 ⇒ 追加加性字段（既有字段含义不变，schema_version 仍 3）。
        // 只在「roots 与排除前缀有交集」时提示：搜 F:/projects 这种与排除目录无关的路径不该被噪音打扰。
        if let Some(hint) = crate::searcher::excluded_hint_for_roots(excluded, roots) {
            head.insert("excluded_hint".to_string(), json!(hint));
        }
    }
    let mut c = ctx.clone().preserve();
    c.force_truncated = truncated;
    c.force_reason = truncate_reason;
    c.snapshot_changed = snapshot_changed;
    mcp_output::render_files(&head, &entries, &c).map_err(ToolError::from_render)
}

#[allow(clippy::too_many_arguments)]
fn finish_text(
    ctx: &RenderCtx,
    start: Instant,
    pattern: &str,
    roots: &[String],
    extras: Value,
    mut entries: Vec<TextEntry>,
    timed_out: bool,
    truncated: bool,
    truncate_reason: Option<&'static str>,
    snapshot_changed: bool,
    rank_mode: RankMode,
    rank_scope: &'static str,
    literals: &[String],
    // 本次查询生效的「默认不搜」前缀快照（空 = 没排除 / 走了逃生口）。
    excluded: &[String],
) -> Result<String, ToolError> {
    rank::sort_text(&mut entries, rank_mode, now_unix_secs(), literals);
    let mut head = extras.as_object().cloned().unwrap_or_default();
    head.insert("pattern".to_string(), json!(pattern));
    head.insert("roots".to_string(), json!(roots));
    head.insert("rank".to_string(), json!(rank_mode.as_str()));
    head.insert("rank_scope".to_string(), json!(rank_scope));
    head.insert("timed_out".to_string(), json!(timed_out));
    head.insert("elapsed_ms".to_string(), json!(start.elapsed().as_millis()));
    if entries.is_empty() {
        // 零命中 + 本次 roots 确实可能被排除影响 ⇒ 追加加性字段（既有字段含义不变，schema_version 仍 3）。
        // 只在「roots 与排除前缀有交集」时提示：搜 F:/projects 这种与排除目录无关的路径不该被噪音打扰。
        if let Some(hint) = crate::searcher::excluded_hint_for_roots(excluded, roots) {
            head.insert("excluded_hint".to_string(), json!(hint));
        }
    }
    let mut c = ctx.clone().preserve();
    c.force_truncated = truncated;
    c.force_reason = truncate_reason;
    c.snapshot_changed = snapshot_changed;
    mcp_output::render_text(&head, &entries, &c).map_err(ToolError::from_render)
}

/// max_output_chars：缺省取工具默认值；0 = 不限；上限 200000。
fn arg_max_output_chars(args: &Value, default: usize) -> usize {
    match args.get("max_output_chars").and_then(Value::as_u64) {
        Some(0) => 0,
        Some(n) => (n as usize).min(mcp_output::MAX_OUTPUT_CHARS),
        None => default,
    }
}

/// cursor 续查解析：返回（生效查询参数、游标）。
///
/// - token 自带规范化查询参数（字段 q）时，以 token 内为准，忽略本次其它查询参数；
/// - 调用方若同时重发了查询参数，则其指纹必须与 token 的 params_fp 一致；
/// - 结构非法 / 工具不符 / 超 300 s / 指纹不符 -> E_CURSOR_EXPIRED。
fn resolve_cursor(
    tool: &str,
    args: &Value,
) -> Result<(Value, Option<mcp_output::CursorData>), ToolError> {
    let Some(token) = args
        .get("cursor")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    else {
        return Ok((args.clone(), None));
    };
    let cd = mcp_output::decode_cursor(token, tool, now_unix_secs())
        .map_err(|e| ToolError::from_cursor(tool, e))?;
    // 客户端有没有重发查询参数（不是只发了 cursor）。
    let resent_query = args.get("pattern").is_some()
        || args.get("roots").is_some()
        || args.get("exts").is_some()
        || args.get("syntax").is_some();
    if resent_query && query_fingerprint(tool, args) != cd.params_fp {
        return Err(ToolError::from_cursor(
            tool,
            mcp_output::CursorError::FingerprintMismatch,
        ));
    }
    let mut effective = match &cd.query {
        Some(q) => {
            // 防篡改：token 内嵌查询必须与 token 的指纹自洽。
            if query_fingerprint(tool, q) != cd.params_fp {
                return Err(ToolError::from_cursor(
                    tool,
                    mcp_output::CursorError::FingerprintMismatch,
                ));
            }
            q.clone()
        }
        None => {
            if !resent_query {
                return Err(ToolError::from_cursor(
                    tool,
                    mcp_output::CursorError::FingerprintMismatch,
                ));
            }
            args.clone()
        }
    };
    if let Some(o) = effective.as_object_mut() {
        o.remove("cursor");
    }
    Ok((effective, Some(cd)))
}

/// 规范化查询参数的 SHA-256 前 8 字节 hex（cursor 的 params_fp）。
fn query_fingerprint(tool: &str, args: &Value) -> String {
    let pattern = arg_str(args, "pattern").unwrap_or_default();
    let roots = fp_roots(args);
    let mut exts: Vec<String> = lower_list(args, "exts").into_iter().collect();
    exts.sort();
    let mut skip: Vec<String> = lower_list(args, "skip_dirs").into_iter().collect();
    skip.sort();
    let canonical = format!(
        "tool={tool}\npattern={pattern}\nroots={}\nexts={}\nrank={}\ncase={}\nsyntax={}\nhidden={}\nprune={}\nexcluded={}\nskip={}",
        roots.join("|"),
        exts.join("|"),
        args.get("rank").and_then(Value::as_str).unwrap_or(""),
        arg_bool(args, "case_sensitive", false),
        arg_bool(args, "syntax", false),
        arg_bool(args, "include_hidden", false),
        arg_bool(args, "prune_system", true),
        // 逃生口改变结果集：必须进指纹，否则 cursor 跨口径续查会把两套结果拼在一起。
        arg_bool(args, "include_excluded", false),
        skip.join("|"),
    );
    mcp_output::params_fingerprint(&canonical)
}

/// 指纹里的 roots 规范化：分隔符 / 裸盘符规则与 resolve_roots 一致（不查存在性）。
fn fp_roots(args: &Value) -> Vec<String> {
    match args.get("roots").and_then(Value::as_array) {
        Some(items) => items
            .iter()
            .filter_map(Value::as_str)
            .map(|s| {
                let s = s.trim().replace('\\', "/");
                if s.len() == 2 && s.as_bytes()[0].is_ascii_alphabetic() && s.as_bytes()[1] == b':' {
                    format!("{s}/")
                } else {
                    s
                }
            })
            .filter(|s| !s.is_empty())
            .collect(),
        None => Vec::new(),
    }
}


/// 一次文件名查询的匹配计划：既有的正则路径，或 Everything 风格语法查询。
///
/// 语法查询的「简单字面量」会退化成单正则（继续吃索引的字面量连续扫描快路径），
/// 其余情况走通用匹配器。
enum FilePlan {
    Regex { re: Regex, match_path: bool },
    Syntax(crate::ql::Query),
}

/// 把匹配计划包装成 `index::ItemMatcher`：索引扫描与日志回放共用同一份判定。
struct FileMatcher<'a>(&'a FilePlan);

impl crate::index::ItemMatcher for FileMatcher<'_> {
    fn matches(&self, name: &str, path: &str) -> bool {
        match self.0 {
            FilePlan::Regex { re, match_path } => {
                re.is_match(if *match_path { path } else { name })
            }
            FilePlan::Syntax(q) => q.matches(name, path),
        }
    }
    fn fast_literal(&self) -> Option<&Regex> {
        match self.0 {
            FilePlan::Regex { re, match_path } => {
                if !*match_path && crate::index::safe_literal(re) {
                    Some(re)
                } else {
                    None
                }
            }
            // 语法查询哪怕只有一项也不保证是「纯字面量子串」，保守关掉快路径
            FilePlan::Syntax(_) => None,
        }
    }
}

fn run_search_files(args: &Value) -> Result<String, ToolError> {
    // cursor 续查：token 自带规范化查询参数（以 token 内为准）；否则用本次参数。
    let (effective_args, cursor) = resolve_cursor("search_files", args)?;
    let args: &Value = &effective_args;
    let pattern = arg_str(args, "pattern").ok_or_else(|| ToolError::missing_argument("pattern"))?;
    // 粘的是路径片段（含 / 或 \）时按完整路径匹配，否则只看文件名。
    // 正则模式下反斜杠是转义符，不能当路径分隔符（见 searcher::looks_like_path）。
    let use_regex = arg_bool(args, "regex", true);
    let case_sensitive = arg_bool(args, "case_sensitive", false);
    // syntax=true：pattern 按 Everything 风格语法解析（空格=AND、| =OR、! 前缀=NOT、
    // 引号短语、* / ? 通配符），此时 regex 参数被忽略。
    let use_syntax = arg_bool(args, "syntax", false);
    let plan = if use_syntax {
        let q = crate::ql::Query::parse(&pattern, case_sensitive).ok_or_else(ToolError::empty_query)?;
        match q.as_simple_literal() {
            Some(lit) => FilePlan::Regex {
                re: build_regex(&lit, false, case_sensitive)?,
                match_path: false,
            },
            None => FilePlan::Syntax(q),
        }
    } else {
        let mp = crate::searcher::looks_like_path(&pattern, use_regex);
        FilePlan::Regex {
            re: build_regex(&pattern, use_regex, case_sensitive)?,
            match_path: mp,
        }
    };
    let matcher = FileMatcher(&plan);
    // T3.3：字面量来源 = 正则/语法解析出的词；取不到就只按深度/时近性打分。
    let rank_mode = RankMode::parse(args.get("rank"));
    let literals: Vec<String> = match &plan {
        FilePlan::Regex { re, .. } => rank::regex_literal_terms(re),
        FilePlan::Syntax(q) => q.as_simple_literal().into_iter().collect(),
    };
    let roots = resolve_roots(args)?;
    let max_results = arg_usize(args, "max_results", 100, 1, 2000);
    let include_hidden = arg_bool(args, "include_hidden", false);
    let prune_system = arg_bool(args, "prune_system", true);
    let budget_explicit = args.get("budget_ms").is_some();
    let budget_ms = arg_usize(args, "budget_ms", 10_000, 0, 600_000) as u128;
    let exts = lower_list(args, "exts");
    let skip = skip_set(args);
    // 用户显式指定的根若落在剪枝规则里（.../target、C:/Program Files/...），
    // 不能再按同名段整棵剪掉，否则「指定目录里明明有文件却 0 命中」。
    let (skip, prune_system) = relax_for_explicit_roots(skip, prune_system, &roots);
    // 逃生口：include_excluded=true ⇒ 本次遍历与索引查询都不套用「默认不搜」排除。
    // 快照在这里取一次，遍历回调按值使用（不读全局状态），避免同一趟遍历前后口径不一。
    let include_excluded = arg_bool(args, "include_excluded", false);
    // 显式把被排除目录本身当根 ⇒ 该前缀对本次搜索失效（与系统目录的 relax 同一道理），
    // 否则会出现「我指定了 F:/cache/temp/build 却 0 命中」这种最困惑的形态。
    let excluded_prefixes = crate::searcher::relax_excluded_for_roots(
        crate::searcher::excluded_prefix_snapshot(include_excluded),
        &roots,
    );
    let extra_skip = args
        .get("skip_dirs")
        .and_then(Value::as_array)
        .map_or(false, |a| !a.is_empty());
    let refresh = arg_bool(args, "refresh_index", false);
    let force_index = arg_bool(args, "use_index", false);
    // fresh=true：完全跳过索引，直接遍历（永远最新，但整盘约 20-40s）
    let fresh = arg_bool(args, "fresh", false);
    // 存在但读不了的根（权限 / 系统卷 / 盘刚断开）：遍历会静默返回 0 条。
    // 必须如实上报，否则 Agent 只能理解成「这些文件不存在」。
    let unreadable_roots: Vec<String> = if fresh {
        Vec::new()
    } else {
        roots
            .iter()
            .filter(|r| std::fs::read_dir(r.as_str()).is_err())
            .cloned()
            .collect()
    };

    // 输出契约 v2：compact（默认）/ full、字节预算、分页游标。
    let output_mode = OutputMode::parse(args.get("output"));
    let max_chars = arg_max_output_chars(args, DEFAULT_MAX_CHARS_FILES);
    let params_fp = cursor
        .as_ref()
        .map_or_else(|| query_fingerprint("search_files", args), |c| c.params_fp.clone());
    let ctx = RenderCtx::new(
        "search_files",
        output_mode,
        max_chars,
        cursor.as_ref().map_or(0, |c| c.offset),
        &params_fp,
        now_unix_secs(),
        Some(args),
    );

    let start = Instant::now();

    // 命中不足时的种子结果：先返回索引命中，再继续走真实遍历补齐。
    // 两种触发：①索引撞条目上限（complete=false）截断；②索引完整但零命中，
    // 而索引只是建立时的快照，之后新建的文件不在里面（suspicious miss）。
    // 不兜底就会把「文件刚建、索引还没刷」误报成「文件不存在」。
    let mut seed: Option<(Vec<index::Hit>, u64, u128, bool)> = None;

    // 整盘查询优先走索引：只有剪枝参数与建索引时完全一致才用，保证结果集不变。
    // 索引没建过时：先试磁盘缓存（约 0.2s）；真冷启动则一趟遍历同时建索引 + 答查询，
    // 避免后台建索引与兜底遍历并发抢 I/O（否则首次整盘查询会慢到 ~55s）。
    // 子目录查询默认不走索引（可能要刚建的文件），传 use_index: true 才强制用。
    let is_drive_query = roots_are_drives(&roots);
    // refresh_index 是显式请求：即使本次 fresh 也照样重建索引
    if refresh {
        index::ensure_ready();
        index::rebuild();
    }
    // include_excluded=true 时必须走遍历：索引建库时就剪掉了这些目录，查索引只会
    // 复现「权威地不存在」（正是本轮要修的假阴性），所以显式绕过索引。
    if !fresh
        && !refresh
        && !include_excluded
        && prune_system
        && !include_hidden
        && !extra_skip
        && (is_drive_query || force_index)
    {
        let budget = if budget_ms > 0 {
                Some(Duration::from_millis(budget_ms as u64))
            } else {
                None
            };
            // 真冷启动（无内存索引、无后台在建、无磁盘缓存）：一趟遍历建索引 + 答查询。
            // 语法查询（多条件）没法在遍历里「边建边匹配」，走后面的普通索引/遍历路径。
            let mut seeded_from_build = false;
            if is_drive_query
                && !index::is_ready()
                && !index::is_building()
                && !index::try_load()
            {
                if let FilePlan::Regex { re, match_path } = &plan {
                    if let Some((hits, entries, complete)) =
                        index::build_and_match(re, &exts, max_results, *match_path)
                    {
                        if complete || hits.len() >= max_results {
                            let truncated = hits.len() >= max_results;
                            let extras = index_extras(entries, 0, complete, false, "index");
                            let files: Vec<FileEntry> = hits.iter().map(file_entry).collect();
                            let snap = snapshot_changed(cursor.as_ref(), files.len());
                            return finish_files(
                                &ctx,
                                start,
                                &pattern,
                                &roots,
                                extras,
                                files,
                                false,
                                truncated,
                                if truncated { Some("max_results") } else { None },
                                snap,
                                rank_mode,
                                if truncated { "page" } else { "global" },
                                &literals, &excluded_prefixes,
                            );
                        }
                        seed = Some((hits, entries, 0, false));
                        seeded_from_build = true;
                    }
                }
            }
            if !seeded_from_build {
                index::ensure_ready();
                if let Some((hits, entries, age, full, complete)) =
                    index::query_with(&matcher, &roots, &exts, max_results, budget)
                {
                    // 索引完整但零命中：缓存可能比新文件旧，继续遍历兜底
                    let stale = index::suspicious_miss(hits.len(), age, complete);
                    // T1.1c：索引完整 + delta 新鲜 ⇒ base 之后的变更已由覆盖层权威记录，
                    // 零命中直接采信索引（index_stale:false），**绝不整盘遍历**
                    //（T1.1a/B 部署后这里曾退化成零命中 P95 7.7 s）。
                    let delta_fresh =
                        complete && index::delta_fresh(index::DELTA_FRESH_MAX_AGE_SECS);
                    if trust_index_result(complete, stale, delta_fresh)
                        || hits.len() >= max_results
                    {
                        let truncated = full;
                        let extras = index_extras(entries, age, complete, false, "index");
                        let files: Vec<FileEntry> = hits.iter().map(file_entry).collect();
                        let snap = snapshot_changed(cursor.as_ref(), files.len());
                        return finish_files(
                            &ctx,
                            start,
                            &pattern,
                            &roots,
                            extras,
                            files,
                            false,
                            truncated,
                            if truncated { Some("max_results") } else { None },
                            snap,
                            rank_mode,
                            if truncated { "page" } else { "global" },
                            &literals, &excluded_prefixes,
                        );
                    }
                    // 可能过期 / 不完整：先试**只回放写者日志里的脏目录**。
                    // 新建文件通常就落在这几十个目录里，几十毫秒即可，不用整盘遍历。
                    if stale {
                        if let Some(overlay) = index::journal_overlay_bounded(
                            &matcher, &roots, &exts, max_results, budget,
                        ) {
                            if !overlay.replayed {
                                // 日志可信但脏目录超过硬上限：本次**没有回放**。
                                // 索引完整时不再整盘遍历（零命中硬时限），但结果可能不全，
                                // 必须如实标 index_stale/index_maybe_stale；
                                // 索引本身不完整才退回下面的遍历补齐（正确性优先）。
                                if complete {
                                    let extras = index_extras(entries, age, true, true, "index");
                                    let files: Vec<FileEntry> =
                                        hits.iter().map(file_entry).collect();
                                    let snap = snapshot_changed(cursor.as_ref(), files.len());
                                    return finish_files(
                                        &ctx,
                                        start,
                                        &pattern,
                                        &roots,
                                        extras,
                                        files,
                                        false,
                                        false,
                                        None,
                                        snap,
                                        rank_mode,
                                        "global",
                                        &literals, &excluded_prefixes,
                                    );
                                }
                            } else {
                                let extra = overlay.hits;
                                let overlay_complete = overlay.complete;
                                let dirty_dirs = overlay.dirty_dirs;
                                let mut merged = hits;
                                // 剔除幽灵命中：索引快照里还在、磁盘上已删的条目。
                                // 只对「日志里变过的目录」里的命中做一次存在性检查（通常 0~几个）。
                                if !dirty_dirs.is_empty() {
                                    merged.retain(|h| {
                                        let parent =
                                            h.path.rsplit_once('/').map(|(p, _)| p).unwrap_or("");
                                        let in_dirty = dirty_dirs
                                            .iter()
                                            .any(|d| parent.eq_ignore_ascii_case(d));
                                        !in_dirty || std::path::Path::new(&h.path).exists()
                                    });
                                }
                                let mut seen: std::collections::HashSet<String> =
                                    merged.iter().map(|h| h.path.clone()).collect();
                                for h in extra {
                                    if seen.insert(h.path.clone()) {
                                        merged.push(h);
                                    }
                                }
                                let truncated = !overlay_complete || merged.len() >= max_results;
                                if merged.len() > max_results {
                                    merged.sort_unstable_by(|a, b| a.path.cmp(&b.path));
                                    merged.truncate(max_results);
                                }
                                let extras =
                                    index_extras(entries, age, true, true, "index+journal");
                                let files: Vec<FileEntry> =
                                    merged.iter().map(file_entry).collect();
                                let snap = snapshot_changed(cursor.as_ref(), files.len());
                                let reason = if truncated {
                                    Some(if !overlay_complete {
                                        "timed_out"
                                    } else {
                                        "max_results"
                                    })
                                } else {
                                    None
                                };
                                return finish_files(
                                    &ctx,
                                    start,
                                    &pattern,
                                    &roots,
                                    extras,
                                    files,
                                    !overlay_complete,
                                    truncated,
                                    reason,
                                    snap,
                                    rank_mode,
                                    if truncated { "page" } else { "global" },
                                    &literals, &excluded_prefixes,
                                );
                            }
                        }
                    }
                    // 日志不可用/太脏：留着当种子，下面遍历补齐后再合并
                    // 撞上限（complete=false）或零命中但可能过期（stale）
                    seed = Some((hits, entries, age, stale));
                }
            }
    }
    // 整盘查询顺手把索引准备好，后续同类查询就只剩内存扫描。
    // fresh=true 时不建：调用方明确要遍历，后台再起一趟整盘建索引只会抢 I/O；
    // 遍历完整结束后会由 refresh_after_full_walk 回填。
    if (is_drive_query || force_index) && !fresh && !include_excluded {
        index::ensure_ready();
    }

    let hits: Arc<Mutex<Vec<FileEntry>>> = Arc::new(Mutex::new(Vec::new()));
    let stop = Arc::new(AtomicBool::new(false));
    let timed_out = Arc::new(AtomicBool::new(false));
    // 索引不完整时这次遍历是「补齐」而不是「整机搜索」：默认 10s 通常走不完
    // 整盘（实测 ~40s），调用方没显式给 budget_ms 时放宽到 60s，宁可慢也别漏。
    // fresh=true 是显式要求「跳过索引、拿最新全量」，同样必须放宽，否则 10s 就截断。
    //
    // 例外：索引**完整但可能过期**（快照之后有没发布的变更 / 写者异常）导致的零命中，
    // 兜底遍历只是为了找刚建的文件，整盘 60s 代价太大。这里限到 20s 并如实返回
    // timed_out/index_stale —— 调用方要绝对最新可以显式 fresh:true + 更大 budget。
    let stale_zero_hit = seed
        .as_ref()
        .map_or(false, |(hits, _, _, stale)| *stale && hits.is_empty());
    // include_excluded=true 会强制裸遍历（索引里没有这些目录），整盘同样走不完 10s，
    // 与 fresh 同档放宽，避免「刚放开排除就被 budget 截断」的必然实测失败。
    let needs_wide_budget = seed.is_some() || fresh || is_drive_query || include_excluded;
    let walk_budget_ms = if !budget_explicit && needs_wide_budget {
        if stale_zero_hit && is_drive_query {
            20_000u128
        } else {
            60_000u128
        }
    } else {
        budget_ms
    };
    let seen: Arc<Mutex<std::collections::HashSet<String>>> =
        Arc::new(Mutex::new(std::collections::HashSet::new()));
    let seed_meta = seed.as_ref().map(|(h, entries, age, stale)| (h.len(), *entries, *age, *stale));
    if let Some((seed_hits, _, _, _)) = &seed {
        let mut hg = hits.lock().unwrap();
        let mut sg = seen.lock().unwrap();
        for h in seed_hits {
            sg.insert(h.path.clone());
            hg.push(file_entry(h));
        }
    }

    let hits_c = hits.clone();
    // 遍历回调里按匹配计划分支：正则走老的搜索函数，语法查询走通用判定
    let plan_c = &plan;
    let exts_c = exts.clone();
    let skip_c = skip.clone();
    let timeout_c = timed_out.clone();
    let seen_c = seen.clone();
    let excluded_c = excluded_prefixes.clone();
    // 预算时钟从「真正开始遍历」起算：前面的索引查询/建索引是固定成本，
    // 若沿用函数入口的 start，冷启动 20-40s 建索引会把兜底遍历的预算直接吃光，
    // 首次回调就 Quit -> 返回 0 条，正是本轮要修的假阴性。
    let walk_start = Instant::now();
    let scanned = walk_roots(&roots, include_hidden, stop.clone(), move |path, info| {
        // 时间预算：宁可返回部分结果并标记 timed_out，也不让 Agent 干等十几秒
        if walk_budget_ms > 0 && walk_start.elapsed().as_millis() >= walk_budget_ms {
            timeout_c.store(true, Ordering::Relaxed);
            return Step::Quit;
        }
        // 盘根系统目录 + 默认排除的临时/缓存子树：与索引建库同一口径（roots 自身不剪）。
        // include_excluded=true ⇒ excluded_c 为空 ⇒ 这里不剪（显式逃生口）。
        if let Some(step) = walk_prune_step(path, info.depth, info.is_dir, prune_system, &excluded_c) {
            return step;
        }
        if is_skipped(path, &skip_c) {
            return if info.is_dir { Step::Skip } else { Step::Continue };
        }
        if !exts_c.is_empty() && !ext_matches(path, &exts_c) {
            return Step::Continue;
        }
        // 大小/时间直接用目录枚举带回的，命中时零系统调用。
        // 正则走老的搜索函数（含「反斜杠路径二次匹配」），语法查询走通用判定。
        let result = match plan_c {
            FilePlan::Regex { re, match_path } => search_filename_meta_path(
                path,
                re,
                *match_path,
                || Some((info.size, info.modified)),
            ),
            FilePlan::Syntax(q) => crate::searcher::search_filename_with(
                path,
                |name, full| q.matches(name, full),
                || Some((info.size, info.modified)),
            ),
        };
        let Some(hit) = result else {
            return Step::Continue;
        };
        // 索引种子已贡献过的路径不再重复推送
        {
            let mut sg = seen_c.lock().unwrap();
            if !sg.insert(hit.path.clone()) {
                return Step::Continue;
            }
        }
        let mut guard = hits_c.lock().unwrap();
        guard.push(FileEntry {
            path: hit.path,
            size: hit.file_size,
            is_dir: info.is_dir,
            mtime_unix: mtime_secs(hit.modified),
        });
        let full = guard.len() >= max_results;
        drop(guard);
        if full { Step::Quit } else { Step::Continue }
    });

    let entries: Vec<FileEntry> = hits.lock().map(|g| g.clone()).unwrap_or_default();
    let count = entries.len();
    let timed_out = timed_out.load(Ordering::Relaxed);
    // 完整走完整盘（索引兜底或 fresh 全量）后后台回填索引，下次搜索直接命中
    if !timed_out && count < max_results && (seed_meta.is_some() || (fresh && is_drive_query)) {
        index::refresh_after_full_walk();
    }
    let mut extras = json!({
        "source": "walk",
        "index_state": index::status(),
        "scanned": scanned,
        "unreadable_roots": unreadable_roots,
        "index_complete": false,
        "index_stale": false,
    });
    if let Some((seeded, entries_n, age, stale)) = seed_meta {
        // 本次结果是「索引命中 + 遍历补齐」的并集；索引只覆盖了一部分目录
        extras["source"] = json!("index+walk");
        extras["index_entries"] = json!(entries_n);
        extras["index_age_ms"] = json!(age);
        // stale=true：索引本身完整，只是快照比新文件旧（零命中后遍历补齐）；
        // 否则是撞条目上限截断
        extras["index_complete"] = json!(stale);
        extras["index_stale"] = json!(stale);
        extras["index_maybe_stale"] = json!(index::maybe_stale(age));
        extras["seeded_from_index"] = json!(seeded);
    }
    let truncated = timed_out || count >= max_results;
    let reason = if truncated {
        Some(if timed_out { "timed_out" } else { "max_results" })
    } else {
        None
    };
    let snap = snapshot_changed(cursor.as_ref(), count);
    finish_files(
        &ctx, start, &pattern, &roots, extras, entries, timed_out, truncated, reason, snap,
        rank_mode, "page", &literals, &excluded_prefixes,
    )
}

fn run_search_text(args: &Value) -> Result<String, ToolError> {
    // cursor 续查：同 search_files，token 内自带查询参数时以 token 为准。
    let (effective_args, cursor) = resolve_cursor("search_text", args)?;
    let args: &Value = &effective_args;
    let pattern = arg_str(args, "pattern").ok_or_else(|| ToolError::missing_argument("pattern"))?;
    let re = build_regex(&pattern, true, arg_bool(args, "case_sensitive", false))?;
    // T3.3：search_text 的排序按文件级名称质量打分（内容命中数不参与）。
    let rank_mode = RankMode::parse(args.get("rank"));
    let literals = rank::regex_literal_terms(&re);
    let roots = resolve_roots(args)?;
    let max_files = arg_usize(args, "max_files", 50, 1, 500);
    let per_file = arg_usize(args, "max_matches_per_file", 5, 1, 50);
    let max_bytes = arg_usize(args, "max_file_size_mb", 10, 1, 200) as u64 * 1024 * 1024;
    let include_hidden = arg_bool(args, "include_hidden", false);
    let prune_system = arg_bool(args, "prune_system", true);
    let budget_explicit = args.get("budget_ms").is_some();
    let budget_ms = arg_usize(args, "budget_ms", 10_000, 0, 600_000) as u128;
    let exts = lower_list(args, "exts");
    let skip = skip_set(args);
    // 同 search_files：显式指定的根不被同名剪枝段整棵剪掉
    let (skip, prune_system) = relax_for_explicit_roots(skip, prune_system, &roots);
    // 逃生口：include_excluded=true ⇒ 遍历与索引候选都不套用「默认不搜」排除。
    let include_excluded = arg_bool(args, "include_excluded", false);
    // 显式把被排除目录本身当根 ⇒ 该前缀对本次搜索失效（与系统目录的 relax 同一道理），
    // 否则会出现「我指定了 F:/cache/temp/build 却 0 命中」这种最困惑的形态。
    let excluded_prefixes = crate::searcher::relax_excluded_for_roots(
        crate::searcher::excluded_prefix_snapshot(include_excluded),
        &roots,
    );
    // 存在但读不了的根：内容遍历会静默 0 条，必须如实上报
    let unreadable_roots: Vec<String> = roots
        .iter()
        .filter(|r| std::fs::read_dir(r.as_str()).is_err())
        .cloned()
        .collect();

    // 输出契约 v2：compact（默认）/ full、字节预算、分页游标。
    let output_mode = OutputMode::parse(args.get("output"));
    let max_chars = arg_max_output_chars(args, DEFAULT_MAX_CHARS_TEXT);
    let params_fp = cursor
        .as_ref()
        .map_or_else(|| query_fingerprint("search_text", args), |c| c.params_fp.clone());
    let ctx = RenderCtx::new(
        "search_text",
        output_mode,
        max_chars,
        cursor.as_ref().map_or(0, |c| c.offset),
        &params_fp,
        now_unix_secs(),
        Some(args),
    );

    let start = Instant::now();

    // 整盘内容搜索：按扩展名从索引拿候选文件，跳过 ~19s 的目录遍历，只读目标文件。
    // 没有 exts 就不能走（那等于读全盘每个文件）；子目录要显式 use_index。
    let extra_skip = args
        .get("skip_dirs")
        .and_then(Value::as_array)
        .map_or(false, |a| !a.is_empty());
    let force_index = arg_bool(args, "use_index", false);
    // fresh=true：完全跳过索引，直接遍历（永远最新，但整盘约 20-40s）
    let fresh = arg_bool(args, "fresh", false);
    // 本次是否因索引不可信而退回遍历（截断 / 零命中但快照可能过期）
    let mut index_fallback = false;
    // 零命中过期兜底时只补扫「索引建立之后修改过」的文件（缺的正是这些）；
    // 截断兜底仍需全量遍历，故为 None。
    let mut recent_after: Option<u64> = None;
    // 索引候选扫描本身是否超时/被候选上限截断（零命中兜底时带进最终结果）
    let mut index_scan_timed_out = false;
    let mut index_scan_trunc = false;
    // include_excluded=true 绕过索引候选：索引里没有这些目录，只能真实遍历。
    if !fresh
        && !include_excluded
        && !exts.is_empty()
        && prune_system
        && !include_hidden
        && !extra_skip
        && (roots_are_drives(&roots) || force_index)
    {
        // 真冷启动：先同步建索引，再走候选（避免后台建索引与兜底遍历并发抢 I/O）。
        // 建索引是固定成本，读文件阶段的预算从建完索引后重新计，否则 40s 建索引会吃光 budget_ms。
        let mut search_start = start;
        if roots_are_drives(&roots)
            && !index::is_ready()
            && !index::is_building()
            && !index::try_load()
        {
            index::build_sync();
            search_start = Instant::now();
        }
        index::ensure_ready();
        if let Some((cands, entries, age, cand_trunc, complete)) =
            index::candidates(&roots, &exts, 200_000)
        {
            // 索引被条目上限截断时候选集不全，直接退回遍历，宁可慢也不给假阴性
            if complete {
                let (files, cand_timed_out) = search_text_candidates(
                    &cands, &re, max_bytes, per_file, max_files, budget_ms, search_start,
                );
                let count = files.len();
                // 索引是快照：完整索引却零命中，可能只是文件新建后还没进索引
                // （与文件名搜索的 suspicious_miss 同口径）。此时退回遍历补齐，
                // 否则内容搜索会把新建文件误报成「不存在」。
                // 零命中即使候选扫描已超时也要补扫：超时只是「老文件没查完」，
                // 而补扫看的是索引之后的新文件，二者不冲突。
                let stale = index::suspicious_miss(count, age, true);
                if !stale {
                    let truncated = cand_timed_out || cand_trunc || count >= max_files;
                    let reason = if truncated {
                        Some(if cand_timed_out { "timed_out" } else { "max_results" })
                    } else {
                        None
                    };
                    let extras = json!({
                        "source": "index",
                        "index_entries": entries,
                        "index_age_ms": age,
                        "index_state": index::status(),
                        "index_complete": true,
                        "index_stale": false,
                        "index_maybe_stale": index::maybe_stale(age),
                        "scanned": cands.len(),
                    });
                    let snap = snapshot_changed(cursor.as_ref(), count);
                    return finish_text(
                        &ctx,
                        start,
                        &pattern,
                        &roots,
                        extras,
                        files,
                        cand_timed_out,
                        truncated,
                        reason,
                        snap,
                        rank_mode,
                        if truncated { "page" } else { "global" },
                        &literals, &excluded_prefixes,
                    );
                }
                // 零命中且快照可能过期：落到下面的遍历兜底。
                // 只补扫索引建立之后修改过的文件（缺的正是这些），
                // 文件名遍历约 30s，但内容只读新文件，不会整盘重读。
                recent_after =
                    Some(now_unix_secs().saturating_sub(age as u64 / 1000 + 60));
                index_fallback = true;
                index_scan_timed_out = cand_timed_out;
                index_scan_trunc = cand_trunc;
            } else {
                index_fallback = true;
            }
        }
    }

    let hits: Arc<Mutex<Vec<TextEntry>>> = Arc::new(Mutex::new(Vec::new()));
    let stop = Arc::new(AtomicBool::new(false));
    let timed_out = Arc::new(AtomicBool::new(false));

    let hits_c = hits.clone();
    let re_c = re.clone();
    let exts_c = exts.clone();
    let skip_c = skip.clone();
    let timeout_c = timed_out.clone();
    let recent_c = recent_after.map(|s| UNIX_EPOCH + Duration::from_secs(s));
    let excluded_c = excluded_prefixes.clone();
    // 同上：索引不完整退回遍历时，预算从遍历开始计，不吃建索引的时间；
    // 索引兜底（截断 / 可能过期）或显式 fresh 默认给 60s，否则 10s 走不完整盘，
    // 结果会静默不全（fresh 的契约是「绝对最新」，不能 10s 就截断）。
    let walk_budget_ms = if !budget_explicit && (fresh || index_fallback || include_excluded) {
        60_000u128
    } else {
        budget_ms
    };
    let walk_start = Instant::now();
    let scanned = walk_roots(&roots, include_hidden, stop.clone(), move |path, info| {
        if walk_budget_ms > 0 && walk_start.elapsed().as_millis() >= walk_budget_ms {
            timeout_c.store(true, Ordering::Relaxed);
            return Step::Quit;
        }
        // 与 search_files 完全同一口径：盘根系统目录 + 默认排除的临时/缓存子树。
        if let Some(step) = walk_prune_step(path, info.depth, info.is_dir, prune_system, &excluded_c) {
            return step;
        }
        if is_skipped(path, &skip_c) {
            return if info.is_dir { Step::Skip } else { Step::Continue };
        }
        if info.is_dir {
            return Step::Continue;
        }
        // 零命中过期兜底：只读索引建立之后新建/改过的文件
        if let Some(cut) = recent_c {
            if info.modified.map_or(true, |m| m < cut) {
                return Step::Continue;
            }
        }
        if !exts_c.is_empty() && !ext_matches(path, &exts_c) {
            return Step::Continue;
        }
        let Ok(Some(hit)) = search_file(path, &re_c, max_bytes) else {
            return Step::Continue;
        };
        let matches: Vec<(usize, String)> = hit
            .matches
            .iter()
            .take(per_file)
            .map(|m| (m.line_num, m.line.clone()))
            .collect();
        let mut guard = hits_c.lock().unwrap();
        guard.push(TextEntry {
            path: hit.path,
            size: hit.file_size,
            mtime_unix: mtime_secs(hit.modified),
            match_count: hit.matches.len(),
            matches,
        });
        let full = guard.len() >= max_files;
        drop(guard);
        if full { Step::Quit } else { Step::Continue }
    });

    let entries: Vec<TextEntry> = hits.lock().map(|g| g.clone()).unwrap_or_default();
    let count = entries.len();
    let timed_out = timed_out.load(Ordering::Relaxed);

    // 索引兜底遍历完整走完后回填索引：下次同一内容搜索直接走候选，不再整盘读文件
    if index_fallback && !timed_out && count < max_files && roots_are_drives(&roots) {
        index::refresh_after_full_walk();
    }

    let timed_out = timed_out || index_scan_timed_out;
    let truncated = timed_out || index_scan_trunc || count >= max_files;
    let reason = if truncated {
        Some(if timed_out { "timed_out" } else { "max_results" })
    } else {
        None
    };
    let extras = json!({
        "source": "walk",
        "index_fallback": index_fallback,
        "recent_only": recent_after.is_some(),
        // 遍历本身是当前真相：补齐兜底时如实声明「索引不完整/可能过期」，
        // 别让调用方把一份纯遍历结果误当成索引结论。
        "index_complete": false,
        "index_stale": index_fallback,
        "index_maybe_stale": index_fallback,
        "index_state": index::status(),
        "scanned": scanned,
        "unreadable_roots": unreadable_roots,
    });
    let snap = snapshot_changed(cursor.as_ref(), count);
    finish_text(
        &ctx, start, &pattern, &roots, extras, entries, timed_out, truncated, reason, snap,
        rank_mode, "page", &literals, &excluded_prefixes,
    )
}


// ---------- read_snippet（T3.5） ----------

const DEFAULT_MAX_CHARS_SNIPPET: usize = 12_000;
const DEFAULT_MAX_CHARS_RECENT: usize = 12_000;
/// 每行文本上限：超过即截断并置 line_truncated（设计文档 §2.4 read_snippet 口径）。
const SNIPPET_MAX_LINE_CHARS: usize = 2_000;
/// 二进制嗅探窗口：前 8 KB 含 NUL 即判二进制。
const BINARY_SNIFF_BYTES: usize = 8 * 1024;
/// 索引路径取「近期文件」候选的上限（与内容搜索的候选上限同量级）；
/// 撞上限只能说明候选集不全，如实置 truncated，不假装全局最优。
const RECENT_INDEX_CANDIDATE_CAP: usize = 200_000;

/// 读文件片段：只读、不进索引、不写盘；只顺序读到所需区间（不整文件 load）。
fn run_read_snippet(args: &Value) -> Result<String, ToolError> {
    let path_raw = arg_str(args, "path").ok_or_else(|| ToolError::missing_argument("path"))?;
    let path = PathBuf::from(&path_raw);
    if !path.is_absolute() {
        return Err(ToolError::invalid_argument(
            format!("path must be absolute (got {path_raw:?})"),
            "read_snippet 只接受绝对路径（正斜杠/反斜杠皆可）",
            "先用 search_files 拿到绝对路径，例如 F:/projects/rust-seek/src/lib.rs",
        ));
    }
    let start_arg = arg_opt_usize(args, "start_line");
    let end_arg = arg_opt_usize(args, "end_line");
    let around_arg = arg_opt_usize(args, "around_line");
    if around_arg.is_some() && (start_arg.is_some() || end_arg.is_some()) {
        return Err(ToolError::invalid_argument(
            "around_line is mutually exclusive with start_line/end_line",
            "around_line 模式读「该行 ± context」，与显式区间不能同时给",
            "二选一：要么 around_line + context，要么 start_line/end_line",
        ));
    }
    let context = arg_usize(args, "context", 5, 0, 200);
    let max_lines = arg_usize(args, "max_lines", 200, 1, 2_000);
    let output_mode = OutputMode::parse(args.get("output"));
    let max_chars = arg_max_output_chars(args, DEFAULT_MAX_CHARS_SNIPPET);

    let (want_start, want_end) = match around_arg {
        Some(center) => {
            let c = center.max(1);
            (c.saturating_sub(context).max(1), Some(c + context))
        }
        None => (start_arg.unwrap_or(1).max(1), end_arg),
    };
    if let Some(e) = want_end {
        if e < want_start {
            return Err(ToolError::invalid_argument(
                format!("end_line ({e}) < start_line ({want_start})"),
                "行号区间是 1-based 闭区间，结束行必须 >= 开始行",
                "调整 start_line/end_line，或改用 around_line",
            ));
        }
    }

    let not_found = |e: &std::io::Error| match e.kind() {
        std::io::ErrorKind::NotFound => ToolError::file_not_found(&path_raw),
        _ => ToolError::invalid_argument(
            format!("cannot stat {path_raw}: {e}"),
            "目标路径不可访问（权限 / 盘未挂载 / 路径非法）",
            "确认路径存在且当前用户可读后重试",
        ),
    };
    let meta = std::fs::metadata(&path).map_err(|e| not_found(&e))?;
    if meta.is_dir() {
        return Err(ToolError::is_directory(&path_raw));
    }
    if !meta.is_file() {
        return Err(ToolError::invalid_argument(
            format!("not a regular file: {path_raw}"),
            "read_snippet 拒绝特殊设备 / 管道 / 目录，只读普通文件",
            "换一个普通文件路径",
        ));
    }
    let file = std::fs::File::open(&path).map_err(|e| not_found(&e))?;
    let mut reader = BufReader::new(file);
    // 二进制嗅探：前 8 KB 含 NUL（含 UTF-16 文本）直接结构化拒绝。
    let mut sniff = vec![0u8; BINARY_SNIFF_BYTES];
    let n = reader
        .read(&mut sniff)
        .map_err(|e| not_found(&e))?;
    if let Some(pos) = sniff[..n].iter().position(|&b| b == 0) {
        return Err(ToolError::binary_file(&path_raw, pos));
    }
    // 把已读的前缀接回剩余流，后续按行顺序读（超大文件也只读到需要的区间）。
    let prefix = std::io::Cursor::new(sniff[..n].to_vec());
    let mut lines_reader = BufReader::new(prefix.chain(reader));

    let mut line_no: usize = 0;
    let mut out: Vec<(usize, String)> = Vec::new();
    let mut line_truncated = false;
    let mut total_known: Option<usize> = None;
    let mut truncated = false;
    let mut truncate_reason: Option<&'static str> = None;
    let mut buf: Vec<u8> = Vec::new();
    loop {
        buf.clear();
        let read = lines_reader.read_until(b'\n', &mut buf).map_err(|e| {
            ToolError::invalid_argument(
                format!("read error on {path_raw}: {e}"),
                "读取中途失败（文件被占用 / 设备错误）",
                "稍后重试，或换成 search_text 检索",
            )
        })?;
        if read == 0 {
            total_known = Some(line_no);
            break;
        }
        line_no += 1;
        if line_no < want_start {
            continue;
        }
        // 显式区间读完后停止：这是调用方要的窗口，不算截断。
        if want_end.map_or(false, |e| line_no > e) {
            break;
        }
        if out.len() >= max_lines {
            truncated = true;
            truncate_reason = Some("max_lines");
            break;
        }
        while matches!(buf.last(), Some(b'\n') | Some(b'\r')) {
            buf.pop();
        }
        let text = String::from_utf8_lossy(&buf).into_owned();
        let text = if text.chars().count() > SNIPPET_MAX_LINE_CHARS {
            line_truncated = true;
            text.chars().take(SNIPPET_MAX_LINE_CHARS).collect()
        } else {
            text
        };
        out.push((line_no, text));
    }

    let make = |lines: &[(usize, String)],
                truncated: bool,
                reason: Option<&'static str>|
     -> Result<String, ToolError> {
        let mut m = serde_json::Map::new();
        m.insert(
            "schema_version".to_string(),
            json!(mcp_output::SCHEMA_VERSION),
        );
        m.insert("mode".to_string(), json!(output_mode.as_str()));
        m.insert("path".to_string(), json!(path_raw));
        m.insert("start_line".to_string(), json!(want_start));
        let end_line = lines
            .last()
            .map(|(n, _)| *n)
            .unwrap_or_else(|| want_start.saturating_sub(1));
        m.insert("end_line".to_string(), json!(end_line));
        m.insert(
            "total_lines_known".to_string(),
            total_known.map_or(Value::Null, |t| json!(t)),
        );
        m.insert("truncated".to_string(), json!(truncated));
        if let Some(r) = reason {
            m.insert("truncate_reason".to_string(), json!(r));
        }
        m.insert("line_truncated".to_string(), json!(line_truncated));
        m.insert("max_output_chars".to_string(), json!(max_chars));
        let lines_value: Vec<Value> = match output_mode {
            OutputMode::Full => lines
                .iter()
                .map(|(n, text)| json!({ "n": n, "text": text }))
                .collect(),
            OutputMode::Compact => lines
                .iter()
                .map(|(n, text)| json!([n, text]))
                .collect(),
        };
        m.insert("lines".to_string(), Value::Array(lines_value));
        Ok(Value::Object(m).to_string())
    };

    let full = make(&out, truncated, truncate_reason)?;
    if max_chars == 0 || full.len() <= max_chars {
        return Ok(full);
    }
    // 预算截断：按整行二分出最大可放下的前缀（结尾更长，长度随行数单调）。
    let mut lo = 0usize;
    let mut hi = out.len();
    let mut best: Option<usize> = None;
    while lo <= hi {
        let mid = lo + (hi - lo) / 2;
        let probe = make(&out[..mid], true, Some("max_output_chars"))?;
        if probe.len() <= max_chars {
            best = Some(mid);
            lo = mid + 1;
        } else if mid == 0 {
            break;
        } else {
            hi = mid - 1;
        }
    }
    match best {
        Some(k) => make(&out[..k], true, Some("max_output_chars")),
        None => {
            let header_len = make(&[], false, None)?.len();
            let min_needed = make(&out[..1.min(out.len())], true, Some("max_output_chars"))?.len();
            Err(ToolError::output_too_small(max_chars, header_len, min_needed))
        }
    }
}


// ---------- recent_modified_files（T3.6） ----------

/// 匹配一切的 ItemMatcher：recent 只需要「索引里的候选」，mtime 过滤在拿回之后做。
struct MatchAll;

impl crate::index::ItemMatcher for MatchAll {
    fn matches(&self, _name: &str, _path: &str) -> bool {
        true
    }
}

/// 近期改动文件：索引可用时用 index::query_with + 匹配一切拿候选，再按 mtime 过滤/
/// 排序；索引不可用（返回 None）或根未被索引覆盖时回退有界遍历，并在 source 里标注。
fn run_recent_modified_files(args: &Value) -> Result<String, ToolError> {
    let now = now_unix_secs();
    let since_minutes = arg_usize(args, "since_minutes", 60, 1, 10_080) as u64;
    let since = now.saturating_sub(since_minutes * 60);
    let roots = resolve_roots(args)?;
    let exts = lower_list(args, "exts");
    let max_results = arg_usize(args, "max_results", 50, 1, 500);
    let include_dirs = arg_bool(args, "include_dirs", false);
    let include_hidden = arg_bool(args, "include_hidden", false);
    let prune_system = arg_bool(args, "prune_system", true);
    let budget_ms = arg_usize(args, "budget_ms", 10_000, 0, 600_000) as u128;
    let skip = skip_set(args);
    let (skip, prune_system) = relax_for_explicit_roots(skip, prune_system, &roots);
    // 逃生口：include_excluded=true ⇒ 不套用「默认不搜」排除（索引里没有这些目录，只能遍历）。
    let include_excluded = arg_bool(args, "include_excluded", false);
    // 显式把被排除目录本身当根 ⇒ 该前缀对本次搜索失效（与系统目录的 relax 同一道理），
    // 否则会出现「我指定了 F:/cache/temp/build 却 0 命中」这种最困惑的形态。
    let excluded_prefixes = crate::searcher::relax_excluded_for_roots(
        crate::searcher::excluded_prefix_snapshot(include_excluded),
        &roots,
    );
    let unreadable_roots: Vec<String> = roots
        .iter()
        .filter(|r| std::fs::read_dir(r.as_str()).is_err())
        .cloned()
        .collect();
    // 默认 recent（纯 mtime 降序）；显式 rank=relevance/path 时尊重调用方。
    let rank_mode = if args.get("rank").is_some() {
        RankMode::parse(args.get("rank"))
    } else {
        RankMode::Recent
    };
    let output_mode = OutputMode::parse(args.get("output"));
    let max_chars = arg_max_output_chars(args, DEFAULT_MAX_CHARS_RECENT);
    let params_fp = query_fingerprint("recent_modified_files", args);
    let ctx = RenderCtx::new(
        "recent_modified_files",
        output_mode,
        max_chars,
        0,
        &params_fp,
        now,
        Some(args),
    );

    let start = Instant::now();
    let mut files: Vec<FileEntry> = Vec::new();
    let mut source = "walk";
    let mut extras_meta: Option<(u64, u128, bool)> = None;
    let mut cand_truncated = false;

    // 整盘根才主动建索引；子目录根只在进程里已有索引时借用（索引是快照，
    // 刚改过的文件可能还没进去，所以不为了 recent 冷启动一趟 ~20s 的整盘建库）。
    let is_drive_query = roots_are_drives(&roots);
    // include_excluded=true 时整段跳过索引：索引建库时就剪掉了这些目录，
    // 拿它当候选只会给出「权威地不存在」的假阴性（本轮要修的正是这个）。
    if is_drive_query && !include_excluded {
        index::ensure_ready();
    }
    let budget = if budget_ms > 0 {
        Some(Duration::from_millis(budget_ms as u64))
    } else {
        None
    };
    if !include_excluded {
        if let Some((hits, entries, age, trunc, complete)) = index::query_with(
            &MatchAll,
            &roots,
            &exts,
            RECENT_INDEX_CANDIDATE_CAP,
            budget,
        ) {
            if complete {
                source = "index";
                cand_truncated = trunc;
                extras_meta = Some((entries, age, complete));
                files = hits
                    .into_iter()
                    .filter(|h| (include_dirs || !h.is_dir) && h.mtime >= since)
                    .map(|h| file_entry(&h))
                    .collect();
            }
        }
    }

    let mut scanned: u64 = 0;
    let mut timed_out = false;
    if source == "walk" {
        // 索引不可用 / 根未被索引覆盖：有界遍历兜底（source:"walk" 如实标注）。
        let out: Arc<Mutex<Vec<FileEntry>>> = Arc::new(Mutex::new(Vec::new()));
        let stop = Arc::new(AtomicBool::new(false));
        let timed = Arc::new(AtomicBool::new(false));
        let cap_hit = Arc::new(AtomicBool::new(false));
        let out_c = out.clone();
        let stop_c = stop.clone();
        let timed_c = timed.clone();
        let cap_c = cap_hit.clone();
        let skip_c = skip.clone();
        let exts_c = exts.clone();
        let excluded_c = excluded_prefixes.clone();
        let walk_start = Instant::now();
        scanned = walk_roots(&roots, include_hidden, stop.clone(), move |path, info| {
            if budget_ms > 0 && walk_start.elapsed().as_millis() >= budget_ms {
                timed_c.store(true, Ordering::Relaxed);
                return Step::Quit;
            }
            // 与 search_files / search_text 同一口径：盘根系统目录 + 默认排除的临时/缓存子树。
            if let Some(step) = walk_prune_step(path, info.depth, info.is_dir, prune_system, &excluded_c) {
                return step;
            }
            if is_skipped(path, &skip_c) {
                return if info.is_dir { Step::Skip } else { Step::Continue };
            }
            if info.is_dir {
                if !include_dirs {
                    return Step::Continue;
                }
            } else if !exts_c.is_empty() && !ext_matches(path, &exts_c) {
                return Step::Continue;
            }
            let mtime = mtime_secs(info.modified);
            if mtime < since {
                return Step::Continue;
            }
            let mut guard = out_c.lock().unwrap();
            guard.push(FileEntry {
                path: path.to_string_lossy().replace('\\', "/"),
                size: info.size,
                is_dir: info.is_dir,
                mtime_unix: mtime,
            });
            let full = guard.len() >= RECENT_INDEX_CANDIDATE_CAP;
            drop(guard);
            if full {
                cap_c.store(true, Ordering::Relaxed);
                stop_c.store(true, Ordering::Relaxed);
                Step::Quit
            } else {
                Step::Continue
            }
        });
        timed_out = timed.load(Ordering::Relaxed);
        cand_truncated = cap_hit.load(Ordering::Relaxed);
        files = out.lock().map(|g| g.clone()).unwrap_or_default();
    }

    // 先按排序模式排好再截断：max_results 截掉的必须是最不相关/最旧的尾巴。
    rank::sort_files(&mut files, rank_mode, now, &[]);
    let matched_total = files.len();
    let truncated = timed_out || cand_truncated || matched_total > max_results;
    if files.len() > max_results {
        files.truncate(max_results);
    }
    let reason = if truncated {
        Some(if timed_out { "timed_out" } else { "max_results" })
    } else {
        None
    };
    // 被候选上限截断时排序只对候选集成立，不能宣称全局最优。
    let rank_scope = if source == "index" && !cand_truncated {
        "global"
    } else {
        "page"
    };
    let mut extras = match (source, extras_meta) {
        ("index", Some((entries, age, complete))) => {
            index_extras(entries, age, complete, false, "index")
        }
        _ => json!({
            "source": "walk",
            "index_state": index::status(),
            "scanned": scanned,
            "unreadable_roots": unreadable_roots,
            "index_complete": false,
            "index_stale": false,
        }),
    };
    if let Some(o) = extras.as_object_mut() {
        o.insert("since_minutes".to_string(), json!(since_minutes));
        o.insert("since_unix".to_string(), json!(since));
        o.insert("matched_total".to_string(), json!(matched_total));
    }

    finish_files(
        &ctx,
        start,
        "",
        &roots,
        extras,
        files,
        timed_out,
        truncated,
        reason,
        false,
        rank_mode,
        rank_scope,
        &[],
        &excluded_prefixes,
    )
}

// ---------- 遍历 ----------

/// 并行读索引给出的候选文件做内容匹配；命中 max_files 或超出 budget_ms 立即停。
fn search_text_candidates(
    cands: &[index::Hit],
    re: &Regex,
    max_bytes: u64,
    per_file: usize,
    max_files: usize,
    budget_ms: u128,
    start: Instant,
) -> (Vec<TextEntry>, bool) {
    let results: Mutex<Vec<TextEntry>> = Mutex::new(Vec::new());
    let cursor = std::sync::atomic::AtomicUsize::new(0);
    let stop = AtomicBool::new(false);
    let timed_out = AtomicBool::new(false);
    let workers = crate::qos::foreground_threads();

    std::thread::scope(|scope| {
        for _ in 0..workers {
            scope.spawn(|| loop {
                if stop.load(Ordering::Relaxed) {
                    break;
                }
                if budget_ms > 0 && start.elapsed().as_millis() >= budget_ms {
                    timed_out.store(true, Ordering::Relaxed);
                    stop.store(true, Ordering::Relaxed);
                    break;
                }
                let i = cursor.fetch_add(1, Ordering::Relaxed);
                let Some(cand) = cands.get(i) else { break };
                let Ok(Some(hit)) = search_file(Path::new(&cand.path), re, max_bytes) else {
                    continue;
                };
                let matches: Vec<(usize, String)> = hit
                    .matches
                    .iter()
                    .take(per_file)
                    .map(|m| (m.line_num, m.line.clone()))
                    .collect();
                let mut guard = results.lock().unwrap();
                if guard.len() < max_files {
                    guard.push(TextEntry {
                        path: hit.path,
                        size: hit.file_size,
                        mtime_unix: mtime_secs(hit.modified),
                        match_count: hit.matches.len(),
                        matches,
                    });
                }
                let full = guard.len() >= max_files;
                drop(guard);
                if full {
                    stop.store(true, Ordering::Relaxed);
                    break;
                }
            });
        }
    });

    (results.into_inner().unwrap_or_default(), timed_out.load(Ordering::Relaxed))
}

/// 并行遍历若干根目录；回调返回 `Step::Quit` 或外部 `stop` 置位时立即结束整次遍历。
fn walk_roots<F>(roots: &[String], include_hidden: bool, stop: Arc<AtomicBool>, visit: F) -> u64
where
    F: Fn(&Path, &fastwalk::Info) -> Step + Sync,
{
    let paths: Vec<PathBuf> = roots.iter().map(PathBuf::from).collect();
    let opts = fastwalk::Options {
        include_hidden,
        threads: crate::qos::foreground_threads(),
        // Agent 的搜索请求也是前台请求：保持正常优先级
        background: false,
    };
    fastwalk::walk(&paths, &opts, &stop, visit)
}

/// 遍历回调的剪枝判定（search_files / search_text / recent_modified_files 共用一套口径）。
///
/// - 盘根系统目录（C:\Windows、Program Files…）：prune_system 为真时整棵剪掉；
/// - 默认排除的临时/缓存子树（<盘>/cache/{temp,tmp,.temp}、系统临时目录）：与建索引时
///   searcher::is_excluded_path 同一口径，prune_system 为真且没走逃生口时整棵剪掉；
/// - roots 自身（depth 0）不剪：否则显式 --roots 一个子树会 0 命中。
///
/// 返回 None 表示不剪，由调用方继续走后续过滤（skip_dirs / exts / 匹配）。
fn walk_prune_step(
    path: &Path,
    depth: usize,
    is_dir: bool,
    prune_system: bool,
    excluded: &[String],
) -> Option<Step> {
    if depth == 0 {
        return None;
    }
    // 两层策略**解耦**：
    //   1. prune_system：盘符下的系统大头目录（Windows / Program Files / $Recycle.Bin…），由
    //      `prune_system` 参数控制（--no-prune 只关这一层，帮助/schema 是这么承诺的）；
    //   2. 临时/缓存排除前缀：由 `include_excluded`（或 RUST_SEEK_INDEX_TEMP）控制，
    //      **不**受 prune_system 影响 —— 否则 --no-prune 会顺带搜出 F:/cache/temp，
    //      让「索引/遍历同一口径」再次分叉。
    let system_hit = prune_system && path_is_system_root(path);
    let excluded_hit = crate::searcher::path_in_excluded_prefixes(path, excluded);
    if system_hit || excluded_hit {
        Some(if is_dir { Step::Skip } else { Step::Continue })
    } else {
        None
    }
}

// ---------- 参数解析 ----------

fn arg_str(args: &Value, key: &str) -> Option<String> {
    args.get(key)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
}

fn arg_bool(args: &Value, key: &str, default: bool) -> bool {
    args.get(key).and_then(Value::as_bool).unwrap_or(default)
}

fn arg_usize(args: &Value, key: &str, default: usize, lo: usize, hi: usize) -> usize {
    args.get(key)
        .and_then(Value::as_u64)
        .map(|v| (v as usize).clamp(lo, hi))
        .unwrap_or(default)
}

/// 可选整数参数（不夹取）：用于区分「没传」与「传了 0」。
fn arg_opt_usize(args: &Value, key: &str) -> Option<usize> {
    args.get(key).and_then(Value::as_u64).map(|v| v as usize)
}

fn lower_list(args: &Value, key: &str) -> HashSet<String> {
    args.get(key)
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter_map(Value::as_str)
                .map(|s| s.trim().trim_start_matches('.').to_ascii_lowercase())
                .filter(|s| !s.is_empty())
                .collect()
        })
        .unwrap_or_default()
}

fn skip_set(args: &Value) -> HashSet<String> {
    let mut set: HashSet<String> = DEFAULT_SKIP.iter().map(|s| s.to_string()).collect();
    set.extend(lower_list(args, "skip_dirs"));
    set
}

/// 未指定 roots 时用工作目录（MCP 客户端通常把 cwd 设成项目根），
/// 让 Agent 的「找 XX 文件」默认落在项目里、几十毫秒出结果；
/// cwd 是盘符根、系统目录或者干脆拿不到时才退回所有本地磁盘。
fn default_roots() -> Vec<String> {
    if let Ok(cwd) = std::env::current_dir() {
        let p = cwd.to_string_lossy().replace('\\', "/");
        let depth = Path::new(&p).components().count();
        if depth >= 3 && !path_is_system_root(Path::new(&p)) {
            return vec![p];
        }
    }
    integration::local_drives().into_iter().map(|d| format!("{d}/")).collect()
}

/// 未指定 roots 时用工作目录 / 所有本地磁盘；不存在的路径直接剔除，避免整体报错
fn resolve_roots(args: &Value) -> Result<Vec<String>, ToolError> {
    let raw: Vec<String> = match args.get("roots").and_then(Value::as_array) {
        Some(items) => items
            .iter()
            .filter_map(Value::as_str)
            .map(|s| {
                let s = s.trim().replace('\\', "/");
                // "F:" -> "F:/"：少个斜杠时 Path::new("F:") 不是绝对路径，
                // roots_are_drives 也只认 len==3，整盘查询会绕过索引退化成
                // 16 线程全盘遍历（实测 4s+ 对 80ms）。补斜杠即可走索引。
                if s.len() == 2 && s.as_bytes()[0].is_ascii_alphabetic() && s.as_bytes()[1] == b':' {
                    format!("{s}/")
                } else {
                    s
                }
            })
            .filter(|s| !s.is_empty())
            .collect(),
        None => default_roots(),
    };
    if raw.is_empty() {
        return Err(ToolError::no_roots(&raw));
    }
    let mut out = Vec::new();
    for r in &raw {
        if Path::new(r).exists() {
            out.push(r.clone());
        }
    }
    if out.is_empty() {
        return Err(ToolError::no_roots(&raw));
    }
    Ok(out)
}

// ---------- 匹配辅助 ----------

fn build_regex(pattern: &str, is_regex: bool, case_sensitive: bool) -> Result<Regex, ToolError> {
    // 粘贴来的模式常带 BOM / 零宽字符 / 首尾空白：不清洗就永远 0 命中
    let (pattern, _) = crate::searcher::clean_pattern(pattern);
    let src = if is_regex {
        pattern.clone()
    } else {
        regex::escape(&pattern)
    };
    RegexBuilder::new(&src)
        .case_insensitive(!case_sensitive)
        .build()
        .map_err(|e| ToolError::bad_pattern(&pattern, &e.to_string()))
}
/// 显式指定的根本身若落在剪枝规则里（`.../target`、`C:/Program Files/...`、
/// `node_modules/...`），把该段从剪枝集合里去掉、并关掉系统目录剪枝：
/// 用户已经点名要这个目录，再按同名段剪掉就是「静默 0 命中」。
fn relax_for_explicit_roots(
    mut skip: HashSet<String>,
    mut prune_system: bool,
    roots: &[String],
) -> (HashSet<String>, bool) {
    for r in roots {
        let p = Path::new(r);
        for c in p.components() {
            if let std::path::Component::Normal(s) = c {
                if let Some(n) = s.to_str() {
                    skip.remove(&n.to_ascii_lowercase());
                }
            }
        }
        if path_is_system_root(p) || path_is_user_library_noise(p) {
            prune_system = false;
        }
    }
    (skip, prune_system)
}

fn is_skipped(path: &Path, skip: &HashSet<String>) -> bool {
    path.components().any(|c| match c {
        std::path::Component::Normal(s) => s
            .to_str()
            .map_or(false, |n| skip.contains(&n.to_ascii_lowercase())),
        _ => false,
    })
}

fn ext_matches(path: &Path, exts: &HashSet<String>) -> bool {
    path.extension()
        .and_then(|e| e.to_str())
        .map_or(false, |e| exts.contains(&e.to_ascii_lowercase()))
}

fn fmt_time(t: std::time::SystemTime) -> String {
    let dt: chrono::DateTime<chrono::Local> = t.into();
    dt.format("%Y-%m-%d %H:%M").to_string()
}

fn now_unix_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// roots 全是卷根（`C:/`、`D:/`，或 Unix/macOS 的 `/`）时才可能有对应的整盘索引。
fn roots_are_drives(roots: &[String]) -> bool {
    !roots.is_empty()
        && roots.iter().all(|r| {
            let b = r.as_bytes();
            let windows_drive = b.len() == 3
                && b[0].is_ascii_alphabetic()
                && b[1] == b':'
                && (b[2] == b'/' || b[2] == b'\\');
            // macOS/Linux 的整个卷根也是「整盘」。
            windows_drive || r == "/"
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn volume_roots_are_recognised() {
        assert!(roots_are_drives(&["C:/".to_string(), "D:\\".to_string()]));
        assert!(roots_are_drives(&["/".to_string()]));
        assert!(!roots_are_drives(&["/Users/a".to_string()]));
        assert!(!roots_are_drives(&[]));
    }

    /// 裸盘符必须在 resolve 阶段补齐斜杠，否则整盘查询绕过索引（4s+ vs 80ms）。
    #[test]
    fn bare_drive_root_is_normalised() {
        // 不能硬编码盘符：`resolve_roots` 会过滤掉不存在的路径（mcp.rs:2143），
        // 而 CI runner 通常只有 C:/D:，写死 "F:" 会必然失败（2026-12-08 CI 实测）。
        // 这里取「当前工作目录所在盘」，只断言归一化语义本身。
        let drive = std::env::current_dir()
            .ok()
            .and_then(|d| {
                // 必须在闭包内把 Component 转成 owned String：Component 借用了 `d`，
                // 若直接 `and_then(|d| d.components().next())` 会返回借用值（E0515）。
                match d.components().next()? {
                    std::path::Component::Prefix(p) => {
                        Some(p.as_os_str().to_string_lossy().replace('\\', "/"))
                    }
                    _ => None,
                }
            })
            .filter(|p| p.len() == 2 && p.ends_with(':'))
            .expect("当前工作目录应带盘符前缀");
        let want = format!("{drive}/");
        let roots = resolve_roots(&serde_json::json!({ "roots": [drive] })).expect("roots 应有效");
        assert_eq!(roots, vec![want], "裸盘符必须补尾斜杠，否则整盘查询绕过索引退化成全盘遍历");
        assert!(roots_are_drives(&roots));
    }

    // ---------- M3 T3.1/T3.2/T3.7：输出契约 v2 / 分页 cursor / 结构化错误 ----------

    fn call_tool_json(name: &str, args: Value) -> Value {
        let params = json!({ "name": name, "arguments": args });
        call_tool(&params).expect("工具错误应走文本内 JSON，不走 JSON-RPC error")
    }

    fn result_text(result: &Value) -> &str {
        result["content"][0]["text"].as_str().expect("content[0].text")
    }

    fn result_doc(result: &Value) -> Value {
        serde_json::from_str(result_text(result)).expect("工具文本必须是 JSON")
    }

    fn error_code(result: &Value) -> String {
        assert_eq!(result["isError"], json!(true), "工具错误必须 isError:true");
        let v = result_doc(result);
        v["error"]["code"].as_str().expect("error.code").to_string()
    }

    fn fixture_dir(tag: &str, files: &[String]) -> PathBuf {
        let root = std::env::temp_dir().join(format!(
            "rust-seek-m3a-{tag}-{}-{}",
            std::process::id(),
            now_unix_secs()
        ));
        std::fs::create_dir_all(&root).expect("create fixture dir");
        for name in files {
            std::fs::write(root.join(name), b"hello m3a\n").expect("write fixture file");
        }
        root
    }

    fn fwd(p: &Path) -> String {
        p.to_string_lossy().replace('\\', "/")
    }

    /// compact 的 dirs 是前缀树：节点 `[段名, 父下标, files]`，根节点的父下标为 -1；
    /// 完整目录 = 祖先段名用 "/" 依次拼接（与 full 的 path 口径一致）。
    fn dirs_node_path(dirs: &[Value], idx: usize) -> String {
        let mut segs: Vec<&str> = Vec::new();
        let mut cur = Some(idx);
        while let Some(i) = cur {
            let node = &dirs[i];
            segs.push(node[0].as_str().unwrap());
            let parent = node[1].as_i64().unwrap();
            cur = if parent < 0 { None } else { Some(parent as usize) };
        }
        segs.reverse();
        segs.join("/")
    }

    fn doc_paths(doc: &Value) -> Vec<String> {
        let mut out = Vec::new();
        if let Some(dirs) = doc["dirs"].as_array() {
            for (i, node) in dirs.iter().enumerate() {
                let base = dirs_node_path(dirs, i);
                for f in node[2].as_array().unwrap() {
                    let name = f[0].as_str().unwrap();
                    out.push(if base.is_empty() {
                        name.to_string()
                    } else {
                        format!("{base}/{name}")
                    });
                }
            }
        } else if let Some(files) = doc["files"].as_array() {
            for f in files {
                out.push(f["path"].as_str().unwrap().to_string());
            }
        }
        out
    }

    #[test]
    fn bad_regex_returns_structured_error() {
        let r = call_tool_json(
            "search_files",
            json!({ "pattern": "(", "roots": ["F:/projects/rust-seek"] }),
        );
        assert_eq!(error_code(&r), "E_BAD_PATTERN");
        let v = result_doc(&r);
        assert!(v["error"]["hint"].as_str().unwrap().contains("正则"));
        assert!(v["error"]["suggestion"].as_str().unwrap().contains("regex:false"));
        assert_eq!(v["schema_version"], json!(3));
    }

    #[test]
    fn missing_pattern_returns_structured_error() {
        let r = call_tool_json("search_files", json!({}));
        assert_eq!(error_code(&r), "E_MISSING_ARGUMENT");
    }

    #[test]
    fn nonexistent_roots_returns_structured_error() {
        let r = call_tool_json(
            "search_files",
            json!({ "pattern": "x", "roots": ["Z:/definitely-not-exist-m3a"] }),
        );
        assert_eq!(error_code(&r), "E_NO_ROOTS");
    }

    #[test]
    fn bad_cursor_returns_cursor_expired() {
        let r = call_tool_json(
            "search_files",
            json!({ "pattern": "x", "roots": ["F:/projects/rust-seek"], "cursor": "!!!not-a-cursor!!!" }),
        );
        assert_eq!(error_code(&r), "E_CURSOR_EXPIRED");
    }

    #[test]
    fn tiny_budget_returns_output_too_small() {
        let root = fixture_dir("tiny", &["a.txt".to_string()]);
        let r = call_tool_json(
            "search_files",
            json!({ "pattern": "a", "roots": [fwd(&root)], "max_output_chars": 40 }),
        );
        assert_eq!(error_code(&r), "E_OUTPUT_TOO_SMALL");
    }

    #[test]
    fn ping_still_works_after_tool_error() {
        let mut out: Vec<u8> = Vec::new();
        let bad = json!({
            "jsonrpc": "2.0", "id": 1, "method": "tools/call",
            "params": { "name": "search_files", "arguments": { "pattern": "(" } }
        });
        assert!(handle_one(&bad, &mut out).unwrap());
        out.clear();
        let ping = json!({ "jsonrpc": "2.0", "id": 2, "method": "ping" });
        assert!(handle_one(&ping, &mut out).unwrap());
        let resp: Value = serde_json::from_str(String::from_utf8(out).unwrap().trim()).unwrap();
        assert_eq!(resp["result"], json!({}));
    }

    #[test]
    fn full_and_compact_are_lossless_over_mcp() {
        let names: Vec<String> = ["a_one.txt", "b_two.txt", "c_three.txt", "d_four.txt"]
            .iter()
            .map(|s| s.to_string())
            .collect();
        let root = fixture_dir("lossless", &names);
        let p = fwd(&root);
        let full = call_tool_json(
            "search_files",
            json!({ "pattern": "one|two|three|four", "roots": [p.clone()], "output": "full", "max_output_chars": 0 }),
        );
        let compact = call_tool_json(
            "search_files",
            json!({ "pattern": "one|two|three|four", "roots": [p], "output": "compact", "max_output_chars": 0 }),
        );
        let full_doc = result_doc(&full);
        let compact_doc = result_doc(&compact);
        assert_eq!(compact_doc["schema_version"], json!(3));
        assert_eq!(compact_doc["mode"], json!("compact"));
        assert_eq!(full_doc["mode"], json!("full"));
        let mut a = doc_paths(&full_doc);
        let mut b = doc_paths(&compact_doc);
        a.sort();
        b.sort();
        assert_eq!(a, b);
        assert_eq!(a.len(), 4);
        // full 保持 v5.14 逐文件对象结构
        for f in full_doc["files"].as_array().unwrap() {
            for key in ["path", "size", "is_dir", "modified"] {
                assert!(f.get(key).is_some(), "full 缺字段 {key}");
            }
        }
    }

    #[test]
    fn max_output_chars_caps_tool_text_bytes() {
        let names: Vec<String> = (0..80).map(|i| format!("file_{i:03}.txt")).collect();
        let root = fixture_dir("budget", &names);
        let r = call_tool_json(
            "search_files",
            json!({ "pattern": "file_", "roots": [fwd(&root)], "max_output_chars": 1000 }),
        );
        let text = result_text(&r);
        assert!(text.len() <= 1000, "工具文本 {} B > cap 1000", text.len());
        let doc = result_doc(&r);
        assert_eq!(doc["truncated"], json!(true));
        assert_eq!(doc["truncate_reason"], json!("max_output_chars"));
        assert!(doc["next_cursor"].is_string());
    }

    #[test]
    fn cursor_pagination_over_mcp_is_complete() {
        let names: Vec<String> = (0..60).map(|i| format!("item_{i:03}.txt")).collect();
        let root = fixture_dir("pages", &names);
        let p = fwd(&root);
        let query = json!({ "pattern": "item_", "roots": [p.clone()], "max_output_chars": 1500 });
        let first = call_tool_json("search_files", query);
        let mut cursor_doc = result_doc(&first);
        let mut collected = doc_paths(&cursor_doc);
        let mut guard = 0;
        while let Some(tok) = cursor_doc["next_cursor"].as_str() {
            guard += 1;
            assert!(guard < 100, "分页没有收敛");
            // 只传 cursor：token 自包含查询（以 token 内为准）
            let page = call_tool_json("search_files", json!({ "cursor": tok }));
            assert!(result_text(&page).len() <= 1500);
            cursor_doc = result_doc(&page);
            collected.extend(doc_paths(&cursor_doc));
        }
        let all = call_tool_json(
            "search_files",
            json!({ "pattern": "item_", "roots": [p], "max_output_chars": 0 }),
        );
        let mut expected = doc_paths(&result_doc(&all));
        expected.sort();
        collected.sort();
        assert_eq!(collected, expected, "cursor 分页必须不重不漏");
    }

    #[test]
    fn cursor_fingerprint_mismatch_is_rejected() {
        // 结果条数要足够多、预算要足够稳，才能保证「一定被截断并给出 cursor」：
        // 原来 30 条 + 900B 依赖路径长度（CI 的临时目录比本机短），
        // 在短路径下可能一页放完 ⇒ 没有 next_cursor ⇒ expect 失败（2026-12-08 CI 实测）。
        // 200 条 × 每条约 60B ≈ 12KB 远超 2000B，且 2000B 又远高于 E_OUTPUT_TOO_SMALL 的头部下限。
        let names: Vec<String> = (0..200).map(|i| format!("fp_{i:03}.txt")).collect();
        let root = fixture_dir("fp", &names);
        let p = fwd(&root);
        let first = call_tool_json(
            "search_files",
            json!({ "pattern": "fp_", "roots": [p.clone()], "max_output_chars": 2000 }),
        );
        let doc = result_doc(&first);
        let tok = doc["next_cursor"].as_str().expect("应被预算截断").to_string();
        // 同一个 cursor 换 pattern：指纹不符必须拒绝
        let bad = call_tool_json(
            "search_files",
            json!({ "pattern": "other_", "roots": [p], "cursor": tok }),
        );
        assert_eq!(error_code(&bad), "E_CURSOR_EXPIRED");
    }

    // ---------- M3 T3.3 / T3.5 / T3.6：相关性排序 / read_snippet / recent_modified_files ----------

    fn m3b_dir(tag: &str) -> PathBuf {
        let root = std::env::temp_dir().join(format!(
            "rust-seek-m3b-{tag}-{}-{}",
            std::process::id(),
            now_unix_secs()
        ));
        std::fs::create_dir_all(&root).expect("create m3b dir");
        root
    }

    fn write_fixture(path: &Path, body: &str) {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).expect("create parent");
        }
        std::fs::write(path, body.as_bytes()).expect("write fixture file");
    }

    fn set_mtime(path: &Path, unix: u64) {
        let f = std::fs::File::options()
            .write(true)
            .open(path)
            .expect("open for set_modified");
        f.set_modified(UNIX_EPOCH + Duration::from_secs(unix))
            .expect("set mtime");
    }

    fn numbered_body(n: usize) -> String {
        (1..=n).map(|i| format!("line{i}\n")).collect()
    }

    #[test]
    fn read_snippet_returns_requested_range() {
        let root = m3b_dir("snippet-range");
        let p = root.join("sample.txt");
        write_fixture(&p, &numbered_body(10));
        let r = call_tool_json(
            "read_snippet",
            json!({ "path": fwd(&p), "start_line": 3, "end_line": 5 }),
        );
        let doc = result_doc(&r);
        assert_eq!(doc["schema_version"], json!(3));
        assert_eq!(doc["mode"], json!("compact"));
        assert_eq!(doc["start_line"], json!(3));
        assert_eq!(doc["end_line"], json!(5));
        // 显式区间只读到所需行，总行数未知（不整文件扫）
        assert_eq!(doc["total_lines_known"], Value::Null);
        assert_eq!(doc["truncated"], json!(false));
        assert_eq!(doc["lines"], json!([[3, "line3"], [4, "line4"], [5, "line5"]]));
    }

    #[test]
    fn read_snippet_reads_to_eof_and_reports_total() {
        let root = m3b_dir("snippet-eof");
        let p = root.join("sample.txt");
        write_fixture(&p, &numbered_body(10));
        let doc = result_doc(&call_tool_json(
            "read_snippet",
            json!({ "path": fwd(&p), "start_line": 8 }),
        ));
        assert_eq!(doc["start_line"], json!(8));
        assert_eq!(doc["end_line"], json!(10));
        assert_eq!(doc["total_lines_known"], json!(10));
        assert_eq!(doc["truncated"], json!(false));
        assert_eq!(doc["lines"].as_array().unwrap().len(), 3);
    }

    #[test]
    fn read_snippet_around_line_and_mutual_exclusion() {
        let root = m3b_dir("snippet-around");
        let p = root.join("sample.txt");
        write_fixture(&p, &numbered_body(10));
        let doc = result_doc(&call_tool_json(
            "read_snippet",
            json!({ "path": fwd(&p), "around_line": 5, "context": 1 }),
        ));
        assert_eq!(doc["start_line"], json!(4));
        assert_eq!(doc["end_line"], json!(6));
        assert_eq!(doc["lines"], json!([[4, "line4"], [5, "line5"], [6, "line6"]]));
        let bad = call_tool_json(
            "read_snippet",
            json!({ "path": fwd(&p), "around_line": 5, "start_line": 1 }),
        );
        assert_eq!(error_code(&bad), "E_INVALID_ARGUMENT");
    }

    #[test]
    fn read_snippet_rejects_binary_file() {
        let root = m3b_dir("snippet-bin");
        let p = root.join("blob.bin");
        std::fs::write(&p, [0x41u8, 0x00, 0x42, 0x43]).expect("write binary fixture");
        let bad = call_tool_json("read_snippet", json!({ "path": fwd(&p) }));
        assert_eq!(error_code(&bad), "E_BINARY_FILE");
    }

    #[test]
    fn read_snippet_missing_file_and_directory() {
        let root = m3b_dir("snippet-missing");
        let missing = root.join("nope.txt");
        assert_eq!(
            error_code(&call_tool_json("read_snippet", json!({ "path": fwd(&missing) }))),
            "E_NOT_FOUND"
        );
        assert_eq!(
            error_code(&call_tool_json("read_snippet", json!({ "path": fwd(&root) }))),
            "E_IS_DIRECTORY"
        );
    }

    #[test]
    fn read_snippet_truncates_by_output_budget() {
        let root = m3b_dir("snippet-budget");
        let p = root.join("long.txt");
        let body: String = (0..100)
            .map(|i| format!("line{i:03}_{}\n", "x".repeat(70)))
            .collect();
        write_fixture(&p, &body);
        let r = call_tool_json(
            "read_snippet",
            json!({ "path": fwd(&p), "max_output_chars": 600 }),
        );
        let text = result_text(&r).to_string();
        assert!(text.len() <= 600, "工具文本 {} B > cap 600", text.len());
        let doc = result_doc(&r);
        assert_eq!(doc["truncated"], json!(true));
        assert_eq!(doc["truncate_reason"], json!("max_output_chars"));
        assert!(doc["end_line"].as_u64().unwrap() < 100);
    }

    #[test]
    fn read_snippet_max_lines_and_line_truncation() {
        let root = m3b_dir("snippet-lines");
        let p = root.join("big.txt");
        let mut body = format!("{}\n", "a".repeat(2500));
        for i in 2..=10 {
            body.push_str(&format!("line{i}\n"));
        }
        write_fixture(&p, &body);
        let doc = result_doc(&call_tool_json(
            "read_snippet",
            json!({ "path": fwd(&p), "max_lines": 3 }),
        ));
        assert_eq!(doc["lines"].as_array().unwrap().len(), 3);
        assert_eq!(doc["truncated"], json!(true));
        assert_eq!(doc["truncate_reason"], json!("max_lines"));
        assert_eq!(doc["line_truncated"], json!(true));
        assert_eq!(
            doc["lines"][0][1].as_str().unwrap().chars().count(),
            SNIPPET_MAX_LINE_CHARS
        );
    }

    #[test]
    fn rank_relevance_reorders_versus_path() {
        let root = m3b_dir("rank");
        // build 不在默认剪枝名单里（target 会被遍历整棵剪掉），但属于构建目录。
        // 字典序 build/ < src/；相关性应把源码目录的同名文件排在构建产物前。
        write_fixture(&root.join("build/cargo.rs"), "x");
        write_fixture(&root.join("src/cargo.rs"), "x");
        let p = fwd(&root);
        let path_doc = result_doc(&call_tool_json(
            "search_files",
            json!({ "pattern": "cargo", "roots": [p.clone()], "rank": "path" }),
        ));
        let rel_doc = result_doc(&call_tool_json(
            "search_files",
            json!({ "pattern": "cargo", "roots": [p], "rank": "relevance" }),
        ));
        let path_first = doc_paths(&path_doc)[0].clone();
        let rel_first = doc_paths(&rel_doc)[0].clone();
        assert!(
            path_first.ends_with("build/cargo.rs"),
            "rank=path 应为字典序: {path_first}"
        );
        assert!(
            rel_first.ends_with("src/cargo.rs"),
            "rank=relevance 应把源码目录排在构建产物前: {rel_first}"
        );
        assert_eq!(rel_doc["rank"], json!("relevance"));
        // 遍历路径在 max_results 处早停，只能声称「已收集集合内」排序
        assert_eq!(rel_doc["rank_scope"], json!("page"));
    }

    #[test]
    fn rank_recent_mode_is_mtime_desc() {
        let root = m3b_dir("rank-recent");
        let now = now_unix_secs();
        let old = root.join("rf_old.rs");
        let mid = root.join("rf_mid.rs");
        let new = root.join("rf_new.rs");
        for (p, age) in [(&old, 7200u64), (&mid, 3600), (&new, 60)] {
            write_fixture(p, "x");
            set_mtime(p, now - age);
        }
        let doc = result_doc(&call_tool_json(
            "search_files",
            json!({ "pattern": "rf_", "roots": [fwd(&root)], "rank": "recent" }),
        ));
        let paths = doc_paths(&doc);
        assert_eq!(paths.len(), 3, "{paths:?}");
        assert!(paths[0].ends_with("rf_new.rs"), "{paths:?}");
        assert!(paths[1].ends_with("rf_mid.rs"), "{paths:?}");
        assert!(paths[2].ends_with("rf_old.rs"), "{paths:?}");
        assert_eq!(doc["rank"], json!("recent"));
    }

    #[test]
    fn recent_modified_files_filters_and_sorts_by_mtime() {
        let root = m3b_dir("recent");
        let now = now_unix_secs();
        let fresh = root.join("fresh.txt");
        let older = root.join("older.txt");
        let stale = root.join("stale.txt");
        for (p, age) in [(&fresh, 60u64), (&older, 3600), (&stale, 9000)] {
            write_fixture(p, "x");
            set_mtime(p, now - age);
        }
        let doc = result_doc(&call_tool_json(
            "recent_modified_files",
            json!({ "roots": [fwd(&root)], "since_minutes": 120, "max_results": 10 }),
        ));
        let paths = doc_paths(&doc);
        assert_eq!(doc["since_minutes"], json!(120));
        assert_eq!(doc["rank"], json!("recent"));
        assert_eq!(doc["count"], json!(2), "{paths:?}");
        assert!(paths[0].ends_with("fresh.txt"), "{paths:?}");
        assert!(paths[1].ends_with("older.txt"), "{paths:?}");
    }

    #[test]
    fn recent_modified_files_respects_exts_and_include_dirs() {
        let root = m3b_dir("recent-exts");
        let now = now_unix_secs();
        let rs = root.join("a.rs");
        let txt = root.join("b.txt");
        write_fixture(&rs, "x");
        write_fixture(&txt, "x");
        set_mtime(&rs, now - 30);
        set_mtime(&txt, now - 30);
        std::fs::create_dir_all(root.join("sub")).expect("create subdir");
        let doc = result_doc(&call_tool_json(
            "recent_modified_files",
            json!({ "roots": [fwd(&root)], "exts": ["rs"], "include_dirs": true, "since_minutes": 60, "max_results": 10 }),
        ));
        let paths = doc_paths(&doc);
        assert!(paths.iter().any(|p| p.ends_with("a.rs")), "{paths:?}");
        assert!(!paths.iter().any(|p| p.ends_with("b.txt")), "{paths:?}");
        assert!(
            paths.iter().any(|p| p.ends_with("/sub")),
            "include_dirs=true 应包含目录: {paths:?}"
        );
    }

    #[test]
    fn recent_modified_files_truncates_with_matched_total() {
        let root = m3b_dir("recent-trunc");
        let now = now_unix_secs();
        for i in 0..5u64 {
            let p = root.join(format!("f{i}.txt"));
            write_fixture(&p, "x");
            set_mtime(&p, now - 10 - i);
        }
        let doc = result_doc(&call_tool_json(
            "recent_modified_files",
            json!({ "roots": [fwd(&root)], "max_results": 2, "since_minutes": 60 }),
        ));
        assert_eq!(doc["count"], json!(2));
        assert_eq!(doc["truncated"], json!(true));
        assert_eq!(doc["truncate_reason"], json!("max_results"));
        assert_eq!(doc["matched_total"], json!(5));
    }

    /// T1.1c：零命中信任判定 —— 只有「索引完整」且（不可疑 或 delta 新鲜）才采信索引，
    /// 其余情况必须留给兜底路径；这是「索引不完整/不可信才走遍历」的可判定表达。
    #[test]
    fn trust_zero_hit_requires_complete_and_fresh_delta() {
        assert!(trust_index_result(true, false, false), "完整且不可疑 ⇒ 采信");
        assert!(trust_index_result(true, false, true), "完整 + delta 新鲜 ⇒ 采信");
        assert!(trust_index_result(true, true, true), "完整 + delta 新鲜 ⇒ 零命中可直接采信");
        assert!(!trust_index_result(true, true, false), "可疑且 delta 不新鲜 ⇒ 不可采信");
        assert!(!trust_index_result(false, false, true), "索引不完整 ⇒ 必须兜底遍历");
        assert!(!trust_index_result(false, true, true), "索引不完整 ⇒ 必须兜底遍历");
    }

    // ---------- T1.1q 排除口径：遍历侧统一 + 显式逃生口 + 零结果提示 ----------

    /// 造一个「普通目录 + 默认排除子树」夹具：base/plain 与 base/cache/temp 各一个文件。
    /// 返回 (base, excluded_dir)；调用方负责 remove_dir_all。
    fn excluded_fixture(tag: &str, plain_name: &str, excluded_name: &str) -> (PathBuf, PathBuf) {
        let base = std::env::temp_dir().join(format!(
            "rust-seek-incl-{tag}-{}-{}",
            std::process::id(),
            now_unix_secs()
        ));
        let excluded = base.join("cache").join("temp");
        write_fixture(&excluded.join(excluded_name), "needle body\n");
        write_fixture(&base.join("plain").join(plain_name), "needle body\n");
        (base, excluded)
    }

    /// 遍历剪枝判定：默认排除子树要剪；include_excluded（空集合）不剪；roots 自身不剪。
    #[test]
    fn walk_prune_step_prunes_excluded_prefix_only_when_asked() {
        let ex = vec!["f:/cache/temp".to_string()];
        assert!(matches!(
            walk_prune_step(Path::new("F:/cache/temp/a"), 1, true, true, &ex),
            Some(Step::Skip)
        ));
        assert!(matches!(
            walk_prune_step(Path::new("F:/cache/temp/a.txt"), 1, false, true, &ex),
            Some(Step::Continue)
        ));
        assert!(
            walk_prune_step(Path::new("F:/cache/temp/a.txt"), 1, false, true, &[]).is_none(),
            "include_excluded=true（空快照）⇒ 不剪"
        );
        assert!(
            walk_prune_step(Path::new("F:/cache/temp/a.txt"), 0, false, true, &ex).is_none(),
            "roots 自身不剪"
        );
        // T1.1q 修正：排除前缀与 prune_system **解耦** —— --no-prune 只关系统大头目录，
        // 不能再顺带把临时/缓存目录搜出来（否则索引与遍历口径又分叉）。
        assert!(
            matches!(
                walk_prune_step(Path::new("F:/cache/temp/a.txt"), 1, false, false, &ex),
                Some(Step::Continue)
            ),
            "prune_system=false 时排除前缀仍然生效（只关系统目录剪枝）"
        );
        assert!(
            walk_prune_step(Path::new("C:/Windows/a.txt"), 1, false, false, &ex).is_none(),
            "prune_system=false ⇒ 系统目录不剪"
        );
        assert!(
            walk_prune_step(Path::new("F:/cache/temp2/a.txt"), 1, false, true, &ex).is_none(),
            "同名前缀不许误吃"
        );
    }

    /// 索引零命中路径与遍历路径共用 finish_files/finish_text：直接验证渲染层的加性字段，
    /// 保证「source:index + count 0」也会带 excluded_hint（正是审计里最误导的形态）。
    #[test]
    fn finish_files_zero_hit_carries_hint_for_index_source() {
        let excluded = vec!["f:/cache/temp".to_string()];
        let ctx = RenderCtx::new("search_files", OutputMode::Full, 0, 0, "fp", now_unix_secs(), None);
        let roots = vec!["F:/".to_string()];
        let render = |entries: Vec<FileEntry>, excluded: &[String]| {
            let text = finish_files(
                &ctx,
                Instant::now(),
                "p",
                &roots,
                json!({ "source": "index", "index_complete": true }),
                entries,
                false,
                false,
                None,
                false,
                RankMode::Path,
                "global",
                &[],
                excluded,
            )
            .expect("渲染应成功");
            serde_json::from_str::<Value>(&text).expect("输出必须是 JSON")
        };

        let zero = render(Vec::new(), &excluded);
        assert_eq!(zero["count"], json!(0));
        assert_eq!(zero["source"], json!("index"));
        let hint = zero["excluded_hint"].as_str().expect("索引零命中 + 排除生效必须有 excluded_hint");
        assert!(hint.contains("include_excluded=true") && hint.contains("--include-excluded"), "{hint}");

        assert!(render(Vec::new(), &[]).get("excluded_hint").is_none(), "无排除生效不该有提示");
        let one = FileEntry { path: "F:/a.txt".to_string(), size: 1, is_dir: false, mtime_unix: 0 };
        assert!(render(vec![one], &excluded).get("excluded_hint").is_none(), "有命中不该有提示");
    }

    /// search_files：默认剪掉排除子树；include_excluded=true 时能搜到；普通目录行为不变。
    #[test]
    fn search_files_respects_exclusion_and_escape_hatch() {
        let (base, excluded) = excluded_fixture("files", "needle_plain.txt", "needle_excluded.txt");
        let ex = fwd(&excluded);
        let _g = crate::searcher::set_test_excluded_prefixes(&[ex.as_str()]);

        let dflt = result_doc(&call_tool_json(
            "search_files",
            json!({ "pattern": "needle", "roots": [fwd(&base)], "max_output_chars": 0 }),
        ));
        let paths = doc_paths(&dflt);
        assert_eq!(paths.len(), 1, "默认必须剪掉排除子树: {paths:?}");
        assert!(paths[0].ends_with("needle_plain.txt"), "普通目录行为不能变: {paths:?}");
        assert!(dflt.get("excluded_hint").is_none(), "有命中时不该给提示");

        let all = result_doc(&call_tool_json(
            "search_files",
            json!({ "pattern": "needle", "roots": [fwd(&base)], "max_output_chars": 0, "include_excluded": true }),
        ));
        let paths = doc_paths(&all);
        assert_eq!(paths.len(), 2, "逃生口必须能搜到排除子树: {paths:?}");
        assert!(paths.iter().any(|p| p.ends_with("needle_excluded.txt")), "{paths:?}");
        assert!(all.get("excluded_hint").is_none());

        let _ = std::fs::remove_dir_all(&base);
    }

    /// 零命中且排除生效 ⇒ 有 excluded_hint；没有排除生效 ⇒ 无该字段（纯加性）。
    #[test]
    fn zero_hit_carries_excluded_hint_only_when_exclusions_applied() {
        let (base, excluded) = excluded_fixture("hint", "needle_plain.txt", "needle_excluded.txt");
        let ex = fwd(&excluded);

        {
            let _g = crate::searcher::set_test_excluded_prefixes(&[ex.as_str()]);
            let doc = result_doc(&call_tool_json(
                "search_files",
                json!({ "pattern": "definitely_absent_token_xyz", "roots": [fwd(&base)], "max_output_chars": 0 }),
            ));
            assert_eq!(doc["count"], json!(0));
            let hint = doc["excluded_hint"].as_str().expect("零命中 + 排除生效必须有 excluded_hint");
            assert!(hint.contains("include_excluded=true"), "{hint}");
            assert!(hint.contains("--include-excluded"), "{hint}");

            // 同一查询走逃生口 ⇒ 能搜到被排除的文件，且不再需要提示
            let hit = result_doc(&call_tool_json(
                "search_files",
                json!({ "pattern": "needle", "roots": [fwd(&base)], "max_output_chars": 0, "include_excluded": true }),
            ));
            assert_eq!(doc_paths(&hit).len(), 2, "逃生口应同时搜到普通目录与排除子树");
            assert!(hit.get("excluded_hint").is_none());
        }

        // 没有排除生效（单测默认）⇒ 同样的零命中不带 excluded_hint
        let _g = crate::searcher::set_test_excluded_prefixes(&[]);
        let doc = result_doc(&call_tool_json(
            "search_files",
            json!({ "pattern": "definitely_absent_token_xyz", "roots": [fwd(&base)], "max_output_chars": 0 }),
        ));
        assert_eq!(doc["count"], json!(0));
        assert!(doc.get("excluded_hint").is_none(), "无排除生效时不该有提示");

        let _ = std::fs::remove_dir_all(&base);
    }

    /// search_text：与 search_files 同一口径（默认剪、逃生口放行）。
    #[test]
    fn search_text_respects_exclusion_and_escape_hatch() {
        let (base, excluded) = excluded_fixture("text", "plain.txt", "excluded.txt");
        let ex = fwd(&excluded);
        let _g = crate::searcher::set_test_excluded_prefixes(&[ex.as_str()]);

        let dflt = result_doc(&call_tool_json(
            "search_text",
            json!({ "pattern": "needle", "roots": [fwd(&base)], "max_output_chars": 0 }),
        ));
        let paths = doc_paths(&dflt);
        assert_eq!(paths.len(), 1, "内容搜索默认也必须剪掉排除子树: {paths:?}");
        assert!(paths[0].ends_with("plain.txt"), "{paths:?}");

        let all = result_doc(&call_tool_json(
            "search_text",
            json!({ "pattern": "needle", "roots": [fwd(&base)], "max_output_chars": 0, "include_excluded": true }),
        ));
        let paths = doc_paths(&all);
        assert_eq!(paths.len(), 2, "内容搜索的逃生口必须生效: {paths:?}");
        assert!(paths.iter().any(|p| p.ends_with("excluded.txt")), "{paths:?}");

        let _ = std::fs::remove_dir_all(&base);
    }

    /// recent_modified_files：与另两条工具同一口径（默认剪、逃生口放行）。
    #[test]
    fn recent_modified_files_respects_exclusion_and_escape_hatch() {
        let (base, excluded) = excluded_fixture("recent", "plain_recent.txt", "excluded_recent.txt");
        let ex = fwd(&excluded);
        let _g = crate::searcher::set_test_excluded_prefixes(&[ex.as_str()]);

        let dflt = result_doc(&call_tool_json(
            "recent_modified_files",
            json!({ "roots": [fwd(&base)], "since_minutes": 60, "max_results": 10, "max_output_chars": 0 }),
        ));
        let paths = doc_paths(&dflt);
        assert_eq!(paths.len(), 1, "默认必须剪掉排除子树: {paths:?}");
        assert!(paths[0].ends_with("plain_recent.txt"), "{paths:?}");

        let all = result_doc(&call_tool_json(
            "recent_modified_files",
            json!({ "roots": [fwd(&base)], "since_minutes": 60, "max_results": 10, "max_output_chars": 0, "include_excluded": true }),
        ));
        let paths = doc_paths(&all);
        assert_eq!(paths.len(), 2, "逃生口应同时列出普通文件与被排除文件: {paths:?}");
        assert!(paths.iter().any(|p| p.ends_with("excluded_recent.txt")), "{paths:?}");

        let _ = std::fs::remove_dir_all(&base);
    }
}

// ---------- CLI 入口（src/cli.rs 用：不启动 GUI 的一次性搜索） ----------
// 直接复用 MCP 的同一套实现，保证 CLI / MCP / GUI 结果口径一致。

pub(crate) fn cli_search_files(args: &Value) -> Result<String, String> {
    // CLI 默认保持 v5.14 形态（full + 不限字节）：--json / 一行一路径的输出不因
    // M3 默认 compact 而变；显式传 output / max_output_chars 时以传参为准。
    let mut a = args.clone();
    if a.get("output").is_none() {
        a["output"] = json!("full");
    }
    if a.get("max_output_chars").is_none() {
        a["max_output_chars"] = json!(0);
    }
    // CLI 默认保持 v5.14 的路径序（MCP 默认 relevance 不改变既有脚本行为）
    if a.get("rank").is_none() {
        a["rank"] = json!("path");
    }
    run_search_files(&a).map_err(|e| e.message)
}

pub(crate) fn cli_search_text(args: &Value) -> Result<String, String> {
    let mut a = args.clone();
    if a.get("output").is_none() {
        a["output"] = json!("full");
    }
    if a.get("max_output_chars").is_none() {
        a["max_output_chars"] = json!(0);
    }
    if a.get("rank").is_none() {
        a["rank"] = json!("path");
    }
    run_search_text(&a).map_err(|e| e.message)
}

pub(crate) fn cli_list_drives() -> Result<String, String> {
    Ok(list_drives())
}
