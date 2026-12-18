//! 托盘 ⇄ 系统服务里的被控端：命名管道，每行一条 JSON 消息。
//!
//! * 管道名带会话编号（`\\.\pipe\airhand-host-<会话>`），每个会话的托盘只连自己会话里的被控端；
//!   被控端还会核对连上来的进程是不是在同一个会话里；
//! * 只有交互登录的用户（和 SYSTEM、管理员）能连接，而且不能另开同名管道冒充被控端（见 [`PIPE_SDDL`]）；
//!   托盘还会核对管道的所有者是 SYSTEM（或管理员），普通用户的程序抢先开了同名管道也骗不了托盘；
//! * 被控端 → 托盘：[`AgentStatus`]，连上时发一次，之后有变化就发；
//! * 托盘 → 被控端：[`ToAgent`]。

use std::os::windows::io::AsRawHandle;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use tauri::async_runtime::JoinHandle;
use tokio::io::{AsyncBufReadExt, AsyncWrite, AsyncWriteExt, BufReader};
use tokio::net::windows::named_pipe::{NamedPipeClient, NamedPipeServer, ServerOptions};
use tokio::sync::{mpsc, watch};
use tracing::{debug, info, warn};
use windows::Win32::Foundation::{CloseHandle, ERROR_PIPE_BUSY, HANDLE};
use windows::Win32::Foundation::{HLOCAL, LocalFree};
use windows::Win32::Security::Authorization::{
    ConvertStringSecurityDescriptorToSecurityDescriptorW, GetSecurityInfo, SDDL_REVISION_1,
    SE_KERNEL_OBJECT,
};
use windows::Win32::Security::{
    EqualSid, GetTokenInformation, IsWellKnownSid, OWNER_SECURITY_INFORMATION,
    PSECURITY_DESCRIPTOR, PSID, SECURITY_ATTRIBUTES, SID_AND_ATTRIBUTES, TOKEN_ELEVATION,
    TOKEN_GROUPS, TOKEN_QUERY, TOKEN_USER, TokenElevation, TokenGroups, TokenUser,
    WinBuiltinAdministratorsSid, WinLocalSystemSid,
};
use windows::Win32::Storage::FileSystem::{
    CreateFileW, FILE_FLAG_OVERLAPPED, FILE_GENERIC_READ, FILE_SHARE_NONE, FILE_WRITE_DATA,
    OPEN_EXISTING,
};
use windows::Win32::System::Pipes::{GetNamedPipeClientProcessId, GetNamedPipeClientSessionId};
use windows::Win32::System::RemoteDesktop::{
    ProcessIdToSessionId, WTSGetActiveConsoleSessionId, WTSQueryUserToken,
};
use windows::Win32::System::Threading::{
    GetCurrentProcessId, OpenProcess, OpenProcessToken, PROCESS_QUERY_LIMITED_INFORMATION,
};
use windows::core::HSTRING;

use crate::host::HostCmd;
use crate::host::gate::DesktopGate;
use crate::status::{HostStatus, ServiceStatus, StatusHub};

/// 管道的访问权限：SYSTEM、管理员和创建者（OW，所有者）完全控制；已认证用户（AU）可读写数据，
/// 但没有 `FILE_CREATE_PIPE_INSTANCE`（0x12019b = 读 + 写数据，不含 FILE_APPEND_DATA），不能再开同名管道冒充被控端；
/// 跨会话连接（如 OpenSSH Session 0）会由服务端进一步核验调用方为 SYSTEM、提权管理员或当前控制台登录同一用户。
const PIPE_SDDL: &str = "D:P(A;;GA;;;SY)(A;;GA;;;BA)(A;;GA;;;OW)(A;;0x12019b;;;AU)";

const SE_GROUP_ENABLED: u32 = 0x0000_0004;

/// 本进程所在的会话
pub(super) fn my_session() -> u32 {
    let mut s = 0;
    unsafe {
        let _ = ProcessIdToSessionId(GetCurrentProcessId(), &mut s);
    }
    s
}

fn pipe_name(session: u32) -> String {
    format!(r"\\.\pipe\airhand-host-{session}")
}

/// 被控端 → 托盘的状态载荷
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentStatus {
    pub host: HostStatus,
    pub autostart: bool,
    /// `--agent` 进程中热待命虚拟副屏是否已挂载（供服务模式托盘 `standby::status(true)` 读取）
    #[serde(default)]
    pub ipad_warm_mounted: bool,
    /// `--agent` 进程中热待命虚拟副屏是否处于空闲待命（无活跃虚拟屏会话、鼠标护栏激活）
    #[serde(default)]
    pub ipad_warm_idle: bool,
}

/// 被控端 → 托盘
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "camelCase")]
pub enum ToTray {
    Status(AgentStatus),
    /// 请求交互用户会话里的托盘调用 `LockWorkStation()`（SYSTEM 服务进程直接调用可能失败）
    LockWorkStation,
    /// 请求交互用户会话里的托盘对新挂载的 MttVDD 虚拟副屏执行主屏 DPI 缩放对齐（写入登录用户的 HKCU）
    AlignVirtualDisplayDpi,
}

fn lock_bus() -> &'static tokio::sync::broadcast::Sender<()> {
    static TX: std::sync::OnceLock<tokio::sync::broadcast::Sender<()>> = std::sync::OnceLock::new();
    TX.get_or_init(|| tokio::sync::broadcast::channel(8).0)
}

fn align_dpi_bus() -> &'static tokio::sync::broadcast::Sender<()> {
    static TX: std::sync::OnceLock<tokio::sync::broadcast::Sender<()>> = std::sync::OnceLock::new();
    TX.get_or_init(|| tokio::sync::broadcast::channel(8).0)
}

/// 通知已连接的交互用户托盘执行 `LockWorkStation()`；若当前有托盘在线并成功投递返回 `true`。
pub fn request_lock_workstation() -> bool {
    lock_bus().send(()).is_ok()
}

/// 通知已连接的交互用户托盘对齐 MttVDD 虚拟副屏的 DPI 缩放；若托盘在线并投递成功返回 `true`。
pub fn request_align_virtual_display_dpi() -> bool {
    align_dpi_bus().send(()).is_ok()
}

/// 托盘 → 被控端
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "camelCase")]
pub enum ToAgent {
    KickAll,
    NewCode,
    SetAutostart {
        on: bool,
    },
    /// 控制台的"我的设备"：整个列表写进 config.toml（托盘没有写安装目录的权限）。
    /// 已经由托盘整理好、`code` 用那个用户的 DPAPI 加密过（见 [`crate::devices::for_file`]）
    SaveDevices {
        devices: Vec<crate::devices::Device>,
    },
    /// 换一个配对码（暂停了的配对随之恢复）
    NewPairingCode,
    /// 忘掉所有配对过的控制端
    ForgetPaired,
    /// 控制台的身份（那个用户的 DPAPI 加密过，见 [`crate::config::controller_identity`]）写进 config.toml
    SaveControllerKey {
        key: String,
    },
    /// 托盘菜单、控制台里选的界面语言：写进 config.toml，被控端自己也换成它（它写进配置文件的说明按这个语言写）
    SetLanguage {
        lang: crate::i18n::Lang,
    },
    /// 本地用户在托盘菜单里关闭隐私屏
    DisablePrivacyScreen,
    /// 本地用户在托盘菜单里设置或切回纯黑息屏壁纸（归档壁纸、写进 config.toml 并通知活动隐私屏热重载）
    SetPrivacyWallpaper {
        path: Option<String>,
    },
    /// 本地用户在壁纸预览面板里移除单条隐私屏历史壁纸（若为当前生效壁纸则切回纯黑息屏并热重载）
    RemovePrivacyWallpaper {
        path: String,
    },
    /// 本地用户在托盘菜单里清空隐私屏历史壁纸（保留当前生效壁纸；纯黑息屏时全部清空）
    ClearPrivacyWallpaperHistory,
    /// 控制台更新多屏待命与屏幕排布设置（写进 config.toml、同步防互弹状态，并在被控端热挂载/重排虚拟副屏）
    SetDisplayStandby {
        secondary_standby: Option<bool>,
        #[serde(default)]
        borrow_active: Option<bool>,
        ipad_warm_standby: Option<bool>,
        #[serde(default)]
        secondary_placement: Option<String>,
        #[serde(default)]
        ipad_placement: Option<String>,
        #[serde(default)]
        match_primary_dpi: Option<bool>,
        #[serde(default)]
        ipad_display_autostart: Option<bool>,
        width: u32,
        height: u32,
    },
}

async fn send_line<W: AsyncWrite + Unpin>(w: &mut W, msg: &impl Serialize) -> Result<()> {
    let mut line = serde_json::to_vec(msg)?;
    line.push(b'\n');
    w.write_all(&line).await?;
    Ok(())
}

// ───────────────────────────── 被控端一侧 ─────────────────────────────

/// 管道的安全属性（整个进程期间都要用，不释放）
struct Attrs(SECURITY_ATTRIBUTES);
unsafe impl Send for Attrs {}
unsafe impl Sync for Attrs {}

fn attrs() -> Result<&'static Attrs> {
    static ATTRS: std::sync::OnceLock<Attrs> = std::sync::OnceLock::new();
    if let Some(a) = ATTRS.get() {
        return Ok(a);
    }
    let mut sd = PSECURITY_DESCRIPTOR::default();
    unsafe {
        ConvertStringSecurityDescriptorToSecurityDescriptorW(
            &HSTRING::from(PIPE_SDDL),
            SDDL_REVISION_1,
            &mut sd,
            None,
        )
    }
    .context("ConvertStringSecurityDescriptorToSecurityDescriptor")?;
    Ok(ATTRS.get_or_init(|| {
        Attrs(SECURITY_ATTRIBUTES {
            nLength: std::mem::size_of::<SECURITY_ATTRIBUTES>() as u32,
            lpSecurityDescriptor: sd.0,
            bInheritHandle: false.into(),
        })
    }))
}

pub(super) fn create(name: &str, first: bool) -> Result<NamedPipeServer> {
    let attrs = attrs()?;
    let server = unsafe {
        ServerOptions::new()
            .first_pipe_instance(first)
            .reject_remote_clients(true)
            .create_with_security_attributes_raw(name, &attrs.0 as *const _ as *mut _)
    }
    .with_context(|| format!("can't create {name}"))?;
    Ok(server)
}

/// 被控端那一侧：发给被控端的命令、开机自动启动的设置、配对
#[derive(Clone)]
pub struct Agent {
    pub cmds: mpsc::UnboundedSender<HostCmd>,
    pub autostart: Arc<watch::Sender<bool>>,
    pub gate: Arc<DesktopGate>,
}

/// 在本会话的管道上接受托盘的连接
pub async fn serve(hub: StatusHub, agent: Agent) {
    serve_on(pipe_name(my_session()), hub, agent).await
}

async fn serve_on(name: String, hub: StatusHub, agent: Agent) {
    let session = my_session();
    let mut server = match create(&name, true) {
        Ok(s) => s,
        Err(e) => {
            warn!("the tray can't reach the host: {e:#}");
            return;
        }
    };
    info!("listening on {name}");
    loop {
        if let Err(e) = server.connect().await {
            warn!("pipe connect failed: {e}");
            tokio::time::sleep(Duration::from_millis(200)).await;
            continue;
        }
        // 先开好下一个实例给后面的托盘，再处理这一个
        let next = loop {
            match create(&name, false) {
                Ok(s) => break s,
                Err(e) => {
                    warn!("{e:#}");
                    tokio::time::sleep(Duration::from_secs(1)).await;
                }
            }
        };
        let client = std::mem::replace(&mut server, next);
        let raw_pipe = HANDLE(client.as_raw_handle());
        let mut client_session = u32::MAX;
        unsafe {
            let _ = GetNamedPipeClientSessionId(raw_pipe, &mut client_session);
        }
        let same_session = client_session == session;
        if !same_session && !verify_cross_session_client(raw_pipe, session) {
            warn!(client_session, "rejected a pipe client from another session");
            continue;
        }
        let (hub, agent) = (hub.clone(), agent.clone());
        tokio::spawn(async move {
            if let Err(e) = serve_tray(client, hub, agent, same_session).await {
                debug!("tray disconnected: {e:#}");
            }
        });
    }
}

struct OwnedWinHandle(HANDLE);
impl Drop for OwnedWinHandle {
    fn drop(&mut self) {
        if !self.0.is_invalid() {
            unsafe {
                let _ = CloseHandle(self.0);
            }
        }
    }
}

pub(crate) fn token_user_buf(tok: HANDLE) -> Option<Vec<u64>> {
    let mut len = 0u32;
    let _ = unsafe { GetTokenInformation(tok, TokenUser, None, 0, &mut len) };
    if (len as usize) < std::mem::size_of::<TOKEN_USER>() {
        return None;
    }
    let mut buf = vec![0u64; (len as usize).div_ceil(std::mem::size_of::<u64>())];
    let byte_len = (buf.len() * std::mem::size_of::<u64>()) as u32;
    unsafe {
        GetTokenInformation(
            tok,
            TokenUser,
            Some(buf.as_mut_ptr().cast()),
            byte_len,
            &mut len,
        )
    }
    .ok()?;
    Some(buf)
}

fn token_is_elevated_admin(tok: HANDLE) -> bool {
    let mut elev = TOKEN_ELEVATION::default();
    let mut ret = 0u32;
    let elevated = unsafe {
        GetTokenInformation(
            tok,
            TokenElevation,
            Some((&mut elev as *mut TOKEN_ELEVATION).cast()),
            std::mem::size_of::<TOKEN_ELEVATION>() as u32,
            &mut ret,
        )
    }
    .is_ok()
        && elev.TokenIsElevated != 0;
    if !elevated {
        return false;
    }
    let mut len = 0u32;
    let _ = unsafe { GetTokenInformation(tok, TokenGroups, None, 0, &mut len) };
    if (len as usize) < std::mem::size_of::<TOKEN_GROUPS>() {
        return false;
    }
    let mut buf = vec![0u64; (len as usize).div_ceil(std::mem::size_of::<u64>())];
    let byte_len = (buf.len() * std::mem::size_of::<u64>()) as u32;
    if unsafe {
        GetTokenInformation(
            tok,
            TokenGroups,
            Some(buf.as_mut_ptr().cast()),
            byte_len,
            &mut ret,
        )
    }
    .is_err()
    {
        return false;
    }
    unsafe {
        let tg_ptr = buf.as_ptr().cast::<TOKEN_GROUPS>();
        let count = (*tg_ptr).GroupCount as usize;
        let groups_ptr = std::ptr::addr_of!((*tg_ptr).Groups).cast::<SID_AND_ATTRIBUTES>();
        let max_n = (buf.len() * std::mem::size_of::<u64>())
            .saturating_sub(std::mem::offset_of!(TOKEN_GROUPS, Groups))
            / std::mem::size_of::<SID_AND_ATTRIBUTES>();
        let groups = std::slice::from_raw_parts(groups_ptr, count.min(max_n));
        groups.iter().any(|g| {
            (g.Attributes & SE_GROUP_ENABLED) != 0
                && IsWellKnownSid(g.Sid, WinBuiltinAdministratorsSid).as_bool()
        })
    }
}

/// 跨会话管道调用方鉴权（用于允许 OpenSSH Session 0 里的本机 `airhand mcp` 查询被控端状态）：
/// 仅放行 SYSTEM、提权管理员，或与当前控制台会话已登录用户 SID 完全一致的进程。
fn verify_cross_session_client(pipe: HANDLE, console_session: u32) -> bool {
    let mut pid = 0u32;
    if unsafe { GetNamedPipeClientProcessId(pipe, &mut pid) }.is_err() || pid == 0 {
        return false;
    }
    let Ok(proc_h) = (unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) }) else {
        return false;
    };
    let _proc = OwnedWinHandle(proc_h);
    let mut tok_h = HANDLE::default();
    if unsafe { OpenProcessToken(proc_h, TOKEN_QUERY, &mut tok_h) }.is_err() {
        return false;
    }
    let _tok = OwnedWinHandle(tok_h);
    let Some(client_buf) = token_user_buf(tok_h) else {
        return false;
    };
    let client_sid = unsafe { (*(client_buf.as_ptr() as *const TOKEN_USER)).User.Sid };
    if unsafe { IsWellKnownSid(client_sid, WinLocalSystemSid).as_bool() } {
        return true;
    }
    if token_is_elevated_admin(tok_h) {
        return true;
    }
    let mut console_tok_h = HANDLE::default();
    if unsafe { WTSQueryUserToken(console_session, &mut console_tok_h) }.is_err() {
        return false;
    }
    let _console_tok = OwnedWinHandle(console_tok_h);
    let Some(console_buf) = token_user_buf(console_tok_h) else {
        return false;
    };
    let console_sid = unsafe { (*(console_buf.as_ptr() as *const TOKEN_USER)).User.Sid };
    unsafe { EqualSid(client_sid, console_sid).is_ok() }
}

async fn recv_bus_opt(
    rx: &mut Option<tokio::sync::broadcast::Receiver<()>>,
) -> Result<(), tokio::sync::broadcast::error::RecvError> {
    match rx {
        Some(r) => r.recv().await,
        None => std::future::pending().await,
    }
}

async fn serve_tray(
    pipe: NamedPipeServer,
    hub: StatusHub,
    agent: Agent,
    subscribe_events: bool,
) -> Result<()> {
    let (r, mut w) = tokio::io::split(pipe);
    let mut lines = BufReader::new(r).lines();
    let mut hub_rx = hub.subscribe();
    let mut auto_rx = agent.autostart.subscribe();
    let mut warm_rx = crate::host::vdisplay::subscribe_warm_state();
    // 跨会话（如 Session 0 OpenSSH）或非同会话管道连接不订阅 lock_bus / align_dpi_bus，
    // 防止无真实托盘时 `request_lock_workstation()` 误判投递成功
    let mut lock_rx = subscribe_events.then(|| lock_bus().subscribe());
    let mut align_dpi_rx = subscribe_events.then(|| align_dpi_bus().subscribe());
    let mut last: Option<AgentStatus> = None;
    loop {
        let (ipad_warm_mounted, ipad_warm_idle) = *warm_rx.borrow_and_update();
        let status = AgentStatus {
            host: hub_rx.borrow_and_update().host.clone(),
            autostart: *auto_rx.borrow_and_update(),
            ipad_warm_mounted,
            ipad_warm_idle,
        };
        if last.as_ref() != Some(&status) {
            send_line(&mut w, &ToTray::Status(status.clone())).await?;
            last = Some(status);
        }
        tokio::select! {
            r = hub_rx.changed() => r?,
            r = auto_rx.changed() => r?,
            r = warm_rx.changed() => r?,
            r = recv_bus_opt(&mut lock_rx) => match r {
                Ok(()) | Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {
                    send_line(&mut w, &ToTray::LockWorkStation).await?;
                }
                Err(tokio::sync::broadcast::error::RecvError::Closed) => {}
            },
            r = recv_bus_opt(&mut align_dpi_rx) => match r {
                Ok(()) | Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {
                    send_line(&mut w, &ToTray::AlignVirtualDisplayDpi).await?;
                }
                Err(tokio::sync::broadcast::error::RecvError::Closed) => {}
            },
            line = lines.next_line() => {
                let Some(line) = line? else { return Ok(()) };
                match serde_json::from_str::<ToAgent>(&line) {
                    Ok(msg) => handle(msg, &agent).await,
                    Err(e) => warn!("invalid message from the tray: {e}"),
                }
            }
        }
    }
}

async fn handle(msg: ToAgent, agent: &Agent) {
    let (cmds, autostart) = (&agent.cmds, &agent.autostart);
    match msg {
        ToAgent::KickAll => {
            let _ = cmds.send(HostCmd::KickAll);
        }
        ToAgent::NewCode => {
            let _ = cmds.send(HostCmd::NewCode);
        }
        ToAgent::NewPairingCode => {
            let gate = agent.gate.clone();
            let _ = tokio::task::spawn_blocking(move || gate.new_pairing_code()).await;
        }
        ToAgent::ForgetPaired => {
            let gate = agent.gate.clone();
            let _ = tokio::task::spawn_blocking(move || gate.forget_paired()).await;
        }
        ToAgent::SaveControllerKey { key } => {
            let r =
                tokio::task::spawn_blocking(move || crate::config::save_controller_key(&key)).await;
            match r {
                Ok(Ok(())) => debug!("saved a console identity"),
                Ok(Err(e)) => warn!("can't save the console identity: {e:#}"),
                Err(e) => warn!("can't save the console identity: {e}"),
            }
        }
        ToAgent::SetLanguage { lang } => {
            crate::i18n::set(lang);
            let r = tokio::task::spawn_blocking(move || crate::config::save_language(lang)).await;
            match r {
                Ok(Ok(())) => info!(?lang, "UI language saved"),
                Ok(Err(e)) => warn!("can't save the UI language: {e:#}"),
                Err(e) => warn!("can't save the UI language: {e}"),
            }
        }
        ToAgent::SetAutostart { on } => {
            let r = tokio::task::spawn_blocking(move || {
                super::apply_autostart(on)?;
                crate::config::save_autostart(on)
            })
            .await;
            match r {
                Ok(Ok(())) => {
                    info!(on, "autostart changed");
                    autostart.send_replace(on);
                }
                Ok(Err(e)) => warn!("can't change autostart: {e:#}"),
                Err(e) => warn!("can't change autostart: {e}"),
            }
        }
        ToAgent::SaveDevices { devices } => {
            // 只改 [[device]]，每一项写之前再检查一遍（见 devices::to_table）
            let n = devices.len();
            let r =
                tokio::task::spawn_blocking(move || crate::config::save_devices(&devices)).await;
            match r {
                Ok(Ok(())) => debug!(n, "saved the devices"),
                Ok(Err(e)) => warn!("can't save the devices: {e:#}"),
                Err(e) => warn!("can't save the devices: {e}"),
            }
        }
        ToAgent::DisablePrivacyScreen => {
            let _ = tokio::task::spawn_blocking(crate::host::privacy::disable_all_local).await;
        }
        ToAgent::SetPrivacyWallpaper { path } => {
            let has_wallpaper = path.as_deref().is_some_and(|p| !p.trim().is_empty());
            let r = tokio::task::spawn_blocking(move || {
                crate::host::privacy::select_privacy_wallpaper(path)
            })
            .await;
            match r {
                Ok(Ok(())) => info!(has_wallpaper, "privacy wallpaper updated"),
                Ok(Err(e)) => warn!("can't update the privacy wallpaper: {e:#}"),
                Err(e) => warn!("can't update the privacy wallpaper: {e}"),
            }
        }
        ToAgent::RemovePrivacyWallpaper { path } => {
            let r = tokio::task::spawn_blocking(move || {
                crate::host::privacy::remove_privacy_wallpaper_item(&path)
            })
            .await;
            match r {
                Ok(Ok(())) => info!("privacy wallpaper history item removed"),
                Ok(Err(e)) => warn!("can't remove privacy wallpaper history item: {e:#}"),
                Err(e) => warn!("can't remove privacy wallpaper history item: {e}"),
            }
        }
        ToAgent::ClearPrivacyWallpaperHistory => {
            let r = tokio::task::spawn_blocking(
                crate::host::privacy::clear_privacy_wallpaper_history,
            )
            .await;
            match r {
                Ok(Ok(())) => info!("privacy wallpaper history cleared"),
                Ok(Err(e)) => warn!("can't clear privacy wallpaper history: {e:#}"),
                Err(e) => warn!("can't clear privacy wallpaper history: {e}"),
            }
        }
        ToAgent::SetDisplayStandby {
            secondary_standby,
            borrow_active,
            ipad_warm_standby,
            secondary_placement,
            ipad_placement,
            match_primary_dpi,
            ipad_display_autostart,
            width,
            height,
        } => {
            let _ = tokio::task::spawn_blocking(move || {
                crate::standby::sync_agent_secondary_state(secondary_standby, borrow_active);
                if let Some(sec) = secondary_standby
                    && let Err(e) = crate::config::save_secondary_standby(sec)
                {
                    warn!("can't save secondary_standby: {e:#}");
                }
                if let Some(m) = match_primary_dpi {
                    crate::config::set_match_primary_dpi_cached(m);
                    if let Err(e) = crate::config::save_match_primary_dpi(m) {
                        warn!("can't save match_primary_dpi: {e:#}");
                    }
                }
                if let Some(a) = ipad_display_autostart {
                    crate::config::set_ipad_display_autostart_cached(a);
                    if let Err(e) = crate::config::save_ipad_display_autostart(a) {
                        warn!("can't save ipad_display_autostart: {e:#}");
                    }
                }
                if let Some(ref sp) = secondary_placement
                    && let Some(parsed) = crate::placement::RelativePlacement::parse(sp)
                {
                    let clean = crate::placement::set_secondary_placement_cached(parsed);
                    let to_save = (!clean.is_default()).then(|| clean.encode());
                    if let Err(e) = crate::config::save_secondary_placement(to_save.as_deref()) {
                        warn!("can't save secondary_placement: {e:#}");
                    }
                }
                if let Some(ref ip) = ipad_placement
                    && let Some(parsed) = crate::placement::RelativePlacement::parse(ip)
                {
                    let clean = crate::placement::set_ipad_placement_cached(parsed);
                    let to_save = (!clean.is_default()).then(|| clean.encode());
                    if let Err(e) = crate::config::save_ipad_placement(to_save.as_deref()) {
                        warn!("can't save ipad_placement: {e:#}");
                    }
                    let _ = crate::host::vdisplay::reposition_active_virtual(clean);
                }
                if let Some(warm) = ipad_warm_standby {
                    if let Err(e) = crate::config::save_ipad_warm_standby(warm) {
                        warn!("can't save ipad_warm_standby: {e:#}");
                    }
                    if let Err(e) = crate::host::vdisplay::set_warm_standby(warm, width, height, false)
                    {
                        warn!("can't apply Windows warm-standby virtual display: {e}");
                    }
                }
            })
            .await;
        }
    }
}

// ───────────────────────────── 托盘一侧 ─────────────────────────────

/// 托盘到服务里被控端的连接：断了自动重连，状态写进 [`AppStatus`](crate::status::AppStatus)
pub struct AgentLink {
    tx: mpsc::UnboundedSender<ToAgent>,
    task: JoinHandle<()>,
}

impl AgentLink {
    /// `on_stopped`：服务运行过、后来停止了（托盘"退出"、卸载、升级）时调用，托盘随之退出
    pub fn start(hub: StatusHub, on_stopped: impl FnOnce() + Send + 'static) -> Self {
        let (tx, rx) = mpsc::unbounded_channel();
        let task = tauri::async_runtime::spawn(run(hub, rx, on_stopped));
        Self { tx, task }
    }

    /// 发给被控端（没连上时丢弃）
    pub fn send(&self, msg: ToAgent) {
        let _ = self.tx.send(msg);
    }
}

impl Drop for AgentLink {
    fn drop(&mut self) {
        self.task.abort();
    }
}

async fn run(
    hub: StatusHub,
    mut rx: mpsc::UnboundedReceiver<ToAgent>,
    on_stopped: impl FnOnce() + Send + 'static,
) {
    let name = pipe_name(my_session());
    let mut seen_running = false;
    // 断开期间选的界面语言：连上之后先发它，不然就没记进配置文件
    let mut lang = None;
    loop {
        match open(&name) {
            Ok(pipe) => {
                if let Err(e) = talk(pipe, &hub, &mut rx, &mut seen_running, lang.take()).await {
                    debug!("lost the connection to the host: {e:#}");
                }
                crate::standby::sync_tray_warm_status(false, false);
                hub.send_modify(|s| {
                    s.host = HostStatus::default();
                    if let Some(svc) = &mut s.service {
                        svc.connected = false;
                    }
                });
            }
            Err(e) if e.raw_os_error() == Some(ERROR_PIPE_BUSY.0 as i32) => {
                tokio::time::sleep(Duration::from_millis(50)).await;
                continue;
            }
            Err(_) => {}
        }
        // 断开期间的命令作废，选的界面语言除外（只留最后一次）
        while let Ok(msg) = rx.try_recv() {
            if matches!(msg, ToAgent::SetLanguage { .. }) {
                lang = Some(msg);
            }
        }
        let (state, console) = tokio::task::spawn_blocking(|| {
            (super::state(), unsafe { WTSGetActiveConsoleSessionId() })
        })
        .await
        .unwrap_or((super::State::Running, my_session()));
        if seen_running && matches!(state, super::State::Missing | super::State::Stopped) {
            info!(?state, "the Airhand service stopped");
            on_stopped();
            return;
        }
        let running = matches!(state, super::State::Running | super::State::Starting);
        hub.send_if_modified(|s| {
            let Some(svc) = &mut s.service else {
                return false;
            };
            let before = *svc;
            svc.running = running;
            // 被控端只在控制台会话（物理屏幕前的那个）里运行
            svc.elsewhere = console != my_session();
            *svc != before
        });
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
}

/// 管道的所有者是不是 SYSTEM 或管理员（被控端以 SYSTEM 运行；普通用户开的管道属于这个用户）
pub(super) fn owned_by_system(handle: HANDLE) -> bool {
    unsafe {
        let mut owner = PSID::default();
        let mut sd = PSECURITY_DESCRIPTOR::default();
        let r = GetSecurityInfo(
            handle,
            SE_KERNEL_OBJECT,
            OWNER_SECURITY_INFORMATION,
            Some(&mut owner),
            None,
            None,
            None,
            Some(&mut sd),
        );
        if r.is_err() {
            return false;
        }
        let ok = IsWellKnownSid(owner, WinLocalSystemSid).as_bool()
            || IsWellKnownSid(owner, WinBuiltinAdministratorsSid).as_bool();
        LocalFree(Some(HLOCAL(sd.0)));
        ok
    }
}

/// 查找当前可用的本机被控端管道名：交互会话优先用本会话，Session 0（如 OpenSSH）回退到活动控制台会话。
fn target_pipe_name() -> Option<String> {
    let s = my_session();
    if s != 0 {
        return Some(pipe_name(s));
    }
    let cs = unsafe { WTSGetActiveConsoleSessionId() };
    (cs != 0 && cs != u32::MAX).then(|| pipe_name(cs))
}

/// 一次性向本机正在运行的 Airhand 服务查询 `HostStatus`（控制码、公钥、配对码），读到首帧后立即关闭管道。
pub(crate) async fn query_local_host_status() -> Option<HostStatus> {
    let name = target_pipe_name()?;
    let pipe = open(&name).ok()?;
    let (r, _w) = tokio::io::split(pipe);
    let mut lines = BufReader::new(r).lines();
    let line = tokio::time::timeout(Duration::from_millis(1500), lines.next_line())
        .await
        .ok()?
        .ok()??;
    match serde_json::from_str::<ToTray>(&line).ok()? {
        ToTray::Status(st) => Some(st.host),
        _ => None,
    }
}

/// 一次性通过本机 Airhand 服务管道保存控制台加密身份密钥，并轮询确认落盘，防止未持久化时重复生成新身份污染 `[[paired]]`。
pub(crate) async fn save_controller_key_via_pipe(sealed: &str) -> Result<()> {
    let name = target_pipe_name()
        .ok_or_else(|| anyhow::anyhow!("no active Airhand host session pipe found"))?;
    let pipe = open(&name).with_context(|| format!("opening local Airhand pipe {name}"))?;
    let (_r, mut w) = tokio::io::split(pipe);
    send_line(
        &mut w,
        &ToAgent::SaveControllerKey {
            key: sealed.to_string(),
        },
    )
    .await?;
    drop(w);
    // 等待被控端服务把密钥写回 config.toml 并确认当前用户已能重新读回
    let deadline = tokio::time::Instant::now() + Duration::from_millis(1200);
    while tokio::time::Instant::now() < deadline {
        if crate::config::controller_identity().1.is_none() {
            return Ok(());
        }
        tokio::time::sleep(Duration::from_millis(30)).await;
    }
    anyhow::bail!("timed out waiting for Airhand service to persist local controller identity")
}

/// 连接被控端的管道。只要读和写数据的权限（`GENERIC_WRITE` 里还有管道没有给的 `FILE_CREATE_PIPE_INSTANCE`），
/// 并核对管道的所有者
fn open(name: &str) -> std::io::Result<NamedPipeClient> {
    open_pipe(name, true)
}

pub(super) fn open_pipe(name: &str, check_owner: bool) -> std::io::Result<NamedPipeClient> {
    let handle = unsafe {
        CreateFileW(
            &HSTRING::from(name),
            FILE_GENERIC_READ.0 | FILE_WRITE_DATA.0,
            FILE_SHARE_NONE,
            None,
            OPEN_EXISTING,
            FILE_FLAG_OVERLAPPED,
            None,
        )
    }
    .map_err(|e| std::io::Error::from_raw_os_error(e.code().0 & 0xFFFF))?;
    if check_owner && !owned_by_system(handle) {
        unsafe {
            let _ = CloseHandle(handle);
        }
        warn!("{name} isn't served by Airhand, ignoring it");
        return Err(std::io::Error::from(std::io::ErrorKind::PermissionDenied));
    }
    unsafe { NamedPipeClient::from_raw_handle(handle.0) }
}

async fn talk(
    pipe: NamedPipeClient,
    hub: &StatusHub,
    rx: &mut mpsc::UnboundedReceiver<ToAgent>,
    seen_running: &mut bool,
    first: Option<ToAgent>,
) -> Result<()> {
    let (r, mut w) = tokio::io::split(pipe);
    let mut lines = BufReader::new(r).lines();
    if let Some(msg) = first {
        send_line(&mut w, &msg).await?;
    }
    if crate::standby::is_service_mode_tray() {
        let sync = ToAgent::SetDisplayStandby {
            secondary_standby: Some(crate::standby::is_secondary_standby_enabled()),
            borrow_active: Some(crate::standby::is_borrow_active()),
            ipad_warm_standby: None,
            secondary_placement: None,
            ipad_placement: None,
            match_primary_dpi: Some(crate::config::is_match_primary_dpi_enabled()),
            ipad_display_autostart: None,
            width: 0,
            height: 0,
        };
        send_line(&mut w, &sync).await?;
    }
    loop {
        tokio::select! {
            line = lines.next_line() => {
                let Some(line) = line? else { return Ok(()) };
                match serde_json::from_str::<ToTray>(&line)? {
                    ToTray::Status(st) => {
                        *seen_running = true;
                        crate::standby::sync_tray_warm_status(
                            st.ipad_warm_mounted,
                            st.ipad_warm_idle,
                        );
                        hub.send_modify(|s| {
                            s.host = st.host;
                            s.service = Some(ServiceStatus {
                                connected: true,
                                running: true,
                                elsewhere: false,
                                autostart: st.autostart,
                            });
                        });
                    }
                    ToTray::LockWorkStation => {
                        let _ = std::thread::Builder::new()
                            .name("airhand-tray-lock".into())
                            .spawn(crate::host::power::lock_workstation_local);
                    }
                    ToTray::AlignVirtualDisplayDpi => {
                        let _ = std::thread::Builder::new()
                            .name("airhand-tray-align-dpi".into())
                            .spawn(|| {
                                let _ = crate::display_topo::align_virtual_display_dpi();
                            });
                    }
                }
            }
            msg = rx.recv() => {
                let Some(msg) = msg else { return Ok(()) };
                send_line(&mut w, &msg).await?;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::status;

    /// 被控端一侧和托盘一侧的消息往返。管道的所有者是运行测试的用户：托盘本来会拒绝它（不是 SYSTEM），这里不检查
    #[tokio::test]
    async fn status_and_commands() {
        let name = format!(r"\\.\pipe\airhand-test-{:016x}", rand::random::<u64>());
        let hub = status::new_hub();
        let (cmd_tx, mut cmd_rx) = mpsc::unbounded_channel();
        let autostart = Arc::new(watch::Sender::new(true));
        let agent = Agent {
            cmds: cmd_tx,
            autostart,
            gate: DesktopGate::load(hub.clone()),
        };
        tokio::spawn(serve_on(name.clone(), hub.clone(), agent));

        // 只用托盘的权限（读 + 写数据）就能收发消息
        let pipe = loop {
            match open_pipe(&name, false) {
                Ok(p) => break p,
                Err(_) => tokio::time::sleep(Duration::from_millis(20)).await,
            }
        };
        let (r, mut w) = tokio::io::split(pipe);
        let mut lines = BufReader::new(r).lines();
        let mut next = async || -> ToTray {
            let line = tokio::time::timeout(Duration::from_secs(5), lines.next_line())
                .await
                .unwrap()
                .unwrap()
                .unwrap();
            serde_json::from_str(&line).unwrap()
        };
        let ToTray::Status(first) = next().await else {
            panic!("expected initial AgentStatus");
        };
        assert_eq!((first.host.code, first.host.controllers.len()), (None, 0));
        assert!(first.autostart);

        hub.send_modify(|s| s.host.code = Some(123_456));
        let ToTray::Status(updated) = next().await else {
            panic!("expected updated AgentStatus");
        };
        assert_eq!(updated.host.code, Some(123_456));

        assert!(request_lock_workstation());
        assert_eq!(next().await, ToTray::LockWorkStation);

        send_line(&mut w, &ToAgent::NewCode).await.unwrap();
        let cmd = tokio::time::timeout(Duration::from_secs(5), cmd_rx.recv())
            .await
            .unwrap();
        assert!(matches!(cmd, Some(HostCmd::NewCode)));
    }
}
