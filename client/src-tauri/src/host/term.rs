//! 被控端免亮屏交互式加密终端（Headless PTY / Shell）：
//!
//! * **macOS / Linux**：使用 `libc::openpty` 创建真实内核伪终端（支持 `xterm-256color`、`truecolor`、
//!   `vim`/`htop`/`tmux`、Tab 补全、Ctrl+C 与 `TIOCSWINSZ` 动态窗口缩放），无需点亮物理显示器；
//! * **Windows**：使用无窗口管道式 `powershell.exe`（UTF-8 输入输出 + 交互式回显与退格行编辑），息屏或锁屏下均可运行；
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
            } => {
                if read_only {
                    let _ = self.out.send(&HostMsg::Term(Some(TermHostMsg::Opened {
                        term_id,
                        ok: false,
                        shell: String::new(),
                        detail: Some("session is in view-only / read-only mode".into()),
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
                    self.out.clone(),
                ) {
                    Ok((term, shell)) => {
                        let _ = self.out.send(&HostMsg::Term(Some(TermHostMsg::Opened {
                            term_id,
                            ok: true,
                            shell,
                            detail: None,
                        })));
                        self.terms.insert(term_id, term);
                    }
                    Err(detail) => {
                        let _ = self.out.send(&HostMsg::Term(Some(TermHostMsg::Opened {
                            term_id,
                            ok: false,
                            shell: String::new(),
                            detail: Some(detail),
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
fn pick_unix_shell() -> String {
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
    fn spawn(
        session_id: u64,
        term_id: u32,
        cols: u16,
        rows: u16,
        cwd: Option<&Path>,
        out: Outbox,
    ) -> Result<(Self, String), String> {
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

        let shell = pick_unix_shell();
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

        Ok((
            Self {
                master,
                pid,
                input_tx: Some(input_tx),
                stop,
            },
            shell,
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

// ───────────────────────────── Windows 免亮屏 PowerShell 实现 ─────────────────────────────

#[cfg(windows)]
struct ActiveTerm {
    input_tx: Option<SyncSender<Vec<u8>>>,
    stop: Arc<AtomicBool>,
    child: Arc<std::sync::Mutex<Option<std::process::Child>>>,
}

#[cfg(windows)]
impl ActiveTerm {
    fn spawn(
        session_id: u64,
        term_id: u32,
        _cols: u16,
        _rows: u16,
        cwd: Option<&Path>,
        out: Outbox,
    ) -> Result<(Self, String), String> {
        use std::io::{Read, Write};
        use std::os::windows::process::CommandExt;
        use std::process::{Command, Stdio};

        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        let shell = "powershell.exe".to_string();
        let mut cmd = Command::new(&shell);
        cmd.args([
            "-NoLogo",
            "-NoExit",
            "-Command",
            "chcp.com 65001 >$null; $OutputEncoding=[Console]::InputEncoding=[Console]::OutputEncoding=[System.Text.UTF8Encoding]::new($false); prompt | Out-Null",
        ])
        .creation_flags(CREATE_NO_WINDOW)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
        if let Some(dir) = cwd {
            cmd.current_dir(dir);
        }

        let mut child = cmd
            .spawn()
            .map_err(|e| format!("can't spawn powershell.exe: {e}"))?;
        let mut stdin = child
            .stdin
            .take()
            .ok_or_else(|| "missing child stdin".to_string())?;
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| "missing child stdout".to_string())?;
        let stderr = child
            .stderr
            .take()
            .ok_or_else(|| "missing child stderr".to_string())?;

        let stop = Arc::new(AtomicBool::new(false));
        let shared_child = Arc::new(std::sync::Mutex::new(Some(child)));

        let (input_tx, input_rx) = mpsc::sync_channel::<Vec<u8>>(64);
        let in_stop = stop.clone();
        let echo_out = out.clone();
        let _ = std::thread::Builder::new()
            .name(format!("airhand-ps-in-{session_id}-{term_id}"))
            .spawn(move || {
                // 管道模式下提供本地行缓冲回显与退格编辑，让单字符按键体验与原生终端一致
                let mut line = String::new();
                while let Ok(chunk) = input_rx.recv() {
                    if in_stop.load(Ordering::Acquire) {
                        break;
                    }
                    let text = String::from_utf8_lossy(&chunk);
                    let mut echo = Vec::new();
                    for ch in text.chars() {
                        match ch {
                            '\r' | '\n' => {
                                echo.extend_from_slice(b"\r\n");
                                line.push_str("\r\n");
                                let bytes = std::mem::take(&mut line);
                                if !echo.is_empty() {
                                    let _ = send_term(
                                        &echo_out,
                                        &in_stop,
                                        TermHostMsg::Output {
                                            term_id,
                                            data: std::mem::take(&mut echo),
                                        },
                                    );
                                }
                                if stdin.write_all(bytes.as_bytes()).is_err()
                                    || stdin.flush().is_err()
                                {
                                    return;
                                }
                            }
                            '\u{7f}' | '\u{08}' => {
                                if line.pop().is_some() {
                                    echo.extend_from_slice(b"\x08 \x08");
                                }
                            }
                            '\u{03}' => {
                                line.clear();
                                echo.extend_from_slice(b"^C\r\n");
                                let _ = stdin.write_all(b"\r\n");
                                let _ = stdin.flush();
                            }
                            c if !c.is_control() || c == '\t' => {
                                let mut b = [0u8; 4];
                                let s = c.encode_utf8(&mut b);
                                line.push(c);
                                echo.extend_from_slice(s.as_bytes());
                            }
                            _ => {}
                        }
                    }
                    if !echo.is_empty() {
                        let _ = send_term(
                            &echo_out,
                            &in_stop,
                            TermHostMsg::Output {
                                term_id,
                                data: echo,
                            },
                        );
                    }
                }
            });

        let pump = |mut reader: Box<dyn Read + Send>, label: &str| {
            let rd_stop = stop.clone();
            let rd_out = out.clone();
            let _ = std::thread::Builder::new()
                .name(format!("airhand-ps-{label}-{session_id}-{term_id}"))
                .spawn(move || {
                    let mut buf = vec![0u8; READ_CHUNK];
                    while let Ok(n) = reader.read(&mut buf) {
                        if n == 0 || rd_stop.load(Ordering::Acquire) {
                            break;
                        }
                        // 把裸 \n 规范化为 \r\n 以便前端终端光标归位
                        let mut norm = Vec::with_capacity(n + 16);
                        let mut prev = 0u8;
                        for &b in &buf[..n] {
                            if b == b'\n' && prev != b'\r' {
                                norm.push(b'\r');
                            }
                            norm.push(b);
                            prev = b;
                        }
                        if !send_term(&rd_out, &rd_stop, TermHostMsg::Output { term_id, data: norm })
                        {
                            break;
                        }
                    }
                });
        };
        pump(Box::new(stdout), "out");
        pump(Box::new(stderr), "err");

        let wait_child = shared_child.clone();
        let wait_stop = stop.clone();
        let _ = std::thread::Builder::new()
            .name(format!("airhand-ps-wait-{session_id}-{term_id}"))
            .spawn(move || {
                loop {
                    if wait_stop.load(Ordering::Acquire) {
                        return;
                    }
                    let exited = {
                        let mut g = wait_child.lock().unwrap();
                        match g.as_mut().and_then(|c| c.try_wait().ok()).flatten() {
                            Some(status) => {
                                *g = None;
                                Some(status.code())
                            }
                            None => None,
                        }
                    };
                    if let Some(code) = exited {
                        let _ = send_term(
                            &out,
                            &wait_stop,
                            TermHostMsg::Exited {
                                term_id,
                                exit_code: code,
                            },
                        );
                        return;
                    }
                    std::thread::sleep(Duration::from_millis(120));
                }
            });

        Ok((
            Self {
                input_tx: Some(input_tx),
                stop,
                child: shared_child,
            },
            shell,
        ))
    }

    fn write_input(&self, data: Vec<u8>) {
        if let Some(tx) = &self.input_tx {
            let _ = tx.try_send(data);
        }
    }

    fn resize(&self, _cols: u16, _rows: u16) {}
}

#[cfg(windows)]
impl Drop for ActiveTerm {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        self.input_tx.take();
        if let Some(mut c) = self.child.lock().unwrap().take() {
            let _ = c.kill();
            let _ = c.wait();
        }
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
