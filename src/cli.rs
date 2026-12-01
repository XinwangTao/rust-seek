//! 命令行搜索入口（`--search` / `--grep` / `--drives` / `--stats` / `--telemetry` /
//! `--install-mcp`），ES.exe 风格。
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

use crate::mcp_install::{ClientInfo, InstallPlan, InstallScope, PlanAction};
use serde_json::{json, Value};
use std::path::{Path, PathBuf};

#[allow(dead_code)] // seek.exe / --help 用
pub const USAGE: &str = r#"Rust Seek CLI — 文件/内容搜索（与 GUI/MCP 同一套索引）

用法（推荐用 console 子系统的 seek.exe；rust-seek.exe 也支持同样参数，
但从 PowerShell 直接调用不会等待、拿不到退出码）:
  seek --search <pattern> [选项]     按文件名/路径搜索
  seek --grep   <pattern> [选项]     按文件内容搜索（正则）
  seek --drives                      列出本地磁盘
  seek --stats [--json]              输出索引指标（只读快照；--json 单行 JSON）
  seek --telemetry [--json]           采样整机状态（CPU/内存/电源/空闲/全屏；只读）
  seek --install-mcp [选项]           一键把 rust-seek 注册进 AI 客户端（MCP，幂等/可预演）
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
  --budget MS         墙钟预算毫秒（默认 10000；--include-excluded 时默认 30000，0 = 不限）
  --fresh             跳过索引，直接遍历（永远最新，整盘约 20-40s）
  --use-index         子目录查询也走索引
  --hidden            包含隐藏项
  --no-prune          不剪系统目录（Windows/Program Files…）
  --include-excluded  连默认跳过的临时/缓存目录一起搜
                      （默认只有 <盘>/cache/{temp,tmp,.temp}；可另在设置里加排除。
                      会强制裸遍历、较慢，所以 --budget 默认值在该选项下从 10000 提到 30000）
  --json              输出完整 JSON（含索引可信度字段）
  --count             只输出命中数

--install-mcp 专用:
  --dry-run           只打印计划（路径/action/before/after），不写任何文件
  --client <id>       all|claude|cursor|cline|windsurf（默认 all = 只处理已存在配置文件的客户端）
  --exe <path>        指定 rust-seek.exe 路径（默认取本程序同目录的 rust-seek.exe；
                      seek.exe 不能当 MCP server，必须是 rust-seek.exe）

退出码: 0 = 有结果 / 成功 / 安装成功或无需变更，1 = 无结果，2 = 用法或搜索错误、
        无可用客户端、配置解析失败或写入失败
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
    InstallMcp,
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
    /// --include-excluded：连默认跳过的临时/缓存目录一起搜（逃生口）。
    include_excluded: bool,
    format: Format,
    /// --install-mcp 专用：只打印计划，不写盘。
    install_dry_run: bool,
    /// --install-mcp 专用：all|claude|cursor|cline|windsurf（None = all）。
    install_client: Option<String>,
    /// --install-mcp 专用：显式指定 rust-seek.exe（默认取同目录）。
    install_exe: Option<PathBuf>,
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
                | "--install-mcp"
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
        Mode::InstallMcp => run_install(&cli),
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
            let args_json = search_args_json(&cli, &roots);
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

/// 把 CLI 选项映射成 MCP 工具参数（CLI 与 MCP 共用同一套实现，口径必须一致）。
fn search_args_json(cli: &Cli, roots: &[String]) -> Value {
    let mut args_json = json!({
        "pattern": cli.pattern,
        "regex": cli.regex,
        "case_sensitive": cli.case_sensitive,
        "roots": roots,
        "max_results": cli.max,
        "budget_ms": cli.budget_ms,
        "include_hidden": cli.include_hidden,
        "prune_system": cli.prune_system,
        "include_excluded": cli.include_excluded,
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
    args_json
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
                // 零命中且本次确有目录被默认排除：纯文本模式也把逃生口说清楚（--count 不掺）。
                if let Some(h) = value.get("excluded_hint").and_then(Value::as_str) {
                    eprintln!("提示: {h}");
                }
                // 零命中 + 有根读不到：必须说出来。否则「无权限目录」与「真的没有」在纯文本
                // 模式下完全同形（实测：C:/System Volume Information 只输出 exit 1，用户会以为
                // 文件不存在）。--json 里本来就有 unreadable_roots，这里只是把它念出来。
                if let Some(roots) = value.get("unreadable_roots").and_then(Value::as_array) {
                    let list: Vec<&str> = roots.iter().filter_map(Value::as_str).collect();
                    if !list.is_empty() {
                        eprintln!(
                            "提示: {} 个搜索根读不到（权限/不存在），结果可能不完整：{}",
                            list.len(),
                            list.join(", ")
                        );
                    }
                }
                // 只在当前目录找、且用户没显式给范围时，说一句 —— 否则「0 命中」与「别的目录里有」
                // 无法区分（实测在空目录里跑 `seek --search Cargo.toml` 只得到 exit 1）。
                if let Some(roots) = value.get("roots").and_then(Value::as_array) {
                    if roots.len() == 1 {
                        if let Some(r) = roots[0].as_str() {
                            eprintln!(
                                "提示: 只搜索了 {r}（默认是当前目录）；要搜别处用 --roots 或 --machine"
                            );
                        }
                    }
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

/// 默认墙钟预算（毫秒）。
const DEFAULT_BUDGET_MS: u128 = 10_000;

/// --include-excluded 时的默认墙钟预算：它强制走裸遍历（索引里没有这些目录，
/// 无法用索引快路径），整盘 10s 必然 timed_out，所以默认放宽到 30s。
/// 用户显式给了 --budget 时一律以用户为准（含 0 = 不限）。
const INCLUDE_EXCLUDED_BUDGET_MS: u128 = 30_000;

/// 纯函数：默认预算 = 基础值，include_excluded 时提高；显式给值则原样采用。
fn effective_budget_ms(include_excluded: bool, explicit: Option<u128>) -> u128 {
    explicit.unwrap_or(if include_excluded {
        INCLUDE_EXCLUDED_BUDGET_MS
    } else {
        DEFAULT_BUDGET_MS
    })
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
        budget_ms: DEFAULT_BUDGET_MS,
        fresh: false,
        use_index: false,
        include_hidden: false,
        prune_system: true,
        include_excluded: false,
        format: Format::Plain,
        install_dry_run: false,
        install_client: None,
        install_exe: None,
    };
    let mut i = 0usize;
    // 只有用户显式 --budget 才覆盖「按选项抬高默认值」的规则（与参数顺序无关）。
    let mut explicit_budget: Option<u128> = None;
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
            "--install-mcp" => cli.mode = Mode::InstallMcp,
            "--dry-run" => cli.install_dry_run = true,
            "--client" => {
                i += 1;
                cli.install_client = Some(args.get(i)?.clone());
            }
            "--exe" => {
                i += 1;
                cli.install_exe = Some(PathBuf::from(args.get(i)?));
            }
            "--syntax" => cli.syntax = true,
            "--literal" => cli.regex = false,
            "--case" => cli.case_sensitive = true,
            "--machine" => cli.machine = true,
            "--fresh" => cli.fresh = true,
            "--use-index" => cli.use_index = true,
            "--hidden" => cli.include_hidden = true,
            "--no-prune" => cli.prune_system = false,
            "--include-excluded" => cli.include_excluded = true,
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
                let ms: u128 = args.get(i)?.parse().ok()?;
                explicit_budget = Some(ms);
                cli.budget_ms = ms;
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
    if cli.mode != Mode::InstallMcp
        && (cli.install_dry_run || cli.install_client.is_some() || cli.install_exe.is_some())
    {
        eprintln!("--dry-run / --client / --exe 只能和 --install-mcp 一起使用");
        return None;
    }
    if matches!(cli.mode, Mode::Search | Mode::Grep) && cli.pattern.is_empty() {
        return None;
    }
    // 所有选项解析完再定预算：与 --budget / --include-excluded 的先后顺序无关。
    cli.budget_ms = effective_budget_ms(cli.include_excluded, explicit_budget);
    Some(cli)
}

fn split_list(s: &str) -> Vec<String> {
    s.split([',', ';'])
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty())
        .collect()
}

// ---------- --install-mcp：一键注册 MCP 客户端 ----------
//
// 设计见 docs/optimization/M3-ai-native.md §2.6（T3.8）。安全约束：
// - 配置路径只来自 crate::mcp_install 里写死的客户端候选列表，CLI 不接受任意路径；
// - --dry-run 只打印计划，绝不写盘；
// - 真写前先把「将要写入的绝对路径」打印出来，再备份 + 原子替换。

fn run_install(cli: &Cli) -> i32 {
    let json_out = cli.format == Format::Json;
    let scope = match cli.install_client.as_deref() {
        None | Some("all") => InstallScope::All,
        Some(id) => match crate::mcp_install::ClientKind::from_id(id) {
            Some(kind) => InstallScope::One(kind),
            None => {
                eprintln!("未知客户端: {id}（可选 all|claude|cursor|cline|windsurf）");
                return 2;
            }
        },
    };
    let scope_label = cli.install_client.as_deref().unwrap_or("all");
    let exe = match resolve_rust_seek_exe(cli.install_exe.as_deref()) {
        Ok(p) => p,
        Err(e) => {
            eprintln!("{e}");
            return 2;
        }
    };
    let detected = crate::mcp_install::detect_clients();
    let (plans, errors) = crate::mcp_install::plan_checked(scope, &exe);
    let dry_run = cli.install_dry_run;
    let changes: Vec<&InstallPlan> = plans
        .iter()
        .filter(|p| p.action != PlanAction::Noop)
        .collect();

    // 1) 有任何客户端处理失败 → 整批不写，避免半成功状态。
    if !errors.is_empty() {
        if json_out {
            println!(
                "{}",
                install_json(dry_run, scope_label, &exe, &detected, &plans, &errors, 0, false)
            );
        } else {
            print_install_human(dry_run, &exe, &detected, &plans, &errors);
            eprintln!("错误: 有客户端配置处理失败，为安全起见未写入任何文件。");
        }
        return 2;
    }

    // 2) 没有可处理的客户端：不猜路径、不新建客户端目录。
    //    退出码 2 而不是 0：这不是「无需变更」，而是「没有可接入对象」，脚本应当区分。
    if plans.is_empty() {
        if json_out {
            println!(
                "{}",
                install_json(dry_run, scope_label, &exe, &detected, &plans, &[], 0, false)
            );
        } else {
            print_install_human(dry_run, &exe, &detected, &plans, &[]);
            eprintln!(
                "未找到可接入的客户端（默认只处理已存在配置文件的客户端；可显式 --client claude|cursor|cline|windsurf，或先在客户端里打开一次 MCP 设置生成配置文件）。"
            );
        }
        return 2;
    }

    // 3) dry-run：只打印计划，0 写盘。
    if dry_run {
        if json_out {
            println!(
                "{}",
                install_json(true, scope_label, &exe, &detected, &plans, &[], 0, true)
            );
        } else {
            print_install_human(true, &exe, &detected, &plans, &[]);
            println!("dry-run：未写入任何文件。去掉 --dry-run 执行。");
        }
        return 0;
    }

    // 4) 真写：先把将要写入的绝对路径打印出来（安全要求），再 apply。
    if !json_out {
        if changes.is_empty() {
            println!("已配置：无需变更（幂等，未写盘）。");
        } else {
            println!("将写入以下绝对路径（写前自动备份为 <file>.bak-<unix>）：");
            for p in &changes {
                println!("  {}  ({})", p.path.display(), action_label(p.action));
            }
        }
    }
    if changes.is_empty() {
        if json_out {
            println!(
                "{}",
                install_json(false, scope_label, &exe, &detected, &plans, &[], 0, true)
            );
        }
        return 0;
    }
    match crate::mcp_install::apply(&plans) {
        Ok(()) => {
            if json_out {
                println!(
                    "{}",
                    install_json(
                        false,
                        scope_label,
                        &exe,
                        &detected,
                        &plans,
                        &[],
                        changes.len(),
                        true
                    )
                );
            } else {
                println!(
                    "完成：{} 个客户端已接入（command=rust-seek.exe，args=[\"--mcp\"]），重启客户端后生效。",
                    changes.len()
                );
            }
            0
        }
        Err(e) => {
            if json_out {
                let errs = vec![e.clone()];
                println!(
                    "{}",
                    install_json(false, scope_label, &exe, &detected, &plans, &errs, 0, false)
                );
            }
            eprintln!("写入失败: {e}");
            2
        }
    }
}

/// 解析目标 MCP 程序：默认「本程序同目录的 rust-seek.exe」。
///
/// 必须是 rust-seek.exe：seek.exe 是 CLI 程序，--mcp 只由 rust-seek.exe 处理。
fn resolve_rust_seek_exe(explicit: Option<&Path>) -> Result<PathBuf, String> {
    let path = if let Some(p) = explicit {
        if p.is_absolute() {
            p.to_path_buf()
        } else {
            std::env::current_dir()
                .map(|d| d.join(p))
                .unwrap_or_else(|_| p.to_path_buf())
        }
    } else {
        let cur = std::env::current_exe().map_err(|e| format!("无法定位当前程序: {e}"))?;
        let dir = cur
            .parent()
            .ok_or_else(|| "无法定位当前程序所在目录".to_string())?;
        dir.join(if cfg!(windows) {
            "rust-seek.exe"
        } else {
            "rust-seek"
        })
    };
    if !path.is_file() {
        return Err(format!(
            "E_EXE_NOT_FOUND: MCP server 可执行文件不存在: {}\n  请先 cargo build --release --bins，或用 --exe <rust-seek 路径> 指定",
            path.display()
        ));
    }
    let is_rust_seek = path
        .file_stem()
        .map(|s| s.to_string_lossy() == "rust-seek")
        .unwrap_or(false);
    if !is_rust_seek {
        eprintln!(
            "警告: {} 看起来不是 rust-seek.exe；seek.exe 不能当 MCP server（只有 rust-seek --mcp 才进 MCP 模式）",
            path.display()
        );
    }
    Ok(path)
}

fn action_label(action: PlanAction) -> &'static str {
    match action {
        PlanAction::Create => "create（新建配置文件）",
        PlanAction::Update => "update（更新配置）",
        PlanAction::Noop => "noop（已配置，跳过）",
    }
}

/// before/after 摘要：只展示 mcpServers["rust-seek"] 这一条，不刷屏整份配置。
fn entry_summary(text: Option<&str>) -> String {
    match text {
        None => "(配置文件不存在)".to_string(),
        Some(t) => match serde_json::from_str::<Value>(t) {
            Ok(v) => v
                .pointer("/mcpServers/rust-seek")
                .map(|e| serde_json::to_string(e).unwrap_or_else(|_| e.to_string()))
                .unwrap_or_else(|| "(无 rust-seek 条目)".to_string()),
            Err(_) => "(非 JSON)".to_string(),
        },
    }
}

fn print_install_human(
    dry_run: bool,
    exe: &Path,
    detected: &[ClientInfo],
    plans: &[InstallPlan],
    errors: &[String],
) {
    println!(
        "MCP 接入{}",
        if dry_run {
            "计划（dry-run：不写任何文件）"
        } else {
            "执行"
        }
    );
    println!("目标程序: {}", exe.display());
    if !detected.is_empty() {
        println!("探测结果（只读）：");
        for c in detected {
            println!(
                "  {:<8} {}  [{}]",
                c.name,
                c.config_path.display(),
                if c.exists {
                    "已有配置文件"
                } else {
                    "未找到配置文件"
                }
            );
        }
    }
    for e in errors {
        eprintln!("错误: {e}");
    }
    if !plans.is_empty() {
        println!("计划：");
        for p in plans {
            println!(
                "  [{}] {} → {}",
                p.client,
                p.path.display(),
                action_label(p.action)
            );
            if p.action != PlanAction::Noop {
                println!("    before: {}", entry_summary(p.before.as_deref()));
                println!("    after : {}", entry_summary(Some(&p.after)));
            }
        }
    }
}

fn install_json(
    dry_run: bool,
    scope_label: &str,
    exe: &Path,
    detected: &[ClientInfo],
    plans: &[InstallPlan],
    errors: &[String],
    applied: usize,
    ok: bool,
) -> String {
    let clients: Vec<Value> = detected
        .iter()
        .map(|c| {
            json!({
                "name": c.name,
                "config_path": c.config_path,
                "exists": c.exists,
            })
        })
        .collect();
    let plan_values: Vec<Value> = plans
        .iter()
        .map(|p| {
            json!({
                "client": p.client,
                "path": p.path,
                "action": p.action,
                "before": p.before,
                "after": p.after,
            })
        })
        .collect();
    let value = json!({
        "ok": ok,
        "dry_run": dry_run,
        "scope": scope_label,
        "exe": exe,
        "clients": clients,
        "plans": plan_values,
        "errors": errors,
        "applied": applied,
    });
    serde_json::to_string_pretty(&value).unwrap_or_else(|_| "{}".to_string())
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

#[cfg(test)]
mod tests {
    use super::*;

    fn argv(items: &[&str]) -> Vec<String> {
        items.iter().map(|s| s.to_string()).collect()
    }

    /// 逃生口必须能从命令行打开，并在 --help 里写清楚（否则用户只能靠 env 猜）。
    #[test]
    fn include_excluded_flag_is_parsed_and_documented() {
        let cli = parse_args(&argv(&["--search", "x", "--include-excluded"])).expect("参数应可解析");
        assert!(cli.include_excluded);
        assert!(USAGE.contains("--include-excluded"), "--help 必须列出逃生口");
        assert!(USAGE.contains("cache/{temp,tmp,.temp}"), "--help 要说明排除的是哪些目录");

        let dflt = parse_args(&argv(&["--search", "x"])).expect("参数应可解析");
        assert!(!dflt.include_excluded, "默认必须保持 false（两侧都排除）");
    }

    /// 逃生口要真的透传到 args_json，否则 MCP/CLI 共用实现拿不到。
    #[test]
    fn include_excluded_reaches_tool_args() {
        let roots = vec!["F:/".to_string()];
        let on = parse_args(&argv(&["--search", "x", "--include-excluded"])).expect("参数应可解析");
        assert_eq!(search_args_json(&on, &roots)["include_excluded"], json!(true));
        let off = parse_args(&argv(&["--search", "x"])).expect("参数应可解析");
        assert_eq!(search_args_json(&off, &roots)["include_excluded"], json!(false));
    }

    /// include_excluded 强制裸遍历：默认预算必须 10s → 30s；显式 --budget 一律以用户为准。
    #[test]
    fn include_excluded_raises_default_budget_only_when_not_explicit() {
        assert_eq!(effective_budget_ms(false, None), 10_000);
        assert_eq!(effective_budget_ms(true, None), 30_000);
        assert_eq!(effective_budget_ms(true, Some(0)), 0, "0 = 不限，也以用户为准");

        let dflt = parse_args(&argv(&["--search", "x"])).expect("参数应可解析");
        assert_eq!(dflt.budget_ms, 10_000);

        let inc =
            parse_args(&argv(&["--search", "x", "--include-excluded"])).expect("参数应可解析");
        assert_eq!(inc.budget_ms, 30_000, "include_excluded 必须抬高默认预算");

        let explicit =
            parse_args(&argv(&["--search", "x", "--include-excluded", "--budget", "5000"]))
                .expect("参数应可解析");
        assert_eq!(explicit.budget_ms, 5_000, "显式 --budget 必须优先");

        // 参数顺序不影响结果（--budget 先写也不能被默认值覆盖）
        let reversed =
            parse_args(&argv(&["--search", "x", "--budget", "5000", "--include-excluded"]))
                .expect("参数应可解析");
        assert_eq!(reversed.budget_ms, 5_000);

        assert!(USAGE.contains("30000"), "--help 要写明 include-excluded 的默认预算");
    }
}