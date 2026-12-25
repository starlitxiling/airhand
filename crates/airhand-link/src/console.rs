//! 控制台（界面）和控制端服务之间的 WebSocket，桌面版和网页版共用：
//!
//! * 桌面版：控制台窗口（WebView）连本程序里只监听 127.0.0.1 的服务（客户端的 `console.rs`）；
//! * 网页版：浏览器连 airhand-web（`web/src/console.rs`）。
//!
//! 两边只是接受连接的方式不同（检查 Origin、令牌……），连上之后都交给 [`serve`]。每条连接就是一个控制台，
//! 有自己的控制端服务（[`ControllerService`]）和到中转服务器的连接，连接断了它的会话全部断开。
//!
//! 控制台那边，WebSocket、画面和声音的解码都在 Worker 里（`client/src/lib/console-worker.ts`），主线程只处理 JSON。
//!
//! # 协议
//!
//! 控制台 → 服务：
//! * 文本（JSON，camelCase）：`{"id": 1, "cmd": "connect", ...参数}`，命令见 [`Call`]：`appInfo`、`connect`、`ping`，
//!   加上对会话的操作 [`Command`]（和 Android 一样）。带 `id` 的会收到回复；不带的（输入事件这类高频消息）不回复。
//!   一条连接上的命令按收到的先后执行（例如按下和松开）；
//! * 二进制，不走 JSON、不回复：
//!   * 画面确认（每帧都有）：`1u8 | sid u32 LE | seq u32 LE | 第几路 u8`（[`parse_ack`]；第 0 路可以不写最后一个字节）；
//!   * 麦克风的声音包（每 20 ms 一个，见 [`crate::controller`] 的"麦克风"）：`2u8 | sid u32 LE | 声音包`（[`parse_mic`]，
//!     声音包是 `airhand_proto::media` 的格式：头 + Opus 包）；
//!   * 剪贴板里的文件的内容（控制台这边复制的、被控端来取，见下面的"剪贴板里的文件"）：
//!     `3u8 | req u32 LE | 错误 u32 LE | 数据`（[`parse_file`]）。
//!
//! 服务 → 控制台：
//! * 文本（JSON），见 [`Out`]：
//!   * `{"type": "reply", "id": 1, "ok": 结果}` 或 `{"type": "reply", "id": 1, "err": Problem}`
//!   * `{"type": "server", "state": ServerState}`：与中转服务器的连接状态，连上时和有变化时发
//!   * `{"type": "event", "ch": 3, "event": SessionEvent}`：会话事件
//!   * `{"type": "hostOnline", "code": 123456}`：在等的被控端上线了（见 [`HostOnline`]）
//!   * `{"type":"devicePresence","generation":1,"online":[123456],"offline":[]}`：`watchDevices` 的完整快照
//! * 二进制：`ch u32 LE | 媒体包`（`airhand_proto::media`）。`ch` 是 [`FILE_CHANNEL`] 的是剪贴板里的文件的内容：
//!   `FILE_CHANNEL | req u32 LE | 错误 u32 LE | 数据`（见下面的"剪贴板里的文件"）
//!
//! `ch` 是控制台在 `connect` 时自己选的编号：会话的第一批数据可能比 `connect` 的回复先到，控制台靠它认出是哪个会话的。
//!
//! # 剪贴板里的文件
//!
//! 见 [`crate::files`]。桌面版的本机剪贴板由本服务自己同步；网页版的文件在浏览器里，内容也经这条 WebSocket：
//!
//! * 控制台复制了文件（粘贴时、拖到画面上）：`offerFiles`（只有选中的那几项）。被控端来取时服务问控制台：
//!   `{"type": "fileList", "req", "path"}` 答 `fileListed`；`{"type": "fileRead", "req", "path", "offset", "len"}`
//!   答二进制的 `3u8 | req | 错误 | 数据`（比 `len` 短就是到末尾了）。错误是 `FileError` 的编号，没有错误是 `u32::MAX`；
//! * 被控端复制了文件（`SessionEvent::ClipboardFiles`），控制台要下载：`remoteList` 答 `{"entries", "error"}`；
//!   `remoteRead`（不带 id，带 `req`）答二进制的 `FILE_CHANNEL | req | 错误 | 数据`；读完了 `remoteClose`。
//!
//! 控制台收到画面后发确认（累积确认，连着到的几帧只确认最后一帧），被控端的在途帧控制因此把这一段也算进去。

use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{Result, anyhow, bail};
use bytes::{Bytes, BytesMut};
use futures_util::{Sink, SinkExt, Stream, StreamExt};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use tokio::runtime::Handle;
use tokio::sync::mpsc::error::TrySendError;
use tokio::sync::{Notify, OwnedSemaphorePermit, Semaphore, mpsc};
use tokio::task::JoinSet;
use tracing::debug;

use crate::controller::{
    ClipboardSync, Command, ConnectOptions, ControllerService, Frontend, HostOnline, SessionEvent,
    SessionUi, UiClosed,
};
use crate::files::{Provider, RemoteFile};
use crate::flow::BacklogProbe;
use crate::inproc::{
    LOCAL_CONSOLE_SID_BASE, LocalConnectOutcome, LocalConnectRequest, LocalHostConnector,
    LocalSessionHandle,
};
use crate::net::Report;
use crate::secure::Identity;
use crate::{LinkConfig, Problem, ServerState};
use airhand_proto::files::{FileEntry, FileError};
use airhand_proto::session::Platform;
use airhand_proto::signal::{DevicePresence, WatchedDevice};
use airhand_proto::tools::{FS_CHUNK, FsCtrlMsg, FsHostMsg};
use std::collections::HashMap;

/// 控制台发来的单条消息上限（剪贴板文本最多 1 MiB，JSON 转义后可能变大）
pub const MAX_MESSAGE: usize = 4 << 20;
/// 发往控制台的消息最多排这么多条、这么多字节。被控端的在途帧控制让画面不会积压，
/// 排满了说明控制台那边已经停止接收（例如电脑睡眠了），直接断开
const OUTBOX: usize = 1024;
const OUTBOX_BYTES: usize = 32 << 20;
/// 单次 WebSocket flush 最多合并的消息条数与总字节数（减少 120Hz 光标/视频交错时的 TLS+TCP flush 次数）
const FLUSH_BATCH_MSGS: usize = 8;
const FLUSH_BATCH_BYTES: usize = 256 * 1024;
/// WebSocket 心跳：浏览器会自动回应（后台标签页也一样）
const PING_EVERY: Duration = Duration::from_secs(15);
/// 这么久没收到控制台的任何消息（包括心跳回应）就断开
const IDLE_TIMEOUT: Duration = Duration::from_secs(45);
/// 同时进行中的 `connect`
const MAX_CONNECTING: usize = 64;

/// 二进制消息的类型：画面确认
const BINARY_ACK: u8 = 1;
/// 二进制消息的类型：麦克风的声音包
const BINARY_MIC: u8 = 2;
/// 二进制消息的类型：控制台这边复制的文件的内容（见模块说明的"剪贴板里的文件"）
const BINARY_FILE: u8 = 3;
/// 服务 → 控制台的二进制消息里，这个通道号是剪贴板里的文件的内容（控制台不会把它选做会话的通道）
pub const FILE_CHANNEL: u32 = u32::MAX;
/// 文件的内容里"没有错误"
const NO_ERROR: u32 = u32::MAX;
/// 控制台一次最多读这么多（两个方向一样）
const FILE_CHUNK: u32 = 1 << 20;
/// 等控制台回答（列目录、一块数据）最多这么久
const FILE_WAIT: Duration = Duration::from_secs(60);

/// WebSocket 的一条消息。两边用的 WebSocket 库不同，各自和它互相转换
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WsMessage {
    Text(String),
    Binary(Bytes),
    /// 心跳（收到的 Ping、Pong 都是它）：只用来证明对方还在
    Ping,
    Close,
}

pub enum UnlockAction {
    Check,
    Saved,
    Manual(String),
}
pub trait ConsoleUnlock: Send + Sync + 'static {
    fn unlock_session(
        &self,
        svc: Arc<ControllerService>,
        sid: u32,
        code: String,
        platform: Platform,
        action: UnlockAction,
    ) -> Pin<Box<dyn Future<Output = Result<Value, Problem>> + Send>>;
}

/// 一个控制台用到的、由宿主（桌面版 / 网页版）给的东西
pub struct Setup {
    pub link: Arc<LinkConfig>,
    /// 本机的身份（端到端加密，见 [`crate::controller`] 的"端到端加密"）
    pub identity: Identity,
    /// `appInfo` 的回答
    pub info: Value,
    /// 与中转服务器的连接状态除了告诉控制台，也告诉它（桌面版：托盘）
    pub report: Option<Report>,
    /// 桌面版：本服务同步这台电脑的剪贴板，每个会话一个（[`Frontend::Desktop`]）。
    /// `None`：控制台自己同步（浏览器，[`Frontend::Browser`]）
    pub clipboard: Option<fn() -> Box<dyn ClipboardSync>>,
    /// 本机作为被控端时的当前控制码（用于拦截控制台自己连本机导致的镜像死循环与误开隐私黑屏）
    pub local_code: Option<Arc<dyn Fn() -> Option<u32> + Send + Sync>>,
    /// 桌面端本机加密解锁执行器（`None`：网页/iPad 控制台不提供本机凭据库自动解锁）
    pub unlock: Option<Arc<dyn ConsoleUnlock>>,
    /// 可选回调：控制台服务启动时传入 `Some(svc)`，断开/中止时经 Drop 守卫传入 `None`（供桌面 Flow 2.0 引擎直发输入）
    pub on_service: Option<Arc<dyn Fn(Option<Arc<ControllerService>>) + Send + Sync>>,
    /// 可选本机进程内被控端连接器（如 `:18443` iPad 副屏）：存在时 `ControllerService` 惰性初始化，
    /// 命中本机控制码时全程零 UDP 套接字、零 `lo0` 回环包、零双重加密。
    pub local_host: Option<Arc<dyn LocalHostConnector>>,
    /// 可选底层套接字未发字节探针（如 macOS `/ws` TCP `SO_NWRITE`），与本连接 `Outbox::queued_bytes()` 合并喂入本机会话 `Flows`。
    pub transport_backlog: Option<BacklogProbe>,
}

/// 控制台发来的二进制画面确认：
/// * 旧版 9/10 字节：`1u8 | sid u32 LE | seq u32 LE [| stream u8]` → `(sid, stream, seq, None)`
/// * 扩展 18+ 字节：`1u8 | sid u32 LE | seq u32 LE | stream u8 | arrived_us u64 LE` → `(sid, stream, seq, (ts > 0).then_some(ts))`
pub fn parse_ack(b: &[u8]) -> Option<(u32, u8, u32, Option<u64>)> {
    let (head, stream, arrived_us) = match b.len() {
        9 => (&b[..9], 0, None),
        10 => (&b[..9], b[9], None),
        len if len >= 18 => {
            let ts = u64::from_le_bytes(b[10..18].try_into().ok()?);
            (&b[..9], b[9], (ts > 0).then_some(ts))
        }
        _ => return None,
    };
    let [BINARY_ACK, s0, s1, s2, s3, q0, q1, q2, q3] = *head else {
        return None;
    };
    Some((
        u32::from_le_bytes([s0, s1, s2, s3]),
        stream,
        u32::from_le_bytes([q0, q1, q2, q3]),
        arrived_us,
    ))
}

/// 控制台发来的麦克风声音包 `2u8 | sid u32 LE | 声音包` → `(sid, 声音包)`（声音包对不对由会话检查）
pub fn parse_mic(b: &Bytes) -> Option<(u32, Bytes)> {
    let [BINARY_MIC, s0, s1, s2, s3, ..] = **b else {
        return None;
    };
    Some((u32::from_le_bytes([s0, s1, s2, s3]), b.slice(5..)))
}

/// 控制台发来的文件内容 `3u8 | req u32 LE | 错误 u32 LE | 数据` → `(req, 结果)`
pub fn parse_file(b: &Bytes) -> Option<(u32, Result<Bytes, FileError>)> {
    let [BINARY_FILE, r0, r1, r2, r3, e0, e1, e2, e3, ..] = **b else {
        return None;
    };
    let req = u32::from_le_bytes([r0, r1, r2, r3]);
    Some((
        req,
        match u32::from_le_bytes([e0, e1, e2, e3]) {
            NO_ERROR => Ok(b.slice(9..)),
            code => Err(FileError::from_code(code)),
        },
    ))
}

/// 发给控制台的文件内容 `FILE_CHANNEL | req | 错误 | 数据`
fn file_message(req: u32, r: Result<&[u8], FileError>) -> Bytes {
    let (err, data) = match r {
        Ok(d) => (NO_ERROR, d),
        Err(e) => (e.code(), &[][..]),
    };
    let mut b = Vec::with_capacity(12 + data.len());
    b.extend_from_slice(&FILE_CHANNEL.to_le_bytes());
    b.extend_from_slice(&req.to_le_bytes());
    b.extend_from_slice(&err.to_le_bytes());
    b.extend_from_slice(data);
    Bytes::from(b)
}

#[derive(Deserialize)]
#[serde(transparent)]
pub struct ManualPassword(String);

impl std::fmt::Debug for ManualPassword {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("[redacted]")
    }
}

/// 控制台 → 服务的命令
#[derive(Debug, Deserialize)]
#[serde(tag = "cmd", rename_all = "camelCase", rename_all_fields = "camelCase")]
pub enum Call {
    AppInfo,
    WatchDevices {
        generation: u32,
        devices: Vec<WatchedDevice>,
    },
    /// 连接被控端：`code`、`ch`、`clipboard`（桌面版：开始时是否同步剪贴板），加上 [`ConnectOptions`] 的字段
    /// （重连凭证、记下的对方公钥、配对码、开始时的画质和声音，和 Android 一样）
    Connect {
        code: String,
        ch: u32,
        #[serde(default)]
        clipboard: bool,
        #[serde(flatten)]
        opts: ConnectOptions,
    },
    /// 测量控制台到这里的往返时间
    Ping,
    /// 跨网代发 Wake-on-LAN（经中转服务器转发给在线且已认证的其他被控端）
    WakeRelay {
        mac: String,
        #[serde(default)]
        relays: Vec<airhand_proto::signal::WolRelayPeer>,
    },
    /// 控制台这边复制了文件（用户选中的那几项）：公告给被控端（见模块说明的"剪贴板里的文件"）
    OfferFiles {
        sid: u32,
        items: Vec<FileEntry>,
    },
    /// 回答服务的 `fileList`
    FileListed {
        req: u32,
        #[serde(default)]
        entries: Vec<FileEntry>,
        #[serde(default)]
        error: Option<FileError>,
    },
    /// 被控端复制的文件（公告 `clip`）：列出目录
    RemoteList {
        sid: u32,
        clip: u32,
        path: Vec<String>,
        #[serde(default)]
        recursive: bool,
    },
    /// 被控端复制的文件：从 `offset` 开始读最多 `len` 字节（`file` 是控制台选的编号，一个文件一个：服务开着它接着读），
    /// 二进制地回答（`req`）
    RemoteRead {
        sid: u32,
        clip: u32,
        file: u32,
        req: u32,
        path: Vec<String>,
        size: u64,
        #[serde(default)]
        mtime: Option<u64>,
        offset: u64,
        len: u32,
    },
    /// 不再读这个文件了
    RemoteClose {
        sid: u32,
        file: u32,
    },
    /// 新增一条端到端加密本地端口映射（`127.0.0.1:localPort -> remoteHost:remotePort`）
    TunnelAdd {
        sid: u32,
        local_port: u16,
        #[serde(default)]
        remote_host: Option<String>,
        remote_port: u16,
    },
    /// 查询当前会话所有活跃端口映射
    TunnelList {
        sid: u32,
    },
    /// 移除一条端口映射
    TunnelRemove {
        sid: u32,
        id: u32,
    },
    /// 独立文件管理器：列出远端快捷目录与磁盘根
    FsListRoots {
        sid: u32,
    },
    /// 独立文件管理器：列出远端目录内容
    FsListDir {
        sid: u32,
        path: String,
    },
    /// 独立文件管理器：新建目录
    FsMkdir {
        sid: u32,
        path: String,
    },
    /// 独立文件管理器：重命名或移动
    FsRename {
        sid: u32,
        from: String,
        to: String,
    },
    /// 独立文件管理器：删除文件或目录
    FsDelete {
        sid: u32,
        path: String,
    },
    /// 独立文件管理器：读取远端文件分块（返回 Base64）
    FsReadChunk {
        sid: u32,
        path: String,
        offset: u64,
        len: u32,
    },
    /// 独立文件管理器：写入远端文件分块（上传）
    FsWriteChunk {
        sid: u32,
        path: String,
        offset: u64,
        #[serde(default)]
        truncate: bool,
        data_b64: String,
    },
    /// 桌面端本机加密凭据一键解锁当前会话（Windows / macOS 锁屏或 Android 手动 PIN）
    CheckApplicationLock { sid: u32, code: String, platform: Platform },
    UnlockSession {
        sid: u32,
        code: String,
        platform: Platform,
        manual: Option<ManualPassword>,
    },
    /// 对会话的操作（输入、画质……）
    #[serde(untagged)]
    Session(Command),
}

#[derive(Debug, Deserialize)]
struct Request {
    #[serde(default)]
    id: Option<u32>,
    #[serde(flatten)]
    call: Call,
}

/// 服务 → 控制台的文本消息
#[derive(Serialize)]
#[serde(tag = "type", rename_all = "camelCase")]
pub enum Out<'a> {
    Reply {
        id: u32,
        #[serde(skip_serializing_if = "Option::is_none")]
        ok: Option<Value>,
        #[serde(skip_serializing_if = "Option::is_none")]
        err: Option<Problem>,
    },
    Server {
        state: &'a ServerState,
    },
    Event {
        ch: u32,
        event: &'a SessionEvent,
    },
    HostOnline {
        code: u32,
    },
    DevicePresence(&'a DevicePresence),
    /// 被控端要控制台这边复制的文件：列出目录（答 `fileListed`）
    FileList {
        req: u32,
        path: Vec<String>,
    },
    /// 读一块（答二进制的 `3u8 | req | 错误 | 数据`）
    FileRead {
        req: u32,
        path: Vec<String>,
        offset: u64,
        len: u32,
    },
}

/// 和一个控制台的会话：直到 WebSocket 断开（或者控制台停止响应、不再接收）才返回。
/// 返回时控制端服务随之停止，会话全部断开。正常关闭返回 `Ok`
pub async fn serve<S, E>(socket: S, setup: Setup) -> Result<()>
where
    S: Stream<Item = Result<WsMessage, E>> + Sink<WsMessage, Error = E> + Send,
    E: std::fmt::Display,
{
    serve_with(socket, setup, IDLE_TIMEOUT, |svc, local_count, tasks| {
        local_count > 0 || svc.is_some_and(|s| s.active_sessions() > 0) || !tasks.is_empty()
    })
    .await
}

struct LazyController {
    svc: Mutex<Option<Arc<ControllerService>>>,
    link: Arc<LinkConfig>,
    rt: Handle,
    report: Report,
    host_online: HostOnline,
    identity: Identity,
    on_service: Option<Arc<dyn Fn(Option<Arc<ControllerService>>) + Send + Sync>>,
}

impl LazyController {
    fn get_if_started(&self) -> Option<Arc<ControllerService>> {
        self.svc.lock().unwrap().clone()
    }

    fn get_or_start(&self) -> Arc<ControllerService> {
        let mut slot = self.svc.lock().unwrap();
        if let Some(svc) = slot.as_ref() {
            return svc.clone();
        }
        let svc = Arc::new(ControllerService::start(
            self.link.clone(),
            self.rt.clone(),
            self.report.clone(),
            self.host_online.clone(),
            self.identity.clone(),
        ));
        if let Some(cb) = &self.on_service {
            cb(Some(svc.clone()));
        }
        *slot = Some(svc.clone());
        svc
    }
}

impl Drop for LazyController {
    fn drop(&mut self) {
        if self.svc.lock().unwrap().is_some()
            && let Some(cb) = &self.on_service
        {
            cb(None);
        }
    }
}

async fn serve_with<S, E, F>(
    socket: S,
    setup: Setup,
    idle_timeout: Duration,
    has_activity: F,
) -> Result<()>
where
    S: Stream<Item = Result<WsMessage, E>> + Sink<WsMessage, Error = E> + Send,
    E: std::fmt::Display,
    F: Fn(Option<&ControllerService>, usize, &JoinSet<()>) -> bool,
{
    let (mut sink, mut stream) = socket.split();
    let (tx, mut rx) = mpsc::channel::<Queued>(OUTBOX);
    let overflow = Arc::new(Notify::new());
    let out = Outbox {
        tx,
        overflow: overflow.clone(),
        budget: Arc::new(Semaphore::new(OUTBOX_BYTES)),
    };

    let writer = async move {
        let mut ping = tokio::time::interval(PING_EVERY);
        ping.tick().await;
        let mut permits: Vec<OwnedSemaphorePermit> = Vec::with_capacity(FLUSH_BATCH_MSGS);
        loop {
            permits.clear();
            let (first_msg, first_permit) = tokio::select! {
                m = rx.recv() => match m {
                    Some(m) => (m.message, Some(m.permit)),
                    None => return,
                },
                _ = ping.tick() => (WsMessage::Ping, None),
            };
            let mut batched = 1usize;
            let mut batched_bytes = ws_message_len(&first_msg);
            if let Some(p) = first_permit {
                permits.push(p);
            }
            if let Err(e) = sink.feed(first_msg).await {
                debug!("sending to the console failed: {e}");
                return;
            }
            while batched < FLUSH_BATCH_MSGS && batched_bytes < FLUSH_BATCH_BYTES {
                match rx.try_recv() {
                    Ok(m) => {
                        batched += 1;
                        batched_bytes = batched_bytes.saturating_add(ws_message_len(&m.message));
                        permits.push(m.permit);
                        if let Err(e) = sink.feed(m.message).await {
                            debug!("sending to the console failed: {e}");
                            return;
                        }
                    }
                    Err(_) => break,
                }
            }
            if let Err(e) = sink.flush().await {
                debug!("flushing to the console failed: {e}");
                return;
            }
            permits.clear();
        }
    };

    let _ = out.json(&Out::Server {
        state: &ServerState::Connecting,
    });
    let report: Report = {
        let out = out.clone();
        let host = setup.report;
        let last = Mutex::new(ServerState::Connecting);
        Arc::new(move |s: ServerState| {
            if let Some(r) = &host {
                r(s.clone());
            }
            let mut last = last.lock().unwrap();
            if *last != s {
                let _ = out.json(&Out::Server { state: &s });
                *last = s;
            }
        })
    };
    let host_online: HostOnline = {
        let out = out.clone();
        Arc::new(move |code| {
            let _ = out.json(&Out::HostOnline { code });
        })
    };
    let lazy_svc = Arc::new(LazyController {
        svc: Mutex::new(None),
        link: setup.link.clone(),
        rt: Handle::current(),
        report,
        host_online,
        identity: setup.identity.clone(),
        on_service: setup.on_service,
    });
    // 无本机进程内连接器时（桌面控制台 WebView / web 版）保持原有立即启动行为；
    // 有 `local_host` 时（如本机 `:18443` iPad 副屏）惰性延后，连本机时零 UDP 套接字与零额外中转连接。
    if setup.local_host.is_none() {
        let _ = lazy_svc.get_or_start();
    }
    let mut console = Console {
        svc: lazy_svc,
        link_cfg: setup.link,
        identity: setup.identity,
        local_host: setup.local_host,
        transport_backlog: setup.transport_backlog,
        local_sessions: Arc::default(),
        next_local_sid: std::sync::atomic::AtomicU32::new(LOCAL_CONSOLE_SID_BASE + 1),
        local: Arc::new(LocalLink {
            out: out.clone(),
            next: std::sync::atomic::AtomicU32::new(1),
            pending: Mutex::default(),
        }),
        remote: Arc::default(),
        out,
        info: setup.info,
        clipboard: setup.clipboard,
        local_code: setup.local_code,
        unlock: setup.unlock,
        tasks: JoinSet::new(),
    };

    let reader = async {
        let mut last_any = tokio::time::Instant::now();
        // 空会话空闲起点：存在活跃会话或进行中任务时为 `None`；收到应用层消息（Text/Binary）时重置；
        // 被动 WebSocket Ping/Pong（WsMessage::Ping）仅刷新传输层存活（last_any），绝不延续无会话孤儿连接。
        let mut sessionless_since: Option<tokio::time::Instant> = Some(last_any);
        loop {
            while console.tasks.try_join_next().is_some() {}
            let now = tokio::time::Instant::now();
            let started_svc = console.svc.get_if_started();
            let local_cnt = console.local_sessions.lock().unwrap().len();
            let active = has_activity(started_svc.as_deref(), local_cnt, &console.tasks);
            if active {
                sessionless_since = None;
            }
            let transport_deadline = last_any + idle_timeout;
            let sessionless_deadline = if active {
                None
            } else {
                Some(*sessionless_since.get_or_insert(now) + idle_timeout)
            };
            let deadline =
                sessionless_deadline.map_or(transport_deadline, |s| s.min(transport_deadline));

            let msg = match tokio::time::timeout_at(deadline, stream.next()).await {
                Err(_) => {
                    while console.tasks.try_join_next().is_some() {}
                    let now = tokio::time::Instant::now();
                    if now >= transport_deadline {
                        bail!("the console stopped responding");
                    }
                    let started_svc = console.svc.get_if_started();
                    let local_cnt = console.local_sessions.lock().unwrap().len();
                    if has_activity(started_svc.as_deref(), local_cnt, &console.tasks) {
                        sessionless_since = None;
                        continue;
                    }
                    if sessionless_deadline.is_some_and(|d| now >= d) {
                        bail!("idle sessionless console closed");
                    }
                    continue;
                }
                Ok(None) => return Ok(()),
                Ok(Some(Ok(m))) => m,
                // 多半是标签页被关掉、网络断了（没有正常的关闭握手），和正常关闭一样处理
                Ok(Some(Err(e))) => {
                    debug!("receiving from the console failed: {e}");
                    return Ok(());
                }
            };
            let now = tokio::time::Instant::now();
            last_any = now;
            match msg {
                WsMessage::Text(text) => {
                    sessionless_since = None;
                    console.handle(&text);
                }
                WsMessage::Binary(b) => {
                    sessionless_since = None;
                    if let Some((sid, stream, seq, arrived_us)) = parse_ack(&b) {
                        if let Some(local) = console.local_session(sid) {
                            let _ = local.ack_at(stream, seq, arrived_us);
                        } else if let Some(svc) = console.svc.get_if_started() {
                            let _ = svc.ack_at(sid, stream, seq, arrived_us);
                        }
                    } else if let Some((sid, packet)) = parse_mic(&b) {
                        if let Some(local) = console.local_session(sid) {
                            let _ = local.mic(packet);
                        } else if let Some(svc) = console.svc.get_if_started() {
                            let _ = svc.mic(sid, packet);
                        }
                    } else if let Some((req, data)) = parse_file(&b) {
                        console.local.reply(req, Reply::Data(data));
                    }
                }
                WsMessage::Close => return Ok(()),
                WsMessage::Ping => {}
            }
        }
    };

    tokio::select! {
        r = reader => r,
        () = writer => Ok(()),
        _ = overflow.notified() => Err(anyhow!("the console isn't receiving anymore")),
    }
    // console 在这里释放：中止进行中的 connect，断开所有会话和到中转服务器的连接
}

struct Queued {
    message: WsMessage,
    permit: OwnedSemaphorePermit,
}

#[derive(Clone)]
pub struct Outbox {
    tx: mpsc::Sender<Queued>,
    overflow: Arc<Notify>,
    /// 排着的字节数
    budget: Arc<Semaphore>,
}

fn ws_message_len(message: &WsMessage) -> usize {
    match message {
        WsMessage::Text(t) => t.len(),
        WsMessage::Binary(b) => b.len(),
        WsMessage::Ping | WsMessage::Close => 0,
    }
}

impl Outbox {
    fn push(&self, message: WsMessage) -> Result<(), UiClosed> {
        let len = ws_message_len(&message);
        let permit = self
            .budget
            .clone()
            .try_acquire_many_owned(len.clamp(1, u32::MAX as usize) as u32)
            .map_err(|_| {
                self.overflow.notify_one();
                UiClosed
            })?;
        match self.tx.try_send(Queued { message, permit }) {
            Ok(()) => Ok(()),
            Err(TrySendError::Full(_)) => {
                self.overflow.notify_one();
                Err(UiClosed)
            }
            Err(TrySendError::Closed(_)) => Err(UiClosed),
        }
    }

    /// 当前 WebSocket 发送队列里积压待刷新的总字节数（用于与内核 TCP `SO_NWRITE` 合并喂入 `Flow` 低延迟节流）。
    pub fn queued_bytes(&self) -> usize {
        OUTBOX_BYTES.saturating_sub(self.budget.available_permits())
    }

    fn json(&self, v: &impl Serialize) -> Result<(), UiClosed> {
        let text = serde_json::to_string(v).map_err(|_| UiClosed)?;
        self.push(WsMessage::Text(text))
    }

    fn reply(&self, id: Option<u32>, result: Result<Value, Problem>) {
        let Some(id) = id else { return };
        let (ok, err) = match result {
            Ok(v) => (Some(v), None),
            Err(e) => (None, Some(e)),
        };
        let _ = self.json(&Out::Reply { id, ok, err });
    }
}

/// 一个会话的输出：带上控制台选的 `ch` 发给控制台
struct ConsoleUi {
    ch: u32,
    out: Outbox,
}

impl SessionUi for ConsoleUi {
    fn packet(&self, packet: Vec<u8>) -> Result<(), UiClosed> {
        // 单次精确分配 `[ch: u32 LE | header | payload]`，彻底消除 `copy_within` 整帧 4 字节平移
        let mut buf = BytesMut::with_capacity(4 + packet.len());
        buf.extend_from_slice(&self.ch.to_le_bytes());
        buf.extend_from_slice(&packet);
        self.out.push(WsMessage::Binary(buf.freeze()))
    }

    fn framed_packet(&self, framed: Bytes) -> Result<(), UiClosed> {
        if framed.len() < 4 {
            return Ok(());
        }
        // `airhand_proto::media::frame` 已经在 `[..4]` 预留了 4 字节前导槽位：
        // 独占缓冲原地覆写 `ch`（0 分配、0 拷贝、0 `copy_within`），共享缓冲单遍写出。
        let bytes = if framed.is_unique() {
            let mut v = Vec::from(framed);
            v[..4].copy_from_slice(&self.ch.to_le_bytes());
            Bytes::from(v)
        } else {
            let mut buf = BytesMut::with_capacity(framed.len());
            buf.extend_from_slice(&self.ch.to_le_bytes());
            buf.extend_from_slice(&framed[4..]);
            buf.freeze()
        };
        self.out.push(WsMessage::Binary(bytes))
    }

    fn event(&self, event: SessionEvent) -> Result<(), UiClosed> {
        self.out.json(&Out::Event {
            ch: self.ch,
            event: &event,
        })
    }
}

struct Console {
    svc: Arc<LazyController>,
    link_cfg: Arc<LinkConfig>,
    identity: Identity,
    local_host: Option<Arc<dyn LocalHostConnector>>,
    transport_backlog: Option<BacklogProbe>,
    local_sessions: Arc<Mutex<HashMap<u32, Arc<LocalSessionHandle>>>>,
    next_local_sid: std::sync::atomic::AtomicU32,
    /// 控制台这边复制的文件：被控端来取时问控制台
    local: Arc<LocalLink>,
    /// 控制台在读的被控端复制的文件：(sid, 控制台选的编号) → 文件
    remote: Arc<Mutex<HashMap<(u32, u32), Arc<tokio::sync::Mutex<RemoteFile>>>>>,
    out: Outbox,
    info: Value,
    clipboard: Option<fn() -> Box<dyn ClipboardSync>>,
    local_code: Option<Arc<dyn Fn() -> Option<u32> + Send + Sync>>,
    unlock: Option<Arc<dyn ConsoleUnlock>>,
    /// 进行中的 `connect`；控制台关闭时一起中止
    tasks: JoinSet<()>,
}

impl Console {
    fn local_session(&self, sid: u32) -> Option<Arc<LocalSessionHandle>> {
        self.local_sessions.lock().unwrap().get(&sid).cloned()
    }
}

impl Drop for Console {
    fn drop(&mut self) {
        let handles: Vec<Arc<LocalSessionHandle>> = self
            .local_sessions
            .lock()
            .unwrap()
            .drain()
            .map(|(_, h)| h)
            .collect();
        for h in handles {
            h.close();
        }
    }
}

/// 控制台对服务的请求的回答
enum Reply {
    Listed(Result<Vec<FileEntry>, FileError>),
    Data(Result<Bytes, FileError>),
}

/// 问控制台要它那边复制的文件（见模块说明的"剪贴板里的文件"）：发请求、阻塞地等回答
///（在 `spawn_blocking` 的线程上，见 [`Provider`]）
struct LocalLink {
    out: Outbox,
    next: std::sync::atomic::AtomicU32,
    pending: Mutex<HashMap<u32, std::sync::mpsc::Sender<Reply>>>,
}

impl LocalLink {
    fn call(&self, msg: impl FnOnce(u32) -> Out<'static>) -> Option<Reply> {
        let req = self.next.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let (tx, rx) = std::sync::mpsc::channel();
        self.pending.lock().unwrap().insert(req, tx);
        let sent = self.out.json(&msg(req)).is_ok();
        let got = sent.then(|| rx.recv_timeout(FILE_WAIT).ok()).flatten();
        self.pending.lock().unwrap().remove(&req);
        got
    }

    fn reply(&self, req: u32, r: Reply) {
        if let Some(tx) = self.pending.lock().unwrap().remove(&req) {
            let _ = tx.send(r);
        }
    }
}

/// 控制台这边复制的文件（网页版：在浏览器里）：被控端来取时问控制台
struct ConsoleFiles {
    link: Arc<LocalLink>,
    items: Vec<FileEntry>,
    /// 列过的（打开时要它的大小、修改时间）：完整路径 → 样子
    known: Mutex<HashMap<Vec<String>, FileEntry>>,
}

impl Provider for ConsoleFiles {
    fn items(&self) -> Vec<FileEntry> {
        self.items.clone()
    }

    fn read_dir(&self, path: &[String]) -> Result<Vec<FileEntry>, FileError> {
        let p = path.to_vec();
        let got = self.link.call(|req| Out::FileList { req, path: p });
        let entries = match got {
            Some(Reply::Listed(r)) => r?,
            _ => return Err(FileError::Closed),
        };
        let mut known = self.known.lock().unwrap();
        for e in &entries {
            let mut full = path.to_vec();
            full.extend(e.path.iter().cloned());
            known.insert(full, e.clone());
        }
        Ok(entries)
    }

    fn open(
        &self,
        path: &[String],
        offset: u64,
    ) -> Result<(Box<dyn std::io::Read + Send>, FileEntry), FileError> {
        let entry = match path {
            [one] => self.items.iter().find(|i| i.name() == one).cloned(),
            _ => self.known.lock().unwrap().get(path).cloned(),
        }
        .ok_or(FileError::NotFound)?;
        let reader = ConsoleReader {
            link: self.link.clone(),
            path: path.to_vec(),
            pos: offset,
            size: entry.size,
        };
        Ok((
            Box::new(reader),
            FileEntry {
                path: vec![entry.name().to_string()],
                ..entry
            },
        ))
    }
}

/// 控制台这边的一个文件
struct ConsoleReader {
    link: Arc<LocalLink>,
    path: Vec<String>,
    pos: u64,
    size: u64,
}

impl std::io::Read for ConsoleReader {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        if buf.is_empty() || self.pos >= self.size {
            return Ok(0);
        }
        let len = (buf.len() as u64)
            .min(FILE_CHUNK as u64)
            .min(self.size - self.pos) as u32;
        let (path, offset) = (self.path.clone(), self.pos);
        let got = self.link.call(|req| Out::FileRead {
            req,
            path,
            offset,
            len,
        });
        match got {
            Some(Reply::Data(Ok(data))) => {
                let n = data.len().min(buf.len());
                buf[..n].copy_from_slice(&data[..n]);
                self.pos += n as u64;
                Ok(n)
            }
            Some(Reply::Data(Err(FileError::Denied))) => {
                Err(std::io::ErrorKind::PermissionDenied.into())
            }
            _ => Err(std::io::Error::other("the console didn't give the file")),
        }
    }
}

impl Console {
    fn handle(&mut self, text: &str) {
        let req: Request = match serde_json::from_str(text) {
            Ok(r) => r,
            Err(e) => {
                debug!("bad message from the console: {e}");
                // 能认出 id 的话告诉控制台，免得它一直等
                #[derive(Deserialize)]
                struct Id {
                    id: Option<u32>,
                }
                if let Ok(Id { id }) = serde_json::from_str(text) {
                    self.out.reply(id, Err(Problem::failed(e)));
                }
                return;
            }
        };
        let result = match req.call {
            Call::AppInfo => Ok(self.info.clone()),
            Call::WatchDevices {
                generation,
                devices,
            } => {
                if devices.is_empty() && self.svc.get_if_started().is_none() {
                    Ok(Value::Null)
                } else {
                    let out = self.out.clone();
                    self.svc
                        .get_or_start()
                        .watch_devices(generation, devices, move |snapshot| {
                            let _ = out.json(&Out::DevicePresence(snapshot));
                        })
                        .map(|()| Value::Null)
                }
            }
            Call::Connect {
                code,
                ch,
                clipboard,
                opts,
            } => {
                if let (Some(target), Some(own)) = (
                    airhand_proto::parse_code(&code),
                    self.local_code.as_ref().and_then(|f| f()),
                ) && target == own
                {
                    self.out.reply(
                        req.id,
                        Err(Problem::failed("can't connect to this computer itself")),
                    );
                    return;
                }
                // 顺便回收已经结束的
                while self.tasks.try_join_next().is_some() {}
                if self.tasks.len() >= MAX_CONNECTING {
                    self.out
                        .reply(req.id, Err(Problem::failed("too many pending connections")));
                    return;
                }
                let clipboard_fn = self.clipboard;
                let eager_frontend = self.local_host.is_none().then(|| match clipboard_fn {
                    Some(new) => Frontend::Desktop {
                        clipboard: new(),
                        sync: clipboard,
                    },
                    None => Frontend::Browser,
                });
                let (lazy_svc, out) = (self.svc.clone(), self.out.clone());
                let local_host = self.local_host.clone();
                let local_sessions = self.local_sessions.clone();
                let local_sid = self
                    .next_local_sid
                    .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                let ctrl_id = self.identity.clone();
                let ctrl_name = self.link_cfg.name.clone();
                let ctrl_os = self.link_cfg.os.clone();
                let sock_backlog = self.transport_backlog.clone();
                self.tasks.spawn(async move {
                    let ui = Arc::new(ConsoleUi {
                        ch,
                        out: out.clone(),
                    });
                    let mk_frontend = || match clipboard_fn {
                        Some(new) => Frontend::Desktop {
                            clipboard: new(),
                            sync: clipboard,
                        },
                        None => Frontend::Browser,
                    };
                    if let Some(lh) = local_host {
                        let out_for_probe = out.clone();
                        let combined_backlog: BacklogProbe = Arc::new(move || {
                            out_for_probe
                                .queued_bytes()
                                .saturating_add(sock_backlog.as_ref().map_or(0, |p| p()))
                        });
                        let sessions_cleanup = local_sessions.clone();
                        let local_res = lh
                            .connect(LocalConnectRequest {
                                sid: local_sid,
                                code: code.clone(),
                                opts: opts.clone(),
                                controller_identity: ctrl_id,
                                controller_name: ctrl_name,
                                controller_os: ctrl_os,
                                peer_ip: std::net::IpAddr::V4(std::net::Ipv4Addr::LOCALHOST),
                                ui: ui.clone(),
                                frontend: mk_frontend(),
                                transport_backlog: Some(combined_backlog),
                                on_closed: Some(Arc::new(move |ended_sid| {
                                    sessions_cleanup.lock().unwrap().remove(&ended_sid);
                                })),
                            })
                            .await;
                        match local_res {
                            Ok(LocalConnectOutcome::Connected(info, handle)) => {
                                {
                                    let mut map = local_sessions.lock().unwrap();
                                    if !handle.is_closed() {
                                        map.insert(info.sid, handle);
                                    }
                                }
                                out.reply(
                                    req.id,
                                    serde_json::to_value(info).map_err(Problem::failed),
                                );
                                return;
                            }
                            Err(err) => {
                                out.reply(req.id, Err(err));
                                return;
                            }
                            Ok(LocalConnectOutcome::NotLocal) => {}
                        }
                    }
                    let frontend = eager_frontend.unwrap_or_else(mk_frontend);
                    let svc = lazy_svc.get_or_start();
                    let r = svc.connect(&code, opts, ui, frontend).await;
                    out.reply(
                        req.id,
                        r.and_then(|info| serde_json::to_value(info).map_err(Problem::failed)),
                    );
                });
                return;
            }
            Call::Ping => Ok(Value::Null),
            Call::WakeRelay { mac, relays } => {
                let Some(mac) = airhand_proto::parse_mac(&mac) else {
                    self.out
                        .reply(req.id, Err(Problem::failed("invalid MAC address")));
                    return;
                };
                while self.tasks.try_join_next().is_some() {}
                let (lazy_svc, out) = (self.svc.clone(), self.out.clone());
                self.tasks.spawn(async move {
                    let svc = lazy_svc.get_or_start();
                    let r = svc
                        .wake_relay(mac, relays)
                        .await
                        .map(|forwarded| serde_json::json!({ "forwarded": forwarded }));
                    out.reply(req.id, r);
                });
                return;
            }
            Call::OfferFiles { sid, items } => {
                if self.local_session(sid).is_some() {
                    Err(Problem::failed(
                        "clipboard file transfer is not supported on local display session",
                    ))
                } else if let Some(svc) = self.svc.get_if_started() {
                    let files = ConsoleFiles {
                        link: self.local.clone(),
                        items,
                        known: Mutex::default(),
                    };
                    svc.offer_files(sid, Arc::new(files)).map(|()| Value::Null)
                } else {
                    Err(Problem::NoSession)
                }
            }
            Call::FileListed {
                req: r,
                entries,
                error,
            } => {
                self.local.reply(
                    r,
                    Reply::Listed(match error {
                        Some(e) => Err(e),
                        None => Ok(entries),
                    }),
                );
                return;
            }
            Call::RemoteList {
                sid,
                clip,
                path,
                recursive,
            } => {
                let Some(svc) = self.svc.get_if_started() else {
                    return self.out.reply(req.id, Err(Problem::NoSession));
                };
                let offer = match svc.remote_files(sid, clip) {
                    Ok(o) => o,
                    Err(e) => return self.out.reply(req.id, Err(e)),
                };
                let out = self.out.clone();
                self.tasks.spawn(async move {
                    let (entries, error) = match offer.list(&path, recursive).await {
                        Ok(e) => (e, None),
                        Err(e) => (Vec::new(), Some(e)),
                    };
                    out.reply(
                        req.id,
                        Ok(serde_json::json!({ "entries": entries, "error": error })),
                    );
                });
                return;
            }
            Call::RemoteRead {
                sid,
                clip,
                file,
                req: r,
                path,
                size,
                mtime,
                offset,
                len,
            } => {
                let opened = {
                    let mut remote = self.remote.lock().unwrap();
                    match remote.get(&(sid, file)) {
                        Some(f) => Ok(f.clone()),
                        None => match self.svc.get_if_started() {
                            Some(svc) => svc.remote_files(sid, clip).map(|o| {
                                let f =
                                    Arc::new(tokio::sync::Mutex::new(o.open(path, size, mtime)));
                                remote.insert((sid, file), f.clone());
                                f
                            }),
                            None => Err(Problem::NoSession),
                        },
                    }
                };
                let out = self.out.clone();
                self.tasks.spawn(async move {
                    let Ok(f) = opened else {
                        let _ =
                            out.push(WsMessage::Binary(file_message(r, Err(FileError::Expired))));
                        return;
                    };
                    let mut f = f.lock().await;
                    f.seek(offset);
                    let mut buf = vec![0u8; len.min(FILE_CHUNK) as usize];
                    let mut got = 0;
                    let mut error = None;
                    while got < buf.len() {
                        match f.read(&mut buf[got..]).await {
                            Ok(0) => break,
                            Ok(n) => got += n,
                            Err(e) => {
                                error = Some(e);
                                break;
                            }
                        }
                    }
                    let msg = match error {
                        Some(e) => file_message(r, Err(e)),
                        None => file_message(r, Ok(&buf[..got])),
                    };
                    let _ = out.push(WsMessage::Binary(msg));
                });
                return;
            }
            Call::RemoteClose { sid, file } => {
                self.remote.lock().unwrap().remove(&(sid, file));
                Ok(Value::Null)
            }
            Call::TunnelAdd {
                sid,
                local_port,
                remote_host,
                remote_port,
            } => {
                let out = self.out.clone();
                if let Some(local) = self.local_session(sid) {
                    self.tasks.spawn(async move {
                        let r = local
                            .tunnel_add(local_port, remote_host, remote_port)
                            .await
                            .and_then(|info| serde_json::to_value(info).map_err(Problem::failed));
                        out.reply(req.id, r);
                    });
                    return;
                }
                let Some(svc) = self.svc.get_if_started() else {
                    return self.out.reply(req.id, Err(Problem::NoSession));
                };
                self.tasks.spawn(async move {
                    let r = svc
                        .tunnel_add(sid, local_port, remote_host, remote_port)
                        .await
                        .and_then(|info| serde_json::to_value(info).map_err(Problem::failed));
                    out.reply(req.id, r);
                });
                return;
            }
            Call::TunnelList { sid } => {
                if let Some(local) = self.local_session(sid) {
                    local
                        .tunnel_list()
                        .and_then(|list| serde_json::to_value(list).map_err(Problem::failed))
                } else if let Some(svc) = self.svc.get_if_started() {
                    svc.tunnel_list(sid)
                        .and_then(|list| serde_json::to_value(list).map_err(Problem::failed))
                } else {
                    Err(Problem::NoSession)
                }
            }
            Call::TunnelRemove { sid, id } => {
                if let Some(local) = self.local_session(sid) {
                    local.tunnel_remove(id).map(|()| Value::Null)
                } else if let Some(svc) = self.svc.get_if_started() {
                    svc.tunnel_remove(sid, id).map(|()| Value::Null)
                } else {
                    Err(Problem::NoSession)
                }
            }
            Call::FsListRoots { sid } => {
                self.spawn_fs_call(req.id, sid, |req_id| FsCtrlMsg::ListRoots { req_id }, |rep| {
                    match rep {
                        FsHostMsg::Roots {
                            roots,
                            home,
                            sep,
                            error,
                            ..
                        } => Ok(serde_json::json!({
                            "roots": roots,
                            "home": home,
                            "sep": sep,
                            "error": error,
                        })),
                        _ => Err(Problem::failed("unexpected fs reply")),
                    }
                });
                return;
            }
            Call::FsListDir { sid, path } => {
                self.spawn_fs_call(
                    req.id,
                    sid,
                    move |req_id| FsCtrlMsg::ListDir { req_id, path },
                    |rep| match rep {
                        FsHostMsg::Dir {
                            path,
                            parent,
                            items,
                            error,
                            ..
                        } => Ok(serde_json::json!({
                            "path": path,
                            "parent": parent,
                            "items": items,
                            "error": error,
                        })),
                        _ => Err(Problem::failed("unexpected fs reply")),
                    },
                );
                return;
            }
            Call::FsMkdir { sid, path } => {
                self.spawn_fs_call(
                    req.id,
                    sid,
                    move |req_id| FsCtrlMsg::Mkdir { req_id, path },
                    fs_op_json,
                );
                return;
            }
            Call::FsRename { sid, from, to } => {
                self.spawn_fs_call(
                    req.id,
                    sid,
                    move |req_id| FsCtrlMsg::Rename { req_id, from, to },
                    fs_op_json,
                );
                return;
            }
            Call::FsDelete { sid, path } => {
                self.spawn_fs_call(
                    req.id,
                    sid,
                    move |req_id| FsCtrlMsg::Delete { req_id, path },
                    fs_op_json,
                );
                return;
            }
            Call::FsReadChunk {
                sid,
                path,
                offset,
                len,
            } => {
                let clamped = len.clamp(1, FS_CHUNK as u32);
                self.spawn_fs_call(
                    req.id,
                    sid,
                    move |req_id| FsCtrlMsg::ReadChunk {
                        req_id,
                        path,
                        offset,
                        len: clamped,
                    },
                    |rep| match rep {
                        FsHostMsg::ReadResult {
                            data,
                            eof,
                            total_size,
                            error,
                            ..
                        } => Ok(serde_json::json!({
                            "dataB64": crate::b64::encode(&data),
                            "eof": eof,
                            "totalSize": total_size,
                            "error": error,
                        })),
                        _ => Err(Problem::failed("unexpected fs read reply")),
                    },
                );
                return;
            }
            Call::FsWriteChunk {
                sid,
                path,
                offset,
                truncate,
                data_b64,
            } => {
                let data = match crate::b64::decode(&data_b64) {
                    Ok(d) if d.len() <= FS_CHUNK => d,
                    Ok(_) => {
                        return self
                            .out
                            .reply(req.id, Err(Problem::failed("write chunk exceeds 256 KiB")));
                    }
                    Err(e) => return self.out.reply(req.id, Err(e)),
                };
                self.spawn_fs_call(
                    req.id,
                    sid,
                    move |req_id| FsCtrlMsg::WriteChunk {
                        req_id,
                        path,
                        offset,
                        truncate,
                        data,
                    },
                    fs_op_json,
                );
                return;
            }
            call @ (Call::UnlockSession { .. } | Call::CheckApplicationLock { .. }) => {
                let (sid, code, platform, action) = match call {
                    Call::CheckApplicationLock { sid, code, platform } => (sid, code, platform, UnlockAction::Check),
                    Call::UnlockSession { sid, code, platform, manual } => (
                        sid, code, platform,
                        manual.map_or(UnlockAction::Saved, |s| UnlockAction::Manual(s.0)),
                    ),
                    _ => unreachable!(),
                };
                let Some(unlock) = self.unlock.clone() else {
                    self.out.reply(
                        req.id,
                        Err(Problem::failed(
                            "encrypted unlock is only available in the desktop app",
                        )),
                    );
                    return;
                };
                let Some(svc) = self.svc.get_if_started() else {
                    self.out.reply(req.id, Err(Problem::failed("unlock requires a matching session")));
                    return;
                };
                let manual = matches!(action, UnlockAction::Manual(_));
                if !svc.matches_device(sid, &code, manual)
                    || (!matches!(action, UnlockAction::Saved) && !matches!(platform, Platform::Mac | Platform::Windows)) {
                    self.out.reply(req.id, Err(Problem::failed("unlock requires a matching session")));
                    return;
                }
                let out = self.out.clone();
                self.tasks.spawn(async move {
                    let r = unlock.unlock_session(svc, sid, code, platform, action).await;
                    out.reply(req.id, r);
                });
                return;
            }
            Call::Session(c) => {
                let sid = c.sid();
                if let Some(local) = self.local_session(sid) {
                    local.command(c).map(|()| Value::Null)
                } else if let Some(svc) = self.svc.get_if_started() {
                    svc.command(c).map(|()| Value::Null)
                } else {
                    Err(Problem::NoSession)
                }
            }
        };
        self.out.reply(req.id, result);
    }

    fn spawn_fs_call<B, M>(&mut self, id: Option<u32>, sid: u32, build: B, map_rep: M)
    where
        B: FnOnce(u32) -> FsCtrlMsg + Send + 'static,
        M: FnOnce(FsHostMsg) -> Result<Value, Problem> + Send + 'static,
    {
        let out = self.out.clone();
        if let Some(local) = self.local_session(sid) {
            self.tasks.spawn(async move {
                let r = local.fs_request(build).await.and_then(map_rep);
                out.reply(id, r);
            });
            return;
        }
        let Some(svc) = self.svc.get_if_started() else {
            self.out.reply(id, Err(Problem::NoSession));
            return;
        };
        self.tasks.spawn(async move {
            let r = svc.fs_request(sid, build).await.and_then(map_rep);
            out.reply(id, r);
        });
    }
}

fn fs_op_json(rep: FsHostMsg) -> Result<Value, Problem> {
    match rep {
        FsHostMsg::OpResult { ok, error, .. } => Ok(serde_json::json!({
            "ok": ok,
            "error": error,
        })),
        _ => Err(Problem::failed("unexpected fs op reply")),
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn checking_application_lock_is_not_an_unlock_request() {
        let req: Request = serde_json::from_str(
            r#"{"id":2,"cmd":"checkApplicationLock","sid":7,"code":"123456","platform":"mac"}"#,
        ).unwrap();
        assert!(matches!(req.call, Call::CheckApplicationLock { sid: 7, .. }));
    }

    #[tokio::test]
    async fn desktop_clipboard_frontend_is_enabled_for_both_desktop_and_application_sessions() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        static CLIPBOARD_INITS: AtomicUsize = AtomicUsize::new(0);

        struct NoopClip;
        impl ClipboardSync for NoopClip {
            fn poll(&mut self) -> Option<crate::controller::Clip> {
                None
            }
            fn apply(&self, _: String) {}
            fn apply_files(&self, offer: crate::files::RemoteOffer) {
                offer.ready();
            }
            fn apply_image(&self, _: crate::files::RemoteOffer) {}
        }
        fn make_clip() -> Box<dyn ClipboardSync> {
            CLIPBOARD_INITS.fetch_add(1, Ordering::SeqCst);
            Box::new(NoopClip)
        }

        CLIPBOARD_INITS.store(0, Ordering::SeqCst);
        let (to_console, mut from_service) = mpsc::unbounded_channel();
        let (to_service, from_console) = mpsc::unbounded_channel();
        let pipe = Pipe {
            rx: from_console,
            tx: to_console,
        };
        let mut setup = test_setup();
        setup.clipboard = Some(make_clip);
        let served = tokio::spawn(serve(pipe, setup));

        for msg in [
            r#"{"id":1,"cmd":"connect","code":"invalid","ch":1,"clipboard":true,"application":false}"#,
            r#"{"id":2,"cmd":"connect","code":"invalid","ch":2,"clipboard":true,"application":true}"#,
        ] {
            to_service.send(WsMessage::Text(msg.into())).unwrap();
        }

        let mut replies = Vec::new();
        while replies.len() < 2 {
            if let WsMessage::Text(t) = from_service.recv().await.unwrap() {
                let v: Value = serde_json::from_str(&t).unwrap();
                if v["type"] == "reply" {
                    replies.push(v);
                }
            }
        }
        assert_eq!(replies[0]["id"], json!(1));
        assert_eq!(replies[0]["err"]["kind"], json!("invalidCode"));
        assert_eq!(replies[1]["id"], json!(2));
        assert_eq!(replies[1]["err"]["kind"], json!("invalidCode"));
        assert_eq!(
            CLIPBOARD_INITS.load(Ordering::SeqCst),
            2,
            "Call::Connect must wire Frontend::Desktop clipboard sync for both desktop and application sessions"
        );

        to_service.send(WsMessage::Close).unwrap();
        served.await.unwrap().unwrap();
    }

    #[test]
    fn manual_unlock_is_transient_and_redacted() {
        let req: Request = serde_json::from_str(
            r#"{"id":1,"cmd":"unlockSession","sid":7,"code":"123456","platform":"mac","manual":"temporary-example"}"#,
        ).unwrap();
        assert!(!format!("{req:?}").contains("temporary-example"));
        assert!(matches!(req.call, Call::UnlockSession { manual: Some(_), .. }));
    }

    use super::*;
    use airhand_proto::session::{Codec, InputEvent, QualitySettings};
    use serde_json::json;
    use std::convert::Infallible;
    use std::pin::Pin;
    use std::task::{Context, Poll};

    /// 前端（client/src/lib/ack.ts 的 ackMessage）发的二进制确认（旧版 9/10B 与扩展 18B 带客户端到达时间戳）
    #[test]
    fn binary_acks() {
        assert_eq!(
            parse_ack(&[1, 3, 0, 0, 0, 0x2a, 1, 0, 0, 2]),
            Some((3, 2, 298, None))
        );
        // 第 0 路可以不写
        assert_eq!(
            parse_ack(&[1, 3, 0, 0, 0, 0x2a, 1, 0, 0]),
            Some((3, 0, 298, None))
        );
        // 扩展 18 字节：带客户端到达时间戳（u64 LE 微秒）
        let ts: u64 = 0x0102_0304_0506_0708;
        let mut ext = vec![1, 3, 0, 0, 0, 0x2a, 1, 0, 0, 2];
        ext.extend_from_slice(&ts.to_le_bytes());
        assert_eq!(parse_ack(&ext), Some((3, 2, 298, Some(ts))));
        // 扩展 18 字节但 arrived_us == 0 视为无时间戳（None）
        let mut ext_zero = vec![1, 3, 0, 0, 0, 0x2a, 1, 0, 0, 0];
        ext_zero.extend_from_slice(&0u64.to_le_bytes());
        assert_eq!(parse_ack(&ext_zero), Some((3, 0, 298, None)));
        // 超过 18 字节的前向兼容负载也正常解析前 18 字节
        ext.extend_from_slice(&[0xaa, 0xbb]);
        assert_eq!(parse_ack(&ext), Some((3, 2, 298, Some(ts))));
        // 非法标签或截断长度
        assert_eq!(parse_ack(&[2, 3, 0, 0, 0, 0x2a, 1, 0, 0]), None);
        assert_eq!(parse_ack(&[2, 3, 0, 0, 0, 0x2a, 1, 0, 0, 0]), None);
        let mut bad_tag = vec![2, 3, 0, 0, 0, 0x2a, 1, 0, 0, 0];
        bad_tag.extend_from_slice(&ts.to_le_bytes());
        assert_eq!(parse_ack(&bad_tag), None);
        assert_eq!(parse_ack(&[1, 3, 0, 0, 0, 0x2a, 1, 0, 0, 0, 0]), None);
        assert_eq!(parse_ack(&[1; 17]), None);
        assert_eq!(parse_ack(&[1, 3, 0, 0, 0]), None);
        assert_eq!(parse_ack(&[]), None);
    }

    /// 前端（client/src/lib/media.ts 的 micMessage）发的麦克风声音包：不拷贝，取后面的部分
    #[test]
    fn binary_mic_packets() {
        let b = Bytes::from_static(&[2, 3, 1, 0, 0, 9, 8, 7]);
        let (sid, packet) = parse_mic(&b).unwrap();
        assert_eq!((sid, &packet[..]), (259, &[9u8, 8, 7][..]));
        assert_eq!(packet.as_ptr(), b[5..].as_ptr());
        assert_eq!(
            parse_mic(&Bytes::from_static(&[2, 3, 0, 0, 0]))
                .unwrap()
                .1
                .len(),
            0
        );
        assert!(parse_mic(&Bytes::from_static(&[2, 3, 0, 0])).is_none());
        assert!(parse_mic(&Bytes::from_static(&[1, 3, 0, 0, 0, 1, 0, 0, 0])).is_none());
        assert!(parse_mic(&Bytes::new()).is_none());
    }

    /// 剪贴板里的文件的内容：控制台发来的 `3u8 | req | 错误 | 数据`，发给控制台的 `FILE_CHANNEL | req | 错误 | 数据`
    #[test]
    fn binary_file_data() {
        let b = Bytes::from_static(&[3, 7, 0, 0, 0, 0xff, 0xff, 0xff, 0xff, 1, 2]);
        let (req, data) = parse_file(&b).unwrap();
        assert_eq!((req, data.unwrap().as_ref()), (7, &[1u8, 2][..]));
        let b = Bytes::from_static(&[3, 7, 0, 0, 0, 4, 0, 0, 0]);
        assert_eq!(parse_file(&b).unwrap().1, Err(FileError::TooLarge));
        assert!(parse_file(&Bytes::from_static(&[3, 7, 0, 0, 0])).is_none());
        let m = file_message(9, Ok(b"ab"));
        assert_eq!(
            &m[..],
            [
                0xff, 0xff, 0xff, 0xff, 9, 0, 0, 0, 0xff, 0xff, 0xff, 0xff, b'a', b'b'
            ]
        );
        let m = file_message(9, Err(FileError::Changed));
        assert_eq!(&m[8..], [2, 0, 0, 0]);
    }

    /// 被控端来取控制台这边复制的文件：服务问控制台（fileList、fileRead），控制台的回答交给在等的
    #[test]
    fn console_files_ask_the_console() {
        use airhand_proto::files::FileKind;
        let (out, mut rx) = outbox(16, 1 << 20);
        let link = Arc::new(LocalLink {
            out,
            next: std::sync::atomic::AtomicU32::new(1),
            pending: Mutex::default(),
        });
        let item = |path: &[&str], kind, size| FileEntry {
            path: path.iter().map(|s| s.to_string()).collect(),
            kind,
            size,
            mtime: None,
            target: None,
        };
        let files = Arc::new(ConsoleFiles {
            link: link.clone(),
            items: vec![item(&["d"], FileKind::Dir, 0)],
            known: Mutex::default(),
        });
        let f = files.clone();
        let worker = std::thread::spawn(move || {
            let listed = f.read_dir(&["d".to_string()]).unwrap();
            assert_eq!(listed[0].name(), "x.txt");
            let (mut r, e) = f.open(&["d".into(), "x.txt".into()], 1).unwrap();
            assert_eq!(e.size, 5);
            let mut out = Vec::new();
            std::io::Read::read_to_end(&mut r, &mut out).unwrap();
            out
        });
        let next = |rx: &mut mpsc::Receiver<Queued>| -> Value {
            let q = rx.blocking_recv().unwrap();
            let WsMessage::Text(t) = q.message else {
                panic!()
            };
            serde_json::from_str(&t).unwrap()
        };
        let m = next(&mut rx);
        assert_eq!(m["type"], "fileList");
        assert_eq!(m["path"], json!(["d"]));
        let req: Request = serde_json::from_value(json!({
            "cmd": "fileListed", "req": m["req"],
            "entries": [{ "path": ["x.txt"], "kind": "file", "size": 5, "mtime": null }]
        }))
        .unwrap();
        let Call::FileListed {
            req: r, entries, ..
        } = req.call
        else {
            panic!()
        };
        link.reply(r, Reply::Listed(Ok(entries)));
        let m = next(&mut rx);
        assert_eq!(
            (m["type"].as_str(), m["offset"].as_u64(), m["len"].as_u64()),
            (Some("fileRead"), Some(1), Some(4))
        );
        link.reply(
            m["req"].as_u64().unwrap() as u32,
            Reply::Data(Ok(Bytes::from_static(b"ello"))),
        );
        assert_eq!(worker.join().unwrap(), b"ello");
    }

    fn outbox(messages: usize, bytes: usize) -> (Outbox, mpsc::Receiver<Queued>) {
        let (tx, rx) = mpsc::channel(messages);
        let out = Outbox {
            tx,
            overflow: Arc::new(Notify::new()),
            budget: Arc::new(Semaphore::new(bytes)),
        };
        (out, rx)
    }

    #[tokio::test]
    async fn zero_shift_media_envelope_and_in_place_framed_packet() {
        let (out, mut rx) = outbox(4, OUTBOX_BYTES);
        assert_eq!(out.queued_bytes(), 0);
        let ui = ConsoleUi {
            ch: 7,
            out: out.clone(),
        };

        // 1. `ConsoleUi::packet`: single-pass `[ch: u32 LE | payload]` without `copy_within`
        ui.packet(vec![1, 2, 3]).unwrap();
        assert_eq!(out.queued_bytes(), 7);
        let q1 = rx.recv().await.unwrap();
        let WsMessage::Binary(bytes) = q1.message else {
            panic!()
        };
        assert_eq!(bytes.as_ref(), &[7, 0, 0, 0, 1, 2, 3]);
        drop(q1.permit);
        assert_eq!(out.queued_bytes(), 0);

        // 2. `ConsoleUi::framed_packet` on unique `media::frame` buffer: 0 allocations, 0 copies!
        let vh = airhand_proto::media::VideoHeader {
            seq: 5,
            stream: 0,
            key: true,
            codec: Codec::H265,
            width: 2160,
            height: 1620,
            capture_us: 42,
            reference: None,
        };
        let wire = airhand_proto::media::frame(&vh.encode(), &[&[0xab; 128]]);
        let orig_ptr = wire.as_ptr();
        let expected_len = wire.len();
        ui.framed_packet(Bytes::from(wire)).unwrap();
        assert_eq!(out.queued_bytes(), expected_len);
        let q2 = rx.recv().await.unwrap();
        let WsMessage::Binary(framed_out) = q2.message else {
            panic!()
        };
        assert_eq!(
            framed_out.as_ptr(),
            orig_ptr,
            "unique framed_packet must overwrite 4-byte channel prefix in place with 0 reallocations"
        );
        assert_eq!(&framed_out[..4], &7u32.to_le_bytes());
        assert_eq!(
            airhand_proto::media::VideoHeader::decode(&framed_out[4..]),
            Some(vh)
        );
        drop(q2.permit);
        assert_eq!(out.queued_bytes(), 0);

        // 3. `ConsoleUi::framed_packet` on shared `Bytes` (e.g. multi-subscriber audio): single-pass fallback
        let shared = Bytes::from(airhand_proto::media::frame(&vh.encode(), &[&[0xcd; 32]]));
        let _keep = shared.clone();
        ui.framed_packet(shared).unwrap();
        let WsMessage::Binary(shared_out) = rx.recv().await.unwrap().message else {
            panic!()
        };
        assert_eq!(&shared_out[..4], &7u32.to_le_bytes());
        assert_eq!(
            airhand_proto::media::VideoHeader::decode(&shared_out[4..]),
            Some(vh)
        );
    }

    #[tokio::test]
    async fn outbox_limits_bytes_and_releases_budget_on_drop() {
        let (out, mut rx) = outbox(8, 10);
        let six = || WsMessage::Binary(Bytes::from_static(b"123456"));
        out.push(six()).unwrap();
        assert!(out.push(six()).is_err());
        drop(rx.recv().await);
        out.push(six()).unwrap();
    }

    #[test]
    fn parse_requests() {
        let r: Request = serde_json::from_value(json!({
            "id": 7, "cmd": "connect", "code": "123 456", "ch": 3, "audio": true, "clipboard": true,
            "settings": { "fps": 60, "bitrateKbps": 8000, "maxShort": 1080, "adaptive": true, "codec": "av1" }
        }))
        .unwrap();
        assert_eq!(r.id, Some(7));
        let Call::Connect {
            code,
            ch,
            clipboard,
            opts,
        } = r.call
        else {
            panic!("{:?}", r.call)
        };
        assert_eq!((code.as_str(), ch, clipboard), ("123 456", 3, true));
        assert_eq!(
            (opts.resume, opts.host_key, opts.pairing),
            (None, None, None)
        );
        assert_eq!(
            opts.settings,
            QualitySettings {
                fps: 60,
                bitrate_kbps: 8000,
                max_short: 1080,
                adaptive: true,
                codec: Codec::AV1,
                draw_cursor: false,
                chroma_444: false,
                video_paused: false,
            }
        );
        assert!(opts.audio);

        // 重连：带上凭证。和 Android 共用的连接选项样例（tests/protocol.json）
        let fixture: Value = serde_json::from_str(include_str!("../tests/protocol.json")).unwrap();
        let mut connect = fixture["connectOptions"].clone();
        connect["id"] = json!(8);
        connect["cmd"] = json!("connect");
        connect["code"] = json!("123456");
        connect["ch"] = json!(4);
        let r: Request = serde_json::from_value(connect).unwrap();
        let Call::Connect {
            opts, clipboard, ..
        } = r.call
        else {
            panic!("{:?}", r.call)
        };
        assert!(!clipboard);
        assert_eq!(
            opts,
            serde_json::from_value::<ConnectOptions>(fixture["connectOptions"].clone()).unwrap()
        );
        assert!(opts.resume.is_some() && opts.host_key.is_some() && opts.pairing.is_some());

        // 不带 id：不回复
        let r: Request = serde_json::from_value(json!({
            "cmd": "input", "sid": 1,
            "events": [{ "type": "mouseMove", "x": 0.5, "y": 0.25 }, { "type": "mouseDelta", "dx": -2, "dy": 3 }, { "type": "releaseAll" }]
        }))
        .unwrap();
        assert_eq!(r.id, None);
        let Call::Session(Command::Input { sid: 1, events }) = r.call else {
            panic!("{:?}", r.call)
        };
        assert_eq!(
            events,
            vec![
                InputEvent::MouseMove {
                    x: 0.5,
                    y: 0.25,
                    stream: 0,
                    window_id: None,
                },
                InputEvent::MouseDelta { dx: -2, dy: 3 },
                InputEvent::ReleaseAll
            ]
        );

        let r: Request = serde_json::from_str(r#"{"id":1,"cmd":"appInfo"}"#).unwrap();
        assert!(matches!(r.call, Call::AppInfo));
        let r: Request = serde_json::from_str(r#"{"cmd":"ack","sid":2,"seq":99}"#).unwrap();
        assert!(matches!(
            r.call,
            Call::Session(Command::Ack {
                sid: 2,
                seq: 99,
                stream: 0
            })
        ));
        let r: Request = serde_json::from_str(r#"{"id":4,"cmd":"ping"}"#).unwrap();
        assert!(matches!(r.call, Call::Ping));
        let r: Request = serde_json::from_value(json!({
            "cmd": "watchDevices", "generation": 9, "devices": [{"code": 123456, "resume": vec![7; 16]}]
        }))
        .unwrap();
        assert!(
            matches!(r.call, Call::WatchDevices { generation: 9, devices }
            if devices == [WatchedDevice { code: 123456, resume: [7; 16] }])
        );
        assert!(serde_json::from_str::<Request>(r#"{"id":1,"cmd":"nope"}"#).is_err());

        // 和 Android 共用的命令样例
        for c in fixture["commands"].as_array().unwrap() {
            let mut with_id = c.clone();
            with_id["id"] = json!(9);
            let r: Request = serde_json::from_value(with_id).unwrap_or_else(|e| panic!("{c}: {e}"));
            assert_eq!(r.id, Some(9));
            assert!(matches!(r.call, Call::Session(_)), "{c}");
        }
    }

    /// 前端（client/src/lib/console.ts）依赖这个 JSON 形状
    #[test]
    fn output_shape() {
        let v = |o: &Out| serde_json::to_value(o).unwrap();
        assert_eq!(
            v(&Out::Reply {
                id: 1,
                ok: Some(Value::Null),
                err: None
            }),
            json!({ "type": "reply", "id": 1, "ok": null })
        );
        assert_eq!(
            v(&Out::Reply {
                id: 2,
                ok: None,
                err: Some(Problem::CodeNotFound)
            }),
            json!({ "type": "reply", "id": 2, "err": { "kind": "codeNotFound" } })
        );
        assert_eq!(
            v(&Out::Server {
                state: &ServerState::Connected
            }),
            json!({ "type": "server", "state": { "state": "connected" } })
        );
        assert_eq!(
            v(&Out::Event {
                ch: 3,
                event: &SessionEvent::Clipboard { text: "x".into() }
            }),
            json!({ "type": "event", "ch": 3, "event": { "type": "clipboard", "text": "x" } })
        );
        assert_eq!(
            v(&Out::HostOnline { code: 123_456 }),
            json!({ "type": "hostOnline", "code": 123_456 })
        );
        assert_eq!(
            v(&Out::DevicePresence(&DevicePresence {
                generation: 9,
                online: vec![123_456],
                offline: vec![654_321],
            })),
            json!({ "type": "devicePresence", "generation": 9, "online": [123456], "offline": [654321] })
        );
    }

    /// 内存里的 WebSocket：测试往 `tx` 里放控制台发的，从 `rx` 里取服务发的
    struct Pipe {
        rx: mpsc::UnboundedReceiver<WsMessage>,
        tx: mpsc::UnboundedSender<WsMessage>,
    }

    impl Stream for Pipe {
        type Item = Result<WsMessage, Infallible>;
        fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
            self.rx.poll_recv(cx).map(|m| m.map(Ok))
        }
    }

    impl Sink<WsMessage> for Pipe {
        type Error = Infallible;
        fn poll_ready(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<Result<(), Infallible>> {
            Poll::Ready(Ok(()))
        }
        fn start_send(self: Pin<&mut Self>, m: WsMessage) -> Result<(), Infallible> {
            let _ = self.tx.send(m);
            Ok(())
        }
        fn poll_flush(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<Result<(), Infallible>> {
            Poll::Ready(Ok(()))
        }
        fn poll_close(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<Result<(), Infallible>> {
            Poll::Ready(Ok(()))
        }
    }

    /// 一条连接从头到尾：先告诉控制台服务器的状态，命令按顺序回复，坏消息能认出 id 的也回复，关闭时 serve 返回
    #[tokio::test]
    async fn serves_a_console() {
        let (to_console, mut from_service) = mpsc::unbounded_channel();
        let (to_service, from_console) = mpsc::unbounded_channel();
        let pipe = Pipe {
            rx: from_console,
            tx: to_console,
        };
        // 连不上的服务器：只会一直重试，不影响命令
        let link = Arc::new(LinkConfig::new("127.0.0.1:9", "", "test", "test").unwrap());
        let setup = Setup {
            link,
            identity: Identity::generate(),
            info: json!({ "version": "1" }),
            report: None,
            clipboard: None,
            local_code: None,
            unlock: None,
            on_service: None,
            local_host: None,
            transport_backlog: None,
        };
        let served = tokio::spawn(serve(pipe, setup));
        let mut next = async || match from_service.recv().await.unwrap() {
            WsMessage::Text(t) => serde_json::from_str::<Value>(&t).unwrap(),
            m => panic!("{m:?}"),
        };
        assert_eq!(
            next().await,
            json!({ "type": "server", "state": { "state": "connecting" } })
        );
        for m in [
            r#"{"id":1,"cmd":"appInfo"}"#,
            r#"{"id":2,"cmd":"ping"}"#,
            r#"{"id":3,"cmd":"keyframe","sid":9}"#,
            r#"{"id":4,"cmd":"nope"}"#,
            r#"{"cmd":"input","sid":9,"events":[]}"#,
            r#"{"id":5,"cmd":"ping"}"#,
            r#"{"id":6,"cmd":"unlockSession","sid":9,"code":"931258","platform":"mac"}"#,
        ] {
            to_service.send(WsMessage::Text(m.into())).unwrap();
        }
        to_service
            .send(WsMessage::Binary(Bytes::from_static(&[
                1, 9, 0, 0, 0, 1, 0, 0, 0,
            ])))
            .unwrap();
        let mut replies = Vec::new();
        while replies.len() < 6 {
            let m = next().await;
            if m["type"] == "reply" {
                replies.push(m);
            }
        }
        assert_eq!(
            replies[0],
            json!({ "type": "reply", "id": 1, "ok": { "version": "1" } })
        );
        assert_eq!(replies[1], json!({ "type": "reply", "id": 2, "ok": null }));
        assert_eq!(
            replies[2],
            json!({ "type": "reply", "id": 3, "err": { "kind": "noSession" } })
        );
        assert_eq!(
            (&replies[3]["id"], &replies[3]["err"]["kind"]),
            (&json!(4), &json!("failed"))
        );
        // 不带 id 的输入没有回复
        assert_eq!(replies[4], json!({ "type": "reply", "id": 5, "ok": null }));
        // unlockSession 能被正确反序列化（这里 setup.unlock 为 None，返回 desktop-only 错误而非 parse error）
        assert_eq!(replies[5]["id"], json!(6));
        assert_eq!(replies[5]["err"]["kind"], json!("failed"));
        assert!(
            replies[5]["err"]["detail"]
                .as_str()
                .unwrap_or("")
                .contains("desktop app"),
            "unexpected reply: {}",
            replies[5]
        );
        to_service.send(WsMessage::Close).unwrap();
        served.await.unwrap().unwrap();
    }

    fn test_setup() -> Setup {
        let link = Arc::new(LinkConfig::new("127.0.0.1:9", "", "test", "test").unwrap());
        Setup {
            link,
            identity: Identity::generate(),
            info: json!({ "version": "1" }),
            report: None,
            clipboard: None,
            local_code: None,
            unlock: None,
            on_service: None,
            local_host: None,
            transport_backlog: None,
        }
    }

    /// 孤儿空会话 WebSocket 仅靠浏览器自动回复 WS Pong（WsMessage::Ping），不得无限续命；
    /// 超过空闲超时后必须自动回收（释放 TCP / QUIC / mDNS 句柄）。
    #[tokio::test(start_paused = true)]
    async fn sessionless_orphan_with_only_ws_pongs_is_reaped() {
        let (to_console, _from_service) = mpsc::unbounded_channel();
        let (to_service, from_console) = mpsc::unbounded_channel();
        let pipe = Pipe {
            rx: from_console,
            tx: to_console,
        };
        let mut served = tokio::spawn(serve(pipe, test_setup()));

        // 每 10 秒发送一次被动 WS Pong（映射到 WsMessage::Ping），绝不发应用层 Text/Binary
        for _ in 0..4 {
            tokio::time::advance(Duration::from_secs(10)).await;
            tokio::task::yield_now().await;
            let _ = to_service.send(WsMessage::Ping);
            tokio::task::yield_now().await;
            assert!(!served.is_finished(), "must not reap before IDLE_TIMEOUT");
        }
        tokio::time::advance(Duration::from_secs(6)).await;
        let res = (&mut served).await.unwrap();
        let err = res.expect_err("sessionless orphan must be reaped past IDLE_TIMEOUT");
        assert!(
            err.to_string().contains("sessionless"),
            "unexpected reap error: {err}"
        );
    }

    /// 有活跃会话（例如 iPad 扩展副屏长时间显示静止 PDF）时，只要底层 WS Pong 保活正常就绝不超时；
    /// 会话结束后若变为空会话孤儿，给足一个完整空闲窗口后再回收；底层彻底断连则正常超时断开。
    #[tokio::test(start_paused = true)]
    async fn active_session_survives_static_screen_with_only_ws_pongs_and_reaps_after_end() {
        use std::sync::atomic::{AtomicBool, Ordering};

        let (to_console, _from_service) = mpsc::unbounded_channel();
        let (to_service, from_console) = mpsc::unbounded_channel();
        let pipe = Pipe {
            rx: from_console,
            tx: to_console,
        };
        let active = Arc::new(AtomicBool::new(true));
        let active_check = active.clone();
        let mut served =
            tokio::spawn(serve_with(pipe, test_setup(), IDLE_TIMEOUT, move |_, _, _| {
                active_check.load(Ordering::Acquire)
            }));

        // 连续 3 分钟（4×IDLE_TIMEOUT）无任何应用层消息，仅有 15s 一次的 WS Pong：绝不能断开
        for _ in 0..12 {
            tokio::time::advance(Duration::from_secs(15)).await;
            tokio::task::yield_now().await;
            to_service.send(WsMessage::Ping).unwrap();
            tokio::task::yield_now().await;
            assert!(
                !served.is_finished(),
                "active session must never time out while WS Pong heartbeats arrive"
            );
        }

        // 会话结束变为无会话：在刚结束后的前 30s 内应保留完整宽限期，超过 45s 后被回收
        active.store(false, Ordering::Release);
        to_service.send(WsMessage::Ping).unwrap();
        for _ in 0..3 {
            tokio::time::advance(Duration::from_secs(10)).await;
            tokio::task::yield_now().await;
            to_service.send(WsMessage::Ping).unwrap();
            tokio::task::yield_now().await;
            assert!(
                !served.is_finished(),
                "freshly sessionless console must get a full IDLE_TIMEOUT grace period"
            );
        }
        tokio::time::advance(Duration::from_secs(16)).await;
        let res = (&mut served).await.unwrap();
        assert!(res.is_err(), "sessionless console must reap after grace period");
    }

    /// 连续突发的多条发送消息应通过 `feed` + 单次 `flush` 合并写出，减少 TLS+TCP 刷新次数
    #[tokio::test]
    async fn writer_batches_consecutive_messages_into_fewer_flushes() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        struct CountingPipe {
            rx: mpsc::UnboundedReceiver<WsMessage>,
            tx: mpsc::UnboundedSender<WsMessage>,
            flushes: Arc<AtomicUsize>,
        }

        impl Stream for CountingPipe {
            type Item = Result<WsMessage, Infallible>;
            fn poll_next(
                mut self: Pin<&mut Self>,
                cx: &mut Context<'_>,
            ) -> Poll<Option<Self::Item>> {
                self.rx.poll_recv(cx).map(|m| m.map(Ok))
            }
        }

        impl Sink<WsMessage> for CountingPipe {
            type Error = Infallible;
            fn poll_ready(
                self: Pin<&mut Self>,
                _: &mut Context<'_>,
            ) -> Poll<Result<(), Infallible>> {
                Poll::Ready(Ok(()))
            }
            fn start_send(self: Pin<&mut Self>, m: WsMessage) -> Result<(), Infallible> {
                let _ = self.tx.send(m);
                Ok(())
            }
            fn poll_flush(
                self: Pin<&mut Self>,
                _: &mut Context<'_>,
            ) -> Poll<Result<(), Infallible>> {
                self.flushes.fetch_add(1, Ordering::Relaxed);
                Poll::Ready(Ok(()))
            }
            fn poll_close(
                self: Pin<&mut Self>,
                _: &mut Context<'_>,
            ) -> Poll<Result<(), Infallible>> {
                Poll::Ready(Ok(()))
            }
        }

        let (to_console, mut from_service) = mpsc::unbounded_channel();
        let (to_service, from_console) = mpsc::unbounded_channel();
        let flushes = Arc::new(AtomicUsize::new(0));
        let pipe = CountingPipe {
            rx: from_console,
            tx: to_console,
            flushes: flushes.clone(),
        };
        let served = tokio::spawn(serve(pipe, test_setup()));
        // 消费初始 ServerState::Connecting
        let _ = from_service.recv().await.unwrap();
        let flushes_before = flushes.load(Ordering::Relaxed);

        // 连续入队 6 条 ping 请求：reader 在单个调度轮次内将 6 条回复全部推入 outbox，
        // writer 应将它们合并在远少于 6 次的 flush 内写出
        for id in 1..=6u32 {
            to_service
                .send(WsMessage::Text(format!(r#"{{"id":{id},"cmd":"ping"}}"#)))
                .unwrap();
        }
        let mut got_replies = 0usize;
        while got_replies < 6 {
            if let WsMessage::Text(t) = from_service.recv().await.unwrap() {
                let v: Value = serde_json::from_str(&t).unwrap();
                if v["type"] == "reply" {
                    got_replies += 1;
                }
            }
        }
        let flushes_used = flushes.load(Ordering::Relaxed) - flushes_before;
        assert!(
            flushes_used >= 1 && flushes_used < 6,
            "expected batched flushes (< 6 for 6 burst replies), got {flushes_used}"
        );
        to_service.send(WsMessage::Close).unwrap();
        served.await.unwrap().unwrap();
    }

    /// 当注入了 `local_host` 时，`console::serve` 在本机会话全程保持 `ControllerService` 未初始化
    /// （0 个控制端服务实例、0 个 UDP 套接字、0 条额外中转连接），并支持组合 `Outbox + socket` 积压探针；
    /// 仅当请求非本机控制码返回 `NotLocal` 时才惰性初始化 `ControllerService`。
    #[tokio::test]
    async fn local_host_keeps_controller_service_lazy_and_wires_combined_backlog() {
        use crate::host::{Acks, Flows, Gate, Pairing, PairingStore, Platform as HostPlatform, Request as HostReq, Senders, Start};
        use crate::inproc::InProcHost;
        use airhand_proto::session::{ByeReason, HostHello, HostMsg, Platform as ProtoPlatform};
        use std::sync::atomic::{AtomicUsize, Ordering};
        use tokio::sync::watch;

        struct MemStore;
        impl PairingStore for MemStore {
            fn changed(&self, _: &crate::host::PairingState) {}
        }
        struct SimpleGate {
            id: Identity,
            pairing: Pairing,
        }
        impl Gate for SimpleGate {
            fn identity(&self) -> Identity {
                self.id.clone()
            }
            fn begin_pairing(&self) -> Option<Box<dyn crate::secure::PairingAttempt + '_>> {
                self.pairing.begin()
            }
            fn is_known(&self, key: &[u8; 32]) -> bool {
                self.pairing.is_known(key)
            }
        }
        struct MiniPlatform {
            flows: Arc<Flows>,
            senders: Senders,
        }
        impl HostPlatform for MiniPlatform {
            type Event = ();
            fn acks(&self) -> Arc<dyn Acks> {
                self.flows.clone()
            }
            async fn start(&mut self, _: Start) -> Result<()> {
                self.senders.out.send(&HostMsg::Hello(HostHello {
                    hostname: "mac-local".into(),
                    os: "macOS".into(),
                    version: "0.5.22".into(),
                    displays: Vec::new(),
                    current_display: 0,
                    codecs: vec![Codec::H265],
                    platform: ProtoPlatform::Mac,
                    touch: false,
                    actions: Vec::new(),
                    shown: Vec::new(),
                    streams: 1,
                    mac: None,
                    chroma_444: false,
                    stylus: true,
                    cursor_pos: true,
                }))?;
                Ok(())
            }
            async fn request(&mut self, _: HostReq) -> Result<()> {
                Ok(())
            }
            async fn next_event(&mut self) {
                std::future::pending().await
            }
            async fn event(&mut self, (): ()) -> Result<()> {
                Ok(())
            }
            async fn stop(self) {}
        }

        let gate = Arc::new(SimpleGate {
            id: Identity::generate(),
            pairing: Pairing::new(None, MemStore),
        });
        let ipad_id = Identity::generate();
        let pin = gate.pairing.state().code;
        let host_key_hex = crate::secure::hex(gate.id.public());
        let (_code_tx, code_rx) = watch::channel("931258".to_string());
        let (_kick_tx, kick_rx) = watch::channel(ByeReason::Kicked);
        let flows = Arc::new(Flows::default());
        let flows_c = flows.clone();
        let local_connector = Arc::new(InProcHost::new(
            gate,
            "mac-local".into(),
            "macOS".into(),
            code_rx,
            kick_rx,
            Arc::new(|_, _| {}),
            2,
            16,
            move |_sid, _ip, _adm, senders, _lt| MiniPlatform {
                flows: flows_c.clone(),
                senders,
            },
        ));

        let svc_starts = Arc::new(AtomicUsize::new(0));
        let svc_starts_c = svc_starts.clone();
        let sock_unsent = Arc::new(AtomicUsize::new(49_152));
        let sock_unsent_c = sock_unsent.clone();

        let (to_console, mut from_service) = mpsc::unbounded_channel();
        let (to_service, from_console) = mpsc::unbounded_channel();
        let pipe = Pipe {
            rx: from_console,
            tx: to_console,
        };
        let mut setup = test_setup();
        setup.identity = ipad_id;
        setup.local_host = Some(local_connector);
        setup.transport_backlog = Some(Arc::new(move || sock_unsent_c.load(Ordering::Acquire)));
        setup.on_service = Some(Arc::new(move |s| {
            if s.is_some() {
                svc_starts_c.fetch_add(1, Ordering::SeqCst);
            }
        }));

        let served = tokio::spawn(serve(pipe, setup));

        // Empty watchDevices unsubscribe must NOT wake lazy ControllerService
        to_service
            .send(WsMessage::Text(
                r#"{"id":1,"cmd":"watchDevices","generation":1,"devices":[]}"#.into(),
            ))
            .unwrap();
        // Local connect to 931258 must route through InProcHost with 0 ControllerService starts
        to_service
            .send(WsMessage::Text(
                json!({
                    "id": 2,
                    "cmd": "connect",
                    "code": "931 258",
                    "ch": 5,
                    "pairing": pin,
                    "hostKey": host_key_hex,
                })
                .to_string(),
            ))
            .unwrap();

        let mut local_sid = None;
        let mut saw_hello = false;
        while local_sid.is_none() || !saw_hello {
            if let WsMessage::Text(t) = from_service.recv().await.unwrap() {
                let v: Value = serde_json::from_str(&t).unwrap();
                if v["type"] == "reply" && v["id"] == 2 {
                    local_sid = Some(v["ok"]["sid"].as_u64().unwrap() as u32);
                } else if v["type"] == "event" && v["ch"] == 5 && v["event"]["type"] == "hello" {
                    saw_hello = true;
                }
            }
        }
        assert!(local_sid.unwrap() > LOCAL_CONSOLE_SID_BASE);
        assert_eq!(
            svc_starts.load(Ordering::SeqCst),
            0,
            "local iPad session must NEVER instantiate ControllerService (0 UDP sockets)"
        );
        assert!(
            flows.get(0).unwrap().transport_backlog_bytes() >= 49_152,
            "Flows must observe live socket SO_NWRITE + Outbox combined backlog"
        );

        // Disconnect local session -> backlog probe cleared
        to_service
            .send(WsMessage::Text(
                json!({ "id": 3, "cmd": "disconnect", "sid": local_sid.unwrap() }).to_string(),
            ))
            .unwrap();
        tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                if let WsMessage::Text(t) = from_service.recv().await.unwrap() {
                    let v: Value = serde_json::from_str(&t).unwrap();
                    if v["type"] == "event" && v["ch"] == 5 && v["event"]["type"] == "closed" {
                        break;
                    }
                }
            }
        })
        .await
        .unwrap();
        assert_eq!(flows.get(0).unwrap().transport_backlog_bytes(), 0);
        assert_eq!(svc_starts.load(Ordering::SeqCst), 0);

        // Non-local connect returns NotLocal -> lazily starts ControllerService exactly once
        to_service
            .send(WsMessage::Text(
                r#"{"id":4,"cmd":"connect","code":"123456","ch":6}"#.into(),
            ))
            .unwrap();
        loop {
            if let WsMessage::Text(t) = from_service.recv().await.unwrap() {
                let v: Value = serde_json::from_str(&t).unwrap();
                if v["type"] == "reply" && v["id"] == 4 {
                    break;
                }
            }
        }
        assert_eq!(
            svc_starts.load(Ordering::SeqCst),
            1,
            "non-local connect must lazily instantiate ControllerService"
        );

        to_service.send(WsMessage::Close).unwrap();
        served.await.unwrap().unwrap();
    }
}
