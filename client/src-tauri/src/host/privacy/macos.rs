//! macOS 隐私屏（防窥黑屏）：每块显示器一个无边框黑色 `NSWindow` + ScreenCaptureKit 窗口排除 + 物理按键紧急退出。
//!
//! # 零闪黑激活顺序
//! 1. 先检查系统权限（屏幕录制 + 辅助功能）并启动只听型 `CGEventTap` 紧急退出钩子（确保本机用户一定能退出）；
//! 2. 在主线程为每块 `NSScreen` 创建 `alphaValue = 0.0` 的透明黑屏窗口并 `orderFrontRegardless`（获得 `CGWindowID`）；
//! 3. 登记所有黑屏窗口 ID 到全局排除列表，并等待 `SCShareableContent` 枚举到全部黑屏窗口，通过
//!    `SCStream::updateContentFilter_completionHandler` 在线更新所有活动视频流（不中断流、不丢帧）；
//! 4. 仅当全部采集流都已排除黑屏窗口后，再将 `alphaValue` 置为 `1.0` —— 控制端画面全程零黑屏闪烁。
//!
//! # 紧急退出
//! * 物理键盘 1.5 秒内连按 3 次 `Esc`，或按 `Ctrl + Option + Esc`（避开系统 `Cmd+Opt+Esc` 强制退出面板）；
//! * 自动忽略由 Airhand 远端注入的事件（`kCGEventSourceUserData == AIRHAND_INJECTED_TAG` 或同 PID），
//!   避免远端用户在 Vim / 对话框中连按 `Esc` 误关隐私屏。

use std::cell::RefCell;
use std::collections::VecDeque;
use std::ffi::c_void;
use std::sync::atomic::{AtomicBool, AtomicPtr, Ordering};
use std::sync::{Arc, LazyLock, Mutex, OnceLock, mpsc};
use std::time::{Duration, Instant};

use objc2::rc::Retained;
use objc2::{MainThreadMarker, MainThreadOnly, define_class, msg_send};
use objc2_app_kit::{
    NSBackingStoreType, NSColor, NSScreen, NSScreenSaverWindowLevel, NSWindow,
    NSWindowCollectionBehavior, NSWindowStyleMask,
};
use objc2_foundation::NSRect;
use tauri::AppHandle;
use tracing::{debug, info, warn};

use crate::host::{macos, sck};

/// 写入 `kCGEventSourceUserData` 的标记（"AHIN"），供本模块区分远端注入按键与本机物理键盘
pub(crate) const AIRHAND_INJECTED_TAG: i64 = 0x4148_494E;

/// 等待 WindowServer 将新建的黑屏窗口发布给 SCShareableContent 的轮询次数与间隔
const SCK_PUBLISH_ATTEMPTS: usize = 12;
const SCK_PUBLISH_INTERVAL: Duration = Duration::from_millis(25);
/// 主线程同步派发超时
const MAIN_THREAD_TIMEOUT: Duration = Duration::from_secs(5);
/// 物理 `Esc` 连按 3 次紧急退出的时间窗口
const ESC_WINDOW: Duration = Duration::from_millis(1500);
const ESC_COUNT: usize = 3;

const KVK_ESCAPE: u16 = 0x35;
const FLAG_SHIFT: u64 = 0x0002_0000;
const FLAG_CONTROL: u64 = 0x0004_0000;
const FLAG_OPTION: u64 = 0x0008_0000;
const FLAG_COMMAND: u64 = 0x0010_0000;
const MOD_MASK: u64 = FLAG_SHIFT | FLAG_CONTROL | FLAG_OPTION | FLAG_COMMAND;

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
    fn CFRunLoopRunInMode(mode: *const c_void, seconds: f64, return_after_source_handled: u8)
        -> i32;
    fn CFRunLoopStop(rl: *mut c_void);
    fn CFRunLoopWakeUp(rl: *mut c_void);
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
/// 只读监听，不拦截事件（永不阻塞系统输入管线）
const CG_EVENT_TAP_OPTION_LISTEN_ONLY: u32 = 1;
const CG_EVENT_KEY_DOWN: u32 = 10;
const CG_EVENT_TAP_DISABLED_BY_TIMEOUT: u32 = 0xFFFF_FFFE;
const CG_EVENT_TAP_DISABLED_BY_USER_INPUT: u32 = 0xFFFF_FFFF;
const CG_KEYBOARD_EVENT_AUTOREPEAT: u32 = 8;
const CG_KEYBOARD_EVENT_KEYCODE: u32 = 9;
const CG_EVENT_SOURCE_UNIX_PID: u32 = 41;
const CG_EVENT_SOURCE_USER_DATA: u32 = 42;

static APP: OnceLock<AppHandle> = OnceLock::new();
/// 当前需要从 ScreenCaptureKit 画面采集里排除的黑屏窗口 `CGWindowID`
static EXCLUDED_IDS: LazyLock<Mutex<Vec<u32>>> = LazyLock::new(Default::default);
/// 紧急退出监听线程句柄
static ESCAPE_TAP: Mutex<Option<EscapeTap>> = Mutex::new(None);

thread_local! {
    /// 主线程专属：当前展示中的黑屏窗口集合
    static CURTAINS: RefCell<Vec<Retained<AirhandCurtainWindow>>> = const { RefCell::new(Vec::new()) };
}

/// 在 Tauri `.setup()` 中调用，登记用于向主线程派发 AppKit 操作的 `AppHandle`
pub(crate) fn init(app: AppHandle) {
    let _ = APP.set(app);
}

pub(super) fn supported() -> bool {
    true
}

/// 返回当前需要从 ScreenCaptureKit 排除的黑屏窗口 ID（供 `capture/sck.rs` 新开流时使用）
pub(crate) fn excluded_window_ids() -> Vec<u32> {
    EXCLUDED_IDS.lock().unwrap().clone()
}

// ───────────────────────────── 无边框黑屏窗口子类 ─────────────────────────────

define_class!(
    // SAFETY: 仅覆写 NSWindow 的尺寸约束与焦点策略；无自定义实例变量，沿用 NSWindow 生命周期。
    #[unsafe(super(NSWindow))]
    #[thread_kind = MainThreadOnly]
    #[name = "AirhandCurtainWindow"]
    struct AirhandCurtainWindow;

    impl AirhandCurtainWindow {
        /// 允许覆盖刘海屏顶部菜单栏区域而不被系统约束下推
        #[unsafe(method(constrainFrameRect:toScreen:))]
        fn constrain_frame_rect(&self, frame: NSRect, _screen: Option<&NSScreen>) -> NSRect {
            frame
        }

        /// 永不抢占键盘焦点，确保远端键鼠输入继续发往被控应用
        #[unsafe(method(canBecomeKeyWindow))]
        fn can_become_key_window(&self) -> bool {
            false
        }

        #[unsafe(method(canBecomeMainWindow))]
        fn can_become_main_window(&self) -> bool {
            false
        }
    }
);

impl AirhandCurtainWindow {
    fn new(frame: NSRect, mtm: MainThreadMarker) -> Retained<Self> {
        // SAFETY: 在主线程按标准 NSWindow 初始化器构造无边框窗口；由 Retained 管理生命周期。
        let w: Retained<Self> = unsafe {
            let alloc = Self::alloc(mtm);
            msg_send![
                alloc,
                initWithContentRect: frame,
                styleMask: NSWindowStyleMask::Borderless,
                backing: NSBackingStoreType::Buffered,
                defer: false
            ]
        };
        unsafe {
            w.setReleasedWhenClosed(false);
        }
        w.setBackgroundColor(Some(&NSColor::blackColor()));
        w.setOpaque(true);
        w.setAlphaValue(0.0);
        w.setHasShadow(false);
        w.setIgnoresMouseEvents(true);
        w.setExcludedFromWindowsMenu(true);
        w.setLevel(NSScreenSaverWindowLevel);
        w.setCollectionBehavior(
            NSWindowCollectionBehavior::CanJoinAllSpaces
                | NSWindowCollectionBehavior::FullScreenAuxiliary
                | NSWindowCollectionBehavior::Stationary
                | NSWindowCollectionBehavior::IgnoresCycle,
        );
        w.orderFrontRegardless();
        w
    }
}

/// 在主线程执行闭包并等待结果；若当前已在主线程则直接执行，避免主线程派发死锁
fn on_main<T: Send + 'static>(
    f: impl FnOnce(MainThreadMarker) -> T + Send + 'static,
) -> Result<T, String> {
    if let Some(mtm) = MainThreadMarker::new() {
        return Ok(f(mtm));
    }
    let app = APP
        .get()
        .ok_or_else(|| "macOS AppHandle isn't initialized".to_string())?;
    let (tx, rx) = mpsc::channel::<Result<T, String>>();
    app.run_on_main_thread(move || {
        let res = match MainThreadMarker::new() {
            Some(mtm) => Ok(f(mtm)),
            None => Err("not on macOS main thread".into()),
        };
        let _ = tx.send(res);
    })
    .map_err(|e| format!("dispatch to main thread failed: {e}"))?;
    rx.recv_timeout(MAIN_THREAD_TIMEOUT)
        .map_err(|_| "main thread dispatch timed out".to_string())?
}

fn create_curtains_hidden(mtm: MainThreadMarker) -> Vec<u32> {
    let screens = NSScreen::screens(mtm);
    let mut windows = Vec::with_capacity(screens.count());
    let mut ids = Vec::with_capacity(screens.count());
    for i in 0..screens.count() {
        let screen = screens.objectAtIndex(i);
        let w = AirhandCurtainWindow::new(screen.frame(), mtm);
        let id = w.windowNumber();
        if id > 0 {
            ids.push(id as u32);
        }
        windows.push(w);
    }
    CURTAINS.with(|cell| {
        let old = std::mem::replace(&mut *cell.borrow_mut(), windows);
        for w in old {
            w.close();
        }
    });
    ids
}

fn reveal_curtains(_mtm: MainThreadMarker) {
    CURTAINS.with(|cell| {
        for w in cell.borrow().iter() {
            w.setAlphaValue(1.0);
            w.orderFrontRegardless();
        }
    });
}

fn destroy_curtains(_mtm: MainThreadMarker) {
    CURTAINS.with(|cell| {
        for w in cell.borrow_mut().drain(..) {
            w.close();
        }
    });
}

fn wait_and_exclude(ids: &[u32]) -> Result<(), String> {
    let mut last_err = String::new();
    for attempt in 0..SCK_PUBLISH_ATTEMPTS {
        match sck::exclude_windows_on_all_video_streams(ids) {
            Ok(()) => return Ok(()),
            Err(e) => {
                last_err = format!("{e:#}");
                debug!(
                    attempt,
                    ?ids,
                    "waiting for ScreenCaptureKit to see curtain windows: {last_err}"
                );
                std::thread::sleep(SCK_PUBLISH_INTERVAL);
            }
        }
    }
    Err(format!(
        "ScreenCaptureKit couldn't exclude curtain windows: {last_err}"
    ))
}

fn rollback_curtains() {
    *EXCLUDED_IDS.lock().unwrap() = Vec::new();
    let _ = on_main(destroy_curtains);
    let _ = sck::exclude_windows_on_all_video_streams(&[]);
    if let Some(tap) = ESCAPE_TAP.lock().unwrap().take() {
        tap.stop();
    }
}

pub(super) fn set_enabled(on: bool, on_local_exit: fn()) -> Result<(), String> {
    if !on {
        if let Some(tap) = ESCAPE_TAP.lock().unwrap().take() {
            tap.stop();
        }
        let res = on_main(destroy_curtains);
        *EXCLUDED_IDS.lock().unwrap() = Vec::new();
        if let Err(e) = sck::exclude_windows_on_all_video_streams(&[]) {
            debug!("clearing ScreenCaptureKit exclusion filter: {e:#}");
        }
        return res;
    }

    if !macos::screen_allowed() {
        return Err("Screen Recording permission is required".into());
    }
    if !macos::input_allowed() {
        return Err("Accessibility permission is required for local escape hatch".into());
    }

    // 1. 先安装物理按键紧急退出监听器，确保本机用户永远不会失去退路
    let tap = EscapeTap::start(on_local_exit)?;
    if let Some(old) = ESCAPE_TAP.lock().unwrap().replace(tap) {
        old.stop();
    }

    // 2. 在主线程创建 alpha=0 的全屏黑屏窗口，拿到 CGWindowID
    let ids = match on_main(create_curtains_hidden) {
        Ok(ids) if !ids.is_empty() => ids,
        Ok(_) => {
            rollback_curtains();
            return Err("no active displays found".into());
        }
        Err(e) => {
            rollback_curtains();
            return Err(e);
        }
    };

    // 3. 写入排除表并在线更新所有活动 ScreenCaptureKit 视频流过滤器
    *EXCLUDED_IDS.lock().unwrap() = ids.clone();
    if let Err(e) = wait_and_exclude(&ids) {
        rollback_curtains();
        return Err(e);
    }

    // 4. SCK 确认排除完成后再显现黑屏，控制端全程无黑帧闪烁
    if let Err(e) = on_main(reveal_curtains) {
        rollback_curtains();
        return Err(e);
    }
    info!(windows = ?ids, "macOS privacy screen curtains active");
    Ok(())
}

/// 显示器增删或分辨率变化时重建黑屏窗口并同步更新 SCK 排除列表
pub(super) fn sync_displays() {
    if EXCLUDED_IDS.lock().unwrap().is_empty() {
        return;
    }
    let ids = match on_main(create_curtains_hidden) {
        Ok(ids) if !ids.is_empty() => ids,
        Ok(_) => return,
        Err(e) => {
            warn!("rebuilding macOS privacy curtains on display change: {e}");
            return;
        }
    };
    *EXCLUDED_IDS.lock().unwrap() = ids.clone();
    if let Err(e) = wait_and_exclude(&ids) {
        warn!("updating ScreenCaptureKit filter after display change: {e}");
        return;
    }
    if let Err(e) = on_main(reveal_curtains) {
        warn!("revealing rebuilt macOS privacy curtains: {e}");
    }
}

// ───────────────────────────── 物理按键紧急退出 ─────────────────────────────

#[derive(Default)]
struct EscapeDetector {
    esc_presses: VecDeque<Instant>,
}

impl EscapeDetector {
    /// 收到一次物理按键按下事件，返回是否触发紧急退出：
    /// * `Ctrl + Option + Esc`（不含 Command / Shift）立即触发；
    /// * 无修饰键 `Esc` 在 1.5 秒内连按 3 次触发。
    fn on_key_down(&mut self, keycode: u16, flags: u64, now: Instant) -> bool {
        if keycode != KVK_ESCAPE {
            return false;
        }
        let mods = flags & MOD_MASK;
        if mods == (FLAG_CONTROL | FLAG_OPTION) {
            self.esc_presses.clear();
            return true;
        }
        if mods != 0 {
            return false;
        }
        while self
            .esc_presses
            .front()
            .is_some_and(|&t| now.saturating_duration_since(t) > ESC_WINDOW)
        {
            self.esc_presses.pop_front();
        }
        self.esc_presses.push_back(now);
        if self.esc_presses.len() >= ESC_COUNT {
            self.esc_presses.clear();
            true
        } else {
            false
        }
    }
}

/// 持有一次 `CFRetain` 计数的 `CFRunLoopRef`，Drop 时自动 `CFRelease`（无论经 channel 交接还是超时丢弃都不泄漏）
struct RetainedRunLoop(*mut c_void);
unsafe impl Send for RetainedRunLoop {}

impl Drop for RetainedRunLoop {
    fn drop(&mut self) {
        if !self.0.is_null() {
            unsafe { CFRelease(self.0) };
        }
    }
}

struct TapCtx {
    port: AtomicPtr<c_void>,
    my_pid: i64,
    detector: Mutex<EscapeDetector>,
    triggered: AtomicBool,
    on_local_exit: fn(),
}

struct EscapeTap {
    run_loop: RetainedRunLoop,
    stop: Arc<AtomicBool>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl EscapeTap {
    fn start(on_local_exit: fn()) -> Result<Self, String> {
        let (tx, rx) = mpsc::channel::<Result<RetainedRunLoop, String>>();
        let stop = Arc::new(AtomicBool::new(false));
        let thread_stop = stop.clone();
        let thread = std::thread::Builder::new()
            .name("airhand-privacy-escape".into())
            .spawn(move || run_escape_tap(on_local_exit, thread_stop, tx))
            .map_err(|e| format!("failed to spawn escape tap thread: {e}"))?;
        let run_loop = match rx.recv_timeout(MAIN_THREAD_TIMEOUT) {
            Ok(Ok(rl)) => rl,
            Ok(Err(e)) => {
                stop.store(true, Ordering::Release);
                let _ = thread.join();
                return Err(e);
            }
            Err(_) => {
                stop.store(true, Ordering::Release);
                return Err("escape tap initialization timed out".to_string());
            }
        };
        Ok(Self {
            run_loop,
            stop,
            thread: Some(thread),
        })
    }

    fn stop(mut self) {
        self.stop.store(true, Ordering::Release);
        unsafe {
            CFRunLoopStop(self.run_loop.0);
            CFRunLoopWakeUp(self.run_loop.0);
        }
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
        // `self.run_loop` 在 join 完成后随 Drop 自动 CFRelease
    }
}

fn run_escape_tap(
    on_local_exit: fn(),
    stop: Arc<AtomicBool>,
    ready: mpsc::Sender<Result<RetainedRunLoop, String>>,
) {
    let ctx = Box::new(TapCtx {
        port: AtomicPtr::new(std::ptr::null_mut()),
        my_pid: std::process::id() as i64,
        detector: Mutex::new(EscapeDetector::default()),
        triggered: AtomicBool::new(false),
        on_local_exit,
    });
    let ctx_ptr = Box::into_raw(ctx);
    let mask = 1u64 << CG_EVENT_KEY_DOWN;
    let mut port = unsafe {
        CGEventTapCreate(
            CG_HID_EVENT_TAP,
            CG_HEAD_INSERT_EVENT_TAP,
            CG_EVENT_TAP_OPTION_LISTEN_ONLY,
            mask,
            escape_tap_callback,
            ctx_ptr.cast(),
        )
    };
    if port.is_null() {
        port = unsafe {
            CGEventTapCreate(
                CG_SESSION_EVENT_TAP,
                CG_HEAD_INSERT_EVENT_TAP,
                CG_EVENT_TAP_OPTION_LISTEN_ONLY,
                mask,
                escape_tap_callback,
                ctx_ptr.cast(),
            )
        };
    }
    if port.is_null() {
        unsafe {
            drop(Box::from_raw(ctx_ptr));
        }
        let _ = ready.send(Err(
            "failed to create CGEventTap for local escape hatch".into()
        ));
        return;
    }

    unsafe {
        (*ctx_ptr).port.store(port, Ordering::Release);
        let source = CFMachPortCreateRunLoopSource(std::ptr::null(), port, 0);
        if source.is_null() {
            CFMachPortInvalidate(port);
            CFRelease(port);
            drop(Box::from_raw(ctx_ptr));
            let _ = ready.send(Err("CFMachPortCreateRunLoopSource returned null".into()));
            return;
        }
        let rl = CFRunLoopGetCurrent();
        CFRetain(rl);
        CFRunLoopAddSource(rl, source, kCFRunLoopCommonModes);
        CGEventTapEnable(port, true);
        if ready.send(Ok(RetainedRunLoop(rl))).is_ok() {
            while !stop.load(Ordering::Acquire) {
                CFRunLoopRunInMode(kCFRunLoopDefaultMode, 0.25, 0);
            }
        }

        CGEventTapEnable(port, false);
        CFRunLoopRemoveSource(rl, source, kCFRunLoopCommonModes);
        CFMachPortInvalidate(port);
        CFRelease(source);
        CFRelease(port);
        drop(Box::from_raw(ctx_ptr));
    }
}

unsafe extern "C" fn escape_tap_callback(
    _proxy: *mut c_void,
    event_type: u32,
    event: *mut c_void,
    user_info: *mut c_void,
) -> *mut c_void {
    if user_info.is_null() {
        return event;
    }
    let ctx = unsafe { &*(user_info as *const TapCtx) };
    if event_type == CG_EVENT_TAP_DISABLED_BY_TIMEOUT
        || event_type == CG_EVENT_TAP_DISABLED_BY_USER_INPUT
    {
        let port = ctx.port.load(Ordering::Acquire);
        if !port.is_null() {
            unsafe { CGEventTapEnable(port, true) };
        }
        return event;
    }
    if event_type != CG_EVENT_KEY_DOWN || event.is_null() {
        return event;
    }
    unsafe {
        if CGEventGetIntegerValueField(event, CG_KEYBOARD_EVENT_AUTOREPEAT) != 0 {
            return event;
        }
        // 忽略 Airhand 自身注入的远端按键
        let user_data = CGEventGetIntegerValueField(event, CG_EVENT_SOURCE_USER_DATA);
        let src_pid = CGEventGetIntegerValueField(event, CG_EVENT_SOURCE_UNIX_PID);
        if user_data == AIRHAND_INJECTED_TAG || src_pid == ctx.my_pid {
            return event;
        }
        let keycode = CGEventGetIntegerValueField(event, CG_KEYBOARD_EVENT_KEYCODE) as u16;
        let flags = CGEventGetFlags(event);
        let fire = ctx
            .detector
            .lock()
            .ok()
            .is_some_and(|mut d| d.on_key_down(keycode, flags, Instant::now()));
        if fire && !ctx.triggered.swap(true, Ordering::AcqRel) {
            (ctx.on_local_exit)();
        }
    }
    event
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn escape_detector_triple_esc_and_ctrl_opt_esc() {
        let mut d = EscapeDetector::default();
        let t0 = Instant::now();

        // Non-escape key ignored
        assert!(!d.on_key_down(0x00, 0, t0));

        // 2 Esc presses within window -> not yet
        assert!(!d.on_key_down(KVK_ESCAPE, 0, t0));
        assert!(!d.on_key_down(KVK_ESCAPE, 0, t0 + Duration::from_millis(400)));
        // 3rd press after window expires -> old presses dropped, count = 2
        assert!(!d.on_key_down(KVK_ESCAPE, 0, t0 + Duration::from_millis(1600)));
        // 3rd press within 1.5s of the 2nd -> triggers!
        assert!(d.on_key_down(KVK_ESCAPE, 0, t0 + Duration::from_millis(1800)));
        // Counter reset after trigger
        assert!(!d.on_key_down(KVK_ESCAPE, 0, t0 + Duration::from_millis(1900)));

        // Cmd+Opt+Esc (Force Quit) must NOT trigger
        assert!(!d.on_key_down(KVK_ESCAPE, FLAG_COMMAND | FLAG_OPTION, t0));
        // Ctrl+Opt+Esc triggers immediately
        assert!(d.on_key_down(KVK_ESCAPE, FLAG_CONTROL | FLAG_OPTION, t0));
    }
}
