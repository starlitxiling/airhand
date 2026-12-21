use super::*;
use crate::host::vdisplay::macos::VirtualScreen;
use airhand_proto::tools::VirtualDisplayReq;

#[link(name = "ApplicationServices", kind = "framework")]
unsafe extern "C" {
    fn AXValueCreate(kind: u32, value: *const c_void) -> *const c_void;
}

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
    screen: VirtualScreen,
    _reservation: Reservation,
}

fn move_window(window: Window, position: LogicalRect) -> Result<()> {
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
        ax_find_window_in_array(&windows, window, None).context("window identity changed")?;
    let point = CGPoint::new(position.x, position.y);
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

impl AppDisplay {
    pub(in crate::host) fn reserve() -> Option<Reservation> {
        BUSY.compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .ok()
            .map(|_| Reservation)
    }

    pub(in crate::host) fn mount(
        reservation: Reservation,
        session: u64,
        window: Window,
        lifetime: &airhand_link::host::session::SessionLifetime,
    ) -> Result<Self> {
        ensure!(!lifetime.ended(), "application session ended");
        let info = cg_window_info(window.window_id).context("selected window disappeared")?;
        ensure!(
            info.pid == window.pid && info.on_screen && info.layer == 0 && desktop::user_desktop(),
            "selected window is unavailable"
        );
        let original = info.bounds;
        let req = VirtualDisplayReq {
            enabled: true,
            width: ((original.w.ceil() as u32).saturating_add(81) & !1).max(800),
            height: ((original.h.ceil() as u32).saturating_add(141) & !1).max(600),
            hi_dpi: true,
            refresh_hz: 60,
            keep_warm: None,
            placement: None,
        };
        let (screen, index) =
            VirtualScreen::create_screen(session, &req, true).map_err(anyhow::Error::msg)?;
        ensure!(index.is_some(), "dedicated display did not become active");
        let display = Self {
            window,
            original,
            screen,
            _reservation: reservation,
        };
        let bounds = display
            .bounds()
            .context("dedicated display is unavailable")?;
        let placed = original
            .centered_on(bounds)
            .context("window does not fit the dedicated display")?;
        ensure!(
            !lifetime.ended() && desktop::user_desktop(),
            "session ended or locked during mount"
        );
        move_window(window, placed)?;
        for _ in 0..20 {
            ensure!(!lifetime.ended(), "application session ended");
            std::thread::sleep(Duration::from_millis(40));
            if display.contains_window() {
                return Ok(display);
            }
        }
        bail!("selected window did not move to the dedicated display")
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
        let Some(screen) = self.bounds() else {
            return false;
        };
        cg_window_info(self.window.window_id)
            .is_some_and(|w| w.pid == self.window.pid && w.bounds.local_crop(screen).is_some())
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
}

impl Drop for AppDisplay {
    fn drop(&mut self) {
        // Leave a window moved to a physical screen by its owner alone.
        if let Some(screen) = self.bounds()
            && cg_window_info(self.window.window_id).is_some_and(|w| {
                w.pid == self.window.pid && screen.intersection_area(w.bounds) > 0.
            })
            && let Err(error) = move_window(self.window, self.original)
        {
            tracing::warn!(%error, "could not restore application window position");
        }
    }
}
