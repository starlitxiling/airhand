//! 被控端免亮屏交互式加密终端（Headless PTY / ConPTY）：
//!
//! * **macOS / Linux**：使用 `libc::openpty` 创建真实内核伪终端（支持 `xterm-256color`、`truecolor`、
//!   `vim`/`htop`/`tmux`、Tab 补全、Ctrl+C 与 `TIOCSWINSZ` 动态窗口缩放），无需点亮物理显示器；
//! * **Windows**：使用 Windows 10/11 原生 `ConPTY`（`CreatePseudoConsole` / `ResizePseudoConsole`），
//!   支持选择 `pwsh`（PowerShell 7）/ `powershell`（Windows PowerShell）/ `cmd`，默认以当前登录桌面用户的标准权限与
//!   真实用户环境（`WTSQueryUserToken` + `CreateEnvironmentBlock`）启动，并支持通过 `TokenLinkedToken` 一键免 UAC 弹窗
//!   开启当前登录用户的管理员（Elevated Administrator）终端；
//! * 每个远控会话最多同时打开 [`MAX_TERMS_PER_SESSION`] 个标签页，会话断开或切换到只读/观看模式时自动回收子进程。

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, SyncSender};
use std::time::Duration;

use airhand_link::host::{Outbox, SendError};
use airhand_proto::session::HostMsg;
use airhand_proto::tools::{MAX_TERMS_PER_SESSION, TermCtrlMsg, TermHostMsg};

const READ_CHUNK: usize = 16 * 1024;

fn send_term(out: &Outbox, stop: &AtomicBool, msg: TermHostMsg) -> bool {
    let wrapped = HostMsg::Term(Some(msg));
    for _ in 0..400 {
        if stop.load(Ordering::Acquire) {
            return false;
        }
        match out.send(&wrapped) {
            Ok(()) => return true,
            Err(SendError::Closed | SendError::TooLarge) => return false,
            Err(SendError::Full) => std::thread::sleep(Duration::from_millis(20)),
        }
    }
    false
}

fn resolve_cwd(requested: Option<&str>) -> Option<PathBuf> {
    if let Some(raw) = requested
        && !raw.trim().is_empty()
    {
        let p = PathBuf::from(raw);
        if p.is_dir() {
            return Some(p);
        }
    }
    #[cfg(not(windows))]
    {
        dirs::home_dir().filter(|p| p.is_dir())
    }
    #[cfg(windows)]
    {
        std::env::var_os("USERPROFILE")
            .map(PathBuf::from)
            .filter(|p| p.is_dir())
            .or_else(|| {
                let users = Path::new(r"C:\Users");
                std::fs::read_dir(users).ok()?.flatten().find_map(|entry| {
                    let name = entry.file_name();
                    let s = name.to_string_lossy();
                    if matches!(
                        s.as_ref(),
                        "Public" | "Default" | "Default User" | "All Users"
                    ) {
                        return None;
                    }
                    let p = entry.path();
                    p.join("Desktop").is_dir().then_some(p)
                })
            })
    }
}

pub struct SessionTerms {
    session_id: u64,
    out: Outbox,
    terms: HashMap<u32, ActiveTerm>,
}

impl SessionTerms {
    pub fn new(session_id: u64, out: Outbox) -> Self {
        Self {
            session_id,
            out,
            terms: HashMap::new(),
        }
    }

    pub fn handle(&mut self, msg: TermCtrlMsg, read_only: bool) {
        match msg {
            TermCtrlMsg::Open {
                term_id,
                cols,
                rows,
                cwd,
                shell,
                admin,
            } => {
                if read_only {
                    let _ = self.out.send(&HostMsg::Term(Some(TermHostMsg::Opened {
                        term_id,
                        ok: false,
                        shell: String::new(),
                        detail: Some("session is in view-only / read-only mode".into()),
                        admin: false,
                    })));
                    return;
                }
                // 同一个 term_id 重新打开时先关掉旧实例
                self.terms.remove(&term_id);
                if self.terms.len() >= MAX_TERMS_PER_SESSION {
                    let _ = self.out.send(&HostMsg::Term(Some(TermHostMsg::Opened {
                        term_id,
                        ok: false,
                        shell: String::new(),
                        detail: Some(format!(
                            "maximum of {MAX_TERMS_PER_SESSION} terminal tabs reached"
                        )),
                        admin: false,
                    })));
                    return;
                }
                let cols = cols.clamp(20, 400);
                let rows = rows.clamp(5, 200);
                let dir = resolve_cwd(cwd.as_deref());
                match ActiveTerm::spawn(
                    self.session_id,
                    term_id,
                    cols,
                    rows,
                    dir.as_deref(),
                    shell.as_deref(),
                    admin,
                    self.out.clone(),
                ) {
                    Ok((term, actual_shell, actual_admin)) => {
                        let _ = self.out.send(&HostMsg::Term(Some(TermHostMsg::Opened {
                            term_id,
                            ok: true,
                            shell: actual_shell,
                            detail: None,
                            admin: actual_admin,
                        })));
                        self.terms.insert(term_id, term);
                    }
                    Err(detail) => {
                        let _ = self.out.send(&HostMsg::Term(Some(TermHostMsg::Opened {
                            term_id,
                            ok: false,
                            shell: String::new(),
                            detail: Some(detail),
                            admin: false,
                        })));
                    }
                }
            }
            TermCtrlMsg::Input { term_id, data } => {
                if read_only || data.is_empty() {
                    return;
                }
                if let Some(t) = self.terms.get(&term_id) {
                    t.write_input(data);
                }
            }
            TermCtrlMsg::Resize {
                term_id,
                cols,
                rows,
            } => {
                if read_only {
                    return;
                }
                if let Some(t) = self.terms.get(&term_id) {
                    t.resize(cols.clamp(20, 400), rows.clamp(5, 200));
                }
            }
            TermCtrlMsg::Close { term_id } => {
                self.terms.remove(&term_id);
            }
        }
    }

    pub fn clear(&mut self) {
        self.terms.clear();
    }
}

impl Drop for SessionTerms {
    fn drop(&mut self) {
        self.clear();
    }
}

// ───────────────────────────── Unix 原生 openpty 实现 ─────────────────────────────

#[cfg(unix)]
struct PtyMaster(std::sync::atomic::AtomicI32);

#[cfg(unix)]
impl PtyMaster {
    fn new(fd: i32) -> Self {
        Self(std::sync::atomic::AtomicI32::new(fd))
    }

    fn raw(&self) -> i32 {
        self.0.load(Ordering::Acquire)
    }

    fn close(&self) {
        let fd = self.0.swap(-1, Ordering::AcqRel);
        if fd >= 0 {
            unsafe {
                libc::close(fd);
            }
        }
    }
}

#[cfg(unix)]
impl Drop for PtyMaster {
    fn drop(&mut self) {
        self.close();
    }
}

#[cfg(unix)]
struct ActiveTerm {
    master: Arc<PtyMaster>,
    pid: i32,
    input_tx: Option<SyncSender<Vec<u8>>>,
    stop: Arc<AtomicBool>,
}

#[cfg(unix)]
fn pick_unix_shell(requested: Option<&str>) -> String {
    if let Some(req) = requested {
        let trimmed = req.trim();
        if !trimmed.is_empty() && !trimmed.eq_ignore_ascii_case("auto") {
            let candidates: &[&str] = match trimmed.to_ascii_lowercase().as_str() {
                "zsh" => &["/bin/zsh", "/usr/bin/zsh"],
                "bash" => &["/bin/bash", "/usr/bin/bash"],
                "sh" => &["/bin/sh", "/usr/bin/sh"],
                _ => &[],
            };
            for c in candidates {
                if Path::new(c).is_file() {
                    return (*c).to_string();
                }
            }
            if Path::new(trimmed).is_file() {
                return trimmed.to_string();
            }
        }
    }
    if let Ok(sh) = std::env::var("SHELL")
        && Path::new(&sh).is_file()
    {
        return sh;
    }
    for candidate in ["/bin/zsh", "/bin/bash", "/bin/sh"] {
        if Path::new(candidate).is_file() {
            return candidate.to_string();
        }
    }
    "/bin/sh".to_string()
}

#[cfg(unix)]
impl ActiveTerm {
    #[allow(clippy::too_many_arguments)]
    fn spawn(
        session_id: u64,
        term_id: u32,
        cols: u16,
        rows: u16,
        cwd: Option<&Path>,
        requested_shell: Option<&str>,
        _want_admin: bool,
        out: Outbox,
    ) -> Result<(Self, String, bool), String> {
        use std::os::fd::FromRawFd;
        use std::os::unix::process::CommandExt;
        use std::process::{Command, Stdio};

        let mut master_fd: libc::c_int = -1;
        let mut slave_fd: libc::c_int = -1;
        let mut ws = libc::winsize {
            ws_row: rows,
            ws_col: cols,
            ws_xpixel: 0,
            ws_ypixel: 0,
        };
        let rc = unsafe {
            libc::openpty(
                &mut master_fd,
                &mut slave_fd,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                &mut ws,
            )
        };
        if rc != 0 || master_fd < 0 || slave_fd < 0 {
            return Err(format!(
                "openpty failed: {}",
                std::io::Error::last_os_error()
            ));
        }

        unsafe {
            let flags = libc::fcntl(master_fd, libc::F_GETFD);
            if flags >= 0 {
                libc::fcntl(master_fd, libc::F_SETFD, flags | libc::FD_CLOEXEC);
            }
        }

        let master = Arc::new(PtyMaster::new(master_fd));
        let slave_out = unsafe { libc::dup(slave_fd) };
        let slave_err = unsafe { libc::dup(slave_fd) };
        if slave_out < 0 || slave_err < 0 {
            unsafe {
                if slave_out >= 0 {
                    libc::close(slave_out);
                }
                if slave_err >= 0 {
                    libc::close(slave_err);
                }
                libc::close(slave_fd);
            }
            return Err(format!("dup(slave_fd) failed: {}", std::io::Error::last_os_error()));
        }

        let shell = pick_unix_shell(requested_shell);
        let mut cmd = Command::new(&shell);
        if shell.ends_with("zsh") || shell.ends_with("bash") {
            cmd.arg("-l");
        }
        if let Some(dir) = cwd {
            cmd.current_dir(dir);
        }
        let lang = std::env::var("LANG")
            .ok()
            .filter(|v| v.to_ascii_lowercase().contains("utf"))
            .unwrap_or_else(|| "en_US.UTF-8".into());
        cmd.env("TERM", "xterm-256color")
            .env("COLORTERM", "truecolor")
            .env("LANG", &lang)
            .env("LC_CTYPE", &lang);

        unsafe {
            cmd.stdin(Stdio::from_raw_fd(slave_fd))
                .stdout(Stdio::from_raw_fd(slave_out))
                .stderr(Stdio::from_raw_fd(slave_err));
            cmd.pre_exec(|| {
                if libc::setsid() < 0 {
                    return Err(std::io::Error::last_os_error());
                }
                #[allow(clippy::useless_conversion)]
                let _ = libc::ioctl(0, libc::TIOCSCTTY.into(), 0);
                Ok(())
            });
        }

        let mut child = cmd.spawn().map_err(|e| format!("can't spawn {shell}: {e}"))?;
        let pid = child.id() as i32;
        let stop = Arc::new(AtomicBool::new(false));

        // 异步写入线程：保证会话请求循环永不因 PTY 缓冲区满而阻塞
        let (input_tx, input_rx) = mpsc::sync_channel::<Vec<u8>>(64);
        let write_master = master.clone();
        let write_stop = stop.clone();
        let _ = std::thread::Builder::new()
            .name(format!("airhand-pty-in-{session_id}-{term_id}"))
            .spawn(move || {
                while let Ok(buf) = input_rx.recv() {
                    if write_stop.load(Ordering::Acquire) {
                        break;
                    }
                    let mut off = 0usize;
                    while off < buf.len() {
                        let fd = write_master.raw();
                        if fd < 0 {
                            return;
                        }
                        let n = unsafe {
                            libc::write(fd, buf[off..].as_ptr().cast(), buf.len() - off)
                        };
                        if n > 0 {
                            off += n as usize;
                        } else if n < 0
                            && std::io::Error::last_os_error().kind()
                                == std::io::ErrorKind::Interrupted
                        {
                            continue;
                        } else {
                            return;
                        }
                    }
                }
            });

        // 读取线程：使用 poll(100ms) 先探测可读事件再调 read()，避免在 macOS XNU 内核中长时持有 fp_iocount
        // 导致另一线程 close(master_fd) 死锁阻塞会话主循环
        let read_master = master.clone();
        let read_stop = stop.clone();
        let read_out = out.clone();
        let _ = std::thread::Builder::new()
            .name(format!("airhand-pty-out-{session_id}-{term_id}"))
            .spawn(move || {
                let mut buf = vec![0u8; READ_CHUNK];
                loop {
                    if read_stop.load(Ordering::Acquire) {
                        break;
                    }
                    let fd = read_master.raw();
                    if fd < 0 {
                        break;
                    }
                    let mut pfd = libc::pollfd {
                        fd,
                        events: libc::POLLIN,
                        revents: 0,
                    };
                    let prc = unsafe { libc::poll(&mut pfd, 1, 100) };
                    if prc == 0 {
                        continue;
                    }
                    if prc < 0 {
                        if std::io::Error::last_os_error().kind() == std::io::ErrorKind::Interrupted
                        {
                            continue;
                        }
                        break;
                    }
                    if (pfd.revents & libc::POLLIN) != 0 {
                        let n = unsafe { libc::read(fd, buf.as_mut_ptr().cast(), buf.len()) };
                        if n > 0 {
                            let chunk = buf[..n as usize].to_vec();
                            if !send_term(
                                &read_out,
                                &read_stop,
                                TermHostMsg::Output {
                                    term_id,
                                    data: chunk,
                                },
                            ) {
                                break;
                            }
                            continue;
                        } else if n < 0
                            && std::io::Error::last_os_error().kind()
                                == std::io::ErrorKind::Interrupted
                        {
                            continue;
                        } else {
                            break;
                        }
                    }
                    if (pfd.revents & (libc::POLLHUP | libc::POLLERR | libc::POLLNVAL)) != 0 {
                        break;
                    }
                }
            });

        // 进程退出回收线程
        let wait_stop = stop.clone();
        let wait_master = master.clone();
        let _ = std::thread::Builder::new()
            .name(format!("airhand-pty-wait-{session_id}-{term_id}"))
            .spawn(move || {
                let code = child.wait().ok().and_then(|s| s.code());
                wait_master.close();
                if !wait_stop.load(Ordering::Acquire) {
                    let _ = send_term(
                        &out,
                        &wait_stop,
                        TermHostMsg::Exited {
                            term_id,
                            exit_code: code,
                        },
                    );
                }
            });

        let is_root = unsafe { libc::geteuid() == 0 };
        Ok((
            Self {
                master,
                pid,
                input_tx: Some(input_tx),
                stop,
            },
            shell,
            is_root,
        ))
    }

    fn write_input(&self, data: Vec<u8>) {
        if let Some(tx) = &self.input_tx {
            let _ = tx.try_send(data);
        }
    }

    fn resize(&self, cols: u16, rows: u16) {
        let fd = self.master.raw();
        if fd < 0 {
            return;
        }
        let ws = libc::winsize {
            ws_row: rows,
            ws_col: cols,
            ws_xpixel: 0,
            ws_ypixel: 0,
        };
        unsafe {
            #[allow(clippy::useless_conversion)]
            let _ = libc::ioctl(fd, libc::TIOCSWINSZ.into(), &ws);
            if self.pid > 0 {
                let _ = libc::kill(-self.pid, libc::SIGWINCH);
            }
        }
    }
}

#[cfg(unix)]
impl Drop for ActiveTerm {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        self.input_tx.take();
        let pid = self.pid;
        if pid > 0 {
            unsafe {
                let _ = libc::kill(-pid, libc::SIGHUP);
                let _ = libc::kill(pid, libc::SIGHUP);
            }
        }
        // 在后台线程回收 master_fd 并在必要时补发 SIGKILL，确保 Tokio 请求线程永不阻塞在 XNU close() 上
        let master = self.master.clone();
        let _ = std::thread::Builder::new()
            .name("airhand-pty-reap".into())
            .spawn(move || {
                std::thread::sleep(Duration::from_millis(120));
                if pid > 0 {
                    unsafe {
                        let _ = libc::kill(-pid, libc::SIGKILL);
                    }
                }
                master.close();
            });
    }
}

// ───────────────────────────── Windows 原生 ConPTY + 用户/管理员双令牌实现 ─────────────────────────────

#[cfg(windows)]
mod win_pty {
    use std::fs::File;
    use std::io::{Read, Write};
    use std::os::windows::io::{FromRawHandle, RawHandle};
    use std::path::{Path, PathBuf};
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::mpsc::{self, SyncSender};
    use std::sync::{Arc, Mutex};

    use airhand_link::host::Outbox;
    use airhand_proto::tools::TermHostMsg;
    use windows::Win32::Foundation::{CloseHandle, HANDLE, WAIT_OBJECT_0};
    use windows::Win32::Security::{
        DuplicateTokenEx, GetTokenInformation, ImpersonateLoggedOnUser, RevertToSelf,
        SecurityImpersonation, SetTokenInformation, TOKEN_ALL_ACCESS, TOKEN_ELEVATION,
        TOKEN_LINKED_TOKEN, TOKEN_QUERY, TokenElevation, TokenLinkedToken, TokenPrimary,
        TokenSessionId,
    };
    use windows::Win32::System::Console::{
        COORD, ClosePseudoConsole, CreatePseudoConsole, HPCON, ResizePseudoConsole,
    };
    use windows::Win32::System::Environment::{CreateEnvironmentBlock, DestroyEnvironmentBlock};
    use windows::Win32::System::Pipes::CreatePipe;
    use windows::Win32::System::RemoteDesktop::{
        ProcessIdToSessionId, WTSGetActiveConsoleSessionId, WTSQueryUserToken,
    };
    use windows::Win32::System::Threading::{
        CREATE_UNICODE_ENVIRONMENT, CreateProcessAsUserW, CreateProcessW,
        DeleteProcThreadAttributeList, EXTENDED_STARTUPINFO_PRESENT, GetCurrentProcess,
        GetCurrentProcessId, GetExitCodeProcess, InitializeProcThreadAttributeList,
        LPPROC_THREAD_ATTRIBUTE_LIST, OpenProcessToken, PROC_THREAD_ATTRIBUTE_PSEUDOCONSOLE,
        PROCESS_INFORMATION, STARTUPINFOEXW, STARTUPINFOW, TerminateProcess,
        UpdateProcThreadAttribute, WaitForSingleObject,
    };
    use windows::core::{HSTRING, PCWSTR, PWSTR};

    use super::{READ_CHUNK, send_term};

    pub(super) struct OwnedHandle(pub HANDLE);
    unsafe impl Send for OwnedHandle {}
    unsafe impl Sync for OwnedHandle {}
    impl Drop for OwnedHandle {
        fn drop(&mut self) {
            if !self.0.is_invalid() {
                unsafe {
                    let _ = CloseHandle(self.0);
                }
            }
        }
    }

    fn is_token_elevated(tok: HANDLE) -> bool {
        let mut elev = TOKEN_ELEVATION::default();
        let mut ret = 0u32;
        let ok = unsafe {
            GetTokenInformation(
                tok,
                TokenElevation,
                Some((&mut elev as *mut TOKEN_ELEVATION).cast()),
                std::mem::size_of::<TOKEN_ELEVATION>() as u32,
                &mut ret,
            )
        };
        ok.is_ok() && elev.TokenIsElevated != 0
    }

    fn duplicate_primary(tok: HANDLE, session_id: Option<u32>) -> Result<OwnedHandle, String> {
        let mut primary = HANDLE::default();
        unsafe {
            DuplicateTokenEx(
                tok,
                TOKEN_ALL_ACCESS,
                None,
                SecurityImpersonation,
                TokenPrimary,
                &mut primary,
            )
            .map_err(|e| format!("DuplicateTokenEx: {e}"))?;
            let owned = OwnedHandle(primary);
            if let Some(sid) = session_id {
                let _ = SetTokenInformation(
                    owned.0,
                    TokenSessionId,
                    (&sid as *const u32).cast(),
                    std::mem::size_of::<u32>() as u32,
                );
            }
            Ok(owned)
        }
    }

    /// 解析终端子进程的启动令牌：
    /// * `want_admin == false`（默认）：在服务 `--agent` 态下提取当前控制台登录用户的标准权限令牌（`WTSQueryUserToken`），
    ///   加载用户自己的 `USERPROFILE` / `PATH` / SSH 密钥环境，绝不误落入 `systemprofile`；
    /// * `want_admin == true`（点击 `+ 管理员终端`）：通过 `TokenLinkedToken` 直接取出该登录用户的管理员提权令牌
    ///   （`High Mandatory Level`），既保留用户自己的目录与开发环境，又拥有完整管理员权限，且全程无需弹出 UAC 确认框！
    fn resolve_launch_token(want_admin: bool) -> Result<(Option<OwnedHandle>, bool), String> {
        if crate::winsvc::is_agent() {
            let mut sid = 0u32;
            let got_sid = unsafe { ProcessIdToSessionId(GetCurrentProcessId(), &mut sid) }.is_ok()
                && sid != 0
                && sid != 0xFFFF_FFFF;
            if !got_sid {
                sid = unsafe { WTSGetActiveConsoleSessionId() };
            }

            if sid != 0 && sid != 0xFFFF_FFFF {
                let mut user_tok = HANDLE::default();
                if unsafe { WTSQueryUserToken(sid, &mut user_tok) }.is_ok() {
                    let user_tok = OwnedHandle(user_tok);
                    let user_elevated = is_token_elevated(user_tok.0);
                    if !want_admin {
                        let primary = duplicate_primary(user_tok.0, Some(sid))?;
                        return Ok((Some(primary), user_elevated));
                    }
                    if user_elevated {
                        let primary = duplicate_primary(user_tok.0, Some(sid))?;
                        return Ok((Some(primary), true));
                    }
                    let mut linked = TOKEN_LINKED_TOKEN::default();
                    let mut ret = 0u32;
                    let has_linked = unsafe {
                        GetTokenInformation(
                            user_tok.0,
                            TokenLinkedToken,
                            Some((&mut linked as *mut TOKEN_LINKED_TOKEN).cast()),
                            std::mem::size_of::<TOKEN_LINKED_TOKEN>() as u32,
                            &mut ret,
                        )
                    }
                    .is_ok()
                        && !linked.LinkedToken.is_invalid();
                    if has_linked {
                        let linked_owned = OwnedHandle(linked.LinkedToken);
                        let primary = duplicate_primary(linked_owned.0, Some(sid))?;
                        return Ok((Some(primary), true));
                    }
                }
            }
            // 未登录桌面（锁屏登录前）或标准账号无 LinkedToken 时：管理员模式回退当前 SYSTEM 令牌
            if want_admin {
                return Ok((None, true));
            }
            return Ok((None, true));
        }

        // 便携/开发直跑模式（非系统服务态）
        let mut cur_tok = HANDLE::default();
        let elevated = unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut cur_tok) }
            .is_ok()
            && {
                let owned = OwnedHandle(cur_tok);
                is_token_elevated(owned.0)
            };
        if want_admin && !elevated {
            return Err(
                "当前 Windows 被控端未以系统服务运行，无法免弹窗直接提权；请安装服务版或以管理员运行 Airhand"
                    .into(),
            );
        }
        Ok((None, elevated))
    }

    struct UserEnv {
        block_utf16: Vec<u16>,
        user_profile: Option<PathBuf>,
        path_var: Option<String>,
    }

    fn build_user_env(token: Option<HANDLE>) -> Option<UserEnv> {
        let tok = token?;
        let mut raw_ptr: *mut core::ffi::c_void = std::ptr::null_mut();
        unsafe {
            CreateEnvironmentBlock(&mut raw_ptr, Some(tok), false).ok()?;
        }
        if raw_ptr.is_null() {
            return None;
        }
        let mut entries: Vec<String> = Vec::new();
        let mut user_profile = None;
        let mut path_var = None;
        unsafe {
            let mut p = raw_ptr.cast::<u16>();
            while *p != 0 {
                let mut len = 0usize;
                while *p.add(len) != 0 {
                    len += 1;
                }
                let slice = std::slice::from_raw_parts(p, len);
                let entry = String::from_utf16_lossy(slice);
                if let Some((k, v)) = entry.split_once('=') {
                    if k.eq_ignore_ascii_case("USERPROFILE") && !v.is_empty() {
                        let pb = PathBuf::from(v);
                        if pb.is_dir() {
                            user_profile = Some(pb);
                        }
                    } else if k.eq_ignore_ascii_case("PATH") {
                        path_var = Some(v.to_string());
                    }
                }
                if !entry.to_ascii_uppercase().starts_with("TERM=")
                    && !entry.to_ascii_uppercase().starts_with("COLORTERM=")
                {
                    entries.push(entry);
                }
                p = p.add(len + 1);
            }
            let _ = DestroyEnvironmentBlock(raw_ptr);
        }
        entries.push("TERM=xterm-256color".into());
        entries.push("COLORTERM=truecolor".into());

        let mut block_utf16 = Vec::new();
        for e in entries {
            block_utf16.extend(e.encode_utf16());
            block_utf16.push(0);
        }
        block_utf16.push(0);
        Some(UserEnv {
            block_utf16,
            user_profile,
            path_var,
        })
    }

    fn find_pwsh(path_var: Option<&str>) -> Option<PathBuf> {
        for base_env in ["ProgramFiles", "ProgramW6432"] {
            if let Some(base) = std::env::var_os(base_env) {
                let p = PathBuf::from(base).join(r"PowerShell\7\pwsh.exe");
                if p.is_file() {
                    return Some(p);
                }
            }
        }
        let p_default = PathBuf::from(r"C:\Program Files\PowerShell\7\pwsh.exe");
        if p_default.is_file() {
            return Some(p_default);
        }
        if let Some(paths) = path_var {
            for dir in std::env::split_paths(paths) {
                let candidate = dir.join("pwsh.exe");
                if candidate.is_file() {
                    return Some(candidate);
                }
            }
        }
        if let Some(sys_paths) = std::env::var_os("PATH") {
            for dir in std::env::split_paths(&sys_paths) {
                let candidate = dir.join("pwsh.exe");
                if candidate.is_file() {
                    return Some(candidate);
                }
            }
        }
        None
    }

    fn win_powershell_path() -> PathBuf {
        let sys_root = std::env::var_os("SystemRoot")
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from(r"C:\Windows"));
        let p = sys_root.join(r"System32\WindowsPowerShell\v1.0\powershell.exe");
        if p.is_file() {
            p
        } else {
            PathBuf::from("powershell.exe")
        }
    }

    fn win_cmd_path() -> PathBuf {
        let sys_root = std::env::var_os("SystemRoot")
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from(r"C:\Windows"));
        let p = sys_root.join(r"System32\cmd.exe");
        if p.is_file() {
            p
        } else {
            PathBuf::from("cmd.exe")
        }
    }

    fn resolve_windows_shell(
        requested: Option<&str>,
        path_var: Option<&str>,
    ) -> Result<(PathBuf, String, String), String> {
        const PS_UTF8_INIT: &str = "-NoLogo -NoExit -Command \"chcp.com 65001 >$null; $OutputEncoding=[Console]::InputEncoding=[Console]::OutputEncoding=[System.Text.UTF8Encoding]::new($false)\"";
        let key = requested.map(str::trim).unwrap_or("auto").to_ascii_lowercase();
        match key.as_str() {
            "cmd" | "cmd.exe" => {
                let exe = win_cmd_path();
                Ok((exe, "cmd.exe".into(), "/K \"chcp 65001 >nul\"".into()))
            }
            "powershell" | "powershell.exe" => {
                let exe = win_powershell_path();
                Ok((exe, "powershell.exe".into(), PS_UTF8_INIT.into()))
            }
            "pwsh" | "pwsh.exe" => {
                if let Some(exe) = find_pwsh(path_var) {
                    Ok((exe, "pwsh.exe".into(), PS_UTF8_INIT.into()))
                } else {
                    Err("未在远端 Windows 检测到 PowerShell 7 (pwsh.exe)，请改选 Windows PowerShell 或 CMD".into())
                }
            }
            _ => {
                if let Some(exe) = find_pwsh(path_var) {
                    Ok((exe, "pwsh.exe".into(), PS_UTF8_INIT.into()))
                } else {
                    let exe = win_powershell_path();
                    Ok((exe, "powershell.exe".into(), PS_UTF8_INIT.into()))
                }
            }
        }
    }

    pub(super) struct WinConPty {
        hpc: Mutex<Option<HPCON>>,
        process: Arc<Mutex<Option<OwnedHandle>>>,
        input_tx: Option<SyncSender<Vec<u8>>>,
        stop: Arc<AtomicBool>,
    }

    impl WinConPty {
        #[allow(clippy::too_many_arguments)]
        pub fn spawn(
            session_id: u64,
            term_id: u32,
            cols: u16,
            rows: u16,
            requested_cwd: Option<&Path>,
            requested_shell: Option<&str>,
            want_admin: bool,
            out: Outbox,
        ) -> Result<(Self, String, bool), String> {
            let (launch_tok, actual_admin) = resolve_launch_token(want_admin)?;
            let user_env = build_user_env(launch_tok.as_ref().map(|h| h.0));
            let (exe_path, shell_label, extra_args) = resolve_windows_shell(
                requested_shell,
                user_env.as_ref().and_then(|e| e.path_var.as_deref()),
            )?;

            let effective_cwd = requested_cwd
                .filter(|p| p.is_dir())
                .map(Path::to_path_buf)
                .or_else(|| user_env.as_ref().and_then(|e| e.user_profile.clone()))
                .or_else(|| super::resolve_cwd(None));

            let mut pty_in_read = HANDLE::default();
            let mut app_in_write = HANDLE::default();
            let mut app_out_read = HANDLE::default();
            let mut pty_out_write = HANDLE::default();

            unsafe {
                CreatePipe(&mut pty_in_read, &mut app_in_write, None, 0)
                    .map_err(|e| format!("CreatePipe(in): {e}"))?;
                if let Err(e) = CreatePipe(&mut app_out_read, &mut pty_out_write, None, 0) {
                    let _ = CloseHandle(pty_in_read);
                    let _ = CloseHandle(app_in_write);
                    return Err(format!("CreatePipe(out): {e}"));
                }
            }
            let pty_in_read = OwnedHandle(pty_in_read);
            let pty_out_write = OwnedHandle(pty_out_write);
            let mut writer = unsafe { File::from_raw_handle(app_in_write.0 as RawHandle) };
            let mut reader = unsafe { File::from_raw_handle(app_out_read.0 as RawHandle) };

            let size = COORD {
                X: cols as i16,
                Y: rows as i16,
            };
            let hpc = unsafe {
                let mut impersonated = false;
                if let Some(tok) = &launch_tok
                    && ImpersonateLoggedOnUser(tok.0).is_ok()
                {
                    impersonated = true;
                }
                let first = CreatePseudoConsole(size, pty_in_read.0, pty_out_write.0, 0);
                if impersonated {
                    let _ = RevertToSelf();
                }
                match first {
                    Ok(h) => h,
                    Err(_) if impersonated => {
                        CreatePseudoConsole(size, pty_in_read.0, pty_out_write.0, 0)
                            .map_err(|e| format!("CreatePseudoConsole: {e}"))?
                    }
                    Err(e) => return Err(format!("CreatePseudoConsole: {e}")),
                }
            };
            // ConHost 已在 CreatePseudoConsole 内部复制了子端句柄，立即释放父进程持有的副本以便进程退出时收到 EOF
            drop(pty_in_read);
            drop(pty_out_write);

            let mut attr_size = 0usize;
            unsafe {
                let _ = InitializeProcThreadAttributeList(None, 1, None, &mut attr_size);
            }
            if attr_size == 0 {
                unsafe { ClosePseudoConsole(hpc) };
                return Err("InitializeProcThreadAttributeList returned 0 size".into());
            }
            let mut attr_buf = vec![0u8; attr_size];
            let attr_list = LPPROC_THREAD_ATTRIBUTE_LIST(attr_buf.as_mut_ptr().cast());
            if let Err(e) =
                unsafe { InitializeProcThreadAttributeList(Some(attr_list), 1, None, &mut attr_size) }
            {
                unsafe { ClosePseudoConsole(hpc) };
                return Err(format!("InitializeProcThreadAttributeList: {e}"));
            }
            if let Err(e) = unsafe {
                UpdateProcThreadAttribute(
                    attr_list,
                    0,
                    PROC_THREAD_ATTRIBUTE_PSEUDOCONSOLE as usize,
                    Some(hpc.0 as *const core::ffi::c_void),
                    std::mem::size_of::<HPCON>(),
                    None,
                    None,
                )
            } {
                unsafe {
                    DeleteProcThreadAttributeList(attr_list);
                    ClosePseudoConsole(hpc);
                }
                return Err(format!("UpdateProcThreadAttribute(PSEUDOCONSOLE): {e}"));
            }

            let mut desktop: Vec<u16> = "winsta0\\default".encode_utf16().chain([0]).collect();
            let si_ex = STARTUPINFOEXW {
                StartupInfo: STARTUPINFOW {
                    cb: std::mem::size_of::<STARTUPINFOEXW>() as u32,
                    lpDesktop: PWSTR(desktop.as_mut_ptr()),
                    ..Default::default()
                },
                lpAttributeList: attr_list,
            };

            let mut cmd_line: Vec<u16> = format!("\"{}\" {}", exe_path.display(), extra_args)
                .encode_utf16()
                .chain([0])
                .collect();
            let cwd_h = effective_cwd
                .as_ref()
                .map(|p| HSTRING::from(p.as_os_str()));
            let cwd_pcwstr = cwd_h
                .as_ref()
                .map(|h| PCWSTR(h.as_ptr()))
                .unwrap_or(PCWSTR::null());
            let env_ptr = user_env
                .as_ref()
                .map(|e| e.block_utf16.as_ptr().cast::<core::ffi::c_void>());
            let flags = if env_ptr.is_some() {
                EXTENDED_STARTUPINFO_PRESENT | CREATE_UNICODE_ENVIRONMENT
            } else {
                EXTENDED_STARTUPINFO_PRESENT
            };

            let mut pi = PROCESS_INFORMATION::default();
            let spawn_res = unsafe {
                if let Some(tok) = &launch_tok {
                    CreateProcessAsUserW(
                        Some(tok.0),
                        PCWSTR::null(),
                        Some(PWSTR(cmd_line.as_mut_ptr())),
                        None,
                        None,
                        false,
                        flags,
                        env_ptr,
                        cwd_pcwstr,
                        &si_ex.StartupInfo,
                        &mut pi,
                    )
                } else {
                    CreateProcessW(
                        PCWSTR::null(),
                        Some(PWSTR(cmd_line.as_mut_ptr())),
                        None,
                        None,
                        false,
                        flags,
                        env_ptr,
                        cwd_pcwstr,
                        &si_ex.StartupInfo,
                        &mut pi,
                    )
                }
            };
            unsafe {
                DeleteProcThreadAttributeList(attr_list);
            }
            if let Err(e) = spawn_res {
                unsafe { ClosePseudoConsole(hpc) };
                return Err(format!("can't spawn {shell_label}: {e}"));
            }
            unsafe {
                let _ = CloseHandle(pi.hThread);
            }

            let proc_shared = Arc::new(Mutex::new(Some(OwnedHandle(pi.hProcess))));
            let stop = Arc::new(AtomicBool::new(false));

            let (input_tx, input_rx) = mpsc::sync_channel::<Vec<u8>>(64);
            let in_stop = stop.clone();
            let _ = std::thread::Builder::new()
                .name(format!("airhand-conpty-in-{session_id}-{term_id}"))
                .spawn(move || {
                    while let Ok(chunk) = input_rx.recv() {
                        if in_stop.load(Ordering::Acquire) {
                            break;
                        }
                        if writer.write_all(&chunk).is_err() || writer.flush().is_err() {
                            break;
                        }
                    }
                });

            let rd_stop = stop.clone();
            let rd_out = out.clone();
            let _ = std::thread::Builder::new()
                .name(format!("airhand-conpty-out-{session_id}-{term_id}"))
                .spawn(move || {
                    let mut buf = vec![0u8; READ_CHUNK];
                    while let Ok(n) = reader.read(&mut buf) {
                        if n == 0 || rd_stop.load(Ordering::Acquire) {
                            break;
                        }
                        if !send_term(
                            &rd_out,
                            &rd_stop,
                            TermHostMsg::Output {
                                term_id,
                                data: buf[..n].to_vec(),
                            },
                        ) {
                            break;
                        }
                    }
                });

            let wait_proc = proc_shared.clone();
            let wait_stop = stop.clone();
            let _ = std::thread::Builder::new()
                .name(format!("airhand-conpty-wait-{session_id}-{term_id}"))
                .spawn(move || {
                    loop {
                        if wait_stop.load(Ordering::Acquire) {
                            return;
                        }
                        let raw = {
                            let g = wait_proc.lock().unwrap();
                            g.as_ref().map(|h| h.0.0 as usize)
                        };
                        let Some(raw_h) = raw else {
                            return;
                        };
                        let h = HANDLE(raw_h as *mut core::ffi::c_void);
                        let done = unsafe { WaitForSingleObject(h, 120) == WAIT_OBJECT_0 };
                        if done {
                            let mut code = 0u32;
                            unsafe {
                                let _ = GetExitCodeProcess(h, &mut code);
                            }
                            let _ = wait_proc.lock().unwrap().take();
                            let _ = send_term(
                                &out,
                                &wait_stop,
                                TermHostMsg::Exited {
                                    term_id,
                                    exit_code: Some(code as i32),
                                },
                            );
                            return;
                        }
                    }
                });

            Ok((
                Self {
                    hpc: Mutex::new(Some(hpc)),
                    process: proc_shared,
                    input_tx: Some(input_tx),
                    stop,
                },
                shell_label,
                actual_admin,
            ))
        }

        pub fn write_input(&self, data: Vec<u8>) {
            if let Some(tx) = &self.input_tx {
                let _ = tx.try_send(data);
            }
        }

        pub fn resize(&self, cols: u16, rows: u16) {
            if let Some(hpc) = *self.hpc.lock().unwrap() {
                unsafe {
                    let _ = ResizePseudoConsole(
                        hpc,
                        COORD {
                            X: cols as i16,
                            Y: rows as i16,
                        },
                    );
                }
            }
        }
    }

    impl Drop for WinConPty {
        fn drop(&mut self) {
            self.stop.store(true, Ordering::Release);
            self.input_tx.take();
            let hpc = self.hpc.lock().unwrap().take();
            let proc = self.process.lock().unwrap().take();
            let _ = std::thread::Builder::new()
                .name("airhand-conpty-reap".into())
                .spawn(move || {
                    if let Some(h) = hpc {
                        unsafe {
                            ClosePseudoConsole(h);
                        }
                    }
                    if let Some(p) = proc {
                        unsafe {
                            if WaitForSingleObject(p.0, 150) != WAIT_OBJECT_0 {
                                let _ = TerminateProcess(p.0, 0);
                            }
                        }
                    }
                });
        }
    }
}

#[cfg(windows)]
struct ActiveTerm(win_pty::WinConPty);

#[cfg(windows)]
impl ActiveTerm {
    #[allow(clippy::too_many_arguments)]
    fn spawn(
        session_id: u64,
        term_id: u32,
        cols: u16,
        rows: u16,
        cwd: Option<&Path>,
        requested_shell: Option<&str>,
        want_admin: bool,
        out: Outbox,
    ) -> Result<(Self, String, bool), String> {
        let (pty, shell, admin) = win_pty::WinConPty::spawn(
            session_id,
            term_id,
            cols,
            rows,
            cwd,
            requested_shell,
            want_admin,
            out,
        )?;
        Ok((Self(pty), shell, admin))
    }

    fn write_input(&self, data: Vec<u8>) {
        self.0.write_input(data);
    }

    fn resize(&self, cols: u16, rows: u16) {
        self.0.resize(cols, rows);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use airhand_proto::framing;

    fn decode_msg(frame: &[u8]) -> HostMsg {
        airhand_proto::minicbor::decode(&frame[framing::PREFIX..]).unwrap()
    }

    #[tokio::test]
    async fn headless_pty_executes_command_and_closes_cleanly() {
        let (out, mut ctrl_rx, mut bulk_rx) = airhand_link::host::queue::channel();
        let mut terms = SessionTerms::new(42, out);

        // 只读模式下必须拒绝打开终端
        terms.handle(
            TermCtrlMsg::Open {
                term_id: 9,
                cols: 80,
                rows: 24,
                cwd: None,
                shell: None,
                admin: false,
            },
            true,
        );
        let denied = ctrl_rx.recv().await.unwrap();
        assert!(matches!(
            decode_msg(&denied),
            HostMsg::Term(Some(TermHostMsg::Opened {
                term_id: 9,
                ok: false,
                ..
            }))
        ));

        // 正常打开终端并执行命令
        terms.handle(
            TermCtrlMsg::Open {
                term_id: 1,
                cols: 80,
                rows: 24,
                cwd: None,
                shell: Some("sh".into()),
                admin: false,
            },
            false,
        );
        let opened = ctrl_rx.recv().await.unwrap();
        assert!(matches!(
            decode_msg(&opened),
            HostMsg::Term(Some(TermHostMsg::Opened {
                term_id: 1,
                ok: true,
                ..
            }))
        ));

        terms.handle(
            TermCtrlMsg::Resize {
                term_id: 1,
                cols: 120,
                rows: 36,
            },
            false,
        );
        terms.handle(
            TermCtrlMsg::Input {
                term_id: 1,
                data: b"echo AIRHAND_PTY_040_OK\n".to_vec(),
            },
            false,
        );

        let mut collected = String::new();
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        while tokio::time::Instant::now() < deadline {
            if let Ok(Some(item)) =
                tokio::time::timeout(Duration::from_millis(250), bulk_rx.recv()).await
                && let HostMsg::Term(Some(TermHostMsg::Output { term_id: 1, data })) =
                    decode_msg(&item)
            {
                collected.push_str(&String::from_utf8_lossy(&data));
                if collected.contains("AIRHAND_PTY_040_OK") {
                    break;
                }
            }
        }
        assert!(
            collected.contains("AIRHAND_PTY_040_OK"),
            "unexpected terminal output: {collected:?}"
        );

        terms.handle(TermCtrlMsg::Close { term_id: 1 }, false);
    }
}
