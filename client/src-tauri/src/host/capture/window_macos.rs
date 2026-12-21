//! macOS 单窗口采集（ScreenCaptureKit `SCContentFilter::initWithDesktopIndependentWindow`，macOS 12.3+）。
//!
//! * 窗口 ID 与 PID 只留在本机；每次选择都有独立的采集源、关闭/失败标记与首帧就绪状态；
//! * 使用 `initWithDesktopIndependentWindow` 遮挡安全地采集单窗口，输出 GPU 零拷贝 `CVPixelBuffer`（`420f` 或 `32BGRA`）；
//! * 坐标命中测试优先通过公开 AppKit `NSWindow::windowNumberAtPoint_belowWindowWithWindowNumber` 执行真实 WindowServer 命中测试（天然穿透全屏/应用内 `ignoresMouseEvents` 透明水印层），必要时回退 `CGWindowListCopyWindowInfo` 前到后 Z 序判断，防止点穿到上层其他程序。

use std::collections::HashSet;
use std::ffi::c_void;
use std::ptr::NonNull;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use airhand_proto::session::{AppWindow, ApplicationState};
use anyhow::{Context, Result, anyhow, bail, ensure};
use objc2::MainThreadMarker;
use objc2::rc::{Retained, autoreleasepool};
use objc2_app_kit::{NSApplicationActivationOptions, NSRunningApplication, NSWindow, NSWorkspace};
use objc2_core_foundation::{
    CFArray, CFBoolean, CFDictionary, CFNumber, CFRetained, CFString, CGPoint, CGRect, CGSize,
};
use objc2_core_graphics::{
    CGDisplayBounds, CGMainDisplayID, kCGColorSpaceSRGB, kCGDisplayStreamYCbCrMatrix_ITU_R_709_2,
};
use objc2_core_media::{CMSampleBuffer, CMTime};
use objc2_core_video::{
    CVPixelBufferGetPixelFormatType, kCVPixelFormatType_32BGRA,
    kCVPixelFormatType_420YpCbCr8BiPlanarFullRange, kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange,
};
use objc2_screen_capture_kit::{
    SCCaptureResolutionType, SCFrameStatus, SCStreamConfiguration, SCStreamOutputType,
};

use super::sck::GpuFrame;
use super::{CaptureUpdate, Capturer, Frame, FramePool};
use crate::host::desktop;
use crate::host::macos::{self, Display};
use crate::host::sck::{self, Sample};

#[path = "app_display.rs"]
mod app_display;
pub(in crate::host) use app_display::AppDisplay;

/// 最多返回 96 个窗口（与 Windows 保持一致，控制帧大小可控）
const MAX_WINDOWS: usize = 96;
/// 标题最长字符数（与 Windows 160 UTF-16 码元上限对齐）
const MAX_TITLE_CHARS: usize = 160;
/// 过滤掉过小的辅助/工具窗口（逻辑点）
const MIN_WINDOW_WIDTH: f64 = 64.0;
const MIN_WINDOW_HEIGHT: f64 = 48.0;
/// 采集缓冲队列深度（与全屏 SCK 一致）
const QUEUE_DEPTH: isize = 7;
/// 检查窗口尺寸变化与屏幕缩放变化的间隔
const RESIZE_CHECK: Duration = Duration::from_millis(150);

const K_CG_WINDOW_LIST_OPTION_ON_SCREEN_ONLY: u32 = 1 << 0;
const K_CG_WINDOW_LIST_OPTION_INCLUDING_WINDOW: u32 = 1 << 3;
const K_CG_WINDOW_LIST_EXCLUDE_DESKTOP_ELEMENTS: u32 = 1 << 4;

const K_AX_ERROR_SUCCESS: i32 = 0;
const K_AX_VALUE_CGPOINT: u32 = 1;
const K_AX_VALUE_CGSIZE: u32 = 2;

const EXCLUDED_OWNERS: &[&str] = &[
    "Dock",
    "WindowServer",
    "Window Server",
    "SystemUIServer",
    "ControlCenter",
    "Control Center",
    "NotificationCenter",
    "Notification Center",
    "Spotlight",
    "loginwindow",
    "TextInputMenuAgent",
    "TextInputSwitcher",
    "SCIM",
    "TCIM",
    "TrackpadIM",
    "PressAndHold",
    "CursorUIViewService",
    "Wallpaper",
    "WindowManager",
    "UniversalControl",
    "ScreenCaptureKit",
];

/// 系统级被动/输入法/合成器透明覆盖层：无论处于哪个 layer 都不应遮挡目标窗口的活跃判定或点击命中。
const PASSIVE_OVERLAY_OWNERS: &[&str] = &[
    "WindowServer",
    "Window Server",
    "TextInputMenuAgent",
    "TextInputSwitcher",
    "SCIM",
    "TCIM",
    "TrackpadIM",
    "PressAndHold",
    "CursorUIViewService",
    "Wallpaper",
    "WindowManager",
    "UniversalControl",
    "ScreenCaptureKit",
];

/// 同进程辅助/浮层/工具条窗口的最小独立窗口尺寸阈值（逻辑点）。
const MIN_SIBLING_WINDOW_WIDTH: f64 = 160.0;
const MIN_SIBLING_WINDOW_HEIGHT: f64 = 100.0;
/// `belowWindowWithWindowNumber` 穿透 Airhand 自有非交互覆盖层的最大步进次数。
const MAX_HIT_TEST_STEPS: usize = 8;
/// 在后台注入/枚举线程向主线程派发 AppKit 命中测试的超时上限（超时则平滑回退 Z 序判定，绝不死锁）。
const HIT_TEST_MAIN_THREAD_TIMEOUT: Duration = Duration::from_millis(50);

#[link(name = "CoreGraphics", kind = "framework")]
unsafe extern "C" {
    fn CGWindowListCopyWindowInfo(option: u32, relative_to_window: u32) -> *const CFArray;
}

#[link(name = "CoreFoundation", kind = "framework")]
unsafe extern "C" {
    fn CFRelease(cf: *const c_void);
    fn CFGetTypeID(cf: *const c_void) -> usize;
    fn CFBooleanGetTypeID() -> usize;
    fn CFBooleanGetValue(boolean: *const c_void) -> u8;
    fn CFStringGetTypeID() -> usize;
    fn CFNumberGetTypeID() -> usize;
    fn CFDictionaryGetTypeID() -> usize;
    fn CFArrayGetTypeID() -> usize;
    fn CFArrayGetCount(arr: *const c_void) -> isize;
    fn CFArrayGetValueAtIndex(arr: *const c_void, idx: isize) -> *const c_void;
}

#[link(name = "ApplicationServices", kind = "framework")]
unsafe extern "C" {
    fn AXIsProcessTrusted() -> u8;
    fn AXUIElementCreateApplication(pid: i32) -> *const c_void;
    fn AXUIElementSetMessagingTimeout(element: *const c_void, timeout_in_seconds: f32) -> i32;
    fn AXUIElementCopyAttributeValue(
        element: *const c_void,
        attribute: *const c_void,
        value: *mut *const c_void,
    ) -> i32;
    fn AXUIElementSetAttributeValue(
        element: *const c_void,
        attribute: *const c_void,
        value: *const c_void,
    ) -> i32;
    fn AXUIElementPerformAction(element: *const c_void, action: *const c_void) -> i32;
    fn AXValueGetValue(value: *const c_void, value_type: u32, value_ptr: *mut c_void) -> bool;
    fn _AXUIElementGetWindow(element: *const c_void, wid: *mut u32) -> i32;
}

/// macOS 12.3+ 才具备 ScreenCaptureKit 单窗口采集能力。
/// 不在此检查屏幕录制权限，确保锁屏态可正常进入 `ApplicationState::Locked`；
/// 真正启动采集时在 [`open_capturer`] 里校验 `macos::check_screen_permission()`。
pub(crate) fn supported() -> bool {
    objc2::available!(macos = 12.3)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Window {
    window_id: u32,
    pid: u32,
}

impl Window {
    #[cfg(test)]
    pub(crate) fn from_parts(window_id: u32, pid: u32) -> Self {
        Self { window_id, pid }
    }

    pub(crate) fn describe(self, id: u32) -> Option<AppWindow> {
        let info = cg_window_info(self.window_id)?;
        if info.pid != self.pid || info.layer != 0 {
            return None;
        }
        let title = format_window_title(&info.owner, &info.name)?;
        let displays = display_rects();
        let (width, height) = if info.bounds.w > 0.0 && info.bounds.h > 0.0 {
            let scale = scale_for_rect(info.bounds, &displays);
            even_physical_size(info.bounds.w, info.bounds.h, scale)?
        } else if !info.on_screen {
            // 最小化期间若系统暂报空矩形，返回占位尺寸，application.rs 会保留上次正常宽高。
            (2, 2)
        } else {
            return None;
        };
        Some(AppWindow {
            id,
            title,
            width,
            height,
        })
    }

    fn capture_geometry(self) -> Option<((u32, u32), Option<(u32, CGRect)>)> {
        let info = cg_window_info(self.window_id)?;
        if info.pid != self.pid || info.layer != 0 || info.bounds.w <= 0.0 || info.bounds.h <= 0.0 {
            return None;
        }
        let screens = macos::displays();
        let displays = display_rects_from(&screens);
        let scale = scale_for_rect(info.bounds, &displays);
        let size = even_physical_size(info.bounds.w, info.bounds.h, scale)?;
        let crop = if info.on_screen && objc2::available!(macos = 14.2) {
            displays.iter().zip(&screens).find_map(|(d, screen)| {
                info.bounds.local_crop(d.bounds).map(|rect| (screen.id, rect))
            })
        } else {
            None
        };
        Some((size, crop))
    }
}

/// 逻辑坐标系矩形（点，主显示器左上角为原点，副屏坐标可为负值）。
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct LogicalRect {
    x: f64,
    y: f64,
    w: f64,
    h: f64,
}

impl LogicalRect {
    fn centered_on(self, display: Self) -> Option<Self> {
        let placed = Self {
            x: display.x + ((display.w - self.w) / 2.).floor(),
            y: display.y + ((display.h - self.h) / 2.).floor(),
            ..self
        };
        placed.local_crop(display).map(|_| placed)
    }

    fn matches_crop(self, monitor: Self, crop: CGRect) -> bool {
        self.local_crop(monitor) == Some(crop)
    }

    fn local_crop(self, display: Self) -> Option<CGRect> {
        let x = self.x - display.x;
        let y = self.y - display.y;
        (x >= 0. && y >= 0. && self.w > 0. && self.h > 0.
            && x + self.w <= display.w && y + self.h <= display.h)
            .then_some(CGRect {
                origin: CGPoint { x, y },
                size: CGSize { width: self.w, height: self.h },
            })
    }

    fn contains(self, pt: CGPoint) -> bool {
        self.w > 0.0
            && self.h > 0.0
            && pt.x >= self.x
            && pt.x < self.x + self.w
            && pt.y >= self.y
            && pt.y < self.y + self.h
    }

    fn intersection_area(self, other: Self) -> f64 {
        let x0 = self.x.max(other.x);
        let y0 = self.y.max(other.y);
        let x1 = (self.x + self.w).min(other.x + other.w);
        let y1 = (self.y + self.h).min(other.y + other.h);
        if x1 > x0 && y1 > y0 {
            (x1 - x0) * (y1 - y0)
        } else {
            0.0
        }
    }

    fn center(self) -> CGPoint {
        CGPoint::new(self.x + self.w * 0.5, self.y + self.h * 0.5)
    }
}

#[derive(Clone, Copy, Debug)]
struct DisplayRect {
    bounds: LogicalRect,
    scale: f64,
    primary: bool,
}

#[derive(Clone, Debug)]
struct CgWindowInfo {
    window_id: u32,
    pid: u32,
    layer: i64,
    owner: String,
    name: String,
    bounds: LogicalRect,
    alpha: f64,
    on_screen: bool,
}

fn display_rects() -> Vec<DisplayRect> {
    display_rects_from(&macos::displays())
}

fn display_rects_from(displays: &[Display]) -> Vec<DisplayRect> {
    displays
        .iter()
        .map(|d| DisplayRect {
            bounds: LogicalRect {
                x: d.x,
                y: d.y,
                w: d.points_w,
                h: d.points_h,
            },
            scale: d.scale().clamp(1.0, 4.0),
            primary: d.primary,
        })
        .collect()
}

/// 按与窗口相交面积最大的显示器取 Retina 像素缩放系数（兼容跨屏与负坐标副屏）。
fn scale_for_rect(rect: LogicalRect, displays: &[DisplayRect]) -> f64 {
    if displays.is_empty() {
        return 1.0;
    }
    let mut best: Option<(f64, f64)> = None;
    for d in displays {
        let area = rect.intersection_area(d.bounds);
        if area > 0.0 && best.is_none_or(|(best_area, _)| area > best_area) {
            best = Some((area, d.scale));
        }
    }
    if let Some((_, scale)) = best {
        return scale;
    }
    let center = rect.center();
    if let Some(d) = displays.iter().find(|d| d.bounds.contains(center)) {
        return d.scale;
    }
    displays
        .iter()
        .find(|d| d.primary)
        .or_else(|| displays.first())
        .map_or(1.0, |d| d.scale)
}

/// 逻辑点尺寸乘以 Retina 缩放系数，并取偶数物理像素（`>= 2` 且不超过 8K 像素预算）。
fn even_physical_size(logical_w: f64, logical_h: f64, scale: f64) -> Option<(u32, u32)> {
    if !logical_w.is_finite()
        || !logical_h.is_finite()
        || !scale.is_finite()
        || logical_w <= 0.0
        || logical_h <= 0.0
    {
        return None;
    }
    let s = scale.clamp(1.0, 4.0);
    let round_even = |v: f64| -> u32 {
        let px = (v * s).round().clamp(2.0, 16384.0) as u32;
        (px & !1).max(2)
    };
    let (w, h) = (round_even(logical_w), round_even(logical_h));
    if u64::from(w) * u64::from(h) > 8192 * 4320 {
        return None;
    }
    Some((w, h))
}

fn is_excluded_owner(owner: &str) -> bool {
    let trimmed = owner.trim();
    EXCLUDED_OWNERS
        .iter()
        .any(|&ex| trimmed.eq_ignore_ascii_case(ex))
}

fn title_starts_with_owner(title: &str, owner: &str) -> bool {
    if title == owner {
        return true;
    }
    title
        .strip_prefix(owner)
        .is_some_and(|rest| rest.starts_with(|c: char| !c.is_alphanumeric()))
}

/// 智能标题格式化：
/// * 有非空窗口标题且不以应用名开头时格式化为 `"{owner} — {title}"`；
/// * 已以应用名开头或相同则直接保留 `title`；
/// * 标题为空（未授权屏幕录制或无标题窗口）时回退为 `owner`。
fn format_window_title(owner: &str, raw_title: &str) -> Option<String> {
    let owner = owner.trim();
    let title = raw_title.trim();
    let combined = match (owner.is_empty(), title.is_empty()) {
        (true, true) => return None,
        (false, true) => owner.to_owned(),
        (true, false) => title.to_owned(),
        (false, false) => {
            if title_starts_with_owner(title, owner) {
                title.to_owned()
            } else {
                format!("{owner} — {title}")
            }
        }
    };
    let truncated: String = combined.chars().take(MAX_TITLE_CHARS).collect();
    let trimmed = truncated.trim();
    (!trimmed.is_empty()).then(|| trimmed.to_owned())
}

fn is_tiny_window(w: &CgWindowInfo) -> bool {
    w.bounds.w < MIN_WINDOW_WIDTH || w.bounds.h < MIN_WINDOW_HEIGHT
}

fn is_auxiliary_same_pid_window(w: &CgWindowInfo) -> bool {
    w.bounds.w < MIN_SIBLING_WINDOW_WIDTH
        || w.bounds.h < MIN_SIBLING_WINDOW_HEIGHT
        || w.name.trim().is_empty()
}

fn is_listable_window(w: &CgWindowInfo, self_pid: u32) -> bool {
    w.window_id != 0
        && w.pid != 0
        && w.pid != self_pid
        && w.layer == 0
        && w.alpha > 0.0
        && !is_tiny_window(w)
        && !is_excluded_owner(&w.owner)
}

fn is_non_interactive_system_overlay(w: &CgWindowInfo) -> bool {
    let trimmed = w.owner.trim();
    if PASSIVE_OVERLAY_OWNERS
        .iter()
        .any(|&ex| trimmed.eq_ignore_ascii_case(ex))
    {
        return true;
    }
    // Dock / Control Center / Notification Center / SystemUIServer / Spotlight 在 layer == 0 的占位窗不视为遮挡；
    // 其高层交互弹层（如 Spotlight、菜单栏下拉、通知横幅等）仍视为遮挡层防止误点穿。
    w.layer == 0 && is_excluded_owner(&w.owner)
}

/// 将目标窗口内归一化坐标 `[0.0, 1.0]` 映射为全局逻辑点坐标（兼容负坐标副屏）。
fn map_normalized_point(bounds: LogicalRect, norm_x: f32, norm_y: f32) -> Option<CGPoint> {
    if !norm_x.is_finite()
        || !norm_y.is_finite()
        || !bounds.x.is_finite()
        || !bounds.y.is_finite()
        || !bounds.w.is_finite()
        || !bounds.h.is_finite()
        || bounds.w <= 0.0
        || bounds.h <= 0.0
    {
        return None;
    }
    let eps = 0.5_f64.min(bounds.w * 0.5).min(bounds.h * 0.5);
    let x = bounds.x + f64::from(norm_x.clamp(0.0, 1.0)) * (bounds.w - eps).max(0.0);
    let y = bounds.y + f64::from(norm_y.clamp(0.0, 1.0)) * (bounds.h - eps).max(0.0);
    Some(CGPoint::new(x, y))
}

/// 将 CoreGraphics 全局逻辑点（主显示器左上角为原点，+Y 向下）转换为 Cocoa 屏幕坐标
/// （主显示器左下角为原点，+Y 向上）。该换算对主屏及上下左右任意排布的副屏（含负坐标）均严格成立。
fn cg_to_cocoa_point(pt: CGPoint, primary_display_height: f64) -> Option<CGPoint> {
    if !pt.x.is_finite()
        || !pt.y.is_finite()
        || !primary_display_height.is_finite()
        || primary_display_height <= 0.0
    {
        return None;
    }
    Some(CGPoint::new(pt.x, primary_display_height - pt.y))
}

fn primary_display_height() -> f64 {
    CGDisplayBounds(CGMainDisplayID()).size.height
}

/// 属于本进程且不是正常交互主窗/独立窗的覆盖层（如标注浮层、隐私遮罩、无标题辅助层等）。
/// 若 AppKit 命中到 Airhand 的正常交互窗口（`layer == 0` 且有标题、正常尺寸），则不应穿透点击。
fn is_airhand_overlay_window(w: &CgWindowInfo, self_pid: u32) -> bool {
    w.pid == self_pid && (w.layer != 0 || w.name.trim().is_empty() || is_tiny_window(w))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum AppKitHit {
    /// 首次查询返回 `<= 0`（如无头/测试进程未初始化 `NSApplication` 或点在所有屏幕之外），需回退 Z 序判断。
    Unavailable,
    /// 已穿透至少一个覆盖层但下方无任何可交互窗口，或步进耗尽。
    None,
    /// 命中的真实可交互窗口号。
    Window(u32),
}

fn step_appkit_hit_test(
    self_overlay_ids: &[u32],
    mut query_hit: impl FnMut(isize) -> isize,
) -> AppKitHit {
    let mut below: isize = 0;
    for step in 0..MAX_HIT_TEST_STEPS {
        let hit = query_hit(below);
        if hit <= 0 {
            return if step == 0 {
                AppKitHit::Unavailable
            } else {
                AppKitHit::None
            };
        }
        let hit_wid = hit as u32;
        if self_overlay_ids.contains(&hit_wid) {
            if hit == below {
                return AppKitHit::None;
            }
            below = hit;
            continue;
        }
        return AppKitHit::Window(hit_wid);
    }
    AppKitHit::None
}

fn resolve_appkit_hit_result(
    hit: AppKitHit,
    windows_front_to_back: &[CgWindowInfo],
    target_wid: u32,
    target_pid: u32,
    target_bounds: LogicalRect,
    self_pid: u32,
    pt: CGPoint,
) -> bool {
    if !target_bounds.contains(pt) {
        return false;
    }
    match hit {
        AppKitHit::Unavailable => {
            z_order_hit_test(windows_front_to_back, target_wid, target_pid, self_pid, pt)
        }
        AppKitHit::None => false,
        AppKitHit::Window(hit_wid) => {
            if hit_wid == target_wid {
                return true;
            }
            let Some(hit_win) = windows_front_to_back
                .iter()
                .find(|w| w.window_id == hit_wid)
            else {
                return false;
            };
            if hit_win.pid == target_pid {
                // 目标应用的弹出菜单、Sheet、Popover 或无独立标题附属表面（而非独立命名兄弟文档窗）
                let is_child_overlay = hit_win.layer > 0 || is_auxiliary_same_pid_window(hit_win);
                return is_child_overlay && target_bounds.contains(pt);
            }
            false
        }
    }
}

/// 使用公开 AppKit `NSWindow::windowNumberAtPoint_belowWindowWithWindowNumber` 的语义解析坐标命中：
/// * 首次命中 `<= 0` 时回退到 `z_order_hit_test`；
/// * 命中 `target_wid` 本人直接放行；
/// * 命中本进程非交互覆盖层（如标注/隐私遮罩）时 via `belowWindowWithWindowNumber` 向下步进（最多 8 次）；
/// * 命中目标同进程的菜单/Sheet/Popover/附属表面（非独立命名兄弟窗）且 `target_bounds.contains(pt)` 时放行；
/// * 其余（其他进程交互窗、Menubar/Dock/Spotlight、本进程正常交互窗、同进程独立命名兄弟窗）一律拒绝。
fn resolve_hit_test(
    windows_front_to_back: &[CgWindowInfo],
    target_wid: u32,
    target_pid: u32,
    target_bounds: LogicalRect,
    self_pid: u32,
    pt: CGPoint,
    query_hit: impl FnMut(isize) -> isize,
) -> bool {
    if !target_bounds.contains(pt) {
        return false;
    }
    let self_overlay_ids: Vec<u32> = windows_front_to_back
        .iter()
        .filter(|w| is_airhand_overlay_window(w, self_pid))
        .map(|w| w.window_id)
        .collect();
    let hit = step_appkit_hit_test(&self_overlay_ids, query_hit);
    resolve_appkit_hit_result(
        hit,
        windows_front_to_back,
        target_wid,
        target_pid,
        target_bounds,
        self_pid,
        pt,
    )
}

fn run_on_main_for_hit_test<T: Send + 'static>(
    f: impl FnOnce(MainThreadMarker) -> T + Send + 'static,
) -> Option<T> {
    if let Some(mtm) = MainThreadMarker::new() {
        return Some(autoreleasepool(|_| f(mtm)));
    }
    let app = crate::host::privacy::macos::app_handle_clone()?;
    let (tx, rx) = std::sync::mpsc::sync_channel::<Option<T>>(1);
    if app
        .run_on_main_thread(move || {
            let res = MainThreadMarker::new().map(|mtm| autoreleasepool(|_| f(mtm)));
            let _ = tx.send(res);
        })
        .is_err()
    {
        return None;
    }
    rx.recv_timeout(HIT_TEST_MAIN_THREAD_TIMEOUT).ok().flatten()
}

fn appkit_hit_test(
    windows_front_to_back: &[CgWindowInfo],
    target_wid: u32,
    target_pid: u32,
    target_bounds: LogicalRect,
    self_pid: u32,
    pt: CGPoint,
) -> bool {
    if !target_bounds.contains(pt) {
        return false;
    }
    let Some(cocoa_pt) = cg_to_cocoa_point(pt, primary_display_height()) else {
        return z_order_hit_test(windows_front_to_back, target_wid, target_pid, self_pid, pt);
    };
    if let Some(mtm) = MainThreadMarker::new() {
        return autoreleasepool(|_| {
            resolve_hit_test(
                windows_front_to_back,
                target_wid,
                target_pid,
                target_bounds,
                self_pid,
                pt,
                |below| {
                    NSWindow::windowNumberAtPoint_belowWindowWithWindowNumber(cocoa_pt, below, mtm)
                },
            )
        });
    }
    let self_overlay_ids: Vec<u32> = windows_front_to_back
        .iter()
        .filter(|w| is_airhand_overlay_window(w, self_pid))
        .map(|w| w.window_id)
        .collect();
    if let Some(hit) = run_on_main_for_hit_test(move |mtm| {
        step_appkit_hit_test(&self_overlay_ids, |below| {
            NSWindow::windowNumberAtPoint_belowWindowWithWindowNumber(cocoa_pt, below, mtm)
        })
    }) {
        return resolve_appkit_hit_result(
            hit,
            windows_front_to_back,
            target_wid,
            target_pid,
            target_bounds,
            self_pid,
            pt,
        );
    }
    z_order_hit_test(windows_front_to_back, target_wid, target_pid, self_pid, pt)
}

/// 判定列表中的无标题 `layer == 0` 候选窗口是否为非交互点击穿透覆盖层（如飞书 `WatermarkWidget`）：
/// * 若 AppKit 在其内部采样点（中点或左上四分点）命中了该窗口本身，则确认其可交互并保留；
/// * 若 AppKit 在两个采样点均穿透到 Z 序位于其**后方**的其他窗口，则确认为点击穿透浮层并过滤；
/// * 若 AppKit 不可用/返回 0，则检查其 Z 序后方是否存在同进程、有标题且矩形几乎重合的标准窗口，
///   且辅助功能未将该无标题窗口标记为 `AXStandardWindow` 时过滤，同时保留合法的单窗无标题应用。
fn is_non_interactive_untitled_overlay(
    on_screen: &[CgWindowInfo],
    resolved_titles: &[&str],
    idx: usize,
    self_pid: u32,
    sample_hits: Option<(isize, isize)>,
    mut is_ax_standard_window: impl FnMut(&CgWindowInfo) -> Option<bool>,
) -> bool {
    let w = &on_screen[idx];
    if !resolved_titles[idx].trim().is_empty() {
        return false;
    }
    if let Some((hit_center, hit_quarter)) = sample_hits {
        let wid = w.window_id as isize;
        if hit_center == wid || hit_quarter == wid {
            return false;
        }
        let hit_is_behind = |hit: isize| -> bool {
            hit > 0
                && on_screen
                    .iter()
                    .position(|other| other.window_id == hit as u32)
                    .is_some_and(|pos| pos > idx)
        };
        if hit_is_behind(hit_center) && hit_is_behind(hit_quarter) {
            return true;
        }
    }
    let w_area = w.bounds.w * w.bounds.h;
    if w_area <= 0.0 {
        return false;
    }
    let covers_titled_same_pid_sibling = on_screen.iter().enumerate().skip(idx + 1).any(|(j, other)| {
        other.pid == w.pid
            && other.window_id != w.window_id
            && is_listable_window(other, self_pid)
            && !resolved_titles[j].trim().is_empty()
            && w.bounds.intersection_area(other.bounds) >= 0.9 * w_area
    });
    if !covers_titled_same_pid_sibling {
        return false;
    }
    // 仅当存在同进程重合有标题主窗时才询问 AXSubrole，确认不是标准文档窗则过滤。
    is_ax_standard_window(w) != Some(true)
}

/// 前到后 Z 序遮挡命中测试（AppKit 不可用时的兜底回退）：
/// * 忽略本进程（Airhand 标注/隐私遮罩）窗口、`layer < 0` 桌面底层、`alpha <= 0` 透明占位及非交互高层系统覆盖；
/// * 若覆盖 `pt` 的最顶层交互窗口是 `target_wid`，返回 `true`；
/// * 若最顶层覆盖 `pt` 的是紧邻 `target_wid` 上方的同进程子面板/Sheet/Popover（`layer > 0`，或紧挨着目标且无独立标题的附属层）
///   且 `target_wid` 位于其下方并覆盖 `pt`，同样允许点击；
/// * 若被其他进程窗口或同进程的独立命名兄弟窗口遮挡，返回 `false` 防止点穿。
fn z_order_hit_test(
    windows_front_to_back: &[CgWindowInfo],
    target_wid: u32,
    target_pid: u32,
    self_pid: u32,
    pt: CGPoint,
) -> bool {
    for w in windows_front_to_back {
        if w.pid == self_pid || w.alpha <= 0.0 || w.layer < 0 {
            continue;
        }
        if !w.bounds.contains(pt) {
            continue;
        }
        if w.window_id == target_wid && w.pid == target_pid {
            return true;
        }
        if is_tiny_window(w) || is_non_interactive_system_overlay(w) {
            continue;
        }
        if w.pid == target_pid {
            // 同进程的浮动菜单/弹出框/Sheet（layer > 0）或紧邻目标上方的无标题/小尺寸附属层：
            // 允许继续向下确认目标窗口是否紧随其后且覆盖该点。
            let is_child_overlay = w.layer > 0 || is_auxiliary_same_pid_window(w);
            if is_child_overlay {
                continue;
            }
            // 同进程另一个独立命名兄弟窗口覆盖在目标之上：禁止点穿。
            return false;
        }
        // 其他进程（或系统交互菜单/Spotlight/浮动窗）覆盖在目标之上：禁止点穿。
        return false;
    }
    false
}

/// 基于前到后可见窗口列表、目标矩形、前台应用 PID 与 Accessibility 焦点确认判定 `Active` / `Inactive`。
fn classify_active_state(
    on_screen_front_to_back: &[CgWindowInfo],
    target_wid: u32,
    target_pid: u32,
    target_bounds: LogicalRect,
    self_pid: u32,
    frontmost_pid: Option<u32>,
    ax_confirmed_active: bool,
) -> ApplicationState {
    let target_is_frontmost_app = frontmost_pid == Some(target_pid);
    for w in on_screen_front_to_back {
        if w.window_id == target_wid && w.pid == target_pid {
            return ApplicationState::Active;
        }
        if w.pid == self_pid
            || w.alpha <= 0.0
            || w.layer != 0
            || is_excluded_owner(&w.owner)
            || is_tiny_window(w)
        {
            continue;
        }
        // 目标应用正是前台应用时，位于其他显示器（与目标窗口无交集）的窗口绝不应将目标误判为 Inactive。
        if target_is_frontmost_app && w.bounds.intersection_area(target_bounds) == 0.0 {
            continue;
        }
        // 其他进程的标准窗口位于目标之上（目标非前台或确实与目标重叠）→ Inactive。
        if w.pid != target_pid {
            return ApplicationState::Inactive;
        }
        // 同进程但不是目标窗口：
        // * 若辅助功能已明确确认目标窗口正是该前台应用的 AXMain/AXFocused 窗口，跳过同进程上层辅助/浮层窗；
        // * 纯 CGWindowList 回退路径下，跳过同进程的无标题或小尺寸辅助条窗（如微信浮层/工具条）。
        if target_is_frontmost_app && (ax_confirmed_active || is_auxiliary_same_pid_window(w)) {
            continue;
        }
        return ApplicationState::Inactive;
    }
    ApplicationState::Inactive
}

// ───────────────────────────── CoreGraphics 窗口查询 ─────────────────────────────

fn parse_cg_window_dict(dict: &CFDictionary) -> Option<CgWindowInfo> {
    let get_val = |k: &'static str| -> *const c_void {
        let key = CFString::from_static_str(k);
        unsafe { dict.value(CFRetained::as_ptr(&key).as_ptr().cast::<c_void>()) }
    };
    let get_i64 = |k: &'static str| -> Option<i64> {
        let v = get_val(k);
        if v.is_null() || unsafe { CFGetTypeID(v) != CFNumberGetTypeID() } {
            return None;
        }
        unsafe { (&*(v as *const CFNumber)).as_i64() }
    };
    let get_f64 = |k: &'static str| -> Option<f64> {
        let v = get_val(k);
        if v.is_null() || unsafe { CFGetTypeID(v) != CFNumberGetTypeID() } {
            return None;
        }
        unsafe { (&*(v as *const CFNumber)).as_f64() }
    };
    let get_bool = |k: &'static str, default: bool| -> bool {
        let v = get_val(k);
        if v.is_null() || unsafe { CFGetTypeID(v) != CFBooleanGetTypeID() } {
            return default;
        }
        unsafe { CFBooleanGetValue(v) != 0 }
    };
    let get_str = |k: &'static str| -> String {
        let v = get_val(k);
        if v.is_null() || unsafe { CFGetTypeID(v) != CFStringGetTypeID() } {
            return String::new();
        }
        unsafe { (&*(v as *const CFString)).to_string() }
    };

    let wid = get_i64("kCGWindowNumber")?;
    let pid = get_i64("kCGWindowOwnerPID")?;
    if wid <= 0 || pid <= 0 {
        return None;
    }
    let layer = get_i64("kCGWindowLayer").unwrap_or(0);
    let alpha = get_f64("kCGWindowAlpha").unwrap_or(1.0);
    let on_screen = get_bool("kCGWindowIsOnscreen", false);
    let owner = get_str("kCGWindowOwnerName");
    let name = get_str("kCGWindowName");

    let mut bounds = LogicalRect {
        x: 0.0,
        y: 0.0,
        w: 0.0,
        h: 0.0,
    };
    let bval = get_val("kCGWindowBounds");
    if !bval.is_null() && unsafe { CFGetTypeID(bval) == CFDictionaryGetTypeID() } {
        let bdict = unsafe { &*(bval as *const CFDictionary) };
        let coord = |ck: &'static str| -> f64 {
            let key = CFString::from_static_str(ck);
            let v = unsafe { bdict.value(CFRetained::as_ptr(&key).as_ptr().cast::<c_void>()) };
            if v.is_null() || unsafe { CFGetTypeID(v) != CFNumberGetTypeID() } {
                0.0
            } else {
                unsafe { (&*(v as *const CFNumber)).as_f64().unwrap_or(0.0) }
            }
        };
        bounds = LogicalRect {
            x: coord("X"),
            y: coord("Y"),
            w: coord("Width"),
            h: coord("Height"),
        };
    }

    Some(CgWindowInfo {
        window_id: wid as u32,
        pid: pid as u32,
        layer,
        owner,
        name,
        bounds,
        alpha,
        on_screen,
    })
}

fn cg_window_list(option: u32, relative_to: u32) -> Vec<CgWindowInfo> {
    let mut out = Vec::new();
    unsafe {
        let raw = CGWindowListCopyWindowInfo(option, relative_to);
        if raw.is_null() {
            return out;
        }
        let list: CFRetained<CFArray> =
            CFRetained::from_raw(NonNull::new_unchecked(raw.cast_mut()));
        let count = list.len();
        out.reserve(count);
        for i in 0..count {
            let item_ptr = list.value_at_index(i as isize);
            if item_ptr.is_null() || CFGetTypeID(item_ptr) != CFDictionaryGetTypeID() {
                continue;
            }
            let dict = &*(item_ptr as *const CFDictionary);
            if let Some(info) = parse_cg_window_dict(dict) {
                out.push(info);
            }
        }
    }
    out
}

fn cg_on_screen_windows() -> Vec<CgWindowInfo> {
    cg_window_list(
        K_CG_WINDOW_LIST_OPTION_ON_SCREEN_ONLY | K_CG_WINDOW_LIST_EXCLUDE_DESKTOP_ELEMENTS,
        0,
    )
}

fn cg_window_info(window_id: u32) -> Option<CgWindowInfo> {
    cg_window_list(K_CG_WINDOW_LIST_OPTION_INCLUDING_WINDOW, window_id)
        .into_iter()
        .find(|w| w.window_id == window_id)
}

fn frontmost_app_pid() -> Option<u32> {
    autoreleasepool(|_| {
        let ws = NSWorkspace::sharedWorkspace();
        let app = ws.frontmostApplication()?;
        let pid = app.processIdentifier();
        (pid > 0).then_some(pid as u32)
    })
}

/// 列出可共享的标准应用窗口（按前到后 Z 序，含已授权时的最小化窗口补充，最多 96 个）。
pub(crate) fn list() -> Vec<(Window, AppWindow)> {
    if !desktop::user_desktop() {
        return Vec::new();
    }
    let self_pid = std::process::id();
    let displays = display_rects();
    let on_screen = cg_on_screen_windows();

    // 若已授予屏幕录制权限，从 SCShareableContent 补充更完整的标题以及已最小化/其他空间的标准窗口。
    let sck_windows = if macos::screen_allowed() {
        sck::shareable_windows(false).unwrap_or_default()
    } else {
        Vec::new()
    };

    let resolved_titles: Vec<&str> = on_screen
        .iter()
        .map(|w| {
            if !w.name.trim().is_empty() {
                w.name.as_str()
            } else if let Some(sw) = sck_windows.iter().find(|sw| sw.window_id == w.window_id) {
                sw.title.as_str()
            } else {
                ""
            }
        })
        .collect();

    // 批量在主线程上对无标题候选窗口做一次 AppKit 穿透探测（仅 1 次主线程往返），剔除点击穿透浮层（如飞书 WatermarkWidget）。
    let primary_h = primary_display_height();
    let untitled_probes: Vec<(usize, isize, CGPoint, CGPoint)> = on_screen
        .iter()
        .enumerate()
        .filter_map(|(idx, w)| {
            if !is_listable_window(w, self_pid) || !resolved_titles[idx].trim().is_empty() {
                return None;
            }
            let prev_wid = if idx > 0 {
                on_screen[idx - 1].window_id as isize
            } else {
                0
            };
            let p_center = cg_to_cocoa_point(map_normalized_point(w.bounds, 0.5, 0.5)?, primary_h)?;
            let p_quarter =
                cg_to_cocoa_point(map_normalized_point(w.bounds, 0.25, 0.25)?, primary_h)?;
            Some((idx, prev_wid, p_center, p_quarter))
        })
        .collect();
    let probe_results: std::collections::HashMap<usize, (isize, isize)> = if untitled_probes
        .is_empty()
    {
        std::collections::HashMap::new()
    } else {
        run_on_main_for_hit_test(move |mtm| {
            untitled_probes
                .into_iter()
                .map(|(idx, prev_wid, p_center, p_quarter)| {
                    let h1 = NSWindow::windowNumberAtPoint_belowWindowWithWindowNumber(
                        p_center, prev_wid, mtm,
                    );
                    let h2 = NSWindow::windowNumberAtPoint_belowWindowWithWindowNumber(
                        p_quarter, prev_wid, mtm,
                    );
                    (idx, (h1, h2))
                })
                .collect()
        })
        .unwrap_or_default()
    };

    let mut seen = HashSet::new();
    let mut out = Vec::new();

    for (idx, w) in on_screen.iter().enumerate() {
        if out.len() >= MAX_WINDOWS {
            break;
        }
        if !is_listable_window(w, self_pid) {
            continue;
        }
        if is_non_interactive_untitled_overlay(
            &on_screen,
            &resolved_titles,
            idx,
            self_pid,
            probe_results.get(&idx).copied(),
            ax_is_standard_window,
        ) {
            continue;
        }
        if !seen.insert(w.window_id) {
            continue;
        }
        let sck_match = sck_windows.iter().find(|sw| sw.window_id == w.window_id);
        let raw_title = resolved_titles[idx];
        let owner = if !w.owner.trim().is_empty() {
            w.owner.as_str()
        } else if let Some(sw) = sck_match {
            sw.owner.as_str()
        } else {
            ""
        };
        let Some(title) = format_window_title(owner, raw_title) else {
            continue;
        };
        let scale = scale_for_rect(w.bounds, &displays);
        let Some((width, height)) = even_physical_size(w.bounds.w, w.bounds.h, scale) else {
            continue;
        };
        out.push((
            Window {
                window_id: w.window_id,
                pid: w.pid,
            },
            AppWindow {
                id: 0,
                title,
                width,
                height,
            },
        ));
    }

    // 补充已最小化 / 其他空间的真实标准窗口（仅保留有非空标题、layer == 0、尺寸达标的窗口，避免混入后台隐藏 Helper）。
    for sw in &sck_windows {
        if out.len() >= MAX_WINDOWS {
            break;
        }
        if sw.on_screen || sw.layer != 0 || sw.title.trim().is_empty() || seen.contains(&sw.window_id)
        {
            continue;
        }
        let Some(cg) = cg_window_info(sw.window_id) else {
            continue;
        };
        if !is_listable_window(&cg, self_pid) || !seen.insert(cg.window_id) {
            continue;
        }
        let owner = if !cg.owner.trim().is_empty() {
            cg.owner.as_str()
        } else {
            sw.owner.as_str()
        };
        let Some(title) = format_window_title(owner, &sw.title) else {
            continue;
        };
        let rect = if cg.bounds.w > 0.0 && cg.bounds.h > 0.0 {
            cg.bounds
        } else {
            LogicalRect {
                x: sw.frame.origin.x,
                y: sw.frame.origin.y,
                w: sw.frame.size.width,
                h: sw.frame.size.height,
            }
        };
        let scale = scale_for_rect(rect, &displays);
        let Some((width, height)) = even_physical_size(rect.w, rect.h, scale) else {
            continue;
        };
        out.push((
            Window {
                window_id: cg.window_id,
                pid: cg.pid,
            },
            AppWindow {
                id: 0,
                title,
                width,
                height,
            },
        ));
    }

    out
}

// ───────────────────────────── AXUIElement 激活与取消最小化 ─────────────────────────────

struct CfOwned(*const c_void);

impl Drop for CfOwned {
    fn drop(&mut self) {
        if !self.0.is_null() {
            unsafe { CFRelease(self.0) };
        }
    }
}

fn ax_copy_attr(elem: *const c_void, attr: &'static str) -> Option<CfOwned> {
    let key = CFString::from_static_str(attr);
    let mut out: *const c_void = std::ptr::null();
    let err = unsafe {
        AXUIElementCopyAttributeValue(elem, CFRetained::as_ptr(&key).as_ptr().cast(), &mut out)
    };
    (err == K_AX_ERROR_SUCCESS && !out.is_null()).then_some(CfOwned(out))
}

fn ax_attr_bool(elem: *const c_void, attr: &'static str) -> Option<bool> {
    let val = ax_copy_attr(elem, attr)?;
    if unsafe { CFGetTypeID(val.0) == CFBooleanGetTypeID() } {
        Some(unsafe { CFBooleanGetValue(val.0) != 0 })
    } else {
        None
    }
}

fn ax_attr_string(elem: *const c_void, attr: &'static str) -> Option<String> {
    let val = ax_copy_attr(elem, attr)?;
    if unsafe { CFGetTypeID(val.0) == CFStringGetTypeID() } {
        Some(unsafe { (&*(val.0 as *const CFString)).to_string() })
    } else {
        None
    }
}

fn ax_attr_rect(elem: *const c_void) -> Option<LogicalRect> {
    let pos_v = ax_copy_attr(elem, "AXPosition")?;
    let sz_v = ax_copy_attr(elem, "AXSize")?;
    let mut pt = CGPoint::new(0.0, 0.0);
    let mut sz = CGSize::new(0.0, 0.0);
    let ok_p = unsafe { AXValueGetValue(pos_v.0, K_AX_VALUE_CGPOINT, (&raw mut pt).cast()) };
    let ok_s = unsafe { AXValueGetValue(sz_v.0, K_AX_VALUE_CGSIZE, (&raw mut sz).cast()) };
    (ok_p && ok_s && sz.width > 0.0 && sz.height > 0.0).then_some(LogicalRect {
        x: pt.x,
        y: pt.y,
        w: sz.width,
        h: sz.height,
    })
}

fn ax_set_bool(elem: *const c_void, attr: &'static str, value: bool) -> bool {
    let key = CFString::from_static_str(attr);
    let val = CFBoolean::new(value);
    let err = unsafe {
        AXUIElementSetAttributeValue(
            elem,
            CFRetained::as_ptr(&key).as_ptr().cast(),
            (val as *const CFBoolean).cast(),
        )
    };
    err == K_AX_ERROR_SUCCESS
}

fn ax_rect_matches(a: LogicalRect, b: LogicalRect) -> bool {
    (a.x - b.x).abs() <= 2.0
        && (a.y - b.y).abs() <= 2.0
        && (a.w - b.w).abs() <= 2.0
        && (a.h - b.h).abs() <= 2.0
}

fn ax_element_matches_window(
    win_ax: *const c_void,
    window: Window,
    cg_hint: Option<&CgWindowInfo>,
) -> bool {
    let mut got_wid = 0u32;
    if unsafe { _AXUIElementGetWindow(win_ax, &mut got_wid) } == K_AX_ERROR_SUCCESS && got_wid != 0 {
        return got_wid == window.window_id;
    }
    let Some(hint) = cg_hint else {
        return false;
    };
    if let Some(r) = ax_attr_rect(win_ax) {
        return ax_rect_matches(r, hint.bounds);
    }
    !hint.name.trim().is_empty()
        && ax_attr_string(win_ax, "AXTitle").is_some_and(|t| t.trim() == hint.name.trim())
}

fn ax_find_window_in_array(
    arr: &CfOwned,
    window: Window,
    cg_hint: Option<&CgWindowInfo>,
) -> Option<*const c_void> {
    let count = unsafe { CFArrayGetCount(arr.0) };
    let mut fallback: Option<*const c_void> = None;

    for i in 0..count {
        let item = unsafe { CFArrayGetValueAtIndex(arr.0, i) };
        if item.is_null() {
            continue;
        }
        let mut got_wid = 0u32;
        if unsafe { _AXUIElementGetWindow(item, &mut got_wid) } == K_AX_ERROR_SUCCESS
            && got_wid != 0
        {
            if got_wid == window.window_id {
                return Some(item);
            }
            continue;
        }
        if fallback.is_none() && ax_element_matches_window(item, window, cg_hint) {
            fallback = Some(item);
        }
    }
    fallback
}

/// 经 Accessibility 核验 `window` 是否正是当前前台应用的 `AXFocusedWindow` / `AXMainWindow`
///（或目标 AX 窗口自身标记为 `AXFocused` / `AXMain`）。
fn ax_is_target_active_window(window: Window, cg_info: &CgWindowInfo) -> Option<bool> {
    if unsafe { AXIsProcessTrusted() } == 0 {
        return None;
    }
    let app_ax = CfOwned(unsafe { AXUIElementCreateApplication(window.pid as i32) });
    if app_ax.0.is_null() {
        return None;
    }
    unsafe { AXUIElementSetMessagingTimeout(app_ax.0, 0.15) };

    for attr in ["AXFocusedWindow", "AXMainWindow"] {
        if let Some(win_ax) = ax_copy_attr(app_ax.0, attr) {
            return Some(ax_element_matches_window(win_ax.0, window, Some(cg_info)));
        }
    }
    let arr = ax_copy_attr(app_ax.0, "AXWindows")?;
    if unsafe { CFGetTypeID(arr.0) != CFArrayGetTypeID() } {
        return None;
    }
    let win_ax = ax_find_window_in_array(&arr, window, Some(cg_info))?;
    ax_attr_bool(win_ax, "AXFocused").or_else(|| ax_attr_bool(win_ax, "AXMain"))
}

/// 经 Accessibility 检查指定窗口的 `AXSubrole` 是否为 `AXStandardWindow`。
/// 未授予辅助功能或无法定位窗口时返回 `None`。
fn ax_is_standard_window(cg_info: &CgWindowInfo) -> Option<bool> {
    if unsafe { AXIsProcessTrusted() } == 0 {
        return None;
    }
    let app_ax = CfOwned(unsafe { AXUIElementCreateApplication(cg_info.pid as i32) });
    if app_ax.0.is_null() {
        return None;
    }
    unsafe { AXUIElementSetMessagingTimeout(app_ax.0, 0.1) };
    let arr = ax_copy_attr(app_ax.0, "AXWindows")?;
    if unsafe { CFGetTypeID(arr.0) != CFArrayGetTypeID() } {
        return None;
    }
    let window = Window {
        window_id: cg_info.window_id,
        pid: cg_info.pid,
    };
    let win_ax = ax_find_window_in_array(&arr, window, Some(cg_info))?;
    let subrole = ax_attr_string(win_ax, "AXSubrole")?;
    Some(subrole == "AXStandardWindow")
}

/// 经 Accessibility 定位具体窗口：取消最小化、设置应用 `AXFrontmost = true`、将目标置为 `AXMain`/`AXFocused` 并执行 `AXRaise`。
/// 返回是否精确定位并操作到了目标窗口。
fn ax_raise_and_unminimize(window: Window, cg_hint: Option<&CgWindowInfo>) -> bool {
    if unsafe { AXIsProcessTrusted() } == 0 {
        return false;
    }
    let app_ax = CfOwned(unsafe { AXUIElementCreateApplication(window.pid as i32) });
    if app_ax.0.is_null() {
        return false;
    }
    unsafe { AXUIElementSetMessagingTimeout(app_ax.0, 0.35) };

    let Some(arr) = ax_copy_attr(app_ax.0, "AXWindows") else {
        let _ = ax_set_bool(app_ax.0, "AXFrontmost", true);
        return false;
    };
    if unsafe { CFGetTypeID(arr.0) != CFArrayGetTypeID() } {
        let _ = ax_set_bool(app_ax.0, "AXFrontmost", true);
        return false;
    }

    let Some(win_ax) = ax_find_window_in_array(&arr, window, cg_hint) else {
        let _ = ax_set_bool(app_ax.0, "AXFrontmost", true);
        return false;
    };

    if ax_attr_bool(win_ax, "AXMinimized") == Some(true) {
        let _ = ax_set_bool(win_ax, "AXMinimized", false);
    }

    // macOS 14–27 下后台托盘宿主需要通过 Accessibility 设置 AXFrontmost 才能稳定前置目标应用。
    let _ = ax_set_bool(app_ax.0, "AXFrontmost", true);
    let _ = ax_set_bool(win_ax, "AXMain", true);
    let _ = ax_set_bool(win_ax, "AXFocused", true);

    let raise_action = CFString::from_static_str("AXRaise");
    let _ = unsafe {
        AXUIElementPerformAction(win_ax, CFRetained::as_ptr(&raise_action).as_ptr().cast())
    };
    true
}

// ───────────────────────────── Target ─────────────────────────────

#[derive(Clone, Copy, Debug, PartialEq)]
struct Popup {
    id: u32,
    pid: u32,
    bounds: LogicalRect,
}

#[derive(Default)]
struct Presented {
    parent: Option<LogicalRect>,
    popups: Vec<Popup>,
    revoked: Vec<(Instant, LogicalRect)>,
}

impl Presented {
    fn publish(&mut self, now: Instant, next: &[Popup]) {
        self.revoked.retain(|(until, _)| *until > now);
        if self.popups != next {
            for p in &self.popups {
                if !next.contains(p) {
                    self.revoked.push((now + Duration::from_millis(500), p.bounds));
                }
            }
            self.popups.clear();
            self.popups.extend_from_slice(next);
        }
    }

    fn revoked_at(&self, pt: CGPoint, now: Instant) -> bool {
        self.revoked.iter().any(|(until, b)| *until > now && b.contains(pt))
    }
}

#[derive(Default)]
struct PopupScope {
    trigger: Option<(Instant, Option<CGPoint>)>,
    last_sample: Option<Instant>,
    focus_gap: Option<Instant>,
    existing: HashSet<u32>,
    visible: Vec<Popup>,
}

impl PopupScope {
    fn clear(&mut self) {
        self.trigger = None;
        self.last_sample = None;
        self.focus_gap = None;
        self.existing.clear();
        self.visible.clear();
    }

    fn arm(&mut self, now: Instant, at: Option<CGPoint>) {
        self.trigger = Some((now, at));
    }

    fn prepare(&mut self, now: Instant, windows: &[CgWindowInfo], front: bool, focused: bool) -> bool {
        let Some((start, anchor)) = self.trigger else { return false };
        if now < start || self.last_sample.is_some_and(|last| now < last) {
            return false;
        }
        self.last_sample = Some(now);
        if !front || now.saturating_duration_since(start) > Duration::from_secs(30) {
            self.clear();
            return false;
        }
        // An AX timeout revokes visibility immediately. Only retain the trigger briefly.
        if !focused {
            self.visible.clear();
            self.focus_gap.get_or_insert(now);
        }
        if self.focus_gap.is_some_and(|t| now.saturating_duration_since(t) > Duration::from_millis(300)) {
            self.clear();
            return false;
        }
        if !focused {
            return false;
        }
        self.focus_gap = None;
        if anchor.is_none() {
            // The input service hides and reuses panel IDs between compositions.
            self.existing.retain(|id| windows.iter().any(|w| {
                w.window_id == *id && w.on_screen && w.alpha > 0. && w.bounds.w >= 16. && w.bounds.h >= 12.
            }));
        }
        true
    }

    fn accepts(&self, now: Instant, target: &CgWindowInfo, w: &CgWindowInfo, system_ime: bool) -> bool {
        let Some((start, anchor)) = self.trigger else { return false };
        if now.saturating_duration_since(start) > Duration::from_secs(30)
            || self.existing.contains(&w.window_id) || !w.on_screen || w.alpha <= 0.
            || w.window_id == target.window_id || w.bounds.intersection_area(target.bounds) <= 0.
            || w.bounds.w < 16. || w.bounds.h < 12.
        {
            return false;
        }
        if let Some(pt) = anchor {
            let b = w.bounds;
            let near = pt.x >= b.x - 32. && pt.x <= b.x + b.w + 32.
                && pt.y >= b.y - 32. && pt.y <= b.y + b.h + 32.;
            w.pid == target.pid && (w.layer > 0 || w.name.trim().is_empty())
                && b.w <= 680. && b.h <= 1000. && near
        } else {
            // AppKit may host the candidate strip in the focused application's own PID.
            let inline = w.pid == target.pid && w.layer == 20 && w.name.trim().is_empty()
                && w.bounds.h <= 96. && w.bounds.w >= w.bounds.h * 2.;
            (inline || system_ime) && w.bounds.w <= 1100. && w.bounds.h <= 480.
        }
    }
}

fn system_ime(pid: u32) -> bool {
    let mut path = [0u8; 4096];
    let n = unsafe { libc::proc_pidpath(pid as i32, path.as_mut_ptr().cast(), path.len() as u32) };
    if n <= 0 { return false; }
    let executable = std::ffi::CStr::from_bytes_until_nul(&path).ok().and_then(|s| s.to_str().ok());
    matches!(executable, Some(
        "/System/Library/Input Methods/SCIM.app/Contents/PlugIns/SCIM_Extension.appex/Contents/MacOS/SCIM_Extension"
        | "/System/Library/Input Methods/SCIM.app/Contents/MacOS/SCIM"
        | "/System/Library/CoreServices/TextInputMenuAgent.app/Contents/MacOS/TextInputMenuAgent"
        | "/System/Library/CoreServices/TextInputSwitcher.app/Contents/MacOS/TextInputSwitcher"
        | "/System/Library/PrivateFrameworks/TextInputUIMacHelper.framework/Versions/A/XPCServices/CursorUIViewService.xpc/Contents/MacOS/CursorUIViewService"
    ))
}

pub(crate) struct Target {
    pub(crate) source: u64,
    pub(crate) window: Window,
    pub(crate) id: u32,
    ready: AtomicBool,
    popups: Mutex<PopupScope>,
    presented: Mutex<Presented>,
    closed: AtomicBool,
    failed: AtomicBool,
}

impl Target {
    pub(crate) fn new(window: Window, id: u32) -> Arc<Self> {
        Arc::new(Self {
            source: super::next_source(),
            window,
            id,
            ready: false.into(),
            popups: Mutex::new(PopupScope::default()),
            presented: Mutex::new(Presented::default()),
            closed: false.into(),
            failed: false.into(),
        })
    }

    pub(super) fn fail(&self) {
        self.failed.store(true, Ordering::Release);
    }

    pub(crate) fn ready(&self) -> bool {
        self.ready.load(Ordering::Acquire)
    }

    fn mark_ready(&self) {
        self.ready.store(true, Ordering::Release);
    }

    pub(crate) fn expect_popup(&self, anchor: Option<CGPoint>) {
        let now = Instant::now();
        let mut scope = self.popups.lock().unwrap();
        if anchor.is_none() && scope.trigger.is_some_and(|(t, a)| {
            a.is_none() && now.duration_since(t) < Duration::from_secs(30)
        }) {
            scope.arm(now, None);
            return;
        }
        scope.clear();
        scope.existing = cg_on_screen_windows().iter()
            .filter(|w| anchor.is_some() || (w.alpha > 0. && w.bounds.w >= 16. && w.bounds.h >= 12.))
            .map(|w| w.window_id).collect();
        scope.arm(Instant::now(), anchor);
    }

    pub(crate) fn state(&self) -> ApplicationState {
        if !desktop::user_desktop() {
            return ApplicationState::Locked;
        }
        if self.closed.load(Ordering::Acquire) {
            return ApplicationState::Closed;
        }
        let Some(info) = cg_window_info(self.window.window_id) else {
            return ApplicationState::Closed;
        };
        if info.pid != self.window.pid || info.layer != 0 {
            return ApplicationState::Closed;
        }
        if self.failed.load(Ordering::Acquire) {
            return ApplicationState::Failed;
        }
        // macOS 上被其他应用遮挡的同空间窗口仍保持 kCGWindowIsOnscreen == true；
        // 最小化到 Dock、应用隐藏（Cmd+H）或位于其他空间时为 false。
        if !info.on_screen {
            return ApplicationState::Minimized;
        }
        let sampled_at = Instant::now();
        let on_screen = cg_on_screen_windows();
        let front_pid = frontmost_app_pid();
        let focus = if front_pid == Some(self.window.pid) {
            ax_is_target_active_window(self.window, &info)
        } else {
            Some(false)
        };
        let ax_active = focus == Some(true);
        {
            let mut scope = self.popups.lock().unwrap();
            let now = Instant::now();
            if scope.prepare(sampled_at, &on_screen, focus != Some(false), ax_active) {
                let popups: Vec<_> = on_screen.iter().take_while(|w| w.window_id != info.window_id)
                    .filter(|w| scope.accepts(now, &info, w, w.pid != info.pid))
                    .filter(|w| w.pid == info.pid || system_ime(w.pid))
                    .take(4)
                    .map(|w| Popup { id: w.window_id, pid: w.pid, bounds: w.bounds })
                    .collect();
                if scope.visible != popups {
                    tracing::debug!(parent = info.window_id, count = popups.len(), "application overlay membership changed");
                    scope.visible = popups;
                }
            }
        }
        classify_active_state(
            &on_screen,
            self.window.window_id,
            self.window.pid,
            info.bounds,
            std::process::id(),
            front_pid,
            ax_active,
        )
    }

    /// 仅在用户明确选择、还原或点击激活时尝试，不持续抢占前台。
    pub(crate) fn activate(&self) {
        if !desktop::user_desktop() {
            return;
        }
        let Some(cg) = cg_window_info(self.window.window_id) else {
            return;
        };
        if cg.pid != self.window.pid || cg.layer != 0 {
            return;
        }
        let pid = self.window.pid as libc::pid_t;
        let minimized = !cg.on_screen;
        autoreleasepool(|_| {
            let app = NSRunningApplication::runningApplicationWithProcessIdentifier(pid);
            if let Some(app) = app.as_deref()
                && app.isHidden()
            {
                let _ = app.unhide();
            }
            let raised = ax_raise_and_unminimize(self.window, Some(&cg));
            let Some(app) = app else {
                return;
            };
            if objc2::available!(macos = 14.0) {
                let modern_opts = if !raised && minimized {
                    NSApplicationActivationOptions::ActivateAllWindows
                } else {
                    NSApplicationActivationOptions::empty()
                };
                let current = NSRunningApplication::currentApplication();
                let _ = app.activateFromApplication_options(&current, modern_opts);
            }
            #[allow(deprecated)]
            let opts = if !raised && minimized {
                NSApplicationActivationOptions::ActivateAllWindows
                    | NSApplicationActivationOptions::ActivateIgnoringOtherApps
            } else {
                NSApplicationActivationOptions::ActivateIgnoringOtherApps
            };
            #[allow(deprecated)]
            let _ = app.activateWithOptions(opts);
        });
    }

    /// 在注入线程上实时换算目标窗口逻辑坐标并执行真实 WindowServer / AppKit 命中校验。
    /// 透明 click-through 覆盖层（如企业水印/应用内水印）自动穿透，真实交互遮挡仍返回 `None`，杜绝点穿。
    pub(crate) fn point(&self, norm_x: f32, norm_y: f32, drag: Option<LogicalRect>) -> Option<(CGPoint, LogicalRect)> {
        if !norm_x.is_finite() || !norm_y.is_finite() {
            return None;
        }
        let windows = cg_on_screen_windows();
        let target_win = windows
            .iter()
            .find(|w| w.window_id == self.window.window_id && w.pid == self.window.pid)?;
        let frame = self.presented.lock().unwrap();
        if drag.is_none() && frame.parent.is_some_and(|b| b != target_win.bounds) {
            return None;
        }
        let origin = drag.unwrap_or(target_win.bounds);
        let pt = map_normalized_point(origin, norm_x, norm_y)?;
        let hit = frame.popups.iter().copied().find(|p| p.bounds.contains(pt));
        if hit.is_none() && frame.revoked_at(pt, Instant::now()) {
            return None;
        }
        drop(frame);
        if let Some(popup) = hit {
            if !self.popups.lock().unwrap().visible.contains(&popup)
                || frontmost_app_pid() != Some(self.window.pid)
                || !windows.iter().any(|w| w.window_id == popup.id && w.pid == popup.pid && w.bounds == popup.bounds)
            {
                return None;
            }
            let cocoa = cg_to_cocoa_point(pt, primary_display_height())?;
            let overlays: Vec<_> = windows.iter().filter(|w| is_airhand_overlay_window(w, std::process::id()))
                .map(|w| w.window_id).collect();
            let top = run_on_main_for_hit_test(move |mtm| {
                step_appkit_hit_test(&overlays, |below| {
                    NSWindow::windowNumberAtPoint_belowWindowWithWindowNumber(cocoa, below, mtm)
                })
            })?;
            return (top == AppKitHit::Window(popup.id)).then_some((pt, origin));
        }
        appkit_hit_test(
            &windows,
            self.window.window_id,
            self.window.pid,
            target_win.bounds,
            std::process::id(),
            pt,
        )
        .then_some((pt, origin))
    }
}

// ───────────────────────────── ScreenCaptureKit 单窗口采集器 ─────────────────────────────

#[derive(Default)]
struct Inbox {
    st: Mutex<InboxState>,
    cv: Condvar,
}

#[derive(Default)]
struct InboxState {
    sample: Option<Sample>,
    stopped: Option<String>,
}

fn frame_interval(fps: u8) -> CMTime {
    unsafe { CMTime::new(1, fps.max(1) as i32) }
}

fn make_stream_config(
    (w, h): (u32, u32),
    fps: u8,
    pixel_format: u32,
    chroma_444: bool,
) -> Retained<SCStreamConfiguration> {
    unsafe {
        let c = SCStreamConfiguration::new();
        c.setWidth(w as usize);
        c.setHeight(h as usize);
        c.setPixelFormat(pixel_format);
        if !chroma_444 {
            c.setColorMatrix(kCGDisplayStreamYCbCrMatrix_ITU_R_709_2);
        }
        c.setQueueDepth(QUEUE_DEPTH);
        c.setScalesToFit(true);
        if objc2::available!(macos = 14.0) {
            c.setPreservesAspectRatio(false);
            c.setIgnoreShadowsSingleWindow(true);
            c.setShouldBeOpaque(true);
            c.setCaptureResolution(SCCaptureResolutionType::Best);
        }
        c.setColorSpaceName(kCGColorSpaceSRGB);
        c.setShowsCursor(false);
        c.setMinimumFrameInterval(frame_interval(fps));
        c
    }
}

pub(super) fn open_capturer(
    target: Arc<Target>,
    fps: u8,
    max_short: u16,
    chroma_444: bool,
) -> Result<Box<dyn Capturer>> {
    Ok(Box::new(WindowCapture::open(
        target, fps, max_short, chroma_444,
    )?))
}

struct WindowCapture {
    target: Arc<Target>,
    source: u64,
    config: Retained<SCStreamConfiguration>,
    stream: Option<sck::Stream>,
    inbox: Arc<Inbox>,
    fps: u8,
    max_short: u16,
    chroma_444: bool,
    pixel_format: u32,
    output_size: (u32, u32),
    crop: Option<(u32, CGRect)>,
    included: Vec<Popup>,
    retry_at: Option<Instant>,
    size_checked: Instant,
}

impl WindowCapture {
    fn open(target: Arc<Target>, fps: u8, max_short: u16, chroma_444: bool) -> Result<Self> {
        macos::check_screen_permission()?;
        let state = target.state();
        ensure!(
            matches!(
                state,
                ApplicationState::Active
                    | ApplicationState::Inactive
                    | ApplicationState::Minimized
            ),
            "window is unavailable"
        );
        let pixel_format = if chroma_444 {
            kCVPixelFormatType_32BGRA
        } else {
            kCVPixelFormatType_420YpCbCr8BiPlanarFullRange
        };
        let (raw_size, crop) = target.window.capture_geometry().unwrap_or(((64, 64), None));
        let output_size = crate::host::encoder::target_size(raw_size.0, raw_size.1, max_short);
        let config = make_stream_config(output_size, fps, pixel_format, chroma_444);
        let (stream, inbox) = match Self::start_stream(target.window, &[], crop, &config) {
            Ok((s, inbox)) => (Some(s), inbox),
            Err(e) if state == ApplicationState::Minimized => {
                tracing::debug!(
                    wid = target.window.window_id,
                    "deferring SCStream start while window is minimized: {e:#}"
                );
                (None, Arc::new(Inbox::default()))
            }
            Err(e) => return Err(e),
        };
        tracing::info!(
            wid = target.window.window_id,
            pid = target.window.pid,
            output_w = output_size.0,
            output_h = output_size.1,
            fps,
            chroma_444,
            "ScreenCaptureKit window capture opened"
        );
        Ok(Self {
            target,
            source: super::next_source(),
            config,
            stream,
            inbox,
            fps,
            max_short,
            chroma_444,
            pixel_format,
            output_size,
            crop,
            included: Vec::new(),
            retry_at: None,
            size_checked: Instant::now(),
        })
    }

    fn start_stream(
        window: Window,
        extras: &[(u32, u32)],
        crop: Option<(u32, CGRect)>,
        config: &SCStreamConfiguration,
    ) -> Result<(sck::Stream, Arc<Inbox>)> {
        let inbox = Arc::new(Inbox::default());
        let (rx, stop) = (inbox.clone(), inbox.clone());
        let stream = sck::Stream::start_window_video(
            (window.window_id, window.pid),
            extras,
            crop,
            config,
            "app.airhand.capture.window",
            move |sb, kind| {
                if kind != SCStreamOutputType::Screen
                    || sck::frame_status(sb) != Some(SCFrameStatus::Complete.0)
                {
                    return;
                }
                let mut st = rx.st.lock().unwrap();
                st.sample = Some(Sample::retain(sb));
                rx.cv.notify_all();
            },
            move |e| {
                let mut st = stop.st.lock().unwrap();
                st.stopped = Some(e);
                stop.cv.notify_all();
            },
        )?;
        Ok((stream, inbox))
    }

    fn reopen_stream(&mut self) -> Result<()> {
        self.stream = None;
        let (raw_size, crop) = self.target.window.capture_geometry().unwrap_or((self.output_size, None));
        let output_size =
            crate::host::encoder::target_size(raw_size.0, raw_size.1, self.max_short);
        self.config =
            make_stream_config(output_size, self.fps, self.pixel_format, self.chroma_444);
        self.output_size = output_size;
        let (stream, inbox) = Self::start_stream(self.target.window, &[], crop, &self.config)?;
        self.crop = crop;
        self.included.clear();
        self.retry_at = None;
        self.source = super::next_source();
        self.stream = Some(stream);
        self.inbox = inbox;
        self.size_checked = Instant::now();
        Ok(())
    }

    fn sync_popups(&mut self) -> Result<()> {
        let Some((display, parent_crop)) = self.crop else { return Ok(()) };
        let wanted = self.target.popups.lock().unwrap().visible.clone();
        if self.included == wanted {
            self.retry_at = None;
            return Ok(());
        }
        if self.included.is_empty() && self.retry_at.is_some_and(|t| Instant::now() < t) {
            return Ok(());
        }
        let keys: Vec<_> = wanted.iter().map(|p| (p.id, p.pid)).collect();
        let config = make_stream_config(self.output_size, self.fps, self.pixel_format, self.chroma_444);
        // Separate inboxes prevent a late callback from publishing the previous filter's frame.
        match Self::start_stream(self.target.window, &keys, Some((display, parent_crop)), &config) {
            Ok((stream, inbox)) => {
                self.inbox = inbox;
                self.stream = Some(stream);
                self.config = config;
                self.included = wanted;
                self.retry_at = None;
                tracing::debug!(count = keys.len(), "updated application window group");
            }
            Err(e) => {
                if !self.included.is_empty() {
                    self.reopen_stream()?;
                }
                tracing::warn!("unable to include application popup: {e:#}");
                self.retry_at = Some(Instant::now() + Duration::from_secs(1));
            }
        }
        Ok(())
    }

    fn sync_window_size(&mut self) -> Result<()> {
        if self.size_checked.elapsed() < RESIZE_CHECK {
            return Ok(());
        }
        self.size_checked = Instant::now();
        let Some(((phys_w, phys_h), crop)) = self.target.window.capture_geometry() else {
            return Ok(());
        };
        // A new stream gives the new geometry its own inbox, including during a move.
        if self.crop != crop {
            return self.reopen_stream();
        }
        let next_size = crate::host::encoder::target_size(phys_w, phys_h, self.max_short);
        if next_size == self.output_size {
            return Ok(());
        }
        tracing::debug!(
            wid = self.target.window.window_id,
            old_w = self.output_size.0,
            old_h = self.output_size.1,
            new_w = next_size.0,
            new_h = next_size.1,
            "updating SCStream window capture dimensions"
        );
        unsafe {
            self.config.setWidth(next_size.0 as usize);
            self.config.setHeight(next_size.1 as usize);
        }
        self.output_size = next_size;
        if let Some(stream) = &self.stream
            && let Err(e) = stream.update_sync(&self.config)
        {
            tracing::warn!(
                wid = self.target.window.window_id,
                "SCStream window resize update failed, reopening stream: {e:#}"
            );
            self.reopen_stream()?;
        }
        Ok(())
    }

    fn frame(&self, sb: &CMSampleBuffer) -> Result<Arc<Frame>> {
        let pb = unsafe { sb.image_buffer() }.ok_or_else(|| anyhow!("the frame has no image"))?;
        let fmt = CVPixelBufferGetPixelFormatType(&pb);
        if fmt != self.pixel_format
            && fmt != kCVPixelFormatType_420YpCbCr8BiPlanarFullRange
            && fmt != kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange
            && fmt != kCVPixelFormatType_32BGRA
        {
            bail!("unexpected pixel format from ScreenCaptureKit: 0x{fmt:08x}");
        }
        let gpu = GpuFrame::from_pixel_buffer(self.source, pb);
        let (w, h) = gpu.size();
        let mut frame = Frame::empty(w, h);
        if let Some(t) = macos::instant_from_host_time(unsafe { sb.presentation_time_stamp() }) {
            frame.captured = t;
        }
        frame.gpu = Some(gpu);
        Ok(Arc::new(frame))
    }
}

impl Capturer for WindowCapture {
    fn next(
        &mut self,
        timeout: Duration,
        _pool: &mut FramePool,
        _draw: bool,
    ) -> Result<CaptureUpdate> {
        let state = self.target.state();
        if state == ApplicationState::Minimized {
            let stopped = self
                .inbox
                .st
                .lock()
                .ok()
                .is_some_and(|mut st| st.stopped.take().is_some());
            if stopped {
                self.stream = None;
            }
            std::thread::sleep(timeout.min(Duration::from_millis(50)));
            return Ok(CaptureUpdate::default());
        }
        ensure!(
            matches!(state, ApplicationState::Active | ApplicationState::Inactive),
            "window is unavailable"
        );
        if self.stream.is_none() {
            self.reopen_stream()?;
        }
        self.sync_window_size()?;
        self.sync_popups()?;

        let sample = {
            let st = self.inbox.st.lock().unwrap();
            let (mut st, _) = self
                .inbox
                .cv
                .wait_timeout_while(st, timeout, |s| s.sample.is_none() && s.stopped.is_none())
                .unwrap();
            if let Some(e) = st.stopped.take() {
                drop(st);
                if self.target.state() == ApplicationState::Minimized {
                    self.stream = None;
                    return Ok(CaptureUpdate::default());
                }
                bail!("the system stopped the window capture ({e})");
            }
            st.sample.take()
        };

        if let Some(s) = sample {
            let bounds = if let Some((id, crop)) = self.crop {
                let display = CGDisplayBounds(id);
                let monitor = LogicalRect {
                    x: display.origin.x, y: display.origin.y,
                    w: display.size.width, h: display.size.height,
                };
                let Some(info) = cg_window_info(self.target.window.window_id) else {
                    return Ok(CaptureUpdate::default());
                };
                if info.pid != self.target.window.pid || !info.bounds.matches_crop(monitor, crop) {
                    return Ok(CaptureUpdate::default());
                }
                Some(info.bounds)
            } else {
                None
            };
            let frame = self.frame(&s.0).context("reading the window frame")?;
            if frame.width < 2 || frame.height < 2 {
                return Ok(CaptureUpdate::default());
            }
            if !self.included.is_empty() && (self.target.state() != ApplicationState::Active
                || self.target.popups.lock().unwrap().visible != self.included)
            {
                self.reopen_stream()?;
                return Ok(CaptureUpdate::default());
            }
            let mut presented = self.target.presented.lock().unwrap();
            presented.parent = bounds;
            presented.publish(Instant::now(), &self.included);
            drop(presented);
            self.target.mark_ready();
            return Ok(CaptureUpdate {
                frame: Some(frame),
                ..Default::default()
            });
        }
        Ok(CaptureUpdate::default())
    }

    fn set_fps(&mut self, fps: u8) {
        if fps != self.fps {
            self.fps = fps;
            unsafe { self.config.setMinimumFrameInterval(frame_interval(fps)) };
            if let Some(stream) = &self.stream {
                stream.update(&self.config);
            }
        }
    }

    fn self_paced(&self) -> bool {
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn revoked_menu_does_not_forward_a_late_click_to_the_chat() {
        let now = Instant::now();
        let mut frame = Presented::default();
        let rect = LogicalRect { x: 20., y: 40., w: 80., h: 110. };
        let menu = Popup { id: 16, pid: 101, bounds: rect };
        let pt = CGPoint::new(48., 80.);
        frame.publish(now, &[menu]);
        frame.publish(now, &[]);
        frame.publish(now + Duration::from_millis(50), &[]);
        assert!(frame.revoked_at(pt, now + Duration::from_millis(90)));
        assert!(!frame.revoked_at(pt, now + Duration::from_secs(1)));
        assert!(!frame.revoked_at(CGPoint::new(0., 0.), now));
    }

    #[test]
    fn ime_reused_after_hiding_is_eligible_but_an_existing_panel_is_not() {
        let now = Instant::now();
        let mut scope = PopupScope::default();
        let chat = win(10, 48482, 0, "WeChat", "", (0., 0., 900., 700.));
        let panel = win(12, 817, 100, "SCIM_Extension", "", (50., 550., 450., 42.));
        scope.existing.insert(panel.window_id);
        scope.arm(now, None);
        let windows = [panel.clone(), chat.clone()];
        let earlier = now - Duration::from_millis(5);
        assert!(!scope.prepare(earlier, std::slice::from_ref(&chat), true, true));
        assert!(scope.existing.contains(&panel.window_id));
        assert!(scope.prepare(now, &windows, true, true));
        assert!(!scope.accepts(now, &chat, &panel, true));
        assert!(scope.prepare(now, std::slice::from_ref(&chat), true, true));
        assert!(scope.accepts(now, &chat, &panel, true));
        assert!(!scope.prepare(now, &windows, true, false));
        assert!(scope.prepare(now, &windows, true, true));
        assert!(!scope.prepare(now, &windows, false, false));
        assert!(!scope.prepare(now, &windows, true, true));
    }

    #[test]
    fn dedicated_screen_keeps_the_entire_window_on_its_own_display() {
        let screen = LogicalRect { x: -1600., y: 100., w: 1600., h: 1000. };
        let window = LogicalRect { x: 231., y: 97., w: 1433., h: 859. };
        let placed = window.centered_on(screen).unwrap();
        assert!(placed.local_crop(screen).is_some());
        assert_eq!((placed.w, placed.h), (window.w, window.h));
        assert!(LogicalRect { w: 1800., ..window }.centered_on(screen).is_none());
    }

    #[test]
    fn wechat_inline_candidate_is_distinct_from_sibling_documents() {
        let now = Instant::now();
        let mut scope = PopupScope::default();
        let parent = win(33268, 48482, 0, "WeChat", "", (231., 97., 1433., 859.));
        let panel = win(36617, 48482, 20, "WeChat", "", (728., 752., 397., 28.));
        assert!(!scope.accepts(now, &parent, &panel, false));
        scope.arm(now, None);
        assert!(scope.accepts(now, &parent, &panel, false));
        for other in [
            CgWindowInfo { layer: 0, ..panel.clone() },
            CgWindowInfo { name: "Other".into(), ..panel.clone() },
            CgWindowInfo { pid: 17, ..panel.clone() },
            CgWindowInfo { bounds: parent.bounds, ..panel.clone() },
        ] {
            assert!(!scope.accepts(now, &parent, &other, false));
        }
        scope.existing.insert(panel.window_id);
        assert!(!scope.accepts(now, &parent, &panel, false));
    }

    #[test]
    fn popup_selection_requires_recent_matching_input_and_focus() {
        let now = Instant::now();
        let base = win(10, 48482, 0, "WeChat", "Chat", (0., 0., 900., 700.));
        let menu = win(11, 48482, 101, "WeChat", "", (160., 148., 200., 320.));
        let candidate = win(12, 817, 100, "SCIM_Extension", "", (50., 550., 450., 42.));
        let mut scope = PopupScope::default();
        scope.arm(now, Some(CGPoint::new(155., 150.)));
        assert!(scope.accepts(now, &base, &menu, false));
        assert!(!scope.accepts(now, &base, &candidate, true));
        assert!(!scope.accepts(now, &base, &CgWindowInfo { pid: 9000, ..menu.clone() }, false));
        assert!(!scope.accepts(now, &base, &CgWindowInfo { layer: 0, name: "Document".into(), ..menu.clone() }, false));
        scope.arm(now, None);
        assert!(!scope.accepts(now, &base, &candidate, false));
        assert!(scope.accepts(now, &base, &candidate, true));
        assert!(!scope.accepts(now + Duration::from_secs(60), &base, &candidate, true));
        scope.clear();
        assert!(!scope.accepts(now, &base, &candidate, true));
    }

    #[test]
    fn child_capture_is_display_local_and_never_clips_straddling_windows() {
        let monitor = LogicalRect { x: -1440., y: 50., w: 1440., h: 900. };
        let window = LogicalRect { x: -1400., y: 110., w: 800., h: 600. };
        let crop = window.local_crop(monitor).unwrap();
        assert_eq!((crop.origin.x, crop.origin.y), (40., 60.));
        assert_eq!((crop.size.width, crop.size.height), (800., 600.));
        assert!(window.matches_crop(monitor, crop));
        assert!(!LogicalRect { x: -1390., ..window }.matches_crop(monitor, crop));
        assert!(LogicalRect { x: -790., ..window }.local_crop(monitor).is_none());
        assert!(LogicalRect { y: 40., ..window }.local_crop(monitor).is_none());
    }

    fn win(
        wid: u32,
        pid: u32,
        layer: i64,
        owner: &str,
        name: &str,
        (x, y, w, h): (f64, f64, f64, f64),
    ) -> CgWindowInfo {
        CgWindowInfo {
            window_id: wid,
            pid,
            layer,
            owner: owner.into(),
            name: name.into(),
            bounds: LogicalRect { x, y, w, h },
            alpha: 1.0,
            on_screen: true,
        }
    }

    #[test]
    fn title_formatting_handles_owner_prefix_and_empty_titles() {
        assert_eq!(
            format_window_title("Safari", "Apple").as_deref(),
            Some("Safari — Apple")
        );
        assert_eq!(
            format_window_title("Safari", "Safari — Apple").as_deref(),
            Some("Safari — Apple")
        );
        assert_eq!(
            format_window_title("Safari", "Safari").as_deref(),
            Some("Safari")
        );
        assert_eq!(
            format_window_title("Terminal", "").as_deref(),
            Some("Terminal")
        );
        assert_eq!(
            format_window_title("Terminal", "   ").as_deref(),
            Some("Terminal")
        );
        assert_eq!(
            format_window_title("Mail", "Mailbox").as_deref(),
            Some("Mail — Mailbox")
        );
        assert_eq!(
            format_window_title("", "Untitled").as_deref(),
            Some("Untitled")
        );
        assert_eq!(format_window_title("   ", ""), None);
    }

    #[test]
    fn retina_even_physical_dimensions_and_display_scale_selection() {
        assert_eq!(even_physical_size(800.0, 600.0, 2.0), Some((1600, 1200)));
        assert_eq!(even_physical_size(801.0, 603.0, 1.0), Some((800, 602)));
        assert_eq!(even_physical_size(801.0, 603.0, 2.0), Some((1602, 1206)));
        assert_eq!(even_physical_size(1.0, 1.0, 1.0), Some((2, 2)));
        assert_eq!(even_physical_size(0.0, 600.0, 2.0), None);
        assert_eq!(even_physical_size(-10.0, 600.0, 2.0), None);
        assert_eq!(even_physical_size(f64::NAN, 600.0, 2.0), None);

        let displays = vec![
            DisplayRect {
                bounds: LogicalRect {
                    x: -1920.0,
                    y: 0.0,
                    w: 1920.0,
                    h: 1080.0,
                },
                scale: 1.0,
                primary: false,
            },
            DisplayRect {
                bounds: LogicalRect {
                    x: 0.0,
                    y: 0.0,
                    w: 1512.0,
                    h: 982.0,
                },
                scale: 2.0,
                primary: true,
            },
        ];
        // Predominantly on the negative-origin 1x external monitor
        assert_eq!(
            scale_for_rect(
                LogicalRect {
                    x: -1000.0,
                    y: 100.0,
                    w: 900.0,
                    h: 600.0
                },
                &displays
            ),
            1.0
        );
        // Straddling boundary, mostly on 2x Retina main display
        assert_eq!(
            scale_for_rect(
                LogicalRect {
                    x: -100.0,
                    y: 100.0,
                    w: 800.0,
                    h: 600.0
                },
                &displays
            ),
            2.0
        );
    }

    #[test]
    fn z_order_hit_test_blocks_overlap_and_allows_child_sheets_and_negative_displays() {
        let self_pid = 9999;
        let target_wid = 100;
        let target_pid = 200;

        // Window on a negative-origin left secondary display (-1512, 50, 800x600)
        let target = win(
            target_wid,
            target_pid,
            0,
            "Safari",
            "Docs",
            (-1512.0, 50.0, 800.0, 600.0),
        );
        // Overlapping foreign window covering the right half of target
        let foreign = win(
            101,
            300,
            0,
            "Terminal",
            "zsh",
            (-1112.0, 50.0, 600.0, 600.0),
        );
        // Airhand's own overlay above everything (must be ignored)
        let airhand_overlay = win(
            102,
            self_pid,
            1000,
            "Airhand",
            "Overlay",
            (-1512.0, 0.0, 3000.0, 1200.0),
        );
        // Non-interactive WindowServer cursor layer above everything (must be ignored)
        let cursor_layer = win(
            103,
            88,
            2000,
            "WindowServer",
            "",
            (-1512.0, 0.0, 3000.0, 1200.0),
        );

        let stack = vec![cursor_layer, airhand_overlay, foreign, target.clone()];

        // Left half (-1400, 300) is unoccluded -> allowed
        let left_pt = map_normalized_point(target.bounds, 0.1, 0.5).unwrap();
        assert!(left_pt.x < -1112.0);
        assert!(z_order_hit_test(
            &stack,
            target_wid,
            target_pid,
            self_pid,
            left_pt
        ));

        // Right half (-900, 300) is covered by Terminal -> blocked
        let right_pt = map_normalized_point(target.bounds, 0.8, 0.5).unwrap();
        assert!(right_pt.x > -1112.0);
        assert!(!z_order_hit_test(
            &stack,
            target_wid,
            target_pid,
            self_pid,
            right_pt
        ));

        // Same-PID child popover / sheet (layer > 0) right above target -> allowed
        let popover = win(
            104,
            target_pid,
            8,
            "Safari",
            "Save Sheet",
            (-1450.0, 100.0, 300.0, 200.0),
        );
        let stack_with_sheet = vec![popover, target.clone()];
        let sheet_pt = CGPoint::new(-1350.0, 180.0);
        assert!(z_order_hit_test(
            &stack_with_sheet,
            target_wid,
            target_pid,
            self_pid,
            sheet_pt
        ));

        // Tiny helper window and IME / system overlays covering target must NOT block hit test
        let tiny_helper = win(
            106,
            400,
            0,
            "HelperApp",
            "1x1",
            (-1450.0, 150.0, 20.0, 20.0),
        );
        let ime_overlay = win(
            107,
            401,
            20,
            "SCIM",
            "Candidate",
            (-1500.0, 50.0, 400.0, 300.0),
        );
        let cursor_ui = win(
            108,
            402,
            0,
            "CursorUIViewService",
            "",
            (-1512.0, 0.0, 1512.0, 982.0),
        );
        let stack_with_overlays = vec![tiny_helper, ime_overlay, cursor_ui, target.clone()];
        assert!(z_order_hit_test(
            &stack_with_overlays,
            target_wid,
            target_pid,
            self_pid,
            sheet_pt
        ));

        // Same-PID independent named sibling window covering target -> blocked!
        let sibling = win(
            105,
            target_pid,
            0,
            "Safari",
            "Other Tab Window",
            (-1500.0, 50.0, 800.0, 600.0),
        );
        let stack_with_sibling = vec![sibling, target];
        assert!(!z_order_hit_test(
            &stack_with_sibling,
            target_wid,
            target_pid,
            self_pid,
            sheet_pt
        ));
    }

    #[test]
    fn active_state_classification_distinguishes_front_sibling_and_foreign() {
        let self_pid = 9999;
        let target = win(10, 200, 0, "Safari", "Main", (0.0, 0.0, 800.0, 600.0));
        let sibling = win(11, 200, 0, "Safari", "Other", (50.0, 50.0, 800.0, 600.0));
        let sheet = win(12, 200, 0, "Safari", "", (100.0, 100.0, 300.0, 200.0));
        let foreign = win(20, 300, 0, "Terminal", "zsh", (0.0, 0.0, 800.0, 600.0));
        let dock = win(30, 50, 0, "Dock", "", (0.0, 900.0, 1512.0, 80.0));
        let own = win(40, self_pid, 0, "Airhand", "Airhand", (0.0, 0.0, 400.0, 300.0));

        // Target is topmost standard window (ignoring own & Dock) -> Active
        assert_eq!(
            classify_active_state(
                &[own.clone(), dock.clone(), target.clone(), foreign.clone()],
                10,
                200,
                target.bounds,
                self_pid,
                Some(200),
                false,
            ),
            ApplicationState::Active
        );
        // Foreign window on top -> Inactive
        assert_eq!(
            classify_active_state(
                &[foreign.clone(), target.clone()],
                10,
                200,
                target.bounds,
                self_pid,
                Some(300),
                false,
            ),
            ApplicationState::Inactive
        );
        // Same-PID unnamed sheet above target while app is frontmost -> Active
        assert_eq!(
            classify_active_state(
                &[sheet, target.clone()],
                10,
                200,
                target.bounds,
                self_pid,
                Some(200),
                false,
            ),
            ApplicationState::Active
        );
        // Same-PID named overlapping sibling window above target (AX did not confirm target active) -> Inactive
        assert_eq!(
            classify_active_state(
                &[sibling, target],
                10,
                200,
                LogicalRect {
                    x: 0.0,
                    y: 0.0,
                    w: 800.0,
                    h: 600.0,
                },
                self_pid,
                Some(200),
                false,
            ),
            ApplicationState::Inactive
        );
    }

    #[test]
    fn active_state_ignores_helpers_ime_multidisplay_and_wechat_subwindows() {
        let self_pid = 9999;
        let wechat_main = win(
            500,
            2000,
            0,
            "WeChat",
            "朋友圈",
            (100.0, 60.0, 1396.0, 837.0),
        );

        // 1. Tiny 1x1 helper + IME/system overlays + non-normal layer above WeChat -> Active
        let tiny_helper = win(501, 3001, 0, "SomeDaemon", "Helper", (200.0, 200.0, 1.0, 1.0));
        let scim_ime = win(502, 3002, 0, "SCIM", "Candidate", (300.0, 300.0, 240.0, 80.0));
        let text_input = win(
            503,
            3003,
            0,
            "TextInputMenuAgent",
            "",
            (0.0, 0.0, 1512.0, 982.0),
        );
        let cursor_ui = win(
            504,
            3004,
            0,
            "CursorUIViewService",
            "Cursor",
            (100.0, 60.0, 400.0, 400.0),
        );
        let wallpaper = win(
            505,
            3005,
            0,
            "Wallpaper",
            "Wallpaper",
            (0.0, 0.0, 1512.0, 982.0),
        );
        let window_mgr = win(
            506,
            3006,
            0,
            "WindowManager",
            "Stage",
            (0.0, 0.0, 1512.0, 982.0),
        );
        let sck_overlay = win(
            507,
            3007,
            0,
            "ScreenCaptureKit",
            "Badge",
            (0.0, 0.0, 300.0, 80.0),
        );
        let win_server_space = win(
            508,
            3008,
            0,
            "Window Server",
            "Overlay",
            (0.0, 0.0, 1512.0, 982.0),
        );
        let floating_layer = win(509, 3009, 3, "PictureInPicture", "PiP", (150.0, 100.0, 320.0, 180.0));

        assert_eq!(
            classify_active_state(
                &[
                    tiny_helper,
                    scim_ime,
                    text_input,
                    cursor_ui,
                    wallpaper,
                    window_mgr,
                    sck_overlay,
                    win_server_space,
                    floating_layer,
                    wechat_main.clone(),
                ],
                500,
                2000,
                wechat_main.bounds,
                self_pid,
                Some(2000),
                false,
            ),
            ApplicationState::Active
        );

        // 2. Another app's window on a second display (no overlap) while WeChat is frontmost -> Active
        let other_display_foreign = win(
            510,
            4000,
            0,
            "Terminal",
            "zsh",
            (-1920.0, 0.0, 1200.0, 800.0),
        );
        assert_eq!(
            classify_active_state(
                &[other_display_foreign.clone(), wechat_main.clone()],
                500,
                2000,
                wechat_main.bounds,
                self_pid,
                Some(2000),
                false,
            ),
            ApplicationState::Active
        );
        // Same second-display foreign window when Terminal (4000) IS frontmost -> Inactive!
        assert_eq!(
            classify_active_state(
                &[other_display_foreign, wechat_main.clone()],
                500,
                2000,
                wechat_main.bounds,
                self_pid,
                Some(4000),
                false,
            ),
            ApplicationState::Inactive
        );

        // 3. Same-PID WeChat auxiliary strip / non-overlapping companion window above main (pure CG fallback) -> Active
        let wechat_strip = win(
            511,
            2000,
            0,
            "WeChat",
            "MiniToolbar",
            (200.0, 100.0, 120.0, 60.0),
        );
        let wechat_other_screen = win(
            512,
            2000,
            0,
            "WeChat",
            "Chat",
            (1600.0, 100.0, 800.0, 600.0),
        );
        assert_eq!(
            classify_active_state(
                &[wechat_strip, wechat_other_screen, wechat_main.clone()],
                500,
                2000,
                wechat_main.bounds,
                self_pid,
                Some(2000),
                false,
            ),
            ApplicationState::Active
        );

        // 4. Same-PID named overlapping auxiliary subwindow above WeChat main:
        //    - when AX confirms target IS AXMain/AXFocused -> Active
        //    - when AX does NOT confirm -> Inactive (real overlapping dialog/sibling)
        let wechat_named_sub = win(
            513,
            2000,
            0,
            "WeChat",
            "Settings",
            (300.0, 200.0, 480.0, 360.0),
        );
        assert_eq!(
            classify_active_state(
                &[wechat_named_sub.clone(), wechat_main.clone()],
                500,
                2000,
                wechat_main.bounds,
                self_pid,
                Some(2000),
                true,
            ),
            ApplicationState::Active
        );
        assert_eq!(
            classify_active_state(
                &[wechat_named_sub, wechat_main.clone()],
                500,
                2000,
                wechat_main.bounds,
                self_pid,
                Some(2000),
                false,
            ),
            ApplicationState::Inactive
        );

        // 5. Even if AX confirms target active, an overlapping OTHER-PID normal window still marks Inactive!
        let overlapping_foreign = win(
            514,
            4001,
            0,
            "Finder",
            "Copy Progress",
            (300.0, 200.0, 420.0, 240.0),
        );
        assert_eq!(
            classify_active_state(
                &[overlapping_foreign, wechat_main.clone()],
                500,
                2000,
                wechat_main.bounds,
                self_pid,
                Some(2000),
                true,
            ),
            ApplicationState::Inactive
        );
    }

    #[test]
    fn listable_window_filters_system_processes_self_and_tiny_helpers() {
        let self_pid = 9999;
        assert!(is_listable_window(
            &win(1, 200, 0, "Safari", "Docs", (0.0, 0.0, 800.0, 600.0)),
            self_pid
        ));
        assert!(!is_listable_window(
            &win(2, self_pid, 0, "Airhand", "Main", (0.0, 0.0, 800.0, 600.0)),
            self_pid
        ));
        assert!(!is_listable_window(
            &win(3, 50, 0, "Dock", "", (0.0, 0.0, 800.0, 600.0)),
            self_pid
        ));
        assert!(!is_listable_window(
            &win(4, 51, 0, "Control Center", "", (0.0, 0.0, 800.0, 600.0)),
            self_pid
        ));
        assert!(!is_listable_window(
            &win(5, 200, 3, "Safari", "Popup", (0.0, 0.0, 800.0, 600.0)),
            self_pid
        ));
        assert!(!is_listable_window(
            &win(6, 200, 0, "Safari", "Tiny", (0.0, 0.0, 40.0, 40.0)),
            self_pid
        ));
    }

    #[test]
    fn cg_to_cocoa_point_converts_primary_and_multidisplay_coordinates() {
        let h_main = 956.0;
        // Primary display top-left (0, 0) -> Cocoa (0, 956)
        assert_eq!(
            cg_to_cocoa_point(CGPoint::new(0.0, 0.0), h_main),
            Some(CGPoint::new(0.0, 956.0))
        );
        // Primary display interior (735, 500) -> Cocoa (735, 456)
        assert_eq!(
            cg_to_cocoa_point(CGPoint::new(735.0, 500.0), h_main),
            Some(CGPoint::new(735.0, 456.0))
        );
        // Primary display bottom-right (1470, 956) -> Cocoa (1470, 0)
        assert_eq!(
            cg_to_cocoa_point(CGPoint::new(1470.0, 956.0), h_main),
            Some(CGPoint::new(1470.0, 0.0))
        );
        // Secondary display ABOVE primary (CG y = -400) -> Cocoa y = 1356 (> h_main)
        assert_eq!(
            cg_to_cocoa_point(CGPoint::new(300.0, -400.0), h_main),
            Some(CGPoint::new(300.0, 1356.0))
        );
        // Secondary display BELOW primary (CG y = 1200) -> Cocoa y = -244 (< 0)
        assert_eq!(
            cg_to_cocoa_point(CGPoint::new(300.0, 1200.0), h_main),
            Some(CGPoint::new(300.0, -244.0))
        );
        // Secondary display LEFT of primary (negative X, negative/positive Y)
        assert_eq!(
            cg_to_cocoa_point(CGPoint::new(-1200.0, 100.0), h_main),
            Some(CGPoint::new(-1200.0, 856.0))
        );
        // Invalid inputs rejected cleanly
        assert_eq!(cg_to_cocoa_point(CGPoint::new(f64::NAN, 10.0), h_main), None);
        assert_eq!(cg_to_cocoa_point(CGPoint::new(10.0, 10.0), 0.0), None);
        assert_eq!(cg_to_cocoa_point(CGPoint::new(10.0, 10.0), -100.0), None);
    }

    #[test]
    fn appkit_hit_test_sees_through_fullscreen_overlays_and_blocks_foreign_interactive_windows() {
        let self_pid = 49840;
        let feishu_pid = 5369;
        let feishu_wid = 47655;

        let ibar = win(88953, 18413, 101, "iBar", "", (0.0, -1.0, 1470.0, 34.0));
        let corplink_watermark = win(
            88961,
            19318,
            25,
            "飞连助手",
            "",
            (0.0, 0.0, 1470.0, 956.0),
        );
        let menubar = win(
            88877,
            168,
            24,
            "Window Server",
            "Menubar",
            (0.0, 0.0, 1470.0, 33.0),
        );
        let feishu_watermark = win(
            47660,
            feishu_pid,
            0,
            "飞书",
            "",
            (0.0, 33.0, 1470.0, 923.0),
        );
        let feishu_main = win(
            feishu_wid,
            feishu_pid,
            0,
            "飞书",
            "无界动力",
            (0.0, 33.0, 1470.0, 923.0),
        );
        let terminal = win(
            90001,
            7777,
            0,
            "Terminal",
            "zsh",
            (500.0, 200.0, 600.0, 400.0),
        );
        let feishu_popover = win(
            47690,
            feishu_pid,
            8,
            "飞书",
            "Menu",
            (100.0, 100.0, 220.0, 180.0),
        );
        let feishu_sibling = win(
            47699,
            feishu_pid,
            0,
            "飞书",
            "飞书文档",
            (200.0, 100.0, 900.0, 700.0),
        );
        let airhand_overlay = win(
            91001,
            self_pid,
            25,
            "Airhand",
            "",
            (0.0, 0.0, 1470.0, 956.0),
        );
        let airhand_console = win(
            91002,
            self_pid,
            0,
            "Airhand",
            "Airhand",
            (100.0, 100.0, 800.0, 600.0),
        );

        let stack = vec![
            ibar,
            corplink_watermark,
            menubar,
            airhand_overlay,
            airhand_console,
            terminal,
            feishu_popover,
            feishu_sibling,
            feishu_watermark,
            feishu_main.clone(),
        ];
        let pt = CGPoint::new(735.0, 500.0);

        // 1. Bounds-only z_order_hit_test would fail due to 飞连助手 layer=25 fullscreen watermark,
        //    but AppKit hit-test resolves directly to feishu_wid -> ALLOWED!
        assert!(!z_order_hit_test(
            &stack,
            feishu_wid,
            feishu_pid,
            self_pid,
            pt
        ));
        assert!(resolve_hit_test(
            &stack,
            feishu_wid,
            feishu_pid,
            feishu_main.bounds,
            self_pid,
            pt,
            |_| feishu_wid as isize,
        ));

        // 2. Foreign interactive window (Terminal / Menubar / Spotlight) receives click -> BLOCKED!
        assert!(!resolve_hit_test(
            &stack,
            feishu_wid,
            feishu_pid,
            feishu_main.bounds,
            self_pid,
            pt,
            |_| 90001,
        ));
        assert!(!resolve_hit_test(
            &stack,
            feishu_wid,
            feishu_pid,
            feishu_main.bounds,
            self_pid,
            pt,
            |_| 88877,
        ));

        // 3. Same-PID child popover (layer > 0) within target_bounds -> ALLOWED!
        assert!(resolve_hit_test(
            &stack,
            feishu_wid,
            feishu_pid,
            feishu_main.bounds,
            self_pid,
            CGPoint::new(150.0, 150.0),
            |_| 47690,
        ));

        // 4. Same-PID independent titled sibling document window covering target -> BLOCKED!
        assert!(!resolve_hit_test(
            &stack,
            feishu_wid,
            feishu_pid,
            feishu_main.bounds,
            self_pid,
            pt,
            |_| 47699,
        ));

        // 5. Airhand non-interactive overlay stepped past via belowWindowWithWindowNumber -> ALLOWED!
        let mut seen_below = Vec::new();
        assert!(resolve_hit_test(
            &stack,
            feishu_wid,
            feishu_pid,
            feishu_main.bounds,
            self_pid,
            pt,
            |below| {
                seen_below.push(below);
                if below == 0 { 91001 } else { feishu_wid as isize }
            },
        ));
        assert_eq!(seen_below, vec![0, 91001]);

        // 6. Airhand normal interactive console window covering target -> NOT stepped past, BLOCKED!
        assert!(!resolve_hit_test(
            &stack,
            feishu_wid,
            feishu_pid,
            feishu_main.bounds,
            self_pid,
            pt,
            |_| 91002,
        ));

        // 7. First AppKit query <= 0 falls back cleanly to z_order_hit_test
        let clean_stack = vec![feishu_main.clone()];
        assert!(resolve_hit_test(
            &clean_stack,
            feishu_wid,
            feishu_pid,
            feishu_main.bounds,
            self_pid,
            pt,
            |_| 0,
        ));
    }

    #[test]
    fn untitled_overlay_filter_removes_click_through_watermarks_and_keeps_legitimate_windows() {
        let self_pid = 49840;
        let feishu_pid = 5369;
        let feishu_watermark = win(47660, feishu_pid, 0, "飞书", "", (0.0, 33.0, 1470.0, 923.0));
        let feishu_main = win(
            47655,
            feishu_pid,
            0,
            "飞书",
            "无界动力",
            (0.0, 33.0, 1470.0, 923.0),
        );
        let electron_untitled = win(
            60001,
            8888,
            0,
            "UtilityApp",
            "",
            (100.0, 100.0, 640.0, 480.0),
        );
        let on_screen = vec![
            feishu_watermark,
            feishu_main,
            electron_untitled,
        ];
        let titles = ["", "无界动力", ""];

        // 1. Live AppKit sees through 47660 to 47655 (behind it) -> filtered out!
        assert!(is_non_interactive_untitled_overlay(
            &on_screen,
            &titles,
            0,
            self_pid,
            Some((47655, 47655)),
            |_| None,
        ));
        // Even if Screen Recording wasn't granted (so 47655 also has empty title), AppKit hit-through STILL filters 47660!
        let empty_titles = ["", "", ""];
        assert!(is_non_interactive_untitled_overlay(
            &on_screen,
            &empty_titles,
            0,
            self_pid,
            Some((47655, 47655)),
            |_| None,
        ));
        // And 47655 itself wins hit-test -> KEPT!
        assert!(!is_non_interactive_untitled_overlay(
            &on_screen,
            &empty_titles,
            1,
            self_pid,
            Some((47655, 47655)),
            |_| None,
        ));

        // 2. Structural fallback when AppKit returns 0: untitled overlay above titled same-PID sibling with matching bounds -> filtered out (unless AXStandardWindow)!
        assert!(is_non_interactive_untitled_overlay(
            &on_screen,
            &titles,
            0,
            self_pid,
            Some((0, 0)),
            |_| Some(false),
        ));
        assert!(!is_non_interactive_untitled_overlay(
            &on_screen,
            &titles,
            0,
            self_pid,
            Some((0, 0)),
            |_| Some(true),
        ));

        // 3. Legitimate single-window untitled utility app: wins hit-test OR no matching titled sibling -> KEPT!
        assert!(!is_non_interactive_untitled_overlay(
            &on_screen,
            &titles,
            2,
            self_pid,
            Some((60001, 60001)),
            |_| None,
        ));
        assert!(!is_non_interactive_untitled_overlay(
            &on_screen,
            &titles,
            2,
            self_pid,
            None,
            |_| None,
        ));

        // 4. Untitled window occluded from ABOVE by another window (index 0 hits above index 2) is NOT falsely filtered!
        assert!(!is_non_interactive_untitled_overlay(
            &on_screen,
            &titles,
            2,
            self_pid,
            Some((47655, 47655)),
            |_| None,
        ));
    }

    #[test]
    fn macos_host_support_and_window_listing_smoke() {
        assert!(supported(), "macOS 12.3+ must report supported()");
        let windows = list();
        assert!(windows.len() <= MAX_WINDOWS);
        for (w, info) in &windows {
            assert_ne!(w.pid, std::process::id());
            assert!(!info.title.trim().is_empty());
            assert!(info.width >= 2 && info.width.is_multiple_of(2));
            assert!(info.height >= 2 && info.height.is_multiple_of(2));
        }
    }
}
