//! 枚举并切换顶层应用窗口（用于把最小化或被遮挡的微信等窗口切到前台）。

use airhand_proto::session::WindowEntry;

use super::desktop_state;

#[cfg(any(windows, target_os = "macos"))]
const MAX_WINDOWS: usize = 128;
#[cfg(any(windows, target_os = "macos"))]
const MAX_TITLE_CHARS: usize = 200;

pub fn list() -> (Vec<WindowEntry>, Option<String>) {
    let status = desktop_state::query(0, 0, u64::MAX);
    if status.locked {
        return (Vec::new(), Some("desktop is locked".into()));
    }
    #[cfg(windows)]
    {
        crate::host::dpi_aware(|| with_input_desktop(list_windows_win32))
    }
    #[cfg(target_os = "macos")]
    {
        list_windows_macos()
    }
    #[cfg(not(any(windows, target_os = "macos")))]
    {
        (Vec::new(), Some("window listing unsupported on this platform".into()))
    }
}

pub fn focus(hwnd: u64) -> (bool, Option<String>) {
    let status = desktop_state::query(0, 0, u64::MAX);
    if status.locked {
        return (false, Some("desktop is locked".into()));
    }
    #[cfg(windows)]
    {
        crate::host::dpi_aware(|| with_input_desktop(|| focus_window_win32(hwnd)))
    }
    #[cfg(target_os = "macos")]
    {
        focus_window_macos(hwnd)
    }
    #[cfg(not(any(windows, target_os = "macos")))]
    {
        let _ = hwnd;
        (false, Some("window focus unsupported on this platform".into()))
    }
}

#[cfg(windows)]
fn with_input_desktop<R>(f: impl FnOnce() -> R) -> R {
    use windows::Win32::Foundation::GENERIC_ALL;
    use windows::Win32::System::StationsAndDesktops::{
        CloseDesktop, DESKTOP_ACCESS_FLAGS, DESKTOP_CONTROL_FLAGS, GetThreadDesktop, HDESK,
        OpenInputDesktop, SetThreadDesktop,
    };
    use windows::Win32::System::Threading::GetCurrentThreadId;

    struct Guard {
        orig: Option<HDESK>,
        opened: Option<HDESK>,
    }
    impl Drop for Guard {
        fn drop(&mut self) {
            unsafe {
                if let Some(orig) = self.orig {
                    let _ = SetThreadDesktop(orig);
                }
                if let Some(opened) = self.opened {
                    let _ = CloseDesktop(opened);
                }
            }
        }
    }

    let _guard = unsafe {
        let orig = GetThreadDesktop(GetCurrentThreadId()).ok();
        match OpenInputDesktop(
            DESKTOP_CONTROL_FLAGS(0),
            false,
            DESKTOP_ACCESS_FLAGS(GENERIC_ALL.0),
        ) {
            Ok(desk) => {
                if SetThreadDesktop(desk).is_ok() {
                    Guard {
                        orig,
                        opened: Some(desk),
                    }
                } else {
                    let _ = CloseDesktop(desk);
                    Guard {
                        orig: None,
                        opened: None,
                    }
                }
            }
            Err(_) => Guard {
                orig: None,
                opened: None,
            },
        }
    };
    f()
}

#[cfg(windows)]
fn list_windows_win32() -> (Vec<WindowEntry>, Option<String>) {
    use windows::Win32::Foundation::{HWND, LPARAM, RECT};
    use windows::Win32::System::Threading::GetCurrentProcessId;
    use windows::Win32::UI::WindowsAndMessaging::{
        EnumWindows, GWL_EXSTYLE, GW_OWNER, GetClassNameW, GetForegroundWindow, GetWindow,
        GetWindowLongW, GetWindowRect, GetWindowTextW, GetWindowThreadProcessId, IsIconic,
        IsWindowVisible, WS_EX_TOOLWINDOW,
    };
    use windows::core::BOOL;

    struct State {
        self_pid: u32,
        fg: HWND,
        items: Vec<WindowEntry>,
    }

    unsafe extern "system" fn visit(hwnd: HWND, lparam: LPARAM) -> BOOL {
        let st = unsafe { &mut *(lparam.0 as *mut State) };
        if st.items.len() >= MAX_WINDOWS {
            return BOOL(0);
        }
        let mut pid = 0u32;
        unsafe {
            GetWindowThreadProcessId(hwnd, Some(&mut pid));
        }
        if pid == 0 || pid == st.self_pid {
            return BOOL(1);
        }
        let mut class_buf = [0u16; 128];
        let class_len = unsafe { GetClassNameW(hwnd, &mut class_buf) } as usize;
        let class_name = String::from_utf16_lossy(&class_buf[..class_len.min(class_buf.len())]);
        if matches!(
            class_name.as_str(),
            "AirhandPrivacyCurtain"
                | "AirhandPrivacyController"
                | "AirhandMcpAnnotationOverlay"
                | "Progman"
                | "WorkerW"
                | "Shell_TrayWnd"
        ) {
            return BOOL(1);
        }

        let mut title_buf = [0u16; 256];
        let title_len = unsafe { GetWindowTextW(hwnd, &mut title_buf) } as usize;
        if title_len == 0 {
            return BOOL(1);
        }
        let title: String = String::from_utf16_lossy(&title_buf[..title_len.min(title_buf.len())])
            .trim()
            .chars()
            .take(MAX_TITLE_CHARS)
            .collect();
        if title.is_empty() {
            return BOOL(1);
        }

        let visible = unsafe { IsWindowVisible(hwnd).as_bool() };
        let ex_style = unsafe { GetWindowLongW(hwnd, GWL_EXSTYLE) } as u32;
        if (ex_style & WS_EX_TOOLWINDOW.0) != 0 {
            return BOOL(1);
        }
        let has_owner = unsafe { GetWindow(hwnd, GW_OWNER) }
            .ok()
            .is_some_and(|w| !w.is_invalid() && !w.0.is_null());
        if has_owner {
            return BOOL(1);
        }

        let mut rect = RECT::default();
        let _ = unsafe { GetWindowRect(hwnd, &mut rect) };
        let width = rect.right - rect.left;
        let height = rect.bottom - rect.top;

        // Hidden windows are only listed if they look like a main tray-minimized chat window
        let is_wechat_tray = !visible
            && (class_name == "WeChatMainWndForPC"
                || ((title == "微信" || title.eq_ignore_ascii_case("WeChat"))
                    && width >= 300
                    && height >= 300));
        if !visible && !is_wechat_tray {
            return BOOL(1);
        }

        let minimized = unsafe { IsIconic(hwnd).as_bool() };
        st.items.push(WindowEntry {
            hwnd: hwnd.0 as usize as u64,
            pid,
            process_name: String::new(),
            class_name,
            title,
            visible,
            minimized,
            focused: hwnd == st.fg,
            x: rect.left,
            y: rect.top,
            width,
            height,
        });
        BOOL(1)
    }

    let mut state = State {
        self_pid: unsafe { GetCurrentProcessId() },
        fg: unsafe { GetForegroundWindow() },
        items: Vec::new(),
    };
    unsafe {
        let _ = EnumWindows(
            Some(visit),
            LPARAM((&mut state as *mut State) as isize),
        );
    }
    (state.items, None)
}

#[cfg(windows)]
fn focus_window_win32(raw_hwnd: u64) -> (bool, Option<String>) {
    use std::time::Duration;
    use windows::Win32::Foundation::{HWND, LPARAM, WPARAM};
    use windows::Win32::UI::WindowsAndMessaging::{
        GetClassNameW, GetForegroundWindow, IsIconic, IsWindow, IsWindowVisible, PostMessageW,
        SC_RESTORE, SW_RESTORE, SetForegroundWindow, ShowWindowAsync, SwitchToThisWindow,
        WM_SYSCOMMAND,
    };

    let hwnd = HWND(raw_hwnd as usize as *mut core::ffi::c_void);
    unsafe {
        if !IsWindow(Some(hwnd)).as_bool() {
            return (false, Some("window handle no longer exists".into()));
        }
        let mut class_buf = [0u16; 128];
        let class_len = GetClassNameW(hwnd, &mut class_buf) as usize;
        let class_name = String::from_utf16_lossy(&class_buf[..class_len.min(class_buf.len())]);

        let visible = IsWindowVisible(hwnd).as_bool();
        if visible && !IsIconic(hwnd).as_bool() && GetForegroundWindow() == hwnd {
            // Already visible and focused: avoid unnecessary SYSTEM -> UI window messages
            return (true, None);
        }
        if !visible {
            // Avoid raw SW_SHOW on Qt6 Weixin.exe (leaves unpainted black surface); request SC_RESTORE
            let _ = PostMessageW(
                Some(hwnd),
                WM_SYSCOMMAND,
                WPARAM(SC_RESTORE as usize),
                LPARAM(0),
            );
            if class_name == "WeChatMainWndForPC" {
                let _ = ShowWindowAsync(hwnd, SW_RESTORE);
            }
            std::thread::sleep(Duration::from_millis(120));
            if !IsWindowVisible(hwnd).as_bool() {
                return (false, Some("tray_hidden_use_hotkey".into()));
            }
        } else if IsIconic(hwnd).as_bool() {
            let _ = ShowWindowAsync(hwnd, SW_RESTORE);
            std::thread::sleep(Duration::from_millis(60));
        }

        let _ = SetForegroundWindow(hwnd);
        std::thread::sleep(Duration::from_millis(30));
        if GetForegroundWindow() != hwnd {
            SwitchToThisWindow(hwnd, true);
            std::thread::sleep(Duration::from_millis(30));
        }
        let ok = GetForegroundWindow() == hwnd || IsWindowVisible(hwnd).as_bool();
        (ok, (!ok).then(|| "foreground activation blocked by OS".into()))
    }
}

#[cfg(target_os = "macos")]
fn list_windows_macos() -> (Vec<WindowEntry>, Option<String>) {
    use std::ffi::c_void;
    use objc2_core_foundation::{CFArray, CFDictionary, CFNumber, CFRetained, CFString};

    #[link(name = "CoreGraphics", kind = "framework")]
    unsafe extern "C" {
        fn CGWindowListCopyWindowInfo(option: u32, relative_to_window: u32) -> *const CFArray;
    }

    const OPTION_ON_SCREEN_ONLY: u32 = 1 << 0;
    const OPTION_EXCLUDE_DESKTOP: u32 = 1 << 4;

    let mut out = Vec::new();
    let self_pid = std::process::id() as i64;

    unsafe {
        let raw = CGWindowListCopyWindowInfo(OPTION_ON_SCREEN_ONLY | OPTION_EXCLUDE_DESKTOP, 0);
        if raw.is_null() {
            return (out, None);
        }
        let list: CFRetained<CFArray> = CFRetained::from_raw(std::ptr::NonNull::new_unchecked(
            raw.cast_mut(),
        ));
        let count = list.len().min(MAX_WINDOWS * 2);
        for i in 0..count {
            if out.len() >= MAX_WINDOWS {
                break;
            }
            let item_ptr = list.value_at_index(i as isize);
            if item_ptr.is_null() {
                continue;
            }
            let dict = &*(item_ptr as *const CFDictionary);
            let get_i64 = |k: &'static str| -> Option<i64> {
                let key = CFString::from_static_str(k);
                let v = dict.value(CFRetained::as_ptr(&key).as_ptr().cast::<c_void>());
                if v.is_null() {
                    return None;
                }
                let num = &*(v as *const CFNumber);
                num.as_i64()
            };
            let get_str = |k: &'static str| -> String {
                let key = CFString::from_static_str(k);
                let v = dict.value(CFRetained::as_ptr(&key).as_ptr().cast::<c_void>());
                if v.is_null() {
                    return String::new();
                }
                let s = &*(v as *const CFString);
                s.to_string()
            };

            let layer = get_i64("kCGWindowLayer").unwrap_or(0);
            if layer != 0 {
                continue;
            }
            let pid = get_i64("kCGWindowOwnerPID").unwrap_or(0);
            if pid <= 0 || pid == self_pid {
                continue;
            }
            let wid = get_i64("kCGWindowNumber").unwrap_or(0);
            let owner = get_str("kCGWindowOwnerName");
            let name = get_str("kCGWindowName");
            let title: String = if name.trim().is_empty() {
                owner.clone()
            } else {
                name
            }
            .chars()
            .take(MAX_TITLE_CHARS)
            .collect();
            if title.trim().is_empty() {
                continue;
            }

            let (mut x, mut y, mut w, mut h) = (0i32, 0i32, 0i32, 0i32);
            let bkey = CFString::from_static_str("kCGWindowBounds");
            let bval = dict.value(CFRetained::as_ptr(&bkey).as_ptr().cast::<c_void>());
            if !bval.is_null() {
                let bdict = &*(bval as *const CFDictionary);
                let coord = |ck: &'static str| -> i32 {
                    let key = CFString::from_static_str(ck);
                    let v = bdict.value(CFRetained::as_ptr(&key).as_ptr().cast::<c_void>());
                    if v.is_null() {
                        0
                    } else {
                        (&*(v as *const CFNumber)).as_f64().unwrap_or(0.0) as i32
                    }
                };
                x = coord("X");
                y = coord("Y");
                w = coord("Width");
                h = coord("Height");
            }
            if w < 40 || h < 40 {
                continue;
            }
            let focused = out.is_empty();
            out.push(WindowEntry {
                hwnd: wid.max(0) as u64,
                pid: pid as u32,
                process_name: owner,
                class_name: String::new(),
                title,
                visible: true,
                minimized: false,
                focused,
                x,
                y,
                width: w,
                height: h,
            });
        }
    }
    (out, None)
}

#[cfg(target_os = "macos")]
fn focus_window_macos(hwnd: u64) -> (bool, Option<String>) {
    use objc2::rc::Retained;
    use objc2_app_kit::{NSApplicationActivationOptions, NSRunningApplication};

    let (windows, _) = list_windows_macos();
    let pid = windows
        .iter()
        .find(|w| w.hwnd == hwnd)
        .map(|w| w.pid as i32)
        .unwrap_or(hwnd as i32);
    if pid <= 0 {
        return (false, Some("invalid target window or pid".into()));
    }
    objc2::rc::autoreleasepool(|_| unsafe {
        let app: Option<Retained<NSRunningApplication>> = objc2::msg_send![
            objc2::class!(NSRunningApplication),
            runningApplicationWithProcessIdentifier: pid
        ];
        let Some(app) = app else {
            return (false, Some(format!("no running application for pid {pid}")));
        };
        #[allow(deprecated)]
        let ok = app.activateWithOptions(
            NSApplicationActivationOptions::ActivateAllWindows
                | NSApplicationActivationOptions::ActivateIgnoringOtherApps,
        );
        (ok, (!ok).then(|| "NSRunningApplication activation returned false".into()))
    })
}
