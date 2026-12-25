//! Scoped top-level `layer == 0` child / media-viewer / Electron popup window set for macOS
//! Remote Application multi-window composition (`组合显示`).
//!
//! Tracks all session-active `layer == 0` child windows belonging to the target app (or helper
//! binaries bundled inside the same outer `.app`, such as WeChat's `WeChatAppEx` / `wxplayer`) so
//! they composite together simultaneously with `root` in real WindowServer Z-order:
//! * Pre-existing `on_screen` sibling windows already open before the session starts are recorded
//!   in `baseline_siblings` so unrelated browser/document windows are not merged unprompted;
//! * Any non-baseline `layer == 0` window that opens or flips `on_screen: false -> true` while the
//!   app is frontmost (or during an armed interaction) — including QQ/WeChat `图片查看器`, `预览`,
//!   chat history, settings dialogs, Electron sticker `BrowserWindow`s, and `120×120` sticker GIF
//!   hover previews — is automatically adopted without requiring a click trigger;
//! * Pre-existing background siblings in `baseline_siblings` (such as a pooled background viewer)
//!   are adopted when raised above `root` during an armed interaction;
//! * Clicking back on the exposed region of `root` beside `图片查看器` (raising `root` above the
//!   child in Z-order) retains the child in `ChildScope` until it actually closes!

use std::collections::HashSet;
use std::time::{Duration, Instant};

use super::Window;
use super::geometry::{
    CgWindowInfo, LogicalRect, MIN_SIBLING_WINDOW_HEIGHT, MIN_SIBLING_WINDOW_WIDTH,
    is_inside_menubar_strip,
};

const CHILD_TRIGGER_TTL: Duration = Duration::from_secs(3);
const MAX_CHILD_WINDOWS: usize = 12;
/// Maximum gap (in logical points) for a small `< 160×100` untitled `layer == 0` popup/preview
/// (such as WeChat's `120×120` sticker GIF hover preview) to be considered anchored to the app
/// group rather than an isolated screen-edge Stage Manager thumbnail or Dock helper.
pub(super) const SMALL_POPUP_PROXIMITY_PT: f64 = 64.0;

/// Returns `true` for tiny (`< 160×100`) untitled `layer == 0` transient hover previews
/// (such as WeChat/QQ `120×120` sticker GIF hover tooltips). These composite in-place onto their
/// owning `layer == 0` window rather than spawning a separate local child window.
pub(super) fn is_tiny_untitled_hover_tooltip(w: &CgWindowInfo) -> bool {
    w.layer == 0
        && w.name.trim().is_empty()
        && (w.bounds.w < MIN_SIBLING_WINDOW_WIDTH || w.bounds.h < MIN_SIBLING_WINDOW_HEIGHT)
}

#[derive(Clone, Debug)]
struct ChildTrigger {
    expires_at: Instant,
    pre_existing_above_root: HashSet<u32>,
}

#[derive(Clone, Debug, Default)]
pub(super) struct ChildScope {
    initialized: bool,
    baseline_siblings: HashSet<u32>,
    trigger: Option<ChildTrigger>,
    children: Vec<Window>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(super) struct ReconcileOutcome {
    /// Active adopted `layer == 0` child windows ordered front-to-back as currently on screen.
    pub(super) children: Vec<Window>,
    /// Newly adopted `layer == 0` child windows on this tick (candidates for display-fit nudging).
    pub(super) newly_adopted: Vec<Window>,
    /// `true` when an adopted child window that was previously in front closed on this tick.
    pub(super) closed_front: bool,
}

/// Extract the outermost `.app` bundle directory from a macOS executable path
/// (e.g. `"/Applications/WeChat.app/Contents/Frameworks/wxplayer"` -> `Some("/Applications/WeChat.app")`).
pub(super) fn app_bundle_root(exec_path: &str) -> Option<&str> {
    let idx = exec_path.find(".app/Contents/")?;
    let root = &exec_path[..idx + 4];
    (root.starts_with('/') && root.len() > 5).then_some(root)
}

pub(super) fn pid_exec_path(pid: u32) -> Option<String> {
    let mut path = [0u8; 4096];
    let n = unsafe { libc::proc_pidpath(pid as i32, path.as_mut_ptr().cast(), path.len() as u32) };
    if n <= 0 {
        return None;
    }
    std::ffi::CStr::from_bytes_until_nul(&path)
        .ok()
        .and_then(|s| s.to_str().ok())
        .map(str::to_owned)
}

/// Returns `true` when `candidate_pid` is either `root_pid` itself or a helper executable
/// bundled inside the exact same outer `.app` bundle (e.g. WeChat `wxplayer` / `WeChatAppEx`).
pub(super) fn same_app_bundle(root_pid: u32, candidate_pid: u32) -> bool {
    if candidate_pid == root_pid {
        return true;
    }
    let (Some(root_exec), Some(cand_exec)) = (pid_exec_path(root_pid), pid_exec_path(candidate_pid))
    else {
        return false;
    };
    match (app_bundle_root(&root_exec), app_bundle_root(&cand_exec)) {
        (Some(a), Some(b)) => a == b,
        _ => false,
    }
}

/// Detect Stage Manager (`台前调度`) strip thumbnails and detached tiny helper icons:
/// 1) Any window paired with a `WindowManager` container window of virtually identical bounds
///    (verified on `mac-xiling` where `WindowManager` places a matching container over strip items);
/// 2) Any small (`< 160×100`) untitled `layer == 0` window detached (`> 64pt`) from `root` and
///    all active group windows (such as edge strip thumbnails or `(0, 580, 54, 54)` Dock helpers),
///    while preserving in-app `120×120` sticker GIF hover previews overlapping/adjacent to the group.
pub(super) fn is_stage_manager_or_detached_helper(
    w: &CgWindowInfo,
    on_screen: &[CgWindowInfo],
    anchor_rects: &[LogicalRect],
) -> bool {
    let paired_with_window_manager = on_screen.iter().any(|wm| {
        wm.window_id != w.window_id
            && wm.owner.trim().eq_ignore_ascii_case("WindowManager")
            && wm.bounds.nearly_equals(w.bounds, 4.0)
    });
    if paired_with_window_manager {
        return true;
    }
    let is_small_untitled = is_tiny_untitled_hover_tooltip(w);
    if is_small_untitled && !anchor_rects.is_empty() {
        let near_group = anchor_rects
            .iter()
            .any(|r| r.within_margin(w.bounds, SMALL_POPUP_PROXIMITY_PT));
        if !near_group {
            return true;
        }
    }
    false
}

impl ChildScope {
    pub(super) fn clear(&mut self) {
        self.initialized = false;
        self.baseline_siblings.clear();
        self.trigger = None;
        self.children.clear();
    }

    pub(super) fn children(&self) -> &[Window] {
        &self.children
    }

    pub(super) fn has_children(&self) -> bool {
        !self.children.is_empty()
    }

    pub(super) fn is_armed(&self, now: Instant) -> bool {
        self.trigger.as_ref().is_some_and(|t| now <= t.expires_at)
    }

    pub(super) fn arm(&mut self, now: Instant, root: Window, on_screen: &[CgWindowInfo]) {
        if let Some(existing) = &mut self.trigger
            && now <= existing.expires_at
        {
            existing.expires_at = (now + CHILD_TRIGGER_TTL).max(existing.expires_at);
            return;
        }
        let root_idx = on_screen
            .iter()
            .position(|w| w.window_id == root.window_id && w.pid == root.pid)
            .unwrap_or(0);
        let pre_existing_above_root = on_screen[..root_idx]
            .iter()
            .filter(|w| !self.children.iter().any(|c| c.window_id == w.window_id))
            .map(|w| w.window_id)
            .collect();
        self.trigger = Some(ChildTrigger {
            expires_at: now + CHILD_TRIGGER_TTL,
            pre_existing_above_root,
        });
    }

    pub(super) fn extend(&mut self, now: Instant) {
        if let Some(t) = &mut self.trigger
            && now <= t.expires_at
        {
            t.expires_at = (now + CHILD_TRIGGER_TTL).max(t.expires_at);
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn reconcile(
        &mut self,
        now: Instant,
        root: Window,
        on_screen: &[CgWindowInfo],
        root_display: Option<LogicalRect>,
        menubar_h: f64,
        self_pid: u32,
        app_is_frontmost: bool,
        same_app: impl Fn(u32) -> bool,
        is_interactive_window: impl Fn(&CgWindowInfo, usize) -> bool,
    ) -> ReconcileOutcome {
        if self.trigger.as_ref().is_some_and(|t| now > t.expires_at) {
            self.trigger = None;
        }
        let armed = self.is_armed(now);

        // Initialize baseline on-screen siblings on first observation so unrelated already-open
        // document/browser windows do not auto-merge unless later raised by user interaction.
        if !self.initialized {
            self.initialized = true;
            for (idx, w) in on_screen.iter().enumerate() {
                if w.window_id != root.window_id
                    && w.pid != self_pid
                    && w.on_screen
                    && w.layer == 0
                    && !is_tiny_untitled_hover_tooltip(w)
                    && w.alpha > 0.0
                    && w.bounds.w >= 16.0
                    && w.bounds.h >= 12.0
                    && same_app(w.pid)
                {
                    // If the session was already armed before the first reconcile, only treat
                    // windows pre-existing above root at arm time as baseline.
                    let in_armed_new = armed
                        && self.trigger.as_ref().is_some_and(|t| {
                            !t.pre_existing_above_root.contains(&w.window_id)
                        })
                        && is_interactive_window(w, idx);
                    if !in_armed_new {
                        self.baseline_siblings.insert(w.window_id);
                    }
                }
            }
        } else {
            // Any baseline window that hides/closes (e.g. returning to WeChat/QQ's off-screen pool)
            // loses its baseline exemption so a future `on_screen: false -> true` transition is adopted!
            self.baseline_siblings.retain(|id| {
                on_screen
                    .iter()
                    .any(|w| w.window_id == *id && w.on_screen && w.layer == 0 && w.alpha > 0.0)
            });
        }

        let prev_front_child = self.children.first().copied();
        let prev_had_front_over_root = prev_front_child.is_some_and(|front_c| {
            let c_pos = on_screen
                .iter()
                .position(|w| w.window_id == front_c.window_id && w.pid == front_c.pid);
            c_pos.is_none()
        });

        // Retain all adopted children that are still visible on screen (even if `root` was clicked
        // and raised in front of them!).
        let before_len = self.children.len();
        self.children.retain(|c| {
            on_screen.iter().any(|w| {
                w.window_id == c.window_id
                    && w.pid == c.pid
                    && w.on_screen
                    && w.layer == 0
                    && w.alpha > 0.0
                    && w.bounds.w >= 16.0
                    && w.bounds.h >= 12.0
            })
        });
        let closed_front = self.children.len() < before_len && prev_had_front_over_root;

        // Build anchor rectangles (root + currently retained children) for small-popup proximity checks.
        let mut anchors: Vec<LogicalRect> = Vec::with_capacity(1 + self.children.len());
        if let Some(rw) = on_screen
            .iter()
            .find(|w| w.window_id == root.window_id && w.pid == root.pid)
        {
            anchors.push(rw.bounds);
        }
        for c in &self.children {
            if let Some(cw) = on_screen
                .iter()
                .find(|w| w.window_id == c.window_id && w.pid == c.pid)
            {
                anchors.push(cw.bounds);
            }
        }

        let root_idx = on_screen
            .iter()
            .position(|w| w.window_id == root.window_id && w.pid == root.pid)
            .unwrap_or(on_screen.len());

        let mut newly_adopted = Vec::new();
        if (app_is_frontmost || armed) && self.children.len() < MAX_CHILD_WINDOWS {
            for (idx, w) in on_screen.iter().enumerate() {
                if self.children.len() >= MAX_CHILD_WINDOWS {
                    break;
                }
                if w.window_id == root.window_id
                    || w.pid == self_pid
                    || w.pid == 0
                    || !w.on_screen
                    || w.layer != 0
                    || is_tiny_untitled_hover_tooltip(w)
                    || w.alpha <= 0.0
                    || w.bounds.w < 16.0
                    || w.bounds.h < 12.0
                    || self.children.iter().any(|c| c.window_id == w.window_id)
                {
                    continue;
                }
                if let Some(disp) = root_display {
                    // Reject full-width top menu bar proxy windows (e.g. `0,0,1920,30` in QQ/WeChat).
                    if w.name.trim().is_empty()
                        && is_inside_menubar_strip(w.bounds, disp, menubar_h)
                        && w.bounds.w >= disp.w * 0.85
                    {
                        continue;
                    }
                    // Reject full-display untitled click-through overlays.
                    if w.name.trim().is_empty()
                        && disp.w > 0.0
                        && disp.h > 0.0
                        && w.bounds.intersection_area(disp) >= 0.88 * disp.w * disp.h
                        && !is_interactive_window(w, idx)
                    {
                        continue;
                    }
                }
                if !same_app(w.pid) {
                    continue;
                }
                if is_stage_manager_or_detached_helper(w, on_screen, &anchors) {
                    continue;
                }
                let is_baseline = self.baseline_siblings.contains(&w.window_id);
                if is_baseline {
                    // A pre-existing baseline window is adopted only when an armed session
                    // interaction raises it above `root` (and it wasn't already above `root`
                    // when armed) and meets standard sibling dimensions.
                    let eligible_reuse = armed
                        && idx < root_idx
                        && w.bounds.w >= MIN_SIBLING_WINDOW_WIDTH
                        && w.bounds.h >= MIN_SIBLING_WINDOW_HEIGHT
                        && self.trigger.as_ref().is_some_and(|t| {
                            !t.pre_existing_above_root.contains(&w.window_id)
                        });
                    if !eligible_reuse {
                        continue;
                    }
                }
                if !is_interactive_window(w, idx) {
                    continue;
                }
                self.baseline_siblings.remove(&w.window_id);
                let win = Window {
                    window_id: w.window_id,
                    pid: w.pid,
                };
                self.children.push(win);
                anchors.push(w.bounds);
                newly_adopted.push(win);
            }
        }

        if !newly_adopted.is_empty() {
            self.trigger = None;
        }

        // Keep `self.children` sorted strictly front-to-back matching `on_screen` Z-order.
        self.children.sort_by_key(|c| {
            on_screen
                .iter()
                .position(|w| w.window_id == c.window_id && w.pid == c.pid)
                .unwrap_or(usize::MAX)
        });

        ReconcileOutcome {
            children: self.children.clone(),
            newly_adopted,
            closed_front,
        }
    }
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

    #[test]
    fn multi_window_child_scope_composites_viewers_hover_stickers_and_retains_on_root_focus() {
        let t0 = Instant::now();
        let self_pid = 65875;
        let qq_pid = 83791;
        let root = Window::from_parts(37875, qq_pid);
        let disp = Some(LogicalRect {
            x: 0.,
            y: 0.,
            w: 1920.,
            h: 1080.,
        });
        let qq_chat = win(37875, qq_pid, 0, "QQ", "QQ", (234., 221., 1572., 859.));
        let old_bg_viewer = win(48377, qq_pid, 0, "QQ", "图片查看器", (650., 115., 620., 823.));
        let new_viewer = win(48777, qq_pid, 0, "QQ", "图片查看器", (423., 187., 1074., 680.));
        let stage_mgr_wm = win(365, 670, 0, "WindowManager", "", (-240., 754., 164., 147.));
        let stage_mgr_paired = win(37884, qq_pid, 0, "QQ", "", (-240., 754., 164., 147.));
        let stage_mgr_edge = win(37885, qq_pid, 0, "QQ", "", (15., 608., 140., 130.));
        let parking_1x1 = win(37877, qq_pid, 0, "QQ", "", (960., 476., 1., 1.));
        let menubar_proxy = win(49509, qq_pid, 0, "QQ", "", (0., 0., 1920., 30.));
        let click_through_wm = win(49000, qq_pid, 0, "QQ", "", (234., 221., 1572., 859.));
        let hover_sticker_panel = win(37883, qq_pid, 0, "QQ", "", (320., 310., 480., 420.));
        let hover_gif_preview = win(45454, qq_pid, 0, "QQ", "", (440., 210., 120., 120.));

        let mut scope = ChildScope::default();

        // 1. Initial snapshot records pre-existing `old_bg_viewer` in baseline_siblings without merging it.
        let out = scope.reconcile(
            t0,
            root,
            &[qq_chat.clone(), old_bg_viewer.clone()],
            disp,
            30.0,
            self_pid,
            true,
            |p| p == qq_pid,
            |_, _| true,
        );
        assert!(out.children.is_empty());

        // 2. Hovering 😀 (NO click / NOT armed!) flips Electron sticker panel & 120x120 GIF preview
        // `on_screen: false -> true`. Standard >=160x100 `hover_sticker_panel` is adopted as an
        // independent child window, while tiny <160x100 untitled `hover_gif_preview` stays out of
        // `ChildScope` so `popup_scope` composites it in-place onto its owning window!
        let out = scope.reconcile(
            t0 + Duration::from_millis(80),
            root,
            &[
                menubar_proxy,
                click_through_wm.clone(),
                stage_mgr_wm,
                stage_mgr_paired,
                stage_mgr_edge,
                parking_1x1,
                hover_gif_preview.clone(),
                hover_sticker_panel.clone(),
                qq_chat.clone(),
                old_bg_viewer.clone(),
            ],
            disp,
            30.0,
            self_pid,
            true,
            |p| p == qq_pid,
            |w, _| w.window_id != click_through_wm.window_id,
        );
        assert!(is_tiny_untitled_hover_tooltip(&hover_gif_preview));
        assert!(!is_tiny_untitled_hover_tooltip(&hover_sticker_panel));
        assert_eq!(out.children, vec![Window::from_parts(37883, qq_pid)]);

        // 3. Sticker panel closes and `new_viewer` opens -> `new_viewer` is adopted.
        let out = scope.reconcile(
            t0 + Duration::from_secs(1),
            root,
            &[new_viewer.clone(), qq_chat.clone(), old_bg_viewer.clone()],
            disp,
            30.0,
            self_pid,
            true,
            |p| p == qq_pid,
            |_, _| true,
        );
        let viewer_win = Window::from_parts(48777, qq_pid);
        assert_eq!(out.children, vec![viewer_win]);
        assert_eq!(out.newly_adopted, vec![viewer_win]);

        // 4. User clicks on exposed `qq_chat` beside `new_viewer`, raising `qq_chat` ABOVE `new_viewer`!
        // `new_viewer` MUST remain in `ChildScope` so both stay composited together!
        let out = scope.reconcile(
            t0 + Duration::from_secs(5),
            root,
            &[qq_chat.clone(), new_viewer.clone(), old_bg_viewer.clone()],
            disp,
            30.0,
            self_pid,
            true,
            |p| p == qq_pid,
            |_, _| true,
        );
        assert_eq!(out.children, vec![viewer_win]);
        assert!(!out.closed_front);

        // 5. Reusing/raising pre-existing `old_bg_viewer` on an armed image click in `qq_chat` adopts it too,
        // resulting in BOTH viewers + `qq_chat` tracked simultaneously in front-to-back order.
        scope.arm(
            t0 + Duration::from_secs(6),
            root,
            &[qq_chat.clone(), new_viewer.clone(), old_bg_viewer.clone()],
        );
        let out = scope.reconcile(
            t0 + Duration::from_secs(6) + Duration::from_millis(50),
            root,
            &[old_bg_viewer.clone(), qq_chat.clone(), new_viewer.clone()],
            disp,
            30.0,
            self_pid,
            true,
            |p| p == qq_pid,
            |_, _| true,
        );
        let reused_win = Window::from_parts(48377, qq_pid);
        assert_eq!(out.children, vec![reused_win, viewer_win]);

        // 6. Closing `old_bg_viewer` reports `closed_front = true` and leaves `viewer_win`;
        // closing `viewer_win` returns cleanly to empty children (just `root`).
        let out = scope.reconcile(
            t0 + Duration::from_secs(7),
            root,
            &[qq_chat.clone(), new_viewer],
            disp,
            30.0,
            self_pid,
            true,
            |p| p == qq_pid,
            |_, _| true,
        );
        assert_eq!(out.children, vec![viewer_win]);
        assert!(out.closed_front);

        let out = scope.reconcile(
            t0 + Duration::from_secs(8),
            root,
            std::slice::from_ref(&qq_chat),
            disp,
            30.0,
            self_pid,
            true,
            |p| p == qq_pid,
            |_, _| true,
        );
        assert!(out.children.is_empty());
    }

    #[test]
    fn app_bundle_root_matches_wechat_helpers_and_rejects_unrelated_binaries() {
        let wechat_main = app_bundle_root("/Applications/WeChat.app/Contents/MacOS/WeChat");
        let wxplayer = app_bundle_root("/Applications/WeChat.app/Contents/Frameworks/wxplayer");
        let appex = app_bundle_root(
            "/Applications/WeChat.app/Contents/MacOS/WeChatAppEx.app/Contents/MacOS/WeChatAppEx",
        );
        let qq = app_bundle_root("/Applications/QQ.app/Contents/MacOS/QQ");
        assert_eq!(wechat_main, Some("/Applications/WeChat.app"));
        assert_eq!(wechat_main, wxplayer);
        assert_eq!(wechat_main, appex);
        assert_ne!(wechat_main, qq);
        assert_eq!(app_bundle_root("/usr/libexec/lsd"), None);
    }
}
