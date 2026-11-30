//! 跨进程「重型 I/O 租约」。
//!
//! 背景（2026-11-25）：GUI 与每个 `--mcp` 进程都可能自认写者。以前只靠
//! `gui-alive` 心跳判活：GUI 被杀 / 维护线程卡住 60s 后，N 个只读进程会同时
//! 转成写者 —— 每个都全盘扫一遍、各写一份 ~400MB 缓存，内存和磁盘一起打满，
//! 整机卡死。心跳法还有个固有缺陷：进程崩溃后要等「过期」才敢接管。
//!
//! 这里换成一个**独占打开的锁文件**：持有者进程活着就持有句柄，进程退出 /
//! 崩溃由内核立即释放，没有过期窗口，也不需要续租。Windows 用
//! `share_mode(0)`（第二次打开直接 ERROR_SHARING_VIOLATION），macOS 用
//! `flock(LOCK_EX|LOCK_NB)`，语义相同。
//!
//! 语义是**进程内可重入**的：同一进程的第二个线程来拿同一把租约时返回
//! [`Acquire::AlreadyMine`] 而不是 `Busy`，避免自己把自己挡住。
//!
//! 用法：
//! ```ignore
//! let _lease = match crate::lease::try_acquire(crate::lease::HEAVY) {
//!     crate::lease::Acquire::Busy => return false, // 别的进程正在干重活，本次跳过
//!     crate::lease::Acquire::Mine(l) => Some(l),   // 拿到，drop 时释放
//!     crate::lease::Acquire::AlreadyMine => None,  // 本进程已持有
//! };
//! ```

use std::fs::{File, OpenOptions};
use std::path::{Path, PathBuf};
use std::sync::Mutex;

/// 全盘 stat 巡 / 全量建库：整机同一时刻只允许一个进程做。
pub const HEAVY: &str = "heavy-io";
/// 整份索引缓存落盘：避免多进程同时重写 400MB+ 缓存（临时峰值翻倍、还会互相覆盖）。
pub const PUBLISH: &str = "publish";

#[derive(Debug)]
pub enum Acquire {
    /// 本进程刚拿到租约；`drop` 时释放。
    Mine(Lease),
    /// 本进程已经持有（另一个线程拿着），无需重复打开。
    AlreadyMine,
    /// 别的进程持有，重型 I/O 应当跳过。
    Busy,
}

#[derive(Debug)]
pub struct Lease {
    name: &'static str,
    _file: File,
}

impl Lease {
    /// 诊断用：租约名。
    #[allow(dead_code)]
    pub fn name(&self) -> &'static str {
        self.name
    }
}

impl Drop for Lease {
    fn drop(&mut self) {
        if let Ok(mut held) = SELF_HELD.lock() {
            if let Some(pos) = held.iter().position(|n| *n == self.name) {
                held.swap_remove(pos);
            }
        }
    }
}

/// 本进程当前持有的租约名。`Mutex<Vec<_>>` 是为了 const 初始化（不引入 once_cell）。
static SELF_HELD: Mutex<Vec<&'static str>> = Mutex::new(Vec::new());

fn held_by_self(name: &str) -> bool {
    SELF_HELD
        .lock()
        .map(|h| h.iter().any(|n| *n == name))
        .unwrap_or(false)
}

/// 租约文件目录：与索引缓存同目录（`%LOCALAPPDATA%\rust-seek` / `~/Library/Caches/rust-seek`）。
fn lease_dir() -> Option<PathBuf> {
    let base = std::env::var_os("LOCALAPPDATA")
        .map(PathBuf::from)
        .or_else(dirs::cache_dir)
        .unwrap_or_else(std::env::temp_dir);
    Some(base.join("rust-seek"))
}

/// 是否是「别人已经占着」的打开失败（而不是目录不可写之类的真错误）。
fn is_contention(e: &std::io::Error) -> bool {
    if e.kind() == std::io::ErrorKind::WouldBlock {
        return true;
    }
    #[cfg(windows)]
    {
        // 32 = ERROR_SHARING_VIOLATION，33 = ERROR_LOCK_VIOLATION
        matches!(e.raw_os_error(), Some(32) | Some(33))
    }
    #[cfg(not(windows))]
    {
        false
    }
}

#[cfg(windows)]
fn open_exclusive(path: &Path) -> std::io::Result<File> {
    use std::os::windows::fs::OpenOptionsExt;
    // share_mode(0)：不给任何人（包括本进程的其他句柄）共享打开的机会，
    // 第二个进程 open 直接拿到 ERROR_SHARING_VIOLATION。
    OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .share_mode(0)
        .open(path)
}

#[cfg(target_os = "macos")]
fn open_exclusive(path: &Path) -> std::io::Result<File> {
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .open(path)?;
    use std::os::unix::io::AsRawFd;
    let rc = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
    if rc != 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(file)
}

#[cfg(not(any(windows, target_os = "macos")))]
fn open_exclusive(path: &Path) -> std::io::Result<File> {
    OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .open(path)
}

/// 尝试拿租约。抢不到返回 [`Acquire::Busy`]；锁文件都建不出来时**放行**
/// （返回 `AlreadyMine`）——宁可少一层保护，也不能让功能因为一个目录不可写而卡死。
pub fn try_acquire(name: &'static str) -> Acquire {
    if held_by_self(name) {
        return Acquire::AlreadyMine;
    }
    let Some(dir) = lease_dir() else {
        return Acquire::AlreadyMine;
    };
    let _ = std::fs::create_dir_all(&dir);
    let path = dir.join(format!("{name}.lease"));
    match open_exclusive(&path) {
        Ok(file) => {
            // 写入持有者 pid 只为排障（句柄才是真凭据）。失败不影响租约语义。
            let _ = std::io::Write::write_all(&mut &file, std::process::id().to_string().as_bytes());
            if let Ok(mut held) = SELF_HELD.lock() {
                held.push(name);
            }
            Acquire::Mine(Lease { name, _file: file })
        }
        Err(e) if is_contention(&e) => Acquire::Busy,
        Err(e) => {
            if std::env::var_os("RUST_SEEK_DEBUG").is_some() {
                eprintln!("[debug] lease {name}: 打开锁文件失败，放行: {e}");
            }
            Acquire::AlreadyMine
        }
    }
}

/// 诊断用：本进程当前持有的租约清单。
#[allow(dead_code)]
pub fn held_names() -> Vec<&'static str> {
    SELF_HELD.lock().map(|h| h.clone()).unwrap_or_default()
}

/// 测试专用：串行化「会改写进程环境变量」的用例。
///
/// `LOCALAPPDATA` 是进程全局的：`index::tests` 里两条发布用例会临时把它指到隔离目录，
/// 而 lease 测试要先建 holder 再 `try_acquire`。两者并发时 `lease_dir()` 可能在这两次
/// 读取之间落到不同目录（env 已改写 / 已恢复），于是 Busy 变成 Mine——这是**既有测试竞态**，
/// 与生产语义无关（生产 env 不变）。这里用一把测试锁把两边串起来，零生产改动。
#[cfg(test)]
pub(crate) static ENV_TEST_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

#[cfg(test)]
mod tests {
    use super::*;

    /// 拿测试 env 锁：poison 也要能继续（测试失败不该让后面全被传染）。
    fn env_guard() -> std::sync::MutexGuard<'static, ()> {
        ENV_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// 测试用完删掉锁文件，别把垃圾留在用户的 %LOCALAPPDATA%\rust-seek 里。
    fn cleanup(name: &'static str) {
        if let Some(dir) = lease_dir() {
            let _ = std::fs::remove_file(dir.join(format!("{name}.lease")));
        }
    }

    /// 拿到 → 释放 → 能再次拿到（句柄语义，不靠时间戳）。
    #[test]
    fn acquire_then_release_then_reacquire() {
        let _env = env_guard();
        let name: &'static str = "test-lease-release";
        match try_acquire(name) {
            Acquire::Mine(lease) => drop(lease),
            other => panic!("首次应拿到租约，实际 {other:?}"),
        }
        match try_acquire(name) {
            Acquire::Mine(lease) => {
                assert_eq!(lease.name(), name);
                drop(lease);
            }
            other => panic!("释放后应能再拿到，实际 {other:?}"),
        }
        cleanup(name);
    }

    /// 同一进程内可重入：第二次是 AlreadyMine，不能把自己挡住。
    #[test]
    fn reentrant_in_process() {
        let _env = env_guard();
        let name: &'static str = "test-lease-reentrant";
        let held = match try_acquire(name) {
            Acquire::Mine(l) => l,
            other => panic!("首次应拿到租约，实际 {other:?}"),
        };
        assert!(matches!(try_acquire(name), Acquire::AlreadyMine));
        assert!(held_names().contains(&name));
        drop(held);
        cleanup(name);
    }

    /// 进程内租约表在 drop 后必须清干净（否则后续重型 I/O 永远「AlreadyMine」）。
    #[test]
    fn registry_is_cleaned_on_drop() {
        let _env = env_guard();
        let name: &'static str = "test-lease-registry";
        {
            let _held = match try_acquire(name) {
                Acquire::Mine(l) => l,
                other => panic!("首次应拿到租约，实际 {other:?}"),
            };
            assert!(held_names().contains(&name));
        }
        assert!(!held_names().contains(&name));
        cleanup(name);
    }

    /// 别人占着锁文件时必须返回 Busy（跨进程互斥的核心分支）。
    /// Windows 的 `share_mode(0)` 连同进程的第二个句柄也会挡住，所以这里不需要
    /// 真起第二个进程就能确定性地覆盖 `is_contention` 分支。
    #[cfg(windows)]
    #[test]
    fn busy_when_another_handle_holds_the_file() {
        let _env = env_guard();
        use std::os::windows::fs::OpenOptionsExt;
        let name: &'static str = "test-lease-busy";
        let Some(dir) = lease_dir() else { return };
        let _ = std::fs::create_dir_all(&dir);
        let path = dir.join(format!("{name}.lease"));
        let holder = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .share_mode(0)
            .open(&path)
            .expect("测试需要能建锁文件");
        assert!(
            matches!(try_acquire(name), Acquire::Busy),
            "锁文件被独占时应返回 Busy"
        );
        drop(holder);
        match try_acquire(name) {
            Acquire::Mine(l) => drop(l),
            other => panic!("释放后应能拿到，实际 {other:?}"),
        }
        cleanup(name);
    }
}
