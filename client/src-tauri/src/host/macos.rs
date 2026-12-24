//! macOS 被控端的公共部分：系统权限、显示器枚举、CoreMedia 时间换算、线程优先级。
//!
//! macOS 上采集屏幕 / 系统声音需要"屏幕与系统录音"权限，注入键鼠需要"辅助功能"权限，
//! 都只能由本机用户在"系统设置 → 隐私与安全性"里授予。被控端启动时会请求一次（系统弹出对话框），
//! 没有授权时托盘菜单里会一直提示，并且可以直接打开对应的设置页面。

use std::ffi::c_void;
use std::sync::{Mutex, Once};
use std::time::{Duration, Instant};

use airhand_proto::session::DisplayInfo;
use anyhow::{Result, anyhow};
use objc2_core_foundation::{CFBoolean, CFDictionary, CFRetained, CFString};
use objc2_core_graphics::{
    CGDirectDisplayID, CGDisplayBounds, CGDisplayCopyDisplayMode, CGDisplayIsAsleep,
    CGDisplayIsMain, CGDisplayMirrorsDisplay, CGDisplayMode, CGError, CGGetActiveDisplayList,
};
use objc2_core_media::{CMClock, CMTime, CMTimeFlags};

#[link(name = "CoreGraphics", kind = "framework")]
unsafe extern "C" {
    fn CGPreflightScreenCaptureAccess() -> bool;
    fn CGRequestScreenCaptureAccess() -> bool;
    fn CGPreflightPostEventAccess() -> bool;
    fn CGSessionCopyCurrentDictionary() -> *const c_void;
    fn CGGetOnlineDisplayList(
        max_displays: u32,
        online_displays: *mut CGDirectDisplayID,
        display_count: *mut u32,
    ) -> i32;
    fn CGDisplayRegisterReconfigurationCallback(
        callback: CGDisplayReconfigurationCallBack,
        user_info: *mut c_void,
    ) -> i32;
}

type CGDisplayReconfigurationCallBack =
    unsafe extern "C" fn(display: CGDirectDisplayID, flags: u32, user_info: *mut c_void);

const K_CG_DISPLAY_BEGIN_CONFIGURATION_FLAG: u32 = 1 << 0;

#[link(name = "CoreFoundation", kind = "framework")]
unsafe extern "C" {
    fn CFDictionaryGetValue(dict: *const c_void, key: *const c_void) -> *const c_void;
    fn CFGetTypeID(cf: *const c_void) -> usize;
    fn CFBooleanGetTypeID() -> usize;
    fn CFBooleanGetValue(boolean: *const c_void) -> u8;
    fn CFRelease(cf: *const c_void);
}

#[link(name = "ApplicationServices", kind = "framework")]
unsafe extern "C" {
    fn AXIsProcessTrusted() -> u8;
    fn AXIsProcessTrustedWithOptions(options: *const c_void) -> u8;
    static kAXTrustedCheckOptionPrompt: *const c_void;
}

#[link(name = "IOKit", kind = "framework")]
unsafe extern "C" {
    fn IOPMAssertionDeclareUserActivity(
        assertion_name: *const c_void,
        user_type: u32,
        assertion_id: *mut u32,
    ) -> i32;
    fn IOPMAssertionCreateWithName(
        assertion_type: *const c_void,
        assertion_level: u32,
        assertion_name: *const c_void,
        assertion_id: *mut u32,
    ) -> i32;
    fn IOPMAssertionRelease(assertion_id: u32) -> i32;
}

const IOPM_RETURN_SUCCESS: i32 = 0;
const IOPM_ASSERTION_LEVEL_ON: u32 = 255;
const IOPM_USER_ACTIVE_LOCAL: u32 = 0;
const WAKE_DISPLAY_TIMEOUT: Duration = Duration::from_secs(3);
const WAKE_HEADLESS_TIMEOUT: Duration = Duration::from_millis(450);
const WAKE_DISPLAY_POLL: Duration = Duration::from_millis(50);
const POST_SLEEP_WAKE_SETTLE: Duration = Duration::from_millis(2600);
const POST_RECONFIG_SETTLE: Duration = Duration::from_millis(1100);
const ACTIVE_RECONFIG_CAP: Duration = Duration::from_millis(4000);
const SLEEP_WAKE_PENDING_CAP: Duration = Duration::from_millis(5500);

/// 纯逻辑状态机（与系统时钟/CoreGraphics IO 解耦，供锁屏唤醒稳定判定与 DST 共用）：
/// 追踪息屏唤醒后的 DP/HDMI 外接屏 HPD 重训窗口、CoreGraphics 显示重配事务及控制台离席恢复期。
#[derive(Debug, Default)]
struct DisplayWakeStability {
    pending_sleep_wake_since: Option<Instant>,
    sleep_woke_at: Option<Instant>,
    active_reconfigs: Vec<(u32, Instant)>,
    last_reconfig_end_at: Option<Instant>,
    last_off_console_at: Option<Instant>,
}

impl DisplayWakeStability {
    const fn new() -> Self {
        Self {
            pending_sleep_wake_since: None,
            sleep_woke_at: None,
            active_reconfigs: Vec::new(),
            last_reconfig_end_at: None,
            last_off_console_at: None,
        }
    }

    fn prune_expired_at(&mut self, now: Instant) {
        for &(_, started) in &self.active_reconfigs {
            if now.saturating_duration_since(started) >= ACTIVE_RECONFIG_CAP {
                let expired_at = started + ACTIVE_RECONFIG_CAP;
                self.last_reconfig_end_at =
                    Some(self.last_reconfig_end_at.map_or(expired_at, |p| p.max(expired_at)));
            }
        }
        self.active_reconfigs
            .retain(|&(_, started)| now.saturating_duration_since(started) < ACTIVE_RECONFIG_CAP);
    }

    fn observe_displays_at(&mut self, now: Instant, has_active: bool, has_online: bool) {
        if let Some(since) = self.pending_sleep_wake_since {
            if !has_online || now.saturating_duration_since(since) >= SLEEP_WAKE_PENDING_CAP {
                self.pending_sleep_wake_since = None;
            } else if has_active {
                self.pending_sleep_wake_since = None;
                self.sleep_woke_at = Some(self.sleep_woke_at.map_or(now, |p| p.max(now)));
            }
        }
    }

    fn note_sleep_wake_requested_at(
        &mut self,
        now: Instant,
        has_active: bool,
        has_online: bool,
    ) {
        if !has_active && has_online {
            if let Some(since) = self.pending_sleep_wake_since
                && now.saturating_duration_since(since) >= SLEEP_WAKE_PENDING_CAP
            {
                self.pending_sleep_wake_since = None;
            }
            self.pending_sleep_wake_since.get_or_insert(now);
        }
    }

    fn note_reconfig_begin_at(&mut self, display_id: u32, now: Instant) {
        self.prune_expired_at(now);
        if let Some(entry) = self
            .active_reconfigs
            .iter_mut()
            .find(|(id, _)| *id == display_id)
        {
            entry.1 = now;
        } else {
            if self.active_reconfigs.len() >= 32 {
                self.active_reconfigs.remove(0);
            }
            self.active_reconfigs.push((display_id, now));
        }
    }

    fn note_reconfig_end_at(&mut self, display_id: u32, now: Instant) {
        self.prune_expired_at(now);
        self.active_reconfigs.retain(|(id, _)| *id != display_id);
        self.last_reconfig_end_at =
            Some(self.last_reconfig_end_at.map_or(now, |p| p.max(now)));
    }

    fn note_topology_change_at(&mut self, now: Instant) {
        self.prune_expired_at(now);
        self.last_reconfig_end_at =
            Some(self.last_reconfig_end_at.map_or(now, |p| p.max(now)));
    }

    fn settle_remaining_at(
        &mut self,
        now: Instant,
        on_console: bool,
        has_active: bool,
        has_online: bool,
    ) -> Duration {
        self.prune_expired_at(now);
        self.observe_displays_at(now, has_active, has_online);
        if !on_console {
            self.last_off_console_at =
                Some(self.last_off_console_at.map_or(now, |p| p.max(now)));
            return POST_RECONFIG_SETTLE;
        }
        let mut rem = Duration::ZERO;
        if let Some(since) = self.pending_sleep_wake_since {
            rem = rem.max(SLEEP_WAKE_PENDING_CAP.saturating_sub(now.saturating_duration_since(since)));
        }
        if !self.active_reconfigs.is_empty() {
            rem = rem.max(POST_RECONFIG_SETTLE);
        }
        if has_online
            && let Some(woke) = self.sleep_woke_at
        {
            rem = rem.max(POST_SLEEP_WAKE_SETTLE.saturating_sub(now.saturating_duration_since(woke)));
        }
        if let Some(end) = self.last_reconfig_end_at {
            rem = rem.max(POST_RECONFIG_SETTLE.saturating_sub(now.saturating_duration_since(end)));
        }
        if let Some(off) = self.last_off_console_at {
            rem = rem.max(POST_RECONFIG_SETTLE.saturating_sub(now.saturating_duration_since(off)));
        }
        rem
    }

    fn is_settling_at(
        &mut self,
        now: Instant,
        on_console: bool,
        has_active: bool,
        has_online: bool,
    ) -> bool {
        !self
            .settle_remaining_at(now, on_console, has_active, has_online)
            .is_zero()
    }
}

static DISPLAY_STABILITY: Mutex<DisplayWakeStability> = Mutex::new(DisplayWakeStability::new());

fn lock_stability() -> std::sync::MutexGuard<'static, DisplayWakeStability> {
    DISPLAY_STABILITY
        .lock()
        .unwrap_or_else(|e| e.into_inner())
}

unsafe extern "C" fn on_display_reconfiguration(
    display: CGDirectDisplayID,
    flags: u32,
    _user_info: *mut c_void,
) {
    let now = Instant::now();
    let mut st = lock_stability();
    if (flags & K_CG_DISPLAY_BEGIN_CONFIGURATION_FLAG) != 0 {
        st.note_reconfig_begin_at(display, now);
    } else {
        st.note_reconfig_end_at(display, now);
    }
}

/// 注册一次 CoreGraphics 显示重配回调，实时捕捉外接屏唤醒后的 DP/HDMI 热插拔重训事务。
pub(crate) fn install_display_observer() {
    static RECONFIG_ONCE: Once = Once::new();
    RECONFIG_ONCE.call_once(|| {
        let rc = unsafe {
            CGDisplayRegisterReconfigurationCallback(
                on_display_reconfiguration,
                std::ptr::null_mut(),
            )
        };
        if rc != 0 {
            tracing::debug!(rc, "CGDisplayRegisterReconfigurationCallback returned error");
        }
    });
}

fn note_sleep_wake_if_asleep() {
    install_display_observer();
    let has_active = has_active_displays();
    if !has_active && has_any_online_display() {
        lock_stability().note_sleep_wake_requested_at(Instant::now(), false, true);
    }
}

fn note_display_became_active() {
    lock_stability().observe_displays_at(Instant::now(), true, true);
}

pub(crate) fn note_display_topology_changed() {
    install_display_observer();
    lock_stability().note_topology_change_at(Instant::now());
}

/// 查询锁屏态下显示器与控制台拓扑是否仍处于唤醒/重配过渡窗口中。
pub(crate) fn is_lock_screen_display_settling(on_console: bool) -> bool {
    install_display_observer();
    let has_active = has_active_displays();
    let has_online = if has_active {
        true
    } else {
        has_any_online_display()
    };
    lock_stability().is_settling_at(Instant::now(), on_console, has_active, has_online)
}

/// 检测当前是否存在任何在线（含息屏休眠中）的物理或虚拟显示器，用于合盖拔线无外接屏时快速退出唤醒等待。
pub fn has_any_online_display() -> bool {
    let mut count = 0u32;
    let mut ids = [0 as CGDirectDisplayID; 16];
    let rc = unsafe { CGGetOnlineDisplayList(ids.len() as u32, ids.as_mut_ptr(), &mut count) };
    rc == 0 && count > 0
}

/// 检测当前是否存在至少一个活跃且未休眠（`!CGDisplayIsAsleep`）的显示器。
pub fn has_active_displays() -> bool {
    let mut ids = [0 as CGDirectDisplayID; 32];
    let mut n = 0u32;
    if unsafe { CGGetActiveDisplayList(ids.len() as u32, ids.as_mut_ptr(), &mut n) }
        != CGError::Success
    {
        return false;
    }
    ids[..(n as usize).min(ids.len())]
        .iter()
        .any(|&id| !CGDisplayIsAsleep(id))
}

/// 独立触发一次用户活动唤醒声明并立即释放句柄，用于合盖锁屏 DarkWake 下挂载 `CGVirtualDisplay` 后促使 WindowServer 立即渲染锁屏画面。
pub fn pulse_user_activity_once() {
    note_sleep_wake_if_asleep();
    let _synth = crate::host::automation::idle::begin_synthetic();
    let reason = CFString::from_static_str("Airhand virtual display wake");
    let mut id = 0u32;
    let kr = unsafe {
        IOPMAssertionDeclareUserActivity(
            CFRetained::as_ptr(&reason).as_ptr().cast(),
            IOPM_USER_ACTIVE_LOCAL,
            &mut id,
        )
    };
    if kr == IOPM_RETURN_SUCCESS && id != 0 {
        let _ = unsafe { IOPMAssertionRelease(id) };
    } else if kr != IOPM_RETURN_SUCCESS {
        tracing::debug!(kr, "pulse_user_activity_once failed");
    }
}

/// 远控会话期间的显示器唤醒与防息屏断言：建立会话时唤醒已息屏的显示器，并在会话结束（Drop）时自动释放。
pub struct DisplayWakeGuard {
    prevent_sleep_id: Option<u32>,
    prevent_system_sleep_id: Option<u32>,
    user_activity_id: u32,
}

impl DisplayWakeGuard {
    pub fn acquire() -> Self {
        Self::with_display(true)
    }

    pub(super) fn with_display(keep_display: bool) -> Self {
        if keep_display {
            note_sleep_wake_if_asleep();
        }
        let mut prevent_sleep_id = 0u32;
        let assertion_type = CFString::from_static_str("PreventUserIdleDisplaySleep");
        let reason = CFString::from_static_str("Airhand remote session");
        let kr = if keep_display { unsafe {
            IOPMAssertionCreateWithName(
                CFRetained::as_ptr(&assertion_type).as_ptr().cast(),
                IOPM_ASSERTION_LEVEL_ON,
                CFRetained::as_ptr(&reason).as_ptr().cast(),
                &mut prevent_sleep_id,
            )
        } } else { IOPM_RETURN_SUCCESS };
        let prevent_sleep_id = if !keep_display {
            None
        } else if kr == IOPM_RETURN_SUCCESS && prevent_sleep_id != 0 {
            Some(prevent_sleep_id)
        } else {
            tracing::warn!(kr, "failed to create PreventUserIdleDisplaySleep assertion");
            None
        };
        // 合盖无外接屏（DarkWake）唤醒期间必须同时持有 PreventUserIdleSystemSleep，
        // 否则 macOS 会在约 30 秒后重新强制挂起整机，导致虚拟屏与远控会话中断。
        let mut prevent_system_sleep_id = 0u32;
        let sys_type = CFString::from_static_str("PreventUserIdleSystemSleep");
        let sys_kr = unsafe {
            IOPMAssertionCreateWithName(
                CFRetained::as_ptr(&sys_type).as_ptr().cast(),
                IOPM_ASSERTION_LEVEL_ON,
                CFRetained::as_ptr(&reason).as_ptr().cast(),
                &mut prevent_system_sleep_id,
            )
        };
        let prevent_system_sleep_id =
            if sys_kr == IOPM_RETURN_SUCCESS && prevent_system_sleep_id != 0 {
                Some(prevent_system_sleep_id)
            } else {
                tracing::warn!(
                    kr = sys_kr,
                    "failed to create PreventUserIdleSystemSleep assertion"
                );
                None
            };
        let mut guard = Self {
            prevent_sleep_id,
            prevent_system_sleep_id,
            user_activity_id: 0,
        };
        if keep_display {
            guard.pulse();
        }
        guard
    }

    /// 当前守护是否持有物理显示器防息屏断言（`PreventUserIdleDisplaySleep`）。
    pub fn has_display(&self) -> bool {
        self.prevent_sleep_id.is_some()
    }

    /// 触发一次用户活动声明以点亮息屏中的显示器（复用同一个 assertion_id 避免泄漏）。
    pub fn pulse(&mut self) {
        note_sleep_wake_if_asleep();
        let _synth = crate::host::automation::idle::begin_synthetic();
        let reason = CFString::from_static_str("Airhand remote session wake");
        let kr = unsafe {
            IOPMAssertionDeclareUserActivity(
                CFRetained::as_ptr(&reason).as_ptr().cast(),
                IOPM_USER_ACTIVE_LOCAL,
                &mut self.user_activity_id,
            )
        };
        if kr != IOPM_RETURN_SUCCESS {
            tracing::warn!(kr, "failed to declare user activity to wake display");
        }
    }
}

impl Drop for DisplayWakeGuard {
    fn drop(&mut self) {
        if let Some(id) = self.prevent_sleep_id.take() {
            let kr = unsafe { IOPMAssertionRelease(id) };
            if kr != IOPM_RETURN_SUCCESS {
                tracing::debug!(kr, id, "releasing PreventUserIdleDisplaySleep assertion");
            }
        }
        if let Some(id) = self.prevent_system_sleep_id.take() {
            let kr = unsafe { IOPMAssertionRelease(id) };
            if kr != IOPM_RETURN_SUCCESS {
                tracing::debug!(kr, id, "releasing PreventUserIdleSystemSleep assertion");
            }
        }
        if self.user_activity_id != 0 {
            let id = std::mem::replace(&mut self.user_activity_id, 0);
            let kr = unsafe { IOPMAssertionRelease(id) };
            if kr != IOPM_RETURN_SUCCESS {
                tracing::debug!(kr, id, "releasing UserActivity wake assertion");
            }
        }
    }
}

/// 唤醒后等待显示器变为活跃状态：
/// * 已有活跃显示器立即返回；
/// * 若存在在线但尚未亮起的物理显示器（息屏/外接屏唤醒），最多等 3 秒并在 500ms/1500ms 补推唤醒；
/// * 若当前没有任何在线显示器（例如 MacBook 合盖拔线），450ms 快速退出让会话立即挂载合盖无头虚拟主屏。
pub fn wait_for_displays(guard: &mut DisplayWakeGuard) -> Vec<DisplayInfo> {
    let list = display_infos();
    if !list.is_empty() {
        return list;
    }
    let has_online = has_any_online_display();
    let timeout = if has_online {
        WAKE_DISPLAY_TIMEOUT
    } else {
        WAKE_HEADLESS_TIMEOUT
    };
    let started = Instant::now();
    let mut repulsed = 0u8;
    while started.elapsed() < timeout {
        std::thread::sleep(WAKE_DISPLAY_POLL);
        let list = display_infos();
        if !list.is_empty() {
            note_display_became_active();
            tracing::info!(
                elapsed_ms = started.elapsed().as_millis() as u64,
                displays = list.len(),
                "macOS displays became active after wake"
            );
            return list;
        }
        let elapsed = started.elapsed();
        if has_online
            && ((repulsed == 0 && elapsed >= Duration::from_millis(500))
                || (repulsed == 1 && elapsed >= Duration::from_millis(1500)))
        {
            repulsed += 1;
            guard.pulse();
        }
    }
    tracing::warn!(
        elapsed_ms = started.elapsed().as_millis() as u64,
        "no active macOS displays after waking screen"
    );
    Vec::new()
}

/// 唤醒后等待至少一个显示器真正退出休眠（`!CGDisplayIsAsleep`），用于锁屏注入解锁按键前消除息屏竞态。
///
/// * 已有未休眠显示器立即返回 `true`；
/// * 若存在在线显示器（含息屏中），最多等 3 秒并在 500ms/1500ms 补推唤醒；
/// * 若当前没有任何在线显示器（如合盖拔线），450ms 快速退出返回 `false`，避免阻塞解锁流程。
pub fn wait_for_awake_displays(guard: &mut DisplayWakeGuard) -> bool {
    if has_active_displays() {
        return true;
    }
    let has_online = has_any_online_display();
    let timeout = if has_online {
        WAKE_DISPLAY_TIMEOUT
    } else {
        WAKE_HEADLESS_TIMEOUT
    };
    let started = Instant::now();
    let mut repulsed = 0u8;
    while started.elapsed() < timeout {
        std::thread::sleep(WAKE_DISPLAY_POLL);
        if has_active_displays() {
            note_display_became_active();
            tracing::info!(
                elapsed_ms = started.elapsed().as_millis() as u64,
                "macOS display woke from sleep"
            );
            return true;
        }
        let elapsed = started.elapsed();
        if has_online
            && ((repulsed == 0 && elapsed >= Duration::from_millis(500))
                || (repulsed == 1 && elapsed >= Duration::from_millis(1500)))
        {
            repulsed += 1;
            guard.pulse();
        }
    }
    tracing::warn!(
        elapsed_ms = started.elapsed().as_millis() as u64,
        has_online,
        "macOS display remained asleep after wake"
    );
    false
}

/// 被控端需要的系统权限是否已经授予。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Permissions {
    /// 屏幕与系统录音（采集画面和声音）
    pub screen: bool,
    /// 辅助功能（注入键盘和鼠标）
    pub input: bool,
}

pub fn permissions() -> Permissions {
    Permissions {
        screen: screen_allowed(),
        input: input_allowed(),
    }
}

/// 能否采集屏幕和系统声音
pub fn screen_allowed() -> bool {
    unsafe { CGPreflightScreenCaptureAccess() }
}

/// 能否注入键盘和鼠标事件
pub fn input_allowed() -> bool {
    unsafe { AXIsProcessTrusted() != 0 || CGPreflightPostEventAccess() }
}

/// 当前登录会话是否处于锁屏状态（`loginwindow` 覆盖在桌面之上）。
///
/// 锁屏期间避免触发会弹在 `loginwindow` 背后的 TCC 授权框（如 CoreAudio Process Tap），
/// 否则系统弹窗不可见且会长时间阻塞调用线程。
pub fn is_screen_locked() -> bool {
    session_bool("CGSSessionScreenIsLocked", false)
}

/// 应用会话只在已解锁且位于当前控制台的图形桌面上工作；锁屏或快速切换用户离开时返回 false。
pub fn user_desktop() -> bool {
    unsafe {
        let dict = CGSessionCopyCurrentDictionary();
        if dict.is_null() {
            return false;
        }
        let locked = dict_bool(dict, "CGSSessionScreenIsLocked", false);
        let on_console = dict_bool(dict, "kCGSSessionOnConsoleKey", true);
        CFRelease(dict);
        !locked && on_console
    }
}

unsafe fn dict_bool(dict: *const c_void, key_name: &'static str, default: bool) -> bool {
    let key = CFString::from_static_str(key_name);
    let val = unsafe { CFDictionaryGetValue(dict, CFRetained::as_ptr(&key).as_ptr().cast()) };
    if !val.is_null() && unsafe { CFGetTypeID(val) == CFBooleanGetTypeID() } {
        unsafe { CFBooleanGetValue(val) != 0 }
    } else {
        default
    }
}

fn session_bool(key_name: &'static str, default: bool) -> bool {
    unsafe {
        let dict = CGSessionCopyCurrentDictionary();
        if dict.is_null() {
            return default;
        }
        let val = dict_bool(dict, key_name, default);
        CFRelease(dict);
        val
    }
}

/// 请求还没有授予的权限（系统弹出对话框）。每次运行只请求一次：
/// 对话框里点了"拒绝"之后，系统不会再弹，需要用户自己去系统设置里打开。
pub fn request_permissions() {
    static ONCE: Once = Once::new();
    ONCE.call_once(|| {
        let p = permissions();
        tracing::info!(screen = p.screen, input = p.input, "macOS permissions");
        unsafe {
            if !p.screen {
                CGRequestScreenCaptureAccess();
            }
            if !p.input {
                let key = &*(kAXTrustedCheckOptionPrompt as *const CFString);
                let options = CFDictionary::<CFString, CFBoolean>::from_slices(
                    &[key],
                    &[CFBoolean::new(true)],
                );
                AXIsProcessTrustedWithOptions(
                    objc2_core_foundation::CFRetained::as_ptr(&options)
                        .as_ptr()
                        .cast(),
                );
            }
        }
    });
}

/// 系统设置里的隐私页面
#[derive(Debug, Clone, Copy)]
pub enum PrivacyPane {
    ScreenRecording,
    Accessibility,
}

/// 打开"系统设置 → 隐私与安全性"里对应的页面。
pub fn open_privacy_settings(pane: PrivacyPane) {
    let anchor = match pane {
        PrivacyPane::ScreenRecording => "Privacy_ScreenCapture",
        PrivacyPane::Accessibility => "Privacy_Accessibility",
    };
    let url = format!("x-apple.systempreferences:com.apple.preference.security?{anchor}");
    // 在后台等 open 退出（不等的话会留下僵尸进程），不阻塞菜单事件
    std::thread::spawn(move || {
        if let Err(e) = std::process::Command::new("/usr/bin/open")
            .arg(url)
            .status()
        {
            tracing::warn!("can't open System Settings: {e}");
        }
    });
}

/// 没有"屏幕与系统录音"权限，无法采集画面和声音。
///
/// 会话已经用 [`Notice::MissingPermissions`](airhand_proto::session::Notice::MissingPermissions)
/// 告诉控制端了，所以采集线程认出这个错误后不再把它当作采集失败发过去（见 [`super::missing_permission`]）。
#[derive(Debug)]
pub struct PermissionDenied;

impl std::fmt::Display for PermissionDenied {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(
            "the Screen & System Audio Recording permission isn't granted (System Settings → Privacy & Security)",
        )
    }
}

impl std::error::Error for PermissionDenied {}

pub fn check_screen_permission() -> Result<()> {
    if !screen_allowed() {
        return Err(PermissionDenied.into());
    }
    Ok(())
}

// ───────────────────────────── 显示器 ─────────────────────────────

/// 一个显示器。macOS 的全局坐标以"点"为单位（Retina 屏 1 点 = 2 像素），采集按物理像素。
#[derive(Debug, Clone, PartialEq)]
pub struct Display {
    pub id: CGDirectDisplayID,
    /// 在全局坐标系中的位置和大小（点，原点是主显示器左上角，y 向下）
    pub x: f64,
    pub y: f64,
    pub points_w: f64,
    pub points_h: f64,
    /// 物理像素
    pub width: u32,
    pub height: u32,
    pub primary: bool,
}

impl Display {
    /// 每点多少像素
    pub fn scale(&self) -> f64 {
        if self.points_w > 0.0 {
            self.width as f64 / self.points_w
        } else {
            1.0
        }
    }
}

/// 列出所有显示器：主显示器排第一，其余按坐标从左到右。镜像显示器只算一个。
pub fn displays() -> Vec<Display> {
    let mut ids = [0 as CGDirectDisplayID; 32];
    let mut n = 0u32;
    if unsafe { CGGetActiveDisplayList(ids.len() as u32, ids.as_mut_ptr(), &mut n) }
        != CGError::Success
    {
        return Vec::new();
    }
    let mut list: Vec<Display> = ids[..(n as usize).min(ids.len())]
        .iter()
        .filter(|&&id| CGDisplayMirrorsDisplay(id) == 0)
        .map(|&id| {
            let b = CGDisplayBounds(id);
            let mode = CGDisplayCopyDisplayMode(id);
            let (pw, ph) = mode
                .as_deref()
                .map(|m| {
                    (
                        CGDisplayMode::pixel_width(Some(m)),
                        CGDisplayMode::pixel_height(Some(m)),
                    )
                })
                .filter(|&(w, h)| w > 0 && h > 0)
                .unwrap_or((b.size.width as usize, b.size.height as usize));
            Display {
                id,
                x: b.origin.x,
                y: b.origin.y,
                points_w: b.size.width,
                points_h: b.size.height,
                width: pw as u32,
                height: ph as u32,
                primary: CGDisplayIsMain(id),
            }
        })
        .filter(|d| d.width > 0 && d.height > 0)
        .collect();
    list.sort_by(|a, b| {
        (!a.primary, a.x, a.y)
            .partial_cmp(&(!b.primary, b.x, b.y))
            .unwrap_or(std::cmp::Ordering::Equal)
    });
    if !list.iter().any(|d| d.primary)
        && let Some(first) = list.first_mut()
    {
        first.primary = true;
    }
    list
}

/// 第 `index` 个显示器（与 [`displays`] 的顺序一致）。
pub fn display(index: u8) -> Result<Display> {
    displays()
        .into_iter()
        .nth(index as usize)
        .ok_or_else(|| anyhow!("display {index} doesn't exist"))
}

/// 发给控制端的显示器列表：位置是全局坐标（点），宽高是采集的物理像素。
pub fn display_infos() -> Vec<DisplayInfo> {
    displays()
        .into_iter()
        .enumerate()
        .map(|(i, d)| DisplayInfo {
            index: i as u8,
            name: if d.primary {
                "Main".into()
            } else {
                format!("Display {}", d.id)
            },
            x: d.x.round() as i32,
            y: d.y.round() as i32,
            width: d.width,
            height: d.height,
            primary: d.primary,
        })
        .collect()
}

/// 读取当前全局物理光标位置（CoreGraphics 点坐标，主显示器左上角为原点，Y 轴向下）。
pub fn cursor_location() -> Option<(f64, f64)> {
    let ev = objc2_core_graphics::CGEvent::new(None)?;
    let pt = objc2_core_graphics::CGEvent::location(Some(&ev));
    (pt.x.is_finite() && pt.y.is_finite()).then_some((pt.x, pt.y))
}

// ───────────────────────────── 时间 ─────────────────────────────

/// CoreMedia 时间戳（ScreenCaptureKit 的画面帧和声音包都用主机时钟）对应的时刻。
pub fn instant_from_host_time(t: CMTime) -> Option<Instant> {
    if !t.flags.contains(CMTimeFlags::Valid) || t.timescale <= 0 {
        return None;
    }
    let now = unsafe { CMClock::host_time_clock().time() };
    let age = unsafe { now.seconds() - t.seconds() };
    crate::host::clock::ago(age)
}

/// 采集、编码、声音线程提到"用户交互"级别：Apple 芯片上不会被放到能效核上，延迟更稳定。
pub fn raise_thread_qos() {
    unsafe {
        libc::pthread_set_qos_class_self_np(libc::qos_class_t::QOS_CLASS_USER_INTERACTIVE, 0);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lists_displays() {
        let list = displays();
        println!("{list:#?}");
        // 在没有显示器的机器上（例如 CI）列表可以为空，但有的话主显示器一定排第一
        if let Some(first) = list.first() {
            assert!(first.primary);
            assert!(first.scale() >= 1.0);
            assert_eq!(display(0).unwrap(), *first);
        }
        assert!(display(200).is_err());
    }

    /// "缺少权限"包在别的错误说明里也要认得出来（采集线程据此不把它当作采集失败）
    #[test]
    fn permission_error_is_recognized() {
        let e = anyhow::Error::from(PermissionDenied).context("opening the capture");
        assert!(crate::host::missing_permission(&e));
        assert!(!crate::host::missing_permission(&anyhow!(
            "SCStreamErrorDomain -3801"
        )));
    }

    #[test]
    fn host_time_conversion() {
        let now = unsafe { CMClock::host_time_clock().time() };
        // 100 ms 之前
        let earlier = unsafe { CMTime::new(now.value - now.timescale as i64 / 10, now.timescale) };
        let t = instant_from_host_time(earlier).unwrap();
        let ago = t.elapsed().as_secs_f64();
        assert!((0.099..0.11).contains(&ago), "{ago}");
        let invalid = CMTime {
            flags: CMTimeFlags(0),
            ..now
        };
        assert!(instant_from_host_time(invalid).is_none());
    }

    #[test]
    fn wake_guard_acquire_pulse_and_drop() {
        let mut guard = DisplayWakeGuard::acquire();
        assert!(guard.has_display());
        assert_ne!(guard.user_activity_id, 0);
        let first_id = guard.user_activity_id;
        guard.pulse();
        assert_eq!(guard.user_activity_id, first_id);
        let list = wait_for_displays(&mut guard);
        // 有物理/虚拟显示器时唤醒后应当能枚举到至少一个活跃显示器
        println!("displays after wake: {}", list.len());
        let awake = wait_for_awake_displays(&mut guard);
        println!("display awake after wake: {awake}, has_active: {}", has_active_displays());
        drop(guard);

        let sys_only = DisplayWakeGuard::with_display(false);
        assert!(!sys_only.has_display());
        drop(sys_only);
    }

    #[test]
    fn screen_lock_query_does_not_panic() {
        let locked = is_screen_locked();
        println!("macOS screen locked: {locked}");
    }

    #[test]
    fn display_wake_stability_covers_external_monitor_hpd_bounce_and_fast_paths() {
        let t0 = Instant::now();
        let ms = |d: u64| t0 + Duration::from_millis(d);

        // 1. Already-awake display: zero extra wait
        let mut awake = DisplayWakeStability::new();
        awake.note_sleep_wake_requested_at(t0, true, true);
        assert!(!awake.is_settling_at(t0, true, true, true));

        // 2. True headless closed-clamshell (no online display): zero sleep-wake wait,
        //    settles POST_RECONFIG_SETTLE after virtual display mount finishes.
        let mut headless = DisplayWakeStability::new();
        headless.note_sleep_wake_requested_at(t0, false, false);
        assert!(!headless.is_settling_at(t0, true, false, false));
        headless.note_reconfig_begin_at(77, ms(100));
        assert!(headless.is_settling_at(ms(200), true, false, true));
        headless.note_reconfig_end_at(77, ms(300));
        assert!(headless.is_settling_at(ms(1399), true, true, true));
        assert!(!headless.is_settling_at(ms(1400), true, true, true));

        // 3. Exact mac-xiling 10:41:24.987 external 4K 144Hz wake + +1.86s HPD link-training drop:
        //    - t=0ms: sleeping external monitor woken (!has_active, has_online)
        //    - t=138ms: cached Mode 84 lights briefly (has_active=true)
        //    - t=1200ms & 1800ms: controller precheck/recheck must STILL see settling=true
        //    - t=1861ms: Display 3 hot plug 0 (BeginConfiguration + off-console VirtualDisplay 0x79)
        //    - t=4080ms: Display 3 hot plug 1 completes & MovedOnConsoleInternal (on_console=true)
        //    - t=4656ms: loginwindow LUI2MultiWindowController showWindow:makeKey: (must still settle)
        //    - t=5180ms (4080 + 1100): settled and ready for full password injection!
        let mut xiling = DisplayWakeStability::new();
        xiling.note_sleep_wake_requested_at(t0, false, true);
        assert!(xiling.is_settling_at(ms(50), true, false, true));
        assert!(xiling.is_settling_at(ms(138), true, true, true));
        assert!(xiling.is_settling_at(ms(1200), true, true, true));
        assert!(xiling.is_settling_at(ms(1800), true, true, true));
        xiling.note_reconfig_begin_at(3, ms(1861));
        assert!(xiling.is_settling_at(ms(2500), false, false, true));
        assert!(xiling.is_settling_at(ms(3500), false, true, true));
        xiling.note_reconfig_end_at(3, ms(4080));
        assert!(xiling.is_settling_at(ms(4080), true, true, true));
        assert!(xiling.is_settling_at(ms(4656), true, true, true));
        assert!(xiling.is_settling_at(ms(5179), true, true, true));
        assert!(!xiling.is_settling_at(ms(5180), true, true, true));
    }

    #[test]
    fn display_wake_stability_dst_invariants_and_bounded_convergence() {
        let base = Instant::now();
        for seed in 1..=128u64 {
            let mut rng = seed.wrapping_mul(0x9E37_79B9_7F4A_7C15).max(1);
            let mut next = || {
                rng ^= rng << 13;
                rng ^= rng >> 7;
                rng ^= rng << 17;
                rng
            };

            let mut tracker = DisplayWakeStability::new();
            let mut now = base;
            let mut on_console = true;
            let mut has_online = true;
            let mut has_active = true;

            for step in 0..160 {
                now += Duration::from_millis((next() % 450) + 1);
                match next() % 8 {
                    0 => {
                        has_online = (next() % 4) != 0;
                        has_active = has_online && (next() % 3 == 0);
                        tracker.note_sleep_wake_requested_at(now, has_active, has_online);
                    }
                    1 => {
                        let id = ((next() % 4) + 1) as u32;
                        tracker.note_reconfig_begin_at(id, now);
                    }
                    2 => {
                        let id = ((next() % 4) + 1) as u32;
                        tracker.note_reconfig_end_at(id, now);
                    }
                    3 => {
                        tracker.note_topology_change_at(now);
                    }
                    4 => {
                        on_console = (next() % 3) != 0;
                    }
                    5 => {
                        has_active = has_online && ((next() % 2) == 0);
                    }
                    _ => {}
                }

                let rem = tracker.settle_remaining_at(now, on_console, has_active, has_online);
                // Invariant 1: off-console session is NEVER reported settled
                if !on_console {
                    assert!(
                        !rem.is_zero(),
                        "seed={seed} step={step} off-console must remain settling"
                    );
                }
                // Invariant 2: remaining wait never exceeds SLEEP_WAKE_PENDING_CAP
                assert!(
                    rem <= SLEEP_WAKE_PENDING_CAP,
                    "seed={seed} step={step} unbounded settle {rem:?}"
                );
            }

            // Invariant 3 (Bounded Liveness): once on_console=true and no new events arrive,
            // tracker MUST converge to settled within SLEEP_WAKE_PENDING_CAP + POST_RECONFIG_SETTLE,
            // even if a BeginConfiguration callback was dropped or an HDMI monitor stays powered off!
            let settled_at = now + SLEEP_WAKE_PENDING_CAP + POST_RECONFIG_SETTLE + Duration::from_millis(1);
            assert!(
                !tracker.is_settling_at(settled_at, true, has_active, has_online),
                "seed={seed} failed bounded liveness convergence"
            );
        }
    }
}
