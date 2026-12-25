//! 被控端外放静音（只把声音传给控制端，被控端物理扬声器不出声）协调器：
//! 跨会话引用计数、全局状态广播、异常退出自愈。
//!
//! * 任意一个控制端会话请求开启即静音；最后一个开启该选项的会话关闭或断开（[`HostMuteLease`] Drop）
//!   时自动恢复被控端扬声器；
//! * macOS 14.2+：通过 CoreAudio Process Tap（`CATapMuted`）零驱动原地静音硬件外放并直出未静音 PCM；
//! * Windows：切换到系统已安装的虚拟扬声器（如免费轻量的 VB-Cable，不依赖 Steam），断开时还原默认设备。

#[cfg(target_os = "macos")]
pub(crate) mod macos;
#[cfg(any(windows, test))]
pub(crate) mod windows;

use std::collections::HashSet;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{LazyLock, Mutex};

use airhand_proto::session::HostMuteState;
use tokio::sync::watch;
use tracing::{info, warn};

/// 发给控制端的状态与可选排查信息
pub type Status = (HostMuteState, Option<String>);

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Snapshot {
    pub state: HostMuteState,
    pub detail: Option<String>,
}

impl Snapshot {
    fn initial(supported: bool) -> Self {
        Self {
            state: if supported {
                HostMuteState::Off
            } else {
                HostMuteState::Unsupported
            },
            detail: None,
        }
    }

    pub fn status(&self) -> Status {
        (self.state, self.detail.clone())
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum MuteError {
    #[cfg_attr(not(windows), allow(dead_code))]
    NeedsVirtualAudio,
    /// macOS 锁屏状态下尚未确认系统录音 Tap 权限时延后启用，避免 TCC 弹窗被锁屏遮挡导致阻塞
    #[cfg_attr(not(target_os = "macos"), allow(dead_code))]
    ScreenLocked,
    Failed(String),
}

struct Coordinator {
    supported: bool,
    wanted: HashSet<u64>,
    active: bool,
    state: HostMuteState,
    detail: Option<String>,
}

impl Coordinator {
    fn new(supported: bool) -> Self {
        Self {
            supported,
            wanted: HashSet::new(),
            active: false,
            state: if supported {
                HostMuteState::Off
            } else {
                HostMuteState::Unsupported
            },
            detail: None,
        }
    }

    fn snapshot(&self) -> Snapshot {
        Snapshot {
            state: self.state,
            detail: self.detail.clone(),
        }
    }

    fn begin_enable(&mut self, session_id: u64) -> bool {
        if !self.supported {
            return false;
        }
        if self.active {
            self.wanted.insert(session_id);
            self.state = HostMuteState::On;
            self.detail = None;
            return false;
        }
        true
    }

    fn finish_enable(&mut self, session_id: u64, res: Result<(), MuteError>) -> Snapshot {
        match res {
            Ok(()) => {
                self.wanted.insert(session_id);
                self.active = true;
                self.state = HostMuteState::On;
                self.detail = None;
            }
            Err(MuteError::NeedsVirtualAudio) => {
                self.wanted.clear();
                self.active = false;
                self.state = HostMuteState::NeedsVirtualAudio;
                self.detail = None;
            }
            Err(MuteError::ScreenLocked) => {
                self.wanted.clear();
                self.active = false;
                self.state = HostMuteState::Off;
                self.detail = None;
            }
            Err(MuteError::Failed(detail)) => {
                self.wanted.clear();
                self.active = false;
                self.state = HostMuteState::Failed;
                self.detail = Some(detail);
            }
        }
        self.snapshot()
    }

    fn begin_disable(&mut self, session_id: u64) -> bool {
        if !self.supported {
            return false;
        }
        self.wanted.remove(&session_id);
        if !self.active {
            if self.wanted.is_empty() {
                self.state = HostMuteState::Off;
                self.detail = None;
            }
            return false;
        }
        self.wanted.is_empty()
    }

    fn finish_disable(&mut self, res: Result<(), MuteError>) -> Snapshot {
        if let Err(e) = res {
            warn!(?e, "restoring host audio output failed");
        }
        self.active = false;
        self.state = HostMuteState::Off;
        self.detail = None;
        self.snapshot()
    }
    fn reset_inactive(&mut self) -> Snapshot {
        self.wanted.clear();
        self.active = false;
        self.state = if self.supported {
            HostMuteState::Off
        } else {
            HostMuteState::Unsupported
        };
        self.detail = None;
        self.snapshot()
    }
}

fn platform_supported() -> bool {
    #[cfg(target_os = "macos")]
    {
        macos::supported()
    }
    #[cfg(windows)]
    {
        windows::supported()
    }
    #[cfg(not(any(target_os = "macos", windows)))]
    {
        false
    }
}

fn platform_still_active() -> bool {
    #[cfg(target_os = "macos")]
    {
        true
    }
    #[cfg(windows)]
    {
        windows::check_still_active()
    }
    #[cfg(not(any(target_os = "macos", windows)))]
    {
        false
    }
}

fn platform_set_enabled(on: bool) -> Result<(), MuteError> {
    #[cfg(target_os = "macos")]
    {
        macos::set_enabled(on)
    }
    #[cfg(windows)]
    {
        windows::set_enabled(on)
    }
    #[cfg(not(any(target_os = "macos", windows)))]
    {
        let _ = on;
        Err(MuteError::Failed("host audio mute unsupported".into()))
    }
}

#[cfg_attr(not(any(target_os = "macos", windows)), allow(dead_code))]
pub(crate) fn cleanup_stale() -> Result<(), String> {
    #[cfg(target_os = "macos")]
    {
        macos::cleanup_stale()
    }
    #[cfg(windows)]
    {
        windows::cleanup_stale()
    }
    #[cfg(not(any(target_os = "macos", windows)))]
    {
        Ok(())
    }
}

static STATE: LazyLock<Mutex<Coordinator>> =
    LazyLock::new(|| Mutex::new(Coordinator::new(platform_supported())));
static OP_LOCK: Mutex<()> = Mutex::new(());
static BROADCAST: LazyLock<watch::Sender<Snapshot>> =
    LazyLock::new(|| watch::Sender::new(Snapshot::initial(platform_supported())));
static ACTIVE_FLAG: AtomicBool = AtomicBool::new(false);
static GENERATION: AtomicU64 = AtomicU64::new(0);

/// 当前被控端外放是否处于静音态
pub(crate) fn is_active() -> bool {
    ACTIVE_FLAG.load(Ordering::Acquire)
}

/// 每次开启或关闭被控端外放静音时递增，供 `audio::capture_loop` 即时切换采集源
pub(crate) fn generation() -> u64 {
    GENERATION.load(Ordering::Acquire)
}

pub fn subscribe() -> watch::Receiver<Snapshot> {
    BROADCAST.subscribe()
}

pub fn snapshot() -> Snapshot {
    BROADCAST.borrow().clone()
}

fn publish(snap: &Snapshot) {
    let now_active = snap.state == HostMuteState::On;
    let prev_active = ACTIVE_FLAG.swap(now_active, Ordering::AcqRel);
    if now_active != prev_active {
        GENERATION.fetch_add(1, Ordering::AcqRel);
    }
    BROADCAST.send_if_modified(|cur| {
        if cur != snap {
            *cur = snap.clone();
            true
        } else {
            false
        }
    });
}

/// 会话请求开启或关闭被控端外放静音（在 `spawn_blocking` 上调用）。
pub fn set(session_id: u64, enabled: bool) -> Snapshot {
    let _op = OP_LOCK.lock().unwrap();
    let snap = if enabled {
        let was_marked_active = STATE.lock().unwrap().active;
        let mut recovered_override = false;
        if was_marked_active && !platform_still_active() {
            recovered_override = true;
            let mut g = STATE.lock().unwrap();
            g.active = false;
            g.state = HostMuteState::Off;
            g.detail = None;
        }
        let need_call = {
            let mut g = STATE.lock().unwrap();
            let need = g.begin_enable(session_id);
            if !need {
                let s = g.snapshot();
                drop(g);
                publish(&s);
                return s;
            }
            need
        };
        let res = if need_call {
            platform_set_enabled(true)
        } else {
            Ok(())
        };
        let mut g = STATE.lock().unwrap();
        let s = g.finish_enable(session_id, res);
        drop(g);
        if recovered_override && s.state == HostMuteState::On {
            // Bump generation even when transitioning On -> (externally overridden) -> On so
            // `audio::capture_loop` immediately reopens loopback on the re-selected virtual speaker.
            GENERATION.fetch_add(1, Ordering::AcqRel);
        }
        info!(session = session_id, state = ?s.state, "host audio mute enable processed");
        s
    } else {
        let need_call = {
            let mut g = STATE.lock().unwrap();
            let need = g.begin_disable(session_id);
            if !need {
                let s = g.snapshot();
                drop(g);
                publish(&s);
                return s;
            }
            need
        };
        let res = if need_call {
            platform_set_enabled(false)
        } else {
            Ok(())
        };
        let mut g = STATE.lock().unwrap();
        let s = g.finish_disable(res);
        info!(session = session_id, state = ?s.state, "host audio mute disable processed");
        s
    };
    publish(&snap);
    snap
}

/// 当被控端默认输出设备被用户在系统中手动切走或虚拟声卡离线时调用：
/// 在 `OP_LOCK` 下核实底层静音已失效后清空租约并广播 `Off`，避免控制端停留在陈旧的 `On`。
#[cfg_attr(not(windows), allow(dead_code))]
pub(crate) fn reconcile_external_change() {
    if !is_active() {
        return;
    }
    let _op = OP_LOCK.lock().unwrap();
    if !is_active() || platform_still_active() {
        return;
    }
    let snap = STATE.lock().unwrap().reset_inactive();
    info!("host audio mute externally overridden; resetting state to Off");
    publish(&snap);
}

/// 服务被控端（如 Windows `--agent`）退出时同步关闭外放静音并还原原默认输出设备。
#[cfg_attr(not(windows), allow(dead_code))]
pub(crate) fn shutdown() {
    let _op = OP_LOCK.lock().unwrap();
    let should_disable = {
        let mut g = STATE.lock().unwrap();
        if !g.active && g.wanted.is_empty() {
            return;
        }
        let was_active = g.active && g.supported;
        g.wanted.clear();
        was_active
    };
    let res = if should_disable {
        platform_set_enabled(false)
    } else {
        Ok(())
    };
    let snap = {
        let mut g = STATE.lock().unwrap();
        g.finish_disable(res)
    };
    info!(state = ?snap.state, "host audio mute shut down");
    publish(&snap);
}

/// 单个会话的被控端外放静音租约：Drop 时自动撤销请求，防止异常断开后被控端一直没声音。
pub struct HostMuteLease {
    session_id: u64,
    active: bool,
}

impl HostMuteLease {
    pub fn new(session_id: u64) -> Self {
        Self {
            session_id,
            active: false,
        }
    }

    pub fn set_active(&mut self, active: bool) -> bool {
        let prev = self.active;
        self.active = active;
        prev
    }

    pub async fn release(&mut self) {
        if std::mem::take(&mut self.active) {
            let id = self.session_id;
            let handle = tokio::task::spawn_blocking(move || set(id, false));
            if tokio::time::timeout(std::time::Duration::from_secs(2), handle)
                .await
                .is_err()
            {
                warn!(
                    session = id,
                    "host mute release timed out; continuing disconnect cleanup in background"
                );
            }
        }
    }
}

impl Drop for HostMuteLease {
    fn drop(&mut self) {
        if std::mem::take(&mut self.active) {
            let id = self.session_id;
            let _ = std::thread::Builder::new()
                .name("airhand-hostmute-drop".into())
                .spawn(move || {
                    let _ = set(id, false);
                });
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn multi_session_refcount_and_error_recovery() {
        let mut c = Coordinator::new(true);
        assert_eq!(c.snapshot().state, HostMuteState::Off);

        // Session 1 enables -> needs platform call
        assert!(c.begin_enable(1));
        let s = c.finish_enable(1, Ok(()));
        assert_eq!(s.state, HostMuteState::On);

        // Session 2 also enables -> already active, no duplicate platform call
        assert!(!c.begin_enable(2));
        assert_eq!(c.snapshot().state, HostMuteState::On);

        // Session 1 disconnects -> Session 2 still holds lease, stay On
        assert!(!c.begin_disable(1));
        assert_eq!(c.snapshot().state, HostMuteState::On);

        // Session 2 disconnects -> last holder gone, disable platform mute
        assert!(c.begin_disable(2));
        let s = c.finish_disable(Ok(()));
        assert_eq!(s.state, HostMuteState::Off);

        // Missing virtual audio on Windows -> reports NeedsVirtualAudio cleanly without leaking wanted
        assert!(c.begin_enable(3));
        let s = c.finish_enable(3, Err(MuteError::NeedsVirtualAudio));
        assert_eq!(s.state, HostMuteState::NeedsVirtualAudio);
        assert!(!c.active);
        assert!(c.wanted.is_empty());

        // Disabling resets cleanly to Off
        assert!(!c.begin_disable(3));
        assert_eq!(c.snapshot().state, HostMuteState::Off);

        // ScreenLocked on macOS defers cleanly to Off without error detail or leaked lease
        assert!(c.begin_enable(4));
        let s = c.finish_enable(4, Err(MuteError::ScreenLocked));
        assert_eq!(s.state, HostMuteState::Off);
        assert_eq!(s.detail, None);
        assert!(!c.active);
        assert!(c.wanted.is_empty());

        // External override reset clears all active leases and transitions cleanly to Off;
        // re-enable after external override triggers a fresh platform enable call.
        assert!(c.begin_enable(10));
        assert_eq!(c.finish_enable(10, Ok(())).state, HostMuteState::On);
        assert!(!c.begin_enable(11));
        assert_eq!(c.wanted.len(), 2);
        let reset = c.reset_inactive();
        assert_eq!(reset.state, HostMuteState::Off);
        assert!(!c.active);
        assert!(c.wanted.is_empty());
        assert!(c.begin_enable(10));
    }
}
