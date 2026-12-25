//! 被控端服务：保持与服务器的连接（自动重连、取回原控制码），并为每个控制端请求启动会话。

#[cfg(any(windows, target_os = "macos"))]
mod application;
pub(crate) mod audio;
pub(crate) mod automation;
pub mod capture;
pub(crate) mod clock;
mod cursor;
#[cfg(windows)]
pub(crate) mod desktop;
#[cfg(target_os = "macos")]
pub(crate) mod desktop {
    pub use super::macos::{DisplayWakeGuard, user_desktop};
}
pub mod encoder;
pub(crate) mod fs_mgr;
pub(crate) mod gamepad;
pub mod gate;
mod input;
#[cfg(target_os = "macos")]
pub(crate) mod macos;
pub(crate) mod mic;
mod pace;
mod pipeline;
pub(crate) mod power;
pub(crate) mod privacy;
#[cfg(target_os = "macos")]
pub(crate) mod sck;
mod session;
pub(crate) mod term;
pub(crate) mod vdisplay;
#[cfg(target_os = "linux")]
pub(crate) mod x11;

use std::sync::Arc;

use airhand_link::ServerState;
use airhand_link::files::LocalFs;
use airhand_link::host::HostEvents;
use airhand_proto::signal::Reclaim;

use gate::DesktopGate;
use tauri::async_runtime::JoinHandle;
use tokio::sync::mpsc;
use tracing::warn;

pub use airhand_link::host::HostCmd;

use crate::config;
use crate::status::StatusHub;

/// 在"每显示器 DPI 感知"上下文中执行（线程级）。
///
/// DXGI 返回的是物理像素坐标，而 DPI 未感知的线程调用 `GetSystemMetrics` 等 API 会得到
/// 缩放后的逻辑坐标，两者混用会导致鼠标位置错位。所有涉及坐标的调用都包在这里面。
#[cfg_attr(not(any(windows, target_os = "macos")), allow(dead_code))]
pub(crate) fn dpi_aware<T>(f: impl FnOnce() -> T) -> T {
    #[cfg(windows)]
    unsafe {
        use windows::Win32::UI::HiDpi::{
            DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, SetThreadDpiAwarenessContext,
        };
        let old = SetThreadDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
        let r = f();
        if !old.is_invalid() {
            SetThreadDpiAwarenessContext(old);
        }
        r
    }
    #[cfg(not(windows))]
    f()
}

/// 被控端缺少的系统权限：`(屏幕与系统录音, 辅助功能)`，true = 缺少。目前只有 macOS 需要用户授权。
pub(crate) fn missing_permissions() -> (bool, bool) {
    #[cfg(target_os = "macos")]
    {
        let p = macos::permissions();
        (!p.screen, !p.input)
    }
    #[cfg(not(target_os = "macos"))]
    {
        (false, false)
    }
}

/// 本机复制的文件交给谁读（公告给控制端，它粘贴时来取）：一般是本进程直接读（[`LocalFs`]）；
/// Windows 服务里的被控端是 SYSTEM，交给托盘以登录的用户的身份读（见 `winsvc::clip`），没有托盘就不公告。
/// 一个都不在了（剪贴板里的路径都没了）时也不公告
pub(crate) async fn clip_provider(
    paths: Vec<std::path::PathBuf>,
) -> Option<Arc<dyn airhand_link::files::Provider>> {
    #[cfg(windows)]
    if crate::winsvc::is_agent() {
        return crate::winsvc::clip::provider(paths).await;
    }
    let local = tokio::task::spawn_blocking(move || LocalFs::new(&paths))
        .await
        .ok()?;
    (!local.is_empty()).then(|| Arc::new(local) as Arc<dyn airhand_link::files::Provider>)
}

/// 采集失败是不是因为缺少系统权限（这种情况由会话用 `Notice::MissingPermissions` 单独说明）。
pub(crate) fn missing_permission(e: &anyhow::Error) -> bool {
    #[cfg(target_os = "macos")]
    {
        e.chain().any(|c| c.is::<macos::PermissionDenied>())
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = e;
        false
    }
}

pub struct HostService {
    task: JoinHandle<()>,
    cmd: mpsc::UnboundedSender<HostCmd>,
    gate: Arc<DesktopGate>,
    local_connector: Arc<dyn airhand_link::inproc::LocalHostConnector>,
}

impl HostService {
    /// 启动被控端，状态写进 `hub` 的 [`AppStatus::host`](crate::status::AppStatus::host)。
    pub fn start(hub: StatusHub) -> Self {
        clock::init();
        #[cfg(target_os = "macos")]
        macos::install_display_observer();
        privacy::attach_hub(hub.clone());
        // 后台预热编码器能力探测（VideoToolbox / Media Foundation），消除首次连接时的冷启动耗时
        let _ = std::thread::Builder::new()
            .name("airhand-enc-prewarm".into())
            .spawn(|| {
                let _ = encoder::available_codecs();
                let _ = encoder::supports_chroma_444();
            });
        let gate = DesktopGate::load(hub.clone());
        let reclaim = config::settings().code();
        let initial_code = hub
            .borrow()
            .host
            .code
            .or_else(|| reclaim.map(|r| r.code))
            .map(|c| format!("{c:06}"))
            .unwrap_or_default();
        let (code_tx, code_rx) = tokio::sync::watch::channel(initial_code);
        let (lan_kick_tx, lan_kick_rx) =
            tokio::sync::watch::channel(airhand_proto::session::ByeReason::Kicked);
        let (hostname, os) = crate::sysinfo::host_identity();
        let end_hub = hub.clone();
        let end_gate = gate.clone();
        let inproc_gate = gate.clone();
        let local_connector: Arc<dyn airhand_link::inproc::LocalHostConnector> =
            Arc::new(airhand_link::inproc::InProcHost::new(
                gate.clone(),
                hostname,
                os,
                code_rx,
                lan_kick_rx.clone(),
                Arc::new(move |session_id, clean| {
                    end_gate.session_ended(session_id);
                    end_hub.send_modify(|s| {
                        s.host.controllers.retain(|c| c.session_id != session_id)
                    });
                    gamepad::ended(session_id, clean);
                }),
                session::VIDEO_QUEUE,
                audio::QUEUE,
                move |session_id, ip, admitted, senders, lifetime| {
                    session::build_platform(
                        session_id,
                        ip,
                        inproc_gate.clone(),
                        &admitted,
                        senders,
                        lifetime,
                    )
                },
            ));
        let (cmd, rx) = mpsc::unbounded_channel();
        let task = tauri::async_runtime::spawn(run(
            hub,
            gate.clone(),
            reclaim,
            rx,
            code_tx,
            lan_kick_tx,
            lan_kick_rx,
        ));
        Self {
            task,
            cmd,
            gate,
            local_connector,
        }
    }

    pub fn send(&self, c: HostCmd) {
        let _ = self.cmd.send(c);
    }

    /// 本机的身份、配对码、配对过的控制端（托盘菜单里换配对码、忘掉配对过的控制端）
    pub fn gate(&self) -> &Arc<DesktopGate> {
        &self.gate
    }

    /// 本进程内的零回环被控端连接器（供 `:18443` iPad 扩展副屏免 QUIC、免双重加解密直连）。
    pub fn local_connector(&self) -> Arc<dyn airhand_link::inproc::LocalHostConnector> {
        self.local_connector.clone()
    }

    /// 向被控端发命令的另一个入口（系统服务里的被控端经命名管道收到托盘的命令）
    #[cfg_attr(not(windows), allow(dead_code))]
    pub fn commands(&self) -> mpsc::UnboundedSender<HostCmd> {
        self.cmd.clone()
    }
}

impl Drop for HostService {
    fn drop(&mut self) {
        // 中止任务会依次释放会话、QUIC 连接（自动向服务器发送关闭帧）
        self.task.abort();
    }
}

async fn run(
    hub: StatusHub,
    gate: Arc<DesktopGate>,
    reclaim: Option<Reclaim>,
    mut cmds: mpsc::UnboundedReceiver<HostCmd>,
    code_tx: tokio::sync::watch::Sender<String>,
    lan_kick_tx: tokio::sync::watch::Sender<airhand_proto::session::ByeReason>,
    lan_kick_rx: tokio::sync::watch::Receiver<airhand_proto::session::ByeReason>,
) {
    let events = Arc::new(TrayStatus(hub.clone(), gate.clone(), code_tx.clone()));

    // Single unified command router shared by both `HostService::send` and Windows service
    // `HostService::commands` (`winsvc/agent.rs`), ensuring KickAll/NewCode always kicks
    // active LAN & in-process sessions and handles offline `NewCode` gate resets consistently.
    let (relay_tx, relay_rx) = mpsc::unbounded_channel();
    let cmd_hub = hub.clone();
    let cmd_gate = gate.clone();
    let _cmd_router = airhand_link::tasks::OwnedTask(tokio::spawn(async move {
        while let Some(c) = cmds.recv().await {
            if c == HostCmd::NewCode {
                code_tx.send_replace(String::new());
            }
            let _ = lan_kick_tx.send(c.reason());
            if c == HostCmd::NewCode && cmd_hub.borrow().host.server != ServerState::Connected {
                cmd_gate.reset();
            }
            let _ = relay_tx.send(c);
        }
    }));

    // Start standalone LAN direct listener OUTSIDE the relay reconnect loop (Carbon C1)
    // so paired peers on the same LAN can connect even when the Relay server is offline.
    let lan_events = events.clone();
    let lan_gate = gate.clone();
    let _lan_hub = airhand_link::lan::LanHub::start(
        gate.public_key(),
        lan_kick_rx,
        Arc::new(move |sid| lan_events.ended(sid)),
        move |inc| {
            let gate = lan_gate.clone();
            async move {
                let _ = session::run(inc, gate).await;
            }
        },
    )
    .inspect_err(|e| warn!("LAN direct hub unavailable: {e:#}"))
    .ok();

    airhand_link::host::run(
        config::link(),
        config::persistent(),
        reclaim,
        events,
        move |inc| {
            let gate = gate.clone();
            async move {
                let _ = session::run(inc, gate).await;
            }
        },
        relay_rx,
    )
    .await;
}

/// 被控端的状态写进托盘的 [`StatusHub`]，控制码保存在 config.toml 里
struct TrayStatus(
    StatusHub,
    Arc<DesktopGate>,
    tokio::sync::watch::Sender<String>,
);

/// 保存控制码（找不到配置文件的位置时什么也不做）。写不进去只是下次启动时换一个控制码，不影响这次运行
async fn save_code(code: Option<Reclaim>) {
    let r = tokio::task::spawn_blocking(move || config::save_code(code)).await;
    if let Ok(Err(e)) = r {
        warn!("can't save the control code: {e:#}");
    }
}

impl HostEvents for TrayStatus {
    fn server(&self, state: ServerState) {
        self.0.send_if_modified(|st| {
            let changed = st.host.server != state;
            st.host.server = state;
            changed
        });
    }

    async fn registered(&self, code: Reclaim, changed: bool) {
        if changed {
            save_code(Some(code)).await;
        }
        self.2.send_replace(format!("{:06}", code.code));
        self.0.send_modify(|s| s.host.code = Some(code.code));
    }

    async fn released(&self) {
        self.2.send_replace(String::new());
        save_code(None).await;
    }

    fn ended(&self, session_id: u64) {
        self.1.session_ended(session_id);
        self.0
            .send_modify(|s| s.host.controllers.retain(|c| c.session_id != session_id));
    }

    fn offline(&self) {
        // Relay dropped: clear only Relay sessions; keep active LAN direct sessions intact.
        self.1.clear_relay_sessions();
        self.0.send_modify(|s| {
            s.host.code = None;
            s.host
                .controllers
                .retain(|c| airhand_link::lan::is_lan_session(c.session_id));
        });
    }

    fn kicked(&self, cmd: HostCmd) {
        // 更换控制码：配对码也换一个，配对过的控制端全部忘掉（被断开的人不能拿着旧的配对连回来）
        if cmd == HostCmd::NewCode {
            self.1.reset();
        }
    }

    fn wake_lan(&self, mac: [u8; 6], from: &str) {
        let from = from.to_string();
        if let Err(e) = std::thread::Builder::new()
            .name("airhand-wol-relay".into())
            .spawn(move || match crate::wol::send_mac(mac) {
                Ok(sent) => tracing::info!(
                    from = %from,
                    mac = %airhand_proto::format_mac(mac),
                    sent,
                    "broadcasted relayed Wake-on-LAN magic packets"
                ),
                Err(e) => warn!(
                    from = %from,
                    mac = %airhand_proto::format_mac(mac),
                    "relayed Wake-on-LAN broadcast failed: {e}"
                ),
            })
        {
            warn!("can't spawn relayed WOL thread: {e}");
        }
    }
}
