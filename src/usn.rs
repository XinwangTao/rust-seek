//! NTFS USN 变更日志：只用来回答「上次确认之后，这块盘上哪些东西变了」。
//!
//! 设计见 docs/usn_incremental_plan.md 与 docs/archify/usn_incremental_workflow.json。
//! 这里的**对外**函数在失败时返回 None，调用方必须回退到「全盘目录 stat 巡」——
//! 不允许用不完整的信息下结论。唯一的例外读侧在内部：`read_from` 用 [`ReadOutcome`]
//! 把「起点已被回收（Stale，换个新起点还有救）」与「不可用（Unavailable）」分开，
//! 但对外的 `dirty_dirs_since_snapshot` 仍然两者都返回 None（= 本轮改走全盘巡）。
//!
//! 读 USN 需要卷句柄，即管理员权限；普通权限下 `open_volume` 失败，一切自动回退。

#![cfg(windows)]

use std::collections::{HashMap, HashSet};
use std::ffi::OsStr;
use std::os::windows::ffi::{OsStrExt};

use windows_sys::Win32::Foundation::{CloseHandle, GENERIC_READ, HANDLE, INVALID_HANDLE_VALUE};

/// 一块盘的日志状态。三个位置字段回答的是**三个不同的问题**，别混用：
///
/// - `next_usn`：当前最新一条之后的位置（日志尾）。
/// - `first_usn`：日志里**还留着的最早一条**的位置（`USN_JOURNAL_DATA_V0::FirstUsn`）。
///   判断「我的起点会不会已经被回收」只能用它：`start_usn < first_usn` ⇒ 那段记录
///   已经不在日志里了，增量必然漏变更。
/// - `lowest_valid`：窗口内的**最低有效**位置（`LowestValidUsn`）。它在 NTFS 上常常是
///   控制文件里的旧值，实测 C: 上**恒为 0**——所以它**不能**用来判「记录是否被回收」。
///
/// 历史教训（v6.2.3 现场）：`can_resume` 当时用的是 `lowest_valid`，而 C: 的
/// `LowestValidUsn=0` 让判据恒成立 ⇒ 谎报「可续接」⇒ `FSCTL_READ_USN_JOURNAL`
/// 实际返回 `ERROR_JOURNAL_ENTRY_DELETED(1181)` ⇒ 增量永久不可用。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct JournalInfo {
    pub journal_id: u64,
    pub first_usn: i64,
    pub next_usn: i64,
    pub lowest_valid: i64,
}

/// 感兴趣的变化：只看「名字/存在性」变了的事件。内容改写（DATA_OVERWRITE）不改变索引。
const REASON_MASK: u32 = 0x0000_0100   // FILE_CREATE
    | 0x0000_0200                       // FILE_DELETE
    | 0x0000_1000                       // RENAME_OLD_NAME
    | 0x0000_2000; // RENAME_NEW_NAME

/// 一次增量里最多解析这么多条记录。超过就认为「变化太多，全盘巡更划算」，
/// 直接放弃增量——对应设计里「不确定就回退」的原则。
const MAX_RECORDS: usize = 2_000_000;

/// 一次读日志的缓冲区。USN 记录很小，1MB 能装几千条。
const READ_BUF_BYTES: usize = 1 << 20;

/// 打开卷句柄（`\\.\D:`）。读 USN 需要管理员权限，普通权限会失败 → None。
fn open_volume(drive: char) -> Option<HANDLE> {
    use windows_sys::Win32::Storage::FileSystem::{
        CreateFileW, FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE, OPEN_EXISTING,
    };
    let path = format!("\\\\.\\{}:", drive.to_ascii_uppercase());
    let wide: Vec<u16> = OsStr::new(&path)
        .encode_wide()
        .chain(std::iter::once(0))
        .collect();
    let h = unsafe {
        CreateFileW(
            wide.as_ptr(),
            GENERIC_READ,
            FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
            std::ptr::null_mut(),
            OPEN_EXISTING,
            0,
            std::ptr::null_mut(),
        )
    };
    if h.is_null() || h == INVALID_HANDLE_VALUE {
        None
    } else {
        Some(h)
    }
}

fn query_journal(h: HANDLE) -> Option<JournalInfo> {
    use windows_sys::Win32::System::Ioctl::{FSCTL_QUERY_USN_JOURNAL, USN_JOURNAL_DATA_V0};
    use windows_sys::Win32::System::IO::DeviceIoControl;

    let mut data: USN_JOURNAL_DATA_V0 = unsafe { std::mem::zeroed() };
    let mut returned: u32 = 0;
    let ok = unsafe {
        DeviceIoControl(
            h,
            FSCTL_QUERY_USN_JOURNAL,
            std::ptr::null(),
            0,
            &mut data as *mut _ as *mut core::ffi::c_void,
            std::mem::size_of::<USN_JOURNAL_DATA_V0>() as u32,
            &mut returned,
            std::ptr::null_mut(),
        )
    };
    if ok == 0 {
        return None;
    }
    Some(JournalInfo {
        journal_id: data.UsnJournalID,
        first_usn: data.FirstUsn,
        next_usn: data.NextUsn,
        lowest_valid: data.LowestValidUsn,
    })
}

/// 查询某个卷的 USN 日志状态。非 NTFS / 没有日志 / 没权限 都返回 None。
pub fn journal_info(drive: char) -> Option<JournalInfo> {
    let h = open_volume(drive)?;
    let info = query_journal(h);
    unsafe { CloseHandle(h) };
    info
}

/// `start_usn` 这个起点还能不能用来做增量。
///
/// 三个条件缺一不可：
/// 1. journal_id 与水位记录的相同（日志被重建 ⇒ 旧水位无意义）；
/// 2. `start_usn >= info.first_usn`——起点仍在日志保留范围内。**这是本条修复的核心**：
///    旧实现用 `lowest_valid` 当下界，而 `LowestValidUsn` 在 C: 上恒为 0，判据恒成立，
///    于是「水位早已被回收」被谎报成「可以续接」，`read_from` 随即拿到 1181。
/// 3. `start_usn <= info.next_usn`——起点不能跑到未来去。
pub fn can_resume(info: &JournalInfo, expected_id: u64, start_usn: i64) -> bool {
    info.journal_id == expected_id && start_usn >= info.first_usn && start_usn <= info.next_usn
}

// ---------- 诊断：带 TTL 缓存的日志探测 + 十六进制 id ----------
//
// 这一节只为 `--stats` / MCP `index_stats` 服务：把「水位还能不能续接」从
// 「开 PowerShell 手工读 index-v1.bin 尾部 + fsutil queryjournal + 三次比较」
// 变成一条命令能回答。**它不参与任何正确性判定**——真正的续接判定仍由每条
// 增量路径自己现查 `journal_info` + `can_resume`。

/// 诊断探测的缓存 TTL（毫秒）。
///
/// 为什么 45 s 够用：这些读数回答的是「水位还追不追得上」，而变化的是
/// `FirstUsn`（日志回收，实测几分钟才挪一次）与 `NextUsn`（随磁盘写入增长），
/// 都是**慢变量**；而且读数只用于诊断展示，不参与任何正确性判定。
/// 反过来 `stats()` 会被 GUI/MCP 面板高频调用，每次真开卷做
/// `FSCTL_QUERY_USN_JOURNAL` 是必须避免的：45 s 的偏差最多让面板晚半分钟刷新，
/// 却把「每次调用都开卷」变成「每 45 s 开卷一次」。
pub const PROBE_TTL_MS: u64 = 45_000;

/// 一条盘的探测缓存：取到的时刻（进程单调毫秒）+ 查询结果（`None` 也缓存，
/// 因为「没权限 / 非 NTFS」同样是慢变量，没必要每帧重试 CreateFileW）。
///
/// `hits` / `misses` 是**按盘**计数的：全局计数会被其它测试里对 C:/D: 的调用搅乱，
/// 而这里要断言的正是「同一条盘连续调用到底开了几次卷」。
#[derive(Clone, Copy)]
struct ProbeSlot {
    at_ms: u64,
    info: Option<JournalInfo>,
    hits: u64,
    misses: u64,
}

static PROBE_CACHE: std::sync::Mutex<Option<HashMap<char, ProbeSlot>>> =
    std::sync::Mutex::new(None);

/// 进程启动以来的毫秒数（单调时钟；不读墙上时间，避免时钟回拨把缓存冻住）。
fn probe_ms() -> u64 {
    static EPOCH: std::sync::OnceLock<std::time::Instant> = std::sync::OnceLock::new();
    EPOCH.get_or_init(std::time::Instant::now).elapsed().as_millis() as u64
}

/// 带 TTL 缓存的 [`journal_info`]：供 `stats()` 这类高频路径使用。
pub fn journal_info_cached(drive: char) -> Option<JournalInfo> {
    probe_cached(drive, probe_ms(), PROBE_TTL_MS)
}

/// 带 TTL 缓存的探测本体。`now_ms` / `ttl_ms` 注入进来，单测不必真的等 45 s。
pub fn probe_cached(drive: char, now_ms: u64, ttl_ms: u64) -> Option<JournalInfo> {
    let ch = drive.to_ascii_uppercase();
    let mut guard = PROBE_CACHE.lock().unwrap_or_else(|e| e.into_inner());
    let map = guard.get_or_insert_with(HashMap::new);
    if let Some(slot) = map.get_mut(&ch) {
        if now_ms.saturating_sub(slot.at_ms) < ttl_ms {
            slot.hits += 1;
            return slot.info;
        }
    }
    // 开卷查询留在锁内：它是微秒级系统调用，顺带把并发调用折成一次（不放大成 1:1）。
    let info = journal_info(ch);
    match map.get_mut(&ch) {
        Some(slot) => {
            slot.at_ms = now_ms;
            slot.info = info;
            slot.misses += 1;
        }
        None => {
            map.insert(ch, ProbeSlot { at_ms: now_ms, info, hits: 0, misses: 1 });
        }
    }
    info
}

/// 该盘累计的 `(命中, 未命中)`。未命中 = 真的开过一次卷，测试据此断言
/// 「连续调用 1000 次 stats() 不会开卷 1000 次」。
pub fn probe_counters_for(drive: char) -> (u64, u64) {
    let ch = drive.to_ascii_uppercase();
    let guard = PROBE_CACHE.lock().unwrap_or_else(|e| e.into_inner());
    let Some(map) = guard.as_ref() else { return (0, 0) };
    map.get(&ch).map_or((0, 0), |s| (s.hits, s.misses))
}

/// `journal_id` 在 JSON / 逐行输出里的十六进制表示：有值 `0x` + 16 位小写十六进制，
/// 取不到时 `0`（既有 stats 约定：缺读数给 0，不给 null）。
///
/// 为什么做成类型而不是 `String`：`IndexStats` 是 `Copy`，字段必须是 `Copy`；
/// 用 `Display` 在 `format!` 里渲染，既保住 `Copy` 又能输出 `"0x01dcbcd39692c909"`。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub struct HexId {
    raw: u64,
    present: bool,
}

impl HexId {
    /// 取不到读数
    pub const NONE: HexId = HexId { raw: 0, present: false };

    pub const fn of(id: u64) -> Self {
        Self { raw: id, present: true }
    }

    pub const fn from_opt(id: Option<u64>) -> Self {
        match id {
            Some(v) => Self::of(v),
            None => Self::NONE,
        }
    }

    /// 原始值（取不到时 0）
    pub const fn raw(self) -> u64 {
        self.raw
    }

    /// 是否真的有读数（`false` 时渲染成 `"0"`）
    pub const fn is_present(self) -> bool {
        self.present
    }
}

impl std::fmt::Display for HexId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        if self.present {
            write!(f, "0x{:016x}", self.raw)
        } else {
            f.write_str("0")
        }
    }
}

// ---------- 读记录 ----------

/// 一条 USN 记录里我们需要的部分。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Record {
    /// 被改动条目自己的 FRN
    pub frn: u64,
    /// 父目录 FRN —— 索引只需要知道「哪个目录脏了」
    pub parent_frn: u64,
    pub reason: u32,
    /// 条目名（UTF-16 转成 String）。父目录已被删掉、FRN 解析不出来时，
    /// 靠「父路径 + 名字」把路径拼回来，避免为一条临时目录退化到全盘巡。
    pub name: String,
}

/// 解析 `FSCTL_READ_USN_JOURNAL` 的返回缓冲：前 8 字节是下一个 USN，其后是记录串。
/// 只认 V2/V3 记录；其它版本跳过（不认识的格式宁可少收，也不猜）。
fn parse_records(buf: &[u8]) -> Vec<Record> {
    let mut out = Vec::new();
    let mut off = 8usize;
    while off + 60 <= buf.len() {
        let len = u32::from_le_bytes(buf[off..off + 4].try_into().unwrap()) as usize;
        if len < 60 || off + len > buf.len() {
            break;
        }
        let major = u16::from_le_bytes(buf[off + 4..off + 6].try_into().unwrap());
        let frn = u64::from_le_bytes(buf[off + 8..off + 16].try_into().unwrap());
        let parent = u64::from_le_bytes(buf[off + 16..off + 24].try_into().unwrap());
        let reason = u32::from_le_bytes(buf[off + 40..off + 44].try_into().unwrap());
        let name_len = u16::from_le_bytes(buf[off + 56..off + 58].try_into().unwrap()) as usize;
        let name_off = u16::from_le_bytes(buf[off + 58..off + 60].try_into().unwrap()) as usize;
        // V2 用 64 位 FRN；V3 是 128 位，同一个字段解析方式不同，跳过。
        if major == 2 {
            let name = if name_off + name_len <= len && name_off >= 60 {
                let units: Vec<u16> = buf[off + name_off..off + name_off + name_len]
                    .chunks_exact(2)
                    .map(|c| u16::from_le_bytes([c[0], c[1]]))
                    .collect();
                String::from_utf16_lossy(&units)
            } else {
                String::new()
            };
            out.push(Record { frn, parent_frn: parent, reason, name });
        }
        off += len;
    }
    out
}

/// 一次读日志的结论。**故意不是 `Option`**：把「起点过期（可恢复，重新 seed 即可）」
/// 与「根本不可用（没权限 / 卷不可读）」分开，调用方才能决定下一步。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ReadOutcome {
    /// 读成功：记录 + 读完之后的 `next_usn`。
    Ok(Vec<Record>, i64),
    /// 起点已被日志回收：`GetLastError() == ERROR_JOURNAL_ENTRY_DELETED(1181)`。
    ///
    /// **这不是错误**，是「需要一个新起点」：本轮不能走增量，应改走全盘巡（=重新 seed）。
    /// 只有先修好 [`can_resume`]（用 `first_usn` 当下界）才能让这条语义安全落地——
    /// 否则「看起来能续接、实际数据已丢」的路径会被当成可续接，静默漏变更。
    Stale,
    /// 其它失败（没权限 / 非 NTFS / 记录过多）：与改动前的 `None` 同义，仍回退全盘巡。
    Unavailable,
}

/// 把 `DeviceIoControl` 的失败码归到 [`ReadOutcome`]：1181 = 水位过期，其余 = 不可用。
///
/// 单独抽成纯函数，是为了能在单测里注入错误码（不必真的去读一块过期日志）。
fn classify_read_error(code: u32) -> ReadOutcome {
    if code == windows_sys::Win32::Foundation::ERROR_JOURNAL_ENTRY_DELETED {
        ReadOutcome::Stale
    } else {
        ReadOutcome::Unavailable
    }
}

/// 从 `start_usn` 读到日志末尾。失败时给出可区分的 [`ReadOutcome`]：
/// 起点过期 = `Stale`（换个起点还有救），其它 = `Unavailable`。
fn read_from(h: HANDLE, journal_id: u64, start_usn: i64) -> ReadOutcome {
    use windows_sys::Win32::Foundation::GetLastError;
    use windows_sys::Win32::System::Ioctl::{FSCTL_READ_USN_JOURNAL, READ_USN_JOURNAL_DATA_V0};
    use windows_sys::Win32::System::IO::DeviceIoControl;

    let mut buf = vec![0u8; READ_BUF_BYTES];
    let mut records: Vec<Record> = Vec::new();
    let mut cursor = start_usn;
    loop {
        let data = READ_USN_JOURNAL_DATA_V0 {
            StartUsn: cursor,
            ReasonMask: REASON_MASK,
            ReturnOnlyOnClose: 0,
            Timeout: 0,
            BytesToWaitFor: 0,
            UsnJournalID: journal_id,
        };
        let mut returned: u32 = 0;
        let ok = unsafe {
            DeviceIoControl(
                h,
                FSCTL_READ_USN_JOURNAL,
                &data as *const _ as *mut core::ffi::c_void,
                std::mem::size_of::<READ_USN_JOURNAL_DATA_V0>() as u32,
                buf.as_mut_ptr() as *mut core::ffi::c_void,
                buf.len() as u32,
                &mut returned,
                std::ptr::null_mut(),
            )
        };
        if ok == 0 {
            // 必须立刻取错误码：中间任何一次外部调用都会覆盖 GetLastError。
            let code = unsafe { GetLastError() };
            return classify_read_error(code);
        }
        if returned < 8 {
            return ReadOutcome::Ok(records, cursor);
        }
        let next = match <[u8; 8]>::try_from(&buf[0..8]) {
            Ok(b) => i64::from_le_bytes(b),
            // 拿不到「下一个 USN」就无法推进游标：与「不可用」同理，回退全盘巡。
            Err(_) => return ReadOutcome::Unavailable,
        };
        let batch = parse_records(&buf[..returned as usize]);
        // 没有记录且游标不再前进 = 已到末尾
        if batch.is_empty() && next <= cursor {
            return ReadOutcome::Ok(records, cursor);
        }
        records.extend(batch);
        if records.len() > MAX_RECORDS {
            return ReadOutcome::Unavailable;
        }
        if next <= cursor {
            return ReadOutcome::Ok(records, cursor);
        }
        cursor = next;
    }
}

/// FRN → 完整路径（正斜杠，无尾斜杠）。目录已删除 / 无权限时返回 None。
fn path_of_frn(volume: HANDLE, frn: u64) -> Option<String> {
    use windows_sys::Win32::Storage::FileSystem::{
        FileIdType, GetFinalPathNameByHandleW, OpenFileById, FILE_FLAG_BACKUP_SEMANTICS,
        FILE_ID_DESCRIPTOR, FILE_ID_DESCRIPTOR_0, FILE_READ_ATTRIBUTES, FILE_SHARE_DELETE,
        FILE_SHARE_READ, FILE_SHARE_WRITE,
    };

    let mut desc: FILE_ID_DESCRIPTOR = unsafe { std::mem::zeroed() };
    desc.dwSize = std::mem::size_of::<FILE_ID_DESCRIPTOR>() as u32;
    desc.Type = FileIdType;
    desc.Anonymous = FILE_ID_DESCRIPTOR_0 { FileId: frn as i64 };

    let h = unsafe {
        OpenFileById(
            volume,
            &desc,
            FILE_READ_ATTRIBUTES,
            FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
            std::ptr::null(),
            FILE_FLAG_BACKUP_SEMANTICS,
        )
    };
    if h.is_null() || h == INVALID_HANDLE_VALUE {
        return None;
    }
    let mut out = vec![0u16; 1024];
    let n = unsafe { GetFinalPathNameByHandleW(h, out.as_mut_ptr(), out.len() as u32, 0) };
    unsafe { CloseHandle(h) };
    if n == 0 || n as usize >= out.len() {
        return None;
    }
    let raw = String::from_utf16_lossy(&out[..n as usize]);
    // `\\?\D:\a\b` 或 `\\?\UNC\...`：去掉前缀，统一成正斜杠、无尾斜杠
    let path = raw.strip_prefix(r"\\?\").unwrap_or(&raw);
    Some(normalize(path))
}

/// 统一成索引里的键格式：`D:/a/b`（盘符大写、无尾斜杠）。
fn normalize(path: &str) -> String {
    let mut p = path.replace('\\', "/");
    if let Some(rest) = p.strip_prefix("//?/") {
        p = rest.to_string();
    }
    if p.len() >= 2 && p.as_bytes()[1] == b':' {
        let head = p[..1].to_ascii_uppercase();
        p.replace_range(..1, &head);
    }
    // 盘根统一成 `D:/`（与监听线程的键一致）：裸 `D:` 当枚举根会被当成
    // 「C 盘当前目录下的 D:」，既扫不到东西，又会把整盘条目误判成已删除。
    if p.len() == 2 && p.as_bytes()[1] == b':' {
        p.push('/');
    }
    while p.len() > 3 && p.ends_with('/') {
        p.pop();
    }
    p
}

/// 把目录 FRN 解析成索引用的路径。
///
/// 先直接开句柄问系统；目录已被删掉（临时目录很常见）时开不到，就顺着 USN 记录里的
/// 「父 FRN + 名字」往上拼。拼出来的目录虽然已经不存在，但把它的路径交给增量刷新，
/// 正好能把它整棵子树从索引里删掉——比因为一条临时目录退化到 17 秒全盘巡划算得多。
fn resolve_dir(
    volume: HANDLE,
    frn: u64,
    links: &HashMap<u64, (u64, String)>,
    depth: usize,
) -> Option<String> {
    if let Some(p) = path_of_frn(volume, frn) {
        return Some(p);
    }
    if depth == 0 {
        return None;
    }
    let (parent, name) = links.get(&frn)?;
    let base = resolve_dir(volume, *parent, links, depth - 1)?;
    let joined = if base.ends_with('/') {
        format!("{base}{name}")
    } else {
        format!("{base}/{name}")
    };
    Some(normalize(&joined))
}

// ---------- 快照状态 ----------

/// 一块盘的增量水位。**跟着缓存文件一起落盘**，不再单独存一个 JSON：
/// 索引内容和「它覆盖到哪一条 USN」是同一次事实，分两个文件写，
/// 并发下就会出现「旧内容 + 新水位」——那批变更被永久跳过且无声无息。
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct VolState {
    pub journal_id: u64,
    pub next_usn: i64,
}

/// 全盘巡/建索引结束后要提交的水位。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Commit {
    pub drive: char,
    pub journal_id: u64,
    pub next_usn: i64,
}

pub fn key_of(drive: char) -> String {
    format!("{}:", drive.to_ascii_uppercase())
}

/// 本进程能不能读卷日志（= 有没有管理员权限 / 是否 NTFS）。
/// 只用于状态提示，不用来判断增量是否可信。
pub fn available(drives: &[String]) -> bool {
    drives
        .iter()
        .filter_map(|d| d.chars().next())
        .any(|ch| journal_info(ch).is_some())
}

/// 有日志、可以走增量的盘；没有日志的（U 盘 / 非 NTFS / FAT）不算。
fn journal_capable(drive: &str) -> Option<char> {
    let ch = drive.chars().next()?;
    journal_info(ch).map(|_| ch)
}

/// 有盘缺水位（首次安装 / 新插硬盘）→ 需要建一次索引把水位种下来。
///
/// **只认有日志的盘**：U 盘没有 USN 日志，如果把它也算进来，就会永远「缺水位」
/// 而每隔几分钟重建一次 760 万条索引——永远种不上，也永远停不下来。
pub fn needs_seed(drives: &[String], state: &HashMap<String, VolState>) -> bool {
    drives.iter().filter_map(|d| journal_capable(d)).any(|ch| {
        !state.contains_key(&key_of(ch))
    })
}

/// 快查：这次**大概**能不能走增量（每块盘都有日志、都有可用水位）。
/// 有任何一块盘没有日志（例如插了 U 盘）就返回 false —— 那块盘的内容无法用
/// USN 跟踪，整机索引不能声称「最新」，老老实实回退全盘 stat 巡。
pub fn can_attempt(drives: &[String], state: &HashMap<String, VolState>) -> bool {
    if drives.is_empty() {
        return false;
    }
    let mut any = false;
    for d in drives {
        let Some(ch) = journal_capable(d) else { return false };
        any = true;
        let Some(st) = state.get(&key_of(ch)) else { return false };
        let Some(info) = journal_info(ch) else { return false };
        if !can_resume(&info, st.journal_id, st.next_usn) {
            return false;
        }
    }
    any
}

/// 用 USN 算「上次水位之后哪些目录变过」。
///
/// 返回 `Some((脏目录, 待提交水位))` 表示增量**完整可信**；
/// `None` 表示不可用（没权限 / 非 NTFS / 日志重建 / 起点被回收 / 有目录解析不出路径），
/// 调用方必须回退全盘巡。
///
/// 注意两种 `None` 的区别（读侧由 [`ReadOutcome`] 区分）：「日志重建 / 起点被回收」
/// 属于 `Stale` 语义——不是故障，而是**需要一个新起点**，全盘巡成功后水位会被重新种下；
/// 「没权限 / 卷不可读」才是真的不可用。两者对外都返回 `None`（都该回退全盘巡），
/// 但排障时必须能分开：`RUST_SEEK_DEBUG=1` 时两者各有一条不同的 debug 行。
pub fn dirty_dirs_since_snapshot(
    drives: &[String],
    state: &HashMap<String, VolState>,
) -> Option<(Vec<String>, Vec<Commit>)> {
    if state.is_empty() || drives.is_empty() {
        return None;
    }

    // 先把每块盘的增量都算出来：任何一块盘不可信，整体就不可信。
    let mut dirty: HashSet<String> = HashSet::new();
    let mut commits: Vec<Commit> = Vec::new();
    let debug = std::env::var_os("RUST_SEEK_DEBUG").is_some();
    for drive_str in drives {
        let Some(ch) = drive_str.chars().next() else { return None };
        let Some(st) = state.get(&key_of(ch)) else {
            if debug {
                eprintln!("[debug] usn {ch}: 没有水位");
            }
            return None;
        };
        let Some(h) = open_volume(ch) else {
            if debug {
                eprintln!("[debug] usn {ch}: 开卷失败");
            }
            return None;
        };
        let outcome = (|| {
            let info = query_journal(h)?;
            if !can_resume(&info, st.journal_id, st.next_usn) {
                if debug {
                    eprintln!(
                        "[debug] usn {ch}: 不能续 id_saved={} id_now={} start={} first={} lowest={} next={}",
                        st.journal_id,
                        info.journal_id,
                        st.next_usn,
                        info.first_usn,
                        info.lowest_valid,
                        info.next_usn
                    );
                }
                return None;
            }
            let (records, next_usn) = match read_from(h, info.journal_id, st.next_usn) {
                ReadOutcome::Ok(records, next_usn) => (records, next_usn),
                // 水位过期（1181）：不是错误，是「这一轮需要一个新起点」。
                // 调用方拿到 None 会改走全盘巡（= 重新 seed 并推进水位），正是我们要的。
                ReadOutcome::Stale => {
                    if debug {
                        eprintln!(
                            "[debug] usn {ch}: 水位过期 start={} first={} ⇒ 本轮改用全盘巡",
                            st.next_usn, info.first_usn
                        );
                    }
                    return None;
                }
                ReadOutcome::Unavailable => {
                    if debug {
                        eprintln!("[debug] usn {ch}: 读日志不可用（权限/卷/记录过多）");
                    }
                    return None;
                }
            };
            // 记录里带 FRN 和名字：父目录已被删掉时，靠父链把路径拼回来
            let mut links: HashMap<u64, (u64, String)> = HashMap::with_capacity(records.len());
            for r in &records {
                if !r.name.is_empty() {
                    links.insert(r.frn, (r.parent_frn, r.name.clone()));
                }
            }
            // 父目录去重后逐个解析成路径
            let parents: HashSet<u64> = records.iter().map(|r| r.parent_frn).collect();
            let mut dirs: Vec<String> = Vec::with_capacity(parents.len());
            let mut failed = 0usize;
            for frn in &parents {
                match resolve_dir(h, *frn, &links, 8) {
                    Some(p) => dirs.push(p),
                    None => {
                        failed += 1;
                        if debug && failed <= 5 {
                            eprintln!("[debug] usn {ch}: FRN 解析失败 {frn:#x}");
                        }
                    }
                }
            }
            if debug {
                eprintln!(
                    "[debug] usn {ch}: records={} parents={} dirs={} failed={}",
                    records.len(),
                    parents.len(),
                    dirs.len(),
                    failed
                );
            }
            // 拼不回来的目录没法定位：这时才回退全盘巡（宁慢勿错）。
            if failed > 0 {
                return None;
            }
            Some((dirs, Commit { drive: ch, journal_id: info.journal_id, next_usn }))
        })();
        unsafe { CloseHandle(h) };
        let (dirs, commit) = outcome?;
        dirty.extend(dirs);
        commits.push(commit);
    }
    let mut dirty: Vec<String> = dirty.into_iter().collect();
    dirty.sort_unstable();
    Some((dirty, commits))
}

/// 全盘巡**开始前**调用：记下当前日志位置。巡完成功后把这份水位随缓存一起提交，
/// 下次启动就能走增量。拿不到日志（无权限/非 NTFS）时返回空。
pub fn snapshot_before_sweep(drives: &[String]) -> Vec<Commit> {
    let mut out = Vec::new();
    for drive_str in drives {
        let Some(ch) = drive_str.chars().next() else { continue };
        let Some(info) = journal_info(ch) else { continue };
        out.push(Commit { drive: ch, journal_id: info.journal_id, next_usn: info.next_usn });
    }
    out
}

// ---------- 空闲轮询退避（纯策略；本模块没有轮询线程） ----------
//
// 本模块是纯「拉取」API：没有线程、没有 sleep、没有固定间隔轮询（唯一 loop 是
// read_from() 里读日志的排水循环）。真正决定「多久问一次」的是调用方（索引维护的
// keeper）。这里给出的 `PollBackoff` 就是把「有记录时快、连续空轮询时退避」这条
// 规则做成可单测的纯状态机，供调用方接线（接线不在本模块）。
//
// 关键：退避只决定「多久再看一次」，**不移动 USN 水位**。跳过任何一轮都等价于把
// start_usn 留在原地，下一轮仍从同一水位读起——所以水位推进语义不受退避影响。

/// 有记录（或刚有变更）时的轮询间隔。
pub const POLL_FAST_MS: u64 = 200;
/// 第一次退避后的间隔。
pub const POLL_MID_MS: u64 = 500;
/// 连续空轮询的上限间隔（到顶后不再增长）。
pub const POLL_SLOW_MS: u64 = 1_000;

/// USN 增量轮询的自适应退避（纯状态机：不持线程、不取时钟、不做 I/O）。
///
/// **调用方用法**（index.rs 的维护 keeper，本模块不接线）：
/// 1. keeper 每轮先按 `next_delay()` 睡眠（第一轮直接跑，间隔 200 ms）；
/// 2. 调 `dirty_dirs_since_snapshot(drives, &state)` 拿增量；
/// 3. 结果非空（`Some((dirty, commits))` 且 `!dirty.is_empty()`，即本轮真的有变更）→
///    调 `on_activity()`（或 `on_result(true)`）：立即回到 200 ms，抓突发变更；
/// 4. 结果为空 `Some((vec![], _))`（空轮询）→ 调 `on_empty()`（或 `on_result(false)`）：
///    200 → 500 → 1000 逐级退避；
/// 5. `None`（无权限/日志重建/被截断，增量不可信）**不要**用它退避：那是「回退全盘巡」
///    的信号，轮询节奏由调用方另行决定（通常继续按 30 s 维护轮跑）。
///
/// 退避只决定「多久再看一次」，**不移动 USN 水位**：跳过任何一轮都等价于把
/// `start_usn` 留在原地，下一轮仍从同一水位读起。
///
/// 由于是确定性状态机，单测不需要注入时钟：相同的结果序列必然得到相同的间隔序列。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PollBackoff {
    interval_ms: u64,
}

impl PollBackoff {
    /// 从最快档（200 ms）开始。
    pub const fn new() -> Self {
        Self {
            interval_ms: POLL_FAST_MS,
        }
    }

    /// 本轮有记录：立即回到最快档（不漏掉突发变更）。
    pub fn on_activity(&mut self) {
        self.interval_ms = POLL_FAST_MS;
    }

    /// 本轮空轮询：退避一档（200 → 500 → 1000，到顶不再增长）。
    pub fn on_empty(&mut self) {
        self.interval_ms = match self.interval_ms {
            ms if ms < POLL_MID_MS => POLL_MID_MS,
            ms if ms < POLL_SLOW_MS => POLL_SLOW_MS,
            _ => POLL_SLOW_MS,
        };
    }

    /// 按本轮结果更新，返回下一轮间隔（毫秒）。
    pub fn on_result(&mut self, had_records: bool) -> u64 {
        if had_records {
            self.on_activity();
        } else {
            self.on_empty();
        }
        self.interval_ms
    }

    /// 本轮之后该等多久（`on_*` 之后的当前间隔）。
    pub fn next_delay(&self) -> std::time::Duration {
        std::time::Duration::from_millis(self.interval_ms)
    }

    /// 当前间隔（毫秒）。
    pub fn interval_ms(&self) -> u64 {
        self.interval_ms
    }
}

impl Default for PollBackoff {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn poll_backoff_steps_200_500_1000_and_caps() {
        let b = PollBackoff::new();
        assert_eq!(b.interval_ms(), POLL_FAST_MS);
        assert_eq!(b.next_delay(), std::time::Duration::from_millis(200));

        // 连续空轮询：200 → 500 → 1000 → 1000（封顶）
        let mut b = PollBackoff::default();
        for expect in [500u64, 1_000, 1_000, 1_000] {
            assert_eq!(b.on_result(false), expect, "空轮询必须逐级退避并封顶");
        }
        assert_eq!(b.next_delay(), std::time::Duration::from_millis(POLL_SLOW_MS));
    }

    #[test]
    fn poll_backoff_resets_on_activity() {
        let mut b = PollBackoff::new();
        assert_eq!(b.on_result(false), POLL_MID_MS);
        assert_eq!(b.on_result(false), POLL_SLOW_MS);
        // 一旦有记录：立即回最快档，不逐步恢复
        b.on_activity();
        assert_eq!(b.interval_ms(), POLL_FAST_MS);
        assert_eq!(b.on_result(true), POLL_FAST_MS);
        // 复位后再空轮询，仍是从 500 开始（不记忆历史深度）
        assert_eq!(b.on_result(false), POLL_MID_MS);
    }

    #[test]
    fn resume_rules() {
        let info = JournalInfo { journal_id: 7, first_usn: 10, next_usn: 100, lowest_valid: 0 };
        assert!(can_resume(&info, 7, 50));
        assert!(!can_resume(&info, 8, 50), "日志被重建时必须回退");
        assert!(!can_resume(&info, 7, 5), "起点早于 first_usn（已被回收）必须回退");
        assert!(!can_resume(&info, 7, 101), "起点超过 next_usn 不可信，必须回退");
    }

    // ---------- ① 下界必须是 FirstUsn，不是 LowestValidUsn ----------

    /// 现场实测数值（`fsutil usn queryjournal C:`，2026-12-15）：
    /// `LowestValidUsn = 0`、`FirstUsn = 0x0b0c800000`，缓存水位 `start = 0x0afc14c410`。
    ///
    /// 这条用例钉住的正是**旧的谎报**：`start >= lowest_valid`（410 ≥ 0）恒成立，
    /// 于是 `can_resume` 返回 true ⇒ `read_from` 拿到 `ERROR_JOURNAL_ENTRY_DELETED`。
    /// 修好之后必须返回 false，让调用方回退全盘巡（重新 seed）。
    #[test]
    fn resume_rejects_watermark_older_than_first_usn_real_c_numbers() {
        let c_drive = JournalInfo {
            journal_id: 0x1234_5678_9abc_def0,
            first_usn: 0x0b0c_8000_00,
            next_usn: 0x0b0c_8100_00,
            // NTFS 在 C: 上实测恒为 0：旧判据拿它当下界，等于「没有下界」。
            lowest_valid: 0,
        };
        let start = 0x0afc_14c4_10;
        assert!(start >= c_drive.lowest_valid, "前置：旧判据在这一组数值上必然放行");
        assert!(start < c_drive.first_usn, "前置：起点确实早于日志里还留着的最早记录");
        assert!(
            !can_resume(&c_drive, c_drive.journal_id, start),
            "水位已被日志回收时必须判 false（否则增量静默漏变更，永久假阴性）"
        );
    }

    /// ② 起点落在 `[first_usn, next_usn]` 且 journal_id 匹配 ⇒ true。
    #[test]
    fn resume_accepts_watermark_inside_journal_window() {
        let info = JournalInfo { journal_id: 42, first_usn: 1_000, next_usn: 9_000, lowest_valid: 0 };
        assert!(can_resume(&info, 42, 1_000), "恰好等于 first_usn 仍可续接");
        assert!(can_resume(&info, 42, 9_000), "恰好等于 next_usn 仍可续接");
        assert!(can_resume(&info, 42, 5_000));
    }

    /// ③ journal_id 变了（日志被重建 / 卷被格式化）⇒ false，与下界无关。
    #[test]
    fn resume_rejects_recreated_journal() {
        let info = JournalInfo { journal_id: 2, first_usn: 1_000, next_usn: 9_000, lowest_valid: 0 };
        assert!(!can_resume(&info, 1, 5_000), "journal_id 不匹配必须回退");
    }

    // ---------- ② read_from 的 Stale / Unavailable 分类 ----------

    /// 1181 = `ERROR_JOURNAL_ENTRY_DELETED`：起点被回收 ⇒ `Stale`（换个起点还有救）。
    #[test]
    fn read_error_1181_is_stale_not_unavailable() {
        assert_eq!(
            classify_read_error(1181),
            ReadOutcome::Stale,
            "ERROR_JOURNAL_ENTRY_DELETED 必须归为 Stale（不是故障，是需要新起点）"
        );
        assert_eq!(
            classify_read_error(windows_sys::Win32::Foundation::ERROR_JOURNAL_ENTRY_DELETED),
            ReadOutcome::Stale,
            "常量值必须与 1181 一致"
        );
    }

    /// 其它错误码（5 = ACCESS_DENIED、19 = WRITE_PROTECT、87 = INVALID_PARAMETER）
    /// ⇒ `Unavailable`，语义与改动前的 `None` 相同。
    #[test]
    fn read_error_others_are_unavailable() {
        for code in [5u32, 19, 87, 0, 1_181 + 1] {
            assert_eq!(
                classify_read_error(code),
                ReadOutcome::Unavailable,
                "错误码 {code} 必须归为 Unavailable"
            );
        }
    }

    #[test]
    fn parse_skips_v3_and_stops_on_bad_length() {
        // 一条 V2 记录：长度 64，父目录 FRN = 0x22
        let mut buf = vec![0u8; 8]; // next_usn
        let mut rec = vec![0u8; 64];
        rec[0..4].copy_from_slice(&64u32.to_le_bytes());
        rec[4..6].copy_from_slice(&2u16.to_le_bytes());
        rec[8..16].copy_from_slice(&0x11u64.to_le_bytes());
        rec[16..24].copy_from_slice(&0x22u64.to_le_bytes());
        rec[40..44].copy_from_slice(&REASON_MASK.to_le_bytes());
        buf.extend_from_slice(&rec);
        let got = parse_records(&buf);
        assert_eq!(got.len(), 1);
        assert_eq!(got[0].parent_frn, 0x22);

        // 长度字段为 0：必须停下，不能死循环
        let mut bad = vec![0u8; 8];
        bad.extend_from_slice(&[0u8; 64]);
        assert!(parse_records(&bad).is_empty());
    }

    #[test]
    fn normalize_drive_and_separators() {
        assert_eq!(normalize(r"\\?\D:\a\b\"), "D:/a/b");
        assert_eq!(normalize(r"\\?\c:\"), "C:/");
        assert_eq!(normalize("D:"), "D:/");
        assert_eq!(normalize("D:/x"), "D:/x");
    }

    #[test]
    fn empty_state_means_no_incremental() {
        // 没有任何水位时必须是 None（回退全盘巡），不能返回「零脏目录」
        let drives = vec!["Z:".to_string()];
        let state = HashMap::new();
        assert!(dirty_dirs_since_snapshot(&drives, &state).is_none());
        assert!(!can_attempt(&drives, &state));
    }

    /// 实机探针（默认忽略）：目录建了又删时，父 FRN 已经打不开——
    /// 必须靠「父链 + 名字」把路径拼回来，而不是直接放弃增量。
    /// 运行：cargo test --release live_usn_deleted_dir -- --ignored --nocapture
    #[test]
    #[ignore]
    fn live_usn_deleted_dir_resolves() {
        let drives = vec!["C:".to_string()];
        let root = std::path::Path::new(r"C:\usn_probe_dir_zz");
        let _ = std::fs::remove_dir_all(root);
        std::fs::create_dir_all(root.join("sub")).unwrap();
        std::fs::write(root.join("sub").join("a.txt"), b"x").unwrap();
        std::fs::remove_dir_all(root).unwrap();
        // 关键性质：删掉一整棵树之后，增量仍然可用（不能退回 17 秒全盘巡）。
        // NTFS 会把被删子项重挂到 $Extend/$Deleted，父 FRN 往往已经打不开，
        // 这时靠父链 + 名字把路径拼回来，或者至少落到仍存在的祖先目录上。
        let state: HashMap<String, VolState> = snapshot_before_sweep(&drives)
            .iter()
            .map(|c| (key_of(c.drive), VolState { journal_id: c.journal_id, next_usn: c.next_usn }))
            .collect();
        let (dirty, _) = dirty_dirs_since_snapshot(&drives, &state).expect("删除后增量不可用");
        println!("dirty={dirty:?}");
        assert!(
            !dirty.is_empty(),
            "删掉一棵树却没有任何脏目录，索引会留下幽灵条目"
        );
    }

    /// 实机探针（默认忽略）：提交快照 → 再算增量，验证整条链路能跑通。
    /// 运行：cargo test --release -- --ignored --nocapture
    #[test]
    #[ignore]
    fn live_usn_roundtrip() {
        let drives = vec!["C:".to_string(), "D:".to_string()];
        let snap = snapshot_before_sweep(&drives);
        println!("snapshot commits: {}", snap.len());
        let state: HashMap<String, VolState> = snap
            .iter()
            .map(|c| (key_of(c.drive), VolState { journal_id: c.journal_id, next_usn: c.next_usn }))
            .collect();
        let dirty = dirty_dirs_since_snapshot(&drives, &state);
        match &dirty {
            Some((dirs, c)) => println!("dirty dirs: {} commits: {}", dirs.len(), c.len()),
            None => println!("dirty: None（不可增量）"),
        }
    }

    /// 实机探针（默认忽略）：需要管理员权限才能读卷。
    /// 运行：cargo test --release -- --ignored --nocapture
    #[test]
    #[ignore]
    fn live_journal_probe() {
        for d in ['C', 'D'] {
            match journal_info(d) {
                Some(i) => println!(
                    "{d}: journal_id={:#x} next={} lowest={}",
                    i.journal_id, i.next_usn, i.lowest_valid
                ),
                None => println!("{d}: 读不到（无管理员权限 / 非 NTFS / 无日志）"),
            }
        }
    }

    // ---------- R3：诊断探测的缓存 + 十六进制 id ----------

    /// `HexId` 必须给出 stable 的 `0x…` 文本；取不到时是 `"0"` 而不是空串/null。
    #[test]
    fn hex_id_renders_like_stats_contract() {
        assert_eq!(HexId::of(0x01dc_bcd3_9692_c909).to_string(), "0x01dcbcd39692c909");
        assert_eq!(HexId::of(0).to_string(), "0x0000000000000000");
        assert_eq!(HexId::NONE.to_string(), "0", "缺读数必须是 \"0\"");
        assert_eq!(HexId::from_opt(None), HexId::NONE);
        assert_eq!(HexId::from_opt(Some(7)).raw(), 7);
        assert!(!HexId::NONE.is_present());
        assert!(HexId::of(7).is_present());
    }

    /// 硬要求：同一 TTL 窗口内**只开一次卷**，之后的调用走缓存。
    ///
    /// 为什么用 'Q'：不假设这台机器有 Q: 盘（有没有都能断言），而且它不与产品代码
    /// 使用的 C:/D: 争用缓存槽，断言不会被并行测试搅乱。
    #[test]
    fn probe_cached_opens_volume_once_per_ttl() {
        let (_, m0) = probe_counters_for('Q');
        let a = probe_cached('Q', 1_000_000, PROBE_TTL_MS);
        let (h1, m1) = probe_counters_for('Q');
        assert_eq!(m1 - m0, 1, "首次调用必须真的探一次");
        assert_eq!(h1, 0, "首次调用不算命中");
        // 同一窗口内连调 1000 次：一次都不许再开卷
        for _ in 0..1000 {
            let b = probe_cached('Q', 1_000_000, PROBE_TTL_MS);
            assert_eq!(a, b, "缓存必须返回同一个结果");
        }
        let (h2, m2) = probe_counters_for('Q');
        assert_eq!(m2, m1, "TTL 窗口内 1000 次调用不得再开卷");
        assert_eq!(h2 - h1, 1000, "这 1000 次必须全部命中缓存");
        // TTL 到期 ⇒ 重新探一次
        let _ = probe_cached('Q', 1_000_000 + PROBE_TTL_MS, PROBE_TTL_MS);
        let (_, m3) = probe_counters_for('Q');
        assert_eq!(m3, m2 + 1, "TTL 到期必须重探（否则读数会永久冻结）");
    }
}
