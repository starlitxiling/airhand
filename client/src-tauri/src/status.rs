//! 全局运行状态（模式 / 被控端 / 控制端与服务器的连接），托盘菜单据此刷新。

use std::sync::Arc;

use airhand_link::ServerState;
use airhand_link::net::Report;
use airhand_proto::signal::Peer;
use serde::{Deserialize, Serialize};
use tokio::sync::watch;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Mode {
    /// 被控端（默认）。Windows 安装版的被控端一直在系统服务里运行，这里只表示控制台没有打开
    Host,
    /// 控制端（控制台打开着）
    Controller,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AppStatus {
    pub mode: Mode,
    /// 被控端
    pub host: HostStatus,
    /// 控制端与服务器的连接（控制端模式）
    pub controller: ServerState,
    /// Windows 安装版：被控端运行在系统服务里（见 [`crate::winsvc`]）；被控端在本进程里运行时为 `None`
    pub service: Option<ServiceStatus>,
    /// macOS：登录时自动启动（见 [`crate::login_item`]）。不是从 App 运行（开发时直接运行可执行文件）、
    /// 或者还没查到时为 `None`
    #[cfg(target_os = "macos")]
    pub(crate) login_item: Option<crate::login_item::State>,
}

impl Default for AppStatus {
    fn default() -> Self {
        Self {
            mode: Mode::Host,
            host: HostStatus::default(),
            controller: ServerState::Connecting,
            service: None,
            #[cfg(target_os = "macos")]
            login_item: None,
        }
    }
}

/// 被控端的状态。Windows 安装版由系统服务里的被控端经命名管道发给托盘（见 `winsvc::ipc`）
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HostStatus {
    pub server: ServerState,
    /// 控制码（已连接时有效）
    pub code: Option<u32>,
    /// 正在控制本机的控制端
    pub controllers: Vec<Controller>,
    /// 配对码（6 位数字，见 `airhand_proto::handshake` 的"配对"）。`None`：还不知道（被控端还没启动、托盘还没连上服务里的被控端）
    #[serde(default)]
    pub pairing: Option<String>,
    /// 有人多次输错配对码，配对暂停了：本机用户换一个配对码才恢复
    #[serde(default)]
    pub pairing_locked: bool,
    /// 配对过的控制端有几个
    #[serde(default)]
    pub paired: usize,
    /// 当前是否开启了隐私屏（防窥黑屏）
    #[serde(default)]
    pub privacy_screen: bool,
    /// 当前配置的隐私屏自定义壁纸路径（`None` 表示默认纯黑屏）
    #[serde(default)]
    pub privacy_wallpaper: Option<String>,
    /// macOS 被控端自动接收远程文件的保存目录（`None` 表示手动点击托盘接收）
    #[serde(default)]
    pub auto_receive_dir: Option<String>,
}

impl Default for HostStatus {
    fn default() -> Self {
        Self {
            server: ServerState::Connecting,
            code: None,
            controllers: Vec::new(),
            pairing: None,
            pairing_locked: false,
            paired: 0,
            privacy_screen: false,
            privacy_wallpaper: None,
            auto_receive_dir: None,
        }
    }
}

/// Windows 安装版：系统服务里的被控端
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ServiceStatus {
    /// 托盘连上了服务里的被控端（没连上时 [`AppStatus::host`] 没有意义）
    pub connected: bool,
    /// 服务在运行（没连上的话：被控端正在启动，或者在另一个用户的会话里）
    pub running: bool,
    /// 本会话不是控制台会话：被控端在屏幕前的另一个用户那里运行（快速切换用户、远程桌面）
    pub elsewhere: bool,
    /// 开机自动启动
    pub autostart: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Controller {
    pub session_id: u64,
    pub peer: Peer,
    /// 端到端握手之后才有：安全码（控制端显示的是同一个，见 `airhand_proto::handshake`）
    #[serde(default)]
    pub safety: Option<String>,
}

pub type StatusHub = Arc<watch::Sender<AppStatus>>;

pub fn new_hub() -> StatusHub {
    Arc::new(watch::Sender::new(AppStatus::default()))
}

/// 把控制端与服务器的连接状态写进 `hub`
pub fn controller_reporter(hub: &StatusHub) -> Report {
    let hub = hub.clone();
    Arc::new(move |s| {
        hub.send_if_modified(|st| {
            let changed = st.controller != s;
            st.controller = s;
            changed
        });
    })
}

// ───────────────────────────── 主窗口的"本机" ─────────────────────────────

/// 主窗口里"本机"那一块（主页的控制码、配对码、谁在控制本机，设置里本机的选项）显示的。
/// 主窗口打开时取一次（`host_state` 命令），之后有变化时发 `host-changed` 事件（见 `crate::run`）。
/// 和界面之间的 JSON 是 camelCase（见 `client/src/lib/api.ts` 的 `HostState`）
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct HostView {
    /// 本机有被控端（调试构建只当控制端时没有：主窗口里不显示"本机"）
    pub available: bool,
    /// 被控端在不在运行：`running`；Windows 安装版的服务没在运行 `stopped`、正在启动 `starting`、
    /// 在屏幕前的另一个用户那里运行 `elsewhere`（这三种时下面的状态没有意义）
    pub runtime: &'static str,
    pub server: ServerState,
    /// 控制码（6 位数字，连上服务器时才有）
    pub code: Option<String>,
    pub pairing: Option<String>,
    pub pairing_locked: bool,
    pub paired: usize,
    pub controllers: Vec<ControllerView>,
    /// 开机 / 登录时自动启动。`None`：这里没有这一项（Linux、调试构建）
    pub autostart: Option<AutostartView>,
    /// macOS：还没授予的权限（都授予了、不是 macOS 时为 `None`）
    pub permissions: Option<Permissions>,
    /// macOS：可以在设置里卸载（是从 App 运行的）
    pub can_uninstall: bool,
    /// 当前是否开启了防窥隐私屏
    pub privacy_screen: bool,
    /// 当前配置的防窥隐私屏自定义壁纸路径
    pub privacy_wallpaper: Option<String>,
    /// macOS：被控端自动接收远程文件的保存目录
    pub auto_receive_dir: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ControllerView {
    pub id: u64,
    pub name: String,
    pub ip: String,
    pub safety: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AutostartView {
    pub on: bool,
    /// 能不能切换（Windows 安装版没连上服务里的被控端时不能；macOS 不在"应用程序"文件夹里时不能）
    pub enabled: bool,
    /// macOS：`notInstalled`（先拖进"应用程序"文件夹）、`needsApproval`（要在系统设置里允许）
    pub note: Option<&'static str>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Permissions {
    /// 缺"屏幕与系统录音"
    pub screen: bool,
    /// 缺"辅助功能"
    pub input: bool,
}

impl HostView {
    /// `hosting`：本机有被控端（本进程里的，或者 Windows 安装版服务里的）
    pub fn of(st: &AppStatus, hosting: bool) -> Self {
        let h = &st.host;
        let runtime = match st.service {
            Some(s) if s.connected => "running",
            Some(s) if !s.running => "stopped",
            Some(s) if s.elsewhere => "elsewhere",
            Some(_) => "starting",
            None => "running",
        };
        let code = match (&h.server, h.code) {
            (ServerState::Connected, Some(c)) => Some(format!("{c:06}")),
            _ => None,
        };
        Self {
            available: hosting,
            runtime,
            server: h.server.clone(),
            code,
            pairing: h.pairing.clone(),
            pairing_locked: h.pairing_locked,
            paired: h.paired,
            controllers: h
                .controllers
                .iter()
                .map(|c| ControllerView {
                    id: c.session_id,
                    name: c.peer.name.clone(),
                    ip: c.peer.ip.to_string(),
                    safety: c.safety.clone(),
                })
                .collect(),
            autostart: autostart(st),
            permissions: permissions(hosting),
            can_uninstall: can_uninstall(),
            privacy_screen: h.privacy_screen,
            privacy_wallpaper: h.privacy_wallpaper.clone(),
            auto_receive_dir: h.auto_receive_dir.clone(),
        }
    }
}

#[cfg(windows)]
fn autostart(st: &AppStatus) -> Option<AutostartView> {
    st.service.map(|s| AutostartView {
        on: s.autostart,
        enabled: s.connected,
        note: None,
    })
}

#[cfg(target_os = "macos")]
fn autostart(st: &AppStatus) -> Option<AutostartView> {
    use crate::login_item::State;
    st.login_item.map(|s| AutostartView {
        on: s == State::On,
        enabled: s != State::NotInstalled,
        note: match s {
            State::NotInstalled => Some("notInstalled"),
            State::NeedsApproval => Some("needsApproval"),
            State::On | State::Off => None,
        },
    })
}

#[cfg(not(any(windows, target_os = "macos")))]
fn autostart(_: &AppStatus) -> Option<AutostartView> {
    None
}

#[cfg(target_os = "macos")]
fn permissions(hosting: bool) -> Option<Permissions> {
    if !hosting {
        return None;
    }
    let p = crate::host::macos::permissions();
    (!p.screen || !p.input).then_some(Permissions {
        screen: !p.screen,
        input: !p.input,
    })
}

#[cfg(not(target_os = "macos"))]
fn permissions(_: bool) -> Option<Permissions> {
    None
}

#[cfg(target_os = "macos")]
fn can_uninstall() -> bool {
    crate::login_item::bundle().is_some()
}

#[cfg(not(target_os = "macos"))]
fn can_uninstall() -> bool {
    false
}
