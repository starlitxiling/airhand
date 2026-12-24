//! macOS 单应用窗口弹出菜单 / IME 候选框合成作用域与过期点击防护。

use std::collections::HashSet;
use std::time::{Duration, Instant};

use objc2_core_foundation::CGPoint;

use super::geometry::{CgWindowInfo, LogicalRect};

#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) struct Popup {
    pub(super) id: u32,
    pub(super) pid: u32,
    pub(super) bounds: LogicalRect,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) enum PopupHitDecision {
    /// 命中当前已呈现的最顶层弹出菜单/子面板；调用方仍需通过 AppKit 确认它在最前。
    HitPopup(Popup),
    /// 命中已撤销或已关闭但尚未从画面撤下的陈旧弹出框区域；拦截点击防止误点穿到主窗口。
    BlockStale,
    /// 未命中任何有效或冷却中的弹出框区域；直接回退到主窗口边界与命中测试。
    FallbackToMain,
}

#[derive(Default)]
pub(super) struct Presented {
    window_id: Option<u32>,
    pub(super) parent: Option<LogicalRect>,
    pub(super) popups: Vec<Popup>,
    revoked: Vec<(Instant, LogicalRect)>,
}

impl Presented {
    pub(super) fn publish(&mut self, now: Instant, next: &[Popup]) {
        self.revoked.retain(|(until, _)| *until > now);
        if self.popups != next {
            for p in &self.popups {
                if !next.contains(p) {
                    self.revoked
                        .push((now + Duration::from_millis(500), p.bounds));
                }
            }
            self.popups.clear();
            self.popups.extend_from_slice(next);
        }
    }

    pub(super) fn publish_surface(
        &mut self,
        now: Instant,
        window_id: u32,
        parent: Option<LogicalRect>,
        next: &[Popup],
    ) {
        if self.window_id != Some(window_id) {
            self.window_id = Some(window_id);
            self.parent = parent;
            self.popups.clear();
            self.popups.extend_from_slice(next);
            self.revoked.clear();
            return;
        }
        self.parent = parent;
        self.publish(now, next);
    }

    pub(super) fn matches_surface(
        &self,
        active_wid: u32,
        live_bounds: LogicalRect,
        dragging: bool,
    ) -> bool {
        if self.window_id.is_some_and(|id| id != active_wid) {
            return false;
        }
        dragging || !self.parent.is_some_and(|b| b != live_bounds)
    }

    pub(super) fn revoked_at(&self, pt: CGPoint, now: Instant) -> bool {
        self.revoked
            .iter()
            .any(|(until, b)| *until > now && b.contains(pt))
    }

    pub(super) fn classify_point(
        &self,
        pt: CGPoint,
        now: Instant,
        visible: &[Popup],
        target_pid: u32,
        frontmost_pid: Option<u32>,
        windows: &[CgWindowInfo],
    ) -> PopupHitDecision {
        // `self.popups` is captured in front-to-back Z order, so the first match is topmost.
        if let Some(popup) = self.popups.iter().copied().find(|p| p.bounds.contains(pt)) {
            if visible.contains(&popup)
                && frontmost_pid == Some(target_pid)
                && windows.iter().any(|w| {
                    w.window_id == popup.id && w.pid == popup.pid && w.bounds == popup.bounds
                })
            {
                PopupHitDecision::HitPopup(popup)
            } else {
                PopupHitDecision::BlockStale
            }
        } else if self.revoked_at(pt, now) {
            PopupHitDecision::BlockStale
        } else {
            PopupHitDecision::FallbackToMain
        }
    }
}

#[derive(Default)]
pub(super) struct PopupScope {
    pub(super) trigger: Option<(Instant, Option<CGPoint>)>,
    last_sample: Option<Instant>,
    focus_gap: Option<Instant>,
    pub(super) existing: HashSet<u32>,
    pub(super) visible: Vec<Popup>,
}

impl PopupScope {
    pub(super) fn clear(&mut self) {
        self.trigger = None;
        self.last_sample = None;
        self.focus_gap = None;
        self.existing.clear();
        self.visible.clear();
    }

    pub(super) fn arm(&mut self, now: Instant, at: Option<CGPoint>) {
        self.trigger = Some((now, at));
    }

    /// Arm a pointer-triggered popup scope while keeping already-visible popups eligible
    /// so clicking inside an open menu to reveal a submenu does not evict the parent menu.
    pub(super) fn arm_pointer(
        &mut self,
        now: Instant,
        anchor: CGPoint,
        on_screen: &[CgWindowInfo],
    ) {
        let keep: HashSet<u32> = self.visible.iter().map(|p| p.id).collect();
        self.last_sample = None;
        self.focus_gap = None;
        self.existing = on_screen
            .iter()
            .filter(|w| !keep.contains(&w.window_id))
            .map(|w| w.window_id)
            .collect();
        self.trigger = Some((now, Some(anchor)));
    }

    pub(super) fn prepare(
        &mut self,
        now: Instant,
        windows: &[CgWindowInfo],
        front: bool,
        focused: bool,
    ) -> bool {
        let Some((start, anchor)) = self.trigger else {
            return false;
        };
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
        if self
            .focus_gap
            .is_some_and(|t| now.saturating_duration_since(t) > Duration::from_millis(300))
        {
            self.clear();
            return false;
        }
        if !focused {
            return false;
        }
        self.focus_gap = None;
        if anchor.is_none() {
            // The input service hides and reuses panel IDs between compositions.
            self.existing.retain(|id| {
                windows.iter().any(|w| {
                    w.window_id == *id
                        && w.on_screen
                        && w.alpha > 0.
                        && w.bounds.w >= 16.
                        && w.bounds.h >= 12.
                })
            });
        }
        true
    }

    pub(super) fn accepts(
        &self,
        now: Instant,
        target: &CgWindowInfo,
        w: &CgWindowInfo,
        system_ime: bool,
    ) -> bool {
        let Some((start, anchor)) = self.trigger else {
            return false;
        };
        if now.saturating_duration_since(start) > Duration::from_secs(30)
            || self.existing.contains(&w.window_id)
            || !w.on_screen
            || w.alpha <= 0.
            || w.window_id == target.window_id
            || w.bounds.intersection_area(target.bounds) <= 0.
            || w.bounds.w < 16.
            || w.bounds.h < 12.
        {
            return false;
        }
        if let Some(pt) = anchor {
            let b = w.bounds;
            let near_pt = pt.x >= b.x - 32.
                && pt.x <= b.x + b.w + 32.
                && pt.y >= b.y - 32.
                && pt.y <= b.y + b.h + 32.;
            let near_visible = self.visible.iter().any(|p| {
                let pb = p.bounds;
                b.x <= pb.x + pb.w + 32.
                    && b.x + b.w >= pb.x - 32.
                    && b.y <= pb.y + pb.h + 32.
                    && b.y + b.h >= pb.y - 32.
            });
            w.pid == target.pid
                && (w.layer > 0 || w.name.trim().is_empty())
                && b.w <= 680.
                && b.h <= 1000.
                && (near_pt || near_visible)
        } else {
            // AppKit may host the candidate strip in the focused application's own PID.
            let inline = w.pid == target.pid
                && w.layer == 20
                && w.name.trim().is_empty()
                && w.bounds.h <= 96.
                && w.bounds.w >= w.bounds.h * 2.;
            (inline || system_ime) && w.bounds.w <= 1100. && w.bounds.h <= 480.
        }
    }
}

pub(super) fn system_ime(pid: u32) -> bool {
    let mut path = [0u8; 4096];
    let n = unsafe { libc::proc_pidpath(pid as i32, path.as_mut_ptr().cast(), path.len() as u32) };
    if n <= 0 {
        return false;
    }
    let executable = std::ffi::CStr::from_bytes_until_nul(&path)
        .ok()
        .and_then(|s| s.to_str().ok());
    matches!(
        executable,
        Some(
            "/System/Library/Input Methods/SCIM.app/Contents/PlugIns/SCIM_Extension.appex/Contents/MacOS/SCIM_Extension"
                | "/System/Library/Input Methods/SCIM.app/Contents/MacOS/SCIM"
                | "/System/Library/CoreServices/TextInputMenuAgent.app/Contents/MacOS/TextInputMenuAgent"
                | "/System/Library/CoreServices/TextInputSwitcher.app/Contents/MacOS/TextInputSwitcher"
                | "/System/Library/PrivateFrameworks/TextInputUIMacHelper.framework/Versions/A/XPCServices/CursorUIViewService.xpc/Contents/MacOS/CursorUIViewService"
        )
    )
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
    fn revoked_menu_does_not_forward_a_late_click_to_the_chat() {
        let now = Instant::now();
        let mut frame = Presented::default();
        let rect = LogicalRect {
            x: 20.,
            y: 40.,
            w: 80.,
            h: 110.,
        };
        let menu = Popup {
            id: 16,
            pid: 101,
            bounds: rect,
        };
        let pt = CGPoint::new(48., 80.);
        frame.publish(now, &[menu]);
        frame.publish(now, &[]);
        frame.publish(now + Duration::from_millis(50), &[]);
        assert!(frame.revoked_at(pt, now + Duration::from_millis(90)));
        assert!(!frame.revoked_at(pt, now + Duration::from_secs(1)));
        assert!(!frame.revoked_at(CGPoint::new(0., 0.), now));
    }

    #[test]
    fn same_pid_overlapping_popups_hit_frontmost_and_fallback_after_close() {
        let now = Instant::now();
        let pid = 48482;
        let parent_rect = LogicalRect {
            x: 100.,
            y: 100.,
            w: 180.,
            h: 240.,
        };
        let submenu_rect = LogicalRect {
            x: 200.,
            y: 140.,
            w: 180.,
            h: 200.,
        };
        let parent_menu = Popup {
            id: 20,
            pid,
            bounds: parent_rect,
        };
        let submenu = Popup {
            id: 21,
            pid,
            bounds: submenu_rect,
        };
        let parent_win = win(20, pid, 101, "WeChat", "", (100., 100., 180., 240.));
        let submenu_win = win(21, pid, 101, "WeChat", "", (200., 140., 180., 200.));
        let overlap_pt = CGPoint::new(220., 180.);
        let parent_only_pt = CGPoint::new(140., 180.);
        let main_only_pt = CGPoint::new(500., 500.);

        // Front-to-back order: submenu first, parent menu second.
        let mut frame = Presented::default();
        frame.publish(now, &[submenu, parent_menu]);

        // Both open: overlap hits frontmost submenu; parent-only hits parent menu; outside falls back to main.
        assert_eq!(
            frame.classify_point(
                overlap_pt,
                now,
                &[submenu, parent_menu],
                pid,
                Some(pid),
                &[submenu_win.clone(), parent_win.clone()],
            ),
            PopupHitDecision::HitPopup(submenu)
        );
        assert_eq!(
            frame.classify_point(
                parent_only_pt,
                now,
                &[submenu, parent_menu],
                pid,
                Some(pid),
                &[submenu_win, parent_win.clone()],
            ),
            PopupHitDecision::HitPopup(parent_menu)
        );
        assert_eq!(
            frame.classify_point(
                main_only_pt,
                now,
                &[submenu, parent_menu],
                pid,
                Some(pid),
                std::slice::from_ref(&parent_win),
            ),
            PopupHitDecision::FallbackToMain
        );

        // Submenu closed before next video frame arrives: stale overlap click is blocked,
        // while clicks on the still-open parent menu or main window proceed cleanly.
        assert_eq!(
            frame.classify_point(
                overlap_pt,
                now,
                &[parent_menu],
                pid,
                Some(pid),
                std::slice::from_ref(&parent_win),
            ),
            PopupHitDecision::BlockStale
        );
        assert_eq!(
            frame.classify_point(
                parent_only_pt,
                now,
                &[parent_menu],
                pid,
                Some(pid),
                std::slice::from_ref(&parent_win),
            ),
            PopupHitDecision::HitPopup(parent_menu)
        );

        // New frame publishes both closed: revoked blocks late clicks for 500ms, then falls back cleanly to main.
        frame.publish(now + Duration::from_millis(10), &[]);
        assert_eq!(
            frame.classify_point(
                overlap_pt,
                now + Duration::from_millis(100),
                &[],
                pid,
                Some(pid),
                &[],
            ),
            PopupHitDecision::BlockStale
        );
        assert_eq!(
            frame.classify_point(
                parent_only_pt,
                now + Duration::from_millis(600),
                &[],
                pid,
                Some(pid),
                &[],
            ),
            PopupHitDecision::FallbackToMain
        );
        assert_eq!(
            frame.classify_point(
                overlap_pt,
                now + Duration::from_millis(600),
                &[],
                pid,
                Some(pid),
                &[],
            ),
            PopupHitDecision::FallbackToMain
        );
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
    fn wechat_inline_candidate_is_distinct_from_sibling_documents() {
        let now = Instant::now();
        let mut scope = PopupScope::default();
        let parent = win(33268, 48482, 0, "WeChat", "", (231., 97., 1433., 859.));
        let panel = win(36617, 48482, 20, "WeChat", "", (728., 752., 397., 28.));
        assert!(!scope.accepts(now, &parent, &panel, false));
        scope.arm(now, None);
        assert!(scope.accepts(now, &parent, &panel, false));
        for other in [
            CgWindowInfo {
                layer: 0,
                ..panel.clone()
            },
            CgWindowInfo {
                name: "Other".into(),
                ..panel.clone()
            },
            CgWindowInfo {
                pid: 17,
                ..panel.clone()
            },
            CgWindowInfo {
                bounds: parent.bounds,
                ..panel.clone()
            },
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
        assert!(!scope.accepts(
            now,
            &base,
            &CgWindowInfo {
                pid: 9000,
                ..menu.clone()
            },
            false
        ));
        assert!(!scope.accepts(
            now,
            &base,
            &CgWindowInfo {
                layer: 0,
                name: "Document".into(),
                ..menu.clone()
            },
            false
        ));
        scope.arm(now, None);
        assert!(!scope.accepts(now, &base, &candidate, false));
        assert!(scope.accepts(now, &base, &candidate, true));
        assert!(!scope.accepts(now + Duration::from_secs(60), &base, &candidate, true));
        scope.clear();
        assert!(!scope.accepts(now, &base, &candidate, true));
    }

    #[test]
    fn surface_switch_gates_input_until_new_window_frame_is_presented() {
        let now = Instant::now();
        let qq_bounds = LogicalRect {
            x: 234.,
            y: 565.,
            w: 1572.,
            h: 859.,
        };
        let viewer_bounds = LogicalRect {
            x: 650.,
            y: 115.,
            w: 620.,
            h: 823.,
        };
        let menu = Popup {
            id: 90,
            pid: 83791,
            bounds: LogicalRect {
                x: 300.,
                y: 600.,
                w: 160.,
                h: 200.,
            },
        };
        let mut frame = Presented::default();
        frame.publish_surface(now, 37875, Some(qq_bounds), &[menu]);
        assert!(frame.matches_surface(37875, qq_bounds, false));
        // Before WindowCapture publishes a frame for viewer 48777, clicks must NOT map onto 48777.
        assert!(!frame.matches_surface(48777, viewer_bounds, false));

        // Once 48777 publishes its first frame, stale parent menu revocations are cleared and 48777 is live.
        frame.publish_surface(now + Duration::from_millis(30), 48777, Some(viewer_bounds), &[]);
        assert!(frame.matches_surface(48777, viewer_bounds, false));
        assert!(!frame.matches_surface(37875, qq_bounds, false));
        assert!(!frame.revoked_at(CGPoint::new(320., 620.), now + Duration::from_millis(40)));
    }

    #[test]
    fn arm_pointer_preserves_open_menu_and_accepts_cascading_submenu() {
        let now = Instant::now();
        let pid = 48482;
        let chat = win(10, pid, 0, "WeChat", "微信", (100., 100., 900., 700.));
        let pre_existing_panel = win(11, pid, 8, "WeChat", "", (120., 120., 160., 80.));
        let menu = win(20, pid, 101, "WeChat", "", (200., 220., 180., 240.));
        // Submenu opens to the right of `menu`, > 32pt away from the initial click anchor.
        let submenu = win(21, pid, 101, "WeChat", "", (378., 280., 180., 160.));

        let mut scope = PopupScope::default();
        scope.arm_pointer(
            now,
            CGPoint::new(205., 225.),
            &[pre_existing_panel.clone(), chat.clone()],
        );
        assert!(!scope.accepts(now, &chat, &pre_existing_panel, false));
        assert!(scope.accepts(now, &chat, &menu, false));
        scope.visible.push(Popup {
            id: menu.window_id,
            pid,
            bounds: menu.bounds,
        });

        // Hover-spawned cascading submenu adjacent to `menu` is accepted even when far from initial click.
        assert!(scope.accepts(now + Duration::from_millis(120), &chat, &submenu, false));

        // Left-clicking an item inside `menu` re-arms pointer without banishing `menu` into `existing`.
        scope.arm_pointer(
            now + Duration::from_millis(200),
            CGPoint::new(260., 300.),
            &[menu.clone(), pre_existing_panel, chat.clone()],
        );
        assert!(scope.accepts(now + Duration::from_millis(220), &chat, &menu, false));
        assert!(scope.accepts(now + Duration::from_millis(220), &chat, &submenu, false));
    }
}
