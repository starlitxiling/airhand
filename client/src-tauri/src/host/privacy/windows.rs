//! Windows 防窥隐私屏：在 `winsta0\default` 上创建带 `WDA_EXCLUDEFROMCAPTURE` 的全屏黑幕窗口。
//!
//! * 仅在 Windows 10 2004（Build 19041）及以上版本启用：`WDA_EXCLUDEFROMCAPTURE` 从该版本起才生效，
//!   老版本会退回 `WDA_MONITOR`（会导致远端 DXGI 采集也变黑），因此启动前先通过 `RtlGetVersion` 校验版本号；
//! * 零闪屏开启顺序：先创建隐藏窗口 → `SetLayeredWindowAttributes(255, LWA_ALPHA)` →
//!   `SetWindowDisplayAffinity(WDA_EXCLUDEFROMCAPTURE)`（失败则立即销毁并返回错误，绝不显示未排除的窗口）→
//!   `ShowWindow(SW_SHOWNOACTIVATE)` + `SetWindowPos(HWND_TOPMOST, SWP_NOACTIVATE)`；
//! * 窗口带 `WS_EX_TRANSPARENT | WS_EX_LAYERED | WS_EX_NOACTIVATE | WS_EX_TOOLWINDOW | WS_EX_TOPMOST`，
//!   本地鼠标与远端 `SendInput` 均直接穿透到底层应用，且不抢占焦点、不出现在任务栏/Alt+Tab；
//! * 本机物理退出逃生通道：在同一条 GUI 消息循环线程上挂载 `WH_KEYBOARD_LL`，忽略 `LLKHF_INJECTED`
//!   （远端注入的按键），物理键盘 1.5 秒内连续按 3 次 `Esc` 立即撤下黑幕并通知协调器。

use std::cell::{Cell, RefCell};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, OnceLock, mpsc};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use tracing::{debug, warn};
use windows::Win32::Foundation::{
    COLORREF, ERROR_CLASS_ALREADY_EXISTS, GetLastError, HINSTANCE, HWND, LPARAM, LRESULT, WPARAM,
};
use windows::Win32::Graphics::Gdi::{BLACK_BRUSH, GetStockObject, HBRUSH};
use windows::Win32::System::LibraryLoader::{GetModuleHandleW, GetProcAddress};
use windows::Win32::System::SystemInformation::OSVERSIONINFOW;
use windows::Win32::UI::HiDpi::{
    DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, SetThreadDpiAwarenessContext,
};
use windows::Win32::UI::Input::KeyboardAndMouse::VK_ESCAPE;
use windows::Win32::UI::WindowsAndMessaging::{
    CallNextHookEx, CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, GetMessageW,
    GetSystemMetrics, HC_ACTION, HHOOK, HWND_TOPMOST, KBDLLHOOKSTRUCT, KillTimer, LLKHF_INJECTED,
    LLKHF_LOWER_IL_INJECTED, LWA_ALPHA, MSG, PostMessageW, PostQuitMessage, RegisterClassExW,
    SM_CXVIRTUALSCREEN, SM_CYVIRTUALSCREEN, SM_XVIRTUALSCREEN, SM_YVIRTUALSCREEN,
    SW_SHOWNOACTIVATE, SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOSIZE, SWP_NOZORDER, SWP_SHOWWINDOW,
    SetLayeredWindowAttributes, SetTimer, SetWindowDisplayAffinity, SetWindowPos,
    SetWindowsHookExW, ShowWindow, TranslateMessage, UnhookWindowsHookEx, UnregisterClassW,
    WDA_EXCLUDEFROMCAPTURE, WH_KEYBOARD_LL, WINDOWPOS, WM_APP, WM_DESTROY, WM_DISPLAYCHANGE,
    WM_KEYDOWN, WM_KEYUP, WM_SYSKEYDOWN, WM_SYSKEYUP, WM_TIMER, WM_WINDOWPOSCHANGING, WNDCLASSEXW,
    WS_EX_LAYERED, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_EX_TOPMOST, WS_EX_TRANSPARENT, WS_POPUP,
};
use windows::core::{PCWSTR, s, w};

/// `WDA_EXCLUDEFROMCAPTURE` 要求的最低 Windows 10 构建号（2004 / 20H1）。
const MIN_WIN10_BUILD: u32 = 19041;
/// 物理 `Esc` 三连击的时间窗口。
const ESC_WINDOW: Duration = Duration::from_millis(1500);
const ESC_COUNT: usize = 3;
/// 周期性重申 `HWND_TOPMOST`，防止任务栏或开始菜单浮到黑幕之上。
const TOPMOST_TIMER_ID: usize = 1;
const TOPMOST_INTERVAL_MS: u32 = 500;

const WM_APP_SYNC_DISPLAYS: u32 = WM_APP + 1;
const WM_APP_STOP: u32 = WM_APP + 2;
const WM_APP_LOCAL_EXIT: u32 = WM_APP + 3;

const CURTAIN_CLASS: PCWSTR = w!("AirhandPrivacyCurtain");

fn is_supported_windows_version(major: u32, build: u32) -> bool {
    major > 10 || (major == 10 && build >= MIN_WIN10_BUILD)
}

/// 通过 `ntdll.dll!RtlGetVersion` 读取真实的 Windows 版本号（不受兼容性 manifest 欺骗）。
fn windows_version() -> Option<(u32, u32)> {
    let ntdll = unsafe { GetModuleHandleW(w!("ntdll.dll")) }.ok()?;
    let proc = unsafe { GetProcAddress(ntdll, s!("RtlGetVersion")) }?;
    // SAFETY: `RtlGetVersion` 签名为 `NTSTATUS WINAPI RtlGetVersion(PRTL_OSVERSIONINFOW)`，
    // `OSVERSIONINFOW` 与 `RTL_OSVERSIONINFOW` 内存布局完全一致。
    let rtl_get_version = unsafe {
        std::mem::transmute::<
            unsafe extern "system" fn() -> isize,
            unsafe extern "system" fn(*mut OSVERSIONINFOW) -> i32,
        >(proc)
    };
    let mut info = OSVERSIONINFOW {
        dwOSVersionInfoSize: std::mem::size_of::<OSVERSIONINFOW>() as u32,
        ..Default::default()
    };
    let status = unsafe { rtl_get_version(&mut info) };
    (status == 0).then_some((info.dwMajorVersion, info.dwBuildNumber))
}

/// 当前 Windows 版本是否支持 `WDA_EXCLUDEFROMCAPTURE`（Windows 10 Build 19041+ / Windows 11）。
pub(super) fn supported() -> bool {
    static SUPPORTED: OnceLock<bool> = OnceLock::new();
    *SUPPORTED.get_or_init(|| match windows_version() {
        Some((major, build)) => {
            let ok = is_supported_windows_version(major, build);
            if !ok {
                debug!(
                    major,
                    build, "Windows privacy screen requires build >= {MIN_WIN10_BUILD}"
                );
            }
            ok
        }
        None => {
            warn!("failed to query Windows version via RtlGetVersion; disabling privacy screen");
            false
        }
    })
}

/// 物理键盘 `Esc` 三连击检测器（带防长按重复与滑动时间窗口）。
#[derive(Default)]
struct EscEscapeHatch {
    esc_down: bool,
    presses: [Option<Instant>; ESC_COUNT],
    len: usize,
}

impl EscEscapeHatch {
    /// 收到一次非注入的 `Esc` 按下/抬起事件；在 [`ESC_WINDOW`] 内累计 3 次独立按下时返回 `true`。
    fn on_esc_key(&mut self, down: bool, now: Instant) -> bool {
        if !down {
            self.esc_down = false;
            return false;
        }
        if self.esc_down {
            // 过滤按住 Esc 不放产生的自动重复
            return false;
        }
        self.esc_down = true;

        let mut kept = [None; ESC_COUNT];
        let mut count = 0usize;
        for ts in self.presses[..self.len].iter().flatten().copied() {
            if now.saturating_duration_since(ts) <= ESC_WINDOW {
                kept[count] = Some(ts);
                count += 1;
            }
        }
        if count < ESC_COUNT {
            kept[count] = Some(now);
            count += 1;
        } else {
            // 滑动窗口满时左移保留最新的时间戳
            kept.copy_within(1..ESC_COUNT, 0);
            kept[ESC_COUNT - 1] = Some(now);
        }
        self.presses = kept;
        self.len = count;

        if self.len >= ESC_COUNT {
            self.presses = [None; ESC_COUNT];
            self.len = 0;
            true
        } else {
            false
        }
    }
}

struct CurtainHandle {
    id: u64,
    hwnd_raw: usize,
    thread: Option<JoinHandle<()>>,
}

impl CurtainHandle {
    fn hwnd(&self) -> HWND {
        HWND(self.hwnd_raw as *mut core::ffi::c_void)
    }
}

static NEXT_ID: AtomicU64 = AtomicU64::new(1);
static STATE: Mutex<Option<CurtainHandle>> = Mutex::new(None);

struct HookCtx {
    hwnd: HWND,
    hatch: EscEscapeHatch,
    triggered: bool,
}

thread_local! {
    static HOOK_CTX: RefCell<Option<HookCtx>> = const { RefCell::new(None) };
    static LOCAL_EXIT_REQUESTED: Cell<bool> = const { Cell::new(false) };
    static WINDOW_DESTROYED: Cell<bool> = const { Cell::new(false) };
}

fn virtual_screen_rect() -> (i32, i32, i32, i32) {
    unsafe {
        let x = GetSystemMetrics(SM_XVIRTUALSCREEN);
        let y = GetSystemMetrics(SM_YVIRTUALSCREEN);
        let w = GetSystemMetrics(SM_CXVIRTUALSCREEN).max(1);
        let h = GetSystemMetrics(SM_CYVIRTUALSCREEN).max(1);
        (x, y, w, h)
    }
}

fn reposition_curtain(hwnd: HWND) {
    let (x, y, w, h) = virtual_screen_rect();
    unsafe {
        let _ = SetWindowPos(hwnd, Some(HWND_TOPMOST), x, y, w, h, SWP_NOACTIVATE);
    }
}

unsafe extern "system" fn wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    match msg {
        WM_DISPLAYCHANGE | WM_APP_SYNC_DISPLAYS => {
            reposition_curtain(hwnd);
            LRESULT(0)
        }
        WM_TIMER => {
            if wparam.0 == TOPMOST_TIMER_ID {
                unsafe {
                    let _ = SetWindowPos(
                        hwnd,
                        Some(HWND_TOPMOST),
                        0,
                        0,
                        0,
                        0,
                        SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE,
                    );
                }
            }
            LRESULT(0)
        }
        WM_WINDOWPOSCHANGING => {
            if lparam.0 != 0 {
                let wp = unsafe { &mut *(lparam.0 as *mut WINDOWPOS) };
                if !wp.flags.contains(SWP_NOZORDER) {
                    wp.hwndInsertAfter = HWND_TOPMOST;
                }
            }
            LRESULT(0)
        }
        WM_APP_LOCAL_EXIT => {
            LOCAL_EXIT_REQUESTED.set(true);
            unsafe {
                let _ = DestroyWindow(hwnd);
            }
            LRESULT(0)
        }
        WM_APP_STOP => {
            unsafe {
                let _ = DestroyWindow(hwnd);
            }
            LRESULT(0)
        }
        WM_DESTROY => {
            WINDOW_DESTROYED.set(true);
            unsafe {
                let _ = KillTimer(Some(hwnd), TOPMOST_TIMER_ID);
                PostQuitMessage(0);
            }
            LRESULT(0)
        }
        _ => unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) },
    }
}

unsafe extern "system" fn kb_hook_proc(code: i32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    if code == HC_ACTION as i32 && lparam.0 != 0 {
        let down = match wparam.0 as u32 {
            WM_KEYDOWN | WM_SYSKEYDOWN => Some(true),
            WM_KEYUP | WM_SYSKEYUP => Some(false),
            _ => None,
        };
        if let Some(down) = down {
            let kb = unsafe { &*(lparam.0 as *const KBDLLHOOKSTRUCT) };
            let injected =
                kb.flags.contains(LLKHF_INJECTED) || kb.flags.contains(LLKHF_LOWER_IL_INJECTED);
            if !injected && kb.vkCode == VK_ESCAPE.0 as u32 {
                let trigger_hwnd = HOOK_CTX.with(|cell| {
                    let Ok(mut slot) = cell.try_borrow_mut() else {
                        return None;
                    };
                    let ctx = slot.as_mut()?;
                    if !ctx.triggered && ctx.hatch.on_esc_key(down, Instant::now()) {
                        ctx.triggered = true;
                        Some(ctx.hwnd)
                    } else {
                        None
                    }
                });
                if let Some(hwnd) = trigger_hwnd {
                    unsafe {
                        let _ = PostMessageW(Some(hwnd), WM_APP_LOCAL_EXIT, WPARAM(0), LPARAM(0));
                    }
                }
            }
        }
    }
    unsafe { CallNextHookEx(None, code, wparam, lparam) }
}

fn create_curtain_window(hinstance: HINSTANCE) -> Result<HWND, String> {
    let wc = WNDCLASSEXW {
        cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
        lpfnWndProc: Some(wnd_proc),
        hInstance: hinstance,
        hbrBackground: HBRUSH(unsafe { GetStockObject(BLACK_BRUSH) }.0),
        lpszClassName: CURTAIN_CLASS,
        ..Default::default()
    };
    let atom = unsafe { RegisterClassExW(&wc) };
    if atom == 0 {
        let err = unsafe { GetLastError() };
        if err != ERROR_CLASS_ALREADY_EXISTS {
            return Err(format!("RegisterClassExW failed: {err:?}"));
        }
    }

    let (x, y, w, h) = virtual_screen_rect();
    let ex_style =
        WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_TRANSPARENT | WS_EX_LAYERED | WS_EX_NOACTIVATE;
    let hwnd = unsafe {
        CreateWindowExW(
            ex_style,
            CURTAIN_CLASS,
            PCWSTR::null(),
            WS_POPUP,
            x,
            y,
            w,
            h,
            None,
            None,
            Some(hinstance),
            None,
        )
    }
    .map_err(|e| format!("CreateWindowExW failed: {e}"))?;

    // 零闪屏开启：先配置透明属性与防采集亲和性，全部成功后再显示窗口
    if let Err(e) = unsafe { SetLayeredWindowAttributes(hwnd, COLORREF(0), 255, LWA_ALPHA) } {
        unsafe {
            let _ = DestroyWindow(hwnd);
        }
        return Err(format!("SetLayeredWindowAttributes failed: {e}"));
    }

    if let Err(e) = unsafe { SetWindowDisplayAffinity(hwnd, WDA_EXCLUDEFROMCAPTURE) } {
        unsafe {
            let _ = DestroyWindow(hwnd);
        }
        return Err(format!(
            "SetWindowDisplayAffinity(WDA_EXCLUDEFROMCAPTURE) failed: {e}"
        ));
    }

    unsafe {
        let _ = ShowWindow(hwnd, SW_SHOWNOACTIVATE);
        let _ = SetWindowPos(
            hwnd,
            Some(HWND_TOPMOST),
            x,
            y,
            w,
            h,
            SWP_NOACTIVATE | SWP_SHOWWINDOW,
        );
        let _ = SetTimer(Some(hwnd), TOPMOST_TIMER_ID, TOPMOST_INTERVAL_MS, None);
    }

    Ok(hwnd)
}

fn run_curtain_thread(
    id: u64,
    on_local_exit: fn(),
    ready: mpsc::SyncSender<Result<usize, String>>,
) {
    unsafe {
        let _ = SetThreadDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
    }
    LOCAL_EXIT_REQUESTED.set(false);
    WINDOW_DESTROYED.set(false);

    let hinstance = match unsafe { GetModuleHandleW(PCWSTR::null()) } {
        Ok(m) => HINSTANCE(m.0),
        Err(e) => {
            let _ = ready.send(Err(format!("GetModuleHandleW failed: {e}")));
            return;
        }
    };

    let hwnd = match create_curtain_window(hinstance) {
        Ok(hwnd) => hwnd,
        Err(e) => {
            let _ = ready.send(Err(e));
            return;
        }
    };

    HOOK_CTX.with(|cell| {
        *cell.borrow_mut() = Some(HookCtx {
            hwnd,
            hatch: EscEscapeHatch::default(),
            triggered: false,
        });
    });

    let hook: Option<HHOOK> = match unsafe {
        SetWindowsHookExW(WH_KEYBOARD_LL, Some(kb_hook_proc), Some(hinstance), 0)
    } {
        Ok(h) => Some(h),
        Err(e) => {
            warn!("failed to install WH_KEYBOARD_LL for privacy screen escape hatch: {e}");
            None
        }
    };

    if ready.send(Ok(hwnd.0 as usize)).is_err() {
        // 调用方已放弃等待，立即清理退出
        if let Some(h) = hook {
            unsafe {
                let _ = UnhookWindowsHookEx(h);
            }
        }
        HOOK_CTX.with(|cell| *cell.borrow_mut() = None);
        unsafe {
            let _ = DestroyWindow(hwnd);
            let _ = UnregisterClassW(CURTAIN_CLASS, Some(hinstance));
        }
        return;
    }

    let mut msg = MSG::default();
    while unsafe { GetMessageW(&mut msg, None, 0, 0) }.0 > 0 {
        unsafe {
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    }

    if let Some(h) = hook {
        unsafe {
            let _ = UnhookWindowsHookEx(h);
        }
    }
    HOOK_CTX.with(|cell| *cell.borrow_mut() = None);
    unsafe {
        if !WINDOW_DESTROYED.get() {
            let _ = DestroyWindow(hwnd);
        }
        let _ = UnregisterClassW(CURTAIN_CLASS, Some(hinstance));
    }

    let local_exit = LOCAL_EXIT_REQUESTED.replace(false);
    let should_notify = {
        let mut guard = STATE.lock().unwrap_or_else(|e| e.into_inner());
        if guard.as_ref().is_some_and(|h| h.id == id) {
            guard.take();
            local_exit
        } else {
            false
        }
    };
    if should_notify {
        // 在独立线程通知协调器，避免与 `set_enabled(false)` 的 `join()` 发生锁顺序死锁
        let _ = std::thread::Builder::new()
            .name("airhand-win-privacy-exit".into())
            .spawn(on_local_exit);
    }
}

/// 开启或关闭 Windows 防窥黑幕。
pub(super) fn set_enabled(on: bool, on_local_exit: fn()) -> Result<(), String> {
    if on {
        if !supported() {
            return Err(format!(
                "Windows 10 build {MIN_WIN10_BUILD}+ is required for privacy screen"
            ));
        }
        let mut guard = STATE.lock().unwrap_or_else(|e| e.into_inner());
        if guard.is_some() {
            return Ok(());
        }
        let id = NEXT_ID.fetch_add(1, Ordering::Relaxed);
        let (ready_tx, ready_rx) = mpsc::sync_channel(1);
        let thread = std::thread::Builder::new()
            .name("airhand-win-privacy".into())
            .spawn(move || run_curtain_thread(id, on_local_exit, ready_tx))
            .map_err(|e| format!("failed to spawn privacy curtain thread: {e}"))?;

        match ready_rx.recv_timeout(Duration::from_secs(3)) {
            Ok(Ok(hwnd_raw)) => {
                *guard = Some(CurtainHandle {
                    id,
                    hwnd_raw,
                    thread: Some(thread),
                });
                Ok(())
            }
            Ok(Err(e)) => {
                let _ = thread.join();
                Err(e)
            }
            Err(e) => Err(format!("privacy curtain thread did not start: {e}")),
        }
    } else {
        let handle = {
            let mut guard = STATE.lock().unwrap_or_else(|e| e.into_inner());
            guard.take()
        };
        if let Some(mut handle) = handle {
            unsafe {
                let _ = PostMessageW(Some(handle.hwnd()), WM_APP_STOP, WPARAM(0), LPARAM(0));
            }
            if let Some(thread) = handle.thread.take() {
                let _ = thread.join();
            }
        }
        Ok(())
    }
}

/// 通知黑幕窗口按当前虚拟桌面几何重新铺满所有显示器。
pub(super) fn sync_displays() {
    let hwnd = {
        let guard = STATE.lock().unwrap_or_else(|e| e.into_inner());
        guard.as_ref().map(CurtainHandle::hwnd)
    };
    if let Some(hwnd) = hwnd {
        unsafe {
            let _ = PostMessageW(Some(hwnd), WM_APP_SYNC_DISPLAYS, WPARAM(0), LPARAM(0));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn checks_windows_build_support() {
        assert!(!is_supported_windows_version(6, 7601)); // Windows 7
        assert!(!is_supported_windows_version(6, 9600)); // Windows 8.1
        assert!(!is_supported_windows_version(10, 18363)); // Windows 10 1909
        assert!(!is_supported_windows_version(10, 19040));
        assert!(is_supported_windows_version(10, 19041)); // Windows 10 2004
        assert!(is_supported_windows_version(10, 19045)); // Windows 10 22H2
        assert!(is_supported_windows_version(10, 22631)); // Windows 11 23H2
        assert!(is_supported_windows_version(10, 26100)); // Windows 11 24H2
        assert!(is_supported_windows_version(11, 0)); // Future major version
    }

    #[test]
    fn esc_triple_press_within_window_triggers_and_resets() {
        let t0 = Instant::now();
        let mut hatch = EscEscapeHatch::default();

        assert!(!hatch.on_esc_key(true, t0));
        assert!(!hatch.on_esc_key(false, t0 + Duration::from_millis(50)));
        assert!(!hatch.on_esc_key(true, t0 + Duration::from_millis(400)));
        assert!(!hatch.on_esc_key(false, t0 + Duration::from_millis(450)));
        assert!(hatch.on_esc_key(true, t0 + Duration::from_millis(1200)));
        assert!(!hatch.on_esc_key(false, t0 + Duration::from_millis(1250)));

        // 触发后重置，单次再按不会立即二次触发
        assert!(!hatch.on_esc_key(true, t0 + Duration::from_millis(1300)));
    }

    #[test]
    fn esc_autorepeat_does_not_trigger() {
        let t0 = Instant::now();
        let mut hatch = EscEscapeHatch::default();

        assert!(!hatch.on_esc_key(true, t0));
        assert!(!hatch.on_esc_key(true, t0 + Duration::from_millis(100)));
        assert!(!hatch.on_esc_key(true, t0 + Duration::from_millis(200)));
        assert!(!hatch.on_esc_key(true, t0 + Duration::from_millis(300)));
    }

    #[test]
    fn esc_sliding_window_expires_old_presses() {
        let t0 = Instant::now();
        let mut hatch = EscEscapeHatch::default();

        // 第一次按下距后续两次超过 1.5s，应过期
        assert!(!hatch.on_esc_key(true, t0));
        assert!(!hatch.on_esc_key(false, t0 + Duration::from_millis(50)));

        let t1 = t0 + Duration::from_millis(1600);
        assert!(!hatch.on_esc_key(true, t1));
        assert!(!hatch.on_esc_key(false, t1 + Duration::from_millis(50)));

        let t2 = t1 + Duration::from_millis(400);
        assert!(!hatch.on_esc_key(true, t2));
        assert!(!hatch.on_esc_key(false, t2 + Duration::from_millis(50)));

        // 第三次落在 [t1, t1+1500ms] 内，触发退出
        let t3 = t1 + Duration::from_millis(900);
        assert!(hatch.on_esc_key(true, t3));
    }
}
