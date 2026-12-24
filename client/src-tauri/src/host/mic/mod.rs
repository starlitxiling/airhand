//! 控制端的麦克风（协议见 `airhand_proto::session` 的"麦克风"）：把控制端发来的声音放进本机的虚拟麦克风，
//! 本机的程序（会议、语音输入）选它做录音设备，就像用着一个本地麦克风。
//!
//! Windows 用 Steam 的虚拟声卡 Steam Streaming Microphone（见 [`wasapi`]）。打开转发时如果缺少设备，
//! 从本机 Steam 安装签名驱动（见 [`steam`]）。
//! macOS 14.2+ 和 Linux/PipeWire 在打开转发期间发布 Airhand Microphone（见 `native`）。
//!
//! * 同一时刻只给一个会话（[`open`]）：别的会话这时看到的是 `Busy`，空出来之后告诉它们（[`owner_changed`]）；
//! * 控制端打开麦克风时才打开设备、开始播放线程，关掉或者会话结束时（丢掉 [`MicLease`]）停止：不一直占着设备；
//! * 声音包在会话的读任务里交给 [`MicInput`]（不能等），经有界队列交给播放线程：解码 Opus（丢了的包用 Opus 的
//!   丢包补偿盖过去），抖动缓冲（[`Playout`]）攒够 [`TARGET_MS`] 再开始放，换成设备的格式（[`Format`]）写进去。
//!   没有声音的时候写静音；网络卡住、积压太多时丢掉旧的，延迟不会越积越多。

mod default_input;

#[cfg(any(target_os = "macos", target_os = "linux"))]
mod native;
#[cfg(target_os = "macos")]
pub(crate) mod mac_driver;
#[cfg(all(test, any(target_os = "macos", target_os = "linux")))]
pub(crate) mod unix_recorder;
#[cfg(target_os = "macos")]
pub(crate) use native::cleanup as cleanup_stale;

#[cfg(windows)]
mod steam;
#[cfg(windows)]
pub(crate) mod wasapi;
#[cfg(windows)]
pub(crate) use wasapi::cleanup_stale;

use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::mpsc::{Receiver, RecvTimeoutError, SyncSender, sync_channel};
use std::sync::{Arc, Condvar, LazyLock, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use airhand_link::host::MicSink;
use airhand_proto::media::{self, AUDIO_FRAME_MS, AUDIO_SAMPLE_RATE, AudioHeader};
use airhand_proto::session::MicState;
use anyhow::{Result, bail};
use tokio::sync::watch;
use tracing::{debug, info, warn};

/// 每包的采样数（48 kHz 单声道 20 ms = 960）
const FRAME: usize = (AUDIO_SAMPLE_RATE / 1000 * AUDIO_FRAME_MS) as usize;
/// 抖动缓冲：攒够这么多再开始放（网络偶尔晚到一两包盖得住）。语音输入、开会都不在乎这点延迟
pub const TARGET_MS: usize = 60;
const TARGET: usize = AUDIO_SAMPLE_RATE as usize / 1000 * TARGET_MS;
/// 积压超过这么多（网络卡了一阵之后一下子到了很多）就丢掉旧的，只留 [`TARGET_MS`]
const MAX: usize = AUDIO_SAMPLE_RATE as usize / 1000 * 200;
/// 连着丢了不超过这么多包时用 Opus 的丢包补偿补上；丢得更多就不补了（补出来的也只是噪音）
const MAX_CONCEAL: u32 = 3;
/// 读任务交给播放线程的包最多排这么多个（约 640 ms），播放线程跟不上（几乎不会）就丢
const QUEUE: usize = 32;
/// 打不开设备时隔这么久再试
const REOPEN: Duration = Duration::from_secs(1);
/// 设备里最多先写这么多：够播放线程两次醒来之间用（Windows 的计时器可能要 15.6 ms 才叫醒它）。
/// 不能把设备的缓冲填满：那会把抖动缓冲里的一下子取光，包稍晚一点就断粮（这台电脑上设备的缓冲是 80 ms）
const AHEAD_MS: usize = 40;

/// 告诉控制端的状态：状态和给排查问题用的技术信息（英文）
pub type Status = (MicState, Option<String>);

// ───────────────────────────── 会话的入口 ─────────────────────────────

/// 读任务交过来的声音包放进这里（[`MicSink`]）：会话一开始就有，打开了麦克风（有 [`MicLease`]）才交给播放线程，
/// 否则丢掉
#[derive(Default)]
pub struct MicInput {
    tx: Mutex<Option<SyncSender<Vec<u8>>>>,
}

impl MicSink for MicInput {
    fn packet(&self, packet: Vec<u8>) {
        if let Some(tx) = &*self.tx.lock().unwrap() {
            let _ = tx.try_send(packet);
        }
    }
}

/// 现在是哪个会话在用麦克风
static OWNER: LazyLock<watch::Sender<Option<u64>>> = LazyLock::new(|| watch::Sender::new(None));
/// 上一个播放线程：新的播放线程等它放开设备再开始（独占模式下设备同时只能打开一次）
struct Worker {
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl Worker {
    fn finish(&mut self) -> std::thread::Result<()> {
        self.stop.store(true, Ordering::Release);
        self.thread.take().map_or(Ok(()), |t| t.join())
    }
}

impl Drop for Worker {
    fn drop(&mut self) {
        // The closure owning the previous worker is also dropped if its successor fails to spawn.
        if self.finish().is_err() {
            warn!("microphone thread panicked");
        }
    }
}

struct Workers {
    stopping: bool,
    #[cfg(target_os = "macos")]
    driver_maintenance: bool,
    last: Option<Worker>,
}
static WORKERS: Mutex<Workers> = Mutex::new(Workers {
    stopping: false,
    #[cfg(target_os = "macos")]
    driver_maintenance: false,
    last: None,
});

/// Sentinel stored in `OWNER` while macOS HAL driver maintenance is active so both `probe()`
/// and `owner_changed()` subscribers observe availability transitions cleanly without a second
/// controller request. Session IDs start at 1 and never reach `u64::MAX`.
#[cfg(target_os = "macos")]
const MAINTENANCE_OWNER_ID: u64 = u64::MAX;

#[cfg(target_os = "macos")]
pub(super) fn has_active_mic_session() -> bool {
    has_active_worker()
        || OWNER
            .borrow()
            .is_some_and(|o| o != MAINTENANCE_OWNER_ID)
}

#[cfg(target_os = "macos")]
fn is_driver_maintenance() -> bool {
    WORKERS
        .lock()
        .map(|w| w.driver_maintenance)
        .unwrap_or(false)
}

/// Atomically reserves the host microphone subsystem for macOS HAL driver install/uninstall/reload
/// without holding `WORKERS` across privileged UI prompts. Shares `OWNER` change notifications
/// with session leases so waiting controllers automatically retry as soon as maintenance finishes
/// or is cancelled.
#[cfg(target_os = "macos")]
pub(super) struct DriverMaintenanceGuard;

#[cfg(target_os = "macos")]
impl Drop for DriverMaintenanceGuard {
    fn drop(&mut self) {
        // Always invalidate cached HAL support/eligibility BEFORE publishing the OWNER wakeup
        // across every exit path (success, error, cancel, timeout) so waiting sessions on
        // macOS 13.0–14.1 never observe a stale mid-reload negative cache entry.
        native::invalidate_hal_cache();
        if let Ok(mut workers) = WORKERS.lock() {
            workers.driver_maintenance = false;
            OWNER.send_if_modified(|o| {
                if *o == Some(MAINTENANCE_OWNER_ID) {
                    *o = None;
                    true
                } else {
                    false
                }
            });
        }
    }
}

#[cfg(target_os = "macos")]
pub(super) fn try_begin_driver_maintenance() -> Result<DriverMaintenanceGuard> {
    let retiring = {
        let mut workers = WORKERS.lock().unwrap();
        if workers.stopping {
            bail!("microphone subsystem is shutting down");
        }
        if workers.driver_maintenance {
            bail!("driver maintenance is already in progress");
        }
        if OWNER.borrow().is_some() {
            bail!("stop active remote microphone session before changing the system audio driver");
        }
        workers.driver_maintenance = true;
        OWNER.send_replace(Some(MAINTENANCE_OWNER_ID));
        workers.last.take()
    };
    let guard = DriverMaintenanceGuard;
    // Drain any already-retiring playback worker outside `WORKERS` before touching coreaudiod.
    drop(retiring);
    if has_active_worker() {
        bail!("stop active remote microphone session before changing the system audio driver");
    }
    Ok(guard)
}

/// Serializes all default-input mutations and background recovery checks so background retries
/// can never race with an active or finishing microphone worker.
static DEFAULT_INPUT_LOCK: Mutex<()> = Mutex::new(());
/// Number of live microphone playback workers (from spawn until `render()` and
/// `restore_default_before_drop()` finish). Using a refcount rather than a boolean guarantees
/// that a retiring worker finishing inside `drop(previous)` never clears the live flag for its
/// successor worker.
static ACTIVE_WORKERS: AtomicUsize = AtomicUsize::new(0);

fn has_active_worker() -> bool {
    ACTIVE_WORKERS.load(Ordering::Acquire) > 0
}

struct WorkerLiveGuard;
impl WorkerLiveGuard {
    fn acquire() -> Self {
        ACTIVE_WORKERS.fetch_add(1, Ordering::AcqRel);
        Self
    }
}
impl Drop for WorkerLiveGuard {
    fn drop(&mut self) {
        ACTIVE_WORKERS.fetch_sub(1, Ordering::AcqRel);
    }
}

#[cfg(any(target_os = "macos", windows))]
struct DeferredRecoveryState {
    pending: bool,
    stop: bool,
}

/// Condvar-driven background recovery coordinator with a strict lock hierarchy:
/// - Control path (`schedule_with` / `stop`): acquires `thread` -> `state.0`, NEVER acquires
///   `DEFAULT_INPUT_LOCK`, and ALWAYS releases `thread` before calling `JoinHandle::join()`.
/// - Worker loop: acquires `state.0` briefly, releases it before invoking `run_attempt` (which
///   may acquire `DEFAULT_INPUT_LOCK` -> `state.0`).
#[cfg(any(target_os = "macos", windows))]
struct DeferredRecoveryController {
    state: Arc<(Mutex<DeferredRecoveryState>, Condvar)>,
    thread: Mutex<Option<JoinHandle<()>>>,
}

#[cfg(any(target_os = "macos", windows))]
impl DeferredRecoveryController {
    fn new() -> Self {
        Self {
            state: Arc::new((
                Mutex::new(DeferredRecoveryState {
                    pending: false,
                    stop: false,
                }),
                Condvar::new(),
            )),
            thread: Mutex::new(None),
        }
    }

    #[cfg(test)]
    fn is_stopped(&self) -> bool {
        self.state.0.lock().unwrap().stop
    }

    /// Arms a retry attempt and lazily spawns the background worker if not already running.
    /// Must NEVER be called while holding `DEFAULT_INPUT_LOCK`.
    fn schedule_with<F>(&self, retry_interval: Duration, mut run_attempt: F)
    where
        F: FnMut(&Arc<(Mutex<DeferredRecoveryState>, Condvar)>) -> bool + Send + 'static,
    {
        {
            let mut handle = self.thread.lock().unwrap();
            {
                let mut st = self.state.0.lock().unwrap();
                if st.stop {
                    return;
                }
                st.pending = true;
            }
            if handle.is_none() {
                let state = Arc::clone(&self.state);
                if let Ok(t) = std::thread::Builder::new()
                    .name("airhand-mic-recover".into())
                    .spawn(move || {
                        let (lock, cv) = &*state;
                        loop {
                            {
                                let mut st = lock.lock().unwrap();
                                while !st.stop && !st.pending {
                                    st = cv.wait(st).unwrap();
                                }
                                if st.stop {
                                    return;
                                }
                            }
                            if !retry_interval.is_zero() {
                                let st = lock.lock().unwrap();
                                let (st, _) = cv.wait_timeout(st, retry_interval).unwrap();
                                if st.stop {
                                    return;
                                }
                                if !st.pending {
                                    continue;
                                }
                            }
                            // Consume `pending` BEFORE running the attempt so any concurrent
                            // `schedule_with()` arriving while `run_attempt` executes sets
                            // `pending = true` and is NEVER overwritten by an older `false` result.
                            {
                                let mut st = lock.lock().unwrap();
                                if st.stop {
                                    return;
                                }
                                if !st.pending {
                                    continue;
                                }
                                st.pending = false;
                            }
                            let still_pending = run_attempt(&state);
                            let mut st = lock.lock().unwrap();
                            if st.stop {
                                return;
                            }
                            st.pending |= still_pending;
                        }
                    })
                {
                    *handle = Some(t);
                }
            }
        }
        self.state.1.notify_all();
    }

    /// Permanently stops the controller and joins the worker thread with NO locks held.
    fn stop(&self) {
        let handle = {
            let mut thread_guard = self.thread.lock().unwrap();
            {
                let mut st = self.state.0.lock().unwrap();
                st.stop = true;
                st.pending = false;
            }
            thread_guard.take()
        };
        self.state.1.notify_all();
        if let Some(t) = handle {
            let _ = t.join();
        }
    }
}

#[cfg(any(target_os = "macos", windows))]
static DEFERRED_RECOVERY: LazyLock<DeferredRecoveryController> =
    LazyLock::new(DeferredRecoveryController::new);

/// Serializes macOS virtual microphone publication against deferred recovery teardown.
#[cfg(target_os = "macos")]
pub(super) fn publish_serialized<T>(f: impl FnOnce() -> T) -> T {
    let _guard = DEFAULT_INPUT_LOCK.lock().unwrap();
    f()
}

/// Runs macOS HAL virtual microphone teardown only while holding `DEFAULT_INPUT_LOCK` and
/// confirmed idle (`!has_active_worker() && OWNER.is_none()`).
#[cfg(target_os = "macos")]
fn run_macos_deferred_teardown_if_idle<F: FnOnce()>(teardown: F) -> bool {
    if !has_active_worker() && OWNER.borrow().is_none() {
        teardown();
        true
    } else {
        false
    }
}

#[cfg(any(target_os = "macos", windows))]
fn schedule_deferred_recovery() {
    if cfg!(test) {
        return;
    }
    DEFERRED_RECOVERY.schedule_with(Duration::from_secs(3), |state| {
        if state.0.lock().unwrap().stop {
            return false;
        }
        // Serialize strictly with active leases and finishing workers.
        let _guard = DEFAULT_INPUT_LOCK.lock().unwrap();
        if state.0.lock().unwrap().stop {
            return false;
        }
        if has_active_worker() || OWNER.borrow().is_some() {
            return true;
        }
        let mut store = default_input::FileRestoreStore::production();
        if !store.has_any_pending() {
            return false;
        }
        let Some(mut backend) = default_input_backend() else {
            return false;
        };
        match default_input::recover_stale(backend.as_mut(), &mut store) {
            Ok(
                default_input::RestoreOutcome::Resolved
                | default_input::RestoreOutcome::NothingPending,
            ) if !store.has_any_pending() => {
                #[cfg(target_os = "macos")]
                run_macos_deferred_teardown_if_idle(|| {
                    if let Err(e) = native::cleanup_device_only() {
                        debug!("cleaning up macOS virtual microphone after deferred recovery: {e}");
                    }
                });
                false
            }
            Ok(_) => true,
            Err(e) => {
                debug!("deferred default microphone recovery retry failed: {e}");
                true
            }
        }
    });
}

#[cfg(any(target_os = "macos", windows))]
fn stop_deferred_recovery() {
    DEFERRED_RECOVERY.stop();
}

/// Runs startup stale recovery and arms the condvar-driven deferred recovery thread if any
/// pending restore files remain (e.g. boot before interactive Windows logon or unplugged USB mic).
#[cfg(any(target_os = "macos", windows))]
pub(crate) fn init_deferred_recovery() {
    let still_pending = {
        let _guard = DEFAULT_INPUT_LOCK.lock().unwrap();
        #[cfg(windows)]
        {
            match wasapi::try_recover_pending() {
                Ok(pending) => pending,
                Err(e) => {
                    warn!("recovering stale default microphone on startup: {e:#}");
                    wasapi::has_pending_restore()
                }
            }
        }
        #[cfg(target_os = "macos")]
        {
            match native::try_recover_pending_startup() {
                Ok(pending) => pending,
                Err(e) => {
                    warn!("recovering stale macOS default microphone on startup: {e:#}");
                    default_input::FileRestoreStore::production().has_any_pending()
                }
            }
        }
    };
    if still_pending {
        schedule_deferred_recovery();
    }
}

pub(super) fn supported() -> bool {
    #[cfg(windows)]
    {
        true
    }
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    {
        native::supported()
    }
    #[cfg(not(any(windows, target_os = "macos", target_os = "linux")))]
    false
}

/// Stop publication before normal exit or uninstall. Seals new leases and joins any active
/// playback worker first, then stops and joins the deferred recovery worker (with no locks held),
/// and finally sweeps any remaining stale restore state.
#[cfg(any(target_os = "macos", target_os = "linux", windows))]
pub(crate) fn shutdown() -> Result<()> {
    let last = {
        let mut workers = WORKERS.lock().unwrap();
        if workers.stopping {
            return Ok(());
        }
        workers.stopping = true;
        workers.last.take()
    };
    let joined = last.map(|mut w| w.finish());
    #[cfg(any(target_os = "macos", windows))]
    stop_deferred_recovery();
    #[cfg(any(target_os = "macos", windows))]
    {
        let _guard = DEFAULT_INPUT_LOCK.lock().unwrap();
        cleanup_stale()?;
    }
    if matches!(joined, Some(Err(_))) {
        bail!("microphone thread panicked");
    }
    Ok(())
}

/// 用麦克风的会话变了（别的会话看到的 `Busy` 可能变成能用了）
pub fn owner_changed() -> watch::Receiver<Option<u64>> {
    OWNER.subscribe()
}

/// 当前宿主的虚拟麦克风系统驱动状态与一键安装能力（仅 macOS 返回 `Some`）。
pub(super) fn driver_info() -> (Option<airhand_proto::session::MicDriverState>, bool) {
    #[cfg(target_os = "macos")]
    {
        let (state, can_install) = mac_driver::session_driver_info();
        (Some(state), can_install)
    }
    #[cfg(not(target_os = "macos"))]
    {
        (None, false)
    }
}

/// 在阻塞线程中执行远端触发的 macOS 虚拟麦克风驱动安装/升级或 CoreAudio 重载，并在返回前刷新全部缓存。
#[cfg(target_os = "macos")]
pub(super) fn setup_driver() -> Result<()> {
    native::invalidate_hal_cache();
    let (state, _) = mac_driver::session_driver_info();
    let res = match state {
        airhand_proto::session::MicDriverState::Ready => Ok(()),
        airhand_proto::session::MicDriverState::PendingReload => mac_driver::reload().map(|_| ()),
        airhand_proto::session::MicDriverState::NotInstalled
        | airhand_proto::session::MicDriverState::Outdated
        | airhand_proto::session::MicDriverState::Unknown(_) => mac_driver::install(true).map(|_| ()),
    };
    native::invalidate_hal_cache();
    res
}

/// 会话 `session_id` 现在能不能用麦克风（不打开设备）：会话开始时、空出来之后告诉控制端。
/// 要列举声音设备，放在阻塞线程里
pub async fn probe(session_id: u64) -> Status {
    #[cfg(target_os = "macos")]
    if is_driver_maintenance() {
        return (MicState::Busy, None);
    }
    if OWNER.borrow().is_some_and(|o| o != session_id) {
        return (MicState::Busy, None);
    }
    #[cfg(windows)]
    {
        tokio::task::spawn_blocking(wasapi::probe)
            .await
            .unwrap_or_else(|e| (MicState::Failed, Some(e.to_string())))
    }
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    {
        tokio::task::spawn_blocking(native::probe)
            .await
            .unwrap_or_else(|e| (MicState::Failed, Some(e.to_string())))
    }
    #[cfg(not(any(windows, target_os = "macos", target_os = "linux")))]
    (MicState::Unsupported, None)
}

/// 控制端打开了麦克风：占用麦克风，开始播放线程。别的会话占着时为 `Err(Busy)`，这个平台不支持时为
/// `Err(Unsupported)`。打开设备在播放线程里做，结果从 [`MicLease::changed`] 来
pub fn open(session_id: u64, input: &Arc<MicInput>, initial: Status) -> Result<MicLease, MicState> {
    let initial = if cfg!(windows) {
        initial
    } else {
        (MicState::Preparing, None)
    };
    open_with(session_id, input, initial, |rx, stop, status| {
        #[cfg(windows)]
        {
            let mut setup = steam::DriverSetup::default();
            render(rx, stop, status, wasapi::open, |notify| {
                setup.missing(notify)
            });
        }
        #[cfg(any(target_os = "macos", target_os = "linux"))]
        render(rx, stop, status, native::open, |_| {
            (MicState::NoDevice, None)
        });
        #[cfg(not(any(windows, target_os = "macos", target_os = "linux")))]
        let _ = (rx, stop, status);
    })
}

fn open_with(
    session_id: u64,
    input: &Arc<MicInput>,
    initial: Status,
    play: fn(Receiver<Vec<u8>>, &AtomicBool, &watch::Sender<Status>),
) -> Result<MicLease, MicState> {
    open_with_checked(supported(), session_id, input, initial, play)
}

fn open_with_checked(
    platform_supported: bool,
    session_id: u64,
    input: &Arc<MicInput>,
    initial: Status,
    play: fn(Receiver<Vec<u8>>, &AtomicBool, &watch::Sender<Status>),
) -> Result<MicLease, MicState> {
    let mut workers = WORKERS.lock().unwrap();
    if !platform_supported || workers.stopping {
        return Err(MicState::Unsupported);
    }
    #[cfg(target_os = "macos")]
    if workers.driver_maintenance || session_id == MAINTENANCE_OWNER_ID {
        return Err(MicState::Busy);
    }
    let mut mine = false;
    OWNER.send_if_modified(|o| match *o {
        None => {
            *o = Some(session_id);
            mine = true;
            true
        }
        Some(_) => false,
    });
    if !mine {
        return Err(MicState::Busy);
    }
    let (tx, rx) = sync_channel(QUEUE);
    *input.tx.lock().unwrap() = Some(tx);
    let stop = Arc::new(AtomicBool::new(false));
    let (status_tx, status) = watch::channel(initial);
    let previous = workers.last.take();
    let thread_stop = stop.clone();
    let live_guard = WorkerLiveGuard::acquire();
    let spawned = std::thread::Builder::new()
        .name("airhand-mic".into())
        .spawn(move || {
            let _live_guard = live_guard;
            drop(previous);
            if !thread_stop.load(Ordering::Acquire) {
                play(rx, &thread_stop, &status_tx);
            }
        });
    match spawned {
        Ok(t) => {
            workers.last = Some(Worker {
                stop: stop.clone(),
                thread: Some(t),
            })
        }
        Err(e) => {
            warn!("can't start the microphone thread: {e}");
            *input.tx.lock().unwrap() = None;
            OWNER.send_replace(None);
            return Err(MicState::Failed);
        }
    }
    info!(session_id, "the controller's microphone is on");
    Ok(MicLease {
        session_id,
        input: input.clone(),
        stop,
        status,
    })
}

/// 一个会话在用麦克风（[`open`]）。丢掉时停止播放、放开设备，别的会话就能用了
pub struct MicLease {
    session_id: u64,
    input: Arc<MicInput>,
    stop: Arc<AtomicBool>,
    status: watch::Receiver<Status>,
}

impl MicLease {
    /// 现在的状态
    pub fn status(&self) -> Status {
        self.status.borrow().clone()
    }

    /// 等到状态有变化（打开了设备、打不开、设备没了……），返回新的状态（取消安全）
    pub async fn changed(&mut self) -> Status {
        // 播放线程退出了（不应该发生）：不会再变
        if self.status.changed().await.is_err() {
            std::future::pending::<()>().await;
        }
        self.status.borrow_and_update().clone()
    }
}

impl Drop for MicLease {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        *self.input.tx.lock().unwrap() = None;
        let id = self.session_id;
        OWNER.send_if_modified(|o| {
            let mine = *o == Some(id);
            if mine {
                *o = None;
            }
            mine
        });
        info!(session_id = id, "the controller's microphone is off");
    }
}

// ───────────────────────────── 播放 ─────────────────────────────

/// 采样的格式
#[cfg_attr(not(any(windows, test)), allow(dead_code))] // WASAPI also accepts integer sample formats.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Sample {
    F32,
    I16,
    /// 3 字节紧挨着
    I24,
    /// 32 位整数（包括 32 位容器里的 24 位：有效位在高位，按 32 位写就对了）
    I32,
}

impl Sample {
    fn size(self) -> usize {
        match self {
            Sample::I16 => 2,
            Sample::I24 => 3,
            Sample::F32 | Sample::I32 => 4,
        }
    }
}

/// 写进设备的格式
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Format {
    pub sample: Sample,
    pub channels: usize,
    pub rate: u32,
    /// 一帧多少字节（可能比 声道数 × 采样大小 多出几个填充字节）
    pub block_align: usize,
}

#[cfg(any(windows, test))]
const WAVE_FORMAT_PCM: u16 = 1;
#[cfg(any(windows, test))]
const WAVE_FORMAT_EXTENSIBLE: u16 = 0xFFFE;

impl Format {
    /// 解析 `WAVEFORMATEX` / `WAVEFORMATEXTENSIBLE` 的字节（Windows 设备属性里的设备格式就是这个）
    #[cfg(any(windows, test))]
    pub fn parse(b: &[u8]) -> Result<Self> {
        const WAVE_FORMAT_IEEE_FLOAT: u16 = 3;
        let u16_at = |i: usize| b.get(i..i + 2).map(|s| u16::from_le_bytes([s[0], s[1]]));
        let u32_at = |i: usize| {
            b.get(i..i + 4)
                .map(|s| u32::from_le_bytes([s[0], s[1], s[2], s[3]]))
        };
        let (Some(tag), Some(channels), Some(rate), Some(block_align), Some(bits)) =
            (u16_at(0), u16_at(2), u32_at(4), u16_at(12), u16_at(14))
        else {
            bail!("the wave format is too short ({} bytes)", b.len());
        };
        let tag = match tag {
            // 扩展格式：真正的格式是 SubFormat（一个 GUID，前 4 个字节就是 WAVE_FORMAT_*）
            WAVE_FORMAT_EXTENSIBLE => match u32_at(24) {
                Some(sub) => sub as u16,
                None => bail!("the extensible wave format is too short"),
            },
            t => t,
        };
        let sample = match (tag, bits) {
            (WAVE_FORMAT_IEEE_FLOAT, 32) => Sample::F32,
            (WAVE_FORMAT_PCM, 16) => Sample::I16,
            (WAVE_FORMAT_PCM, 24) => Sample::I24,
            (WAVE_FORMAT_PCM, 32) => Sample::I32,
            _ => bail!("unsupported wave format (tag {tag:#x}, {bits} bits)"),
        };
        let (channels, block_align) = (channels as usize, block_align as usize);
        if channels == 0 || rate == 0 || block_align < channels * sample.size() {
            bail!("invalid wave format ({channels} channels, {rate} Hz, block {block_align})");
        }
        Ok(Self {
            sample,
            channels,
            rate,
            block_align,
        })
    }

    /// 把一帧（`frame.len() == block_align`）写成 `v`（每个声道一样，填充字节为 0）
    fn write(&self, frame: &mut [u8], v: f32) {
        let v = v.clamp(-1.0, 1.0);
        frame.fill(0);
        let size = self.sample.size();
        for c in 0..self.channels {
            let s = &mut frame[c * size..(c + 1) * size];
            match self.sample {
                Sample::F32 => s.copy_from_slice(&v.to_le_bytes()),
                Sample::I16 => s.copy_from_slice(&((v * 32767.0) as i16).to_le_bytes()),
                Sample::I24 => s.copy_from_slice(&((v * 8_388_607.0) as i32).to_le_bytes()[..3]),
                Sample::I32 => {
                    s.copy_from_slice(&((v as f64 * 2_147_483_647.0) as i32).to_le_bytes())
                }
            }
        }
    }
}

/// 收到的声音：解码、补上丢了的包、抖动缓冲（48 kHz 单声道）
pub(crate) struct Playout {
    decoder: opus::Decoder,
    queue: VecDeque<f32>,
    /// 解码过的最后一包的序号
    last: Option<u32>,
    /// 在攒数据（刚开始，或者断粮了）：攒够 [`TARGET`] 之前放静音
    buffering: bool,
    pcm: Vec<f32>,
}

impl Playout {
    pub fn new() -> Result<Self> {
        Ok(Self {
            decoder: opus::Decoder::new(AUDIO_SAMPLE_RATE, opus::Channels::Mono)?,
            queue: VecDeque::with_capacity(MAX + FRAME * 4),
            last: None,
            buffering: true,
            // 一个 Opus 包最长 120 ms
            pcm: vec![0.0; AUDIO_SAMPLE_RATE as usize / 1000 * 120],
        })
    }

    /// Decodes an incoming audio packet (header + Opus payload) with PLC for small gaps.
    /// Returns `true` when at least one valid Opus frame was decoded into the playout buffer.
    pub fn push(&mut self, packet: &[u8]) -> bool {
        let (Some(h), Some(data)) = (AudioHeader::decode(packet), media::payload(packet)) else {
            return false;
        };
        // 停顿之后的第一包（控制端刚打开麦克风）前面没有丢什么
        if let Some(last) = self.last
            && !h.start
        {
            let lost = h.seq.wrapping_sub(last).wrapping_sub(1);
            if (1..=MAX_CONCEAL).contains(&lost) {
                for _ in 0..lost {
                    let _ = self.decode(&[]);
                }
            }
        }
        let decoded = self.decode(data);
        self.last = Some(h.seq);
        if self.queue.len() > MAX {
            let extra = self.queue.len() - TARGET;
            self.queue.drain(..extra);
            debug!(
                dropped_ms = extra / 48,
                "the microphone fell behind, skipping ahead"
            );
        }
        decoded
    }

    /// Decodes a single Opus frame (empty slice triggers PLC). Returns true if PCM samples were produced.
    fn decode(&mut self, data: &[u8]) -> bool {
        let out = if data.is_empty() {
            &mut self.pcm[..FRAME]
        } else {
            &mut self.pcm[..]
        };
        match self.decoder.decode_float(data, out, false) {
            Ok(n) if n > 0 => {
                self.queue.extend(&self.pcm[..n]);
                true
            }
            Ok(_) => false,
            Err(e) => {
                debug!("can't decode a microphone packet: {e}");
                false
            }
        }
    }

    /// 下一个采样（48 kHz）：攒够之前、断粮的时候是静音
    pub fn next(&mut self) -> f32 {
        if self.buffering {
            if self.queue.len() < TARGET {
                return 0.0;
            }
            self.buffering = false;
        }
        match self.queue.pop_front() {
            Some(v) => v,
            None => {
                debug!("the microphone ran dry, buffering again");
                self.buffering = true;
                0.0
            }
        }
    }

    /// 排着的采样数
    #[cfg(test)]
    pub fn queued(&self) -> usize {
        self.queue.len()
    }
}

/// 48 kHz → 设备的采样率（线性插值：说话的声音够用了），一个一个地往外取
pub(crate) struct Resampler {
    /// 每个输出采样在输入上走多远
    step: f64,
    /// 下一个输出在 `prev` 和 `cur` 之间的位置（≥ 1 时要再取一个输入）
    pos: f64,
    prev: f32,
    cur: f32,
}

impl Resampler {
    pub fn new(rate: u32) -> Self {
        Self {
            step: AUDIO_SAMPLE_RATE as f64 / rate as f64,
            pos: 1.0,
            prev: 0.0,
            cur: 0.0,
        }
    }

    pub fn next(&mut self, input: &mut impl FnMut() -> f32) -> f32 {
        while self.pos >= 1.0 {
            self.prev = self.cur;
            self.cur = input();
            self.pos -= 1.0;
        }
        let v = self.prev + (self.cur - self.prev) * self.pos as f32;
        self.pos += self.step;
        v
    }
}

/// 虚拟麦克风的播放端（各平台实现）
pub(crate) trait Output {
    /// 写进去的格式
    fn format(&self) -> Format;
    /// 设备里还排着多少帧没放、一共放得下多少帧
    fn buffered(&mut self) -> Result<(usize, usize)>;
    /// 写 `frames` 帧：`fill` 按 [`Output::format`] 填好这些字节
    fn write(&mut self, frames: usize, fill: &mut dyn FnMut(&mut [u8])) -> Result<()>;
    /// Virtual microphone identifier used for temporary OS default-input switching
    /// (macOS CoreAudio UID or Windows WASAPI endpoint ID).
    fn virtual_input_id(&self) -> Option<String> {
        None
    }
}

#[cfg(target_os = "macos")]
fn default_input_backend() -> Option<Box<dyn default_input::InputDeviceBackend>> {
    Some(Box::new(native::MacInputBackend))
}

#[cfg(windows)]
fn default_input_backend() -> Option<Box<dyn default_input::InputDeviceBackend>> {
    Some(Box::new(wasapi::WinInputBackend))
}

#[cfg(not(any(target_os = "macos", windows)))]
fn default_input_backend() -> Option<Box<dyn default_input::InputDeviceBackend>> {
    None
}

fn restore_default_before_drop(
    switch_state: &mut default_input::LeaseSwitchState,
    attempted_switch: &mut bool,
    saw_voice_packet: &mut bool,
    out: &mut Option<(Box<dyn Output>, Resampler)>,
) {
    let needs_retry = if !cfg!(test)
        && *attempted_switch
        && let Some(mut backend) = default_input_backend()
    {
        let _guard = DEFAULT_INPUT_LOCK.lock().unwrap();
        let mut store = default_input::FileRestoreStore::production();
        match switch_state.restore(backend.as_mut(), &mut store) {
            Ok(
                default_input::RestoreOutcome::PartialPending
                | default_input::RestoreOutcome::OwnerMismatch,
            ) => true,
            Ok(_) => false,
            Err(e) => {
                warn!("restoring previous default microphone failed: {e}");
                true
            }
        }
    } else {
        false
    };
    // Schedule AFTER releasing DEFAULT_INPUT_LOCK to preserve lock hierarchy and prevent shutdown deadlock.
    #[cfg(any(target_os = "macos", windows))]
    if needs_retry {
        schedule_deferred_recovery();
    }
    #[cfg(not(any(target_os = "macos", windows)))]
    let _ = needs_retry;
    *attempted_switch = false;
    *saw_voice_packet = false;
    *out = None;
}

/// 打开播放端：`Ok(None)` 是没有虚拟麦克风
pub(crate) type Opener = fn() -> Result<Option<Box<dyn Output>>>;

/// 播放线程：收包、打开设备（打不开隔一会儿再试）、往设备里写，直到 `stop` 或者会话放开了麦克风
pub(crate) fn render(
    rx: Receiver<Vec<u8>>,
    stop: &AtomicBool,
    status: &watch::Sender<Status>,
    open: Opener,
    mut missing: impl FnMut(&dyn Fn(Status)) -> Status,
) {
    let set = |s: Status| {
        status.send_if_modified(|now| {
            let changed = *now != s;
            *now = s;
            changed
        });
    };
    let mut playout = match Playout::new() {
        Ok(p) => p,
        Err(e) => {
            warn!("can't create the Opus decoder: {e:#}");
            set((MicState::Failed, Some(format!("Opus: {e}"))));
            return;
        }
    };
    super::capture::raise_priority();
    let mut out: Option<(Box<dyn Output>, Resampler)> = None;
    let mut retry = Instant::now();
    let mut failures = 0u32;
    let mut switch_state = default_input::LeaseSwitchState::new();
    let mut saw_voice_packet = false;
    let mut attempted_switch = false;
    'render: while !stop.load(Ordering::Acquire) {
        match rx.recv_timeout(Duration::from_millis(5)) {
            Ok(p) => {
                // Only count decoded voice packets while the output device is open so stale
                // in-flight packets drained during the 200ms reopen retry window cannot trigger
                // auto-switching before fresh post-reopen audio arrives.
                if playout.push(&p) && out.is_some() {
                    saw_voice_packet = true;
                }
                while let Ok(p) = rx.try_recv() {
                    if stop.load(Ordering::Acquire) {
                        break 'render;
                    }
                    if playout.push(&p) && out.is_some() {
                        saw_voice_packet = true;
                    }
                }
            }
            Err(RecvTimeoutError::Timeout) => {}
            // 会话放开了麦克风
            Err(RecvTimeoutError::Disconnected) => break,
        }
        if out.is_none() && Instant::now() >= retry {
            match open() {
                Ok(Some(o)) => {
                    let fmt = o.format();
                    info!(?fmt, "the virtual microphone is open");
                    failures = 0;
                    set((MicState::Ready, None));
                    out = Some((o, Resampler::new(fmt.rate)));
                }
                Ok(None) => {
                    set(missing(&set));
                    retry = Instant::now() + REOPEN;
                }
                Err(e) => {
                    failures += 1;
                    if failures == 1 || failures.is_multiple_of(30) {
                        warn!("can't open the virtual microphone: {e:#}");
                    }
                    set((MicState::Failed, Some(super::capture::wire_detail(&e))));
                    retry = Instant::now() + REOPEN;
                }
            }
        }
        if !cfg!(test)
            && saw_voice_packet
            && !attempted_switch
            && !stop.load(Ordering::Acquire)
            && let Some((o, _)) = &out
            && let Some(virtual_id) = o.virtual_input_id()
            && let Some(mut backend) = default_input_backend()
        {
            attempted_switch = true;
            let _guard = DEFAULT_INPUT_LOCK.lock().unwrap();
            let mut store = default_input::FileRestoreStore::production();
            if let Err(e) = switch_state.activate(
                backend.as_mut(),
                &mut store,
                &virtual_id,
                &|| stop.load(Ordering::Acquire),
            ) {
                warn!(
                    "auto-switching default microphone failed (manual selection still works): {e}"
                );
            }
        }
        if let Some((o, resampler)) = &mut out
            && let Err(e) = feed(o.as_mut(), resampler, &mut playout)
        {
            // Device disappeared or driver reset: restore default input before dropping output,
            // and require fresh valid Opus voice frames before auto-switching again after reopen.
            info!("the virtual microphone stopped, reopening: {e:#}");
            set((MicState::Failed, Some(super::capture::wire_detail(&e))));
            restore_default_before_drop(
                &mut switch_state,
                &mut attempted_switch,
                &mut saw_voice_packet,
                &mut out,
            );
            retry = Instant::now() + Duration::from_millis(200);
        }
    }
    restore_default_before_drop(
        &mut switch_state,
        &mut attempted_switch,
        &mut saw_voice_packet,
        &mut out,
    );
}

/// 把设备里排着的补到 [`AHEAD_MS`]（没有声音的时候是静音）
fn feed(o: &mut dyn Output, resampler: &mut Resampler, playout: &mut Playout) -> Result<()> {
    let fmt = o.format();
    let (queued, size) = o.buffered()?;
    let ahead = (fmt.rate as usize * AHEAD_MS / 1000).min(size);
    if queued >= ahead {
        return Ok(());
    }
    let frames = ahead - queued;
    o.write(frames, &mut |buf| {
        for frame in buf.chunks_exact_mut(fmt.block_align) {
            let v = resampler.next(&mut || playout.next());
            fmt.write(frame, v);
        }
    })
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    /// Opus 编好的 20 ms 一包：`freq` Hz 的正弦波（48 kHz 单声道），`seq` 从 1 开始
    fn tone_packets(n: u32, freq: f64) -> Vec<Vec<u8>> {
        let mut enc = opus::Encoder::new(
            AUDIO_SAMPLE_RATE,
            opus::Channels::Mono,
            opus::Application::Voip,
        )
        .unwrap();
        let mut phase = 0f64;
        let mut out = vec![0u8; 1000];
        (1..=n)
            .map(|seq| {
                let pcm: Vec<f32> = (0..FRAME)
                    .map(|_| {
                        let v = phase.sin() as f32 * 0.5;
                        phase += 2.0 * std::f64::consts::PI * freq / AUDIO_SAMPLE_RATE as f64;
                        v
                    })
                    .collect();
                let len = enc.encode_float(&pcm, &mut out).unwrap();
                let h = AudioHeader {
                    seq,
                    start: seq == 1,
                    capture_us: seq as u64 * 20_000,
                };
                media::frame(&h.encode(), &[&out[..len]])[4..].to_vec()
            })
            .collect()
    }

    /// 单频幅度（Goertzel）
    pub(crate) fn goertzel(x: &[f32], rate: f64, freq: f64) -> f64 {
        let w = 2.0 * std::f64::consts::PI * freq / rate;
        let (mut s1, mut s2) = (0f64, 0f64);
        for &v in x {
            let s = v as f64 + 2.0 * w.cos() * s1 - s2;
            s2 = s1;
            s1 = s;
        }
        (s1 * s1 + s2 * s2 - 2.0 * w.cos() * s1 * s2)
            .max(0.0)
            .sqrt()
            * 2.0
            / x.len().max(1) as f64
    }

    #[test]
    fn wave_formats() {
        // Steam Streaming Microphone 录音端在这台电脑上的设备格式：扩展格式，单声道 44.1 kHz 32 位整数
        let mut ext = vec![0u8; 40];
        ext[..2].copy_from_slice(&WAVE_FORMAT_EXTENSIBLE.to_le_bytes());
        ext[2..4].copy_from_slice(&1u16.to_le_bytes());
        ext[4..8].copy_from_slice(&44_100u32.to_le_bytes());
        ext[12..14].copy_from_slice(&4u16.to_le_bytes());
        ext[14..16].copy_from_slice(&32u16.to_le_bytes());
        ext[16..18].copy_from_slice(&22u16.to_le_bytes());
        ext[24..28].copy_from_slice(&1u32.to_le_bytes());
        let f = Format::parse(&ext).unwrap();
        assert_eq!(
            f,
            Format {
                sample: Sample::I32,
                channels: 1,
                rate: 44_100,
                block_align: 4
            }
        );
        ext[24..28].copy_from_slice(&3u32.to_le_bytes());
        assert_eq!(Format::parse(&ext).unwrap().sample, Sample::F32);
        // 普通的 WAVEFORMATEX：立体声 48 kHz 16 位
        let mut plain = vec![0u8; 18];
        plain[..2].copy_from_slice(&WAVE_FORMAT_PCM.to_le_bytes());
        plain[2..4].copy_from_slice(&2u16.to_le_bytes());
        plain[4..8].copy_from_slice(&48_000u32.to_le_bytes());
        plain[12..14].copy_from_slice(&4u16.to_le_bytes());
        plain[14..16].copy_from_slice(&16u16.to_le_bytes());
        assert_eq!(Format::parse(&plain).unwrap().sample, Sample::I16);
        assert!(Format::parse(&plain[..10]).is_err());
        assert!(Format::parse(&ext[..20]).is_err());
        plain[12..14].copy_from_slice(&2u16.to_le_bytes());
        assert!(
            Format::parse(&plain).is_err(),
            "block too small for 2 × 16 bits"
        );
    }

    #[test]
    fn samples_are_written_in_the_device_format() {
        let f = |sample, channels, block_align| Format {
            sample,
            channels,
            rate: 48_000,
            block_align,
        };
        let mut b = [0xaau8; 8];
        f(Sample::I32, 1, 4).write(&mut b[..4], 1.0);
        assert_eq!(b[..4], i32::MAX.to_le_bytes());
        f(Sample::I16, 2, 4).write(&mut b[..4], -1.0);
        assert_eq!(b[..4], [0x01, 0x80, 0x01, 0x80]);
        f(Sample::I24, 2, 8).write(&mut b, 0.5);
        assert_eq!(
            b,
            [0xff, 0xff, 0x3f, 0xff, 0xff, 0x3f, 0, 0],
            "two 24-bit samples and padding"
        );
        f(Sample::F32, 2, 8).write(&mut b, 2.0);
        assert_eq!(b[..4], 1.0f32.to_le_bytes(), "clamped");
        assert_eq!(b[4..], 1.0f32.to_le_bytes());
    }

    #[test]
    fn resampling_keeps_the_rate() {
        let mut r = Resampler::new(44_100);
        let mut taken = 0usize;
        for _ in 0..44_100 {
            r.next(&mut || {
                taken += 1;
                0.25
            });
        }
        assert!((47_990..=48_010).contains(&taken), "{taken}");
        // 同样的采样率：原样（晚一个采样）
        let mut r = Resampler::new(48_000);
        let mut n = 0.0;
        let got: Vec<f32> = (0..4)
            .map(|_| {
                r.next(&mut || {
                    n += 1.0;
                    n
                })
            })
            .collect();
        assert_eq!(got, [0.0, 1.0, 2.0, 3.0]);
    }

    /// 攒够才开始放；断粮了放静音、重新攒；丢了的包用丢包补偿补上（长度一样），不会越来越晚
    #[test]
    fn playout_buffers_conceals_and_catches_up() {
        let packets = tone_packets(40, 1000.0);
        let mut p = Playout::new().unwrap();
        p.push(&packets[0]);
        p.push(&packets[1]);
        // 40 ms：还没攒够
        assert_eq!(p.queued(), 2 * FRAME);
        assert!((0..100).all(|_| p.next() == 0.0));
        p.push(&packets[2]);
        // 60 ms 攒够了：开始放
        let played: Vec<f32> = (0..3 * FRAME).map(|_| p.next()).collect();
        assert!(played.iter().any(|v| v.abs() > 0.1));
        // 断粮：静音，重新攒
        assert_eq!(p.queued(), 0);
        assert_eq!(p.next(), 0.0);
        p.push(&packets[3]);
        assert_eq!(p.next(), 0.0, "buffering again");
        assert_eq!(p.queued(), FRAME);
        // 第 5、6 包丢了：第 7 包到的时候补上两包
        p.push(&packets[6]);
        assert_eq!(p.queued(), 4 * FRAME);
        // 丢太多不补
        p.push(&packets[20]);
        assert_eq!(p.queued(), 5 * FRAME);
        // 静音之后重新开始的一包（start）前面没有丢东西
        let mut fresh = tone_packets(1, 1000.0).remove(0);
        fresh[4..8].copy_from_slice(&100u32.to_le_bytes());
        p.push(&fresh);
        assert_eq!(p.queued(), 6 * FRAME);
        // 积压太多：只留抖动缓冲那么多
        for pk in &packets[21..] {
            p.push(pk);
        }
        assert!(p.queued() <= MAX && p.queued() >= TARGET, "{}", p.queued());
        // 不是声音包的不管
        p.push(&[1, 2, 3]);
    }

    /// 假的设备：和真的一样按时间取走数据，记下写进去的（单声道 44.1 kHz 32 位整数，和这台电脑上的
    /// Steam Streaming Microphone 一样）
    struct Fake {
        fmt: Format,
        written: Arc<Mutex<Vec<f32>>>,
        start: Instant,
        done: usize,
    }

    impl Output for Fake {
        fn format(&self) -> Format {
            self.fmt
        }
        fn buffered(&mut self) -> Result<(usize, usize)> {
            let played = (self.start.elapsed().as_secs_f64() * self.fmt.rate as f64) as usize;
            // 断粮的设备放的是静音：播放位置照样往前走
            self.done = self.done.max(played);
            Ok((self.done - played, self.fmt.rate as usize / 10))
        }
        fn write(&mut self, frames: usize, fill: &mut dyn FnMut(&mut [u8])) -> Result<()> {
            self.done += frames;
            let mut buf = vec![0u8; frames * self.fmt.block_align];
            fill(&mut buf);
            let mut w = self.written.lock().unwrap();
            w.extend(
                buf.as_chunks::<4>()
                    .0
                    .iter()
                    .map(|s| i32::from_le_bytes(*s) as f32 / 2_147_483_648.0),
            );
            Ok(())
        }
    }

    static FAKE_WRITTEN: LazyLock<Arc<Mutex<Vec<f32>>>> = LazyLock::new(Arc::default);

    fn open_fake() -> Result<Option<Box<dyn Output>>> {
        Ok(Some(Box::new(Fake {
            fmt: Format {
                sample: Sample::I32,
                channels: 1,
                rate: 44_100,
                block_align: 4,
            },
            written: FAKE_WRITTEN.clone(),
            start: Instant::now(),
            done: 0,
        })))
    }

    /// 播放线程：包从队列来，解码、换成设备的采样率和格式写进去；写进去的还是 1 kHz（采样率换对了）
    #[test]
    fn the_render_loop_writes_the_voice_in_the_device_format() {
        let (tx, rx) = sync_channel(QUEUE);
        let stop = AtomicBool::new(false);
        let (status_tx, status) = watch::channel((MicState::Failed, None));
        std::thread::scope(|s| {
            let t = s.spawn(|| render(rx, &stop, &status_tx, open_fake, |_| unreachable!()));
            // 和网络上一样每 20 ms 来一包
            let start = Instant::now();
            for (i, p) in tone_packets(40, 1000.0).into_iter().enumerate() {
                let at = start + Duration::from_millis(20 * i as u64);
                std::thread::sleep(at.saturating_duration_since(Instant::now()));
                tx.send(p).unwrap();
            }
            std::thread::sleep(Duration::from_millis(100));
            stop.store(true, Ordering::Release);
            t.join().unwrap();
        });
        assert_eq!(*status.borrow(), (MicState::Ready, None));
        let w = FAKE_WRITTEN.lock().unwrap();
        // 跳过开头的静音（抖动缓冲）和解码器的前瞻
        let voice: Vec<f32> = w
            .iter()
            .copied()
            .skip_while(|v| v.abs() < 0.05)
            .take(13_000)
            .collect();
        assert!(voice.len() >= 13_000, "{} samples of voice", voice.len());
        // 不是 1 kHz 而是 459 Hz、918 Hz 之类：采样率或者声道没换对
        let at = |f| goertzel(&voice, 44_100.0, f);
        let (tone, other) = (at(1000.0), (at(459.0) + at(700.0) + at(1500.0)) / 3.0);
        assert!(
            tone > 0.15 && tone > other * 20.0,
            "1 kHz {tone:.3}, others {other:.4}"
        );
    }

    /// Real OS objects: force a publisher to exit without Drop, then run startup cleanup,
    /// release a normal lease, and exercise the uninstall hook while a second lease is live.
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    #[tokio::test]
    #[ignore = "publishes a real microphone; needs Core Audio or PipeWire with pactl"]
    async fn native_mic_cleanup() {
        const MODE: &str = "AIRHAND_MIC_CLEANUP_TEST";
        let child = |mode: &str| {
            let mut cmd = std::process::Command::new(std::env::current_exe().unwrap());
            cmd.args([
                "--exact",
                "host::mic::tests::native_mic_cleanup",
                "--ignored",
                "--nocapture",
            ])
            .env(MODE, mode);
            if mode == "crash" {
                cmd.env("AIRHAND_TEST_MIC_GROUP", std::process::id().to_string());
            }
            assert!(cmd.status().unwrap().success());
        };
        let objects = |expected| {
            let deadline = Instant::now() + Duration::from_secs(4);
            loop {
                let n = super::unix_recorder::published_objects();
                if n == expected {
                    break;
                }
                assert!(
                    Instant::now() < deadline,
                    "expected {expected} published objects, found {n}"
                );
                std::thread::sleep(Duration::from_millis(30));
            }
        };
        let input = Arc::new(MicInput::default());
        let ready = || async {
            let mut lease = super::open(7001, &input, (MicState::Ready, None)).unwrap();
            while lease.status().0 == MicState::Preparing {
                tokio::time::timeout(Duration::from_secs(5), lease.changed())
                    .await
                    .unwrap();
            }
            assert_eq!(lease.status(), (MicState::Ready, None));
            objects(if cfg!(target_os = "macos") { 2 } else { 1 });
            lease
        };
        match std::env::var(MODE).as_deref() {
            Ok("crash") => {
                let _live = ready().await;
                std::process::exit(0);
            }
            Ok("check") => {
                child("crash");
                #[cfg(target_os = "macos")]
                {
                    objects(2);
                    super::cleanup_stale().unwrap();
                }
                objects(0);
                drop(ready().await);
                objects(0);
                let _live = ready().await;
                super::shutdown().unwrap();
                objects(0);
                assert_eq!(
                    super::open(7002, &input, (MicState::Ready, None)).err(),
                    Some(MicState::Unsupported)
                );
                super::shutdown().unwrap();
            }
            // Shutdown applies to the entire process. Keep the parent test runner usable.
            _ => child("check"),
        }
    }

    /// End-to-end macOS CoreAudio regression test:
    /// 1) `mic::open` (`CATap` fallback) ALONE feeding a 440 Hz Opus sine wave -> `unix_recorder`
    ///    records non-zero RMS with dominant 440 Hz tone.
    /// 2) `audio::mute::set(_, true)` (`Airhand Host Mute Tap`) opened FIRST, followed by
    ///    `mic::open` feeding a 440 Hz Opus sine wave -> `unix_recorder` STILL records non-zero
    ///    440 Hz RMS while physical speakers stay muted and `HostMute` loopback does NOT echo 440 Hz.
    #[cfg(target_os = "macos")]
    #[test]
    #[ignore = "publishes real CoreAudio CATap devices; requires interactive kTCCServiceAudioCapture grant"]
    fn host_mute_first_then_mic_440hz_unix_recorder() {
        use airhand_proto::session::HostMuteState;

        let _test_guard = WORKERS_TEST_LOCK.lock().unwrap();
        if !supported() || crate::host::audio::mute::snapshot().state == HostMuteState::Unsupported {
            return;
        }

        let rt = tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()
            .unwrap();
        rt.block_on(async {
            let verify_440hz_pass = |session_id: u64, with_host_mute: bool| async move {
                if with_host_mute {
                    let snap = crate::host::audio::mute::set(session_id, true);
                    assert_eq!(
                        snap.state,
                        HostMuteState::On,
                        "failed to enable macOS HostMute first: {:?}",
                        snap.detail
                    );
                }

                let input = Arc::new(MicInput::default());
                let mut lease = super::open(session_id, &input, (MicState::Ready, None)).unwrap();
                while lease.status().0 == MicState::Preparing {
                    tokio::time::timeout(Duration::from_secs(5), lease.changed())
                        .await
                        .expect("timed out waiting for virtual microphone Ready");
                }
                assert_eq!(lease.status(), (MicState::Ready, None));

                let mut rec = super::unix_recorder::Recorder::open()
                    .expect("open independent unix_recorder on test microphone");
                let packets = tone_packets(75, 440.0); // 1.5s of 440 Hz Opus @ 20ms
                let mut recorded = Vec::new();
                let mut mute_loopback = Vec::new();
                let mut mute_rs = crate::host::audio::mute::macos::StereoResampler::default();

                let start = Instant::now();
                for (idx, pkt) in packets.into_iter().enumerate() {
                    let target = start + Duration::from_millis(20 * idx as u64);
                    tokio::time::sleep(target.saturating_duration_since(Instant::now())).await;
                    input.packet(pkt);
                    rec.read(&mut recorded).unwrap();
                    if with_host_mute {
                        let _ = crate::host::audio::mute::macos::read_stereo_48k(
                            &mut mute_loopback,
                            &mut mute_rs,
                        );
                    }
                }
                tokio::time::sleep(Duration::from_millis(120)).await;
                rec.read(&mut recorded).unwrap();
                drop(rec);
                drop(lease);

                if with_host_mute {
                    let snap = crate::host::audio::mute::set(session_id, false);
                    assert_eq!(snap.state, HostMuteState::Off);
                }

                let voice: Vec<f32> = recorded
                    .iter()
                    .copied()
                    .skip_while(|v| v.abs() < 0.05)
                    .collect();
                assert!(
                    voice.len() >= 24_000,
                    "mode(with_host_mute={with_host_mute}): captured too few active samples ({} / {} total)",
                    voice.len(),
                    recorded.len()
                );
                let rms = (voice.iter().map(|v| (*v as f64).powi(2)).sum::<f64>()
                    / voice.len() as f64)
                    .sqrt();
                let g440 = goertzel(&voice, 48_000.0, 440.0);
                let noise = (goertzel(&voice, 48_000.0, 300.0)
                    + goertzel(&voice, 48_000.0, 700.0)
                    + goertzel(&voice, 48_000.0, 1000.0))
                    / 3.0;
                assert!(
                    rms > 0.10 && g440 > 0.15 && g440 > noise * 20.0,
                    "mode(with_host_mute={with_host_mute}): rms={rms:.4} g440={g440:.4} noise={noise:.5}"
                );

                if with_host_mute && mute_loopback.len() >= 9600 {
                    let left: Vec<f32> = mute_loopback.iter().step_by(2).copied().collect();
                    let leak_440 = goertzel(&left, 48_000.0, 440.0);
                    assert!(
                        leak_440 < 0.01,
                        "HostMute leaked Airhand's own 440 Hz mic playout into speaker loopback ({leak_440:.4})"
                    );
                }
            };

            verify_440hz_pass(7101, false).await;
            verify_440hz_pass(7102, true).await;
        });
    }

    /// Serializes unit tests that mutate the process-global `WORKERS` state.
    static WORKERS_TEST_LOCK: Mutex<()> = Mutex::new(());

    /// 同一时刻只给一个会话；放开之后别的会话能用，等着的会话收到通知
    #[test]
    fn one_session_at_a_time() {
        let _test_guard = WORKERS_TEST_LOCK.lock().unwrap();
        if !supported() {
            return;
        }
        let mut changed = owner_changed();
        changed.mark_unchanged();
        let input = Arc::new(MicInput::default());
        let open = |id, input: &Arc<_>| open_with(id, input, (MicState::Ready, None), |_, _, _| {});
        let a = open(101, &input).unwrap();
        assert_eq!(open(102, &input).err(), Some(MicState::Busy));
        assert!(changed.has_changed().unwrap());
        changed.mark_unchanged();
        drop(a);
        assert!(changed.has_changed().unwrap());
        assert!(OWNER.borrow().is_none());
        let b = open(102, &input).unwrap();
        // 打开了才把包交给播放线程
        input.packet(vec![1, 2, 3]);
        drop(b);
        assert!(input.tx.lock().unwrap().is_none());
    }

    /// Regression test (Codex R3 P1 #1): verifies that concurrent `schedule_with`, a worker
    /// blocked on an external mutex (`DEFAULT_INPUT_LOCK`-equivalent), and `stop()` never
    /// deadlock and never spawn a replacement thread after `stop()` begins.
    #[cfg(any(target_os = "macos", windows))]
    #[test]
    fn deferred_recovery_stop_and_reschedule_never_deadlock() {
        use std::sync::Barrier;

        let ctrl = Arc::new(DeferredRecoveryController::new());
        let shared_lock = Arc::new(Mutex::new(()));
        let worker_entered = Arc::new(Barrier::new(2));
        let hold_guard = shared_lock.lock().unwrap();

        let lock_for_worker = Arc::clone(&shared_lock);
        let entered_for_worker = Arc::clone(&worker_entered);
        let entered_once = Arc::new(AtomicBool::new(false));
        let entered_flag = Arc::clone(&entered_once);

        ctrl.schedule_with(Duration::from_millis(1), move |state| {
            if !entered_flag.swap(true, Ordering::AcqRel) {
                entered_for_worker.wait();
            }
            let _g = lock_for_worker.lock().unwrap();
            !state.0.lock().unwrap().stop
        });

        // Wait until the deferred worker is actively running and about to block on `shared_lock`.
        worker_entered.wait();

        // Spawn a concurrent `stop()` thread while `shared_lock` is still held (reproducing the
        // 3-thread cycle from R3 P1 #1).
        let ctrl_for_stop = Arc::clone(&ctrl);
        let stopper = std::thread::spawn(move || {
            ctrl_for_stop.stop();
        });

        // Wait until `stop()` has set the stop flag and moved to joining without holding locks.
        let deadline = Instant::now() + Duration::from_secs(2);
        while !ctrl.is_stopped() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(1));
        }
        assert!(ctrl.is_stopped(), "stop() did not set stop flag promptly");

        // Release `shared_lock` BEFORE rescheduling (matching `restore_default_before_drop`),
        // then attempt a concurrent `schedule_with` after stop has begun.
        drop(hold_guard);
        ctrl.schedule_with(Duration::from_millis(1), |_| true);

        stopper.join().expect("stopper thread panicked");
        assert!(ctrl.is_stopped());
        assert!(
            ctrl.thread.lock().unwrap().is_none(),
            "post-stop schedule must not spawn a new worker thread"
        );
    }

    /// Regression test (Codex R4 P2 #3): a `schedule_with()` arriving while an earlier attempt
    /// is still executing and about to return `false` MUST NOT be lost — the worker must run a
    /// second attempt automatically without requiring a third notification.
    #[cfg(any(target_os = "macos", windows))]
    #[test]
    fn deferred_recovery_preserves_reschedule_during_attempt() {
        use std::sync::atomic::AtomicUsize;
        use std::sync::Barrier;

        let ctrl = Arc::new(DeferredRecoveryController::new());
        let in_attempt1 = Arc::new(Barrier::new(2));
        let allow_finish1 = Arc::new(Barrier::new(2));
        let attempt2_done = Arc::new(Barrier::new(2));
        let count = Arc::new(AtomicUsize::new(0));

        let b_in = Arc::clone(&in_attempt1);
        let b_fin = Arc::clone(&allow_finish1);
        let b_done2 = Arc::clone(&attempt2_done);
        let c = Arc::clone(&count);

        ctrl.schedule_with(Duration::ZERO, move |_| {
            let n = c.fetch_add(1, Ordering::AcqRel) + 1;
            if n == 1 {
                b_in.wait();
                b_fin.wait();
                // Older attempt reports "resolved" (false) AFTER a new schedule arrived.
                false
            } else {
                if n == 2 {
                    b_done2.wait();
                }
                false
            }
        });

        // Wait until attempt 1 is mid-execution, then schedule a new recovery BEFORE attempt 1 returns false.
        in_attempt1.wait();
        ctrl.schedule_with(Duration::ZERO, |_| false);
        allow_finish1.wait();

        // Attempt 2 must fire automatically with no third schedule call.
        attempt2_done.wait();
        assert_eq!(count.load(Ordering::Acquire), 2);
        ctrl.stop();
    }

    /// Regression test (Codex R4 P1 #1 & R5 P2 #4): exercises the REAL production
    /// `DEFAULT_INPUT_LOCK`, `WORKER_LIVE`, `run_macos_deferred_teardown_if_idle`, and
    /// `publish_serialized` boundaries with a barrier — removing the lock in `publish_serialized`
    /// or removing the `WORKER_LIVE` check in `run_macos_deferred_teardown_if_idle` causes this
    /// test to fail immediately.
    #[cfg(target_os = "macos")]
    #[test]
    fn macos_deferred_cleanup_skips_device_teardown_when_new_lease_opens() {
        use std::sync::Barrier;

        let _test_guard = WORKERS_TEST_LOCK.lock().unwrap();
        let torn_down = Arc::new(AtomicBool::new(false));
        let in_deferred_cs = Arc::new(AtomicBool::new(false));
        let overlapped = Arc::new(AtomicBool::new(false));

        let ready_to_teardown = Arc::new(Barrier::new(2));
        let lease_marked_live = Arc::new(Barrier::new(2));

        let td1 = Arc::clone(&torn_down);
        let in_cs1 = Arc::clone(&in_deferred_cs);
        let b_ready = Arc::clone(&ready_to_teardown);
        let b_live = Arc::clone(&lease_marked_live);

        let deferred = std::thread::spawn(move || {
            let _g = DEFAULT_INPUT_LOCK.lock().unwrap();
            in_cs1.store(true, Ordering::Release);
            b_ready.wait();
            b_live.wait();
            run_macos_deferred_teardown_if_idle(|| {
                td1.store(true, Ordering::Release);
            });
            in_cs1.store(false, Ordering::Release);
        });

        // Wait until deferred worker holds the real DEFAULT_INPUT_LOCK and is poised before teardown.
        ready_to_teardown.wait();
        // Simulate new lease opening: acquire real WorkerLiveGuard and attempt serialized publication.
        let _live_guard = WorkerLiveGuard::acquire();

        let in_cs2 = Arc::clone(&in_deferred_cs);
        let ov2 = Arc::clone(&overlapped);
        let publisher = std::thread::spawn(move || {
            publish_serialized(|| {
                if in_cs2.load(Ordering::Acquire) {
                    ov2.store(true, Ordering::Release);
                }
            });
        });

        // Give publisher a brief window to contend on DEFAULT_INPUT_LOCK before releasing deferred.
        std::thread::sleep(Duration::from_millis(15));
        lease_marked_live.wait();

        deferred.join().unwrap();
        publisher.join().unwrap();

        assert!(
            !overlapped.load(Ordering::Acquire),
            "publish_serialized must mutually exclude deferred cleanup under DEFAULT_INPUT_LOCK"
        );
        assert!(
            !torn_down.load(Ordering::Acquire),
            "run_macos_deferred_teardown_if_idle must skip teardown once WORKER_LIVE is set"
        );
    }

    /// Regression test (Codex v0.4.20 R1 P1 #5 + R2 P1 #2 + R2 P2 #7):
    /// Decoupled from OS version availability (`open_with_checked(true, ...)`), verifies that:
    /// 1) `DriverMaintenanceGuard` rejects concurrent maintenance, `open_with_checked` -> `Busy`,
    ///    and `probe()` -> `Busy`.
    /// 2) Dropping the guard (completion or user cancellation) notifies `owner_changed()` so a
    ///    waiting session wakes up and opens cleanly with NO second external request.
    #[cfg(target_os = "macos")]
    #[test]
    fn driver_maintenance_guard_blocks_open_and_wakes_waiter_via_owner_changed() {
        let _test_guard = WORKERS_TEST_LOCK.lock().unwrap();
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let input = Arc::new(MicInput::default());
        let mut owner_rx = owner_changed();
        owner_rx.mark_unchanged();

        let guard = try_begin_driver_maintenance().expect("initial maintenance reservation");
        assert!(
            owner_rx.has_changed().unwrap(),
            "entering maintenance must publish availability change"
        );
        owner_rx.mark_unchanged();

        assert!(
            try_begin_driver_maintenance().is_err(),
            "second concurrent maintenance must be rejected"
        );
        assert_eq!(
            rt.block_on(probe(9001)),
            (MicState::Busy, None),
            "probe must report Busy while driver maintenance is active"
        );
        assert_eq!(
            open_with_checked(true, 9001, &input, (MicState::Ready, None), |_, _, _| {}).err(),
            Some(MicState::Busy),
            "open_with_checked must reject new lease while driver maintenance is active"
        );

        // Simulate a stale negative legacy HAL cache entry populated mid-reload, then drop guard:
        // cache MUST already be cleared by the moment `owner_changed()` wakes the waiting session.
        native::test_seed_legacy_hal_cache(false);
        assert!(!native::test_legacy_hal_cache_is_empty());

        // Simulate a session waiting on `owner_changed().changed()` without any second external request.
        let woken = rt.block_on(async {
            let waiter = tokio::spawn(async move {
                owner_rx.changed().await.is_ok() && native::test_legacy_hal_cache_is_empty()
            });
            tokio::task::yield_now().await;
            drop(guard);
            tokio::time::timeout(Duration::from_secs(2), waiter)
                .await
                .expect("waiter timed out waiting for maintenance wakeup")
                .expect("waiter task panicked")
        });
        assert!(
            woken,
            "dropping DriverMaintenanceGuard must invalidate HAL cache BEFORE waking owner_changed()"
        );

        let lease = open_with_checked(true, 9001, &input, (MicState::Ready, None), |_, _, _| {})
            .expect("waiting session must open immediately after wakeup");
        drop(lease);
    }

    /// Regression test (Codex v0.4.20 R3 P1 #1): verifies the full dynamic macOS 13.0–14.1
    /// mid-session lifecycle on a SINGLE `MicInput` sink bound before driver install:
    /// 1) Pre-install (`supported=false`): packets sent to the bound `MicInput` are safely dropped
    ///    and `open_with_checked(false)` returns `Unsupported`.
    /// 2) Mid-session driver install (`DriverMaintenanceGuard` drop): `owner_changed()` wakes the
    ///    session, `open_with_checked(true)` opens a lease, and non-zero voice packets delivered
    ///    through the SAME pre-bound `MicInput` reach the playback worker intact.
    /// 3) Mid-session driver uninstall (`DriverMaintenanceGuard` drop): `owner_changed()` wakes
    ///    even when `supported` transitions back to `false`, cleanly observing `Unsupported`.
    #[cfg(target_os = "macos")]
    #[test]
    fn mid_session_dynamic_install_delivers_audio_and_uninstall_wakes_to_unsupported() {
        let _test_guard = WORKERS_TEST_LOCK.lock().unwrap();
        let input = Arc::new(MicInput::default());
        let mut owner_rx = owner_changed();
        owner_rx.mark_unchanged();

        // Phase 1: Session starts on macOS 13.0–14.1 without HAL (`supported = false`).
        assert_eq!(
            open_with_checked(false, 9101, &input, (MicState::Ready, None), |_, _, _| {}).err(),
            Some(MicState::Unsupported)
        );
        // Bound MicSink safely drops packets when no lease is active.
        input.packet(vec![0xAA, 0xBB, 0xCC]);

        // Phase 2: Mid-session HAL install via DriverMaintenanceGuard -> wakes owner_rx.
        let maint_install = try_begin_driver_maintenance().expect("enter install maintenance");
        owner_rx.mark_unchanged();
        drop(maint_install);
        assert!(
            owner_rx.has_changed().unwrap(),
            "finishing install maintenance must wake session"
        );

        // Now `supported = true`: open lease on the SAME pre-bound MicInput and verify non-zero packet delivery.
        static RECEIVED_NONZERO: AtomicBool = AtomicBool::new(false);
        RECEIVED_NONZERO.store(false, Ordering::Release);
        let lease = open_with_checked(true, 9101, &input, (MicState::Ready, None), |rx, stop, _| {
            while !stop.load(Ordering::Acquire) {
                match rx.recv_timeout(Duration::from_millis(20)) {
                    Ok(pkt) if pkt.iter().any(|&b| b != 0) => {
                        RECEIVED_NONZERO.store(true, Ordering::Release);
                        break;
                    }
                    Ok(_) => {}
                    Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {}
                    Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => break,
                }
            }
        })
        .expect("mid-session open after install must succeed");

        input.packet(vec![0x11, 0x22, 0x33, 0x44]);
        let deadline = Instant::now() + Duration::from_secs(2);
        while !RECEIVED_NONZERO.load(Ordering::Acquire) && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(
            RECEIVED_NONZERO.load(Ordering::Acquire),
            "pre-bound MicInput must deliver real non-zero packets after mid-session install"
        );
        drop(lease);

        // Phase 3: Mid-session uninstall -> maintenance drop wakes session back to Unsupported.
        let maint_uninstall = try_begin_driver_maintenance().expect("enter uninstall maintenance");
        owner_rx.mark_unchanged();
        drop(maint_uninstall);
        assert!(
            owner_rx.has_changed().unwrap(),
            "finishing uninstall maintenance must wake session even when supported becomes false"
        );
        assert_eq!(
            open_with_checked(false, 9101, &input, (MicState::Ready, None), |_, _, _| {}).err(),
            Some(MicState::Unsupported)
        );
    }

    /// Platform-gated live `open_with` maintenance test (skipped cleanly when host lacks mic support).
    #[cfg(target_os = "macos")]
    #[test]
    fn driver_maintenance_live_open_with_when_supported() {
        let _test_guard = WORKERS_TEST_LOCK.lock().unwrap();
        if !supported() {
            return;
        }
        let input = Arc::new(MicInput::default());
        let guard = try_begin_driver_maintenance().expect("initial maintenance reservation");
        assert_eq!(
            open_with(9002, &input, (MicState::Ready, None), |_, _, _| {}).err(),
            Some(MicState::Busy)
        );
        drop(guard);
        let lease = open_with(9002, &input, (MicState::Ready, None), |_, _, _| {})
            .expect("open_with must succeed after maintenance guard drops");
        drop(lease);
    }
}
