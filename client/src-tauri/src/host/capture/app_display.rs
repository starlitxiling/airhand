use super::*;
use crate::host::vdisplay::macos::VirtualScreen;
use airhand_proto::tools::VirtualDisplayReq;

// A window must have only one owner responsible for restoring its position.
static BUSY: AtomicBool = AtomicBool::new(false);

pub(in crate::host) struct Reservation;

impl Drop for Reservation {
    fn drop(&mut self) {
        BUSY.store(false, Ordering::Release);
    }
}

pub(in crate::host) struct AppDisplay {
    window: Window,
    original: LogicalRect,
    moved_children: Vec<(Window, LogicalRect)>,
    screen: VirtualScreen,
    _reservation: Reservation,
}

fn move_window(window: Window, position: LogicalRect, hint: Option<&CgWindowInfo>) -> Result<()> {
    ax_set_window_position(window, CGPoint::new(position.x, position.y), hint)
}

fn wait_for_window_on_display(
    polls: usize,
    interval: Duration,
    mut cancelled: impl FnMut() -> bool,
    mut on_display: impl FnMut() -> bool,
) -> Result<()> {
    for _ in 0..polls {
        ensure!(!cancelled(), "application mount cancelled");
        std::thread::sleep(interval);
        ensure!(!cancelled(), "application mount cancelled");
        if on_display() {
            return Ok(());
        }
    }
    bail!("selected window did not move to the dedicated display")
}

/// Compute target coordinates inside `virtual_screen` for a newly spawned child or popover window
/// that opened on a physical monitor instead of `virtual_screen`:
/// * Standard child windows (`>= 160×100`, e.g. `图片查看器` / `预览` / settings) center cleanly on
///   `virtual_screen` (clamping top-left if larger than `virtual_screen`);
/// * Floating popovers / sticker panels (`layer > 0` or small `layer == 0` popups) clamp inside
///   `virtual_screen` (preferring alignment near `root_on_virtual` when available).
fn compute_virtual_display_placement(
    win_bounds: LogicalRect,
    layer: i64,
    virtual_screen: LogicalRect,
    root_on_virtual: Option<LogicalRect>,
) -> Option<LogicalRect> {
    if layer == 0
        && win_bounds.w >= MIN_SIBLING_WINDOW_WIDTH
        && win_bounds.h >= MIN_SIBLING_WINDOW_HEIGHT
    {
        return win_bounds.centered_on_or_clamped(virtual_screen);
    }
    if let Some(root_rect) = root_on_virtual {
        let candidate = LogicalRect {
            x: root_rect.x + ((root_rect.w - win_bounds.w) * 0.5).floor(),
            y: root_rect.y + ((root_rect.h - win_bounds.h) * 0.5).floor(),
            w: win_bounds.w,
            h: win_bounds.h,
        };
        if let Some(pt) = candidate.fit_to_display(virtual_screen, 0.0) {
            return Some(LogicalRect {
                x: pt.x,
                y: pt.y,
                ..candidate
            });
        }
        return Some(candidate);
    }
    win_bounds.centered_on_or_clamped(virtual_screen)
}

impl AppDisplay {
    pub(in crate::host) fn reserve() -> Option<Reservation> {
        BUSY.compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .ok()
            .map(|_| Reservation)
    }

    pub(in crate::host) fn display_id(&self) -> u32 {
        self.screen._display_id
    }

    pub(in crate::host) fn mount(
        reservation: Reservation,
        session: u64,
        window: Window,
        lifetime: &airhand_link::host::session::SessionLifetime,
        cancel: &AtomicBool,
    ) -> Result<Self> {
        let is_cancelled = || cancel.load(Ordering::Acquire) || lifetime.ended();
        ensure!(!is_cancelled(), "application mount cancelled");
        let info = cg_window_info(window.window_id).context("selected window disappeared")?;
        ensure!(
            info.pid == window.pid && info.on_screen && info.layer == 0 && desktop::user_desktop(),
            "selected window is unavailable"
        );
        let original = info.bounds;
        let req = VirtualDisplayReq {
            enabled: true,
            width: ((original.w.ceil() as u32).saturating_add(81) & !1).max(1920),
            height: ((original.h.ceil() as u32).saturating_add(141) & !1).max(1200),
            hi_dpi: true,
            refresh_hz: 60,
            keep_warm: None,
            placement: None,
        };
        ensure!(!is_cancelled(), "application mount cancelled");
        let (screen, index) =
            VirtualScreen::create_screen(session, &req, true).map_err(anyhow::Error::msg)?;
        ensure!(index.is_some(), "dedicated display did not become active");
        // Wrap screen and reservation immediately so any subsequent error or cancellation
        // runs Drop to restore the window position, destroy the virtual display, and release BUSY.
        let display = Self {
            window,
            original,
            moved_children: Vec::new(),
            screen,
            _reservation: reservation,
        };
        ensure!(!is_cancelled(), "application mount cancelled");
        let bounds = display
            .bounds()
            .context("dedicated display is unavailable")?;
        let placed = original
            .centered_on_or_clamped(bounds)
            .context("window does not fit the dedicated display")?;
        ensure!(
            !is_cancelled() && desktop::user_desktop(),
            "session ended, cancelled, or locked during mount"
        );
        move_window(window, placed, Some(&info))?;
        wait_for_window_on_display(
            20,
            Duration::from_millis(40),
            is_cancelled,
            || display.contains_window(),
        )?;
        Ok(display)
    }

    fn bounds(&self) -> Option<LogicalRect> {
        let d = macos::displays()
            .into_iter()
            .find(|d| d.id == self.screen._display_id)?;
        Some(LogicalRect {
            x: d.x,
            y: d.y,
            w: d.points_w,
            h: d.points_h,
        })
    }

    pub(in crate::host) fn contains_window(&self) -> bool {
        let screens = macos::displays();
        let displays = display_rects_from(&screens);
        let Some(vdisp) = displays
            .iter()
            .copied()
            .find(|d| d.id == self.screen._display_id)
        else {
            return false;
        };
        cg_window_info(self.window.window_id).is_some_and(|w| {
            w.pid == self.window.pid
                && (!w.on_screen
                    || (w.bounds.intersection_area(vdisp.bounds) >= 4.0
                        && best_display_for_rect(w.bounds, &displays)
                            .is_some_and(|best| best.id == vdisp.id)))
        })
    }

    /// Relocate ALL newly opened same-app / same-bundle child windows and popovers (such as QQ
    /// `图片查看器`, WeChat `预览`, or Electron sticker/dialog windows that spawned on the physical
    /// screen) onto the dedicated virtual display so they composite together with `root`!
    pub(in crate::host) fn sync_group_windows(&mut self, target: &Target) {
        self.moved_children.retain(|(w, _)| {
            cg_window_info(w.window_id).is_some_and(|info| info.pid == w.pid)
        });
        let Some(screen) = self.bounds() else {
            return;
        };
        let candidates = target.off_display_relocatable_windows(screen);
        if candidates.is_empty() {
            return;
        }
        let root_on_virtual = cg_window_info(self.window.window_id)
            .filter(|w| w.pid == self.window.pid && w.bounds.intersection_area(screen) >= 4.0)
            .map(|w| w.bounds);
        let mut moved_any = false;
        for info in candidates {
            let win = Window {
                window_id: info.window_id,
                pid: info.pid,
            };
            if win == self.window {
                continue;
            }
            let Some(placed) = compute_virtual_display_placement(
                info.bounds,
                info.layer,
                screen,
                root_on_virtual,
            ) else {
                continue;
            };
            if info.layer == 0 && !self.moved_children.iter().any(|(w, _)| *w == win) {
                self.moved_children.push((win, info.bounds));
            }
            match move_window(win, placed, Some(&info)) {
                Ok(()) => {
                    moved_any = true;
                }
                Err(error) => {
                    tracing::debug!(
                        wid = win.window_id,
                        layer = info.layer,
                        %error,
                        "could not move app window to dedicated display"
                    );
                }
            }
        }
        if moved_any {
            target.invalidate_cache();
        }
    }
}

impl Drop for AppDisplay {
    fn drop(&mut self) {
        // Leave a window moved to a physical screen by its owner alone.
        if let Some(screen) = self.bounds() {
            for &(child, original) in &self.moved_children {
                if cg_window_info(child.window_id).is_some_and(|w| {
                    w.pid == child.pid && screen.intersection_area(w.bounds) > 0.
                }) && let Err(error) = move_window(child, original, None)
                {
                    tracing::debug!(wid = child.window_id, %error, "could not restore child window position");
                }
            }
            if cg_window_info(self.window.window_id).is_some_and(|w| {
                w.pid == self.window.pid && screen.intersection_area(w.bounds) > 0.
            }) && let Err(error) = move_window(self.window, self.original, None)
            {
                tracing::warn!(%error, "could not restore application window position");
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_one_owner_can_reserve_and_release_the_application_display() {
        let first = AppDisplay::reserve().unwrap();
        assert!(AppDisplay::reserve().is_none());
        drop(first);
        let second = AppDisplay::reserve().unwrap();
        assert!(AppDisplay::reserve().is_none());
        drop(second);
    }

    #[test]
    fn virtual_display_placement_relocates_standard_children_and_popovers() {
        let vscreen = LogicalRect {
            x: -1600.,
            y: 0.,
            w: 1600.,
            h: 1000.,
        };
        let root_on_vscreen = LogicalRect {
            x: -1516.,
            y: 70.,
            w: 1433.,
            h: 859.,
        };
        // Child viewer spawned on physical main screen (423, 187, 1074, 680) centers onto virtual display.
        let viewer = LogicalRect {
            x: 423.,
            y: 187.,
            w: 1074.,
            h: 680.,
        };
        let placed_viewer =
            compute_virtual_display_placement(viewer, 0, vscreen, Some(root_on_vscreen)).unwrap();
        assert!(placed_viewer.local_crop(vscreen).is_some());
        assert_eq!((placed_viewer.w, placed_viewer.h), (1074., 680.));

        // Popover spawned on physical main screen relocates inside virtual display over root.
        let popover = LogicalRect {
            x: 300.,
            y: 250.,
            w: 420.,
            h: 360.,
        };
        let placed_popover =
            compute_virtual_display_placement(popover, 8, vscreen, Some(root_on_vscreen)).unwrap();
        assert!(placed_popover.local_crop(vscreen).is_some());
    }

    #[test]
    fn mount_poll_exits_promptly_on_cancel_and_on_arrival() {
        let checks = std::cell::Cell::new(0usize);
        let err = wait_for_window_on_display(
            20,
            Duration::from_millis(1),
            || {
                let n = checks.get();
                checks.set(n + 1);
                n >= 2
            },
            || false,
        );
        assert!(err.is_err());
        assert_eq!(checks.get(), 3);

        let mut probed = false;
        let err = wait_for_window_on_display(
            20,
            Duration::from_secs(1),
            || true,
            || {
                probed = true;
                true
            },
        );
        assert!(err.is_err());
        assert!(!probed);

        let mut polls = 0usize;
        let ok = wait_for_window_on_display(
            20,
            Duration::from_millis(1),
            || false,
            || {
                polls += 1;
                polls == 2
            },
        );
        assert!(ok.is_ok());
        assert_eq!(polls, 2);
    }
}
