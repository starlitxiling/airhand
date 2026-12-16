//! Windows 控制端系统快捷键拦截（`WH_KEYBOARD_LL`）。
//!
//! Windows 窗口模式下，WebView2 无法通过 Keyboard Lock API 拦下系统的 `Win + 方向键`
//! （窗口贴靠 Snap、最大化、最小化）：按下后 DWM/Explorer 会先一步拦截并移动/缩放本地
//! Airhand 控制台窗口，远端完全收不到组合键。
//!
//! 这里在控制端窗口获得焦点且正在操作远程画面时，在独立消息循环线程（`airhand-win-keytap`）上
//! 安装 `WH_KEYBOARD_LL`：
//! * 忽略带 `LLKHF_INJECTED | LLKHF_LOWER_IL_INJECTED` 标志的注入按键，只跟踪物理 `LWin`/`RWin` 状态；
//! * 仅在纯 `Win` + 方向键（未同时按住 Ctrl / Alt / Shift）时返回 `LRESULT(1)` 吞掉本机窗口贴靠动作，
//!   保留 `Win+Ctrl+←/→`（切换本机虚拟桌面）、`Win+Shift+←/→`（跨屏移窗）等其它组合；
//! * 记录被拦截的键位掩码（`AtomicU8`），松开顺序为"先松 Win、再松方向键"时仍会正确匹配并吞掉孤立 KeyUp，
//!   长按自动重复时吞掉本机重复事件且不重复下发 down；
//! * 回调里只做原子操作与无锁 `mpsc::Sender::send`，通过独立转发线程（`airhand-win-keyemit`）在钩子回调之外
//!   先注入一次未分配虚拟键 `0xFF` 的抬起事件（`SendInput` + `KEYEVENTF_KEYUP`），打断 Windows Explorer 的
//!   "单按 Win 弹开始菜单"判定（防止松开 `Win` 时弹出本机开始菜单），再向控制台发送与 macOS 完全一致的
//!   `"mac-native-key"` 事件，前端无需任何改动即可转发给被控端；
//! * 关闭控制台或退出程序时向消息循环投递 `WM_QUIT`、卸载钩子并清理全部状态。

use std::cell::RefCell;
use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};
use std::sync::{Mutex, mpsc};

use serde::Serialize;
use tauri::{AppHandle, Emitter};
use tracing::{info, warn};
use windows::Win32::Foundation::{HINSTANCE, LPARAM, LRESULT, WPARAM};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Threading::GetCurrentThreadId;
use windows::Win32::UI::Input::KeyboardAndMouse::{
    GetAsyncKeyState, INPUT, INPUT_0, INPUT_KEYBOARD, KEYBDINPUT, KEYEVENTF_KEYUP, SendInput,
    VIRTUAL_KEY, VK_CAPITAL, VK_CONTROL, VK_DOWN, VK_LEFT, VK_LWIN, VK_MENU, VK_RIGHT, VK_RWIN,
    VK_SHIFT, VK_UP,
};
use windows::Win32::UI::WindowsAndMessaging::{
    CallNextHookEx, DispatchMessageW, GetMessageW, HC_ACTION, HHOOK, KBDLLHOOKSTRUCT,
    LLKHF_INJECTED, LLKHF_LOWER_IL_INJECTED, MSG, PM_NOREMOVE, PeekMessageW, PostThreadMessageW,
    SetWindowsHookExW, TranslateMessage, UnhookWindowsHookEx, WH_KEYBOARD_LL, WM_KEYDOWN, WM_KEYUP,
    WM_QUIT, WM_SYSKEYDOWN, WM_SYSKEYUP,
};
use windows::core::PCWSTR;

use crate::CONSOLE;

const VK_CAPITAL_CODE: u32 = 0x14;
const VK_LEFT_CODE: u32 = 0x25;
const VK_UP_CODE: u32 = 0x26;
const VK_RIGHT_CODE: u32 = 0x27;
const VK_DOWN_CODE: u32 = 0x28;
const VK_LWIN_CODE: u32 = 0x5B;
const VK_RWIN_CODE: u32 = 0x5C;
/// Windows 未分配虚拟键码：配合 `KEYEVENTF_KEYUP` 发送以抑制松开 `Win` 时弹出本机开始菜单
const VK_START_MENU_MASK: u16 = 0xFF;

const _: () = {
    assert!(VK_CAPITAL_CODE == VK_CAPITAL.0 as u32);
    assert!(VK_LEFT_CODE == VK_LEFT.0 as u32);
    assert!(VK_UP_CODE == VK_UP.0 as u32);
    assert!(VK_RIGHT_CODE == VK_RIGHT.0 as u32);
    assert!(VK_DOWN_CODE == VK_DOWN.0 as u32);
    assert!(VK_LWIN_CODE == VK_LWIN.0 as u32);
    assert!(VK_RWIN_CODE == VK_RWIN.0 as u32);
};

const MOD_LWIN: u8 = 1 << 0;
const MOD_RWIN: u8 = 1 << 1;
const MOD_OTHER: u8 = 1 << 2;
const BIT_CAPS: u8 = 1 << 4;

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct NativeKeyEvent {
    pub code: &'static str,
    pub down: bool,
    pub modifier: Option<&'static str>,
}

static WINDOW_FOCUSED: AtomicBool = AtomicBool::new(false);
static FRONTEND_ACTIVE: AtomicBool = AtomicBool::new(false);
static TAP_RUNNING: AtomicBool = AtomicBool::new(false);
/// 位掩码：0=ArrowLeft, 1=ArrowRight, 2=ArrowDown, 3=ArrowUp
static SWALLOWED: AtomicU8 = AtomicU8::new(0);
/// 位掩码：0=LWin, 1=RWin（仅记录非注入物理按键状态）
static WIN_HELD: AtomicU8 = AtomicU8::new(0);
static FOCUSED_LABEL: Mutex<Option<String>> = Mutex::new(None);
static HOOK_THREAD_ID: Mutex<Option<u32>> = Mutex::new(None);

thread_local! {
    static HOOK_TX: RefCell<Option<mpsc::Sender<NativeKeyEvent>>> = const { RefCell::new(None) };
}

fn classify_arrow(vk_code: u32) -> Option<(u8, &'static str)> {
    match vk_code {
        VK_LEFT_CODE => Some((1 << 0, "ArrowLeft")),
        VK_RIGHT_CODE => Some((1 << 1, "ArrowRight")),
        VK_DOWN_CODE => Some((1 << 2, "ArrowDown")),
        VK_UP_CODE => Some((1 << 3, "ArrowUp")),
        _ => None,
    }
}

/// 更新物理 `LWin` / `RWin` 按下状态；若是 Win 键则返回 `true`。
fn update_win_state(vk_code: u32, down: bool, win_held: &AtomicU8) -> bool {
    let bit = match vk_code {
        VK_LWIN_CODE => MOD_LWIN,
        VK_RWIN_CODE => MOD_RWIN,
        _ => return false,
    };
    if down {
        win_held.fetch_or(bit, Ordering::AcqRel);
    } else {
        win_held.fetch_and(!bit, Ordering::AcqRel);
    }
    true
}

/// 仅当按住 `LWin` 或 `RWin` 且未按住 Ctrl / Alt / Shift 时返回对应 DOM 修饰键名。
fn win_modifier(mods: u8) -> Option<&'static str> {
    if (mods & MOD_OTHER) != 0 {
        return None;
    }
    if (mods & MOD_LWIN) != 0 {
        Some("MetaLeft")
    } else if (mods & MOD_RWIN) != 0 {
        Some("MetaRight")
    } else {
        None
    }
}

/// 纯逻辑判定：给定虚拟键码、按下/抬起、修饰键位掩码、拦截开关与已吞键位掩码，
/// 返回 `(是否吞掉本机事件, 要转发给远端的事件)`。
fn decide_key(
    vk_code: u32,
    down: bool,
    mods: u8,
    capture_enabled: bool,
    swallowed: &AtomicU8,
) -> (bool, Option<NativeKeyEvent>) {
    // 纯 CapsLock：远程操作期间吞掉本机 CapsLock（防止本机 Windows 灯态跟着翻转），
    // 并保留按下 / 长按重复 / 抬起时序转发给远端（供 macOS 精准区分短按切中英 vs 长按切大写锁定）。
    if vk_code == VK_CAPITAL_CODE {
        if !down {
            if (swallowed.fetch_and(!BIT_CAPS, Ordering::AcqRel) & BIT_CAPS) != 0 {
                return (
                    true,
                    Some(NativeKeyEvent {
                        code: "CapsLock",
                        down: false,
                        modifier: None,
                    }),
                );
            }
            return (false, None);
        }
        if !capture_enabled {
            return (false, None);
        }
        if mods != 0 {
            if (swallowed.load(Ordering::Acquire) & BIT_CAPS) != 0 {
                return (true, None);
            }
            return (false, None);
        }
        swallowed.fetch_or(BIT_CAPS, Ordering::AcqRel);
        return (
            true,
            Some(NativeKeyEvent {
                code: "CapsLock",
                down: true,
                modifier: None,
            }),
        );
    }

    let Some((bit, code)) = classify_arrow(vk_code) else {
        return (false, None);
    };
    if !down {
        if (swallowed.fetch_and(!bit, Ordering::AcqRel) & bit) != 0 {
            return (
                true,
                Some(NativeKeyEvent {
                    code,
                    down: false,
                    modifier: None,
                }),
            );
        }
        return (false, None);
    }
    if !capture_enabled {
        return (false, None);
    }
    let Some(modifier) = win_modifier(mods) else {
        return (false, None);
    };
    let prev = swallowed.fetch_or(bit, Ordering::AcqRel);
    if (prev & bit) != 0 {
        // 长按自动重复时吞掉本机事件，避免重复触发窗口贴靠或重复下发 down
        return (true, None);
    }
    (
        true,
        Some(NativeKeyEvent {
            code,
            down: true,
            modifier: Some(modifier),
        }),
    )
}

fn is_async_key_down(vk: VIRTUAL_KEY) -> bool {
    unsafe { GetAsyncKeyState(i32::from(vk.0)) < 0 }
}

fn read_modifiers() -> u8 {
    let mut win = WIN_HELD.load(Ordering::Acquire);
    // 若在 UAC / 安全桌面期间松开了 Win 键导致漏收 KeyUp，利用 GetAsyncKeyState 自动纠正
    if (win & MOD_LWIN) != 0 && !is_async_key_down(VK_LWIN) {
        WIN_HELD.fetch_and(!MOD_LWIN, Ordering::AcqRel);
        win &= !MOD_LWIN;
    }
    if (win & MOD_RWIN) != 0 && !is_async_key_down(VK_RWIN) {
        WIN_HELD.fetch_and(!MOD_RWIN, Ordering::AcqRel);
        win &= !MOD_RWIN;
    }
    let other =
        is_async_key_down(VK_CONTROL) || is_async_key_down(VK_MENU) || is_async_key_down(VK_SHIFT);
    win | if other { MOD_OTHER } else { 0 }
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
            if !injected {
                crate::host::automation::idle::record_physical_input();
                if update_win_state(kb.vkCode, down, &WIN_HELD) {
                    return unsafe { CallNextHookEx(None, code, wparam, lparam) };
                }
                if kb.vkCode == VK_CAPITAL_CODE || classify_arrow(kb.vkCode).is_some() {
                    let capture = !crate::flow::is_remote_captured()
                        && WINDOW_FOCUSED.load(Ordering::Acquire)
                        && FRONTEND_ACTIVE.load(Ordering::Acquire);
                    let mods = if down && capture { read_modifiers() } else { 0 };
                    let (swallow, emit) = decide_key(kb.vkCode, down, mods, capture, &SWALLOWED);
                    if let Some(ev) = emit {
                        HOOK_TX.with(|cell| {
                            if let Ok(slot) = cell.try_borrow()
                                && let Some(tx) = slot.as_ref()
                            {
                                let _ = tx.send(ev);
                            }
                        });
                    }
                    if swallow {
                        return LRESULT(1);
                    }
                }
            }
        }
    }
    unsafe { CallNextHookEx(None, code, wparam, lparam) }
}

/// 控制台或弹出窗口焦点变化时调用。
pub fn set_window_focused(label: &str, focused: bool) {
    let mut current = FOCUSED_LABEL.lock().unwrap_or_else(|e| e.into_inner());
    if focused {
        *current = Some(label.to_owned());
        WINDOW_FOCUSED.store(true, Ordering::Release);
    } else if current.as_deref() == Some(label) {
        *current = None;
        WINDOW_FOCUSED.store(false, Ordering::Release);
        SWALLOWED.store(0, Ordering::Release);
    }
}

/// 前端告知当前是否有活跃且可交互的远程会话画面。
pub fn set_frontend_active(app: &AppHandle, active: bool) {
    FRONTEND_ACTIVE.store(active, Ordering::Release);
    if active {
        ensure_started(app);
    } else {
        SWALLOWED.store(0, Ordering::Release);
    }
}

/// 停止事件拦截线程（关闭控制台、切回被控端或退出程序时调用）。
pub fn stop() {
    FRONTEND_ACTIVE.store(false, Ordering::Release);
    WINDOW_FOCUSED.store(false, Ordering::Release);
    SWALLOWED.store(0, Ordering::Release);
    WIN_HELD.store(0, Ordering::Release);
    *FOCUSED_LABEL.lock().unwrap_or_else(|e| e.into_inner()) = None;
    let tid = HOOK_THREAD_ID
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .take();
    if let Some(tid) = tid {
        unsafe {
            let _ = PostThreadMessageW(tid, WM_QUIT, WPARAM(0), LPARAM(0));
        }
    }
}

fn start_menu_mask_input() -> INPUT {
    INPUT {
        r#type: INPUT_KEYBOARD,
        Anonymous: INPUT_0 {
            ki: KEYBDINPUT {
                wVk: VIRTUAL_KEY(VK_START_MENU_MASK),
                wScan: 0,
                dwFlags: KEYEVENTF_KEYUP,
                time: 0,
                dwExtraInfo: 0,
            },
        },
    }
}

/// 注入一次未分配虚拟键 `0xFF` 的抬起事件，打断 Windows Explorer 的"单按 Win 弹开始菜单"判定。
///
/// 当 `Win + 方向键` 的方向键被钩子吞掉时，Explorer 仅观察到 `Win` 按下与松开，会在松开时弹出本机开始菜单；
/// 在 `Win` 仍按住期间由转发线程（低级键盘钩子回调之外）发送一次 `VK 0xFF` 抬起事件即可抑制菜单弹出。
/// `SendInput` 会自动附带 `LLKHF_INJECTED`，本钩子会直接放行；`0xFF` 为未分配键码，对前台应用无副作用。
fn mask_start_menu() {
    let _synth = crate::host::automation::idle::begin_synthetic();
    let input = start_menu_mask_input();
    let sent = unsafe { SendInput(&[input], std::mem::size_of::<INPUT>() as i32) };
    if sent == 0 {
        tracing::debug!("SendInput(VK 0xFF) Start-menu mask returned 0");
    }
}

fn ensure_started(app: &AppHandle) {
    if TAP_RUNNING
        .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
        .is_err()
    {
        return;
    }
    let handle = app.clone();
    let (tx, rx) = mpsc::channel::<NativeKeyEvent>();

    // 事件转发线程：在 WH_KEYBOARD_LL 回调之外抑制开始菜单并发 Tauri 事件，避免阻塞系统低级键盘钩子
    if let Err(e) = std::thread::Builder::new()
        .name("airhand-win-keyemit".into())
        .spawn(move || {
            while let Ok(ev) = rx.recv() {
                if ev.down && ev.modifier.is_some() {
                    mask_start_menu();
                }
                if let Err(err) = handle.emit_to(CONSOLE, "mac-native-key", &ev) {
                    tracing::debug!("dropping intercepted Windows shortcut: {err}");
                }
            }
        })
    {
        warn!("can't spawn Windows shortcut emitter thread: {e}");
        TAP_RUNNING.store(false, Ordering::Release);
        return;
    }

    if let Err(e) = std::thread::Builder::new()
        .name("airhand-win-keytap".into())
        .spawn(move || run_tap(tx))
    {
        warn!("can't spawn Windows shortcut hook thread: {e}");
        TAP_RUNNING.store(false, Ordering::Release);
    }
}

fn run_tap(tx: mpsc::Sender<NativeKeyEvent>) {
    // 先强制创建本线程的消息队列，确保 stop() 的 PostThreadMessageW(WM_QUIT) 不会因队列未就绪而失败
    let mut msg = MSG::default();
    unsafe {
        let _ = PeekMessageW(&mut msg, None, 0, 0, PM_NOREMOVE);
    }

    let hinstance = unsafe { GetModuleHandleW(PCWSTR::null()) }
        .ok()
        .map(|m| HINSTANCE(m.0));

    HOOK_TX.with(|cell| {
        *cell.borrow_mut() = Some(tx);
    });

    let hook: HHOOK =
        match unsafe { SetWindowsHookExW(WH_KEYBOARD_LL, Some(kb_hook_proc), hinstance, 0) } {
            Ok(h) => h,
            Err(e) => {
                warn!("can't install Windows WH_KEYBOARD_LL for Win+Arrow shortcuts: {e}");
                HOOK_TX.with(|cell| *cell.borrow_mut() = None);
                TAP_RUNNING.store(false, Ordering::Release);
                return;
            }
        };

    let tid = unsafe { GetCurrentThreadId() };
    let should_run = {
        let mut guard = HOOK_THREAD_ID.lock().unwrap_or_else(|e| e.into_inner());
        if FRONTEND_ACTIVE.load(Ordering::Acquire) {
            *guard = Some(tid);
            true
        } else {
            false
        }
    };

    if should_run {
        info!("Windows Win+Arrow shortcut hook started");
        while unsafe { GetMessageW(&mut msg, None, 0, 0) }.0 > 0 {
            unsafe {
                let _ = TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
        }
    }

    {
        let mut guard = HOOK_THREAD_ID.lock().unwrap_or_else(|e| e.into_inner());
        if *guard == Some(tid) {
            *guard = None;
        }
    }
    unsafe {
        let _ = UnhookWindowsHookEx(hook);
    }
    HOOK_TX.with(|cell| *cell.borrow_mut() = None);
    SWALLOWED.store(0, Ordering::Release);
    WIN_HELD.store(0, Ordering::Release);
    TAP_RUNNING.store(false, Ordering::Release);
    info!("Windows Win+Arrow shortcut hook stopped");
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tracks_physical_lwin_and_rwin_state() {
        let win_held = AtomicU8::new(0);

        assert!(update_win_state(VK_LWIN_CODE, true, &win_held));
        assert_eq!(win_held.load(Ordering::Acquire), MOD_LWIN);
        assert_eq!(
            win_modifier(win_held.load(Ordering::Acquire)),
            Some("MetaLeft")
        );

        assert!(update_win_state(VK_RWIN_CODE, true, &win_held));
        assert_eq!(win_held.load(Ordering::Acquire), MOD_LWIN | MOD_RWIN);
        assert_eq!(
            win_modifier(win_held.load(Ordering::Acquire)),
            Some("MetaLeft")
        );

        assert!(update_win_state(VK_LWIN_CODE, false, &win_held));
        assert_eq!(win_held.load(Ordering::Acquire), MOD_RWIN);
        assert_eq!(
            win_modifier(win_held.load(Ordering::Acquire)),
            Some("MetaRight")
        );

        assert!(update_win_state(VK_RWIN_CODE, false, &win_held));
        assert_eq!(win_held.load(Ordering::Acquire), 0);
        assert_eq!(win_modifier(win_held.load(Ordering::Acquire)), None);

        // 非 Win 键不改变状态
        assert!(!update_win_state(VK_LEFT_CODE, true, &win_held));
        assert_eq!(win_held.load(Ordering::Acquire), 0);
    }

    #[test]
    fn intercepts_win_arrows_and_handles_rollover_release() {
        let swallowed = AtomicU8::new(0);

        for (vk, expected_code) in [
            (VK_LEFT_CODE, "ArrowLeft"),
            (VK_RIGHT_CODE, "ArrowRight"),
            (VK_DOWN_CODE, "ArrowDown"),
            (VK_UP_CODE, "ArrowUp"),
        ] {
            // 未启用捕获时放行
            assert_eq!(
                decide_key(vk, true, MOD_LWIN, false, &swallowed),
                (false, None)
            );

            // 启用后拦截纯 LWin + 方向键
            assert_eq!(
                decide_key(vk, true, MOD_LWIN, true, &swallowed),
                (
                    true,
                    Some(NativeKeyEvent {
                        code: expected_code,
                        down: true,
                        modifier: Some("MetaLeft"),
                    })
                )
            );
            // 长按自动重复时吞掉本机，不重复下发 down
            assert_eq!(
                decide_key(vk, true, MOD_LWIN, true, &swallowed),
                (true, None)
            );
            // 先松开 Win（mods=0）甚至捕获已关闭，再松开方向键仍匹配并吞掉孤立 KeyUp
            assert_eq!(
                decide_key(vk, false, 0, false, &swallowed),
                (
                    true,
                    Some(NativeKeyEvent {
                        code: expected_code,
                        down: false,
                        modifier: None,
                    })
                )
            );
            // 再次收到未吞过的 KeyUp 时放行
            assert_eq!(decide_key(vk, false, 0, true, &swallowed), (false, None));
        }

        // 纯 RWin + Up
        assert_eq!(
            decide_key(VK_UP_CODE, true, MOD_RWIN, true, &swallowed),
            (
                true,
                Some(NativeKeyEvent {
                    code: "ArrowUp",
                    down: true,
                    modifier: Some("MetaRight"),
                })
            )
        );
        assert_eq!(
            decide_key(VK_UP_CODE, false, MOD_RWIN, true, &swallowed),
            (
                true,
                Some(NativeKeyEvent {
                    code: "ArrowUp",
                    down: false,
                    modifier: None,
                })
            )
        );
    }

    #[test]
    fn supports_simultaneous_arrow_rollover_and_passes_other_combos() {
        let swallowed = AtomicU8::new(0);

        // 同时按住两个方向键互不干扰
        assert_eq!(
            decide_key(VK_LEFT_CODE, true, MOD_LWIN, true, &swallowed),
            (
                true,
                Some(NativeKeyEvent {
                    code: "ArrowLeft",
                    down: true,
                    modifier: Some("MetaLeft"),
                })
            )
        );
        assert_eq!(
            decide_key(VK_UP_CODE, true, MOD_LWIN, true, &swallowed),
            (
                true,
                Some(NativeKeyEvent {
                    code: "ArrowUp",
                    down: true,
                    modifier: Some("MetaLeft"),
                })
            )
        );
        assert_eq!(
            decide_key(VK_LEFT_CODE, false, 0, true, &swallowed),
            (
                true,
                Some(NativeKeyEvent {
                    code: "ArrowLeft",
                    down: false,
                    modifier: None,
                })
            )
        );
        assert_eq!(
            decide_key(VK_UP_CODE, false, 0, true, &swallowed),
            (
                true,
                Some(NativeKeyEvent {
                    code: "ArrowUp",
                    down: false,
                    modifier: None,
                })
            )
        );

        // 带 Ctrl / Alt / Shift（如 Win+Ctrl+Left 切虚拟桌面、Win+Shift+Left 跨屏移窗）放行
        assert_eq!(
            decide_key(VK_LEFT_CODE, true, MOD_LWIN | MOD_OTHER, true, &swallowed),
            (false, None)
        );
        assert_eq!(
            decide_key(VK_RIGHT_CODE, true, MOD_RWIN | MOD_OTHER, true, &swallowed),
            (false, None)
        );
        // 无 Win 修饰键放行
        assert_eq!(
            decide_key(VK_LEFT_CODE, true, 0, true, &swallowed),
            (false, None)
        );
        assert_eq!(
            decide_key(VK_LEFT_CODE, true, MOD_OTHER, true, &swallowed),
            (false, None)
        );
        // 非方向键放行（如 Win+D / Win+E / Win+L）
        assert_eq!(
            decide_key(0x44, true, MOD_LWIN, true, &swallowed),
            (false, None)
        );
        assert_eq!(
            decide_key(0x45, true, MOD_LWIN, true, &swallowed),
            (false, None)
        );
        assert_eq!(
            decide_key(0x4C, true, MOD_LWIN, true, &swallowed),
            (false, None)
        );
    }

    #[test]
    fn builds_start_menu_mask_input() {
        let input = start_menu_mask_input();
        assert_eq!(input.r#type, INPUT_KEYBOARD);
        let ki = unsafe { input.Anonymous.ki };
        assert_eq!(ki.wVk, VIRTUAL_KEY(VK_START_MENU_MASK));
        assert_eq!(ki.wScan, 0);
        assert_eq!(ki.dwFlags, KEYEVENTF_KEYUP);
        assert_eq!(ki.time, 0);
        assert_eq!(ki.dwExtraInfo, 0);
    }

    #[test]
    fn intercepts_capslock_including_long_press_repeat_without_toggling_local_led() {
        let swallowed = AtomicU8::new(0);
        // 未激活远程捕获时放行
        assert_eq!(
            decide_key(VK_CAPITAL_CODE, true, 0, false, &swallowed),
            (false, None)
        );
        // 激活时拦截纯 CapsLock 按下
        assert_eq!(
            decide_key(VK_CAPITAL_CODE, true, 0, true, &swallowed),
            (
                true,
                Some(NativeKeyEvent {
                    code: "CapsLock",
                    down: true,
                    modifier: None,
                })
            )
        );
        // 长按自动重复时仍吞掉本机并透传 down，让 macOS 侧实时识别长按 >=450ms
        assert_eq!(
            decide_key(VK_CAPITAL_CODE, true, 0, true, &swallowed),
            (
                true,
                Some(NativeKeyEvent {
                    code: "CapsLock",
                    down: true,
                    modifier: None,
                })
            )
        );
        // 松开时即使捕获已关也成对吞掉并转发 up
        assert_eq!(
            decide_key(VK_CAPITAL_CODE, false, 0, false, &swallowed),
            (
                true,
                Some(NativeKeyEvent {
                    code: "CapsLock",
                    down: false,
                    modifier: None,
                })
            )
        );
        // 再次收到孤立 up 放行
        assert_eq!(
            decide_key(VK_CAPITAL_CODE, false, 0, true, &swallowed),
            (false, None)
        );
    }
}
