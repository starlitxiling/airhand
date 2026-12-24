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
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{LazyLock, Mutex, Once};
use std::time::Duration;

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
        if self.active && self.state == PrivacyState::On {
            self.wanted.insert(session_id);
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

    fn finish_disable(&mut self, res: Result<(), String>) -> Snapshot {
        if !self.wanted.is_empty() {
            self.state = PrivacyState::On;
            self.detail = None;
            return self.snapshot();
        }
        match res {
            Ok(()) => {
                self.active = false;
                self.state = PrivacyState::Off;
                self.detail = None;
            }
            Err(detail) => {
                // Keep `active = true` truthfully when teardown failed so callers / watchdog retry it.
                self.active = true;
                self.state = PrivacyState::Failed;
                self.detail = Some(detail);
            }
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

    fn finish_local_exit(&mut self, res: Result<(), String>) -> Snapshot {
        let was_active = self.active || !self.wanted.is_empty();
        self.wanted.clear();
        match res {
            Ok(()) => {
                self.active = false;
                self.state = PrivacyState::Off;
                self.detail = None;
            }
            Err(detail) => {
                // Keep `active = true` truthfully so subsequent disable/local-exit/shutdown retries teardown.
                self.active = true;
                self.state = PrivacyState::Failed;
                self.detail = Some(detail);
            }
        }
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
        let res = backend_set(false);
        self.finish_disable(res)
    }

    #[cfg(test)]
    fn disable_all_local(
        &mut self,
        backend_set: impl FnOnce(bool) -> Result<(), String>,
    ) -> Option<Snapshot> {
        let need_off = self.begin_local_exit()?;
        let res = if need_off { backend_set(false) } else { Ok(()) };
        Some(self.finish_local_exit(res))
    }
}

/// 当前隐私屏壁纸选择与历史记录（单一真源，受 [`OP_LOCK`] 与自身互斥锁保护）
#[derive(Debug, Clone, PartialEq, Eq)]
struct WallpaperState {
    active: Option<String>,
    history: Vec<String>,
}

impl WallpaperState {
    fn from_parts(active: Option<String>, history: Vec<String>) -> Self {
        let active = active
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        let history =
            crate::config::normalize_privacy_wallpaper_history(active.as_deref(), history);
        Self { active, history }
    }

    /// 将当前壁纸和历史列表中的外部本地图片归档到 `archive_dir`；有路径发生变化时返回 `true`。
    fn migrate_in(&mut self, archive_dir: Option<&Path>) -> bool {
        let Some(dir) = archive_dir else {
            return false;
        };
        let archive_if_external = |p: &str| -> String {
            let path = Path::new(p);
            if !wallpaper::is_in_archive_dir(path, dir) && path.is_file() {
                match wallpaper::archive_wallpaper_into(path, dir) {
                    Ok(archived) => archived.to_string_lossy().into_owned(),
                    Err(e) => {
                        warn!(
                            path = %path.display(),
                            "failed to archive existing privacy wallpaper during startup migration: {e:#}"
                        );
                        p.to_string()
                    }
                }
            } else {
                p.to_string()
            }
        };
        let next_active = self.active.as_deref().map(&archive_if_external);
        let next_history_raw: Vec<String> = self
            .history
            .iter()
            .map(|p| archive_if_external(p))
            .collect();
        let next = Self::from_parts(next_active, next_history_raw);
        let changed = next != *self;
        if changed {
            *self = next;
        }
        changed
    }

    /// 计算切换壁纸或切回纯黑息屏（`None`）后的目标状态（不直接修改 `self`，便于先落盘后提交）。
    fn plan_select(
        &self,
        path: Option<String>,
        archive_dir: Option<&Path>,
    ) -> anyhow::Result<Self> {
        let clean = path
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        match clean {
            None => {
                // 切回纯黑息屏前，先确保当前壁纸若为外部文件且存在则已归档，保证历史零丢失
                let mut migrated = self.clone();
                if let (Some(prev), Some(dir)) = (migrated.active.as_deref(), archive_dir) {
                    let prev_path = Path::new(prev);
                    if !wallpaper::is_in_archive_dir(prev_path, dir) && prev_path.is_file() {
                        match wallpaper::archive_wallpaper_into(prev_path, dir) {
                            Ok(archived) => {
                                let archived_str = archived.to_string_lossy().into_owned();
                                for entry in &mut migrated.history {
                                    if entry == prev {
                                        *entry = archived_str.clone();
                                    }
                                }
                                migrated.active = Some(archived_str);
                            }
                            Err(e) => {
                                warn!(
                                    path = %prev_path.display(),
                                    "failed to archive previous privacy wallpaper before switching to Pure Black: {e:#}"
                                );
                            }
                        }
                    }
                }
                let next_history = crate::config::normalize_privacy_wallpaper_history(
                    migrated.active.as_deref(),
                    migrated.history,
                );
                Ok(Self {
                    active: None,
                    history: next_history,
                })
            }
            Some(raw) => {
                let resolved = match archive_dir {
                    Some(dir) => wallpaper::archive_wallpaper_into(Path::new(&raw), dir)?
                        .to_string_lossy()
                        .into_owned(),
                    None => {
                        wallpaper::validate_file(Path::new(&raw))?;
                        raw.clone()
                    }
                };
                let mut base_history = crate::config::normalize_privacy_wallpaper_history(
                    self.active.as_deref(),
                    self.history.iter().cloned(),
                );
                if resolved != raw {
                    base_history.retain(|entry| entry != &raw);
                }
                let next_history = crate::config::normalize_privacy_wallpaper_history(
                    Some(&resolved),
                    base_history,
                );
                Ok(Self {
                    active: Some(resolved),
                    history: next_history,
                })
            }
        }
    }

    /// 计算移除单条历史壁纸后的目标状态：从历史中剔除 `path`；若 `path` 正是当前生效壁纸，则切回纯黑息屏（`None`）。
    fn plan_remove(&self, path: &str) -> Self {
        let target = path.trim();
        if target.is_empty() {
            return self.clone();
        }
        let next_active = self
            .active
            .as_deref()
            .filter(|&a| a != target)
            .map(str::to_string);
        let next_history: Vec<String> = self
            .history
            .iter()
            .filter(|entry| entry.as_str() != target)
            .cloned()
            .collect();
        Self::from_parts(next_active, next_history)
    }

    /// 计算清空历史壁纸后的目标状态：若当前处于壁纸模式则仅保留当前生效壁纸；若当前为纯黑息屏则清空全部历史。
    fn plan_clear_history(&self) -> Self {
        match &self.active {
            Some(active) => Self {
                active: Some(active.clone()),
                history: vec![active.clone()],
            },
            None => Self {
                active: None,
                history: Vec::new(),
            },
        }
    }
}

/// 序列化所有平台黑屏与壁纸变更操作，避免并发切换 / 销毁时与状态机交错
static OP_LOCK: Mutex<()> = Mutex::new(());
static STATE: LazyLock<Mutex<Coordinator>> =
    LazyLock::new(|| Mutex::new(Coordinator::new(platform_supported())));
static WATCH: LazyLock<watch::Sender<Snapshot>> =
    LazyLock::new(|| watch::Sender::new(Snapshot::initial(platform_supported())));
static HUB: Mutex<Option<StatusHub>> = Mutex::new(None);
/// 当前生效的隐私屏壁纸与历史列表（启动时从 `config::settings()` 初始化）
static WALLPAPER_STATE: LazyLock<Mutex<WallpaperState>> = LazyLock::new(|| {
    let s = crate::config::settings();
    Mutex::new(WallpaperState::from_parts(
        s.privacy_wallpaper.clone(),
        s.privacy_wallpaper_history.clone(),
    ))
});
static MIGRATE_ONCE: Once = Once::new();

/// 本平台是否支持隐私屏（macOS / Windows 支持）
#[allow(dead_code)]
pub fn supported() -> bool {
    platform_supported()
}

const TEARDOWN_RETRY_ATTEMPTS: usize = 3;
const TEARDOWN_RETRY_BASE_MS: u64 = 100;
const TEARDOWN_BG_RETRY_DELAY: Duration = Duration::from_millis(500);

static TEARDOWN_RETRY_SCHEDULED: AtomicBool = AtomicBool::new(false);

fn lock_unpoison<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

fn disable_with_retry(
    attempts: usize,
    mut disable_once: impl FnMut() -> Result<(), String>,
    mut sleep_fn: impl FnMut(Duration),
) -> Result<(), String> {
    let max = attempts.max(1);
    let mut last_err = String::new();
    for attempt in 0..max {
        match disable_once() {
            Ok(()) => return Ok(()),
            Err(e) => {
                last_err = e;
                if attempt + 1 < max {
                    sleep_fn(Duration::from_millis(
                        TEARDOWN_RETRY_BASE_MS.saturating_mul((attempt + 1) as u64),
                    ));
                }
            }
        }
    }
    Err(last_err)
}

fn platform_disable_with_retry() -> Result<(), String> {
    disable_with_retry(
        TEARDOWN_RETRY_ATTEMPTS,
        || platform_set_enabled(false),
        std::thread::sleep,
    )
}

fn retry_pending_teardown() {
    let _op = lock_unpoison(&OP_LOCK);
    let need_retry = {
        let st = lock_unpoison(&STATE);
        st.supported && st.active && st.wanted.is_empty()
    };
    if !need_retry {
        return;
    }
    let res = platform_disable_with_retry();
    match &res {
        Ok(()) => info!("privacy screen background teardown retry succeeded"),
        Err(e) => warn!("privacy screen background teardown retry failed: {e}"),
    }
    let snap = lock_unpoison(&STATE).finish_disable(res);
    publish(&snap);
}

fn schedule_teardown_retry() {
    if TEARDOWN_RETRY_SCHEDULED
        .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
        .is_err()
    {
        return;
    }
    let spawned = std::thread::Builder::new()
        .name("airhand-privacy-retry".into())
        .spawn(|| {
            struct Guard;
            impl Drop for Guard {
                fn drop(&mut self) {
                    TEARDOWN_RETRY_SCHEDULED.store(false, Ordering::Release);
                }
            }
            let _guard = Guard;
            for _ in 0..TEARDOWN_RETRY_ATTEMPTS {
                std::thread::sleep(TEARDOWN_BG_RETRY_DELAY);
                let still_pending = {
                    let st = lock_unpoison(&STATE);
                    st.supported && st.active && st.wanted.is_empty()
                };
                if !still_pending {
                    return;
                }
                retry_pending_teardown();
            }
        });
    if spawned.is_err() {
        TEARDOWN_RETRY_SCHEDULED.store(false, Ordering::Release);
    }
}

/// 当前配置的隐私屏自定义壁纸路径（`None` 表示使用默认纯黑息屏）
#[cfg_attr(not(any(target_os = "macos", windows)), allow(dead_code))]
pub fn current_wallpaper() -> Option<std::path::PathBuf> {
    lock_unpoison(&WALLPAPER_STATE)
        .active
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(std::path::PathBuf::from)
}

/// 当前进程内隐私屏壁纸状态快照 `(active, history)`
pub fn wallpaper_snapshot() -> (Option<String>, Vec<String>) {
    let ws = lock_unpoison(&WALLPAPER_STATE);
    (ws.active.clone(), ws.history.clone())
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
    if let Some(hub) = lock_unpoison(&HUB).as_ref() {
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

/// 绑定状态中心（`HostService::start` 调用），使托盘菜单同步显示“关闭隐私屏”与壁纸/历史状态，
/// 并在后台将已有的外部壁纸路径归档迁移至受管目录。
pub fn attach_hub(hub: StatusHub) {
    let on = WATCH.borrow().state == PrivacyState::On;
    let ws = lock_unpoison(&WALLPAPER_STATE).clone();
    hub.send_if_modified(|st| {
        let mut changed = false;
        if st.host.privacy_screen != on {
            st.host.privacy_screen = on;
            changed = true;
        }
        if st.host.privacy_wallpaper != ws.active {
            st.host.privacy_wallpaper = ws.active.clone();
            changed = true;
        }
        if st.host.privacy_wallpaper_history != ws.history {
            st.host.privacy_wallpaper_history = ws.history.clone();
            changed = true;
        }
        changed
    });
    *lock_unpoison(&HUB) = Some(hub);
    if platform_supported() && (ws.active.is_some() || !ws.history.is_empty()) {
        MIGRATE_ONCE.call_once(|| {
            if let Err(e) = std::thread::Builder::new()
                .name("airhand-privacy-wp-init".into())
                .spawn(migrate_wallpapers_to_archive)
            {
                warn!("failed to spawn privacy wallpaper archive migration thread: {e}");
            }
        });
    }
}

fn migrate_wallpapers_to_archive() {
    let _op = lock_unpoison(&OP_LOCK);
    let Some(archive_dir) = wallpaper::archive_dir() else {
        return;
    };
    let mut next = lock_unpoison(&WALLPAPER_STATE).clone();
    if !next.migrate_in(Some(&archive_dir)) {
        return;
    }
    if let Err(e) =
        crate::config::save_privacy_wallpaper_state(next.active.as_deref(), &next.history)
    {
        warn!("failed to persist migrated privacy wallpaper archive paths: {e:#}");
        return;
    }
    *lock_unpoison(&WALLPAPER_STATE) = next.clone();
    if let Some(hub) = lock_unpoison(&HUB).as_ref() {
        hub.send_if_modified(|st| {
            let mut changed = false;
            if st.host.privacy_wallpaper != next.active {
                st.host.privacy_wallpaper = next.active.clone();
                changed = true;
            }
            if st.host.privacy_wallpaper_history != next.history {
                st.host.privacy_wallpaper_history = next.history.clone();
                changed = true;
            }
            changed
        });
    }
    info!(
        history_count = next.history.len(),
        "migrated privacy wallpapers into managed archive"
    );
}

/// 切换隐私屏背景：`None` 切至纯黑息屏（保留历史列表）；`Some(path)` 校验并归档壁纸后置于历史首位并设为当前背景。
/// 落盘成功后同步托盘状态，并在隐私屏激活时实时热重载全部显示器。
pub fn select_privacy_wallpaper(path: Option<String>) -> anyhow::Result<()> {
    let _op = lock_unpoison(&OP_LOCK);
    let archive_dir = wallpaper::archive_dir();
    let current = lock_unpoison(&WALLPAPER_STATE).clone();
    let next = current.plan_select(path, archive_dir.as_deref())?;
    crate::config::save_privacy_wallpaper_state(next.active.as_deref(), &next.history)?;
    if let Some(dir) = archive_dir.as_deref() {
        wallpaper::prune_unreferenced_in(dir, &next.history);
    }
    *lock_unpoison(&WALLPAPER_STATE) = next.clone();
    if let Some(hub) = lock_unpoison(&HUB).as_ref() {
        hub.send_modify(|st| {
            st.host.privacy_wallpaper = next.active.clone();
            st.host.privacy_wallpaper_history = next.history.clone();
        });
    }
    // 即使隐私屏未激活也通知后端（macOS 借此立即释放旧解码缓存；激活态下实时重绘全部显示器）
    if lock_unpoison(&STATE).active || next.active.is_none() {
        platform_reload_wallpaper();
    }
    Ok(())
}

/// 移除单条隐私屏历史壁纸：若该路径为当前生效壁纸，则自动切回纯黑息屏并热重载活动隐私屏，
/// 同时清理托管归档目录内不再被引用的文件与缩略图缓存（绝不触碰归档目录外文件）。
pub fn remove_privacy_wallpaper_item(path: &str) -> anyhow::Result<()> {
    let _op = lock_unpoison(&OP_LOCK);
    let archive_dir = wallpaper::archive_dir();
    let current = lock_unpoison(&WALLPAPER_STATE).clone();
    let next = current.plan_remove(path);
    let active_was_removed = current.active.is_some() && next.active.is_none();
    crate::config::save_privacy_wallpaper_state(next.active.as_deref(), &next.history)?;
    if let Some(dir) = archive_dir.as_deref() {
        wallpaper::prune_unreferenced_in(dir, &next.history);
    }
    wallpaper::evict_thumbnail(Path::new(path.trim()));
    *lock_unpoison(&WALLPAPER_STATE) = next.clone();
    if let Some(hub) = lock_unpoison(&HUB).as_ref() {
        hub.send_modify(|st| {
            st.host.privacy_wallpaper = next.active.clone();
            st.host.privacy_wallpaper_history = next.history.clone();
        });
    }
    if active_was_removed {
        // 即使隐私屏未激活也通知后端释放旧解码缓存；激活态下实时热重载为纯黑息屏
        platform_reload_wallpaper();
    }
    Ok(())
}

/// 清空历史壁纸：当前处于壁纸模式时仅保留当前生效壁纸，当前为纯黑息屏时清空全部历史，
/// 并清理托管归档目录内不再被引用的文件（绝不触碰归档目录外文件）。
pub fn clear_privacy_wallpaper_history() -> anyhow::Result<()> {
    let _op = lock_unpoison(&OP_LOCK);
    let archive_dir = wallpaper::archive_dir();
    let current = lock_unpoison(&WALLPAPER_STATE).clone();
    let next = current.plan_clear_history();
    crate::config::save_privacy_wallpaper_state(next.active.as_deref(), &next.history)?;
    if let Some(dir) = archive_dir.as_deref() {
        wallpaper::prune_unreferenced_in(dir, &next.history);
    }
    wallpaper::retain_thumbnails(&next.history);
    *lock_unpoison(&WALLPAPER_STATE) = next.clone();
    if let Some(hub) = lock_unpoison(&HUB).as_ref() {
        hub.send_modify(|st| {
            st.host.privacy_wallpaper = next.active.clone();
            st.host.privacy_wallpaper_history = next.history.clone();
        });
    }
    Ok(())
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
    let _op = lock_unpoison(&OP_LOCK);
    let mut needs_bg_retry = false;
    let snap = if enabled {
        let need_on = lock_unpoison(&STATE).begin_enable(session_id);
        if need_on {
            let res = platform_set_enabled(true);
            match &res {
                Ok(()) => info!(session_id, "privacy screen enabled"),
                Err(detail) => warn!(session_id, %detail, "failed to enable privacy screen"),
            }
            lock_unpoison(&STATE).finish_enable(session_id, res)
        } else {
            lock_unpoison(&STATE).snapshot()
        }
    } else {
        let need_off = lock_unpoison(&STATE).begin_disable(session_id);
        if need_off {
            let res = platform_disable_with_retry();
            match &res {
                Ok(()) => info!(session_id, "privacy screen disabled"),
                Err(e) => {
                    warn!(session_id, "failed to disable privacy screen: {e}");
                    needs_bg_retry = true;
                }
            }
            lock_unpoison(&STATE).finish_disable(res)
        } else {
            lock_unpoison(&STATE).snapshot()
        }
    };
    publish(&snap);
    if needs_bg_retry {
        schedule_teardown_retry();
    }
    snap
}

/// 本机用户触发退出隐私屏（物理快捷键或托盘菜单“关闭隐私屏”）：撤销所有会话的隐私屏并广播通知
pub fn disable_all_local() {
    let _op = lock_unpoison(&OP_LOCK);
    let Some(need_off) = lock_unpoison(&STATE).begin_local_exit() else {
        return;
    };
    let res = if need_off {
        platform_disable_with_retry()
    } else {
        Ok(())
    };
    let needs_bg_retry = res.is_err();
    if let Err(e) = &res {
        warn!("disabling privacy screen on local exit: {e}");
    }
    let snap = lock_unpoison(&STATE).finish_local_exit(res);
    if !needs_bg_retry {
        info!(
            local_exit_seq = snap.local_exit_seq,
            "privacy screen disabled by local user"
        );
    }
    publish(&snap);
    if needs_bg_retry {
        schedule_teardown_retry();
    }
}

/// 显示器列表/分辨率变化时同步调整黑屏窗口尺寸（阻塞操作，应在后台线程中调用）
pub fn sync_displays() {
    let _op = lock_unpoison(&OP_LOCK);
    let active = lock_unpoison(&STATE).active;
    if active {
        platform_sync_displays();
    }
}

/// 非阻塞合并触发显示器黑屏同步：绝不阻塞会话主循环（避免热插拔重建隐私屏期间卡住键鼠输入队列）。
pub(crate) fn sync_displays_async() {
    if !lock_unpoison(&STATE).active {
        return;
    }
    #[cfg(target_os = "macos")]
    macos::trigger_async_display_sync();
    #[cfg(windows)]
    {
        static WIN_SYNC_PENDING: AtomicBool = AtomicBool::new(false);
        static WIN_SYNC_RUNNING: AtomicBool = AtomicBool::new(false);
        WIN_SYNC_PENDING.store(true, Ordering::SeqCst);
        if WIN_SYNC_RUNNING
            .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
            .is_ok()
            && std::thread::Builder::new()
                .name("airhand-privacy-display-sync".into())
                .spawn(|| {
                    loop {
                        WIN_SYNC_PENDING.store(false, Ordering::SeqCst);
                        sync_displays();
                        if WIN_SYNC_PENDING.load(Ordering::SeqCst) {
                            continue;
                        }
                        WIN_SYNC_RUNNING.store(false, Ordering::SeqCst);
                        if !WIN_SYNC_PENDING.load(Ordering::SeqCst)
                            || WIN_SYNC_RUNNING
                                .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
                                .is_err()
                        {
                            break;
                        }
                    }
                })
                .is_err()
        {
            WIN_SYNC_RUNNING.store(false, Ordering::SeqCst);
        }
    }
}

/// 进程退出或卸载时的同步兜底清理（确保不残留任何黑屏窗口或事件钩子）
pub fn shutdown() {
    let _op = lock_unpoison(&OP_LOCK);
    let need_off = {
        let mut st = lock_unpoison(&STATE);
        st.wanted.clear();
        st.active
    };
    let res = if need_off {
        platform_disable_with_retry()
    } else {
        Ok(())
    };
    if let Err(e) = &res {
        warn!("cleaning up privacy screen on shutdown: {e}");
    }
    let snap = lock_unpoison(&STATE).finish_disable(res);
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
            match tokio::time::timeout(std::time::Duration::from_secs(3), handle).await {
                Ok(Ok(_)) => {}
                Ok(Err(e)) => {
                    warn!(
                        session_id = id,
                        "privacy screen release task panicked/cancelled: {e}; scheduling fallback teardown"
                    );
                    let _ = std::thread::Builder::new()
                        .name("airhand-privacy-recover".into())
                        .spawn(move || {
                            set(id, false);
                        });
                }
                Err(_) => {
                    warn!(
                        session_id = id,
                        "privacy screen release timed out; continuing disconnect cleanup and scheduling retry"
                    );
                    schedule_teardown_retry();
                }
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
            if std::thread::Builder::new()
                .name("airhand-privacy-drop".into())
                .spawn(move || {
                    set(id, false);
                })
                .is_err()
            {
                schedule_teardown_retry();
            }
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

    #[test]
    fn teardown_failure_keeps_truthful_state_and_recovers_on_retry() {
        let mut c = Coordinator::new(true);
        assert_eq!(c.enable(1, |_| Ok(())).state, PrivacyState::On);

        // Disable fails -> MUST NOT lie Off! Keep active=true and state=Failed.
        let failed = c.disable(1, |_| Err("main thread timed out".into()));
        assert_eq!(failed.state, PrivacyState::Failed);
        assert_eq!(failed.detail.as_deref(), Some("main thread timed out"));
        assert!(c.active);
        assert!(c.wanted.is_empty());

        // Subsequent local exit retries teardown because active is still true.
        let recovered = c.disable_all_local(|on| {
            assert!(!on);
            Ok(())
        });
        let snap = recovered.expect("pending failed teardown must be retried");
        assert_eq!(snap.state, PrivacyState::Off);
        assert_eq!(snap.detail, None);
        assert_eq!(snap.local_exit_seq, 1);
        assert!(!c.active);
        assert!(c.wanted.is_empty());

        // Retry helper stops after first success and reports last error when exhausted.
        let mut attempts = 0usize;
        let mut sleeps = Vec::new();
        let res = disable_with_retry(
            3,
            || {
                attempts += 1;
                if attempts < 3 {
                    Err(format!("transient-{attempts}"))
                } else {
                    Ok(())
                }
            },
            |d| sleeps.push(d),
        );
        assert!(res.is_ok());
        assert_eq!(attempts, 3);
        assert_eq!(
            sleeps,
            vec![
                Duration::from_millis(TEARDOWN_RETRY_BASE_MS),
                Duration::from_millis(TEARDOWN_RETRY_BASE_MS * 2),
            ]
        );

        let mut fail_attempts = 0usize;
        let err = disable_with_retry(
            2,
            || {
                fail_attempts += 1;
                Err(format!("hard-{fail_attempts}"))
            },
            |_| {},
        );
        assert_eq!(err.unwrap_err(), "hard-2");
        assert_eq!(fail_attempts, 2);
    }

    #[test]
    fn rapid_toggle_and_multi_session_release_under_teardown_failure() {
        let mut c = Coordinator::new(true);
        let mut backend_on = false;

        // Session 1 and 2 enable together.
        assert_eq!(
            c.enable(1, |on| {
                backend_on = on;
                Ok(())
            })
            .state,
            PrivacyState::On
        );
        assert_eq!(c.enable(2, |_| unreachable!("already on")).state, PrivacyState::On);
        assert!(backend_on);

        // Session 1 releases -> stays On for session 2.
        assert_eq!(c.disable(1, |_| unreachable!("session 2 still active")).state, PrivacyState::On);

        // Session 2 begins disable, platform teardown fails transiently while active stays true.
        assert!(c.begin_disable(2));
        let mid_fail = c.finish_disable(Err("busy".into()));
        assert_eq!(mid_fail.state, PrivacyState::Failed);
        assert!(c.active);

        // Session 3 rapidly re-enables during failed teardown -> must call backend (not skip!).
        assert!(c.begin_enable(3));
        let re_enabled = c.finish_enable(3, Ok(()));
        assert_eq!(re_enabled.state, PrivacyState::On);
        assert_eq!(re_enabled.detail, None);
        assert!(c.active);

        // Race: begin_disable(3) while session 4 re-enables before finish_disable arrives.
        assert!(c.begin_disable(3));
        assert!(c.wanted.insert(4));
        let raced = c.finish_disable(Err("cancelled".into()));
        assert_eq!(raced.state, PrivacyState::On);
        assert!(c.active);

        // Emergency local exit clears session 4; if teardown fails, state is truthful Failed.
        let exit_failed = c
            .disable_all_local(|_| Err("hook hung".into()))
            .expect("active");
        assert_eq!(exit_failed.state, PrivacyState::Failed);
        assert_eq!(exit_failed.local_exit_seq, 1);
        assert!(c.active);
        assert!(c.wanted.is_empty());

        // Simulated shutdown retry clears curtain truthfully.
        let need_off = {
            c.wanted.clear();
            c.active
        };
        assert!(need_off);
        let shut = c.finish_disable(Ok(()));
        assert_eq!(shut.state, PrivacyState::Off);
        assert_eq!(shut.detail, None);
        assert!(!c.active);
    }

    fn write_test_png(path: &Path, rgba: [u8; 4]) {
        let mut img = image::RgbaImage::new(2, 2);
        for px in img.pixels_mut() {
            *px = image::Rgba(rgba);
        }
        img.save(path).unwrap();
    }

    struct TempDirGuard(std::path::PathBuf);
    impl TempDirGuard {
        fn new(label: &str) -> Self {
            let dir = std::env::temp_dir().join(format!(
                "airhand-privacy-{label}-{:016x}",
                rand::random::<u64>()
            ));
            std::fs::create_dir_all(&dir).unwrap();
            Self(dir)
        }
    }
    impl Drop for TempDirGuard {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn wallpaper_state_legacy_migration_pure_black_history_cap_and_clear() {
        let tmp = TempDirGuard::new("wp-state");
        let ext_dir = tmp.0.join("downloads");
        let archive_dir = tmp.0.join(wallpaper::ARCHIVE_DIR_NAME);
        std::fs::create_dir_all(&ext_dir).unwrap();

        let legacy_src = ext_dir.join("privacy-wallpaper.png");
        write_test_png(&legacy_src, [1, 2, 3, 255]);
        let legacy_str = legacy_src.to_string_lossy().into_owned();

        // 1. Legacy <= v0.5.5 state: active only, empty history -> normalized into history
        let mut ws = WallpaperState::from_parts(Some(legacy_str.clone()), Vec::new());
        assert_eq!(ws.active.as_deref(), Some(legacy_str.as_str()));
        assert_eq!(ws.history, vec![legacy_str.clone()]);

        // 2. Switching to Pure Black directly (even before startup migration finishes) archives & preserves legacy wallpaper!
        let ws_black = ws.plan_select(None, Some(&archive_dir)).unwrap();
        assert_eq!(ws_black.active, None);
        assert_eq!(ws_black.history.len(), 1);
        let archived_legacy = ws_black.history[0].clone();
        assert!(wallpaper::is_in_archive_dir(
            Path::new(&archived_legacy),
            &archive_dir
        ));
        assert!(Path::new(&archived_legacy).is_file());
        assert_eq!(
            wallpaper::display_name(&archived_legacy),
            "privacy-wallpaper.png"
        );
        // Original external file stays untouched
        assert!(legacy_src.is_file());

        // 3. Startup migration on a fresh legacy state also archives & updates both active and history
        assert!(ws.migrate_in(Some(&archive_dir)));
        assert_eq!(ws.active.as_deref(), Some(archived_legacy.as_str()));
        assert_eq!(ws.history, vec![archived_legacy.clone()]);
        // Second migration is idempotent (no-op)
        assert!(!ws.migrate_in(Some(&archive_dir)));

        // 4. Add 11 distinct wallpapers -> history capped at 10 (evicting oldest archived files on prune)
        let mut cur = ws_black;
        let mut external_files = vec![legacy_src.clone()];
        for i in 1u8..=11 {
            let p = ext_dir.join(format!("wall-{i}.png"));
            write_test_png(&p, [i * 20, i * 10, 255 - i * 15, 255]);
            external_files.push(p.clone());
            cur = cur
                .plan_select(Some(p.to_string_lossy().into_owned()), Some(&archive_dir))
                .unwrap();
            wallpaper::prune_unreferenced_in(&archive_dir, &cur.history);
        }
        assert_eq!(
            cur.history.len(),
            crate::config::MAX_PRIVACY_WALLPAPER_HISTORY
        );
        assert_eq!(
            wallpaper::display_name(cur.active.as_deref().unwrap()),
            "wall-11.png"
        );
        // Legacy wallpaper and wall-1 were evicted from history and pruned from archive
        assert!(!Path::new(&archived_legacy).exists());
        // Re-selecting an earlier wallpaper in history moves it to front without duplicating
        let chosen_hist = cur.history[4].clone();
        cur = cur
            .plan_select(Some(chosen_hist.clone()), Some(&archive_dir))
            .unwrap();
        assert_eq!(cur.active.as_deref(), Some(chosen_hist.as_str()));
        assert_eq!(cur.history[0], chosen_hist);
        assert_eq!(
            cur.history.len(),
            crate::config::MAX_PRIVACY_WALLPAPER_HISTORY
        );

        // 5. Clear history while on an active wallpaper keeps ONLY the active entry & its archived file
        let cleared_while_active = cur.plan_clear_history();
        wallpaper::prune_unreferenced_in(&archive_dir, &cleared_while_active.history);
        assert_eq!(
            cleared_while_active.active.as_deref(),
            Some(chosen_hist.as_str())
        );
        assert_eq!(cleared_while_active.history, vec![chosen_hist.clone()]);
        assert!(Path::new(&chosen_hist).is_file());
        let archived_count = std::fs::read_dir(&archive_dir).unwrap().count();
        assert_eq!(archived_count, 1);

        // 6. Switch to Pure Black then clear history -> empties history & archive dir, NEVER deletes external originals
        let black_again = cleared_while_active
            .plan_select(None, Some(&archive_dir))
            .unwrap();
        assert_eq!(black_again.active, None);
        assert_eq!(black_again.history, vec![chosen_hist.clone()]);
        let cleared_on_black = black_again.plan_clear_history();
        wallpaper::prune_unreferenced_in(&archive_dir, &cleared_on_black.history);
        assert_eq!(cleared_on_black.active, None);
        assert!(cleared_on_black.history.is_empty());
        assert_eq!(std::fs::read_dir(&archive_dir).unwrap().count(), 0);
        // Every single external user file outside archive_dir is still intact!
        for ext in &external_files {
            assert!(ext.is_file(), "external file must not be deleted: {ext:?}");
        }
    }

    #[test]
    fn wallpaper_state_plan_remove_handles_inactive_and_active_item() {
        let tmp = TempDirGuard::new("wp-remove");
        let ext_dir = tmp.0.join("src");
        let archive_dir = tmp.0.join(wallpaper::ARCHIVE_DIR_NAME);
        std::fs::create_dir_all(&ext_dir).unwrap();

        let src_a = ext_dir.join("a.png");
        let src_b = ext_dir.join("b.png");
        let src_c = ext_dir.join("c.png");
        write_test_png(&src_a, [10, 20, 30, 255]);
        write_test_png(&src_b, [40, 50, 60, 255]);
        write_test_png(&src_c, [70, 80, 90, 255]);

        let ws = WallpaperState::from_parts(None, Vec::new())
            .plan_select(Some(src_a.to_string_lossy().into_owned()), Some(&archive_dir))
            .unwrap()
            .plan_select(Some(src_b.to_string_lossy().into_owned()), Some(&archive_dir))
            .unwrap()
            .plan_select(Some(src_c.to_string_lossy().into_owned()), Some(&archive_dir))
            .unwrap();
        let archived_c = ws.history[0].clone();
        let archived_b = ws.history[1].clone();
        let archived_a = ws.history[2].clone();
        assert_eq!(ws.active.as_deref(), Some(archived_c.as_str()));

        // 1. Remove inactive middle entry (b) -> active stays c, archived b pruned, a & c remain
        let after_inactive = ws.plan_remove(&archived_b);
        wallpaper::prune_unreferenced_in(&archive_dir, &after_inactive.history);
        assert_eq!(after_inactive.active.as_deref(), Some(archived_c.as_str()));
        assert_eq!(
            after_inactive.history,
            vec![archived_c.clone(), archived_a.clone()]
        );
        assert!(!Path::new(&archived_b).exists());
        assert!(Path::new(&archived_c).is_file());
        assert!(Path::new(&archived_a).is_file());
        assert!(src_b.is_file());

        // 2. Remove active entry (c) -> falls back to Pure Black (None), archived c pruned, a remains
        let after_active = after_inactive.plan_remove(&archived_c);
        wallpaper::prune_unreferenced_in(&archive_dir, &after_active.history);
        assert_eq!(after_active.active, None);
        assert_eq!(after_active.history, vec![archived_a.clone()]);
        assert!(!Path::new(&archived_c).exists());
        assert!(Path::new(&archived_a).is_file());
        assert!(src_c.is_file());
    }
}
