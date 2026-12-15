//! Skydive 风格本机物理人类接管与双击 `Esc` 硬急停监听器。
//!
//! * 仅在存在至少一个活跃可写 MCP 会话时通过 [`GuardLease`] 启用（无 MCP 会话时零后台钩子、零开销）；
//! * 严格过滤本程序合成注入事件：
//!   - macOS：忽略带 `AIRHAND_INJECTED_TAG` 的 `CGEvent`；
//!   - Windows：低级钩子回调内仅做原子统计与无锁投递，忽略 `LLMHF_INJECTED` / `LLKHF_INJECTED`，不阻塞系统输入队列；
//! * 物理鼠标累计位移 > 12px 或点击 -> [`McpInterruptReason::HumanMouse`]（250ms 节流）；
//! * 物理键盘常规按键 -> [`McpInterruptReason::HumanKey`]（250ms 节流）；
//! * 500ms 内物理连按两次 `Esc`（经抬起去重忽略按住自动连发）-> [`McpInterruptReason::DoubleEsc`]（绝不节流，触发硬急停）。

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{LazyLock, Mutex};
use std::time::{Duration, Instant};

use airhand_proto::session::McpInterruptReason;
use tokio::sync::broadcast;

const MOUSE_MOVE_THRESHOLD_PX: f64 = 12.0;
const DOUBLE_ESC_WINDOW: Duration = Duration::from_millis(500);
const SOFT_THROTTLE: Duration = Duration::from_millis(250);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct InterruptEvent {
    pub reason: McpInterruptReason,
    pub seq: u64,
}

/// 纯逻辑物理输入接管与双击 Esc 状态机（与平台钩子解耦，便于单元测试）
pub(crate) struct TakeoverTracker {
    last_mouse: Option<(f64, f64)>,
    accum_dist: f64,
    esc_held: bool,
    last_esc_down: Option<Instant>,
    last_soft_emit: Option<Instant>,
}

impl TakeoverTracker {
    pub(crate) fn new() -> Self {
        Self {
            last_mouse: None,
            accum_dist: 0.0,
            esc_held: false,
            last_esc_down: None,
            last_soft_emit: None,
        }
    }

    fn emit_soft(&mut self, now: Instant, reason: McpInterruptReason) -> Option<McpInterruptReason> {
        if self
            .last_soft_emit
            .is_some_and(|t| now.saturating_duration_since(t) < SOFT_THROTTLE)
        {
            return None;
        }
        self.last_soft_emit = Some(now);
        Some(reason)
    }

    pub(crate) fn on_mouse_move(&mut self, x: f64, y: f64, now: Instant) -> Option<McpInterruptReason> {
        if let Some((lx, ly)) = self.last_mouse {
            let d = ((x - lx).powi(2) + (y - ly).powi(2)).sqrt();
            if d.is_finite() {
                self.accum_dist += d;
            }
        }
        self.last_mouse = Some((x, y));
        if self.accum_dist >= MOUSE_MOVE_THRESHOLD_PX {
            self.accum_dist = 0.0;
            return self.emit_soft(now, McpInterruptReason::HumanMouse);
        }
        None
    }

    pub(crate) fn on_mouse_button(&mut self, now: Instant) -> Option<McpInterruptReason> {
        self.accum_dist = 0.0;
        self.emit_soft(now, McpInterruptReason::HumanMouse)
    }

    pub(crate) fn on_key_down(&mut self, is_esc: bool, now: Instant) -> Option<McpInterruptReason> {
        if is_esc {
            if self.esc_held {
                return None;
            }
            self.esc_held = true;
            if let Some(prev) = self.last_esc_down
                && now.saturating_duration_since(prev) <= DOUBLE_ESC_WINDOW
            {
                self.last_esc_down = None;
                // 双击 Esc 硬急停绝不受软节流限制
                return Some(McpInterruptReason::DoubleEsc);
            }
            self.last_esc_down = Some(now);
            return self.emit_soft(now, McpInterruptReason::HumanKey);
        }
        self.emit_soft(now, McpInterruptReason::HumanKey)
    }

    pub(crate) fn on_key_up(&mut self, is_esc: bool) {
        if is_esc {
            self.esc_held = false;
        }
    }
}

static BUS: LazyLock<broadcast::Sender<InterruptEvent>> =
    LazyLock::new(|| broadcast::channel(64).0);
static NEXT_SEQ: AtomicU64 = AtomicU64::new(1);

fn publish(reason: McpInterruptReason) {
    let seq = NEXT_SEQ.fetch_add(1, Ordering::Relaxed);
    let _ = BUS.send(InterruptEvent { reason, seq });
}

struct GuardState {
    leases: usize,
    #[cfg(any(target_os = "macos", windows))]
    handle: Option<platform::HookHandle>,
}

static GUARD: LazyLock<Mutex<GuardState>> = LazyLock::new(|| {
    Mutex::new(GuardState {
        leases: 0,
        #[cfg(any(target_os = "macos", windows))]
        handle: None,
    })
});

/// 订阅被控端物理人类接管 / 双击 Esc 急停事件。
pub fn subscribe() -> broadcast::Receiver<InterruptEvent> {
    BUS.subscribe()
}

/// 活跃可写 MCP 会话持有的监听租约；最后一个租约释放时自动卸载底层输入钩子。
pub struct GuardLease {
    _private: (),
}

impl GuardLease {
    pub fn acquire() -> Result<Self, String> {
        let mut st = GUARD.lock().unwrap();
        #[cfg(any(target_os = "macos", windows))]
        if st.handle.is_none() {
            match platform::start() {
                Ok(h) => st.handle = Some(h),
                Err(e) => return Err(e),
            }
        }
        st.leases += 1;
        Ok(Self { _private: () })
    }
}

impl Drop for GuardLease {
    fn drop(&mut self) {
        #[cfg(any(target_os = "macos", windows))]
        let to_stop = {
            let mut st = GUARD.lock().unwrap();
            st.leases = st.leases.saturating_sub(1);
            if st.leases == 0 {
                st.handle.take()
            } else {
                None
            }
        };
        #[cfg(not(any(target_os = "macos", windows)))]
        {
            let mut st = GUARD.lock().unwrap();
            st.leases = st.leases.saturating_sub(1);
        }
        // 在释放 GUARD 锁之后再停止并 join 钩子线程，杜绝锁内阻塞死锁
        #[cfg(any(target_os = "macos", windows))]
        if let Some(h) = to_stop {
            h.stop();
        }
    }
}

#[cfg(target_os = "macos")]
mod platform {
    use std::ffi::c_void;
    use std::sync::atomic::{AtomicBool, AtomicPtr, Ordering};
    use std::sync::{Arc, Mutex, mpsc};
    use std::time::{Duration, Instant};

    use tracing::debug;

    use super::{TakeoverTracker, publish};
    use crate::host::privacy::macos::AIRHAND_INJECTED_TAG;

    const KVK_ESCAPE: i64 = 0x35;
    const KCG_HID_EVENT_TAP: u32 = 0;
    const KCG_SESSION_EVENT_TAP: u32 = 1;
    const KCG_HEAD_INSERT_EVENT_TAP: u32 = 0;
    const KCG_EVENT_TAP_OPTION_LISTEN_ONLY: u32 = 1;
    const CG_EVENT_SOURCE_USER_DATA: u32 = 42;
    const CG_KEYBOARD_EVENT_KEYCODE: u32 = 9;
    const CG_KEYBOARD_EVENT_AUTOREPEAT: u32 = 8;

    const EV_LEFT_MOUSE_DOWN: u32 = 1;
    const EV_RIGHT_MOUSE_DOWN: u32 = 3;
    const EV_MOUSE_MOVED: u32 = 5;
    const EV_LEFT_MOUSE_DRAGGED: u32 = 6;
    const EV_RIGHT_MOUSE_DRAGGED: u32 = 7;
    const EV_KEY_DOWN: u32 = 10;
    const EV_KEY_UP: u32 = 11;
    const EV_OTHER_MOUSE_DOWN: u32 = 25;
    const EV_TAP_DISABLED_BY_TIMEOUT: u32 = 0xFFFF_FFFE;
    const EV_TAP_DISABLED_BY_USER_INPUT: u32 = 0xFFFF_FFFF;

    #[repr(C)]
    #[derive(Clone, Copy)]
    struct CGPointRaw {
        x: f64,
        y: f64,
    }

    type CGEventTapCallBack = unsafe extern "C" fn(
        proxy: *mut c_void,
        event_type: u32,
        event: *mut c_void,
        user_info: *mut c_void,
    ) -> *mut c_void;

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
        fn CGEventGetIntegerValueField(event: *mut c_void, field: u32) -> i64;
        fn CGEventGetLocation(event: *mut c_void) -> CGPointRaw;
    }

    #[link(name = "CoreFoundation", kind = "framework")]
    unsafe extern "C" {
        static kCFRunLoopCommonModes: *const c_void;
        static kCFRunLoopDefaultMode: *const c_void;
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
        fn CFRunLoopWakeUp(rl: *mut c_void);
        fn CFRetain(cf: *const c_void) -> *const c_void;
        fn CFRelease(cf: *const c_void);
    }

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
        tap_port: AtomicPtr<c_void>,
        tracker: Mutex<TakeoverTracker>,
    }

    unsafe extern "C" fn callback(
        _proxy: *mut c_void,
        event_type: u32,
        event: *mut c_void,
        user_info: *mut c_void,
    ) -> *mut c_void {
        if user_info.is_null() {
            return event;
        }
        let ctx = unsafe { &*(user_info as *const TapCtx) };
        if event_type == EV_TAP_DISABLED_BY_TIMEOUT || event_type == EV_TAP_DISABLED_BY_USER_INPUT {
            let port = ctx.tap_port.load(Ordering::Acquire);
            if !port.is_null() {
                unsafe { CGEventTapEnable(port, true) };
            }
            return event;
        }
        if event.is_null() {
            return event;
        }
        let tag = unsafe { CGEventGetIntegerValueField(event, CG_EVENT_SOURCE_USER_DATA) };
        if tag == AIRHAND_INJECTED_TAG {
            return event;
        }

        let now = Instant::now();
        let emitted = if let Ok(mut tr) = ctx.tracker.try_lock() {
            match event_type {
                EV_MOUSE_MOVED | EV_LEFT_MOUSE_DRAGGED | EV_RIGHT_MOUSE_DRAGGED => {
                    let pt = unsafe { CGEventGetLocation(event) };
                    tr.on_mouse_move(pt.x, pt.y, now)
                }
                EV_LEFT_MOUSE_DOWN | EV_RIGHT_MOUSE_DOWN | EV_OTHER_MOUSE_DOWN => {
                    tr.on_mouse_button(now)
                }
                EV_KEY_DOWN => {
                    let autorepeat =
                        unsafe { CGEventGetIntegerValueField(event, CG_KEYBOARD_EVENT_AUTOREPEAT) };
                    let keycode =
                        unsafe { CGEventGetIntegerValueField(event, CG_KEYBOARD_EVENT_KEYCODE) };
                    if autorepeat != 0 && keycode == KVK_ESCAPE {
                        None
                    } else {
                        tr.on_key_down(keycode == KVK_ESCAPE, now)
                    }
                }
                EV_KEY_UP => {
                    let keycode =
                        unsafe { CGEventGetIntegerValueField(event, CG_KEYBOARD_EVENT_KEYCODE) };
                    tr.on_key_up(keycode == KVK_ESCAPE);
                    None
                }
                _ => None,
            }
        } else {
            None
        };
        if let Some(reason) = emitted {
            publish(reason);
        }
        event
    }

    pub(super) struct HookHandle {
        run_loop: RetainedRunLoop,
        stop: Arc<AtomicBool>,
        thread: Option<std::thread::JoinHandle<()>>,
    }

    impl HookHandle {
        pub(super) fn stop(mut self) {
            self.stop.store(true, Ordering::Release);
            unsafe {
                CFRunLoopStop(self.run_loop.0);
                CFRunLoopWakeUp(self.run_loop.0);
            }
            if let Some(t) = self.thread.take() {
                let _ = t.join();
            }
            // `self.run_loop` 在 join 完成后经 Drop 释放，彻底杜绝 UAF
        }
    }

    pub(super) fn start() -> Result<HookHandle, String> {
        let stop = Arc::new(AtomicBool::new(false));
        let stop_clone = stop.clone();
        let (ready_tx, ready_rx) = mpsc::sync_channel::<Result<RetainedRunLoop, String>>(1);

        let thread = std::thread::Builder::new()
            .name("airhand-mcp-guard".into())
            .spawn(move || {
                let ctx = Box::new(TapCtx {
                    tap_port: AtomicPtr::new(std::ptr::null_mut()),
                    tracker: Mutex::new(TakeoverTracker::new()),
                });
                let ctx_ptr = Box::into_raw(ctx);
                let mask: u64 = (1 << EV_LEFT_MOUSE_DOWN)
                    | (1 << EV_RIGHT_MOUSE_DOWN)
                    | (1 << EV_MOUSE_MOVED)
                    | (1 << EV_LEFT_MOUSE_DRAGGED)
                    | (1 << EV_RIGHT_MOUSE_DRAGGED)
                    | (1 << EV_KEY_DOWN)
                    | (1 << EV_KEY_UP)
                    | (1 << EV_OTHER_MOUSE_DOWN);
                let mut tap = unsafe {
                    CGEventTapCreate(
                        KCG_HID_EVENT_TAP,
                        KCG_HEAD_INSERT_EVENT_TAP,
                        KCG_EVENT_TAP_OPTION_LISTEN_ONLY,
                        mask,
                        callback,
                        ctx_ptr.cast(),
                    )
                };
                if tap.is_null() {
                    tap = unsafe {
                        CGEventTapCreate(
                            KCG_SESSION_EVENT_TAP,
                            KCG_HEAD_INSERT_EVENT_TAP,
                            KCG_EVENT_TAP_OPTION_LISTEN_ONLY,
                            mask,
                            callback,
                            ctx_ptr.cast(),
                        )
                    };
                }
                if tap.is_null() {
                    debug!("CGEventTapCreate for MCP human takeover guard unavailable");
                    unsafe { drop(Box::from_raw(ctx_ptr)) };
                    let _ = ready_tx.send(Err("CGEventTapCreate returned null".into()));
                    return;
                }
                unsafe { (*ctx_ptr).tap_port.store(tap, Ordering::Release) };
                let src = unsafe { CFMachPortCreateRunLoopSource(std::ptr::null(), tap, 0) };
                if src.is_null() {
                    unsafe {
                        CFMachPortInvalidate(tap);
                        CFRelease(tap);
                        drop(Box::from_raw(ctx_ptr));
                    }
                    let _ = ready_tx.send(Err("CFMachPortCreateRunLoopSource returned null".into()));
                    return;
                }
                unsafe {
                    let rl = CFRunLoopGetCurrent();
                    CFRetain(rl);
                    CFRunLoopAddSource(rl, src, kCFRunLoopCommonModes);
                    CGEventTapEnable(tap, true);
                    if ready_tx.send(Ok(RetainedRunLoop(rl))).is_ok() {
                        while !stop_clone.load(Ordering::Acquire) {
                            CFRunLoopRunInMode(kCFRunLoopDefaultMode, 0.25, 0);
                        }
                    }
                    CGEventTapEnable(tap, false);
                    CFRunLoopRemoveSource(rl, src, kCFRunLoopCommonModes);
                    CFMachPortInvalidate(tap);
                    CFRelease(src);
                    CFRelease(tap);
                    drop(Box::from_raw(ctx_ptr));
                }
            })
            .map_err(|e| format!("failed to spawn macOS guard thread: {e}"))?;

        match ready_rx.recv_timeout(Duration::from_secs(2)) {
            Ok(Ok(run_loop)) => Ok(HookHandle {
                run_loop,
                stop,
                thread: Some(thread),
            }),
            Ok(Err(e)) => {
                let _ = thread.join();
                Err(e)
            }
            Err(_) => {
                stop.store(true, Ordering::Release);
                let _ = thread.join();
                Err("timed out waiting for macOS guard CGEventTap".into())
            }
        }
    }
}

#[cfg(windows)]
mod platform {
    use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
    use std::sync::{Arc, mpsc};
    use std::time::{Duration, Instant};

    use airhand_proto::session::McpInterruptReason;
    use tracing::debug;
    use windows::Win32::Foundation::{LPARAM, LRESULT, WPARAM};
    use windows::Win32::System::LibraryLoader::GetModuleHandleW;
    use windows::Win32::System::SystemInformation::GetTickCount64;
    use windows::Win32::System::Threading::GetCurrentThreadId;
    use windows::Win32::UI::Input::KeyboardAndMouse::VK_ESCAPE;
    use windows::Win32::UI::WindowsAndMessaging::{
        CallNextHookEx, DispatchMessageW, GetMessageW, KBDLLHOOKSTRUCT, LLKHF_INJECTED,
        LLMHF_INJECTED, MSG, MSLLHOOKSTRUCT, PM_NOREMOVE, PeekMessageW, PostThreadMessageW,
        SetWindowsHookExW, TranslateMessage, UnhookWindowsHookEx, WH_KEYBOARD_LL, WH_MOUSE_LL,
        WM_KEYDOWN, WM_KEYUP, WM_LBUTTONDOWN, WM_MBUTTONDOWN, WM_MOUSEMOVE, WM_QUIT,
        WM_RBUTTONDOWN, WM_SYSKEYDOWN, WM_SYSKEYUP, WM_USER,
    };

    use super::{TakeoverTracker, publish};

    /// 钩子回调严格无锁、无堆分配、不丢 `DoubleEsc`：
    /// * 鼠标高频位移写入合并原子坐标（允许覆盖旧位置，绝不挤占键盘事件）；
    /// * `Esc` 按下/抬起与双击判定直接在无锁原子上完成并单调递增 `DOUBLE_ESC_SEQ`，绝不会因队列满而丢失或卡死 `esc_held`。
    static MOUSE_POS: AtomicU64 = AtomicU64::new(0);
    static MOUSE_MOVE_SEQ: AtomicU64 = AtomicU64::new(0);
    static MOUSE_BTN_SEQ: AtomicU64 = AtomicU64::new(0);
    static KEY_DOWN_SEQ: AtomicU64 = AtomicU64::new(0);
    static DOUBLE_ESC_SEQ: AtomicU64 = AtomicU64::new(0);
    static ESC_HELD: AtomicBool = AtomicBool::new(false);
    static LAST_ESC_DOWN_MS: AtomicU64 = AtomicU64::new(0);

    #[inline]
    fn pack_pt(x: i32, y: i32) -> u64 {
        (u64::from(x as u32)) | (u64::from(y as u32) << 32)
    }

    #[inline]
    fn unpack_pt(v: u64) -> (i32, i32) {
        ((v & 0xFFFF_FFFF) as u32 as i32, (v >> 32) as u32 as i32)
    }

    unsafe extern "system" fn mouse_proc(code: i32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
        if code >= 0 && lparam.0 != 0 {
            let info = unsafe { &*(lparam.0 as *const MSLLHOOKSTRUCT) };
            // Windows 硬件标记所有 SendInput 合成事件为 LLMHF_INJECTED
            if (info.flags & LLMHF_INJECTED) == 0 {
                match wparam.0 as u32 {
                    WM_MOUSEMOVE => {
                        MOUSE_POS.store(pack_pt(info.pt.x, info.pt.y), Ordering::Relaxed);
                        MOUSE_MOVE_SEQ.fetch_add(1, Ordering::Release);
                    }
                    WM_LBUTTONDOWN | WM_RBUTTONDOWN | WM_MBUTTONDOWN => {
                        MOUSE_BTN_SEQ.fetch_add(1, Ordering::Release);
                    }
                    _ => {}
                }
            }
        }
        unsafe { CallNextHookEx(None, code, wparam, lparam) }
    }

    unsafe extern "system" fn kb_proc(code: i32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
        if code >= 0 && lparam.0 != 0 {
            let info = unsafe { &*(lparam.0 as *const KBDLLHOOKSTRUCT) };
            if (info.flags.0 & LLKHF_INJECTED.0) == 0 {
                let is_esc = info.vkCode == VK_ESCAPE.0 as u32;
                match wparam.0 as u32 {
                    WM_KEYDOWN | WM_SYSKEYDOWN => {
                        if is_esc {
                            if !ESC_HELD.swap(true, Ordering::AcqRel) {
                                let now_ms = unsafe { GetTickCount64() };
                                let prev = LAST_ESC_DOWN_MS.swap(now_ms, Ordering::AcqRel);
                                if prev != 0 && now_ms.saturating_sub(prev) <= 500 {
                                    LAST_ESC_DOWN_MS.store(0, Ordering::Release);
                                    DOUBLE_ESC_SEQ.fetch_add(1, Ordering::AcqRel);
                                } else {
                                    KEY_DOWN_SEQ.fetch_add(1, Ordering::Release);
                                }
                            }
                        } else {
                            KEY_DOWN_SEQ.fetch_add(1, Ordering::Release);
                        }
                    }
                    WM_KEYUP | WM_SYSKEYUP if is_esc => {
                        ESC_HELD.store(false, Ordering::Release);
                    }
                    _ => {}
                }
            }
        }
        unsafe { CallNextHookEx(None, code, wparam, lparam) }
    }

    pub(super) struct HookHandle {
        hook_tid: Arc<AtomicU32>,
        worker_stop: Arc<AtomicBool>,
        hook_thread: Option<std::thread::JoinHandle<()>>,
        worker_thread: Option<std::thread::JoinHandle<()>>,
    }

    impl HookHandle {
        pub(super) fn stop(mut self) {
            self.worker_stop.store(true, Ordering::Release);
            let tid = self.hook_tid.load(Ordering::Acquire);
            if tid != 0 {
                unsafe {
                    let _ = PostThreadMessageW(tid, WM_QUIT, WPARAM(0), LPARAM(0));
                }
            }
            if let Some(t) = self.hook_thread.take() {
                let _ = t.join();
            }
            if let Some(t) = self.worker_thread.take() {
                let _ = t.join();
            }
        }
    }

    pub(super) fn start() -> Result<HookHandle, String> {
        ESC_HELD.store(false, Ordering::Release);
        LAST_ESC_DOWN_MS.store(0, Ordering::Release);

        let hook_tid = Arc::new(AtomicU32::new(0));
        let tid_clone = hook_tid.clone();
        let (ready_tx, ready_rx) = mpsc::sync_channel::<Result<(), String>>(1);
        let hook_thread = std::thread::Builder::new()
            .name("airhand-mcp-guard-hook".into())
            .spawn(move || unsafe {
                crate::host::desktop::follow();
                let mut msg = MSG::default();
                // 按 MSDN 要求先强制创建线程 Win32 消息队列，保证 PostThreadMessageW(WM_QUIT) 永不竞态丢失
                let _ = PeekMessageW(&mut msg, None, WM_USER, WM_USER, PM_NOREMOVE);
                let tid = GetCurrentThreadId();
                tid_clone.store(tid, Ordering::Release);

                let hinst = GetModuleHandleW(None).ok().map(Into::into);
                let kh = SetWindowsHookExW(WH_KEYBOARD_LL, Some(kb_proc), hinst, 0).ok();
                let mh = SetWindowsHookExW(WH_MOUSE_LL, Some(mouse_proc), hinst, 0).ok();
                if kh.is_none() {
                    debug!("Windows WH_KEYBOARD_LL unavailable for MCP guard");
                    if let Some(h) = mh {
                        let _ = UnhookWindowsHookEx(h);
                    }
                    tid_clone.store(0, Ordering::Release);
                    let _ = ready_tx.send(Err("WH_KEYBOARD_LL installation failed".into()));
                    return;
                }
                let _ = ready_tx.send(Ok(()));
                while GetMessageW(&mut msg, None, 0, 0).0 > 0 {
                    let _ = TranslateMessage(&msg);
                    DispatchMessageW(&msg);
                }
                if let Some(h) = mh {
                    let _ = UnhookWindowsHookEx(h);
                }
                if let Some(h) = kh {
                    let _ = UnhookWindowsHookEx(h);
                }
                tid_clone.store(0, Ordering::Release);
            })
            .map_err(|e| format!("failed to spawn Windows guard hook thread: {e}"))?;

        match ready_rx.recv_timeout(Duration::from_secs(2)) {
            Ok(Ok(())) => {}
            Ok(Err(e)) => {
                let _ = hook_thread.join();
                return Err(e);
            }
            Err(_) => {
                let tid = hook_tid.load(Ordering::Acquire);
                if tid != 0 {
                    unsafe {
                        let _ = PostThreadMessageW(tid, WM_QUIT, WPARAM(0), LPARAM(0));
                    }
                }
                let _ = hook_thread.join();
                return Err("timed out waiting for Windows MCP guard hook".into());
            }
        }

        let worker_stop = Arc::new(AtomicBool::new(false));
        let stop_clone = worker_stop.clone();
        let worker_thread = std::thread::Builder::new()
            .name("airhand-mcp-guard-worker".into())
            .spawn(move || {
                let mut tracker = TakeoverTracker::new();
                let mut seen_double_esc = DOUBLE_ESC_SEQ.load(Ordering::Acquire);
                let mut seen_key = KEY_DOWN_SEQ.load(Ordering::Acquire);
                let mut seen_btn = MOUSE_BTN_SEQ.load(Ordering::Acquire);
                let mut seen_move = MOUSE_MOVE_SEQ.load(Ordering::Acquire);

                while !stop_clone.load(Ordering::Acquire) {
                    let now = Instant::now();
                    let cur_de = DOUBLE_ESC_SEQ.load(Ordering::Acquire);
                    if cur_de != seen_double_esc {
                        seen_double_esc = cur_de;
                        publish(McpInterruptReason::DoubleEsc);
                    }
                    let cur_btn = MOUSE_BTN_SEQ.load(Ordering::Acquire);
                    if cur_btn != seen_btn {
                        seen_btn = cur_btn;
                        if let Some(r) = tracker.on_mouse_button(now) {
                            publish(r);
                        }
                    }
                    let cur_key = KEY_DOWN_SEQ.load(Ordering::Acquire);
                    if cur_key != seen_key {
                        seen_key = cur_key;
                        if let Some(r) = tracker.on_key_down(false, now) {
                            publish(r);
                        }
                    }
                    let cur_move = MOUSE_MOVE_SEQ.load(Ordering::Acquire);
                    if cur_move != seen_move {
                        seen_move = cur_move;
                        let (x, y) = unpack_pt(MOUSE_POS.load(Ordering::Relaxed));
                        if let Some(r) = tracker.on_mouse_move(f64::from(x), f64::from(y), now) {
                            publish(r);
                        }
                    }
                    std::thread::sleep(Duration::from_millis(8));
                }
            })
            .map_err(|e| format!("failed to spawn Windows guard worker thread: {e}"))?;

        Ok(HookHandle {
            hook_tid,
            worker_stop,
            hook_thread: Some(hook_thread),
            worker_thread: Some(worker_thread),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tracker_filters_jitter_detects_mouse_takeover_and_dedups_double_esc() {
        let mut tr = TakeoverTracker::new();
        let t0 = Instant::now();
        // Micro desk jitter (<12px) does not interrupt
        assert_eq!(tr.on_mouse_move(100.0, 100.0, t0), None);
        assert_eq!(tr.on_mouse_move(105.0, 102.0, t0), None);
        // Deliberate movement (>=12px cumulative) triggers HumanMouse
        assert_eq!(
            tr.on_mouse_move(115.0, 102.0, t0 + Duration::from_millis(10)),
            Some(McpInterruptReason::HumanMouse)
        );
        // Second move within 250ms throttle is coalesced
        assert_eq!(
            tr.on_mouse_move(200.0, 102.0, t0 + Duration::from_millis(40)),
            None
        );

        // First Esc after throttle -> HumanKey; held auto-repeat ignored; release + second Esc within 500ms -> DoubleEsc (never throttled!)
        let t1 = t0 + Duration::from_millis(300);
        assert_eq!(tr.on_key_down(true, t1), Some(McpInterruptReason::HumanKey));
        assert_eq!(tr.on_key_down(true, t1 + Duration::from_millis(30)), None);
        tr.on_key_up(true);
        assert_eq!(
            tr.on_key_down(true, t1 + Duration::from_millis(120)),
            Some(McpInterruptReason::DoubleEsc)
        );
    }
}
