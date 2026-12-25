//! 进程内零回环直连桥接层（`InProcHost` / `LocalHostConnector`）：
//!
//! 供本机内嵌无线扩展副屏（如 `:18443` iPad Safari HTTPS + WebSocket 服务）在被控端（`HostService`）
//! 与控制台会话（`console::serve`）同处一个进程时直接桥接：
//!
//! * **零回环网络开销**：不开任何 UDP socket、不跑 mDNS 查询、不经 `lo0` QUIC 1200B 分片/重组、
//!   不做同进程双重 TLS 1.3 + Noise/AES-GCM 加解密、不做 3× Opus 音频冗余打包拆包；
//! * **100% 统一安全准入**：与 `HostStreams::open` / `secure::respond` 执行完全一致的 [`Gate`] 准入校验
//!   （校验 `host_key` 指纹、拒绝未配对未知身份、常量时间校验配对码并计入 [`Pairing`] 失败锁定预算、
//!   新配对成功后持久化配对身份并置 `Admission::Paired`）；
//! * **100% 协议与生命周期等价**：复用 [`crate::host::session::drive`]、[`crate::host::streams::filter_control_msg`]
//!   （含 [`InputClock`] 过时输入过滤）、[`crate::controller::classify_command`] 与
//!   [`crate::controller::session::dispatch_host_msg`] 单一真源，启动即切入 `Via::Direct` 高码率直连模式，
//!   完整响应该会话的 `kick_rx`（`KickAll`）、`code_rx`（`NewCode`）、`Disconnect` 与 WebSocket 断开清理。

use std::collections::HashMap;
use std::future::Future;
use std::net::IpAddr;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use airhand_proto::MAX_STREAMS;
use airhand_proto::framing;
use airhand_proto::handshake::SessionMode;
use airhand_proto::media::{self, AudioHeader, VideoHeader};
use airhand_proto::session::{
    ByeReason, ControllerDatagram, ControllerMsg, HostMsg, InputEvent, MAX_CLIPBOARD_TEXT,
    SystemStatusReply,
};
use airhand_proto::tools::{FS_CHUNK, FsCtrlMsg, FsHostMsg};
use anyhow::Result;
use bytes::Bytes;
use ring::hkdf;
use tokio::sync::{mpsc, oneshot, watch};
use tracing::{debug, info, warn};

use crate::Problem;
use crate::clock::now_us;
use crate::controller::cursor::CursorReceiver;
use crate::controller::queue as ctrl_queue;
use crate::controller::session::{
    AckState, Arrivals, HostMsgDispatch, LocalClipSlot, UiClosedError, arrivals, dispatch_host_msg,
    ui_closed,
};
use crate::controller::{
    CLIPBOARD_POLL, Clip, Command, CommandAction, ConnectOptions, Frontend, SessionEvent,
    SessionInfo, SessionUi, classify_command,
};
use crate::files::RemoteOffer;
use crate::flow::BacklogProbe;
use crate::host::clock::InputClock;
use crate::host::queue as host_queue;
use crate::host::session::{
    CursorPosSender, Platform as HostPlatform, Senders, SessionLifetime, drive,
};
use crate::host::streams::{Admitted, ControllerReceiver, Express, Writer, filter_control_msg, request as bulk_to_request};
use crate::lanes::Via;
use crate::secure::{self, Admission, Gate, Identity};
use crate::tasks::OwnedTask;
use crate::tunnel::{ControllerTunnels, PortForwardInfo};

/// 进程内直连会话的独立 `session_id` 命名空间起点（高于 `LAN_SESSION_ID_BASE`，
/// 确保中转掉线 `clear_relay_sessions` 时与局域网免中转会话一样保持活跃不被误清）。
pub const INPROC_SESSION_ID_BASE: u64 = 2u64 << 62;

/// 控制台侧分配给进程内会话的 `sid` 起点（与 `ControllerService` 的 `1..` 完全隔离）。
pub const LOCAL_CONSOLE_SID_BASE: u32 = 0x4000_0000;

const BULK_QUEUE: usize = 64;

/// 发起一次进程内被控端直连的参数。
pub struct LocalConnectRequest {
    pub sid: u32,
    pub code: String,
    pub opts: ConnectOptions,
    pub controller_identity: Identity,
    pub controller_name: String,
    pub controller_os: String,
    pub peer_ip: IpAddr,
    pub ui: Arc<dyn SessionUi>,
    pub frontend: Frontend,
    pub transport_backlog: Option<BacklogProbe>,
    pub on_closed: Option<Arc<dyn Fn(u32) + Send + Sync>>,
}

/// 进程内连接尝试的结果。
pub enum LocalConnectOutcome {
    /// 请求的目标控制码不是当前本机被控端；调用方应回退到（惰性启动的）`ControllerService`。
    NotLocal,
    /// 已通过本机 `Gate` 准入并在进程内建立零回环会话。
    Connected(SessionInfo, Arc<LocalSessionHandle>),
}

/// 供 `console::Setup` 注入的可选本机进程内被控端连接器。
pub trait LocalHostConnector: Send + Sync + 'static {
    fn connect(
        &self,
        req: LocalConnectRequest,
    ) -> Pin<Box<dyn Future<Output = Result<LocalConnectOutcome, Problem>> + Send>>;
}

/// 一个活跃进程内会话的控制端操作句柄（与 `ControllerService` 会话能力 1:1 对齐）。
pub struct LocalSessionHandle {
    device: (u32, bool),
    tx: ctrl_queue::Sender,
    bulk: mpsc::Sender<ControllerMsg>,
    clipboard: Option<Arc<AtomicBool>>,
    arrivals: Arc<Mutex<Vec<Arrivals>>>,
    ack_states: Mutex<Vec<AckState>>,
    express: Express,
    mic_on: AtomicBool,
    view_only: Arc<AtomicBool>,
    tunnels: Arc<ControllerTunnels>,
    fs_pending: Arc<Mutex<HashMap<u32, oneshot::Sender<FsHostMsg>>>>,
    next_fs_req: AtomicU32,
    status_pending: Arc<Mutex<HashMap<u32, oneshot::Sender<SystemStatusReply>>>>,
    next_status_req: AtomicU32,
    closed: AtomicBool,
    close_tx: watch::Sender<bool>,
}

impl LocalSessionHandle {
    pub fn is_closed(&self) -> bool {
        self.closed.load(Ordering::Acquire)
    }

    pub fn matches_device(&self, code: &str, require_application: bool) -> bool {
        let (connected, application) = self.device;
        (!require_application || application) && airhand_proto::parse_code(code) == Some(connected)
    }

    pub fn command(&self, cmd: Command) -> Result<(), Problem> {
        if self.closed.load(Ordering::Acquire) {
            return Err(Problem::NoSession);
        }
        let (_sid, action) = classify_command(cmd)?;
        match action {
            CommandAction::Input(events) => {
                if events.is_empty() || self.view_only.load(Ordering::Relaxed) {
                    return Ok(());
                }
                self.tx.send(ctrl_queue::input(events))
            }
            CommandAction::Control(msg) => self.tx.send(msg),
            CommandAction::AnyLane(msg) => self.send_any_lane(msg),
            CommandAction::Keyframe { stream } => {
                let Some(after) = self
                    .arrivals
                    .lock()
                    .unwrap()
                    .get(stream as usize)
                    .map(Arrivals::last)
                else {
                    return Ok(());
                };
                self.tx.send(ControllerMsg::RequestKeyframe { after, stream })
            }
            CommandAction::Mic { enabled } => {
                self.mic_on.store(enabled, Ordering::Relaxed);
                self.tx.send(ControllerMsg::Mic { enabled })
            }
            CommandAction::Clipboard { text } => {
                if self.view_only.load(Ordering::Relaxed) {
                    return Ok(());
                }
                send_bulk_clipboard(&self.bulk, text);
                Ok(())
            }
            CommandAction::ClipboardSync { enabled } => {
                if let Some(c) = &self.clipboard {
                    c.store(enabled, Ordering::Relaxed);
                }
                Ok(())
            }
            CommandAction::ClipboardCleared => Ok(()),
            CommandAction::Ack { stream, seq } => self.ack_at(stream, seq, None),
            CommandAction::ViewOnly { enabled } => {
                self.view_only.store(enabled, Ordering::Relaxed);
                self.tx.send(ControllerMsg::SetViewOnly { view_only: enabled })
            }
            CommandAction::Disconnect => {
                self.disconnect();
                Ok(())
            }
        }
    }

    fn send_any_lane(&self, msg: ControllerMsg) -> Result<(), Problem> {
        match msg.lane() {
            airhand_proto::SessionLane::Bulk => {
                let bulk = self.bulk.clone();
                tokio::spawn(async move {
                    let _ = bulk.send(msg).await;
                });
                Ok(())
            }
            _ => self.tx.send(msg),
        }
    }

    /// 画面确认直达本机被控端内存 [`Acks`]（`Flows`），保持客户端时间戳偏移对齐且零数据报开销。
    pub fn ack_at(&self, stream: u8, seq: u32, arrived_us: Option<u64>) -> Result<(), Problem> {
        if self.closed.load(Ordering::Acquire) {
            return Err(Problem::NoSession);
        }
        let controller_arrived = self
            .arrivals
            .lock()
            .unwrap()
            .get_mut(stream as usize)
            .and_then(|a| a.take(seq));
        let Some(controller_arrived) = controller_arrived else {
            return Ok(());
        };
        let aligned = self
            .ack_states
            .lock()
            .unwrap()
            .get_mut(stream as usize)
            .and_then(|a| a.ack_at(seq, controller_arrived, arrived_us, Instant::now()));
        if let Some(dgram @ ControllerDatagram::Ack { .. }) = aligned {
            self.express.datagram(dgram);
        }
        Ok(())
    }

    /// 麦克风声音包直达本机被控端 [`MicSink`]，跳过 3× UDP 冗余打包拆包与加解密。
    pub fn mic(&self, packet: Bytes) -> Result<(), Problem> {
        if self.closed.load(Ordering::Acquire) {
            return Err(Problem::NoSession);
        }
        if !self.mic_on.load(Ordering::Relaxed) {
            return Ok(());
        }
        if packet.len() > media::MAX_AUDIO_PACKET || AudioHeader::decode(&packet).is_none() {
            debug!(
                len = packet.len(),
                "ignoring malformed microphone packet on in-process session"
            );
            return Ok(());
        }
        self.express.heard();
        self.express.mic(packet.to_vec());
        Ok(())
    }

    pub async fn tunnel_add(
        &self,
        local_port: u16,
        remote_host: Option<String>,
        remote_port: u16,
    ) -> Result<PortForwardInfo, Problem> {
        if self.closed.load(Ordering::Acquire) {
            return Err(Problem::NoSession);
        }
        self.tunnels.add(local_port, remote_host, remote_port).await
    }

    pub fn tunnel_list(&self) -> Result<Vec<PortForwardInfo>, Problem> {
        if self.closed.load(Ordering::Acquire) {
            return Err(Problem::NoSession);
        }
        Ok(self.tunnels.list())
    }

    pub fn tunnel_remove(&self, id: u32) -> Result<(), Problem> {
        if self.closed.load(Ordering::Acquire) {
            return Err(Problem::NoSession);
        }
        let _ = self.tunnels.remove(id);
        Ok(())
    }

    pub async fn fs_request(
        &self,
        build: impl FnOnce(u32) -> FsCtrlMsg,
    ) -> Result<FsHostMsg, Problem> {
        if self.closed.load(Ordering::Acquire) {
            return Err(Problem::NoSession);
        }
        let req_id = self.next_fs_req.fetch_add(1, Ordering::Relaxed);
        let msg = ControllerMsg::Fs(Some(build(req_id)));
        if let ControllerMsg::Fs(Some(FsCtrlMsg::WriteChunk { ref data, .. })) = msg
            && data.len() > FS_CHUNK * 2
        {
            return Err(Problem::failed("file chunk exceeds maximum size"));
        }
        let (tx, rx) = oneshot::channel();
        self.fs_pending.lock().unwrap().insert(req_id, tx);
        let send_ok = match msg.lane() {
            airhand_proto::SessionLane::Bulk => self.bulk.send(msg).await.is_ok(),
            _ => self.tx.send(msg).is_ok(),
        };
        if !send_ok {
            self.fs_pending.lock().unwrap().remove(&req_id);
            return Err(Problem::SessionEnded);
        }
        match tokio::time::timeout(Duration::from_secs(30), rx).await {
            Ok(Ok(reply)) => Ok(reply),
            Ok(Err(_)) => Err(Problem::SessionEnded),
            Err(_) => {
                self.fs_pending.lock().unwrap().remove(&req_id);
                Err(Problem::failed("remote file operation timed out"))
            }
        }
    }

    pub async fn query_system_status(&self, timeout: Duration) -> Result<SystemStatusReply, Problem> {
        if self.closed.load(Ordering::Acquire) {
            return Err(Problem::NoSession);
        }
        let req_id = self.next_status_req.fetch_add(1, Ordering::Relaxed);
        let (tx, rx) = oneshot::channel();
        self.status_pending.lock().unwrap().insert(req_id, tx);
        if self.tx.send(ControllerMsg::QuerySystemStatus { req_id }).is_err() {
            self.status_pending.lock().unwrap().remove(&req_id);
            return Err(Problem::SessionEnded);
        }
        match tokio::time::timeout(timeout, rx).await {
            Ok(Ok(reply)) => Ok(reply),
            Ok(Err(_)) => Err(Problem::SessionEnded),
            Err(_) => {
                self.status_pending.lock().unwrap().remove(&req_id);
                Err(Problem::failed("system status query timed out"))
            }
        }
    }

    /// 正常断开：先入队 `ReleaseAll` 释放按下的键鼠，再排空控制队列优雅触发 `Platform::stop()`。
    pub fn disconnect(&self) {
        if !self.closed.swap(true, Ordering::AcqRel) {
            let _ = self.tx.send(ctrl_queue::input(vec![InputEvent::ReleaseAll]));
            self.tx.finish();
            let _ = self.close_tx.send_replace(true);
        }
    }

    /// 控制台连接关闭时立即触发优雅收尾（确保 `Platform::stop()` 完整回收虚拟显示器、音频与托盘状态）。
    pub fn close(&self) {
        self.disconnect();
    }
}

fn send_bulk_clipboard(bulk: &mpsc::Sender<ControllerMsg>, text: String) {
    if text.is_empty() || text.len() > MAX_CLIPBOARD_TEXT {
        return;
    }
    if let Err(mpsc::error::TrySendError::Full(_)) = bulk.try_send(ControllerMsg::Clipboard { text })
    {
        warn!("in-process bulk lane busy, dropped clipboard text update");
    }
}

fn inproc_safety_code(host_pub: &[u8; 32], ctrl_pub: &[u8; 32]) -> String {
    let salt = hkdf::Salt::new(hkdf::HKDF_SHA256, host_pub);
    let prk = salt.extract(ctrl_pub);
    let mut seed = [0u8; 32];
    prk.expand(&[b"airhand inproc safety code"], hkdf::HKDF_SHA256)
        .and_then(|okm| okm.fill(&mut seed))
        .expect("32 bytes is valid HKDF-SHA256 output");
    airhand_proto::handshake::safety_code(&seed)
}

fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    a.len() == b.len() && a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

/// 绑定在被控端服务上的进程内连接器实现。
pub struct InProcHost<G, F> {
    gate: Arc<G>,
    host_name: String,
    host_os: String,
    code_rx: watch::Receiver<String>,
    kick_rx: watch::Receiver<ByeReason>,
    on_ended: Arc<dyn Fn(u64, bool) + Send + Sync>,
    video_queue: usize,
    audio_queue: usize,
    next_session_id: AtomicU64,
    build_platform: Arc<F>,
}

impl<G, F> InProcHost<G, F> {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        gate: Arc<G>,
        host_name: String,
        host_os: String,
        code_rx: watch::Receiver<String>,
        kick_rx: watch::Receiver<ByeReason>,
        on_ended: Arc<dyn Fn(u64, bool) + Send + Sync>,
        video_queue: usize,
        audio_queue: usize,
        build_platform: F,
    ) -> Self {
        Self {
            gate,
            host_name,
            host_os,
            code_rx,
            kick_rx,
            on_ended,
            video_queue: video_queue.max(1),
            audio_queue: audio_queue.max(1),
            next_session_id: AtomicU64::new(INPROC_SESSION_ID_BASE + 1),
            build_platform: Arc::new(build_platform),
        }
    }
}

impl<G, F, P> LocalHostConnector for InProcHost<G, F>
where
    G: Gate,
    P: HostPlatform + 'static,
    F: Fn(u64, IpAddr, Admitted, Senders, SessionLifetime) -> P + Send + Sync + 'static,
{
    fn connect(
        &self,
        req: LocalConnectRequest,
    ) -> Pin<Box<dyn Future<Output = Result<LocalConnectOutcome, Problem>> + Send>> {
        let gate = self.gate.clone();
        let host_name = self.host_name.clone();
        let host_os = self.host_os.clone();
        let mut code_rx = self.code_rx.clone();
        let mut kick_rx = self.kick_rx.clone();
        let on_ended = self.on_ended.clone();
        let video_queue = self.video_queue;
        let audio_queue = self.audio_queue;
        let build_platform = self.build_platform.clone();
        let session_id_candidate = self.next_session_id.fetch_add(1, Ordering::Relaxed);

        Box::pin(async move {
            let target_code = airhand_proto::parse_code(&req.code).ok_or(Problem::InvalidCode)?;
            let Some(own_code) = airhand_proto::parse_code(&code_rx.borrow()) else {
                return Ok(LocalConnectOutcome::NotLocal);
            };
            if target_code != own_code {
                return Ok(LocalConnectOutcome::NotLocal);
            }

            // 目标控制码命中本机：严格执行与 `HostStreams::open` / `secure::respond` 一致的身份与配对准入
            let pairing = match req.opts.pairing.as_deref().map(str::trim) {
                None | Some("") => None,
                Some(p) => Some(airhand_proto::parse_pairing(p).ok_or(Problem::PairingFailed)?),
            };
            let supplied_host_key = match req.opts.host_key.as_deref() {
                None | Some("") => None,
                Some(k) => {
                    Some(secure::unhex32(k).ok_or_else(|| Problem::failed("invalid saved host key"))?)
                }
            };
            let host_identity = gate.identity();
            let host_pub = *host_identity.public();
            if let Some(hk) = supplied_host_key
                && hk != host_pub
            {
                return Err(Problem::HostKeyChanged);
            }

            let ctrl_pub = *req.controller_identity.public();
            let ctrl_name: String = req.controller_name.chars().take(64).collect();
            let ctrl_os: String = req.controller_os.chars().take(64).collect();

            let admission = if let Some(pin) = pairing.as_deref() {
                let Some(attempt) = gate.begin_pairing() else {
                    return Err(Problem::PairingUnavailable);
                };
                if !constant_time_eq(pin.as_bytes(), attempt.code().as_bytes()) {
                    drop(attempt);
                    return Err(Problem::PairingFailed);
                }
                if !attempt.complete(ctrl_pub, &ctrl_name) {
                    return Err(Problem::PairingUnavailable);
                }
                info!(
                    name = %ctrl_name,
                    key = %secure::hex(&ctrl_pub),
                    "in-process controller paired with local host"
                );
                Admission::Paired
            } else if gate.is_known(&ctrl_pub) {
                Admission::Known
            } else {
                return Err(Problem::PairingRequired);
            };

            if req.opts.application && !gate.application() {
                return Err(Problem::ApplicationUnavailable);
            }

            let session_id = session_id_candidate;
            let sid = req.sid;
            let safety = inproc_safety_code(&host_pub, &ctrl_pub);
            let mode = if req.opts.application {
                SessionMode::Application
            } else {
                SessionMode::Desktop
            };
            let cursor_pos = !req.opts.application;
            let admitted = Admitted {
                key: ctrl_pub,
                name: ctrl_name,
                os: ctrl_os,
                safety: safety.clone(),
                admission,
                settings: req.opts.settings.sanitized(),
                audio: req.opts.audio,
                view: req
                    .opts
                    .view
                    .into_iter()
                    .take(MAX_STREAMS as usize)
                    .collect(),
                mode,
                cursor_pos,
            };

            // 忽略连接建立前的历史 KickAll / 控制码变更状态
            kick_rx.mark_unchanged();
            code_rx.mark_unchanged();
            let (local_kick_tx, mut local_kick_rx) = watch::channel(ByeReason::Kicked);
            let kick_bridge = OwnedTask(tokio::spawn(async move {
                loop {
                    tokio::select! {
                        res = kick_rx.changed() => {
                            if res.is_err() {
                                break;
                            }
                            let reason = *kick_rx.borrow_and_update();
                            local_kick_tx.send_replace(reason);
                            break;
                        }
                        res = code_rx.changed() => {
                            if res.is_err() {
                                break;
                            }
                            let current = code_rx.borrow_and_update().clone();
                            if airhand_proto::parse_code(&current) != Some(own_code) {
                                local_kick_tx.send_replace(ByeReason::CodeChanged);
                                break;
                            }
                        }
                    }
                }
            }));

            let (host_out, mut host_ctl_rx, mut host_bulk_rx) = host_queue::channel();
            let mut video_txs = Vec::with_capacity(MAX_STREAMS as usize);
            let mut video_rxs = Vec::with_capacity(MAX_STREAMS as usize);
            for _ in 0..MAX_STREAMS {
                let (tx, rx) = mpsc::channel::<Bytes>(video_queue);
                video_txs.push(tx);
                video_rxs.push(rx);
            }
            let (audio_tx, mut audio_rx) = mpsc::channel::<Bytes>(audio_queue);
            let (cpos_tx, mut cpos_rx) = watch::channel::<Option<media::CursorPos>>(None);
            let cursor_pos_sender = cursor_pos.then(|| {
                CursorPosSender::new_direct(move |display, x, y, inside| {
                    cpos_tx.send_replace(Some(media::CursorPos {
                        display,
                        x,
                        y,
                        inside,
                    }));
                })
            });

            let (ctrl_tx, mut ctrl_rx) = ctrl_queue::channel();
            let (ctrl_bulk_tx, mut ctrl_bulk_rx) = mpsc::channel::<ControllerMsg>(BULK_QUEUE);
            let (host_ctrl_req_tx, host_ctrl_req_rx) = mpsc::channel(256);
            let (host_bulk_req_tx, host_bulk_req_rx) = mpsc::channel(8);
            let (confirm_tx, confirm_rx) = oneshot::channel();
            let _ = confirm_tx.send(());
            let express = Express::new(|_| {});
            let mut incoming = ControllerReceiver::new(
                host_ctrl_req_rx,
                host_bulk_req_rx,
                confirm_rx,
                express.clone(),
                true,
            );

            let (close_tx, mut close_rx) = watch::channel(false);
            let app_window_active = Arc::new(AtomicBool::new(!req.opts.application));
            let local_clip: Option<LocalClipSlot> = match req.frontend {
                Frontend::Desktop { clipboard, sync } => Some((
                    Arc::new(Mutex::new(clipboard)),
                    Arc::new(AtomicBool::new(sync)),
                )),
                Frontend::Browser => None,
            };
            let clipboard_toggle = local_clip.as_ref().map(|(_, enabled)| enabled.clone());
            let view_only_flag = Arc::new(AtomicBool::new(false));

            // 控制端 → 被控端泵：解码合并后的控制队列、执行 InputClock 过时过滤、刷新手柄与桌面剪贴板
            let express_for_ctrl = express.clone();
            let pads_tx = ctrl_tx.clone();
            let clip_for_pump = local_clip.clone();
            let clip_bulk_tx = ctrl_bulk_tx.clone();
            let app_win_for_clip = app_window_active.clone();
            let vo_for_clip = view_only_flag.clone();
            let ctrl_pump = tokio::spawn(async move {
                let clock = Mutex::new(InputClock::default());
                let mut released = false;
                let mut pad_tick = tokio::time::interval(ctrl_queue::PAD_REFRESH);
                pad_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
                let mut clip_tick = tokio::time::interval(CLIPBOARD_POLL);
                clip_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
                let mut closing = false;

                loop {
                    tokio::select! {
                        biased;
                        frame = ctrl_rx.recv() => {
                            let Some(frame) = frame else {
                                break;
                            };
                            express_for_ctrl.heard();
                            let Ok(msg) = framing::decode_known::<ControllerMsg>(&frame[framing::PREFIX..]) else {
                                continue;
                            };
                            if let Some(r) = filter_control_msg(msg, &clock, &mut released, session_id, Instant::now())
                                && host_ctrl_req_tx.send(r).await.is_err()
                            {
                                break;
                            }
                        }
                        bulk_msg = ctrl_bulk_rx.recv(), if !closing => {
                            let Some(msg) = bulk_msg else {
                                continue;
                            };
                            express_for_ctrl.heard();
                            if let Some(r) = bulk_to_request(msg)
                                && host_bulk_req_tx.send(r).await.is_err()
                            {
                                break;
                            }
                        }
                        res = close_rx.changed(), if !closing => {
                            if res.is_err() || *close_rx.borrow_and_update() {
                                closing = true;
                            }
                            // `ctrl_tx.finish()` 已由 disconnect/close 置位，继续循环直至 `ctrl_rx` 排空返回 `None`
                        }
                        _ = pad_tick.tick(), if !closing => {
                            let _ = pads_tx.refresh_pads();
                        }
                        _ = clip_tick.tick(), if !closing && clip_for_pump.is_some() => {
                            if !app_win_for_clip.load(Ordering::Relaxed) {
                                continue;
                            }
                            if let Some((clip, enabled)) = &clip_for_pump
                                && let Some(got) = clip.lock().unwrap().poll()
                                && enabled.load(Ordering::Relaxed)
                                && !vo_for_clip.load(Ordering::Relaxed)
                                && let Clip::Text(text) = got
                            {
                                send_bulk_clipboard(&clip_bulk_tx, text);
                            }
                        }
                    }
                }
            });

            let lifetime = SessionLifetime::new(local_kick_rx.clone(), ctrl_pump.abort_handle());
            let ctrl_pump_task = OwnedTask(ctrl_pump);
            let mut platform = build_platform(
                session_id,
                req.peer_ip,
                admitted.clone(),
                Senders {
                    out: host_out.clone(),
                    video: video_txs,
                    audio: audio_tx,
                    files: None,
                    cursor_pos: cursor_pos_sender,
                },
                lifetime,
            );

            // 会话建好立即切入 `Via::Direct` 高码率直连窗口，并挂载会话级传输积压探针
            let acks = platform.acks();
            acks.path_changed_via(Via::Direct, false);
            acks.set_transport_backlog(req.transport_backlog);

            let arrivals = Arc::new(Mutex::new(arrivals()));
            let fs_pending: Arc<Mutex<HashMap<u32, oneshot::Sender<FsHostMsg>>>> = Arc::default();
            let status_pending: Arc<Mutex<HashMap<u32, oneshot::Sender<SystemStatusReply>>>> =
                Arc::default();
            let remote_files: Arc<Mutex<Option<RemoteOffer>>> = Arc::default();

            let tun_ctrl = ctrl_tx.clone();
            let tun_bulk = ctrl_bulk_tx.clone();
            let tunnels = ControllerTunnels::new(
                tokio::runtime::Handle::current(),
                Arc::new(move |m| {
                    let ctrl = tun_ctrl.clone();
                    let bulk = tun_bulk.clone();
                    Box::pin(async move {
                        let msg = ControllerMsg::Tunnel(Some(m));
                        match msg.lane() {
                            airhand_proto::SessionLane::Bulk => bulk.send(msg).await.is_ok(),
                            _ => ctrl.send(msg).is_ok(),
                        }
                    })
                }),
            );

            // 被控端 → SessionUi 零拷贝转发任务
            let ui_for_fwd = req.ui.clone();
            let arrivals_for_fwd = arrivals.clone();
            let tunnels_for_fwd = tunnels.clone();
            let fs_for_fwd = fs_pending.clone();
            let status_for_fwd = status_pending.clone();
            let clip_for_fwd = local_clip.clone();
            let app_win_for_fwd = app_window_active.clone();
            let application = req.opts.application;
            let express_for_fwd = express.clone();

            let (video_agg_tx, mut video_agg_rx) =
                mpsc::channel::<(u8, Bytes)>(MAX_STREAMS as usize * video_queue.max(2));
            let mut video_drainers = Vec::with_capacity(video_rxs.len());
            for (stream_idx, mut vrx) in video_rxs.into_iter().enumerate() {
                let agg = video_agg_tx.clone();
                video_drainers.push(OwnedTask(tokio::spawn(async move {
                    while let Some(pkt) = vrx.recv().await {
                        if agg.send((stream_idx as u8, pkt)).await.is_err() {
                            break;
                        }
                    }
                })));
            }
            drop(video_agg_tx);

            let ui_forwarder = tokio::spawn(async move {
                let _video_drainers = video_drainers;
                let mut cursor = CursorReceiver::default();
                let mut frames_this_sec = [0u32; MAX_STREAMS as usize];
                let mut bytes_this_sec = 0usize;
                let mut total_frames = 0u64;
                let mut w0 = 0u16;
                let mut h0 = 0u16;
                let mut stats_tick = tokio::time::interval(Duration::from_secs(1));
                stats_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
                let mut last_stats = Instant::now();
                let mut bulk_open = true;
                let mut video_open = true;
                let mut audio_open = true;
                let mut cpos_open = cpos_rx.borrow().is_some() || cursor_pos;

                loop {
                    tokio::select! {
                        biased;
                        ctl = host_ctl_rx.recv() => {
                            let Some(b) = ctl else {
                                // 控制通道正常关闭：排空剩余大块消息后正常退出
                                while let Some(b) = host_bulk_rx.try_recv() {
                                    if let Ok(msg) = framing::decode_known::<HostMsg>(&b[framing::PREFIX..]) {
                                        dispatch_host_msg(
                                            sid,
                                            msg,
                                            &mut HostMsgDispatch {
                                                application,
                                                app_window_active: &app_win_for_fwd,
                                                out: &*ui_for_fwd,
                                                cursor: &mut cursor,
                                                clip_in: clip_for_fwd.as_ref(),
                                                files_in: None,
                                                remote: &remote_files,
                                                offers: None,
                                                tunnels: &tunnels_for_fwd,
                                                fs_pending: &fs_for_fwd,
                                                status_pending: &status_for_fwd,
                                            },
                                        )?;
                                    }
                                }
                                return Ok(());
                            };
                            let msg: HostMsg = framing::decode_known(&b[framing::PREFIX..])?;
                            dispatch_host_msg(
                                sid,
                                msg,
                                &mut HostMsgDispatch {
                                    application,
                                    app_window_active: &app_win_for_fwd,
                                    out: &*ui_for_fwd,
                                    cursor: &mut cursor,
                                    clip_in: clip_for_fwd.as_ref(),
                                    files_in: None,
                                    remote: &remote_files,
                                    offers: None,
                                    tunnels: &tunnels_for_fwd,
                                    fs_pending: &fs_for_fwd,
                                    status_pending: &status_for_fwd,
                                },
                            )?;
                        }
                        v = video_agg_rx.recv(), if video_open => {
                            let Some((stream, framed)) = v else {
                                video_open = false;
                                continue;
                            };
                            let Some(raw_pkt) = framed.get(4..) else {
                                continue;
                            };
                            let h = VideoHeader::decode_any(raw_pkt)
                                .ok_or_else(|| anyhow::anyhow!("bad in-process video header"))?;
                            anyhow::ensure!(
                                h.stream == stream,
                                "video packet stream {} arrived on stream {stream}",
                                h.stream
                            );
                            frames_this_sec[stream as usize] += 1;
                            total_frames += 1;
                            bytes_this_sec += raw_pkt.len();
                            if stream == 0 {
                                w0 = h.width;
                                h0 = h.height;
                            }
                            arrivals_for_fwd.lock().unwrap()[stream as usize].record(h.seq, now_us());
                            ui_for_fwd.framed_packet(framed).map_err(|_| ui_closed())?;
                        }
                        a = audio_rx.recv(), if audio_open => {
                            let Some(framed) = a else {
                                audio_open = false;
                                continue;
                            };
                            if let Some(raw_pkt) = framed.get(4..) {
                                bytes_this_sec += raw_pkt.len();
                                ui_for_fwd.framed_packet(framed).map_err(|_| ui_closed())?;
                            }
                        }
                        res = cpos_rx.changed(), if cpos_open => {
                            if res.is_err() {
                                cpos_open = false;
                                continue;
                            }
                            let pos = *cpos_rx.borrow_and_update();
                            if let Some(pos) = pos {
                                ui_for_fwd
                                    .packet(media::cursor_pos_packet(cursor.visibility(), pos))
                                    .map_err(|_| ui_closed())?;
                            }
                        }
                        b = host_bulk_rx.recv(), if bulk_open => {
                            let Some(b) = b else {
                                bulk_open = false;
                                continue;
                            };
                            let msg: HostMsg = framing::decode_known(&b[framing::PREFIX..])?;
                            dispatch_host_msg(
                                sid,
                                msg,
                                &mut HostMsgDispatch {
                                    application,
                                    app_window_active: &app_win_for_fwd,
                                    out: &*ui_for_fwd,
                                    cursor: &mut cursor,
                                    clip_in: clip_for_fwd.as_ref(),
                                    files_in: None,
                                    remote: &remote_files,
                                    offers: None,
                                    tunnels: &tunnels_for_fwd,
                                    fs_pending: &fs_for_fwd,
                                    status_pending: &status_for_fwd,
                                },
                            )?;
                        }
                        _ = stats_tick.tick() => {
                            let now = Instant::now();
                            let dt = now.saturating_duration_since(last_stats).as_secs_f32().max(0.001);
                            last_stats = now;
                            let ev = SessionEvent::Stats {
                                fps: frames_this_sec.iter().copied().max().unwrap_or(0) as f32 / dt,
                                kbps: bytes_this_sec as f32 * 8.0 / 1000.0 / dt,
                                rtt_ms: Some(0.0),
                                width: w0,
                                height: h0,
                                frames: total_frames,
                                direct: true,
                            };
                            frames_this_sec = [0; MAX_STREAMS as usize];
                            bytes_this_sec = 0;
                            express_for_fwd.heard();
                            ui_for_fwd.event(ev).map_err(|_| ui_closed())?;
                        }
                    }
                }
            });

            let handle = Arc::new(LocalSessionHandle {
                device: (own_code, req.opts.application),
                tx: ctrl_tx,
                bulk: ctrl_bulk_tx,
                clipboard: clipboard_toggle,
                arrivals,
                ack_states: Mutex::new((0..MAX_STREAMS).map(AckState::new).collect()),
                express,
                mic_on: AtomicBool::new(false),
                view_only: view_only_flag,
                tunnels: tunnels.clone(),
                fs_pending: fs_pending.clone(),
                next_fs_req: AtomicU32::new(1),
                status_pending: status_pending.clone(),
                next_status_req: AtomicU32::new(0x8000_0000),
                closed: AtomicBool::new(false),
                close_tx,
            });

            let handle_for_task = handle.clone();
            let ui_for_close = req.ui;
            let on_closed = req.on_closed;
            tokio::spawn(async move {
                struct SessionCleanup {
                    session_id: u64,
                    sid: u32,
                    clean: bool,
                    acks: Arc<dyn crate::host::Acks>,
                    on_ended: Arc<dyn Fn(u64, bool) + Send + Sync>,
                    on_closed: Option<Arc<dyn Fn(u32) + Send + Sync>>,
                    handle: Arc<LocalSessionHandle>,
                    tunnels: Arc<ControllerTunnels>,
                    fs_pending: Arc<Mutex<HashMap<u32, oneshot::Sender<FsHostMsg>>>>,
                    status_pending: Arc<Mutex<HashMap<u32, oneshot::Sender<SystemStatusReply>>>>,
                }
                impl Drop for SessionCleanup {
                    fn drop(&mut self) {
                        self.handle.closed.store(true, Ordering::Release);
                        self.acks.set_transport_backlog(None);
                        self.tunnels.close();
                        self.fs_pending.lock().unwrap().clear();
                        self.status_pending.lock().unwrap().clear();
                        (self.on_ended)(self.session_id, self.clean);
                        if let Some(cb) = &self.on_closed {
                            cb(self.sid);
                        }
                    }
                }

                let _kick_bridge = kick_bridge;
                let _ctrl_pump = ctrl_pump_task;
                let mut cleanup = SessionCleanup {
                    session_id,
                    sid,
                    clean: false,
                    acks,
                    on_ended,
                    on_closed,
                    handle: handle_for_task,
                    tunnels,
                    fs_pending,
                    status_pending,
                };

                let mut writer = Writer(OwnedTask(ui_forwarder));
                let drive_res = drive(
                    session_id,
                    &admitted,
                    &mut platform,
                    &host_out,
                    &mut incoming,
                    &mut local_kick_rx,
                    &mut writer,
                    &|| {},
                )
                .await;

                platform.stop().await;
                drop(host_out);

                let fwd_res = if !writer.0.is_finished() {
                    match tokio::time::timeout(Duration::from_secs(1), &mut writer.0.0).await {
                        Ok(Ok(r)) => r,
                        Ok(Err(join_err)) => Err(anyhow::anyhow!("in-process forwarder aborted: {join_err}")),
                        Err(_) => Ok(()),
                    }
                } else {
                    match (&mut writer.0.0).await {
                        Ok(r) => r,
                        Err(_) => Ok(()),
                    }
                };

                cleanup.clean = drive_res.is_ok();
                let combined = match fwd_res {
                    Err(e) => Err(e),
                    Ok(()) => drive_res,
                };
                let reason = match combined {
                    Ok(()) => Problem::SessionEnded,
                    Err(e) => {
                        if e.downcast_ref::<UiClosedError>().is_some()
                            || e.chain()
                                .any(|c| c.downcast_ref::<UiClosedError>().is_some())
                        {
                            Problem::failed("the console was closed")
                        } else {
                            Problem::from_error(e, Problem::failed)
                        }
                    }
                };
                let retry = !reason.is_final();
                info!(session_id, sid, retry, "in-process session ended: {reason}");
                let _ = ui_for_close.event(SessionEvent::Closed { reason, retry });
            });

            info!(
                session_id,
                sid,
                code = own_code,
                %safety,
                "in-process zero-loopback session established"
            );
            Ok(LocalConnectOutcome::Connected(
                SessionInfo {
                    sid,
                    code: airhand_proto::format_code(own_code),
                    host_name,
                    host_os,
                    resume: req.opts.resume,
                    host_key: secure::hex(&host_pub),
                    safety,
                },
                handle,
            ))
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::controller::UiClosed;
    use crate::host::{Acks, Flows, MicSink, Pairing, PairingStore, Request, Start};
    use airhand_proto::session::{
        Codec, DisplayInfo, HostHello, MouseButton, Platform as ProtoPlatform, QualitySettings,
        StreamView,
    };
    use airhand_proto::tools::{VirtualDisplayReply, VirtualDisplayState};
    use std::net::Ipv4Addr;

    #[derive(Default)]
    struct MemPairingStore;
    impl PairingStore for MemPairingStore {
        fn changed(&self, _: &crate::host::PairingState) {}
    }

    struct TestGate {
        identity: Identity,
        pairing: Pairing,
    }

    impl TestGate {
        fn new() -> Arc<Self> {
            Arc::new(Self {
                identity: Identity::generate(),
                pairing: Pairing::new(None, MemPairingStore),
            })
        }

        fn pin(&self) -> String {
            self.pairing.state().code
        }
    }

    impl Gate for TestGate {
        fn identity(&self) -> Identity {
            self.identity.clone()
        }
        fn begin_pairing(&self) -> Option<Box<dyn crate::secure::PairingAttempt + '_>> {
            self.pairing.begin()
        }
        fn is_known(&self, key: &[u8; 32]) -> bool {
            self.pairing.is_known(key)
        }
    }

    #[derive(Default)]
    struct CapturingUi {
        packets: Mutex<Vec<Vec<u8>>>,
        events: Mutex<Vec<SessionEvent>>,
        notify: tokio::sync::Notify,
    }

    impl SessionUi for CapturingUi {
        fn packet(&self, packet: Vec<u8>) -> Result<(), UiClosed> {
            self.packets.lock().unwrap().push(packet);
            self.notify.notify_waiters();
            Ok(())
        }
        fn event(&self, event: SessionEvent) -> Result<(), UiClosed> {
            self.events.lock().unwrap().push(event);
            self.notify.notify_waiters();
            Ok(())
        }
    }

    #[derive(Default)]
    struct HostProbe {
        confirmed: AtomicBool,
        stopped: AtomicBool,
        ended_sessions: Mutex<Vec<(u64, bool)>>,
        requests: Mutex<Vec<Request>>,
        mic_packets: Mutex<Vec<Vec<u8>>>,
        notify: tokio::sync::Notify,
    }

    impl MicSink for HostProbe {
        fn packet(&self, packet: Vec<u8>) {
            self.mic_packets.lock().unwrap().push(packet);
            self.notify.notify_waiters();
        }
    }

    struct FakeHostPlatform {
        probe: Arc<HostProbe>,
        flows: Arc<Flows>,
        senders: Senders,
    }

    impl HostPlatform for FakeHostPlatform {
        type Event = ();

        fn confirmed(&mut self) {
            self.probe.confirmed.store(true, Ordering::Release);
            self.probe.notify.notify_waiters();
        }

        fn acks(&self) -> Arc<dyn Acks> {
            self.flows.clone()
        }

        fn mic(&self) -> Option<Arc<dyn MicSink>> {
            Some(self.probe.clone())
        }

        async fn start(&mut self, start: Start) -> Result<()> {
            self.flows
                .get(0)
                .unwrap()
                .set_target(start.settings.bitrate_kbps, start.settings.adaptive);
            let displays = vec![
                DisplayInfo {
                    index: 0,
                    name: "Primary".into(),
                    x: 0,
                    y: 0,
                    width: 2160,
                    height: 1620,
                    primary: true,
                },
                DisplayInfo {
                    index: 1,
                    name: "Airhand Virtual".into(),
                    x: 2160,
                    y: 0,
                    width: 2160,
                    height: 1620,
                    primary: false,
                },
            ];
            self.senders.out.send(&HostMsg::Hello(HostHello {
                hostname: "mac-test".into(),
                os: "macOS".into(),
                version: "0.5.22".into(),
                displays: displays.clone(),
                current_display: 0,
                codecs: vec![Codec::H265, Codec::H264],
                platform: ProtoPlatform::Mac,
                touch: false,
                actions: Vec::new(),
                shown: vec![0],
                streams: MAX_STREAMS,
                mac: None,
                chroma_444: true,
                stylus: true,
                cursor_pos: true,
            }))?;

            // Emit one Retina video frame, one audio frame, and one CursorPos sample directly
            let seq = self.flows.get(0).unwrap().sent(1200);
            let vh = VideoHeader {
                seq,
                stream: 0,
                key: true,
                codec: start.settings.codec,
                width: 2160,
                height: 1620,
                capture_us: 10_000,
                reference: None,
            };
            let vframe = Bytes::from(media::frame(&vh.encode(), &[&[0x42; 512]]));
            let _ = self.senders.video[0].try_send(vframe);

            let ah = AudioHeader {
                seq: 1,
                start: true,
                capture_us: 10_000,
            };
            let aframe = Bytes::from(media::frame(&ah.encode(), &[&[0x99; 64]]));
            let _ = self.senders.audio.try_send(aframe);

            if let Some(cp) = &self.senders.cursor_pos {
                cp.send(1, 32768, 16384, true);
            }
            Ok(())
        }

        async fn request(&mut self, req: Request) -> Result<()> {
            match &req {
                Request::VirtualDisplay(vreq) => {
                    self.senders.out.send(&HostMsg::VirtualDisplay(VirtualDisplayReply {
                        state: if vreq.enabled {
                            VirtualDisplayState::Active
                        } else {
                            VirtualDisplayState::Off
                        },
                        display_index: vreq.enabled.then_some(1),
                        width: vreq.width,
                        height: vreq.height,
                        hi_dpi: vreq.hi_dpi,
                        detail: None,
                        refresh_hz: vreq
                            .enabled
                            .then_some(if vreq.refresh_hz == 0 { 60 } else { vreq.refresh_hz }),
                    }))?;
                }
                Request::View(v) => {
                    let current = v.first().map_or(0, |s| s.display);
                    let shown = v.iter().map(|s| s.display).collect();
                    self.senders.out.send(&HostMsg::Displays {
                        displays: Vec::new(),
                        current,
                        shown,
                    })?;
                }
                Request::Clipboard(t) if t == "after-vo" => {
                    self.senders.out.send(&HostMsg::Files(Some(
                        airhand_proto::files::FileMsg::Offer {
                            clip: 1,
                            items: vec![airhand_proto::files::FileEntry {
                                path: vec!["shot.png".into()],
                                kind: airhand_proto::files::FileKind::File,
                                size: 1024,
                                mtime: None,
                                target: None,
                            }],
                            stage_for_paste: false,
                        },
                    )))?;
                }
                _ => {}
            }
            self.probe.requests.lock().unwrap().push(req);
            self.probe.notify.notify_waiters();
            Ok(())
        }

        async fn next_event(&mut self) {
            std::future::pending().await
        }

        async fn event(&mut self, (): ()) -> Result<()> {
            Ok(())
        }

        async fn stop(self) {
            self.probe.stopped.store(true, Ordering::Release);
            self.probe.notify.notify_waiters();
        }
    }

    #[tokio::test]
    async fn inproc_enforces_gate_admission_and_runs_full_direct_session_lifecycle() {
        let gate = TestGate::new();
        let host_pub_hex = secure::hex(gate.identity().public());
        let (code_tx, code_rx) = watch::channel("931258".to_string());
        let (kick_tx, kick_rx) = watch::channel(ByeReason::Kicked);
        let probe = Arc::new(HostProbe::default());
        let flows = Arc::new(Flows::default());

        let probe_for_end = probe.clone();
        let probe_for_build = probe.clone();
        let flows_for_build = flows.clone();
        let host = InProcHost::new(
            gate.clone(),
            "mac-test".into(),
            "macOS".into(),
            code_rx,
            kick_rx,
            Arc::new(move |sid, clean| {
                probe_for_end
                    .ended_sessions
                    .lock()
                    .unwrap()
                    .push((sid, clean));
                probe_for_end.notify.notify_waiters();
            }),
            2,
            16,
            move |_sid, _ip, _admitted, senders, _lifetime| FakeHostPlatform {
                probe: probe_for_build.clone(),
                flows: flows_for_build.clone(),
                senders,
            },
        );

        let ipad_id = Identity::generate();
        let mk_req = |code: &str, opts: ConnectOptions, ui: Arc<CapturingUi>| LocalConnectRequest {
            sid: LOCAL_CONSOLE_SID_BASE + 1,
            code: code.into(),
            opts,
            controller_identity: ipad_id.clone(),
            controller_name: "iPad Safari".into(),
            controller_os: "iPadOS".into(),
            peer_ip: IpAddr::V4(Ipv4Addr::new(192, 168, 1, 27)),
            ui,
            frontend: Frontend::Browser,
            transport_backlog: None,
            on_closed: None,
        };

        // 1. Non-local code returns NotLocal so console::serve falls back to ControllerService
        let ui0 = Arc::new(CapturingUi::default());
        assert!(matches!(
            host.connect(mk_req("111222", ConnectOptions::default(), ui0)).await,
            Ok(LocalConnectOutcome::NotLocal)
        ));

        // 2. Mismatched host_key is rejected with HostKeyChanged
        let ui_bad_hk = Arc::new(CapturingUi::default());
        let bad_hk_opts = ConnectOptions {
            host_key: Some("ff".repeat(32)),
            ..ConnectOptions::default()
        };
        assert_eq!(
            host.connect(mk_req("931 258", bad_hk_opts, ui_bad_hk)).await.err(),
            Some(Problem::HostKeyChanged)
        );

        // 3. Unknown identity without pairing PIN is rejected with PairingRequired
        let ui_unpaired = Arc::new(CapturingUi::default());
        assert_eq!(
            host.connect(mk_req("931258", ConnectOptions::default(), ui_unpaired))
                .await
                .err(),
            Some(Problem::PairingRequired)
        );

        // 4. Wrong pairing PIN is rejected with PairingFailed
        let ui_bad_pin = Arc::new(CapturingUi::default());
        let wrong_pin = if gate.pin() == "000000" { "111111" } else { "000000" };
        assert_eq!(
            host.connect(mk_req(
                "931258",
                ConnectOptions {
                    pairing: Some(wrong_pin.into()),
                    host_key: Some(host_pub_hex.clone()),
                    ..ConnectOptions::default()
                },
                ui_bad_pin,
            ))
            .await
            .err(),
            Some(Problem::PairingFailed)
        );
        assert!(!gate.is_known(ipad_id.public()));

        // 5. Valid pairing PIN succeeds, persists paired identity in Gate, and runs full session!
        let ui = Arc::new(CapturingUi::default());
        let valid_opts = ConnectOptions {
            pairing: Some(gate.pin()),
            host_key: Some(host_pub_hex.clone()),
            audio: true,
            settings: QualitySettings {
                fps: 60,
                bitrate_kbps: 45_000,
                max_short: 0,
                adaptive: true,
                codec: Codec::H265,
                draw_cursor: false,
                chroma_444: false,
                video_paused: false,
            },
            ..ConnectOptions::default()
        };
        let LocalConnectOutcome::Connected(info, handle) =
            host.connect(mk_req("931 258", valid_opts, ui.clone())).await.unwrap()
        else {
            panic!("expected local connection");
        };
        assert_eq!(info.host_key, host_pub_hex);
        assert!(gate.is_known(ipad_id.public()), "Gate must remember newly paired controller");

        // Wait for Hello, Video, Audio, and CursorPos packets to arrive at SessionUi
        tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                let has_hello = ui
                    .events
                    .lock()
                    .unwrap()
                    .iter()
                    .any(|e| matches!(e, SessionEvent::Hello { .. }));
                let pkts = ui.packets.lock().unwrap().len();
                if has_hello && pkts >= 3 && probe.confirmed.load(Ordering::Acquire) {
                    break;
                }
                ui.notify.notified().await;
            }
        })
        .await
        .expect("timed out waiting for Hello + Video + Audio + CursorPos");

        // Flow runs in direct high-bitrate mode (45 Mbps > 35 Mbps relay cap!)
        assert_eq!(flows.get(0).unwrap().bitrate_kbps(), 45_000);

        {
            let pkts = ui.packets.lock().unwrap();
            assert!(pkts.iter().any(|p| VideoHeader::decode(p).is_some_and(|h| h.width == 2160 && h.height == 1620)));
            assert!(pkts.iter().any(|p| AudioHeader::decode(p).is_some_and(|h| h.seq == 1)));
            assert!(pkts.iter().any(|p| media::cursor_pos(p).is_some_and(|c| c.display == 1 && c.inside)));
        }

        // Verify VirtualDisplay, View, Input, Mic, Audio, and Ack roundtrips
        assert_eq!(flows.get(0).unwrap().inflight_for_test(), 1);
        handle.ack_at(0, 1, Some(25_000)).unwrap();
        assert_eq!(flows.get(0).unwrap().inflight_for_test(), 0);

        handle
            .command(Command::VirtualDisplay {
                sid: info.sid,
                enabled: true,
                width: 2160,
                height: 1620,
                hi_dpi: true,
                refresh_hz: 60,
                keep_warm: Some(true),
                placement: None,
            })
            .unwrap();
        handle
            .command(Command::View {
                sid: info.sid,
                streams: vec![StreamView {
                    display: 1,
                    max_short: 0,
                }],
            })
            .unwrap();
        handle
            .command(Command::Input {
                sid: info.sid,
                events: vec![InputEvent::MouseButton {
                    button: MouseButton::Left,
                    down: true,
                }],
            })
            .unwrap();
        handle
            .command(Command::Mic {
                sid: info.sid,
                enabled: true,
            })
            .unwrap();
        let mic_hdr = AudioHeader {
            seq: 7,
            start: true,
            capture_us: 55_000,
        };
        let mic_pkt = Bytes::from(media::frame(&mic_hdr.encode(), &[&[0x11; 32]])[4..].to_vec());
        handle.mic(mic_pkt).unwrap();

        tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                let got_vd = ui
                    .events
                    .lock()
                    .unwrap()
                    .iter()
                    .any(|e| matches!(e, SessionEvent::VirtualDisplay { state: VirtualDisplayState::Active, display_index: Some(1), .. }));
                let got_disp = ui
                    .events
                    .lock()
                    .unwrap()
                    .iter()
                    .any(|e| matches!(e, SessionEvent::Displays { current: 1, .. }));
                let got_mic = !probe.mic_packets.lock().unwrap().is_empty();
                let req_cnt = probe.requests.lock().unwrap().len();
                if got_vd && got_disp && got_mic && req_cnt >= 4 {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("timed out waiting for VirtualDisplay/View/Input/Mic roundtrip");

        // 6. Subsequent connection with paired identity needs NO pairing PIN (`Admission::Known`)
        let ui2 = Arc::new(CapturingUi::default());
        let LocalConnectOutcome::Connected(_info2, handle2) = host
            .connect(mk_req(
                "931258",
                ConnectOptions {
                    host_key: Some(host_pub_hex),
                    ..ConnectOptions::default()
                },
                ui2.clone(),
            ))
            .await
            .unwrap()
        else {
            panic!("paired controller must connect without PIN");
        };
        handle2.close();

        // 7. KickAll disconnects active in-process sessions with `Problem::Kicked` (retry = false) and runs `Platform::stop()`
        kick_tx.send_replace(ByeReason::Kicked);
        tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                let kicked = ui.events.lock().unwrap().iter().any(|e| {
                    matches!(
                        e,
                        SessionEvent::Closed {
                            reason: Problem::Kicked,
                            retry: false
                        }
                    )
                });
                if kicked && probe.stopped.load(Ordering::Acquire) {
                    break;
                }
                ui.notify.notified().await;
            }
        })
        .await
        .expect("KickAll must send Closed(Kicked, retry=false) and run Platform::stop()");
        drop(code_tx);
    }

    #[tokio::test]
    async fn inproc_view_only_suppresses_desktop_clipboard_poll_and_ignores_files_msg() {
        use std::collections::VecDeque;
        use airhand_proto::files::{FileEntry, FileKind, FileMsg};
        use crate::controller::ClipboardSync;

        struct QueueClip {
            queue: Arc<Mutex<VecDeque<String>>>,
        }
        impl ClipboardSync for QueueClip {
            fn poll(&mut self) -> Option<Clip> {
                self.queue.lock().unwrap().pop_front().map(Clip::Text)
            }
            fn apply(&self, _: String) {}
            fn apply_files(&self, offer: RemoteOffer) {
                offer.ready();
            }
            fn apply_image(&self, _: RemoteOffer) {}
        }

        let gate = TestGate::new();
        let host_pub_hex = secure::hex(gate.identity().public());
        let (_code_tx, code_rx) = watch::channel("931258".to_string());
        let (_kick_tx, kick_rx) = watch::channel(ByeReason::Kicked);
        let probe = Arc::new(HostProbe::default());
        let flows = Arc::new(Flows::default());

        let probe_for_build = probe.clone();
        let flows_for_build = flows.clone();
        let host = InProcHost::new(
            gate.clone(),
            "mac-test".into(),
            "macOS".into(),
            code_rx,
            kick_rx,
            Arc::new(|_, _| {}),
            1,
            8,
            move |_sid, _ip, _admitted, senders: Senders, _lifetime| {
                assert!(
                    senders.files.is_none(),
                    "in-process local display session must keep Senders.files == None"
                );
                FakeHostPlatform {
                    probe: probe_for_build.clone(),
                    flows: flows_for_build.clone(),
                    senders,
                }
            },
        );

        let clip_queue = Arc::new(Mutex::new(VecDeque::new()));
        let ui = Arc::new(CapturingUi::default());
        let LocalConnectOutcome::Connected(info, handle) = host
            .connect(LocalConnectRequest {
                sid: LOCAL_CONSOLE_SID_BASE + 9,
                code: "931258".into(),
                opts: ConnectOptions {
                    pairing: Some(gate.pin()),
                    host_key: Some(host_pub_hex),
                    ..ConnectOptions::default()
                },
                controller_identity: Identity::generate(),
                controller_name: "Desktop".into(),
                controller_os: "macOS".into(),
                peer_ip: IpAddr::V4(Ipv4Addr::LOCALHOST),
                ui: ui.clone(),
                frontend: Frontend::Desktop {
                    clipboard: Box::new(QueueClip {
                        queue: clip_queue.clone(),
                    }),
                    sync: true,
                },
                transport_backlog: None,
                on_closed: None,
            })
            .await
            .unwrap()
        else {
            panic!("expected Connected");
        };

        tokio::time::timeout(Duration::from_secs(2), async {
            while !probe.confirmed.load(Ordering::Acquire) {
                probe.notify.notified().await;
            }
        })
        .await
        .expect("session should confirm");

        // 1. Before ViewOnly, polled desktop clipboard text reaches the host
        clip_queue.lock().unwrap().push_back("before-vo".into());
        tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                if probe
                    .requests
                    .lock()
                    .unwrap()
                    .iter()
                    .any(|r| matches!(r, Request::Clipboard(t) if t == "before-vo"))
                {
                    break;
                }
                probe.notify.notified().await;
            }
        })
        .await
        .expect("clipboard text before ViewOnly must reach host");

        // 2. Enabling ViewOnly shares `view_only_flag` with `ctrl_pump`, suppressing polled clipboard sends
        handle
            .command(Command::ViewOnly {
                sid: info.sid,
                enabled: true,
            })
            .unwrap();
        clip_queue
            .lock()
            .unwrap()
            .push_back("blocked-while-view-only".into());
        tokio::time::timeout(Duration::from_secs(2), async {
            while !clip_queue.lock().unwrap().is_empty() {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("ctrl_pump must drain poll queue while view_only is enabled");
        tokio::time::sleep(Duration::from_millis(40)).await;
        assert!(
            !probe
                .requests
                .lock()
                .unwrap()
                .iter()
                .any(|r| matches!(r, Request::Clipboard(t) if t == "blocked-while-view-only")),
            "view_only must suppress desktop clipboard polling in ctrl_pump"
        );

        // 3. Disabling ViewOnly resumes desktop clipboard forwarding
        handle
            .command(Command::ViewOnly {
                sid: info.sid,
                enabled: false,
            })
            .unwrap();
        clip_queue.lock().unwrap().push_back("after-vo".into());
        tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                if probe
                    .requests
                    .lock()
                    .unwrap()
                    .iter()
                    .any(|r| matches!(r, Request::Clipboard(t) if t == "after-vo"))
                {
                    break;
                }
                probe.notify.notified().await;
            }
        })
        .await
        .expect("clipboard text after disabling ViewOnly must reach host");

        // 4. FakeHostPlatform emitted HostMsg::Files upon receiving "after-vo" while Senders.files == None:
        //    inproc ignores it cleanly without emitting ClipboardFiles or closing the session.
        tokio::time::sleep(Duration::from_millis(40)).await;
        assert!(
            !ui.events
                .lock()
                .unwrap()
                .iter()
                .any(|e| matches!(e, SessionEvent::ClipboardFiles { .. } | SessionEvent::Closed { .. })),
            "HostMsg::Files must not emit ClipboardFiles or close the session when files_in is None"
        );

        handle.close();
    }
}
