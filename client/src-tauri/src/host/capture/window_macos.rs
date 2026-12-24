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
use objc2::rc::{Retained, autoreleasepool};
use objc2_app_kit::{NSApplicationActivationOptions, NSRunningApplication, NSWindow, NSWorkspace};
use objc2_core_foundation::{
    CFArray, CFDictionary, CFNumber, CFRetained, CFString, CGPoint, CGRect,
};
use objc2_core_graphics::{
    CGDisplayBounds, kCGColorSpaceSRGB, kCGDisplayStreamYCbCrMatrix_ITU_R_709_2,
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
/// 检查窗口尺寸变化与屏幕缩放变化的间隔
const RESIZE_CHECK: Duration = Duration::from_millis(150);
/// 远程应用活跃态轮询系统光标形状的间隔
const CURSOR_POLL: Duration = Duration::from_millis(50);

const K_CG_WINDOW_LIST_OPTION_ON_SCREEN_ONLY: u32 = 1 << 0;
const K_CG_WINDOW_LIST_OPTION_INCLUDING_WINDOW: u32 = 1 << 3;
const K_CG_WINDOW_LIST_EXCLUDE_DESKTOP_ELEMENTS: u32 = 1 << 4;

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

    pub(crate) fn id(self) -> u32 {
        self.window_id
    }

    fn describe_info(self, id: u32, info: &CgWindowInfo) -> Option<AppWindow> {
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

    fn capture_geometry_info(self, info: &CgWindowInfo) -> Option<CaptureGeometry> {
        if info.pid != self.pid || info.layer != 0 || info.bounds.w <= 0.0 || info.bounds.h <= 0.0 {
            return None;
        }
        let screens = macos::displays();
        let displays = display_rects_from(&screens);
        let scale = scale_for_rect(info.bounds, &displays);
        let size = even_physical_size(info.bounds.w, info.bounds.h, scale)?;
        let crop = if info.on_screen && objc2::available!(macos = 14.2) {
            displays.iter().zip(&screens).find_map(|(d, screen)| {
                info.bounds
                    .local_crop(d.bounds)
                    .map(|rect| (screen.id, rect))
            })
        } else {
            None
        };
        Some((size, crop, scale))
    }

    fn capture_geometry(self) -> Option<CaptureGeometry> {
        let info = cg_window_info(self.window_id)?;
        self.capture_geometry_info(&info)
    }
}

type CaptureGeometry = ((u32, u32), Option<(u32, CGRect)>, f64);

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
        } else if !sw.owner.trim().is_empty() {
            sw.owner.as_str()
        } else {
            ""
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

// ───────────────────────────── Target ─────────────────────────────

#[derive(Default)]
struct TargetScope {
    generation: u64,
    popups: PopupScope,
    children: ChildScope,
}

fn is_click_through_child_overlay(
    on_screen: &[CgWindowInfo],
    idx: usize,
    self_pid: u32,
) -> bool {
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

pub(crate) struct Target {
    pub(crate) source: u64,
    pub(crate) window: Window,
    pub(crate) id: u32,
    ready: AtomicBool,
    scope: Mutex<TargetScope>,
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
            id,
            ready: false.into(),
            scope: Mutex::new(TargetScope::default()),
            presented: Mutex::new(Presented::default()),
            cache: Mutex::new(TargetCache::default()),
            closed: false.into(),
            failed: false.into(),
        })
    }

    pub(crate) fn active_window(&self) -> Window {
        self.scope.lock().unwrap().children.active_window(self.window)
    }

    fn drop_child(&self, child: Window) {
        if child == self.window {
            return;
        }
        {
            let mut scope = self.scope.lock().unwrap();
            scope.children.drop_window(child);
            scope.popups.clear();
            scope.generation = scope.generation.wrapping_add(1);
        }
        self.invalidate_cache();
    }

    /// 在作用域内访问 `TargetCache` 并立即释放锁，从结构上杜绝 `MutexGuard` 临时量跨 `match` 分支或跨进程 IPC 存活。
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

    pub(crate) fn arm_pointer_interaction(&self, anchor: CGPoint) {
        let on_screen = cg_on_screen_windows();
        let now = Instant::now();
        {
            let mut scope = self.scope.lock().unwrap();
            scope.generation = scope.generation.wrapping_add(1);
            scope.children.arm(now, self.window, &on_screen);
            scope.popups.arm_pointer(now, anchor, &on_screen);
        }
        self.invalidate_cache();
    }

    pub(crate) fn extend_child_interaction(&self) {
        let mut scope = self.scope.lock().unwrap();
        scope.generation = scope.generation.wrapping_add(1);
        scope.children.extend(Instant::now());
    }

    pub(crate) fn arm_key_interaction(&self, expect_ime: bool, allow_child: bool) {
        let now = Instant::now();
        {
            let mut scope = self.scope.lock().unwrap();
            let ime_reusable = !expect_ime
                || scope.popups.trigger.is_some_and(|(t, a)| {
                    a.is_none() && now.saturating_duration_since(t) < Duration::from_secs(30)
                });
            let child_reusable = !allow_child || scope.children.is_armed(now);
            if ime_reusable && child_reusable {
                scope.generation = scope.generation.wrapping_add(1);
                if expect_ime {
                    scope.popups.arm(now, None);
                }
                if allow_child {
                    scope.children.extend(now);
                }
                return;
            }
        }
        let on_screen = cg_on_screen_windows();
        let now = Instant::now();
        {
            let mut scope = self.scope.lock().unwrap();
            scope.generation = scope.generation.wrapping_add(1);
            if allow_child {
                scope.children.arm(now, self.window, &on_screen);
            }
            if expect_ime {
                let ime_reusable = scope.popups.trigger.is_some_and(|(t, a)| {
                    a.is_none() && now.saturating_duration_since(t) < Duration::from_secs(30)
                });
                if ime_reusable {
                    scope.popups.arm(now, None);
                } else {
                    scope.popups.clear();
                    scope.popups.existing = on_screen
                        .iter()
                        .filter(|w| w.alpha > 0. && w.bounds.w >= 16. && w.bounds.h >= 12.)
                        .map(|w| w.window_id)
                        .collect();
                    scope.popups.arm(now, None);
                }
            }
        }
        self.invalidate_cache();
    }

    fn sample_snapshot(&self, force_ax: bool) -> CachedSnapshot {
        let cache_gen = self.with_cache(|c| c.generation());
        let sampled_at = Instant::now();
        let empty = Arc::from(Vec::<CgWindowInfo>::new());
        let make = |state, active_window, target_info, on_screen_windows, frontmost_pid| {
            let snap = CachedSnapshot {
                captured_at: sampled_at,
                state,
                active_window,
                target_info,
                on_screen_windows,
                frontmost_pid,
            };
            self.with_cache(|c| c.store_snapshot(cache_gen, snap.clone()));
            snap
        };
        if !desktop::user_desktop() {
            return make(ApplicationState::Locked, self.window, None, empty, None);
        }
        if self.closed.load(Ordering::Acquire) {
            return make(ApplicationState::Closed, self.window, None, empty, None);
        }
        let Some(root_info) = cg_window_info(self.window.window_id) else {
            self.scope.lock().unwrap().children.clear();
            return make(ApplicationState::Closed, self.window, None, empty, None);
        };
        if root_info.pid != self.window.pid || root_info.layer != 0 {
            self.scope.lock().unwrap().children.clear();
            return make(
                ApplicationState::Closed,
                self.window,
                Some(root_info),
                empty,
                None,
            );
        }
        if self.failed.load(Ordering::Acquire) {
            return make(
                ApplicationState::Failed,
                self.window,
                Some(root_info),
                empty,
                None,
            );
        }
        let has_children_or_armed = {
            let scope = self.scope.lock().unwrap();
            scope.children.has_children() || scope.children.is_armed(sampled_at)
        };
        // macOS 上被其他应用遮挡的同空间窗口仍保持 kCGWindowIsOnscreen == true；
        // 最小化到 Dock、应用隐藏（Cmd+H）或位于其他空间时为 false。
        if !root_info.on_screen && !has_children_or_armed {
            return make(
                ApplicationState::Minimized,
                self.window,
                Some(root_info),
                empty,
                None,
            );
        }

        let self_pid = std::process::id();
        let mut on_screen = cg_on_screen_windows();
        let mut front_pid = frontmost_app_pid();

        // Reconcile top-level child/viewer stack without holding TargetScope mutex across IPC.
        let (armed_clone, unarmed_out) = {
            let mut scope = self.scope.lock().unwrap();
            if scope.children.is_armed(sampled_at) {
                (Some((scope.generation, scope.children.clone())), None)
            } else {
                let prev = scope.children.active_window(self.window);
                let out = scope.children.reconcile(
                    sampled_at,
                    self.window,
                    &on_screen,
                    self_pid,
                    |_| false,
                    |_, _| false,
                );
                if out.active != prev {
                    scope.popups.clear();
                    scope.generation = scope.generation.wrapping_add(1);
                }
                (None, Some(out))
            }
        };
        let outcome = if let Some((saved_gen, mut cloned)) = armed_clone {
            let prev = cloned.active_window(self.window);
            let out = cloned.reconcile(
                sampled_at,
                self.window,
                &on_screen,
                self_pid,
                |cand_pid| same_app_bundle(self.window.pid, cand_pid),
                |_, idx| !is_click_through_child_overlay(&on_screen, idx, self_pid),
            );
            let mut scope = self.scope.lock().unwrap();
            if scope.generation == saved_gen {
                if out.active != prev {
                    scope.popups.clear();
                    scope.generation = scope.generation.wrapping_add(1);
                }
                scope.children = cloned;
                out
            } else if out.active != prev && out.popped_from.is_none() {
                scope.children = cloned;
                scope.popups.clear();
                scope.generation = scope.generation.wrapping_add(1);
                out
            } else {
                ReconcileOutcome {
                    active: scope.children.active_window(self.window),
                    popped_from: None,
                }
            }
        } else {
            unarmed_out.unwrap_or(ReconcileOutcome {
                active: self.window,
                popped_from: None,
            })
        };

        let active_win = outcome.active;
        if let Some(popped) = outcome.popped_from
            && (front_pid == Some(active_win.pid) || front_pid == Some(popped.pid))
        {
            let needs_raise = front_pid != Some(active_win.pid)
                || on_screen
                    .iter()
                    .take_while(|w| !(w.window_id == active_win.window_id && w.pid == active_win.pid))
                    .any(|w| w.pid == active_win.pid && w.layer == 0 && !is_tiny_window(w));
            if needs_raise {
                let hint = on_screen
                    .iter()
                    .find(|w| w.window_id == active_win.window_id && w.pid == active_win.pid);
                let _ = ax_raise_and_unminimize(active_win, hint);
                on_screen = cg_on_screen_windows();
                front_pid = frontmost_app_pid();
            }
        }

        let Some(info) = on_screen
            .iter()
            .find(|w| w.window_id == active_win.window_id && w.pid == active_win.pid)
            .cloned()
        else {
            return make(
                ApplicationState::Minimized,
                self.window,
                Some(root_info),
                empty,
                None,
            );
        };

        let topo_fp = same_pid_window_topology_fingerprint(&on_screen, active_win);
        let focus = self.resolve_ax_focus_memo_for(
            active_win.pid,
            cache_gen,
            sampled_at,
            front_pid,
            topo_fp,
            force_ax,
            || ax_is_target_active_window(active_win, &info),
        );
        let ax_active = focus == Some(true);
        {
            let mut scope = self.scope.lock().unwrap();
            let now = Instant::now();
            if scope
                .popups
                .prepare(sampled_at, &on_screen, focus != Some(false), ax_active)
            {
                let popups: Vec<_> = on_screen
                    .iter()
                    .take_while(|w| w.window_id != info.window_id)
                    .filter(|w| scope.popups.accepts(now, &info, w, w.pid != info.pid))
                    .filter(|w| w.pid == info.pid || system_ime(w.pid))
                    .take(4)
                    .map(|w| Popup {
                        id: w.window_id,
                        pid: w.pid,
                        bounds: w.bounds,
                    })
                    .collect();
                if scope.popups.visible != popups {
                    tracing::debug!(
                        parent = info.window_id,
                        count = popups.len(),
                        "application overlay membership changed"
                    );
                    scope.popups.visible = popups;
                }
            }
        }
        let state = classify_active_state(
            &on_screen,
            active_win.window_id,
            active_win.pid,
            info.bounds,
            self_pid,
            front_pid,
            ax_active,
        );
        make(
            state,
            active_win,
            Some(info),
            Arc::from(on_screen),
            front_pid,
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
                active_window: self.window,
                target_info: None,
                on_screen_windows: Arc::from(Vec::new()),
                frontmost_pid: None,
            };
        }
        if self.failed.load(Ordering::Acquire) {
            return CachedSnapshot {
                captured_at: Instant::now(),
                state: ApplicationState::Failed,
                active_window: self.window,
                target_info: None,
                on_screen_windows: Arc::from(Vec::new()),
                frontmost_pid: None,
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
        let info = snap.target_info.as_ref()?;
        snap.active_window
            .describe_info(self.id, info)
            .or_else(|| {
                (snap.active_window != self.window)
                    .then(|| cg_window_info(self.window.window_id))
                    .flatten()
                    .and_then(|root_info| self.window.describe_info(self.id, &root_info))
            })
    }

    /// 仅在用户明确选择、还原或点击激活时尝试，不持续抢占前台。
    pub(crate) fn activate(&self) {
        self.invalidate_cache();
        if !desktop::user_desktop() {
            return;
        }
        let active = self.active_window();
        let (win_to_raise, cg) = match cg_window_info(active.window_id) {
            Some(cg)
                if cg.pid == active.pid
                    && cg.layer == 0
                    && (active == self.window || cg.on_screen) =>
            {
                (active, cg)
            }
            _ => {
                if active != self.window {
                    self.drop_child(active);
                }
                let Some(cg) = cg_window_info(self.window.window_id) else {
                    return;
                };
                if cg.pid != self.window.pid || cg.layer != 0 {
                    return;
                }
                (self.window, cg)
            }
        };
        let pid = win_to_raise.pid as libc::pid_t;
        let minimized = !cg.on_screen;
        autoreleasepool(|_| {
            let app = NSRunningApplication::runningApplicationWithProcessIdentifier(pid);
            if let Some(app) = app.as_deref()
                && app.isHidden()
            {
                let _ = app.unhide();
            }
            let raised = ax_raise_and_unminimize(win_to_raise, Some(&cg));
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
        self.invalidate_cache();
    }

    /// 拖拽期间（`held_buttons != 0`）直接按按下时捕获并校验过的窗口矩形换算坐标（0 主线程派发、0 AX IPC）。
    pub(crate) fn drag_point(
        &self,
        norm_x: f32,
        norm_y: f32,
        drag_origin: Option<LogicalRect>,
    ) -> Option<(CGPoint, LogicalRect)> {
        let origin = drag_origin
            .or_else(|| self.snapshot_cached().target_info.map(|info| info.bounds))?;
        let pt = map_normalized_point(origin, norm_x, norm_y)?;
        Some((pt, origin))
    }

    /// 悬停 `MouseMove` / `Wheel` 快速坐标校验：
    /// * 复用共享 `100ms` 快照；
    /// * 目标在前台且无非排除上层重叠窗时直接放行（0 主线程派发）；
    /// * 存在上层重叠窗（如全屏透明水印）时按 `24×24 pt` 网格 + `120ms` TTL 缓存 AppKit 命中结果。
    pub(crate) fn point_fast(&self, norm_x: f32, norm_y: f32) -> Option<(CGPoint, LogicalRect)> {
        if !norm_x.is_finite() || !norm_y.is_finite() {
            return None;
        }
        let snap = self.snapshot_cached();
        let active_win = snap.active_window;
        let target_win = snap
            .on_screen_windows
            .iter()
            .find(|w| w.window_id == active_win.window_id && w.pid == active_win.pid)?;
        let origin = target_win.bounds;
        let pt = map_normalized_point(origin, norm_x, norm_y)?;
        let now = Instant::now();
        let decision = {
            let frame = self.presented.lock().unwrap();
            if !frame.matches_surface(active_win.window_id, target_win.bounds, false) {
                return None;
            }
            let visible = self.scope.lock().unwrap().popups.visible.clone();
            frame.classify_point(
                pt,
                now,
                &visible,
                active_win.pid,
                snap.frontmost_pid,
                &snap.on_screen_windows,
            )
        };
        let self_pid = std::process::id();
        match decision {
            PopupHitDecision::BlockStale => None,
            PopupHitDecision::HitPopup(popup) => {
                let fp = upper_overlay_fingerprint(
                    &snap.on_screen_windows,
                    popup.id,
                    popup.pid,
                    popup.bounds,
                    self_pid,
                );
                if let Some(allowed) = self.with_cache(|c| c.lookup_hit(now, pt, popup.id, fp)) {
                    return allowed.then_some((pt, origin));
                }
                let cocoa = cg_to_cocoa_point(pt, primary_display_height())?;
                let overlays: Vec<_> = snap
                    .on_screen_windows
                    .iter()
                    .filter(|w| is_airhand_overlay_window(w, self_pid))
                    .map(|w| w.window_id)
                    .collect();
                let top = run_on_main_for_hit_test(move |mtm| {
                    step_appkit_hit_test(&overlays, |below| {
                        NSWindow::windowNumberAtPoint_belowWindowWithWindowNumber(cocoa, below, mtm)
                    })
                })?;
                let allowed = top == AppKitHit::Window(popup.id);
                self.with_cache(|c| c.store_hit(now, pt, popup.id, fp, allowed));
                allowed.then_some((pt, origin))
            }
            PopupHitDecision::FallbackToMain => {
                if snap.frontmost_pid == Some(active_win.pid)
                    && !has_overlapping_upper_blocker(
                        &snap.on_screen_windows,
                        active_win.window_id,
                        active_win.pid,
                        self_pid,
                        pt,
                    )
                {
                    return Some((pt, origin));
                }
                let fp = upper_overlay_fingerprint(
                    &snap.on_screen_windows,
                    active_win.window_id,
                    active_win.pid,
                    target_win.bounds,
                    self_pid,
                );
                if let Some(allowed) =
                    self.with_cache(|c| c.lookup_hit(now, pt, active_win.window_id, fp))
                {
                    return allowed.then_some((pt, origin));
                }
                let allowed = appkit_hit_test(
                    &snap.on_screen_windows,
                    active_win.window_id,
                    active_win.pid,
                    target_win.bounds,
                    self_pid,
                    pt,
                );
                self.with_cache(|c| c.store_hit(now, pt, active_win.window_id, fp, allowed));
                allowed.then_some((pt, origin))
            }
        }
    }

    /// 在注入线程上实时换算目标窗口逻辑坐标并执行真实 WindowServer / AppKit 命中校验。
    /// 透明 click-through 覆盖层（如企业水印/应用内水印）自动穿透，真实交互遮挡仍返回 `None`，杜绝点穿。
    pub(crate) fn point(
        &self,
        norm_x: f32,
        norm_y: f32,
        drag: Option<LogicalRect>,
    ) -> Option<(CGPoint, LogicalRect)> {
        if !norm_x.is_finite() || !norm_y.is_finite() {
            return None;
        }
        let active_win = self.active_window();
        let windows = cg_on_screen_windows();
        let target_win = windows
            .iter()
            .find(|w| w.window_id == active_win.window_id && w.pid == active_win.pid)?;
        let origin = drag.unwrap_or(target_win.bounds);
        let pt = map_normalized_point(origin, norm_x, norm_y)?;
        let decision = {
            let frame = self.presented.lock().unwrap();
            if !frame.matches_surface(active_win.window_id, target_win.bounds, drag.is_some()) {
                return None;
            }
            let visible = self.scope.lock().unwrap().popups.visible.clone();
            frame.classify_point(
                pt,
                Instant::now(),
                &visible,
                active_win.pid,
                frontmost_app_pid(),
                &windows,
            )
        };
        match decision {
            PopupHitDecision::BlockStale => None,
            PopupHitDecision::HitPopup(popup) => {
                let cocoa = cg_to_cocoa_point(pt, primary_display_height())?;
                let overlays: Vec<_> = windows
                    .iter()
                    .filter(|w| is_airhand_overlay_window(w, std::process::id()))
                    .map(|w| w.window_id)
                    .collect();
                let top = run_on_main_for_hit_test(move |mtm| {
                    step_appkit_hit_test(&overlays, |below| {
                        NSWindow::windowNumberAtPoint_belowWindowWithWindowNumber(cocoa, below, mtm)
                    })
                })?;
                (top == AppKitHit::Window(popup.id)).then_some((pt, origin))
            }
            PopupHitDecision::FallbackToMain => appkit_hit_test(
                &windows,
                active_win.window_id,
                active_win.pid,
                target_win.bounds,
                std::process::id(),
                pt,
            )
            .then_some((pt, origin)),
        }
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
    captured_window: Window,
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
    cursor: CursorReader,
    cursor_scale: f64,
    cursor_shown: bool,
    cursor_active: bool,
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
        let captured_window = target.active_window();
        let pixel_format = if chroma_444 {
            kCVPixelFormatType_32BGRA
        } else {
            kCVPixelFormatType_420YpCbCr8BiPlanarFullRange
        };
        let (raw_size, crop, cursor_scale) = captured_window
            .capture_geometry()
            .unwrap_or(((64, 64), None, 1.0));
        let output_size = crate::host::encoder::target_size(raw_size.0, raw_size.1, max_short);
        let config = make_stream_config(output_size, fps, pixel_format, chroma_444);
        let (stream, inbox) = match Self::start_stream(captured_window, &[], crop, &config) {
            Ok((s, inbox)) => (Some(s), inbox),
            Err(e) if state == ApplicationState::Minimized => {
                tracing::debug!(
                    wid = captured_window.window_id,
                    "deferring SCStream start while window is minimized: {e:#}"
                );
                (None, Arc::new(Inbox::default()))
            }
            Err(e) => return Err(e),
        };
        tracing::info!(
            wid = captured_window.window_id,
            pid = captured_window.pid,
            output_w = output_size.0,
            output_h = output_size.1,
            fps,
            chroma_444,
            "ScreenCaptureKit window capture opened"
        );
        Ok(Self {
            target,
            captured_window,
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
            cursor: CursorReader::default(),
            cursor_scale,
            cursor_shown: false,
            cursor_active: false,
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

    fn reopen_stream_for(&mut self, window: Window, info: Option<&CgWindowInfo>) -> Result<()> {
        self.stream = None;
        let matching_info = info.filter(|i| i.window_id == window.window_id && i.pid == window.pid);
        let geom = matching_info
            .and_then(|i| window.capture_geometry_info(i))
            .or_else(|| window.capture_geometry());
        let (raw_size, crop, scale) = geom.unwrap_or((self.output_size, None, self.cursor_scale));
        self.cursor_scale = scale;
        let output_size =
            crate::host::encoder::target_size(raw_size.0, raw_size.1, self.max_short);
        self.config =
            make_stream_config(output_size, self.fps, self.pixel_format, self.chroma_444);
        self.output_size = output_size;
        let (stream, inbox) = Self::start_stream(window, &[], crop, &self.config)?;
        self.captured_window = window;
        self.crop = crop;
        self.included.clear();
        self.retry_at = None;
        self.source = super::next_source();
        self.stream = Some(stream);
        self.inbox = inbox;
        self.size_checked = Instant::now();
        Ok(())
    }

    fn reopen_or_fallback(&mut self, desired: Window, info: Option<&CgWindowInfo>) -> Result<()> {
        match self.reopen_stream_for(desired, info) {
            Ok(()) => Ok(()),
            Err(e) if desired != self.target.window => {
                tracing::debug!(
                    wid = desired.window_id,
                    "child window capture unavailable, falling back to root window: {e:#}"
                );
                self.target.drop_child(desired);
                self.reopen_stream_for(self.target.window, None)
            }
            Err(e) => Err(e),
        }
    }

    fn sync_popups(&mut self, info: Option<&CgWindowInfo>, active: bool) -> Result<()> {
        let Some((display, parent_crop)) = self.crop else {
            return Ok(());
        };
        let wanted = if active {
            self.target.scope.lock().unwrap().popups.visible.clone()
        } else {
            Vec::new()
        };
        if self.included == wanted {
            self.retry_at = None;
            return Ok(());
        }
        if self.included.is_empty() && self.retry_at.is_some_and(|t| Instant::now() < t) {
            return Ok(());
        }
        let keys: Vec<_> = wanted.iter().map(|p| (p.id, p.pid)).collect();
        let cur_win = self.captured_window;
        // 优先在当前 SCStream 上原地 updateContentFilter，避免弹窗/IME 开关时撕裂重建采集流。
        if let Some(stream) = &self.stream {
            match stream.update_window_filter(
                (cur_win.window_id, cur_win.pid),
                &keys,
                Some((display, parent_crop)),
            ) {
                Ok(()) => {
                    if let Ok(mut st) = self.inbox.st.lock() {
                        st.sample = None;
                    }
                    self.included = wanted;
                    self.retry_at = None;
                    tracing::debug!(count = keys.len(), "updated application window group in-place");
                    return Ok(());
                }
                Err(e) => {
                    tracing::debug!(
                        count = keys.len(),
                        "in-place SCStream filter update failed, falling back to stream restart: {e:#}"
                    );
                }
            }
        }
        let config =
            make_stream_config(self.output_size, self.fps, self.pixel_format, self.chroma_444);
        match Self::start_stream(
            cur_win,
            &keys,
            Some((display, parent_crop)),
            &config,
        ) {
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
                    self.reopen_or_fallback(cur_win, info)?;
                }
                tracing::warn!("unable to include application popup: {e:#}");
                self.retry_at = Some(Instant::now() + Duration::from_secs(1));
            }
        }
        Ok(())
    }

    fn sync_window_size(&mut self, info: Option<&CgWindowInfo>) -> Result<()> {
        if self.size_checked.elapsed() < RESIZE_CHECK {
            return Ok(());
        }
        self.size_checked = Instant::now();
        let cur_win = self.captured_window;
        let matching_info =
            info.filter(|i| i.window_id == cur_win.window_id && i.pid == cur_win.pid);
        let Some(((phys_w, phys_h), crop, scale)) = matching_info
            .and_then(|i| cur_win.capture_geometry_info(i))
            .or_else(|| cur_win.capture_geometry())
        else {
            return Ok(());
        };
        self.cursor_scale = scale;
        // A new stream gives the new geometry its own inbox, including during a move.
        if self.crop != crop {
            return self.reopen_or_fallback(cur_win, info);
        }
        let next_size = crate::host::encoder::target_size(phys_w, phys_h, self.max_short);
        if next_size == self.output_size {
            return Ok(());
        }
        tracing::debug!(
            wid = cur_win.window_id,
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
                wid = cur_win.window_id,
                "SCStream window resize update failed, reopening stream: {e:#}"
            );
            self.reopen_or_fallback(cur_win, info)?;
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
        Self::step_cursor_update(
            state == ApplicationState::Active
                && snap.frontmost_pid == Some(snap.active_window.pid),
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
        if self.stream.is_none() || snap.active_window != self.captured_window {
            self.reopen_or_fallback(snap.active_window, snap.target_info.as_ref())?;
        } else {
            self.sync_window_size(snap.target_info.as_ref())?;
        }
        self.sync_popups(snap.target_info.as_ref(), state == ApplicationState::Active)?;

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
                let stopped_win = self.captured_window;
                self.target.invalidate_cache();
                let next_state = self.target.state();
                let next_win = self.target.active_window();
                if next_state == ApplicationState::Minimized {
                    self.stream = None;
                    return Ok(update);
                }
                if stopped_win != self.target.window || next_win != stopped_win {
                    if next_win == stopped_win {
                        self.target.drop_child(stopped_win);
                    }
                    self.stream = None;
                    return Ok(update);
                }
                bail!("the system stopped the window capture ({e})");
            }
            st.sample.take()
        };

        if let Some(s) = sample {
            let cur_win = self.captured_window;
            let bounds = if let Some((id, crop)) = self.crop {
                let display = CGDisplayBounds(id);
                let monitor = LogicalRect {
                    x: display.origin.x,
                    y: display.origin.y,
                    w: display.size.width,
                    h: display.size.height,
                };
                let matched = snap
                    .target_info
                    .as_ref()
                    .filter(|i| {
                        i.window_id == cur_win.window_id
                            && i.pid == cur_win.pid
                            && i.bounds.matches_crop(monitor, crop)
                    })
                    .map(|i| i.bounds)
                    .or_else(|| {
                        let live = cg_window_info(cur_win.window_id)?;
                        (live.pid == cur_win.pid && live.bounds.matches_crop(monitor, crop))
                            .then_some(live.bounds)
                    });
                let Some(bounds) = matched else {
                    return Ok(update);
                };
                Some(bounds)
            } else {
                None
            };
            let frame = self.frame(&s.0).context("reading the window frame")?;
            if frame.width < 2 || frame.height < 2 {
                return Ok(update);
            }
            if !self.included.is_empty()
                && (state != ApplicationState::Active
                    || self.target.scope.lock().unwrap().popups.visible != self.included)
            {
                self.sync_popups(snap.target_info.as_ref(), state == ApplicationState::Active)?;
                return Ok(update);
            }
            let mut presented = self.target.presented.lock().unwrap();
            presented.publish_surface(
                Instant::now(),
                cur_win.window_id,
                bounds,
                &self.included,
            );
            drop(presented);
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

            // Concurrent invalidate_cache() mid-AX-query must reject stale writeback.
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

        // 1. Active @ t0: first frame emits Shown and polls cursor shape immediately.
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

        // 2. Active @ t0+10ms (< CURSOR_POLL): throttled, no redundant cursor fetch.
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

        // 3. Inactive @ t0+20ms: never emits Hidden (visibility stays None) and resets throttle.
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

        // 4. Re-activated @ t0+30ms (still < 50ms from t0): immediately re-polls cursor because throttle was cleared on blur.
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
            assert_ne!(w.pid, std::process::id());
            assert!(!info.title.trim().is_empty());
            assert!(info.width >= 2 && info.width.is_multiple_of(2));
            assert!(info.height >= 2 && info.height.is_multiple_of(2));
        }
    }
}
