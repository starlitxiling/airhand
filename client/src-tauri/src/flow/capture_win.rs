//! Windows background `WH_MOUSE_LL` + `WH_KEYBOARD_LL` hook backend for Airhand Flow 2.0.
//!
//! * Filters `LLMHF_INJECTED | LLMHF_LOWER_IL_INJECTED` and `LLKHF_INJECTED | LLKHF_LOWER_IL_INJECTED`
//!   (Carbon C3) so remote-injected events never cascade-loop.
//! * Uses `GetCursorPos` + unclamped `MSLLHOOKSTRUCT.pt` delta so outer-edge push works reliably
//!   even at 1000Hz polling rates when the OS clamps the cursor at screen borders.
//! * Anchors the cursor at the current monitor center beneath a 1x1 `WS_EX_NOACTIVATE | WS_EX_TOOLWINDOW |
//!   WS_EX_TOPMOST | WS_EX_LAYERED` blank-cursor window during remote capture (zero focus steal,
//!   zero global `SetSystemCursor` mutation).
//! * Enforces a pure hook-thread atomic escape hatch (Double-Esc <= 400ms or Ctrl+Alt+K).

use std::cell::RefCell;
use std::sync::atomic::{AtomicI32, AtomicU64, Ordering};
use std::sync::{Mutex, Once, mpsc};
use std::time::{SystemTime, UNIX_EPOCH};

use airhand_proto::session::MouseButton;
use tracing::{debug, info, warn};
use windows::Win32::Foundation::{COLORREF, HINSTANCE, HWND, LPARAM, LRESULT, POINT, WPARAM};
use windows::Win32::Graphics::Gdi::{
    GetMonitorInfoW, MONITOR_DEFAULTTONEAREST, MONITORINFO, MonitorFromPoint,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Threading::GetCurrentThreadId;
use windows::Win32::UI::Input::KeyboardAndMouse::{GetAsyncKeyState, VK_CONTROL, VK_MENU};
use windows::Win32::UI::WindowsAndMessaging::{
    CallNextHookEx, CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW,
    GetCursorPos, GetMessageW, HC_ACTION, HCURSOR, HHOOK, HWND_TOPMOST, KBDLLHOOKSTRUCT,
    LLKHF_EXTENDED, LLKHF_INJECTED, LLKHF_LOWER_IL_INJECTED, LLMHF_INJECTED,
    LLMHF_LOWER_IL_INJECTED, LWA_ALPHA, MA_NOACTIVATE, MSG, MSLLHOOKSTRUCT, PM_NOREMOVE,
    PeekMessageW, PostMessageW, PostThreadMessageW, RegisterClassW, SWP_HIDEWINDOW,
    SWP_NOACTIVATE, SWP_NOZORDER, SWP_SHOWWINDOW, SetCursor, SetCursorPos,
    SetLayeredWindowAttributes, SetWindowPos, SetWindowsHookExW, TranslateMessage,
    UnhookWindowsHookEx, WH_KEYBOARD_LL, WH_MOUSE_LL, WM_APP, WM_KEYDOWN, WM_KEYUP,
    WM_LBUTTONDOWN, WM_LBUTTONUP, WM_MBUTTONDOWN, WM_MBUTTONUP, WM_MOUSEACTIVATE,
    WM_MOUSEHWHEEL, WM_MOUSEMOVE, WM_MOUSEWHEEL, WM_QUIT, WM_RBUTTONDOWN, WM_RBUTTONUP,
    WM_SETCURSOR, WM_SYSKEYDOWN, WM_SYSKEYUP, WM_XBUTTONDOWN, WM_XBUTTONUP, WNDCLASSW,
    WS_EX_LAYERED, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_EX_TOPMOST, WS_POPUP,
};
use windows::core::{PCWSTR, w};

use super::keymap::win_vk_to_dom;
use super::{HookEvent, REMOTE_CAPTURED};

const WM_FLOW_SET_CAPTURE: u32 = WM_APP + 1;
const HELPER_CLASS: PCWSTR = w!("AirhandFlowAnchorClass");

struct HookLifecycle {
    want_running: bool,
    tid: u32,
    helper_hwnd: isize,
    join_handle: Option<std::thread::JoinHandle<()>>,
}

static LIFECYCLE: Mutex<HookLifecycle> = Mutex::new(HookLifecycle {
    want_running: false,
    tid: 0,
    helper_hwnd: 0,
    join_handle: None,
});
static CLASS_INIT: Once = Once::new();
static LAST_ESC_MS: AtomicU64 = AtomicU64::new(0);
static ANCHOR_X: AtomicI32 = AtomicI32::new(0);
static ANCHOR_Y: AtomicI32 = AtomicI32::new(0);

thread_local! {
    static LOCAL_TX: RefCell<Option<mpsc::Sender<HookEvent>>> = const { RefCell::new(None) };
}

fn epoch_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

fn emit(ev: HookEvent) {
    LOCAL_TX.with(|cell| {
        if let Some(tx) = cell.borrow().as_ref() {
            let _ = tx.send(ev);
        }
    });
}

fn post_helper_capture(engaged: bool) {
    let raw = LIFECYCLE.lock().unwrap_or_else(|e| e.into_inner()).helper_hwnd;
    if raw != 0 {
        let hwnd = HWND(raw as *mut std::ffi::c_void);
        unsafe {
            let _ = PostMessageW(
                Some(hwnd),
                WM_FLOW_SET_CAPTURE,
                WPARAM(usize::from(engaged)),
                LPARAM(0),
            );
        }
    }
}

unsafe extern "system" fn helper_wndproc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    match msg {
        WM_SETCURSOR => {
            // Blank cursor while the local pointer is parked on the 1x1 anchor window.
            unsafe {
                let _ = SetCursor(None);
            }
            LRESULT(1)
        }
        WM_MOUSEACTIVATE => LRESULT(MA_NOACTIVATE as isize),
        WM_FLOW_SET_CAPTURE => {
            if wparam.0 != 0 && REMOTE_CAPTURED.load(Ordering::Acquire) {
                let ax = ANCHOR_X.load(Ordering::Acquire);
                let ay = ANCHOR_Y.load(Ordering::Acquire);
                unsafe {
                    let _ = SetWindowPos(
                        hwnd,
                        Some(HWND_TOPMOST),
                        ax,
                        ay,
                        1,
                        1,
                        SWP_NOACTIVATE | SWP_SHOWWINDOW,
                    );
                    let _ = SetCursorPos(ax, ay);
                }
            } else {
                unsafe {
                    let _ = SetWindowPos(
                        hwnd,
                        None,
                        -32000,
                        -32000,
                        1,
                        1,
                        SWP_NOACTIVATE | SWP_NOZORDER | SWP_HIDEWINDOW,
                    );
                }
            }
            LRESULT(0)
        }
        _ => unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) },
    }
}

fn ensure_helper_class(hmod: HINSTANCE) {
    CLASS_INIT.call_once(|| unsafe {
        let wc = WNDCLASSW {
            lpfnWndProc: Some(helper_wndproc),
            hInstance: hmod,
            hCursor: HCURSOR::default(),
            lpszClassName: HELPER_CLASS,
            ..Default::default()
        };
        let _ = RegisterClassW(&wc);
    });
}

fn current_monitor_center() -> (i32, i32) {
    unsafe {
        let mut pt = POINT::default();
        if GetCursorPos(&mut pt).is_ok() {
            let hmon = MonitorFromPoint(pt, MONITOR_DEFAULTTONEAREST);
            let mut mi = MONITORINFO {
                cbSize: std::mem::size_of::<MONITORINFO>() as u32,
                ..Default::default()
            };
            if !hmon.is_invalid() && GetMonitorInfoW(hmon, &mut mi).as_bool() {
                let rc = mi.rcMonitor;
                return ((rc.left + rc.right) / 2, (rc.top + rc.bottom) / 2);
            }
            return (pt.x, pt.y);
        }
        (100, 100)
    }
}

pub fn engage_remote_capture() {
    crate::host::dpi_aware(|| unsafe {
        let (ax, ay) = current_monitor_center();
        ANCHOR_X.store(ax, Ordering::Release);
        ANCHOR_Y.store(ay, Ordering::Release);
        let _ = SetCursorPos(ax, ay);
    });
    LAST_ESC_MS.store(0, Ordering::Release);
    REMOTE_CAPTURED.store(true, Ordering::Release);
    post_helper_capture(true);
}

pub fn release_remote_capture(warp_to: Option<(f64, f64)>) {
    REMOTE_CAPTURED.store(false, Ordering::Release);
    LAST_ESC_MS.store(0, Ordering::Release);
    post_helper_capture(false);
    if let Some((x, y)) = warp_to {
        crate::host::dpi_aware(|| unsafe {
            let _ = SetCursorPos(x.round() as i32, y.round() as i32);
        });
    }
}

unsafe extern "system" fn mouse_hook_proc(code: i32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    if code == HC_ACTION as i32 && lparam.0 != 0 {
        let ms = unsafe { &*(lparam.0 as *const MSLLHOOKSTRUCT) };
        let injected = (ms.flags & (LLMHF_INJECTED | LLMHF_LOWER_IL_INJECTED)) != 0;
        if !injected {
            let captured = REMOTE_CAPTURED.load(Ordering::Acquire);
            match wparam.0 as u32 {
                WM_MOUSEMOVE => {
                    if captured {
                        let ax = ANCHOR_X.load(Ordering::Acquire);
                        let ay = ANCHOR_Y.load(Ordering::Acquire);
                        let dx = f64::from(ms.pt.x - ax);
                        let dy = f64::from(ms.pt.y - ay);
                        if dx != 0.0 || dy != 0.0 {
                            emit(HookEvent::MouseMove {
                                cx: f64::from(ax),
                                cy: f64::from(ay),
                                dx,
                                dy,
                            });
                        }
                        return LRESULT(1);
                    } else {
                        // Read the pre-move OS-clamped cursor position via GetCursorPos so
                        // unclamped MSLLHOOKSTRUCT.pt deltas stay exact at screen borders.
                        let mut cur = POINT::default();
                        if unsafe { GetCursorPos(&mut cur).is_ok() } {
                            let dx = f64::from(ms.pt.x - cur.x);
                            let dy = f64::from(ms.pt.y - cur.y);
                            if dx != 0.0 || dy != 0.0 {
                                emit(HookEvent::MouseMove {
                                    cx: f64::from(cur.x),
                                    cy: f64::from(cur.y),
                                    dx,
                                    dy,
                                });
                            }
                        }
                    }
                }
                WM_LBUTTONDOWN | WM_LBUTTONUP | WM_RBUTTONDOWN | WM_RBUTTONUP | WM_MBUTTONDOWN
                | WM_MBUTTONUP | WM_XBUTTONDOWN | WM_XBUTTONUP => {
                    let down = matches!(
                        wparam.0 as u32,
                        WM_LBUTTONDOWN | WM_RBUTTONDOWN | WM_MBUTTONDOWN | WM_XBUTTONDOWN
                    );
                    let button = match wparam.0 as u32 {
                        WM_LBUTTONDOWN | WM_LBUTTONUP => MouseButton::Left,
                        WM_RBUTTONDOWN | WM_RBUTTONUP => MouseButton::Right,
                        WM_MBUTTONDOWN | WM_MBUTTONUP => MouseButton::Middle,
                        _ => {
                            let hi = ((ms.mouseData >> 16) & 0xFFFF) as u16;
                            if hi == 1 {
                                MouseButton::Back
                            } else {
                                MouseButton::Forward
                            }
                        }
                    };
                    emit(HookEvent::MouseButton { button, down });
                    if captured {
                        return LRESULT(1);
                    }
                }
                WM_MOUSEWHEEL => {
                    if captured {
                        let delta = ((ms.mouseData >> 16) as i16) as i32;
                        emit(HookEvent::Wheel { dx: 0, dy: delta });
                        return LRESULT(1);
                    }
                }
                WM_MOUSEHWHEEL => {
                    if captured {
                        let delta = ((ms.mouseData >> 16) as i16) as i32;
                        emit(HookEvent::Wheel { dx: delta, dy: 0 });
                        return LRESULT(1);
                    }
                }
                _ => {}
            }
        }
    }
    unsafe { CallNextHookEx(None, code, wparam, lparam) }
}

unsafe extern "system" fn kb_hook_proc(code: i32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    if code == HC_ACTION as i32 && lparam.0 != 0 && REMOTE_CAPTURED.load(Ordering::Acquire) {
        let down = match wparam.0 as u32 {
            WM_KEYDOWN | WM_SYSKEYDOWN => Some(true),
            WM_KEYUP | WM_SYSKEYUP => Some(false),
            _ => None,
        };
        if let Some(down) = down {
            let kb = unsafe { &*(lparam.0 as *const KBDLLHOOKSTRUCT) };
            let injected =
                kb.flags.contains(LLKHF_INJECTED) || kb.flags.contains(LLKHF_LOWER_IL_INJECTED);
            if !injected {
                // Pure hook-thread atomic escape hatch: Double-Esc <= 400ms or Ctrl+Alt+K.
                if down {
                    let ctrl = unsafe { GetAsyncKeyState(i32::from(VK_CONTROL.0)) < 0 };
                    let alt = unsafe { GetAsyncKeyState(i32::from(VK_MENU.0)) < 0 };
                    if kb.vkCode == 0x4B && ctrl && alt {
                        release_remote_capture(None);
                        emit(HookEvent::EscapeHatch);
                        return LRESULT(1);
                    }
                    if kb.vkCode == 0x1B {
                        let now = epoch_ms();
                        let prev = LAST_ESC_MS.swap(now, Ordering::AcqRel);
                        if prev != 0
                            && now.saturating_sub(prev) <= super::router::DOUBLE_ESC_WINDOW_MS
                        {
                            release_remote_capture(None);
                            emit(HookEvent::EscapeHatch);
                            return LRESULT(1);
                        }
                    }
                }
                let extended = kb.flags.contains(LLKHF_EXTENDED);
                if let Some(code_str) = win_vk_to_dom(kb.vkCode, extended) {
                    emit(HookEvent::Key {
                        code: code_str.to_string(),
                        down,
                    });
                }
                return LRESULT(1);
            }
        }
    }
    unsafe { CallNextHookEx(None, code, wparam, lparam) }
}

pub fn start(tx: mpsc::Sender<HookEvent>) -> bool {
    let stale_handle = {
        let mut lc = LIFECYCLE.lock().unwrap_or_else(|e| e.into_inner());
        if lc.want_running && lc.join_handle.is_some() {
            return true;
        }
        if lc.tid != 0 {
            unsafe {
                let _ = PostThreadMessageW(lc.tid, WM_QUIT, WPARAM(0), LPARAM(0));
            }
        }
        lc.join_handle.take()
    };
    if let Some(h) = stale_handle
        && h.thread().id() != std::thread::current().id()
    {
        let _ = h.join();
    }

    let mut lc = LIFECYCLE.lock().unwrap_or_else(|e| e.into_inner());
    if lc.want_running && lc.join_handle.is_some() {
        return true;
    }
    lc.want_running = true;
    match std::thread::Builder::new()
        .name("airhand-flow-winhook".into())
        .spawn(move || {
            struct ReleaseGuard;
            impl Drop for ReleaseGuard {
                fn drop(&mut self) {
                    release_remote_capture(None);
                }
            }
            let _release_guard = ReleaseGuard;

            crate::host::dpi_aware(|| unsafe {
                let tid = GetCurrentThreadId();
                let mut msg = MSG::default();
                let _ = PeekMessageW(&mut msg, None, 0, 0, PM_NOREMOVE);

                LOCAL_TX.with(|cell| *cell.borrow_mut() = Some(tx));

                let hmod: HINSTANCE = GetModuleHandleW(PCWSTR::null())
                    .map(Into::into)
                    .unwrap_or_default();
                ensure_helper_class(hmod);

                // 1x1 non-activating layered blank-cursor anchor window (no WS_EX_TRANSPARENT so
                // WM_SETCURSOR hides the local cursor cleanly when parked over it).
                let helper_hwnd: HWND = CreateWindowExW(
                    WS_EX_NOACTIVATE | WS_EX_TOOLWINDOW | WS_EX_TOPMOST | WS_EX_LAYERED,
                    HELPER_CLASS,
                    w!("AirhandFlowAnchor"),
                    WS_POPUP,
                    -32000,
                    -32000,
                    1,
                    1,
                    None,
                    None,
                    Some(hmod),
                    None,
                )
                .unwrap_or_default();
                if !helper_hwnd.0.is_null() {
                    let _ = SetLayeredWindowAttributes(helper_hwnd, COLORREF(0), 1, LWA_ALPHA);
                }

                let mh: Result<HHOOK, _> =
                    SetWindowsHookExW(WH_MOUSE_LL, Some(mouse_hook_proc), Some(hmod), 0);
                let kh: Result<HHOOK, _> =
                    SetWindowsHookExW(WH_KEYBOARD_LL, Some(kb_hook_proc), Some(hmod), 0);
                let (mh, kh) = match (mh, kh) {
                    (Ok(m), Ok(k)) => (m, k),
                    (m_res, k_res) => {
                        warn!("Windows Flow 2.0 hook installation failed");
                        if let Ok(h) = m_res {
                            let _ = UnhookWindowsHookEx(h);
                        }
                        if let Ok(h) = k_res {
                            let _ = UnhookWindowsHookEx(h);
                        }
                        if !helper_hwnd.0.is_null() {
                            let _ = DestroyWindow(helper_hwnd);
                        }
                        LOCAL_TX.with(|cell| *cell.borrow_mut() = None);
                        LIFECYCLE.lock().unwrap_or_else(|e| e.into_inner()).want_running = false;
                        return;
                    }
                };

                let should_run = {
                    let mut lc = LIFECYCLE.lock().unwrap_or_else(|e| e.into_inner());
                    if !lc.want_running {
                        false
                    } else {
                        lc.tid = tid;
                        lc.helper_hwnd = helper_hwnd.0 as isize;
                        true
                    }
                };

                if should_run {
                    info!("Windows Flow 2.0 low-level hooks installed");
                    if REMOTE_CAPTURED.load(Ordering::Acquire) && !helper_hwnd.0.is_null() {
                        let _ = PostMessageW(
                            Some(helper_hwnd),
                            WM_FLOW_SET_CAPTURE,
                            WPARAM(1),
                            LPARAM(0),
                        );
                    }
                    while GetMessageW(&mut msg, None, 0, 0).into() {
                        let _ = TranslateMessage(&msg);
                        DispatchMessageW(&msg);
                    }
                }

                {
                    let mut lc = LIFECYCLE.lock().unwrap_or_else(|e| e.into_inner());
                    if lc.tid == tid {
                        lc.tid = 0;
                    }
                    if lc.helper_hwnd == helper_hwnd.0 as isize {
                        lc.helper_hwnd = 0;
                    }
                }
                let _ = UnhookWindowsHookEx(mh);
                let _ = UnhookWindowsHookEx(kh);
                if !helper_hwnd.0.is_null() {
                    let _ = DestroyWindow(helper_hwnd);
                }
                LOCAL_TX.with(|cell| *cell.borrow_mut() = None);
                debug!("Windows Flow 2.0 low-level hooks uninstalled");
            });
        }) {
        Ok(handle) => {
            lc.join_handle = Some(handle);
            true
        }
        Err(e) => {
            warn!("failed to spawn Windows Flow 2.0 hook thread: {e}");
            lc.want_running = false;
            false
        }
    }
}

pub fn stop() {
    release_remote_capture(None);
    let handle = {
        let mut lc = LIFECYCLE.lock().unwrap_or_else(|e| e.into_inner());
        lc.want_running = false;
        if lc.tid != 0 {
            unsafe {
                let _ = PostThreadMessageW(lc.tid, WM_QUIT, WPARAM(0), LPARAM(0));
            }
        }
        lc.join_handle.take()
    };
    if let Some(h) = handle
        && h.thread().id() != std::thread::current().id()
    {
        let _ = h.join();
    }
    release_remote_capture(None);
}
