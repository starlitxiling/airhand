//! macOS Accessibility (`AXUIElement`) 窗口匹配、活跃确认与激活/还原辅助。

use std::ffi::c_void;

use anyhow::{Context, Result, ensure};
use objc2::rc::autoreleasepool;
use objc2_app_kit::NSRunningApplication;
use objc2_core_foundation::{CFBoolean, CFRetained, CFString, CGPoint, CGSize};

use super::Window;
use super::geometry::{CgWindowInfo, LogicalRect};
use super::popup_scope::GroupWindow;

pub(super) const K_AX_ERROR_SUCCESS: i32 = 0;
pub(super) const K_AX_VALUE_CGPOINT: u32 = 1;
const K_AX_VALUE_CGSIZE: u32 = 2;

#[link(name = "CoreFoundation", kind = "framework")]
unsafe extern "C" {
    fn CFRelease(cf: *const c_void);
    pub(super) fn CFGetTypeID(cf: *const c_void) -> usize;
    fn CFBooleanGetTypeID() -> usize;
    fn CFBooleanGetValue(boolean: *const c_void) -> u8;
    fn CFStringGetTypeID() -> usize;
    pub(super) fn CFArrayGetTypeID() -> usize;
    fn CFArrayGetCount(arr: *const c_void) -> isize;
    fn CFArrayGetValueAtIndex(arr: *const c_void, idx: isize) -> *const c_void;
}

#[link(name = "ApplicationServices", kind = "framework")]
unsafe extern "C" {
    fn AXIsProcessTrusted() -> u8;
    fn AXUIElementGetTypeID() -> usize;
    pub(super) fn AXUIElementCreateApplication(pid: i32) -> *const c_void;
    pub(super) fn AXUIElementSetMessagingTimeout(
        element: *const c_void,
        timeout_in_seconds: f32,
    ) -> i32;
    fn AXUIElementCopyAttributeValue(
        element: *const c_void,
        attribute: *const c_void,
        value: *mut *const c_void,
    ) -> i32;
    pub(super) fn AXUIElementSetAttributeValue(
        element: *const c_void,
        attribute: *const c_void,
        value: *const c_void,
    ) -> i32;
    fn AXUIElementPerformAction(element: *const c_void, action: *const c_void) -> i32;
    fn AXValueCreate(kind: u32, value: *const c_void) -> *const c_void;
    fn AXValueGetValue(value: *const c_void, value_type: u32, value_ptr: *mut c_void) -> bool;
    fn _AXUIElementGetWindow(element: *const c_void, wid: *mut u32) -> i32;
}

pub(super) struct CfOwned(pub(super) *const c_void);

impl Drop for CfOwned {
    fn drop(&mut self) {
        if !self.0.is_null() {
            unsafe { CFRelease(self.0) };
        }
    }
}

pub(super) fn ax_copy_attr(elem: *const c_void, attr: &'static str) -> Option<CfOwned> {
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
    if unsafe { _AXUIElementGetWindow(win_ax, &mut got_wid) } == K_AX_ERROR_SUCCESS && got_wid != 0
    {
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

pub(super) fn ax_find_window_in_array(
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

/// 经 Accessibility 核验当前前台应用的焦点/主窗口是否属于合成窗口组 `group`（含 `root`、子窗口或如微信/QQ 表情搜索框等浮动面板），
/// 而非未被纳入该组的其他独立同进程标准窗口。
pub(super) fn ax_is_group_active(
    active_pid: u32,
    group: &[GroupWindow],
    session_peers: &[Window],
    on_screen: &[CgWindowInfo],
) -> Option<bool> {
    if unsafe { AXIsProcessTrusted() } == 0 {
        return None;
    }
    let app_ax = CfOwned(unsafe { AXUIElementCreateApplication(active_pid as i32) });
    if app_ax.0.is_null() {
        return None;
    }
    unsafe { AXUIElementSetMessagingTimeout(app_ax.0, 0.15) };
    let in_session = |wid: u32| {
        group.iter().any(|g| g.id == wid) || session_peers.iter().any(|p| p.window_id == wid)
    };

    for attr in ["AXFocusedWindow", "AXMainWindow"] {
        if let Some(win_ax) = ax_copy_attr(app_ax.0, attr) {
            let mut got_wid = 0u32;
            if unsafe { _AXUIElementGetWindow(win_ax.0, &mut got_wid) } == K_AX_ERROR_SUCCESS
                && got_wid != 0
            {
                if in_session(got_wid) {
                    return Some(true);
                }
                // If AXFocusedWindow points to a layer > 0 transient popover/sheet of this PID,
                // keep the group active rather than treating it as an unrelated document sibling.
                let is_unadopted_layer0_sibling = on_screen
                    .iter()
                    .any(|w| w.window_id == got_wid && w.pid == active_pid && w.layer == 0);
                return Some(!is_unadopted_layer0_sibling);
            }
            if let Some(rect) = ax_attr_rect(win_ax.0) {
                let matches_session = group
                    .iter()
                    .any(|g| g.pid == active_pid && ax_rect_matches(rect, g.bounds))
                    || on_screen.iter().any(|w| {
                        w.pid == active_pid
                            && session_peers
                                .iter()
                                .any(|p| p.window_id == w.window_id && p.pid == w.pid)
                            && ax_rect_matches(rect, w.bounds)
                    });
                if matches_session {
                    return Some(true);
                }
                let matches_unadopted_layer0 = on_screen.iter().any(|w| {
                    w.pid == active_pid
                        && w.layer == 0
                        && !in_session(w.window_id)
                        && ax_rect_matches(rect, w.bounds)
                });
                return Some(!matches_unadopted_layer0);
            }
        }
    }

    let arr = ax_copy_attr(app_ax.0, "AXWindows")?;
    if unsafe { CFGetTypeID(arr.0) != CFArrayGetTypeID() } {
        return None;
    }
    for g in group.iter().filter(|g| g.pid == active_pid) {
        let win = Window {
            window_id: g.id,
            pid: g.pid,
        };
        let hint = on_screen.iter().find(|w| w.window_id == g.id);
        if let Some(win_ax) = ax_find_window_in_array(&arr, win, hint)
            && (ax_attr_bool(win_ax, "AXFocused") == Some(true)
                || ax_attr_bool(win_ax, "AXMain") == Some(true))
        {
            return Some(true);
        }
    }
    for &win in session_peers.iter().filter(|p| p.pid == active_pid) {
        let hint = on_screen.iter().find(|w| w.window_id == win.window_id);
        if let Some(win_ax) = ax_find_window_in_array(&arr, win, hint)
            && (ax_attr_bool(win_ax, "AXFocused") == Some(true)
                || ax_attr_bool(win_ax, "AXMain") == Some(true))
        {
            return Some(true);
        }
    }
    None
}

/// Set a specific window's `AXPosition` via Accessibility (used for dedicated virtual display
/// placement and for nudging overhanging windows back inside their display's visible frame).
pub(super) fn ax_set_window_position(
    window: Window,
    point: CGPoint,
    cg_hint: Option<&CgWindowInfo>,
) -> Result<()> {
    let app = CfOwned(unsafe { AXUIElementCreateApplication(window.pid as i32) });
    ensure!(!app.0.is_null(), "application is unavailable");
    unsafe { AXUIElementSetMessagingTimeout(app.0, 0.35) };
    let windows =
        ax_copy_attr(app.0, "AXWindows").context("cannot enumerate application windows")?;
    ensure!(
        unsafe { CFGetTypeID(windows.0) == CFArrayGetTypeID() },
        "invalid AXWindows"
    );
    let element =
        ax_find_window_in_array(&windows, window, cg_hint).context("window identity changed")?;
    let value =
        CfOwned(unsafe { AXValueCreate(K_AX_VALUE_CGPOINT, (&point as *const CGPoint).cast()) });
    ensure!(!value.0.is_null(), "cannot encode window position");
    let key = CFString::from_static_str("AXPosition");
    let rc = unsafe {
        AXUIElementSetAttributeValue(element, CFRetained::as_ptr(&key).as_ptr().cast(), value.0)
    };
    ensure!(
        rc == K_AX_ERROR_SUCCESS,
        "moving the application window failed: {rc}"
    );
    Ok(())
}

/// 经 Accessibility 检查指定窗口的 `AXSubrole` 是否为 `AXStandardWindow`。
/// 未授予辅助功能或无法定位窗口时返回 `None`。
pub(super) fn ax_is_standard_window(cg_info: &CgWindowInfo) -> Option<bool> {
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

/// Check via Accessibility whether an untitled `>= 200×140` `layer == 0` sibling window is a
/// genuine independent top-level window/dialog (exposing a valid `AXCloseButton` element or
/// non-empty `AXTitle`) rather than a frameless transient popover (such as Electron QQ's `😊`
/// emoji/sticker panel). Returns `None` when Accessibility is untrusted or `AXWindows` is unavailable.
pub(super) fn ax_is_standard_independent_window(cg_info: &CgWindowInfo) -> Option<bool> {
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
    let Some(win_ax) = ax_find_window_in_array(&arr, window, Some(cg_info)) else {
        return Some(false);
    };
    let ax_elem_type = unsafe { AXUIElementGetTypeID() };
    let has_close_button = ax_copy_attr(win_ax, "AXCloseButton")
        .is_some_and(|btn| unsafe { CFGetTypeID(btn.0) } == ax_elem_type);
    if has_close_button {
        return Some(true);
    }
    let has_ax_title =
        ax_attr_string(win_ax, "AXTitle").is_some_and(|t| !t.trim().is_empty());
    Some(has_ax_title)
}

/// Verify via Accessibility that a candidate window (such as an off-screen untitled window in a
/// background Stage Manager stage, another Space, `Cmd+H` hidden, or minimized) is a live standard
/// window in `AXWindows` (`AXStandardWindow` or exposing `AXCloseButton` / `AXMinimizeButton`),
/// filtering out closed `orderOut:` blank pool shells.
pub(super) fn ax_is_listable_standard_window(cg_info: &CgWindowInfo) -> Option<bool> {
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
    let Some(win_ax) = ax_find_window_in_array(&arr, window, Some(cg_info)) else {
        return Some(false);
    };
    if ax_attr_string(win_ax, "AXSubrole").as_deref() == Some("AXStandardWindow") {
        return Some(true);
    }
    let ax_elem_type = unsafe { AXUIElementGetTypeID() };
    let has_close = ax_copy_attr(win_ax, "AXCloseButton")
        .is_some_and(|btn| unsafe { CFGetTypeID(btn.0) } == ax_elem_type);
    let has_min = ax_copy_attr(win_ax, "AXMinimizeButton")
        .is_some_and(|btn| unsafe { CFGetTypeID(btn.0) } == ax_elem_type);
    Some(has_close || has_min)
}

/// Query a window's logical bounds `(AXPosition, AXSize)` via Accessibility (used to recover a
/// Stage Manager strip window's full pre-strip size when `kCGWindowBounds` reports thumbnail size).
pub(super) fn ax_window_bounds(cg_info: &CgWindowInfo) -> Option<LogicalRect> {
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
    ax_attr_rect(win_ax)
}

/// 经 Accessibility 定位具体窗口：取消隐藏（`Cmd+H`）、取消最小化、设置应用 `AXFrontmost = true`、
/// 将目标置为 `AXMain`/`AXFocused` 并执行 `AXRaise`。
/// 返回是否精确定位并操作到了目标窗口。
pub(super) fn ax_raise_and_unminimize(window: Window, cg_hint: Option<&CgWindowInfo>) -> bool {
    autoreleasepool(|_| {
        if let Some(app) = NSRunningApplication::runningApplicationWithProcessIdentifier(
            window.pid as libc::pid_t,
        ) {
            let _ = app.unhide();
        }
    });
    if unsafe { AXIsProcessTrusted() } == 0 {
        return false;
    }
    let app_ax = CfOwned(unsafe { AXUIElementCreateApplication(window.pid as i32) });
    if app_ax.0.is_null() {
        return false;
    }
    unsafe { AXUIElementSetMessagingTimeout(app_ax.0, 0.35) };
    let _ = ax_set_bool(app_ax.0, "AXHidden", false);

    let Some(arr) = ax_copy_attr(app_ax.0, "AXWindows") else {
        let _ = ax_set_bool(app_ax.0, "AXFrontmost", true);
        return false;
    };
    if unsafe { CFGetTypeID(arr.0) != CFArrayGetTypeID() } {
        let _ = ax_set_bool(app_ax.0, "AXFrontmost", true);
        return false;
    };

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

/// Press a window's standard Accessibility close button (`kAXCloseButtonAttribute` -> `AXPress`).
/// Returns `true` if `AXCloseButton` existed and `AXPress` returned `K_AX_ERROR_SUCCESS`.
pub(super) fn ax_press_close_button(window: Window, cg_hint: Option<&CgWindowInfo>) -> bool {
    if unsafe { AXIsProcessTrusted() } == 0 {
        return false;
    }
    let app_ax = CfOwned(unsafe { AXUIElementCreateApplication(window.pid as i32) });
    if app_ax.0.is_null() {
        return false;
    }
    unsafe { AXUIElementSetMessagingTimeout(app_ax.0, 0.25) };
    let Some(arr) = ax_copy_attr(app_ax.0, "AXWindows") else {
        return false;
    };
    if unsafe { CFGetTypeID(arr.0) != CFArrayGetTypeID() } {
        return false;
    }
    let Some(win_ax) = ax_find_window_in_array(&arr, window, cg_hint) else {
        return false;
    };
    let Some(close_btn) = ax_copy_attr(win_ax, "AXCloseButton") else {
        return false;
    };
    let press_action = CFString::from_static_str("AXPress");
    let rc = unsafe {
        AXUIElementPerformAction(close_btn.0, CFRetained::as_ptr(&press_action).as_ptr().cast())
    };
    rc == K_AX_ERROR_SUCCESS
}
