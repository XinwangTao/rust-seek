//! 并行目录遍历：Windows 上比 `ignore`/walkdir 快数倍。
//!
//! walkdir 每列一个目录要一次 `FindFirstFile`，之后每一条记录再一次 `FindNextFile`，
//! 一次系统调用只带回一条；这里用 `FindFirstFileExW` 配 `FIND_FIRST_EX_LARGE_FETCH`
//! （64KB 缓冲），一次调用批量带回几十条记录，文件名、大小、时间、属性全在返回结构里，
//! 不需要任何额外 stat。
//!
//! 语义对齐原来的 `ignore::WalkBuilder`：不跟随符号链接 / junction，可跳过隐藏项，
//! 回调返回 [`Step::Skip`] 整棵剪掉目录，[`Step::Quit`] 立即结束整次遍历。
//! 非 Windows 平台退回 `ignore`，行为一致、只是慢。

use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;
use std::time::SystemTime;

/// 一条目录项的信息，全部来自目录枚举本身，没有额外系统调用。
pub struct Info {
    pub is_dir: bool,
    pub size: u64,
    pub modified: Option<SystemTime>,
    /// 相对遍历根的层数，根为 0
    pub depth: usize,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Step {
    Continue,
    Skip,
    Quit,
}

pub struct Options {
    /// 是否把隐藏项（Windows 隐藏属性 / 点开头）也报出来
    pub include_hidden: bool,
    pub threads: usize,
    /// 索引维护/后台预热：遍历线程降到后台 QoS + I/O throttle（macOS），
    /// 不抢前台搜索与系统交互。用户主动发起的搜索传 false。
    pub background: bool,
}

/// 遍历若干根目录，返回扫描到的条目数。
/// `cancel` 置位后各线程尽快退出；`visit` 返回 `Quit` 会立即结束整次遍历。
pub fn walk<F>(roots: &[PathBuf], opts: &Options, cancel: &AtomicBool, visit: F) -> u64
where
    F: Fn(&Path, &Info) -> Step + Sync,
{
    walk_limited(roots, opts, None, cancel, visit)
}

/// 同 [`walk`]，但限制枚举深度：`Some(1)` 只报根的直接子项、不递归（`None` = 不限）。
///
/// 盘根变更对账（`index::expand_drive_root_change`）用它只列盘根的**直接子项**：
/// 盘根下建/删一个文件不该递归整盘（那等于一次全盘巡）。
///
/// 深度上限做成独立参数、而不是 [`Options`] 字段：`Options` 的构造点分布在 GUI / MCP /
/// 索引三处，加字段会让「只改索引层」的切片被迫越界改 GUI 与 MCP。
pub fn walk_limited<F>(
    roots: &[PathBuf],
    opts: &Options,
    max_depth: Option<usize>,
    cancel: &AtomicBool,
    visit: F,
) -> u64
where
    F: Fn(&Path, &Info) -> Step + Sync,
{
    imp::walk(roots, opts, max_depth, cancel, visit)
}

// ---------- Windows ----------

#[cfg(windows)]
mod imp {
    use super::*;
    use std::collections::VecDeque;
    use std::ffi::OsString;
    use std::os::windows::ffi::{OsStrExt, OsStringExt};
    use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
    use std::sync::{Condvar, Mutex};
    use windows_sys::Win32::Storage::FileSystem::{
        FindClose, FindExInfoBasic, FindExSearchNameMatch, FindFirstFileExW, FindNextFileW,
        FILE_ATTRIBUTE_DIRECTORY, FILE_ATTRIBUTE_HIDDEN, FILE_ATTRIBUTE_REPARSE_POINT,
        FIND_FIRST_EX_LARGE_FETCH, WIN32_FIND_DATAW,
    };

    const INVALID_HANDLE: isize = -1;

    struct State {
        queue: VecDeque<(PathBuf, usize)>,
        /// 队列中 + 正在枚举的目录数，归零即整次遍历结束
        pending: usize,
    }

    pub fn walk<F>(
        roots: &[PathBuf],
        opts: &Options,
        max_depth: Option<usize>,
        cancel: &AtomicBool,
        visit: F,
    ) -> u64
    where
        F: Fn(&Path, &Info) -> Step + Sync,
    {
        let jobs: VecDeque<(PathBuf, usize)> = roots
            .iter()
            .map(|r| (absolutize(r), 0))
            .collect();
        let state = Mutex::new(State { pending: jobs.len(), queue: jobs });
        let wake = Condvar::new();
        let stop = AtomicBool::new(false);
        let count = AtomicU64::new(0);
        let threads = opts.threads.max(1);

        std::thread::scope(|scope| {
            for _ in 0..threads {
                scope.spawn(|| {
                    // 优先级是**线程级**的：每个遍历线程自己降档。
                    // 后台索引维护 → 最低 CPU + Very Low I/O；用户搜索 → 礼貌档（CPU 次低，
                    // I/O 保持正常），整机不会因为一次整盘搜索而卡住。
                    if opts.background {
                        crate::qos::set_background();
                    } else {
                        crate::qos::set_polite();
                    }
                    loop {
                    // 取下一个目录；队列空且无人还在枚举，说明整次遍历结束
                    let (dir, depth) = {
                        let mut st = state.lock().unwrap();
                        loop {
                            if stop.load(Ordering::Relaxed) || cancel.load(Ordering::Relaxed) {
                                stop.store(true, Ordering::Relaxed);
                                wake.notify_all();
                                return;
                            }
                            if let Some(job) = st.queue.pop_front() {
                                break job;
                            }
                            if st.pending == 0 {
                                wake.notify_all();
                                return;
                            }
                            st = wake.wait(st).unwrap();
                        }
                    };

                    let mut path = PathBuf::with_capacity(320);
                    let mut pattern: Vec<u16> = Vec::with_capacity(340);
                    let mut children: Vec<(PathBuf, usize)> = Vec::new();
                    enumerate(
                        &dir,
                        depth,
                        opts,
                        max_depth,
                        &mut path,
                        &mut pattern,
                        &mut children,
                        &count,
                        &stop,
                        &cancel,
                        &visit,
                    );

                    // 后台扫盘按目标速率给磁盘留出空档（前台搜索限速无意义）
                    if opts.background {
                        crate::qos::pace(1);
                    }

                    let mut st = state.lock().unwrap();
                    st.pending += children.len();
                    st.queue.extend(children.drain(..));
                    st.pending -= 1;
                    wake.notify_one();
                    }
                });
            }
        });

        count.load(Ordering::Relaxed)
    }

    /// 列一个目录，逐条回调；子目录塞进 `children` 交给队列。
    #[allow(clippy::too_many_arguments)]
    fn enumerate<F>(
        dir: &Path,
        depth: usize,
        opts: &Options,
        max_depth: Option<usize>,
        path: &mut PathBuf,
        pattern: &mut Vec<u16>,
        children: &mut Vec<(PathBuf, usize)>,
        count: &AtomicU64,
        stop: &AtomicBool,
        cancel: &AtomicBool,
        visit: &F,
    ) where
        F: Fn(&Path, &Info) -> Step,
    {
        build_pattern(dir, pattern);

        let mut data: WIN32_FIND_DATAW = unsafe { std::mem::zeroed() };
        let handle = unsafe {
            FindFirstFileExW(
                pattern.as_ptr(),
                FindExInfoBasic,
                &mut data as *mut WIN32_FIND_DATAW as *mut _,
                FindExSearchNameMatch,
                std::ptr::null(),
                FIND_FIRST_EX_LARGE_FETCH,
            )
        };
        if handle as isize == INVALID_HANDLE {
            return; // 无权限 / 目录不存在 / 空目录
        }

        // 路径前缀只拼一次，后面逐条 push 名字再 pop 回来
        path.clear();
        path.push(dir);

        loop {
            let name = first_nul(&data.cFileName);
            let dot = b'.' as u16;
            let is_dot = name.len() == 1 && name[0] == dot
                || name.len() == 2 && name[0] == dot && name[1] == dot;
            if !is_dot {
                let attrs = data.dwFileAttributes;
                let is_dir = attrs & FILE_ATTRIBUTE_DIRECTORY != 0;
                // 只认 Windows 的隐藏属性。点开头是 Unix 习惯，在 Windows 上
                // .env / .github / .vscode 这类名字并没有隐藏属性，按点号当隐藏
                // 会让它们永远搜不到（假阴性）。
                let hidden = attrs & FILE_ATTRIBUTE_HIDDEN != 0;
                if opts.include_hidden || !hidden {
                    let os_name = OsString::from_wide(name);
                    path.push(&os_name);
                    let info = Info {
                        is_dir,
                        size: ((data.nFileSizeHigh as u64) << 32) | data.nFileSizeLow as u64,
                        modified: filetime(data.ftLastWriteTime.dwHighDateTime, data.ftLastWriteTime.dwLowDateTime),
                        depth: depth + 1,
                    };
                    count.fetch_add(1, Ordering::Relaxed);
                    let step = visit(path, &info);
                    // 深度上限：达到上限的目录只报出来、不再入队（max_depth=Some(1)
                    // 就是「只列根的直接子项」，盘根对账靠它避开递归整盘）。
                    let recurse = is_dir
                        && attrs & FILE_ATTRIBUTE_REPARSE_POINT == 0
                        && step == Step::Continue
                        && max_depth.map_or(true, |m| depth + 1 < m);
                    if recurse {
                        children.push((path.clone(), depth + 1));
                    }
                    path.pop();
                    if step == Step::Quit {
                        stop.store(true, Ordering::Relaxed);
                        break;
                    }
                }
            }

            if stop.load(Ordering::Relaxed) || cancel.load(Ordering::Relaxed) {
                break;
            }
            if unsafe { FindNextFileW(handle, &mut data) } == 0 {
                break;
            }
        }

        unsafe { FindClose(handle) };
    }

    /// 相对路径按当前工作目录补全，并消掉 `.` / `..`。
    /// `\\?\` 前缀下 Win32 不做路径归一化，`\\?\C:\a\..\b` 会直接失败，所以必须自己处理。
    fn absolutize(p: &Path) -> PathBuf {
        let joined = if p.is_absolute() {
            p.to_path_buf()
        } else {
            match std::env::current_dir() {
                Ok(c) => c.join(p),
                Err(_) => return p.to_path_buf(),
            }
        };
        let text = joined.to_string_lossy().replace('\\', "/");
        let unc = text.starts_with("//");
        let mut stack: Vec<&str> = Vec::new();
        for part in text.split('/') {
            match part {
                "" | "." => {}
                // 栈底可能是盘符（"C:"）或 UNC 的 server/share，别 pop 掉
                ".." => {
                    if stack.len() > if unc { 2 } else { 1 } {
                        stack.pop();
                    }
                }
                other => stack.push(other),
            }
        }
        let mut out = String::new();
        if unc {
            out.push_str("//");
        }
        out.push_str(&stack.join("/"));
        // 盘符根必须留尾部分隔符：`PathBuf::push` 对 "C:" 这种裸盘符不补分隔符，
        // 拼出来会变成 "C:Users"（盘符相对路径），`\\?\` 下直接失效
        if out.len() == 2 && out.ends_with(':') {
            out.push('/');
        }
        PathBuf::from(out)
    }

    /// `C:/a/b` → `\\?\C:\a\b\*`，UNC 走 `\\?\UNC\...`，避开 MAX_PATH。
    fn build_pattern(dir: &Path, out: &mut Vec<u16>) {
        let bs = b'\\' as u16;
        out.clear();
        out.extend_from_slice(&[bs, bs, b'?' as u16, bs]);

        let raw: Vec<u16> = dir
            .as_os_str()
            .encode_wide()
            .map(|c| if c == b'/' as u16 { bs } else { c })
            .collect();
        if raw.starts_with(&[bs, bs]) {
            out.extend_from_slice(&[b'U' as u16, b'N' as u16, b'C' as u16, bs]);
            out.extend_from_slice(&raw[2..]);
        } else {
            out.extend_from_slice(&raw);
        }
        if out.last() != Some(&bs) {
            out.push(bs);
        }
        out.push(b'*' as u16);
        out.push(0);
    }

    fn first_nul(units: &[u16]) -> &[u16] {
        let end = units.iter().position(|&c| c == 0).unwrap_or(units.len());
        &units[..end]
    }

    /// FILETIME（1601 起的 100ns）→ SystemTime
    fn filetime(high: u32, low: u32) -> Option<SystemTime> {
        const EPOCH_DIFF_SECS: u64 = 11_644_473_600;
        let ticks = ((high as u64) << 32) | low as u64;
        if ticks == 0 {
            return None;
        }
        let secs = ticks / 10_000_000;
        if secs < EPOCH_DIFF_SECS {
            return None;
        }
        let nanos = ((ticks % 10_000_000) * 100) as u32;
        Some(std::time::UNIX_EPOCH + std::time::Duration::new(secs - EPOCH_DIFF_SECS, nanos))
    }
}

// ---------- 其他平台：退回 ignore ----------

#[cfg(not(windows))]
mod imp {
    use super::*;
    use ignore::{WalkBuilder, WalkState};
    use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
    use std::sync::Arc;

    pub fn walk<F>(
        roots: &[PathBuf],
        opts: &Options,
        max_depth: Option<usize>,
        cancel: &AtomicBool,
        visit: F,
    ) -> u64
    where
        F: Fn(&Path, &Info) -> Step + Sync,
    {
        let mut builder = WalkBuilder::new(&roots[0]);
        for r in &roots[1..] {
            builder.add(r);
        }
        builder
            .hidden(!opts.include_hidden)
            .git_ignore(false)
            .ignore(false)
            .follow_links(false)
            .threads(opts.threads)
            .max_depth(max_depth);

        let count = Arc::new(AtomicU64::new(0));
        let stop = Arc::new(AtomicBool::new(false));
        let visit = Arc::new(visit);
        let background = opts.background;
        builder.build_parallel().run(|| {
            let count = count.clone();
            let stop = stop.clone();
            let visit = visit.clone();
            Box::new(move |entry| {
                // 后台索引维护：让 OS 把本线程的 CPU/I-O 压到最低档（仅 macOS 生效；
                // 线程本地标记保证每个遍历线程只调一次）。
                if background {
                    crate::qos::set_background();
                }
                if stop.load(Ordering::Relaxed) || cancel.load(Ordering::Relaxed) {
                    return WalkState::Quit;
                }
                let Ok(entry) = entry else { return WalkState::Continue };
                let meta = entry.metadata().ok();
                let info = Info {
                    is_dir: entry.file_type().map_or(false, |t| t.is_dir()),
                    size: meta.as_ref().map(|m| m.len()).unwrap_or(0),
                    modified: meta.and_then(|m| m.modified().ok()),
                    depth: entry.depth(),
                };
                count.fetch_add(1, Ordering::Relaxed);
                match visit(entry.path(), &info) {
                    Step::Continue => WalkState::Continue,
                    Step::Skip => WalkState::Skip,
                    Step::Quit => {
                        stop.store(true, Ordering::Relaxed);
                        WalkState::Quit
                    }
                }
            })
        });
        count.load(Ordering::Relaxed)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::Ordering;

    /// 走一遍真实目录，确认后台档（每线程降 QoS + 限速）不会把遍历卡住。
    #[test]
    fn background_walk_visits_entries() {
        let root = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("src");
        let cancel = AtomicBool::new(false);
        let opts = Options {
            include_hidden: true,
            threads: 4,
            background: true,
        };
        let n = walk(&[root], &opts, &cancel, |_, _| Step::Continue);
        assert!(n > 0, "后台遍历一个文件都没看到");
    }

    /// 前台遍历（礼貌档）同样要能正常结束。
    #[test]
    fn foreground_walk_visits_entries() {
        let root = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("src");
        let cancel = AtomicBool::new(false);
        let opts = Options {
            include_hidden: true,
            threads: 2,
            background: false,
        };
        let n = walk(&[root], &opts, &cancel, |_, _| Step::Continue);
        assert!(n > 0);
    }

    /// 深度上限：`walk_limited(Some(1))` 只回调根的直接子项（depth 恒为 1），不递归。
    /// 盘根变更对账（T1.3）就靠这条语义：只列盘根的直接子项，绝不整盘递归。
    #[test]
    fn walk_limited_stops_at_given_depth() {
        let root = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("src");
        let cancel = AtomicBool::new(false);
        let opts = Options {
            include_hidden: true,
            threads: 2,
            background: false,
        };
        // visit 是 Fn + Sync（多线程共用一个闭包）：计数用原子量。
        let seen = std::sync::atomic::AtomicUsize::new(0);
        let max_depth_seen = std::sync::atomic::AtomicUsize::new(0);
        let n = walk_limited(&[root.clone()], &opts, Some(1), &cancel, |_, info| {
            seen.fetch_add(1, Ordering::Relaxed);
            max_depth_seen.fetch_max(info.depth, Ordering::Relaxed);
            Step::Continue
        });
        assert!(n > 0, "根的直接子项一个都没看到");
        assert_eq!(n as usize, seen.load(Ordering::Relaxed));
        assert_eq!(max_depth_seen.load(Ordering::Relaxed), 1, "max_depth=Some(1) 只能报 depth=1");
        // 对照：不限深度时必须能看到更深层（src/bin 下的条目）
        let deep = std::sync::atomic::AtomicUsize::new(0);
        walk(&[root], &opts, &cancel, |_, info| {
            if info.depth > 1 {
                deep.fetch_add(1, Ordering::Relaxed);
            }
            Step::Continue
        });
        assert!(deep.load(Ordering::Relaxed) > 0, "不限深度时应该能看到深于 1 层的条目");
    }

    /// 实机标定：C 盘整盘遍历在「后台档」下仍能在可接受时间内走完。
    /// 默认忽略（耗时长、需要真实磁盘），`cargo test -- --ignored walk_bench` 手动跑。
    #[cfg(windows)]
    #[test]
    #[ignore]
    fn walk_bench() {
        use std::time::Instant;
        let threads: usize = std::env::var("BENCH_THREADS")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(4);
        let cancel = AtomicBool::new(false);
        let opts = Options {
            include_hidden: false,
            threads,
            background: true,
        };
        let root = std::env::var("BENCH_ROOT").unwrap_or_else(|_| "C:/".to_string());
        let cap: u64 = std::env::var("BENCH_CAP")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(u64::MAX);
        let seen = std::sync::atomic::AtomicU64::new(0);
        let t = Instant::now();
        let n = walk(&[PathBuf::from(&root)], &opts, &cancel, |_, _| {
            let k = seen.fetch_add(1, Ordering::Relaxed) + 1;
            if k % 1_000_000 == 0 {
                eprintln!("  ...{k} entries in {:?}", t.elapsed());
            }
            if k >= cap {
                Step::Quit
            } else {
                Step::Continue
            }
        });
        eprintln!(
            "walk {root} threads={threads} entries={n} elapsed={:?}",
            t.elapsed()
        );
        assert!(n > 0);
    }
}
