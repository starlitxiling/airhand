//! Per-window macOS Remote Application in-place overlay composition (`Scheme A`), overhanging
//! popover nudging/clamping, owner attribution across independent `layer == 0` session windows,
//! and presented-frame hit routing.

use std::time::{Duration, Instant};

use objc2_core_foundation::{CGPoint, CGRect};

use super::Window;
use super::child_scope::{
    SMALL_POPUP_PROXIMITY_PT, is_in_place_untitled_layer0_overlay,
    is_stage_manager_or_detached_helper, pid_exec_path,
};
use super::geometry::{
    CgWindowInfo, DisplayRect, LogicalRect, best_display_for_rect, even_physical_size,
    is_fullscreen_untitled_overlay, is_inside_menubar_strip, map_normalized_point,
    menubar_height_on_display, scale_for_rect,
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

/// Compute a gentle nudged top-left position to fit a movable transient overlay (`overlay`)
/// completely inside `parent` when `overlay` overhangs outside `parent` and is no larger than
/// `parent`. Returns `None` when `overlay` already fits inside `parent` or exceeds `parent` size.
pub(super) fn fit_overlay_inside_parent(
    overlay: LogicalRect,
    parent: LogicalRect,
) -> Option<CGPoint> {
    if !overlay.x.is_finite()
        || !overlay.y.is_finite()
        || !overlay.w.is_finite()
        || !overlay.h.is_finite()
        || !parent.x.is_finite()
        || !parent.y.is_finite()
        || !parent.w.is_finite()
        || !parent.h.is_finite()
        || overlay.w <= 0.0
        || overlay.h <= 0.0
        || parent.w <= 0.0
        || parent.h <= 0.0
        || overlay.w > parent.w
        || overlay.h > parent.h
    {
        return None;
    }
    let new_x = overlay.x.clamp(parent.x, parent.x + parent.w - overlay.w);
    let new_y = overlay.y.clamp(parent.y, parent.y + parent.h - overlay.h);
    if (new_x - overlay.x).abs() > 0.5 || (new_y - overlay.y).abs() > 0.5 {
        Some(CGPoint::new(new_x, new_y))
    } else {
        None
    }
}

/// Assign a transient overlay (`layer > 0` popover/menu/sticker/IME or tiny `< 160×100` untitled
/// `layer == 0` hover tooltip) to its owning `layer == 0` window among `open_layer0_front_to_back`:
/// 1) First window in front-to-back Z-order containing any anchor point (center or inset corners)
///    of `ov_bounds` — ensuring a context menu opened near the bottom edge of a frontmost child
///    viewer stays on that child viewer rather than falling onto `root` behind it, while a hover
///    panel opened on an exposed region of `root` belongs to `root`;
/// 2) Window with maximum positive intersection area (tie-broken front-to-back);
/// 3) Nearest window within `IME_GROUP_PROXIMITY_PT` (tie-broken front-to-back).
pub(super) fn assign_overlay_owner(
    ov_bounds: LogicalRect,
    open_layer0_front_to_back: &[GroupWindow],
) -> Option<u32> {
    if open_layer0_front_to_back.is_empty() || ov_bounds.w <= 0.0 || ov_bounds.h <= 0.0 {
        return None;
    }
    if open_layer0_front_to_back.len() == 1 {
        let only = open_layer0_front_to_back[0];
        return only
            .bounds
            .within_margin(ov_bounds, IME_GROUP_PROXIMITY_PT)
            .then_some(only.id);
    }
    let ov_area = ov_bounds.w * ov_bounds.h;
    let inset_x = 4.0_f64.min(ov_bounds.w * 0.25);
    let inset_y = 4.0_f64.min(ov_bounds.h * 0.25);
    let center = ov_bounds.center();
    let corners = [
        CGPoint::new(ov_bounds.x + inset_x, ov_bounds.y + inset_y),
        CGPoint::new(ov_bounds.x + ov_bounds.w - inset_x, ov_bounds.y + inset_y),
        CGPoint::new(ov_bounds.x + inset_x, ov_bounds.y + ov_bounds.h - inset_y),
        CGPoint::new(
            ov_bounds.x + ov_bounds.w - inset_x,
            ov_bounds.y + ov_bounds.h - inset_y,
        ),
    ];
    for w in open_layer0_front_to_back {
        if w.bounds.contains(center)
            || (corners.iter().any(|&pt| w.bounds.contains(pt))
                && w.bounds.intersection_area(ov_bounds) >= 0.25 * ov_area)
        {
            return Some(w.id);
        }
    }
    let mut best_overlap: Option<(f64, u32)> = None;
    for w in open_layer0_front_to_back {
        let area = w.bounds.intersection_area(ov_bounds);
        if area > 0.0 && best_overlap.is_none_or(|(best, _)| area > best) {
            best_overlap = Some((area, w.id));
        }
    }
    if let Some((_, id)) = best_overlap {
        return Some(id);
    }
    let ov_center = ov_bounds.center();
    open_layer0_front_to_back
        .iter()
        .filter(|w| w.bounds.within_margin(ov_bounds, IME_GROUP_PROXIMITY_PT))
        .min_by(|a, b| {
            let ca = a.bounds.center();
            let cb = b.bounds.center();
            let da = (ca.x - ov_center.x).powi(2) + (ca.y - ov_center.y).powi(2);
            let db = (cb.x - ov_center.x).powi(2) + (cb.y - ov_center.y).powi(2);
            da.partial_cmp(&db).unwrap_or(std::cmp::Ordering::Equal)
        })
        .map(|w| w.id)
}

/// Assemble the in-place composited window group for a single `layer == 0` window `owner`
/// (`root` on stream `0`, or an independent `layer == 0` child window on streams `1..3`):
/// 1) `owner` itself (must be on-screen; other independent `layer == 0` children are NEVER merged);
/// 2) Transient overlays assigned to `owner` among `session_layer0`:
///    - Visible same-app/bundle `layer > 0` popovers, sticker/emoji panels, menus, and hover previews
///      (excluding `layer == 25` menu-bar status icons and fullscreen untitled click-through watermarks);
///    - Frameless untitled `layer == 0` transient popovers/tooltips without AX close/title (such as
///      Electron QQ's `480×420` `😊` sticker panel and WeChat's `120×120` GIF hover preview, while
///      excluding Stage Manager strip thumbnails, menu-bar proxy strips, `1×1` parking windows, and
///      titled `< 200×140` system indicators like the `~46×24` `WindowSharingIndicator` pill);
///    - Visible `layer > 0` system IME candidate strips above `owner` when the app is frontmost;
/// 3) `capture_rect` is STRICTLY clamped to `owner_info.bounds` intersected with `owner`'s display
///    (`0px` `capture_rect` growth, `0` aspect-ratio deformation, and `0` black padding bars!).
#[allow(clippy::too_many_arguments)]
pub(super) fn assemble_composited_group(
    owner: Window,
    owner_info: &CgWindowInfo,
    session_layer0: &[Window],
    on_screen: &[CgWindowInfo],
    displays: &[DisplayRect],
    self_pid: u32,
    app_is_frontmost: bool,
    allow_display_filter: bool,
    mut same_app: impl FnMut(u32) -> bool,
    mut is_ime_pid: impl FnMut(u32) -> bool,
    mut is_interactive_overlay: impl FnMut(&CgWindowInfo, usize) -> bool,
    mut is_ax_independent_window: impl FnMut(&CgWindowInfo) -> bool,
) -> Option<CompositedGroup> {
    if !owner_info.on_screen || owner_info.bounds.w <= 0.0 || owner_info.bounds.h <= 0.0 {
        return None;
    }
    let owner_display = best_display_for_rect(owner_info.bounds, displays);
    let menubar_h = owner_display.map_or(0.0, |d| menubar_height_on_display(d.bounds, on_screen));

    let open_layer0_front_to_back: Vec<GroupWindow> = {
        let mut list = Vec::new();
        for w in on_screen {
            if w.on_screen
                && w.alpha > 0.0
                && w.layer == 0
                && w.bounds.w >= 16.0
                && w.bounds.h >= 12.0
                && ((w.window_id == owner.window_id && w.pid == owner.pid)
                    || session_layer0
                        .iter()
                        .any(|p| p.window_id == w.window_id && p.pid == w.pid))
            {
                list.push(GroupWindow {
                    id: w.window_id,
                    pid: w.pid,
                    layer: 0,
                    bounds: w.bounds,
                });
            }
        }
        if !list.iter().any(|g| g.id == owner.window_id && g.pid == owner.pid) {
            list.push(GroupWindow {
                id: owner.window_id,
                pid: owner.pid,
                layer: 0,
                bounds: owner_info.bounds,
            });
        }
        list
    };
    let anchor_rects: Vec<LogicalRect> =
        open_layer0_front_to_back.iter().map(|g| g.bounds).collect();

    let strict_owner_crop = if allow_display_filter && let Some(d) = owner_display {
        owner_info
            .bounds
            .clamped_local_crop(d.bounds)
            .and_then(|(clamped, cg_crop)| {
                let phys = even_physical_size(clamped.w, clamped.h, d.scale)?;
                Some((d, clamped, cg_crop, phys))
            })
    } else {
        None
    };
    let target_capture_rect = strict_owner_crop
        .as_ref()
        .map_or(owner_info.bounds, |(_, clamped, _, _)| *clamped);

    let intersects_owner_capture = |rect: LogicalRect| -> bool {
        rect.intersect(target_capture_rect)
            .is_some_and(|r| r.w >= 2.0 && r.h >= 2.0)
    };

    // Pass 1: collect `owner` + in-place transient same-app overlays assigned to `owner`
    // in exact front-to-back WindowServer Z-order.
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
        let is_owner = w.window_id == owner.window_id && w.pid == owner.pid;
        if is_owner {
            indexed_windows.push((
                idx,
                GroupWindow {
                    id: w.window_id,
                    pid: w.pid,
                    layer: w.layer,
                    bounds: w.bounds,
                },
            ));
            continue;
        }
        if !intersects_owner_capture(w.bounds) {
            continue;
        }
        let is_layer0_popover = !session_layer0
            .iter()
            .any(|p| p.window_id == w.window_id && p.pid == w.pid)
            && owner_info
                .bounds
                .within_margin(w.bounds, SMALL_POPUP_PROXIMITY_PT)
            && same_app(w.pid)
            && is_in_place_untitled_layer0_overlay(
                w,
                displays,
                on_screen,
                &mut is_ax_independent_window,
            )
            && !is_stage_manager_or_detached_helper(w, on_screen, &anchor_rects)
            && !(is_fullscreen_untitled_overlay(w, displays) && !is_interactive_overlay(w, idx))
            && is_interactive_overlay(w, idx);
        let is_app_popover = if !is_layer0_popover && w.layer > 0 && same_app(w.pid) {
            let is_status_bar_icon = owner_display.is_some_and(|d| {
                w.layer == 25 && is_inside_menubar_strip(w.bounds, d.bounds, menubar_h)
            });
            let is_fullscreen_click_through =
                is_fullscreen_untitled_overlay(w, displays) && !is_interactive_overlay(w, idx);
            !is_status_bar_icon && !is_fullscreen_click_through
        } else {
            false
        };

        if (is_layer0_popover || is_app_popover)
            && assign_overlay_owner(w.bounds, &open_layer0_front_to_back)
                == Some(owner.window_id)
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

    if indexed_windows.is_empty() {
        return None;
    }

    // Pass 2: include visible `layer > 0` system IME windows above `owner` when frontmost.
    if app_is_frontmost {
        let owner_idx = indexed_windows
            .iter()
            .find(|(_, g)| g.id == owner.window_id && g.pid == owner.pid)
            .map_or_else(
                || indexed_windows.last().map_or(0, |(idx, _)| *idx),
                |(idx, _)| *idx,
            );
        let app_rects: Vec<LogicalRect> = indexed_windows.iter().map(|(_, g)| g.bounds).collect();
        for (idx, w) in on_screen[..owner_idx].iter().enumerate() {
            if !w.on_screen
                || w.alpha <= 0.0
                || w.layer <= 0
                || w.pid == self_pid
                || !(16.0..=1200.0).contains(&w.bounds.w)
                || !(12.0..=520.0).contains(&w.bounds.h)
                || indexed_windows.iter().any(|(_, g)| g.id == w.window_id)
                || !intersects_owner_capture(w.bounds)
            {
                continue;
            }
            if owner_display.is_some_and(|d| {
                w.layer == 25 && is_inside_menubar_strip(w.bounds, d.bounds, menubar_h)
            }) {
                continue;
            }
            if app_rects
                .iter()
                .any(|r| r.within_margin(w.bounds, IME_GROUP_PROXIMITY_PT))
                && assign_overlay_owner(w.bounds, &open_layer0_front_to_back)
                    == Some(owner.window_id)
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

    if let Some((d, clamped_rect, cg_crop, physical_size)) = strict_owner_crop {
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
        .find(|g| g.id == owner.window_id && g.pid == owner.pid)
        .unwrap_or(windows[0]);
    let scale = scale_for_rect(fallback_win.bounds, displays);
    let physical_size = even_physical_size(fallback_win.bounds.w, fallback_win.bounds.h, scale)?;
    Some(CompositedGroup {
        display_id: owner_display.map(|d| d.id),
        display_bounds: owner_display.map(|d| d.bounds),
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
    fn root_and_child_capture_rects_stay_strictly_invariant_and_isolate_overlays_by_owner() {
        let now = Instant::now();
        let qq_pid = 83791;
        let root = Window::from_parts(37875, qq_pid);
        let viewer = Window::from_parts(48772, qq_pid);
        let qq_chat = win(37875, qq_pid, 0, "QQ", "QQ", (100., 200., 1100., 760.));
        // Viewer protrudes 100pt ABOVE qq_chat (y=100..200) and 250pt RIGHT of qq_chat (x=1200..1450).
        // Under Scheme A, opening `qq_viewer` NEVER stretches `root`'s `capture_rect` or adds black bars;
        // `root` and `viewer` capture as separate streams strictly bounded to their own `bounds`!
        let qq_viewer = win(
            48772,
            qq_pid,
            0,
            "QQ",
            "图片查看器",
            (650., 100., 800., 680.),
        );
        // Context menu opened near bottom of frontmost `qq_viewer` (hanging down over `qq_chat`)
        let viewer_menu = win(49001, qq_pid, 101, "QQ", "", (700., 680., 180., 220.));
        // Electron QQ's 480x420 frameless untitled layer==0 😊 sticker popover (no title, no AX close button)
        let qq_sticker_popover = win(37883, qq_pid, 0, "QQ", "", (260., 340., 480., 420.));
        // Small < 200x140 untitled layer==0 hover GIF preview opened on exposed left side of `qq_chat`
        let root_hover_gif = win(49002, qq_pid, 0, "QQ", "", (220., 420., 120., 120.));
        // macOS 26/27 46x24 titled `"Window Sharing"` capsule pill -> MUST NOT be pulled into popup_scope!
        let sharing_pill = win(51234, qq_pid, 0, "QQ", "Window Sharing", (108., 204., 46., 24.));
        // Unadopted AX-closable untitled standard window -> MUST NOT be pulled into popup_scope!
        let unadopted_ax_dialog = win(52222, qq_pid, 0, "QQ", "", (180., 260., 360., 240.));
        let displays = [xiling_display()];
        let session_layer0 = [root, viewer];
        let on_screen = [
            sharing_pill,
            unadopted_ax_dialog.clone(),
            viewer_menu.clone(),
            root_hover_gif.clone(),
            qq_sticker_popover.clone(),
            qq_viewer.clone(),
            qq_chat.clone(),
        ];

        // 1. Root stream group: capture_rect is STRICTLY `qq_chat.bounds` (0px growth!),
        //    includes `root_hover_gif` + `qq_sticker_popover` + `qq_chat` in-place, and EXCLUDES
        //    `sharing_pill`, `unadopted_ax_dialog`, `qq_viewer`, and `viewer_menu`!
        let root_group = assemble_composited_group(
            root,
            &qq_chat,
            &session_layer0,
            &on_screen,
            &displays,
            99999,
            true,
            true,
            |p| p == qq_pid,
            |_| false,
            |_, _| true,
            |w| w.window_id == unadopted_ax_dialog.window_id,
        )
        .unwrap();
        assert_eq!(root_group.capture_rect, qq_chat.bounds);
        assert_eq!(root_group.physical_size, (2200, 1520));
        assert_eq!(
            root_group.keys(),
            vec![(49002, qq_pid), (37883, qq_pid), (37875, qq_pid)]
        );

        // 2. Child viewer stream group: capture_rect is STRICTLY `qq_viewer.bounds`,
        //    includes `viewer_menu` + `qq_viewer`, and EXCLUDES `qq_chat`, `qq_sticker_popover`, and `root_hover_gif`!
        let viewer_group = assemble_composited_group(
            viewer,
            &qq_viewer,
            &session_layer0,
            &on_screen,
            &displays,
            99999,
            true,
            true,
            |p| p == qq_pid,
            |_| false,
            |_, _| true,
            |w| w.window_id == unadopted_ax_dialog.window_id,
        )
        .unwrap();
        assert_eq!(viewer_group.capture_rect, qq_viewer.bounds);
        assert_eq!(viewer_group.physical_size, (1600, 1360));
        assert_eq!(viewer_group.keys(), vec![(49001, qq_pid), (48772, qq_pid)]);

        // 3. Presented hit routing on `viewer_group`: clicking inside `viewer_menu` hits `viewer_menu`;
        //    when `viewer_menu` closes, the newly uncovered spot on `qq_viewer` is protected for 500ms.
        let mut presented = Presented::default();
        presented.publish_group(
            now,
            viewer.id(),
            viewer_group.capture_rect,
            &viewer_group.windows,
        );
        let nx_menu = ((740. - qq_viewer.bounds.x) / qq_viewer.bounds.w) as f32;
        let ny_menu = ((720. - qq_viewer.bounds.y) / qq_viewer.bounds.h) as f32;
        assert_eq!(
            presented
                .classify_normalized_point(nx_menu, ny_menu, now, &on_screen, true, |_| false)
                .1,
            GroupHitDecision::HitWindow(viewer_group.windows[0])
        );

        let on_screen_no_menu = [qq_viewer.clone(), qq_chat.clone()];
        let viewer_no_menu = assemble_composited_group(
            viewer,
            &qq_viewer,
            &session_layer0,
            &on_screen_no_menu,
            &displays,
            99999,
            true,
            true,
            |p| p == qq_pid,
            |_| false,
            |_, _| true,
            |_| false,
        )
        .unwrap();
        assert_eq!(viewer_no_menu.capture_rect, qq_viewer.bounds);
        let t_close = now + Duration::from_millis(50);
        presented.publish_group(
            t_close,
            viewer.id(),
            viewer_no_menu.capture_rect,
            &viewer_no_menu.windows,
        );
        assert_eq!(
            presented
                .classify_normalized_point(
                    nx_menu,
                    ny_menu,
                    t_close + Duration::from_millis(100),
                    &on_screen_no_menu,
                    true,
                    |_| false,
                )
                .1,
            GroupHitDecision::BlockStale
        );
        assert_eq!(
            presented
                .classify_normalized_point(
                    nx_menu,
                    ny_menu,
                    t_close + Duration::from_millis(550),
                    &on_screen_no_menu,
                    true,
                    |_| false,
                )
                .1,
            GroupHitDecision::HitWindow(viewer_no_menu.windows[0])
        );
    }

    #[test]
    fn wechat_and_qq_sticker_panels_nudge_inside_parent_and_keep_zero_capture_rect_growth() {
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
        // Overhanging sticker popover protruding LEFT (x=220 < 362) and ABOVE (y=90 < 180):
        // `fit_overlay_inside_parent` computes the exact nudged position `(362, 180)` inside `wechat_chat.bounds`!
        let raw_sticker_bounds = LogicalRect {
            x: 220.,
            y: 90.,
            w: 740.,
            h: 460.,
        };
        assert_eq!(
            fit_overlay_inside_parent(raw_sticker_bounds, wechat_chat.bounds),
            Some(CGPoint::new(362., 180.))
        );
        // Already inside parent -> no AX nudge required
        assert_eq!(
            fit_overlay_inside_parent(
                LogicalRect {
                    x: 400.,
                    y: 220.,
                    w: 740.,
                    h: 460.,
                },
                wechat_chat.bounds
            ),
            None
        );
        // Larger than parent -> returns None (not nudged; still clamped to parent capture_rect)
        assert_eq!(
            fit_overlay_inside_parent(
                LogicalRect {
                    x: 200.,
                    y: 100.,
                    w: 1300.,
                    h: 500.,
                },
                wechat_chat.bounds
            ),
            None
        );

        // Even BEFORE or WITHOUT AX nudging (e.g. non-movable overlay or protruding IME candidate strip),
        // `group.capture_rect` is STRICTLY clamped to `wechat_chat.bounds` (0px growth, 0 black bars)!
        let sticker_popover = win(
            47623,
            wechat_pid,
            8,
            "微信",
            "表情",
            (220., 90., 740., 460.),
        );
        let sticker_gif_preview = win(
            49113,
            appex_pid,
            21,
            "微信",
            "预览",
            (340., 160., 140., 140.),
        );
        let ime_candidate = win(
            12,
            ime_pid,
            100,
            "SCIM_Extension",
            "",
            (380., 190., 420., 42.),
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
            &[root],
            &on_screen,
            &displays,
            99999,
            true,
            true,
            |p| p == wechat_pid || p == appex_pid,
            |p| p == ime_pid,
            |w, _| w.window_id != own_click_through_wm.window_id,
            |_| false,
        )
        .unwrap();

        assert_eq!(
            group.keys(),
            vec![
                (12, ime_pid),
                (49113, appex_pid),
                (47623, wechat_pid),
                (39113, wechat_pid),
            ]
        );
        // Zero-resize invariant: `capture_rect` is 100% identical to `wechat_chat.bounds`!
        assert_eq!(group.capture_rect, wechat_chat.bounds);
        assert_eq!(group.physical_size, (2400, 1520));

        // When another app is frontmost (`app_is_frontmost == false`), system IME is excluded while
        // the app's own visible windows/popovers remain cleanly composited without desktop bleed.
        let group_unfocused = assemble_composited_group(
            root,
            &wechat_chat,
            &[root],
            &on_screen,
            &displays,
            99999,
            false,
            true,
            |p| p == wechat_pid || p == appex_pid,
            |p| p == ime_pid,
            |w, _| w.window_id != own_click_through_wm.window_id,
            |_| false,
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
