//! 被控端隐私屏（防窥黑屏）协调器：跨会话引用计数、本机紧急退出、托盘状态同步。
//!
//! * 多个控制端会话可各自请求开启隐私屏（[`set`] / [`PrivacyLease`]）：只要至少有一个会话开启，
//!   本机屏幕即保持黑屏；最后一个请求会话关闭、断开或被踢出时（[`PrivacyLease`] Drop）自动恢复；
//! * 本机用户触发紧急退出（物理 `Esc` 连按 3 次、macOS `Ctrl+Opt+Esc` 或托盘“关闭隐私屏”）时，
//!   立即撤销所有会话的请求、关闭黑屏，并递增 [`Snapshot::local_exit_seq`]，各会话据此向控制端发送
//!   `HostMsg::Privacy(Off)` 与 `Notice::PrivacyLocalExit`；
//! * 平台实现负责在独立通道（macOS 主线程 `NSWindow` + `SCContentFilter` 排除；Windows 独立 DPI 感知 GUI 线程 +
//!   `WDA_EXCLUDEFROMCAPTURE`）创建和销毁黑屏，不阻塞采集 / 编码 / 输入线程。

#[cfg(target_os = "macos")]
pub(crate) mod macos;
#[cfg_attr(not(any(target_os = "macos", windows)), allow(dead_code))]
pub(crate) mod wallpaper;
#[cfg(windows)]
pub(crate) mod windows;

use std::collections::HashSet;
use std::sync::{LazyLock, Mutex};

use airhand_proto::session::PrivacyState;
use tokio::sync::watch;
use tracing::{info, warn};

use crate::status::StatusHub;

/// 发给控制端的状态：状态码与排查用的英文技术信息
pub type Status = (PrivacyState, Option<String>);

/// 隐私屏的全局快照（通过 watch 广播给所有活动会话）
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Snapshot {
    pub state: PrivacyState,
    pub detail: Option<String>,
    /// 本机用户主动退出隐私屏的递增序号：会话据此发送 `Notice::PrivacyLocalExit`
    pub local_exit_seq: u64,
}

impl Snapshot {
    fn initial(supported: bool) -> Self {
        Self {
            state: if supported {
                PrivacyState::Off
            } else {
                PrivacyState::Unsupported
            },
            detail: None,
            local_exit_seq: 0,
        }
    }

    pub fn status(&self) -> Status {
        (self.state, self.detail.clone())
    }
}

/// 纯逻辑状态机（与平台后端解耦，便于单元测试多会话引用计数与本机紧急退出）
struct Coordinator {
    supported: bool,
    wanted: HashSet<u64>,
    active: bool,
    state: PrivacyState,
    detail: Option<String>,
    local_exit_seq: u64,
}

impl Coordinator {
    fn new(supported: bool) -> Self {
        Self {
            supported,
            wanted: HashSet::new(),
            active: false,
            state: if supported {
                PrivacyState::Off
            } else {
                PrivacyState::Unsupported
            },
            detail: None,
            local_exit_seq: 0,
        }
    }

    fn snapshot(&self) -> Snapshot {
        Snapshot {
            state: self.state,
            detail: self.detail.clone(),
            local_exit_seq: self.local_exit_seq,
        }
    }

    /// 准备为 `session_id` 开启隐私屏：若需要调用平台 API 开启黑屏则返回 `true`；否则已就地更新状态
    fn begin_enable(&mut self, session_id: u64) -> bool {
        if !self.supported {
            return false;
        }
        if self.active {
            self.wanted.insert(session_id);
            self.state = PrivacyState::On;
            self.detail = None;
            return false;
        }
        true
    }

    fn finish_enable(&mut self, session_id: u64, res: Result<(), String>) -> Snapshot {
        match res {
            Ok(()) => {
                self.wanted.insert(session_id);
                self.active = true;
                self.state = PrivacyState::On;
                self.detail = None;
            }
            Err(detail) => {
                self.wanted.remove(&session_id);
                self.active = false;
                self.state = PrivacyState::Failed;
                self.detail = Some(detail);
            }
        }
        self.snapshot()
    }

    /// 准备为 `session_id` 关闭隐私屏：若所有请求都已撤回且当前黑屏处于激活状态则返回 `true`
    fn begin_disable(&mut self, session_id: u64) -> bool {
        if !self.supported {
            return false;
        }
        self.wanted.remove(&session_id);
        if self.wanted.is_empty() && self.active {
            return true;
        }
        if self.wanted.is_empty() {
            self.state = PrivacyState::Off;
            self.detail = None;
        }
        false
    }

    fn finish_disable(&mut self) -> Snapshot {
        if self.wanted.is_empty() {
            self.active = false;
            self.state = PrivacyState::Off;
            self.detail = None;
        }
        self.snapshot()
    }

    /// 检查是否需要处理本机紧急退出：返回 `Some(need_platform_off)`，`None` 表示原本就是关闭状态
    fn begin_local_exit(&self) -> Option<bool> {
        if !self.supported {
            return None;
        }
        if !self.active && self.wanted.is_empty() && self.state != PrivacyState::Failed {
            return None;
        }
        Some(self.active)
    }

    fn finish_local_exit(&mut self) -> Snapshot {
        let was_active = self.active || !self.wanted.is_empty();
        self.wanted.clear();
        self.active = false;
        self.state = PrivacyState::Off;
        self.detail = None;
        if was_active {
            self.local_exit_seq += 1;
        }
        self.snapshot()
    }

    #[cfg(test)]
    fn enable(
        &mut self,
        session_id: u64,
        backend_set: impl FnOnce(bool) -> Result<(), String>,
    ) -> Snapshot {
        if !self.begin_enable(session_id) {
            return self.snapshot();
        }
        let res = backend_set(true);
        self.finish_enable(session_id, res)
    }

    #[cfg(test)]
    fn disable(
        &mut self,
        session_id: u64,
        backend_set: impl FnOnce(bool) -> Result<(), String>,
    ) -> Snapshot {
        if !self.begin_disable(session_id) {
            return self.snapshot();
        }
        let _ = backend_set(false);
        self.finish_disable()
    }

    #[cfg(test)]
    fn disable_all_local(
        &mut self,
        backend_set: impl FnOnce(bool) -> Result<(), String>,
    ) -> Option<Snapshot> {
        let need_off = self.begin_local_exit()?;
        if need_off {
            let _ = backend_set(false);
        }
        Some(self.finish_local_exit())
    }
}

/// 序列化所有平台黑屏操作，避免并发切换 / 销毁时与状态机交错
static OP_LOCK: Mutex<()> = Mutex::new(());
static STATE: LazyLock<Mutex<Coordinator>> =
    LazyLock::new(|| Mutex::new(Coordinator::new(platform_supported())));
static WATCH: LazyLock<watch::Sender<Snapshot>> =
    LazyLock::new(|| watch::Sender::new(Snapshot::initial(platform_supported())));
static HUB: Mutex<Option<StatusHub>> = Mutex::new(None);
/// 当前生效的隐私屏自定义壁纸路径（启动时从 `config::settings()` 初始化，运行期由 `reload_wallpaper` 更新）
static WALLPAPER: LazyLock<Mutex<Option<String>>> =
    LazyLock::new(|| Mutex::new(crate::config::settings().privacy_wallpaper.clone()));

/// 本平台是否支持隐私屏（macOS / Windows 支持）
#[allow(dead_code)]
pub fn supported() -> bool {
    platform_supported()
}

/// 当前配置的隐私屏自定义壁纸路径（`None` 表示使用默认纯黑屏）
#[cfg_attr(not(any(target_os = "macos", windows)), allow(dead_code))]
pub fn current_wallpaper() -> Option<std::path::PathBuf> {
    WALLPAPER
        .lock()
        .unwrap()
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(std::path::PathBuf::from)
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

fn platform_set_enabled(on: bool) -> Result<(), String> {
    #[cfg(target_os = "macos")]
    {
        macos::set_enabled(on, on_local_exit)
    }
    #[cfg(windows)]
    {
        windows::set_enabled(on, on_local_exit)
    }
    #[cfg(not(any(target_os = "macos", windows)))]
    {
        let _ = on;
        Err("privacy screen isn't supported on this platform".into())
    }
}

fn platform_sync_displays() {
    #[cfg(target_os = "macos")]
    macos::sync_displays();
    #[cfg(windows)]
    windows::sync_displays();
}

fn platform_reload_wallpaper() {
    #[cfg(target_os = "macos")]
    macos::reload_wallpaper();
    #[cfg(windows)]
    windows::reload_wallpaper();
}

/// 平台输入钩子检测到本机紧急退出热键时的回调：绝不在钩子回调线程里同步等锁，转交独立线程执行
#[cfg(any(target_os = "macos", windows))]
fn on_local_exit() {
    std::thread::Builder::new()
        .name("airhand-privacy-exit".into())
        .spawn(disable_all_local)
        .ok();
}

fn publish(snap: &Snapshot) {
    WATCH.send_if_modified(|cur| {
        if *cur == *snap {
            false
        } else {
            *cur = snap.clone();
            true
        }
    });
    let on = snap.state == PrivacyState::On;
    if let Some(hub) = HUB.lock().unwrap().as_ref() {
        hub.send_if_modified(|st| {
            if st.host.privacy_screen == on {
                false
            } else {
                st.host.privacy_screen = on;
                true
            }
        });
    }
}

/// 绑定状态中心（`HostService::start` 调用），使托盘菜单同步显示“关闭隐私屏”与壁纸状态
pub fn attach_hub(hub: StatusHub) {
    let on = WATCH.borrow().state == PrivacyState::On;
    let wallpaper = WALLPAPER.lock().unwrap().clone();
    hub.send_if_modified(|st| {
        let mut changed = false;
        if st.host.privacy_screen != on {
            st.host.privacy_screen = on;
            changed = true;
        }
        if st.host.privacy_wallpaper != wallpaper {
            st.host.privacy_wallpaper = wallpaper.clone();
            changed = true;
        }
        changed
    });
    *HUB.lock().unwrap() = Some(hub);
}

/// 更新隐私屏自定义壁纸路径、刷新托盘状态，并在隐私屏开启时实时重绘全部显示器
pub fn reload_wallpaper(path: Option<String>) {
    let normalized = path
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    let _op = OP_LOCK.lock().unwrap();
    *WALLPAPER.lock().unwrap() = normalized.clone();
    if let Some(hub) = HUB.lock().unwrap().as_ref() {
        hub.send_if_modified(|st| {
            if st.host.privacy_wallpaper == normalized {
                false
            } else {
                st.host.privacy_wallpaper = normalized.clone();
                true
            }
        });
    }
    if STATE.lock().unwrap().active {
        platform_reload_wallpaper();
    }
}

/// 订阅全局隐私屏状态变化
pub fn subscribe() -> watch::Receiver<Snapshot> {
    WATCH.subscribe()
}

/// 当前全局快照（会话启动时据此发首条 `HostMsg::Privacy`）
pub fn snapshot() -> Snapshot {
    WATCH.borrow().clone()
}

/// 启用或关闭会话 `session_id` 对隐私屏的请求（阻塞操作，应在 `spawn_blocking` 中调用）
pub fn set(session_id: u64, enabled: bool) -> Snapshot {
    let _op = OP_LOCK.lock().unwrap();
    let snap = if enabled {
        let need_on = STATE.lock().unwrap().begin_enable(session_id);
        if need_on {
            let res = platform_set_enabled(true);
            match &res {
                Ok(()) => info!(session_id, "privacy screen enabled"),
                Err(detail) => warn!(session_id, %detail, "failed to enable privacy screen"),
            }
            STATE.lock().unwrap().finish_enable(session_id, res)
        } else {
            STATE.lock().unwrap().snapshot()
        }
    } else {
        let need_off = STATE.lock().unwrap().begin_disable(session_id);
        if need_off {
            if let Err(e) = platform_set_enabled(false) {
                warn!(session_id, "failed to disable privacy screen: {e}");
            }
            info!(session_id, "privacy screen disabled");
            STATE.lock().unwrap().finish_disable()
        } else {
            STATE.lock().unwrap().snapshot()
        }
    };
    publish(&snap);
    snap
}

/// 本机用户触发退出隐私屏（物理快捷键或托盘菜单“关闭隐私屏”）：撤销所有会话的隐私屏并广播通知
pub fn disable_all_local() {
    let _op = OP_LOCK.lock().unwrap();
    let Some(need_off) = STATE.lock().unwrap().begin_local_exit() else {
        return;
    };
    if need_off && let Err(e) = platform_set_enabled(false) {
        warn!("disabling privacy screen on local exit: {e}");
    }
    let snap = STATE.lock().unwrap().finish_local_exit();
    info!(
        local_exit_seq = snap.local_exit_seq,
        "privacy screen disabled by local user"
    );
    publish(&snap);
}

/// 显示器列表/分辨率变化时同步调整黑屏窗口尺寸（阻塞操作，应在 `spawn_blocking` 中调用）
pub fn sync_displays() {
    let _op = OP_LOCK.lock().unwrap();
    let active = STATE.lock().unwrap().active;
    if active {
        platform_sync_displays();
    }
}

/// 进程退出或卸载时的同步兜底清理（确保不残留任何黑屏窗口或事件钩子）
pub fn shutdown() {
    let _op = OP_LOCK.lock().unwrap();
    let need_off = {
        let mut st = STATE.lock().unwrap();
        st.wanted.clear();
        let was = st.active;
        st.active = false;
        if st.supported {
            st.state = PrivacyState::Off;
            st.detail = None;
        }
        was
    };
    if need_off && let Err(e) = platform_set_enabled(false) {
        warn!("cleaning up privacy screen on shutdown: {e}");
    }
    let snap = STATE.lock().unwrap().snapshot();
    publish(&snap);
}

/// 单个远控会话持有的隐私屏租约：会话正常结束或被取消（Drop）时自动释放该会话的隐私屏请求
pub struct PrivacyLease {
    session_id: u64,
    active: bool,
}

impl PrivacyLease {
    pub fn new(session_id: u64) -> Self {
        Self {
            session_id,
            active: false,
        }
    }

    /// 记录本会话是否正在请求隐私屏（返回之前是否处于请求状态）
    pub fn set_active(&mut self, active: bool) -> bool {
        std::mem::replace(&mut self.active, active)
    }

    /// 正常结束会话时显式异步释放，避免阻塞 tokio worker 线程；限时等待，防止异常阻塞拖慢断开清理
    pub async fn release(&mut self) {
        if self.set_active(false) {
            let id = self.session_id;
            let handle = tokio::task::spawn_blocking(move || set(id, false));
            if tokio::time::timeout(std::time::Duration::from_secs(3), handle)
                .await
                .is_err()
            {
                warn!(
                    session_id = id,
                    "privacy screen release timed out; continuing disconnect cleanup in background"
                );
            }
        }
    }
}

impl Drop for PrivacyLease {
    fn drop(&mut self) {
        if self.active {
            self.active = false;
            let id = self.session_id;
            // 会话可能被突然 abort：在独立线程中释放，避免阻塞 async 运行时或触发主线程重入
            let _ = std::thread::Builder::new()
                .name("airhand-privacy-drop".into())
                .spawn(move || {
                    set(id, false);
                });
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;

    #[test]
    fn multi_session_refcount_and_local_exit() {
        let mut c = Coordinator::new(true);
        let calls = Cell::new(0i32);
        let on_calls = Cell::new(0u32);
        let off_calls = Cell::new(0u32);
        let backend = |on: bool| -> Result<(), String> {
            if on {
                calls.set(calls.get() + 1);
                on_calls.set(on_calls.get() + 1);
            } else {
                calls.set(calls.get() - 1);
                off_calls.set(off_calls.get() + 1);
            }
            Ok(())
        };

        assert_eq!(c.snapshot().state, PrivacyState::Off);

        // Session 1 turns privacy screen ON -> backend called once
        let s1 = c.enable(1, backend);
        assert_eq!(s1.state, PrivacyState::On);
        assert_eq!((on_calls.get(), off_calls.get()), (1, 0));

        // Session 2 also requests ON -> refcount=2, backend NOT called again
        let s2 = c.enable(2, backend);
        assert_eq!(s2.state, PrivacyState::On);
        assert_eq!((on_calls.get(), off_calls.get()), (1, 0));

        // Session 1 disconnects / disables -> Session 2 still wants it, stays ON
        let s3 = c.disable(1, backend);
        assert_eq!(s3.state, PrivacyState::On);
        assert_eq!((on_calls.get(), off_calls.get()), (1, 0));

        // Session 2 disables -> refcount=0, backend turns OFF
        let s4 = c.disable(2, backend);
        assert_eq!(s4.state, PrivacyState::Off);
        assert_eq!((on_calls.get(), off_calls.get()), (1, 1));
        assert_eq!(calls.get(), 0);

        // Enable by two sessions, then local user triggers escape hatch -> clears ALL and bumps seq
        c.enable(10, backend);
        c.enable(20, backend);
        assert_eq!(on_calls.get(), 2);
        let exited = c.disable_all_local(backend).expect("was active");
        assert_eq!(exited.state, PrivacyState::Off);
        assert_eq!(exited.local_exit_seq, 1);
        assert_eq!(off_calls.get(), 2);
        assert!(c.wanted.is_empty());

        // Subsequent local exit when already off is a no-op
        assert!(c.disable_all_local(backend).is_none());
        assert_eq!(off_calls.get(), 2);
    }

    #[test]
    fn activation_failure_does_not_leak_wanted_and_recovers() {
        let mut c = Coordinator::new(true);
        let failed = c.enable(7, |_| Err("permission denied".into()));
        assert_eq!(failed.state, PrivacyState::Failed);
        assert_eq!(failed.detail.as_deref(), Some("permission denied"));
        assert!(!c.active);
        assert!(c.wanted.is_empty());

        // Explicit disable clears Failed back to Off
        let cleared = c.disable(7, |_| Ok(()));
        assert_eq!(cleared.state, PrivacyState::Off);
        assert_eq!(cleared.detail, None);

        // Unsupported host ignores all toggles
        let mut unsupported = Coordinator::new(false);
        assert_eq!(
            unsupported.enable(1, |_| Ok(())).state,
            PrivacyState::Unsupported
        );
        assert!(unsupported.disable_all_local(|_| Ok(())).is_none());
    }
}
