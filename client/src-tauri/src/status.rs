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

impl AppStatus {
    /// 托盘始终显示被控端状态（Windows 运行于系统服务，macOS / Linux 运行于进程内常驻后台服务，打开控制台也不下线）
    pub fn shows_host(&self) -> bool {
        true
    }
}

/// 被控端的状态。Windows 安装版由系统服务里的被控端经命名管道发给托盘（见 `winsvc::ipc`）
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HostStatus {
    pub server: ServerState,
    /// 控制码（已连接时有效）
    pub code: Option<u32>,
    /// 本机被控端公钥（64 位十六进制，非敏感；供本机 MCP 回环连接校验身份）
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub host_key: Option<String>,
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
    /// 隐私屏历史壁纸路径列表（最近使用在前，最多 10 张；切换纯黑息屏时保留历史）
    #[serde(default)]
    pub privacy_wallpaper_history: Vec<String>,
    /// macOS 被控端自动接收远程文件的保存目录（`None` 表示手动点击托盘接收）
    #[serde(default)]
    pub auto_receive_dir: Option<String>,
}

impl Default for HostStatus {
    fn default() -> Self {
        Self {
            server: ServerState::Connecting,
            code: None,
            host_key: None,
            controllers: Vec::new(),
            pairing: None,
            pairing_locked: false,
            paired: 0,
            privacy_screen: false,
            privacy_wallpaper: None,
            privacy_wallpaper_history: Vec::new(),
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
    /// 单窗口远程应用会话
    #[serde(default)]
    pub application: bool,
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
