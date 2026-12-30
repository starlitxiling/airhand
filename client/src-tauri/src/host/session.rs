//! 被控端的单个远控会话：桌面版的 [`Platform`]。协议层的事（Pong、失联检测、踢人时发 Bye、
//! 画质设置的校验）在 [`airhand_link::host::serve`]，这里只管采集、编码、注入输入、剪贴板、声音、
//! 控制端的麦克风（见 [`super::mic`]），以及定时检查权限和显示器有没有变化。
//!
//! 控制端可以同时看好几个显示器（见 `airhand_proto::session` 的"多屏"）：每一路画面一条编码管线（[`Pipeline`]），
//! 各自的在途控制和码率（[`Flows`]）；采集按显示器和别的会话共用（见 [`capture`]），光标整个会话一份
//! （[`SharedCursor`]）。鼠标的绝对坐标按它说的那一路画面的显示器换算。

use std::sync::{Arc, Mutex};
use std::time::Duration;

use airhand_link::host::{
    Acks, CursorPosSender, Flows, Incoming, MicSink, Outbox, Platform, Request, SendError, Senders,
    Start, resolve_view, serve,
};
use airhand_link::tunnel::HostTunnels;
use airhand_proto::MAX_STREAMS;
use airhand_proto::session::{
    DisplayInfo, HostHello, HostMsg, HostMuteState, InputEvent, McpInterruptReason, MicDriverState,
    MicState, Notice, PowerAction, PrivacyState, QualitySettings, StreamView, stricter_short,
};
use airhand_proto::tools::{
    TunnelCtrlMsg, TunnelHostMsg, VirtualDisplayReply, VirtualDisplayState,
};
use anyhow::Result;
use bytes::Bytes;
use tokio::sync::{mpsc, watch};
use tokio::time::{Interval, MissedTickBehavior};
use tracing::{info, warn};

use super::audio::mute::{self as host_mute, HostMuteLease};
use super::audio::{self, AudioSubscription};
use super::capture;
use super::cursor::SharedCursor;
use super::gamepad::{self, Gamepads};
use super::gate::DesktopGate;
use super::input::InjectorThread;
use super::mic::{self, MicInput, MicLease};
use super::pipeline::{self, Pipeline};
use super::privacy::{self, PrivacyLease};
use crate::clipboard::{self, ClipSync};
use crate::config;
use airhand_link::controller::Clip;

/// 画面的发送队列：在途帧控制之下最多一两帧，多了宁可让编码器等着
pub(super) const VIDEO_QUEUE: usize = 2;

/// 告诉控制端的平台（控制端据此选快捷键、提示的说法）
#[cfg(windows)]
pub(super) const PLATFORM: airhand_proto::session::Platform =
    airhand_proto::session::Platform::Windows;
#[cfg(target_os = "macos")]
pub(super) const PLATFORM: airhand_proto::session::Platform = airhand_proto::session::Platform::Mac;
#[cfg(not(any(windows, target_os = "macos")))]
pub(super) const PLATFORM: airhand_proto::session::Platform =
    airhand_proto::session::Platform::Linux;
/// 检查系统权限是否有变化的间隔
const PERMISSION_CHECK: Duration = Duration::from_secs(2);
/// 检查显示器有没有变化（插拔、旋转、改分辨率 / 缩放 / 排列）的间隔
const DISPLAY_CHECK: Duration = Duration::from_secs(2);
/// 没有虚拟麦克风（或者打不开）时隔多久再找一次，例如对方刚装好 Steam
const MIC_CHECK: Duration = Duration::from_secs(5);
/// 接不了手柄（缺驱动、没有权限）时隔多久再看一次，例如对方刚装好 usbip-win2
const GAMEPAD_CHECK: Duration = Duration::from_secs(5);

/// 显示器列表变了之后，每一路画面看的显示器在新列表里的序号：按名字找（插拔别的显示器时序号可能变），
/// 找不到（被拔掉了）的那一路不要了；一路都不剩就改看主显示器（新列表的第一个，见 [`resolve_view`]）。
fn follow_view(old: &[DisplayInfo], view: &[StreamView], new: &[DisplayInfo]) -> Vec<StreamView> {
    let followed: Vec<StreamView> = view
        .iter()
        .filter_map(|v| {
            let name = &old.get(v.display as usize)?.name;
            let display = new.iter().position(|n| &n.name == name)? as u8;
            Some(StreamView { display, ..*v })
        })
        .collect();
    resolve_view(&followed, new.len(), MAX_STREAMS)
}

/// Reconciles an `Active` `configure()` reply against a freshly enumerated non-empty display list
/// so a vanished or mirrored virtual display never emits a stale `display_index` pointing at a
/// physical monitor.
fn reconcile_configure_reply(
    mut reply: VirtualDisplayReply,
    displays_non_empty: bool,
    resolved_index: Option<u8>,
) -> VirtualDisplayReply {
    if reply.state == VirtualDisplayState::Active && displays_non_empty {
        match resolved_index {
            Some(idx) => {
                reply.display_index = Some(idx);
            }
            None => {
                reply.display_index = None;
                reply.state = VirtualDisplayState::Failed;
                reply.refresh_hz = None;
                if reply.detail.is_none() {
                    reply.detail = Some(
                        "Virtual display is not active in extended desktop topology".into(),
                    );
                }
            }
        }
    }
    reply
}

/// 断开锁屏前确认系统已进入锁屏态的轮询步长与单调总时长硬上限（600ms）。
const LOCK_CONFIRM_POLL_INTERVAL: Duration = Duration::from_millis(50);
const LOCK_CONFIRM_BUDGET: Duration = Duration::from_millis(600);

fn is_session_locked() -> bool {
    super::automation::desktop_state::is_lock_confirmed() == Some(true)
}

/// 同步场景（`Desktop::drop`）下以严格 `600ms` 墙钟硬上限轮询锁屏状态：
/// 即使底层 OS 锁屏查询（如 Windows WTS）单次阻塞超长，也在 `budget` 到期时准时返回，
/// 确保防窥黑屏不会无限期遮挡登录界面。
fn wait_until_session_locked_bounded(budget: Duration) {
    let (tx, rx) = std::sync::mpsc::sync_channel::<()>(1);
    let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let stop_worker = stop.clone();
    let spawned = std::thread::Builder::new()
        .name("airhand-lock-probe".into())
        .spawn(move || {
            let deadline = std::time::Instant::now() + budget;
            loop {
                if stop_worker.load(std::sync::atomic::Ordering::Acquire) {
                    break;
                }
                if is_session_locked() {
                    let _ = tx.try_send(());
                    break;
                }
                let remaining = deadline.saturating_duration_since(std::time::Instant::now());
                if remaining.is_zero() {
                    break;
                }
                std::thread::sleep(LOCK_CONFIRM_POLL_INTERVAL.min(remaining));
            }
        });
    match spawned {
        Ok(_) => {
            let _ = rx.recv_timeout(budget);
            stop.store(true, std::sync::atomic::Ordering::Release);
        }
        Err(_) => {
            let start = std::time::Instant::now();
            while start.elapsed() < budget {
                if is_session_locked() {
                    break;
                }
                let remaining = budget.saturating_sub(start.elapsed());
                if remaining.is_zero() {
                    break;
                }
                std::thread::sleep(LOCK_CONFIRM_POLL_INTERVAL.min(remaining));
            }
        }
    }
}

/// 无缝防窥黑屏 + 断开自动锁屏收尾（同步版本，供 `Desktop::drop` 兜底线程与单测复用）：
/// 当 `should_lock && has_privacy` 同时生效时，先触发锁屏再在 `600ms` 单调预算内按 `50ms` 步长确认锁屏生效，
/// 随后无论确认或超时都无条件撤下隐私黑幕并释放外放静音/虚拟屏资源，杜绝“先撤黑幕闪现未锁桌面再锁屏”的空窗，
/// 同时保证登录界面绝不会被永久黑幕遮挡。
fn teardown_privacy_and_lock_sync(
    should_lock: bool,
    has_privacy: bool,
    lock: impl FnOnce(),
    mut is_locked: impl FnMut() -> bool,
    mut sleep: impl FnMut(Duration),
    release_privacy: impl FnOnce(),
    release_rest: impl FnOnce(),
) {
    if should_lock && has_privacy {
        lock();
        let start = std::time::Instant::now();
        let mut slept = Duration::ZERO;
        loop {
            if start.elapsed().max(slept) >= LOCK_CONFIRM_BUDGET {
                break;
            }
            if is_locked() {
                break;
            }
            let remaining = LOCK_CONFIRM_BUDGET.saturating_sub(start.elapsed().max(slept));
            if remaining.is_zero() {
                break;
            }
            let step = LOCK_CONFIRM_POLL_INTERVAL.min(remaining);
            sleep(step);
            slept += step;
        }
        release_privacy();
        release_rest();
    } else {
        if has_privacy {
            release_privacy();
        }
        release_rest();
        if should_lock {
            lock();
        }
    }
}

/// 无缝防窥黑屏 + 断开自动锁屏收尾（异步版本，供 `Desktop::stop` 正常断开与单测复用）。
/// 整段锁屏确认循环（包含 `is_locked()` 耗时与轮询休眠）严格受 `LOCK_CONFIRM_BUDGET`（600ms）单调预算约束。
#[allow(clippy::too_many_arguments)]
async fn teardown_privacy_and_lock_async<
    FLock,
    FutLock,
    FCheck,
    FutCheck,
    FSleep,
    FutSleep,
    FPriv,
    FutPriv,
    FRest,
    FutRest,
>(
    should_lock: bool,
    has_privacy: bool,
    lock: FLock,
    mut is_locked: FCheck,
    mut sleep: FSleep,
    release_privacy: FPriv,
    release_rest: FRest,
) where
    FLock: FnOnce() -> FutLock,
    FutLock: std::future::Future<Output = ()>,
    FCheck: FnMut() -> FutCheck,
    FutCheck: std::future::Future<Output = bool>,
    FSleep: FnMut(Duration) -> FutSleep,
    FutSleep: std::future::Future<Output = ()>,
    FPriv: FnOnce() -> FutPriv,
    FutPriv: std::future::Future<Output = ()>,
    FRest: FnOnce() -> FutRest,
    FutRest: std::future::Future<Output = ()>,
{
    if should_lock && has_privacy {
        lock().await;
        let start = tokio::time::Instant::now();
        let poll_loop = async {
            let mut slept = Duration::ZERO;
            loop {
                if start.elapsed().max(slept) >= LOCK_CONFIRM_BUDGET {
                    break;
                }
                if is_locked().await {
                    break;
                }
                let remaining = LOCK_CONFIRM_BUDGET.saturating_sub(start.elapsed().max(slept));
                if remaining.is_zero() {
                    break;
                }
                let step = LOCK_CONFIRM_POLL_INTERVAL.min(remaining);
                sleep(step).await;
                slept += step;
            }
        };
        let _ = tokio::time::timeout(LOCK_CONFIRM_BUDGET, poll_loop).await;
        release_privacy().await;
        release_rest().await;
    } else {
        if has_privacy {
            release_privacy().await;
        }
        release_rest().await;
        if should_lock {
            lock().await;
        }
    }
}

/// Decides what logical profile dimensions to persist into `[vdisplay_profiles]`.
///
/// On Windows, `VirtualDisplayReply` carries physical DPI-multiplied pixels (e.g. `2388x1668` for a
/// `1194x834` logical request at 200% host DPI). Persisting the physical reply would cause the next
/// remembered-profile reconnect to multiply by `primary_dpi_scale_pct()` a second time; therefore on
/// Windows we persist the logical requested dimensions (falling back to the previous logical profile
/// when `req.width/height == 0`) instead of `reply.width/height`.
fn profile_to_persist(
    is_windows: bool,
    req: &airhand_proto::tools::VirtualDisplayReq,
    prev: Option<&crate::config::VirtualDisplayMemory>,
    reply: &VirtualDisplayReply,
) -> Option<crate::config::VirtualDisplayMemory> {
    if !req.enabled
        || reply.state != VirtualDisplayState::Active
        || reply.width == 0
        || reply.height == 0
    {
        return None;
    }
    let refresh_hz = if req.refresh_hz > 0 {
        req.refresh_hz.clamp(24, 240)
    } else if let Some(p) = prev {
        p.refresh_hz
    } else {
        60
    };
    if is_windows {
        let (width, height, hi_dpi) = if req.width >= 320 && req.height >= 240 {
            (req.width, req.height, req.hi_dpi)
        } else if let Some(p) = prev
            && p.width >= 320
            && p.height >= 240
        {
            (p.width, p.height, p.hi_dpi)
        } else {
            return None;
        };
        Some(crate::config::VirtualDisplayMemory {
            width,
            height,
            hi_dpi,
            refresh_hz,
        })
    } else {
        Some(crate::config::VirtualDisplayMemory {
            width: reply.width,
            height: reply.height,
            hi_dpi: reply.hi_dpi,
            refresh_hz,
        })
    }
}

/// 等到声音采集的状态有变化；没有订阅声音时一直等下去
async fn audio_failure(sound: &mut Option<AudioSubscription>) -> Option<String> {
    match sound {
        Some(s) => s.failure_changed().await,
        None => std::future::pending().await,
    }
}

/// 等到麦克风（播放线程）的状态有变化；没有在用麦克风时一直等下去
async fn mic_changed(mic: &mut Option<MicLease>) -> mic::Status {
    match mic {
        Some(m) => m.changed().await,
        None => std::future::pending().await,
    }
}

async fn mic_setup_done(
    task: &mut Option<tokio::task::JoinHandle<Result<()>>>,
) -> Result<()> {
    let Some(handle) = task.as_mut() else {
        return std::future::pending().await;
    };
    let res = match handle.await {
        Ok(res) => res,
        Err(e) => Err(anyhow::anyhow!("mic driver setup worker panicked: {e}")),
    };
    *task = None;
    res
}

/// 等到全局隐私屏状态有变化
async fn privacy_changed(rx: &mut watch::Receiver<privacy::Snapshot>) -> privacy::Snapshot {
    if rx.changed().await.is_err() {
        std::future::pending::<()>().await;
    }
    rx.borrow_and_update().clone()
}

/// 等到全局被控端外放静音状态有变化
async fn host_mute_changed(rx: &mut watch::Receiver<host_mute::Snapshot>) -> host_mute::Snapshot {
    if rx.changed().await.is_err() {
        std::future::pending::<()>().await;
    }
    rx.borrow_and_update().clone()
}

/// `(缺少屏幕录制, 缺少辅助功能)` → 提示（两项都为 false 表示已经全部授予）
fn permission_notice((screen, input): (bool, bool)) -> Notice {
    Notice::MissingPermissions { screen, input }
}

/// 发一条提示
fn notice(n: Notice) -> HostMsg {
    HostMsg::Notice(Some(n))
}

/// 列不出显示器时注入输入用的
pub(super) fn fallback_display() -> DisplayInfo {
    DisplayInfo {
        index: 0,
        name: String::new(),
        x: 0,
        y: 0,
        width: 1,
        height: 1,
        primary: true,
    }
}

fn ticker(period: Duration) -> Interval {
    let mut t = tokio::time::interval(period);
    t.set_missed_tick_behavior(MissedTickBehavior::Skip);
    t
}

#[cfg(any(windows, target_os = "macos"))]
pub(super) type HostSessionPlatform =
    airhand_link::host::Either<Desktop, super::application::Application>;
#[cfg(not(any(windows, target_os = "macos")))]
pub(super) type HostSessionPlatform = Desktop;

pub(super) fn build_platform(
    session_id: u64,
    ip: std::net::IpAddr,
    gate: Arc<DesktopGate>,
    admitted: &airhand_link::host::Admitted,
    senders: Senders,
    _lifetime: airhand_link::host::session::SessionLifetime,
) -> HostSessionPlatform {
    #[cfg(any(windows, target_os = "macos"))]
    {
        use airhand_link::host::Either;
        use airhand_proto::handshake::SessionMode;
        if admitted.mode == SessionMode::Application {
            return Either::Right(super::application::Application::new(
                session_id,
                #[cfg(target_os = "macos")]
                _lifetime,
                gate,
                ip,
                admitted.clone(),
                senders,
            ));
        }
        let is_mcp = DesktopGate::is_mcp_name(&admitted.name);
        gate.register_early(session_id, &admitted.name);
        let mut desktop = Desktop::new(session_id, gate, is_mcp, senders, admitted.key);
        desktop.identity = Some((ip, admitted.clone()));
        Either::Left(desktop)
    }
    #[cfg(not(any(windows, target_os = "macos")))]
    {
        let is_mcp = DesktopGate::is_mcp_name(&admitted.name);
        gate.register_early(session_id, &admitted.name);
        let mut desktop = Desktop::new(session_id, gate, is_mcp, senders, admitted.key);
        desktop.identity = Some((ip, admitted.clone()));
        desktop
    }
}

pub async fn run(inc: Incoming, gate: Arc<DesktopGate>) -> Result<()> {
    let session_id = inc.session_id;
    let ip = inc.peer.ip;
    // 端到端握手：没配对过、又没有配对码的控制端，在这里就被拒绝了（见 gate）。
    // 握手通过就开始采集（不等控制端的确认，省一个往返），确认了才在托盘里显示它（见 Platform::confirmed）
    let gate_for_build = gate.clone();
    let result = serve(
        inc,
        &*gate,
        VIDEO_QUEUE,
        audio::QUEUE,
        move |admitted, senders, lifetime| {
            build_platform(session_id, ip, gate_for_build, admitted, senders, lifetime)
        },
    )
    .await;
    // 手柄：正常结束的马上拔掉，断掉的等控制端重连（见 gamepad）
    gamepad::ended(session_id, result.is_ok());
    result
}

/// 桌面版一个会话里的东西
pub(super) struct Desktop {
    session_id: u64,
    gate: Arc<DesktopGate>,
    /// 认证完成后暂存，控制端确认了握手（[`Platform::confirmed`]）才发布为活动控制端。
    identity: Option<(std::net::IpAddr, airhand_link::host::Admitted)>,
    is_mcp: bool,
    mcp_read_only: bool,
    mcp_mode_confirmed: bool,
    /// 双击物理 `Esc` 触发的硬急停锁存：普通 `SetMcpSession { read_only: false, clear_emergency: false }` 绝不可绕过，
    /// 必须由人工明确恢复（`clear_emergency: true`）才解除。
    emergency_stopped: bool,
    /// 物理鼠标移动/常规按键触发的软中断截止时刻：短时拦截在途旧输入（v4 下一轮显式动作可立即清除；旧版 v0.4.17 控制端 1.5s 后自动恢复而不永久失能）。
    soft_interrupted_until: Option<std::time::Instant>,
    /// 仅当本 MCP 会话处于可写状态时持有的本机物理输入监听租约。
    guard_lease: Option<super::automation::guard::GuardLease>,
    guard_rx: tokio::sync::broadcast::Receiver<super::automation::guard::InterruptEvent>,
    /// 控制端开启了观看模式（旁观防误触只读锁）
    view_only: bool,
    out: Outbox,
    /// 每一路画面的发送队列（第 `i` 项是第 `i` 路）
    video: Vec<mpsc::Sender<Bytes>>,
    audio: mpsc::Sender<Bytes>,
    displays: Vec<DisplayInfo>,
    /// 每一路画面看哪个显示器（`displays` 里的序号）、按显示的大小要的短边上限：[`resolve_view`] 过的，
    /// 有显示器时至少一路
    view: Vec<StreamView>,
    settings: QualitySettings,
    /// 每一路画面的在途控制和码率（会话一开始就建好：确认在读任务里就交给它们）
    flows: Arc<Flows>,
    /// 光标：整个会话一份，换显示器（重建管线）时接着用；几路画面谁报的算数见 [`SharedCursor`]
    cursor: Arc<Mutex<SharedCursor>>,
    /// 独立 120Hz 宿主光标位置数据报发送端（仅控制端握手声明 `cursor_pos: true` 时非空）
    #[cfg(any(target_os = "macos", windows))]
    cursor_pos_sender: Option<CursorPosSender>,
    #[cfg(any(target_os = "macos", windows))]
    cursor_pos_lease: Option<super::cursor::CursorPosLease>,
    /// 每一路画面的编码管线（第 `i` 项是第 `i` 路，一共 [`MAX_STREAMS`] 项）
    pipelines: Vec<Option<Pipeline>>,
    /// 注入输入的线程：注入可能很慢（X11 上输入文字），会话的任务不等它
    injector: InjectorThread,
    /// macOS 左键点击命中系统隐私授权弹窗（`UserNotificationCenter`）时的通知接收端（非 macOS 为 `None`）
    tcc_prompt_rx: Option<mpsc::Receiver<()>>,
    sound: Option<AudioSubscription>,
    clip: ClipSync,
    clip_tick: Interval,
    /// 剪贴板里的文件（见 `airhand_link::files`）。
    files: Option<airhand_link::files::Files>,
    permission_tick: Interval,
    display_tick: Interval,
    /// 屏幕排布变更实时监听（由 `reposition_active_virtual` 触发，立即刷新 `self.displays` 而无需等 2s 轮询）
    arrangement_changes: watch::Receiver<u64>,
    /// 缺少的系统权限（macOS），见 [`super::missing_permissions`]
    missing: (bool, bool),
    /// macOS 远控会话期间的显示器唤醒与防息屏断言（断开时自动释放）
    #[cfg(target_os = "macos")]
    wake_guard: Option<super::macos::DisplayWakeGuard>,
    /// Windows 远控会话期间的显示器唤醒与防息屏守护（断开时自动恢复默认电源策略）
    #[cfg(windows)]
    wake_guard: Option<super::desktop::DisplayWakeGuard>,
    mic: Mic,
    privacy: Privacy,
    host_mute: HostMute,
    /// 控制端断开会话时自动锁屏（默认关闭，控制端开启后同步过来）
    lock_on_disconnect: bool,
    /// 跨屏键鼠直控期间是否临时把 Windows 笔记本切换到了自带内置屏（结束或异常掉线时自动恢复）
    host_internal_active: bool,
    /// 是否启用连续视频流编码（MCP 控制端可关闭连续视频编码，仅使用按需抓图）
    video_enabled: bool,
    /// 按需高清静态抓图工作线程（懒启动）
    shots: Option<super::automation::ScreenshotWorker>,
    /// 按需虚拟扩展副屏（macOS CGVirtualDisplay / Windows IddCx）
    vdisplay: Arc<Mutex<super::vdisplay::SessionVirtualDisplay>>,
    /// 16-char lowercase hex prefix of `admitted.key` for per-device virtual display memory (Carbon C4)
    controller_id: String,
    /// 合盖无物理显示器时的进程级无头兜底虚拟主屏租约（退出或物理屏恢复时自动卸载）
    headless_lease: Option<super::vdisplay::HeadlessVdLease>,
    /// 握手请求的首屏短边上限（用于延迟挂载无头兜底屏时匹配分辨率）
    start_max_short: u32,
    /// 连续轮询到 0 块活跃显示器的计数（过滤掉瞬时切换分辨率闪烁）
    empty_display_ticks: u8,
    /// 免亮屏交互式加密终端
    terms: super::term::SessionTerms,
    /// 端到端加密本地端口映射（回环连接代理）
    tunnels: HostTunnels,
    /// 会话级远程文件管理器（追踪并自动清扫断开后残留的 `.airhand-upload-*.part` 暂存文件）
    fs_mgr: Arc<super::fs_mgr::FsManager>,
    /// 控制端的手柄（见 [`gamepad`]）
    gamepads: Gamepads,
    /// 这台电脑能不能接手柄变了
    gamepad_changes: watch::Receiver<gamepad::Status>,
    /// 告诉过控制端的（一样的不再发）
    gamepad_sent: Option<gamepad::Status>,
    /// 接不了手柄（缺驱动、没有权限）时定时再看看
    gamepad_tick: Interval,
    /// Flow 2.0 非阻塞粘贴栅栏（Carbon C2）：仅暂存键盘/按键/文本，鼠标移动与滚轮零延迟透传，250ms 超时或剪贴板落盘后立即冲刷
    paste_barrier: PasteBarrier,
}

const PASTE_BARRIER_TIMEOUT: Duration = Duration::from_millis(250);
const PASTE_BARRIER_MAX_DEFERRED: usize = 64;

#[derive(Default)]
struct PasteBarrier {
    active: Option<(u64, tokio::time::Instant)>,
    deferred: std::collections::VecDeque<InputEvent>,
}

impl PasteBarrier {
    fn arm(&mut self, seq: u64, now: tokio::time::Instant) {
        self.active = Some((seq, now + PASTE_BARRIER_TIMEOUT));
    }

    fn deadline(&self) -> Option<tokio::time::Instant> {
        self.active.map(|(_, d)| d)
    }

    fn is_deferred_input(ev: &InputEvent) -> bool {
        matches!(
            ev,
            InputEvent::Key { .. } | InputEvent::MouseButton { .. } | InputEvent::Text { .. }
        )
    }

    /// Non-blocking split (Carbon C2): pass pointer movement/wheel/ReleaseAll immediately (0ms),
    /// buffering only Key/MouseButton/Text until clipboard arrives or 250ms expires.
    fn filter(&mut self, events: Vec<InputEvent>) -> Vec<InputEvent> {
        if self.active.is_none() {
            return events;
        }
        let mut immediate = Vec::with_capacity(events.len());
        for ev in events {
            if Self::is_deferred_input(&ev) {
                self.deferred.push_back(ev);
                if self.deferred.len() > PASTE_BARRIER_MAX_DEFERRED {
                    // Safety cap reached: disarm and flush everything in order.
                    immediate.extend(self.flush());
                }
            } else {
                immediate.push(ev);
            }
        }
        immediate
    }

    fn flush(&mut self) -> Vec<InputEvent> {
        self.active = None;
        self.deferred.drain(..).collect()
    }
}

async fn wait_paste_barrier(deadline: Option<tokio::time::Instant>) {
    match deadline {
        Some(d) => tokio::time::sleep_until(d).await,
        None => std::future::pending().await,
    }
}

async fn tcc_prompt_detected(rx: &mut Option<mpsc::Receiver<()>>) {
    match rx {
        Some(rx) => {
            if rx.recv().await.is_none() {
                std::future::pending::<()>().await;
            }
        }
        None => std::future::pending::<()>().await,
    }
}

/// 把需要 `spawn_blocking` 的开关请求（隐私屏 / 被控端外放静音）放到会话独立的串行后台任务里执行：
/// * `set()` 只写入最新意图并立刻返回，绝不阻塞 `Desktop::request()`（键鼠输入零卡顿）；
/// * 若后台仍在执行前一次系统调用，期间连续切换多次只会合并为最新一次目标状态；
/// * 每次执行完把 `(enabled, Snapshot)` 送回 `Desktop::next_event()` 更新租约并通知控制端。
struct AsyncToggle<S> {
    desired: watch::Sender<Option<bool>>,
    done: mpsc::UnboundedReceiver<(bool, S)>,
    task: tokio::task::JoinHandle<()>,
}

impl<S: Send + 'static> AsyncToggle<S> {
    fn spawn(session_id: u64, apply: fn(u64, bool) -> S, fallback: fn() -> S) -> Self {
        let (desired, mut rx) = watch::channel::<Option<bool>>(None);
        let (done_tx, done) = mpsc::unbounded_channel();
        let task = tokio::spawn(async move {
            loop {
                if rx.changed().await.is_err() {
                    break;
                }
                let Some(enabled) = *rx.borrow_and_update() else {
                    continue;
                };
                let snap = tokio::task::spawn_blocking(move || apply(session_id, enabled))
                    .await
                    .unwrap_or_else(|_| fallback());
                if done_tx.send((enabled, snap)).is_err() {
                    break;
                }
            }
        });
        Self {
            desired,
            done,
            task,
        }
    }

    fn set(&self, enabled: bool) {
        self.desired.send_replace(Some(enabled));
    }

    fn latest(&self) -> Option<bool> {
        *self.desired.borrow()
    }

    fn cancel(&self) {
        self.task.abort();
    }

    async fn next_done(&mut self) -> (bool, S) {
        match self.done.recv().await {
            Some(v) => v,
            None => std::future::pending().await,
        }
    }
}

impl<S> Drop for AsyncToggle<S> {
    fn drop(&mut self) {
        self.task.abort();
    }
}

/// 被控端外放静音（见 [`super::audio::mute`]）
struct HostMute {
    lease: HostMuteLease,
    watch: watch::Receiver<host_mute::Snapshot>,
    sent: Option<host_mute::Status>,
    worker: AsyncToggle<host_mute::Snapshot>,
    /// macOS 锁屏时延后开启外放静音：检测到解锁后自动补开，避免弹出被锁屏遮挡的 TCC 框
    #[cfg(target_os = "macos")]
    retry_on_unlock: bool,
}

/// 被控端隐私屏（见 [`super::privacy`]）
struct Privacy {
    lease: PrivacyLease,
    watch: watch::Receiver<privacy::Snapshot>,
    sent: Option<privacy::Status>,
    local_exit_seq: u64,
    worker: AsyncToggle<privacy::Snapshot>,
}

type SentMic = (mic::Status, Option<MicDriverState>, bool);

/// 控制端的麦克风（见 [`super::mic`]）
struct Mic {
    /// 控制端麦克风的声音从读任务交到这里（打开了才交给播放线程）
    input: Arc<MicInput>,
    /// 控制端想开着麦克风：开不了（别的会话占着、没有设备）的话，等能开了自动打开
    wanted: bool,
    /// 控制端打开了麦克风、而且轮到了这个会话
    lease: Option<MicLease>,
    /// 告诉过控制端的状态（一样的不再发）
    sent: Option<SentMic>,
    /// 用麦克风的会话变了（别的会话放开了）
    owner: watch::Receiver<Option<u64>>,
    /// 没有设备、打不开时定时再看看
    tick: Interval,
    /// 本会话发起的 macOS 虚拟麦克风驱动安装/升级/重载后台任务
    setup: Option<tokio::task::JoinHandle<Result<()>>>,
}

impl Mic {
    fn is_setting_up(&self) -> bool {
        self.setup.is_some()
    }

    /// 没在用、现在也用不了：要等别的会话放开、维护结束或设备出现。
    /// macOS 13.0–14.1 可能在会话中途动态安装/卸载 HAL 驱动改变 `supported()`，
    /// 因此 macOS 惰性短路且不调用 `mic::supported()`，避免在重载窗口缓存旧状态，也避免漏掉维护释放通知。
    fn waiting(&self) -> bool {
        self.waiting_with(mic::supported)
    }

    fn waiting_with(&self, check_supported: impl FnOnce() -> bool) -> bool {
        !self.is_setting_up() && self.lease.is_none() && (cfg!(target_os = "macos") || check_supported())
    }

    fn sink_with(&self, check_supported: impl FnOnce() -> bool) -> Option<Arc<dyn MicSink>> {
        if cfg!(target_os = "macos") || check_supported() {
            Some(self.input.clone())
        } else {
            None
        }
    }

    /// 现在用不了是因为设备（没有、打不开）：定时再找。
    /// macOS 驱动安装/授权失败（`SetupFailed`）且控制端当前未开麦时保持该状态直至用户重试或开麦，避免被 5s 探针立刻冲掉。
    fn missing(&self) -> bool {
        self.waiting()
            && match &self.sent {
                Some(((MicState::SetupFailed, _), _, _)) if cfg!(target_os = "macos") => {
                    self.wanted
                }
                Some((
                    (
                        MicState::NoDevice
                        | MicState::Failed
                        | MicState::SteamMissing
                        | MicState::SetupFailed,
                        _,
                    ),
                    _,
                    _,
                )) => true,
                _ => false,
            }
    }
}

/// 会话开始之后定时要做的事
pub(super) enum Tick {
    Clipboard,
    /// 声音采集打不开（`Some`）/ 恢复了
    Audio(Option<String>),
    Permissions,
    Displays,
    /// 麦克风的播放线程的状态变了（打开了设备、打不开、设备没了……）
    Mic(mic::Status),
    /// 别的会话放开了麦克风，或者该再找一次设备了
    MicCheck,
    /// 虚拟麦克风驱动安装/升级/重载后台任务完成
    MicSetupDone(Result<()>),
    /// 全局隐私屏状态变化（其他会话切换、本机紧急退出等）
    Privacy(privacy::Snapshot),
    /// 本会话提交的隐私屏异步切换完成
    PrivacyDone(bool, privacy::Snapshot),
    /// 全局被控端外放静音状态变化
    HostMute(host_mute::Snapshot),
    /// 本会话提交的被控端外放静音异步切换完成
    HostMuteDone(bool, host_mute::Snapshot),
    /// 这台电脑能不能接手柄变了（插不上、又插上了）
    Gamepad,
    /// 该再看一下能不能接手柄了（装好驱动了没有）
    GamepadCheck,
    /// 本机物理键鼠接管或双击 Esc 硬急停中断（仅活跃可写 MCP 会话订阅）
    GuardInterrupt(super::automation::guard::InterruptEvent),
    /// Flow 2.0 粘贴栅栏 250ms 超时兜底冲刷
    PasteBarrierTimeout,
    /// macOS 左键点击命中系统隐私授权弹窗（`UserNotificationCenter`）
    ProtectedSystemPrompt,
}

impl Desktop {
    fn new(
        session_id: u64,
        gate: Arc<DesktopGate>,
        is_mcp: bool,
        senders: Senders,
        controller: gamepad::Controller,
    ) -> Self {
        let out_for_terms = senders.out.clone();
        let out_for_tunnels = senders.out.clone();
        let tunnels = HostTunnels::new(
            tokio::runtime::Handle::current(),
            Arc::new(move |m| {
                let out = out_for_tunnels.clone();
                Box::pin(async move {
                    let wrapped = HostMsg::Tunnel(Some(m));
                    for _ in 0..250 {
                        match out.send(&wrapped) {
                            Ok(()) => return true,
                            Err(SendError::Closed | SendError::TooLarge) => return false,
                            Err(SendError::Full) => {
                                tokio::time::sleep(Duration::from_millis(16)).await;
                            }
                        }
                    }
                    false
                })
            }),
        );
        #[cfg(target_os = "macos")]
        let (injector, tcc_prompt_rx) = {
            let (tx, rx) = mpsc::channel::<()>(1);
            let inj = InjectorThread::with_tcc_notice(Arc::new(move || {
                let _ = tx.try_send(());
            }));
            (inj, Some(rx))
        };
        #[cfg(not(target_os = "macos"))]
        let (injector, tcc_prompt_rx) = (InjectorThread::new(), None);
        Self {
            session_id,
            gate,
            identity: None,
            is_mcp,
            mcp_read_only: false,
            mcp_mode_confirmed: false,
            emergency_stopped: false,
            soft_interrupted_until: None,
            guard_lease: None,
            guard_rx: super::automation::guard::subscribe(),
            view_only: false,
            out: senders.out.clone(),
            video: senders.video,
            audio: senders.audio,
            displays: Vec::new(),
            view: Vec::new(),
            settings: QualitySettings::default(),
            flows: Arc::default(),
            cursor: Arc::default(),
            #[cfg(any(target_os = "macos", windows))]
            cursor_pos_sender: senders.cursor_pos,
            #[cfg(any(target_os = "macos", windows))]
            cursor_pos_lease: None,
            pipelines: (0..MAX_STREAMS).map(|_| None).collect(),
            injector,
            tcc_prompt_rx,
            sound: None,
            clip: ClipSync::new(),
            clip_tick: ticker(clipboard::POLL),
            files: senders.files,
            permission_tick: ticker(PERMISSION_CHECK),
            display_tick: ticker(DISPLAY_CHECK),
            arrangement_changes: crate::placement::subscribe_arrangement_generation(),
            missing: (false, false),
            #[cfg(target_os = "macos")]
            wake_guard: None,
            #[cfg(windows)]
            wake_guard: None,
            mic: Mic {
                input: Arc::default(),
                wanted: false,
                lease: None,
                sent: None,
                owner: mic::owner_changed(),
                tick: ticker(MIC_CHECK),
                setup: None,
            },
            privacy: {
                let watch = privacy::subscribe();
                let local_exit_seq = watch.borrow().local_exit_seq;
                Privacy {
                    lease: PrivacyLease::new(session_id),
                    watch,
                    sent: None,
                    local_exit_seq,
                    worker: AsyncToggle::spawn(session_id, privacy::set, privacy::snapshot),
                }
            },
            host_mute: HostMute {
                lease: HostMuteLease::new(session_id),
                watch: host_mute::subscribe(),
                sent: None,
                worker: AsyncToggle::spawn(session_id, host_mute::set, host_mute::snapshot),
                #[cfg(target_os = "macos")]
                retry_on_unlock: false,
            },
            lock_on_disconnect: false,
            host_internal_active: false,
            video_enabled: true,
            shots: None,
            vdisplay: Arc::new(Mutex::new(super::vdisplay::SessionVirtualDisplay::new(
                session_id,
            ))),
            controller_id: crate::config::controller_key_prefix(&controller),
            headless_lease: None,
            start_max_short: 1080,
            empty_display_ticks: 0,
            terms: super::term::SessionTerms::new(session_id, out_for_terms),
            tunnels,
            fs_mgr: Arc::new(super::fs_mgr::FsManager::new()),
            gamepads: Gamepads::new(controller, session_id, senders.out),
            gamepad_changes: gamepad::status_changes(),
            gamepad_sent: None,
            gamepad_tick: ticker(GAMEPAD_CHECK),
            paste_barrier: PasteBarrier::default(),
        }
    }

    fn flush_paste_barrier(&mut self) {
        let pending = self.paste_barrier.flush();
        if !pending.is_empty() && !self.is_read_only() {
            let displays = self.stream_displays();
            self.injector.handle(pending, &displays);
        }
    }

    fn is_read_only(&self) -> bool {
        self.mcp_read_only || self.view_only || self.emergency_stopped
    }

    fn is_soft_interrupted(&self) -> bool {
        self.soft_interrupted_until
            .is_some_and(|until| std::time::Instant::now() < until)
    }

    /// 进入只读 / 硬急停时的统一资源回收路径（取消注入、撤标注、撤黑屏/静音/无头屏/麦克风租约、清除断开锁屏）。
    async fn release_writable_leases(&mut self) -> Result<()> {
        self.soft_interrupted_until = None;
        self.guard_lease = None;
        self.gate.set_mcp_session(self.session_id, true);
        self.injector.abort_and_release_all();
        self.gamepads.handle(&[InputEvent::ReleaseAll]);
        let sid = self.session_id;
        let _ = tokio::task::spawn_blocking(move || {
            super::automation::overlay::clear_session(sid);
        })
        .await;
        self.release_headless_lease_async().await;
        self.lock_on_disconnect = false;
        self.privacy.lease.set_active(false);
        self.privacy.worker.set(false);
        self.host_mute.lease.set_active(false);
        #[cfg(target_os = "macos")]
        {
            self.host_mute.retry_on_unlock = false;
        }
        self.host_mute.worker.set(false);
        if self.mic.wanted || self.mic.lease.is_some() {
            self.mic.wanted = false;
            self.mic.lease = None;
            let status = mic::probe(self.session_id).await;
            self.send_mic(status)?;
        }
        Ok(())
    }

    /// 触发物理双击 Esc 硬急停：立即取消输入、锁存只读、复用只读清理回收全部租约并通知控制端。
    async fn engage_emergency_stop(&mut self, seq: u64) -> Result<()> {
        self.emergency_stopped = true;
        self.mcp_read_only = true;
        // 立即发送急停通知与取消注入，再回收隐私/静音/无头屏租约
        self.injector.abort_and_release_all();
        self.gamepads.handle(&[InputEvent::ReleaseAll]);
        info!(session_id = self.session_id, seq, "MCP emergency stop engaged (Double-Esc)");
        let _ = self.out.send(&HostMsg::McpInterrupt {
            reason: McpInterruptReason::DoubleEsc,
            seq,
            read_only_engaged: true,
        });
        self.release_writable_leases().await
    }

    /// 清空已积压的物理接管事件（仅在已持监听租约且未显式 `clear_emergency` 时调用）；
    /// 若积压队列中存在 `DoubleEsc`，绝不吞掉而是立即触发硬急停。
    async fn drain_guard_rx(&mut self) -> Result<bool> {
        let mut saw_double_esc: Option<u64> = None;
        loop {
            match self.guard_rx.try_recv() {
                Ok(ev) => {
                    if ev.reason == McpInterruptReason::DoubleEsc {
                        saw_double_esc = Some(ev.seq);
                    }
                }
                Err(tokio::sync::broadcast::error::TryRecvError::Lagged(_)) => continue,
                Err(_) => break,
            }
        }
        if let Some(seq) = saw_double_esc {
            self.engage_emergency_stop(seq).await?;
            return Ok(true);
        }
        Ok(false)
    }

    /// 尝试获取本机物理输入监听租约；首次挂载前先重新订阅广播丢弃历史陈旧事件。
    fn arm_guard_lease(&mut self) {
        if self.guard_lease.is_some() {
            return;
        }
        self.guard_rx = super::automation::guard::subscribe();
        match super::automation::guard::GuardLease::acquire() {
            Ok(lease) => self.guard_lease = Some(lease),
            Err(e) => {
                warn!(
                    session_id = self.session_id,
                    "MCP human-takeover guard hook unavailable (will retry on next writable command): {e}"
                );
            }
        }
    }

    /// S3：在专用阻塞线程池上释放无头兜底虚拟主屏租约（避免阻塞 Tokio 工作线程）；
    /// 若释放后本机已无任何活跃显示器，立即清空 `self.displays` 并停止采集管线，确保再次切回可写态时立即重挂。
    async fn release_headless_lease_async(&mut self) {
        let Some(lease) = self.headless_lease.take() else {
            return;
        };
        let remaining = tokio::task::spawn_blocking(move || {
            drop(lease);
            capture::displays()
        })
        .await
        .unwrap_or_default();
        if remaining.is_empty() && !self.displays.is_empty() {
            self.displays.clear();
            self.apply_view(Vec::new()).await;
            let _ = self.out.send(&self.displays_msg());
        }
    }

    /// 告诉控制端隐私屏当前状态，并在本机用户紧急退出时附带提示
    fn send_privacy(&mut self, snap: privacy::Snapshot) -> Result<()> {
        if snap.local_exit_seq > self.privacy.local_exit_seq {
            self.privacy.local_exit_seq = snap.local_exit_seq;
            if self.privacy.lease.set_active(false) {
                self.out.send(&notice(Notice::PrivacyLocalExit))?;
            }
        }
        let status = snap.status();
        if self.privacy.sent.as_ref() == Some(&status) {
            return Ok(());
        }
        let (state, detail) = status.clone();
        self.out.send(&HostMsg::Privacy { state, detail })?;
        self.privacy.sent = Some(status);
        Ok(())
    }

    /// 告诉控制端被控端外放静音当前状态
    fn send_host_mute(&mut self, snap: host_mute::Snapshot) -> Result<()> {
        let status = snap.status();
        if self.host_mute.sent.as_ref() == Some(&status) {
            return Ok(());
        }
        let (state, detail) = status.clone();
        self.out.send(&HostMsg::HostMute { state, detail })?;
        self.host_mute.sent = Some(status);
        Ok(())
    }

    /// 告诉控制端能不能接手柄（和上次说的一样就不说了）
    fn send_gamepad(&mut self, status: gamepad::Status) -> Result<()> {
        if self.gamepad_sent.as_ref() == Some(&status) {
            return Ok(());
        }
        let (state, detail) = status.clone();
        info!(session_id = self.session_id, ?state, ?detail, "gamepads");
        self.out.send(&HostMsg::Gamepad { state, detail })?;
        self.gamepad_sent = Some(status);
        Ok(())
    }

    /// 告诉控制端麦克风现在怎么样（和上次说的一样就不说了）
    fn send_mic(&mut self, status: mic::Status) -> Result<()> {
        let (driver_state, can_install_driver) = mic::driver_info();
        let snap = (status, driver_state, can_install_driver);
        if self.mic.sent.as_ref() == Some(&snap) {
            return Ok(());
        }
        let ((state, detail), driver_state, can_install_driver) = snap.clone();
        self.out.send(&HostMsg::Mic {
            state,
            detail,
            driver_state,
            can_install_driver,
        })?;
        self.mic.sent = Some(snap);
        Ok(())
    }

    /// 控制端要开着麦克风：轮到这个会话了就打开，不然告诉它为什么开不了
    fn open_mic(&mut self) -> Result<()> {
        let initial = self
            .mic
            .sent
            .as_ref()
            .map(|(s, _, _)| s.clone())
            .unwrap_or((MicState::Preparing, None));
        let status = match mic::open(self.session_id, &self.mic.input, initial) {
            Ok(lease) => {
                let s = lease.status();
                self.mic.lease = Some(lease);
                s
            }
            Err(state) => (state, None),
        };
        self.send_mic(status)
    }

    /// 第 `stream` 路画面的画质：画质设置，短边上限和这一路按显示的大小要的取较严的
    fn stream_settings(&self, stream: usize) -> QualitySettings {
        let mut s = self.settings;
        if let Some(v) = self.view.get(stream) {
            s.max_short = stricter_short(s.max_short, v.max_short);
        }
        s
    }

    /// 第 0 路画面是哪个显示器
    fn current(&self) -> u8 {
        self.view.first().map_or(0, |v| v.display)
    }

    /// 每一路画面是哪个显示器（`HostMsg::Displays::shown`）
    fn shown(&self) -> Vec<u8> {
        self.view.iter().map(|v| v.display).collect()
    }

    fn displays_msg(&self) -> HostMsg {
        HostMsg::Displays {
            displays: self.displays.clone(),
            current: self.current(),
            shown: self.shown(),
        }
    }

    /// 改看 `view`（[`resolve_view`] 过的）：换了显示器的那几路停掉现在的编码管线、重新开始（新管线从关键帧开始，
    /// 旧的编码帧不能夹在中间），只是大小变了的更新画质，不再看的停掉。返回看的显示器变没变
    async fn apply_view(&mut self, view: Vec<StreamView>) -> bool {
        let old = std::mem::replace(&mut self.view, view);
        let moved = old.len() != self.view.len()
            || old
                .iter()
                .zip(&self.view)
                .any(|(a, b)| a.display != b.display);
        if moved {
            // 按着的鼠标键、按键不要带到另一个显示器上
            self.injector.release_all();
            for (stream, (was, now)) in old.iter().zip(&self.view).enumerate() {
                if was.display != now.display
                    && let Some(p) = self.pipelines[stream].take()
                {
                    p.stop().await;
                }
            }
            info!(session_id = self.session_id, view = ?self.view, "showing displays");
        }
        #[cfg(any(target_os = "macos", windows))]
        if let Some(lease) = &self.cursor_pos_lease {
            lease.set_watched(self.shown());
        }
        self.sync_video().await;
        moved
    }

    /// 选屏和视频订阅分开：暂停期间仍跟踪显示器和尺寸变化，但不启动采集。
    /// 握手、更新画质、切屏、MCP 视频开关和恢复共用这里，恢复时每一路都按最新设置从关键帧开始。
    async fn sync_video(&mut self) {
        let active = if !self.video_enabled || self.settings.video_paused {
            0
        } else {
            self.view.len()
        };
        self.cursor.lock().unwrap().set_streams(active);
        for slot in &mut self.pipelines[active..] {
            Pipeline::suspend(slot).await;
        }
        for stream in 0..active {
            let settings = self.stream_settings(stream);
            if let Some(p) = &self.pipelines[stream] {
                p.update_settings(settings);
            } else {
                self.pipelines[stream] = Some(Pipeline::start(pipeline::Config {
                    stream: stream as u8,
                    display: capture::Source::Display(self.view[stream].display),
                    settings,
                    video: self.video[stream].clone(),
                    out: self.out.clone(),
                    flow: self
                        .flows
                        .get(stream as u8)
                        .expect("one per stream")
                        .clone(),
                    cursor: self.cursor.clone(),
                }));
            }
        }
    }

    /// 每一路画面对应的显示器（鼠标坐标按它换算）；列不出显示器时是一个占位的
    fn stream_displays(&self) -> Vec<DisplayInfo> {
        let ds: Vec<DisplayInfo> = self
            .view
            .iter()
            .filter_map(|v| self.displays.get(v.display as usize).cloned())
            .collect();
        if ds.is_empty() {
            vec![fallback_display()]
        } else {
            ds
        }
    }

    fn subscribe_audio(&mut self) -> Result<()> {
        let s = audio::subscribe(self.audio.clone());
        // 别的会话已经在采集、并且正打不开：马上告诉这个控制端
        if let Some(detail) = s.failure() {
            self.out.send(&notice(Notice::AudioFailed { detail }))?;
        }
        self.sound = Some(s);
        Ok(())
    }
}

impl Platform for Desktop {
    type Event = Tick;

    /// 画面确认直接交给那一路画面的在途控制（读任务里调用，不等这里换显示器、重建管线）
    fn acks(&self) -> Arc<dyn Acks> {
        self.flows.clone()
    }

    /// 控制端麦克风的声音（读任务里调用）：打开了麦克风才交给播放线程。
    /// macOS 可能在会话建立后动态安装 HAL 驱动，因此惰性短路始终绑定 `MicInput`（无租约时 `packet()` 直接丢弃）。
    fn mic(&self) -> Option<Arc<dyn MicSink>> {
        self.mic.sink_with(mic::supported)
    }

    async fn start(&mut self, start: Start) -> Result<()> {
        let start_max_short = start.view.first().map_or(1080u32, |v| u32::from(v.max_short));
        self.start_max_short = start_max_short;
        let allow_headless_on_start = !self.is_mcp;
        let sid = self.session_id;
        #[cfg(target_os = "macos")]
        let (wake_guard, displays, headless_lease, codecs, chroma_444, env_notice, mac) =
            tokio::task::spawn_blocking(move || {
                let mut guard = super::macos::DisplayWakeGuard::acquire();
                let mut displays = super::macos::wait_for_displays(&mut guard);
                let mut lease = None;
                if displays.is_empty()
                    && allow_headless_on_start
                    && super::vdisplay::is_supported()
                {
                    match super::vdisplay::acquire_headless(sid, start_max_short) {
                        Ok(l) => {
                            lease = Some(l);
                            guard.pulse();
                            displays = capture::displays();
                        }
                        Err(e) => {
                            tracing::warn!(session_id = sid, "headless virtual display fallback failed: {e}");
                        }
                    }
                }
                (
                    Some(guard),
                    displays,
                    lease,
                    super::encoder::available_codecs(),
                    super::encoder::supports_chroma_444(),
                    capture::environment_notice(),
                    crate::wol::detect_primary_mac(),
                )
            })
            .await
            .unwrap_or_default();
        #[cfg(target_os = "macos")]
        {
            self.wake_guard = wake_guard;
            self.headless_lease = headless_lease;
        }
        #[cfg(windows)]
        let (wake_guard, displays, headless_lease, codecs, chroma_444, env_notice, mac) =
            tokio::task::spawn_blocking(move || {
                let guard = super::desktop::DisplayWakeGuard::acquire();
                let mut displays = super::desktop::wait_for_displays(&guard);
                let mut lease = None;
                if displays.is_empty()
                    && allow_headless_on_start
                    && super::vdisplay::is_supported()
                {
                    match super::vdisplay::acquire_headless(sid, start_max_short) {
                        Ok(l) => {
                            lease = Some(l);
                            displays = capture::displays();
                        }
                        Err(e) => {
                            tracing::warn!(session_id = sid, "headless virtual display fallback failed: {e}");
                        }
                    }
                }
                (
                    Some(guard),
                    displays,
                    lease,
                    super::encoder::available_codecs(),
                    super::encoder::supports_chroma_444(),
                    capture::environment_notice(),
                    crate::wol::detect_primary_mac(),
                )
            })
            .await
            .unwrap_or_default();
        #[cfg(windows)]
        {
            self.wake_guard = wake_guard;
            self.headless_lease = headless_lease;
        }
        #[cfg(not(any(target_os = "macos", windows)))]
        let (displays, codecs, chroma_444, env_notice, mac) = tokio::task::spawn_blocking(|| {
            (
                capture::displays(),
                super::encoder::available_codecs(),
                super::encoder::supports_chroma_444(),
                capture::environment_notice(),
                crate::wol::detect_primary_mac(),
            )
        })
        .await
        .unwrap_or_default();
        #[cfg(not(any(target_os = "macos", windows)))]
        let _ = (allow_headless_on_start, sid);
        self.displays = displays;
        let view = resolve_view(&start.view, self.displays.len(), MAX_STREAMS);
        let (hostname, os) = crate::sysinfo::host_identity();
        info!(
            session_id = self.session_id,
            displays = self.displays.len(),
            ?view,
            "desktop session starting"
        );
        self.out.send(&HostMsg::Hello(HostHello {
            hostname,
            os,
            version: config::VERSION.to_string(),
            displays: self.displays.clone(),
            current_display: view.first().map_or(0, |v| v.display),
            codecs,
            platform: PLATFORM,
            // 桌面被控端只有鼠标键盘：不接收触摸，也没有手机那样的系统操作（快捷键由控制端发按键）
            touch: false,
            actions: Vec::new(),
            shown: view.iter().map(|v| v.display).collect(),
            // 每个显示器一路：采集、编码各是各的（硬件编码器同时开不了那么多时自己退回软件编码）
            streams: MAX_STREAMS,
            mac,
            chroma_444,
            stylus: cfg!(any(target_os = "macos", windows)),
            cursor_pos: cfg!(any(target_os = "macos", windows)),
        }))?;
        self.out.send(&HostMsg::McpReady { version: 4 })?;
        let mut vd_init = self.vdisplay.lock().unwrap().initial_reply();
        if vd_init.state == VirtualDisplayState::Off
            && let Some(saved) = crate::config::load_vdisplay_profile(&self.controller_id)
        {
            vd_init.width = saved.width;
            vd_init.height = saved.height;
            vd_init.hi_dpi = saved.hi_dpi;
        }
        self.out.send(&HostMsg::VirtualDisplay(vd_init))?;
        if self.displays.is_empty() {
            self.out.send(&notice(Notice::NoDisplays))?;
        }
        if let Some(n) = env_notice {
            self.out.send(&notice(n))?;
        }
        // 缺少系统权限（macOS）：告诉控制端为什么没有画面 / 不能操作；之后权限有变化时再发
        self.missing = super::missing_permissions();
        if self.missing != (false, false) {
            self.out.send(&notice(permission_notice(self.missing)))?;
        }
        // 开始时的画质和看哪几个显示器在握手里：编码器一开始就按它建，不用先建一个默认的、等设置到了再重建
        self.settings = start.settings;
        self.apply_view(view).await;
        #[cfg(any(target_os = "macos", windows))]
        if let Some(sender) = self.cursor_pos_sender.take() {
            self.cursor_pos_lease = Some(super::cursor::CursorPosLease::subscribe(
                sender,
                self.shown(),
            ));
        }
        if start.audio {
            self.subscribe_audio()?;
        }
        let status = mic::probe(self.session_id).await;
        self.send_mic(status)?;
        let privacy_snap = self.privacy.watch.borrow_and_update().clone();
        self.privacy.local_exit_seq = privacy_snap.local_exit_seq;
        self.send_privacy(privacy_snap)?;
        let mute_snap = self.host_mute.watch.borrow_and_update().clone();
        self.send_host_mute(mute_snap)?;
        let status = tokio::task::spawn_blocking(gamepad::probe)
            .await
            .unwrap_or_else(|_| gamepad::status());
        self.send_gamepad(status)?;
        Ok(())
    }

    /// 控制端确认了握手：是真的在连（重放的握手消息走不到这里），这时才在托盘里显示它
    fn confirmed(&mut self) {
        if let Some((ip, admitted)) = self.identity.take() {
            self.gate.admitted(self.session_id, ip, &admitted);
        }
        // 这个控制端的手柄（断线重连的：还插着的那几个）从现在起归这个会话
        self.gamepads.confirmed();
    }

    async fn request(&mut self, req: Request) -> Result<()> {
        match req {
            // 晚到太久的输入已经换成了"释放所有按键"。交给注入线程就返回：在这里等它注入完的话，
            // 这期间 Pong、画面的确认、本机用户的断开都处理不了（见 input::thread）
            Request::Input(mut events) => {
                if self.is_read_only() || (self.is_mcp && self.is_soft_interrupted()) {
                    events.retain(|e| matches!(e, InputEvent::GamepadRemoved { .. }));
                    if !events.is_empty() {
                        self.gamepads.handle(&events);
                    }
                    return Ok(());
                }
                if !self.is_mcp
                    && events
                        .iter()
                        .any(|e| !matches!(e, InputEvent::ReleaseAll))
                {
                    self.gate.record_remote_input(self.session_id);
                }
                // 手柄不经过注入线程（那里可能正慢慢地输入一长段文字），直接交给虚拟手柄；"释放所有按键"两边都要
                if gamepad::involves_gamepads(&events) {
                    self.gamepads.handle(&events);
                    events.retain(|e| {
                        !matches!(
                            e,
                            InputEvent::Gamepad { .. } | InputEvent::GamepadRemoved { .. }
                        )
                    });
                }
                if !events.is_empty() {
                    let ready = self.paste_barrier.filter(events);
                    if !ready.is_empty() {
                        let displays = self.stream_displays();
                        self.injector.handle(ready, &displays);
                    }
                }
            }
            Request::Settings(s) => {
                self.settings = s;
                self.sync_video().await;
            }
            // 控制端要的：那一路；被控端自己要的（直连断了）：每一路
            Request::Keyframe(Some((stream, after))) => {
                if let Some(Some(p)) = self.pipelines.get(stream as usize) {
                    p.request_keyframe(Some(after));
                }
            }
            Request::Keyframe(None) => {
                for p in self.pipelines.iter().flatten() {
                    p.request_keyframe(None);
                }
            }
            Request::View(view) => {
                let view = resolve_view(&view, self.displays.len(), MAX_STREAMS);
                if view != self.view && self.apply_view(view).await {
                    self.out.send(&self.displays_msg())?;
                }
            }
            Request::Application(_) | Request::CloseApplicationWindow(_) => {}
            Request::Clipboard(text) => {
                if !self.is_read_only() {
                    self.clip.apply(text);
                }
                self.flush_paste_barrier();
            }
            // 控制端复制了文件：放进本机剪贴板，粘贴时才取（见 crate::clipfiles）
            Request::ClipboardFiles(offer) => {
                if self.is_read_only() {
                    offer.ready();
                } else {
                    self.clip.apply_files(offer);
                }
                self.flush_paste_barrier();
            }
            Request::ClipboardImage(offer) => {
                if !self.is_read_only() {
                    self.clip.apply_image(offer);
                }
                self.flush_paste_barrier();
            }
            Request::ClipSyncBegin(seq) => {
                if !self.is_read_only() {
                    self.paste_barrier.arm(seq, tokio::time::Instant::now());
                }
            }
            Request::Audio(enabled) => {
                if !enabled {
                    self.sound = None;
                } else if self.sound.is_none() {
                    self.subscribe_audio()?;
                }
            }
            Request::Mic(enabled) => {
                if enabled && self.is_read_only() {
                    return Ok(());
                }
                self.mic.wanted = enabled;
                if self.mic.is_setting_up() {
                    if !enabled {
                        self.mic.lease = None;
                    }
                    return Ok(());
                }
                if enabled && self.mic.lease.is_none() {
                    self.open_mic()?;
                } else if !enabled {
                    // 放开设备，别的会话就能用了
                    self.mic.lease = None;
                    let status = mic::probe(self.session_id).await;
                    self.send_mic(status)?;
                }
            }
            Request::SetupMicDriver => {
                if self.is_read_only() {
                    return Ok(());
                }
                #[cfg(target_os = "macos")]
                if !self.mic.is_setting_up() {
                    // 先释放本会话活跃的 CATap / HAL 租约（不清除 wanted），无需用户手动先关麦再点升级。
                    self.mic.lease = None;
                    let _ = self.mic.owner.borrow_and_update();
                    self.mic.sent = None;
                    self.send_mic((MicState::Preparing, None))?;
                    self.mic.setup = Some(tokio::task::spawn_blocking(mic::setup_driver));
                }
            }
            Request::Privacy(enabled) => {
                if enabled && self.is_read_only() {
                    return Ok(());
                }
                // 不在会话串行请求循环里等系统黑屏/SCK 过滤器操作，确保键鼠输入零阻塞；
                // 请求开启时先记租约，避免切换未完成时断开漏清理
                if enabled {
                    self.privacy.lease.set_active(true);
                }
                self.privacy.worker.set(enabled);
            }
            Request::Power(action) => {
                if self.is_read_only() {
                    return Ok(());
                }
                if let Err(e) = std::thread::Builder::new()
                    .name("airhand-host-power".into())
                    .spawn(move || super::power::execute(action))
                {
                    warn!(
                        session_id = self.session_id,
                        ?action,
                        "can't spawn power action thread: {e}"
                    );
                }
            }
            Request::LockOnDisconnect(enabled) => {
                if enabled && self.is_read_only() {
                    return Ok(());
                }
                info!(
                    session_id = self.session_id,
                    enabled, "lock on disconnect updated"
                );
                self.lock_on_disconnect = enabled;
            }
            Request::HostMute(enabled) => {
                if enabled && self.is_read_only() {
                    return Ok(());
                }
                // 不阻塞请求循环：即便 CoreAudio / 虚拟声卡驱动耗时或弹系统授权框，键鼠输入仍可正常操作
                if enabled {
                    self.host_mute.lease.set_active(true);
                } else {
                    #[cfg(target_os = "macos")]
                    {
                        self.host_mute.retry_on_unlock = false;
                    }
                }
                self.host_mute.worker.set(enabled);
            }
            Request::SetVideoEnabled(enabled) => {
                if self.video_enabled != enabled {
                    self.video_enabled = enabled;
                    self.sync_video().await;
                }
            }
            Request::CaptureScreenshot(req) => {
                let current = self.current();
                let displays = self.displays.clone();
                let worker = self.shots.get_or_insert_with(|| {
                    super::automation::ScreenshotWorker::spawn(self.session_id, self.out.clone())
                });
                worker.request(req, displays, current);
            }
            Request::QuerySystemStatus(req_id) => {
                let (human_controllers, remote_human_idle_ms) =
                    self.gate.co_control_snapshot(self.session_id);
                let out = self.out.clone();
                tokio::task::spawn_blocking(move || {
                    let status = super::automation::desktop_state::query(
                        req_id,
                        human_controllers,
                        remote_human_idle_ms,
                    );
                    let stop = std::sync::atomic::AtomicBool::new(false);
                    let _ = super::automation::send_reply(&out, &stop, &HostMsg::SystemStatus(status));
                });
            }
            Request::ListWindows(req_id) => {
                let out = self.out.clone();
                tokio::task::spawn_blocking(move || {
                    let (windows, error) = super::automation::windows_ui::list();
                    let stop = std::sync::atomic::AtomicBool::new(false);
                    let _ = super::automation::send_reply(
                        &out,
                        &stop,
                        &HostMsg::WindowsList {
                            req_id,
                            windows,
                            error,
                        },
                    );
                });
            }
            Request::FocusWindow { req_id, hwnd } => {
                if self.is_read_only() {
                    let _ = self.out.send(&HostMsg::FocusWindowResult {
                        req_id,
                        ok: false,
                        detail: Some("session is in read_only observation mode".into()),
                    });
                    return Ok(());
                }
                let out = self.out.clone();
                tokio::task::spawn_blocking(move || {
                    let (ok, detail) = super::automation::windows_ui::focus(hwnd);
                    let stop = std::sync::atomic::AtomicBool::new(false);
                    let _ = super::automation::send_reply(
                        &out,
                        &stop,
                        &HostMsg::FocusWindowResult { req_id, ok, detail },
                    );
                });
            }
            Request::ReadClipboard(req_id) => {
                let (human_controllers, remote_human_idle_ms) =
                    self.gate.co_control_snapshot(self.session_id);
                let out = self.out.clone();
                tokio::task::spawn_blocking(move || {
                    let status = super::automation::desktop_state::query(
                        0,
                        human_controllers,
                        remote_human_idle_ms,
                    );
                    let (kind, text, error, image_dims) = if status.locked {
                        (
                            airhand_proto::session::ClipboardKind::Empty,
                            None,
                            Some("desktop is locked".into()),
                            None,
                        )
                    } else {
                        clipboard::inspect_for_mcp()
                    };
                    let stop = std::sync::atomic::AtomicBool::new(false);
                    let _ = super::automation::send_reply(
                        &out,
                        &stop,
                        &HostMsg::ClipboardContent {
                            req_id,
                            text,
                            error,
                            kind,
                            image_dims,
                        },
                    );
                });
            }
            Request::SetMcpSession {
                read_only,
                clear_emergency,
            } => {
                self.is_mcp = true;
                self.mcp_mode_confirmed = true;
                if read_only {
                    self.mcp_read_only = true;
                    self.release_writable_leases().await?;
                } else {
                    if self.emergency_stopped {
                        if clear_emergency {
                            info!(
                                session_id = self.session_id,
                                "MCP emergency stop explicitly cleared by controller"
                            );
                            self.emergency_stopped = false;
                            // 人工显式恢复后重新订阅广播，丢弃恢复前的历史陈旧 DoubleEsc
                            self.guard_rx = super::automation::guard::subscribe();
                        } else {
                            self.mcp_read_only = true;
                            self.guard_lease = None;
                            self.gate.set_mcp_session(self.session_id, true);
                            let _ = self.out.send(&HostMsg::McpInterrupt {
                                reason: McpInterruptReason::DoubleEsc,
                                seq: 0,
                                read_only_engaged: true,
                            });
                            return Ok(());
                        }
                    }
                    if !clear_emergency
                        && self.guard_lease.is_some()
                        && self.drain_guard_rx().await?
                    {
                        return Ok(());
                    }
                    self.mcp_read_only = false;
                    self.soft_interrupted_until = None;
                    self.gate.set_mcp_session(self.session_id, false);
                    if !self.view_only {
                        self.arm_guard_lease();
                    }
                    if self.displays.is_empty()
                        && self.headless_lease.is_none()
                        && !self.view_only
                        && super::vdisplay::is_supported()
                    {
                        let sid = self.session_id;
                        let max_short = self.start_max_short;
                        let (lease, now) = tokio::task::spawn_blocking(move || {
                            match super::vdisplay::acquire_headless(sid, max_short) {
                                Ok(l) => (Some(l), capture::displays()),
                                Err(e) => {
                                    tracing::warn!(session_id = sid, "MCP headless virtual display fallback failed: {e}");
                                    (None, Vec::new())
                                }
                            }
                        })
                        .await
                        .unwrap_or((None, Vec::new()));
                        self.headless_lease = lease;
                        if !now.is_empty() && now != self.displays {
                            let next = follow_view(&self.displays, &self.view, &now);
                            self.displays = now;
                            self.apply_view(next).await;
                            self.out.send(&self.displays_msg())?;
                            privacy::sync_displays_async();
                        }
                    }
                }
            }
            Request::Annotate(req) => {
                if self.is_read_only() && !req.items.is_empty() {
                    let _ = self.out.send(&HostMsg::AnnotateResult {
                        req_id: req.req_id,
                        ok: false,
                        detail: Some("session is in read_only / emergency-stopped mode".into()),
                    });
                    return Ok(());
                }
                let sid = self.session_id;
                let displays = self.displays.clone();
                let out = self.out.clone();
                let req_id = req.req_id;
                tokio::task::spawn_blocking(move || {
                    let (ok, detail) =
                        match super::automation::overlay::apply(sid, &req, &displays) {
                            Ok(()) => (true, None),
                            Err(e) => (false, Some(e)),
                        };
                    let stop = std::sync::atomic::AtomicBool::new(false);
                    let _ = super::automation::send_reply(
                        &out,
                        &stop,
                        &HostMsg::AnnotateResult { req_id, ok, detail },
                    );
                });
            }
            Request::QueryUiTree(req) => {
                let displays = self.displays.clone();
                let out = self.out.clone();
                tokio::task::spawn_blocking(move || {
                    let reply = super::automation::ui_tree::query(&req, &displays);
                    let stop = std::sync::atomic::AtomicBool::new(false);
                    let _ = super::automation::send_reply(&out, &stop, &HostMsg::UiTree(reply));
                });
            }
            Request::TransientClipboard(text) => {
                if !self.is_read_only() && !(self.is_mcp && self.is_soft_interrupted()) {
                    clipboard::apply_transient_mcp(text);
                }
            }
            Request::SetViewOnly(view_only) => {
                self.view_only = view_only;
                if view_only {
                    self.guard_lease = None;
                    self.release_headless_lease_async().await;
                    self.injector.abort_and_release_all();
                    self.gamepads.handle(&[InputEvent::ReleaseAll]);
                    let sid = self.session_id;
                    let _ = tokio::task::spawn_blocking(move || {
                        super::automation::overlay::clear_session(sid);
                    })
                    .await;
                    self.terms.clear();
                    self.tunnels.close();
                    if self.mic.wanted || self.mic.lease.is_some() {
                        self.mic.wanted = false;
                        self.mic.lease = None;
                        let status = mic::probe(self.session_id).await;
                        self.send_mic(status)?;
                    }
                } else if self.is_mcp && !self.is_read_only() {
                    self.arm_guard_lease();
                }
            }
            Request::VirtualDisplay(mut req) => {
                if self.is_read_only()
                    && (req.enabled || req.keep_warm.is_some() || req.placement.is_some())
                {
                    self.out.send(&HostMsg::VirtualDisplay(VirtualDisplayReply {
                        state: VirtualDisplayState::Failed,
                        display_index: None,
                        width: req.width,
                        height: req.height,
                        hi_dpi: req.hi_dpi,
                        detail: Some("session is in view-only / read-only mode".into()),
                        refresh_hz: None,
                    }))?;
                    return Ok(());
                }
                let controller_id = self.controller_id.clone();
                let vd = self.vdisplay.clone();
                let (reply, now) = tokio::task::spawn_blocking(move || {
                    let saved_profile = crate::config::load_vdisplay_profile(&controller_id);
                    if req.enabled
                        && (req.width == 0 || req.height == 0)
                        && let Some(saved) = saved_profile.as_ref()
                    {
                        req.width = saved.width;
                        req.height = saved.height;
                        req.hi_dpi = saved.hi_dpi;
                        if req.refresh_hz == 0 {
                            req.refresh_hz = saved.refresh_hz;
                        }
                    }
                    let mut reply = vd.lock().unwrap().configure(&req);
                    let now = capture::displays();
                    if reply.state == VirtualDisplayState::Active && !now.is_empty() {
                        let resolved = vd.lock().unwrap().display_index_in(&now);
                        reply = reconcile_configure_reply(reply, true, resolved);
                    }
                    vd.lock().unwrap().record_reported(&reply);
                    if let Some(profile) = profile_to_persist(
                        cfg!(windows),
                        &req,
                        saved_profile.as_ref(),
                        &reply,
                    ) {
                        let _ = crate::config::save_vdisplay_profile(&controller_id, profile);
                    } else if reply.state == VirtualDisplayState::Off
                        && reply.width == 0
                        && let Some(saved) = saved_profile.as_ref()
                    {
                        reply.width = saved.width;
                        reply.height = saved.height;
                        reply.hi_dpi = saved.hi_dpi;
                    }
                    (reply, now)
                })
                .await
                .unwrap_or_else(|_| {
                    (
                        VirtualDisplayReply {
                            state: VirtualDisplayState::Failed,
                            display_index: None,
                            width: 0,
                            height: 0,
                            hi_dpi: false,
                            detail: Some("virtual display worker panicked".into()),
                            refresh_hz: None,
                        },
                        Vec::new(),
                    )
                });
                if !now.is_empty() && now != self.displays {
                    #[cfg(target_os = "macos")]
                    super::macos::note_display_topology_changed();
                    let next = follow_view(&self.displays, &self.view, &now);
                    self.displays = now;
                    self.apply_view(next).await;
                    #[cfg(any(target_os = "macos", windows))]
                    if let Some(lease) = &self.cursor_pos_lease {
                        lease.refresh_displays();
                    }
                    self.out.send(&self.displays_msg())?;
                    privacy::sync_displays_async();
                }
                self.out.send(&HostMsg::VirtualDisplay(reply))?;
            }
            Request::Term(msg) => {
                let ro = self.is_read_only();
                self.terms.handle(msg, ro);
            }
            Request::Tunnel(msg) => {
                if self.is_read_only() {
                    if let TunnelCtrlMsg::Open { conn_id, .. } = msg {
                        let _ = self.out.send(&HostMsg::Tunnel(Some(TunnelHostMsg::Opened {
                            conn_id,
                            ok: false,
                            detail: Some("session is in view-only / read-only mode".into()),
                        })));
                    }
                    return Ok(());
                }
                self.tunnels.handle(msg);
            }
            Request::Fs(msg) => {
                let ro = self.is_read_only();
                let out = self.out.clone();
                let fs_mgr = self.fs_mgr.clone();
                tokio::task::spawn_blocking(move || {
                    let reply = fs_mgr.execute(msg, ro);
                    let stop = std::sync::atomic::AtomicBool::new(false);
                    let _ = super::automation::send_reply(&out, &stop, &HostMsg::Fs(Some(reply)));
                });
            }
            Request::HostInternalDisplay(enabled) => {
                if self.is_read_only() && enabled {
                    return Ok(());
                }
                let changed = tokio::task::spawn_blocking(move || {
                    crate::display_topo::set_host_internal_only(enabled)
                })
                .await
                .unwrap_or(false);
                if enabled {
                    if changed {
                        self.host_internal_active = true;
                    }
                } else {
                    self.host_internal_active = false;
                }
                if changed {
                    let now = tokio::task::spawn_blocking(capture::displays)
                        .await
                        .unwrap_or_default();
                    if !now.is_empty() && now != self.displays {
                        let vd_update = if self.vdisplay.lock().unwrap().needs_topology_check() {
                            let vd = self.vdisplay.clone();
                            let now_for_vd = now.clone();
                            tokio::task::spawn_blocking(move || {
                                vd.lock().unwrap().reconcile_topology(&now_for_vd)
                            })
                            .await
                            .unwrap_or(None)
                        } else {
                            None
                        };
                        let next = follow_view(&self.displays, &self.view, &now);
                        self.displays = now;
                        self.apply_view(next).await;
                        #[cfg(any(target_os = "macos", windows))]
                        if let Some(lease) = &self.cursor_pos_lease {
                            lease.refresh_displays();
                        }
                        self.out.send(&self.displays_msg())?;
                        if let Some(reply) = vd_update {
                            self.out.send(&HostMsg::VirtualDisplay(reply))?;
                        }
                    }
                }
            }
        }
        Ok(())
    }

    async fn next_event(&mut self) -> Tick {
        let guard_active = self.is_mcp && !self.is_read_only() && self.guard_lease.is_some();
        tokio::select! {
            _ = self.clip_tick.tick() => Tick::Clipboard,
            // 声音采集打不开 / 恢复了（只在控制端开着声音时）
            failure = audio_failure(&mut self.sound) => Tick::Audio(failure),
            _ = self.permission_tick.tick() => Tick::Permissions,
            _ = self.display_tick.tick() => Tick::Displays,
            Ok(()) = self.arrangement_changes.changed() => {
                let _ = *self.arrangement_changes.borrow_and_update();
                Tick::Displays
            }
            status = mic_changed(&mut self.mic.lease) => Tick::Mic(status),
            res = mic_setup_done(&mut self.mic.setup) => Tick::MicSetupDone(res),
            // 只关心别的会话放开了麦克风：自己打开、放开的时候不在等
            _ = self.mic.owner.changed(), if self.mic.waiting() => Tick::MicCheck,
            _ = self.mic.tick.tick(), if self.mic.missing() => Tick::MicCheck,
            snap = privacy_changed(&mut self.privacy.watch) => Tick::Privacy(snap),
            (enabled, snap) = self.privacy.worker.next_done() => Tick::PrivacyDone(enabled, snap),
            snap = host_mute_changed(&mut self.host_mute.watch) => Tick::HostMute(snap),
            (enabled, snap) = self.host_mute.worker.next_done() => Tick::HostMuteDone(enabled, snap),
            Ok(()) = self.gamepad_changes.changed() => Tick::Gamepad,
            _ = self.gamepad_tick.tick(), if self.gamepad_sent.as_ref().is_some_and(gamepad::missing) => {
                Tick::GamepadCheck
            }
            ev = guard_interrupt(&mut self.guard_rx, guard_active) => Tick::GuardInterrupt(ev),
            () = wait_paste_barrier(self.paste_barrier.deadline()) => Tick::PasteBarrierTimeout,
            () = tcc_prompt_detected(&mut self.tcc_prompt_rx) => Tick::ProtectedSystemPrompt,
        }
    }

    async fn event(&mut self, tick: Tick) -> Result<()> {
        let session_id = self.session_id;
        match tick {
            Tick::Clipboard => match self.clip.poll() {
                // 走大块通道：1 MiB 的剪贴板不挡控制消息。网络慢、前面排满了就丢掉这一次
                Some(Clip::Text(text)) => {
                    if let Some(f) = &self.files {
                        f.withdraw();
                    }
                    if let Err(e) = self.out.send(&HostMsg::Clipboard { text }) {
                        warn!(session_id, "dropped a clipboard update: {e:#}");
                    }
                }
                // 本机复制了文件：只发清单，控制端粘贴时才来取。MCP 会话不主动订阅本机文件或图片广播。
                Some(Clip::Files(paths)) if !self.is_mcp => {
                    if let Some(f) = self.files.clone()
                        && let Some(provider) = super::clip_provider(paths).await
                    {
                        f.offer(provider);
                    }
                }
                Some(Clip::Image {
                    png, width, height, ..
                }) if !self.is_mcp => {
                    if let Some(f) = &self.files {
                        f.offer_image(png, width, height);
                    }
                }
                Some(Clip::Files(_)) | Some(Clip::Image { .. }) | None => {}
            },
            Tick::Audio(failure) => {
                self.out.send(&notice(match failure {
                    Some(detail) => Notice::AudioFailed { detail },
                    None => Notice::AudioRecovered,
                }))?;
            }
            // 例如本机用户在会话中途打开了"辅助功能"：更新（两项都授予时撤下）控制端的提示
            Tick::Permissions => {
                let now = super::missing_permissions();
                if now != self.missing {
                    info!(
                        session_id,
                        screen = !now.0,
                        input = !now.1,
                        "permissions changed"
                    );
                    self.missing = now;
                    self.out.send(&notice(permission_notice(now)))?;
                }
                #[cfg(target_os = "macos")]
                if self.host_mute.retry_on_unlock
                    && self.host_mute.worker.latest() == Some(true)
                    && !super::macos::is_screen_locked()
                {
                    self.host_mute.retry_on_unlock = false;
                    self.host_mute.lease.set_active(true);
                    self.host_mute.worker.set(true);
                }
            }
            // 显示器变了：鼠标坐标是按这里的列表换算的，旧列表会让点击落到别的位置
            // （例如把显示器转成竖屏后宽高对调）。更新列表并告诉控制端；采集线程自己会重新打开。
            // 正在看的显示器换了序号就跟着它走，被拔掉了就改看主显示器
            Tick::Displays => {
                #[cfg(target_os = "macos")]
                if self.displays.is_empty()
                    && let Some(guard) = self.wake_guard.as_mut()
                {
                    guard.pulse();
                }
                #[cfg(windows)]
                if self.displays.is_empty()
                    && let Some(guard) = self.wake_guard.as_ref()
                {
                    guard.pulse();
                }
                // 若正在使用无头兜底虚拟主屏，且检测到真实物理显示器已重新上线（开盖/插上外接屏），
                // 立即卸载无头兜底屏并重新枚举真实物理显示器。
                let released_headless = tokio::task::spawn_blocking(|| {
                    if super::vdisplay::is_headless_mounted()
                        && super::vdisplay::has_active_physical_display()
                    {
                        super::vdisplay::release_headless_all()
                    } else {
                        false
                    }
                })
                .await
                .unwrap_or(false);
                if released_headless {
                    self.headless_lease = None;
                }
                let mut now = tokio::task::spawn_blocking(capture::displays)
                    .await
                    .unwrap_or_default();
                if now.is_empty() {
                    self.empty_display_ticks = self.empty_display_ticks.saturating_add(1);
                    if self.empty_display_ticks >= 2
                        && !self.is_read_only()
                        && (!self.is_mcp || self.mcp_mode_confirmed)
                        && self.headless_lease.is_none()
                        && super::vdisplay::is_supported()
                    {
                        let sid = self.session_id;
                        let max_short = self.start_max_short;
                        let (lease, refreshed) = tokio::task::spawn_blocking(move || {
                            match super::vdisplay::acquire_headless(sid, max_short) {
                                Ok(l) => (Some(l), capture::displays()),
                                Err(e) => {
                                    tracing::warn!(session_id = sid, "mid-session headless virtual display fallback failed: {e}");
                                    (None, Vec::new())
                                }
                            }
                        })
                        .await
                        .unwrap_or((None, Vec::new()));
                        self.headless_lease = lease;
                        now = refreshed;
                    }
                } else {
                    self.empty_display_ticks = 0;
                }
                // 列不出来（例如切换显示模式的瞬间）时保留原来的列表
                if !now.is_empty() && now != self.displays {
                    let vd_update = if self.vdisplay.lock().unwrap().needs_topology_check() {
                        let vd = self.vdisplay.clone();
                        let now_for_vd = now.clone();
                        tokio::task::spawn_blocking(move || {
                            vd.lock().unwrap().reconcile_topology(&now_for_vd)
                        })
                        .await
                        .unwrap_or(None)
                    } else {
                        None
                    };
                    #[cfg(target_os = "macos")]
                    super::macos::note_display_topology_changed();
                    let next = follow_view(&self.displays, &self.view, &now);
                    info!(session_id, ?now, view = ?next, "displays changed");
                    self.displays = now;
                    // 序号没变的那几路接着编：采集线程自己会重新打开（旋转、改分辨率……）
                    self.apply_view(next).await;
                    #[cfg(any(target_os = "macos", windows))]
                    if let Some(lease) = &self.cursor_pos_lease {
                        lease.refresh_displays();
                    }
                    // 只留最新的一个（见 airhand_link::host::queue）
                    self.out.send(&self.displays_msg())?;
                    if let Some(reply) = vd_update {
                        self.out.send(&HostMsg::VirtualDisplay(reply))?;
                    }
                    privacy::sync_displays_async();
                }
            }
            Tick::Mic(status) => self.send_mic(status)?,
            // 能用了的话：控制端一直想开着就打开，不然告诉它现在能开了
            Tick::MicCheck => {
                if self.mic.wanted && !self.is_read_only() {
                    self.open_mic()?;
                } else {
                    let status = mic::probe(self.session_id).await;
                    self.send_mic(status)?;
                }
            }
            Tick::MicSetupDone(res) => {
                let _ = self.mic.owner.borrow_and_update();
                self.mic.sent = None;
                match res {
                    Ok(()) => {
                        if self.mic.wanted && !self.is_read_only() {
                            self.open_mic()?;
                        } else {
                            let status = mic::probe(self.session_id).await;
                            self.send_mic(status)?;
                        }
                    }
                    Err(err) => {
                        let detail = capture::wire_detail(&err);
                        warn!(session_id, %detail, "remote macOS mic driver setup failed");
                        self.send_mic((MicState::SetupFailed, Some(detail)))?;
                        if self.mic.wanted && !self.is_read_only() {
                            // 用户原本开着麦时自动回退重开兼容模式，绝不因取消授权或安装失败卡死会话语音。
                            self.open_mic()?;
                        }
                    }
                }
            }
            Tick::Privacy(snap) => self.send_privacy(snap)?,
            Tick::PrivacyDone(enabled, snap) => {
                if self.privacy.worker.latest() == Some(enabled) {
                    self.privacy
                        .lease
                        .set_active(enabled && snap.state == PrivacyState::On);
                }
                if enabled && snap.state == PrivacyState::Failed {
                    // 允许控制端重试失败时再次收到提示
                    self.privacy.sent = None;
                }
                self.send_privacy(snap)?;
            }
            Tick::HostMute(snap) => self.send_host_mute(snap)?,
            Tick::HostMuteDone(enabled, snap) => {
                if self.host_mute.worker.latest() == Some(enabled) {
                    self.host_mute
                        .lease
                        .set_active(enabled && snap.state == HostMuteState::On);
                }
                #[cfg(target_os = "macos")]
                {
                    self.host_mute.retry_on_unlock = enabled
                        && snap.state == HostMuteState::Off
                        && self.host_mute.worker.latest() == Some(true)
                        && super::macos::is_screen_locked();
                }
                if enabled
                    && matches!(
                        snap.state,
                        HostMuteState::Failed | HostMuteState::NeedsVirtualAudio
                    )
                {
                    // 允许控制端再次重试时重新收到最新状态
                    self.host_mute.sent = None;
                }
                self.send_host_mute(snap)?;
            }
            Tick::Gamepad => {
                let status = self.gamepad_changes.borrow_and_update().clone();
                self.send_gamepad(status)?;
            }
            // 装好了驱动的话，状态随之变成能接（Tick::Gamepad 再告诉控制端）
            Tick::GamepadCheck => {
                let _ = tokio::task::spawn_blocking(gamepad::probe).await;
            }
            Tick::GuardInterrupt(ev) => {
                if !self.is_mcp || self.is_read_only() {
                    return Ok(());
                }
                if ev.reason == McpInterruptReason::DoubleEsc {
                    self.engage_emergency_stop(ev.seq).await?;
                } else {
                    self.soft_interrupted_until =
                        Some(std::time::Instant::now() + Duration::from_millis(1_500));
                    self.injector.abort_and_release_all();
                    self.gamepads.handle(&[InputEvent::ReleaseAll]);
                    let _ = self.out.send(&HostMsg::McpInterrupt {
                        reason: ev.reason,
                        seq: ev.seq,
                        read_only_engaged: false,
                    });
                }
            }
            Tick::PasteBarrierTimeout => {
                self.flush_paste_barrier();
            }
            Tick::ProtectedSystemPrompt => {
                self.out.send(&notice(Notice::ProtectedSystemPrompt))?;
            }
        }
        Ok(())
    }

    /// 在看的任何一路画面很久没有确认了
    fn video_stalled(&self) -> bool {
        self.pipelines
            .iter()
            .enumerate()
            .filter(|(_, p)| p.is_some())
            .any(|(stream, _)| {
                self.flows
                    .get(stream as u8)
                    .is_some_and(|f| f.ack_stalled())
            })
    }

    async fn stop(mut self) {
        #[cfg(target_os = "macos")]
        {
            self.cursor_pos_lease = None;
        }
        self.guard_lease = None;
        self.injector.abort_and_release_all();
        self.injector.cancel();
        let sid = self.session_id;
        let _ = tokio::task::spawn_blocking(move || {
            super::automation::overlay::clear_session(sid);
        })
        .await;
        self.terms.clear();
        self.tunnels.close();
        self.privacy.worker.cancel();
        self.host_mute.worker.cancel();
        // 先停掉还拿着画面 / 声音发送端的东西，写任务才能把排着队的（例如 Bye）发完
        for p in self.pipelines.iter_mut().filter_map(Option::take) {
            p.stop().await;
        }
        if let Some(shots) = self.shots.take() {
            shots.stop().await;
        }
        self.sound = None;
        self.mic.lease = None;

        let should_lock = std::mem::take(&mut self.lock_on_disconnect);
        let has_privacy = if self.privacy.lease.set_active(false) {
            self.privacy.lease.set_active(true);
            true
        } else {
            false
        };
        let session_id = self.session_id;
        let privacy_lease = &mut self.privacy.lease;
        let host_mute_lease = &mut self.host_mute.lease;
        let vdisplay = &self.vdisplay;
        let headless_lease = &mut self.headless_lease;
        #[cfg(any(target_os = "macos", windows))]
        let wake_guard = &mut self.wake_guard;
        let host_internal_active = &mut self.host_internal_active;

        teardown_privacy_and_lock_async(
            should_lock,
            has_privacy,
            || async move {
                info!(session_id, "locking workstation on disconnect");
                let _ =
                    tokio::task::spawn_blocking(|| super::power::execute(PowerAction::Lock)).await;
            },
            || async {
                tokio::task::spawn_blocking(is_session_locked)
                    .await
                    .unwrap_or(false)
            },
            tokio::time::sleep,
            || async move {
                privacy_lease.release().await;
            },
            || async move {
                host_mute_lease.release().await;
                let vd = vdisplay.clone();
                let headless = headless_lease.take();
                let _ = tokio::task::spawn_blocking(move || {
                    vd.lock().unwrap_or_else(|e| e.into_inner()).clear();
                    drop(headless);
                })
                .await;
                #[cfg(any(target_os = "macos", windows))]
                {
                    *wake_guard = None;
                }
                if std::mem::take(host_internal_active) {
                    let _ = tokio::task::spawn_blocking(|| {
                        crate::display_topo::set_host_internal_only(false)
                    })
                    .await;
                }
            },
        )
        .await;
    }
}

impl Drop for Desktop {
    fn drop(&mut self) {
        self.guard_lease = None;
        super::automation::overlay::clear_session(self.session_id);
        self.gate.session_ended(self.session_id);
        let should_lock = std::mem::take(&mut self.lock_on_disconnect);
        let restore_host_internal = std::mem::take(&mut self.host_internal_active);
        if should_lock {
            let release_privacy = self.privacy.lease.set_active(false);
            let release_host_mute = self.host_mute.lease.set_active(false);
            let vdisplay = self.vdisplay.clone();
            let headless_lease = self.headless_lease.take();
            let session_id = self.session_id;
            info!(
                session_id,
                has_privacy = release_privacy,
                "locking workstation after unexpected session drop"
            );
            let spawn_res = std::thread::Builder::new()
                .name("airhand-host-lock-drop".into())
                .spawn(move || {
                    teardown_privacy_and_lock_sync(
                        true,
                        release_privacy,
                        || super::power::execute(PowerAction::Lock),
                        || {
                            wait_until_session_locked_bounded(LOCK_CONFIRM_BUDGET);
                            true
                        },
                        std::thread::sleep,
                        || {
                            privacy::set(session_id, false);
                        },
                        || {
                            if release_host_mute {
                                host_mute::set(session_id, false);
                            }
                            vdisplay.lock().unwrap_or_else(|e| e.into_inner()).clear();
                            drop(headless_lease);
                            if restore_host_internal {
                                crate::display_topo::set_host_internal_only(false);
                            }
                        },
                    );
                });
            if let Err(e) = spawn_res {
                warn!(session_id, "can't spawn disconnect-lock thread: {e}");
                let vdisplay_fb = self.vdisplay.clone();
                teardown_privacy_and_lock_sync(
                    true,
                    release_privacy,
                    || super::power::execute(PowerAction::Lock),
                    is_session_locked,
                    std::thread::sleep,
                    || {
                        if release_privacy {
                            privacy::set(session_id, false);
                        }
                    },
                    || {
                        if release_host_mute {
                            host_mute::set(session_id, false);
                        }
                        vdisplay_fb
                            .lock()
                            .unwrap_or_else(|e| e.into_inner())
                            .clear();
                        if restore_host_internal {
                            crate::display_topo::set_host_internal_only(false);
                        }
                    },
                );
            }
        } else if restore_host_internal {
            let _ = std::thread::Builder::new()
                .name("airhand-host-topo-restore".into())
                .spawn(|| {
                    crate::display_topo::set_host_internal_only(false);
                });
        }
    }
}

async fn guard_interrupt(
    rx: &mut tokio::sync::broadcast::Receiver<super::automation::guard::InterruptEvent>,
    active: bool,
) -> super::automation::guard::InterruptEvent {
    if !active {
        return std::future::pending().await;
    }
    loop {
        match rx.recv().await {
            Ok(ev) => return ev,
            Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => continue,
            Err(tokio::sync::broadcast::error::RecvError::Closed) => {
                return std::future::pending().await;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn d(index: u8, name: &str, x: i32, w: u32, h: u32) -> DisplayInfo {
        DisplayInfo {
            index,
            name: name.into(),
            x,
            y: 0,
            width: w,
            height: h,
            primary: index == 0,
        }
    }

    fn view(displays: &[u8]) -> Vec<StreamView> {
        displays.iter().copied().map(StreamView::display).collect()
    }

    #[test]
    fn follows_the_displays_being_shown() {
        let old = [
            d(0, "DISPLAY1", 0, 1920, 1080),
            d(1, "DISPLAY2", 1920, 1920, 1080),
        ];
        // 转成竖屏：序号不变
        let rotated = [
            d(0, "DISPLAY1", 0, 1920, 1080),
            d(1, "DISPLAY2", 1920, 1080, 1920),
        ];
        assert_eq!(follow_view(&old, &view(&[1]), &rotated), view(&[1]));
        // 在左边插了一个显示器，正在看的那个排到了后面；两个都在看时两路各跟各的
        let plugged = [
            d(0, "DISPLAY1", 0, 1920, 1080),
            d(1, "DISPLAY3", 1920, 1280, 1024),
            d(2, "DISPLAY2", 3200, 1920, 1080),
        ];
        assert_eq!(follow_view(&old, &view(&[1]), &plugged), view(&[2]));
        assert_eq!(follow_view(&old, &view(&[0, 1]), &plugged), view(&[0, 2]));
        // 每一路的大小跟着它走
        let sized = [
            StreamView::display(0),
            StreamView {
                display: 1,
                max_short: 720,
            },
        ];
        assert_eq!(
            follow_view(&old, &sized, &plugged),
            [
                StreamView::display(0),
                StreamView {
                    display: 2,
                    max_short: 720
                }
            ]
        );
        // 正在看的被拔掉了：只看它的时候改看主显示器，还看着别的显示器就不要这一路了
        assert_eq!(follow_view(&old, &view(&[1]), &old[..1]), view(&[0]));
        assert_eq!(follow_view(&old, &view(&[1, 0]), &old[..1]), view(&[0]));
        // 序号本来就不对
        assert_eq!(follow_view(&old, &view(&[7]), &old), view(&[0]));
    }

    /// Regression test (Codex v0.4.20 R3 P1 #1 + R4 P2 #3 + R5 P1 #1): exercises the ACTUAL
    /// production `Mic::sink_with` (called by `Desktop::mic`) and `Mic::waiting_with` (called by
    /// `Mic::waiting`) and proves macOS lazily short-circuits WITHOUT invoking `check_supported()`.
    #[test]
    fn macos_session_binds_mic_sink_and_watches_owner_even_when_unsupported_at_start() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        rt.block_on(async {
            let mut mic = Mic {
                input: Arc::new(MicInput::default()),
                wanted: false,
                lease: None,
                sent: Some(((MicState::Unsupported, None), None, false)),
                owner: mic::owner_changed(),
                tick: tokio::time::interval(Duration::from_secs(1)),
                setup: None,
            };
            let calls = AtomicUsize::new(0);
            let probe_false = || {
                calls.fetch_add(1, Ordering::Relaxed);
                false
            };
            if cfg!(target_os = "macos") {
                assert!(
                    mic.sink_with(probe_false).is_some(),
                    "macOS Desktop::mic() must bind MicInput even when supported() starts false"
                );
                assert!(
                    mic.waiting_with(probe_false),
                    "macOS Mic::waiting() must keep watching owner_changed() when supported() is false"
                );
                assert_eq!(
                    calls.load(Ordering::Relaxed),
                    0,
                    "macOS must lazily short-circuit without eagerly polling supported() during select/bind"
                );
                assert!(
                    !mic.missing(),
                    "Unsupported state must not spin the 1s missing-device poll timer"
                );
            } else {
                assert!(mic.sink_with(probe_false).is_none());
                assert!(!mic.waiting_with(probe_false));
                assert_eq!(calls.load(Ordering::Relaxed), 2);
            }
            assert!(mic.sink_with(|| true).is_some());
            assert!(mic.waiting_with(|| true));

            #[cfg(target_os = "macos")]
            {
                // In-flight setup must suppress waiting() so owner_changed() cannot prematurely
                // reopen MicLease before driver maintenance acquires WORKERS.
                mic.setup = Some(tokio::spawn(async { Ok(()) }));
                assert!(!mic.waiting());
                let _ = mic.setup.take().unwrap().await;

                // SetupFailed while !wanted stays sticky instead of spinning the 5s missing() poll.
                mic.sent = Some(((MicState::SetupFailed, Some("cancelled".into())), Some(MicDriverState::Outdated), true));
                mic.wanted = false;
                assert!(!mic.missing());
                mic.wanted = true;
                assert!(mic.missing());
            }
        });
    }

    #[test]
    fn paste_barrier_passes_pointer_immediately_and_flushes_keys_fifo() {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .build()
            .unwrap();
        rt.block_on(async {
            let mut b = PasteBarrier::default();
            let t0 = tokio::time::Instant::now();
            b.arm(1, t0);
            assert!(b.deadline().is_some());

            let mv = InputEvent::MouseMove {
                x: 0.5,
                y: 0.5,
                stream: 0,
                window_id: None,
            };
            let wheel = InputEvent::Wheel { dx: 0, dy: -120 };
            let k_down = InputEvent::Key {
                code: "KeyV".into(),
                down: true,
            };
            let k_up = InputEvent::Key {
                code: "KeyV".into(),
                down: false,
            };
            let imm = b.filter(vec![mv.clone(), k_down.clone(), wheel.clone(), k_up.clone()]);
            assert_eq!(imm, vec![mv, wheel], "pointer & wheel must bypass barrier at 0ms");

            let flushed = b.flush();
            assert_eq!(flushed, vec![k_down, k_up], "keys must flush in strict FIFO order");
            assert!(b.deadline().is_none());

            // Overflow cap safety: >64 deferred inputs auto-flush without dropping
            b.arm(2, t0);
            let burst: Vec<InputEvent> = (0..=PASTE_BARRIER_MAX_DEFERRED)
                .map(|i| InputEvent::Text {
                    text: format!("{i}"),
                })
                .collect();
            let auto_flushed = b.filter(burst.clone());
            assert_eq!(auto_flushed, burst);
            assert!(b.deadline().is_none());
        });
    }

    #[test]
    fn windows_vdisplay_profile_persists_logical_size_not_dpi_multiplied_reply() {
        let req = airhand_proto::tools::VirtualDisplayReq {
            enabled: true,
            width: 1194,
            height: 834,
            hi_dpi: true,
            refresh_hz: 60,
            keep_warm: None,
            placement: None,
        };
        let win_reply = VirtualDisplayReply {
            state: VirtualDisplayState::Active,
            display_index: Some(1),
            // 200% host DPI physical resolution
            width: 2388,
            height: 1668,
            hi_dpi: false,
            detail: None,
            refresh_hz: Some(60),
        };
        let saved = profile_to_persist(true, &req, None, &win_reply).unwrap();
        assert_eq!((saved.width, saved.height), (1194, 834));
        assert_eq!(saved.refresh_hz, 60);

        // When re-enabling with 0x0, keep the previous logical profile instead of saving 2388x1668.
        let zero_req = airhand_proto::tools::VirtualDisplayReq {
            width: 0,
            height: 0,
            refresh_hz: 0,
            ..req.clone()
        };
        let saved_from_prev = profile_to_persist(true, &zero_req, Some(&saved), &win_reply).unwrap();
        assert_eq!((saved_from_prev.width, saved_from_prev.height), (1194, 834));

        // 0x0 with no prior profile does not poison profile storage with physical DPI pixels.
        assert!(profile_to_persist(true, &zero_req, None, &win_reply).is_none());

        // On macOS, reply.width/height are already logical points.
        let mac_reply = VirtualDisplayReply {
            state: VirtualDisplayState::Active,
            display_index: Some(1),
            width: 1194,
            height: 834,
            hi_dpi: true,
            detail: None,
            refresh_hz: Some(60),
        };
        let mac_saved = profile_to_persist(false, &req, None, &mac_reply).unwrap();
        assert_eq!((mac_saved.width, mac_saved.height), (1194, 834));
        assert!(mac_saved.hi_dpi);
    }

    #[test]
    fn arrangement_generation_watch_wakes_immediately_on_bump() {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .build()
            .unwrap();
        rt.block_on(async {
            let mut rx = crate::placement::subscribe_arrangement_generation();
            let before = *rx.borrow_and_update();
            crate::placement::bump_arrangement_generation();
            tokio::time::timeout(Duration::from_millis(200), rx.changed())
                .await
                .expect("arrangement watch should wake immediately")
                .unwrap();
            assert!(*rx.borrow() > before);
        });
    }

    #[test]
    fn vanished_virtual_display_after_configure_clears_stale_physical_index() {
        let stale_active = VirtualDisplayReply {
            state: VirtualDisplayState::Active,
            display_index: Some(1),
            width: 2388,
            height: 1668,
            hi_dpi: false,
            detail: None,
            refresh_hz: Some(60),
        };
        // Shifted index updates cleanly to the fresh DXGI/CoreGraphics slot and keeps refresh_hz.
        let shifted = reconcile_configure_reply(stale_active.clone(), true, Some(2));
        assert_eq!(shifted.state, VirtualDisplayState::Active);
        assert_eq!(shifted.display_index, Some(2));
        assert_eq!(shifted.refresh_hz, Some(60));

        // Vanished or mirror-fallback virtual display must NOT emit Active with stale index 1 or refresh_hz.
        let vanished = reconcile_configure_reply(stale_active, true, None);
        assert_eq!(vanished.state, VirtualDisplayState::Failed);
        assert_eq!(vanished.display_index, None);
        assert_eq!(vanished.refresh_hz, None);
        assert!(vanished.detail.is_some());
    }

    #[test]
    fn gapless_teardown_locks_before_releasing_privacy_and_exits_early_on_confirm() {
        use std::cell::RefCell;

        let events = RefCell::new(Vec::<&'static str>::new());
        let sleeps = RefCell::new(Vec::<Duration>::new());
        let mut checks = 0usize;

        teardown_privacy_and_lock_sync(
            true,
            true,
            || events.borrow_mut().push("lock"),
            || {
                checks += 1;
                events.borrow_mut().push("check");
                // Confirm lock on the 3rd check (after 2 × 50ms = 100ms).
                checks >= 3
            },
            |d| {
                sleeps.borrow_mut().push(d);
                events.borrow_mut().push("sleep");
            },
            || events.borrow_mut().push("release_privacy"),
            || events.borrow_mut().push("release_rest"),
        );

        assert_eq!(
            *events.borrow(),
            vec![
                "lock",
                "check",
                "sleep",
                "check",
                "sleep",
                "check",
                "release_privacy",
                "release_rest",
            ]
        );
        assert_eq!(
            *sleeps.borrow(),
            vec![LOCK_CONFIRM_POLL_INTERVAL, LOCK_CONFIRM_POLL_INTERVAL]
        );
    }

    #[test]
    fn gapless_teardown_always_releases_privacy_after_600ms_timeout() {
        use std::cell::RefCell;

        let events = RefCell::new(Vec::<&'static str>::new());
        let total_sleep = RefCell::new(Duration::ZERO);
        let sleep_steps = RefCell::new(0usize);

        teardown_privacy_and_lock_sync(
            true,
            true,
            || events.borrow_mut().push("lock"),
            || false,
            |d| {
                *total_sleep.borrow_mut() += d;
                *sleep_steps.borrow_mut() += 1;
            },
            || events.borrow_mut().push("release_privacy"),
            || events.borrow_mut().push("release_rest"),
        );

        assert_eq!(*sleep_steps.borrow(), 12);
        assert_eq!(*total_sleep.borrow(), LOCK_CONFIRM_BUDGET);
        assert_eq!(
            *events.borrow(),
            vec!["lock", "release_privacy", "release_rest"]
        );
    }

    #[test]
    fn gapless_teardown_sync_and_async_bound_slow_lock_queries_to_600ms_budget() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        // 1) Sync: slow 250ms is_locked() queries must exit within the 600ms total budget (<= 3 calls, NOT 12 × 250ms = 3s)
        let sync_polls = AtomicUsize::new(0);
        let sync_start = std::time::Instant::now();
        teardown_privacy_and_lock_sync(
            true,
            true,
            || {},
            || {
                sync_polls.fetch_add(1, Ordering::Relaxed);
                std::thread::sleep(Duration::from_millis(250));
                false
            },
            std::thread::sleep,
            || {},
            || {},
        );
        let sync_elapsed = sync_start.elapsed();
        let sync_count = sync_polls.load(Ordering::Relaxed);
        assert!(
            sync_count <= 3,
            "slow 250ms sync polls must exit within 600ms budget, got {sync_count} polls"
        );
        assert!(
            sync_elapsed < Duration::from_millis(900),
            "sync teardown exceeded bounded budget: {sync_elapsed:?}"
        );

        // 2) Async: slow 250ms is_locked() futures must be cut off strictly at 600ms total budget
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .build()
            .unwrap();
        rt.block_on(async {
            let async_polls = Arc::new(AtomicUsize::new(0));
            let released = Arc::new(AtomicUsize::new(0));
            let p = async_polls.clone();
            let r = released.clone();
            let async_start = std::time::Instant::now();
            teardown_privacy_and_lock_async(
                true,
                true,
                || async {},
                move || {
                    let p = p.clone();
                    async move {
                        p.fetch_add(1, Ordering::Relaxed);
                        tokio::time::sleep(Duration::from_millis(250)).await;
                        false
                    }
                },
                tokio::time::sleep,
                move || {
                    let r = r.clone();
                    async move {
                        r.fetch_add(1, Ordering::Relaxed);
                    }
                },
                || async {},
            )
            .await;
            let async_elapsed = async_start.elapsed();
            assert_eq!(released.load(Ordering::Relaxed), 1);
            assert!(
                async_polls.load(Ordering::Relaxed) <= 3,
                "slow 250ms async polls must exit within 600ms budget"
            );
            assert!(
                async_elapsed < Duration::from_millis(750),
                "async teardown exceeded 600ms timeout budget: {async_elapsed:?}"
            );
        });
    }

    #[test]
    fn gapless_teardown_keeps_polling_while_lock_state_is_unknown_none() {
        use std::cell::RefCell;

        // Simulates macOS transition where CGSessionCopyCurrentDictionary() briefly returns None (unknown)
        // before returning Some(true): must NOT treat None as confirmed locked at step 0!
        let probe_seq = [None, None, Some(false), Some(true)];
        let idx = RefCell::new(0usize);
        let sleeps = RefCell::new(0usize);

        teardown_privacy_and_lock_sync(
            true,
            true,
            || {},
            || {
                let i = *idx.borrow();
                *idx.borrow_mut() = i + 1;
                probe_seq.get(i).copied().flatten() == Some(true)
            },
            |_| {
                *sleeps.borrow_mut() += 1;
            },
            || {},
            || {},
        );
        assert_eq!(*idx.borrow(), 4, "must keep polling across None and Some(false) until Some(true)");
        assert_eq!(*sleeps.borrow(), 3);

        // Persistent None (unknown throughout entire transition) polls until 600ms budget expiry then releases privacy.
        let total_sleep = RefCell::new(Duration::ZERO);
        let released = RefCell::new(false);
        teardown_privacy_and_lock_sync(
            true,
            true,
            || {},
            || Option::<bool>::None == Some(true),
            |d| {
                *total_sleep.borrow_mut() += d;
            },
            || *released.borrow_mut() = true,
            || {},
        );
        assert!(*released.borrow());
        assert_eq!(*total_sleep.borrow(), LOCK_CONFIRM_BUDGET);
    }

    #[test]
    fn gapless_teardown_async_orders_lock_then_poll_then_release_and_skips_poll_without_privacy() {
        use std::sync::Mutex;

        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .build()
            .unwrap();
        rt.block_on(async {
            // (a) should_lock && has_privacy: lock strictly before release_privacy, early break at step 2
            let log = Arc::new(Mutex::new(Vec::<&'static str>::new()));
            let polls = Arc::new(Mutex::new(0usize));
            let sleeps = Arc::new(Mutex::new(Vec::<Duration>::new()));

            let l1 = log.clone();
            let p1 = polls.clone();
            let s1 = sleeps.clone();
            let l2 = log.clone();
            let l3 = log.clone();
            teardown_privacy_and_lock_async(
                true,
                true,
                || async move {
                    l1.lock().unwrap().push("lock");
                },
                || {
                    let p = p1.clone();
                    async move {
                        let mut g = p.lock().unwrap();
                        *g += 1;
                        *g >= 2
                    }
                },
                |d| {
                    let s = s1.clone();
                    async move {
                        s.lock().unwrap().push(d);
                    }
                },
                || async move {
                    l2.lock().unwrap().push("release_privacy");
                },
                || async move {
                    l3.lock().unwrap().push("release_rest");
                },
            )
            .await;

            assert_eq!(
                *log.lock().unwrap(),
                vec!["lock", "release_privacy", "release_rest"]
            );
            assert_eq!(*polls.lock().unwrap(), 2);
            assert_eq!(*sleeps.lock().unwrap(), vec![LOCK_CONFIRM_POLL_INTERVAL]);

            // (b) should_lock && has_privacy timeout: guaranteed release after 12 × 50ms = 600ms
            let log_to = Arc::new(Mutex::new(Vec::<&'static str>::new()));
            let total_to = Arc::new(Mutex::new(Duration::ZERO));
            let lt1 = log_to.clone();
            let lt2 = log_to.clone();
            let lt3 = log_to.clone();
            let tt = total_to.clone();
            teardown_privacy_and_lock_async(
                true,
                true,
                || async move {
                    lt1.lock().unwrap().push("lock");
                },
                || async { false },
                |d| {
                    let tt = tt.clone();
                    async move {
                        *tt.lock().unwrap() += d;
                    }
                },
                || async move {
                    lt2.lock().unwrap().push("release_privacy");
                },
                || async move {
                    lt3.lock().unwrap().push("release_rest");
                },
            )
            .await;
            assert_eq!(*total_to.lock().unwrap(), Duration::from_millis(600));
            assert_eq!(
                *log_to.lock().unwrap(),
                vec!["lock", "release_privacy", "release_rest"]
            );

            // (c) should_lock && !has_privacy: does not poll/sleep or release privacy
            let log_np = Arc::new(Mutex::new(Vec::<&'static str>::new()));
            let ln1 = log_np.clone();
            let ln2 = log_np.clone();
            let ln3 = log_np.clone();
            teardown_privacy_and_lock_async(
                true,
                false,
                || async move {
                    ln1.lock().unwrap().push("lock");
                },
                || async {
                    panic!("must not poll lock state when no privacy curtain is held");
                },
                |_| async {
                    panic!("must not sleep when no privacy curtain is held");
                },
                || async move {
                    ln2.lock().unwrap().push("release_privacy");
                },
                || async move {
                    ln3.lock().unwrap().push("release_rest");
                },
            )
            .await;
            assert_eq!(*log_np.lock().unwrap(), vec!["release_rest", "lock"]);
        });
    }
}
