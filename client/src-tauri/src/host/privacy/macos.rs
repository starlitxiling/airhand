//! macOS 隐私屏（防窥黑屏）：每块显示器一个无边框黑色 `NSWindow` + ScreenCaptureKit 窗口排除 + 物理按键紧急退出。
//!
//! # 零闪黑激活顺序
//! 1. 先检查系统权限（屏幕录制 + 辅助功能）并启动只听型 `CGEventTap` 紧急退出钩子（确保本机用户一定能退出）；
//! 2. 在主线程为每块 `NSScreen` 创建 `alphaValue = 0.0` 的透明黑屏窗口并 `orderFrontRegardless`（获得 `CGWindowID`）；
//! 3. 登记所有黑屏窗口 ID 到全局排除列表，并等待 `SCShareableContent` 枚举到全部黑屏窗口，通过
//!    `SCStream::updateContentFilter_completionHandler` 在线更新所有活动视频流（不中断流、不丢帧）；
//! 4. 仅当全部采集流都已排除黑屏窗口后，再将 `alphaValue` 置为 `1.0` 并注册
//!    `NSApplicationDidChangeScreenParametersNotification` 监听 —— 控制端画面全程零黑屏闪烁。
//!
//! # 多屏热插拔 / 分辨率变化双缓冲切换顺序
//! 1. 比对规范化多屏几何签名，若屏幕布局未变化（或切换瞬间为空）则跳过，避免无意义重建；
//! 2. 保留旧黑屏窗口不动，在主线程为当前全部 `NSScreen` 创建 `alphaValue = 0.0` 的新黑屏窗口；
//! 3. 将 `old_ids ∪ new_ids` 写入排除表，等待 `SCShareableContent` 看到全部 `new_ids` 并刷新所有活动流；
//! 4. 先显现全部新黑屏（`alphaValue = 1.0` + `orderFrontRegardless`），再关闭旧黑屏（零露屏、零闪黑）；
//! 5. 最后将排除表收敛为 `new_ids` 并清理活动流中的旧窗口引用。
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
use objc2::{MainThreadMarker, MainThreadOnly, define_class, msg_send, sel};
use objc2_app_kit::{
    NSApplicationDidChangeScreenParametersNotification, NSBackingStoreType, NSColor, NSScreen,
    NSScreenSaverWindowLevel, NSWindow, NSWindowAnimationBehavior, NSWindowCollectionBehavior,
    NSWindowStyleMask,
};
use objc2_foundation::{NSNotification, NSNotificationCenter, NSObject, NSRect};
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
    fn CFRunLoopRunInMode(
        mode: *const c_void,
        seconds: f64,
        return_after_source_handled: u8,
    ) -> i32;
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
/// 合并高频屏幕参数变更通知，防止通知风暴时派生过多同步线程
static SCREEN_SYNC: SyncCoalescer = SyncCoalescer::new();

thread_local! {
    /// 主线程专属：当前已显现的黑屏窗口集合
    static CURTAINS: RefCell<Vec<Retained<AirhandCurtainWindow>>> = const { RefCell::new(Vec::new()) };
    /// 主线程专属：热插拔双缓冲过渡期间暂存的透明（alpha=0）新黑屏窗口集合
    static PENDING_CURTAINS: RefCell<Vec<Retained<AirhandCurtainWindow>>> = const { RefCell::new(Vec::new()) };
    /// 主线程专属：当前活动黑屏对应的规范化多屏几何签名
    static CURRENT_LAYOUT: RefCell<Vec<ScreenSignature>> = const { RefCell::new(Vec::new()) };
    /// 主线程专属：`NSApplicationDidChangeScreenParametersNotification` 观察者
    static SCREEN_OBSERVER: RefCell<Option<Retained<ScreenParamObserver>>> = const { RefCell::new(None) };
}

/// 在 Tauri `.setup()` 中调用，登记用于向主线程派发 AppKit 操作的 `AppHandle`
pub(crate) fn init(app: AppHandle) {
    let _ = APP.set(app);
}

pub(super) fn supported() -> bool {
    true
}

/// 返回当前需要从 ScreenCaptureKit 排除的黑屏窗口 ID（供 `sck.rs` 新开流时使用）
pub(crate) fn excluded_window_ids() -> Vec<u32> {
    EXCLUDED_IDS.lock().unwrap().clone()
}

// ───────────────────────────── 多屏几何签名与变更判定 ─────────────────────────────

/// 单个显示器的几何与缩放签名（AppKit 点坐标放大 10 倍取整、缩放倍率放大 100 倍取整），
/// 用于过滤无意义的重复重建并识别多屏增删、排列变化、分辨率变更及 Retina 缩放变化。
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
struct ScreenSignature {
    x_tenths: i64,
    y_tenths: i64,
    w_tenths: i64,
    h_tenths: i64,
    scale_x100: i32,
}

impl ScreenSignature {
    fn from_rect(x: f64, y: f64, w: f64, h: f64, scale: f64) -> Option<Self> {
        if !x.is_finite()
            || !y.is_finite()
            || !w.is_finite()
            || !h.is_finite()
            || w <= 0.0
            || h <= 0.0
        {
            return None;
        }
        let scale = if scale.is_finite() && scale > 0.0 {
            scale
        } else {
            1.0
        };
        Some(Self {
            x_tenths: (x * 10.0).round() as i64,
            y_tenths: (y * 10.0).round() as i64,
            w_tenths: (w * 10.0).round() as i64,
            h_tenths: (h * 10.0).round() as i64,
            scale_x100: (scale * 100.0).round() as i32,
        })
    }
}

/// 规范化多屏布局签名：剔除无效尺寸并按确定顺序排序，避免枚举顺序抖动触发重建。
fn normalize_screen_layout(
    raw: impl IntoIterator<Item = (f64, f64, f64, f64, f64)>,
) -> Vec<ScreenSignature> {
    let mut sigs: Vec<ScreenSignature> = raw
        .into_iter()
        .filter_map(|(x, y, w, h, s)| ScreenSignature::from_rect(x, y, w, h, s))
        .collect();
    sigs.sort_unstable();
    sigs
}

/// 判断屏幕布局是否需要重建黑屏窗口（空列表跳过，避免模式切换瞬间的短暂空列表误撤现有黑屏）。
fn layout_needs_rebuild(current: &[ScreenSignature], next: &[ScreenSignature]) -> bool {
    !next.is_empty() && current != next
}

/// 合并旧窗口 ID 与新窗口 ID（过滤 0、去重并保持顺序），用于过渡期同时排除新旧两套黑屏窗口。
fn merge_window_ids(old_ids: &[u32], new_ids: &[u32]) -> Vec<u32> {
    let mut merged = Vec::with_capacity(old_ids.len() + new_ids.len());
    for &id in old_ids.iter().chain(new_ids.iter()) {
        if id != 0 && !merged.contains(&id) {
            merged.push(id);
        }
    }
    merged
}

/// 合并高频屏幕变更通知的无锁状态机：同一时刻最多跑一个后台同步循环，且不漏掉尾随通知。
struct SyncCoalescer {
    pending: AtomicBool,
    running: AtomicBool,
}

impl SyncCoalescer {
    const fn new() -> Self {
        Self {
            pending: AtomicBool::new(false),
            running: AtomicBool::new(false),
        }
    }

    fn mark_and_try_acquire(&self) -> bool {
        self.pending.store(true, Ordering::SeqCst);
        self.running
            .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
            .is_ok()
    }

    fn clear_pending(&self) {
        self.pending.store(false, Ordering::SeqCst);
    }

    fn finish_or_continue(&self) -> bool {
        if self.pending.load(Ordering::SeqCst) {
            return true;
        }
        self.running.store(false, Ordering::SeqCst);
        // 清除 running 后再检查 pending，避免 ARM64 上与并发 mark_and_try_acquire 之间丢失唤醒
        self.pending.load(Ordering::SeqCst)
            && self
                .running
                .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
                .is_ok()
    }

    fn abort_start(&self) {
        self.running.store(false, Ordering::SeqCst);
    }
}

/// 在后台线程触发 `crate::host::privacy::sync_displays()`，绝不在主线程通知回调里争抢 `OP_LOCK`。
fn trigger_async_display_sync() {
    if !SCREEN_SYNC.mark_and_try_acquire() {
        return;
    }
    if let Err(e) = std::thread::Builder::new()
        .name("airhand-privacy-display-sync".into())
        .spawn(|| {
            loop {
                SCREEN_SYNC.clear_pending();
                crate::host::privacy::sync_displays();
                if !SCREEN_SYNC.finish_or_continue() {
                    break;
                }
            }
        })
    {
        SCREEN_SYNC.abort_start();
        warn!("failed to spawn macOS privacy display sync thread: {e}");
    }
}

// ───────────────────────────── 无边框黑屏窗口与屏幕变更观察者 ─────────────────────────────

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
        w.setHidesOnDeactivate(false);
        w.setIgnoresMouseEvents(true);
        w.setExcludedFromWindowsMenu(true);
        w.setAnimationBehavior(NSWindowAnimationBehavior::None);
        w.setLevel(NSScreenSaverWindowLevel);
        w.setCollectionBehavior(
            NSWindowCollectionBehavior::CanJoinAllSpaces
                | NSWindowCollectionBehavior::FullScreenAuxiliary
                | NSWindowCollectionBehavior::Stationary
                | NSWindowCollectionBehavior::IgnoresCycle,
        );
        // 显式按目标显示器全局坐标定位（覆盖负坐标副屏与混合 Retina 2x/1x 场景）
        w.setFrame_display(frame, true);
        w.orderFrontRegardless();
        w
    }
}

define_class!(
    // SAFETY: 仅作为 NSNotificationCenter 观察者转发屏幕参数变更事件到后台线程；无自定义实例变量。
    #[unsafe(super(NSObject))]
    #[thread_kind = MainThreadOnly]
    #[name = "AirhandScreenParamObserver"]
    struct ScreenParamObserver;

    impl ScreenParamObserver {
        #[unsafe(method(screenParametersChanged:))]
        fn screen_parameters_changed(&self, _notification: Option<&NSNotification>) {
            trigger_async_display_sync();
        }
    }
);

impl ScreenParamObserver {
    fn new(mtm: MainThreadMarker) -> Retained<Self> {
        // SAFETY: 在主线程调用 NSObject 标准 init 构造观察者对象。
        unsafe { msg_send![Self::alloc(mtm), init] }
    }
}

fn install_screen_observer(mtm: MainThreadMarker) {
    SCREEN_OBSERVER.with(|cell| {
        let mut slot = cell.borrow_mut();
        if slot.is_some() {
            return;
        }
        let observer = ScreenParamObserver::new(mtm);
        let center = NSNotificationCenter::defaultCenter();
        unsafe {
            center.addObserver_selector_name_object(
                &observer,
                sel!(screenParametersChanged:),
                Some(NSApplicationDidChangeScreenParametersNotification),
                None,
            );
        }
        *slot = Some(observer);
    });
}

fn remove_screen_observer(_mtm: MainThreadMarker) {
    SCREEN_OBSERVER.with(|cell| {
        if let Some(observer) = cell.borrow_mut().take() {
            let center = NSNotificationCenter::defaultCenter();
            unsafe {
                center.removeObserver(&observer);
            }
        }
    });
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

fn collect_screen_frames(mtm: MainThreadMarker) -> (Vec<NSRect>, Vec<ScreenSignature>) {
    let screens = NSScreen::screens(mtm);
    let mut frames = Vec::with_capacity(screens.count());
    let mut raw = Vec::with_capacity(screens.count());
    for i in 0..screens.count() {
        let screen = screens.objectAtIndex(i);
        let frame = screen.frame();
        let scale = screen.backingScaleFactor();
        if ScreenSignature::from_rect(
            frame.origin.x,
            frame.origin.y,
            frame.size.width,
            frame.size.height,
            scale,
        )
        .is_some()
        {
            frames.push(frame);
            raw.push((
                frame.origin.x,
                frame.origin.y,
                frame.size.width,
                frame.size.height,
                scale,
            ));
        }
    }
    (frames, normalize_screen_layout(raw))
}

fn create_staged_windows(frames: &[NSRect], mtm: MainThreadMarker) -> Vec<u32> {
    let mut windows = Vec::with_capacity(frames.len());
    let mut ids = Vec::with_capacity(frames.len());
    for &frame in frames {
        let w = AirhandCurtainWindow::new(frame, mtm);
        let id = w.windowNumber();
        if id > 0 {
            ids.push(id as u32);
            windows.push(w);
        } else {
            warn!(
                ?frame,
                "new macOS privacy curtain returned invalid windowNumber"
            );
            w.close();
        }
    }
    PENDING_CURTAINS.with(|cell| {
        let stale = std::mem::replace(&mut *cell.borrow_mut(), windows);
        for w in stale {
            w.close();
        }
    });
    ids
}

fn stage_curtains_hidden(mtm: MainThreadMarker) -> (Vec<u32>, Vec<ScreenSignature>) {
    let (frames, layout) = collect_screen_frames(mtm);
    if frames.is_empty() {
        return (Vec::new(), Vec::new());
    }
    let ids = create_staged_windows(&frames, mtm);
    (ids, layout)
}

enum StageOutcome {
    Unchanged,
    Staged {
        ids: Vec<u32>,
        layout: Vec<ScreenSignature>,
    },
}

fn stage_curtains_if_changed(mtm: MainThreadMarker) -> StageOutcome {
    let (frames, next_layout) = collect_screen_frames(mtm);
    let needs_rebuild =
        CURRENT_LAYOUT.with(|cell| layout_needs_rebuild(&cell.borrow(), &next_layout));
    if !needs_rebuild {
        return StageOutcome::Unchanged;
    }
    let ids = create_staged_windows(&frames, mtm);
    if ids.is_empty() {
        return StageOutcome::Unchanged;
    }
    StageOutcome::Staged {
        ids,
        layout: next_layout,
    }
}

/// 先将所有暂存的新黑屏窗口显现并置顶，再关闭旧黑屏窗口，确保现有屏幕全程无缝覆盖
fn commit_staged_curtains(_mtm: MainThreadMarker, layout: Vec<ScreenSignature>) {
    let staged = PENDING_CURTAINS.with(|cell| std::mem::take(&mut *cell.borrow_mut()));
    for w in &staged {
        w.setAlphaValue(1.0);
        w.orderFrontRegardless();
    }
    let old = CURTAINS.with(|cell| std::mem::replace(&mut *cell.borrow_mut(), staged));
    for w in old {
        w.close();
    }
    CURRENT_LAYOUT.with(|cell| *cell.borrow_mut() = layout);
}

fn discard_staged_curtains(_mtm: MainThreadMarker) {
    PENDING_CURTAINS.with(|cell| {
        for w in cell.borrow_mut().drain(..) {
            w.close();
        }
    });
}

fn teardown_curtains_and_observer(mtm: MainThreadMarker) {
    remove_screen_observer(mtm);
    PENDING_CURTAINS.with(|cell| {
        for w in cell.borrow_mut().drain(..) {
            w.close();
        }
    });
    CURTAINS.with(|cell| {
        for w in cell.borrow_mut().drain(..) {
            w.close();
        }
    });
    CURRENT_LAYOUT.with(|cell| cell.borrow_mut().clear());
}

fn wait_and_exclude(exclude_ids: &[u32], required_ids: &[u32]) -> Result<(), String> {
    let mut last_err = String::new();
    for attempt in 0..SCK_PUBLISH_ATTEMPTS {
        match sck::exclude_windows_on_all_video_streams(exclude_ids, required_ids) {
            Ok(()) => return Ok(()),
            Err(e) => {
                last_err = format!("{e:#}");
                debug!(
                    attempt,
                    ?exclude_ids,
                    ?required_ids,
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
    SCREEN_SYNC.clear_pending();
    *EXCLUDED_IDS.lock().unwrap() = Vec::new();
    let _ = on_main(teardown_curtains_and_observer);
    let _ = sck::exclude_windows_on_all_video_streams(&[], &[]);
    if let Some(tap) = ESCAPE_TAP.lock().unwrap().take() {
        tap.stop();
    }
}

pub(super) fn set_enabled(on: bool, on_local_exit: fn()) -> Result<(), String> {
    if !on {
        SCREEN_SYNC.clear_pending();
        if let Some(tap) = ESCAPE_TAP.lock().unwrap().take() {
            tap.stop();
        }
        let res = on_main(teardown_curtains_and_observer);
        *EXCLUDED_IDS.lock().unwrap() = Vec::new();
        if let Err(e) = sck::exclude_windows_on_all_video_streams(&[], &[]) {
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
    let (ids, layout) = match on_main(stage_curtains_hidden) {
        Ok((ids, layout)) if !ids.is_empty() => (ids, layout),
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
    if let Err(e) = wait_and_exclude(&ids, &ids) {
        rollback_curtains();
        return Err(e);
    }

    // 4. SCK 确认排除完成后再显现黑屏并注册屏幕变更观察者，控制端全程无黑帧闪烁
    let display_count = layout.len();
    if let Err(e) = on_main(move |mtm| {
        commit_staged_curtains(mtm, layout);
        install_screen_observer(mtm);
    }) {
        rollback_curtains();
        return Err(e);
    }
    info!(
        windows = ?ids,
        displays = display_count,
        "macOS privacy screen curtains active"
    );
    Ok(())
}

/// 显示器增删、排列或分辨率变化时，以双缓冲顺序无缝重建黑屏窗口并同步更新全部 SCK 视频流
pub(super) fn sync_displays() {
    let old_ids = EXCLUDED_IDS.lock().unwrap().clone();
    if old_ids.is_empty() {
        return;
    }

    // 1. 保留旧黑屏不动，若屏幕布局确有变化则创建 alpha=0 的新黑屏窗口
    let (new_ids, next_layout) = match on_main(stage_curtains_if_changed) {
        Ok(StageOutcome::Unchanged) => return,
        Ok(StageOutcome::Staged { ids, layout }) => (ids, layout),
        Err(e) => {
            warn!("staging macOS privacy curtains on display change: {e}");
            return;
        }
    };

    // 2. 合并 old_ids + new_ids 写入排除表，等待 SCShareableContent 看到全部 new_ids 并刷新所有活动流
    let merged_ids = merge_window_ids(&old_ids, &new_ids);
    *EXCLUDED_IDS.lock().unwrap() = merged_ids.clone();
    if let Err(e) = wait_and_exclude(&merged_ids, &new_ids) {
        warn!("updating ScreenCaptureKit filter after display change: {e}");
        let _ = on_main(discard_staged_curtains);
        *EXCLUDED_IDS.lock().unwrap() = old_ids.clone();
        let _ = sck::exclude_windows_on_all_video_streams(&old_ids, &[]);
        return;
    }

    // 3. 先显现所有新黑屏（alpha=1.0 + orderFrontRegardless），再关闭旧黑屏（零闪黑、零露屏）
    let display_count = next_layout.len();
    if let Err(e) = on_main(move |mtm| commit_staged_curtains(mtm, next_layout)) {
        warn!("committing rebuilt macOS privacy curtains: {e}");
        let _ = on_main(discard_staged_curtains);
        *EXCLUDED_IDS.lock().unwrap() = old_ids.clone();
        let _ = sck::exclude_windows_on_all_video_streams(&old_ids, &[]);
        return;
    }

    // 4. 仅保留新窗口 ID，并清理各活动流里已关闭旧窗口的引用
    *EXCLUDED_IDS.lock().unwrap() = new_ids.clone();
    if let Err(e) = sck::exclude_windows_on_all_video_streams(&new_ids, &[]) {
        debug!("pruning old curtain window IDs from ScreenCaptureKit filter: {e:#}");
    }
    info!(
        old = ?old_ids,
        new = ?new_ids,
        displays = display_count,
        "macOS privacy screen curtains synced"
    );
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

    #[test]
    fn screen_layout_normalization_and_change_detection() {
        // Mixed Retina 2x laptop + 1x left monitor + 2x top monitor + 1x right monitor (4 displays)
        let layout_a = normalize_screen_layout([
            (0.0, 0.0, 1512.0, 982.0, 2.0),
            (-1920.0, 0.0, 1920.0, 1080.0, 1.0),
            (0.0, 982.0, 2560.0, 1440.0, 2.0),
            (1512.0, -200.0, 1920.0, 1200.0, 1.0),
        ]);
        assert_eq!(layout_a.len(), 4);

        // Same 4 displays enumerated in a different order -> identical signature, no rebuild!
        let layout_reordered = normalize_screen_layout([
            (1512.0, -200.0, 1920.0, 1200.0, 1.0),
            (0.0, 982.0, 2560.0, 1440.0, 2.0),
            (-1920.0, 0.0, 1920.0, 1080.0, 1.0),
            (-0.0, -0.0, 1512.0, 982.0, 2.0),
        ]);
        assert_eq!(layout_a, layout_reordered);
        assert!(!layout_needs_rebuild(&layout_a, &layout_reordered));

        // Transient empty screen list (mode switch / lid close) must NOT trigger rebuild
        assert!(!layout_needs_rebuild(&layout_a, &[]));

        // Degenerate zero-size or non-finite screens are filtered out
        let with_invalid = normalize_screen_layout([
            (0.0, 0.0, 1512.0, 982.0, 2.0),
            (0.0, 0.0, 0.0, 1080.0, 1.0),
            (f64::NAN, 0.0, 1920.0, 1080.0, 1.0),
        ]);
        assert_eq!(with_invalid.len(), 1);

        // Unplugging a monitor triggers rebuild
        let layout_unplugged = normalize_screen_layout([
            (0.0, 0.0, 1512.0, 982.0, 2.0),
            (-1920.0, 0.0, 1920.0, 1080.0, 1.0),
        ]);
        assert!(layout_needs_rebuild(&layout_a, &layout_unplugged));

        // Moving a monitor in arrangement triggers rebuild
        let layout_moved = normalize_screen_layout([
            (0.0, 0.0, 1512.0, 982.0, 2.0),
            (1512.0, 0.0, 1920.0, 1080.0, 1.0),
        ]);
        assert!(layout_needs_rebuild(&layout_unplugged, &layout_moved));

        // Changing resolution triggers rebuild
        let layout_resized = normalize_screen_layout([
            (0.0, 0.0, 1728.0, 1117.0, 2.0),
            (1512.0, 0.0, 1920.0, 1080.0, 1.0),
        ]);
        assert!(layout_needs_rebuild(&layout_moved, &layout_resized));

        // Changing HiDPI scale factor (1x -> 2x) at same logical rect triggers rebuild
        let layout_rescaled = normalize_screen_layout([
            (0.0, 0.0, 1728.0, 1117.0, 2.0),
            (1512.0, 0.0, 1920.0, 1080.0, 2.0),
        ]);
        assert!(layout_needs_rebuild(&layout_resized, &layout_rescaled));
    }

    #[test]
    fn merge_window_ids_unions_deduplicates_and_drops_zero() {
        assert_eq!(
            merge_window_ids(&[101, 102], &[201, 202]),
            vec![101, 102, 201, 202]
        );
        assert_eq!(
            merge_window_ids(&[0, 101, 102], &[102, 201, 0, 201]),
            vec![101, 102, 201]
        );
        assert!(merge_window_ids(&[], &[]).is_empty());
    }

    #[test]
    fn sync_coalescer_batches_bursts_and_preserves_trailing_event() {
        let c = SyncCoalescer::new();
        // First notification acquires the worker slot; burst while running is coalesced
        assert!(c.mark_and_try_acquire());
        assert!(!c.mark_and_try_acquire());
        assert!(!c.mark_and_try_acquire());

        // Worker starts pass 1
        c.clear_pending();
        // Another notification arrives mid-sync -> worker must run pass 2
        assert!(!c.mark_and_try_acquire());
        assert!(c.finish_or_continue());

        // Worker runs pass 2 with no new notifications -> releases worker slot
        c.clear_pending();
        assert!(!c.finish_or_continue());

        // Next notification acquires cleanly again
        assert!(c.mark_and_try_acquire());
        c.abort_start();
        assert!(c.mark_and_try_acquire());
    }
}
