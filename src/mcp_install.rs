//! --install-mcp：把 rust-seek 注册进主流 AI 客户端的 MCP 配置。
//!
//! 设计见 docs/optimization/M3-ai-native.md §2.6（T3.8）。三条硬要求：
//! 幂等（已配置且一致 → Noop，第二次执行不写盘、不产生新备份）、
//! 可预演（--dry-run 只打印计划，0 写盘）、
//! 可回滚（写前备份 <file>.bak-<unix>，临时文件 + rename 原子替换，失败不破坏原文件）。
//!
//! 安全边界：配置路径只来自 ClientKind 里写死的候选列表（%APPDATA% /
//! %USERPROFILE% 拼接），不接受调用方传入任意路径；不创建客户端目录，
//! 父目录不存在时只报错（由 CLI 打印应填路径），不猜、不建。
//!
//! 目标程序必须是 rust-seek.exe（MCP server 入口是 --mcp）：
//! seek.exe 是 CLI 程序，不能当 MCP server。条目写成
//! mcpServers["rust-seek"] = {"command": "<rust-seek.exe 绝对路径>", "args": ["--mcp"]}。

use serde::Serialize;
use serde_json::{json, Value};
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

/// 写进客户端配置的服务名（mcpServers 下的键）。
pub const SERVER_KEY: &str = "rust-seek";
/// MCP server 的启动参数：main.rs 里只有带 --mcp 才进 stdio server 循环。
pub const MCP_ARGS: [&str; 1] = ["--mcp"];
/// 客户端配置的顶层键。四家客户端都用 mcpServers。
const SERVERS_KEY: &str = "mcpServers";

/// 支持的客户端（探测顺序 = 枚举顺序）。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ClientKind {
    Claude,
    Cursor,
    Cline,
    Windsurf,
}

impl ClientKind {
    /// 所有客户端，顺序固定：探测结果与 CLI 摘要都按这个顺序，便于脚本对比。
    pub const ALL: [ClientKind; 4] = [
        ClientKind::Claude,
        ClientKind::Cursor,
        ClientKind::Cline,
        ClientKind::Windsurf,
    ];

    /// CLI 里的 --client 取值。
    pub fn id(self) -> &'static str {
        match self {
            ClientKind::Claude => "claude",
            ClientKind::Cursor => "cursor",
            ClientKind::Cline => "cline",
            ClientKind::Windsurf => "windsurf",
        }
    }

    /// 解析 --client 取值（all 之外的四个 id）。未知返回 None。
    pub fn from_id(s: &str) -> Option<Self> {
        match s {
            "claude" => Some(ClientKind::Claude),
            "cursor" => Some(ClientKind::Cursor),
            "cline" => Some(ClientKind::Cline),
            "windsurf" => Some(ClientKind::Windsurf),
            _ => None,
        }
    }

    /// 该客户端的配置候选路径（按优先级；只做拼接，不保证存在）。
    ///
    /// - Claude Desktop：%APPDATA%\Claude\claude_desktop_config.json
    /// - Cursor：%APPDATA%\Cursor\User\mcp.json（Design §2.6 写作
    ///   globalStorage/../mcp.json，规范化后即 User/mcp.json）与
    ///   %USERPROFILE%\.cursor\mcp.json，已存在的那个优先
    /// - Cline（VSCode 扩展）：%APPDATA%\Code\User\globalStorage\saoudrizwan.claude-dev\settings\cline_mcp_settings.json
    /// - Windsurf：%USERPROFILE%\.codeium\windsurf\mcp_config.json
    fn candidates(self, roots: &EnvRoots) -> Vec<PathBuf> {
        let mut out = Vec::new();
        match self {
            ClientKind::Claude => {
                if let Some(appdata) = &roots.appdata {
                    out.push(appdata.join("Claude").join("claude_desktop_config.json"));
                }
            }
            ClientKind::Cursor => {
                if let Some(appdata) = &roots.appdata {
                    out.push(appdata.join("Cursor").join("User").join("mcp.json"));
                }
                if let Some(home) = &roots.userprofile {
                    out.push(home.join(".cursor").join("mcp.json"));
                }
            }
            ClientKind::Cline => {
                if let Some(appdata) = &roots.appdata {
                    out.push(
                        appdata
                            .join("Code")
                            .join("User")
                            .join("globalStorage")
                            .join("saoudrizwan.claude-dev")
                            .join("settings")
                            .join("cline_mcp_settings.json"),
                    );
                }
            }
            ClientKind::Windsurf => {
                if let Some(home) = &roots.userprofile {
                    out.push(
                        home.join(".codeium")
                            .join("windsurf")
                            .join("mcp_config.json"),
                    );
                }
            }
        }
        out
    }
}

/// 本机环境里探测客户端所需的两个根（可注入，便于单测用假路径）。
#[derive(Clone, Debug, Default)]
pub struct EnvRoots {
    pub appdata: Option<PathBuf>,
    pub userprofile: Option<PathBuf>,
}

impl EnvRoots {
    /// 从当前进程环境取 %APPDATA% / %USERPROFILE%（非 Windows 上可能为空，
    /// 此时探测不到客户端，CLI 会明确报「无可用客户端」而不是猜路径）。
    pub fn current() -> Self {
        Self {
            appdata: std::env::var_os("APPDATA").map(PathBuf::from),
            userprofile: std::env::var_os("USERPROFILE").map(PathBuf::from),
        }
    }
}

/// 一个客户端的探测结果。config_path 是「已存在则取已存在的那份，否则取
/// 父目录存在的候选，否则取第一候选」；exists 只表示配置文件本身是否存在。
#[derive(Clone, Debug, Serialize)]
pub struct ClientInfo {
    pub name: &'static str,
    pub config_path: PathBuf,
    pub exists: bool,
}

/// 计划动作：Create（文件不存在，新建）、Update（文件存在，改内容）、
/// Noop（已配置且一致，不写盘）。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum PlanAction {
    Create,
    Update,
    Noop,
}

/// 一条安装计划。
///
/// before = 原文件全文（文件不存在时 None），after = 写入后的全文；
/// Noop 时 after == before（不写盘）。
#[derive(Clone, Debug, Serialize)]
pub struct InstallPlan {
    pub client: &'static str,
    pub path: PathBuf,
    pub action: PlanAction,
    pub before: Option<String>,
    pub after: String,
}

/// 安装范围：All = 只处理已存在配置文件的客户端（默认，不替其新建配置）；
/// One = 显式指定某个客户端（配置文件不存在但父目录存在时允许 Create）。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum InstallScope {
    All,
    One(ClientKind),
}

/// 探测本机已安装的客户端（只读：只 metadata，绝不创建/写文件）。
pub fn detect_clients() -> Vec<ClientInfo> {
    detect_clients_under(&EnvRoots::current())
}

/// 用注入的根探测客户端（单测用假路径，不碰真实客户端配置）。
pub fn detect_clients_under(roots: &EnvRoots) -> Vec<ClientInfo> {
    ClientKind::ALL
        .iter()
        .filter_map(|kind| detect_one(*kind, roots))
        .collect()
}

fn detect_one(kind: ClientKind, roots: &EnvRoots) -> Option<ClientInfo> {
    let candidates = kind.candidates(roots);
    if candidates.is_empty() {
        return None;
    }
    let existing = candidates.iter().find(|p| p.is_file()).cloned();
    let chosen = match existing {
        Some(p) => p,
        None => candidates
            .iter()
            .find(|p| p.parent().map(Path::is_dir).unwrap_or(false))
            .cloned()
            .unwrap_or_else(|| candidates[0].clone()),
    };
    let exists = chosen.is_file();
    Some(ClientInfo {
        name: kind.id(),
        config_path: chosen,
        exists,
    })
}

/// 生成安装计划（只读：只读配置、不写盘）。exe 应为 rust-seek.exe 的绝对路径。
pub fn plan(scope: InstallScope, exe: &Path) -> Vec<InstallPlan> {
    plan_checked(scope, exe).0
}

/// 同 plan，但把每个客户端的失败原因一起带回（解析失败 / 父目录不存在 /
/// mcpServers 不是对象等）。失败客户端不产生计划，绝不覆盖原文件。
pub fn plan_checked(scope: InstallScope, exe: &Path) -> (Vec<InstallPlan>, Vec<String>) {
    plan_with_roots(scope, exe, &EnvRoots::current())
}

/// 注入环境根的 plan_checked（单测用假路径）。
pub fn plan_with_roots(
    scope: InstallScope,
    exe: &Path,
    roots: &EnvRoots,
) -> (Vec<InstallPlan>, Vec<String>) {
    let detected = detect_clients_under(roots);
    let mut selected: Vec<ClientInfo> = Vec::new();
    let mut errors: Vec<String> = Vec::new();
    match scope {
        InstallScope::All => {
            // 默认只碰「已有配置文件」的客户端：不替用户新建配置/目录。
            selected.extend(detected.iter().filter(|c| c.exists).cloned());
        }
        InstallScope::One(kind) => match detected.iter().find(|c| c.name == kind.id()) {
            Some(c) if c.exists => selected.push(c.clone()),
            Some(c) if c.config_path.parent().map(Path::is_dir).unwrap_or(false) => {
                selected.push(c.clone());
            }
            Some(c) => errors.push(format!(
                "{}: 客户端目录不存在（{}），不新建目录/配置；请先安装客户端，或用 --exe/--client 显式指定",
                kind.id(),
                c.config_path.display()
            )),
            None => errors.push(format!(
                "{}: 无法确定配置路径（缺少 APPDATA/USERPROFILE 环境变量）",
                kind.id()
            )),
        },
    }

    let mut plans = Vec::new();
    for client in selected {
        match build_plan(&client, exe) {
            Ok(p) => plans.push(p),
            Err(e) => errors.push(format!("{}: {e}", client.name)),
        }
    }
    (plans, errors)
}

/// 生成单个客户端的计划。
fn build_plan(info: &ClientInfo, exe: &Path) -> Result<InstallPlan, String> {
    let path = info.config_path.clone();
    let desired = desired_entry(exe);

    if !path.exists() {
        let parent_ok = path.parent().map(Path::is_dir).unwrap_or(false);
        if !parent_ok {
            return Err(format!(
                "父目录不存在（{}），不新建目录",
                path.parent()
                    .map(|p| p.display().to_string())
                    .unwrap_or_else(|| path.display().to_string())
            ));
        }
        let doc = json!({ "mcpServers": { "rust-seek": desired } });
        return Ok(InstallPlan {
            client: info.name,
            path,
            action: PlanAction::Create,
            before: None,
            after: pretty(&doc),
        });
    }

    if !path.is_file() {
        return Err(format!("配置路径不是普通文件: {}", path.display()));
    }
    let text = fs::read_to_string(&path)
        .map_err(|e| format!("读取配置失败（原文件未改动）: {e}"))?;
    let mut doc: Value = serde_json::from_str(&text)
        .map_err(|e| format!("配置不是合法 JSON（原文件未改动）: {e}"))?;
    let doc_obj = doc
        .as_object_mut()
        .ok_or_else(|| "配置顶层不是 JSON 对象（原文件未改动）".to_string())?;
    if !doc_obj.contains_key(SERVERS_KEY) {
        doc_obj.insert(SERVERS_KEY.to_string(), json!({}));
    }
    let servers = doc_obj.get_mut(SERVERS_KEY).expect("上面刚插入过");
    let servers_obj = servers
        .as_object_mut()
        .ok_or_else(|| format!("{SERVERS_KEY} 不是 JSON 对象（原文件未改动）"))?;

    let existing = servers_obj.get(SERVER_KEY).cloned();
    if existing.as_ref() == Some(&desired) {
        // 幂等：条目已一致 → 不写盘（保留用户原有排版），第二次执行零副作用。
        return Ok(InstallPlan {
            client: info.name,
            path,
            action: PlanAction::Noop,
            before: Some(text.clone()),
            after: text,
        });
    }
    servers_obj.insert(SERVER_KEY.to_string(), desired);
    Ok(InstallPlan {
        client: info.name,
        path,
        action: PlanAction::Update,
        before: Some(text),
        after: pretty(&doc),
    })
}

fn desired_entry(exe: &Path) -> Value {
    json!({
        "command": exe.to_string_lossy(),
        "args": MCP_ARGS,
    })
}

fn pretty(value: &Value) -> String {
    let mut s = serde_json::to_string_pretty(value).unwrap_or_else(|_| "{}".to_string());
    s.push('\n');
    s
}

/// 执行计划：Noop 跳过；Create/Update 先校验 + 备份（仅原文件存在时）
/// 再临时文件 + rename 原子替换。
///
/// 任何一步失败都返回 Err，且当前文件原内容保持不变（rename 之前失败时）；
/// 已成功写过的前序计划不会回滚（CLI 只会把整批校验过的计划拿来 apply）。
pub fn apply(plans: &[InstallPlan]) -> Result<(), String> {
    for plan in plans {
        if plan.action == PlanAction::Noop {
            continue;
        }
        apply_one(plan)?;
    }
    Ok(())
}

fn apply_one(plan: &InstallPlan) -> Result<(), String> {
    let path = &plan.path;
    // 防御：after 必须是合法 JSON（我们自己生成，但绝不把坏内容写进用户的配置）。
    serde_json::from_str::<Value>(&plan.after)
        .map_err(|e| format!("{}: 计划内容不是合法 JSON，拒绝写入: {e}", plan.client))?;
    let parent = path
        .parent()
        .ok_or_else(|| format!("{}: 非法配置路径 {}", plan.client, path.display()))?;
    if !parent.is_dir() {
        return Err(format!(
            "{}: 父目录不存在（{}），未写入",
            plan.client,
            parent.display()
        ));
    }
    if path.exists() && !path.is_file() {
        return Err(format!(
            "{}: 配置路径不是普通文件（{}），未写入",
            plan.client,
            path.display()
        ));
    }

    let mut backup: Option<PathBuf> = None;
    if path.is_file() {
        let bak = unique_path(&backup_path(path, unix_now()));
        fs::copy(path, &bak).map_err(|e| {
            format!(
                "{}: 备份失败（原文件未改动）: {}: {e}",
                plan.client,
                bak.display()
            )
        })?;
        backup = Some(bak);
    }

    let tmp = temp_path(path);
    // 清掉上次异常退出遗留的同名临时文件（只清我们自己的 .rust-seek-tmp 前缀）。
    let _ = fs::remove_file(&tmp);
    if let Err(e) = fs::write(&tmp, &plan.after) {
        let _ = fs::remove_file(&tmp);
        return Err(format!(
            "{}: 写临时文件失败（原文件未改动）: {}: {e}",
            plan.client,
            tmp.display()
        ));
    }
    if let Err(e) = fs::rename(&tmp, path) {
        let _ = fs::remove_file(&tmp);
        let hint = backup
            .as_ref()
            .map(|b| format!("，备份: {}", b.display()))
            .unwrap_or_default();
        return Err(format!(
            "{}: 原子替换失败（原文件未改动{hint}）: {}: {e}",
            plan.client,
            path.display()
        ));
    }
    Ok(())
}

/// <name>.bak-<unix>。
fn backup_path(path: &Path, unix: u64) -> PathBuf {
    let name = file_name_of(path);
    path.with_file_name(format!("{name}.bak-{unix}"))
}

/// 同一秒内重复 apply 时避免覆盖已有备份：追加 -1、-2……
fn unique_path(candidate: &Path) -> PathBuf {
    if !candidate.exists() {
        return candidate.to_path_buf();
    }
    let base = candidate.to_string_lossy().to_string();
    for n in 1..10_000u32 {
        let p = PathBuf::from(format!("{base}-{n}"));
        if !p.exists() {
            return p;
        }
    }
    candidate.to_path_buf()
}

/// 同目录临时文件：.<name>.rust-seek-tmp-<pid>（同目录才能 rename 原子替换）。
fn temp_path(path: &Path) -> PathBuf {
    let name = file_name_of(path);
    path.with_file_name(format!(".{name}.rust-seek-tmp-{}", std::process::id()))
}

fn file_name_of(path: &Path) -> String {
    path.file_name()
        .map(|n| n.to_string_lossy().to_string())
        .unwrap_or_else(|| "config.json".to_string())
}

fn unix_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    static SEQ: AtomicU64 = AtomicU64::new(0);

    /// 每个用例一个独立临时目录，绝不触碰真实客户端配置。
    fn tmp_root(tag: &str) -> PathBuf {
        let seq = SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "rust-seek-mcp-install-{tag}-{}-{seq}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn fake_roots(base: &Path) -> EnvRoots {
        let appdata = base.join("appdata");
        let home = base.join("home");
        fs::create_dir_all(&appdata).unwrap();
        fs::create_dir_all(&home).unwrap();
        EnvRoots {
            appdata: Some(appdata),
            userprofile: Some(home),
        }
    }

    fn write_file(path: &Path, body: &str) {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).unwrap();
        }
        fs::write(path, body).unwrap();
    }

    fn claude_cfg(roots: &EnvRoots) -> PathBuf {
        roots
            .appdata
            .as_ref()
            .unwrap()
            .join("Claude")
            .join("claude_desktop_config.json")
    }

    fn fake_exe(roots: &EnvRoots) -> PathBuf {
        roots.appdata.as_ref().unwrap().join("rust-seek.exe")
    }

    fn plan_one(roots: &EnvRoots, kind: ClientKind) -> (Vec<InstallPlan>, Vec<String>) {
        plan_with_roots(InstallScope::One(kind), &fake_exe(roots), roots)
    }

    fn entry_of(text: &str) -> Value {
        let v: Value = serde_json::from_str(text).unwrap();
        v.pointer("/mcpServers/rust-seek").cloned().unwrap()
    }

    fn bak_files(dir: &Path) -> Vec<PathBuf> {
        let mut out: Vec<PathBuf> = fs::read_dir(dir)
            .map(|rd| {
                rd.filter_map(|e| e.ok())
                    .map(|e| e.path())
                    .filter(|p| {
                        p.file_name()
                            .map(|n| n.to_string_lossy().contains(".bak-"))
                            .unwrap_or(false)
                    })
                    .collect()
            })
            .unwrap_or_default();
        out.sort();
        out
    }

    #[test]
    fn merge_preserves_other_keys_and_sets_entry() {
        let base = tmp_root("merge");
        let roots = fake_roots(&base);
        let cfg = claude_cfg(&roots);
        let original =
            r#"{"mcpServers":{"other":{"command":"npx","args":["-y","x"]}},"theme":"dark"}"#;
        write_file(&cfg, original);
        let exe = fake_exe(&roots);
        let (plans, errors) = plan_with_roots(InstallScope::One(ClientKind::Claude), &exe, &roots);
        assert!(errors.is_empty(), "errors: {errors:?}");
        assert_eq!(plans.len(), 1);
        let p = &plans[0];
        assert_eq!(p.action, PlanAction::Update);
        assert_eq!(p.path, cfg);
        assert_eq!(p.before.as_deref(), Some(original));
        let after: Value = serde_json::from_str(&p.after).unwrap();
        assert_eq!(after["theme"], "dark");
        assert_eq!(after["mcpServers"]["other"]["command"], "npx");
        let e = &after["mcpServers"]["rust-seek"];
        assert_eq!(e["command"].as_str(), Some(exe.to_string_lossy().as_ref()));
        assert_eq!(e["args"], json!(["--mcp"]));
        // 计划阶段零写盘
        assert_eq!(fs::read_to_string(&cfg).unwrap(), original);
        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn second_plan_is_noop_and_apply_writes_nothing() {
        let base = tmp_root("idem");
        let roots = fake_roots(&base);
        let cfg = claude_cfg(&roots);
        write_file(&cfg, r#"{"mcpServers":{"other":{"command":"npx"}}}"#);
        let (plans, errors) = plan_one(&roots, ClientKind::Claude);
        assert!(errors.is_empty());
        apply(&plans).unwrap();
        let baks = bak_files(cfg.parent().unwrap());
        assert_eq!(baks.len(), 1, "第一次 Update 应产生恰好一个备份");

        let (plans2, errors2) = plan_one(&roots, ClientKind::Claude);
        assert!(errors2.is_empty());
        assert_eq!(plans2.len(), 1);
        assert_eq!(plans2[0].action, PlanAction::Noop);
        assert_eq!(
            plans2[0].before.as_deref(),
            Some(plans2[0].after.as_str()),
            "Noop 的 before/after 必须相同"
        );
        let content_before = fs::read_to_string(&cfg).unwrap();
        apply(&plans2).unwrap();
        assert_eq!(
            bak_files(cfg.parent().unwrap()).len(),
            1,
            "Noop 不得产生新备份"
        );
        assert_eq!(fs::read_to_string(&cfg).unwrap(), content_before);
        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn existing_server_entry_is_updated() {
        let base = tmp_root("update");
        let roots = fake_roots(&base);
        let cfg = claude_cfg(&roots);
        write_file(
            &cfg,
            r#"{"mcpServers":{"rust-seek":{"command":"C:\\old\\rust-seek.exe","args":[]}}}"#,
        );
        let (plans, errors) = plan_one(&roots, ClientKind::Claude);
        assert!(errors.is_empty());
        assert_eq!(plans[0].action, PlanAction::Update);
        let e = entry_of(&plans[0].after);
        assert_eq!(
            e["command"].as_str(),
            Some(fake_exe(&roots).to_string_lossy().as_ref())
        );
        assert_eq!(e["args"], json!(["--mcp"]));
        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn missing_file_with_parent_creates_and_before_is_none() {
        let base = tmp_root("create");
        let roots = fake_roots(&base);
        let cfg = claude_cfg(&roots);
        fs::create_dir_all(cfg.parent().unwrap()).unwrap();
        let (plans, errors) = plan_one(&roots, ClientKind::Claude);
        assert!(errors.is_empty(), "errors: {errors:?}");
        assert_eq!(plans[0].action, PlanAction::Create);
        assert!(plans[0].before.is_none());
        assert!(plans[0].after.contains("\"mcpServers\""));
        assert_eq!(entry_of(&plans[0].after)["args"], json!(["--mcp"]));
        assert!(!cfg.exists(), "plan 阶段不得创建文件");
        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn backup_name_and_content() {
        let base = tmp_root("bak");
        let roots = fake_roots(&base);
        let cfg = claude_cfg(&roots);
        let original = r#"{"mcpServers":{"x":{"command":"y"}}}"#;
        write_file(&cfg, original);
        let (plans, _) = plan_one(&roots, ClientKind::Claude);
        let intended = plans[0].after.clone();
        apply(&plans).unwrap();

        let baks = bak_files(cfg.parent().unwrap());
        assert_eq!(baks.len(), 1);
        let name = baks[0].file_name().unwrap().to_string_lossy().to_string();
        let prefix = "claude_desktop_config.json.bak-";
        assert!(name.starts_with(prefix), "备份名: {name}");
        let suffix = name.trim_start_matches(prefix);
        assert!(!suffix.is_empty() && suffix.chars().all(|c| c.is_ascii_digit()));
        assert_eq!(fs::read_to_string(&baks[0]).unwrap(), original);
        assert_eq!(fs::read_to_string(&cfg).unwrap(), intended);
        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn apply_failure_leaves_original_intact() {
        let base = tmp_root("fail");
        // 父目录不存在的 Create：apply 必须报错且什么都不留下。
        let target = base.join("missing-dir").join("config.json");
        let plan = InstallPlan {
            client: "claude",
            path: target.clone(),
            action: PlanAction::Create,
            before: None,
            after: "{\"mcpServers\":{}}\n".to_string(),
        };
        let err = apply(&[plan]).unwrap_err();
        assert!(err.contains("父目录不存在"), "err: {err}");
        assert!(!target.exists());
        assert!(!base.join("missing-dir").exists());

        // 合法 JSON 之外的 after 直接拒绝（不备份、不写）。
        let cfg_dir = base.join("Claude");
        fs::create_dir_all(&cfg_dir).unwrap();
        let cfg = cfg_dir.join("claude_desktop_config.json");
        write_file(&cfg, "{\"mcpServers\":{}}");
        let bad = InstallPlan {
            client: "claude",
            path: cfg.clone(),
            action: PlanAction::Update,
            before: Some("{\"mcpServers\":{}}".to_string()),
            after: "{not json".to_string(),
        };
        assert!(apply(&[bad]).is_err());
        assert_eq!(fs::read_to_string(&cfg).unwrap(), "{\"mcpServers\":{}}");
        assert!(bak_files(&cfg_dir).is_empty());
        let _ = fs::remove_dir_all(&base);
    }

    #[cfg(windows)]
    #[test]
    fn read_only_target_failure_does_not_damage_original() {
        let base = tmp_root("readonly");
        let roots = fake_roots(&base);
        let cfg = claude_cfg(&roots);
        let original = r#"{"mcpServers":{"other":{"command":"npx"}}}"#;
        write_file(&cfg, original);
        let (plans, errors) = plan_one(&roots, ClientKind::Claude);
        assert!(errors.is_empty());
        let mut perms = fs::metadata(&cfg).unwrap().permissions();
        perms.set_readonly(true);
        fs::set_permissions(&cfg, perms).unwrap();

        let result = apply(&plans);

        let mut perms = fs::metadata(&cfg).unwrap().permissions();
        perms.set_readonly(false);
        fs::set_permissions(&cfg, perms).unwrap();
        assert!(result.is_err(), "只读目标文件应写入失败");
        assert_eq!(
            fs::read_to_string(&cfg).unwrap(),
            original,
            "失败后原文件必须不变"
        );
        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn invalid_json_reports_error_and_never_writes() {
        let base = tmp_root("badjson");
        let roots = fake_roots(&base);
        let cfg = claude_cfg(&roots);
        write_file(&cfg, "{not json at all");
        let (plans, errors) = plan_one(&roots, ClientKind::Claude);
        assert!(plans.is_empty());
        assert_eq!(errors.len(), 1);
        assert!(errors[0].contains("JSON"), "errors: {errors:?}");
        assert_eq!(fs::read_to_string(&cfg).unwrap(), "{not json at all");
        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn non_object_mcp_servers_reports_error() {
        let base = tmp_root("badservers");
        let roots = fake_roots(&base);
        let cfg = claude_cfg(&roots);
        write_file(&cfg, r#"{"mcpServers":[]}"#);
        let (plans, errors) = plan_one(&roots, ClientKind::Claude);
        assert!(plans.is_empty());
        assert_eq!(errors.len(), 1);
        assert!(errors[0].contains("mcpServers"), "errors: {errors:?}");
        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn detect_reports_existing_candidates_under_fake_roots() {
        let base = tmp_root("detect");
        let roots = fake_roots(&base);
        let appdata = roots.appdata.clone().unwrap();
        let home = roots.userprofile.clone().unwrap();
        write_file(
            &appdata.join("Claude").join("claude_desktop_config.json"),
            "{}",
        );
        write_file(&home.join(".cursor").join("mcp.json"), "{}");
        write_file(
            &appdata
                .join("Code")
                .join("User")
                .join("globalStorage")
                .join("saoudrizwan.claude-dev")
                .join("settings")
                .join("cline_mcp_settings.json"),
            "{}",
        );
        let d = detect_clients_under(&roots);
        assert_eq!(d.len(), 4);
        assert_eq!(d[0].name, "claude");
        assert!(d[0].exists);
        assert_eq!(d[1].name, "cursor");
        assert!(d[1].exists);
        assert!(d[1]
            .config_path
            .ends_with(PathBuf::from(".cursor/mcp.json")));
        assert_eq!(d[2].name, "cline");
        assert!(d[2].exists);
        assert_eq!(d[3].name, "windsurf");
        assert!(!d[3].exists);
        assert!(d[3]
            .config_path
            .ends_with(PathBuf::from(".codeium/windsurf/mcp_config.json")));

        // 没有环境根 → 探测为空（不猜路径）。
        assert!(detect_clients_under(&EnvRoots::default()).is_empty());
        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn detect_cursor_prefers_existing_config_file() {
        let base = tmp_root("cursor2");
        let roots = fake_roots(&base);
        let appdata = roots.appdata.clone().unwrap();
        let home = roots.userprofile.clone().unwrap();
        write_file(&appdata.join("Cursor").join("User").join("mcp.json"), "{}");
        write_file(&home.join(".cursor").join("mcp.json"), "{}");
        let d = detect_clients_under(&roots);
        let cursor = d.iter().find(|c| c.name == "cursor").unwrap();
        assert!(cursor.exists);
        assert_eq!(
            cursor.config_path,
            appdata.join("Cursor").join("User").join("mcp.json"),
            "两个候选都存在时按候选顺序取第一个"
        );
        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn plan_all_only_touches_existing_configs() {
        let base = tmp_root("all");
        let roots = fake_roots(&base);
        write_file(&claude_cfg(&roots), "{}");
        let exe = fake_exe(&roots);
        let (plans, errors) = plan_with_roots(InstallScope::All, &exe, &roots);
        assert!(errors.is_empty());
        assert_eq!(plans.len(), 1);
        assert_eq!(plans[0].client, "claude");
        assert_eq!(plans[0].action, PlanAction::Update);
        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn explicit_client_with_missing_parent_reports_error() {
        let base = tmp_root("noparent");
        let roots = fake_roots(&base);
        let exe = fake_exe(&roots);
        let (plans, errors) = plan_with_roots(InstallScope::One(ClientKind::Claude), &exe, &roots);
        assert!(plans.is_empty());
        assert_eq!(errors.len(), 1);
        assert!(errors[0].contains("客户端目录不存在"), "errors: {errors:?}");
        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn create_apply_makes_no_backup() {
        let base = tmp_root("createapply");
        let roots = fake_roots(&base);
        let cfg = claude_cfg(&roots);
        fs::create_dir_all(cfg.parent().unwrap()).unwrap();
        let (plans, errors) = plan_one(&roots, ClientKind::Claude);
        assert!(errors.is_empty());
        assert_eq!(plans[0].action, PlanAction::Create);
        apply(&plans).unwrap();
        assert!(cfg.is_file());
        assert!(
            bak_files(cfg.parent().unwrap()).is_empty(),
            "新建文件不应产生备份"
        );
        let e = entry_of(&fs::read_to_string(&cfg).unwrap());
        assert_eq!(e["args"], json!(["--mcp"]));
        let _ = fs::remove_dir_all(&base);
    }
}
