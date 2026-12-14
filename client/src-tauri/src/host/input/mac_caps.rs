//! macOS 原生 `CapsLock` 短按 / 长按处理：
//!
//! * **短按（`< 450ms`）**：
//!   * 若系统级大写锁定正处于开启态，直接通过 IOKit 关闭大写锁定（与 macOS 原生行为一致，避免卡在全大写）；
//!   * 否则若本机同时启用了 ASCII 键盘布局（如 `ABC`）与非 ASCII 输入法（如 `简体拼音` / 第三方中文输入法）
//!     且未在系统设置中关闭 `TISRomanSwitchState`，在主线程通过 Carbon `TISSelectInputSource`
//!     精准切换「中 ⇄ 英」输入法，绝不翻转大写锁定；
//!   * 仅在单语言英文环境或系统关闭了 CapsLock 切换输入法时，才回退为切换真实大写锁定。
//! * **长按（`>= 450ms`）**：
//!   * 无论中英文状态，均通过 IOKit `IOHIDSetModifierLockState` 切换 macOS 真实系统级大写锁定
//!     （同步系统状态与物理灯态），不切换中英文输入法。

use std::ffi::{CStr, c_char, c_void};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use dispatch2::DispatchQueue;
use objc2_core_graphics::{CGEventFlags, CGEventSource, CGEventSourceStateID};
use tracing::{debug, warn};

/// 与 macOS 原生「短按切中英 / 长按切大写锁定」一致的判定阈值
pub(super) const CAPS_LONG_PRESS: Duration = Duration::from_millis(450);

const K_IO_MAIN_PORT_DEFAULT: u32 = 0;
const K_IO_HID_PARAM_CONNECT_TYPE: u32 = 1;
const K_IO_HID_CAPS_LOCK_STATE: i32 = 1;
const K_CF_STRING_ENCODING_UTF8: u32 = 0x0800_0100;
const K_CF_NUMBER_SINT64_TYPE: isize = 4;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum CapsAction {
    None,
    ShortTap,
    LongToggleCapsLock,
}

/// 纯逻辑状态机：根据按下、长按重复与抬起的时间间隔区分短按切中英与长按切大写锁定。
#[derive(Default)]
pub(super) struct CapsTracker {
    down_at: Option<Instant>,
    long_fired: bool,
}

impl CapsTracker {
    pub(super) fn on_down(&mut self, now: Instant, repeat: bool) -> CapsAction {
        if !repeat {
            self.down_at = Some(now);
            self.long_fired = false;
            return CapsAction::None;
        }
        if !self.long_fired
            && self
                .down_at
                .is_some_and(|t| now.saturating_duration_since(t) >= CAPS_LONG_PRESS)
        {
            self.long_fired = true;
            return CapsAction::LongToggleCapsLock;
        }
        CapsAction::None
    }

    pub(super) fn on_up(&mut self, now: Instant) -> CapsAction {
        let Some(down_at) = self.down_at.take() else {
            self.long_fired = false;
            return CapsAction::None;
        };
        let already_fired = std::mem::take(&mut self.long_fired);
        if already_fired {
            return CapsAction::None;
        }
        if now.saturating_duration_since(down_at) >= CAPS_LONG_PRESS {
            CapsAction::LongToggleCapsLock
        } else {
            CapsAction::ShortTap
        }
    }

    pub(super) fn reset(&mut self) {
        self.down_at = None;
        self.long_fired = false;
    }
}

#[derive(Default)]
struct LastInputSources {
    ascii_id: Option<String>,
    non_ascii_id: Option<String>,
}

static LAST_SOURCES: Mutex<LastInputSources> = Mutex::new(LastInputSources {
    ascii_id: None,
    non_ascii_id: None,
});

#[link(name = "IOKit", kind = "framework")]
unsafe extern "C" {
    fn IOServiceMatching(name: *const c_char) -> *mut c_void;
    fn IOServiceGetMatchingServices(
        main_port: u32,
        matching: *mut c_void,
        existing: *mut u32,
    ) -> i32;
    fn IOIteratorNext(iterator: u32) -> u32;
    fn IOObjectRelease(object: u32) -> i32;
    fn IOServiceOpen(service: u32, owning_task: u32, r#type: u32, connect: *mut u32) -> i32;
    fn IOServiceClose(connect: u32) -> i32;
    fn IOHIDGetModifierLockState(handle: u32, selector: i32, state: *mut bool) -> i32;
    fn IOHIDSetModifierLockState(handle: u32, selector: i32, state: bool) -> i32;
}

unsafe extern "C" {
    static mach_task_self_: u32;
    fn pthread_main_np() -> i32;
}

#[link(name = "Carbon", kind = "framework")]
unsafe extern "C" {
    static kTISPropertyInputSourceCategory: *const c_void;
    static kTISCategoryKeyboardInputSource: *const c_void;
    static kTISPropertyInputSourceIsSelectCapable: *const c_void;
    static kTISPropertyInputSourceID: *const c_void;
    static kTISPropertyInputSourceIsASCIICapable: *const c_void;

    fn TISCopyCurrentKeyboardInputSource() -> *const c_void;
    fn TISCreateInputSourceList(
        properties: *const c_void,
        include_all_installed: u8,
    ) -> *const c_void;
    fn TISGetInputSourceProperty(source: *const c_void, property_key: *const c_void)
    -> *const c_void;
    fn TISSelectInputSource(source: *const c_void) -> i32;
}

#[link(name = "CoreFoundation", kind = "framework")]
unsafe extern "C" {
    static kCFBooleanTrue: *const c_void;
    static kCFPreferencesAnyApplication: *const c_void;
    static kCFTypeDictionaryKeyCallBacks: c_void;
    static kCFTypeDictionaryValueCallBacks: c_void;

    fn CFArrayGetCount(the_array: *const c_void) -> isize;
    fn CFArrayGetValueAtIndex(the_array: *const c_void, idx: isize) -> *const c_void;
    fn CFBooleanGetTypeID() -> usize;
    fn CFBooleanGetValue(boolean: *const c_void) -> u8;
    fn CFDictionaryCreate(
        allocator: *const c_void,
        keys: *const *const c_void,
        values: *const *const c_void,
        num_values: isize,
        key_callbacks: *const c_void,
        value_callbacks: *const c_void,
    ) -> *const c_void;
    fn CFGetTypeID(cf: *const c_void) -> usize;
    fn CFNumberGetTypeID() -> usize;
    fn CFNumberGetValue(
        number: *const c_void,
        the_type: isize,
        value_ptr: *mut c_void,
    ) -> u8;
    fn CFPreferencesCopyAppValue(key: *const c_void, app_id: *const c_void) -> *const c_void;
    fn CFRelease(cf: *const c_void);
    fn CFStringCreateWithBytes(
        alloc: *const c_void,
        bytes: *const u8,
        num_bytes: isize,
        encoding: u32,
        is_external_representation: u8,
    ) -> *const c_void;
    fn CFStringGetTypeID() -> usize;
    fn CFStringGetCString(
        the_string: *const c_void,
        buffer: *mut c_char,
        buffer_size: isize,
        encoding: u32,
    ) -> u8;
}

/// 从真实 macOS 系统 HID 状态读取大写锁定标志（绝不使用易失步的本地猜测布尔值）。
pub(super) fn is_system_caps_lock_on() -> bool {
    CGEventSource::flags_state(CGEventSourceStateID::HIDSystemState)
        .contains(CGEventFlags::MaskAlphaShift)
}

fn with_hid_conn<T>(f: impl FnOnce(u32) -> Option<T>) -> Option<T> {
    unsafe {
        let matching = IOServiceMatching(c"IOHIDSystem".as_ptr());
        if matching.is_null() {
            return None;
        }
        let mut iter: u32 = 0;
        let kr = IOServiceGetMatchingServices(K_IO_MAIN_PORT_DEFAULT, matching, &mut iter);
        if kr != 0 {
            return None;
        }
        let svc = IOIteratorNext(iter);
        let _ = IOObjectRelease(iter);
        if svc == 0 {
            return None;
        }
        let mut conn: u32 = 0;
        let open_kr = IOServiceOpen(svc, mach_task_self_, K_IO_HID_PARAM_CONNECT_TYPE, &mut conn);
        let _ = IOObjectRelease(svc);
        if open_kr != 0 || conn == 0 {
            return None;
        }
        let res = f(conn);
        let _ = IOServiceClose(conn);
        res
    }
}

pub(super) fn is_hid_caps_lock_on() -> bool {
    with_hid_conn(|conn| {
        let mut state = false;
        let kr = unsafe { IOHIDGetModifierLockState(conn, K_IO_HID_CAPS_LOCK_STATE, &mut state) };
        (kr == 0).then_some(state)
    })
    .unwrap_or_else(is_system_caps_lock_on)
}

pub(super) fn set_hid_caps_lock(on: bool) -> bool {
    with_hid_conn(|conn| {
        let kr = unsafe { IOHIDSetModifierLockState(conn, K_IO_HID_CAPS_LOCK_STATE, on) };
        if kr != 0 {
            warn!(kr, on, "IOHIDSetModifierLockState failed");
            None
        } else {
            debug!(on, "updated macOS system CapsLock state via IOHID");
            Some(true)
        }
    })
    .unwrap_or(false)
}

pub(super) fn toggle_hid_caps_lock() {
    let cur = is_hid_caps_lock_on();
    let _ = set_hid_caps_lock(!cur);
}

unsafe fn cfstring_to_rust(cf: *const c_void) -> Option<String> {
    if cf.is_null() || unsafe { CFGetTypeID(cf) != CFStringGetTypeID() } {
        return None;
    }
    let mut buf = [0i8; 256];
    let ok = unsafe {
        CFStringGetCString(
            cf,
            buf.as_mut_ptr(),
            buf.len() as isize,
            K_CF_STRING_ENCODING_UTF8,
        )
    };
    if ok == 0 {
        return None;
    }
    unsafe { CStr::from_ptr(buf.as_ptr()) }
        .to_str()
        .ok()
        .map(str::to_owned)
}

unsafe fn cfbool_value(cf: *const c_void) -> Option<bool> {
    if cf.is_null() || unsafe { CFGetTypeID(cf) != CFBooleanGetTypeID() } {
        return None;
    }
    Some(unsafe { CFBooleanGetValue(cf) != 0 })
}

/// 读取 macOS "使用大写锁定键切换‘ABC’输入法" 设置（未显式设为 0/false 时默认开启）。
fn caps_lock_switch_enabled() -> bool {
    unsafe {
        let key_bytes = b"TISRomanSwitchState";
        let key = CFStringCreateWithBytes(
            std::ptr::null(),
            key_bytes.as_ptr(),
            key_bytes.len() as isize,
            K_CF_STRING_ENCODING_UTF8,
            0,
        );
        if key.is_null() {
            return true;
        }
        let val = CFPreferencesCopyAppValue(key, kCFPreferencesAnyApplication);
        CFRelease(key);
        if val.is_null() {
            return true;
        }
        let enabled = if CFGetTypeID(val) == CFBooleanGetTypeID() {
            CFBooleanGetValue(val) != 0
        } else if CFGetTypeID(val) == CFNumberGetTypeID() {
            let mut n: i64 = 1;
            if CFNumberGetValue(val, K_CF_NUMBER_SINT64_TYPE, (&mut n as *mut i64).cast()) != 0 {
                n != 0
            } else {
                true
            }
        } else {
            true
        };
        CFRelease(val);
        enabled
    }
}

fn switch_input_source_on_main() -> bool {
    if !caps_lock_switch_enabled() {
        return false;
    }
    unsafe {
        let cur = TISCopyCurrentKeyboardInputSource();
        if cur.is_null() {
            return false;
        }
        let cur_id = cfstring_to_rust(TISGetInputSourceProperty(cur, kTISPropertyInputSourceID));
        let cur_ascii =
            cfbool_value(TISGetInputSourceProperty(cur, kTISPropertyInputSourceIsASCIICapable))
                .unwrap_or(true);
        CFRelease(cur);
        let Some(cur_id) = cur_id else {
            return false;
        };

        let keys = [
            kTISPropertyInputSourceCategory,
            kTISPropertyInputSourceIsSelectCapable,
        ];
        let vals = [kTISCategoryKeyboardInputSource, kCFBooleanTrue];
        let filter = CFDictionaryCreate(
            std::ptr::null(),
            keys.as_ptr(),
            vals.as_ptr(),
            2,
            &kCFTypeDictionaryKeyCallBacks,
            &kCFTypeDictionaryValueCallBacks,
        );
        if filter.is_null() {
            return false;
        }
        let list = TISCreateInputSourceList(filter, 0);
        CFRelease(filter);
        if list.is_null() {
            return false;
        }

        let count = CFArrayGetCount(list);
        let mut ascii_sources: Vec<(String, *const c_void)> = Vec::new();
        let mut non_ascii_sources: Vec<(String, *const c_void)> = Vec::new();
        for idx in 0..count {
            let src = CFArrayGetValueAtIndex(list, idx);
            if src.is_null() {
                continue;
            }
            let Some(id) =
                cfstring_to_rust(TISGetInputSourceProperty(src, kTISPropertyInputSourceID))
            else {
                continue;
            };
            let is_ascii = cfbool_value(TISGetInputSourceProperty(
                src,
                kTISPropertyInputSourceIsASCIICapable,
            ))
            .unwrap_or(false);
            if is_ascii {
                ascii_sources.push((id, src));
            } else {
                non_ascii_sources.push((id, src));
            }
        }

        // 只有同时启用了 ASCII 布局和非 ASCII 输入法（如 ABC + 简体拼音）时才执行中英切换
        if ascii_sources.is_empty() || non_ascii_sources.is_empty() {
            CFRelease(list);
            return false;
        }

        let mut last = LAST_SOURCES.lock().unwrap_or_else(|e| e.into_inner());
        let target = if cur_ascii {
            last.ascii_id = Some(cur_id.clone());
            last.non_ascii_id
                .as_deref()
                .and_then(|pref| non_ascii_sources.iter().find(|(id, _)| id == pref))
                .or_else(|| non_ascii_sources.first())
                .cloned()
        } else {
            last.non_ascii_id = Some(cur_id.clone());
            last.ascii_id
                .as_deref()
                .and_then(|pref| ascii_sources.iter().find(|(id, _)| id == pref))
                .or_else(|| ascii_sources.first())
                .cloned()
        };
        drop(last);

        let switched = if let Some((target_id, target_src)) = target {
            let status = TISSelectInputSource(target_src);
            if status == 0 {
                debug!(from = %cur_id, to = %target_id, "switched macOS input source via CapsLock short tap");
                true
            } else {
                warn!(status, from = %cur_id, to = %target_id, "TISSelectInputSource failed");
                false
            }
        } else {
            false
        };
        CFRelease(list);
        switched
    }
}

/// 在主线程安全执行 macOS 输入法中英切换（若已在主线程则直接执行；否则异步派发到主队列并设超时，绝不死锁注入线程）。
pub(super) fn switch_input_source_short_tap() -> bool {
    if unsafe { pthread_main_np() != 0 } {
        return switch_input_source_on_main();
    }
    let (tx, rx) = std::sync::mpsc::sync_channel(1);
    DispatchQueue::main().exec_async(move || {
        let _ = tx.send(switch_input_source_on_main());
    });
    match rx.recv_timeout(Duration::from_millis(800)) {
        Ok(ok) => ok,
        Err(_) => {
            // 若当前运行环境没有活跃主线程 RunLoop（例如无 GUI 测试），降级在当前线程直接尝试
            debug!("main dispatch queue did not drain within 800ms; attempting TIS switch inline");
            switch_input_source_on_main()
        }
    }
}

/// 执行 CapsLock 状态机产出的动作。
pub(super) fn execute(action: CapsAction) {
    match action {
        CapsAction::None => {}
        CapsAction::LongToggleCapsLock => {
            toggle_hid_caps_lock();
        }
        CapsAction::ShortTap => {
            // 与原生 macOS 一致：当前若处于大写锁定，短按先关闭大写锁定；否则在英文/中文输入法间切换
            if is_hid_caps_lock_on() {
                let _ = set_hid_caps_lock(false);
            } else if !switch_input_source_short_tap() {
                toggle_hid_caps_lock();
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn short_tap_and_long_press_distinguished_cleanly() {
        let mut tracker = CapsTracker::default();
        let t0 = Instant::now();

        // 1. Short tap (< 450ms) -> ShortTap on release
        assert_eq!(tracker.on_down(t0, false), CapsAction::None);
        assert_eq!(
            tracker.on_up(t0 + Duration::from_millis(80)),
            CapsAction::ShortTap
        );

        // 2. Long press with OS key-repeat -> fires LongToggleCapsLock once on repeat, nothing on up
        assert_eq!(tracker.on_down(t0, false), CapsAction::None);
        assert_eq!(
            tracker.on_down(t0 + Duration::from_millis(300), true),
            CapsAction::None
        );
        assert_eq!(
            tracker.on_down(t0 + Duration::from_millis(480), true),
            CapsAction::LongToggleCapsLock
        );
        assert_eq!(
            tracker.on_down(t0 + Duration::from_millis(550), true),
            CapsAction::None
        );
        assert_eq!(
            tracker.on_up(t0 + Duration::from_millis(620)),
            CapsAction::None
        );

        // 3. Long press without repeat (e.g. toolbar Hold button) -> fires LongToggleCapsLock on up
        assert_eq!(tracker.on_down(t0, false), CapsAction::None);
        assert_eq!(
            tracker.on_up(t0 + Duration::from_millis(600)),
            CapsAction::LongToggleCapsLock
        );

        // 4. Reset mid-hold cancels action cleanly
        assert_eq!(tracker.on_down(t0, false), CapsAction::None);
        tracker.reset();
        assert_eq!(
            tracker.on_up(t0 + Duration::from_millis(50)),
            CapsAction::None
        );
    }

    /// 真机验证：短按 CapsLock 切换中/英输入法且绝不开启大写锁定；长按切换系统级大写锁定；随后短按立即关闭大写锁定并还原现场。
    #[test]
    #[ignore]
    fn live_macos_capslock_short_and_long_press() {
        let orig_caps = is_hid_caps_lock_on();
        let read_cur_id = || unsafe {
            let cur = TISCopyCurrentKeyboardInputSource();
            let id = cfstring_to_rust(TISGetInputSourceProperty(cur, kTISPropertyInputSourceID));
            CFRelease(cur);
            id.unwrap_or_default()
        };
        if orig_caps {
            assert!(set_hid_caps_lock(false));
            std::thread::sleep(Duration::from_millis(40));
        }
        let orig_id = read_cur_id();
        println!("START: caps={} tis={orig_id}", is_hid_caps_lock_on());

        // 1. Short tap -> switches IME without enabling CapsLock
        let mut tracker = CapsTracker::default();
        let t0 = Instant::now();
        execute(tracker.on_down(t0, false));
        execute(tracker.on_up(t0 + Duration::from_millis(80)));
        std::thread::sleep(Duration::from_millis(60));
        let after_short = read_cur_id();
        assert!(!is_hid_caps_lock_on(), "short tap must NOT turn on CapsLock");
        assert!(!is_system_caps_lock_on(), "CGEventSource must NOT report CapsLock");
        assert_ne!(after_short, orig_id, "short tap must switch input source");
        println!("AFTER_SHORT_1: caps=false tis={after_short}");

        // 2. Second short tap -> switches back to original IME
        let t1 = Instant::now();
        execute(tracker.on_down(t1, false));
        execute(tracker.on_up(t1 + Duration::from_millis(80)));
        std::thread::sleep(Duration::from_millis(60));
        let after_short2 = read_cur_id();
        assert_eq!(after_short2, orig_id);
        assert!(!is_hid_caps_lock_on());
        println!("AFTER_SHORT_2: caps=false tis={after_short2}");

        // 3. Long press (>= 450ms) -> toggles real CapsLock ON without changing IME
        let t2 = Instant::now();
        execute(tracker.on_down(t2, false));
        execute(tracker.on_up(t2 + Duration::from_millis(550)));
        std::thread::sleep(Duration::from_millis(60));
        assert!(is_hid_caps_lock_on(), "long press must turn ON real CapsLock");
        assert!(is_system_caps_lock_on(), "CGEventSource must reflect real CapsLock ON");
        assert_eq!(read_cur_id(), orig_id, "long press must NOT switch input source");
        println!("AFTER_LONG: caps=true tis={}", read_cur_id());

        // 4. Short tap while CapsLock is ON -> turns CapsLock OFF cleanly
        let t3 = Instant::now();
        execute(tracker.on_down(t3, false));
        execute(tracker.on_up(t3 + Duration::from_millis(60)));
        std::thread::sleep(Duration::from_millis(60));
        assert!(!is_hid_caps_lock_on(), "short tap while ON must turn CapsLock OFF");
        assert!(!is_system_caps_lock_on());
        println!("AFTER_EXIT_CAPS: caps=false tis={}", read_cur_id());

        if orig_caps {
            let _ = set_hid_caps_lock(true);
        }
    }
}
