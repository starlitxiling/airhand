//! 控制端服务：维护与服务器的连接（自动重连），管理多个并发会话。
//!
//! 与界面无关。三种界面（桌面版的 WebView、网页控制台的浏览器、Android）用同一套接口：
//!
//! * 界面 → 服务：[`ControllerService::connect`] 开始会话（[`ConnectOptions`]），之后都是 [`Command`]（JSON 形状三边一样）；
//! * 服务 → 界面：会话的画面、光标、声音是媒体包（[`airhand_proto::media`]，原样转交），
//!   其它是 [`SessionEvent`]（JSON），都交给 [`SessionUi`]。
//!
//! 界面的 JSON 全都是 camelCase：字段名、枚举值（`"h264"`、`"android"`、`"quickSettings"`）、
//! 带字段的枚举用一个字段标明是哪一种（命令 `cmd`、事件和输入 `type`、问题和提示 `kind`）。
//! 样例见 `crates/airhand-link/tests/protocol.json`，三种界面的测试都读它。
//!
//! 界面和本服务可以在同一台电脑上（桌面版、Android），也可以是经网络连过来的浏览器（网页版），
//! 区别见 [`Frontend`]。
//!
//! # 被控端掉线后的重连
//!
//! 会话断了由控制台决定是否重连（再调用一次 [`ControllerService::connect`]）。连上时得到的重连凭证
//!（[`SessionInfo::resume`]，见 `airhand_proto::signal` 模块说明）由控制台保管，重连时带上：
//! 这样的重连不会被服务器当成猜码而限速。被控端不在线时 `connect` 返回 [`Problem::HostOffline`]，
//! 被控端重新上线时服务器通知，本服务调用 [`HostOnline`]，控制台这时再连一次即可，等待期间不需要反复尝试。
//! 与服务器的连接断过之后服务器不再记得谁在等谁，控制台在重新连上服务器时再连一次（还不在线的话会重新登记）。
//!
//! 凭证作废了（被控端的用户断开过所有控制端，或者换了控制码）时 `connect` 返回 [`Problem::Kicked`]：
//! 自动重连就此停下；用户自己要连的（例如从"我的设备"打开）就不带凭证再连一次。
//!
//! # 端到端加密
//!
//! `connect` 发起会话时就带着握手的第一条消息（[`crate::secure::initiate`]，协议见 `airhand_proto::handshake`），
//! 服务器批准之后在控制通道上做完（[`establish`]），之后每条通道的每一帧都是密文。本机的身份（[`Identity`]）由平台保存，
//! 启动服务时给进来；被控端的公钥由界面保管（"我的设备"，和重连凭证一样，见 [`ConnectOptions::host_key`]）：
//!
//! * 第一次连（界面没有它的公钥）：记下对方的公钥（[`SessionInfo::host_key`]），界面保存下来；
//! * 之后只认它：对不上返回 [`Problem::HostKeyChanged`]，不自动重连，由用户决定要不要相信新的身份
//!   （不带公钥再连一次）；
//! * 被控端要求配对时返回 [`Problem::PairingRequired`]：界面请用户输入对方托盘里的配对码，带着它再连一次
//!   （[`ConnectOptions::pairing`]）。配对之后被控端记住本机，以后不用再输；
//! * [`SessionInfo::safety`] 是安全码：被控端显示的是同一个，第一次连接时两边的人可以对一下。
//!
//! # 通道和数据报
//!
//! 一条服务器连接上可能有好几个会话：连接的 [`Router`] 按会话 ID 把被控端的通道（单向流）和数据报
//! （声音、控制数据报）交给对应的会话（见 [`crate::lanes`]），会话的 [`HostReceiver`] 把它们解密、交出来。
//!
//! # 直连
//!
//! 会话开始之后被控端发来候选地址，控制端从连服务器的那个 endpoint 连过去（见 [`crate::direct`]）。
//! 连上了对界面没有什么不同，只是更快；画面从直连来的时候 [`SessionEvent::Stats`] 的 `direct` 是 true。
//!
//! # 麦克风
//!
//! 被控端用 [`SessionEvent::Mic`] 说明它能不能接麦克风。
//! 界面打开麦克风（[`Command::Mic`]）之后自己采集、编码，把打好的声音包交给 [`ControllerService::mic`]：
//! 这里带上之前几包的副本、加密，发成声音数据报（走画面来的那条路）。界面不知道有冗余、有几条路。
//!
//! # 手柄
//!
//! 被控端用 [`SessionEvent::Gamepad`] 说明它能不能接手柄（见 `airhand_proto::session` 的"手柄"），能接时界面把本机
//! 手柄的状态当作输入发过去（`{"type":"gamepad","pad":0,...}`、拔掉时 `gamepadRemoved`，和键盘鼠标在同一个
//! [`Command::Input`] 里），游戏让手柄震动时收到 [`SessionEvent::Rumble`]。同一个手柄只有摇杆、扳机变了的相邻几个状态
//! 在排队时合并；不在原位的手柄每隔一会儿再发一次，丢掉排着的输入时补上每个手柄现在的样子：被控端放回原位之后
//! 按着不动的不会一直是松开的（见 [`queue`]）。

pub(crate) mod cursor;
mod link;
pub(crate) mod queue;
mod receiver;
pub(crate) mod session;

use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use crate::direct;
use crate::files::{Files, Provider, RemoteOffer};
use crate::lanes::Router;
use crate::secure::{self, Identity, InitiatorParams};
use crate::tasks::OwnedTask;
use crate::wire::{read_msg, write_msg};
use airhand_proto::files::FileMsg;
use airhand_proto::framing;
use airhand_proto::handshake::SEAL_OVERHEAD;
use airhand_proto::media;
use airhand_proto::session::{
    ControllerMsg, InputEvent, MAX_CLIPBOARD_TEXT, PowerAction, QualitySettings, StreamView,
    SystemStatusReply,
};
use airhand_proto::signal::{
    ClientMsg, DevicePresence, MAX_WATCHED_DEVICES, ResumeToken, ServerMsg, SessionGrant,
    WatchedDevice, WolRelayPeer, connect_outcome,
};
use airhand_proto::tools::{
    FS_CHUNK, FsCtrlMsg, FsHostMsg, MAX_TERM_CHUNK, TermCtrlMsg, VirtualDisplayReq,
};
use airhand_proto::{MAX_SIGNAL_MSG, Role};
use anyhow::{Result, anyhow};
use bytes::Bytes;
use quinn::{Connection, Endpoint};
use serde::{Deserialize, Serialize};
use tokio::runtime::Handle;
use tokio::sync::{mpsc, oneshot, watch};
use tokio::task::{AbortHandle, JoinHandle};
use tracing::{debug, info, warn};

use crate::net::{self, LinkConfig, Reconnect, Report};
use crate::tunnel::{ControllerTunnels, PortForwardInfo};
use crate::{Problem, ServerState};
pub use link::{Established, establish};
pub(crate) use link::establish_with_paths;
pub use receiver::{FromHost, HostReceiver};
pub use session::{HealthAction, NoticeView, SessionEvent, SessionHealth, SessionUi, UiClosed};

/// 桌面版检查本机剪贴板变化的间隔
pub const CLIPBOARD_POLL: Duration = Duration::from_millis(300);

/// 大块通道（剪贴板、终端输出、端口映射数据块）队列容量
const BULK_QUEUE: usize = 64;
/// 麦克风的声音包最多排着这么多个没发出去（约 320 ms），再多就丢：本来就是数据报
const MIC_QUEUE: usize = 16;
/// 本机刚公告了文件时，输入最多扣住这么久等被控端放好（见 [`ControllerService::command`] 的输入）
const HOLD_INPUT: Duration = Duration::from_secs(1);

/// 发给被控端的文件消息（见 [`crate::files::Peer`]）：控制通道上的经命令队列，大块通道上的（公告、列表）经大块通道。
/// 会话结束时（[`Files::close`]）放开它们
struct ControllerPeer(Mutex<Option<(queue::Sender, mpsc::Sender<Bytes>)>>);

impl crate::files::Peer for ControllerPeer {
    fn send(&self, msg: FileMsg) -> bool {
        let Some((tx, bulk)) = self.0.lock().unwrap().clone() else {
            return false;
        };
        let msg = ControllerMsg::Files(Some(msg));
        match msg.lane() {
            airhand_proto::SessionLane::Bulk => {
                let b = framing::encode_with_spare(&msg, SEAL_OVERHEAD);
                b.len() <= airhand_proto::MAX_BULK_MSG && bulk.try_send(Bytes::from(b)).is_ok()
            }
            _ => tx.send(msg).is_ok(),
        }
    }

    fn close(&self) {
        self.0.lock().unwrap().take();
    }
}

/// 本机剪贴板里有了什么（[`ClipboardSync::poll`]）
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Clip {
    Text(String),
    /// 复制了文件（用户选中的那几个路径，见 [`crate::files`]）
    Files(Vec<std::path::PathBuf>),
    /// 复制了内存位图/截图（无损 PNG 字节、像素宽高及归一化像素哈希）
    Image {
        png: Bytes,
        width: u32,
        height: u32,
        hash: u64,
    },
}

/// 本机剪贴板的双向同步（桌面版；实现见客户端的 `clipboard.rs`）。
pub trait ClipboardSync: Send + 'static {
    /// 每隔 [`CLIPBOARD_POLL`] 调用一次，只取已完成的读取结果；不得执行或等待系统剪贴板 IO。
    fn poll(&mut self) -> Option<Clip>;
    /// 写入被控端复制的文本
    fn apply(&self, text: String);
    /// 被控端复制了文件：放进本机剪贴板，本机有程序粘贴时才去取（见 [`crate::files`]）。放好了（放不了也要）调用
    /// [`RemoteOffer::ready`]。默认：这个平台放不了
    fn apply_files(&self, offer: RemoteOffer) {
        offer.ready();
    }
    /// 被控端复制了内存位图/截图：经文件通道拉取 PNG 并写入本机原生图片剪贴板
    fn apply_image(&self, offer: RemoteOffer) {
        let _ = offer;
    }
}

/// 控制台在哪里。
pub enum Frontend {
    /// 桌面控制台：本服务同步这台电脑的剪贴板
    Desktop {
        clipboard: Box<dyn ClipboardSync>,
        /// 是否同步剪贴板（之后可用 [`Command::ClipboardSync`] 切换）
        sync: bool,
    },
    /// 剪贴板由界面自己同步（网页控制台的浏览器、Android）：被控端复制的文本作为
    /// [`SessionEvent::Clipboard`] 交给界面，界面复制的文本用 [`Command::Clipboard`] 发给被控端。
    ///
    /// 不管哪种界面，画面都由界面在最后一段（IPC / 网络）之后确认（[`Command::Ack`]），
    /// 被控端的在途帧控制因此把这一段也算进去，这段慢的时候画面不会在中间越积越多。
    Browser,
}

/// 服务器通知：控制码为 `code` 的被控端重新上线了，在等它的会话（[`Problem::HostOffline`]）现在重连
pub type HostOnline = Arc<dyn Fn(u32) + Send + Sync>;

/// 界面对一个会话的操作。JSON：`{"cmd": "input", "sid": 1, "events": [{"type": "releaseAll"}]}`，三种界面一样
/// （桌面版和网页版经 WebSocket，见 [`crate::console`]；Android 经 JNI）。
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(tag = "cmd", rename_all = "camelCase", rename_all_fields = "camelCase")]
pub enum Command {
    /// 输入事件（同一批里相邻的鼠标移动会合并）
    Input {
        sid: u32,
        events: Vec<InputEvent>,
    },
    Settings {
        sid: u32,
        settings: QualitySettings,
    },
    /// 请被控端马上给第 `stream` 路画面编一个关键帧（解码器出错、刚切回这个会话）
    Keyframe {
        sid: u32,
        #[serde(default)]
        stream: u8,
    },
    /// 只看被控端的第 `index` 个显示器（这一路画面的大小只看画质设置）
    Display {
        sid: u32,
        index: u8,
    },
    /// 应用会话：选择一个窗口，或停止采集并刷新列表。
    Application {
        sid: u32,
        window: Option<u32>,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        dedicated: bool,
    },
    /// 应用会话：仅关闭指定的远端子窗口，不断开主应用会话。
    CloseApplicationWindow {
        sid: u32,
        window: u32,
    },
    /// 看被控端的哪几个显示器：第 `i` 项是第 `i` 路画面，带着它按显示的大小要的短边上限
    /// （见 `airhand_proto::session` 的"多屏"）
    View {
        sid: u32,
        streams: Vec<StreamView>,
    },
    /// 开启 / 关闭被控端的声音
    Audio {
        sid: u32,
        enabled: bool,
    },
    /// 打开 / 关闭本机的麦克风（见模块说明的"麦克风"）：打开之后界面把声音包交给 [`ControllerService::mic`]。
    /// 被控端不支持时什么也不做
    Mic {
        sid: u32,
        enabled: bool,
    },
    /// 请求远端 macOS 被控端一键安装、升级或重载虚拟麦克风驱动
    SetupMicDriver {
        sid: u32,
    },
    /// 开启 / 关闭被控端隐私屏（防窥黑屏）
    Privacy {
        sid: u32,
        enabled: bool,
    },
    /// 远程电源操作（锁屏 / 睡眠 / 重启 / 关机）
    Power {
        sid: u32,
        action: PowerAction,
    },
    /// 断开会话时自动锁屏开关
    LockOnDisconnect {
        sid: u32,
        enabled: bool,
    },
    /// 开启 / 关闭被控端外放静音（声音仅传给控制端，被控端扬声器不出声）
    HostMute {
        sid: u32,
        enabled: bool,
    },
    /// 把界面复制的文本发给被控端（网页版、Android：剪贴板由界面自己读）。走大块通道，网络慢、
    /// 前面还排着好几次没发完时丢掉这一次
    Clipboard {
        sid: u32,
        text: String,
    },
    /// 打开 / 关闭剪贴板同步（桌面版：由本服务同步这台电脑的剪贴板）
    ClipboardSync {
        sid: u32,
        enabled: bool,
    },
    /// 界面这边的剪贴板换成了文字以外的东西、清空了（网页版、Android：界面自己读剪贴板）：之前公告的文件不再是最新的
    /// （公告文件见 [`ControllerService::offer_files`]）
    ClipboardCleared {
        sid: u32,
    },
    /// 界面收到了第 `stream` 路画面的第 `seq` 帧（累积确认），见 [`SessionUi::packet`]
    Ack {
        sid: u32,
        seq: u32,
        #[serde(default)]
        stream: u8,
    },
    /// 开启 / 关闭观看模式（旁观防误触：拦截一切鼠标键盘输入与剪贴板写入）
    ViewOnly {
        sid: u32,
        enabled: bool,
    },
    /// 请求被控端开启、调整或关闭按需虚拟扩展副屏
    VirtualDisplay {
        sid: u32,
        enabled: bool,
        #[serde(default)]
        width: u32,
        #[serde(default)]
        height: u32,
        #[serde(default)]
        hi_dpi: bool,
        #[serde(default)]
        refresh_hz: u16,
        #[serde(default)]
        keep_warm: Option<bool>,
        #[serde(default)]
        placement: Option<String>,
    },
    /// 打开或重连一个免亮屏加密伪终端
    TermOpen {
        sid: u32,
        term_id: u32,
        cols: u16,
        rows: u16,
        #[serde(default)]
        cwd: Option<String>,
        #[serde(default)]
        shell: Option<String>,
        #[serde(default)]
        admin: bool,
    },
    /// 向伪终端发送输入字节（Base64）
    TermInput {
        sid: u32,
        term_id: u32,
        data_b64: String,
    },
    /// 调整伪终端行列尺寸
    TermResize {
        sid: u32,
        term_id: u32,
        cols: u16,
        rows: u16,
    },
    /// 关闭伪终端
    TermClose {
        sid: u32,
        term_id: u32,
    },
    /// 启停连续视频流编码（供跨屏键鼠直控 KVM 模式暂停视频以节省带宽与算力）
    VideoEnabled {
        sid: u32,
        enabled: bool,
    },
    /// 跨屏键鼠直控：请求 Windows 笔记本被控端临时点亮并切换到自带内置屏（关闭或断开时恢复原外接屏设置）
    HostInternalDisplay {
        sid: u32,
        enabled: bool,
    },
    /// 查询被控端当前锁屏 / UAC / CapsLock 状态（供控制台锁屏感知与加密自动解锁）
    QuerySystemStatus {
        sid: u32,
        #[serde(default)]
        req_id: u32,
    },
    /// 断开会话（先松开所有按着的键）
    Disconnect {
        sid: u32,
    },
}

impl Command {
    /// 这个命令针对的会话
    pub fn sid(&self) -> u32 {
        match self {
            Command::Input { sid, .. }
            | Command::Settings { sid, .. }
            | Command::Keyframe { sid, .. }
            | Command::Display { sid, .. }
            | Command::Application { sid, .. }
            | Command::CloseApplicationWindow { sid, .. }
            | Command::View { sid, .. }
            | Command::Audio { sid, .. }
            | Command::Mic { sid, .. }
            | Command::SetupMicDriver { sid }
            | Command::Privacy { sid, .. }
            | Command::Power { sid, .. }
            | Command::LockOnDisconnect { sid, .. }
            | Command::HostMute { sid, .. }
            | Command::Clipboard { sid, .. }
            | Command::ClipboardSync { sid, .. }
            | Command::ClipboardCleared { sid }
            | Command::Ack { sid, .. }
            | Command::ViewOnly { sid, .. }
            | Command::VirtualDisplay { sid, .. }
            | Command::TermOpen { sid, .. }
            | Command::TermInput { sid, .. }
            | Command::TermResize { sid, .. }
            | Command::TermClose { sid, .. }
            | Command::VideoEnabled { sid, .. }
            | Command::HostInternalDisplay { sid, .. }
            | Command::QuerySystemStatus { sid, .. }
            | Command::Disconnect { sid } => *sid,
        }
    }
}

type Pending = Arc<Mutex<HashMap<u32, oneshot::Sender<Result<SessionGrant, Problem>>>>>;
type PendingWol = Arc<Mutex<HashMap<u32, oneshot::Sender<u16>>>>;

/// 怎样连这台被控端（除了控制码），开始时的画质和声音。界面保管这些，下次连时带上。
///
/// JSON 是 camelCase，三种界面一样：`connect` 命令是它的字段加上 `code`（和各自的通道需要的，例如网页版的 `ch`）
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ConnectOptions {
    /// 重连凭证：之前连上这个控制码时得到的（[`SessionInfo::resume`]），第一次连接时为 `None`
    #[serde(default)]
    pub resume: Option<ResumeToken>,
    /// 之前记下的被控端公钥（[`SessionInfo::host_key`]，64 位十六进制）：只认它（见模块说明的"端到端加密"）
    #[serde(default)]
    pub host_key: Option<String>,
    /// 配对码（被控端要求配对时用户输入的，6 位数字）
    #[serde(default)]
    pub pairing: Option<String>,
    /// 开始时的画质：在端到端握手里交给被控端，它一开始就按这个建编码器
    #[serde(default)]
    pub settings: QualitySettings,
    /// 开始时要不要声音（同上）
    #[serde(default)]
    pub audio: bool,
    /// 开始时看哪几个显示器（同上，见 [`Command::View`]）；空的是只看主显示器
    #[serde(default)]
    pub view: Vec<StreamView>,
    /// 单窗口应用会话（Windows / macOS 被控端支持）：不传桌面，只列举并采集选定的单个窗口
    #[serde(default)]
    pub application: bool,
}

#[derive(Clone)]
struct Live {
    conn: Connection,
    /// 连服务器的 endpoint：直连也从它发起（同一个 socket，见 [`crate::direct`]）
    endpoint: Endpoint,
    /// 被控端的通道、数据报按会话交给会话
    router: Arc<Router>,
    tx: mpsc::Sender<ClientMsg>,
    pending: Pending,
    pending_wol: PendingWol,
    /// 一次粘贴经中转最多传多少（服务器在版本握手里说的，见 `airhand_proto::files`）
    file_limit: Option<u64>,
}

struct SessionHandle {
    #[cfg(feature = "console")]
    device: (u32, bool),
    tx: queue::Sender,
    /// 大块通道（剪贴板）：编码好的消息
    bulk: mpsc::Sender<Bytes>,
    task: AbortHandle,
    /// 桌面版：是否同步剪贴板
    clipboard: Option<Arc<AtomicBool>>,
    /// 每一路画面的帧什么时候到的：确认时带上（见 [`session::Arrivals`]）
    arrivals: Arc<Mutex<Vec<session::Arrivals>>>,
    /// 画面确认（控制数据报）
    feedback: Arc<session::Feedback>,
    mic: Mic,
    files: Files,
    /// 本机刚公告了文件、对方还没放好时扣住的输入（见 [`ControllerService::command`] 的输入）
    held: Arc<Mutex<Option<VecDeque<ControllerMsg>>>>,
    /// 被控端剪贴板里最新的文件（网页版、Android 从这里取，见 [`ControllerService::remote_files`]）
    remote: Arc<Mutex<Option<RemoteOffer>>>,
    /// 观看模式（旁观防误触）开关
    view_only: Arc<AtomicBool>,
    /// 本机端口映射实例集合
    tunnels: Arc<ControllerTunnels>,
    /// 远程文件管理器挂起请求表
    fs_pending: Arc<Mutex<HashMap<u32, oneshot::Sender<FsHostMsg>>>>,
    next_fs_req: Arc<AtomicU32>,
    /// 控制台内部解锁流程挂起的系统状态查询表（req_id 从 0x8000_0000 起与前端/MCP 隔离）
    status_pending: Arc<Mutex<HashMap<u32, oneshot::Sender<SystemStatusReply>>>>,
    next_status_req: Arc<AtomicU32>,
}

/// 一个会话的麦克风
struct Mic {
    tx: mpsc::Sender<Bytes>,
    /// 界面打开了麦克风（[`Command::Mic`]）：关着的时候交过来的包不发
    on: AtomicBool,
}

struct DeviceWatch {
    generation: u32,
    devices: Vec<WatchedDevice>,
    notify: Arc<dyn Fn(&DevicePresence) + Send + Sync>,
}

struct Inner {
    cfg: Arc<LinkConfig>,
    /// 本机的身份（端到端握手里的静态密钥）：被控端据此认出配对过的控制端
    identity: Identity,
    rt: Handle,
    live: Mutex<Option<Live>>,
    lan: Arc<crate::lan_discovery::LanBrowser>,
    sessions: Mutex<HashMap<u32, SessionHandle>>,
    next_req: AtomicU32,
    next_sid: AtomicU32,
    host_online: HostOnline,
    /// 与具体的信令连接无关。替换订阅不等待网络；掉线期间只保留最后一份。
    devices: watch::Sender<Option<DeviceWatch>>,
}

pub struct ControllerService {
    inner: Arc<Inner>,
    task: JoinHandle<()>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionInfo {
    pub sid: u32,
    pub code: String,
    pub host_name: String,
    pub host_os: String,
    /// 重连凭证：中转连接返回服务器签发的凭证；免中转 LAN 直连原样透传已有凭证（无则为 `None`，绝不伪造全零凭证）
    pub resume: Option<ResumeToken>,
    /// 被控端的公钥（64 位十六进制）：界面保存下来，之后连它时带上（[`ConnectOptions::host_key`]）
    pub host_key: String,
    /// 安全码（见模块说明的"端到端加密"）
    pub safety: String,
}

/// 统一的 `Command -> ControllerMsg` 语义分解（由 [`ControllerService::command`] 与 [`crate::inproc`] 共享单一真源）。
pub(crate) enum CommandAction {
    Input(Vec<InputEvent>),
    Control(ControllerMsg),
    AnyLane(ControllerMsg),
    Keyframe { stream: u8 },
    Mic { enabled: bool },
    Clipboard { text: String },
    ClipboardSync { enabled: bool },
    ClipboardCleared,
    Ack { stream: u8, seq: u32 },
    ViewOnly { enabled: bool },
    Disconnect,
}

pub(crate) fn classify_command(cmd: Command) -> Result<(u32, CommandAction), Problem> {
    let sid = cmd.sid();
    let action = match cmd {
        Command::Input { events, .. } => CommandAction::Input(events),
        Command::Settings { settings, .. } => {
            CommandAction::Control(ControllerMsg::Settings(settings.sanitized()))
        }
        Command::Keyframe { stream, .. } => CommandAction::Keyframe { stream },
        Command::Display { index, .. } => CommandAction::Control(ControllerMsg::SelectDisplay { index }),
        Command::Application {
            window, dedicated, ..
        } => CommandAction::Control(ControllerMsg::Application {
            id: window,
            dedicated: dedicated.then_some(true),
        }),
        Command::CloseApplicationWindow { window, .. } => {
            CommandAction::Control(ControllerMsg::CloseApplicationWindow { id: window })
        }
        Command::View { mut streams, .. } => {
            streams.truncate(airhand_proto::MAX_STREAMS as usize);
            CommandAction::Control(ControllerMsg::View { streams })
        }
        Command::Audio { enabled, .. } => CommandAction::Control(ControllerMsg::Audio { enabled }),
        Command::Mic { enabled, .. } => CommandAction::Mic { enabled },
        Command::SetupMicDriver { .. } => CommandAction::Control(ControllerMsg::SetupMicDriver),
        Command::Privacy { enabled, .. } => {
            CommandAction::Control(ControllerMsg::Privacy { enabled })
        }
        Command::Power { action, .. } => CommandAction::Control(ControllerMsg::Power { action }),
        Command::LockOnDisconnect { enabled, .. } => {
            CommandAction::Control(ControllerMsg::LockOnDisconnect { enabled })
        }
        Command::HostMute { enabled, .. } => {
            CommandAction::Control(ControllerMsg::HostMute { enabled })
        }
        Command::Clipboard { text, .. } => CommandAction::Clipboard { text },
        Command::ClipboardSync { enabled, .. } => CommandAction::ClipboardSync { enabled },
        Command::ClipboardCleared { .. } => CommandAction::ClipboardCleared,
        Command::Ack { seq, stream, .. } => CommandAction::Ack { stream, seq },
        Command::ViewOnly { enabled, .. } => CommandAction::ViewOnly { enabled },
        Command::VirtualDisplay {
            enabled,
            width,
            height,
            hi_dpi,
            refresh_hz,
            keep_warm,
            placement,
            ..
        } => CommandAction::Control(ControllerMsg::VirtualDisplay(VirtualDisplayReq {
            enabled,
            width: width.clamp(640, 7680),
            height: height.clamp(480, 4320),
            hi_dpi,
            refresh_hz: if refresh_hz == 0 {
                60
            } else {
                refresh_hz.clamp(24, 120)
            },
            keep_warm,
            placement,
        })),
        Command::TermOpen {
            term_id,
            cols,
            rows,
            cwd,
            shell,
            admin,
            ..
        } => CommandAction::Control(ControllerMsg::Term(Some(TermCtrlMsg::Open {
            term_id,
            cols: cols.clamp(20, 500),
            rows: rows.clamp(5, 250),
            cwd,
            shell,
            admin,
        }))),
        Command::TermInput {
            term_id, data_b64, ..
        } => {
            let data = crate::b64::decode(&data_b64)?;
            if data.is_empty() {
                return Ok((sid, CommandAction::Input(Vec::new())));
            }
            if data.len() > MAX_TERM_CHUNK {
                return Err(Problem::failed("terminal input chunk exceeds 64 KiB"));
            }
            CommandAction::AnyLane(ControllerMsg::Term(Some(TermCtrlMsg::Input {
                term_id,
                data,
            })))
        }
        Command::TermResize {
            term_id,
            cols,
            rows,
            ..
        } => CommandAction::Control(ControllerMsg::Term(Some(TermCtrlMsg::Resize {
            term_id,
            cols: cols.clamp(20, 500),
            rows: rows.clamp(5, 250),
        }))),
        Command::TermClose { term_id, .. } => {
            CommandAction::Control(ControllerMsg::Term(Some(TermCtrlMsg::Close { term_id })))
        }
        Command::VideoEnabled { enabled, .. } => {
            CommandAction::Control(ControllerMsg::SetVideoEnabled { enabled })
        }
        Command::HostInternalDisplay { enabled, .. } => {
            CommandAction::Control(ControllerMsg::HostInternalDisplay { enabled })
        }
        Command::QuerySystemStatus { req_id, .. } => {
            CommandAction::Control(ControllerMsg::QuerySystemStatus { req_id })
        }
        Command::Disconnect { .. } => CommandAction::Disconnect,
    };
    Ok((sid, action))
}

impl ControllerService {
    /// 在 `rt` 上启动服务：连接服务器并在掉线后自动重连，连接状态的变化通过 `report` 通知，
    /// 在等的被控端上线了通过 `host_online` 通知。`identity` 是本机的身份（平台保存，见模块说明的"端到端加密"）。
    /// 服务被 drop 时断开所有会话和连接。
    pub fn start(
        cfg: Arc<LinkConfig>,
        rt: Handle,
        report: Report,
        host_online: HostOnline,
        identity: Identity,
    ) -> Self {
        let lan = {
            let _enter = rt.enter();
            crate::lan_discovery::LanBrowser::start()
        };
        let inner = Arc::new(Inner {
            cfg,
            identity,
            rt: rt.clone(),
            live: Mutex::default(),
            lan,
            sessions: Mutex::default(),
            next_req: AtomicU32::new(0),
            next_sid: AtomicU32::new(0),
            host_online,
            devices: watch::Sender::new(None),
        });
        let task = rt.spawn(run(inner.clone(), report));
        Self { inner, task }
    }

    /// 替换本服务器上订阅的设备。与等待重连的会话无关；空列表取消订阅。
    /// 界面在服务器断开时清除快照，重连后的快照仍带着当前的 `generation`。
    pub fn watch_devices(
        &self,
        generation: u32,
        devices: Vec<WatchedDevice>,
        notify: impl Fn(&DevicePresence) + Send + Sync + 'static,
    ) -> Result<(), Problem> {
        if devices.len() > MAX_WATCHED_DEVICES {
            return Err(Problem::failed("too many watched devices"));
        }
        self.inner.devices.send_replace(Some(DeviceWatch {
            generation,
            devices,
            notify: Arc::new(notify),
        }));
        Ok(())
    }

    /// 连接控制码为 `code` 的被控端（用户输入的样子，允许空格 / 短横线）。
    /// `opts`：重连凭证、记下的被控端公钥、配对码、开始时的画质和声音（见 [`ConnectOptions`]）
    pub async fn connect(
        &self,
        code: &str,
        opts: ConnectOptions,
        ui: Arc<dyn SessionUi>,
        frontend: Frontend,
    ) -> Result<SessionInfo, Problem> {
        let code = airhand_proto::parse_code(code).ok_or(Problem::InvalidCode)?;
        let pairing = match opts.pairing.as_deref().map(str::trim) {
            None | Some("") => None,
            Some(p) => Some(airhand_proto::parse_pairing(p).ok_or(Problem::PairingFailed)?),
        };
        let host_key = match opts.host_key.as_deref() {
            None | Some("") => None,
            Some(k) => {
                Some(secure::unhex32(k).ok_or_else(|| Problem::failed("invalid saved host key"))?)
            }
        };
        // 端到端握手的第一条消息随请求一起发给服务器，它转给被控端（见模块说明的"端到端加密"）。
        // 开始时的画质和声音在介绍里：被控端一开始就按它建编码器，不用先按默认设置建一个再重建
        let mut intro = secure::controller_intro(
            &self.inner.cfg.name,
            &self.inner.cfg.os,
            opts.settings,
            opts.audio,
            opts.view,
        );
        if opts.application {
            intro.mode = airhand_proto::handshake::SessionMode::Application;
        } else {
            intro.cursor_pos = true;
        }
        let resume = opts.resume;

        // LAN Direct-First for already-paired peers (`host_key` known, not pairing):
        // works even when the Relay server is offline or unreachable.
        let mut lan_auth_problem: Option<Problem> = None;
        if let Some(hk) = host_key
            && pairing.is_none()
        {
            let lan_addrs = self.inner.lan.lookup(&hk, Duration::from_millis(220)).await;
            if !lan_addrs.is_empty()
                && let Ok((lan_initiator, lan_init)) = secure::initiate(InitiatorParams {
                    code,
                    me: &self.inner.identity,
                    host_key: Some(hk),
                    pairing: None,
                    intro: &intro,
                })
            {
                match crate::lan::connect(
                    &lan_addrs,
                    lan_initiator,
                    lan_init,
                    Duration::from_millis(900),
                )
                .await
                {
                    Ok(lan_conn) => {
                        info!(
                            code,
                            addr = %lan_conn.remote_addr,
                            "connected directly over LAN without relay"
                        );
                        let grant = SessionGrant {
                            session_id: lan_conn.session_id,
                            host_name: String::new(),
                            host_os: String::new(),
                            resume: [0u8; 16],
                            observed: lan_conn.remote_addr,
                        };
                        let lan_keepalive: Box<dyn std::any::Any + Send> =
                            Box::new((lan_conn._endpoint, lan_conn._router));
                        return Ok(self.finish_connect(
                            code,
                            grant,
                            resume,
                            lan_conn.established,
                            None,
                            None,
                            ui,
                            frontend,
                            opts.application,
                            Some(lan_keepalive),
                        ));
                    }
                    Err(e) => {
                        debug!(code, "LAN direct failed, falling back to relay: {e:#}");
                        self.inner.lan.evict(&hk);
                        if let Some(p) = e.downcast_ref::<Problem>()
                            && matches!(
                                p,
                                Problem::PairingRequired
                                    | Problem::PeerIncompatible { .. }
                                    | Problem::ApplicationUnavailable
                            )
                        {
                            lan_auth_problem = Some(p.clone());
                        }
                    }
                }
            }
        }

        let live = match self.inner.live.lock().unwrap().clone() {
            Some(live) => live,
            None => return Err(lan_auth_problem.unwrap_or(Problem::NotConnected)),
        };

        let (initiator, init) = secure::initiate(InitiatorParams {
            code,
            me: &self.inner.identity,
            host_key,
            pairing: pairing.as_deref(),
            intro: &intro,
        })
        .map_err(Problem::failed)?;
        let req_id = self.inner.next_req.fetch_add(1, Ordering::Relaxed);
        let (otx, orx) = oneshot::channel();
        {
            let mut pending = live.pending.lock().unwrap();
            if pending.len() >= 64 {
                return Err(Problem::failed("too many pending connections"));
            }
            pending.insert(req_id, otx);
        }
        // Also remove cancelled requests, not just requests that time out.
        struct RequestGuard(Pending, u32);
        impl Drop for RequestGuard {
            fn drop(&mut self) {
                self.0.lock().unwrap().remove(&self.1);
            }
        }
        let _request = RequestGuard(live.pending.clone(), req_id);
        live.tx
            .try_send(ClientMsg::Connect {
                req_id,
                code,
                resume,
                init,
            })
            .map_err(|_| server_gone())?;
        let grant = match tokio::time::timeout(Duration::from_secs(10), orx).await {
            Ok(Ok(Ok(g))) => g,
            Ok(Ok(Err(e))) => return Err(e),
            Ok(Err(_)) => return Err(server_gone()),
            Err(_) => {
                live.pending.lock().unwrap().remove(&req_id);
                return Err(Problem::ServerTimeout);
            }
        };

        // 在控制通道上做完握手：确认对方的身份、让对方确认本机
        let link = establish(&live.router, &live.conn, grant.session_id, initiator)
            .await
            .map_err(|e| Problem::from_error(e, Problem::failed))?;
        let file_limit = live.file_limit;
        let direct_endpoint = live.endpoint.clone();
        let granted_resume = Some(grant.resume);
        Ok(self.finish_connect(
            code,
            grant,
            granted_resume,
            link,
            file_limit,
            Some(direct_endpoint),
            ui,
            frontend,
            opts.application,
            None,
        ))
    }

    #[allow(clippy::too_many_arguments)]
    fn finish_connect(
        &self,
        code: u32,
        grant: SessionGrant,
        session_resume: Option<ResumeToken>,
        link: Established,
        file_limit: Option<u64>,
        direct_endpoint: Option<Endpoint>,
        ui: Arc<dyn SessionUi>,
        frontend: Frontend,
        application: bool,
        keepalive: Option<Box<dyn std::any::Any + Send>>,
    ) -> SessionInfo {
        let (peer, safety) = (link.peer, link.safety.clone());
        let arrivals = Arc::new(Mutex::new(session::arrivals()));

        let sid = self.inner.next_sid.fetch_add(1, Ordering::Relaxed) + 1;
        let (tx, rx) = queue::channel();
        let (bulk_tx, bulk_rx) = mpsc::channel(BULK_QUEUE);
        let (mic_tx, mic_rx) = mpsc::channel(MIC_QUEUE);
        let mic = Mic {
            tx: mic_tx,
            on: AtomicBool::new(false),
        };
        let (file_keys, file_streams) = link.files;
        let (files, files_task) = Files::start(
            grant.session_id,
            link.paths.clone(),
            file_keys,
            file_limit,
            ControllerPeer(Mutex::new(Some((tx.clone(), bulk_tx.clone())))),
            file_streams,
        );
        let remote: Arc<Mutex<Option<RemoteOffer>>> = Arc::default();
        let view_only = Arc::new(AtomicBool::new(false));
        let fs_pending: Arc<Mutex<HashMap<u32, oneshot::Sender<FsHostMsg>>>> = Arc::default();
        let next_fs_req = Arc::new(AtomicU32::new(1));
        let status_pending: Arc<Mutex<HashMap<u32, oneshot::Sender<SystemStatusReply>>>> =
            Arc::default();
        let next_status_req = Arc::new(AtomicU32::new(0x8000_0000));
        let tun_ctrl_tx = tx.clone();
        let tun_bulk_tx = bulk_tx.clone();
        let tunnels = ControllerTunnels::new(
            self.inner.rt.clone(),
            Arc::new(move |m| {
                let ctrl = tun_ctrl_tx.clone();
                let bulk = tun_bulk_tx.clone();
                Box::pin(async move {
                    let msg = ControllerMsg::Tunnel(Some(m));
                    match msg.lane() {
                        airhand_proto::SessionLane::Bulk => {
                            let b = framing::encode_with_spare(&msg, SEAL_OVERHEAD);
                            b.len() <= airhand_proto::MAX_BULK_MSG
                                && bulk.send(Bytes::from(b)).await.is_ok()
                        }
                        _ => ctrl.send(msg).is_ok(),
                    }
                })
            }),
        );
        // Ping、画面确认：控制数据报，中转上发、直连通着时直连上也发
        let feedback = Arc::new(session::Feedback::new(link.datagrams));
        let direct = match direct_endpoint {
            Some(endpoint) => {
                let (offers_tx, offers) = mpsc::channel(4);
                let answer = tx.clone();
                let task = direct::controller::run(direct::controller::Session {
                    endpoint,
                    session_id: grant.session_id,
                    observed: grant.observed,
                    paths: link.paths.clone(),
                    feed: link.feed,
                    offers,
                    answer: Box::new(move |offer| {
                        let _ = answer.send(ControllerMsg::Direct(offer));
                    }),
                });
                session::Direct {
                    offers: offers_tx,
                    task: Box::pin(task),
                }
            }
            None => {
                let (offers_tx, _offers_rx) = mpsc::channel(1);
                session::Direct {
                    offers: offers_tx,
                    task: Box::pin(std::future::pending()),
                }
            }
        };
        let (mode, clipboard) = match frontend {
            Frontend::Desktop { clipboard, sync } => {
                let enabled = Arc::new(AtomicBool::new(sync));
                let mode = session::Mode::Desktop {
                    clip: Arc::new(Mutex::new(clipboard)),
                    enabled: enabled.clone(),
                };
                (mode, Some(enabled))
            }
            Frontend::Browser => (session::Mode::Browser, None),
        };
        let primary_is_direct = link.paths.is_primary_direct();
        let io = session::SessionIo {
            control: link.control,
            bulk: (link.bulk.0, bulk_rx, link.bulk.1),
            bulk_tx: bulk_tx.clone(),
            recv: link.receiver,
            ui,
            mode,
            arrivals: arrivals.clone(),
            feedback: feedback.clone(),
            paths: link.paths,
            direct,
            mic: (grant.session_id, mic_rx, link.mic),
            files: (files.clone(), files_task),
            remote: remote.clone(),
            view_only: view_only.clone(),
            tunnels: tunnels.clone(),
            fs_pending: fs_pending.clone(),
            status_pending: status_pending.clone(),
            application,
        };
        let registration = link.registration;
        let inner = self.inner.clone();
        let tx2 = tx.clone();
        let fs_cleanup = fs_pending.clone();
        let status_cleanup = status_pending.clone();
        let tun_cleanup = tunnels.clone();
        // Hold the registry lock until insertion; a fast EOF must not remove a
        // not-yet-inserted entry and leave a dead handle behind.
        let mut sessions = self.inner.sessions.lock().unwrap();
        let handle = self.inner.rt.spawn(async move {
            // 会话结束或者被中止时随之注销，并立即唤醒挂起的文件请求与端口转发连接
            let _keepalive = keepalive;
            let _registration = registration;
            let evict_lan = session::run(sid, io, tx2, rx).await;
            fs_cleanup.lock().unwrap().clear();
            status_cleanup.lock().unwrap().clear();
            tun_cleanup.close();
            inner.sessions.lock().unwrap().remove(&sid);
            if primary_is_direct && evict_lan {
                debug!(sid, "evicting stale LAN cache entry after direct session failure");
                inner.lan.evict(&peer);
            }
        });
        sessions.insert(
            sid,
            SessionHandle {
                #[cfg(feature = "console")]
                device: (code, application),
                tx,
                bulk: bulk_tx,
                task: handle.abort_handle(),
                clipboard,
                arrivals,
                feedback,
                mic,
                files,
                held: Arc::default(),
                remote,
                view_only,
                tunnels,
                fs_pending,
                next_fs_req,
                status_pending,
                next_status_req,
            },
        );
        info!(sid, code, host = %grant.host_name, %safety, "session established");
        SessionInfo {
            sid,
            code: airhand_proto::format_code(code),
            host_name: grant.host_name,
            host_os: grant.host_os,
            resume: session_resume,
            host_key: secure::hex(&peer),
            safety,
        }
    }

    /// Returns `true` if `sid` is still an active session in this controller service.
    pub fn session_alive(&self, sid: u32) -> bool {
        self.inner.sessions.lock().unwrap().contains_key(&sid)
    }

    /// Returns the number of currently active remote sessions managed by this controller service.
    pub fn active_sessions(&self) -> usize {
        self.inner.sessions.lock().unwrap().len()
    }

    /// 执行界面的命令
    pub fn command(&self, cmd: Command) -> Result<(), Problem> {
        let (sid, action) = classify_command(cmd)?;
        match action {
            CommandAction::Input(events) => {
                if events.is_empty() {
                    return Ok(());
                }
                let is_vo = self
                    .inner
                    .sessions
                    .lock()
                    .unwrap()
                    .get(&sid)
                    .is_some_and(|s| s.view_only.load(Ordering::Relaxed));
                if is_vo {
                    return Ok(());
                }
                self.input(sid, queue::input(events))
            }
            CommandAction::Control(msg) => self.send(sid, msg),
            CommandAction::AnyLane(msg) => self.send_any_lane(sid, msg),
            CommandAction::Keyframe { stream } => {
                let sessions = self.inner.sessions.lock().unwrap();
                let s = sessions.get(&sid).ok_or(Problem::NoSession)?;
                let Some(after) = s
                    .arrivals
                    .lock()
                    .unwrap()
                    .get(stream as usize)
                    .map(|a| a.last())
                else {
                    return Ok(());
                };
                s.tx.send(ControllerMsg::RequestKeyframe { after, stream })
            }
            CommandAction::Mic { enabled } => {
                let sessions = self.inner.sessions.lock().unwrap();
                let s = sessions.get(&sid).ok_or(Problem::NoSession)?;
                s.mic.on.store(enabled, Ordering::Relaxed);
                s.tx.send(ControllerMsg::Mic { enabled })
            }
            CommandAction::Clipboard { text } => {
                let sessions = self.inner.sessions.lock().unwrap();
                let s = sessions.get(&sid).ok_or(Problem::NoSession)?;
                if s.view_only.load(Ordering::Relaxed) {
                    return Ok(());
                }
                s.files.withdraw();
                send_clipboard(&s.bulk, text);
                Ok(())
            }
            CommandAction::ClipboardSync { enabled } => {
                let sessions = self.inner.sessions.lock().unwrap();
                let s = sessions.get(&sid).ok_or(Problem::NoSession)?;
                if let Some(c) = &s.clipboard {
                    c.store(enabled, Ordering::Relaxed);
                }
                if !enabled {
                    s.files.withdraw();
                }
                Ok(())
            }
            CommandAction::ClipboardCleared => {
                let sessions = self.inner.sessions.lock().unwrap();
                let s = sessions.get(&sid).ok_or(Problem::NoSession)?;
                s.files.withdraw();
                Ok(())
            }
            CommandAction::Ack { stream, seq } => self.ack(sid, stream, seq),
            CommandAction::ViewOnly { enabled } => {
                let sessions = self.inner.sessions.lock().unwrap();
                let s = sessions.get(&sid).ok_or(Problem::NoSession)?;
                s.view_only.store(enabled, Ordering::Relaxed);
                s.tx.send(ControllerMsg::SetViewOnly { view_only: enabled })
            }
            CommandAction::Disconnect => {
                self.disconnect(sid);
                Ok(())
            }
        }
    }

    fn send_any_lane(&self, sid: u32, msg: ControllerMsg) -> Result<(), Problem> {
        let sessions = self.inner.sessions.lock().unwrap();
        let s = sessions.get(&sid).ok_or(Problem::NoSession)?;
        match msg.lane() {
            airhand_proto::SessionLane::Bulk => {
                let b = framing::encode_with_spare(&msg, SEAL_OVERHEAD);
                if b.len() > airhand_proto::MAX_BULK_MSG {
                    return Err(Problem::failed("bulk message too large"));
                }
                let bulk = s.bulk.clone();
                drop(sessions);
                self.inner.rt.spawn(async move {
                    let _ = bulk.send(Bytes::from(b)).await;
                });
                Ok(())
            }
            _ => s.tx.send(msg),
        }
    }

    fn send(&self, sid: u32, msg: ControllerMsg) -> Result<(), Problem> {
        let sessions = self.inner.sessions.lock().unwrap();
        let s = sessions.get(&sid).ok_or(Problem::NoSession)?;
        s.tx.send(msg)
    }

    /// 一批输入。本机刚公告了文件、被控端还没放好时（最多 [`HOLD_INPUT`]）先扣住，之后的输入也排在后面：
    /// 公告走大块通道、输入走控制通道，刚复制完就在远端按粘贴的话，粘贴键不能赶在公告前面
    /// （见 `airhand_proto::files` 的"公告"）
    fn input(&self, sid: u32, msg: ControllerMsg) -> Result<(), Problem> {
        let sessions = self.inner.sessions.lock().unwrap();
        let s = sessions.get(&sid).ok_or(Problem::NoSession)?;
        let mut held = s.held.lock().unwrap();
        if let Some(q) = held.as_mut() {
            q.push_back(msg);
            return Ok(());
        }
        if !s.files.awaiting_ready() {
            drop(held);
            return s.tx.send(msg);
        }
        *held = Some(VecDeque::from([msg]));
        let (files, held, tx) = (s.files.clone(), s.held.clone(), s.tx.clone());
        self.inner.rt.spawn(async move {
            if !files.await_ready(HOLD_INPUT).await {
                debug!(
                    "the host didn't confirm the clipboard files in time, sending the input anyway"
                );
            }
            // 按顺序发出去；发的时候又来了的也排在后面一起发，空了才不再扣
            loop {
                let next = {
                    let mut held = held.lock().unwrap();
                    match held.as_mut().and_then(VecDeque::pop_front) {
                        Some(m) => m,
                        None => {
                            *held = None;
                            break;
                        }
                    }
                };
                if tx.send(next).is_err() {
                    held.lock().unwrap().take();
                    break;
                }
            }
        });
        Ok(())
    }

    /// 界面这边复制了文件（由 `provider` 读）：公告给被控端，它粘贴时才来取。
    pub fn offer_files(&self, sid: u32, provider: Arc<dyn Provider>) -> Result<(), Problem> {
        let sessions = self.inner.sessions.lock().unwrap();
        let s = sessions.get(&sid).ok_or(Problem::NoSession)?;
        if s.view_only.load(Ordering::Relaxed) {
            return Ok(());
        }
        s.files.offer(provider);
        Ok(())
    }

    /// 公告文件并请求被控端预暂存为本地真实文件（`CF_HDROP` / `NSURL`）；返回会话的 [`Files`] 句柄供调用方等待 `Ready`
    pub fn offer_staged_files(
        &self,
        sid: u32,
        provider: Arc<dyn Provider>,
    ) -> Result<(Option<u32>, Files), Problem> {
        let sessions = self.inner.sessions.lock().unwrap();
        let s = sessions.get(&sid).ok_or(Problem::NoSession)?;
        let clip = s.files.offer_staged(provider);
        Ok((clip, s.files.clone()))
    }

    /// 直接在会话控制/大块通道按 `msg.lane()` 路由发送一条协议消息（MCP 扩展请求与瞬态剪贴板等）
    pub fn send_control(&self, sid: u32, msg: ControllerMsg) -> Result<(), Problem> {
        let sessions = self.inner.sessions.lock().unwrap();
        let s = sessions.get(&sid).ok_or(Problem::NoSession)?;
        match msg.lane() {
            airhand_proto::SessionLane::Bulk => {
                let b = framing::encode_with_spare(&msg, SEAL_OVERHEAD);
                if b.len() > airhand_proto::MAX_BULK_MSG {
                    return Err(Problem::failed("controller bulk message exceeds lane limit"));
                }
                s.bulk
                    .try_send(Bytes::from(b))
                    .map_err(|_| Problem::failed("controller bulk lane is full or closed"))
            }
            _ => s.tx.send(msg),
        }
    }

    #[cfg(feature = "console")]
    pub(crate) fn matches_device(&self, sid: u32, code: &str, require_application: bool) -> bool {
        self.inner.sessions.lock().unwrap().get(&sid).is_some_and(|s| {
            let (connected, application) = s.device;
            (!require_application || application) && airhand_proto::parse_code(code) == Some(connected)
        })
    }

    pub fn has_session(&self, sid: u32) -> bool {
        self.inner.sessions.lock().unwrap().contains_key(&sid)
    }

    /// 检查指定会话当前是否处于只看（观看模式）
    pub fn is_view_only(&self, sid: u32) -> bool {
        self.inner
            .sessions
            .lock()
            .unwrap()
            .get(&sid)
            .is_some_and(|s| s.view_only.load(Ordering::Relaxed))
    }

    /// 异步查询被控端系统锁屏 / UAC / CapsLock 状态（供控制台加密解锁状态机使用）
    pub async fn query_system_status(
        &self,
        sid: u32,
        timeout: Duration,
    ) -> Result<SystemStatusReply, Problem> {
        let (req_id, rx, pending_map, tx_ctrl) = {
            let sessions = self.inner.sessions.lock().unwrap();
            let s = sessions.get(&sid).ok_or(Problem::NoSession)?;
            let req_id = s.next_status_req.fetch_add(1, Ordering::Relaxed);
            let (tx, rx) = oneshot::channel();
            s.status_pending.lock().unwrap().insert(req_id, tx);
            (req_id, rx, s.status_pending.clone(), s.tx.clone())
        };
        if tx_ctrl
            .send(ControllerMsg::QuerySystemStatus { req_id })
            .is_err()
        {
            pending_map.lock().unwrap().remove(&req_id);
            return Err(Problem::SessionEnded);
        }
        match tokio::time::timeout(timeout, rx).await {
            Ok(Ok(reply)) => Ok(reply),
            Ok(Err(_)) => Err(Problem::SessionEnded),
            Err(_) => {
                pending_map.lock().unwrap().remove(&req_id);
                Err(Problem::failed("system status query timed out"))
            }
        }
    }

    pub async fn tunnel_add(
        &self,
        sid: u32,
        local_port: u16,
        remote_host: Option<String>,
        remote_port: u16,
    ) -> Result<PortForwardInfo, Problem> {
        let tunnels = {
            let sessions = self.inner.sessions.lock().unwrap();
            sessions.get(&sid).ok_or(Problem::NoSession)?.tunnels.clone()
        };
        tunnels.add(local_port, remote_host, remote_port).await
    }

    pub fn tunnel_list(&self, sid: u32) -> Result<Vec<PortForwardInfo>, Problem> {
        let sessions = self.inner.sessions.lock().unwrap();
        let s = sessions.get(&sid).ok_or(Problem::NoSession)?;
        Ok(s.tunnels.list())
    }

    pub fn tunnel_remove(&self, sid: u32, id: u32) -> Result<(), Problem> {
        let sessions = self.inner.sessions.lock().unwrap();
        let s = sessions.get(&sid).ok_or(Problem::NoSession)?;
        let _ = s.tunnels.remove(id);
        Ok(())
    }

    pub async fn fs_request(
        &self,
        sid: u32,
        build: impl FnOnce(u32) -> FsCtrlMsg,
    ) -> Result<FsHostMsg, Problem> {
        let (req_id, rx, pending_map, tx_ctrl, tx_bulk, msg) = {
            let sessions = self.inner.sessions.lock().unwrap();
            let s = sessions.get(&sid).ok_or(Problem::NoSession)?;
            let req_id = s.next_fs_req.fetch_add(1, Ordering::Relaxed);
            let msg = ControllerMsg::Fs(Some(build(req_id)));
            if let ControllerMsg::Fs(Some(FsCtrlMsg::WriteChunk { ref data, .. })) = msg
                && data.len() > FS_CHUNK * 2
            {
                return Err(Problem::failed("file chunk exceeds maximum size"));
            }
            let (tx, rx) = oneshot::channel();
            s.fs_pending.lock().unwrap().insert(req_id, tx);
            (
                req_id,
                rx,
                s.fs_pending.clone(),
                s.tx.clone(),
                s.bulk.clone(),
                msg,
            )
        };
        let send_ok = match msg.lane() {
            airhand_proto::SessionLane::Bulk => {
                let b = framing::encode_with_spare(&msg, SEAL_OVERHEAD);
                b.len() <= airhand_proto::MAX_BULK_MSG && tx_bulk.send(Bytes::from(b)).await.is_ok()
            }
            _ => tx_ctrl.send(msg).is_ok(),
        };
        if !send_ok {
            pending_map.lock().unwrap().remove(&req_id);
            return Err(Problem::SessionEnded);
        }
        match tokio::time::timeout(Duration::from_secs(30), rx).await {
            Ok(Ok(reply)) => Ok(reply),
            Ok(Err(_)) => Err(Problem::SessionEnded),
            Err(_) => {
                pending_map.lock().unwrap().remove(&req_id);
                Err(Problem::failed("remote file operation timed out"))
            }
        }
    }

    /// 被控端剪贴板里最新的文件（网页版、Android：界面收到 [`SessionEvent::ClipboardFiles`] 之后从这里取）。
    /// 编号不是 `clip` 的（已经被新的取代了）不给
    pub fn remote_files(&self, sid: u32, clip: u32) -> Result<RemoteOffer, Problem> {
        let sessions = self.inner.sessions.lock().unwrap();
        let s = sessions.get(&sid).ok_or(Problem::NoSession)?;
        let offer = s.remote.lock().unwrap().clone();
        offer
            .filter(|o| o.clip() == clip)
            .ok_or_else(|| Problem::failed("these clipboard files are no longer available"))
    }

    /// 界面收到了第 `stream` 路的这一帧（[`Command::Ack`]；Android 每帧走一次 JNI，不经过 JSON）。确认是累积的，
    /// 带着这一帧开始从网络上到达的时刻，发成控制数据报（见 `ControllerDatagram::Ack`）
    pub fn ack(&self, sid: u32, stream: u8, seq: u32) -> Result<(), Problem> {
        self.ack_at(sid, stream, seq, None)
    }

    /// 界面收到了第 `stream` 路的这一帧；若控制台携带了真实的接收时间戳 `arrived_us`（微秒），
    /// 透传给被控端 [`crate::flow`] 以观测控制台最后一跳（例如 Router -> iPad Wi-Fi TCP）的真实排队时延。
    pub fn ack_at(
        &self,
        sid: u32,
        stream: u8,
        seq: u32,
        arrived_us: Option<u64>,
    ) -> Result<(), Problem> {
        let sessions = self.inner.sessions.lock().unwrap();
        let s = sessions.get(&sid).ok_or(Problem::NoSession)?;
        let controller_arrived = s
            .arrivals
            .lock()
            .unwrap()
            .get_mut(stream as usize)
            .and_then(|a| a.take(seq));
        let Some(controller_arrived) = controller_arrived else {
            // 不是这个会话交出去的帧（界面的毛病），或者已经确认过了：确认是累积的，不用再发
            debug!(
                sid,
                stream, seq, "ignoring an acknowledgement for an unknown frame"
            );
            return Ok(());
        };
        s.feedback
            .ack_at(stream, seq, controller_arrived, arrived_us);
        Ok(())
    }

    /// 界面采集、编码好的一个麦克风声音包（`airhand_proto::media` 格式：头 + Opus 包，见模块说明的"麦克风"）。
    /// 麦克风没打开、包不对、网络跟不上（排满了）时丢掉。
    pub fn mic(&self, sid: u32, packet: Bytes) -> Result<(), Problem> {
        let sessions = self.inner.sessions.lock().unwrap();
        let s = sessions.get(&sid).ok_or(Problem::NoSession)?;
        if !s.mic.on.load(Ordering::Relaxed) {
            return Ok(());
        }
        if packet.len() > media::MAX_AUDIO_PACKET || media::AudioHeader::decode(&packet).is_none() {
            debug!(
                sid,
                len = packet.len(),
                "ignoring a malformed microphone packet"
            );
            return Ok(());
        }
        if let Err(mpsc::error::TrySendError::Full(_)) = s.mic.tx.try_send(packet) {
            debug!(sid, "the microphone queue is full, dropping a packet");
        }
        Ok(())
    }

    /// 跨网代发 Wake-on-LAN：请中继服务器向 `relays` 中在线且重连凭证有效的被控端转发局域网广播唤醒请求。
    /// 返回本次实际已通知代发的在线节点数。
    pub async fn wake_relay(
        &self,
        mac: [u8; 6],
        relays: Vec<WolRelayPeer>,
    ) -> Result<u16, Problem> {
        if !airhand_proto::is_valid_unicast_mac(mac) {
            return Err(Problem::failed("invalid MAC address"));
        }
        if relays.is_empty() {
            return Ok(0);
        }
        let relays: Vec<WolRelayPeer> = relays
            .into_iter()
            .take(airhand_proto::signal::MAX_WOL_RELAYS)
            .collect();
        let live = self
            .inner
            .live
            .lock()
            .unwrap()
            .clone()
            .ok_or(Problem::NotConnected)?;
        let req_id = self.inner.next_req.fetch_add(1, Ordering::Relaxed);
        let (otx, orx) = oneshot::channel();
        {
            let mut pending = live.pending_wol.lock().unwrap();
            if pending.len() >= 32 {
                return Err(Problem::failed("too many pending wake requests"));
            }
            pending.insert(req_id, otx);
        }
        struct WolGuard(PendingWol, u32);
        impl Drop for WolGuard {
            fn drop(&mut self) {
                self.0.lock().unwrap().remove(&self.1);
            }
        }
        let _guard = WolGuard(live.pending_wol.clone(), req_id);
        live.tx
            .try_send(ClientMsg::WakeRelay {
                req_id,
                mac,
                relays,
            })
            .map_err(|_| server_gone())?;
        match tokio::time::timeout(Duration::from_secs(5), orx).await {
            Ok(Ok(forwarded)) => Ok(forwarded),
            Ok(Err(_)) => Err(server_gone()),
            Err(_) => Err(Problem::ServerTimeout),
        }
    }

    /// 断开会话（[`Command::Disconnect`]）
    pub fn disconnect(&self, sid: u32) {
        if let Some(s) = self.inner.sessions.lock().unwrap().remove(&sid) {
            let _ = s.tx.send(queue::input(vec![InputEvent::ReleaseAll]));
            // 给写任务一点时间把"释放按键"发出去
            let task = s.task;
            self.inner.rt.spawn(async move {
                tokio::time::sleep(Duration::from_millis(150)).await;
                task.abort();
            });
        }
    }
}

/// 把剪贴板文本排进大块通道（见 [`Command::Clipboard`]）。太大的、空的不发；前面还排着好几次没发完时丢掉这一次
fn send_clipboard(bulk: &mpsc::Sender<Bytes>, text: String) {
    if text.is_empty() || text.len() > MAX_CLIPBOARD_TEXT {
        return;
    }
    let msg = framing::encode_with_spare(&ControllerMsg::Clipboard { text }, SEAL_OVERHEAD);
    if let Err(mpsc::error::TrySendError::Full(_)) = bulk.try_send(Bytes::from(msg)) {
        warn!("the clipboard lane is busy (slow network), dropped this clipboard update");
    }
}

/// 等待连接结果时与服务器的连接断了
fn server_gone() -> Problem {
    Problem::ServerLost {
        detail: "the connection closed while waiting for the answer".into(),
    }
}

impl Drop for ControllerService {
    fn drop(&mut self) {
        for (_, s) in self.inner.sessions.lock().unwrap().drain() {
            s.task.abort();
        }
        self.task.abort();
    }
}

async fn run(inner: Arc<Inner>, report: Report) {
    let mut reconnect = Reconnect::new(report.clone());
    loop {
        reconnect.begin();
        // 控制端不会主动要求重连：控制流正常结束也算掉线
        let result = connect_once(&inner, &report)
            .await
            .and_then(|()| Err(anyhow!("the server closed the control stream")));
        let live = inner.live.lock().unwrap().take();
        if let Some(live) = live {
            // 让所有等待中的连接与唤醒请求立即失败
            live.pending.lock().unwrap().clear();
            live.pending_wol.lock().unwrap().clear();
        }
        reconnect.end("controller", result).await;
    }
}

async fn connect_once(inner: &Arc<Inner>, report: &Report) -> Result<()> {
    let sig = net::connect_signal(&inner.cfg, Role::Controller, None).await?;
    let (tx, mut rx) = mpsc::channel::<ClientMsg>(64);
    let pending: Pending = Arc::default();
    let pending_wol: PendingWol = Arc::default();
    // 被控端的通道、数据报按会话 ID 交给会话（见模块说明的"通道和数据报"）
    let (router, _router): (_, OwnedTask<()>) = Router::start(&sig.conn);
    *inner.live.lock().unwrap() = Some(Live {
        conn: sig.conn.clone(),
        endpoint: sig.endpoint.clone(),
        router,
        tx,
        pending: pending.clone(),
        pending_wol: pending_wol.clone(),
        file_limit: sig.file_limit,
    });
    report(ServerState::Connected);
    info!("controller connected to the server");

    let mut send = sig.send;
    let mut recv = sig.recv;
    let mut devices = inner.devices.subscribe();
    // subscribe 把现值视为已读；新连接必须重发已有的非空订阅。
    if devices
        .borrow()
        .as_ref()
        .is_some_and(|w| !w.devices.is_empty())
    {
        devices.mark_changed();
    }
    let inner = inner.clone();
    let writer = async move {
        loop {
            let m = tokio::select! {
                m = rx.recv() => match m {
                    Some(m) => m,
                    None => break,
                },
                Ok(()) = devices.changed() => {
                    let current = devices.borrow_and_update();
                    let Some(w) = current.as_ref() else { continue };
                    ClientMsg::WatchDevices { generation: w.generation, devices: w.devices.clone() }
                }
            };
            write_msg(&mut send, &m).await?;
        }
        anyhow::Ok(())
    };
    let reader = async move {
        let mut buf = Vec::new();
        while let Some(m) = read_msg::<_, ServerMsg>(&mut recv, MAX_SIGNAL_MSG, &mut buf).await? {
            match m {
                ServerMsg::ConnectResult {
                    req_id,
                    grant,
                    error,
                } => {
                    if let Some(tx) = pending.lock().unwrap().remove(&req_id) {
                        let _ = tx.send(connect_outcome(grant, error).map_err(Problem::from));
                    }
                }
                ServerMsg::HostOnline { code } => {
                    info!(code, "a host we were waiting for is back");
                    (inner.host_online)(code);
                }
                ServerMsg::DevicePresence(snapshot) => {
                    let notify = inner
                        .devices
                        .borrow()
                        .as_ref()
                        .filter(|w| w.generation == snapshot.generation)
                        .map(|w| w.notify.clone());
                    if let Some(notify) = notify {
                        notify(&snapshot);
                    }
                }
                ServerMsg::WakeRelayResult { req_id, forwarded } => {
                    if let Some(tx) = pending_wol.lock().unwrap().remove(&req_id) {
                        let _ = tx.send(forwarded);
                    }
                }
                other => warn!("ignoring server message: {other:?}"),
            }
        }
        anyhow::Ok(())
    };
    tokio::select! {
        r = reader => r,
        r = writer => r,
        e = sig.conn.closed() => Err(anyhow!(e)),
    }
}
