//! 被控端远程电源操作：锁屏、睡眠、重启、关机（macOS / Windows / Linux）。
//!
//! * **macOS**：
//!   * `Lock`：通过 `dlopen("/System/Library/PrivateFrameworks/login.framework/login")` 动态解析
//!     `SACLockScreenImmediate`（加载失败时回退 `/usr/bin/pmset displaysleepnow`）；
//!   * `Sleep`：`/usr/bin/pmset sleepnow`；
//!   * `Reboot` / `Shutdown`：`/usr/bin/osascript` 调用 System Events `restart` / `shut down`。
//! * **Windows**：
//!   * `Lock`：在系统服务模式（`winsvc::is_agent()`）下经命名管道通知交互用户托盘调用
//!     `LockWorkStation()`（SYSTEM 进程直接调用可能失败），托盘未连接或进程内运行时直接调用
//!     `LockWorkStation()`；
//!   * `Sleep`：`SetSuspendState(false, false, false)`；
//!   * `Reboot` / `Shutdown`：`shutdown.exe /r /t 0` / `shutdown.exe /s /t 0`（带 `CREATE_NO_WINDOW`）。
//! * **Linux**：
//!   * `Lock`：`loginctl lock-session`（失败时回退 `xdg-screensaver lock`）；
//!   * `Sleep` / `Reboot` / `Shutdown`：`systemctl suspend` / `reboot` / `poweroff`。

use std::process::Command;

use airhand_proto::session::PowerAction;
use tracing::{info, warn};

/// 同步执行一次远程电源操作（阻塞调用，应在独立线程或 `spawn_blocking` 中运行）。
pub fn execute(action: PowerAction) {
    if !action.is_known() {
        warn!(?action, "ignoring unknown remote power action");
        return;
    }
    info!(?action, "executing remote power action");
    execute_platform(action);
}

#[cfg_attr(windows, allow(dead_code))]
fn run_command(program: &str, args: &[&str]) -> Result<(), String> {
    let mut cmd = Command::new(program);
    cmd.args(args);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        use windows::Win32::System::Threading::CREATE_NO_WINDOW;
        cmd.creation_flags(CREATE_NO_WINDOW.0);
    }
    let out = cmd
        .output()
        .map_err(|e| format!("failed to run {program}: {e}"))?;
    if out.status.success() {
        Ok(())
    } else {
        let stderr = String::from_utf8_lossy(&out.stderr).trim().to_owned();
        if stderr.is_empty() {
            Err(format!("{program} exited with {}", out.status))
        } else {
            Err(format!("{program} exited with {}: {stderr}", out.status))
        }
    }
}

#[cfg(target_os = "macos")]
fn resolve_sac_lock_screen() -> Option<unsafe extern "C" fn()> {
    use std::sync::OnceLock;

    static FN: OnceLock<Option<unsafe extern "C" fn()>> = OnceLock::new();
    *FN.get_or_init(|| {
        let handle = unsafe {
            libc::dlopen(
                c"/System/Library/PrivateFrameworks/login.framework/login".as_ptr(),
                libc::RTLD_LAZY | libc::RTLD_LOCAL,
            )
        };
        if handle.is_null() {
            return None;
        }
        let sym = unsafe { libc::dlsym(handle, c"SACLockScreenImmediate".as_ptr()) };
        if sym.is_null() {
            unsafe {
                libc::dlclose(handle);
            }
            return None;
        }
        // SAFETY: `SACLockScreenImmediate` in Apple's private `login.framework` has C signature `void SACLockScreenImmediate(void)`.
        // Keep `handle` loaded for process lifetime so the cached function pointer stays valid.
        Some(unsafe { std::mem::transmute::<*mut libc::c_void, unsafe extern "C" fn()>(sym) })
    })
}

#[cfg(target_os = "macos")]
fn command_spec(action: PowerAction) -> Option<(&'static str, &'static [&'static str])> {
    match action {
        PowerAction::Lock => Some(("/usr/bin/pmset", &["displaysleepnow"])),
        PowerAction::Sleep => Some(("/usr/bin/pmset", &["sleepnow"])),
        PowerAction::Reboot => Some((
            "/usr/bin/osascript",
            &["-e", r#"tell application "System Events" to restart"#],
        )),
        PowerAction::Shutdown => Some((
            "/usr/bin/osascript",
            &["-e", r#"tell application "System Events" to shut down"#],
        )),
        PowerAction::Unknown(_) => None,
    }
}

#[cfg(target_os = "macos")]
fn execute_platform(action: PowerAction) {
    if action == PowerAction::Lock {
        if let Some(lock_fn) = resolve_sac_lock_screen() {
            unsafe { lock_fn() };
            return;
        }
        warn!("SACLockScreenImmediate unavailable; falling back to /usr/bin/pmset displaysleepnow");
    }
    if let Some((prog, args)) = command_spec(action)
        && let Err(e) = run_command(prog, args)
    {
        warn!(?action, "remote power action failed: {e}");
    }
}

#[cfg(windows)]
pub(crate) fn lock_workstation_local() {
    use windows::Win32::System::Shutdown::LockWorkStation;

    if let Err(e) = unsafe { LockWorkStation() } {
        warn!("LockWorkStation failed: {e}");
    }
}

#[cfg(windows)]
fn shutdown_args(action: PowerAction) -> Option<&'static [&'static str]> {
    match action {
        PowerAction::Reboot => Some(&["/r", "/t", "0"]),
        PowerAction::Shutdown => Some(&["/s", "/t", "0"]),
        _ => None,
    }
}

#[cfg(windows)]
fn execute_platform(action: PowerAction) {
    use windows::Win32::System::Power::SetSuspendState;

    match action {
        PowerAction::Lock => {
            if crate::winsvc::is_agent() {
                if crate::winsvc::ipc::request_lock_workstation() {
                    info!("delegated LockWorkStation to interactive user tray");
                    return;
                }
                warn!("no interactive tray connected; attempting direct LockWorkStation");
            }
            lock_workstation_local();
        }
        PowerAction::Sleep => {
            if !unsafe { SetSuspendState(false, false, false) } {
                warn!("SetSuspendState(false, false, false) returned false");
            }
        }
        PowerAction::Reboot | PowerAction::Shutdown => {
            if let Some(args) = shutdown_args(action)
                && let Err(e) = run_command("shutdown.exe", args)
            {
                warn!(?action, "remote power action failed: {e}");
            }
        }
        PowerAction::Unknown(_) => {}
    }
}

#[cfg(not(any(target_os = "macos", windows)))]
fn execute_platform(action: PowerAction) {
    let res = match action {
        PowerAction::Lock => run_command("loginctl", &["lock-session"])
            .or_else(|_| run_command("xdg-screensaver", &["lock"])),
        PowerAction::Sleep => run_command("systemctl", &["suspend"]),
        PowerAction::Reboot => run_command("systemctl", &["reboot"]),
        PowerAction::Shutdown => run_command("systemctl", &["poweroff"]),
        PowerAction::Unknown(_) => Ok(()),
    };
    if let Err(e) = res {
        warn!(?action, "remote power action failed: {e}");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ignores_unknown_power_action() {
        // Must be a safe no-op without invoking any OS power API
        execute(PowerAction::Unknown(42));
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn macos_command_specs_and_sac_symbol_resolve() {
        assert_eq!(
            command_spec(PowerAction::Lock),
            Some(("/usr/bin/pmset", &["displaysleepnow"][..]))
        );
        assert_eq!(
            command_spec(PowerAction::Sleep),
            Some(("/usr/bin/pmset", &["sleepnow"][..]))
        );
        assert_eq!(
            command_spec(PowerAction::Reboot),
            Some((
                "/usr/bin/osascript",
                &["-e", r#"tell application "System Events" to restart"#][..],
            ))
        );
        assert_eq!(
            command_spec(PowerAction::Shutdown),
            Some((
                "/usr/bin/osascript",
                &["-e", r#"tell application "System Events" to shut down"#][..],
            ))
        );
        assert_eq!(command_spec(PowerAction::Unknown(9)), None);
        // Verify dynamic symbol resolution works on macOS without invoking lock
        assert!(resolve_sac_lock_screen().is_some());
    }

    #[cfg(windows)]
    #[test]
    fn windows_shutdown_args_match_actions() {
        assert_eq!(
            shutdown_args(PowerAction::Reboot),
            Some(&["/r", "/t", "0"][..])
        );
        assert_eq!(
            shutdown_args(PowerAction::Shutdown),
            Some(&["/s", "/t", "0"][..])
        );
        assert_eq!(shutdown_args(PowerAction::Lock), None);
        assert_eq!(shutdown_args(PowerAction::Sleep), None);
    }
}
