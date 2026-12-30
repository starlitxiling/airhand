//! 控制端的单个会话：把画面、声音原样转交给界面（界面自己解码），转发输入与设置，
//! 把界面打好的麦克风声音包发成声音数据报，定时告诉被控端画面收得怎么样（[`Feedback::report`]）。
//!
//! 画面可能有好几路（多屏同时显示，见 `airhand_proto::session` 的"多屏"）：确认、等不到帧、报告、要关键帧都按路分开，
//! 画面包头里写着是第几路，界面据此交给那一路的解码器。

use std::collections::VecDeque;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant, SystemTime};

use super::receiver::{FromHost, HostReceiver};
use crate::audio::Bundler;
use crate::merge::Video;
use crate::paths::{DatagramSender, Paths};
use crate::secure::Sealer;
use crate::transport::write_lane;
use airhand_proto::media::{self, VideoHeader};
use airhand_proto::session::{
    AppWindow, ApplicationState, ByeReason, Codec, ControllerDatagram, ControllerMsg, DirectOffer,
    DisplayInfo, GamepadSupport, HostHello, HostMsg, HostMuteState, MAX_GAMEPADS, MicDriverState,
    MicState, Notice, Platform, PrivacyState, REPORT_EVERY, SystemAction, SystemStatusReply,
    VideoReport,
};
use airhand_proto::tools::{FsHostMsg, TermHostMsg, VirtualDisplayState};
use airhand_proto::{MAX_STREAMS, datagram};
use anyhow::Result;
use bytes::Bytes;
use quinn::SendStream;
use serde::Serialize;
use tokio::sync::mpsc;
use tracing::{debug, info, warn};

use super::{CLIPBOARD_POLL, Clip, ClipboardSync, send_clipboard};
use crate::Problem;
use crate::clock::now_us;
use crate::files::{Files, LocalFs, RemoteOffer};
use crate::tasks::OwnedTask;
use airhand_proto::files::{FileEntry, FileError};

/// 这么久没有收到被控端的任何消息（它每秒回 Pong），或者控制流这么久写不进去，才算失联。
/// 网络卡一下不断开：卡住期间排着的输入由命令队列丢掉（见 [`super::queue`]）
const HOST_TIMEOUT: Duration = Duration::from_secs(20);
/// 免中转局域网直连（`LanHub`）的失联超时：LAN 正常 RTT 仅数毫秒且每秒 Pong，
/// 连续失联 6 秒且错过至少 5 次探测即快速判定失效并驱逐过期 mDNS 缓存，以便立即重连并回退中转。
const LAN_HOST_TIMEOUT: Duration = Duration::from_secs(6);
/// 局域网直连判定失联至少要连续错过的探测 tick 数（防止单次调度抖动误断）。
const LAN_MIN_MISSED_PROBES: u32 = 5;
/// 系统休眠唤醒 / 时钟跃迁检测阈值。
const SLEEP_JUMP_THRESHOLD: Duration = Duration::from_secs(5);
/// 局域网直连在休眠唤醒 / 时钟跃迁后立即补发 Ping 的探活宽限期。
const LAN_WAKE_GRACE: Duration = Duration::from_secs(3);

/// [`SessionHealth::on_tick`] 返回的健康判定结果。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HealthAction {
    Ok,
    /// 检测到时钟跃迁（疑似休眠唤醒），建议立即发一次 Ping 探活而不立刻断开
    ProbeNow,
    /// 会话已失联（应结束会话；若是免中转 LAN 会话则立即驱逐过期缓存）
    TimedOut,
}

/// 纯状态机：控制端会话活性与休眠唤醒时钟跃迁检测（与墙上时钟/定时器解耦，供 DST 复用）。
#[derive(Debug, Clone)]
pub struct SessionHealth {
    is_lan: bool,
    last_rx: Duration,
    last_tick: Duration,
    missed_probes: u32,
    wake_grace_until: Option<Duration>,
}

impl SessionHealth {
    pub const LAN_TIMEOUT: Duration = LAN_HOST_TIMEOUT;
    pub const WAKE_GRACE: Duration = LAN_WAKE_GRACE;

    pub fn new(is_lan: bool, start: Duration) -> Self {
        Self {
            is_lan,
            last_rx: start,
            last_tick: start,
            missed_probes: 0,
            wake_grace_until: None,
        }
    }

    pub fn is_lan(&self) -> bool {
        self.is_lan
    }

    pub fn on_rx(&mut self, at: Duration) {
        self.last_rx = self.last_rx.max(at);
        self.missed_probes = 0;
        self.wake_grace_until = None;
    }

    pub fn on_tick(
        &mut self,
        now: Duration,
        expected_step: Duration,
        wall_elapsed: Option<Duration>,
    ) -> HealthAction {
        let mono_elapsed = now.saturating_sub(self.last_tick);
        self.last_tick = self.last_tick.max(now);
        let silent = now.saturating_sub(self.last_rx);
        let jumped = crate::net::is_clock_jump(
            expected_step,
            mono_elapsed,
            wall_elapsed,
            SLEEP_JUMP_THRESHOLD,
        );
        if self.is_lan {
            if jumped && self.wake_grace_until.is_none() {
                self.wake_grace_until = Some(now.saturating_add(LAN_WAKE_GRACE));
                return HealthAction::ProbeNow;
            }
            if let Some(deadline) = self.wake_grace_until {
                return if now >= deadline {
                    HealthAction::TimedOut
                } else {
                    HealthAction::Ok
                };
            }
            if silent >= expected_step {
                self.missed_probes = self.missed_probes.saturating_add(1);
            }
            if silent >= LAN_HOST_TIMEOUT && self.missed_probes >= LAN_MIN_MISSED_PROBES {
                return HealthAction::TimedOut;
            }
            HealthAction::Ok
        } else if silent > HOST_TIMEOUT {
            HealthAction::TimedOut
        } else {
            HealthAction::Ok
        }
    }
}

/// 没有新的画面确认时，最近的一个隔这么久重发一次、一共重发这么多次（见 [`Feedback`]）
const ACK_REPEAT: Duration = Duration::from_millis(30);
const ACK_REPEATS: u8 = 3;

/// 发给被控端的控制数据报：每秒的 Ping、画面确认（`ControllerDatagram`）。丢了的确认怎么补见 [`AckState`]，
/// 画面的每一路各补各的
pub(super) struct Feedback {
    out: DatagramSender,
    /// 第 `i` 项是第 `i` 路
    acks: std::sync::Mutex<Vec<AckState>>,
    /// 发了新的确认：补发的定时器闲着的话叫醒它（见 [`Feedback::run_repeats`]）
    acked: tokio::sync::Notify,
}

impl Feedback {
    pub fn new(out: DatagramSender) -> Self {
        Self {
            out,
            acks: std::sync::Mutex::new(
                (0..MAX_STREAMS)
                    .map(|stream| AckState {
                        stream,
                        last: None,
                        client_offset_us: None,
                    })
                    .collect(),
            ),
            acked: tokio::sync::Notify::new(),
        }
    }

    /// 第 `stream` 路的第 `seq` 帧到了（界面收到了，或者界面反正解不了、这里替它确认），它的到达时刻是 `arrived`
    /// （见 `crate::merge` 的"到达时刻"）
    pub fn ack(&self, stream: u8, seq: u32, arrived: u64) {
        self.ack_at(stream, seq, arrived, None);
    }

    /// 第 `stream` 路的第 `seq` 帧到了；若提供了客户端侧真实收包时刻 `client_arrived`（非零微秒），
    /// 优先透传该时刻给被控端，并记录与本地 `controller_arrived` 的时钟基线差，供后续无客户端时间戳的跳过帧对齐同一时钟域。
    pub fn ack_at(
        &self,
        stream: u8,
        seq: u32,
        controller_arrived: u64,
        client_arrived: Option<u64>,
    ) {
        let m = self
            .acks
            .lock()
            .unwrap()
            .get_mut(stream as usize)
            .and_then(|a| a.ack_at(seq, controller_arrived, client_arrived, Instant::now()));
        if let Some(m) = m {
            self.out.send(&m);
            self.acked.notify_one();
        }
    }

    /// 补发丢了的确认（见 [`AckState`]），一直跑到会话结束。每一路都补完了（画面停了、补够了次数）就不再定时醒来，
    /// 等到下一个确认：画面静止的会话不用每 [`ACK_REPEAT`] 醒一次
    async fn run_repeats(&self) {
        loop {
            let idle = !self.acks.lock().unwrap().iter().any(AckState::repeating);
            if idle {
                // 闲下来之前发的确认留下的通知只会让这里多转一圈
                self.acked.notified().await;
            }
            tokio::time::sleep(ACK_REPEAT).await;
            self.repeat();
        }
    }

    /// 好一阵没有新的确认了，最近的一个再发一次（每一路）
    fn repeat(&self) {
        let now = Instant::now();
        let repeats: Vec<_> = self
            .acks
            .lock()
            .unwrap()
            .iter_mut()
            .filter_map(|a| a.repeat(now))
            .collect();
        for m in repeats {
            self.out.send(&m);
        }
    }

    /// 第 `stream` 路等不到一帧了（见 `crate::merge`）：请被控端从 `decoded` 恢复
    fn lost(&self, stream: u8, decoded: u32) {
        self.out.send(&ControllerDatagram::Lost { decoded, stream });
    }

    /// 告诉被控端该路视频收完和等待重传的帧数。
    fn report(&self, stream: u8, report: VideoReport) {
        self.out
            .send(&ControllerDatagram::Report { report, stream });
    }

    /// 每秒一次：Ping（也是保活），再带一次每一路最近的确认
    fn ping(&self) {
        self.out.send(&ControllerDatagram::Ping { t: now_us() });
        let last: Vec<_> = self
            .acks
            .lock()
            .unwrap()
            .iter()
            .filter_map(AckState::last)
            .collect();
        for m in last {
            self.out.send(&m);
        }
    }
}

/// 画面确认发什么、什么时候补发。
///
/// 确认走数据报，会丢。丢的要是最后一个（画面停了，或者被控端的在途帧满了、正等着它），被控端就一直等：
/// 所以 [`ACK_REPEAT`] 里没有新的确认时，最近的一个再发一次、最多 [`ACK_REPEATS`] 次，之后随每秒的 Ping 再发一次。
/// 画面一直在来时每帧都有新的确认，不补发。确认是累积的：比发过的还旧的（界面晚到的确认）不用发。
/// 一路画面一个
#[derive(Default)]
pub(crate) struct AckState {
    /// 第几路
    pub(crate) stream: u8,
    last: Option<LastAck>,
    /// 客户端时钟与控制端本地时钟的基线偏移（`client_us - controller_us`，微秒），
    /// 确保开启客户端时间戳后，`Video::Skipped` 或偶发无时间戳确认仍落在同一时钟域。
    client_offset_us: Option<i128>,
}

#[derive(Clone, Copy)]
struct LastAck {
    stream: u8,
    seq: u32,
    arrived: u64,
    /// 上次发出的时刻
    at: Instant,
    /// 还能补发几次
    left: u8,
}

impl LastAck {
    fn msg(&self) -> ControllerDatagram {
        ControllerDatagram::Ack {
            seq: self.seq,
            arrived: self.arrived,
            stream: self.stream,
        }
    }
}

impl AckState {
    pub(crate) fn new(stream: u8) -> Self {
        Self {
            stream,
            last: None,
            client_offset_us: None,
        }
    }

    /// 第 `seq` 帧到了：要发的确认（不比发过的新就不发）
    #[cfg(test)]
    fn ack(&mut self, seq: u32, arrived: u64, now: Instant) -> Option<ControllerDatagram> {
        self.ack_at(seq, arrived, None, now)
    }

    pub(crate) fn ack_at(
        &mut self,
        seq: u32,
        controller_arrived: u64,
        client_arrived: Option<u64>,
        now: Instant,
    ) -> Option<ControllerDatagram> {
        if self
            .last
            .is_some_and(|l| seq.wrapping_sub(l.seq) as i32 <= 0)
        {
            return None;
        }
        let arrived = match client_arrived {
            Some(client_us) if client_us > 0 => {
                self.client_offset_us =
                    Some(i128::from(client_us) - i128::from(controller_arrived));
                client_us
            }
            _ => match self.client_offset_us {
                Some(offset) => (i128::from(controller_arrived) + offset)
                    .clamp(1, i128::from(u64::MAX)) as u64,
                None => controller_arrived,
            },
        };
        let l = LastAck {
            stream: self.stream,
            seq,
            arrived,
            at: now,
            left: ACK_REPEATS,
        };
        self.last = Some(l);
        Some(l.msg())
    }

    /// [`ACK_REPEAT`] 里没有发过确认了：最近的一个再发一次（最多 [`ACK_REPEATS`] 次）
    fn repeat(&mut self, now: Instant) -> Option<ControllerDatagram> {
        let l = self.last.as_mut()?;
        if l.left == 0 || now.saturating_duration_since(l.at) < ACK_REPEAT {
            return None;
        }
        l.left -= 1;
        l.at = now;
        Some(l.msg())
    }

    /// 最近的确认（随 Ping 再发一次）
    fn last(&self) -> Option<ControllerDatagram> {
        self.last.map(|l| l.msg())
    }

    /// 还要补发（发了确认之后还没补够 [`ACK_REPEATS`] 次）
    fn repeating(&self) -> bool {
        self.last.is_some_and(|l| l.left > 0)
    }
}

/// 会话的画面和事件交给谁：桌面版和网页版是控制台的 WebSocket（[`crate::console`]），Android 是 Kotlin 取的队列。
///
/// 返回 `Err` 表示界面已经不在了（窗口关了、浏览器断开了），会话随之结束。
pub trait SessionUi: Send + Sync + 'static {
    /// 画面 / 光标 / 声音包（[`airhand_proto::media`] 的格式：头 + 数据）。
    /// 界面收到画面包后确认（[`super::Command::Ack`]），被控端的在途帧控制因此把界面这一段也算进去
    fn packet(&self, packet: Vec<u8>) -> Result<(), UiClosed>;
    /// 已预留 4 字节前导槽位的媒体包（例如 [`airhand_proto::media::frame`] 产出的 `[len: u32 LE | 头 | 负载]`）。
    /// `ConsoleUi` 直接原地覆写前 4 字节为 `ch.to_le_bytes()`（零分配、零 `copy_within` 移位）；
    /// 其余界面默认取后段回退到 [`SessionUi::packet`]。
    fn framed_packet(&self, framed: Bytes) -> Result<(), UiClosed> {
        if framed.len() < 4 {
            return Ok(());
        }
        self.packet(framed[4..].to_vec())
    }
    /// 会话事件（控制台那边是 JSON）
    fn event(&self, event: SessionEvent) -> Result<(), UiClosed>;
    /// 被控端发来的 MCP 扩展消息（默认忽略，WebView / 浏览器 / Android 无需实现）
    fn host_reply(&self, _msg: HostMsg) -> Result<(), UiClosed> {
        Ok(())
    }
}

/// 控制台已经关闭
#[derive(Debug, Clone, Copy)]
pub struct UiClosed;

/// 发往控制台的会话事件（JSON，camelCase，以 `type` 区分）。
fn is_false(v: &bool) -> bool {
    !*v
}

#[derive(Debug, Clone, Serialize)]
#[serde(
    tag = "type",
    rename_all = "camelCase",
    rename_all_fields = "camelCase"
)]
pub enum SessionEvent {
    /// 会话开始了。`codecs` / `actions` 里只有本机认识的；本机不认识的平台（对方的版本更新）报成 `linux`。
    /// `current`：第 0 路画面是哪个显示器；`shown`：每一路画面是哪个显示器（见 [`SessionEvent::Displays`]）；
    /// `max_streams`：对方最多能同时发几路画面（同时看几个显示器，至少 1）
    Hello {
        hostname: String,
        os: String,
        version: String,
        displays: Vec<DisplayInfo>,
        current: u8,
        shown: Vec<u8>,
        max_streams: u8,
        codecs: Vec<Codec>,
        platform: Platform,
        touch: bool,
        actions: Vec<SystemAction>,
        /// 被控端主物理网卡的 MAC 地址（如 `"AA:BB:CC:DD:EE:FF"`），用于控制端自动保存 WOL 唤醒目标
        #[serde(skip_serializing_if = "Option::is_none")]
        mac: Option<String>,
        /// 被控端硬件编码器是否支持 HEVC 4:4:4 真彩模式
        #[serde(default, skip_serializing_if = "is_false")]
        chroma_444: bool,
        /// 被控端是否支持原生压感笔注入（Apple Pencil / Stylus）
        #[serde(default, skip_serializing_if = "is_false")]
        stylus: bool,
        /// 被控端是否支持发送独立的宿主光标位置数据报（用于 120Hz GPU 叠加层）
        #[serde(default, skip_serializing_if = "is_false")]
        cursor_pos: bool,
    },
    /// 第 `stream` 路画面的编码器（重新）建好了
    Encoder {
        stream: u8,
        codec: Codec,
        name: String,
        hardware: bool,
        width: u32,
        height: u32,
        #[serde(default, skip_serializing_if = "is_false")]
        chroma_444: bool,
    },
    /// 显示器列表、看着哪几个显示器变了。`current`：第 0 路画面是哪个显示器（只看一个显示器的界面只管它）；
    /// `shown`：第 `i` 项是第 `i` 路画面的显示器（见 `airhand_proto::session` 的"多屏"）
    Displays {
        displays: Vec<DisplayInfo>,
        current: u8,
        shown: Vec<u8>,
    },
    /// 应用会话：窗口列表或当前选中窗口状态
    Applications {
        state: ApplicationState,
        windows: Vec<AppWindow>,
        first_seq: u32,
        supports_dedicated: bool,
    },
    /// 每秒一次。`fps`：最快的那一路的帧率；`kbps`：所有的画面和声音；`width` / `height`：第 0 路画面的大小；
    /// `frames`：一共收到了几帧（所有的路）
    Stats {
        fps: f32,
        kbps: f32,
        rtt_ms: Option<f32>,
        width: u16,
        height: u16,
        frames: u64,
        /// 画面是从直连来的（不经过中转，见 [`crate::direct`]）
        direct: bool,
    },
    /// 被控端发来的提示，由控制台按自己的界面语言显示
    Notice { notice: NoticeView },
    /// 被控端复制了文本（只发给浏览器，见 [`super::Frontend::Browser`]；桌面版直接写入本机剪贴板）
    Clipboard { text: String },
    /// 被控端复制了文件（只发给浏览器、Android，见 [`super::Frontend::Browser`]；桌面版直接放进本机剪贴板）：
    /// 用户选中的那几项。界面要内容时从 [`super::ControllerService::remote_files`] 取（编号是 `clip`）
    ClipboardFiles { clip: u32, items: Vec<FileEntry> },
    /// 剪贴板里的文件传不了（被控端那边的、本机这边的）：`name` 是哪个文件，`error` 是为什么
    /// （例如只能走中转、又超过了服务器允许的大小），界面按自己的语言显示
    FileError { name: String, error: FileError },
    /// 被控端现在能不能接本机的麦克风（见 [`super`] 的"麦克风"）：会话开始时一次，之后有变化再来。
    /// 被控端不支持（版本旧）时不会有。`detail`：出错时给排查问题用的技术信息（英文）
    Mic {
        state: MicState,
        detail: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        driver_state: Option<MicDriverState>,
        #[serde(default, skip_serializing_if = "is_false")]
        can_install_driver: bool,
    },
    /// 被控端隐私屏（防窥黑屏）的状态：会话开始时一次，之后有变化再来。
    /// 被控端不支持（版本旧）时不会有。`detail`：出错时给排查问题用的技术信息（英文）
    Privacy {
        state: PrivacyState,
        detail: Option<String>,
    },
    /// 被控端外放静音状态：会话开始时一次，之后有变化再来。
    /// 被控端不支持（版本旧）时不会有。`detail`：出错时给排查问题用的技术信息（英文）
    HostMute {
        state: HostMuteState,
        detail: Option<String>,
    },
    /// 被控端按需虚拟扩展副屏状态
    VirtualDisplay {
        state: VirtualDisplayState,
        display_index: Option<u8>,
        width: u32,
        height: u32,
        hi_dpi: bool,
        detail: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        refresh_hz: Option<u16>,
    },
    /// 免亮屏加密伪终端已打开（或打开失败）
    TermOpened {
        term_id: u32,
        ok: bool,
        shell: String,
        detail: Option<String>,
        admin: bool,
    },
    /// 免亮屏加密伪终端输出块（Base64）
    TermOutput {
        term_id: u32,
        data_b64: String,
    },
    /// 免亮屏加密伪终端进程已退出
    TermExited {
        term_id: u32,
        exit_code: Option<i32>,
    },
    /// 被控端能不能接手柄（见 `airhand_proto::session` 的"手柄"）：会话开始时一次，之后有变化再来。
    /// 被控端不能接（手机）时不会有，界面也就不发手柄的输入。`detail`：出错时给排查问题用的技术信息（英文）
    Gamepad {
        state: GamepadSupport,
        detail: Option<String>,
    },
    /// 第 `pad` 个手柄该怎么震（大马达、小马达，0-255），直到下一次；都是 0 是停下
    Rumble { pad: u8, large: u8, small: u8 },
    /// 被控端锁屏 / UAC / CapsLock 状态回报（响应 [`super::Command::QuerySystemStatus`]）
    SystemStatus(SystemStatusReply),
    /// `retry=false` 表示对方主动断开，不应自动重连
    Closed { reason: Problem, retry: bool },
}

/// [`Notice`] 发给控制台时的 JSON 形状：`{ "kind": "captureFailed", "detail": "..." }`
///（协议里的 `Notice` 是 CBOR，和界面的 JSON 分开定义，各改各的）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(
    tag = "kind",
    rename_all = "camelCase",
    rename_all_fields = "camelCase"
)]
pub enum NoticeView {
    NoDisplays,
    Wayland,
    CaptureFailed {
        detail: String,
    },
    /// 不显示：撤下之前的 `captureFailed`
    CaptureRecovered,
    AudioFailed {
        detail: String,
    },
    /// 不显示：撤下之前的 `audioFailed`
    AudioRecovered,
    /// 两项都为 false 表示权限已经全部授予，控制台撤下之前的权限提示
    MissingPermissions {
        screen: bool,
        input: bool,
    },
    /// 被控端本机用户通过紧急退出方式（快捷键或托盘菜单）关闭了隐私屏
    PrivacyLocalExit,
    /// macOS 被控端系统隐私授权弹窗（`UserNotificationCenter`）拦截了第三方远控的左键点击
    ProtectedSystemPrompt,
}

impl From<Notice> for NoticeView {
    fn from(n: Notice) -> Self {
        match n {
            Notice::NoDisplays => NoticeView::NoDisplays,
            Notice::Wayland => NoticeView::Wayland,
            Notice::CaptureFailed { detail } => NoticeView::CaptureFailed { detail },
            Notice::CaptureRecovered => NoticeView::CaptureRecovered,
            Notice::AudioFailed { detail } => NoticeView::AudioFailed { detail },
            Notice::AudioRecovered => NoticeView::AudioRecovered,
            Notice::MissingPermissions { screen, input } => {
                NoticeView::MissingPermissions { screen, input }
            }
            Notice::PrivacyLocalExit => NoticeView::PrivacyLocalExit,
            Notice::ProtectedSystemPrompt => NoticeView::ProtectedSystemPrompt,
        }
    }
}

struct Stats {
    /// 这一秒每一路收到的帧
    frames: [u32; MAX_STREAMS as usize],
    bytes: usize,
    total: u64,
    /// 第 0 路画面的大小
    w: u16,
    h: u16,
    rtt: Option<f32>,
    last_msg: Instant,
    /// 最近一帧画面是从直连来的
    direct: bool,
}

impl Default for Stats {
    fn default() -> Self {
        Self {
            frames: [0; MAX_STREAMS as usize],
            bytes: 0,
            total: 0,
            w: 0,
            h: 0,
            rtt: None,
            last_msg: Instant::now(),
            direct: false,
        }
    }
}

/// 每一路画面的 [`Arrivals`]（第 `i` 项是第 `i` 路）
pub(crate) fn arrivals() -> Vec<Arrivals> {
    (0..MAX_STREAMS).map(|_| Arrivals::default()).collect()
}

/// 一路画面交给了界面、还没确认的帧是什么时候开始从网络上到达的（控制端的时钟，见 [`now_us`]）：界面确认时带给被控端
/// （`ControllerDatagram::Ack::arrived`）。确认是累积的：确认了一帧，它和它前面的都不用记了。
/// 在途的帧不超过 `flow::MAX_WINDOW` 个，最多记 [`Arrivals::MAX`] 个就够了
#[derive(Default)]
pub(crate) struct Arrivals {
    pending: VecDeque<(u32, u64)>,
    /// 交给界面的最后一帧
    last: u32,
}

impl Arrivals {
    const MAX: usize = 128;

    pub(crate) fn record(&mut self, seq: u32, at: u64) {
        if self.pending.len() == Self::MAX {
            self.pending.pop_front();
        }
        self.pending.push_back((seq, at));
        self.last = seq;
    }

    /// 界面确认了第 `seq` 帧：它的到达时刻（不是交给过界面的帧、已经确认过的为 `None`）
    pub(crate) fn take(&mut self, seq: u32) -> Option<u64> {
        let at = self.pending.iter().find(|(s, _)| *s == seq)?.1;
        self.pending.retain(|(s, _)| s.wrapping_sub(seq) as i32 > 0);
        Some(at)
    }

    /// 交给界面的最后一帧的序号（还没有时为 0）：要关键帧时告诉被控端（见 `ControllerMsg::RequestKeyframe`）
    pub(crate) fn last(&self) -> u32 {
        self.last
    }
}

pub(super) struct SessionIo {
    /// 控制通道：发送的一半、加密（已经发过确认，计数接着往下数）
    pub control: (SendStream, Sealer),
    /// 大块通道（剪贴板）：发送的一半、排着队的消息（编码好的）、加密
    pub bulk: (SendStream, mpsc::Receiver<Bytes>, Sealer),
    /// 往大块通道排消息（桌面版自己同步剪贴板时用）
    pub bulk_tx: mpsc::Sender<Bytes>,
    pub recv: HostReceiver,
    pub ui: Arc<dyn SessionUi>,
    pub mode: Mode,
    /// 每一路画面的（第 `i` 项是第 `i` 路）
    pub arrivals: Arc<std::sync::Mutex<Vec<Arrivals>>>,
    /// Ping、画面确认（控制数据报）
    pub feedback: Arc<Feedback>,
    /// 会话的两条路：控制通道在直连通着时也从直连发一份
    pub paths: Paths,
    /// 直连任务
    pub direct: Direct,
    /// 麦克风：会话 ID、界面交过来的声音包、声音数据报的加密端
    pub mic: (u64, mpsc::Receiver<Bytes>, Sealer),
    /// 剪贴板文件会话和收文件流的任务。
    pub files: (Files, OwnedTask<()>),
    /// 被控端剪贴板里最新的文件（网页版、Android 从这里取）
    pub remote: Arc<std::sync::Mutex<Option<RemoteOffer>>>,
    pub view_only: Arc<AtomicBool>,
    pub tunnels: Arc<crate::tunnel::ControllerTunnels>,
    pub fs_pending: Arc<
        std::sync::Mutex<
            std::collections::HashMap<u32, tokio::sync::oneshot::Sender<FsHostMsg>>,
        >,
    >,
    pub status_pending: Arc<
        std::sync::Mutex<
            std::collections::HashMap<u32, tokio::sync::oneshot::Sender<SystemStatusReply>>,
        >,
    >,
    /// 本次连接是否请求的是单窗口应用会话（绝不能接受旧被控端退回桌面会话）
    pub application: bool,
}

/// 会话的直连任务（[`crate::direct::controller`]）：被控端发来的候选地址交给它
pub(super) struct Direct {
    pub offers: mpsc::Sender<DirectOffer>,
    pub task: std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send>>,
}

/// 见 [`super::Frontend`]
pub(super) enum Mode {
    Desktop {
        /// 远端→本机 与 本机→远端 共用同一个同步状态，用来抑制回声
        clip: Arc<std::sync::Mutex<Box<dyn ClipboardSync>>>,
        /// 是否同步剪贴板（界面可随时切换）
        enabled: Arc<AtomicBool>,
    },
    Browser,
}

/// 返回 `true` 表示这是免中转 LAN 直连且因失联/传输错误异常结束，调用方应立即驱逐过期的 mDNS 缓存。
pub(super) async fn run(
    sid: u32,
    io: SessionIo,
    tx: super::queue::Sender,
    rx: super::queue::Receiver,
) -> bool {
    let SessionIo {
        control: (send, sealer),
        bulk: (bulk_send, bulk_rx, bulk_sealer),
        bulk_tx,
        mut recv,
        ui,
        mode,
        arrivals,
        feedback,
        paths,
        direct: Direct {
            offers,
            task: direct_task,
        },
        mic: (session_id, mut mic_rx, mut mic_sealer),
        files: (files, _files_task),
        remote,
        view_only,
        tunnels,
        fs_pending,
        status_pending,
        application,
    } = io;
    let mut file_notices = files.notices();
    let notices_ui = ui.clone();
    let notices = async move {
        while let Some(n) = file_notices.recv().await {
            let _ = notices_ui.event(SessionEvent::FileError {
                name: n.name,
                error: n.error,
            });
        }
        std::future::pending::<()>().await
    };
    let files_in = files.clone();
    let files_out = files.clone();
    let mic_paths = paths.clone();
    let stats_primary_direct = paths.is_primary_direct();
    // 画面最近是从直连来的：麦克风的声音也走直连（被控端按两条路的时延选的，见 crate::direct）
    let video_direct = Arc::new(AtomicBool::new(false));
    // 单应用会话仅在已选定具体应用窗口（Active / Inactive / Minimized）期间启用双向剪贴板同步，
    // 停留在应用选窗器（Choose / Locked / Closed / Failed）时不推送也不应用剪贴板
    let app_window_active = Arc::new(AtomicBool::new(!application));
    let app_window_in = app_window_active.clone();
    let app_window_clip = app_window_active;
    info!(sid, "session started");
    let local_clip = match mode {
        Mode::Desktop { clip, enabled } => Some((clip, enabled)),
        Mode::Browser => None,
    };
    // 控制通道：每一帧写进中转（完整的一份），直连通着的话也从直连发一份（见 crate::direct）。
    // 队列失败了（排满了不能丢的命令）写任务就结束
    let overflow = tx.clone();
    let health_paths = paths.clone();
    let writer = async move {
        write_lane(send, rx, sealer, Some(paths)).await?;
        anyhow::ensure!(!overflow.failed(), "controller command queue overflow");
        anyhow::Ok(())
    };
    // 大块通道（剪贴板）：和画面一样的优先级，慢了不挡控制消息
    let bulk_writer = async move {
        write_lane(bulk_send, bulk_rx, bulk_sealer, None).await?;
        // 只有会话结束时才会关闭（发送端在会话手里）
        std::future::pending::<()>().await;
        anyhow::Ok(())
    };

    // 统计数据由读循环写入、定时器读取（读循环本身绝不能被 select 取消，否则会破坏帧边界）
    let stats = std::sync::Arc::new(std::sync::Mutex::new(Stats::default()));

    let out = ui.clone();
    let st = stats.clone();
    let clip_in = local_clip.clone();
    let keyframe_tx = tx.clone();
    // 按着的手柄隔一会儿再告诉被控端一次：它丢掉了晚到的输入、把手柄放回原位的话，这样就又按上了（见 queue 的 Pads）
    let pads_tx = tx.clone();
    let pads = async move {
        let mut tick = tokio::time::interval(super::queue::PAD_REFRESH);
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            tick.tick().await;
            // 队列失败了、会话结束了：写任务会结束会话
            let _ = pads_tx.refresh_pads();
        }
    };
    let acker = feedback.clone();
    let on_direct = video_direct.clone();
    let video_stats = recv.video_stats();
    let reporter_feedback = feedback.clone();
    let tunnels_in = tunnels.clone();
    let fs_pending_in = fs_pending.clone();
    let status_pending_in = status_pending.clone();
    let view_only_clip = view_only.clone();
    let reader = async move {
        let mut cursor = super::cursor::CursorReceiver::default();
        loop {
            let msg = match recv.recv().await? {
                // 画面、声音：只看一眼头做统计，原样交给界面。交出来的画面都解得了（缺了参考帧的在
                // crate::merge 里就挑出来了：硬件解码器多半不报错、而是解出花屏，三种界面都不用知道有过缺口）
                FromHost::Video {
                    stream,
                    packet: p,
                    arrived,
                    direct,
                } => {
                    // 未知编码仍交给界面确认并丢弃，不能把合法的新格式当成损坏而断开。
                    let h = VideoHeader::decode_any(&p)
                        .ok_or_else(|| anyhow::anyhow!("bad video packet header"))?;
                    // 界面按头里写的路交给解码器：和来的通道对不上的不能交出去
                    anyhow::ensure!(
                        h.stream == stream,
                        "a video packet of stream {} came on stream {stream}",
                        h.stream
                    );
                    {
                        let mut s = st.lock().unwrap();
                        s.last_msg = Instant::now();
                        s.frames[stream as usize] += 1;
                        s.total += 1;
                        s.bytes += p.len();
                        if stream == 0 {
                            s.w = h.width;
                            s.h = h.height;
                        }
                        s.direct = direct;
                    }
                    on_direct.store(direct, Ordering::Relaxed);
                    arrivals.lock().unwrap()[stream as usize].record(h.seq, arrived);
                    out.packet(p).map_err(|_| ui_closed())?;
                    continue;
                }
                FromHost::VideoEvent(stream, v) => {
                    match v {
                        // 解不了的增量帧不交给界面，这里替它确认：不然被控端的在途窗口停住，恢复的帧也发不过来
                        Video::Skipped { seq, arrived } => {
                            st.lock().unwrap().last_msg = Instant::now();
                            acker.ack(stream, seq, arrived);
                        }
                        // 等不到一帧了：请被控端恢复这一路
                        Video::Lost { decoded } => acker.lost(stream, decoded),
                        // 被控端在这一帧之后发过关键帧就不用再编了
                        Video::Keyframe { after } => {
                            keyframe_tx.send(ControllerMsg::RequestKeyframe { after, stream })?;
                        }
                        Video::Frame(_) => unreachable!("delivered as FromHost::Video"),
                    }
                    continue;
                }
                FromHost::Audio(p) => {
                    {
                        let mut s = st.lock().unwrap();
                        s.last_msg = Instant::now();
                        s.bytes += p.len();
                    }
                    out.packet(p).map_err(|_| ui_closed())?;
                    continue;
                }
                FromHost::Pong(t) => {
                    let sample = now_us().saturating_sub(t) as f32 / 1000.0;
                    let rtt = {
                        let mut s = st.lock().unwrap();
                        s.last_msg = Instant::now();
                        let rtt = match s.rtt {
                            Some(r) => r * 0.7 + sample * 0.3,
                            None => sample,
                        };
                        s.rtt = Some(rtt);
                        rtt
                    };
                    // 缺着的画面等多久按它算（见 crate::merge）
                    recv.set_rtt(rtt as f64);
                    continue;
                }
                FromHost::CursorPos {
                    display,
                    x,
                    y,
                    inside,
                } => {
                    st.lock().unwrap().last_msg = Instant::now();
                    out.packet(media::cursor_pos_packet(
                        cursor.visibility(),
                        media::CursorPos {
                            display,
                            x,
                            y,
                            inside,
                        },
                    ))
                    .map_err(|_| ui_closed())?;
                    continue;
                }
                FromHost::Control(m) => m,
            };
            st.lock().unwrap().last_msg = Instant::now();
            dispatch_host_msg(
                sid,
                msg,
                &mut HostMsgDispatch {
                    application,
                    app_window_active: &app_window_in,
                    out: &*out,
                    cursor: &mut cursor,
                    clip_in: clip_in.as_ref(),
                    files_in: Some(&files_in),
                    remote: &remote,
                    offers: Some(&offers),
                    tunnels: &tunnels_in,
                    fs_pending: &fs_pending_in,
                    status_pending: &status_pending_in,
                },
            )?;
        }
        #[allow(unreachable_code)]
        anyhow::Ok(())
    };

    let out = ui.clone();
    let pinger = feedback.clone();
    let ticker = async move {
        let step = Duration::from_secs(1);
        let mut tick = tokio::time::interval(step);
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        let started = Instant::now();
        let mut last = started;
        let mut last_wall = SystemTime::now();
        let mut last_seen_msg = started;
        let mut health = SessionHealth::new(stats_primary_direct, Duration::ZERO);
        loop {
            tick.tick().await;
            let now = Instant::now();
            let now_wall = SystemTime::now();
            let dt = now.saturating_duration_since(last).as_secs_f32().max(0.001);
            let wall_elapsed = now_wall.duration_since(last_wall).ok();
            last = now;
            last_wall = now_wall;
            if stats_primary_direct && health_paths.is_primary_closed() {
                return Err(Problem::HostUnresponsive.into());
            }
            let (event, rx_at) = {
                let mut s = stats.lock().unwrap();
                let rx_at = s.last_msg;
                let e = SessionEvent::Stats {
                    fps: s.frames.iter().copied().max().unwrap_or(0) as f32 / dt,
                    kbps: s.bytes as f32 * 8.0 / 1000.0 / dt,
                    rtt_ms: s.rtt,
                    width: s.w,
                    height: s.h,
                    frames: s.total,
                    direct: s.direct || stats_primary_direct,
                };
                s.frames = [0; MAX_STREAMS as usize];
                s.bytes = 0;
                (e, rx_at)
            };
            if rx_at > last_seen_msg {
                last_seen_msg = rx_at;
                health.on_rx(rx_at.saturating_duration_since(started));
            }
            match health.on_tick(now.saturating_duration_since(started), step, wall_elapsed) {
                HealthAction::TimedOut => return Err(Problem::HostUnresponsive.into()),
                HealthAction::ProbeNow => {
                    debug!(
                        sid,
                        "clock jump detected on LAN session; probing peer immediately"
                    );
                }
                HealthAction::Ok => {}
            }
            out.event(event).map_err(|_| ui_closed())?;
            // 也是保活：被控端很久收不到控制端的消息就会结束会话
            pinger.ping();
        }
        #[allow(unreachable_code)]
        anyhow::Ok(())
    };
    // 画面收得怎么样（见 crate::merge 的"报告"）：每 REPORT_EVERY 告诉被控端一次，这段时间什么画面都没收到就不报
    let reporter = async move {
        let mut tick = tokio::time::interval(REPORT_EVERY);
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            tick.tick().await;
            for (stream, stats) in video_stats.iter().enumerate() {
                let r = stats.take();
                if !r.is_empty() {
                    reporter_feedback.report(stream as u8, r);
                }
            }
        }
    };
    // 丢了的确认（见 Feedback）
    let repeater = async move { feedback.run_repeats().await };

    let clipper = async move {
        let Some((clip, enabled)) = local_clip else {
            // 网页版：浏览器自己读剪贴板
            return std::future::pending().await;
        };
        let mut tick = tokio::time::interval(CLIPBOARD_POLL);
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            tick.tick().await;
            if !app_window_clip.load(Ordering::Relaxed) {
                continue;
            }
            // poll 只取后台读任务已完成的结果，锁内不执行或等待剪贴板 IO。
            let got = clip.lock().unwrap().poll();
            // 关闭同步或处于观看模式时也要消费变化，否则重新打开时会把旧内容发过去
            let Some(got) = got else { continue };
            if !enabled.load(Ordering::Relaxed) || view_only_clip.load(Ordering::Relaxed) {
                continue;
            }
            match got {
                Clip::Text(text) => {
                    files_out.withdraw();
                    send_clipboard(&bulk_tx, text);
                }
                // 复制时只发清单，读取文件元数据可能阻塞。
                Clip::Files(paths) => {
                    let local = tokio::task::spawn_blocking(move || LocalFs::new(&paths)).await;
                    if let Ok(local) = local
                        && !local.is_empty()
                    {
                        files_out.offer(Arc::new(local));
                    }
                }
                Clip::Image {
                    png, width, height, ..
                } => {
                    files_out.offer_image(png, width, height);
                }
            }
        }
    };

    // 直连任务一直跑到会话结束（它不再试了：一直等着）
    let direct = async move {
        direct_task.await;
        std::future::pending::<()>().await
    };
    // 麦克风：界面打好的声音包带上之前几包的副本（见 crate::audio），加密之后发成数据报。
    // 和画面走同一条路；丢了就丢了（下一个数据报里有副本）
    let mic = async move {
        let mut bundler = Bundler::default();
        while let Some(packet) = mic_rx.recv().await {
            let Some(plain) = bundler.bundle_packet(packet) else {
                continue;
            };
            let d = match mic_sealer.seal_datagram(session_id, datagram::AUDIO, &plain) {
                Ok(d) => Bytes::from(d),
                Err(e) => {
                    debug!(sid, "can't seal a microphone packet: {e:#}");
                    continue;
                }
            };
            let direct = video_direct
                .load(Ordering::Relaxed)
                .then(|| mic_paths.direct())
                .flatten();
            let conn = direct.as_ref().unwrap_or(mic_paths.relay());
            if let Err(e) = conn.send_datagram(d) {
                debug!(sid, "dropped a microphone packet: {e}");
            }
        }
        std::future::pending::<()>().await
    };
    let result: Result<()> = tokio::select! {
        r = reader => r,
        r = ticker => r,
        _ = repeater => Ok(()),
        () = reporter => Ok(()),
        () = clipper => Ok(()),
        () = direct => Ok(()),
        () = mic => Ok(()),
        () = notices => Ok(()),
        () = pads => Ok(()),
        r = writer => r.and(Err(Problem::SessionEnded.into())),
        r = bulk_writer => r.and(Err(Problem::SessionEnded.into())),
    };
    // 停下给到一半的、取到一半的（本机剪贴板里留着的公告之后再读也只是失败）及端口映射与挂起文件请求
    files.close();
    tunnels.close();
    fs_pending.lock().unwrap().clear();
    let ui_gone = matches!(&result, Err(e) if e.downcast_ref::<UiClosedError>().is_some());
    let reason = match result {
        Ok(()) => Problem::SessionEnded,
        Err(e) => {
            if e.downcast_ref::<UiClosedError>().is_some() {
                Problem::failed("the console was closed")
            } else {
                Problem::from_error(e, Problem::failed)
            }
        }
    };
    // 对方有意结束（断开所有控制端 / 更换控制码）时不自动重连
    let retry = !reason.is_final();
    let evict_lan = stats_primary_direct
        && !ui_gone
        && !reason.is_final()
        && !matches!(reason, Problem::SessionEnded);
    info!(sid, retry, evict_lan, "session ended: {reason}");
    if ui.event(SessionEvent::Closed { reason, retry }).is_err() {
        warn!(sid, "couldn't tell the console that the session ended");
    }
    evict_lan
}

#[derive(Debug)]
pub(crate) struct UiClosedError;

impl std::fmt::Display for UiClosedError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("the console was closed")
    }
}

impl std::error::Error for UiClosedError {}

/// 控制台已经关了（窗口关闭 / 浏览器断开），会话也就没必要继续了
pub(crate) fn ui_closed() -> anyhow::Error {
    UiClosedError.into()
}

pub(crate) type LocalClipSlot = (
    Arc<std::sync::Mutex<Box<dyn ClipboardSync>>>,
    Arc<AtomicBool>,
);

pub(crate) struct HostMsgDispatch<'a> {
    pub application: bool,
    pub app_window_active: &'a AtomicBool,
    pub out: &'a dyn SessionUi,
    pub cursor: &'a mut super::cursor::CursorReceiver,
    pub clip_in: Option<&'a LocalClipSlot>,
    pub files_in: Option<&'a Files>,
    pub remote: &'a std::sync::Mutex<Option<RemoteOffer>>,
    pub offers: Option<&'a mpsc::Sender<DirectOffer>>,
    pub tunnels: &'a crate::tunnel::ControllerTunnels,
    pub fs_pending: &'a std::sync::Mutex<
        std::collections::HashMap<u32, tokio::sync::oneshot::Sender<FsHostMsg>>,
    >,
    pub status_pending: &'a std::sync::Mutex<
        std::collections::HashMap<u32, tokio::sync::oneshot::Sender<SystemStatusReply>>,
    >,
}

/// 单一真源 `HostMsg -> SessionUi` 分发器，由 QUIC 控制端会话与进程内零回环会话（[`crate::inproc`]）共享。
pub(crate) fn dispatch_host_msg(
    sid: u32,
    msg: HostMsg,
    ctx: &mut HostMsgDispatch<'_>,
) -> Result<()> {
    let out = ctx.out;
    match msg {
        HostMsg::Hello(h) => {
            let max_streams = h.max_streams();
            let platform = h.platform.or_linux();
            if ctx.application && !application_hello_supported(platform, &h, max_streams) {
                return Err(Problem::ApplicationUnavailable.into());
            }
            let shown = if ctx.application {
                h.shown
            } else {
                shown_or_current(h.shown, h.current_display)
            };
            let _ = out.event(SessionEvent::Hello {
                hostname: h.hostname,
                os: h.os,
                version: h.version,
                displays: h.displays,
                current: h.current_display,
                shown,
                max_streams,
                codecs: h.codecs.into_iter().filter(|c| c.is_known()).collect(),
                platform,
                touch: h.touch,
                actions: h.actions.into_iter().filter(|a| a.is_known()).collect(),
                mac: h.mac,
                chroma_444: h.chroma_444,
                stylus: h.stylus,
                cursor_pos: h.cursor_pos,
            });
        }
        HostMsg::Displays {
            displays,
            current,
            shown,
        } => {
            if ctx.application {
                return Err(Problem::ApplicationUnavailable.into());
            }
            let shown = shown_or_current(shown, current);
            let _ = out.event(SessionEvent::Displays {
                displays,
                current,
                shown,
            });
        }
        HostMsg::Applications {
            state,
            windows,
            first_seq,
            supports_dedicated,
        } => {
            let known_state = if state.is_known() {
                state
            } else {
                ApplicationState::Failed
            };
            let has_selected_window = matches!(
                known_state,
                ApplicationState::Active | ApplicationState::Inactive | ApplicationState::Minimized
            );
            let was_active = ctx
                .app_window_active
                .swap(has_selected_window, Ordering::Relaxed);
            if was_active && !has_selected_window
                && let Some(files) = ctx.files_in
            {
                files.withdraw();
            }
            let _ = out.event(SessionEvent::Applications {
                supports_dedicated: supports_dedicated.unwrap_or(false),
                state: known_state,
                windows,
                first_seq,
            });
        }
        HostMsg::Notice(Some(n)) => {
            let _ = out.event(SessionEvent::Notice { notice: n.into() });
        }
        HostMsg::Notice(None) => debug!(sid, "skipping a notice from a newer host"),
        HostMsg::Clipboard { text } => {
            if let Some(files) = ctx.files_in {
                files.remote_cleared();
            }
            if !ctx.app_window_active.load(Ordering::Relaxed) {
                return Ok(());
            }
            match ctx.clip_in {
                Some((clip, enabled)) => {
                    if enabled.load(Ordering::Relaxed) {
                        clip.lock().unwrap().apply(text);
                    }
                }
                None => {
                    let _ = out.event(SessionEvent::Clipboard { text });
                }
            }
        }
        HostMsg::Files(Some(m)) => {
            if let Some(files) = ctx.files_in
                && let Some(offer) = files.handle(m)
            {
                if !ctx.app_window_active.load(Ordering::Relaxed) {
                    if !offer.is_image() {
                        offer.ready();
                    }
                    return Ok(());
                }
                if offer.is_image() {
                    if let Some((clip, enabled)) = ctx.clip_in
                        && enabled.load(Ordering::Relaxed)
                    {
                        clip.lock().unwrap().apply_image(offer);
                    }
                } else {
                    *ctx.remote.lock().unwrap() = Some(offer.clone());
                    match ctx.clip_in {
                        Some((clip, enabled)) => {
                            if enabled.load(Ordering::Relaxed) {
                                clip.lock().unwrap().apply_files(offer);
                            } else {
                                offer.ready();
                            }
                        }
                        None => {
                            let _ = out.event(SessionEvent::ClipboardFiles {
                                clip: offer.clip(),
                                items: offer.items().to_vec(),
                            });
                            offer.ready();
                        }
                    }
                }
            }
        }
        HostMsg::Files(None) => {}
        HostMsg::Bye(reason) => {
            if let ByeReason::Unknown(n) = reason {
                info!(
                    sid,
                    reason = n,
                    "the host ended the session for a reason this version doesn't know"
                );
            }
            return Err(Problem::from(reason).into());
        }
        HostMsg::Cursor { visibility, shape } => {
            let state = ctx.cursor.update(visibility, shape);
            out.packet(media::cursor_packet(&state))
                .map_err(|_| ui_closed())?;
        }
        HostMsg::CursorImage { reference, image } => {
            if let Some(state) = ctx.cursor.image(reference, image) {
                out.packet(media::cursor_packet(&state))
                    .map_err(|_| ui_closed())?;
            }
        }
        HostMsg::Encoder(e) => {
            let _ = out.event(SessionEvent::Encoder {
                stream: e.stream,
                codec: e.codec,
                name: e.name,
                hardware: e.hardware,
                width: e.width,
                height: e.height,
                chroma_444: e.chroma_444,
            });
        }
        HostMsg::Direct(offer) => {
            if let Some(offers) = ctx.offers {
                let _ = offers.try_send(offer);
            }
        }
        HostMsg::Mic {
            state,
            detail,
            driver_state,
            can_install_driver,
        } => {
            let state = if state.is_known() {
                state
            } else {
                MicState::Unsupported
            };
            let driver_state = driver_state.filter(|d| d.is_known());
            let _ = out.event(SessionEvent::Mic {
                state,
                detail,
                driver_state,
                can_install_driver,
            });
        }
        HostMsg::Privacy { state, detail } => {
            let state = if state.is_known() {
                state
            } else {
                PrivacyState::Unsupported
            };
            let _ = out.event(SessionEvent::Privacy { state, detail });
        }
        HostMsg::HostMute { state, detail } => {
            let state = if state.is_known() {
                state
            } else {
                HostMuteState::Unsupported
            };
            let _ = out.event(SessionEvent::HostMute { state, detail });
        }
        HostMsg::Gamepad { state, detail } => {
            let state = if state.is_known() {
                state
            } else {
                GamepadSupport::Unsupported
            };
            let _ = out.event(SessionEvent::Gamepad { state, detail });
        }
        HostMsg::Rumble { pad, large, small } if pad < MAX_GAMEPADS => {
            let _ = out.event(SessionEvent::Rumble { pad, large, small });
        }
        HostMsg::Rumble { pad, .. } => {
            debug!(sid, pad, "ignoring rumble for an unknown pad")
        }
        HostMsg::VirtualDisplay(rep) => {
            let state = if rep.state.is_known() {
                rep.state
            } else {
                VirtualDisplayState::Unsupported
            };
            let _ = out.event(SessionEvent::VirtualDisplay {
                state,
                display_index: rep.display_index,
                width: rep.width,
                height: rep.height,
                hi_dpi: rep.hi_dpi,
                detail: rep.detail,
                refresh_hz: rep.refresh_hz,
            });
        }
        HostMsg::Term(Some(m)) => match m {
            TermHostMsg::Opened {
                term_id,
                ok,
                shell,
                detail,
                admin,
            } => {
                let _ = out.event(SessionEvent::TermOpened {
                    term_id,
                    ok,
                    shell,
                    detail,
                    admin,
                });
            }
            TermHostMsg::Output { term_id, data } => {
                if !data.is_empty() {
                    let _ = out.event(SessionEvent::TermOutput {
                        term_id,
                        data_b64: crate::b64::encode(&data),
                    });
                }
            }
            TermHostMsg::Exited { term_id, exit_code } => {
                let _ = out.event(SessionEvent::TermExited { term_id, exit_code });
            }
        },
        HostMsg::Tunnel(Some(m)) => {
            ctx.tunnels.handle_host_msg(m);
        }
        HostMsg::Fs(Some(m)) => {
            let req_id = match &m {
                FsHostMsg::Roots { req_id, .. }
                | FsHostMsg::Dir { req_id, .. }
                | FsHostMsg::OpResult { req_id, .. }
                | FsHostMsg::ReadResult { req_id, .. } => *req_id,
            };
            if let Some(tx) = ctx.fs_pending.lock().unwrap().remove(&req_id) {
                let _ = tx.send(m);
            }
        }
        HostMsg::Term(None) | HostMsg::Tunnel(None) | HostMsg::Fs(None) => {}
        HostMsg::SystemStatus(rep) => {
            if let Some(tx) = ctx.status_pending.lock().unwrap().remove(&rep.req_id) {
                let _ = tx.send(rep.clone());
            }
            let _ = out.event(SessionEvent::SystemStatus(rep.clone()));
            out.host_reply(HostMsg::SystemStatus(rep))
                .map_err(|_| ui_closed())?;
        }
        HostMsg::McpReady { .. }
        | HostMsg::Screenshot(_)
        | HostMsg::WindowsList { .. }
        | HostMsg::FocusWindowResult { .. }
        | HostMsg::ClipboardContent { .. }
        | HostMsg::McpInterrupt { .. }
        | HostMsg::AnnotateResult { .. }
        | HostMsg::UiTree(_) => {
            out.host_reply(msg).map_err(|_| ui_closed())?;
        }
    }
    Ok(())
}

/// 校验远程应用会话收到的 `HostMsg::Hello`：仅允许 Windows / macOS 被控端，
/// 且不暴露整屏显示器列表（`displays` / `shown` 为空），视频流路数在 `1..=MAX_STREAMS` 之内。
fn application_hello_supported(platform: Platform, hello: &HostHello, max_streams: u8) -> bool {
    matches!(platform, Platform::Windows | Platform::Mac)
        && hello.displays.is_empty()
        && hello.shown.is_empty()
        && (1..=MAX_STREAMS).contains(&max_streams)
}

/// 每一路画面是哪个显示器；被控端没说（版本旧）时只有第 0 路，就是 `current`
fn shown_or_current(shown: Vec<u8>, current: u8) -> Vec<u8> {
    if shown.is_empty() {
        vec![current]
    } else {
        shown
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ack(seq: u32) -> Option<ControllerDatagram> {
        Some(ControllerDatagram::Ack {
            seq,
            arrived: 0,
            stream: 0,
        })
    }

    /// 画面一直在来时不补发；停了之后每隔 ACK_REPEAT 补一次、最多 ACK_REPEATS 次；旧的、重复的确认不发
    #[test]
    fn acks_are_repeated_only_when_no_new_ones_follow() {
        let mut a = AckState::default();
        let t0 = Instant::now();
        assert_eq!(a.repeat(t0), None);
        // 还没发过确认：补发的定时器闲着
        assert!(!a.repeating());
        // 60 fps：每帧都有新的确认，定时器不补
        let frame = Duration::from_micros(16_667);
        for i in 1..=10u32 {
            let now = t0 + frame * i;
            assert_eq!(a.ack(i, 0, now), ack(i));
            assert_eq!(a.repeat(now + frame / 2), None, "frame {i}");
        }
        // 界面晚到的旧确认、重复的：不发，也不把最近的换成旧的
        let last = t0 + frame * 10;
        assert_eq!(a.ack(7, 0, last), None);
        assert_eq!(a.ack(10, 0, last), None);
        assert_eq!(a.last(), ack(10));
        // 画面停了：补发三次，每次隔 ACK_REPEAT
        let mut now = last;
        let mut repeats = 0;
        for _ in 0..20 {
            now += Duration::from_millis(10);
            if a.repeat(now).is_some() {
                repeats += 1;
            }
        }
        assert_eq!(repeats, ACK_REPEATS);
        assert_eq!(a.last(), ack(10));
        // 补够了：定时器闲下来，直到下一个确认
        assert!(!a.repeating());
        assert_eq!(a.ack(11, 0, now), ack(11));
        assert!(a.repeating());
        // 序号绕回
        let mut a = AckState::default();
        assert_eq!(a.ack(u32::MAX, 0, t0), ack(u32::MAX));
        assert_eq!(a.ack(0, 0, t0), ack(0));
    }

    /// 携带客户端时间戳的确认直接上报客户端到达时刻，并让后续无时间戳的跳过帧留在同一时钟域
    #[test]
    fn ack_at_prefers_client_timestamp_and_aligns_skipped_frames() {
        let mut a = AckState::default();
        let t0 = Instant::now();
        // 控制端已运行 1 小时（3_600_000_000 us），客户端刚打开（50_000 us）
        let ctrl_1 = 3_600_000_000u64;
        let client_1 = 50_000u64;
        assert_eq!(
            a.ack_at(1, ctrl_1, Some(client_1), t0),
            Some(ControllerDatagram::Ack {
                seq: 1,
                arrived: client_1,
                stream: 0,
            })
        );
        // 40ms 后一帧由控制端 Video::Skipped 替界面确认（client_arrived = None）：
        // 应按已记录的偏移映射到 90_000 us，而不是跳回 3_600_040_000 us 污染 flow::min_owd
        assert_eq!(
            a.ack_at(2, ctrl_1 + 40_000, None, t0 + Duration::from_millis(40)),
            Some(ControllerDatagram::Ack {
                seq: 2,
                arrived: client_1 + 40_000,
                stream: 0,
            })
        );
        // 下一帧客户端实测多排了 25ms Wi-Fi 队（50 + 80 + 25 = 155ms）
        assert_eq!(
            a.ack_at(
                3,
                ctrl_1 + 80_000,
                Some(client_1 + 105_000),
                t0 + Duration::from_millis(80),
            ),
            Some(ControllerDatagram::Ack {
                seq: 3,
                arrived: client_1 + 105_000,
                stream: 0,
            })
        );
    }

    /// 补完了就闲下来（不再定时醒）；闲下来之后再来确认，照样补发 ACK_REPEATS 次
    #[tokio::test]
    async fn repeats_resume_after_going_idle() {
        let (client, server) = crate::tests::quic_pair().await;
        let (sealer, _opener) = crate::secure::test_lane(false);
        let feedback = Arc::new(Feedback::new(DatagramSender::new(
            1,
            Paths::new(client),
            sealer,
        )));
        let _repeater = {
            let f = feedback.clone();
            OwnedTask(tokio::spawn(async move { f.run_repeats().await }))
        };
        for seq in 1..=2u32 {
            feedback.ack(0, seq, 0);
            let until = tokio::time::Instant::now() + Duration::from_millis(400);
            let mut sent = 0;
            while let Ok(Ok(_)) = tokio::time::timeout_at(until, server.read_datagram()).await {
                sent += 1;
            }
            // 确认本身 + 补发
            assert_eq!(sent, 1 + ACK_REPEATS as usize, "frame {seq}");
            assert!(!feedback.acks.lock().unwrap()[0].repeating());
        }
    }

    /// 控制台（client/src/lib/api.ts 的 SessionEvent / Notice 类型）依赖这个 JSON 形状
    #[test]
    fn event_json_shape() {
        use serde_json::json;
        let n = SessionEvent::Notice {
            notice: Notice::CaptureFailed {
                detail: "0x887A0026".into(),
            }
            .into(),
        };
        assert_eq!(
            serde_json::to_value(&n).unwrap(),
            json!({ "type": "notice", "notice": { "kind": "captureFailed", "detail": "0x887A0026" } })
        );
        let n = SessionEvent::Notice {
            notice: Notice::Wayland.into(),
        };
        assert_eq!(
            serde_json::to_value(&n).unwrap(),
            json!({ "type": "notice", "notice": { "kind": "wayland" } })
        );
        let n = SessionEvent::Notice {
            notice: Notice::MissingPermissions {
                screen: false,
                input: true,
            }
            .into(),
        };
        assert_eq!(
            serde_json::to_value(&n).unwrap(),
            json!({ "type": "notice", "notice": { "kind": "missingPermissions", "screen": false, "input": true } })
        );
        let n = SessionEvent::Notice {
            notice: Notice::AudioRecovered.into(),
        };
        assert_eq!(
            serde_json::to_value(&n).unwrap(),
            json!({ "type": "notice", "notice": { "kind": "audioRecovered" } })
        );
        let c = SessionEvent::Closed {
            reason: Problem::from(airhand_proto::session::ByeReason::Kicked),
            retry: false,
        };
        assert_eq!(
            serde_json::to_value(&c).unwrap(),
            json!({ "type": "closed", "reason": { "kind": "kicked" }, "retry": false })
        );
        let c = SessionEvent::Clipboard { text: "hi".into() };
        assert_eq!(
            serde_json::to_value(&c).unwrap(),
            json!({ "type": "clipboard", "text": "hi" })
        );
        assert_eq!(
            serde_json::to_value(SessionEvent::Mic {
                state: MicState::NoDevice,
                detail: None,
                driver_state: None,
                can_install_driver: false,
            })
            .unwrap(),
            json!({ "type": "mic", "state": "noDevice", "detail": null })
        );
        assert_eq!(
            serde_json::to_value(SessionEvent::Mic {
                state: MicState::Failed,
                detail: Some("0x8889000A".into()),
                driver_state: None,
                can_install_driver: false,
            })
            .unwrap(),
            json!({ "type": "mic", "state": "failed", "detail": "0x8889000A" })
        );
        assert_eq!(
            serde_json::to_value(SessionEvent::Mic {
                state: MicState::Ready,
                detail: None,
                driver_state: Some(MicDriverState::Outdated),
                can_install_driver: true,
            })
            .unwrap(),
            json!({
                "type": "mic",
                "state": "ready",
                "detail": null,
                "driverState": "outdated",
                "canInstallDriver": true
            })
        );
        assert_eq!(
            serde_json::to_value(SessionEvent::Privacy {
                state: PrivacyState::Off,
                detail: None
            })
            .unwrap(),
            json!({ "type": "privacy", "state": "off", "detail": null })
        );
        assert_eq!(
            serde_json::to_value(SessionEvent::Privacy {
                state: PrivacyState::Failed,
                detail: Some("unsupported build".into())
            })
            .unwrap(),
            json!({ "type": "privacy", "state": "failed", "detail": "unsupported build" })
        );
        assert_eq!(
            serde_json::to_value(SessionEvent::Notice {
                notice: Notice::PrivacyLocalExit.into(),
            })
            .unwrap(),
            json!({ "type": "notice", "notice": { "kind": "privacyLocalExit" } })
        );
        assert_eq!(
            serde_json::to_value(SessionEvent::Notice {
                notice: Notice::ProtectedSystemPrompt.into(),
            })
            .unwrap(),
            json!({ "type": "notice", "notice": { "kind": "protectedSystemPrompt" } })
        );
        let h = SessionEvent::Hello {
            hostname: "Pixel".into(),
            os: "Android 15".into(),
            version: "0.1.0".into(),
            displays: vec![],
            current: 0,
            shown: vec![0],
            max_streams: 1,
            codecs: vec![Codec::H265],
            platform: Platform::Android,
            touch: true,
            actions: vec![SystemAction::Back, SystemAction::QuickSettings],
            mac: None,
            chroma_444: false,
            stylus: false,
            cursor_pos: false,
        };
        let v = serde_json::to_value(&h).unwrap();
        assert!(v.get("cursorPos").is_none());
        assert_eq!(v["platform"], json!("android"));
        assert_eq!(v["touch"], json!(true));
        assert_eq!(v["actions"], json!(["back", "quickSettings"]));
        assert_eq!(v["codecs"], json!(["h265"]));
        assert_eq!((&v["shown"], &v["maxStreams"]), (&json!([0]), &json!(1)));
        assert!(v.get("mac").is_none());
        let h_with_mac = SessionEvent::Hello {
            hostname: "Workstation".into(),
            os: "Windows 11".into(),
            version: "0.3.1".into(),
            displays: vec![],
            current: 0,
            shown: vec![0],
            max_streams: 4,
            codecs: vec![Codec::H264],
            platform: Platform::Windows,
            touch: false,
            actions: vec![],
            mac: Some("AA:BB:CC:DD:EE:FF".into()),
            chroma_444: true,
            stylus: true,
            cursor_pos: true,
        };
        let v_mac = serde_json::to_value(&h_with_mac).unwrap();
        assert_eq!(v_mac["mac"], json!("AA:BB:CC:DD:EE:FF"));
        assert_eq!(v_mac["cursorPos"], json!(true));
        let d = SessionEvent::Displays {
            displays: vec![],
            current: 1,
            shown: vec![1, 0],
        };
        assert_eq!(
            serde_json::to_value(&d).unwrap(),
            json!({ "type": "displays", "displays": [], "current": 1, "shown": [1, 0] })
        );
        let e = SessionEvent::Encoder {
            stream: 1,
            codec: Codec::AV1,
            name: "NVENC".into(),
            hardware: true,
            width: 1920,
            height: 1080,
            chroma_444: false,
        };
        assert_eq!(
            serde_json::to_value(&e).unwrap(),
            json!({ "type": "encoder", "stream": 1, "codec": "av1", "name": "NVENC", "hardware": true, "width": 1920, "height": 1080 })
        );
        let s = SessionEvent::Stats {
            fps: 30.0,
            kbps: 1.0,
            rtt_ms: None,
            width: 1,
            height: 1,
            frames: 2,
            direct: true,
        };
        assert_eq!(serde_json::to_value(&s).unwrap()["rttMs"], json!(null));
        assert_eq!(serde_json::to_value(&s).unwrap()["direct"], json!(true));
        let c = SessionEvent::Closed {
            reason: Problem::from(airhand_proto::session::ByeReason::CodeChanged),
            retry: false,
        };
        assert_eq!(
            serde_json::to_value(&c).unwrap(),
            json!({ "type": "closed", "reason": { "kind": "codeChanged" }, "retry": false })
        );
    }

    #[test]
    fn application_hello_accepts_windows_and_mac_and_rejects_invalid() {
        let base_hello = |platform: Platform| HostHello {
            hostname: "Host".into(),
            os: "OS".into(),
            version: "0.5.7".into(),
            displays: vec![],
            current_display: 0,
            codecs: vec![Codec::H264],
            platform,
            touch: false,
            actions: vec![],
            shown: vec![],
            streams: 1,
            mac: None,
            chroma_444: false,
            stylus: false,
            cursor_pos: false,
        };

        // Windows & macOS application hosts pass with empty displays/shown and max_streams == 1
        let win = base_hello(Platform::Windows);
        assert!(application_hello_supported(
            win.platform.or_linux(),
            &win,
            win.max_streams()
        ));
        let mac = base_hello(Platform::Mac);
        assert!(application_hello_supported(
            mac.platform.or_linux(),
            &mac,
            mac.max_streams()
        ));

        // Unsupported platforms (Linux, Android, Unknown) are rejected
        for unsupported in [Platform::Linux, Platform::Android, Platform::Unknown(99)] {
            let h = base_hello(unsupported);
            assert!(
                !application_hello_supported(h.platform.or_linux(), &h, h.max_streams()),
                "platform {unsupported:?} must be rejected"
            );
        }

        // Non-empty displays rejected
        let mut with_display = base_hello(Platform::Mac);
        with_display.displays.push(DisplayInfo {
            index: 0,
            name: "Built-in".into(),
            x: 0,
            y: 0,
            width: 1920,
            height: 1080,
            primary: true,
        });
        assert!(!application_hello_supported(
            Platform::Mac,
            &with_display,
            with_display.max_streams()
        ));

        // Non-empty shown rejected
        let mut with_shown = base_hello(Platform::Windows);
        with_shown.shown.push(0);
        assert!(!application_hello_supported(
            Platform::Windows,
            &with_shown,
            with_shown.max_streams()
        ));

        // Multi-stream application hosts (1..=MAX_STREAMS) are accepted; 0 or > MAX_STREAMS rejected
        let mut multi = base_hello(Platform::Mac);
        multi.streams = MAX_STREAMS;
        assert!(application_hello_supported(
            Platform::Mac,
            &multi,
            multi.max_streams()
        ));
        assert!(!application_hello_supported(Platform::Mac, &mac, 0));
        assert!(!application_hello_supported(
            Platform::Mac,
            &mac,
            MAX_STREAMS + 1
        ));

        let cmd: super::super::Command = serde_json::from_value(serde_json::json!({
            "cmd": "closeApplicationWindow",
            "sid": 3,
            "window": 108,
        }))
        .unwrap();
        assert_eq!(cmd.sid(), 3);
        assert_eq!(
            cmd,
            super::super::Command::CloseApplicationWindow {
                sid: 3,
                window: 108
            }
        );
    }
}
