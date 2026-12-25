//! macOS 远程应用多窗口独立流采集与原位零膨胀浮层合成（Scheme A，ScreenCaptureKit `SCContentFilter::initWithDisplay_includingWindows`）。
//!
//! * `root` 主窗（`stream 0`）与最多 3 个会话期活跃 `layer == 0` 独立子窗口（`streams 1..3`，`>= 200×140 pt` 且带标题或 AX 关闭按钮/标题，
//!   如微信/QQ `图片查看器`/`预览`/历史记录/设置窗）各自拥有独立的 `Target` 与视频流，`root` 的 `capture_rect` 与宽高比恒定不变、零黑边；
//! * 瞬态浮层（`layer > 0` 表情面板/菜单、无标题无关闭按钮的 `layer == 0` 瞬态弹层如 QQ `480×420` 表情面板与 `< 200×140` GIF 悬停预览，
//!   以及前台系统输入法 IME 候选条）按归属叠加在所属 `layer == 0` 窗口内，越界可移动浮层通过 AX `kAXPositionAttribute` 推回父窗内部，
//!   `capture_rect` 严格钳位至该 `layer == 0` 窗口边界（0px 膨胀）；
//! * 坐标命中测试基于已呈现帧（`Presented`）在 `capture_rect` 内按前到后 Z 序定位目标窗口，
//!   并通过公开 AppKit `NSWindow::windowNumberAtPoint_belowWindowWithWindowNumber` 穿透透明水印、拦截外进程真实遮挡。

use std::collections::{HashMap, HashSet};
use std::ffi::c_void;
use std::ptr::NonNull;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Condvar, LazyLock, Mutex};
use std::time::{Duration, Instant};

use airhand_proto::session::{AppWindow, ApplicationState};
use anyhow::{Context, Result, anyhow, bail, ensure};
use objc2::rc::{Retained, autoreleasepool};
use objc2_app_kit::{NSApplicationActivationOptions, NSRunningApplication, NSWindow, NSWorkspace};
use objc2_core_foundation::{
    CFArray, CFDictionary, CFNumber, CFRetained, CFString, CGPoint, CGRect,
};
use objc2_core_graphics::{
    CGColor, kCGColorSpaceSRGB, kCGDisplayStreamYCbCrMatrix_ITU_R_709_2,
};
use objc2_core_media::{CMSampleBuffer, CMTime};
use objc2_core_video::{
    CVPixelBufferGetPixelFormatType, kCVPixelFormatType_32BGRA,
    kCVPixelFormatType_420YpCbCr8BiPlanarFullRange, kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange,
};
use objc2_screen_capture_kit::{
    SCCaptureResolutionType, SCFrameStatus, SCStreamConfiguration, SCStreamOutputType,
};

use super::sck::{CursorReader, GpuFrame};
use super::{CaptureUpdate, Capturer, CursorVisibility, Frame, FramePool};
use crate::host::desktop;
use crate::host::macos;
use crate::host::sck::{self, Sample};

#[path = "app_display.rs"]
mod app_display;
#[path = "window_macos/ax_focus.rs"]
mod ax_focus;
#[path = "window_macos/cache.rs"]
mod cache;
#[path = "window_macos/child_scope.rs"]
mod child_scope;
#[path = "window_macos/geometry.rs"]
mod geometry;
#[path = "window_macos/hit_test.rs"]
mod hit_test;
#[path = "window_macos/popup_scope.rs"]
mod popup_scope;

pub(in crate::host) use app_display::AppDisplay;
pub(crate) use geometry::LogicalRect;

use ax_focus::*;
use cache::*;
use child_scope::*;
use geometry::*;
use hit_test::*;
use popup_scope::*;

/// 最多返回 96 个窗口（与 Windows 保持一致，控制帧大小可控）
const MAX_WINDOWS: usize = 96;
/// 采集缓冲队列深度（与全屏 SCK 一致）
const QUEUE_DEPTH: isize = 7;
/// 窗口连续拖拽/缩放期间更新 `SCStreamConfiguration` 几何裁剪的节流间隔（成员增删则 0ms 立即更新）
const GEOMETRY_SYNC_INTERVAL: Duration = Duration::from_millis(60);
/// 远程应用活跃态轮询系统光标形状的间隔
const CURSOR_POLL: Duration = Duration::from_millis(50);

const K_CG_WINDOW_LIST_OPTION_ON_SCREEN_ONLY: u32 = 1 << 0;
const K_CG_WINDOW_LIST_OPTION_INCLUDING_WINDOW: u32 = 1 << 3;
const K_CG_WINDOW_LIST_EXCLUDE_DESKTOP_ELEMENTS: u32 = 1 << 4;

struct StaticCgColor(CFRetained<CGColor>);
unsafe impl Send for StaticCgColor {}
unsafe impl Sync for StaticCgColor {}

/// Kept alive permanently in static storage because `SCStreamConfiguration::setBackgroundColor`
/// is an unretained property in ScreenCaptureKit.
static COMPOSITE_BG_COLOR: LazyLock<StaticCgColor> =
    LazyLock::new(|| StaticCgColor(CGColor::new_generic_rgb(0.08, 0.08, 0.09, 1.0)));

#[link(name = "CoreGraphics", kind = "framework")]
unsafe extern "C" {
    fn CGWindowListCopyWindowInfo(option: u32, relative_to_window: u32) -> *const CFArray;
}

#[link(name = "CoreFoundation", kind = "framework")]
unsafe extern "C" {
    fn CFBooleanGetTypeID() -> usize;
    fn CFBooleanGetValue(boolean: *const c_void) -> u8;
    fn CFStringGetTypeID() -> usize;
    fn CFNumberGetTypeID() -> usize;
    fn CFDictionaryGetTypeID() -> usize;
}

/// macOS 12.3+ 才具备 ScreenCaptureKit 窗口采集能力。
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

    pub(crate) fn id(self) -> u32 {
        self.window_id
    }

    #[cfg(test)]
    pub(crate) fn pid(self) -> u32 {
        self.pid
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct ResolvedPoint {
    pub(crate) point: CGPoint,
    pub(crate) capture_rect: LogicalRect,
    pub(crate) window: Window,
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

/// 台前调度（Stage Manager）侧栏缩略图未能从 SCK / AX 恢复展开前尺寸时的舒适初始回退逻辑尺寸
const STAGE_MANAGER_FALLBACK_WIDTH: f64 = 1120.0;
const STAGE_MANAGER_FALLBACK_HEIGHT: f64 = 740.0;
const STAGE_MANAGER_RECOVERED_MIN_WIDTH: f64 = 240.0;
const STAGE_MANAGER_RECOVERED_MIN_HEIGHT: f64 = 160.0;
/// `ax_is_standard_independent_window` 返回 `None`（如未授权或瞬时超时）时的重试冷却间隔
const AX_INDEPENDENT_RETRY_TTL: Duration = Duration::from_millis(500);

fn is_near_display_side_strip(bounds: LogicalRect, displays: &[DisplayRect]) -> bool {
    if displays.is_empty() {
        return bounds.x <= 32.0;
    }
    displays.iter().any(|d| {
        let near_left =
            bounds.x <= d.bounds.x + 32.0 && bounds.x + bounds.w >= d.bounds.x - 32.0;
        let near_right = bounds.x + bounds.w >= d.bounds.x + d.bounds.w - 32.0
            && bounds.x <= d.bounds.x + d.bounds.w + 32.0;
        near_left || near_right
    })
}

fn recover_stage_manager_logical_size(
    w: &CgWindowInfo,
    sck_match: Option<&sck::ShareableWindow>,
    mut ax_bounds: impl FnMut(&CgWindowInfo) -> Option<LogicalRect>,
) -> (f64, f64) {
    if w.bounds.w >= STAGE_MANAGER_RECOVERED_MIN_WIDTH
        && w.bounds.h >= STAGE_MANAGER_RECOVERED_MIN_HEIGHT
    {
        return (w.bounds.w, w.bounds.h);
    }
    if let Some(sw) = sck_match
        && sw.frame.size.width >= STAGE_MANAGER_RECOVERED_MIN_WIDTH
        && sw.frame.size.height >= STAGE_MANAGER_RECOVERED_MIN_HEIGHT
    {
        return (sw.frame.size.width, sw.frame.size.height);
    }
    if let Some(ax_r) = ax_bounds(w)
        && ax_r.w >= STAGE_MANAGER_RECOVERED_MIN_WIDTH
        && ax_r.h >= STAGE_MANAGER_RECOVERED_MIN_HEIGHT
    {
        return (ax_r.w, ax_r.h);
    }
    (STAGE_MANAGER_FALLBACK_WIDTH, STAGE_MANAGER_FALLBACK_HEIGHT)
}

#[allow(clippy::too_many_arguments)]
fn collect_listable_windows(
    on_screen: &[CgWindowInfo],
    sck_windows: &[sck::ShareableWindow],
    displays: &[DisplayRect],
    self_pid: u32,
    probe_results: &HashMap<usize, (isize, isize)>,
    mut cg_lookup: impl FnMut(u32) -> Option<CgWindowInfo>,
    mut ax_is_standard: impl FnMut(&CgWindowInfo) -> Option<bool>,
    mut ax_is_listable_standard: impl FnMut(&CgWindowInfo) -> Option<bool>,
    mut ax_bounds: impl FnMut(&CgWindowInfo) -> Option<LogicalRect>,
) -> Vec<(Window, AppWindow)> {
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

    let mut seen = HashSet::new();
    let mut rejected = HashSet::new();
    let mut out = Vec::new();

    for (idx, w) in on_screen.iter().enumerate() {
        if out.len() >= MAX_WINDOWS {
            break;
        }
        if w.window_id == 0
            || w.pid == 0
            || w.pid == self_pid
            || w.layer != 0
            || w.alpha <= 0.0
            || is_excluded_owner(&w.owner)
        {
            continue;
        }
        if w.bounds.h <= 44.0 || is_menubar_proxy_strip(w, displays, on_screen) {
            rejected.insert(w.window_id);
            continue;
        }
        let paired_wm = is_paired_with_window_manager(w, on_screen);
        let raw_title = resolved_titles[idx];
        let is_edge_strip_small =
            (w.bounds.w < 200.0 || w.bounds.h < 160.0) && is_near_display_side_strip(w.bounds, displays);

        let in_stage_strip = if paired_wm {
            if w.bounds.w < 32.0 || w.bounds.h < 32.0 {
                rejected.insert(w.window_id);
                continue;
            }
            true
        } else {
            if is_tiny_window(w) {
                if w.bounds.w < 16.0 || w.bounds.h < 12.0 {
                    rejected.insert(w.window_id);
                }
                continue;
            }
            if raw_title.trim().is_empty() && !is_min_independent_child_size(w) {
                if is_edge_strip_small && ax_is_listable_standard(w) == Some(true) {
                    true
                } else {
                    // Reject detached non-WindowManager tiny untitled helpers (e.g. 64x64 Dock icons, 120x120 GIF hover tooltips).
                    rejected.insert(w.window_id);
                    continue;
                }
            } else {
                is_edge_strip_small
            }
        };

        if !paired_wm
            && !in_stage_strip
            && is_non_interactive_untitled_overlay(
                on_screen,
                &resolved_titles,
                idx,
                self_pid,
                probe_results.get(&idx).copied(),
                &mut ax_is_standard,
            )
        {
            rejected.insert(w.window_id);
            continue;
        }
        if !seen.insert(w.window_id) {
            continue;
        }
        let sck_match = sck_windows.iter().find(|sw| sw.window_id == w.window_id);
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
        let (lw, lh) = if in_stage_strip {
            recover_stage_manager_logical_size(w, sck_match, &mut ax_bounds)
        } else {
            (w.bounds.w, w.bounds.h)
        };
        let scale = scale_for_rect(w.bounds, displays);
        let Some((width, height)) = even_physical_size(lw, lh, scale) else {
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
                scale_percent: scale_to_percent(scale),
                first_seq: None,
            },
        ));
    }

    for sw in sck_windows {
        if out.len() >= MAX_WINDOWS {
            break;
        }
        if sw.layer != 0 || seen.contains(&sw.window_id) || rejected.contains(&sw.window_id) {
            continue;
        }
        let Some(cg) = sw
            .on_screen
            .then(|| {
                on_screen
                    .iter()
                    .find(|w| w.window_id == sw.window_id)
                    .cloned()
            })
            .flatten()
            .or_else(|| cg_lookup(sw.window_id))
        else {
            continue;
        };
        if cg.window_id == 0
            || cg.pid == 0
            || cg.pid == self_pid
            || cg.layer != 0
            || cg.alpha <= 0.0
            || is_excluded_owner(&cg.owner)
            || is_menubar_proxy_strip(&cg, displays, on_screen)
        {
            continue;
        }
        let sw_rect = LogicalRect {
            x: sw.frame.origin.x,
            y: sw.frame.origin.y,
            w: sw.frame.size.width,
            h: sw.frame.size.height,
        };
        let cg_area = if cg.bounds.w > 0.0 && cg.bounds.h > 0.0 {
            cg.bounds.w * cg.bounds.h
        } else {
            0.0
        };
        let sw_area = if sw_rect.w > 0.0 && sw_rect.h > 0.0 {
            sw_rect.w * sw_rect.h
        } else {
            0.0
        };
        let rect = if sw_area > cg_area { sw_rect } else { cg.bounds };
        let paired_wm = cg.on_screen && is_paired_with_window_manager(&cg, on_screen);
        if rect.h <= 44.0
            || (!paired_wm && (rect.w < MIN_WINDOW_WIDTH || rect.h < MIN_WINDOW_HEIGHT))
            || (paired_wm && (rect.w < 32.0 || rect.h < 32.0))
        {
            continue;
        }
        let raw_title = if !cg.name.trim().is_empty() {
            cg.name.as_str()
        } else {
            sw.title.as_str()
        };
        if raw_title.trim().is_empty() {
            if !paired_wm
                && (rect.w < MIN_INDEPENDENT_CHILD_WIDTH || rect.h < MIN_INDEPENDENT_CHILD_HEIGHT)
            {
                continue;
            }
            if !paired_wm && ax_is_listable_standard(&cg) != Some(true) {
                continue;
            }
        }
        if !seen.insert(cg.window_id) {
            continue;
        }
        let owner = if !cg.owner.trim().is_empty() {
            cg.owner.as_str()
        } else if !sw.owner.trim().is_empty() {
            sw.owner.as_str()
        } else {
            ""
        };
        let Some(title) = format_window_title(owner, raw_title) else {
            continue;
        };
        let (lw, lh) = if paired_wm
            || ((rect.w < 200.0 || rect.h < 160.0) && is_near_display_side_strip(rect, displays))
        {
            recover_stage_manager_logical_size(&cg, Some(sw), &mut ax_bounds)
        } else {
            (rect.w, rect.h)
        };
        let scale = scale_for_rect(rect, displays);
        let Some((width, height)) = even_physical_size(lw, lh, scale) else {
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
                scale_percent: scale_to_percent(scale),
                first_seq: None,
            },
        ));
    }

    out
}

/// 列出可共享的标准应用窗口（按前到后 Z 序，兼容台前调度侧栏缩略图、后台 Stage / 其他桌面空间 /
/// `Cmd+H` 隐藏 / 最小化的无标题窗口补充，最多 96 个）。
pub(crate) fn list() -> Vec<(Window, AppWindow)> {
    if !desktop::user_desktop() {
        return Vec::new();
    }
    let self_pid = std::process::id();
    let displays = display_rects();
    let on_screen = cg_on_screen_windows();

    let sck_windows = if macos::screen_allowed() {
        sck::shareable_windows(false).unwrap_or_default()
    } else {
        Vec::new()
    };

    let primary_h = primary_display_height();
    let untitled_probes: Vec<(usize, isize, CGPoint, CGPoint)> = on_screen
        .iter()
        .enumerate()
        .filter_map(|(idx, w)| {
            let has_title = !w.name.trim().is_empty()
                || sck_windows
                    .iter()
                    .any(|sw| sw.window_id == w.window_id && !sw.title.trim().is_empty());
            if !is_listable_window(w, self_pid)
                || has_title
                || is_paired_with_window_manager(w, &on_screen)
            {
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
    let probe_results: HashMap<usize, (isize, isize)> = if untitled_probes.is_empty() {
        HashMap::new()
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

    collect_listable_windows(
        &on_screen,
        &sck_windows,
        &displays,
        self_pid,
        &probe_results,
        cg_window_info,
        ax_is_standard_window,
        ax_is_listable_standard_window,
        ax_window_bounds,
    )
}

fn scale_to_percent(scale: f64) -> Option<u16> {
    (scale.is_finite() && scale > 0.0).then(|| (scale * 100.0).round().clamp(50.0, 500.0) as u16)
}

// ───────────────────────────── Target ─────────────────────────────

#[derive(Clone, Copy, Debug)]
enum AxIndependentMemo {
    Resolved(bool),
    RetryAfter(Instant),
}

#[derive(Default)]
struct TargetScope {
    generation: u64,
    children: ChildScope,
    nudged_windows: HashSet<u32>,
    ax_independent_memo: HashMap<u32, AxIndependentMemo>,
}

fn is_click_through_overlay(on_screen: &[CgWindowInfo], idx: usize, self_pid: u32) -> bool {
    let w = &on_screen[idx];
    if !w.name.trim().is_empty() {
        return false;
    }
    let primary_h = primary_display_height();
    let sample_hits = map_normalized_point(w.bounds, 0.5, 0.5)
        .and_then(|p| cg_to_cocoa_point(p, primary_h))
        .zip(
            map_normalized_point(w.bounds, 0.25, 0.25)
                .and_then(|p| cg_to_cocoa_point(p, primary_h)),
        )
        .and_then(|(p_center, p_quarter)| {
            let prev_wid = if idx > 0 {
                on_screen[idx - 1].window_id as isize
            } else {
                0
            };
            let self_overlays: Vec<u32> = on_screen
                .iter()
                .filter(|ow| is_airhand_overlay_window(ow, self_pid))
                .map(|ow| ow.window_id)
                .collect();
            run_on_main_for_hit_test(move |mtm| {
                let probe = |pt: CGPoint| -> isize {
                    let mut below = prev_wid;
                    for _ in 0..8 {
                        let hit = NSWindow::windowNumberAtPoint_belowWindowWithWindowNumber(
                            pt, below, mtm,
                        );
                        if hit > 0 && self_overlays.contains(&(hit as u32)) && hit != below {
                            below = hit;
                            continue;
                        }
                        return hit;
                    }
                    0
                };
                (probe(p_center), probe(p_quarter))
            })
        });
    if w.layer > 0 {
        if let Some((h1, h2)) = sample_hits {
            let wid = w.window_id as isize;
            return h1 != wid && h2 != wid;
        }
        return true;
    }
    let resolved_titles: Vec<&str> = on_screen.iter().map(|item| item.name.as_str()).collect();
    is_non_interactive_untitled_overlay(
        on_screen,
        &resolved_titles,
        idx,
        self_pid,
        sample_hits,
        ax_is_standard_window,
    )
}

fn activate_running_app(pid: u32, all_windows: bool) {
    autoreleasepool(|_| {
        let Some(app) =
            NSRunningApplication::runningApplicationWithProcessIdentifier(pid as libc::pid_t)
        else {
            return;
        };
        let _ = app.unhide();
        if objc2::available!(macos = 14.0) {
            let modern_opts = if all_windows {
                NSApplicationActivationOptions::ActivateAllWindows
            } else {
                NSApplicationActivationOptions::empty()
            };
            let current = NSRunningApplication::currentApplication();
            let _ = app.activateFromApplication_options(&current, modern_opts);
        }
        #[allow(deprecated)]
        let opts = if all_windows {
            NSApplicationActivationOptions::ActivateAllWindows
                | NSApplicationActivationOptions::ActivateIgnoringOtherApps
        } else {
            NSApplicationActivationOptions::ActivateIgnoringOtherApps
        };
        #[allow(deprecated)]
        let _ = app.activateWithOptions(opts);
    });
}

pub(crate) struct Target {
    pub(crate) source: u64,
    pub(crate) window: Window,
    root_window: Window,
    track_children: bool,
    peers: Arc<Mutex<Vec<Window>>>,
    nudged_overlays: Mutex<HashSet<(u32, i32, i32)>>,
    pub(crate) id: u32,
    dedicated_display: AtomicU32,
    ready: AtomicBool,
    scope: Arc<Mutex<TargetScope>>,
    presented: Mutex<Presented>,
    cache: Mutex<TargetCache>,
    closed: AtomicBool,
    failed: AtomicBool,
}

impl Target {
    pub(crate) fn new(window: Window, id: u32) -> Arc<Self> {
        Arc::new(Self {
            source: super::next_source(),
            window,
            root_window: window,
            track_children: true,
            peers: Arc::new(Mutex::new(vec![window])),
            nudged_overlays: Mutex::new(HashSet::new()),
            id,
            dedicated_display: AtomicU32::new(0),
            ready: false.into(),
            scope: Arc::new(Mutex::new(TargetScope::default())),
            presented: Mutex::new(Presented::default()),
            cache: Mutex::new(TargetCache::default()),
            closed: false.into(),
            failed: false.into(),
        })
    }

    pub(crate) fn new_child(window: Window, id: u32, root: &Self) -> Arc<Self> {
        let dedicated = root.dedicated_display.load(Ordering::Acquire);
        Arc::new(Self {
            source: super::next_source(),
            window,
            root_window: root.root_window,
            track_children: false,
            peers: root.peers.clone(),
            nudged_overlays: Mutex::new(HashSet::new()),
            id,
            dedicated_display: AtomicU32::new(dedicated),
            ready: false.into(),
            scope: root.scope.clone(),
            presented: Mutex::new(Presented::default()),
            cache: Mutex::new(TargetCache::default()),
            closed: false.into(),
            failed: false.into(),
        })
    }

    pub(crate) fn tracks_children(&self) -> bool {
        self.track_children
    }

    pub(crate) fn sync_session_peers(&self, active_children: &[Window]) {
        let mut next = Vec::with_capacity(1 + active_children.len());
        next.push(self.root_window);
        for &c in active_children {
            if !next.contains(&c) {
                next.push(c);
            }
        }
        let changed = {
            let mut guard = self.peers.lock().unwrap();
            if *guard == next {
                false
            } else {
                *guard = next;
                true
            }
        };
        if changed {
            self.invalidate_cache();
        }
    }

    pub(crate) fn adopted_children(&self) -> Vec<Window> {
        if !self.track_children {
            return Vec::new();
        }
        let _ = self.snapshot_cached();
        self.scope.lock().unwrap().children.children().to_vec()
    }

    /// When two independent session windows (`root` and `child[1..3]`) overlap on the remote Mac
    /// display while displayed side-by-side in separate local popouts, raise `self.window` above
    /// other `session_peers` before clicking or scrolling in `self.window` (only when the app is
    /// already frontmost and not occluded by a foreign application).
    pub(crate) fn raise_above_session_peers(&self) {
        let peers = self.peers.lock().unwrap().clone();
        if peers.len() <= 1 {
            return;
        }
        let Some(fp) = frontmost_app_pid() else {
            return;
        };
        if fp != self.window.pid && !same_app_bundle(self.root_window.pid, fp) {
            return;
        }
        let on_screen = cg_on_screen_windows();
        let self_pid = std::process::id();
        let mut peer_above = false;
        for w in &on_screen {
            if !w.on_screen || w.alpha <= 0.0 || w.pid == self_pid || w.layer != 0 {
                continue;
            }
            if w.window_id == self.window.window_id && w.pid == self.window.pid {
                break;
            }
            if peers
                .iter()
                .any(|p| p.window_id == w.window_id && p.pid == w.pid)
            {
                peer_above = true;
                break;
            }
            if !is_tiny_window(w) && !is_non_interactive_system_overlay(w) {
                // Foreign or unadopted window sits above all session peers: do not bypass Inactive guard.
                return;
            }
        }
        if !peer_above {
            return;
        }
        if fp != self.window.pid {
            activate_running_app(self.window.pid, false);
        }
        let hint = on_screen
            .iter()
            .find(|w| w.window_id == self.window.window_id && w.pid == self.window.pid);
        let _ = ax_raise_and_unminimize(self.window, hint);
        self.invalidate_cache();
        for _ in 0..4 {
            let refreshed = cg_on_screen_windows();
            let top_peer = refreshed.iter().find(|w| {
                w.on_screen
                    && w.alpha > 0.0
                    && w.layer == 0
                    && ((w.window_id == self.window.window_id && w.pid == self.window.pid)
                        || peers
                            .iter()
                            .any(|p| p.window_id == w.window_id && p.pid == w.pid))
            });
            if top_peer
                .is_some_and(|w| w.window_id == self.window.window_id && w.pid == self.window.pid)
            {
                break;
            }
            std::thread::sleep(Duration::from_millis(15));
        }
    }

    pub(in crate::host) fn set_dedicated_display(&self, display_id: Option<u32>) {
        self.dedicated_display
            .store(display_id.unwrap_or(0), Ordering::Release);
    }

    /// Return all currently visible same-app/same-bundle child or popover windows that spawned
    /// outside `virtual_screen` so `AppDisplay` can relocate them onto `virtual_screen`.
    fn off_display_relocatable_windows(
        &self,
        virtual_screen: LogicalRect,
    ) -> Vec<(CgWindowInfo, bool)> {
        let now = Instant::now();
        let on_screen = cg_on_screen_windows();
        let displays = display_rects();
        let self_pid = std::process::id();
        let adopted_children: Vec<Window> =
            self.scope.lock().unwrap().children.children().to_vec();
        let ax_indep_map = self.resolve_ax_independent_map(
            now,
            &on_screen,
            &displays,
            self_pid,
            |cand_pid| same_app_bundle(self.root_window.pid, cand_pid),
        );
        let app_is_frontmost =
            frontmost_app_pid().is_some_and(|fp| same_app_bundle(self.root_window.pid, fp));
        let mut out = Vec::new();
        for (idx, w) in on_screen.iter().enumerate() {
            if !w.on_screen
                || w.alpha <= 0.0
                || w.pid == 0
                || w.pid == self_pid
                || w.window_id == self.window.window_id
                || w.bounds.w < 16.0
                || w.bounds.h < 12.0
                || is_menubar_proxy_strip(w, &displays, &on_screen)
            {
                continue;
            }
            if w.bounds.intersection_area(virtual_screen) >= 4.0
                && best_display_for_rect(w.bounds, &displays)
                    .is_some_and(|d| d.bounds.nearly_equals(virtual_screen, 2.0))
            {
                continue;
            }
            let is_adopted_child = w.layer == 0
                && adopted_children
                    .iter()
                    .any(|c| c.window_id == w.window_id && c.pid == w.pid);
            let is_layer0_popover = !is_adopted_child
                && app_is_frontmost
                && same_app_bundle(self.window.pid, w.pid)
                && is_in_place_untitled_layer0_overlay(w, &displays, &on_screen, |cand| {
                    ax_indep_map.get(&cand.window_id).copied().unwrap_or(false)
                })
                && !is_stage_manager_or_detached_helper(w, &on_screen, &[])
                && !(is_fullscreen_untitled_overlay(w, &displays)
                    && is_click_through_overlay(&on_screen, idx, self_pid))
                && !is_click_through_overlay(&on_screen, idx, self_pid);
            let is_app_popover = if !is_adopted_child
                && !is_layer0_popover
                && w.layer > 0
                && same_app_bundle(self.window.pid, w.pid)
            {
                let win_disp = best_display_for_rect(w.bounds, &displays);
                let is_menubar_icon = win_disp.is_some_and(|d| {
                    let mb = menubar_height_on_display(d.bounds, &on_screen);
                    w.layer == 25 && is_inside_menubar_strip(w.bounds, d.bounds, mb)
                });
                let is_fullscreen_wm = is_fullscreen_untitled_overlay(w, &displays)
                    && is_click_through_overlay(&on_screen, idx, self_pid);
                !is_menubar_icon && !is_fullscreen_wm
            } else {
                false
            };
            if is_adopted_child || is_layer0_popover || is_app_popover {
                out.push((w.clone(), is_adopted_child));
            }
        }
        out
    }

    /// Resolve memoized `ax_is_standard_independent_window` results for on-screen untitled
    /// `>= 200×140` `layer == 0` same-app sibling windows without holding `Target.scope` across AX IPC.
    fn resolve_ax_independent_map(
        &self,
        now: Instant,
        on_screen: &[CgWindowInfo],
        displays: &[DisplayRect],
        self_pid: u32,
        is_same_app: impl Fn(u32) -> bool,
    ) -> HashMap<u32, bool> {
        let mut out = HashMap::new();
        let mut missing: Vec<CgWindowInfo> = Vec::new();
        {
            let mut scope = self.scope.lock().unwrap();
            scope.ax_independent_memo.retain(|wid, _| {
                on_screen
                    .iter()
                    .any(|w| w.window_id == *wid && w.on_screen && w.layer == 0 && w.alpha > 0.0)
            });
            for w in on_screen {
                if !w.on_screen
                    || w.alpha <= 0.0
                    || w.layer != 0
                    || w.pid == 0
                    || w.pid == self_pid
                    || w.window_id == self.window.window_id
                    || w.window_id == self.root_window.window_id
                    || !w.name.trim().is_empty()
                    || !is_min_independent_child_size(w)
                    || is_menubar_proxy_strip(w, displays, on_screen)
                    || !is_same_app(w.pid)
                {
                    continue;
                }
                match scope.ax_independent_memo.get(&w.window_id).copied() {
                    Some(AxIndependentMemo::Resolved(val)) => {
                        out.insert(w.window_id, val);
                    }
                    Some(AxIndependentMemo::RetryAfter(until)) if now < until => {
                        out.insert(w.window_id, false);
                    }
                    _ => {
                        if !missing.iter().any(|m| m.window_id == w.window_id) {
                            missing.push(w.clone());
                        }
                    }
                }
            }
        }
        if missing.is_empty() {
            return out;
        }
        let mut queried = Vec::with_capacity(missing.len());
        for cand in &missing {
            let res = ax_is_standard_independent_window(cand);
            out.insert(cand.window_id, res.unwrap_or(false));
            queried.push((cand.window_id, res));
        }
        {
            let mut scope = self.scope.lock().unwrap();
            for (wid, res) in queried {
                let entry = match res {
                    Some(val) => AxIndependentMemo::Resolved(val),
                    None => AxIndependentMemo::RetryAfter(now + AX_INDEPENDENT_RETRY_TTL),
                };
                scope.ax_independent_memo.insert(wid, entry);
            }
        }
        out
    }

    fn with_cache<R>(&self, f: impl FnOnce(&mut TargetCache) -> R) -> R {
        let mut guard = self.cache.lock().unwrap_or_else(|e| e.into_inner());
        f(&mut guard)
    }

    pub(crate) fn invalidate_cache(&self) {
        self.with_cache(TargetCache::invalidate);
    }

    #[cfg(test)]
    fn resolve_ax_focus_memo(
        &self,
        expected_gen: u64,
        sampled_at: Instant,
        front_pid: Option<u32>,
        topo_fp: u64,
        force_ax: bool,
        query_ax: impl FnOnce() -> Option<bool>,
    ) -> Option<bool> {
        self.resolve_ax_focus_memo_for(
            self.window.pid,
            expected_gen,
            sampled_at,
            front_pid,
            topo_fp,
            force_ax,
            query_ax,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn resolve_ax_focus_memo_for(
        &self,
        active_pid: u32,
        expected_gen: u64,
        sampled_at: Instant,
        front_pid: Option<u32>,
        topo_fp: u64,
        force_ax: bool,
        query_ax: impl FnOnce() -> Option<bool>,
    ) -> Option<bool> {
        let cached = self.with_cache(|c| {
            c.lookup_ax_memo(sampled_at, front_pid, active_pid, topo_fp, force_ax)
        });
        match cached {
            Some(memoized) => memoized,
            None => {
                // Cache mutex is already dropped before invoking cross-process AX IPC.
                let queried = query_ax();
                self.with_cache(|c| {
                    c.store_ax_memo(expected_gen, sampled_at, front_pid, topo_fp, queried);
                });
                queried
            }
        }
    }

    pub(super) fn fail(&self) {
        self.failed.store(true, Ordering::Release);
        self.invalidate_cache();
    }

    pub(crate) fn ready(&self) -> bool {
        self.ready.load(Ordering::Acquire)
    }

    fn mark_ready(&self) {
        self.ready.store(true, Ordering::Release);
    }

    pub(crate) fn arm_pointer_interaction(&self, _anchor: CGPoint) {
        let on_screen = cg_on_screen_windows();
        let now = Instant::now();
        {
            let mut scope = self.scope.lock().unwrap();
            scope.generation = scope.generation.wrapping_add(1);
            scope.children.arm(now, self.root_window, &on_screen);
        }
        self.invalidate_cache();
    }

    pub(crate) fn extend_child_interaction(&self) {
        let mut scope = self.scope.lock().unwrap();
        scope.generation = scope.generation.wrapping_add(1);
        scope.children.extend(Instant::now());
    }

    pub(crate) fn arm_key_interaction(&self, _expect_ime: bool, allow_child: bool) {
        if !allow_child {
            return;
        }
        let now = Instant::now();
        {
            let mut scope = self.scope.lock().unwrap();
            if scope.children.is_armed(now) {
                scope.generation = scope.generation.wrapping_add(1);
                scope.children.extend(now);
                return;
            }
        }
        let on_screen = cg_on_screen_windows();
        let now = Instant::now();
        {
            let mut scope = self.scope.lock().unwrap();
            scope.generation = scope.generation.wrapping_add(1);
            scope.children.arm(now, self.root_window, &on_screen);
        }
        self.invalidate_cache();
    }

    /// Nudge any overhanging `layer == 0` standard window in `candidates` back inside its owning
    /// display's visible frame (below the menu bar) when not mounted on a dedicated virtual display.
    fn nudge_overhanging_windows(&self, candidates: &[Window], force_recheck: bool) -> bool {
        if self.dedicated_display.load(Ordering::Acquire) != 0 || candidates.is_empty() {
            return false;
        }
        let displays = display_rects();
        if displays.is_empty() {
            return false;
        }
        let on_screen = cg_on_screen_windows();
        let mut moved = false;
        for &win in candidates {
            if !force_recheck {
                let already_nudged = self
                    .scope
                    .lock()
                    .unwrap()
                    .nudged_windows
                    .contains(&win.window_id);
                if already_nudged {
                    continue;
                }
            }
            let Some(info) = on_screen
                .iter()
                .find(|w| w.window_id == win.window_id && w.pid == win.pid && w.on_screen)
            else {
                continue;
            };
            if info.layer != 0
                || is_paired_with_window_manager(info, &on_screen)
                || info.bounds.w < MIN_INDEPENDENT_CHILD_WIDTH
                || info.bounds.h < MIN_INDEPENDENT_CHILD_HEIGHT
            {
                continue;
            }
            let Some(disp) = best_display_for_rect(info.bounds, &displays) else {
                continue;
            };
            let menubar_h = menubar_height_on_display(disp.bounds, &on_screen);
            self.scope
                .lock()
                .unwrap()
                .nudged_windows
                .insert(win.window_id);
            if let Some(fitted_pt) = info.bounds.fit_to_display(disp.bounds, menubar_h)
                && ax_set_window_position(win, fitted_pt, Some(info)).is_ok()
            {
                moved = true;
            }
        }
        moved
    }

    fn sample_snapshot(&self, force_ax: bool) -> CachedSnapshot {
        let cache_gen = self.with_cache(|c| c.generation());
        let sampled_at = Instant::now();
        let empty = Arc::from(Vec::<CgWindowInfo>::new());
        let make = |state, root_info, group, on_screen_windows, app_is_frontmost| {
            let snap = CachedSnapshot {
                captured_at: sampled_at,
                state,
                root_info,
                group,
                on_screen_windows,
                app_is_frontmost,
            };
            self.with_cache(|c| c.store_snapshot(cache_gen, snap.clone()));
            snap
        };
        if !desktop::user_desktop() {
            return make(ApplicationState::Locked, None, None, empty, false);
        }
        if self.closed.load(Ordering::Acquire) {
            return make(ApplicationState::Closed, None, None, empty, false);
        }
        let Some(mut root_info) = cg_window_info(self.window.window_id) else {
            if self.track_children {
                self.scope.lock().unwrap().children.clear();
            }
            return make(ApplicationState::Closed, None, None, empty, false);
        };
        if root_info.pid != self.window.pid || root_info.layer != 0 {
            if self.track_children {
                self.scope.lock().unwrap().children.clear();
            }
            return make(
                ApplicationState::Closed,
                Some(root_info),
                None,
                empty,
                false,
            );
        }
        if self.failed.load(Ordering::Acquire) {
            return make(
                ApplicationState::Failed,
                Some(root_info),
                None,
                empty,
                false,
            );
        }
        if !self.track_children && !root_info.on_screen {
            return make(
                ApplicationState::Closed,
                Some(root_info),
                None,
                empty,
                false,
            );
        }
        let has_children_or_armed = if self.track_children {
            let scope = self.scope.lock().unwrap();
            scope.children.has_children() || scope.children.is_armed(sampled_at)
        } else {
            false
        };
        if !root_info.on_screen && !has_children_or_armed {
            return make(
                ApplicationState::Minimized,
                Some(root_info),
                None,
                empty,
                false,
            );
        }

        let self_pid = std::process::id();
        let screens = macos::displays();
        let displays = display_rects_from(&screens);
        let mut on_screen = cg_on_screen_windows();
        let mut front_pid = frontmost_app_pid();

        // Memoize `same_app_bundle` and `system_ime` per PID within this snapshot to eliminate redundant `proc_pidpath` syscalls.
        let same_app_memo = std::cell::RefCell::new(Vec::<(u32, bool)>::new());
        let is_same_app = |cand_pid: u32| -> bool {
            if cand_pid == self.window.pid || cand_pid == self.root_window.pid {
                return true;
            }
            if let Some(&(_, res)) = same_app_memo
                .borrow()
                .iter()
                .find(|&&(p, _)| p == cand_pid)
            {
                return res;
            }
            let res = same_app_bundle(self.root_window.pid, cand_pid);
            same_app_memo.borrow_mut().push((cand_pid, res));
            res
        };
        let ime_memo = std::cell::RefCell::new(Vec::<(u32, bool)>::new());
        let is_ime = |cand_pid: u32| -> bool {
            if let Some(&(_, res)) = ime_memo.borrow().iter().find(|&&(p, _)| p == cand_pid) {
                return res;
            }
            let res = system_ime(cand_pid);
            ime_memo.borrow_mut().push((cand_pid, res));
            res
        };

        let mut app_is_frontmost = front_pid.is_some_and(&is_same_app);
        let root_display = best_display_for_rect(root_info.bounds, &displays);
        let menubar_h =
            root_display.map_or(0.0, |d| menubar_height_on_display(d.bounds, &on_screen));
        let mut ax_indep_map =
            self.resolve_ax_independent_map(sampled_at, &on_screen, &displays, self_pid, &is_same_app);

        let mut outcome = if self.track_children {
            // Reconcile `ChildScope` without holding `Target.scope` lock across IPC / main-thread checks.
            let (saved_gen, mut cloned_children) = {
                let scope = self.scope.lock().unwrap();
                (scope.generation, scope.children.clone())
            };
            let mut out = cloned_children.reconcile(
                sampled_at,
                self.window,
                &on_screen,
                &displays,
                self_pid,
                app_is_frontmost,
                &is_same_app,
                |_, idx| !is_click_through_overlay(&on_screen, idx, self_pid),
                |cand| ax_indep_map.get(&cand.window_id).copied().unwrap_or(false),
            );
            {
                let mut scope = self.scope.lock().unwrap();
                if scope.generation == saved_gen {
                    scope.children = cloned_children;
                } else {
                    out.children = scope.children.children().to_vec();
                    out.newly_adopted.clear();
                }
            }
            out
        } else {
            ReconcileOutcome::default()
        };

        if self.track_children {
            // Nudge newly adopted overhanging standard child windows back inside the display visible frame.
            if !outcome.newly_adopted.is_empty()
                && self.nudge_overhanging_windows(&outcome.newly_adopted, false)
            {
                on_screen = cg_on_screen_windows();
                ax_indep_map = self.resolve_ax_independent_map(
                    sampled_at,
                    &on_screen,
                    &displays,
                    self_pid,
                    &is_same_app,
                );
                if let Some(updated_root) = on_screen
                    .iter()
                    .find(|w| w.window_id == self.window.window_id && w.pid == self.window.pid)
                {
                    root_info = updated_root.clone();
                }
            }

            // When a foreground adopted child closes while the app is frontmost, ensure any older
            // unadopted sibling does not remain above the surviving session windows.
            if outcome.closed_front && app_is_frontmost {
                let surviving_top = outcome.children.first().copied().unwrap_or(self.window);
                let has_unadopted_above = on_screen
                    .iter()
                    .take_while(|w| {
                        !(w.window_id == surviving_top.window_id && w.pid == surviving_top.pid)
                    })
                    .any(|w| {
                        is_same_app(w.pid)
                            && w.layer == 0
                            && is_min_independent_child_size(w)
                            && (!w.name.trim().is_empty()
                                || ax_indep_map.get(&w.window_id).copied().unwrap_or(false))
                    });
                if has_unadopted_above {
                    let hint = on_screen.iter().find(|w| {
                        w.window_id == surviving_top.window_id && w.pid == surviving_top.pid
                    });
                    let _ = ax_raise_and_unminimize(surviving_top, hint);
                    on_screen = cg_on_screen_windows();
                    ax_indep_map = self.resolve_ax_independent_map(
                        sampled_at,
                        &on_screen,
                        &displays,
                        self_pid,
                        &is_same_app,
                    );
                    front_pid = frontmost_app_pid();
                    app_is_frontmost = front_pid.is_some_and(&is_same_app);
                }
            }
            outcome.newly_adopted.clear();
        }

        if let Some(live_root) = on_screen
            .iter()
            .find(|w| w.window_id == self.window.window_id && w.pid == self.window.pid)
        {
            root_info = live_root.clone();
        }

        let mut session_peers = self.peers.lock().unwrap().clone();
        if !session_peers.contains(&self.window) {
            session_peers.push(self.window);
        }
        if self.track_children {
            for &child_win in outcome
                .children
                .iter()
                .take((airhand_proto::MAX_STREAMS - 1) as usize)
            {
                if !session_peers.contains(&child_win) {
                    session_peers.push(child_win);
                }
            }
        }

        // Gently nudge movable overhanging same-app transient popovers/sticker panels inside
        // `self.window`'s display-clamped bounds so in-place overlays render completely without
        // ever growing `capture_rect`.
        if root_info.on_screen && root_info.bounds.w > 0.0 && root_info.bounds.h > 0.0 {
            let parent_clamp_rect = root_display
                .and_then(|d| root_info.bounds.intersect(d.bounds))
                .unwrap_or(root_info.bounds);
            let open_layer0: Vec<GroupWindow> = on_screen
                .iter()
                .filter(|w| {
                    w.on_screen
                        && w.alpha > 0.0
                        && w.layer == 0
                        && w.bounds.w >= 16.0
                        && w.bounds.h >= 12.0
                        && session_peers
                            .iter()
                            .any(|p| p.window_id == w.window_id && p.pid == w.pid)
                })
                .map(|w| GroupWindow {
                    id: w.window_id,
                    pid: w.pid,
                    layer: 0,
                    bounds: w.bounds,
                })
                .collect();
            let anchor_rects: Vec<LogicalRect> = open_layer0.iter().map(|g| g.bounds).collect();
            let mut to_nudge: Vec<(Window, CGPoint, CgWindowInfo)> = Vec::new();
            {
                let mut nudged = self.nudged_overlays.lock().unwrap();
                nudged.retain(|&(wid, _, _)| {
                    on_screen.iter().any(|w| w.window_id == wid && w.on_screen)
                });
                for w in &on_screen {
                    if !w.on_screen
                        || w.alpha <= 0.0
                        || w.pid == 0
                        || w.pid == self_pid
                        || (w.window_id == self.window.window_id && w.pid == self.window.pid)
                        || w.bounds.w < 16.0
                        || w.bounds.h < 12.0
                        || !is_same_app(w.pid)
                    {
                        continue;
                    }
                    let is_layer0_popover = !session_peers
                        .iter()
                        .any(|p| p.window_id == w.window_id && p.pid == w.pid)
                        && root_info
                            .bounds
                            .within_margin(w.bounds, SMALL_POPUP_PROXIMITY_PT)
                        && is_in_place_untitled_layer0_overlay(w, &displays, &on_screen, |cand| {
                            ax_indep_map.get(&cand.window_id).copied().unwrap_or(false)
                        })
                        && !is_stage_manager_or_detached_helper(w, &on_screen, &anchor_rects);
                    let is_popover = w.layer > 0
                        && !root_display.is_some_and(|d| {
                            w.layer == 25 && is_inside_menubar_strip(w.bounds, d.bounds, menubar_h)
                        });
                    if !(is_layer0_popover || is_popover) {
                        continue;
                    }
                    if assign_overlay_owner(w.bounds, &open_layer0) != Some(self.window.window_id) {
                        continue;
                    }
                    if let Some(fitted_pt) = fit_overlay_inside_parent(w.bounds, parent_clamp_rect)
                    {
                        let key = (
                            w.window_id,
                            fitted_pt.x.round() as i32,
                            fitted_pt.y.round() as i32,
                        );
                        if nudged.insert(key) {
                            to_nudge.push((
                                Window {
                                    window_id: w.window_id,
                                    pid: w.pid,
                                },
                                fitted_pt,
                                w.clone(),
                            ));
                        }
                    }
                }
            }
            let mut moved_overlay = false;
            for (win, pt, hint) in to_nudge {
                if ax_set_window_position(win, pt, Some(&hint)).is_ok() {
                    moved_overlay = true;
                }
            }
            if moved_overlay {
                on_screen = cg_on_screen_windows();
                if let Some(live_root) = on_screen
                    .iter()
                    .find(|w| w.window_id == self.window.window_id && w.pid == self.window.pid)
                {
                    root_info = live_root.clone();
                }
            }
        }

        let Some(group) = assemble_composited_group(
            self.window,
            &root_info,
            &session_peers,
            &on_screen,
            &displays,
            self_pid,
            app_is_frontmost,
            objc2::available!(macos = 14.2),
            &is_same_app,
            &is_ime,
            |_, idx| !is_click_through_overlay(&on_screen, idx, self_pid),
            |cand| ax_indep_map.get(&cand.window_id).copied().unwrap_or(false),
        ) else {
            return make(
                ApplicationState::Minimized,
                Some(root_info),
                None,
                empty,
                app_is_frontmost,
            );
        };

        let topo_fp = group_topology_fingerprint(&on_screen, self.window, &group.windows);
        let focus = if app_is_frontmost && let Some(fp) = front_pid {
            self.resolve_ax_focus_memo_for(
                fp,
                cache_gen,
                sampled_at,
                front_pid,
                topo_fp,
                force_ax,
                || ax_is_group_active(fp, &group.windows, &session_peers, &on_screen),
            )
        } else {
            Some(false)
        };
        let state = classify_group_active_state(
            &on_screen,
            &group.windows,
            &session_peers,
            group.capture_rect,
            self.window.pid,
            self_pid,
            front_pid,
            app_is_frontmost,
            focus == Some(true),
        );
        make(
            state,
            Some(root_info),
            Some(group),
            Arc::from(on_screen),
            app_is_frontmost,
        )
    }

    pub(crate) fn state(&self) -> ApplicationState {
        self.sample_snapshot(true).state
    }

    fn snapshot_cached(&self) -> CachedSnapshot {
        if self.closed.load(Ordering::Acquire) {
            return CachedSnapshot {
                captured_at: Instant::now(),
                state: ApplicationState::Closed,
                root_info: None,
                group: None,
                on_screen_windows: Arc::from(Vec::new()),
                app_is_frontmost: false,
            };
        }
        if self.failed.load(Ordering::Acquire) {
            return CachedSnapshot {
                captured_at: Instant::now(),
                state: ApplicationState::Failed,
                root_info: None,
                group: None,
                on_screen_windows: Arc::from(Vec::new()),
                app_is_frontmost: false,
            };
        }
        let now = Instant::now();
        if let Some(snap) = self.with_cache(|c| c.fresh_snapshot(now)) {
            return snap;
        }
        self.sample_snapshot(false)
    }

    pub(crate) fn state_cached(&self) -> ApplicationState {
        self.snapshot_cached().state
    }

    pub(crate) fn describe_cached(&self) -> Option<AppWindow> {
        let snap = self.snapshot_cached();
        let root_info = snap.root_info.as_ref()?;
        let title = format_window_title(&root_info.owner, &root_info.name)?;
        let ((width, height), scale_percent) = if let Some(group) = &snap.group {
            (group.physical_size, scale_to_percent(group.scale))
        } else if root_info.bounds.w > 0.0 && root_info.bounds.h > 0.0 {
            let displays = display_rects();
            let scale = scale_for_rect(root_info.bounds, &displays);
            (
                even_physical_size(root_info.bounds.w, root_info.bounds.h, scale)?,
                scale_to_percent(scale),
            )
        } else if !root_info.on_screen {
            let displays = display_rects();
            let scale = scale_for_rect(root_info.bounds, &displays);
            ((2, 2), scale_to_percent(scale))
        } else {
            return None;
        };
        Some(AppWindow {
            id: self.id,
            title,
            width,
            height,
            scale_percent,
            first_seq: None,
        })
    }

    /// 仅在用户明确选择、还原或从非活跃态激活时尝试，将本 `Target` 对应的具体窗口（主窗或独立子窗）前置聚焦。
    pub(crate) fn activate(&self) {
        self.activate_at(None);
    }

    pub(crate) fn activate_at(&self, _norm: Option<(f32, f32)>) {
        self.invalidate_cache();
        self.nudged_overlays.lock().unwrap().clear();
        if !desktop::user_desktop() {
            return;
        }
        let mut group_layer0 = vec![self.window];
        if self.track_children {
            let children: Vec<Window> = {
                let mut scope = self.scope.lock().unwrap();
                scope.nudged_windows.clear();
                scope.children.children().to_vec()
            };
            group_layer0.extend_from_slice(&children);
        }

        let Some(root_cg) = cg_window_info(self.window.window_id) else {
            return;
        };
        if root_cg.pid != self.window.pid || root_cg.layer != 0 {
            return;
        }
        let has_peers = self.peers.lock().unwrap().len() > 1;
        let raise_all = has_peers || !root_cg.on_screen;
        if self.window.pid != self.root_window.pid {
            activate_running_app(self.root_window.pid, true);
        }
        activate_running_app(self.window.pid, raise_all);
        let _ = ax_raise_and_unminimize(self.window, Some(&root_cg));
        let _ = self.nudge_overhanging_windows(&group_layer0, true);
        self.invalidate_cache();
    }

    /// When the user clicks `self.window` (the owning `layer == 0` window of this stream) while
    /// another app was frontmost, activate and raise `self.window` while never disturbing in-place
    /// transient overlays (`hit_win != self.window`, whether `layer > 0` or `layer == 0`).
    pub(crate) fn focus_clicked_window(&self, hit_win: Window) {
        if hit_win != self.window {
            return;
        }
        let should_raise = {
            let frame = self.presented.lock().unwrap();
            let Some(hit_entry) = frame.windows.iter().find(|w| w.window() == hit_win) else {
                return;
            };
            if hit_entry.layer != 0 {
                return;
            }
            frontmost_app_pid() != Some(hit_win.pid)
        };
        if !should_raise {
            return;
        }
        activate_running_app(hit_win.pid, false);
        let cg = cg_window_info(hit_win.window_id);
        let _ = ax_raise_and_unminimize(hit_win, cg.as_ref());
        self.invalidate_cache();
    }

    /// 拖拽期间（`held_buttons != 0`）直接按按下时捕获并校验过的 `capture_rect` 换算坐标（0 主线程派发、0 AX IPC）。
    pub(crate) fn drag_point(
        &self,
        norm_x: f32,
        norm_y: f32,
        drag_origin: Option<LogicalRect>,
    ) -> Option<(CGPoint, LogicalRect)> {
        let origin = drag_origin
            .or_else(|| self.presented.lock().unwrap().capture_rect)
            .or_else(|| self.snapshot_cached().group.map(|g| g.capture_rect))?;
        let pt = map_normalized_point(origin, norm_x, norm_y)?;
        Some((pt, origin))
    }

    /// 悬停 `MouseMove` / `Wheel` 快速坐标校验（基于联合包围盒 `capture_rect` 前到后定位组内窗口）：
    /// * 落在空白缝隙（`EmptyGap`）立即返回 `None`；
    /// * 目标在前台且命中窗上方无遮挡时 0 主线程派发直接放行；
    /// * 存在上层重叠窗（如全屏透明水印）时按 `24×24 pt` 网格 + `120ms` TTL 缓存 AppKit 命中结果。
    pub(crate) fn point_fast(&self, norm_x: f32, norm_y: f32) -> Option<ResolvedPoint> {
        if !norm_x.is_finite() || !norm_y.is_finite() {
            return None;
        }
        let snap = self.snapshot_cached();
        let now = Instant::now();
        let ((pt, capture_rect), hit_win, presented_windows) = {
            let frame = self.presented.lock().unwrap();
            let (coords, decision) = frame.classify_normalized_point(
                norm_x,
                norm_y,
                now,
                &snap.on_screen_windows,
                snap.app_is_frontmost,
                system_ime,
            );
            let GroupHitDecision::HitWindow(hit) = decision else {
                return None;
            };
            (coords?, hit, frame.windows.clone())
        };
        let self_pid = std::process::id();
        if snap.app_is_frontmost
            && !has_overlapping_upper_group_blocker(
                &snap.on_screen_windows,
                hit_win,
                &presented_windows,
                self_pid,
                pt,
            )
        {
            return Some(ResolvedPoint {
                point: pt,
                capture_rect,
                window: hit_win.window(),
            });
        }
        let fp = upper_overlay_fingerprint(
            &snap.on_screen_windows,
            hit_win.id,
            hit_win.pid,
            hit_win.bounds,
            self_pid,
        );
        if let Some(allowed) = self.with_cache(|c| c.lookup_hit(now, pt, hit_win.id, fp)) {
            return allowed.then_some(ResolvedPoint {
                point: pt,
                capture_rect,
                window: hit_win.window(),
            });
        }
        let allowed = appkit_group_hit_test(
            &snap.on_screen_windows,
            hit_win,
            &presented_windows,
            self_pid,
            pt,
        );
        self.with_cache(|c| c.store_hit(now, pt, hit_win.id, fp, allowed));
        allowed.then_some(ResolvedPoint {
            point: pt,
            capture_rect,
            window: hit_win.window(),
        })
    }

    /// 在注入线程上实时换算联合包围盒坐标并执行真实 WindowServer / AppKit 命中校验。
    /// 空白背景缝隙返回 `None`，透明 click-through 覆盖层（如企业水印）自动穿透，真实外进程遮挡返回 `None`。
    pub(crate) fn point(
        &self,
        norm_x: f32,
        norm_y: f32,
        drag: Option<LogicalRect>,
    ) -> Option<ResolvedPoint> {
        if !norm_x.is_finite() || !norm_y.is_finite() {
            return None;
        }
        if let Some(origin) = drag {
            let pt = map_normalized_point(origin, norm_x, norm_y)?;
            return Some(ResolvedPoint {
                point: pt,
                capture_rect: origin,
                window: self.window,
            });
        }
        let windows = cg_on_screen_windows();
        let front_pid = frontmost_app_pid();
        let app_is_frontmost = front_pid.is_some_and(|fp| same_app_bundle(self.window.pid, fp));
        let ((pt, capture_rect), hit_win, presented_windows) = {
            let frame = self.presented.lock().unwrap();
            let (coords, decision) = frame.classify_normalized_point(
                norm_x,
                norm_y,
                Instant::now(),
                &windows,
                app_is_frontmost,
                system_ime,
            );
            let GroupHitDecision::HitWindow(hit) = decision else {
                return None;
            };
            (coords?, hit, frame.windows.clone())
        };
        appkit_group_hit_test(
            &windows,
            hit_win,
            &presented_windows,
            std::process::id(),
            pt,
        )
        .then_some(ResolvedPoint {
            point: pt,
            capture_rect,
            window: hit_win.window(),
        })
    }
}

// ───────────────────────────── ScreenCaptureKit 组合窗口采集器 ─────────────────────────────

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
        c.setBackgroundColor(&COMPOSITE_BG_COLOR.0);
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
    capture_rect: Option<LogicalRect>,
    crop: Option<(u32, CGRect)>,
    included_windows: Vec<GroupWindow>,
    included_keys: Vec<(u32, u32)>,
    retry_at: Option<Instant>,
    geometry_checked: Instant,
    last_reopen_at: Option<Instant>,
    cursor: CursorReader,
    cursor_scale: f64,
    cursor_shown: bool,
    cursor_active: bool,
}

impl WindowCapture {
    fn open(target: Arc<Target>, fps: u8, max_short: u16, chroma_444: bool) -> Result<Self> {
        macos::check_screen_permission()?;
        let snap = target.sample_snapshot(true);
        let state = snap.state;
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
        let (raw_size, capture_rect, crop, cursor_scale, windows, keys) =
            if let Some(group) = &snap.group {
                (
                    group.physical_size,
                    Some(group.capture_rect),
                    group.display_crop,
                    group.scale,
                    group.windows.clone(),
                    group.keys(),
                )
            } else {
                (
                    (64, 64),
                    None,
                    None,
                    1.0,
                    Vec::new(),
                    vec![(target.window.window_id, target.window.pid)],
                )
            };
        let output_size = crate::host::encoder::target_size(raw_size.0, raw_size.1, max_short);
        let config = make_stream_config(output_size, fps, pixel_format, chroma_444);
        let root_key = (target.window.window_id, target.window.pid);
        let (stream, inbox) = match Self::start_stream(root_key, &keys, crop, &config) {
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
            group_len = windows.len(),
            output_w = output_size.0,
            output_h = output_size.1,
            fps,
            chroma_444,
            "ScreenCaptureKit composited application capture opened"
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
            capture_rect,
            crop,
            included_windows: windows,
            included_keys: keys,
            retry_at: None,
            geometry_checked: Instant::now(),
            last_reopen_at: None,
            cursor: CursorReader::default(),
            cursor_scale,
            cursor_shown: false,
            cursor_active: false,
        })
    }

    fn start_stream(
        root: (u32, u32),
        group: &[(u32, u32)],
        crop: Option<(u32, CGRect)>,
        config: &SCStreamConfiguration,
    ) -> Result<(sck::Stream, Arc<Inbox>)> {
        let inbox = Arc::new(Inbox::default());
        let (rx, stop) = (inbox.clone(), inbox.clone());
        let stream = sck::Stream::start_window_video(
            root,
            group,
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

    fn reopen_stream(&mut self, group: &CompositedGroup) -> Result<()> {
        self.stream = None;
        self.cursor_scale = group.scale;
        let output_size = crate::host::encoder::target_size(
            group.physical_size.0,
            group.physical_size.1,
            self.max_short,
        );
        let config =
            make_stream_config(output_size, self.fps, self.pixel_format, self.chroma_444);
        let root_key = (self.target.window.window_id, self.target.window.pid);
        let keys = group.keys();
        let (stream, inbox) = Self::start_stream(root_key, &keys, group.display_crop, &config)?;
        self.config = config;
        self.output_size = output_size;
        self.capture_rect = Some(group.capture_rect);
        self.crop = group.display_crop;
        self.included_windows.clone_from(&group.windows);
        self.included_keys = keys;
        self.retry_at = None;
        self.source = super::next_source();
        self.stream = Some(stream);
        self.inbox = inbox;
        self.geometry_checked = Instant::now();
        self.last_reopen_at = Some(Instant::now());
        Ok(())
    }

    /// Synchronize the running `SCStream`'s window filter (`includingWindows`) and configuration
    /// (`sourceRect`, `width`, `height`) dynamically in-place whenever child windows, sticker
    /// panels, menus, or IME open, move, resize, or close.
    fn sync_group(&mut self, group: &CompositedGroup) -> Result<()> {
        self.cursor_scale = group.scale;
        let wanted_keys = group.keys();
        let wanted_crop = group.display_crop;
        let wanted_output = crate::host::encoder::target_size(
            group.physical_size.0,
            group.physical_size.1,
            self.max_short,
        );

        let display_changed = self.crop.map(|(id, _)| id) != wanted_crop.map(|(id, _)| id);
        if self.stream.is_none() || display_changed {
            return self.reopen_stream(group);
        }

        let filter_changed = wanted_keys != self.included_keys;
        let shadows_changed = (wanted_keys.len() <= 1) != (self.included_keys.len() <= 1);
        let crop_changed = wanted_crop != self.crop;
        let size_changed = wanted_output != self.output_size;

        if !filter_changed && !crop_changed && !size_changed && !shadows_changed {
            self.included_windows.clone_from(&group.windows);
            self.capture_rect = Some(group.capture_rect);
            self.retry_at = None;
            return Ok(());
        }

        // Membership changes (opening/closing child viewers, sticker panels, menus, IME) update
        // immediately with 0ms latency; continuous drag/resize geometry updates throttle to 60ms.
        if !filter_changed && self.geometry_checked.elapsed() < GEOMETRY_SYNC_INTERVAL {
            return Ok(());
        }
        if filter_changed && self.retry_at.is_some_and(|t| Instant::now() < t) {
            return Ok(());
        }

        let root_key = (self.target.window.window_id, self.target.window.pid);
        let in_place_res: Result<()> = (|| {
            let stream = self.stream.as_ref().expect("checked stream.is_some()");
            if filter_changed {
                stream.update_window_filter(root_key, &wanted_keys, wanted_crop)?;
            }
            if crop_changed || size_changed || shadows_changed {
                unsafe {
                    self.config.setWidth(wanted_output.0 as usize);
                    self.config.setHeight(wanted_output.1 as usize);
                    if let Some((_, rect)) = wanted_crop {
                        self.config.setSourceRect(rect);
                        self.config.setIgnoreShadowsDisplay(wanted_keys.len() <= 1);
                        self.config.setIncludeChildWindows(true);
                    }
                }
                stream.update_sync(&self.config)?;
            }
            Ok(())
        })();

        match in_place_res {
            Ok(()) => {
                if let Ok(mut st) = self.inbox.st.lock() {
                    st.sample = None;
                }
                if size_changed {
                    self.source = super::next_source();
                }
                self.output_size = wanted_output;
                self.capture_rect = Some(group.capture_rect);
                self.crop = wanted_crop;
                self.included_windows.clone_from(&group.windows);
                self.included_keys = wanted_keys;
                self.geometry_checked = Instant::now();
                self.retry_at = None;
                tracing::debug!(
                    group_len = self.included_windows.len(),
                    output_w = self.output_size.0,
                    output_h = self.output_size.1,
                    "updated composited application window stream in-place"
                );
            }
            Err(e) => {
                tracing::debug!(
                    group_len = wanted_keys.len(),
                    "in-place SCStream group update failed, reopening stream: {e:#}"
                );
                if let Err(reopen_err) = self.reopen_stream(group) {
                    tracing::warn!("unable to reopen composited application stream: {reopen_err:#}");
                    self.retry_at = Some(Instant::now() + Duration::from_millis(500));
                }
            }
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
        let snap = self.target.snapshot_cached();
        let state = snap.state;
        let mut update = CaptureUpdate::default();
        let scale = self.cursor_scale;
        let poll_global_cursor = self.target.tracks_children();
        Self::step_cursor_update(
            poll_global_cursor && state == ApplicationState::Active && snap.app_is_frontmost,
            &mut self.cursor_shown,
            &mut self.cursor_active,
            &mut self.cursor,
            |r| r.poll(scale),
            &mut update,
        );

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
            std::thread::sleep(timeout.min(Duration::from_millis(100)));
            return Ok(update);
        }
        ensure!(
            matches!(state, ApplicationState::Active | ApplicationState::Inactive),
            "window is unavailable"
        );
        let Some(group) = snap.group.as_ref() else {
            return Ok(update);
        };
        self.sync_group(group)?;

        let wait_timeout = if state == ApplicationState::Active {
            timeout.min(CURSOR_POLL * 2)
        } else {
            timeout
        };
        let sample = {
            let st = self.inbox.st.lock().unwrap();
            let (mut st, _) = self
                .inbox
                .cv
                .wait_timeout_while(st, wait_timeout, |s| {
                    s.sample.is_none() && s.stopped.is_none()
                })
                .unwrap();
            if let Some(e) = st.stopped.take() {
                drop(st);
                self.target.invalidate_cache();
                let next_state = self.target.state();
                if next_state == ApplicationState::Minimized {
                    self.stream = None;
                    return Ok(update);
                }
                if matches!(next_state, ApplicationState::Active | ApplicationState::Inactive)
                    && self
                        .last_reopen_at
                        .is_none_or(|t| t.elapsed() >= Duration::from_millis(500))
                {
                    tracing::debug!("composited SCStream stopped while app still open, scheduling reopen: {e}");
                    self.stream = None;
                    self.last_reopen_at = Some(Instant::now());
                    return Ok(update);
                }
                bail!("the system stopped the window capture ({e})");
            }
            st.sample.take()
        };

        if let Some(s) = sample {
            let frame = self.frame(&s.0).context("reading the window frame")?;
            if frame.width < 2 || frame.height < 2 {
                return Ok(update);
            }
            // Reject stale in-flight buffers queued prior to an in-place dimension change so
            // `Presented` only publishes a `capture_rect` once a matching frame is delivered.
            let size_matches = if self.crop.is_some() {
                (frame.width, frame.height) == self.output_size
            } else {
                frame.width.abs_diff(self.output_size.0) <= 2
                    && frame.height.abs_diff(self.output_size.1) <= 2
            };
            if !size_matches {
                return Ok(update);
            }
            if let Some(capture_rect) = self.capture_rect {
                let mut presented = self.target.presented.lock().unwrap();
                presented.publish_group(
                    Instant::now(),
                    self.target.window.window_id,
                    capture_rect,
                    &self.included_windows,
                );
            }
            self.target.mark_ready();
            update.frame = Some(frame);
            return Ok(update);
        }
        Ok(update)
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

impl WindowCapture {
    fn step_cursor_update(
        active_frontmost: bool,
        cursor_shown: &mut bool,
        cursor_active: &mut bool,
        cursor: &mut CursorReader,
        poll_cursor: impl FnOnce(&mut CursorReader) -> Option<super::CursorShape>,
        update: &mut CaptureUpdate,
    ) {
        if !*cursor_shown {
            update.cursor_visibility = Some(CursorVisibility::Shown);
            *cursor_shown = true;
        }
        if active_frontmost {
            *cursor_active = true;
            if let Some(shape) = poll_cursor(cursor) {
                update.cursor_shape = Some(shape);
            }
        } else if *cursor_active {
            *cursor_active = false;
            cursor.invalidate_throttle();
        }
    }
}

/// Cleanly close an independent remote `layer == 0` child window on macOS without ending the
/// parent application session:
/// 1) First press `AXCloseButton` (`AXPress`) via Accessibility;
/// 2) If the child window has no `AXCloseButton` (e.g. a borderless `预览` viewer), raise and
///    verify that exact child window is frontmost in WindowServer before synthesizing `Cmd+W`.
pub(crate) fn close_child_window(window: Window) -> bool {
    use objc2_core_graphics::{
        CGEvent, CGEventField, CGEventFlags, CGEventSource, CGEventSourceStateID,
        CGEventTapLocation,
    };

    if !desktop::user_desktop() {
        return false;
    }
    let is_closed = || {
        cg_window_info(window.window_id)
            .is_none_or(|w| !w.on_screen || w.pid != window.pid || w.layer != 0)
    };
    let Some(info) = cg_window_info(window.window_id) else {
        return true;
    };
    if !info.on_screen || info.pid != window.pid || info.layer != 0 {
        return true;
    }
    if ax_press_close_button(window, Some(&info)) {
        for _ in 0..6 {
            if is_closed() {
                return true;
            }
            std::thread::sleep(Duration::from_millis(25));
        }
    }
    let Some(info) = cg_window_info(window.window_id) else {
        return true;
    };
    if !info.on_screen || info.pid != window.pid || info.layer != 0 {
        return true;
    }
    activate_running_app(window.pid, false);
    let _ = ax_raise_and_unminimize(window, Some(&info));
    let self_pid = std::process::id();
    let mut verified_frontmost = false;
    for _ in 0..8 {
        if frontmost_app_pid() == Some(window.pid) {
            let on_screen = cg_on_screen_windows();
            let top_standard = on_screen.iter().find(|w| {
                w.on_screen
                    && w.alpha > 0.0
                    && w.pid != self_pid
                    && w.layer == 0
                    && !is_tiny_window(w)
                    && !is_non_interactive_system_overlay(w)
            });
            if top_standard
                .is_some_and(|w| w.window_id == window.window_id && w.pid == window.pid)
            {
                verified_frontmost = true;
                break;
            }
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    if !verified_frontmost {
        return is_closed();
    }
    let src = CGEventSource::new(CGEventSourceStateID::HIDSystemState);
    let post_key = |keycode: u16, down: bool, flags: CGEventFlags| {
        if let Some(ev) = CGEvent::new_keyboard_event(src.as_deref(), keycode, down) {
            let _synth = crate::host::automation::idle::begin_synthetic();
            CGEvent::set_integer_value_field(
                Some(&ev),
                CGEventField::EventSourceUserData,
                crate::host::privacy::macos::AIRHAND_INJECTED_TAG,
            );
            CGEvent::set_flags(Some(&ev), flags);
            CGEvent::post(CGEventTapLocation::HIDEventTap, Some(&ev));
        }
    };
    post_key(0x37, true, CGEventFlags::MaskCommand);
    post_key(0x0D, true, CGEventFlags::MaskCommand);
    std::thread::sleep(Duration::from_millis(12));
    post_key(0x0D, false, CGEventFlags::MaskCommand);
    post_key(0x37, false, CGEventFlags::empty());

    for _ in 0..6 {
        if is_closed() {
            return true;
        }
        std::thread::sleep(Duration::from_millis(25));
    }
    is_closed()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn drag_point_uses_cached_origin_without_querying_window_server() {
        let target = Target::new(Window::from_parts(999_999, 999_999), 1);
        let origin = LogicalRect {
            x: 100.0,
            y: 200.0,
            w: 800.0,
            h: 600.0,
        };
        let (pt, used_origin) = target.drag_point(0.5, 0.25, Some(origin)).unwrap();
        assert_eq!(used_origin, origin);
        assert!((pt.x - 499.75).abs() < 0.01);
        assert!((pt.y - 349.875).abs() < 0.01);
        assert!(target.drag_point(f32::NAN, 0.5, Some(origin)).is_none());
        assert!(target.drag_point(0.5, f32::INFINITY, Some(origin)).is_none());
    }

    #[test]
    fn sample_snapshot_ax_focus_miss_does_not_hold_cache_lock_or_deadlock() {
        let target = Target::new(Window::from_parts(42, 777), 1);
        let t0 = Instant::now();
        let (tx, rx) = std::sync::mpsc::channel();
        let worker_target = target.clone();
        std::thread::spawn(move || {
            let mut ax_queries = 0usize;
            let gen0 = worker_target.with_cache(|c| c.generation());
            let focus =
                worker_target.resolve_ax_focus_memo(gen0, t0, Some(777), 0xABCD, true, || {
                    ax_queries += 1;
                    let unlocked = worker_target.cache.try_lock().is_ok();
                    assert!(unlocked, "Target.cache mutex must NOT be held across AX query");
                    Some(true)
                });
            let cached = worker_target.resolve_ax_focus_memo(
                gen0,
                t0 + Duration::from_millis(50),
                Some(777),
                0xABCD,
                false,
                || {
                    ax_queries += 1;
                    Some(false)
                },
            );

            let stale_gen = worker_target.with_cache(|c| c.generation());
            let inflight = worker_target.resolve_ax_focus_memo(
                stale_gen,
                t0 + Duration::from_millis(60),
                Some(777),
                0xBEEF,
                false,
                || {
                    ax_queries += 1;
                    worker_target.invalidate_cache();
                    Some(false)
                },
            );
            let fresh_gen = worker_target.with_cache(|c| c.generation());
            let post_invalidate = worker_target.resolve_ax_focus_memo(
                fresh_gen,
                t0 + Duration::from_millis(70),
                Some(777),
                0xBEEF,
                false,
                || {
                    ax_queries += 1;
                    Some(true)
                },
            );
            let _ = tx.send((focus, cached, inflight, post_invalidate, ax_queries));
        });
        let (focus, cached, inflight, post_invalidate, ax_queries) = rx
            .recv_timeout(Duration::from_millis(400))
            .expect("resolve_ax_focus_memo deadlocked on Target.cache mutex");
        assert_eq!(focus, Some(true));
        assert_eq!(cached, Some(true));
        assert_eq!(inflight, Some(false));
        assert_eq!(
            post_invalidate,
            Some(true),
            "stale in-flight AX result must not poison cache after concurrent invalidate_cache()"
        );
        assert_eq!(ax_queries, 3);
    }

    #[test]
    fn inactive_application_window_never_emits_cursor_hidden() {
        let make_shape = |byte: u8| crate::host::capture::CursorShape {
            width: 2,
            height: 2,
            hot_x: 0,
            hot_y: 0,
            rgba: vec![byte; 16],
        };
        let t0 = Instant::now();
        let mut shown = false;
        let mut active = false;
        let mut reader = CursorReader::default();
        let mut fetch_calls = 0usize;

        let mut u1 = CaptureUpdate::default();
        WindowCapture::step_cursor_update(
            true,
            &mut shown,
            &mut active,
            &mut reader,
            |r| {
                r.poll_at_with(t0, || {
                    fetch_calls += 1;
                    Some(make_shape(0x11))
                })
            },
            &mut u1,
        );
        assert_eq!(u1.cursor_visibility, Some(CursorVisibility::Shown));
        assert_eq!(u1.cursor_shape.as_ref().map(|s| s.rgba[0]), Some(0x11));
        assert_eq!(fetch_calls, 1);
        assert!(shown && active);

        let mut u2 = CaptureUpdate::default();
        WindowCapture::step_cursor_update(
            true,
            &mut shown,
            &mut active,
            &mut reader,
            |r| {
                r.poll_at_with(t0 + Duration::from_millis(10), || {
                    fetch_calls += 1;
                    Some(make_shape(0x22))
                })
            },
            &mut u2,
        );
        assert!(u2.cursor_visibility.is_none());
        assert!(u2.cursor_shape.is_none());
        assert_eq!(fetch_calls, 1);

        let mut u3 = CaptureUpdate::default();
        WindowCapture::step_cursor_update(
            false,
            &mut shown,
            &mut active,
            &mut reader,
            |r| {
                r.poll_at_with(t0 + Duration::from_millis(20), || {
                    fetch_calls += 1;
                    Some(make_shape(0x33))
                })
            },
            &mut u3,
        );
        assert!(
            u3.cursor_visibility.is_none(),
            "remote application inactivity must not touch cursor_visibility or report Hidden"
        );
        assert!(u3.cursor_shape.is_none());
        assert_eq!(fetch_calls, 1);
        assert!(shown && !active);

        let mut u4 = CaptureUpdate::default();
        WindowCapture::step_cursor_update(
            true,
            &mut shown,
            &mut active,
            &mut reader,
            |r| {
                r.poll_at_with(t0 + Duration::from_millis(30), || {
                    fetch_calls += 1;
                    Some(make_shape(0x44))
                })
            },
            &mut u4,
        );
        assert!(u4.cursor_visibility.is_none());
        assert_eq!(u4.cursor_shape.as_ref().map(|s| s.rgba[0]), Some(0x44));
        assert_eq!(fetch_calls, 2);
        assert!(shown && active);
    }

    #[test]
    fn macos_host_support_and_window_listing_smoke() {
        assert!(supported(), "macOS 12.3+ must report supported()");
        let windows = list();
        assert!(windows.len() <= MAX_WINDOWS);
        for (w, info) in &windows {
            assert_ne!(w.pid(), std::process::id());
            assert!(!info.title.trim().is_empty());
            assert!(info.width >= 2 && info.width.is_multiple_of(2));
            assert!(info.height >= 2 && info.height.is_multiple_of(2));
        }
    }

    #[test]
    fn list_retains_stage_manager_strip_and_offscreen_untitled_apps_while_rejecting_noise() {
        use objc2_core_foundation::CGSize;

        let self_pid = 99999;
        let displays = [DisplayRect {
            id: 3,
            bounds: LogicalRect {
                x: 0.0,
                y: 0.0,
                w: 1920.0,
                h: 1080.0,
            },
            scale: 2.0,
            primary: true,
        }];
        let cg = |wid: u32,
                  pid: u32,
                  on_screen: bool,
                  owner: &str,
                  name: &str,
                  (x, y, w, h): (f64, f64, f64, f64)| CgWindowInfo {
            window_id: wid,
            pid,
            layer: 0,
            owner: owner.into(),
            name: name.into(),
            bounds: LogicalRect { x, y, w, h },
            alpha: 1.0,
            on_screen,
        };
        let sck_win = |wid: u32,
                       on_screen: bool,
                       owner: &str,
                       title: &str,
                       (x, y, w, h): (f64, f64, f64, f64)| sck::ShareableWindow {
            window_id: wid,
            title: title.into(),
            owner: owner.into(),
            layer: 0,
            frame: CGRect {
                origin: CGPoint { x, y },
                size: CGSize {
                    width: w,
                    height: h,
                },
            },
            on_screen,
        };

        // Center-stage active app
        let cursor = cg(100, 1001, true, "Cursor", "airhand", (220., 60., 1520., 920.));
        // Stage Manager left-strip open apps paired with WindowManager containers (mac-xiling ground truth!)
        let wm_clash = cg(725, 670, true, "WindowManager", "", (6., 493., 123., 100.));
        let clash_strip = cg(201, 2001, true, "Clash Verge", "", (6., 493., 123., 100.));
        let wm_qq = cg(726, 670, true, "WindowManager", "", (15., 768., 153., 150.));
        let qq_strip = cg(202, 2002, true, "QQ", "QQ", (15., 768., 153., 150.));
        let wm_feishu = cg(727, 670, true, "WindowManager", "", (-17., 420., 66., 82.));
        let feishu_strip = cg(203, 2003, true, "飞书", "", (-17., 420., 66., 82.));

        // Noise that MUST be rejected:
        let menubar_proxy = cg(49509, 2002, true, "QQ", "", (0., 0., 1920., 30.));
        let sharing_pill = cg(51234, 2002, true, "QQ", "Window Sharing", (228., 64., 46., 24.));
        let dock_helper_54 = cg(52001, 3001, true, "Helper", "", (0., 580., 54., 54.));
        let dock_helper_64 = cg(52002, 3002, true, "Helper64", "", (0., 580., 64., 64.));
        let parking_1x1 = cg(37877, 2002, true, "QQ", "", (960., 476., 1., 1.));

        // Off-screen (`on_screen == false`) untitled WeChat in background Stage / Desktop-2 / Cmd+H / minimized
        let wechat_offscreen = cg(39112, 4001, false, "微信", "", (396., 110., 1433., 823.));
        // Off-screen closed `orderOut:` blank QQ pool shell (NOT in AXWindows) -> MUST be rejected!
        let qq_closed_pool = cg(40000, 2002, false, "QQ", "", (560., 240., 800., 600.));

        let on_screen = vec![
            sharing_pill.clone(),
            menubar_proxy.clone(),
            dock_helper_54.clone(),
            dock_helper_64.clone(),
            parking_1x1.clone(),
            cursor.clone(),
            wm_clash,
            clash_strip.clone(),
            wm_qq,
            qq_strip.clone(),
            wm_feishu,
            feishu_strip.clone(),
        ];

        let sck_windows = vec![
            sck_win(100, true, "Cursor", "airhand", (220., 60., 1520., 920.)),
            // Clash Verge SCK frame still reports strip size; AX recovers 980x660!
            sck_win(201, true, "Clash Verge", "Clash Verge", (6., 493., 123., 100.)),
            // QQ SCK frame reports pre-strip full size 1572x859!
            sck_win(202, true, "QQ", "QQ", (234., 221., 1572., 859.)),
            // Feishu strip has neither SCK nor AX full size -> falls back cleanly to 1120x740 (@2x = 2240x1480)!
            sck_win(203, true, "飞书", "", (-17., 420., 66., 82.)),
            sck_win(49509, true, "QQ", "", (0., 0., 1920., 30.)),
            sck_win(52002, true, "Helper64", "", (0., 580., 64., 64.)),
            sck_win(39112, false, "微信", "", (396., 110., 1433., 823.)),
            sck_win(40000, false, "QQ", "", (560., 240., 800., 600.)),
        ];

        let listed = collect_listable_windows(
            &on_screen,
            &sck_windows,
            &displays,
            self_pid,
            &HashMap::new(),
            |wid| match wid {
                39112 => Some(wechat_offscreen.clone()),
                40000 => Some(qq_closed_pool.clone()),
                _ => None,
            },
            |_| None,
            |w| match w.window_id {
                39112 => Some(true), // Active WeChat standard window in AXWindows
                40000 => Some(false), // Closed orderOut: pool shell absent from AXWindows
                _ => Some(false),
            },
            |w| match w.window_id {
                201 => Some(LogicalRect {
                    x: 340.0,
                    y: 180.0,
                    w: 980.0,
                    h: 660.0,
                }),
                _ => None,
            },
        );

        let summary: Vec<(u32, String, u32, u32)> = listed
            .into_iter()
            .map(|(w, app)| (w.id(), app.title, app.width, app.height))
            .collect();
        assert_eq!(
            summary,
            vec![
                (100, "Cursor — airhand".into(), 3040, 1840),
                (201, "Clash Verge".into(), 1960, 1320),
                (202, "QQ".into(), 3144, 1718),
                (203, "飞书".into(), 2240, 1480),
                (39112, "微信".into(), 2866, 1646),
            ]
        );
    }
}
