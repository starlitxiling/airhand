//! 查询当前交互会话的桌面显示状态（用于判断画面是否位于系统锁屏页以及 CapsLock 灯状态）。

use airhand_proto::session::SystemStatusReply;

/// 三态锁屏确认（供断开自动锁屏 + 隐私黑屏无缝收尾使用）：
/// * `Some(true)`：已确认系统进入锁屏界面；
/// * `Some(false)`：已确认仍停留在用户桌面；
/// * `None`：系统状态字典瞬时不可读（如 macOS 锁屏切换过渡期间 `CGSessionCopyCurrentDictionary()` 返回空），
///   调用方应继续在预算内轮询而非过早撤下隐私黑屏。
pub(crate) fn is_lock_confirmed() -> Option<bool> {
    #[cfg(target_os = "macos")]
    {
        use objc2_core_foundation::{CFRetained, CFString};
        use std::ffi::c_void;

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

        unsafe {
            let dict = CGSessionCopyCurrentDictionary();
            if dict.is_null() {
                return None;
            }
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
            Some(is_locked || !on_console)
        }
    }
    #[cfg(windows)]
    {
        let st = query(0, 0, u64::MAX);
        if st.locked {
            Some(true)
        } else if st.desktop_name.is_empty() {
            None
        } else {
            Some(false)
        }
    }
    #[cfg(not(any(target_os = "macos", windows)))]
    {
        Some(query(0, 0, u64::MAX).locked)
    }
}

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
            display_settling: false,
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
    use windows::Win32::Foundation::{CloseHandle, HANDLE};
    use windows::Win32::System::Diagnostics::ToolHelp::{
        CreateToolhelp32Snapshot, PROCESSENTRY32W, Process32FirstW, Process32NextW,
        TH32CS_SNAPPROCESS,
    };
    use windows::Win32::System::RemoteDesktop::{
        ProcessIdToSessionId, WTS_CURRENT_SERVER_HANDLE, WTS_CURRENT_SESSION,
        WTS_SESSIONSTATE_LOCK, WTSFreeMemory, WTSINFOEXW, WTSQuerySessionInformationW,
        WTSSessionInfoEx,
    };
    use windows::Win32::System::StationsAndDesktops::{
        CloseDesktop, DESKTOP_ACCESS_FLAGS, DESKTOP_CONTROL_FLAGS, DESKTOP_READOBJECTS,
        GetUserObjectInformationW, OpenInputDesktop, UOI_NAME,
    };
    use windows::Win32::System::Threading::GetCurrentProcessId;
    use windows::Win32::UI::Input::KeyboardAndMouse::{GetKeyState, VK_CAPITAL};
    use windows_core::PWSTR;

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

    // Inspect processes in the current Windows session to distinguish UAC (`consent.exe`)
    // from the true OS lock screen (`LogonUI.exe`) — both run on the `Winlogon` desktop.
    let (has_consent, has_logon_ui) = unsafe {
        let mut my_sess = 0u32;
        let has_my_sess = ProcessIdToSessionId(GetCurrentProcessId(), &mut my_sess).is_ok();
        let mut consent = false;
        let mut logon_ui = false;
        if let Ok(snap) = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) {
            let mut e = PROCESSENTRY32W {
                dwSize: std::mem::size_of::<PROCESSENTRY32W>() as u32,
                ..Default::default()
            };
            let mut ok = Process32FirstW(snap, &mut e).is_ok();
            while ok {
                let len = e.szExeFile.iter().position(|&c| c == 0).unwrap_or(0);
                let name = String::from_utf16_lossy(&e.szExeFile[..len]);
                let is_consent = name.eq_ignore_ascii_case("consent.exe");
                let is_logon = name.eq_ignore_ascii_case("LogonUI.exe");
                if is_consent || is_logon {
                    let mut pid_sess = 0u32;
                    let sess_res = ProcessIdToSessionId(e.th32ProcessID, &mut pid_sess);
                    let same_sess = !has_my_sess
                        || match sess_res {
                            Ok(()) => pid_sess == my_sess,
                            // Non-service portable runs may get ERROR_ACCESS_DENIED on SYSTEM `consent.exe`:
                            // conservatively treat it as an active UAC prompt rather than risking false unlock.
                            Err(_) => is_consent,
                        };
                    if same_sess {
                        if is_consent {
                            consent = true;
                        }
                        if is_logon {
                            logon_ui = true;
                        }
                    }
                }
                ok = Process32NextW(snap, &mut e).is_ok();
            }
            let _ = CloseHandle(snap);
        }
        (consent, logon_ui)
    };

    let wts_locked = unsafe {
        let mut ptr = PWSTR::null();
        let mut bytes = 0u32;
        if WTSQuerySessionInformationW(
            Some(WTS_CURRENT_SERVER_HANDLE),
            WTS_CURRENT_SESSION,
            WTSSessionInfoEx,
            &mut ptr,
            &mut bytes,
        )
        .is_ok()
            && !ptr.0.is_null()
        {
            let locked = if (bytes as usize) >= std::mem::size_of::<WTSINFOEXW>() {
                let info = &*(ptr.0.cast::<WTSINFOEXW>());
                info.Level == 1 && (info.Data.WTSInfoExLevel1.SessionFlags as u32) == WTS_SESSIONSTATE_LOCK
            } else {
                false
            };
            WTSFreeMemory(ptr.0.cast());
            locked
        } else {
            false
        }
    };

    let sas_required = {
        use winreg::RegKey;
        use winreg::enums::HKEY_LOCAL_MACHINE;
        let check_disable_cad = |subkey: &str| -> Option<u32> {
            RegKey::predef(HKEY_LOCAL_MACHINE)
                .open_subkey(subkey)
                .ok()
                .and_then(|k| k.get_value::<u32, _>("DisableCAD").ok())
        };
        matches!(
            check_disable_cad(r"SOFTWARE\Microsoft\Windows\CurrentVersion\Policies\System")
                .or_else(|| check_disable_cad(r"SOFTWARE\Microsoft\Windows NT\CurrentVersion\Winlogon")),
            Some(0)
        )
    };

    let tray_ready = if crate::winsvc::is_agent() {
        crate::winsvc::clip::has_tray()
    } else {
        true
    };
    let on_default = desktop_name.eq_ignore_ascii_case("Default");
    let user_logged_in = on_default || tray_ready;
    // Never classify a UAC secure desktop (`consent.exe`) as an OS lock screen.
    let uac_prompt = has_consent;
    let locked = !uac_prompt
        && (wts_locked
            || (!on_default && has_logon_ui)
            || (!on_default && desktop_name.eq_ignore_ascii_case("Winlogon") && !user_logged_in));
    let caps_lock = unsafe { (GetKeyState(i32::from(VK_CAPITAL.0)) & 1) != 0 };

    SystemStatusReply {
        req_id,
        locked,
        uac_prompt,
        user_logged_in,
        desktop_name,
        caps_lock,
        sas_required,
        tray_ready,
        local_idle_ms,
        human_controllers,
        remote_human_idle_ms,
        display_settling: false,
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
    let display_settling =
        locked && crate::host::macos::is_lock_screen_display_settling(user_logged_in);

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
        display_settling,
    }
}
