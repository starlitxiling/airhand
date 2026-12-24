//! macOS 隐私屏（防窥黑屏）：每块显示器一个无边框黑色 `NSWindow`（`NSWindowSharingNone`）+ ScreenCaptureKit 排除 + 物理按键紧急退出。
//!
//! # 零闪黑与本地 GUI 自动化穿透激活顺序
//! 1. 先检查系统权限（屏幕录制 + 辅助功能）并启动只听型 `CGEventTap` 紧急退出钩子（确保本机用户一定能退出）；
//! 2. 在主线程为每块 `NSScreen` 创建 `alphaValue = 0.0` 的透明黑屏窗口，并在 `orderFrontRegardless` **之前**设置
//!    `NSWindowSharingType::None`（`kCGWindowSharingNone`）——WindowServer 在合成器层即保证任何进程
//!    （包括 Airhand 自身的 `SCStream` 与 `SkyComputerUseService` / Skydive 的 `SCScreenshotManager`）
//!    都不会捕获黑屏图层，物理显示器遮蔽而控制端与本地 GUI 自动化始终看到底层真实桌面；
//! 3. 将所有黑屏窗口 ID 登记到全局 SCK 排除表并在线刷新活动视频流（`NSWindowSharingNone` 窗口会被
//!    `SCShareableContent` 省略，无需阻塞等待枚举可见，同时保留同进程防御性排除并集）；
//! 4. 随后将 `alphaValue` 置为 `1.0` 并注册 `NSApplicationDidChangeScreenParametersNotification` 监听
//!    —— 控制端画面全程零黑屏闪烁。
//!
//! # 多屏热插拔 / 分辨率变化双缓冲切换顺序
//! 1. 比对规范化多屏几何签名，若屏幕布局未变化（或切换瞬间为空）则跳过，避免无意义重建；
//! 2. 保留旧黑屏窗口不动，在主线程为当前全部 `NSScreen` 创建 `alphaValue = 0.0` 且 `NSWindowSharingType::None` 的新黑屏窗口；
//! 3. 将 `old_ids ∪ new_ids` 写入排除表并刷新活动流；
//! 4. 先显现全部新黑屏（`alphaValue = 1.0` + `orderFrontRegardless`），再关闭旧黑屏（零露屏、零闪黑）；
//! 5. 最后将排除表收敛为 `new_ids` 并清理活动流中的旧窗口引用。
//!
//! # 紧急退出
//! * 物理键盘 1.5 秒内连按 3 次 `Esc`，或按 `Ctrl + Option + Esc`（避开系统 `Cmd+Opt+Esc` 强制退出面板）；
//! * 仅响应真实硬件 HID 键盘事件（`kCGEventSourceUnixProcessID == 0`、非长按连发且无 `AIRHAND_INJECTED_TAG`），
//!   自动忽略 Airhand 远端注入按键以及本机 GUI 自动化服务（如 `SkyComputerUseService` / Skydive，`src_pid > 0`）
//!   合成注入的 `Esc` 按键，避免远端用户或本地自动化代理连按 `Esc` 误关物理隐私屏。

use std::cell::RefCell;
use std::collections::VecDeque;
use std::ffi::c_void;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicPtr, Ordering};
use std::sync::{Arc, LazyLock, Mutex, OnceLock, mpsc};
use std::time::{Duration, Instant, SystemTime};

use objc2::rc::{Retained, autoreleasepool};
use objc2::{
    AllocAnyThread, DefinedClass, MainThreadMarker, MainThreadOnly, define_class, msg_send, sel,
};
use objc2_app_kit::{
    NSApplicationDidChangeScreenParametersNotification, NSBackingStoreType, NSColor,
    NSGraphicsContext, NSImage, NSModalResponseOK, NSOpenPanel, NSScreen, NSScreenSaverWindowLevel,
    NSView, NSWindow, NSWindowAnimationBehavior, NSWindowCollectionBehavior, NSWindowLevel,
    NSWindowSharingType, NSWindowStyleMask, NSWorkspace,
    NSWorkspaceActiveSpaceDidChangeNotification,
};
use objc2_core_foundation::{CFRetained, CGPoint, CGRect, CGSize};
use objc2_core_graphics::{
    CGBitmapContextCreate, CGBitmapContextCreateImage, CGColorSpace, CGContext, CGImage,
    CGImageAlphaInfo, CGImageByteOrderInfo, kCGColorSpaceSRGB,
};
use objc2_foundation::{
    NSArray, NSNotification, NSNotificationCenter, NSNumber, NSObject, NSPoint, NSRect, NSString,
};
use tauri::AppHandle;
use tracing::{debug, info, warn};

use super::wallpaper::{self, MAX_WALLPAPER_DIM, MAX_WALLPAPER_FILE_BYTES, WallpaperImage};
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
    fn CGShieldingWindowLevel() -> i32;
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

/// 隐私屏窗口层级：使用 `CGShieldingWindowLevel()`（`2147483628`），高于系统 `loginwindow`、
/// Dock 调度中心（Mission Control）与空间切换过渡层，避免 `NSScreenSaverWindowLevel`（`1000`）
/// 在 `Ctrl + 方向键` 切空间时被过渡动画遮挡。
fn curtain_window_level() -> NSWindowLevel {
    let shield = unsafe { CGShieldingWindowLevel() } as NSWindowLevel;
    shield.max(NSScreenSaverWindowLevel)
}

/// SkyLight 系统覆盖空间类型（独立于用户桌面空间与全屏应用空间）与绝对层级（高于 Mission Control / 锁屏过渡）
const SLS_SPACE_TYPE_SYSTEM: i32 = 1;
const SLS_SPACE_ABSOLUTE_LEVEL_BOOT_PROGRESS: i32 = 400;

struct SkyLightApi {
    main_connection_id: unsafe extern "C" fn() -> i32,
    space_create: unsafe extern "C" fn(cid: i32, space_type: i32, options: *const c_void) -> u64,
    space_destroy: unsafe extern "C" fn(cid: i32, sid: u64),
    space_set_absolute_level: unsafe extern "C" fn(cid: i32, sid: u64, level: i32) -> i32,
    show_spaces: unsafe extern "C" fn(cid: i32, spaces: *const c_void),
    hide_spaces: unsafe extern "C" fn(cid: i32, spaces: *const c_void),
    add_windows_to_spaces:
        unsafe extern "C" fn(cid: i32, windows: *const c_void, spaces: *const c_void),
    remove_windows_from_spaces:
        unsafe extern "C" fn(cid: i32, windows: *const c_void, spaces: *const c_void),
}

// 函数指针均为只读静态地址，跨线程共享安全
unsafe impl Send for SkyLightApi {}
unsafe impl Sync for SkyLightApi {}

static SKYLIGHT: OnceLock<Option<SkyLightApi>> = OnceLock::new();

fn skylight() -> Option<&'static SkyLightApi> {
    SKYLIGHT
        .get_or_init(|| unsafe {
            let path = c"/System/Library/PrivateFrameworks/SkyLight.framework/SkyLight";
            let handle = libc::dlopen(path.as_ptr(), libc::RTLD_LAZY | libc::RTLD_LOCAL);
            if handle.is_null() {
                debug!("SkyLight.framework unavailable; falling back to standard AppKit spaces");
                return None;
            }
            macro_rules! load_sym {
                ($name:literal, $ty:ty) => {{
                    let ptr = libc::dlsym(handle, $name.as_ptr());
                    if ptr.is_null() {
                        debug!(symbol = ?$name, "missing SkyLight symbol; falling back to standard AppKit spaces");
                        return None;
                    }
                    std::mem::transmute::<*mut c_void, $ty>(ptr)
                }};
            }
            Some(SkyLightApi {
                main_connection_id: load_sym!(c"SLSMainConnectionID", unsafe extern "C" fn() -> i32),
                space_create: load_sym!(
                    c"SLSSpaceCreate",
                    unsafe extern "C" fn(i32, i32, *const c_void) -> u64
                ),
                space_destroy: load_sym!(c"SLSSpaceDestroy", unsafe extern "C" fn(i32, u64)),
                space_set_absolute_level: load_sym!(
                    c"SLSSpaceSetAbsoluteLevel",
                    unsafe extern "C" fn(i32, u64, i32) -> i32
                ),
                show_spaces: load_sym!(c"SLSShowSpaces", unsafe extern "C" fn(i32, *const c_void)),
                hide_spaces: load_sym!(c"SLSHideSpaces", unsafe extern "C" fn(i32, *const c_void)),
                add_windows_to_spaces: load_sym!(
                    c"SLSAddWindowsToSpaces",
                    unsafe extern "C" fn(i32, *const c_void, *const c_void)
                ),
                remove_windows_from_spaces: load_sym!(
                    c"SLSRemoveWindowsFromSpaces",
                    unsafe extern "C" fn(i32, *const c_void, *const c_void)
                ),
            })
        })
        .as_ref()
}

/// 独立的 SkyLight 系统覆盖空间：将隐私屏窗口从用户桌面空间解耦，
/// 保证 `Ctrl + 方向键` 切换桌面 / 全屏空间 / 调度中心（Mission Control）动画期间全程不闪烁、不露屏。
struct OverlaySpace {
    api: &'static SkyLightApi,
    cid: i32,
    sid: u64,
}

impl OverlaySpace {
    fn create() -> Option<Self> {
        let api = skylight()?;
        let cid = unsafe { (api.main_connection_id)() };
        if cid == 0 {
            return None;
        }
        let sid = unsafe { (api.space_create)(cid, SLS_SPACE_TYPE_SYSTEM, std::ptr::null()) };
        if sid == 0 {
            debug!("SLSSpaceCreate returned 0; falling back to standard AppKit spaces");
            return None;
        }
        let err = unsafe {
            (api.space_set_absolute_level)(cid, sid, SLS_SPACE_ABSOLUTE_LEVEL_BOOT_PROGRESS)
        };
        if err != 0 {
            debug!(
                sid,
                err, "SLSSpaceSetAbsoluteLevel failed; destroying overlay space and falling back"
            );
            unsafe { (api.space_destroy)(cid, sid) };
            return None;
        }
        debug!(
            sid,
            "created macOS SkyLight overlay space for privacy curtains"
        );
        Some(Self { api, cid, sid })
    }

    fn space_array(&self) -> Retained<NSArray<NSNumber>> {
        NSArray::from_retained_slice(&[NSNumber::new_u64(self.sid)])
    }

    fn attach_windows(&self, window_ids: &[u32]) {
        if window_ids.is_empty() {
            return;
        }
        let nums: Vec<Retained<NSNumber>> = window_ids
            .iter()
            .filter(|&&id| id != 0)
            .map(|&id| NSNumber::new_u32(id))
            .collect();
        if nums.is_empty() {
            return;
        }
        let wins = NSArray::from_retained_slice(&nums);
        let spaces = self.space_array();
        unsafe {
            (self.api.add_windows_to_spaces)(
                self.cid,
                Retained::as_ptr(&wins).cast(),
                Retained::as_ptr(&spaces).cast(),
            );
        }
    }

    fn remove_windows(&self, window_ids: &[u32]) {
        if window_ids.is_empty() {
            return;
        }
        let nums: Vec<Retained<NSNumber>> = window_ids
            .iter()
            .filter(|&&id| id != 0)
            .map(|&id| NSNumber::new_u32(id))
            .collect();
        if nums.is_empty() {
            return;
        }
        let wins = NSArray::from_retained_slice(&nums);
        let spaces = self.space_array();
        unsafe {
            (self.api.remove_windows_from_spaces)(
                self.cid,
                Retained::as_ptr(&wins).cast(),
                Retained::as_ptr(&spaces).cast(),
            );
        }
    }

    fn show(&self) {
        let spaces = self.space_array();
        unsafe {
            (self.api.show_spaces)(self.cid, Retained::as_ptr(&spaces).cast());
        }
    }

    fn destroy(self) {
        let spaces = self.space_array();
        unsafe {
            (self.api.hide_spaces)(self.cid, Retained::as_ptr(&spaces).cast());
            (self.api.space_destroy)(self.cid, self.sid);
        }
        debug!(sid = self.sid, "destroyed macOS SkyLight overlay space");
    }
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
/// 跨会话复用的已解码壁纸缓存（按路径 + 修改时间 + 文件大小校验，避免每次连接重复解码数 MB 图片）
struct CachedWallpaper {
    path: PathBuf,
    modified: Option<SystemTime>,
    len: u64,
    image: Arc<WallpaperImage>,
}

/// 隐私屏激活期间当前使用的壁纸原图
static LOADED_WALLPAPER: LazyLock<Mutex<Option<Arc<WallpaperImage>>>> =
    LazyLock::new(Default::default);
/// 已解码壁纸持久化缓存（仅在壁纸路径变更或清空时更新）
static WALLPAPER_CACHE: LazyLock<Mutex<Option<CachedWallpaper>>> = LazyLock::new(Default::default);
/// 避免同时打开多个壁纸选择面板
static PICKING_WALLPAPER: AtomicBool = AtomicBool::new(false);

/// macOS `NSOpenPanel` 允许选择的壁纸图片扩展名
const WALLPAPER_EXTENSIONS: &[&str] = &[
    "png", "jpg", "jpeg", "webp", "bmp", "gif", "heic", "tiff", "tif",
];

/// 主线程持有的单个显示器黑屏窗口与其绘制视图
struct CurtainSlot {
    window: Retained<AirhandCurtainWindow>,
    view: Retained<AirhandCurtainView>,
    window_id: u32,
    scale: f64,
}

impl CurtainSlot {
    fn close(self) {
        self.window.close();
    }
}

thread_local! {
    /// 主线程专属：当前已显现的黑屏窗口集合
    static CURTAINS: RefCell<Vec<CurtainSlot>> = const { RefCell::new(Vec::new()) };
    /// 主线程专属：热插拔双缓冲过渡期间暂存的透明（alpha=0）新黑屏窗口集合
    static PENDING_CURTAINS: RefCell<Vec<CurtainSlot>> = const { RefCell::new(Vec::new()) };
    /// 主线程专属：SkyLight 独立系统覆盖空间（若可用，隔离于用户桌面切换与 Mission Control）
    static OVERLAY_SPACE: RefCell<Option<OverlaySpace>> = const { RefCell::new(None) };
    /// 主线程专属：当前活动黑屏对应的规范化多屏几何签名
    static CURRENT_LAYOUT: RefCell<Vec<ScreenSignature>> = const { RefCell::new(Vec::new()) };
    /// 主线程专属：`NSApplicationDidChangeScreenParametersNotification` 与空间切换观察者
    static SCREEN_OBSERVER: RefCell<Option<Retained<ScreenParamObserver>>> = const { RefCell::new(None) };
}

/// 在 Tauri `.setup()` 中调用，登记用于向主线程派发 AppKit 操作的 `AppHandle`
pub(crate) fn init(app: AppHandle) {
    let _ = APP.set(app);
}

pub(super) fn supported() -> bool {
    true
}

pub(crate) fn app_handle_clone() -> Option<AppHandle> {
    APP.get().cloned()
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

/// 在后台线程触发 `crate::host::privacy::sync_displays()`，绝不在主线程通知回调或会话循环里争抢 `OP_LOCK`。
pub(super) fn trigger_async_display_sync() {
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

// ───────────────────────────── 壁纸加载与 Retina 渲染 ─────────────────────────────

/// 根据显示器逻辑点尺寸与 `backingScaleFactor` 计算物理像素尺寸（限制在 `1..=MAX_WALLPAPER_DIM`）。
fn physical_pixel_size(frame_w: f64, frame_h: f64, scale: f64) -> (u32, u32) {
    let scale = if scale.is_finite() && scale > 0.0 {
        scale
    } else {
        1.0
    };
    let w = if frame_w.is_finite() && frame_w > 0.0 {
        (frame_w * scale)
            .round()
            .clamp(1.0, f64::from(MAX_WALLPAPER_DIM)) as u32
    } else {
        1
    };
    let h = if frame_h.is_finite() && frame_h > 0.0 {
        (frame_h * scale)
            .round()
            .clamp(1.0, f64::from(MAX_WALLPAPER_DIM)) as u32
    } else {
        1
    };
    (w, h)
}

/// macOS 兜底解码（支持 HEIC 等 AppKit 原生格式，同时遵守文件大小与尺寸上限）。
pub(super) fn decode_via_appkit(path: &Path) -> Option<WallpaperImage> {
    let meta = std::fs::metadata(path).ok()?;
    if !meta.is_file() || meta.len() > MAX_WALLPAPER_FILE_BYTES {
        return None;
    }
    let path_str = path.to_str()?;
    autoreleasepool(|_| {
        let ns_path = NSString::from_str(path_str);
        let ns_image = NSImage::initWithContentsOfFile(NSImage::alloc(), &ns_path)?;
        let cg = unsafe {
            ns_image.CGImageForProposedRect_context_hints(std::ptr::null_mut(), None, None)
        }?;
        let w = CGImage::width(Some(&cg));
        let h = CGImage::height(Some(&cg));
        if w == 0 || h == 0 || w > MAX_WALLPAPER_DIM as usize || h > MAX_WALLPAPER_DIM as usize {
            return None;
        }
        let byte_len = w.checked_mul(h)?.checked_mul(4)?;
        let mut rgba = vec![0u8; byte_len];
        {
            let space = CGColorSpace::with_name(Some(unsafe { kCGColorSpaceSRGB }))?;
            let ctx = unsafe {
                CGBitmapContextCreate(
                    rgba.as_mut_ptr().cast(),
                    w,
                    h,
                    8,
                    w * 4,
                    Some(&space),
                    CGImageAlphaInfo::PremultipliedLast.0 | CGImageByteOrderInfo::Order32Big.0,
                )
            }?;
            let r = CGRect::new(CGPoint::new(0.0, 0.0), CGSize::new(w as f64, h as f64));
            CGContext::draw_image(Some(&ctx), r, Some(&cg));
        }
        // 已在零初始化（黑色透明）画布上绘制为预乘 RGBA，将 alpha 置为 255 即得纯黑底色的不透明 RGBA8
        for px in rgba.as_chunks_mut::<4>().0 {
            px[3] = 255;
        }
        Some(WallpaperImage {
            width: w as u32,
            height: h as u32,
            rgba,
        })
    })
}

/// 在后台线程加载当前配置的隐私屏壁纸（命中缓存时零解码开销）；未设置或加载失败时返回 `None`（安全回退纯黑屏）。
fn lock_unpoison<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

fn load_configured_wallpaper() -> Option<Arc<WallpaperImage>> {
    let Some(path) = super::current_wallpaper() else {
        *lock_unpoison(&WALLPAPER_CACHE) = None;
        return None;
    };
    let meta = std::fs::metadata(&path).ok();
    let (modified, len) = meta
        .as_ref()
        .map(|m| (m.modified().ok(), m.len()))
        .unwrap_or((None, 0));
    if let Some(cached) = lock_unpoison(&WALLPAPER_CACHE).as_ref()
        && cached.path == path
        && cached.modified == modified
        && cached.len == len
    {
        return Some(cached.image.clone());
    }
    let loaded = match wallpaper::load(&path) {
        Ok(img) => Some(Arc::new(img)),
        Err(e) => {
            if let Some(img) = decode_via_appkit(&path) {
                debug!(
                    path = %path.display(),
                    w = img.width,
                    h = img.height,
                    "loaded macOS privacy wallpaper via AppKit fallback"
                );
                Some(Arc::new(img))
            } else {
                warn!(
                    path = %path.display(),
                    "failed to load privacy wallpaper, falling back to black screen: {e:#}"
                );
                None
            }
        }
    };
    if let Some(ref image) = loaded {
        *lock_unpoison(&WALLPAPER_CACHE) = Some(CachedWallpaper {
            path,
            modified,
            len,
            image: image.clone(),
        });
    }
    loaded
}

/// 将紧密自顶向下的全不透明 BGRA 像素缓冲封装为独立 `CGImage`。
fn bgra_to_cgimage(mut bgra: Vec<u8>, width: u32, height: u32) -> Option<CFRetained<CGImage>> {
    if width == 0 || height == 0 {
        return None;
    }
    let expected = (width as usize)
        .checked_mul(height as usize)?
        .checked_mul(4)?;
    if bgra.len() != expected {
        return None;
    }
    let space = CGColorSpace::with_name(Some(unsafe { kCGColorSpaceSRGB }))?;
    let ctx = unsafe {
        CGBitmapContextCreate(
            bgra.as_mut_ptr().cast(),
            width as usize,
            height as usize,
            8,
            width as usize * 4,
            Some(&space),
            // 小端 32-bit 下 [B, G, R, X] 对应 NoneSkipFirst | Order32Little
            CGImageAlphaInfo::NoneSkipFirst.0 | CGImageByteOrderInfo::Order32Little.0,
        )
    }?;
    CGBitmapContextCreateImage(Some(&ctx))
}

/// 按单个显示器的物理像素尺寸生成居中填满（cover）的壁纸 `CGImage`。
fn render_screen_cgimage(
    wallpaper: Option<&WallpaperImage>,
    frame: NSRect,
    scale: f64,
) -> Option<CFRetained<CGImage>> {
    let img = wallpaper?;
    let (dst_w, dst_h) = physical_pixel_size(frame.size.width, frame.size.height, scale);
    let bgra = wallpaper::render_bgra_cover(img, dst_w, dst_h);
    bgra_to_cgimage(bgra, dst_w, dst_h)
}

/// 在主线程弹出系统图片选择面板；结果通过 `on_picked` 回调（取消时传入 `None`）。
pub(crate) fn pick_wallpaper_file(
    app: &AppHandle,
    on_picked: impl FnOnce(Option<String>) + Send + 'static,
) {
    if PICKING_WALLPAPER.swap(true, Ordering::AcqRel) {
        return;
    }
    if let Err(e) = app.run_on_main_thread(move || {
        let Some(mtm) = MainThreadMarker::new() else {
            PICKING_WALLPAPER.store(false, Ordering::Release);
            on_picked(None);
            return;
        };
        let panel = NSOpenPanel::openPanel(mtm);
        panel.setCanChooseFiles(true);
        panel.setCanChooseDirectories(false);
        panel.setAllowsMultipleSelection(false);
        panel.setMessage(Some(&NSString::from_str(&tr!(
            "选择用作隐私屏背景的图片文件。",
            "Choose an image file to display on the privacy screen."
        ))));
        panel.setPrompt(Some(&NSString::from_str(&tr!("选择", "Choose"))));
        let exts: Vec<Retained<NSString>> = WALLPAPER_EXTENSIONS
            .iter()
            .map(|ext| NSString::from_str(ext))
            .collect();
        let allowed = NSArray::from_retained_slice(&exts);
        #[allow(deprecated)]
        panel.setAllowedFileTypes(Some(&allowed));
        crate::tray::front_panel(mtm, &panel);
        let picked = (panel.runModal() == NSModalResponseOK)
            .then(|| panel.URL().and_then(|u| u.to_file_path()))
            .flatten()
            .and_then(|p| p.to_str().map(str::to_string));
        PICKING_WALLPAPER.store(false, Ordering::Release);
        on_picked(picked);
    }) {
        PICKING_WALLPAPER.store(false, Ordering::Release);
        warn!("failed to open macOS wallpaper picker on main thread: {e}");
    }
}

// ───────────────────────────── 无边框黑屏窗口与屏幕变更观察者 ─────────────────────────────

define_class!(
    // SAFETY: 仅覆写 NSView 的绘制与不透明标志；MainThreadOnly 保证仅在主线程访问 RefCell。
    #[unsafe(super(NSView))]
    #[thread_kind = MainThreadOnly]
    #[name = "AirhandCurtainView"]
    #[ivars = RefCell<Option<CFRetained<CGImage>>>]
    struct AirhandCurtainView;

    impl AirhandCurtainView {
        #[unsafe(method(isOpaque))]
        fn is_opaque(&self) -> bool {
            true
        }

        #[unsafe(method(drawRect:))]
        fn draw_rect(&self, _dirty_rect: NSRect) {
            let bounds = self.bounds();
            let Some(ctx) = NSGraphicsContext::currentContext() else {
                return;
            };
            let cg_ctx = ctx.CGContext();
            let rect = CGRect::new(
                CGPoint::new(bounds.origin.x, bounds.origin.y),
                CGSize::new(bounds.size.width, bounds.size.height),
            );
            if let Some(img) = self.ivars().borrow().as_deref() {
                CGContext::draw_image(Some(&cg_ctx), rect, Some(img));
            } else {
                CGContext::set_rgb_fill_color(Some(&cg_ctx), 0.0, 0.0, 0.0, 1.0);
                CGContext::fill_rect(Some(&cg_ctx), rect);
            }
        }
    }
);

impl AirhandCurtainView {
    fn new(
        frame: NSRect,
        image: Option<CFRetained<CGImage>>,
        mtm: MainThreadMarker,
    ) -> Retained<Self> {
        let local = NSRect::new(NSPoint::new(0.0, 0.0), frame.size);
        let this = Self::alloc(mtm).set_ivars(RefCell::new(image));
        // SAFETY: 在主线程按标准 NSView initWithFrame: 初始化；ivars 随对象释放。
        unsafe { msg_send![super(this), initWithFrame: local] }
    }

    fn set_image(&self, image: Option<CFRetained<CGImage>>) {
        *self.ivars().borrow_mut() = image;
        self.setNeedsDisplay(true);
    }
}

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

/// 隐私屏 `NSWindow` 窗口属性策略：统一收敛 `NSWindowSharingType::None`、初始 `alpha = 0.0`、
/// `CGShieldingWindowLevel` 与空间集合行为，确保在 `orderFrontRegardless` 之前完成合成器防捕获设置。
#[derive(Debug, Clone, Copy, PartialEq)]
struct CurtainWindowConfig {
    initial_alpha: f64,
    opaque: bool,
    has_shadow: bool,
    hides_on_deactivate: bool,
    ignores_mouse_events: bool,
    excluded_from_windows_menu: bool,
    animation_behavior: NSWindowAnimationBehavior,
    sharing_type: NSWindowSharingType,
    level: NSWindowLevel,
    collection_behavior: NSWindowCollectionBehavior,
}

impl CurtainWindowConfig {
    const SHARING_TYPE: NSWindowSharingType = NSWindowSharingType::None;

    fn for_space(in_overlay_space: bool) -> Self {
        // 使用独立 SkyLight 覆盖空间时不设 CanJoinAllSpaces，避免 AppKit 在切空间时把窗口拉回用户空间
        let collection_behavior = if in_overlay_space {
            NSWindowCollectionBehavior::Stationary | NSWindowCollectionBehavior::IgnoresCycle
        } else {
            NSWindowCollectionBehavior::CanJoinAllSpaces
                | NSWindowCollectionBehavior::FullScreenAuxiliary
                | NSWindowCollectionBehavior::Stationary
                | NSWindowCollectionBehavior::IgnoresCycle
        };
        Self {
            initial_alpha: 0.0,
            opaque: true,
            has_shadow: false,
            hides_on_deactivate: false,
            ignores_mouse_events: true,
            excluded_from_windows_menu: true,
            animation_behavior: NSWindowAnimationBehavior::None,
            sharing_type: Self::SHARING_TYPE,
            level: curtain_window_level(),
            collection_behavior,
        }
    }

    fn apply(&self, w: &AirhandCurtainWindow) {
        w.setBackgroundColor(Some(&NSColor::blackColor()));
        w.setOpaque(self.opaque);
        w.setAlphaValue(self.initial_alpha);
        w.setHasShadow(self.has_shadow);
        w.setHidesOnDeactivate(self.hides_on_deactivate);
        w.setIgnoresMouseEvents(self.ignores_mouse_events);
        w.setExcludedFromWindowsMenu(self.excluded_from_windows_menu);
        w.setAnimationBehavior(self.animation_behavior);
        // 必须在 orderFrontRegardless 之前设为 NSWindowSharingNone，使 WindowServer 从首帧起就不向任何
        // ScreenCaptureKit 流或截图（含本机 SkyComputerUseService / Skydive）合成隐私黑幕图层。
        w.setSharingType(self.sharing_type);
        w.setLevel(self.level);
        w.setCollectionBehavior(self.collection_behavior);
    }
}

impl AirhandCurtainWindow {
    fn create_slot(
        frame: NSRect,
        scale: f64,
        image: Option<CFRetained<CGImage>>,
        in_overlay_space: bool,
        mtm: MainThreadMarker,
    ) -> CurtainSlot {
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
        CurtainWindowConfig::for_space(in_overlay_space).apply(&w);
        let view = AirhandCurtainView::new(frame, image, mtm);
        w.setContentView(Some(&view));
        // 显式按目标显示器全局坐标定位（覆盖负坐标副屏与混合 Retina 2x/1x 场景）
        w.setFrame_display(frame, true);
        w.orderFrontRegardless();
        let raw_id = w.windowNumber();
        let window_id = if raw_id > 0 { raw_id as u32 } else { 0 };
        CurtainSlot {
            window: w,
            view,
            window_id,
            scale,
        }
    }
}

/// 空间切换完成后的兜底加固：确保覆盖空间保持显示且所有活动黑屏窗口维持 `NSWindowSharingNone` 与 shielding 最前层级
fn reinforce_curtains_on_space_change() {
    let level = curtain_window_level();
    OVERLAY_SPACE.with(|cell| {
        if let Some(space) = cell.borrow().as_ref() {
            space.show();
        }
    });
    CURTAINS.with(|cell| {
        for slot in cell.borrow().iter() {
            slot.window
                .setSharingType(CurtainWindowConfig::SHARING_TYPE);
            slot.window.setLevel(level);
            slot.window.orderFrontRegardless();
        }
    });
}

define_class!(
    // SAFETY: 仅作为 NSNotificationCenter / NSWorkspace 观察者转发屏幕参数与空间切换事件；无自定义实例变量。
    #[unsafe(super(NSObject))]
    #[thread_kind = MainThreadOnly]
    #[name = "AirhandScreenParamObserver"]
    struct ScreenParamObserver;

    impl ScreenParamObserver {
        #[unsafe(method(screenParametersChanged:))]
        fn screen_parameters_changed(&self, _notification: Option<&NSNotification>) {
            trigger_async_display_sync();
        }

        #[unsafe(method(activeSpaceDidChange:))]
        fn active_space_did_change(&self, _notification: Option<&NSNotification>) {
            reinforce_curtains_on_space_change();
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
        let ws_center = NSWorkspace::sharedWorkspace().notificationCenter();
        unsafe {
            center.addObserver_selector_name_object(
                &observer,
                sel!(screenParametersChanged:),
                Some(NSApplicationDidChangeScreenParametersNotification),
                None,
            );
            ws_center.addObserver_selector_name_object(
                &observer,
                sel!(activeSpaceDidChange:),
                Some(NSWorkspaceActiveSpaceDidChangeNotification),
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
            let ws_center = NSWorkspace::sharedWorkspace().notificationCenter();
            unsafe {
                center.removeObserver(&observer);
                ws_center.removeObserver(&observer);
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

fn collect_screen_frames(mtm: MainThreadMarker) -> (Vec<(NSRect, f64)>, Vec<ScreenSignature>) {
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
            frames.push((frame, scale));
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

fn ensure_overlay_space() -> bool {
    OVERLAY_SPACE.with(|cell| {
        let mut slot = cell.borrow_mut();
        if slot.is_none() {
            *slot = OverlaySpace::create();
        }
        slot.is_some()
    })
}

fn close_slots(slots: Vec<CurtainSlot>) {
    if slots.is_empty() {
        return;
    }
    let ids: Vec<u32> = slots
        .iter()
        .map(|s| s.window_id)
        .filter(|&id| id != 0)
        .collect();
    OVERLAY_SPACE.with(|cell| {
        if let Some(space) = cell.borrow().as_ref() {
            space.remove_windows(&ids);
        }
    });
    for slot in slots {
        slot.close();
    }
}

fn create_staged_windows(
    frames: &[(NSRect, f64)],
    wallpaper: Option<&WallpaperImage>,
    mtm: MainThreadMarker,
) -> Vec<u32> {
    let in_overlay_space = ensure_overlay_space();
    let mut slots = Vec::with_capacity(frames.len());
    let mut ids = Vec::with_capacity(frames.len());
    for &(frame, scale) in frames {
        let image = render_screen_cgimage(wallpaper, frame, scale);
        let slot = AirhandCurtainWindow::create_slot(frame, scale, image, in_overlay_space, mtm);
        if slot.window_id > 0 {
            ids.push(slot.window_id);
            slots.push(slot);
        } else {
            warn!(
                ?frame,
                "new macOS privacy curtain returned invalid windowNumber"
            );
            slot.close();
        }
    }
    if in_overlay_space && !ids.is_empty() {
        OVERLAY_SPACE.with(|cell| {
            if let Some(space) = cell.borrow().as_ref() {
                space.attach_windows(&ids);
                space.show();
            }
        });
    }
    let stale = PENDING_CURTAINS.with(|cell| std::mem::replace(&mut *cell.borrow_mut(), slots));
    close_slots(stale);
    ids
}

fn stage_curtains_hidden(
    wallpaper: Option<&WallpaperImage>,
    mtm: MainThreadMarker,
) -> (Vec<u32>, Vec<ScreenSignature>) {
    let (frames, layout) = collect_screen_frames(mtm);
    if frames.is_empty() {
        return (Vec::new(), Vec::new());
    }
    let ids = create_staged_windows(&frames, wallpaper, mtm);
    (ids, layout)
}

enum StageOutcome {
    Unchanged,
    Staged {
        ids: Vec<u32>,
        layout: Vec<ScreenSignature>,
    },
}

fn stage_curtains_if_changed(
    wallpaper: Option<&WallpaperImage>,
    mtm: MainThreadMarker,
) -> StageOutcome {
    let (frames, next_layout) = collect_screen_frames(mtm);
    let needs_rebuild =
        CURRENT_LAYOUT.with(|cell| layout_needs_rebuild(&cell.borrow(), &next_layout));
    if !needs_rebuild {
        return StageOutcome::Unchanged;
    }
    let ids = create_staged_windows(&frames, wallpaper, mtm);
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
    OVERLAY_SPACE.with(|cell| {
        if let Some(space) = cell.borrow().as_ref() {
            space.show();
        }
    });
    for slot in &staged {
        slot.window.setAlphaValue(1.0);
        slot.window.orderFrontRegardless();
    }
    let old = CURTAINS.with(|cell| std::mem::replace(&mut *cell.borrow_mut(), staged));
    close_slots(old);
    CURRENT_LAYOUT.with(|cell| *cell.borrow_mut() = layout);
}

fn discard_staged_curtains(_mtm: MainThreadMarker) {
    let stale = PENDING_CURTAINS.with(|cell| std::mem::take(&mut *cell.borrow_mut()));
    close_slots(stale);
    let has_live = CURTAINS.with(|cell| !cell.borrow().is_empty());
    if !has_live {
        OVERLAY_SPACE.with(|cell| {
            if let Some(space) = cell.borrow_mut().take() {
                space.destroy();
            }
        });
    }
}

fn teardown_curtains_and_observer(mtm: MainThreadMarker) {
    remove_screen_observer(mtm);
    let pending = PENDING_CURTAINS.with(|cell| std::mem::take(&mut *cell.borrow_mut()));
    let live = CURTAINS.with(|cell| std::mem::take(&mut *cell.borrow_mut()));
    close_slots(pending);
    close_slots(live);
    OVERLAY_SPACE.with(|cell| {
        if let Some(space) = cell.borrow_mut().take() {
            space.destroy();
        }
    });
    CURRENT_LAYOUT.with(|cell| cell.borrow_mut().clear());
}

/// 在主线程就地刷新已显现的隐私屏窗口壁纸（不重建窗口、不中断 SCK 排除、零闪烁）
fn apply_wallpaper_to_live_curtains(wallpaper: Option<&WallpaperImage>, _mtm: MainThreadMarker) {
    CURTAINS.with(|cell| {
        for slot in cell.borrow().iter() {
            let img = render_screen_cgimage(wallpaper, slot.window.frame(), slot.scale);
            slot.view.set_image(img);
        }
    });
    PENDING_CURTAINS.with(|cell| {
        for slot in cell.borrow().iter() {
            let img = render_screen_cgimage(wallpaper, slot.window.frame(), slot.scale);
            slot.view.set_image(img);
        }
    });
}

/// 计算需要等待 `SCShareableContent.windows()` 枚举可见的黑屏窗口 ID 子集：
/// 当窗口设为 `NSWindowSharingType::None` 时，WindowServer 已在合成器层将其从所有 `ScreenCaptureKit`
/// 采集（`SCStream` / `SCScreenshotManager`）中剔除，且 `SCShareableContent` 枚举可共享窗口时会省略它，
/// 因此返回空切片避免死等，同时仍将 `exclude_ids` 写入 `ExclusionOwner::Privacy` 作同进程防御性排除。
fn required_sck_window_ids(sharing_type: NSWindowSharingType, curtain_ids: &[u32]) -> &[u32] {
    if sharing_type == NSWindowSharingType::None {
        &[]
    } else {
        curtain_ids
    }
}

fn wait_and_exclude_with(
    exclude_ids: &[u32],
    curtain_ids: &[u32],
    sharing_type: NSWindowSharingType,
    mut apply: impl FnMut(Vec<u32>, &[u32]) -> anyhow::Result<()>,
) -> Result<(), String> {
    let required_ids = required_sck_window_ids(sharing_type, curtain_ids);
    let mut last_err = String::new();
    for attempt in 0..SCK_PUBLISH_ATTEMPTS {
        match apply(exclude_ids.to_vec(), required_ids) {
            Ok(()) => return Ok(()),
            Err(e) => {
                last_err = format!("{e:#}");
                debug!(
                    attempt,
                    ?exclude_ids,
                    ?required_ids,
                    "updating ScreenCaptureKit exclusion filter for curtain windows: {last_err}"
                );
                if attempt + 1 < SCK_PUBLISH_ATTEMPTS {
                    std::thread::sleep(SCK_PUBLISH_INTERVAL);
                }
            }
        }
    }
    Err(format!(
        "ScreenCaptureKit couldn't exclude curtain windows: {last_err}"
    ))
}

fn wait_and_exclude(exclude_ids: &[u32], curtain_ids: &[u32]) -> Result<(), String> {
    wait_and_exclude_with(
        exclude_ids,
        curtain_ids,
        CurtainWindowConfig::SHARING_TYPE,
        |ids, required_ids| {
            sck::set_excluded_windows(sck::ExclusionOwner::Privacy, ids, required_ids)
        },
    )
}

fn rollback_curtains() {
    SCREEN_SYNC.clear_pending();
    let teardown_res = on_main(teardown_curtains_and_observer);
    if teardown_res.is_ok() {
        *lock_unpoison(&LOADED_WALLPAPER) = None;
        *lock_unpoison(&EXCLUDED_IDS) = Vec::new();
        let _ = sck::set_excluded_windows(sck::ExclusionOwner::Privacy, Vec::new(), &[]);
        if let Some(tap) = lock_unpoison(&ESCAPE_TAP).take() {
            tap.stop();
        }
    } else {
        warn!(
            "rollback_curtains: main-thread teardown failed; keeping escape tap and SCK exclusions active"
        );
    }
}

pub(super) fn set_enabled(on: bool, on_local_exit: fn()) -> Result<(), String> {
    if !on {
        SCREEN_SYNC.clear_pending();
        // Tear down curtains first; keep escape tap & SCK exclusions alive if main-thread teardown fails
        // so the local user retains their escape hatch and capture never exposes stuck curtains.
        let res = on_main(teardown_curtains_and_observer);
        if res.is_ok() {
            if let Some(tap) = lock_unpoison(&ESCAPE_TAP).take() {
                tap.stop();
            }
            *lock_unpoison(&LOADED_WALLPAPER) = None;
            *lock_unpoison(&EXCLUDED_IDS) = Vec::new();
            if let Err(e) = sck::set_excluded_windows(sck::ExclusionOwner::Privacy, Vec::new(), &[])
            {
                debug!("clearing ScreenCaptureKit exclusion filter: {e:#}");
            }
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
    if let Some(old) = lock_unpoison(&ESCAPE_TAP).replace(tap) {
        old.stop();
    }

    // 在后台线程加载并缓存壁纸原图（失败则安全回退纯黑屏，不阻塞主线程）
    let wallpaper = load_configured_wallpaper();
    *lock_unpoison(&LOADED_WALLPAPER) = wallpaper.clone();

    // 2. 在主线程创建 alpha=0 的全屏黑屏窗口，拿到 CGWindowID
    let (ids, layout) = match on_main(move |mtm| stage_curtains_hidden(wallpaper.as_deref(), mtm)) {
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

    // 3. 写入排除表（合并可能因上次销毁失败残留的旧窗口 ID）并在线更新所有活动 ScreenCaptureKit 视频流过滤器
    let old_ids = lock_unpoison(&EXCLUDED_IDS).clone();
    let merged_ids = merge_window_ids(&old_ids, &ids);
    *lock_unpoison(&EXCLUDED_IDS) = merged_ids.clone();
    if let Err(e) = wait_and_exclude(&merged_ids, &ids) {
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

    // 5. 若此前存在残留旧窗口 ID（上次销毁失败），commit 已关闭旧窗口，此时安全收敛排除表
    if !old_ids.is_empty() {
        *lock_unpoison(&EXCLUDED_IDS) = ids.clone();
        if let Err(e) = sck::set_excluded_windows(sck::ExclusionOwner::Privacy, ids.clone(), &[]) {
            debug!("pruning stale curtain window IDs after re-enable: {e:#}");
        }
    }
    info!(
        windows = ?ids,
        displays = display_count,
        "macOS privacy screen curtains active"
    );
    Ok(())
}

/// 隐私屏激活期间切换或清除壁纸：在后台解码后就地更新全部显示器视图（零闪烁、不触碰 SCK 过滤器）
pub(super) fn reload_wallpaper() {
    if super::current_wallpaper().is_none() {
        *lock_unpoison(&WALLPAPER_CACHE) = None;
    }
    if lock_unpoison(&EXCLUDED_IDS).is_empty() {
        return;
    }
    let wallpaper = load_configured_wallpaper();
    *lock_unpoison(&LOADED_WALLPAPER) = wallpaper.clone();
    if let Err(e) = on_main(move |mtm| apply_wallpaper_to_live_curtains(wallpaper.as_deref(), mtm))
    {
        warn!("reloading macOS privacy curtain wallpaper: {e}");
    }
}

/// 显示器增删、排列或分辨率变化时，以双缓冲顺序无缝重建黑屏窗口并同步更新全部 SCK 视频流
pub(super) fn sync_displays() {
    let old_ids = lock_unpoison(&EXCLUDED_IDS).clone();
    if old_ids.is_empty() {
        return;
    }

    // 1. 保留旧黑屏不动，若屏幕布局确有变化则使用已缓存壁纸创建 alpha=0 的新黑屏窗口
    let wallpaper = lock_unpoison(&LOADED_WALLPAPER).clone();
    let (new_ids, next_layout) =
        match on_main(move |mtm| stage_curtains_if_changed(wallpaper.as_deref(), mtm)) {
            Ok(StageOutcome::Unchanged) => return,
            Ok(StageOutcome::Staged { ids, layout }) => (ids, layout),
            Err(e) => {
                warn!("staging macOS privacy curtains on display change: {e}");
                return;
            }
        };

    // 2. 合并 old_ids + new_ids 写入排除表，等待 SCShareableContent 看到全部 new_ids 并刷新所有活动流
    let merged_ids = merge_window_ids(&old_ids, &new_ids);
    *lock_unpoison(&EXCLUDED_IDS) = merged_ids.clone();
    if let Err(e) = wait_and_exclude(&merged_ids, &new_ids) {
        warn!("updating ScreenCaptureKit filter after display change: {e}");
        let _ = on_main(discard_staged_curtains);
        *lock_unpoison(&EXCLUDED_IDS) = old_ids.clone();
        let _ = sck::set_excluded_windows(sck::ExclusionOwner::Privacy, old_ids, &[]);
        return;
    }

    // 3. 先显现所有新黑屏（alpha=1.0 + orderFrontRegardless），再关闭旧黑屏（零闪黑、零露屏）
    let display_count = next_layout.len();
    if let Err(e) = on_main(move |mtm| commit_staged_curtains(mtm, next_layout)) {
        warn!("committing rebuilt macOS privacy curtains: {e}");
        let _ = on_main(discard_staged_curtains);
        *lock_unpoison(&EXCLUDED_IDS) = old_ids.clone();
        let _ = sck::set_excluded_windows(sck::ExclusionOwner::Privacy, old_ids, &[]);
        return;
    }

    // 4. 仅保留新窗口 ID，并清理各活动流里已关闭旧窗口的引用
    *lock_unpoison(&EXCLUDED_IDS) = new_ids.clone();
    if let Err(e) = sck::set_excluded_windows(sck::ExclusionOwner::Privacy, new_ids.clone(), &[]) {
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

/// 判断 `CGEventTap` 监听到的 `KeyDown` 事件是否来自本机真实物理键盘：
/// * `autorepeat == 0`：忽略长按自动连发；
/// * `user_data != AIRHAND_INJECTED_TAG`：忽略 Airhand 远端控制注入的按键；
/// * `src_pid == 0`：macOS 上真实硬件 HID 键盘（内核 `IOHIDSystem`）产生的事件 `kCGEventSourceUnixProcessID`
///   恒为 `0`；而任何本机用户态进程（包括 Airhand 自身与 `SkyComputerUseService` / Skydive 等本地 GUI 自动化代理）
///   经 `CGEventPost` 合成的按键均由 WindowServer 填入发送方 UNIX PID（`src_pid > 0`），不得触发物理隐私屏退出。
fn is_physical_escape_key_event(autorepeat: i64, user_data: i64, src_pid: i64) -> bool {
    autorepeat == 0 && user_data != AIRHAND_INJECTED_TAG && src_pid == 0
}

struct TapCtx {
    port: AtomicPtr<c_void>,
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
        let autorepeat = CGEventGetIntegerValueField(event, CG_KEYBOARD_EVENT_AUTOREPEAT);
        let user_data = CGEventGetIntegerValueField(event, CG_EVENT_SOURCE_USER_DATA);
        let src_pid = CGEventGetIntegerValueField(event, CG_EVENT_SOURCE_UNIX_PID);
        if !is_physical_escape_key_event(autorepeat, user_data, src_pid) {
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

    #[test]
    fn physical_pixel_size_handles_retina_1x_and_clamping() {
        assert_eq!(physical_pixel_size(1512.0, 982.0, 2.0), (3024, 1964));
        assert_eq!(physical_pixel_size(1920.0, 1080.0, 1.0), (1920, 1080));
        assert_eq!(physical_pixel_size(1440.0, 900.0, 1.5), (2160, 1350));
        assert_eq!(physical_pixel_size(0.0, -10.0, 2.0), (1, 1));
        assert_eq!(
            physical_pixel_size(20_000.0, 20_000.0, 2.0),
            (MAX_WALLPAPER_DIM, MAX_WALLPAPER_DIM)
        );
    }

    #[test]
    fn bgra_to_cgimage_creates_exact_dimensions_and_rejects_bad_lengths() {
        let img = WallpaperImage {
            width: 4,
            height: 2,
            rgba: vec![255; 4 * 2 * 4],
        };
        let bgra = wallpaper::render_bgra_cover(&img, 8, 6);
        let cg = bgra_to_cgimage(bgra, 8, 6).expect("valid CGImage");
        assert_eq!(CGImage::width(Some(&cg)), 8);
        assert_eq!(CGImage::height(Some(&cg)), 6);

        assert!(bgra_to_cgimage(vec![0; 10], 8, 6).is_none());
        assert!(bgra_to_cgimage(Vec::new(), 0, 6).is_none());
    }

    #[test]
    fn curtain_window_level_exceeds_screen_saver_level() {
        let level = curtain_window_level();
        assert!(
            level > NSScreenSaverWindowLevel,
            "expected shielding level > NSScreenSaverWindowLevel ({NSScreenSaverWindowLevel}), got {level}"
        );
    }

    #[test]
    fn overlay_space_create_and_destroy_lifecycle() {
        if let Some(space) = OverlaySpace::create() {
            assert_ne!(space.sid, 0);
            space.attach_windows(&[]);
            space.remove_windows(&[]);
            space.show();
            space.destroy();
        }
    }

    #[test]
    fn curtain_window_config_enforces_sharing_none_hidden_staging_and_space_policy() {
        let overlay_cfg = CurtainWindowConfig::for_space(true);
        assert_eq!(overlay_cfg.sharing_type, NSWindowSharingType::None);
        assert_eq!(overlay_cfg.initial_alpha, 0.0);
        assert!(overlay_cfg.opaque);
        assert!(!overlay_cfg.has_shadow);
        assert!(overlay_cfg.ignores_mouse_events);
        assert_eq!(
            overlay_cfg.animation_behavior,
            NSWindowAnimationBehavior::None
        );
        assert!(overlay_cfg.level > NSScreenSaverWindowLevel);
        assert!(
            !overlay_cfg
                .collection_behavior
                .contains(NSWindowCollectionBehavior::CanJoinAllSpaces),
            "SkyLight overlay-space curtains must not set CanJoinAllSpaces"
        );
        assert!(overlay_cfg.collection_behavior.contains(
            NSWindowCollectionBehavior::Stationary | NSWindowCollectionBehavior::IgnoresCycle
        ));

        let fallback_cfg = CurtainWindowConfig::for_space(false);
        assert_eq!(fallback_cfg.sharing_type, NSWindowSharingType::None);
        assert_eq!(fallback_cfg.initial_alpha, 0.0);
        assert!(fallback_cfg.collection_behavior.contains(
            NSWindowCollectionBehavior::CanJoinAllSpaces
                | NSWindowCollectionBehavior::FullScreenAuxiliary
                | NSWindowCollectionBehavior::Stationary
                | NSWindowCollectionBehavior::IgnoresCycle
        ));
    }

    #[test]
    fn wait_and_exclude_succeeds_when_sck_omits_sharing_none_curtains() {
        let mut recorded: Vec<(Vec<u32>, Vec<u32>)> = Vec::new();
        let res = wait_and_exclude_with(
            &[101, 201],
            &[201],
            CurtainWindowConfig::SHARING_TYPE,
            |exclude_ids, required_ids| {
                recorded.push((exclude_ids, required_ids.to_vec()));
                // Simulate SCShareableContent omitting NSWindowSharingNone windows (visible_ids = [])
                if !required_ids.is_empty() {
                    anyhow::bail!(
                        "curtain window(s) {required_ids:?} not yet visible in SCShareableContent"
                    );
                }
                Ok(())
            },
        );
        assert!(
            res.is_ok(),
            "expected NSWindowSharingNone wait_and_exclude to succeed: {res:?}"
        );
        assert_eq!(recorded, vec![(vec![101, 201], Vec::<u32>::new())]);

        // Contrast: ReadOnly windows still require SCShareableContent visibility and fail if omitted
        let mut ro_attempts = 0usize;
        let err = wait_and_exclude_with(
            &[201],
            &[201],
            NSWindowSharingType::ReadOnly,
            |_exclude_ids, required_ids| {
                ro_attempts += 1;
                anyhow::ensure!(required_ids.is_empty(), "missing {required_ids:?}");
                Ok(())
            },
        )
        .expect_err("ReadOnly window missing from SCShareableContent must fail");
        assert_eq!(ro_attempts, SCK_PUBLISH_ATTEMPTS);
        assert!(err.contains("missing [201]"), "unexpected error: {err}");
    }

    #[test]
    fn physical_escape_key_filter_rejects_synthetic_pids_remote_tags_and_autorepeat() {
        // Real hardware HID keyboard event: autorepeat=0, user_data=0, src_pid=0
        assert!(is_physical_escape_key_event(0, 0, 0));
        // Unrelated user_data from hardware driver with src_pid=0 is still physical
        assert!(is_physical_escape_key_event(0, 0x1234, 0));

        // Local GUI automation (SkyComputerUseService / Skydive / osascript / self) sets src_pid > 0
        assert!(!is_physical_escape_key_event(0, 0, 1));
        assert!(!is_physical_escape_key_event(0, 0, 20149));
        assert!(!is_physical_escape_key_event(
            0,
            0,
            std::process::id() as i64
        ));
        assert!(!is_physical_escape_key_event(0, 0, -1));

        // Airhand remote-injected event tag must always be ignored even if src_pid were 0
        assert!(!is_physical_escape_key_event(0, AIRHAND_INJECTED_TAG, 0));
        assert!(!is_physical_escape_key_event(
            0,
            AIRHAND_INJECTED_TAG,
            20149
        ));

        // Physical key hold autorepeat must be ignored
        assert!(!is_physical_escape_key_event(1, 0, 0));
    }

    #[test]
    fn escape_tap_callback_ignores_skydive_synthetic_cgevents_and_fires_on_physical_hid() {
        use objc2_core_graphics::{
            CGEvent, CGEventField, CGEventFlags, CGEventSource, CGEventSourceStateID,
        };
        use std::sync::atomic::AtomicUsize;

        static EXIT_COUNT: AtomicUsize = AtomicUsize::new(0);
        fn record_exit() {
            EXIT_COUNT.fetch_add(1, Ordering::SeqCst);
        }

        EXIT_COUNT.store(0, Ordering::SeqCst);
        let ctx = TapCtx {
            port: AtomicPtr::new(std::ptr::null_mut()),
            detector: Mutex::new(EscapeDetector::default()),
            triggered: AtomicBool::new(false),
            on_local_exit: record_exit,
        };
        let ctx_ptr: *mut c_void = (&ctx as *const TapCtx as *mut TapCtx).cast();

        let make_esc = |src_pid: i64, user_data: i64, autorepeat: i64, flags: u64| {
            let src = CGEventSource::new(CGEventSourceStateID::HIDSystemState);
            let ev = CGEvent::new_keyboard_event(src.as_deref(), KVK_ESCAPE, true)
                .expect("create keyboard CGEvent");
            CGEvent::set_flags(Some(&ev), CGEventFlags(flags));
            CGEvent::set_integer_value_field(
                Some(&ev),
                CGEventField::KeyboardEventAutorepeat,
                autorepeat,
            );
            CGEvent::set_integer_value_field(
                Some(&ev),
                CGEventField::EventSourceUserData,
                user_data,
            );
            CGEvent::set_integer_value_field(
                Some(&ev),
                CGEventField::EventSourceUnixProcessID,
                src_pid,
            );
            ev
        };

        // 1. Default newly created userland CGEvent already carries current process's UNIX PID (> 0)
        let default_synth = CGEvent::new_keyboard_event(None, KVK_ESCAPE, true)
            .expect("create default keyboard CGEvent");
        let default_pid = unsafe {
            CGEventGetIntegerValueField(
                CFRetained::as_ptr(&default_synth).as_ptr().cast(),
                CG_EVENT_SOURCE_UNIX_PID,
            )
        };
        assert_eq!(default_pid, std::process::id() as i64);

        // 2. Local GUI automation (SkyComputerUseService PID=42424) pressing Esc 5x + Ctrl+Opt+Esc
        //    must NEVER trip the privacy curtain escape hatch!
        for _ in 0..5 {
            let ev = make_esc(42_424, 0, 0, 0);
            unsafe {
                escape_tap_callback(
                    std::ptr::null_mut(),
                    CG_EVENT_KEY_DOWN,
                    CFRetained::as_ptr(&ev).as_ptr().cast(),
                    ctx_ptr,
                );
            }
        }
        let synth_chord = make_esc(42_424, 0, 0, FLAG_CONTROL | FLAG_OPTION);
        unsafe {
            escape_tap_callback(
                std::ptr::null_mut(),
                CG_EVENT_KEY_DOWN,
                CFRetained::as_ptr(&synth_chord).as_ptr().cast(),
                ctx_ptr,
            );
        }
        // 3. Airhand remote-injected Esc 3x + autorepeat Esc 3x must also NEVER trip it
        for _ in 0..3 {
            let remote_ev = make_esc(0, AIRHAND_INJECTED_TAG, 0, 0);
            let repeat_ev = make_esc(0, 0, 1, 0);
            unsafe {
                escape_tap_callback(
                    std::ptr::null_mut(),
                    CG_EVENT_KEY_DOWN,
                    CFRetained::as_ptr(&remote_ev).as_ptr().cast(),
                    ctx_ptr,
                );
                escape_tap_callback(
                    std::ptr::null_mut(),
                    CG_EVENT_KEY_DOWN,
                    CFRetained::as_ptr(&repeat_ev).as_ptr().cast(),
                    ctx_ptr,
                );
            }
        }
        assert_eq!(EXIT_COUNT.load(Ordering::SeqCst), 0);
        assert!(!ctx.triggered.load(Ordering::Acquire));

        // 4. Real physical hardware keyboard Esc 3x (src_pid == 0) interleaved with synthetic Skydive Esc
        //    still triggers local emergency exit on the 3rd physical press!
        for i in 0..3 {
            let phys = make_esc(0, 0, 0, 0);
            let skydive = make_esc(42_424, 0, 0, 0);
            unsafe {
                escape_tap_callback(
                    std::ptr::null_mut(),
                    CG_EVENT_KEY_DOWN,
                    CFRetained::as_ptr(&phys).as_ptr().cast(),
                    ctx_ptr,
                );
                escape_tap_callback(
                    std::ptr::null_mut(),
                    CG_EVENT_KEY_DOWN,
                    CFRetained::as_ptr(&skydive).as_ptr().cast(),
                    ctx_ptr,
                );
            }
            if i < 2 {
                assert_eq!(EXIT_COUNT.load(Ordering::SeqCst), 0);
            }
        }
        assert_eq!(EXIT_COUNT.load(Ordering::SeqCst), 1);
        assert!(ctx.triggered.load(Ordering::Acquire));

        // 5. Physical Ctrl+Opt+Esc (src_pid == 0) triggers immediately after resetting `triggered`
        ctx.triggered.store(false, Ordering::Release);
        let phys_chord = make_esc(0, 0, 0, FLAG_CONTROL | FLAG_OPTION);
        unsafe {
            escape_tap_callback(
                std::ptr::null_mut(),
                CG_EVENT_KEY_DOWN,
                CFRetained::as_ptr(&phys_chord).as_ptr().cast(),
                ctx_ptr,
            );
        }
        assert_eq!(EXIT_COUNT.load(Ordering::SeqCst), 2);
        assert!(ctx.triggered.load(Ordering::Acquire));
    }
}
