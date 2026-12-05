//! 查询当前交互会话的桌面显示状态（用于判断画面是否位于系统锁屏页以及 CapsLock 灯状态）。

use airhand_proto::session::SystemStatusReply;

pub fn query(req_id: u32, human_controllers: u16, remote_human_idle_ms: u64) -> SystemStatusReply {
    let local_idle_ms = super::idle::local_idle_ms();
    #[cfg(windows)]
    {
        query_windows(req_id, local_idle_ms, human_controllers, remote_human_idle_ms)
    }
    #[cfg(target_os = "macos")]
    {
        query_macos(req_id, local_idle_ms, human_controllers, remote_human_idle_ms)
    }
    #[cfg(not(any(windows, target_os = "macos")))]
    {
        SystemStatusReply {
            req_id,
            locked: false,
            uac_prompt: false,
            user_logged_in: true,
            desktop_name: "X11".into(),
            caps_lock: false,
            sas_required: false,
            tray_ready: true,
            local_idle_ms,
            human_controllers,
            remote_human_idle_ms,
        }
    }
}

#[cfg(windows)]
fn query_windows(
    req_id: u32,
    local_idle_ms: u64,
    human_controllers: u16,
    remote_human_idle_ms: u64,
) -> SystemStatusReply {
    use windows::Win32::Foundation::HANDLE;
    use windows::Win32::System::StationsAndDesktops::{
        CloseDesktop, DESKTOP_ACCESS_FLAGS, DESKTOP_CONTROL_FLAGS, DESKTOP_READOBJECTS,
        GetUserObjectInformationW, OpenInputDesktop, UOI_NAME,
    };
    use windows::Win32::UI::Input::KeyboardAndMouse::{GetKeyState, VK_CAPITAL};

    let desktop_name = unsafe {
        match OpenInputDesktop(
            DESKTOP_CONTROL_FLAGS(0),
            false,
            DESKTOP_ACCESS_FLAGS(DESKTOP_READOBJECTS.0),
        ) {
            Ok(desk) => {
                let mut buf = [0u16; 128];
                let mut needed = 0u32;
                let ok = GetUserObjectInformationW(
                    HANDLE(desk.0),
                    UOI_NAME,
                    Some(buf.as_mut_ptr().cast()),
                    (buf.len() * 2) as u32,
                    Some(&mut needed),
                )
                .is_ok();
                let _ = CloseDesktop(desk);
                if ok {
                    let len = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
                    String::from_utf16_lossy(&buf[..len])
                } else {
                    String::new()
                }
            }
            Err(_) => String::new(),
        }
    };

    let tray_ready = if crate::winsvc::is_agent() {
        crate::winsvc::clip::has_tray()
    } else {
        true
    };
    let on_default = desktop_name.eq_ignore_ascii_case("Default");
    let locked = !on_default;
    let user_logged_in = on_default || tray_ready;
    let caps_lock = unsafe { (GetKeyState(i32::from(VK_CAPITAL.0)) & 1) != 0 };

    SystemStatusReply {
        req_id,
        locked,
        uac_prompt: false,
        user_logged_in,
        desktop_name,
        caps_lock,
        sas_required: false,
        tray_ready,
        local_idle_ms,
        human_controllers,
        remote_human_idle_ms,
    }
}

#[cfg(target_os = "macos")]
fn query_macos(
    req_id: u32,
    local_idle_ms: u64,
    human_controllers: u16,
    remote_human_idle_ms: u64,
) -> SystemStatusReply {
    use std::ffi::c_void;
    use objc2_core_foundation::{CFRetained, CFString};
    use objc2_core_graphics::{CGEventFlags, CGEventSource, CGEventSourceStateID};

    #[link(name = "CoreGraphics", kind = "framework")]
    unsafe extern "C" {
        fn CGSessionCopyCurrentDictionary() -> *const c_void;
    }
    #[link(name = "CoreFoundation", kind = "framework")]
    unsafe extern "C" {
        fn CFDictionaryGetValue(dict: *const c_void, key: *const c_void) -> *const c_void;
        fn CFGetTypeID(cf: *const c_void) -> usize;
        fn CFBooleanGetTypeID() -> usize;
        fn CFBooleanGetValue(boolean: *const c_void) -> u8;
        fn CFRelease(cf: *const c_void);
    }

    let (locked, user_logged_in) = unsafe {
        let dict = CGSessionCopyCurrentDictionary();
        if dict.is_null() {
            (true, false)
        } else {
            let read_bool = |k: &'static str, default: bool| -> bool {
                let key = CFString::from_static_str(k);
                let val = CFDictionaryGetValue(dict, CFRetained::as_ptr(&key).as_ptr().cast());
                if !val.is_null() && CFGetTypeID(val) == CFBooleanGetTypeID() {
                    CFBooleanGetValue(val) != 0
                } else {
                    default
                }
            };
            let is_locked = read_bool("CGSSessionScreenIsLocked", false);
            let on_console = read_bool("kCGSSessionOnConsoleKey", true);
            CFRelease(dict);
            (is_locked || !on_console, on_console)
        }
    };

    let flags = CGEventSource::flags_state(CGEventSourceStateID::HIDSystemState);
    let caps_lock = flags.contains(CGEventFlags::MaskAlphaShift);

    SystemStatusReply {
        req_id,
        locked,
        uac_prompt: false,
        user_logged_in,
        desktop_name: if locked {
            "loginwindow".into()
        } else {
            "Aqua".into()
        },
        caps_lock,
        sas_required: false,
        tray_ready: true,
        local_idle_ms,
        human_controllers,
        remote_human_idle_ms,
    }
}
