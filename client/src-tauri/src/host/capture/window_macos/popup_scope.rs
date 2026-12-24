//! Unified macOS Remote Application multi-window composition (`组合显示`), popover/sticker/IME
//! discovery, union bounding-box geometry, and presented-frame per-window hit routing.

use std::time::{Duration, Instant};

use objc2_core_foundation::{CGPoint, CGRect};

use super::Window;
use super::child_scope::pid_exec_path;
use super::geometry::{
    CgWindowInfo, DisplayRect, LogicalRect, best_display_for_rect, even_physical_size,
    is_inside_menubar_strip, map_normalized_point, menubar_height_on_display, scale_for_rect,
};

const REVOKED_CLICK_PROTECTION: Duration = Duration::from_millis(500);
const IME_GROUP_PROXIMITY_PT: f64 = 120.0;
const LIVE_BOUNDS_DRIFT_TOLERANCE_PT: f64 = 6.0;

#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) struct GroupWindow {
    pub(super) id: u32,
    pub(super) pid: u32,
    pub(super) layer: i64,
    pub(super) bounds: LogicalRect,
}

impl GroupWindow {
    pub(super) fn window(self) -> Window {
        Window {
            window_id: self.id,
            pid: self.pid,
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub(super) struct CompositedGroup {
    pub(super) display_id: Option<u32>,
    pub(super) display_bounds: Option<LogicalRect>,
    pub(super) scale: f64,
    /// Display-clamped union bounding box in global logical points corresponding to `[0, 1] × [0, 1]`.
    pub(super) capture_rect: LogicalRect,
    /// Display-local `(display_id, sourceRect)` for `SCContentFilter(display:includingWindows:)`.
    pub(super) display_crop: Option<(u32, CGRect)>,
    /// Even physical pixel dimensions `(width, height)` of `capture_rect` at `scale`.
    pub(super) physical_size: (u32, u32),
    /// All composited windows in front-to-back Z-order (`root`, active children, popovers/stickers, IME).
    pub(super) windows: Vec<GroupWindow>,
}

impl CompositedGroup {
    pub(super) fn keys(&self) -> Vec<(u32, u32)> {
        self.windows.iter().map(|w| (w.id, w.pid)).collect()
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) enum GroupHitDecision {
    /// Hit the frontmost live window in the presented composited group at `pt`.
    HitWindow(GroupWindow),
    /// `pt` falls inside the union bounding box's empty background gap outside all group windows.
    EmptyGap,
    /// Hit a window that just closed/moved or lies inside a 500ms revoked popup/child cooldown zone.
    BlockStale,
    /// No composited frame has been presented yet or normalized coordinates are invalid.
    NotPresented,
}

#[derive(Clone, Debug)]
struct RevokedRegion {
    until: Instant,
    bounds: LogicalRect,
    protected_ids: Vec<u32>,
}

#[derive(Default)]
pub(super) struct Presented {
    root_id: Option<u32>,
    pub(super) capture_rect: Option<LogicalRect>,
    pub(super) windows: Vec<GroupWindow>,
    revoked: Vec<RevokedRegion>,
}

impl Presented {
    pub(super) fn publish_group(
        &mut self,
        now: Instant,
        root_id: u32,
        capture_rect: LogicalRect,
        next: &[GroupWindow],
    ) {
        if self.root_id != Some(root_id) {
            self.root_id = Some(root_id);
            self.capture_rect = Some(capture_rect);
            self.windows.clear();
            self.windows.extend_from_slice(next);
            self.revoked.clear();
            return;
        }
        self.revoked.retain(|r| r.until > now);
        // Only arm 500ms click-through protection for non-root windows (popups, menus, child viewers)
        // that genuinely closed/vanished from the group — protecting every window that sat behind them
        // at close time while allowing brand-new dialogs/submenus opened afterward to be clicked immediately!
        for (idx, old) in self.windows.iter().enumerate() {
            if old.id != root_id && !next.iter().any(|n| n.id == old.id) {
                let protected_ids: Vec<u32> =
                    self.windows[idx + 1..].iter().map(|w| w.id).collect();
                if !protected_ids.is_empty() {
                    self.revoked.push(RevokedRegion {
                        until: now + REVOKED_CLICK_PROTECTION,
                        bounds: old.bounds,
                        protected_ids,
                    });
                }
            }
        }
        self.capture_rect = Some(capture_rect);
        self.windows.clear();
        self.windows.extend_from_slice(next);
    }

    fn revoked_for(&self, hit_id: u32, pt: CGPoint, now: Instant) -> bool {
        self.revoked
            .iter()
            .any(|r| r.until > now && r.bounds.contains(pt) && r.protected_ids.contains(&hit_id))
    }

    /// Map `(norm_x, norm_y)` across `self.capture_rect` and classify against the front-to-back
    /// presented window group + live `on_screen` state.
    pub(super) fn classify_normalized_point(
        &self,
        norm_x: f32,
        norm_y: f32,
        now: Instant,
        live_on_screen: &[CgWindowInfo],
        app_is_frontmost: bool,
        is_ime_pid: impl Fn(u32) -> bool,
    ) -> (Option<(CGPoint, LogicalRect)>, GroupHitDecision) {
        let Some(capture_rect) = self.capture_rect else {
            return (None, GroupHitDecision::NotPresented);
        };
        let Some(pt) = map_normalized_point(capture_rect, norm_x, norm_y) else {
            return (None, GroupHitDecision::NotPresented);
        };
        let Some(hit) = self.windows.iter().copied().find(|w| w.bounds.contains(pt)) else {
            return (Some((pt, capture_rect)), GroupHitDecision::EmptyGap);
        };
        if self.revoked_for(hit.id, pt, now) {
            return (Some((pt, capture_rect)), GroupHitDecision::BlockStale);
        }
        if is_ime_pid(hit.pid) && !app_is_frontmost {
            return (Some((pt, capture_rect)), GroupHitDecision::BlockStale);
        }
        let live_matches = live_on_screen.iter().any(|w| {
            w.window_id == hit.id
                && w.pid == hit.pid
                && w.on_screen
                && w.alpha > 0.0
                && w.bounds.contains(pt)
                && w.bounds.nearly_equals(hit.bounds, LIVE_BOUNDS_DRIFT_TOLERANCE_PT)
        });
        if !live_matches {
            return (Some((pt, capture_rect)), GroupHitDecision::BlockStale);
        }
        (
            Some((pt, capture_rect)),
            GroupHitDecision::HitWindow(hit),
        )
    }

    /// Best-effort lookup of which `layer == 0` window in the composited group lies under
    /// `(norm_x, norm_y)` (used when activating from `Inactive` state so clicking `图片查看器`
    /// focuses `图片查看器` while clicking exposed `root` focuses `root`).
    pub(super) fn preferred_layer0_window_at(
        &self,
        norm_x: f32,
        norm_y: f32,
    ) -> Option<Window> {
        let capture_rect = self.capture_rect?;
        let pt = map_normalized_point(capture_rect, norm_x, norm_y)?;
        self.windows
            .iter()
            .find(|w| w.layer == 0 && w.bounds.contains(pt))
            .map(|w| w.window())
    }
}

pub(super) fn is_ime_executable_path(executable: &str) -> bool {
    executable.starts_with("/System/Library/Input Methods/")
        || executable.starts_with("/Library/Input Methods/")
        || executable.contains("/Library/Input Methods/")
        || matches!(
            executable,
            "/System/Library/CoreServices/TextInputMenuAgent.app/Contents/MacOS/TextInputMenuAgent"
                | "/System/Library/CoreServices/TextInputSwitcher.app/Contents/MacOS/TextInputSwitcher"
                | "/System/Library/PrivateFrameworks/TextInputUIMacHelper.framework/Versions/A/XPCServices/CursorUIViewService.xpc/Contents/MacOS/CursorUIViewService"
        )
}

pub(super) fn system_ime(pid: u32) -> bool {
    pid_exec_path(pid).is_some_and(|p| is_ime_executable_path(&p))
}

/// Assemble the unified composited window group for `root` on `root`'s display:
/// 1) `root` window (whenever on-screen);
/// 2) All active `layer == 0` child/viewer/popup windows tracked in `ChildScope`;
/// 3) ALL visible (`on_screen && alpha > 0 && w >= 16 && h >= 12`) `layer > 0` floating, popover,
///    menu, sticker, hover-preview, and inline-candidate windows owned by `root.pid` or same outer
///    `.app` bundle helper PIDs (excluding `layer == 25` menu-bar tray icons and fullscreen untitled
///    click-through overlays);
/// 4) Visible `layer > 0` system IME windows above the app when any app/bundle PID is frontmost.
#[allow(clippy::too_many_arguments)]
pub(super) fn assemble_composited_group(
    root: Window,
    root_info: &CgWindowInfo,
    children: &[Window],
    on_screen: &[CgWindowInfo],
    displays: &[DisplayRect],
    self_pid: u32,
    app_is_frontmost: bool,
    allow_display_filter: bool,
    mut same_app: impl FnMut(u32) -> bool,
    mut is_ime_pid: impl FnMut(u32) -> bool,
    mut is_interactive_overlay: impl FnMut(&CgWindowInfo, usize) -> bool,
) -> Option<CompositedGroup> {
    let anchor_bounds = if root_info.on_screen && root_info.bounds.w > 0.0 && root_info.bounds.h > 0.0
    {
        root_info.bounds
    } else {
        children
            .iter()
            .find_map(|c| {
                on_screen
                    .iter()
                    .find(|w| w.window_id == c.window_id && w.pid == c.pid && w.on_screen)
                    .map(|w| w.bounds)
            })
            .unwrap_or(root_info.bounds)
    };
    let root_display = best_display_for_rect(anchor_bounds, displays);
    let menubar_h = root_display.map_or(0.0, |d| menubar_height_on_display(d.bounds, on_screen));

    let intersects_root_display = |rect: LogicalRect| -> bool {
        match root_display {
            Some(d) => rect
                .intersect(d.bounds)
                .is_some_and(|r| r.w >= 2.0 && r.h >= 2.0),
            None => rect.w >= 2.0 && rect.h >= 2.0,
        }
    };

    // Pass 1: collect all app/bundle windows (root + adopted layer==0 children + all valid layer>0 popovers)
    // along with their `on_screen` indices so we preserve exact front-to-back WindowServer Z-order.
    let mut indexed_windows: Vec<(usize, GroupWindow)> = Vec::new();
    for (idx, w) in on_screen.iter().enumerate() {
        if !w.on_screen
            || w.alpha <= 0.0
            || w.pid == 0
            || w.pid == self_pid
            || w.bounds.w < 16.0
            || w.bounds.h < 12.0
        {
            continue;
        }
        let is_root = w.window_id == root.window_id && w.pid == root.pid;
        if !is_root && !intersects_root_display(w.bounds) {
            continue;
        }
        let is_adopted_child = w.layer == 0
            && !is_root
            && children
                .iter()
                .any(|c| c.window_id == w.window_id && c.pid == w.pid);
        let is_app_popover = if !is_root && !is_adopted_child && w.layer > 0 && same_app(w.pid) {
            let is_status_bar_icon = root_display.is_some_and(|d| {
                w.layer == 25 && is_inside_menubar_strip(w.bounds, d.bounds, menubar_h)
            });
            let is_fullscreen_click_through = root_display.is_some_and(|d| {
                w.name.trim().is_empty()
                    && d.bounds.w > 0.0
                    && d.bounds.h > 0.0
                    && w.bounds.intersection_area(d.bounds) >= 0.88 * d.bounds.w * d.bounds.h
                    && !is_interactive_overlay(w, idx)
            });
            !is_status_bar_icon && !is_fullscreen_click_through
        } else {
            false
        };

        if is_root || is_adopted_child || is_app_popover {
            indexed_windows.push((
                idx,
                GroupWindow {
                    id: w.window_id,
                    pid: w.pid,
                    layer: w.layer,
                    bounds: w.bounds,
                },
            ));
        }
    }

    if indexed_windows.is_empty() {
        return None;
    }

    // Pass 2: include visible `layer > 0` system IME windows above the app group when frontmost.
    if app_is_frontmost {
        let backmost_app_idx = indexed_windows.last().map_or(0, |(idx, _)| *idx);
        let app_rects: Vec<LogicalRect> = indexed_windows.iter().map(|(_, g)| g.bounds).collect();
        for (idx, w) in on_screen[..backmost_app_idx].iter().enumerate() {
            if !w.on_screen
                || w.alpha <= 0.0
                || w.layer <= 0
                || w.pid == self_pid
                || !(16.0..=1200.0).contains(&w.bounds.w)
                || !(12.0..=520.0).contains(&w.bounds.h)
                || indexed_windows.iter().any(|(_, g)| g.id == w.window_id)
                || !intersects_root_display(w.bounds)
            {
                continue;
            }
            if root_display.is_some_and(|d| {
                w.layer == 25 && is_inside_menubar_strip(w.bounds, d.bounds, menubar_h)
            }) {
                continue;
            }
            if app_rects
                .iter()
                .any(|r| r.within_margin(w.bounds, IME_GROUP_PROXIMITY_PT))
                && is_ime_pid(w.pid)
            {
                indexed_windows.push((
                    idx,
                    GroupWindow {
                        id: w.window_id,
                        pid: w.pid,
                        layer: w.layer,
                        bounds: w.bounds,
                    },
                ));
            }
        }
        indexed_windows.sort_by_key(|(idx, _)| *idx);
    }

    let windows: Vec<GroupWindow> = indexed_windows.into_iter().map(|(_, g)| g).collect();
    let union_rect = LogicalRect::union_all(windows.iter().map(|g| g.bounds))?;

    if allow_display_filter
        && let Some(d) = root_display
        && let Some((clamped_rect, cg_crop)) = union_rect.clamped_local_crop(d.bounds)
        && let Some(physical_size) = even_physical_size(clamped_rect.w, clamped_rect.h, d.scale)
    {
        return Some(CompositedGroup {
            display_id: Some(d.id),
            display_bounds: Some(d.bounds),
            scale: d.scale,
            capture_rect: clamped_rect,
            display_crop: Some((d.id, cg_crop)),
            physical_size,
            windows,
        });
    }

    // Fallback when `SCContentFilter(display:includingWindows:)` is unavailable (< macOS 14.2 or off-display):
    let fallback_win = windows
        .iter()
        .copied()
        .find(|g| g.id == root.window_id && g.pid == root.pid)
        .unwrap_or(windows[0]);
    let scale = scale_for_rect(fallback_win.bounds, displays);
    let physical_size = even_physical_size(fallback_win.bounds.w, fallback_win.bounds.h, scale)?;
    Some(CompositedGroup {
        display_id: root_display.map(|d| d.id),
        display_bounds: root_display.map(|d| d.bounds),
        scale,
        capture_rect: fallback_win.bounds,
        display_crop: None,
        physical_size,
        windows: vec![fallback_win],
    })
}

#[cfg(test)]
mod tests {
    use super::*;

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

    fn xiling_display() -> DisplayRect {
        DisplayRect {
            id: 3,
            bounds: LogicalRect {
                x: 0.,
                y: 0.,
                w: 1920.,
                h: 1080.,
            },
            scale: 2.0,
            primary: true,
        }
    }

    #[test]
    fn union_bounding_box_composites_root_and_image_viewer_rejects_empty_gaps_and_routes_z_order() {
        let now = Instant::now();
        let qq_pid = 83791;
        let root = Window::from_parts(37875, qq_pid);
        let viewer = Window::from_parts(48772, qq_pid);
        let qq_chat = win(37875, qq_pid, 0, "QQ", "QQ", (100., 200., 1100., 760.));
        // Viewer protrudes 100pt ABOVE qq_chat (y=100..200) and 250pt RIGHT of qq_chat (x=1200..1450),
        // creating an L-shaped empty gap at top-left (x=100..650, y=100..200) and bottom-right (x=1200..1450, y=780..960).
        let qq_viewer = win(
            48772,
            qq_pid,
            0,
            "QQ",
            "图片查看器",
            (650., 100., 800., 680.),
        );
        let displays = [xiling_display()];

        // 1. Viewer in front of root: `[qq_viewer, qq_chat]`
        let on_screen_viewer_front = [qq_viewer.clone(), qq_chat.clone()];
        let group = assemble_composited_group(
            root,
            &qq_chat,
            &[viewer],
            &on_screen_viewer_front,
            &displays,
            99999,
            true,
            true,
            |p| p == qq_pid,
            |_| false,
            |_, _| true,
        )
        .unwrap();

        assert_eq!(
            group.capture_rect,
            LogicalRect {
                x: 100.,
                y: 100.,
                w: 1350.,
                h: 860.,
            }
        );
        assert_eq!(group.physical_size, (2700, 1720));
        assert_eq!(group.keys(), vec![(48772, qq_pid), (37875, qq_pid)]);

        let mut presented = Presented::default();
        presented.publish_group(now, root.id(), group.capture_rect, &group.windows);

        let norm_for = |gx: f64, gy: f64| -> (f32, f32) {
            (
                ((gx - group.capture_rect.x) / group.capture_rect.w) as f32,
                ((gy - group.capture_rect.y) / group.capture_rect.h) as f32,
            )
        };

        // Empty gap above chat & left of viewer (x=250, y=140) -> MUST be rejected (EmptyGap)!
        let (nx_gap1, ny_gap1) = norm_for(250., 140.);
        assert_eq!(
            presented
                .classify_normalized_point(
                    nx_gap1,
                    ny_gap1,
                    now,
                    &on_screen_viewer_front,
                    true,
                    |_| false,
                )
                .1,
            GroupHitDecision::EmptyGap
        );
        // Empty gap below viewer & right of chat (x=1350, y=880) -> MUST be rejected (EmptyGap)!
        let (nx_gap2, ny_gap2) = norm_for(1350., 880.);
        assert_eq!(
            presented
                .classify_normalized_point(
                    nx_gap2,
                    ny_gap2,
                    now,
                    &on_screen_viewer_front,
                    true,
                    |_| false,
                )
                .1,
            GroupHitDecision::EmptyGap
        );

        // Overlap region (x=850, y=400) hits frontmost `qq_viewer` (48772).
        let (nx_overlap, ny_overlap) = norm_for(850., 400.);
        assert_eq!(
            presented
                .classify_normalized_point(
                    nx_overlap,
                    ny_overlap,
                    now,
                    &on_screen_viewer_front,
                    true,
                    |_| false,
                )
                .1,
            GroupHitDecision::HitWindow(group.windows[0])
        );
        assert_eq!(
            presented.preferred_layer0_window_at(nx_overlap, ny_overlap),
            Some(viewer)
        );

        // Exposed region of `qq_chat` beside viewer (x=300, y=500) hits `qq_chat` (37875)!
        let (nx_chat, ny_chat) = norm_for(300., 500.);
        assert_eq!(
            presented
                .classify_normalized_point(
                    nx_chat,
                    ny_chat,
                    now,
                    &on_screen_viewer_front,
                    true,
                    |_| false,
                )
                .1,
            GroupHitDecision::HitWindow(group.windows[1])
        );
        assert_eq!(
            presented.preferred_layer0_window_at(nx_chat, ny_chat),
            Some(root)
        );

        // 2. User clicks exposed `qq_chat` -> macOS raises `qq_chat` in front of `qq_viewer`: `[qq_chat, qq_viewer]`.
        // BOTH remain visible in the union capture, and overlap now routes to `qq_chat` while exposed
        // protruding `qq_viewer` (x=1350, y=300) still routes to `qq_viewer`!
        let on_screen_chat_front = [qq_chat.clone(), qq_viewer.clone()];
        let group_chat_front = assemble_composited_group(
            root,
            &qq_chat,
            &[viewer],
            &on_screen_chat_front,
            &displays,
            99999,
            true,
            true,
            |p| p == qq_pid,
            |_| false,
            |_, _| true,
        )
        .unwrap();
        assert_eq!(
            group_chat_front.keys(),
            vec![(37875, qq_pid), (48772, qq_pid)]
        );
        presented.publish_group(
            now + Duration::from_millis(20),
            root.id(),
            group_chat_front.capture_rect,
            &group_chat_front.windows,
        );
        // Reordering without closing must NOT arm revoked cooldown on either window!
        assert_eq!(
            presented
                .classify_normalized_point(
                    nx_overlap,
                    ny_overlap,
                    now + Duration::from_millis(30),
                    &on_screen_chat_front,
                    true,
                    |_| false,
                )
                .1,
            GroupHitDecision::HitWindow(group_chat_front.windows[0])
        );
        let (nx_viewer_right, ny_viewer_right) = norm_for(1350., 300.);
        assert_eq!(
            presented
                .classify_normalized_point(
                    nx_viewer_right,
                    ny_viewer_right,
                    now + Duration::from_millis(30),
                    &on_screen_chat_front,
                    true,
                    |_| false,
                )
                .1,
            GroupHitDecision::HitWindow(group_chat_front.windows[1])
        );

        // 3a. If `qq_viewer` closes while ALREADY behind `qq_chat` (`[qq_chat, qq_viewer]`),
        // `(850, 400)` was already showing `qq_chat`, so `qq_chat` stays immediately clickable!
        let on_screen_root_only = [qq_chat.clone()];
        let group_shrunk = assemble_composited_group(
            root,
            &qq_chat,
            &[],
            &on_screen_root_only,
            &displays,
            99999,
            true,
            true,
            |p| p == qq_pid,
            |_| false,
            |_, _| true,
        )
        .unwrap();
        assert_eq!(group_shrunk.capture_rect, qq_chat.bounds);
        assert_eq!(group_shrunk.physical_size, (2200, 1520));

        let t_bg_close = now + Duration::from_millis(60);
        presented.publish_group(
            t_bg_close,
            root.id(),
            group_shrunk.capture_rect,
            &group_shrunk.windows,
        );
        let nx_in_closed_viewer = ((850. - qq_chat.bounds.x) / qq_chat.bounds.w) as f32;
        let ny_in_closed_viewer = ((400. - qq_chat.bounds.y) / qq_chat.bounds.h) as f32;
        assert_eq!(
            presented
                .classify_normalized_point(
                    nx_in_closed_viewer,
                    ny_in_closed_viewer,
                    t_bg_close + Duration::from_millis(20),
                    &on_screen_root_only,
                    true,
                    |_| false,
                )
                .1,
            GroupHitDecision::HitWindow(group_shrunk.windows[0])
        );

        // 3b. When `qq_viewer` is IN FRONT OF `qq_chat` (`[qq_viewer, qq_chat]`) and closes,
        // `capture_rect` shrinks back to `qq_chat.bounds` AND the newly uncovered overlap region
        // on `qq_chat` is protected for 500ms against late clicks (e.g. double-clicking ×)!
        let t_reopen = now + Duration::from_millis(100);
        presented.publish_group(t_reopen, root.id(), group.capture_rect, &group.windows);
        let t_close = now + Duration::from_millis(150);
        presented.publish_group(
            t_close,
            root.id(),
            group_shrunk.capture_rect,
            &group_shrunk.windows,
        );
        assert_eq!(
            presented
                .classify_normalized_point(
                    nx_in_closed_viewer,
                    ny_in_closed_viewer,
                    t_close + Duration::from_millis(120),
                    &on_screen_root_only,
                    true,
                    |_| false,
                )
                .1,
            GroupHitDecision::BlockStale
        );
        // Exposed chat region that was never under viewer remains immediately clickable!
        let nx_exposed_chat = ((300. - qq_chat.bounds.x) / qq_chat.bounds.w) as f32;
        let ny_exposed_chat = ((500. - qq_chat.bounds.y) / qq_chat.bounds.h) as f32;
        assert_eq!(
            presented
                .classify_normalized_point(
                    nx_exposed_chat,
                    ny_exposed_chat,
                    t_close + Duration::from_millis(120),
                    &on_screen_root_only,
                    true,
                    |_| false,
                )
                .1,
            GroupHitDecision::HitWindow(group_shrunk.windows[0])
        );
        // After 500ms cooldown expires, the overlap region on `qq_chat` is clickable again.
        assert_eq!(
            presented
                .classify_normalized_point(
                    nx_in_closed_viewer,
                    ny_in_closed_viewer,
                    t_close + Duration::from_millis(550),
                    &on_screen_root_only,
                    true,
                    |_| false,
                )
                .1,
            GroupHitDecision::HitWindow(group_shrunk.windows[0])
        );
    }

    #[test]
    fn wechat_and_qq_sticker_panels_stay_visible_on_hover_search_focus_wide_named_and_protruding() {
        let wechat_pid = 48482;
        let appex_pid = 86062;
        let ime_pid = 817;
        let root = Window::from_parts(39113, wechat_pid);
        let displays = [xiling_display()];

        let menubar = win(6, 422, 24, "Window Server", "Menubar", (0., 0., 1920., 30.));
        // App's own NSStatusItem tray icon in the top menu bar MUST NOT be pulled into capture_rect!
        let wechat_status_icon = win(39900, wechat_pid, 25, "微信", "", (1710., 0., 30., 30.));
        // Fullscreen click-through enterprise watermark in layer 25 MUST NOT be pulled in!
        let feilian_wm = win(11254, 1666, 25, "飞连助手", "", (0., 0., 1920., 1080.));
        let own_click_through_wm = win(39901, wechat_pid, 25, "微信", "", (0., 0., 1920., 1080.));

        let wechat_chat = win(39113, wechat_pid, 0, "微信", "微信", (362., 180., 1200., 760.));
        // Wide (> 680pt), non-empty title ("表情"), protruding LEFT (x=220 < 362) and ABOVE (y=90 < 180)
        // `wechat_chat`, opened on HOVER without any click trigger, with focus inside "搜索表情"!
        let sticker_popover = win(
            47623,
            wechat_pid,
            8,
            "微信",
            "表情",
            (220., 90., 740., 460.),
        );
        // Hovering a sticker thumbnail spawns an animated GIF hover preview from helper PID `WeChatAppEx`.
        let sticker_gif_preview = win(
            49113,
            appex_pid,
            21,
            "微信",
            "预览",
            (180., 60., 140., 140.),
        );
        // Typing in "搜索表情" opens system IME candidate strip above the sticker popover.
        let ime_candidate = win(
            12,
            ime_pid,
            100,
            "SCIM_Extension",
            "",
            (260., 48., 420., 42.),
        );

        let on_screen = [
            wechat_status_icon,
            feilian_wm,
            own_click_through_wm.clone(),
            menubar,
            ime_candidate,
            sticker_gif_preview,
            sticker_popover,
            wechat_chat.clone(),
        ];

        let group = assemble_composited_group(
            root,
            &wechat_chat,
            &[],
            &on_screen,
            &displays,
            99999,
            true,
            true,
            |p| p == wechat_pid || p == appex_pid,
            |p| p == ime_pid,
            |w, _| w.window_id != own_click_through_wm.window_id,
        )
        .unwrap();

        // Includes IME (12) + GIF preview (49113) + wide named protruding sticker popover (47623) + root (39113),
        // while excluding status bar icon (39900), 飞连助手 (11254), and click-through overlay (39901)!
        assert_eq!(
            group.keys(),
            vec![
                (12, ime_pid),
                (49113, appex_pid),
                (47623, wechat_pid),
                (39113, wechat_pid),
            ]
        );
        // Union rect expands cleanly to include protruding left (x=180) and top (y=48) without clipping to root!
        assert_eq!(
            group.capture_rect,
            LogicalRect {
                x: 180.,
                y: 48.,
                w: 1382., // 1562 - 180
                h: 892.,  // 940 - 48
            }
        );

        // When another app is frontmost (`app_is_frontmost == false`), system IME is excluded while
        // the app's own visible windows/popovers remain cleanly composited without desktop bleed.
        let group_unfocused = assemble_composited_group(
            root,
            &wechat_chat,
            &[],
            &on_screen,
            &displays,
            99999,
            false,
            true,
            |p| p == wechat_pid || p == appex_pid,
            |p| p == ime_pid,
            |w, _| w.window_id != own_click_through_wm.window_id,
        )
        .unwrap();
        assert_eq!(
            group_unfocused.keys(),
            vec![
                (49113, appex_pid),
                (47623, wechat_pid),
                (39113, wechat_pid),
            ]
        );
    }

    #[test]
    fn ime_executable_path_recognizes_system_and_third_party_input_methods() {
        assert!(is_ime_executable_path(
            "/System/Library/Input Methods/SCIM.app/Contents/PlugIns/SCIM_Extension.appex/Contents/MacOS/SCIM_Extension"
        ));
        assert!(is_ime_executable_path(
            "/System/Library/Input Methods/TCIM.app/Contents/MacOS/TCIM"
        ));
        assert!(is_ime_executable_path(
            "/Library/Input Methods/SogouInput.app/Contents/MacOS/SogouInput"
        ));
        assert!(is_ime_executable_path(
            "/Library/Input Methods/WeType.app/Contents/MacOS/WeType"
        ));
        assert!(!is_ime_executable_path(
            "/Applications/WeChat.app/Contents/MacOS/WeChat"
        ));
    }

    #[test]
    fn closed_menu_over_child_viewer_protects_viewer_while_allowing_newly_opened_dialog() {
        let t0 = Instant::now();
        let pid = 83791;
        let root = win(10, pid, 0, "QQ", "QQ", (100., 100., 1200., 800.));
        let viewer = win(20, pid, 0, "QQ", "图片查看器", (300., 150., 700., 600.));
        let menu = win(30, pid, 101, "QQ", "", (450., 250., 180., 220.));
        let save_dialog = win(40, pid, 0, "QQ", "另存为", (380., 200., 460., 340.));

        let g = |w: &CgWindowInfo| GroupWindow {
            id: w.window_id,
            pid: w.pid,
            layer: w.layer,
            bounds: w.bounds,
        };
        let cap = root.bounds;
        let nx = ((500. - cap.x) / cap.w) as f32;
        let ny = ((300. - cap.y) / cap.h) as f32;

        let mut presented = Presented::default();
        presented.publish_group(t0, 10, cap, &[g(&menu), g(&viewer), g(&root)]);

        // Menu closes with nothing new opening -> `viewer` (not just `root`!) is protected for 500ms.
        let t1 = t0 + Duration::from_millis(20);
        presented.publish_group(t1, 10, cap, &[g(&viewer), g(&root)]);
        assert_eq!(
            presented
                .classify_normalized_point(
                    nx,
                    ny,
                    t1 + Duration::from_millis(80),
                    &[viewer.clone(), root.clone()],
                    true,
                    |_| false,
                )
                .1,
            GroupHitDecision::BlockStale
        );

        // If `save_dialog` opens covering the same spot within 500ms, `save_dialog` is immediately clickable!
        let t2 = t1 + Duration::from_millis(100);
        presented.publish_group(t2, 10, cap, &[g(&save_dialog), g(&viewer), g(&root)]);
        assert_eq!(
            presented
                .classify_normalized_point(
                    nx,
                    ny,
                    t2 + Duration::from_millis(20),
                    &[save_dialog.clone(), viewer, root],
                    true,
                    |_| false,
                )
                .1,
            GroupHitDecision::HitWindow(g(&save_dialog))
        );
    }
}
