//! macOS 控制端系统快捷键拦截（`CGEventTap`）。
//!
//! macOS 桌面版的 WKWebView 不支持 Keyboard Lock API：
//! * 按下 `Control + 方向键`（切换桌面空间 `Ctrl+←/→`、调度中心 `Ctrl+↑`、应用程序窗口 `Ctrl+↓`）或
//!   `Control + Space`（切换本机输入法）时，系统会先一步吞掉事件并操作本机桌面，控制端网页完全收不到 `keydown`；
//! * 按下 `Command + W/Q/H/M` 时，系统/AppKit 会直接关闭、退出、隐藏或最小化本机 Airhand 控制台窗口。
//!
//! 这里在控制端窗口获得焦点且正在操作远程画面时，通过 `kCGHIDEventTap`（无权限时回退
//! `kCGSessionEventTap`）在 WindowServer 符号热键与菜单快捷键之前拦下上述组合键，吞掉本机动作，
//! 再经由异步通道把按键事件转发给控制台前端，从而发往被控端。
//!
//! * 仅拦截纯 `Control` + 方向键 / `Space`，以及纯 `Command` + `W / Q / H / M`，不干扰本机 `Cmd+Tab` / `Cmd+Space`；
//! * 记录被拦截的键位掩码，松开顺序为"先松修饰键、再松主键"时仍会正确匹配并吞掉孤立的 KeyUp；
//! * 回调里只做原子读和无锁发通道，不在事件回调里触碰 Tauri IPC 锁，避免触发 macOS 超时停用；
//! * 关闭控制台、切回被控端或退出程序时停止 RunLoop 并释放全部 CoreFoundation 对象。

use std::ffi::c_void;
use std::sync::atomic::{AtomicBool, AtomicPtr, AtomicU16, Ordering};
use std::sync::{Mutex, mpsc};

use serde::Serialize;
use tauri::{AppHandle, Emitter};
use tracing::{info, warn};

use crate::CONSOLE;

#[link(name = "CoreGraphics", kind = "framework")]
unsafe extern "C" {
    fn CGEventTapCreate(
        tap: u32,
        place: u32,
        options: u32,
        events_of_interest: u64,
        callback: CGEventTapCallBack,
        user_info: *mut c_void,
    ) -> *mut c_void;
    fn CGEventTapEnable(tap: *mut c_void, enable: bool);
    fn CGEventGetFlags(event: *mut c_void) -> u64;
    fn CGEventGetIntegerValueField(event: *mut c_void, field: u32) -> i64;
}

#[link(name = "CoreFoundation", kind = "framework")]
unsafe extern "C" {
    fn CFMachPortCreateRunLoopSource(
        allocator: *const c_void,
        port: *mut c_void,
        order: isize,
    ) -> *mut c_void;
    fn CFMachPortInvalidate(port: *mut c_void);
    fn CFRunLoopGetCurrent() -> *mut c_void;
    fn CFRunLoopAddSource(rl: *mut c_void, source: *mut c_void, mode: *const c_void);
    fn CFRunLoopRemoveSource(rl: *mut c_void, source: *mut c_void, mode: *const c_void);
    fn CFRunLoopRun();
    fn CFRunLoopStop(rl: *mut c_void);
    fn CFRelease(cf: *const c_void);
    fn CFRetain(cf: *const c_void) -> *const c_void;
    static kCFRunLoopCommonModes: *const c_void;
}

type CGEventTapCallBack = unsafe extern "C" fn(
    proxy: *mut c_void,
    event_type: u32,
    event: *mut c_void,
    user_info: *mut c_void,
) -> *mut c_void;

const CG_HID_EVENT_TAP: u32 = 0;
const CG_SESSION_EVENT_TAP: u32 = 1;
const CG_HEAD_INSERT_EVENT_TAP: u32 = 0;
const CG_EVENT_TAP_OPTION_DEFAULT: u32 = 0;

const CG_EVENT_KEY_DOWN: u32 = 10;
const CG_EVENT_KEY_UP: u32 = 11;
const CG_EVENT_TAP_DISABLED_BY_TIMEOUT: u32 = 0xFFFF_FFFE;
const CG_EVENT_TAP_DISABLED_BY_USER_INPUT: u32 = 0xFFFF_FFFF;

const CG_KEYBOARD_EVENT_AUTOREPEAT: u32 = 8;
const CG_KEYBOARD_EVENT_KEYCODE: u32 = 9;
const CG_EVENT_SOURCE_USER_DATA: u32 = 42;

const FLAG_SHIFT: u64 = 0x0002_0000;
const FLAG_CONTROL: u64 = 0x0004_0000;
const FLAG_OPTION: u64 = 0x0008_0000;
const FLAG_COMMAND: u64 = 0x0010_0000;
const DEVICE_LCTL_MASK: u64 = 0x0000_0001;
const DEVICE_RCTL_MASK: u64 = 0x0000_2000;
const DEVICE_LCMD_MASK: u64 = 0x0000_0008;
const DEVICE_RCMD_MASK: u64 = 0x0000_0010;

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct NativeKeyEvent {
    pub code: &'static str,
    pub down: bool,
    pub modifier: Option<&'static str>,
}

/// 仅在线程内转发的拦截事件，携带事件捕获时刻原子快照的聚焦窗口 label，
/// 防止快速切换 `popout-app-*` 与 `console` 时异步投递错路由快捷键。
#[derive(Debug, Clone, PartialEq, Eq)]
struct RoutedKeyEvent {
    source_label: String,
    bit: u16,
    keycode: u16,
    event: NativeKeyEvent,
}

struct SendPtr(*mut c_void);
unsafe impl Send for SendPtr {}

struct TapContext {
    port: AtomicPtr<c_void>,
    tx: mpsc::Sender<RoutedKeyEvent>,
}

static WINDOW_FOCUSED: AtomicBool = AtomicBool::new(false);
static FRONTEND_ACTIVE: AtomicBool = AtomicBool::new(false);
static TAP_RUNNING: AtomicBool = AtomicBool::new(false);
/// 位掩码：0=ArrowLeft, 1=ArrowRight, 2=ArrowDown, 3=ArrowUp, 4=KeyW, 5=KeyQ, 6=KeyH, 7=KeyM, 8=Space
static SWALLOWED: AtomicU16 = AtomicU16::new(0);
/// 真正已向控制台前端派发过 KeyDown 的位掩码，确保焦点切换时不会丢 KeyUp 或发孤立 KeyUp
static EMITTED_DOWN: AtomicU16 = AtomicU16::new(0);
static FOCUSED_LABEL: Mutex<Option<String>> = Mutex::new(None);
static RUN_LOOP: Mutex<Option<SendPtr>> = Mutex::new(None);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RequiredModifier {
    Control,
    Command,
}

fn classify_key(keycode: u16) -> Option<(u16, &'static str, RequiredModifier)> {
    match keycode {
        0x7B => Some((1 << 0, "ArrowLeft", RequiredModifier::Control)),
        0x7C => Some((1 << 1, "ArrowRight", RequiredModifier::Control)),
        0x7D => Some((1 << 2, "ArrowDown", RequiredModifier::Control)),
        0x7E => Some((1 << 3, "ArrowUp", RequiredModifier::Control)),
        0x31 => Some((1 << 8, "Space", RequiredModifier::Control)),
        0x0D => Some((1 << 4, "KeyW", RequiredModifier::Command)),
        0x0C => Some((1 << 5, "KeyQ", RequiredModifier::Command)),
        0x04 => Some((1 << 6, "KeyH", RequiredModifier::Command)),
        0x2E => Some((1 << 7, "KeyM", RequiredModifier::Command)),
        _ => None,
    }
}

fn is_pure_control(flags: u64) -> bool {
    (flags & FLAG_CONTROL) != 0 && (flags & (FLAG_COMMAND | FLAG_OPTION | FLAG_SHIFT)) == 0
}

fn is_pure_command(flags: u64) -> bool {
    (flags & FLAG_COMMAND) != 0 && (flags & (FLAG_CONTROL | FLAG_OPTION | FLAG_SHIFT)) == 0
}

fn ctrl_side(flags: u64) -> &'static str {
    if (flags & DEVICE_RCTL_MASK) != 0 && (flags & DEVICE_LCTL_MASK) == 0 {
        "ControlRight"
    } else {
        "ControlLeft"
    }
}

fn cmd_side(flags: u64) -> &'static str {
    if (flags & DEVICE_RCMD_MASK) != 0 && (flags & DEVICE_LCMD_MASK) == 0 {
        "MetaRight"
    } else {
        "MetaLeft"
    }
}

/// 纯逻辑判定：给定键事件、当前拦截开关与已吞键位掩码，返回 `(是否吞掉本机事件, (键位掩码, 要转发给远端的事件))`。
fn decide_key_with_bit(
    keycode: u16,
    down: bool,
    repeat: bool,
    flags: u64,
    capture_enabled: bool,
    swallowed: &AtomicU16,
) -> (bool, Option<(u16, NativeKeyEvent)>) {
    let Some((bit, code, required)) = classify_key(keycode) else {
        return (false, None);
    };
    if !down {
        if (swallowed.fetch_and(!bit, Ordering::AcqRel) & bit) != 0 {
            return (
                true,
                Some((
                    bit,
                    NativeKeyEvent {
                        code,
                        down: false,
                        modifier: None,
                    },
                )),
            );
        }
        return (false, None);
    }
    if !capture_enabled {
        return (false, None);
    }
    let modifier = match required {
        RequiredModifier::Control if is_pure_control(flags) => ctrl_side(flags),
        RequiredModifier::Command if is_pure_command(flags) => cmd_side(flags),
        _ => return (false, None),
    };
    let prev = swallowed.fetch_or(bit, Ordering::AcqRel);
    if repeat && (prev & bit) != 0 {
        // 长按自动重复时吞掉本机事件，避免重复触发桌面切换或关闭窗口
        return (true, None);
    }
    (
        true,
        Some((
            bit,
            NativeKeyEvent {
                code,
                down: true,
                modifier: Some(modifier),
            },
        )),
    )
}

#[cfg(test)]
fn decide_key(
    keycode: u16,
    down: bool,
    repeat: bool,
    flags: u64,
    capture_enabled: bool,
    swallowed: &AtomicU16,
) -> (bool, Option<NativeKeyEvent>) {
    let (swallow, ev) = decide_key_with_bit(keycode, down, repeat, flags, capture_enabled, swallowed);
    (swallow, ev.map(|(_, e)| e))
}

/// 在真正向控制台派发前二次校验：KeyDown 必须仍聚焦于捕获时刻的同一窗口且该窗口允许捕获该键；
/// KeyUp 仅在对应的 KeyDown 确实曾被派发时放行，避免焦点切换途中误派发或残留按键。
fn should_emit_routed(
    routed: &RoutedKeyEvent,
    current_focused: Option<&str>,
    frontend_active: bool,
    emitted_down_mask: &AtomicU16,
) -> bool {
    if routed.event.down {
        let same_focus =
            frontend_active && current_focused == Some(routed.source_label.as_str());
        if same_focus && captures_key(&routed.source_label, routed.keycode) {
            emitted_down_mask.fetch_or(routed.bit, Ordering::AcqRel);
            true
        } else {
            false
        }
    } else {
        (emitted_down_mask.fetch_and(!routed.bit, Ordering::AcqRel) & routed.bit) != 0
    }
}

fn current_focused_label() -> Option<String> {
    FOCUSED_LABEL
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clone()
}

unsafe extern "C" fn tap_callback(
    _proxy: *mut c_void,
    event_type: u32,
    event: *mut c_void,
    user_info: *mut c_void,
) -> *mut c_void {
    if user_info.is_null() {
        return event;
    }
    let ctx = unsafe { &*(user_info as *const TapContext) };
    if event_type == CG_EVENT_TAP_DISABLED_BY_TIMEOUT
        || event_type == CG_EVENT_TAP_DISABLED_BY_USER_INPUT
    {
        let port = ctx.port.load(Ordering::Acquire);
        if !port.is_null() {
            unsafe { CGEventTapEnable(port, true) };
        }
        return event;
    }
    if event_type != CG_EVENT_KEY_DOWN && event_type != CG_EVENT_KEY_UP {
        return event;
    }
    let user_data = unsafe { CGEventGetIntegerValueField(event, CG_EVENT_SOURCE_USER_DATA) };
    if user_data == crate::host::privacy::macos::AIRHAND_INJECTED_TAG {
        // 远端控制本机注入的快捷键（Cmd+W/Q/H/M、Ctrl+方向键）属于本机作为被控端收到的操作，
        // 绝不能被本机正聚焦的控制台窗口吞掉或转发给第三台机器
        return event;
    }
    crate::host::automation::idle::record_physical_input();
    let keycode = unsafe { CGEventGetIntegerValueField(event, CG_KEYBOARD_EVENT_KEYCODE) } as u16;
    let repeat = unsafe { CGEventGetIntegerValueField(event, CG_KEYBOARD_EVENT_AUTOREPEAT) } != 0;
    let flags = unsafe { CGEventGetFlags(event) };
    let (source_label, capture) = if !crate::flow::is_remote_captured()
        && WINDOW_FOCUSED.load(Ordering::Acquire)
        && FRONTEND_ACTIVE.load(Ordering::Acquire)
    {
        let focused = FOCUSED_LABEL.lock().unwrap_or_else(|e| e.into_inner());
        let enabled = focused.as_deref().is_some_and(|label| captures_key(label, keycode));
        (focused.clone(), enabled)
    } else {
        (None, false)
    };
    let (swallow, emit) = decide_key_with_bit(
        keycode,
        event_type == CG_EVENT_KEY_DOWN,
        repeat,
        flags,
        capture,
        &SWALLOWED,
    );
    if let Some((bit, ev)) = emit {
        let target = if ev.down {
            source_label
        } else {
            Some(source_label.unwrap_or_default())
        };
        if let Some(source_label) = target {
            let _ = ctx.tx.send(RoutedKeyEvent {
                source_label,
                bit,
                keycode,
                event: ev,
            });
        }
    }
    if swallow {
        std::ptr::null_mut()
    } else {
        event
    }
}

fn captures_key(label: &str, keycode: u16) -> bool {
    !label.starts_with(crate::popout::APP_PREFIX) || keycode == 0x31
}

/// 控制台或弹出窗口焦点变化时调用。
pub fn set_window_focused(label: &str, focused: bool) {
    let mut current = FOCUSED_LABEL.lock().unwrap_or_else(|e| e.into_inner());
    if focused {
        if current.as_deref() != Some(label) {
            SWALLOWED.store(0, Ordering::Release);
            EMITTED_DOWN.store(0, Ordering::Release);
            *current = Some(label.to_owned());
        }
        WINDOW_FOCUSED.store(true, Ordering::Release);
    } else if current.as_deref() == Some(label) {
        *current = None;
        WINDOW_FOCUSED.store(false, Ordering::Release);
        SWALLOWED.store(0, Ordering::Release);
        EMITTED_DOWN.store(0, Ordering::Release);
    }
}

/// 前端告知当前是否有活跃且可交互的远程会话画面。
pub fn set_frontend_active(app: &AppHandle, active: bool) {
    FRONTEND_ACTIVE.store(active, Ordering::Release);
    if active {
        ensure_started(app);
    } else {
        SWALLOWED.store(0, Ordering::Release);
        EMITTED_DOWN.store(0, Ordering::Release);
    }
}

/// 停止事件拦截线程（关闭控制台、切回被控端或退出程序时调用）。
pub fn stop() {
    FRONTEND_ACTIVE.store(false, Ordering::Release);
    WINDOW_FOCUSED.store(false, Ordering::Release);
    SWALLOWED.store(0, Ordering::Release);
    EMITTED_DOWN.store(0, Ordering::Release);
    *FOCUSED_LABEL.lock().unwrap_or_else(|e| e.into_inner()) = None;
    if let Some(rl) = RUN_LOOP.lock().unwrap_or_else(|e| e.into_inner()).as_ref() {
        unsafe { CFRunLoopStop(rl.0) };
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
    let (tx, rx) = mpsc::channel::<RoutedKeyEvent>();

    // 事件转发线程：在事件回调之外发 Tauri 事件，避免阻塞 CoreGraphics 事件流
    let emit_handle = handle.clone();
    if let Err(e) = std::thread::Builder::new()
        .name("airhand-mac-keyemit".into())
        .spawn(move || {
            while let Ok(routed) = rx.recv() {
                if !should_emit_routed(
                    &routed,
                    current_focused_label().as_deref(),
                    FRONTEND_ACTIVE.load(Ordering::Acquire),
                    &EMITTED_DOWN,
                ) {
                    tracing::debug!(
                        source = %routed.source_label,
                        code = routed.event.code,
                        down = routed.event.down,
                        "dropping intercepted macOS shortcut after focus change"
                    );
                    continue;
                }
                if let Err(err) = emit_handle.emit_to(CONSOLE, "mac-native-key", &routed.event) {
                    tracing::debug!("dropping intercepted macOS shortcut: {err}");
                }
            }
        })
    {
        warn!("can't spawn macOS shortcut emitter thread: {e}");
        TAP_RUNNING.store(false, Ordering::Release);
        return;
    }

    if let Err(e) = std::thread::Builder::new()
        .name("airhand-mac-keytap".into())
        .spawn(move || run_tap(tx))
    {
        warn!("can't spawn macOS shortcut event tap thread: {e}");
        TAP_RUNNING.store(false, Ordering::Release);
    }
}

fn run_tap(tx: mpsc::Sender<RoutedKeyEvent>) {
    let mask = (1u64 << CG_EVENT_KEY_DOWN) | (1u64 << CG_EVENT_KEY_UP);
    let ctx = Box::into_raw(Box::new(TapContext {
        port: AtomicPtr::new(std::ptr::null_mut()),
        tx,
    }));

    let mut location = "HID";
    let mut port = unsafe {
        CGEventTapCreate(
            CG_HID_EVENT_TAP,
            CG_HEAD_INSERT_EVENT_TAP,
            CG_EVENT_TAP_OPTION_DEFAULT,
            mask,
            tap_callback,
            ctx.cast(),
        )
    };
    if port.is_null() {
        location = "Session";
        port = unsafe {
            CGEventTapCreate(
                CG_SESSION_EVENT_TAP,
                CG_HEAD_INSERT_EVENT_TAP,
                CG_EVENT_TAP_OPTION_DEFAULT,
                mask,
                tap_callback,
                ctx.cast(),
            )
        };
    }

    if port.is_null() {
        warn!(
            "can't create macOS CGEventTap for system shortcuts (grant Accessibility permission to Airhand)"
        );
        unsafe { drop(Box::from_raw(ctx)) };
        TAP_RUNNING.store(false, Ordering::Release);
        return;
    }

    unsafe {
        (*ctx).port.store(port, Ordering::Release);
        let source = CFMachPortCreateRunLoopSource(std::ptr::null(), port, 0);
        if source.is_null() {
            warn!("can't create CFRunLoopSource for macOS shortcut tap");
            CFMachPortInvalidate(port);
            CFRelease(port.cast());
            drop(Box::from_raw(ctx));
            TAP_RUNNING.store(false, Ordering::Release);
            return;
        }
        let rl = CFRunLoopGetCurrent();
        CFRetain(rl.cast());
        {
            let mut guard = RUN_LOOP.lock().unwrap_or_else(|e| e.into_inner());
            *guard = Some(SendPtr(rl));
        }
        CFRunLoopAddSource(rl, source, kCFRunLoopCommonModes);
        CGEventTapEnable(port, true);
        info!(location, "macOS shortcut tap started");

        // 如果在线程启动期间已经调用了 stop()，避免进入无限等待
        if FRONTEND_ACTIVE.load(Ordering::Acquire) {
            CFRunLoopRun();
        }

        {
            let mut guard = RUN_LOOP.lock().unwrap_or_else(|e| e.into_inner());
            if guard.as_ref().is_some_and(|p| p.0 == rl) {
                *guard = None;
            }
        }
        CFRunLoopRemoveSource(rl, source, kCFRunLoopCommonModes);
        CFMachPortInvalidate(port);
        CFRelease(source.cast());
        CFRelease(port.cast());
        CFRelease(rl.cast());
        drop(Box::from_raw(ctx));
    }
    SWALLOWED.store(0, Ordering::Release);
    TAP_RUNNING.store(false, Ordering::Release);
    info!("macOS shortcut tap stopped");
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn application_popouts_keep_local_shortcuts() {
        assert!(!captures_key("popout-app-first", 0x0d));
        assert!(captures_key("popout-app-first", 0x31));
        assert!(captures_key("popout-first", 0x0d));
        assert!(captures_key("console", 0x31));
    }

    #[test]
    fn routed_shortcuts_drop_on_focus_switch_and_preserve_matched_keyup() {
        let emitted = AtomicU16::new(0);
        let cmd_w_down = RoutedKeyEvent {
            source_label: CONSOLE.to_owned(),
            bit: 1 << 4,
            keycode: 0x0D,
            event: NativeKeyEvent {
                code: "KeyW",
                down: true,
                modifier: Some("MetaLeft"),
            },
        };
        let cmd_w_up = RoutedKeyEvent {
            source_label: CONSOLE.to_owned(),
            bit: 1 << 4,
            keycode: 0x0D,
            event: NativeKeyEvent {
                code: "KeyW",
                down: false,
                modifier: None,
            },
        };

        // Focus switched from console -> popout-app-1 before async emit: drop KeyDown and its KeyUp
        assert!(!should_emit_routed(&cmd_w_down, Some("popout-app-1"), true, &emitted));
        assert!(!should_emit_routed(&cmd_w_up, Some("popout-app-1"), true, &emitted));

        // Inactive frontend drops KeyDown
        assert!(!should_emit_routed(&cmd_w_down, Some(CONSOLE), false, &emitted));

        // Stale event tagged with popout-app-1 for Cmd+W is rejected even when focused
        let app_cmd_w = RoutedKeyEvent {
            source_label: "popout-app-1".to_owned(),
            ..cmd_w_down.clone()
        };
        assert!(!should_emit_routed(&app_cmd_w, Some("popout-app-1"), true, &emitted));

        // Valid KeyDown on console is emitted; matching KeyUp still emits even after focus moves
        assert!(should_emit_routed(&cmd_w_down, Some(CONSOLE), true, &emitted));
        assert!(should_emit_routed(&cmd_w_up, Some("popout-app-1"), true, &emitted));
        // Duplicate KeyUp is dropped
        assert!(!should_emit_routed(&cmd_w_up, Some("popout-app-1"), true, &emitted));

        // Ctrl+Space captured on popout-app-1 emits while focused there, drops if switched to console
        let app_ctrl_space = RoutedKeyEvent {
            source_label: "popout-app-1".to_owned(),
            bit: 1 << 8,
            keycode: 0x31,
            event: NativeKeyEvent {
                code: "Space",
                down: true,
                modifier: Some("ControlLeft"),
            },
        };
        assert!(!should_emit_routed(&app_ctrl_space, Some(CONSOLE), true, &emitted));
        assert!(should_emit_routed(&app_ctrl_space, Some("popout-app-1"), true, &emitted));
    }

    #[test]
    fn switching_focus_label_directly_clears_swallowed_and_emitted_keys() {
        // Reset global focus state deterministically for this assertion
        set_window_focused(CONSOLE, true);
        SWALLOWED.store(1 << 4, Ordering::Release);
        EMITTED_DOWN.store(1 << 4, Ordering::Release);
        set_window_focused("popout-app-focus-test", true);
        assert_eq!(current_focused_label().as_deref(), Some("popout-app-focus-test"));
        assert_eq!(SWALLOWED.load(Ordering::Acquire), 0);
        assert_eq!(EMITTED_DOWN.load(Ordering::Acquire), 0);
        // Stale blur for old window must not clear new focused window or its key masks
        SWALLOWED.store(1 << 8, Ordering::Release);
        EMITTED_DOWN.store(1 << 8, Ordering::Release);
        set_window_focused(CONSOLE, false);
        assert_eq!(current_focused_label().as_deref(), Some("popout-app-focus-test"));
        assert_eq!(SWALLOWED.load(Ordering::Acquire), 1 << 8);
        assert_eq!(EMITTED_DOWN.load(Ordering::Acquire), 1 << 8);
        // Matching blur clears state and both key masks
        set_window_focused("popout-app-focus-test", false);
        assert_eq!(current_focused_label(), None);
        assert!(!WINDOW_FOCUSED.load(Ordering::Acquire));
        assert_eq!(SWALLOWED.load(Ordering::Acquire), 0);
        assert_eq!(EMITTED_DOWN.load(Ordering::Acquire), 0);
    }

    #[test]
    fn intercepts_ctrl_arrows_and_handles_rollover_release() {
        let swallowed = AtomicU16::new(0);
        let lctl = FLAG_CONTROL | DEVICE_LCTL_MASK;
        let rctl = FLAG_CONTROL | DEVICE_RCTL_MASK;

        // 未启用捕获时放行
        assert_eq!(decide_key(0x7B, true, false, lctl, false, &swallowed), (false, None));

        // 启用后拦截 Ctrl+Left
        assert_eq!(
            decide_key(0x7B, true, false, lctl, true, &swallowed),
            (
                true,
                Some(NativeKeyEvent {
                    code: "ArrowLeft",
                    down: true,
                    modifier: Some("ControlLeft"),
                })
            )
        );
        // 自动重复时吞掉本机，不再重复发 down
        assert_eq!(decide_key(0x7B, true, true, lctl, true, &swallowed), (true, None));
        // 先松开了 Ctrl，再松开 Left：仍匹配并吞掉 KeyUp
        assert_eq!(
            decide_key(0x7B, false, false, 0, true, &swallowed),
            (
                true,
                Some(NativeKeyEvent {
                    code: "ArrowLeft",
                    down: false,
                    modifier: None,
                })
            )
        );
        // 再次收到未吞过的 KeyUp 时放行
        assert_eq!(decide_key(0x7B, false, false, 0, true, &swallowed), (false, None));

        // 右 Ctrl + Up
        assert_eq!(
            decide_key(0x7E, true, false, rctl, true, &swallowed),
            (
                true,
                Some(NativeKeyEvent {
                    code: "ArrowUp",
                    down: true,
                    modifier: Some("ControlRight"),
                })
            )
        );
        assert_eq!(
            decide_key(0x7E, false, false, rctl, true, &swallowed),
            (
                true,
                Some(NativeKeyEvent {
                    code: "ArrowUp",
                    down: false,
                    modifier: None,
                })
            )
        );

        // 带 Shift / Cmd / Opt 或非目标键时不拦截
        assert_eq!(
            decide_key(0x7C, true, false, lctl | FLAG_SHIFT, true, &swallowed),
            (false, None)
        );
        assert_eq!(
            decide_key(0x7C, true, false, lctl | FLAG_COMMAND, true, &swallowed),
            (false, None)
        );
        assert_eq!(
            decide_key(0x7C, true, false, lctl | FLAG_OPTION, true, &swallowed),
            (false, None)
        );
        assert_eq!(decide_key(0x00, true, false, lctl, true, &swallowed), (false, None));
    }

    #[test]
    fn intercepts_cmd_window_shortcuts_and_handles_rollover_release() {
        let swallowed = AtomicU16::new(0);
        let lcmd = FLAG_COMMAND | DEVICE_LCMD_MASK;
        let rcmd = FLAG_COMMAND | DEVICE_RCMD_MASK;

        for (keycode, expected_code) in [
            (0x0D, "KeyW"),
            (0x0C, "KeyQ"),
            (0x04, "KeyH"),
            (0x2E, "KeyM"),
        ] {
            // 未启用捕获时放行（允许正常关闭/退出/隐藏/最小化本地控制台）
            assert_eq!(
                decide_key(keycode, true, false, lcmd, false, &swallowed),
                (false, None)
            );

            // 启用后拦截纯左 Command 组合
            assert_eq!(
                decide_key(keycode, true, false, lcmd, true, &swallowed),
                (
                    true,
                    Some(NativeKeyEvent {
                        code: expected_code,
                        down: true,
                        modifier: Some("MetaLeft"),
                    })
                )
            );
            // 自动重复时吞掉本机且不重复下发
            assert_eq!(
                decide_key(keycode, true, true, lcmd, true, &swallowed),
                (true, None)
            );
            // 先松 Command 再松主键（flags=0），甚至捕获状态已关闭，仍正确吞掉孤立 KeyUp
            assert_eq!(
                decide_key(keycode, false, false, 0, false, &swallowed),
                (
                    true,
                    Some(NativeKeyEvent {
                        code: expected_code,
                        down: false,
                        modifier: None,
                    })
                )
            );
            assert_eq!(
                decide_key(keycode, false, false, 0, true, &swallowed),
                (false, None)
            );
        }

        // 右 Command + Q
        assert_eq!(
            decide_key(0x0C, true, false, rcmd, true, &swallowed),
            (
                true,
                Some(NativeKeyEvent {
                    code: "KeyQ",
                    down: true,
                    modifier: Some("MetaRight"),
                })
            )
        );
        assert_eq!(
            decide_key(0x0C, false, false, rcmd, true, &swallowed),
            (
                true,
                Some(NativeKeyEvent {
                    code: "KeyQ",
                    down: false,
                    modifier: None,
                })
            )
        );

        // 非纯 Command（带 Shift / Option / Control 或无 Command）不拦截
        assert_eq!(
            decide_key(0x0D, true, false, lcmd | FLAG_SHIFT, true, &swallowed),
            (false, None)
        );
        assert_eq!(
            decide_key(0x0D, true, false, lcmd | FLAG_OPTION, true, &swallowed),
            (false, None)
        );
        assert_eq!(
            decide_key(0x0D, true, false, lcmd | FLAG_CONTROL, true, &swallowed),
            (false, None)
        );
        assert_eq!(
            decide_key(0x0D, true, false, FLAG_CONTROL | DEVICE_LCTL_MASK, true, &swallowed),
            (false, None)
        );
        assert_eq!(decide_key(0x0D, true, false, 0, true, &swallowed), (false, None));

        // 保持 Cmd+Tab (0x30) 和 Cmd+Space (0x31) 不拦截
        assert_eq!(decide_key(0x30, true, false, lcmd, true, &swallowed), (false, None));
        assert_eq!(decide_key(0x31, true, false, lcmd, true, &swallowed), (false, None));
    }

    #[test]
    fn intercepts_ctrl_space_without_affecting_cmd_space() {
        let swallowed = AtomicU16::new(0);
        let lctl = FLAG_CONTROL | DEVICE_LCTL_MASK;
        let rctl = FLAG_CONTROL | DEVICE_RCTL_MASK;
        let lcmd = FLAG_COMMAND | DEVICE_LCMD_MASK;

        // 未启用捕获时放行（允许切本机 Mac 输入法）
        assert_eq!(decide_key(0x31, true, false, lctl, false, &swallowed), (false, None));
        // 纯 Space 或 Cmd+Space（Spotlight）不拦截
        assert_eq!(decide_key(0x31, true, false, 0, true, &swallowed), (false, None));
        assert_eq!(decide_key(0x31, true, false, lcmd, true, &swallowed), (false, None));
        // 带 Shift / Option / Command 的 Ctrl+Space 不拦截
        assert_eq!(
            decide_key(0x31, true, false, lctl | FLAG_SHIFT, true, &swallowed),
            (false, None)
        );
        assert_eq!(
            decide_key(0x31, true, false, lctl | FLAG_OPTION, true, &swallowed),
            (false, None)
        );
        assert_eq!(
            decide_key(0x31, true, false, lctl | FLAG_COMMAND, true, &swallowed),
            (false, None)
        );

        // 左 Ctrl + Space 拦截、吞掉 repeat，先松 Ctrl 再松 Space 仍匹配吞掉 KeyUp
        assert_eq!(
            decide_key(0x31, true, false, lctl, true, &swallowed),
            (
                true,
                Some(NativeKeyEvent {
                    code: "Space",
                    down: true,
                    modifier: Some("ControlLeft"),
                })
            )
        );
        assert_eq!(decide_key(0x31, true, true, lctl, true, &swallowed), (true, None));
        assert_eq!(
            decide_key(0x31, false, false, 0, true, &swallowed),
            (
                true,
                Some(NativeKeyEvent {
                    code: "Space",
                    down: false,
                    modifier: None,
                })
            )
        );
        assert_eq!(decide_key(0x31, false, false, 0, true, &swallowed), (false, None));

        // 右 Ctrl + Space
        assert_eq!(
            decide_key(0x31, true, false, rctl, true, &swallowed),
            (
                true,
                Some(NativeKeyEvent {
                    code: "Space",
                    down: true,
                    modifier: Some("ControlRight"),
                })
            )
        );
        assert_eq!(
            decide_key(0x31, false, false, rctl, true, &swallowed),
            (
                true,
                Some(NativeKeyEvent {
                    code: "Space",
                    down: false,
                    modifier: None,
                })
            )
        );
    }
}
