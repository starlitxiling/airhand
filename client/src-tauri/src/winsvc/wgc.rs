//! Windows 服务态（`--agent`，NT AUTHORITY\SYSTEM）下的单窗口 WGC 用户会话桥接。
//!
//! Windows 10/11 的 WinRT `Windows.Graphics.Capture` 依赖按交互登录用户 LUID 隔离的
//! `CaptureService`；在 `--agent` 的 `SYSTEM` 主令牌下调用 `GraphicsCaptureSession::IsSupported()`
//! 会返回 `ERROR_SERVICE_DOES_NOT_EXIST`（`0x80070424`）。
//!
//! 本模块仅在 `--agent` 真正采集某个用户窗口时，按当前登录用户令牌按需拉起无窗口子进程
//! `airhand.exe --wgc-helper`（若目标窗口本身已提权且用户有 UAC LinkedToken，则使用该用户的
//! 提权令牌以支持采集管理员窗口），经单实例单用户 SID + PID 严格校验的命名管道按需拉取帧：
//! * 拉取驱动（request/response），零帧队列堆积，复用 `WindowCapture` 与 `FramePool`；
//! * `--agent` 持有带 `JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE` 的匿名 Job Object，且子进程不继承句柄，
//!   任何崩溃/停服/卸载都能由内核立即清理干净，不留孤儿进程；
//! * 服务端全部使用 `OVERLAPPED` + `WaitForMultipleObjects([io_event, child_process])` 且超时或异常退出
//!   前必然执行 `CancelIoEx` + `GetOverlappedResult(..., true)` 等待内核撤回，杜绝栈/堆 UAF。

use std::ffi::c_void;
use std::fs::File;
use std::io::{Read, Write};
use std::os::windows::io::FromRawHandle;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

use airhand_proto::session::ApplicationState;
use anyhow::{Context, Result, bail, ensure};
use tracing::{debug, warn};
use windows::Graphics::SizeInt32;
use windows::Win32::Foundation::{
    CloseHandle, ERROR_IO_PENDING, ERROR_PIPE_CONNECTED, HANDLE, HLOCAL, LocalFree, WAIT_EVENT,
    WAIT_OBJECT_0, WAIT_TIMEOUT,
};
use windows::Win32::Security::Authorization::{
    ConvertSidToStringSidW, ConvertStringSecurityDescriptorToSecurityDescriptorW, SDDL_REVISION_1,
};
use windows::Win32::Security::{
    DuplicateTokenEx, GetTokenInformation, PSECURITY_DESCRIPTOR, SECURITY_ATTRIBUTES,
    SecurityImpersonation, SetTokenInformation, TOKEN_ALL_ACCESS, TOKEN_ELEVATION,
    TOKEN_LINKED_TOKEN, TOKEN_QUERY, TOKEN_USER, TokenElevation, TokenLinkedToken, TokenPrimary,
    TokenSessionId,
};
use windows::Win32::Storage::FileSystem::{
    CreateFileW, FILE_ATTRIBUTE_NORMAL, FILE_FLAG_FIRST_PIPE_INSTANCE, FILE_FLAG_OVERLAPPED,
    FILE_GENERIC_READ, FILE_SHARE_NONE, FILE_WRITE_DATA, OPEN_EXISTING, PIPE_ACCESS_DUPLEX,
    ReadFile, WriteFile,
};
use windows::Win32::System::Environment::{CreateEnvironmentBlock, DestroyEnvironmentBlock};
use windows::Win32::System::IO::{CancelIoEx, GetOverlappedResult, OVERLAPPED};
use windows::Win32::System::JobObjects::{
    AssignProcessToJobObject, CreateJobObjectW, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
    JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JobObjectExtendedLimitInformation,
    SetInformationJobObject,
};
use windows::Win32::System::Pipes::{
    ConnectNamedPipe, CreateNamedPipeW, DisconnectNamedPipe, GetNamedPipeClientProcessId,
    PIPE_READMODE_BYTE, PIPE_REJECT_REMOTE_CLIENTS, PIPE_TYPE_BYTE, PIPE_WAIT,
};
use windows::Win32::System::RemoteDesktop::{WTSGetActiveConsoleSessionId, WTSQueryUserToken};
use windows::Win32::System::Threading::{
    CREATE_NO_WINDOW, CREATE_UNICODE_ENVIRONMENT, CreateEventW, CreateProcessAsUserW,
    GetCurrentProcessId, OpenProcess, OpenProcessToken, PROCESS_INFORMATION,
    PROCESS_QUERY_LIMITED_INFORMATION, ResetEvent, STARTUPINFOW, TerminateProcess,
    WaitForMultipleObjects, WaitForSingleObject,
};
use windows::core::{HSTRING, PCWSTR, PWSTR};

use crate::host::capture::window::{self, Target, Window, WindowCapture};
use crate::host::capture::{CaptureUpdate, Capturer, FramePool};
use crate::host::desktop;

const PIPE_BUFFER_BYTES: u32 = 1 << 20;
const IO_CHUNK_BYTES: usize = 1 << 20;
const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
const READY_TIMEOUT: Duration = Duration::from_secs(5);
const FRAME_IO_MARGIN: Duration = Duration::from_secs(3);
const CHILD_EXIT_WAIT_MS: u32 = 500;
const MAX_ERROR_LEN: usize = 4096;
const MAX_HELPER_TIMEOUT_MS: u32 = 5000;

const OP_NEXT: u8 = 1;

const KIND_EMPTY: u8 = 0;
const KIND_FRAME: u8 = 1;
const KIND_CLOSED: u8 = 2;
const KIND_ERROR: u8 = 3;
const KIND_READY: u8 = 4;

static NEXT_PIPE_SEQ: AtomicU64 = AtomicU64::new(1);

// ───────────────────────────── RAII 资源守卫 ─────────────────────────────

struct OwnedHandle(HANDLE);

impl Drop for OwnedHandle {
    fn drop(&mut self) {
        if !self.0.is_invalid() {
            unsafe {
                let _ = CloseHandle(self.0);
            }
        }
    }
}

struct OwnedLocalAlloc(*mut c_void);

impl Drop for OwnedLocalAlloc {
    fn drop(&mut self) {
        if !self.0.is_null() {
            unsafe {
                let _ = LocalFree(Some(HLOCAL(self.0)));
            }
        }
    }
}

struct OwnedEnvBlock(*mut c_void);

impl Drop for OwnedEnvBlock {
    fn drop(&mut self) {
        if !self.0.is_null() {
            unsafe {
                let _ = DestroyEnvironmentBlock(self.0);
            }
        }
    }
}

struct JobHandle(HANDLE);

// Win32 Job Object 句柄本身可跨线程共享用于 AssignProcessToJobObject
unsafe impl Send for JobHandle {}
unsafe impl Sync for JobHandle {}

fn helper_job() -> Option<HANDLE> {
    static JOB: OnceLock<Option<JobHandle>> = OnceLock::new();
    JOB.get_or_init(|| unsafe {
        let Ok(job) = CreateJobObjectW(None, PCWSTR::null()) else {
            warn!("CreateJobObjectW for WGC helpers failed");
            return None;
        };
        let mut info = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
        info.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
        if let Err(e) = SetInformationJobObject(
            job,
            JobObjectExtendedLimitInformation,
            (&info as *const JOBOBJECT_EXTENDED_LIMIT_INFORMATION).cast(),
            size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
        ) {
            warn!("SetInformationJobObject(KILL_ON_JOB_CLOSE) failed: {e}");
            let _ = CloseHandle(job);
            return None;
        }
        Some(JobHandle(job))
    })
    .as_ref()
    .map(|j| j.0)
}

// ───────────────────────────── 帧头编解码 ─────────────────────────────

fn encode_req(op: u8, timeout_ms: u32) -> [u8; 5] {
    let mut buf = [0u8; 5];
    buf[0] = op;
    buf[1..5].copy_from_slice(&timeout_ms.to_le_bytes());
    buf
}

fn decode_req(buf: [u8; 5]) -> (u8, u32) {
    (buf[0], u32::from_le_bytes(buf[1..5].try_into().unwrap()))
}

fn encode_reply(kind: u8, a: u32, b: u32) -> [u8; 12] {
    let mut buf = [0u8; 12];
    buf[0] = kind;
    buf[4..8].copy_from_slice(&a.to_le_bytes());
    buf[8..12].copy_from_slice(&b.to_le_bytes());
    buf
}

fn decode_reply(buf: [u8; 12]) -> (u8, u32, u32) {
    (
        buf[0],
        u32::from_le_bytes(buf[4..8].try_into().unwrap()),
        u32::from_le_bytes(buf[8..12].try_into().unwrap()),
    )
}

fn truncate_utf8(s: &str, max_bytes: usize) -> &[u8] {
    let bytes = s.as_bytes();
    if bytes.len() <= max_bytes {
        return bytes;
    }
    let mut end = max_bytes;
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    &bytes[..end]
}

// ───────────────────────────── 令牌与安全描述符 ─────────────────────────────

fn is_token_elevated(tok: HANDLE) -> bool {
    let mut elev = TOKEN_ELEVATION::default();
    let mut ret = 0u32;
    unsafe {
        GetTokenInformation(
            tok,
            TokenElevation,
            Some((&mut elev as *mut TOKEN_ELEVATION).cast()),
            size_of::<TOKEN_ELEVATION>() as u32,
            &mut ret,
        )
        .is_ok()
            && elev.TokenIsElevated != 0
    }
}

fn process_is_elevated(pid: u32) -> bool {
    if pid == 0 {
        return false;
    }
    let Ok(proc_h) = (unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) }) else {
        return false;
    };
    let proc_h = OwnedHandle(proc_h);
    let mut tok = HANDLE::default();
    if unsafe { OpenProcessToken(proc_h.0, TOKEN_QUERY, &mut tok) }.is_err() {
        return false;
    }
    let tok = OwnedHandle(tok);
    is_token_elevated(tok.0)
}

fn token_user_sid_string(tok: HANDLE) -> Result<String> {
    let buf = super::ipc::token_user_buf(tok).context("GetTokenInformation(TokenUser)")?;
    let tu = unsafe { &*(buf.as_ptr().cast::<TOKEN_USER>()) };
    let mut raw = PWSTR::null();
    unsafe { ConvertSidToStringSidW(tu.User.Sid, &mut raw) }.context("ConvertSidToStringSidW")?;
    let _guard = OwnedLocalAlloc(raw.0.cast());
    let s = unsafe { raw.to_string() }.context("decode user SID string")?;
    ensure!(!s.is_empty(), "empty user SID");
    Ok(s)
}

fn duplicate_primary(tok: HANDLE, session_id: u32) -> Result<OwnedHandle> {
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
        .context("DuplicateTokenEx")?;
    }
    let owned = OwnedHandle(primary);
    // TokenLinkedToken 在 Windows 10/11 上可能带有 TokenSessionId == 0，必须显式回写目标控制台会话。
    unsafe {
        SetTokenInformation(
            owned.0,
            TokenSessionId,
            (&session_id as *const u32).cast(),
            size_of::<u32>() as u32,
        )
        .context("SetTokenInformation(TokenSessionId)")?;
    }
    Ok(owned)
}

/// 解析启动 `--wgc-helper` 的用户主令牌与精确用户 SID：
/// * 常规窗口仅使用标准登录用户令牌（最小权限且严格匹配交互会话 LUID）；
/// * 仅当目标窗口进程本身已提权且登录用户令牌未提权时，才尝试取 `TokenLinkedToken` 以捕获管理员窗口。
fn resolve_user_token(target_pid: u32) -> Result<(OwnedHandle, String)> {
    let mut session = super::ipc::my_session();
    if session == 0 || session == 0xFFFF_FFFF {
        session = unsafe { WTSGetActiveConsoleSessionId() };
    }
    ensure!(
        session != 0 && session != 0xFFFF_FFFF,
        "no active interactive console session"
    );

    let mut raw_tok = HANDLE::default();
    unsafe { WTSQueryUserToken(session, &mut raw_tok) }
        .context("WTSQueryUserToken (no interactive user logged in)")?;
    let user_tok = OwnedHandle(raw_tok);
    let user_sid = token_user_sid_string(user_tok.0)?;

    let want_elevated = process_is_elevated(target_pid) && !is_token_elevated(user_tok.0);
    if want_elevated {
        let mut linked = TOKEN_LINKED_TOKEN::default();
        let mut ret = 0u32;
        let ok = unsafe {
            GetTokenInformation(
                user_tok.0,
                TokenLinkedToken,
                Some((&mut linked as *mut TOKEN_LINKED_TOKEN).cast()),
                size_of::<TOKEN_LINKED_TOKEN>() as u32,
                &mut ret,
            )
            .is_ok()
                && !linked.LinkedToken.is_invalid()
        };
        if ok {
            let linked_owned = OwnedHandle(linked.LinkedToken);
            if let Ok(primary) = duplicate_primary(linked_owned.0, session) {
                return Ok((primary, user_sid));
            }
        }
    }

    let primary = duplicate_primary(user_tok.0, session)?;
    Ok((primary, user_sid))
}

fn create_secure_pipe(name: &str, user_sid: &str) -> Result<OwnedHandle> {
    // 仅允许 SYSTEM 全权与该精确登录用户读写数据（0x12019b 不含 FILE_CREATE_PIPE_INSTANCE）。
    let sddl = format!("D:P(A;;GA;;;SY)(A;;0x12019b;;;{user_sid})");
    let mut sd = PSECURITY_DESCRIPTOR::default();
    unsafe {
        ConvertStringSecurityDescriptorToSecurityDescriptorW(
            &HSTRING::from(sddl),
            SDDL_REVISION_1,
            &mut sd,
            None,
        )
        .context("ConvertStringSecurityDescriptorToSecurityDescriptorW")?;
    }
    let _sd_guard = OwnedLocalAlloc(sd.0);
    let sa = SECURITY_ATTRIBUTES {
        nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
        lpSecurityDescriptor: sd.0,
        bInheritHandle: false.into(),
    };
    let pipe = unsafe {
        CreateNamedPipeW(
            &HSTRING::from(name),
            PIPE_ACCESS_DUPLEX | FILE_FLAG_OVERLAPPED | FILE_FLAG_FIRST_PIPE_INSTANCE,
            PIPE_TYPE_BYTE | PIPE_READMODE_BYTE | PIPE_WAIT | PIPE_REJECT_REMOTE_CLIENTS,
            1,
            PIPE_BUFFER_BYTES,
            PIPE_BUFFER_BYTES,
            0,
            Some(&sa),
        )
    };
    ensure!(
        !pipe.is_invalid(),
        "CreateNamedPipeW failed: {}",
        std::io::Error::last_os_error()
    );
    Ok(OwnedHandle(pipe))
}

// ───────────────────────────── Overlapped I/O 安全原语 ─────────────────────────────

fn cancel_and_drain(pipe: HANDLE, ov: &OVERLAPPED) {
    unsafe {
        let _ = CancelIoEx(pipe, Some(ov));
        let mut transferred = 0u32;
        // 必须 bWait = true 等待内核彻底撤回 I/O，确保 ov 和数据缓冲释放前不再被 Npfs.sys 写入。
        let _ = GetOverlappedResult(pipe, ov, &mut transferred, true);
    }
}

fn remaining_ms(deadline: Instant) -> Result<u32> {
    let rem = deadline.saturating_duration_since(Instant::now());
    if rem.is_zero() {
        bail!("WGC helper pipe I/O timed out");
    }
    Ok(rem.as_millis().min(u32::MAX as u128 - 1) as u32)
}

fn wait_overlapped(pipe: HANDLE, child: HANDLE, event: HANDLE, ov: &OVERLAPPED, deadline: Instant) -> Result<u32> {
    let wait_ms = remaining_ms(deadline)?;
    let handles = [event, child];
    let w = unsafe { WaitForMultipleObjects(&handles, false, wait_ms) };
    if w == WAIT_OBJECT_0 {
        let mut transferred = 0u32;
        unsafe { GetOverlappedResult(pipe, ov, &mut transferred, true) }
            .context("GetOverlappedResult")?;
        return Ok(transferred);
    }
    cancel_and_drain(pipe, ov);
    if w == WAIT_EVENT(WAIT_OBJECT_0.0 + 1) {
        bail!("WGC helper process exited unexpectedly");
    }
    if w == WAIT_TIMEOUT {
        bail!("WGC helper pipe I/O timed out");
    }
    bail!("WaitForMultipleObjects failed: 0x{:08x}", w.0)
}

fn write_all_overlapped(
    pipe: HANDLE,
    child: HANDLE,
    event: HANDLE,
    mut buf: &[u8],
    deadline: Instant,
) -> Result<()> {
    while !buf.is_empty() {
        let chunk = &buf[..buf.len().min(IO_CHUNK_BYTES)];
        unsafe { ResetEvent(event) }.context("ResetEvent")?;
        let mut ov = OVERLAPPED {
            hEvent: event,
            ..Default::default()
        };
        let n = match unsafe { WriteFile(pipe, Some(chunk), None, Some(&mut ov)) } {
            Ok(()) => {
                let mut transferred = 0u32;
                unsafe { GetOverlappedResult(pipe, &ov, &mut transferred, true) }
                    .context("GetOverlappedResult(write)")?;
                transferred as usize
            }
            Err(e) if e.code() == ERROR_IO_PENDING.to_hresult() => {
                wait_overlapped(pipe, child, event, &ov, deadline)? as usize
            }
            Err(e) => return Err(e).context("WriteFile"),
        };
        ensure!(n > 0, "WGC helper pipe write returned 0 bytes");
        buf = &buf[n..];
    }
    Ok(())
}

fn read_exact_overlapped(
    pipe: HANDLE,
    child: HANDLE,
    event: HANDLE,
    mut buf: &mut [u8],
    deadline: Instant,
) -> Result<()> {
    while !buf.is_empty() {
        let len = buf.len().min(IO_CHUNK_BYTES);
        let chunk = &mut buf[..len];
        unsafe { ResetEvent(event) }.context("ResetEvent")?;
        let mut ov = OVERLAPPED {
            hEvent: event,
            ..Default::default()
        };
        let n = match unsafe { ReadFile(pipe, Some(chunk), None, Some(&mut ov)) } {
            Ok(()) => {
                let mut transferred = 0u32;
                unsafe { GetOverlappedResult(pipe, &ov, &mut transferred, true) }
                    .context("GetOverlappedResult(read)")?;
                transferred as usize
            }
            Err(e) if e.code() == ERROR_IO_PENDING.to_hresult() => {
                wait_overlapped(pipe, child, event, &ov, deadline)? as usize
            }
            Err(e) => return Err(e).context("ReadFile"),
        };
        ensure!(n > 0, "WGC helper pipe EOF");
        buf = &mut buf[n..];
    }
    Ok(())
}

// ───────────────────────────── --agent 侧桥接采集器 ─────────────────────────────

pub(crate) struct BridgedWindowCapture {
    target: Arc<Target>,
    pipe: Option<OwnedHandle>,
    event: OwnedHandle,
    child: OwnedHandle,
}

// 仅在单采集线程内部持有（由 capture_loop 独占）
unsafe impl Send for BridgedWindowCapture {}

impl BridgedWindowCapture {
    pub(crate) fn open(target: Arc<Target>) -> Result<Self> {
        if !desktop::user_desktop() {
            bail!("window is unavailable");
        }
        match target.state() {
            ApplicationState::Closed => {
                target.mark_closed();
                bail!("window is closed");
            }
            ApplicationState::Active
            | ApplicationState::Inactive
            | ApplicationState::Minimized => {}
            _ => bail!("window is unavailable"),
        }

        let (hwnd, pid, tid) = target.window.parts();
        let (primary_tok, user_sid) = resolve_user_token(pid)?;

        let seq = NEXT_PIPE_SEQ.fetch_add(1, Ordering::Relaxed);
        let pipe_name = format!(
            r"\\.\pipe\airhand-wgc-{}-{seq}",
            unsafe { GetCurrentProcessId() }
        );
        let pipe = create_secure_pipe(&pipe_name, &user_sid)?;
        let event = OwnedHandle(
            unsafe { CreateEventW(None, true, false, PCWSTR::null()) }
                .context("CreateEventW")?,
        );

        // 先挂上重叠 ConnectNamedPipe，避免子进程启动太快在监听前连失败。
        let mut connect_ov = OVERLAPPED {
            hEvent: event.0,
            ..Default::default()
        };
        let connect_pending = match unsafe { ConnectNamedPipe(pipe.0, Some(&mut connect_ov)) } {
            Ok(()) => false,
            Err(e) if e.code() == ERROR_PIPE_CONNECTED.to_hresult() => false,
            Err(e) if e.code() == ERROR_IO_PENDING.to_hresult() => true,
            Err(e) => return Err(e).context("ConnectNamedPipe"),
        };

        let exe = std::env::current_exe().context("current_exe")?;
        let dir = exe.parent().context("no executable directory")?;
        let mut cmd: Vec<u16> = format!(
            "\"{}\" --wgc-helper --pipe \"{}\" --hwnd {} --pid {} --tid {}",
            exe.display(),
            pipe_name,
            hwnd,
            pid,
            tid
        )
        .encode_utf16()
        .chain([0])
        .collect();
        let mut desk: Vec<u16> = "winsta0\\default".encode_utf16().chain([0]).collect();
        let si = STARTUPINFOW {
            cb: size_of::<STARTUPINFOW>() as u32,
            lpDesktop: PWSTR(desk.as_mut_ptr()),
            ..Default::default()
        };

        let mut env_raw: *mut c_void = std::ptr::null_mut();
        let env_guard = if unsafe { CreateEnvironmentBlock(&mut env_raw, Some(primary_tok.0), false) }
            .is_ok()
            && !env_raw.is_null()
        {
            Some(OwnedEnvBlock(env_raw))
        } else {
            None
        };
        let flags = if env_guard.is_some() {
            CREATE_NO_WINDOW | CREATE_UNICODE_ENVIRONMENT
        } else {
            CREATE_NO_WINDOW
        };

        let mut pi = PROCESS_INFORMATION::default();
        let spawn_res = unsafe {
            CreateProcessAsUserW(
                Some(primary_tok.0),
                &HSTRING::from(exe.as_os_str()),
                Some(PWSTR(cmd.as_mut_ptr())),
                None,
                None,
                false,
                flags,
                env_guard.as_ref().map(|e| e.0.cast_const()),
                &HSTRING::from(dir.as_os_str()),
                &si,
                &mut pi,
            )
        };
        if let Err(e) = spawn_res {
            if connect_pending {
                cancel_and_drain(pipe.0, &connect_ov);
            }
            return Err(e).context("CreateProcessAsUserW(--wgc-helper)");
        }
        let child = OwnedHandle(pi.hProcess);
        let _thread = OwnedHandle(pi.hThread);
        let child_pid = pi.dwProcessId;

        if let Some(job) = helper_job()
            && let Err(e) = unsafe { AssignProcessToJobObject(job, child.0) }
        {
            debug!("AssignProcessToJobObject(--wgc-helper) skipped: {e}");
        }

        if connect_pending {
            let connect_deadline = Instant::now() + CONNECT_TIMEOUT;
            if let Err(e) = wait_overlapped(pipe.0, child.0, event.0, &connect_ov, connect_deadline)
            {
                unsafe {
                    let _ = TerminateProcess(child.0, 1);
                }
                return Err(e.context("waiting for WGC helper pipe connection"));
            }
        }

        // 核验对端 PID 与刚拉起的子进程完全一致（child 句柄仍打开，PID 不可能被复用）。
        let mut client_pid = 0u32;
        if let Err(e) = unsafe { GetNamedPipeClientProcessId(pipe.0, &mut client_pid) }
            .context("GetNamedPipeClientProcessId")
            .and_then(|()| {
                ensure!(
                    client_pid == child_pid,
                    "unexpected WGC helper client PID {client_pid} != {child_pid}"
                );
                Ok(())
            })
        {
            unsafe {
                let _ = DisconnectNamedPipe(pipe.0);
                let _ = TerminateProcess(child.0, 1);
            }
            return Err(e);
        }

        let cap = Self {
            target,
            pipe: Some(pipe),
            event,
            child,
        };

        // 等待子进程完成 WGC 初始化并发送 KIND_READY。
        let deadline = Instant::now() + READY_TIMEOUT;
        let mut hdr = [0u8; 12];
        read_exact_overlapped(cap.pipe_handle(), cap.child.0, cap.event.0, &mut hdr, deadline)
            .context("reading WGC helper ready banner")?;
        let (kind, a, _) = decode_reply(hdr);
        match kind {
            KIND_READY => Ok(cap),
            KIND_CLOSED => {
                cap.target.mark_closed();
                bail!("window is closed")
            }
            KIND_ERROR => {
                let msg = cap.read_error_text(a, deadline)?;
                bail!("WGC helper init failed: {msg}")
            }
            other => bail!("unexpected WGC helper ready kind {other}"),
        }
    }

    fn pipe_handle(&self) -> HANDLE {
        self.pipe.as_ref().expect("pipe open").0
    }

    fn read_error_text(&self, len: u32, deadline: Instant) -> Result<String> {
        let len = len as usize;
        ensure!(
            len <= MAX_ERROR_LEN,
            "WGC helper error message length {len} exceeds limit"
        );
        let mut buf = vec![0u8; len];
        if !buf.is_empty() {
            read_exact_overlapped(self.pipe_handle(), self.child.0, self.event.0, &mut buf, deadline)?;
        }
        Ok(String::from_utf8_lossy(&buf).into_owned())
    }
}

impl Capturer for BridgedWindowCapture {
    fn next(&mut self, timeout: Duration, pool: &mut FramePool, _: bool) -> Result<CaptureUpdate> {
        if !desktop::user_desktop() {
            bail!("window is unavailable");
        }
        match self.target.state() {
            ApplicationState::Closed => {
                self.target.mark_closed();
                bail!("window is closed");
            }
            ApplicationState::Active
            | ApplicationState::Inactive
            | ApplicationState::Minimized => {}
            _ => bail!("window is unavailable"),
        }

        let timeout_ms = timeout.as_millis().clamp(1, MAX_HELPER_TIMEOUT_MS as u128) as u32;
        let deadline = Instant::now() + Duration::from_millis(timeout_ms as u64) + FRAME_IO_MARGIN;
        let req = encode_req(OP_NEXT, timeout_ms);
        write_all_overlapped(self.pipe_handle(), self.child.0, self.event.0, &req, deadline)?;

        let mut hdr = [0u8; 12];
        read_exact_overlapped(self.pipe_handle(), self.child.0, self.event.0, &mut hdr, deadline)?;
        let (kind, a, b) = decode_reply(hdr);
        match kind {
            KIND_EMPTY => Ok(CaptureUpdate::default()),
            KIND_CLOSED => {
                self.target.mark_closed();
                bail!("window is closed");
            }
            KIND_ERROR => {
                let msg = self.read_error_text(a, deadline)?;
                if self.target.state() == ApplicationState::Closed {
                    self.target.mark_closed();
                }
                bail!("WGC helper error: {msg}");
            }
            KIND_FRAME => {
                let w_i32 = i32::try_from(a).context("frame width overflow")?;
                let h_i32 = i32::try_from(b).context("frame height overflow")?;
                window::check_size(SizeInt32 {
                    Width: w_i32,
                    Height: h_i32,
                })?;
                let mut output = pool.checkout(a, b);
                let frame_mut = Arc::get_mut(&mut output).expect("checked out");
                let pixels = frame_mut.pixels_mut();
                read_exact_overlapped(self.pipe_handle(), self.child.0, self.event.0, pixels, deadline)?;
                pool.keep(&output);
                self.target.mark_ready();
                Ok(CaptureUpdate {
                    frame: Some(output),
                    ..Default::default()
                })
            }
            other => bail!("unexpected WGC helper reply kind {other}"),
        }
    }
}

impl Drop for BridgedWindowCapture {
    fn drop(&mut self) {
        // 先断开并关闭管道句柄，阻塞在读下一条请求的空闲 helper 会立刻收到 EOF 自行退出。
        if let Some(pipe) = self.pipe.take() {
            unsafe {
                let _ = DisconnectNamedPipe(pipe.0);
            }
            drop(pipe);
        }
        let waited = unsafe { WaitForSingleObject(self.child.0, CHILD_EXIT_WAIT_MS) };
        if waited != WAIT_OBJECT_0 {
            unsafe {
                let _ = TerminateProcess(self.child.0, 1);
                let _ = WaitForSingleObject(self.child.0, 200);
            }
        }
    }
}

// ───────────────────────────── --wgc-helper 子进程入口 ─────────────────────────────

fn arg<'a>(args: &'a [String], name: &str) -> Option<&'a str> {
    args.iter()
        .position(|a| a == name)
        .and_then(|i| args.get(i + 1))
        .map(String::as_str)
}

fn write_reply(pipe: &mut File, kind: u8, a: u32, b: u32, payload: &[u8]) -> std::io::Result<()> {
    pipe.write_all(&encode_reply(kind, a, b))?;
    if !payload.is_empty() {
        pipe.write_all(payload)?;
    }
    Ok(())
}

fn write_error_reply(pipe: &mut File, msg: &str) {
    let bytes = truncate_utf8(msg, MAX_ERROR_LEN);
    let _ = write_reply(pipe, KIND_ERROR, bytes.len() as u32, 0, bytes);
}

fn open_client_pipe_sync(name: &str) -> Result<File> {
    let handle = unsafe {
        CreateFileW(
            &HSTRING::from(name),
            FILE_GENERIC_READ.0 | FILE_WRITE_DATA.0,
            FILE_SHARE_NONE,
            None,
            OPEN_EXISTING,
            FILE_ATTRIBUTE_NORMAL,
            None,
        )
    }
    .context("CreateFileW(WGC helper pipe)")?;
    if !super::ipc::owned_by_system(handle) {
        unsafe {
            let _ = CloseHandle(handle);
        }
        bail!("WGC pipe {name} is not owned by SYSTEM");
    }
    Ok(unsafe { File::from_raw_handle(handle.0) })
}

pub(super) fn run_helper(args: &[String]) -> i32 {
    super::init_debug_logging();
    crate::enable_dpi_awareness();
    match run_helper_inner(args) {
        Ok(()) => 0,
        Err(e) => {
            warn!("--wgc-helper exited with error: {e:#}");
            1
        }
    }
}

fn run_helper_inner(args: &[String]) -> Result<()> {
    let pipe_name = arg(args, "--pipe").context("missing --pipe")?;
    let hwnd: usize = arg(args, "--hwnd")
        .context("missing --hwnd")?
        .parse()
        .context("invalid --hwnd")?;
    let pid: u32 = arg(args, "--pid")
        .context("missing --pid")?
        .parse()
        .context("invalid --pid")?;
    let tid: u32 = arg(args, "--tid")
        .context("missing --tid")?
        .parse()
        .context("invalid --tid")?;

    let mut pipe = open_client_pipe_sync(pipe_name)?;

    if !window::supported_direct() {
        write_error_reply(&mut pipe, "Windows Graphics Capture is not supported");
        bail!("Windows Graphics Capture is not supported");
    }

    let expected = Window::from_parts(hwnd, pid, tid);
    if Window::identify_raw(hwnd) != expected {
        let _ = write_reply(&mut pipe, KIND_CLOSED, 0, 0, &[]);
        return Ok(());
    }

    let target = Target::new(expected, 1);
    let mut cap = match WindowCapture::open(target.clone()) {
        Ok(cap) => cap,
        Err(e) => {
            if target.is_closed() || target.state() == ApplicationState::Closed {
                let _ = write_reply(&mut pipe, KIND_CLOSED, 0, 0, &[]);
                return Ok(());
            }
            let detail = format!("{e:#}");
            write_error_reply(&mut pipe, &detail);
            return Err(e);
        }
    };

    write_reply(&mut pipe, KIND_READY, 0, 0, &[])?;

    let mut pool = FramePool::default();
    let mut req = [0u8; 5];
    loop {
        if pipe.read_exact(&mut req).is_err() {
            // 管道被 --agent 主动关闭或 --agent 退出：干净退出。
            break;
        }
        let (op, raw_timeout_ms) = decode_req(req);
        if op != OP_NEXT {
            break;
        }
        if target.is_closed() || target.state() == ApplicationState::Closed {
            let _ = write_reply(&mut pipe, KIND_CLOSED, 0, 0, &[]);
            break;
        }
        let wait = Duration::from_millis(raw_timeout_ms.clamp(1, MAX_HELPER_TIMEOUT_MS) as u64);
        match cap.next(wait, &mut pool, false) {
            Ok(update) => {
                if let Some(frame) = update.frame {
                    match frame.pixels() {
                        Ok(pixels) => {
                            if write_reply(&mut pipe, KIND_FRAME, frame.width, frame.height, pixels)
                                .is_err()
                            {
                                break;
                            }
                        }
                        Err(e) => {
                            let detail = format!("{e:#}");
                            write_error_reply(&mut pipe, &detail);
                            break;
                        }
                    }
                } else if target.is_closed() || target.state() == ApplicationState::Closed {
                    let _ = write_reply(&mut pipe, KIND_CLOSED, 0, 0, &[]);
                    break;
                } else if write_reply(&mut pipe, KIND_EMPTY, 0, 0, &[]).is_err() {
                    break;
                }
            }
            Err(e) => {
                if target.is_closed() || target.state() == ApplicationState::Closed {
                    let _ = write_reply(&mut pipe, KIND_CLOSED, 0, 0, &[]);
                } else {
                    let detail = format!("{e:#}");
                    write_error_reply(&mut pipe, &detail);
                }
                break;
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wire_headers_roundtrip_and_utf8_truncation_respects_char_boundaries() {
        assert_eq!(decode_req(encode_req(OP_NEXT, 100)), (OP_NEXT, 100));
        assert_eq!(
            decode_reply(encode_reply(KIND_FRAME, 1920, 1080)),
            (KIND_FRAME, 1920, 1080)
        );
        assert_eq!(decode_reply(encode_reply(KIND_CLOSED, 0, 0)), (KIND_CLOSED, 0, 0));

        let zh = "采集失败：窗口已关闭";
        // 每个中文字符 3 字节，截断到 5 字节必须安全回退到 3 字节边界（"采"）
        assert_eq!(truncate_utf8(zh, 5), "采".as_bytes());
        assert_eq!(truncate_utf8("abc", 10), b"abc");
    }
}
