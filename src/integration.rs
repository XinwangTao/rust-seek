//! 系统集成：全局热键、托盘常驻、开机自启、任务栏搜索框开关、底部停靠定位、单实例保活。
//!
//! Windows 不允许第三方替换任务栏搜索框本身，这里采用与 Everything / uTools
//! 相同的方案：热键呼出停靠在任务栏上方的搜索窗 + 可选隐藏原生搜索框（记录原值可恢复）。
//!
//! 关键约束：winit 在窗口隐藏后不再派发重绘，egui 事件轮询会停摆。
//! 因此热键/托盘/跨实例唤出都直接用 Win32 显示窗口；窗口可见后 egui 帧自动恢复，
//! 再由 App 消费 `Bridge::pending_show` 做清屏与聚焦。

use std::sync::atomic::{AtomicBool, AtomicIsize, Ordering};
use std::sync::Arc;
use std::thread;
use winreg::enums::{HKEY_CURRENT_USER, KEY_QUERY_VALUE, KEY_SET_VALUE};
use winreg::RegKey;

/// 呼出模式（底栏停靠）下的窗口尺寸
pub const LAUNCHER_W: f32 = 720.0;
pub const LAUNCHER_H: f32 = 560.0;

/// App 与事件处理器（热键/托盘/唤出线程）之间共享的极小状态。
/// 处理器直接用 Win32 切换窗口可见性，仅在可见后由 App 帧消费 pending_show。
pub struct Bridge {
    /// 主窗口 HWND（App 首帧发现后写入；0 = 尚未就绪）
    pub hwnd: AtomicIsize,
    /// 是否为系统式面板模式（无边框 + 工具窗口），跟随设置
    pub panel: AtomicBool,
    /// 外部（热键/托盘/唤出）刚把窗口显示出来，App 需清空查询并聚焦输入框
    pub pending_show: AtomicBool,
    /// 剪切板热键/托盘刚请求打开「剪切板」面板（App 帧内消费并切换模式）
    pub clip_pending: AtomicBool,
    /// 暂停记录剪切板（托盘与面板共用；监听线程按此跳过入库）
    pub clip_paused: Arc<AtomicBool>,
    /// 托盘菜单刚改过「开机自启」：置位后由 GUI 下一次可见帧重新探测实际机制
    /// （托盘处理器不持有 App；GUI 不靠托盘勾选状态推断，避免显示与真实机制不一致）
    pub autostart_dirty: AtomicBool,
}

impl Bridge {
    pub fn new(clip_paused: Arc<AtomicBool>) -> Self {
        Self {
            hwnd: AtomicIsize::new(0),
            panel: AtomicBool::new(true),
            pending_show: AtomicBool::new(false),
            clip_pending: AtomicBool::new(false),
            clip_paused,
            autostart_dirty: AtomicBool::new(false),
        }
    }

    /// 呼出：先套用面板形态再显示，保证第一帧就是 Shell 形态。
    /// 返回呼出后的可见状态（窗口未就绪时返回 false）。
    pub fn show_panel(&self) -> bool {
        let hwnd = self.hwnd.load(Ordering::Relaxed);
        if hwnd == 0 {
            return false;
        }
        ensure_panel_style(hwnd, self.panel.load(Ordering::Relaxed));
        win_show_launcher(hwnd);
        self.pending_show.store(true, Ordering::Relaxed);
        true
    }

    /// 切换显示/隐藏（热键、托盘左键、托盘菜单）。
    pub fn toggle(&self) -> bool {
        let hwnd = self.hwnd.load(Ordering::Relaxed);
        if hwnd == 0 {
            return false;
        }
        if win_is_visible(hwnd) {
            win_hide(hwnd);
            false
        } else {
            self.show_panel()
        }
    }
}

// ---------- Windows 原生声明（免额外依赖） ----------

#[repr(C)]
struct RECT {
    left: i32,
    top: i32,
    right: i32,
    bottom: i32,
}

extern "system" {
    fn SystemParametersInfoW(action: u32, param: u32, pvparam: *mut core::ffi::c_void, winini: u32) -> i32;
    fn CreateMutexW(attr: *mut core::ffi::c_void, owner: i32, name: *const u16) -> *mut core::ffi::c_void;
    fn CloseHandle(h: *mut core::ffi::c_void) -> i32;
    fn CreateEventW(attr: *mut core::ffi::c_void, manual: i32, initial: i32, name: *const u16) -> *mut core::ffi::c_void;
    fn OpenEventW(access: u32, inherit: i32, name: *const u16) -> *mut core::ffi::c_void;
    fn SetEvent(h: *mut core::ffi::c_void) -> i32;
    fn WaitForSingleObject(h: *mut core::ffi::c_void, ms: u32) -> u32;
    fn GetLastError() -> u32;
    fn ShowWindow(hwnd: isize, cmd: i32) -> i32;
    fn IsIconic(hwnd: isize) -> i32;
    fn IsWindowVisible(hwnd: isize) -> i32;
    fn SetWindowPos(hwnd: isize, after: isize, x: i32, y: i32, cx: i32, cy: i32, flags: u32) -> i32;
    fn SetForegroundWindow(hwnd: isize) -> i32;
    fn GetForegroundWindow() -> isize;
    fn SetFocus(hwnd: isize) -> isize;
    fn BringWindowToTop(hwnd: isize) -> i32;
    fn AttachThreadInput(id_attach: u32, id_attach_to: u32, attach: i32) -> i32;
    fn GetCurrentThreadId() -> u32;
    fn keybd_event(vk: u8, scan: u8, flags: u32, extra: usize);
    fn EnumWindows(cb: Option<extern "system" fn(isize, isize) -> i32>, lparam: isize) -> i32;
    fn GetWindowThreadProcessId(hwnd: isize, pid: *mut u32) -> u32;
    fn GetWindowTextW(hwnd: isize, buf: *mut u16, max: i32) -> i32;
    fn GetSystemMetrics(index: i32) -> i32;
    fn GetWindowLongW(hwnd: isize, index: i32) -> i32;
    fn SetWindowLongW(hwnd: isize, index: i32, value: i32) -> i32;
    fn GetLogicalDrives() -> u32;
    fn GetDriveTypeW(root: *const u16) -> u32;
}

const SPI_GETWORKAREA: u32 = 0x0048;
const ERROR_ALREADY_EXISTS: u32 = 183;
const EVENT_MODIFY_STATE: u32 = 0x0002;
const INFINITE: u32 = 0xFFFF_FFFF;
const CREATE_NO_WINDOW: u32 = 0x0800_0000;
const SW_HIDE: i32 = 0;
const SW_RESTORE: i32 = 9;
const SWP_NOSIZE: u32 = 0x0001;
const SWP_NOMOVE: u32 = 0x0002;
const SWP_NOZORDER: u32 = 0x0004;
const SWP_FRAMECHANGED: u32 = 0x0020;
const SWP_SHOWWINDOW: u32 = 0x0040;
const HWND_TOPMOST: isize = -1;
const HWND_NOTOPMOST: isize = -2;
const KEYEVENTF_KEYUP: u32 = 0x0002;
const VK_MENU: u8 = 0x12;

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

// ---------- 窗口显示 / 隐藏（可从任意线程调用） ----------

/// 主显示器工作区（扣除任务栏）内、底边居中的窗口左上角坐标。
/// 优先 SPI_GETWORKAREA；受限环境（服务会话等）下降级为全屏减去任务栏估高。
pub fn bottom_center_position(width: f32, height: f32) -> Option<(f32, f32)> {
    let mut rc = RECT { left: 0, top: 0, right: 0, bottom: 0 };
    let ok = unsafe { SystemParametersInfoW(SPI_GETWORKAREA, 0, &mut rc as *mut RECT as *mut _, 0) };
    let (area_w, area_h) = if ok != 0 && rc.right > rc.left && rc.bottom > rc.top {
        ((rc.right - rc.left) as f32, (rc.bottom - rc.top) as f32)
    } else {
        // SPI 失败（如服务会话）：SM_CXSCREEN/SM_CYSCREEN，预留任务栏估高 48px
        let (cx, cy) = unsafe { (GetSystemMetrics(0), GetSystemMetrics(1)) };
        if cx <= 0 || cy <= 0 {
            return None;
        }
        ((cx as f32).max(width), ((cy - 48) as f32).max(height))
    };
    let x = area_w / 2.0 - width / 2.0;
    let y = area_h - height;
    Some((x.max(0.0), y.max(0.0)))
}

pub fn win_is_visible(hwnd: isize) -> bool {
    unsafe { IsWindowVisible(hwnd) != 0 }
}

/// 当前前台窗口 HWND（失焦判定用：比 winit 的 focused 事件在 Win32 直呼出路径下更可靠）。
pub fn foreground_window() -> isize {
    unsafe { GetForegroundWindow() }
}

/// 以底栏停靠姿态显示主窗口并抢焦点。
///
/// Windows 前台锁（foreground lock）会拦下后台进程的 `SetForegroundWindow`，导致热键唤出时
/// 窗口只闪烁任务栏、不浮到前台。这里用业界标准组合拳：恢复+置顶+显示 → AttachThreadInput
/// 借用前台线程输入状态 → 抢前台 → 取消置顶；若仍被前台锁拒绝，再用 Alt 键兜底换取前台权限。
/// 注意不能带 SWP_NOZORDER，否则 HWND_TOPMOST 会被忽略。
pub fn win_show_launcher(hwnd: isize) {
    let pos = bottom_center_position(LAUNCHER_W, LAUNCHER_H);
    let (x, y) = pos.map(|(x, y)| (x as i32, y as i32)).unwrap_or((0, 0));
    unsafe {
        // 1) 若最小化先恢复，再置顶 + 显示 + 定位到停靠位
        if IsIconic(hwnd) != 0 {
            ShowWindow(hwnd, SW_RESTORE);
        }
        SetWindowPos(
            hwnd,
            HWND_TOPMOST,
            x,
            y,
            LAUNCHER_W as i32,
            LAUNCHER_H as i32,
            SWP_SHOWWINDOW,
        );

        // 2) 把本线程输入队列并入前台线程，绕过前台锁的“最后输入”判定
        let fg = GetForegroundWindow();
        let fg_thread = if fg != 0 {
            GetWindowThreadProcessId(fg, std::ptr::null_mut())
        } else {
            0
        };
        let this_thread = GetCurrentThreadId();
        let attached = fg_thread != 0
            && fg_thread != this_thread
            && AttachThreadInput(this_thread, fg_thread, 1) != 0;

        // 3) 抢前台并聚焦
        let fg_ok = SetForegroundWindow(hwnd);
        BringWindowToTop(hwnd);
        SetFocus(hwnd);

        // 4) 前台锁拒绝时用 Alt 键兜底：模拟一次真实键盘输入换取前台权限
        if fg_ok == 0 {
            keybd_event(VK_MENU, 0, 0, 0);
            keybd_event(VK_MENU, 0, KEYEVENTF_KEYUP, 0);
            SetForegroundWindow(hwnd);
            SetFocus(hwnd);
        }

        if attached {
            AttachThreadInput(this_thread, fg_thread, 0);
        }

        // 5) 取消置顶，避免面板常驻最上层
        SetWindowPos(hwnd, HWND_NOTOPMOST, 0, 0, 0, 0, SWP_NOMOVE | SWP_NOSIZE);
    }
}

pub fn win_hide(hwnd: isize) {
    unsafe { ShowWindow(hwnd, SW_HIDE); }
}

/// 设置/清除 WS_EX_TOOLWINDOW：工具窗口不出现在任务栏和 Alt+Tab，
/// 让呼出的搜索面板表现为 Shell 的一部分而非一个应用。
pub fn win_set_tool_window(hwnd: isize, on: bool) {
    const GWL_EXSTYLE: i32 = -20;
    const WS_EX_TOOLWINDOW: i32 = 0x0080;
    unsafe {
        let style = GetWindowLongW(hwnd, GWL_EXSTYLE);
        let next = if on { style | WS_EX_TOOLWINDOW } else { style & !WS_EX_TOOLWINDOW };
        if next != style {
            SetWindowLongW(hwnd, GWL_EXSTYLE, next);
        }
    }
}

/// 直接改 Win32 样式去除/恢复标题栏。
/// 不走 winit 的 set_decorations：实测其在部分环境下不生效（样式被保留）。
pub fn win_set_frameless(hwnd: isize, frameless: bool) {
    const GWL_STYLE: i32 = -16;
    const WS_CAPTION: i32 = 0x00C0_0000;
    const WS_THICKFRAME: i32 = 0x0004_0000;
    unsafe {
        let style = GetWindowLongW(hwnd, GWL_STYLE);
        let next = if frameless {
            style & !(WS_CAPTION | WS_THICKFRAME)
        } else {
            style | WS_CAPTION | WS_THICKFRAME
        };
        if next != style {
            SetWindowLongW(hwnd, GWL_STYLE, next);
            // 通知系统非客户区已变化，立即重绘边框
            SetWindowPos(hwnd, 0, 0, 0, 0, 0, SWP_NOMOVE | SWP_NOSIZE | SWP_NOZORDER | SWP_FRAMECHANGED);
        }
    }
}

/// 停靠模式的外观是否已就位（无边框 + 工具窗口），不符则自动修复。
/// winit/系统可能在某些时机重设样式，低频校正保证面板始终是“Shell 形态”。
pub fn ensure_panel_style(hwnd: isize, panel_mode: bool) {
    win_set_frameless(hwnd, panel_mode);
    win_set_tool_window(hwnd, panel_mode);
}

/// 按进程 + 标题找到主窗口 HWND（App 首帧调用一次）。
pub fn find_main_hwnd() -> isize {
    static RESULT: AtomicIsize = AtomicIsize::new(0);
    extern "system" fn cb(hwnd: isize, _l: isize) -> i32 {
        let mut pid = 0u32;
        unsafe { GetWindowThreadProcessId(hwnd, &mut pid) };
        if pid == std::process::id() {
            let mut buf = [0u16; 64];
            let n = unsafe { GetWindowTextW(hwnd, buf.as_mut_ptr(), 64) };
            let title = String::from_utf16_lossy(&buf[..n.max(0) as usize]);
            if title == "Rust Seek" {
                RESULT.store(hwnd, Ordering::Relaxed);
                return 0;
            }
        }
        1
    }
    RESULT.store(0, Ordering::Relaxed);
    unsafe { EnumWindows(Some(cb), 0) };
    RESULT.load(Ordering::Relaxed)
}

// ---------- 磁盘枚举 ----------

/// 可搜索的本地磁盘，如 ["C:", "D:", "F:"]。
/// 只取固定盘与可移动盘，跳过网络盘/光驱/内存盘——整机搜索时它们要么极慢要么本就该排除。
pub fn local_drives() -> Vec<String> {
    local_drives_detailed().into_iter().map(|(d, _)| d).collect()
}

/// 同 [`local_drives`]，附带类型（"fixed" / "removable"），供 MCP 的 list_drives 使用。
pub fn local_drives_detailed() -> Vec<(String, &'static str)> {
    const DRIVE_REMOVABLE: u32 = 2;
    const DRIVE_FIXED: u32 = 3;
    let mask = unsafe { GetLogicalDrives() };
    if mask == 0 {
        return Vec::new();
    }
    let mut out = Vec::new();
    for i in 0..26u32 {
        if mask & (1 << i) == 0 {
            continue;
        }
        let letter = (b'A' + i as u8) as char;
        let root = format!("{letter}:\\");
        let w = wide(&root);
        let kind = unsafe { GetDriveTypeW(w.as_ptr()) };
        if kind == DRIVE_FIXED {
            out.push((format!("{letter}:"), "fixed"));
        } else if kind == DRIVE_REMOVABLE {
            out.push((format!("{letter}:"), "removable"));
        }
    }
    out
}

// ---------- 单实例保活 ----------

/// 内核对象基名。验收/联调时用 `RUST_SEEK_INSTANCE_SUFFIX` 起第二个隔离实例：
/// 互斥体与「呼出」事件都追加后缀，既能看到已部署实例的完整行为，
/// 又不会把用户正在用的那个窗口呼出来。
const SHOW_EVENT_BASE: &str = "Local\\RustSeek.ShowEvent";
const MUTEX_BASE: &str = "Local\\RustSeek.SingleInstance";

/// 实例名后缀（含分隔点）；未设置环境变量时为空串。
fn instance_suffix() -> String {
    std::env::var("RUST_SEEK_INSTANCE_SUFFIX").unwrap_or_default()
}

/// 把「基名 + 后缀」拼成内核对象名；后缀为空时保持库里既有的名字。
fn with_suffix(base: &str, suffix: &str) -> String {
    let s = suffix.trim();
    if s.is_empty() {
        base.to_string()
    } else {
        format!("{base}.{s}")
    }
}

fn show_event_name() -> String {
    with_suffix(SHOW_EVENT_BASE, &instance_suffix())
}

fn mutex_name() -> String {
    with_suffix(MUTEX_BASE, &instance_suffix())
}

/// 隔离测试模式（`RUST_SEEK_TEST_ISOLATED=1`）：不注册全局热键、不起托盘图标、
/// 不起剪切板监听——只用于验收测试，避免抢用户热键、多一个托盘图标、
/// 或往真实剪贴板历史里写重复条目。正常启动（无该变量）行为完全不变。
pub fn test_isolated() -> bool {
    std::env::var_os("RUST_SEEK_TEST_ISOLATED").as_deref() == Some(std::ffi::OsStr::new("1"))
}

/// 主实例持有的互斥体句柄；更新替换前要主动关掉，新进程才能立刻接手。
static MUTEX_HANDLE: std::sync::atomic::AtomicPtr<core::ffi::c_void> =
    std::sync::atomic::AtomicPtr::new(std::ptr::null_mut());

/// 已有实例在运行时通知其呼出窗口并返回 true；否则创建互斥体并返回 false（成为主实例）。
pub fn notify_existing_or_claim() -> bool {
    unsafe {
        let name = wide(&mutex_name());
        let h = CreateMutexW(std::ptr::null_mut(), 0, name.as_ptr());
        if !h.is_null() && GetLastError() == ERROR_ALREADY_EXISTS {
            let ev = wide(&show_event_name());
            let eh = OpenEventW(EVENT_MODIFY_STATE, 0, ev.as_ptr());
            if !eh.is_null() {
                SetEvent(eh);
                CloseHandle(eh);
            }
            CloseHandle(h);
            return true;
        }
        if !h.is_null() {
            MUTEX_HANDLE.store(h, std::sync::atomic::Ordering::SeqCst);
        }
        false
    }
}

/// 释放单实例锁。自动更新替换完 exe 后必须先调用它，
/// 否则拉起的新进程会撞锁、通知一下旧窗口就退出，用户看到的是“更新完程序没了”。
pub fn release_single_instance() {
    let h = MUTEX_HANDLE.swap(std::ptr::null_mut(), std::sync::atomic::Ordering::SeqCst);
    if !h.is_null() {
        unsafe {
            CloseHandle(h);
        }
    }
}

/// 主实例后台线程：其他实例发来“呼出”事件时呼出主窗口。
/// 窗口隐藏、或可见但失焦/被遮挡时都置顶抢焦点；仅当窗口已在前台时不动，
/// 避免误触发 pending_show 清空用户正在输入的查询。
pub fn spawn_show_watcher(bridge: Arc<Bridge>) {
    thread::spawn(move || unsafe {
        let ev = wide(&show_event_name());
        let h = CreateEventW(std::ptr::null_mut(), 0, 0, ev.as_ptr());
        if h.is_null() {
            return;
        }
        loop {
            if WaitForSingleObject(h, INFINITE) != 0 {
                return;
            }
            let hwnd = bridge.hwnd.load(Ordering::Relaxed);
            if hwnd != 0 && (!win_is_visible(hwnd) || foreground_window() != hwnd) {
                bridge.show_panel();
            }
        }
    });
}

// ---------- 全局热键 ----------

/// 热键预设（显示名, 热键）。
pub fn hotkey_presets() -> Vec<(&'static str, global_hotkey::hotkey::HotKey)> {
    use global_hotkey::hotkey::{Code, HotKey, Modifiers};
    vec![
        ("Alt+Space", HotKey::new(Some(Modifiers::ALT), Code::Space)),
        ("Ctrl+Alt+Space", HotKey::new(Some(Modifiers::CONTROL | Modifiers::ALT), Code::Space)),
        ("Ctrl+Alt+S", HotKey::new(Some(Modifiers::CONTROL | Modifiers::ALT), Code::KeyS)),
    ]
}

pub struct HotkeySetup {
    /// 持有管理器保证热键注册不失效（Drop 即注销）
    _manager: global_hotkey::GlobalHotKeyManager,
    pub label: &'static str,
    pub win_s_ok: bool,
    /// 剪切板历史热键实际生效的组合（注册失败时为 None）
    pub clip_label: Option<&'static str>,
}

/// 注册全局热键：用户预设 + 尝试抢占 Win+S（Windows 自带搜索的热键，成功即完成热键层面接管）。
/// 按下时直接用 Win32 切换主窗口（隐藏窗口下 egui 轮询不可用）。
/// 另外注册剪切板历史热键：默认 Ctrl+Shift+V，被占用时降级 Ctrl+Alt+V。
pub fn setup_hotkey(preset_index: usize, bridge: Arc<Bridge>) -> Result<HotkeySetup, String> {
    use global_hotkey::hotkey::{Code, HotKey, Modifiers};
    use global_hotkey::{GlobalHotKeyEvent, GlobalHotKeyManager, HotKeyState};
    let presets = hotkey_presets();
    let (label, hk) = presets
        .get(preset_index)
        .ok_or("无效的热键预设")?
        .clone();
    let manager = GlobalHotKeyManager::new().map_err(|e| e.to_string())?;
    manager
        .register(hk)
        .map_err(|e| format!("热键 {label} 注册失败（可能被其他程序占用）：{e}"))?;

    // 尝试接管 Win+S（系统搜索热键）。若已被占用（搜索服务先注册）则静默降级。
    let win_s = HotKey::new(Some(Modifiers::META), Code::KeyS);
    let win_s_ok = manager.register(win_s).is_ok();

    // 剪切板历史：Ctrl+Shift+V（被占用时降级 Ctrl+Alt+V）
    let clip_presets: [(&'static str, HotKey); 2] = [
        ("Ctrl+Shift+V", HotKey::new(Some(Modifiers::CONTROL | Modifiers::SHIFT), Code::KeyV)),
        ("Ctrl+Alt+V", HotKey::new(Some(Modifiers::CONTROL | Modifiers::ALT), Code::KeyV)),
    ];
    let mut clip_label: Option<&'static str> = None;
    let mut clip_id: Option<u32> = None;
    for (name, hotkey) in clip_presets {
        if manager.register(hotkey).is_ok() {
            clip_label = Some(name);
            clip_id = Some(hotkey.id());
            break;
        }
    }

    let preset_id = hk.id();
    let win_s_id = win_s.id();
    GlobalHotKeyEvent::set_event_handler(Some(move |ev: GlobalHotKeyEvent| {
        if ev.state != HotKeyState::Pressed {
            return;
        }
        if ev.id == preset_id || (win_s_ok && ev.id == win_s_id) {
            bridge.toggle();
        } else if clip_id == Some(ev.id) {
            // 剪切板面板总是「呼出」而不是切换：避免按一次热键就把面板关掉。
            // 面板已可见时不要再走 show_panel()——它会置 pending_show，让 App 清空
            // 当前关键词与结果，把用户正在进行的搜索冲掉。
            let hwnd = bridge.hwnd.load(Ordering::Relaxed);
            if hwnd != 0 && !win_is_visible(hwnd) {
                // 注意顺序：先 show_panel（置 pending_show）再置 clip_pending——
                // 反过来的话 App 可能先消费 clip_pending，再被稍后到达的 pending_show 切回搜索视图。
                bridge.show_panel();
            }
            bridge.clip_pending.store(true, Ordering::Relaxed);
        }
    }));
    Ok(HotkeySetup { _manager: manager, label, win_s_ok, clip_label })
}

// ---------- 托盘 ----------

/// muda 菜单项为 Rc 型（非 Send），但其事件处理器固定在主线程（WndProc）执行，
/// 用该包装把“仅在主线程使用”的约定编码进类型，避免跨线程误用。
/// 注意：必须通过 [`MainThread::with`] 访问内层值——闭包体直接写 `.0` 会触发
/// edition 2021 的精确字段捕获，令包装失效。
struct MainThread<T>(T);
unsafe impl<T> Send for MainThread<T> {}
unsafe impl<T> Sync for MainThread<T> {}

impl<T> MainThread<T> {
    fn with<R>(&self, f: impl FnOnce(&T) -> R) -> R {
        f(&self.0)
    }
}

pub struct TraySetup {
    _tray: tray_icon::TrayIcon,
    pub show_item: tray_icon::menu::MenuItem,
    pub autostart_item: tray_icon::menu::CheckMenuItem,
    pub hide_search_item: tray_icon::menu::CheckMenuItem,
    #[allow(dead_code)]
    pub clip_item: tray_icon::menu::MenuItem,
    pub clip_pause_item: tray_icon::menu::CheckMenuItem,
}

pub fn setup_tray(hotkey_label: &str, clip_label: Option<&str>, bridge: Arc<Bridge>) -> Result<TraySetup, String> {
    use tray_icon::menu::{CheckMenuItem, Menu, MenuItem, PredefinedMenuItem};
    use tray_icon::{MouseButton, MouseButtonState, TrayIconEvent};

    let menu = Menu::new();
    let show_item = MenuItem::new(format!("显示 / 隐藏 ({hotkey_label})"), true, None);
    let _ = menu.append(&show_item);
    let clip_item = MenuItem::new(
        format!("剪切板历史 ({})", clip_label.unwrap_or("热键未注册")),
        true,
        None,
    );
    let _ = menu.append(&clip_item);
    let clip_pause_item = CheckMenuItem::new(
        "暂停记录剪切板",
        true,
        bridge.clip_paused.load(Ordering::Relaxed),
        None,
    );
    let _ = menu.append(&clip_pause_item);
    let _ = menu.append(&PredefinedMenuItem::separator());
    let autostart_item = CheckMenuItem::new("开机自启", true, autostart_enabled(), None);
    let _ = menu.append(&autostart_item);
    let hide_search_item = CheckMenuItem::new(
        "隐藏任务栏搜索框（用 Rust Seek 替代）",
        true,
        taskbar_search_hidden(),
        None,
    );
    let _ = menu.append(&hide_search_item);
    let _ = menu.append(&PredefinedMenuItem::separator());
    let quit_item = MenuItem::new("退出", true, None);
    let _ = menu.append(&quit_item);

    let (icon_rgba, icon_w, icon_h) =
        crate::icon::rgba().unwrap_or_else(|| (tray_rgba(), 32, 32));
    let icon = tray_icon::Icon::from_rgba(icon_rgba, icon_w, icon_h).map_err(|e| e.to_string())?;
    let tray = tray_icon::TrayIconBuilder::new()
        .with_menu(Box::new(menu))
        .with_tooltip("Rust Seek — 文件/文本搜索")
        .with_icon(icon)
        .with_menu_on_left_click(false)
        .build()
        .map_err(|e| e.to_string())?;

    let b = bridge.clone();
    let m_show_id = show_item.id().clone();
    let m_clip_id = clip_item.id().clone();
    let m_quit_id = quit_item.id().clone();
    let m_autostart = MainThread(autostart_item.clone());
    let m_hide_search = MainThread(hide_search_item.clone());
    let m_clip_pause = MainThread(clip_pause_item.clone());
    let b_pause = bridge.clone();
    let b_autostart_dirty = bridge.clone();
    tray_icon::menu::MenuEvent::set_event_handler(Some(move |ev: tray_icon::menu::MenuEvent| {
        if ev.id == m_show_id {
            b.toggle();
        } else if ev.id == m_clip_id {
            // 同热键：面板隐藏时才显示（置 pending_show），避免冲掉正在进行的搜索
            let hwnd = b.hwnd.load(Ordering::Relaxed);
            if hwnd != 0 && !win_is_visible(hwnd) {
                b.show_panel();
            }
            b.clip_pending.store(true, Ordering::Relaxed);
        } else if m_clip_pause.with(|i| ev.id == i.id()) {
            let next = !b_pause.clip_paused.load(Ordering::Relaxed);
            b_pause.clip_paused.store(next, Ordering::Relaxed);
            m_clip_pause.with(|i| i.set_checked(next));
        } else if m_autostart.with(|i| ev.id == i.id()) {
            let next = !autostart_enabled();
            // 失败也要通知 GUI 重探（非管理员点「开启」必被 schtasks 拒绝）：
            // 界面一律以实际机制为准，不保留托盘里的乐观勾选态。
            b_autostart_dirty.autostart_dirty.store(true, Ordering::Relaxed);
            if set_autostart(next).is_ok() {
                m_autostart.with(|i| i.set_checked(next));
            }
        } else if m_hide_search.with(|i| ev.id == i.id()) {
            if taskbar_search_hidden() {
                restore_taskbar_search(None);
                m_hide_search.with(|i| i.set_checked(false));
            } else {
                hide_taskbar_search();
                m_hide_search.with(|i| i.set_checked(true));
            }
        } else if ev.id == m_quit_id {
            std::process::exit(0);
        }
    }));
    let b2 = bridge;
    TrayIconEvent::set_event_handler(Some(move |ev: TrayIconEvent| {
        if let TrayIconEvent::Click {
            button: MouseButton::Left,
            button_state: MouseButtonState::Up,
            ..
        } = ev
        {
            b2.toggle();
        }
    }));

    Ok(TraySetup {
        _tray: tray,
        show_item,
        autostart_item,
        hide_search_item,
        clip_item,
        clip_pause_item,
    })
}

/// 回退用：程序化绘制 32×32 放大镜托盘图标（`assets/rust-seek-64.png` 解码失败时才用）。
fn tray_rgba() -> Vec<u8> {
    const S: usize = 32;
    const SS: u32 = 3; // 3×3 超采样抗锯齿
    let mut px = vec![0u8; S * S * 4];
    for y in 0..S {
        for x in 0..S {
            let mut cov = 0u32;
            for sy in 0..SS {
                for sx in 0..SS {
                    let fx = x as f32 + (sx as f32 + 0.5) / SS as f32;
                    let fy = y as f32 + (sy as f32 + 0.5) / SS as f32;
                    // 镜片圆环：圆心 (13,13)，半径 8，环宽 ~1.6
                    let d = ((fx - 13.0).powi(2) + (fy - 13.0).powi(2)).sqrt();
                    let in_ring = (d - 8.0).abs() <= 1.6;
                    // 手柄：线段 (19,19)-(25.5,25.5)，半径 1.7
                    let (ax, ay, bx, by) = (19.0f32, 19.0f32, 25.5f32, 25.5f32);
                    let (dx, dy) = (bx - ax, by - ay);
                    let t = (((fx - ax) * dx + (fy - ay) * dy) / (dx * dx + dy * dy)).clamp(0.0, 1.0);
                    let (qx, qy) = (ax + t * dx, ay + t * dy);
                    let in_handle = ((fx - qx).powi(2) + (fy - qy).powi(2)).sqrt() <= 1.7;
                    if in_ring || in_handle {
                        cov += 1;
                    }
                }
            }
            let a = (cov * 255 / (SS * SS)) as u8;
            if a > 0 {
                let i = (y * S + x) * 4;
                px[i] = 86;
                px[i + 1] = 164;
                px[i + 2] = 255;
                px[i + 3] = a;
            }
        }
    }
    px
}

// ---------- 注册表：开机自启 / 任务栏搜索框 ----------

const RUN_SUBKEY: &str = r"Software\Microsoft\Windows\CurrentVersion\Run";
const RUN_VALUE: &str = "RustSeek";
const SEARCH_SUBKEY: &str = r"Software\Microsoft\Windows\CurrentVersion\Search";
const SEARCH_VALUE: &str = "SearchboxTaskbarMode";

// —— 设置 → 隐私和安全性 → 搜索 对应的注册表 ——

/// 禁用开始/搜索框的 Bing 网络结果（Explorer 策略键）。
const POLICY_SUBKEY: &str = r"Software\Policies\Microsoft\Windows\Explorer";
const BING_VALUE: &str = "DisableSearchBoxSuggestions";
/// 搜索突出显示（SearchSettings）。
const SEARCH_SETTINGS_SUBKEY: &str = r"Software\Microsoft\Windows\CurrentVersion\SearchSettings";
const HIGHLIGHTS_VALUE: &str = "IsDynamicSearchBoxEnabled";

fn read_dword(subkey: &str, value: &str) -> Option<u32> {
    RegKey::predef(HKEY_CURRENT_USER)
        .open_subkey(subkey)
        .and_then(|k| k.get_value::<u32, _>(value))
        .ok()
}

fn write_dword(subkey: &str, value: &str, data: u32) -> std::io::Result<()> {
    let (key, _) = RegKey::predef(HKEY_CURRENT_USER).create_subkey(subkey)?;
    key.set_value(value, &data)
}

fn delete_dword(subkey: &str, value: &str) {
    if let Ok(key) = RegKey::predef(HKEY_CURRENT_USER).open_subkey_with_flags(subkey, KEY_SET_VALUE) {
        let _ = key.delete_value(value);
    }
}

/// Bing 网络结果当前是否被禁用。
pub fn bing_disabled() -> bool {
    read_dword(POLICY_SUBKEY, BING_VALUE) == Some(1)
}

pub fn set_bing_disabled(on: bool) -> std::io::Result<()> {
    if on {
        write_dword(POLICY_SUBKEY, BING_VALUE, 1)
    } else {
        delete_dword(POLICY_SUBKEY, BING_VALUE);
        Ok(())
    }
}

/// 搜索突出显示当前是否开启（值缺省 = 开启）。
pub fn highlights_enabled() -> bool {
    read_dword(SEARCH_SETTINGS_SUBKEY, HIGHLIGHTS_VALUE) != Some(0)
}

pub fn set_highlights_enabled(on: bool) -> std::io::Result<()> {
    write_dword(SEARCH_SETTINGS_SUBKEY, HIGHLIGHTS_VALUE, if on { 1 } else { 0 })
}

/// 计划任务名：登录时以最高权限启动。用计划任务而不是 HKCU\Run，
/// 是因为读 NTFS USN 变更日志需要管理员权限（增量索引的前提）。
const TASK_NAME: &str = "RustSeek";

fn run_quiet(cmd: &str, args: &[String]) -> std::io::Result<std::process::Output> {
    use std::os::windows::process::CommandExt;
    /// CREATE_NO_WINDOW：别让 schtasks 的黑色控制台闪一下
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    std::process::Command::new(cmd)
        .args(args)
        .creation_flags(CREATE_NO_WINDOW)
        .output()
}

fn task_exists() -> bool {
    run_quiet(
        "schtasks",
        &["/Query".to_string(), "/TN".to_string(), TASK_NAME.to_string()],
    )
    .map(|o| o.status.success())
    .unwrap_or(false)
}

fn legacy_run_present() -> bool {
    RegKey::predef(HKEY_CURRENT_USER)
        .open_subkey(RUN_SUBKEY)
        .and_then(|k| k.get_value::<String, _>(RUN_VALUE))
        .is_ok()
}

fn remove_legacy_run() {
    if let Ok(key) =
        RegKey::predef(HKEY_CURRENT_USER).open_subkey_with_flags(RUN_SUBKEY, KEY_SET_VALUE | KEY_QUERY_VALUE)
    {
        let _ = key.delete_value(RUN_VALUE);
    }
}

/// 开机自启实际走的是哪种机制。
///
/// 正常安装应是「登录时触发、最高权限」的计划任务（`set_autostart(true)`）；
/// HKCU\Run 是旧写法，登录时以普通权限启动——读 NTFS USN 变更日志需要管理员，
/// 此时增量刷新退化为「目录监听 + 定期全盘巡兜底」，索引会更旧、偶尔更慢。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AutostartMode {
    /// 没开自启
    None,
    /// 只有计划任务（管理员权限，增量索引可用）
    Task,
    /// 只有 HKCU\Run（普通权限，降级）
    LegacyRun,
    /// 两者都在（登录时普通权限实例会先占单实例锁，计划任务实例可能起不来）
    Both,
}

impl AutostartMode {
    /// 是否降级：计划任务不是唯一机制（HKCU\Run 还在）。只认 LegacyRun / Both。
    pub fn degraded(self) -> bool {
        matches!(self, Self::LegacyRun | Self::Both)
    }

    /// 是否开了自启（任一种机制都算）。
    pub fn enabled(self) -> bool {
        self != Self::None
    }
}

/// 两个探测结果 → 模式。纯逻辑、不碰系统，便于单测覆盖四种组合。
fn classify_autostart(task: bool, run: bool) -> AutostartMode {
    match (task, run) {
        (false, false) => AutostartMode::None,
        (true, false) => AutostartMode::Task,
        (false, true) => AutostartMode::LegacyRun,
        (true, true) => AutostartMode::Both,
    }
}

/// 当前自启机制（各探测一次：一次 schtasks 查询 + 一次注册表读取）。
pub fn autostart_mode() -> AutostartMode {
    classify_autostart(task_exists(), legacy_run_present())
}

/// 自启是否降级（只剩普通权限的 HKCU\Run，或它与计划任务并存）。
pub fn autostart_degraded() -> bool {
    autostart_mode().degraded()
}

pub fn autostart_enabled() -> bool {
    // 计划任务优先；老版本写在 HKCU\Run 里的也认（升级后第一次显示仍勾选）
    autostart_mode().enabled()
}

/// 修复自启的等价命令（需要用户在「管理员」终端里执行一次）。
///
/// 非管理员进程调用 `schtasks /Create /RL HIGHEST` 会被系统拒绝
/// （`ERROR: Access is denied.`），所以 GUI 侧不能自己修，只能把命令交给用户。
/// `/TR` 的引号按 cmd 的解析写成 `\"...\"`（exe 路径带空格也能正确落到任务里）。
pub fn autostart_repair_command() -> String {
    let exe = std::env::current_exe()
        .map(|p| p.display().to_string())
        .unwrap_or_else(|_| "rust-seek.exe".to_string());
    repair_command(&exe)
}

/// 纯格式化（便于单测断言引号/参数顺序）。
fn repair_command(exe: &str) -> String {
    format!(
        "schtasks /Create /TN {TASK_NAME} /TR \"\\\"{exe}\\\" --hidden\" /SC ONLOGON /RL HIGHEST /F"
    )
}

/// 同一件事的 **PowerShell 版**写法。
///
/// 为什么必须单独给：上面的 cmd 版用的是 `\"...\"` 转义，PowerShell 会把 `\` 当字面量
/// 再去分词，`/TR` 被拆成多段（实测 `\` `C:\Program` `Files\Rust` …）从而建出错误的命令。
/// PowerShell 里要改用单引号包住内层：/TR '"C:\path\x.exe" --hidden'。
pub fn autostart_repair_command_powershell() -> String {
    let exe = std::env::current_exe()
        .map(|p| p.display().to_string())
        .unwrap_or_else(|_| "rust-seek.exe".to_string());
    repair_command_powershell(&exe)
}

fn repair_command_powershell(exe: &str) -> String {
    format!("schtasks /Create /TN {TASK_NAME} /TR '\"{exe}\" --hidden' /SC ONLOGON /RL HIGHEST /F")
}

/// 创建「登录时触发、最高权限」的计划任务。抽出来是为了让实机探针能用临时任务名验证参数转义。
fn create_task(name: &str, exe: &std::path::Path) -> std::io::Result<()> {
    let out = run_quiet(
        "schtasks",
        &[
            "/Create".to_string(),
            "/TN".to_string(),
            name.to_string(),
            "/TR".to_string(),
            format!("\"{}\" --hidden", exe.display()),
            "/SC".to_string(),
            "ONLOGON".to_string(),
            "/RL".to_string(),
            "HIGHEST".to_string(),
            "/F".to_string(),
        ],
    )?;
    if out.status.success() {
        return Ok(());
    }
    let msg = String::from_utf8_lossy(&out.stderr).trim().to_string();
    let msg = if msg.is_empty() {
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    } else {
        msg
    };
    Err(std::io::Error::new(
        std::io::ErrorKind::Other,
        if msg.is_empty() { "schtasks 创建任务失败".to_string() } else { msg },
    ))
}

fn delete_task(name: &str) {
    let _ = run_quiet(
        "schtasks",
        &["/Delete".to_string(), "/TN".to_string(), name.to_string(), "/F".to_string()],
    );
}

pub fn set_autostart(on: bool) -> std::io::Result<()> {
    if on {
        let exe = std::env::current_exe()?;
        create_task(TASK_NAME, &exe)?;
        // 旧的 HKCU\Run 条目必须清掉：否则登录时会先起一个普通权限实例，
        // 单实例互斥让它占位，计划任务的管理员实例反而起不来。
        remove_legacy_run();
        Ok(())
    } else {
        delete_task(TASK_NAME);
        remove_legacy_run();
        Ok(())
    }
}

/// GUI 心跳文件：写者在世时每 10 秒更新一次时间戳。
/// 只在「索引所有权」判定里用——心跳新鲜说明有人在做写者，MCP 进程只读即可。
fn gui_alive_path() -> Option<std::path::PathBuf> {
    let base = std::env::var_os("LOCALAPPDATA").map(std::path::PathBuf::from)?;
    Some(base.join("rust-seek").join("gui-alive"))
}

/// GUI 进程是否还活着（心跳不超过 60 秒）。
pub fn gui_alive() -> bool {
    let Some(p) = gui_alive_path() else { return false };
    let Ok(text) = std::fs::read_to_string(&p) else { return false };
    let Ok(ts) = text.trim().parse::<u64>() else { return false };
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    now.saturating_sub(ts) < 60
}

/// GUI 启动时调用：后台线程每 10 秒刷新一次心跳，进程退出即停。
/// **由维护循环调用**（不是独立心跳线程）：心跳代表「索引真的在被维护」，
/// 而不是「进程还活着」。维护线程卡住时心跳自然停跳，读者据此判断快照不可信。
pub fn touch_gui_alive() {
    let Some(path) = gui_alive_path() else { return };
    if let Some(dir) = path.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let tmp = path.with_extension(format!("tmp{}", std::process::id()));
    if std::fs::write(&tmp, now.to_string()).is_ok() {
        let _ = std::fs::rename(&tmp, &path);
    }
}

/// 当前任务栏搜索框是否被隐藏（SearchboxTaskbarMode == 0）。
pub fn taskbar_search_hidden() -> bool {
    taskbar_search_mode() == Some(0)
}

fn taskbar_search_mode() -> Option<u32> {
    RegKey::predef(HKEY_CURRENT_USER)
        .open_subkey(SEARCH_SUBKEY)
        .and_then(|k| k.get_value::<u32, _>(SEARCH_VALUE))
        .ok()
}

/// 隐藏任务栏搜索框，返回覆盖前的原值（None = 原先没有该值），供恢复使用。
pub fn hide_taskbar_search() -> Option<Option<u32>> {
    let prev = taskbar_search_mode();
    if let Ok(key) = RegKey::predef(HKEY_CURRENT_USER)
        .open_subkey_with_flags(SEARCH_SUBKEY, KEY_SET_VALUE)
    {
        let _ = key.set_value(SEARCH_VALUE, &0u32);
    }
    Some(prev)
}

/// 恢复 `hide_taskbar_search` 记录的原值。
pub fn restore_taskbar_search(prev: Option<u32>) {
    if let Ok(key) = RegKey::predef(HKEY_CURRENT_USER)
        .open_subkey_with_flags(SEARCH_SUBKEY, KEY_SET_VALUE)
    {
        match prev {
            Some(v) => {
                let _ = key.set_value(SEARCH_VALUE, &v);
            }
            None => {
                let _ = key.delete_value(SEARCH_VALUE);
            }
        }
    }
}

/// 重启资源管理器使任务栏设置立即生效（会短暂黑屏并关闭资源管理器窗口）。
pub fn restart_explorer() {
    use std::os::windows::process::CommandExt;
    let _ = std::process::Command::new("cmd")
        .args(["/C", "taskkill /F /IM explorer.exe & start explorer.exe"])
        .creation_flags(CREATE_NO_WINDOW)
        .spawn();
}


#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn instance_names_keep_default_without_suffix() {
        // 正常启动：内核对象名必须与 v5.14 完全一致（否则旧实例认不出来、会起两份）
        assert_eq!(with_suffix(MUTEX_BASE, ""), "Local\\RustSeek.SingleInstance");
        assert_eq!(with_suffix(SHOW_EVENT_BASE, ""), "Local\\RustSeek.ShowEvent");
        assert_eq!(with_suffix(MUTEX_BASE, "  "), "Local\\RustSeek.SingleInstance");
    }

    #[test]
    fn instance_names_append_suffix() {
        // 隔离实例：后缀追加在基名后，互斥体/事件名都换名，绝不碰用户实例
        assert_eq!(
            with_suffix(MUTEX_BASE, "lead-t41"),
            "Local\\RustSeek.SingleInstance.lead-t41"
        );
        assert_eq!(
            with_suffix(SHOW_EVENT_BASE, "lead-t41"),
            "Local\\RustSeek.ShowEvent.lead-t41"
        );
        // 首尾空白按无后缀处理，避免环境变量里手滑多一个空格就变成另一个实例
        assert_eq!(
            with_suffix(MUTEX_BASE, " lead-t41 "),
            "Local\\RustSeek.SingleInstance.lead-t41"
        );
    }

    // --- 开机自启：机制分类 / 降级判定 ---

    #[test]
    fn classify_autostart_covers_all_four_combinations() {
        // 计划任务 = 管理员（完整）；HKCU\Run = 普通权限（降级）；两者并存也算降级
        assert_eq!(classify_autostart(false, false), AutostartMode::None);
        assert_eq!(classify_autostart(true, false), AutostartMode::Task);
        assert_eq!(classify_autostart(false, true), AutostartMode::LegacyRun);
        assert_eq!(classify_autostart(true, true), AutostartMode::Both);
        // 勾选框语义没变：任一机制存在就算「已启用」
        assert!(!AutostartMode::None.enabled());
        assert!(AutostartMode::Task.enabled());
        assert!(AutostartMode::LegacyRun.enabled());
        assert!(AutostartMode::Both.enabled());
    }

    #[test]
    fn autostart_degraded_only_when_legacy_run_present() {
        // 判据：计划任务不是唯一机制。纯 Task 与 None 都不该打扰用户。
        let cases = [
            (false, false, false),
            (true, false, false),
            (false, true, true),
            (true, true, true),
        ];
        for (task, run, expect) in cases {
            let mode = classify_autostart(task, run);
            assert_eq!(mode.degraded(), expect, "classify({task}, {run}) = {mode:?}");
        }
    }

    #[test]
    fn autostart_probe_functions_agree_with_mode() {
        // 真实探测只读（一次 schtasks 查询 + 一次注册表读取），不建/不删任何任务。
        // 只断言三个入口互相一致，不断言本机具体状态（机器差异不该让单测红）。
        let mode = autostart_mode();
        assert_eq!(autostart_enabled(), mode.enabled());
        assert_eq!(autostart_degraded(), mode.degraded());
    }

    #[test]
/// PowerShell 版必须换一套引号：cmd 的 `\"` 在 PS 里会被再分词，/TR 被拆成多段。
    #[test]
    fn repair_command_powershell_uses_single_quotes_around_tr() {
        let exe = r"C:\Program Files\Rust Seek\rust-seek.exe";
        let ps = repair_command_powershell(exe);
        assert!(ps.contains("/TR '"), "PS 版 /TR 必须以单引号开头：{ps}");
        assert!(
            ps.contains(&format!("\"{exe}\" --hidden")),
            "PS 版必须保留内层双引号：{ps}"
        );
        assert!(ps.ends_with("/SC ONLOGON /RL HIGHEST /F"), "参数顺序：{ps}");
        // 两版必须互不相同（同一串不可能同时被 cmd 与 PS 正确解析）
        assert_ne!(ps, repair_command(exe));
    }
    fn repair_command_quotes_exe_and_requests_highest() {
        // 用户要在「管理员」cmd 里原样粘贴：exe 路径整体带上引号后再放进 /TR 的引号里，
        // 即 /TR "\"C:\path\exe\" --hidden"（cmd 解析后 schtasks 只收到一个 /TR 值）。
        let cmd = repair_command(r"C:\Program Files\Rust Seek\rust-seek.exe");
        assert!(
            cmd.starts_with("schtasks /Create /TN RustSeek /TR \"\\\""),
            "前缀不对: {cmd}"
        );
        assert!(
            cmd.contains(r#"\"C:\Program Files\Rust Seek\rust-seek.exe\" --hidden"#),
            "exe 引号不对: {cmd}"
        );
        // 参数顺序与 create_task 一致：登录触发 + 最高权限 + 覆盖旧任务
        assert!(cmd.contains("/SC ONLOGON"));
        assert!(cmd.contains("/RL HIGHEST"));
        assert!(cmd.ends_with("/F"));
        // 兜底路径（current_exe 失败）也不产出空命令
        assert!(autostart_repair_command().contains("schtasks /Create /TN"));
    }

    fn decode(raw: &[u8]) -> String {
        // schtasks /XML 在中文系统上是 UTF-16LE（含 BOM），英文系统是 ANSI
        let odd_zeros = raw.iter().skip(1).step_by(2).filter(|b| **b == 0).count();
        if odd_zeros * 2 > raw.len() / 2 {
            let units: Vec<u16> = raw
                .chunks_exact(2)
                .map(|c| u16::from_le_bytes([c[0], c[1]]))
                .collect();
            String::from_utf16_lossy(&units)
        } else {
            String::from_utf8_lossy(raw).into_owned()
        }
    }

    /// 实机探针（默认忽略）：用临时任务名跑「创建 → 校验 → 删除」，
    /// 确认 schtasks 收到的参数真的变成「最高权限 + 登录触发 + 指向本 exe」。
    /// 运行：cargo test --release live_autostart_task -- --ignored --nocapture
    #[test]
    #[ignore]
    fn live_autostart_task() {
        let name = "RustSeekSelftest";
        let exe = std::env::current_exe().unwrap();
        create_task(name, &exe).expect("创建计划任务失败");
        let out = run_quiet(
            "schtasks",
            &[
                "/Query".to_string(),
                "/TN".to_string(),
                name.to_string(),
                "/XML".to_string(),
            ],
        )
        .unwrap();
        delete_task(name);
        let xml = decode(&out.stdout);
        let lower = xml.to_lowercase();
        assert!(lower.contains("highestavailable"), "RunLevel 不是 Highest:
{xml}");
        assert!(lower.contains("<logontrigger>"), "触发器不是登录:
{xml}");
        assert!(lower.contains("rust_seek-"), "命令没指向当前 exe:
{xml}");
    }
}
