//! 单实例：不产生任何文件。
//!
//! * Windows：命名互斥量（内核对象）；
//! * Linux：抽象命名空间的 Unix 套接字（只存在于内核中，进程退出自动释放，不会留下锁文件）；
//! * macOS：在 bootstrap 服务里登记一个 Mach 端口名（`CFMessagePort`），同样只在内核 / launchd 里，
//!   进程退出时端口失效、名字自动注销。
//!
//! 用户在已经运行着（只在托盘里）的时候又打开了一次 Airhand：请运行着的那一个打开主窗口，自己退出
//! （[`acquire`] 的 `activate`、[`Guard::on_activate`]）。Windows 用一个命名事件，Linux 连一下那个套接字；
//! macOS 上从访达再打开一次时系统不会启动第二个，而是告诉运行着的那一个（`RunEvent::Reopen`，见 `crate::run`）。

pub struct Guard {
    #[cfg(windows)]
    _handle: usize,
    /// Windows：别的实例请这一个打开主窗口的命名事件（自动复位）
    #[cfg(windows)]
    activate: Option<usize>,
    #[cfg(target_os = "linux")]
    socket: Option<std::os::unix::net::UnixListener>,
    #[cfg(target_os = "macos")]
    _port: Option<objc2_core_foundation::CFRetained<objc2_core_foundation::CFMessagePort>>,
}

#[cfg(windows)]
const ACTIVATE_EVENT: windows::core::PCWSTR = windows::core::w!("Local\\Airhand.Activate");

/// 占用单实例。已经有一个在运行时返回 `None`；`activate` 时还请它打开主窗口（用户又打开了一次 Airhand；
/// 登录时自动启动的不请）
#[cfg(windows)]
pub fn acquire(activate: bool) -> Option<Guard> {
    use windows::Win32::Foundation::{CloseHandle, ERROR_ALREADY_EXISTS, GetLastError};
    use windows::Win32::System::Threading::{CreateEventW, CreateMutexW};
    use windows::core::w;

    unsafe {
        let handle = CreateMutexW(None, true, w!("Local\\Airhand.SingleInstance")).ok()?;
        if GetLastError() == ERROR_ALREADY_EXISTS {
            let _ = CloseHandle(handle);
            if activate {
                activate_running();
            }
            return None;
        }
        let event = CreateEventW(None, false, false, ACTIVATE_EVENT).ok();
        Some(Guard {
            _handle: handle.0 as usize,
            activate: event.map(|e| e.0 as usize),
        })
    }
}

/// Windows：请运行着的那一个打开主窗口。这个进程是用户刚打开的（在前台），先允许它把窗口拿到前台
#[cfg(windows)]
fn activate_running() {
    use windows::Win32::Foundation::CloseHandle;
    use windows::Win32::System::Threading::{EVENT_MODIFY_STATE, OpenEventW, SetEvent};
    use windows::Win32::UI::WindowsAndMessaging::{ASFW_ANY, AllowSetForegroundWindow};

    unsafe {
        let _ = AllowSetForegroundWindow(ASFW_ANY);
        if let Ok(event) = OpenEventW(EVENT_MODIFY_STATE, false, ACTIVATE_EVENT) {
            let _ = SetEvent(event);
            let _ = CloseHandle(event);
        }
    }
}

#[cfg(windows)]
impl Guard {
    /// 别的实例请这一个打开主窗口时调用 `f`（在单独的线程上）
    pub fn on_activate(&self, f: impl Fn() + Send + 'static) {
        use windows::Win32::Foundation::{HANDLE, WAIT_OBJECT_0};
        use windows::Win32::System::Threading::{INFINITE, WaitForSingleObject};

        let Some(event) = self.activate else {
            return;
        };
        std::thread::spawn(move || {
            loop {
                if unsafe { WaitForSingleObject(HANDLE(event as _), INFINITE) } != WAIT_OBJECT_0 {
                    return;
                }
                f();
            }
        });
    }
}

#[cfg(target_os = "linux")]
fn socket_name() -> String {
    // 每个用户一个实例
    format!("airhand.single-instance.{}", unsafe { libc::getuid() })
}

#[cfg(target_os = "linux")]
pub fn acquire(activate: bool) -> Option<Guard> {
    use std::os::linux::net::SocketAddrExt;
    use std::os::unix::net::{SocketAddr, UnixListener, UnixStream};

    let addr = match SocketAddr::from_abstract_name(socket_name()) {
        Ok(a) => a,
        Err(e) => {
            tracing::warn!("single-instance check failed: {e}");
            return Some(Guard { socket: None });
        }
    };
    let socket = match UnixListener::bind_addr(&addr) {
        Ok(s) => Some(s),
        Err(e) if e.kind() == std::io::ErrorKind::AddrInUse => {
            if activate {
                let _ = UnixStream::connect_addr(&addr);
            }
            return None;
        }
        Err(e) => {
            tracing::warn!("single-instance check failed: {e}");
            None
        }
    };
    Some(Guard { socket })
}

#[cfg(target_os = "linux")]
impl Guard {
    /// 别的实例请这一个打开主窗口时调用 `f`（在单独的线程上）。抽象命名空间的套接字别的用户也连得上：只认自己
    pub fn on_activate(&self, f: impl Fn() + Send + 'static) {
        use std::os::fd::AsRawFd;

        let Some(listener) = self.socket.as_ref().and_then(|s| s.try_clone().ok()) else {
            return;
        };
        std::thread::spawn(move || {
            for conn in listener.incoming() {
                let Ok(conn) = conn else { continue };
                let mut cred = libc::ucred {
                    pid: 0,
                    uid: u32::MAX,
                    gid: 0,
                };
                let mut len = std::mem::size_of::<libc::ucred>() as libc::socklen_t;
                let ok = unsafe {
                    libc::getsockopt(
                        conn.as_raw_fd(),
                        libc::SOL_SOCKET,
                        libc::SO_PEERCRED,
                        (&raw mut cred).cast(),
                        &mut len,
                    )
                } == 0;
                if ok && cred.uid == unsafe { libc::getuid() } {
                    f();
                }
            }
        });
    }
}

#[cfg(target_os = "macos")]
pub fn acquire(_activate: bool) -> Option<Guard> {
    use objc2_core_foundation::{CFMessagePort, CFString};

    // 每个用户一个实例（不同用户的 bootstrap 命名空间本来就是分开的，带上 uid 更保险）
    let name = CFString::from_str(&format!("app.airhand.single-instance.{}", unsafe {
        libc::getuid()
    }));
    let running = || CFMessagePort::new_remote(None, Some(&name)).is_some();
    if running() {
        return None;
    }
    // 只占用名字，不处理消息（不加入任何 run loop，回调永远不会被调用）
    unsafe extern "C-unwind" fn ignore(
        _: *mut CFMessagePort,
        _: i32,
        _: *const objc2_core_foundation::CFData,
        _: *mut std::ffi::c_void,
    ) -> *const objc2_core_foundation::CFData {
        std::ptr::null()
    }
    let port = unsafe {
        CFMessagePort::new_local(
            None,
            Some(&name),
            Some(ignore),
            std::ptr::null_mut(),
            std::ptr::null_mut(),
        )
    };
    if port.is_none() {
        // 两个实例同时启动时，后登记的会失败；其它原因无法判断时允许运行
        if running() {
            return None;
        }
        tracing::warn!("single-instance check failed: can't register the Mach port name");
    }
    Some(Guard { _port: port })
}

#[cfg(target_os = "macos")]
impl Guard {
    /// macOS：系统把"再打开一次"交给运行着的这一个（`RunEvent::Reopen`），这里什么也不用做
    pub fn on_activate(&self, _f: impl Fn() + Send + 'static) {}
}

#[cfg(not(any(windows, target_os = "linux", target_os = "macos")))]
pub fn acquire(_activate: bool) -> Option<Guard> {
    Some(Guard {})
}

#[cfg(not(any(windows, target_os = "linux", target_os = "macos")))]
impl Guard {
    pub fn on_activate(&self, _f: impl Fn() + Send + 'static) {}
}

#[cfg(all(test, target_os = "macos"))]
mod tests {
    #[test]
    fn only_one_instance() {
        let first = super::acquire(false)
            .expect("第一个实例应该能运行（是不是已经有 Airhand 在运行？）");
        assert!(super::acquire(false).is_none(), "第二个实例不应该运行");
        drop(first);
        assert!(super::acquire(false).is_some(), "第一个实例退出后应该可以再运行");
    }
}
