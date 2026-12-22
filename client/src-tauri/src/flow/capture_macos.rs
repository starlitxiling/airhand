//! macOS background `CGEventTap` capture & cursor-disassociation backend for Airhand Flow 2.0.
//!
//! * Filters `AIRHAND_INJECTED_TAG` (Carbon C3) so remote-injected events never cascade-loop.
//! * Uses `CGAssociateMouseAndMouseCursorPosition(false)` + background cursor hiding
//!   (`CGSSetConnectionProperty("SetsCursorInBackground")` + balanced `CGDisplayHideCursor`)
//!   with ZERO window popups or focus steals.
//! * Enforces a pure hook-thread atomic escape hatch (Double-Esc <= 400ms or Ctrl+Alt+K) so
//!   cursor release succeeds immediately even if the async Tokio runtime stalls.

use std::ffi::c_void;
use std::sync::atomic::{AtomicBool, AtomicPtr, AtomicU64, Ordering};
use std::sync::{Mutex, OnceLock, mpsc};
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use airhand_proto::session::MouseButton;
use objc2_core_foundation::{CFBoolean, CFString};
use tracing::{debug, info, warn};

use super::keymap::mac_keycode_to_dom;
use super::{HookEvent, REMOTE_CAPTURED};

#[repr(C)]
#[derive(Clone, Copy)]
struct CGPoint {
    x: f64,
    y: f64,
}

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
    fn CGEventGetLocation(event: *mut c_void) -> CGPoint;
    fn CGEventGetFlags(event: *mut c_void) -> u64;
    fn CGEventGetIntegerValueField(event: *mut c_void, field: u32) -> i64;
    fn CGEventGetDoubleValueField(event: *mut c_void, field: u32) -> f64;
    fn CGAssociateMouseAndMouseCursorPosition(connected: bool) -> i32;
    fn CGMainDisplayID() -> u32;
    fn CGDisplayHideCursor(display: u32) -> i32;
    fn CGDisplayShowCursor(display: u32) -> i32;
    fn CGWarpMouseCursorPosition(new_cursor_position: CGPoint) -> i32;
    fn CGSMainConnectionID() -> u32;
    fn CGSSetConnectionProperty(
        cid: u32,
        target_cid: u32,
        key: *const c_void,
        value: *const c_void,
    ) -> i32;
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
    fn CFRunLoopRunInMode(
        mode: *const c_void,
        seconds: f64,
        return_after_source_handled: u8,
    ) -> i32;
    fn CFRunLoopStop(rl: *mut c_void);
    fn CFRelease(cf: *const c_void);
    fn CFRetain(cf: *const c_void) -> *const c_void;
    static kCFRunLoopCommonModes: *const c_void;
    static kCFRunLoopDefaultMode: *const c_void;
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

const EV_LEFT_DOWN: u32 = 1;
const EV_LEFT_UP: u32 = 2;
const EV_RIGHT_DOWN: u32 = 3;
const EV_RIGHT_UP: u32 = 4;
const EV_MOUSE_MOVED: u32 = 5;
const EV_LEFT_DRAGGED: u32 = 6;
const EV_RIGHT_DRAGGED: u32 = 7;
const EV_KEY_DOWN: u32 = 10;
const EV_KEY_UP: u32 = 11;
const EV_FLAGS_CHANGED: u32 = 12;
const EV_SCROLL_WHEEL: u32 = 22;
const EV_OTHER_DOWN: u32 = 25;
const EV_OTHER_UP: u32 = 26;
const EV_OTHER_DRAGGED: u32 = 27;

const EV_TAP_DISABLED_TIMEOUT: u32 = 0xFFFF_FFFE;
const EV_TAP_DISABLED_USER: u32 = 0xFFFF_FFFF;

const FIELD_MOUSE_BUTTON_NUMBER: u32 = 3;
const FIELD_MOUSE_DELTA_X: u32 = 4;
const FIELD_MOUSE_DELTA_Y: u32 = 5;
const FIELD_KEYBOARD_KEYCODE: u32 = 9;
const FIELD_EVENT_SOURCE_USER_DATA: u32 = 42;
const FIELD_SCROLL_POINT_DELTA_AXIS1: u32 = 96;
const FIELD_SCROLL_POINT_DELTA_AXIS2: u32 = 97;

const FLAG_SHIFT: u64 = 0x0002_0000;
const FLAG_CONTROL: u64 = 0x0004_0000;
const FLAG_OPTION: u64 = 0x0008_0000;
const FLAG_COMMAND: u64 = 0x0010_0000;
const DEVICE_LCTL_MASK: u64 = 0x0000_0001;
const DEVICE_LSHIFT_MASK: u64 = 0x0000_0002;
const DEVICE_RSHIFT_MASK: u64 = 0x0000_0004;
const DEVICE_LCMD_MASK: u64 = 0x0000_0008;
const DEVICE_RCMD_MASK: u64 = 0x0000_0010;
const DEVICE_LALT_MASK: u64 = 0x0000_0020;
const DEVICE_RALT_MASK: u64 = 0x0000_0040;
const DEVICE_RCTL_MASK: u64 = 0x0000_2000;

struct SendPtr(*mut c_void);
unsafe impl Send for SendPtr {}

struct TapCtx {
    port: AtomicPtr<c_void>,
    tx: mpsc::Sender<HookEvent>,
}

struct HookLifecycle {
    want_running: bool,
    run_loop: Option<SendPtr>,
    join_handle: Option<std::thread::JoinHandle<()>>,
}

static CURSOR_HIDDEN: AtomicBool = AtomicBool::new(false);
static LAST_ESC_MS: AtomicU64 = AtomicU64::new(0);
static LIFECYCLE: Mutex<HookLifecycle> = Mutex::new(HookLifecycle {
    want_running: false,
    run_loop: None,
    join_handle: None,
});
static BG_PROP_INIT: OnceLock<()> = OnceLock::new();

fn epoch_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

fn enable_background_cursor_hiding() {
    BG_PROP_INIT.get_or_init(|| unsafe {
        let key = CFString::from_static_str("SetsCursorInBackground");
        let val = CFBoolean::new(true);
        let cid = CGSMainConnectionID();
        let key_ptr: *const CFString = &*key;
        let val_ptr: *const CFBoolean = &*val;
        let _ = CGSSetConnectionProperty(cid, cid, key_ptr.cast(), val_ptr.cast());
    });
}

/// Immediately disassociate and hide the local cursor (balanced via `CURSOR_HIDDEN`).
pub fn engage_remote_capture() {
    enable_background_cursor_hiding();
    REMOTE_CAPTURED.store(true, Ordering::Release);
    LAST_ESC_MS.store(0, Ordering::Release);
    unsafe {
        let assoc_err = CGAssociateMouseAndMouseCursorPosition(false);
        if assoc_err != 0 {
            warn!(
                err = assoc_err,
                "CGAssociateMouseAndMouseCursorPosition(false) failed; keeping cursor visible"
            );
            return;
        }
        if !CURSOR_HIDDEN.swap(true, Ordering::AcqRel) {
            let hide_err = CGDisplayHideCursor(CGMainDisplayID());
            if hide_err != 0 {
                CURSOR_HIDDEN.store(false, Ordering::Release);
                warn!(err = hide_err, "CGDisplayHideCursor failed");
            }
        }
    }
}

/// Immediately re-associate and unhide the local cursor, optionally warping to `(x, y)`.
pub fn release_remote_capture(warp_to: Option<(f64, f64)>) {
    REMOTE_CAPTURED.store(false, Ordering::Release);
    LAST_ESC_MS.store(0, Ordering::Release);
    unsafe {
        if let Some((x, y)) = warp_to {
            let _ = CGWarpMouseCursorPosition(CGPoint { x, y });
        }
        let _ = CGAssociateMouseAndMouseCursorPosition(true);
        if CURSOR_HIDDEN.swap(false, Ordering::AcqRel) {
            let _ = CGDisplayShowCursor(CGMainDisplayID());
        }
    }
}

fn flag_is_down(keycode: u16, flags: u64) -> Option<bool> {
    let check = |dev_mask: u64, agg_mask: u64, pair_mask: u64| -> bool {
        if (flags & pair_mask) != 0 {
            (flags & dev_mask) != 0
        } else {
            (flags & agg_mask) != 0
        }
    };
    Some(match keycode {
        0x38 => check(
            DEVICE_LSHIFT_MASK,
            FLAG_SHIFT,
            DEVICE_LSHIFT_MASK | DEVICE_RSHIFT_MASK,
        ),
        0x3C => check(
            DEVICE_RSHIFT_MASK,
            FLAG_SHIFT,
            DEVICE_LSHIFT_MASK | DEVICE_RSHIFT_MASK,
        ),
        0x3B => check(
            DEVICE_LCTL_MASK,
            FLAG_CONTROL,
            DEVICE_LCTL_MASK | DEVICE_RCTL_MASK,
        ),
        0x3E => check(
            DEVICE_RCTL_MASK,
            FLAG_CONTROL,
            DEVICE_LCTL_MASK | DEVICE_RCTL_MASK,
        ),
        0x3A => check(
            DEVICE_LALT_MASK,
            FLAG_OPTION,
            DEVICE_LALT_MASK | DEVICE_RALT_MASK,
        ),
        0x3D => check(
            DEVICE_RALT_MASK,
            FLAG_OPTION,
            DEVICE_LALT_MASK | DEVICE_RALT_MASK,
        ),
        0x37 => check(
            DEVICE_LCMD_MASK,
            FLAG_COMMAND,
            DEVICE_LCMD_MASK | DEVICE_RCMD_MASK,
        ),
        0x36 => check(
            DEVICE_RCMD_MASK,
            FLAG_COMMAND,
            DEVICE_LCMD_MASK | DEVICE_RCMD_MASK,
        ),
        _ => return None,
    })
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
    let ctx = unsafe { &*(user_info as *const TapCtx) };

    if event_type == EV_TAP_DISABLED_TIMEOUT || event_type == EV_TAP_DISABLED_USER {
        let port = ctx.port.load(Ordering::Acquire);
        if !port.is_null() {
            unsafe { CGEventTapEnable(port, true) };
        }
        return event;
    }

    // Carbon C3: never intercept events injected by Airhand's own remote-host injector.
    let user_data = unsafe { CGEventGetIntegerValueField(event, FIELD_EVENT_SOURCE_USER_DATA) };
    if user_data == crate::host::privacy::macos::AIRHAND_INJECTED_TAG {
        return event;
    }

    let captured = REMOTE_CAPTURED.load(Ordering::Acquire);

    match event_type {
        EV_MOUSE_MOVED | EV_LEFT_DRAGGED | EV_RIGHT_DRAGGED | EV_OTHER_DRAGGED => {
            let loc = unsafe { CGEventGetLocation(event) };
            let dx = unsafe { CGEventGetDoubleValueField(event, FIELD_MOUSE_DELTA_X) };
            let dy = unsafe { CGEventGetDoubleValueField(event, FIELD_MOUSE_DELTA_Y) };
            let _ = ctx.tx.send(HookEvent::MouseMove {
                cx: loc.x,
                cy: loc.y,
                dx,
                dy,
            });
            if captured {
                std::ptr::null_mut()
            } else {
                event
            }
        }
        EV_LEFT_DOWN | EV_LEFT_UP | EV_RIGHT_DOWN | EV_RIGHT_UP | EV_OTHER_DOWN | EV_OTHER_UP => {
            let down = matches!(event_type, EV_LEFT_DOWN | EV_RIGHT_DOWN | EV_OTHER_DOWN);
            let button = match event_type {
                EV_LEFT_DOWN | EV_LEFT_UP => MouseButton::Left,
                EV_RIGHT_DOWN | EV_RIGHT_UP => MouseButton::Right,
                _ => match unsafe { CGEventGetIntegerValueField(event, FIELD_MOUSE_BUTTON_NUMBER) } {
                    2 => MouseButton::Middle,
                    3 => MouseButton::Back,
                    4 => MouseButton::Forward,
                    _ => return if captured { std::ptr::null_mut() } else { event },
                },
            };
            let _ = ctx.tx.send(HookEvent::MouseButton { button, down });
            if captured {
                std::ptr::null_mut()
            } else {
                event
            }
        }
        EV_SCROLL_WHEEL => {
            if !captured {
                return event;
            }
            let dy = unsafe { CGEventGetIntegerValueField(event, FIELD_SCROLL_POINT_DELTA_AXIS1) };
            let dx = unsafe { CGEventGetIntegerValueField(event, FIELD_SCROLL_POINT_DELTA_AXIS2) };
            if dx != 0 || dy != 0 {
                // CoreGraphics AXIS2 positive scrolls left; Airhand Wheel.dx positive scrolls right.
                let _ = ctx.tx.send(HookEvent::Wheel {
                    dx: (-dx * 4).clamp(i32::MIN as i64, i32::MAX as i64) as i32,
                    dy: (dy * 4).clamp(i32::MIN as i64, i32::MAX as i64) as i32,
                });
            }
            std::ptr::null_mut()
        }
        EV_KEY_DOWN | EV_KEY_UP => {
            if !captured {
                return event;
            }
            let kc = unsafe { CGEventGetIntegerValueField(event, FIELD_KEYBOARD_KEYCODE) } as u16;
            let down = event_type == EV_KEY_DOWN;
            let flags = unsafe { CGEventGetFlags(event) };

            // Pure hook-thread atomic escape hatch (Double-Esc <= 400ms or Ctrl+Alt+K).
            if down {
                let ctrl_alt = (flags & FLAG_CONTROL) != 0 && (flags & FLAG_OPTION) != 0;
                if kc == 0x28 && ctrl_alt {
                    release_remote_capture(None);
                    let _ = ctx.tx.send(HookEvent::EscapeHatch);
                    return std::ptr::null_mut();
                }
                if kc == 0x35 {
                    let now = epoch_ms();
                    let prev = LAST_ESC_MS.swap(now, Ordering::AcqRel);
                    if prev != 0 && now.saturating_sub(prev) <= super::router::DOUBLE_ESC_WINDOW_MS
                    {
                        release_remote_capture(None);
                        let _ = ctx.tx.send(HookEvent::EscapeHatch);
                        return std::ptr::null_mut();
                    }
                }
            }
            if let Some(code) = mac_keycode_to_dom(kc) {
                let _ = ctx.tx.send(HookEvent::Key {
                    code: code.to_string(),
                    down,
                });
            }
            std::ptr::null_mut()
        }
        EV_FLAGS_CHANGED => {
            if !captured {
                return event;
            }
            let kc = unsafe { CGEventGetIntegerValueField(event, FIELD_KEYBOARD_KEYCODE) } as u16;
            // macOS fires a single FlagsChanged per physical CapsLock tap; emit paired down+up
            // so remote macOS short-tap IME switching and Windows CapsLock toggle both work cleanly.
            if kc == 0x39 {
                let _ = ctx.tx.send(HookEvent::Key {
                    code: "CapsLock".to_string(),
                    down: true,
                });
                let _ = ctx.tx.send(HookEvent::Key {
                    code: "CapsLock".to_string(),
                    down: false,
                });
                return std::ptr::null_mut();
            }
            let flags = unsafe { CGEventGetFlags(event) };
            if let (Some(code), Some(down)) = (mac_keycode_to_dom(kc), flag_is_down(kc, flags)) {
                let _ = ctx.tx.send(HookEvent::Key {
                    code: code.to_string(),
                    down,
                });
            }
            std::ptr::null_mut()
        }
        _ => event,
    }
}

pub fn start(tx: mpsc::Sender<HookEvent>) -> bool {
    let stale_handle = {
        let mut lc = LIFECYCLE.lock().unwrap_or_else(|e| e.into_inner());
        if lc.want_running && lc.join_handle.is_some() {
            return true;
        }
        if let Some(rl) = lc.run_loop.as_ref() {
            unsafe { CFRunLoopStop(rl.0) };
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
    let started_at = Instant::now();
    match std::thread::Builder::new()
        .name("airhand-flow-tap".into())
        .spawn(move || {
            struct ReleaseGuard;
            impl Drop for ReleaseGuard {
                fn drop(&mut self) {
                    release_remote_capture(None);
                }
            }
            let _release_guard = ReleaseGuard;

            let mask: u64 = (1 << EV_LEFT_DOWN)
                | (1 << EV_LEFT_UP)
                | (1 << EV_RIGHT_DOWN)
                | (1 << EV_RIGHT_UP)
                | (1 << EV_MOUSE_MOVED)
                | (1 << EV_LEFT_DRAGGED)
                | (1 << EV_RIGHT_DRAGGED)
                | (1 << EV_KEY_DOWN)
                | (1 << EV_KEY_UP)
                | (1 << EV_FLAGS_CHANGED)
                | (1 << EV_SCROLL_WHEEL)
                | (1 << EV_OTHER_DOWN)
                | (1 << EV_OTHER_UP)
                | (1 << EV_OTHER_DRAGGED);

            let ctx = Box::new(TapCtx {
                port: AtomicPtr::new(std::ptr::null_mut()),
                tx,
            });
            let ctx_ptr = Box::into_raw(ctx);
            let mut port = unsafe {
                CGEventTapCreate(
                    CG_HID_EVENT_TAP,
                    CG_HEAD_INSERT_EVENT_TAP,
                    CG_EVENT_TAP_OPTION_DEFAULT,
                    mask,
                    tap_callback,
                    ctx_ptr.cast(),
                )
            };
            if port.is_null() {
                port = unsafe {
                    CGEventTapCreate(
                        CG_SESSION_EVENT_TAP,
                        CG_HEAD_INSERT_EVENT_TAP,
                        CG_EVENT_TAP_OPTION_DEFAULT,
                        mask,
                        tap_callback,
                        ctx_ptr.cast(),
                    )
                };
            }
            if port.is_null() {
                warn!("macOS Flow 2.0 CGEventTap creation failed (missing Accessibility / Input Monitoring permission)");
                unsafe { drop(Box::from_raw(ctx_ptr)) };
                LIFECYCLE.lock().unwrap_or_else(|e| e.into_inner()).want_running = false;
                return;
            }
            unsafe {
                (*ctx_ptr).port.store(port, Ordering::Release);
                let source = CFMachPortCreateRunLoopSource(std::ptr::null(), port, 0);
                let rl = CFRunLoopGetCurrent();

                let should_run = {
                    let mut lc = LIFECYCLE.lock().unwrap_or_else(|e| e.into_inner());
                    if !lc.want_running {
                        false
                    } else {
                        CFRetain(rl);
                        lc.run_loop = Some(SendPtr(rl));
                        true
                    }
                };

                if should_run {
                    CFRunLoopAddSource(rl, source, kCFRunLoopCommonModes);
                    CGEventTapEnable(port, true);
                    info!(
                        elapsed_ms = started_at.elapsed().as_millis() as u64,
                        "macOS Flow 2.0 CGEventTap started"
                    );
                    // Use bounded CFRunLoopRunInMode so a stop() racing before CFRunLoop enters
                    // its current mode (where CFRunLoopStop is a no-op) exits within <=200ms.
                    while LIFECYCLE.lock().unwrap_or_else(|e| e.into_inner()).want_running {
                        CFRunLoopRunInMode(kCFRunLoopDefaultMode, 0.2, 0);
                    }
                    CFRunLoopRemoveSource(rl, source, kCFRunLoopCommonModes);
                }

                CFMachPortInvalidate(port);
                CFRelease(source);
                CFRelease(port);
                if let Some(held) = LIFECYCLE.lock().unwrap_or_else(|e| e.into_inner()).run_loop.take() {
                    CFRelease(held.0);
                }
                drop(Box::from_raw(ctx_ptr));
            }
            debug!("macOS Flow 2.0 CGEventTap stopped");
        }) {
        Ok(handle) => {
            lc.join_handle = Some(handle);
            true
        }
        Err(e) => {
            warn!("failed to spawn macOS Flow 2.0 tap thread: {e}");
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
        if let Some(rl) = lc.run_loop.as_ref() {
            unsafe { CFRunLoopStop(rl.0) };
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
