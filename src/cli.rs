//! 命令行搜索入口（`--search` / `--grep` / `--drives` / `--stats` / `--telemetry`），
//! ES.exe 风格。
//!
//! 与 GUI/MCP 共用同一套索引与搜索实现（[`crate::mcp::run_search_files`] /
//! [`crate::mcp::run_search_text`]），所以**结果口径完全一致**：语法、exts、
//! 索引快照可信度字段都一样。
//!
//! 输出默认是「一行一个路径」，方便管道/脚本；`--json` 输出 MCP 的完整 JSON
//! （含 source / index_stale / index_complete 等可信度字段）。
//!
//! 注意：release 构建是 Windows 子系统程序（双击不出黑框），从 cmd/pwsh 调用时
//! 需要 `AttachConsole` 父进程 + 把 std 句柄指到 CONOUT$，否则输出会丢。

use serde_json::{json, Value};

#[allow(dead_code)] // seek.exe / --help 用
pub const USAGE: &str = r#"Rust Seek CLI — 文件/内容搜索（与 GUI/MCP 同一套索引）

用法（推荐用 console 子系统的 seek.exe；rust-seek.exe 也支持同样参数，
但从 PowerShell 直接调用不会等待、拿不到退出码）:
  seek --search <pattern> [选项]     按文件名/路径搜索
  seek --grep   <pattern> [选项]     按文件内容搜索（正则）
  seek --drives                      列出本地磁盘
  seek --stats [--json]              输出索引指标（只读快照；--json 单行 JSON）
  seek --telemetry [--json]           采样整机状态（CPU/内存/电源/空闲/全屏；只读）
  seek --version | --help

注意：默认按「正则」解释 pattern。`*.mp4` 这类通配符要加 --syntax（Everything 语法）
或 --literal（纯字面量），否则会报 invalid regex。

选项:
  --syntax            pattern 按 Everything 风格语法解析
                      （空格=AND、| =OR、! 取反、* ? 通配符、ext:/name:/path: 宏）
  --literal           按字面量匹配（默认按正则；--syntax 时忽略）
  --case              区分大小写（默认不敏感）
  --roots a,b         搜索根，逗号分隔（默认当前目录；--machine = 所有本地盘）
  --machine           搜索所有本地盘
  --exts rs,toml      只保留这些扩展名
  --max N             最多返回 N 条（默认 100，上限 2000）
  --budget MS         墙钟预算毫秒（默认 10000，0 = 不限）
  --fresh             跳过索引，直接遍历（永远最新，整盘约 20-40s）
  --use-index         子目录查询也走索引
  --hidden            包含隐藏项
  --no-prune          不剪系统目录（Windows/Program Files…）
  --json              输出完整 JSON（含索引可信度字段）
  --count             只输出命中数

退出码: 0 = 有结果 / 成功，1 = 无结果，2 = 用法或搜索错误
示例（用 seek.exe）:
  seek --search "Cargo.toml" --roots F:/projects --json
  seek --search "*.rs !test" --syntax --machine --max 20
  seek --search "ext:log" --syntax --machine
  seek --grep "fn main" --roots F:/projects/rust-seek --exts rs
  seek --search "*.mp4" --syntax --roots "F:/视频" --count
"#;

#[derive(Clone, Copy, PartialEq)]
enum Mode {
    Search,
    Grep,
    Drives,
    Stats,
    Telemetry,
    Help,
    Version,
}

#[derive(Clone, Copy, PartialEq)]
enum Format {
    Plain,
    Json,
    Count,
}

struct Cli {
    mode: Mode,
    pattern: String,
    syntax: bool,
    regex: bool,
    case_sensitive: bool,
    roots: Vec<String>,
    machine: bool,
    exts: Vec<String>,
    max: usize,
    budget_ms: u128,
    fresh: bool,
    use_index: bool,
    include_hidden: bool,
    prune_system: bool,
    format: Format,
}

/// 是否本次是 CLI 调用（不启动 GUI）。返回 Some(退出码) 时 main 直接结束。
pub fn run_if_requested() -> Option<i32> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let is_cli = args.iter().any(|a| {
        matches!(
            a.as_str(),
            "--search"
                | "--grep"
                | "--drives"
                | "--stats"
                | "--telemetry"
                | "--help"
                | "-h"
                | "--version"
                | "-V"
        )
    });
    if !is_cli {
        return None;
    }
    // 有 CLI 意图 → 先把输出接回调用者控制台（GUI 子系统程序默认没有）
    // 并声明只读：短命 CLI 进程不能变成索引写者（否则退出时留下半成品临时文件）。
    std::env::set_var("RUST_SEEK_READONLY", "1");
    ensure_console();
    Some(run(&args))
}

fn run(args: &[String]) -> i32 {
    let Some(cli) = parse_args(args) else {
        eprintln!("用法错误。\n\n{USAGE}");
        return 2;
    };
    match cli.mode {
        Mode::Help => {
            println!("{USAGE}");
            0
        }
        Mode::Version => {
            println!("rust-seek {}", env!("CARGO_PKG_VERSION"));
            0
        }
        Mode::Drives => match crate::mcp::cli_list_drives() {
            Ok(s) => {
                println!("{s}");
                0
            }
            Err(e) => {
                eprintln!("错误: {e}");
                2
            }
        },
        Mode::Stats => {
            // 只读载入磁盘缓存（不建库、不落盘）：计数器是「本进程最近一次」口径，
            // 不先载入的话 entries / load_ms 全是 0，等于没有度量。
            let _ = crate::index::try_load();
            let st = crate::index::stats();
            match cli.format {
                Format::Json => println!("{}", st.to_json()),
                _ => println!("{}", st.to_lines()),
            }
            0
        }
        Mode::Telemetry => {
            // 短命只读进程：不 try_load、不 ensure_ready，完全不碰索引。
            // 用阻塞版采样（约 250 ms）才有真实 CPU 利用率：单次 sample() 没有上一次
            // 基准，cpu_pct 必然为 0，输出就没法做机测对照。
            let s = crate::telemetry::sample_over(250);
            match cli.format {
                Format::Json => println!("{}", s.to_json()),
                _ => println!("{}", s.to_lines()),
            }
            0
        }
        Mode::Search | Mode::Grep => {
            let roots = if cli.machine {
                crate::integration::local_drives()
                    .into_iter()
                    .map(|d| format!("{d}/"))
                    .collect::<Vec<_>>()
            } else if cli.roots.is_empty() {
                vec![std::env::current_dir()
                    .map(|p| p.to_string_lossy().replace('\\', "/"))
                    .unwrap_or_else(|_| ".".to_string())]
            } else {
                cli.roots.clone()
            };
            let mut args_json = json!({
                "pattern": cli.pattern,
                "regex": cli.regex,
                "case_sensitive": cli.case_sensitive,
                "roots": roots,
                "max_results": cli.max,
                "budget_ms": cli.budget_ms,
                "include_hidden": cli.include_hidden,
                "prune_system": cli.prune_system,
                "use_index": cli.use_index,
                "fresh": cli.fresh,
            });
            if cli.syntax {
                args_json["syntax"] = json!(true);
            }
            if !cli.exts.is_empty() {
                args_json["exts"] = json!(cli.exts);
            }
            if cli.mode == Mode::Grep {
                // search_text 的参数名不同：max_files / budget_ms 一致，exts 一致
                args_json["max_files"] = json!(cli.max);
            }
            let result = if cli.mode == Mode::Search {
                crate::mcp::cli_search_files(&args_json)
            } else {
                crate::mcp::cli_search_text(&args_json)
            };
            match result {
                Ok(payload) => emit(&payload, cli.format),
                Err(e) => {
                    eprintln!("搜索失败: {e}");
                    2
                }
            }
        }
    }
}

/// 输出结果；返回退出码（0 = 有结果，1 = 无结果）。
fn emit(payload: &str, format: Format) -> i32 {
    let value: Value = match serde_json::from_str(payload) {
        Ok(v) => v,
        Err(_) => {
            println!("{payload}");
            return 0;
        }
    };
    let count = value.get("count").and_then(Value::as_u64).unwrap_or(0) as i32;
    match format {
        Format::Json => {
            let pretty = serde_json::to_string_pretty(&value).unwrap_or_else(|_| payload.to_string());
            println!("{pretty}");
        }
        Format::Count => {
            println!("{count}");
        }
        Format::Plain => {
            if let Some(files) = value.get("files").and_then(Value::as_array) {
                let mut out = String::new();
                for f in files {
                    if let Some(p) = f.get("path").and_then(Value::as_str) {
                        out.push_str(p);
                        out.push('\n');
                    }
                }
                print!("{out}");
            }
            // 无命中/超时等状态提示走 stderr，不污染 stdout 的路径流
            if count == 0 {
                if let Some(t) = value.get("timed_out").and_then(Value::as_bool) {
                    if t {
                        eprintln!("提示: 搜索超时，结果可能不完整（加大 --budget）");
                    }
                }
                if value.get("index_stale").and_then(Value::as_bool) == Some(true) {
                    eprintln!("提示: 索引快照可能过期（可加 --fresh 全盘重扫）");
                }
            }
        }
    }
    if count > 0 {
        0
    } else {
        1
    }
}

fn parse_args(args: &[String]) -> Option<Cli> {
    let mut cli = Cli {
        mode: Mode::Help,
        pattern: String::new(),
        syntax: false,
        regex: true,
        case_sensitive: false,
        roots: Vec::new(),
        machine: false,
        exts: Vec::new(),
        max: 100,
        budget_ms: 10_000,
        fresh: false,
        use_index: false,
        include_hidden: false,
        prune_system: true,
        format: Format::Plain,
    };
    let mut i = 0usize;
    while i < args.len() {
        let a = args[i].as_str();
        match a {
            "--search" | "--grep" => {
                cli.mode = if a == "--search" { Mode::Search } else { Mode::Grep };
                i += 1;
                cli.pattern = args.get(i)?.clone();
            }
            "--drives" => cli.mode = Mode::Drives,
            "--stats" => cli.mode = Mode::Stats,
            "--telemetry" => cli.mode = Mode::Telemetry,
            "--help" | "-h" => cli.mode = Mode::Help,
            "--version" | "-V" => cli.mode = Mode::Version,
            "--syntax" => cli.syntax = true,
            "--literal" => cli.regex = false,
            "--case" => cli.case_sensitive = true,
            "--machine" => cli.machine = true,
            "--fresh" => cli.fresh = true,
            "--use-index" => cli.use_index = true,
            "--hidden" => cli.include_hidden = true,
            "--no-prune" => cli.prune_system = false,
            "--json" => cli.format = Format::Json,
            "--count" => cli.format = Format::Count,
            "--roots" => {
                i += 1;
                cli.roots = split_list(args.get(i)?);
            }
            "--exts" => {
                i += 1;
                cli.exts = split_list(args.get(i)?)
                    .into_iter()
                    .map(|s| s.trim_start_matches('.').to_ascii_lowercase())
                    .collect();
            }
            "--max" => {
                i += 1;
                cli.max = args.get(i)?.parse().ok()?;
            }
            "--budget" => {
                i += 1;
                cli.budget_ms = args.get(i)?.parse().ok()?;
            }
            other if other.starts_with('-') => {
                eprintln!("未知选项: {other}");
                return None;
            }
            other => {
                // 允许 `--search` 后漏写参数时把裸词当 pattern？（不支持，明确报错）
                eprintln!("多余参数: {other}");
                return None;
            }
        }
        i += 1;
    }
    if matches!(cli.mode, Mode::Search | Mode::Grep) && cli.pattern.is_empty() {
        return None;
    }
    Some(cli)
}

fn split_list(s: &str) -> Vec<String> {
    s.split([',', ';'])
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty())
        .collect()
}

// ---------- Windows 控制台接管 ----------
//
// release 是 /SUBSYSTEM:WINDOWS：双击不弹黑框，但从 cmd/pwsh 调用时进程启动那刻
// stdout 句柄是无效的。这里把父进程控制台接过来、把 std 句柄指到 CONOUT$，
// 并把输出代码页设成 UTF-8（否则中文路径会是乱码）。
// stdout 已经是管道/文件（脚本重定向、Agent 抓取）时不动它。

#[cfg(windows)]
fn ensure_console() {
    const STD_OUTPUT_HANDLE: u32 = 0xFFFF_FFF5; // -11
    const STD_ERROR_HANDLE: u32 = 0xFFFF_FFF4; // -12
    const ATTACH_PARENT_PROCESS: u32 = 0xFFFF_FFFF; // -1
    const GENERIC_READ_WRITE: u32 = 0xC000_0000;
    const FILE_SHARE_READ_WRITE: u32 = 3;
    const OPEN_EXISTING: u32 = 3;

    extern "system" {
        fn GetStdHandle(nstdhandle: u32) -> isize;
        fn AttachConsole(dwprocessid: u32) -> i32;
        fn CreateFileW(
            name: *const u16,
            access: u32,
            share: u32,
            sec: *const core::ffi::c_void,
            creation: u32,
            flags: u32,
            template: isize,
        ) -> isize;
        fn SetStdHandle(nstdhandle: u32, handle: isize) -> i32;
        fn SetConsoleOutputCP(cp: u32) -> i32;
    }

    unsafe {
        // 已有有效句柄（管道/重定向/控制台）：保持原样
        if GetStdHandle(STD_OUTPUT_HANDLE) != 0 {
            SetConsoleOutputCP(65001);
            return;
        }
        if AttachConsole(ATTACH_PARENT_PROCESS) == 0 {
            return; // 没有父控制台（资源管理器双击）：静默退出即可
        }
        let name: Vec<u16> = "CONOUT$\0".encode_utf16().collect();
        let h = CreateFileW(
            name.as_ptr(),
            GENERIC_READ_WRITE,
            FILE_SHARE_READ_WRITE,
            std::ptr::null(),
            OPEN_EXISTING,
            0,
            0,
        );
        if h != -1 && h != 0 {
            SetStdHandle(STD_OUTPUT_HANDLE, h);
            SetStdHandle(STD_ERROR_HANDLE, h);
        }
        SetConsoleOutputCP(65001);
    }
}

#[cfg(not(windows))]
fn ensure_console() {}

/// 用法文本（seek.exe 无参数时打印）。
pub fn usage() -> &'static str {
    USAGE
}