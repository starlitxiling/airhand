//! Scoped top-level `layer == 0` child / media-viewer window stack for macOS Remote Application.
//!
//! When a remote user clicks an image/file/button (or triggers an action key) inside a shared
//! application window (such as QQ's `图片查看器` or WeChat's `预览` / `PreviewWindow`), macOS apps
//! frequently present a separate `layer == 0` `AXStandardWindow` centered on the screen rather
//! than a small `layer > 0` popup inside the parent window's bounds. `ChildScope` tracks a
//! bounded stack of such session-triggered child windows above `root` and pops back automatically
//! when the child window closes or moves behind an ancestor on the stack.

use std::collections::HashSet;
use std::time::{Duration, Instant};

use super::Window;
use super::geometry::{CgWindowInfo, MIN_SIBLING_WINDOW_HEIGHT, MIN_SIBLING_WINDOW_WIDTH};
use super::hit_test::is_listable_window;

const CHILD_TRIGGER_TTL: Duration = Duration::from_secs(3);
const MAX_CHILD_STACK: usize = 8;

#[derive(Clone, Debug)]
struct ChildTrigger {
    armed_for: Window,
    expires_at: Instant,
    pre_existing_above: HashSet<u32>,
}

#[derive(Clone, Debug, Default)]
pub(super) struct ChildScope {
    trigger: Option<ChildTrigger>,
    stack: Vec<Window>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct ReconcileOutcome {
    pub(super) active: Window,
    /// Set when a previously active child window closed or fell behind an ancestor on the stack,
    /// allowing the caller to restore `AXMain` / `AXFocused` / Z-front to `active` if frontmost.
    pub(super) popped_from: Option<Window>,
}

/// Extract the outermost `.app` bundle directory from a macOS executable path
/// (e.g. `"/Applications/WeChat.app/Contents/Frameworks/wxplayer"` -> `Some("/Applications/WeChat.app")`).
fn app_bundle_root(exec_path: &str) -> Option<&str> {
    let idx = exec_path.find(".app/Contents/")?;
    let root = &exec_path[..idx + 4];
    (root.starts_with('/') && root.len() > 5).then_some(root)
}

fn pid_exec_path(pid: u32) -> Option<String> {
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

impl ChildScope {
    pub(super) fn clear(&mut self) {
        self.trigger = None;
        self.stack.clear();
    }

    pub(super) fn active_window(&self, root: Window) -> Window {
        self.stack.last().copied().unwrap_or(root)
    }

    pub(super) fn has_children(&self) -> bool {
        !self.stack.is_empty()
    }

    pub(super) fn is_armed(&self, now: Instant) -> bool {
        self.trigger.as_ref().is_some_and(|t| now <= t.expires_at)
    }

    pub(super) fn drop_window(&mut self, dead: Window) {
        self.stack.retain(|w| *w != dead);
        if self.trigger.as_ref().is_some_and(|t| t.armed_for == dead) {
            self.trigger = None;
        }
    }

    fn prune_stack(&mut self, root: Window, on_screen: &[CgWindowInfo]) -> Option<Window> {
        let prev_active = self.stack.last().copied();
        self.stack.retain(|c| {
            on_screen.iter().any(|w| {
                w.window_id == c.window_id
                    && w.pid == c.pid
                    && w.on_screen
                    && w.layer == 0
                    && w.alpha > 0.0
            })
        });

        let pos_of = |win: Window| -> Option<usize> {
            on_screen
                .iter()
                .position(|w| w.window_id == win.window_id && w.pid == win.pid)
        };
        let mut best_len = self.stack.len();
        let mut best_pos = self
            .stack
            .last()
            .and_then(|&c| pos_of(c))
            .unwrap_or(usize::MAX);
        if let Some(root_pos) = pos_of(root)
            && root_pos < best_pos
        {
            best_pos = root_pos;
            best_len = 0;
        }
        for (i, &child) in self.stack.iter().enumerate() {
            if let Some(p) = pos_of(child)
                && p < best_pos
            {
                best_pos = p;
                best_len = i + 1;
            }
        }
        self.stack.truncate(best_len);

        let cur_active = self.active_window(root);
        if self
            .trigger
            .as_ref()
            .is_some_and(|t| t.armed_for != cur_active)
        {
            self.trigger = None;
        }
        prev_active.filter(|&prev| prev != cur_active)
    }

    pub(super) fn arm(&mut self, now: Instant, root: Window, on_screen: &[CgWindowInfo]) {
        let _ = self.prune_stack(root, on_screen);
        let active = self.active_window(root);
        if let Some(existing) = &mut self.trigger
            && existing.armed_for == active
            && now <= existing.expires_at
        {
            existing.expires_at = (now + CHILD_TRIGGER_TTL).max(existing.expires_at);
            return;
        }
        let Some(active_idx) = on_screen
            .iter()
            .position(|w| w.window_id == active.window_id && w.pid == active.pid)
        else {
            return;
        };
        let pre_existing_above = on_screen[..active_idx]
            .iter()
            .map(|w| w.window_id)
            .collect();
        self.trigger = Some(ChildTrigger {
            armed_for: active,
            expires_at: now + CHILD_TRIGGER_TTL,
            pre_existing_above,
        });
    }

    pub(super) fn extend(&mut self, now: Instant) {
        if let Some(t) = &mut self.trigger
            && now <= t.expires_at
        {
            t.expires_at = (now + CHILD_TRIGGER_TTL).max(t.expires_at);
        }
    }

    fn is_candidate_shape(&self, root: Window, w: &CgWindowInfo, self_pid: u32) -> bool {
        let Some(trigger) = &self.trigger else {
            return false;
        };
        !trigger.pre_existing_above.contains(&w.window_id)
            && w.window_id != root.window_id
            && !self.stack.iter().any(|c| c.window_id == w.window_id)
            && is_listable_window(w, self_pid)
            && w.bounds.w >= MIN_SIBLING_WINDOW_WIDTH
            && w.bounds.h >= MIN_SIBLING_WINDOW_HEIGHT
    }

    pub(super) fn reconcile(
        &mut self,
        now: Instant,
        root: Window,
        on_screen: &[CgWindowInfo],
        self_pid: u32,
        same_app: impl Fn(u32) -> bool,
        is_interactive_window: impl Fn(&CgWindowInfo, usize) -> bool,
    ) -> ReconcileOutcome {
        let popped_from = self.prune_stack(root, on_screen);
        let current_active = self.active_window(root);
        if self.trigger.as_ref().is_some_and(|t| now > t.expires_at) {
            self.trigger = None;
        }
        if self.trigger.is_some() && self.stack.len() < MAX_CHILD_STACK {
            let limit = on_screen
                .iter()
                .position(|w| {
                    w.window_id == current_active.window_id && w.pid == current_active.pid
                })
                .unwrap_or(0);
            let adopted = on_screen[..limit]
                .iter()
                .enumerate()
                .find(|&(idx, w)| {
                    self.is_candidate_shape(root, w, self_pid)
                        && same_app(w.pid)
                        && is_interactive_window(w, idx)
                })
                .map(|(_, w)| Window {
                    window_id: w.window_id,
                    pid: w.pid,
                });
            if let Some(child) = adopted {
                self.stack.push(child);
                self.trigger = None;
                return ReconcileOutcome {
                    active: child,
                    popped_from: None,
                };
            }
        }
        ReconcileOutcome {
            active: current_active,
            popped_from,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::host::capture::window::geometry::LogicalRect;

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
    fn qq_and_wechat_image_viewers_push_reuse_chain_and_pop_cleanly() {
        let t0 = Instant::now();
        let self_pid = 65875;
        let qq_pid = 83791;
        let root = Window::from_parts(37875, qq_pid);
        // Exact mac-xiling geometry: QQ chat extends below 1920x1080; viewer opens centered above it.
        let qq_chat = win(37875, qq_pid, 0, "QQ", "QQ", (234., 565., 1572., 859.));
        let old_bg_viewer = win(48377, qq_pid, 0, "QQ", "图片查看器", (650., 115., 620., 823.));
        let new_viewer = win(48777, qq_pid, 0, "QQ", "图片查看器", (423., 187., 1074., 680.));
        let stage_mgr_thumb = win(37884, qq_pid, 0, "QQ", "", (15., 608., 140., 130.));
        let click_through_wm = win(49000, qq_pid, 0, "QQ", "", (234., 565., 1572., 859.));
        let save_dialog = win(49010, qq_pid, 0, "QQ", "另存为", (580., 260., 520., 380.));

        let mut scope = ChildScope::default();

        // 1. Without a remote interaction trigger, a sibling coming to front is NOT adopted.
        let out = scope.reconcile(
            t0,
            root,
            &[new_viewer.clone(), qq_chat.clone()],
            self_pid,
            |p| p == qq_pid,
            |_, _| true,
        );
        assert_eq!(out.active, root);
        assert_eq!(out.popped_from, None);

        // 2. Arm on click while old_bg_viewer sits BEHIND qq_chat. Stage Manager thumbnail and
        // click-through watermark must be ignored, while new_viewer spawned above qq_chat is adopted.
        let before_click = [qq_chat.clone(), old_bg_viewer.clone()];
        scope.arm(t0, root, &before_click);
        let with_noise_and_viewer = [
            click_through_wm.clone(),
            stage_mgr_thumb,
            new_viewer.clone(),
            qq_chat.clone(),
            old_bg_viewer.clone(),
        ];
        let out = scope.reconcile(
            t0 + Duration::from_millis(90),
            root,
            &with_noise_and_viewer,
            self_pid,
            |p| p == qq_pid,
            |w, _| w.window_id != click_through_wm.window_id,
        );
        let viewer_win = Window::from_parts(48777, qq_pid);
        assert_eq!(out.active, viewer_win);
        assert_eq!(out.popped_from, None);

        // 3. Adopted viewer remains active well beyond 30s (e.g. 2 minutes viewing/zooming).
        let out = scope.reconcile(
            t0 + Duration::from_secs(120),
            root,
            &[new_viewer.clone(), qq_chat.clone(), old_bg_viewer.clone()],
            self_pid,
            |p| p == qq_pid,
            |_, _| true,
        );
        assert_eq!(out.active, viewer_win);

        // 4. Chained child window (e.g. Save As / Forward opened from inside image viewer).
        let viewer_stack = [new_viewer.clone(), qq_chat.clone()];
        scope.arm(t0 + Duration::from_secs(121), root, &viewer_stack);
        let out = scope.reconcile(
            t0 + Duration::from_secs(121) + Duration::from_millis(80),
            root,
            &[save_dialog.clone(), new_viewer.clone(), qq_chat.clone()],
            self_pid,
            |p| p == qq_pid,
            |_, _| true,
        );
        let save_win = Window::from_parts(49010, qq_pid);
        assert_eq!(out.active, save_win);

        // Closing save_dialog pops back to new_viewer, NOT all the way to root.
        let out = scope.reconcile(
            t0 + Duration::from_secs(122),
            root,
            &[new_viewer.clone(), qq_chat.clone()],
            self_pid,
            |p| p == qq_pid,
            |_, _| true,
        );
        assert_eq!(out.active, viewer_win);
        assert_eq!(out.popped_from, Some(save_win));

        // 5. Clicking close (×) on new_viewer arms trigger on new_viewer, then new_viewer closes.
        // Even if an old unadopted sibling (old_bg_viewer) sits above qq_chat after close,
        // closing new_viewer MUST NOT adopt old_bg_viewer; it must pop cleanly back to root!
        scope.arm(
            t0 + Duration::from_secs(123),
            root,
            &[new_viewer.clone(), old_bg_viewer.clone(), qq_chat.clone()],
        );
        let out = scope.reconcile(
            t0 + Duration::from_secs(123) + Duration::from_millis(40),
            root,
            &[old_bg_viewer.clone(), qq_chat.clone()],
            self_pid,
            |p| p == qq_pid,
            |_, _| true,
        );
        assert_eq!(out.active, root);
        assert_eq!(out.popped_from, Some(viewer_win));

        // 6. Reusing/raising an already-open background or pooled viewer (WeChat PreviewWindow
        // or QQ background viewer raised above chat after clicking another image in root):
        scope.arm(
            t0 + Duration::from_secs(125),
            root,
            &[qq_chat.clone(), old_bg_viewer.clone()],
        );
        scope.extend(t0 + Duration::from_secs(127));
        let out = scope.reconcile(
            t0 + Duration::from_secs(129),
            root,
            &[old_bg_viewer.clone(), qq_chat.clone()],
            self_pid,
            |p| p == qq_pid,
            |_, _| true,
        );
        let reused_win = Window::from_parts(48377, qq_pid);
        assert_eq!(out.active, reused_win);

        // 7. "Locate in Chat" raising root above viewer pops viewer cleanly back to root.
        let out = scope.reconcile(
            t0 + Duration::from_secs(130),
            root,
            &[qq_chat, old_bg_viewer],
            self_pid,
            |p| p == qq_pid,
            |_, _| true,
        );
        assert_eq!(out.active, root);
        assert_eq!(out.popped_from, Some(reused_win));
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
