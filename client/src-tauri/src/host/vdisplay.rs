//! 被控端按需虚拟扩展显示器（Virtual Display）：
//!
//! * **macOS**：通过 `CoreGraphics.framework` 的 `CGVirtualDisplay` 用户态接口按需创建 Retina HiDPI（`@2x`）
//!   或 `1:1` 虚拟扩展显示器，无需第三方驱动，会话结束（[`SessionVirtualDisplay`] 释放）时自动卸载；
//! * **Windows**：通过微软用户态间接显示驱动框架（`IddCx` / `Virtual-Display-Driver` `MttVDD`）与
//!   `SwDeviceCreate` 按需创建与句柄生命周期绑定的虚拟扩展显示器，平时桌面零幽灵屏幕，会话断开或进程退出时自动拔出恢复；
//! * **其它平台**：按平台能力回报 [`VirtualDisplayState::Unsupported`]，保持协议一致。

use std::collections::HashSet;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{LazyLock, Mutex};

use airhand_proto::tools::{VirtualDisplayReply, VirtualDisplayReq, VirtualDisplayState};
use tokio::sync::watch;

const WARM_SESSION_ID: u64 = 0x5741_524D;
const HEADLESS_SESSION_ID: u64 = 0x4845_4144;

static WARM_ENABLED: AtomicBool = AtomicBool::new(false);
static ACTIVE_VD_SESSIONS: AtomicUsize = AtomicUsize::new(0);
/// `(mounted, idle)` watch channel for Windows `--agent` -> tray IPC warm-standby mirroring.
static WARM_STATE_WATCH: LazyLock<watch::Sender<(bool, bool)>> =
    LazyLock::new(|| watch::channel((false, false)).0);
static LAST_WARM_MODE: Mutex<(u32, u32, bool)> = Mutex::new((
    if cfg!(target_os = "macos") { 1194 } else { 1920 },
    if cfg!(target_os = "macos") { 834 } else { 1344 },
    cfg!(target_os = "macos"),
));

#[cfg(target_os = "macos")]
static WARM_SCREEN: Mutex<Option<macos::VirtualScreen>> = Mutex::new(None);
#[cfg(windows)]
static WARM_SCREEN: Mutex<Option<win::VirtualScreen>> = Mutex::new(None);

/// 进程级无头兜底虚拟主屏（与 iPad 热待命池 `WARM_SCREEN` / `ACTIVE_VD_SESSIONS` 严格隔离）：
/// 当 Mac / Windows 合盖且拔掉所有显示器（0 块活跃显示器）时由远控会话按引用计数共享挂载，
/// 所有持有会话退出或任一物理显示器恢复上线时立即卸载。
#[cfg(any(target_os = "macos", windows))]
struct HeadlessVd {
    holders: HashSet<u64>,
    #[cfg(target_os = "macos")]
    _screen: macos::VirtualScreen,
    #[cfg(windows)]
    _screen: win::VirtualScreen,
}

#[cfg(any(target_os = "macos", windows))]
static HEADLESS_VD: Mutex<Option<HeadlessVd>> = Mutex::new(None);

/// 会话持有的无头兜底虚拟屏 RAII 租约：Drop 时自动递减引用并在最后一个持有者离开时卸载。
pub struct HeadlessVdLease {
    session_id: u64,
}

impl Drop for HeadlessVdLease {
    fn drop(&mut self) {
        release_headless(self.session_id);
    }
}

/// 按控制端期望短边生成合盖无头兜底虚拟主屏请求：
/// * macOS：`hi_dpi = true` 下 `width/height` 为逻辑点（`@2x`），`1920×1080` 对应 `3840×2160` Retina 像素，`1440×900` 对应 `2880×1800`；
/// * Windows：`hi_dpi = false` 下为物理像素，按 `2560×1440` 或 `1920×1080` 挂载。
pub fn headless_request_for(max_short: u32) -> VirtualDisplayReq {
    #[cfg(target_os = "macos")]
    let (width, height, hi_dpi) = if max_short >= 1440 {
        (1920, 1080, true)
    } else {
        (1440, 900, true)
    };
    #[cfg(not(target_os = "macos"))]
    let (width, height, hi_dpi) = if max_short >= 1440 {
        (2560, 1440, false)
    } else {
        (1920, 1080, false)
    };
    VirtualDisplayReq {
        enabled: true,
        width,
        height,
        hi_dpi,
        refresh_hz: 60,
        keep_warm: Some(false),
        placement: None,
    }
}

#[cfg(windows)]
fn headless_target_key() -> Option<(i32, u32, u32)> {
    HEADLESS_VD
        .lock()
        .unwrap()
        .as_ref()
        .and_then(|hd| hd._screen.target_key)
}

pub fn is_headless_mounted() -> bool {
    #[cfg(any(target_os = "macos", windows))]
    {
        HEADLESS_VD.lock().unwrap().is_some()
    }
    #[cfg(not(any(target_os = "macos", windows)))]
    {
        false
    }
}

/// 当前是否存在至少一块真实物理活跃显示器（用于判断合盖/插线恢复并自动撤掉无头兜底虚拟屏）。
pub fn has_active_physical_display() -> bool {
    #[cfg(target_os = "macos")]
    {
        crate::host::macos::displays()
            .iter()
            .any(|d| !macos::is_airhand_virtual_id(d.id))
    }
    #[cfg(windows)]
    {
        win::has_active_physical_display()
    }
    #[cfg(not(any(target_os = "macos", windows)))]
    {
        !crate::host::capture::displays().is_empty()
    }
}

#[cfg(windows)]
pub fn has_any_physical_target() -> bool {
    win::has_any_physical_target()
}

pub fn acquire_headless(session_id: u64, max_short: u32) -> Result<HeadlessVdLease, String> {
    #[cfg(any(target_os = "macos", windows))]
    {
        {
            let mut guard = HEADLESS_VD.lock().unwrap();
            if let Some(hd) = guard.as_mut() {
                hd.holders.insert(session_id);
                return Ok(HeadlessVdLease { session_id });
            }
        }
        let req = headless_request_for(max_short);
        #[cfg(target_os = "macos")]
        let (screen, _) = macos::VirtualScreen::create(HEADLESS_SESSION_ID, &req)?;
        #[cfg(windows)]
        let (screen, _) = win::VirtualScreen::create_with_mode(HEADLESS_SESSION_ID, &req, true)?;

        let mut drop_duplicate = None;
        {
            let mut guard = HEADLESS_VD.lock().unwrap();
            if let Some(hd) = guard.as_mut() {
                hd.holders.insert(session_id);
                drop_duplicate = Some(screen);
            } else {
                let mut holders = HashSet::new();
                holders.insert(session_id);
                *guard = Some(HeadlessVd {
                    holders,
                    _screen: screen,
                });
            }
        }
        drop(drop_duplicate);
        tracing::info!(
            session_id,
            width = req.width,
            height = req.height,
            hi_dpi = req.hi_dpi,
            "mounted headless fallback virtual display"
        );
        Ok(HeadlessVdLease { session_id })
    }
    #[cfg(not(any(target_os = "macos", windows)))]
    {
        let _ = (session_id, max_short);
        Err("headless virtual display fallback requires macOS or Windows".into())
    }
}

pub fn release_headless(session_id: u64) {
    #[cfg(any(target_os = "macos", windows))]
    {
        let removed = {
            let mut guard = HEADLESS_VD.lock().unwrap();
            if let Some(hd) = guard.as_mut() {
                hd.holders.remove(&session_id);
                if hd.holders.is_empty() {
                    guard.take()
                } else {
                    None
                }
            } else {
                None
            }
        };
        if let Some(hd) = removed {
            drop(hd);
            #[cfg(target_os = "macos")]
            macos::wait_display_gone();
            #[cfg(windows)]
            win::wait_display_gone();
            tracing::info!(session_id, "unmounted headless fallback virtual display");
        }
    }
    #[cfg(not(any(target_os = "macos", windows)))]
    {
        let _ = session_id;
    }
}

/// 当真实物理显示器重新上线（例如开盖或插上外接屏）时立即撤掉无头兜底虚拟主屏。
pub fn release_headless_all() -> bool {
    #[cfg(any(target_os = "macos", windows))]
    {
        let removed = HEADLESS_VD.lock().unwrap().take();
        if let Some(hd) = removed {
            drop(hd);
            #[cfg(target_os = "macos")]
            macos::wait_display_gone();
            #[cfg(windows)]
            win::wait_display_gone();
            tracing::info!("released headless fallback virtual display after physical display returned");
            return true;
        }
        false
    }
    #[cfg(not(any(target_os = "macos", windows)))]
    {
        false
    }
}

#[cfg(windows)]
pub(crate) fn is_mtt_vdd_target(
    p: &windows::Win32::Devices::Display::DISPLAYCONFIG_PATH_INFO,
) -> bool {
    win::is_mtt_vdd_target(p)
}

#[cfg(windows)]
pub(crate) fn is_any_virtual_target(
    p: &windows::Win32::Devices::Display::DISPLAYCONFIG_PATH_INFO,
) -> bool {
    win::is_any_virtual_target(p)
}

pub fn is_supported() -> bool {
    #[cfg(target_os = "macos")]
    {
        macos::is_supported()
    }
    #[cfg(windows)]
    {
        win::is_supported()
    }
    #[cfg(not(any(target_os = "macos", windows)))]
    {
        false
    }
}

pub fn is_warm_standby_enabled() -> bool {
    WARM_ENABLED.load(Ordering::Acquire)
}

pub fn is_warm_standby_mounted() -> bool {
    #[cfg(any(target_os = "macos", windows))]
    {
        WARM_SCREEN.lock().unwrap().is_some()
    }
    #[cfg(not(any(target_os = "macos", windows)))]
    {
        false
    }
}

/// 虚拟副屏已预挂载在热待命池中，且当前没有任何活动虚拟屏会话正在使用（此时应由鼠标边缘护栏拦截误滑）
pub fn is_warm_standby_idle() -> bool {
    WARM_ENABLED.load(Ordering::Acquire)
        && ACTIVE_VD_SESSIONS.load(Ordering::Acquire) == 0
        && is_warm_standby_mounted()
}

fn notify_warm_state() {
    let mounted = is_warm_standby_mounted();
    let idle = WARM_ENABLED.load(Ordering::Acquire)
        && ACTIVE_VD_SESSIONS.load(Ordering::Acquire) == 0
        && mounted;
    WARM_STATE_WATCH.send_if_modified(|s| {
        let next = (mounted, idle);
        if *s == next {
            false
        } else {
            *s = next;
            true
        }
    });
}

#[cfg_attr(not(windows), allow(dead_code))]
pub fn subscribe_warm_state() -> watch::Receiver<(bool, bool)> {
    notify_warm_state();
    WARM_STATE_WATCH.subscribe()
}

pub fn init_from_config() {
    if !crate::config::settings().ipad_warm_standby {
        return;
    }
    WARM_ENABLED.store(true, Ordering::Release);
    std::thread::spawn(|| {
        if let Err(e) = set_warm_standby(true, 0, 0, cfg!(target_os = "macos")) {
            tracing::warn!("can't initialize warm-standby virtual display: {e}");
        }
    });
}

pub fn shutdown_warm_standby() {
    WARM_ENABLED.store(false, Ordering::Release);
    #[cfg(any(target_os = "macos", windows))]
    {
        let _ = WARM_SCREEN.lock().unwrap().take();
    }
    notify_warm_state();
    crate::standby::notify_guardrail_changed();
}

pub fn set_warm_standby(
    enabled: bool,
    width: u32,
    height: u32,
    hi_dpi: bool,
) -> Result<(), String> {
    WARM_ENABLED.store(enabled, Ordering::Release);
    if width >= 640 && height >= 480 {
        *LAST_WARM_MODE.lock().unwrap() = (width, height, hi_dpi);
    }
    #[cfg(target_os = "macos")]
    {
        if !macos::is_supported() {
            return Err("CGVirtualDisplay unavailable on this macOS version".into());
        }
        if !enabled {
            if ACTIVE_VD_SESSIONS.load(Ordering::Acquire) == 0
                && WARM_SCREEN.lock().unwrap().take().is_some()
            {
                macos::wait_display_gone();
            }
            notify_warm_state();
            crate::standby::notify_guardrail_changed();
            return Ok(());
        }
        let (lw, lh, ldpi) = *LAST_WARM_MODE.lock().unwrap();
        let req = VirtualDisplayReq {
            enabled: true,
            width: lw,
            height: lh,
            hi_dpi: ldpi,
            refresh_hz: 60,
            keep_warm: Some(true),
            placement: None,
        };
        let mut guard = WARM_SCREEN.lock().unwrap();
        if guard.is_none() && ACTIVE_VD_SESSIONS.load(Ordering::Acquire) == 0 {
            let (scr, _) = macos::VirtualScreen::create(WARM_SESSION_ID, &req)?;
            *guard = Some(scr);
        }
        drop(guard);
        notify_warm_state();
        crate::standby::notify_guardrail_changed();
        return Ok(());
    }
    #[cfg(windows)]
    {
        if !win::is_supported() {
            return Err("Windows IddCx virtual display driver unavailable".into());
        }
        if !enabled {
            if ACTIVE_VD_SESSIONS.load(Ordering::Acquire) == 0
                && WARM_SCREEN.lock().unwrap().take().is_some()
            {
                win::wait_display_gone();
            }
            notify_warm_state();
            crate::standby::notify_guardrail_changed();
            return Ok(());
        }
        let (lw, lh, ldpi) = *LAST_WARM_MODE.lock().unwrap();
        let req = VirtualDisplayReq {
            enabled: true,
            width: lw,
            height: lh,
            hi_dpi: ldpi,
            refresh_hz: 60,
            keep_warm: Some(true),
            placement: None,
        };
        let mut guard = WARM_SCREEN.lock().unwrap();
        if guard.is_none() && ACTIVE_VD_SESSIONS.load(Ordering::Acquire) == 0 {
            let (scr, _) = win::VirtualScreen::create(WARM_SESSION_ID, &req)?;
            *guard = Some(scr);
        }
        drop(guard);
        notify_warm_state();
        crate::standby::notify_guardrail_changed();
        return Ok(());
    }
    #[cfg(not(any(target_os = "macos", windows)))]
    {
        let _ = (width, height, hi_dpi);
        Err("Virtual display warm standby requires macOS or Windows".into())
    }
}

/// 实时将当前已挂载的虚拟副屏（无论由热待命池还是普通会话持有）挪动到最新排布位置（零拔插）
pub fn reposition_active_virtual(placement: crate::placement::RelativePlacement) -> bool {
    let clean = crate::placement::set_ipad_placement_cached(placement);
    #[cfg(target_os = "macos")]
    {
        let moved = macos::reposition_any_active(clean);
        if moved {
            crate::placement::bump_arrangement_generation();
            crate::standby::refresh_after_topology_change();
        }
        moved
    }
    #[cfg(windows)]
    {
        let moved = win::reposition_any_active(clean);
        if moved {
            crate::placement::bump_arrangement_generation();
            crate::standby::refresh_after_topology_change();
        }
        moved
    }
    #[cfg(not(any(target_os = "macos", windows)))]
    {
        let _ = clean;
        false
    }
}

#[cfg(windows)]
pub fn stage_windows_driver() {
    win::purge_vdd_graphics_cache();
    if let Err(e) = win::ensure_driver_staged() {
        tracing::warn!("can't pre-stage Windows IddCx virtual display driver: {e}");
    }
}

#[cfg(windows)]
pub fn cleanup_windows_driver() {
    if std::env::var_os("AIRHAND_UPGRADE").as_deref() != Some(std::ffi::OsStr::new("1")) {
        win::cleanup_runtime_config();
    }
}

pub struct SessionVirtualDisplay {
    session_id: u64,
    counted_active: bool,
    using_warm: bool,
    reported_active: bool,
    reported_index: Option<u8>,
    reported_dims: (u32, u32, bool),
    reported_refresh_hz: Option<u16>,
    #[cfg(target_os = "macos")]
    active: Option<macos::VirtualScreen>,
    #[cfg(windows)]
    active: Option<win::VirtualScreen>,
}

impl Drop for SessionVirtualDisplay {
    fn drop(&mut self) {
        let _ = self.clear();
    }
}

impl SessionVirtualDisplay {
    pub fn new(session_id: u64) -> Self {
        Self {
            session_id,
            counted_active: false,
            using_warm: false,
            reported_active: false,
            reported_index: None,
            reported_dims: (0, 0, false),
            reported_refresh_hz: None,
            #[cfg(target_os = "macos")]
            active: None,
            #[cfg(windows)]
            active: None,
        }
    }

    fn mark_active(&mut self) {
        if !self.counted_active {
            ACTIVE_VD_SESSIONS.fetch_add(1, Ordering::AcqRel);
            self.counted_active = true;
            notify_warm_state();
            crate::standby::notify_guardrail_changed();
        }
    }

    fn release_active(&mut self, wait_gone: bool) -> bool {
        self.reported_active = false;
        self.reported_index = None;
        self.reported_dims = (0, 0, false);
        self.reported_refresh_hz = None;
        if self.counted_active {
            self.counted_active = false;
            ACTIVE_VD_SESSIONS.fetch_sub(1, Ordering::AcqRel);
        }
        let mut unmounted = false;
        #[cfg(target_os = "macos")]
        {
            if WARM_ENABLED.load(Ordering::Acquire) {
                if self.using_warm {
                    self.using_warm = false;
                } else if let Some(scr) = self.active.take() {
                    let mut warm = WARM_SCREEN.lock().unwrap();
                    if warm.is_none() {
                        *warm = Some(scr);
                    } else {
                        unmounted = true;
                    }
                }
            } else {
                self.using_warm = false;
                if self.active.take().is_some() {
                    unmounted = true;
                }
                if ACTIVE_VD_SESSIONS.load(Ordering::Acquire) == 0
                    && WARM_SCREEN.lock().unwrap().take().is_some()
                {
                    unmounted = true;
                }
                if unmounted && wait_gone {
                    macos::wait_display_gone();
                }
            }
        }
        #[cfg(windows)]
        {
            if WARM_ENABLED.load(Ordering::Acquire) {
                if self.using_warm {
                    self.using_warm = false;
                } else if let Some(scr) = self.active.take() {
                    let mut warm = WARM_SCREEN.lock().unwrap();
                    if warm.is_none() {
                        *warm = Some(scr);
                    } else {
                        unmounted = true;
                    }
                }
            } else {
                self.using_warm = false;
                if self.active.take().is_some() {
                    unmounted = true;
                }
                if ACTIVE_VD_SESSIONS.load(Ordering::Acquire) == 0
                    && WARM_SCREEN.lock().unwrap().take().is_some()
                {
                    unmounted = true;
                }
                if unmounted && wait_gone {
                    win::wait_display_gone();
                }
            }
        }
        #[cfg(not(any(target_os = "macos", windows)))]
        let _ = wait_gone;

        notify_warm_state();
        crate::standby::notify_guardrail_changed();
        unmounted
    }

    pub fn initial_reply(&self) -> VirtualDisplayReply {
        let _ = self.session_id;
        #[cfg(target_os = "macos")]
        {
            if macos::is_supported() {
                return VirtualDisplayReply {
                    state: VirtualDisplayState::Off,
                    display_index: None,
                    width: 0,
                    height: 0,
                    hi_dpi: true,
                    detail: None,
                    refresh_hz: None,
                };
            }
        }
        #[cfg(windows)]
        {
            if win::is_supported() {
                return VirtualDisplayReply {
                    state: VirtualDisplayState::Off,
                    display_index: None,
                    width: 0,
                    height: 0,
                    hi_dpi: false,
                    detail: None,
                    refresh_hz: None,
                };
            }
        }
        VirtualDisplayReply {
            state: VirtualDisplayState::Unsupported,
            display_index: None,
            width: 0,
            height: 0,
            hi_dpi: false,
            detail: None,
            refresh_hz: None,
        }
    }

    pub fn configure(&mut self, req: &VirtualDisplayReq) -> VirtualDisplayReply {
        if let Some(kw) = req.keep_warm {
            WARM_ENABLED.store(kw, Ordering::Release);
            let _ = crate::config::save_ipad_warm_standby(kw);
        }
        let parsed_placement = req
            .placement
            .as_deref()
            .and_then(crate::placement::RelativePlacement::parse)
            .map(|p| {
                let clean = crate::placement::set_ipad_placement_cached(p);
                let encoded = clean.encode();
                let to_save = (!clean.is_default()).then_some(encoded.as_str());
                let _ = crate::config::save_ipad_placement(to_save);
                clean
            });
        if req.enabled && req.width >= 320 && req.height >= 240 {
            *LAST_WARM_MODE.lock().unwrap() = (req.width, req.height, req.hi_dpi);
        }
        #[cfg(target_os = "macos")]
        {
            if !macos::is_supported() {
                return self.initial_reply();
            }
            if !req.enabled {
                self.release_active(true);
                if let Some(kw) = req.keep_warm {
                    let _ = set_warm_standby(kw, req.width, req.height, req.hi_dpi);
                }
                if let Some(clean) = parsed_placement {
                    let _ = reposition_active_virtual(clean);
                }
                return VirtualDisplayReply {
                    state: VirtualDisplayState::Off,
                    display_index: None,
                    width: 0,
                    height: 0,
                    hi_dpi: req.hi_dpi,
                    detail: None,
                    refresh_hz: None,
                };
            }
            self.mark_active();
            if WARM_ENABLED.load(Ordering::Acquire) {
                if let Some(scr) = self.active.take() {
                    let mut warm = WARM_SCREEN.lock().unwrap();
                    if warm.is_none() {
                        *warm = Some(scr);
                    }
                }
                let mut warm = WARM_SCREEN.lock().unwrap();
                if let Some(scr) = warm.as_mut()
                    && let Some(idx) = scr.reuse_or_apply_mode(req)
                {
                    self.using_warm = true;
                    return VirtualDisplayReply {
                        state: VirtualDisplayState::Active,
                        display_index: Some(idx),
                        width: scr.width,
                        height: scr.height,
                        hi_dpi: scr.hi_dpi,
                        detail: None,
                        refresh_hz: Some(scr.refresh_hz),
                    };
                }
                *warm = None;
                match macos::VirtualScreen::create(WARM_SESSION_ID, req) {
                    Ok((screen, idx)) => {
                        let reply = VirtualDisplayReply {
                            state: VirtualDisplayState::Active,
                            display_index: idx,
                            width: screen.width,
                            height: screen.height,
                            hi_dpi: screen.hi_dpi,
                            detail: None,
                            refresh_hz: Some(screen.refresh_hz),
                        };
                        *warm = Some(screen);
                        drop(warm);
                        self.using_warm = true;
                        notify_warm_state();
                        return reply;
                    }
                    Err(detail) => {
                        drop(warm);
                        self.release_active(false);
                        return VirtualDisplayReply {
                            state: VirtualDisplayState::Failed,
                            display_index: None,
                            width: req.width,
                            height: req.height,
                            hi_dpi: req.hi_dpi,
                            detail: Some(detail),
                            refresh_hz: None,
                        };
                    }
                }
            }
            // 非热待命模式：先尝试原位复用/移位（支持横竖屏旋转和远端拖拽排布零拔插），不行再卸下重建
            self.using_warm = false;
            if let Some(scr) = self.active.as_mut()
                && let Some(idx) = scr.reuse_or_apply_mode(req)
            {
                return VirtualDisplayReply {
                    state: VirtualDisplayState::Active,
                    display_index: Some(idx),
                    width: scr.width,
                    height: scr.height,
                    hi_dpi: scr.hi_dpi,
                    detail: None,
                    refresh_hz: Some(scr.refresh_hz),
                };
            }
            self.active = None;
            match macos::VirtualScreen::create(self.session_id, req) {
                Ok((screen, idx)) => {
                    let reply = VirtualDisplayReply {
                        state: VirtualDisplayState::Active,
                        display_index: idx,
                        width: screen.width,
                        height: screen.height,
                        hi_dpi: screen.hi_dpi,
                        detail: None,
                        refresh_hz: Some(screen.refresh_hz),
                    };
                    self.active = Some(screen);
                    reply
                }
                Err(detail) => {
                    self.release_active(false);
                    VirtualDisplayReply {
                        state: VirtualDisplayState::Failed,
                        display_index: None,
                        width: req.width,
                        height: req.height,
                        hi_dpi: req.hi_dpi,
                        detail: Some(detail),
                        refresh_hz: None,
                    }
                }
            }
        }
        #[cfg(windows)]
        {
            if !win::is_supported() {
                return self.initial_reply();
            }
            if !req.enabled {
                self.release_active(true);
                if let Some(kw) = req.keep_warm {
                    let _ = set_warm_standby(kw, req.width, req.height, req.hi_dpi);
                }
                if let Some(clean) = parsed_placement {
                    let _ = reposition_active_virtual(clean);
                }
                return VirtualDisplayReply {
                    state: VirtualDisplayState::Off,
                    display_index: None,
                    width: 0,
                    height: 0,
                    hi_dpi: false,
                    detail: None,
                    refresh_hz: None,
                };
            }
            self.mark_active();
            if WARM_ENABLED.load(Ordering::Acquire) {
                if let Some(scr) = self.active.take() {
                    let mut warm = WARM_SCREEN.lock().unwrap();
                    if warm.is_none() {
                        *warm = Some(scr);
                    }
                }
                let mut warm = WARM_SCREEN.lock().unwrap();
                match win::VirtualScreen::configure(&mut warm, WARM_SESSION_ID, req) {
                    Ok((screen, idx)) => {
                        let reply = VirtualDisplayReply {
                            state: VirtualDisplayState::Active,
                            display_index: idx,
                            width: screen.width,
                            height: screen.height,
                            hi_dpi: false,
                            detail: None,
                            refresh_hz: screen.refresh_hz,
                        };
                        *warm = Some(screen);
                        drop(warm);
                        self.using_warm = true;
                        notify_warm_state();
                        return reply;
                    }
                    Err(detail) => {
                        let retained = warm.is_some();
                        drop(warm);
                        if !retained {
                            self.release_active(false);
                        }
                        return VirtualDisplayReply {
                            state: VirtualDisplayState::Failed,
                            display_index: None,
                            width: req.width,
                            height: req.height,
                            hi_dpi: false,
                            detail: Some(detail),
                            refresh_hz: None,
                        };
                    }
                }
            }
            self.using_warm = false;
            match win::VirtualScreen::configure(&mut self.active, self.session_id, req) {
                Ok((screen, idx)) => {
                    let reply = VirtualDisplayReply {
                        state: VirtualDisplayState::Active,
                        display_index: idx,
                        width: screen.width,
                        height: screen.height,
                        hi_dpi: false,
                        detail: None,
                        refresh_hz: screen.refresh_hz,
                    };
                    self.active = Some(screen);
                    reply
                }
                Err(detail) => {
                    if self.active.is_none() {
                        self.release_active(false);
                    }
                    VirtualDisplayReply {
                        state: VirtualDisplayState::Failed,
                        display_index: None,
                        width: req.width,
                        height: req.height,
                        hi_dpi: false,
                        detail: Some(detail),
                        refresh_hz: None,
                    }
                }
            }
        }
        #[cfg(not(any(target_os = "macos", windows)))]
        {
            let _ = req;
            VirtualDisplayReply {
                state: VirtualDisplayState::Unsupported,
                display_index: None,
                width: 0,
                height: 0,
                hi_dpi: false,
                detail: Some("Virtual display creation requires a macOS or Windows host".into()),
                refresh_hz: None,
            }
        }
    }

    pub fn clear(&mut self) -> bool {
        self.release_active(false)
    }

    /// Reconciles `reply.display_index` against a freshly enumerated `displays` snapshot so the
    /// index reported in `HostMsg::VirtualDisplay` always matches the preceding `HostMsg::Displays`
    /// even if `position_virtual_display` shifted display ordering (e.g. `left:0.50`).
    pub(crate) fn display_index_in(
        &self,
        displays: &[airhand_proto::session::DisplayInfo],
    ) -> Option<u8> {
        #[cfg(target_os = "macos")]
        {
            let display_id = if self.using_warm {
                WARM_SCREEN.lock().unwrap().as_ref().map(|s| s._display_id)
            } else {
                self.active.as_ref().map(|s| s._display_id)
            }?;
            find_macos_virtual_display_index(
                displays,
                display_id,
                macos::is_airhand_virtual_id(display_id),
            )
        }
        #[cfg(windows)]
        {
            let tk = if self.using_warm {
                WARM_SCREEN.lock().unwrap().as_ref()?.target_key
            } else {
                self.active.as_ref()?.target_key
            }?;
            let displays_owned = displays.to_vec();
            crate::host::desktop::on_input_desktop(move || {
                win::match_dxgi_vdd(&displays_owned, tk, None, false).map(|(idx, _)| idx)
            })
        }
        #[cfg(not(any(target_os = "macos", windows)))]
        {
            let _ = displays;
            None
        }
    }

    pub(crate) fn record_reported(&mut self, reply: &VirtualDisplayReply) {
        if reply.state == VirtualDisplayState::Active {
            self.reported_active = true;
            self.reported_index = reply.display_index;
            self.reported_dims = (reply.width, reply.height, reply.hi_dpi);
            self.reported_refresh_hz = reply.refresh_hz;
        } else {
            self.reported_active = false;
            self.reported_index = None;
            self.reported_refresh_hz = None;
            if reply.width > 0 && reply.height > 0 {
                self.reported_dims = (reply.width, reply.height, reply.hi_dpi);
            }
        }
    }

    pub(crate) fn needs_topology_check(&self) -> bool {
        self.counted_active || self.using_warm || self.reported_active
    }

    fn held_dimensions(&self) -> (u32, u32, bool) {
        #[cfg(target_os = "macos")]
        {
            if self.using_warm {
                if let Some(s) = WARM_SCREEN.lock().unwrap().as_ref() {
                    return (s.width, s.height, s.hi_dpi);
                }
            } else if let Some(s) = self.active.as_ref() {
                return (s.width, s.height, s.hi_dpi);
            }
        }
        #[cfg(windows)]
        {
            if self.using_warm {
                if let Some(s) = WARM_SCREEN.lock().unwrap().as_ref() {
                    return (s.width, s.height, false);
                }
            } else if let Some(s) = self.active.as_ref() {
                return (s.width, s.height, false);
            }
        }
        (0, 0, false)
    }

    fn held_refresh_hz(&self) -> Option<u16> {
        #[cfg(target_os = "macos")]
        {
            if self.using_warm {
                if let Some(s) = WARM_SCREEN.lock().unwrap().as_ref() {
                    return Some(s.refresh_hz);
                }
            } else if let Some(s) = self.active.as_ref() {
                return Some(s.refresh_hz);
            }
        }
        #[cfg(windows)]
        {
            if self.using_warm {
                if let Some(s) = WARM_SCREEN.lock().unwrap().as_ref() {
                    return s.refresh_hz;
                }
            } else if let Some(s) = self.active.as_ref() {
                return s.refresh_hz;
            }
        }
        None
    }

    /// Re-evaluates this session's virtual display index after a mid-session display topology change
    /// (`Tick::Displays` / `HostInternalDisplay`) so the controller never stays pinned to a shifted
    /// or vanished physical display index.
    pub(crate) fn reconcile_topology(
        &mut self,
        displays: &[airhand_proto::session::DisplayInfo],
    ) -> Option<VirtualDisplayReply> {
        let holding = self.counted_active || self.using_warm;
        if (!holding && !self.reported_active) || displays.is_empty() {
            return None;
        }
        let current_index = if holding {
            self.display_index_in(displays)
        } else {
            None
        };
        let held = self.held_dimensions();
        let dims = if held.0 > 0 && held.1 > 0 {
            held
        } else {
            self.reported_dims
        };
        let refresh_hz = self.held_refresh_hz().or(self.reported_refresh_hz);
        let (next_active, next_idx, reply) = reconcile_reported_topology(
            self.reported_active,
            self.reported_index,
            current_index,
            dims,
            refresh_hz,
        )?;
        self.reported_active = next_active;
        self.reported_index = next_idx;
        self.reported_refresh_hz = reply.refresh_hz;
        Some(reply)
    }
}

fn reconcile_reported_topology(
    reported_active: bool,
    reported_index: Option<u8>,
    current_index: Option<u8>,
    dims: (u32, u32, bool),
    refresh_hz: Option<u16>,
) -> Option<(bool, Option<u8>, VirtualDisplayReply)> {
    match current_index {
        Some(idx) => {
            if reported_active && reported_index == Some(idx) {
                return None;
            }
            Some((
                true,
                Some(idx),
                VirtualDisplayReply {
                    state: VirtualDisplayState::Active,
                    display_index: Some(idx),
                    width: dims.0,
                    height: dims.1,
                    hi_dpi: dims.2,
                    detail: None,
                    refresh_hz,
                },
            ))
        }
        None => {
            if !reported_active && reported_index.is_none() {
                return None;
            }
            Some((
                false,
                None,
                VirtualDisplayReply {
                    state: VirtualDisplayState::Failed,
                    display_index: None,
                    width: dims.0,
                    height: dims.1,
                    hi_dpi: dims.2,
                    detail: Some(
                        "Virtual display is no longer active in extended desktop topology".into(),
                    ),
                    refresh_hz: None,
                },
            ))
        }
    }
}

#[cfg(any(windows, test))]
fn refresh_hz_from_rational(numerator: u32, denominator: u32) -> Option<u16> {
    if numerator == 0 || denominator == 0 {
        return None;
    }
    let hz = (f64::from(numerator) / f64::from(denominator)).round();
    if !hz.is_finite() || !(1.0..=1000.0).contains(&hz) {
        return None;
    }
    Some(hz as u16)
}

#[cfg(any(windows, test))]
fn compute_windows_target_mode_for(
    width: u32,
    height: u32,
    refresh_hz: u16,
    dpi_scale_pct: u32,
) -> (u32, u32, u32) {
    let mut w = width.max(320) as f64;
    let mut h = height.max(240) as f64;
    // 若开启了“自动对齐主屏缩放比例”（例如 4K 主屏在 150%/200%），按主屏 DPI 比例放大 MttVDD 物理分辨率，
    // 既让 Windows 解锁同档位 150%/200% DPI 缩放（修复跨屏截图截不全），又让 iPad 获得真正 Retina 级清晰度。
    if dpi_scale_pct > 100 {
        let factor = (f64::from(dpi_scale_pct) / 100.0).clamp(1.0, 2.5);
        w *= factor;
        h *= factor;
    }
    // 保持请求长宽比不变（如 iPad 4:3 / 1.43:1），同时确保短边 >= 720、长边 >= 1024，保证桌面窗口排版充裕清晰
    let min_short = 720.0;
    let min_long = 1024.0;
    let cur_short = w.min(h);
    let cur_long = w.max(h);
    let up = (min_short / cur_short).max(min_long / cur_long).max(1.0);
    w *= up;
    h *= up;
    let down = (3840.0 / w).min(2400.0 / h).min(1.0);
    w *= down;
    h *= down;
    let (min_w, min_h) = if w >= h { (800, 600) } else { (600, 800) };
    let tw = ((w.round() as u32).clamp(min_w, 3840)) & !1;
    let th = ((h.round() as u32).clamp(min_h, 2400)) & !1;
    let hz = u32::from(if refresh_hz == 0 {
        60
    } else {
        refresh_hz.clamp(30, 120)
    });
    (tw, th, hz)
}

#[cfg(any(windows, test))]
fn build_windows_vdd_modes(
    req_w: u32,
    req_h: u32,
    refresh_hz: u16,
    hi_dpi: bool,
    dpi_scale_pct: u32,
) -> Vec<(u32, u32, u32)> {
    let (tw, th, hz) = compute_windows_target_mode_for(req_w, req_h, refresh_hz, dpi_scale_pct);
    let mut modes = Vec::with_capacity(32);
    let mut push_unique = |mw: u32, mh: u32, mhz: u32| {
        if !modes.iter().any(|&(ew, eh, _)| ew == mw && eh == mh) {
            modes.push((mw, mh, mhz));
        }
    };
    push_unique(tw, th, hz);
    // Independently compute the rotated portrait/landscape target mode through the exact same
    // DPI & clamping formula so rotating 13" iPad @ 200% DPI (1366x1024 <-> 1024x1366 -> 1798x2400)
    // switches in-place via SetDisplayConfig without tearing down MttVDD.
    if req_w != req_h {
        let (rw, rh, _) = compute_windows_target_mode_for(req_h, req_w, refresh_hz, dpi_scale_pct);
        push_unique(rw, rh, hz);
    }
    if hi_dpi && tw * 2 <= 3840 && th * 2 <= 2400 {
        push_unique(tw * 2, th * 2, hz);
    }
    // Pre-register common iPad native fullscreen landscape & portrait modes at the active host DPI
    // so entering/exiting Safari fullscreen (e.g. 1194x712 <-> 1194x834) switches in-place too.
    for (iw, ih) in [
        (1376, 1032),
        (1366, 1024),
        (1210, 834),
        (1194, 834),
        (1180, 820),
        (1133, 744),
        (1080, 810),
        (1024, 768),
    ] {
        let (lw, lh, _) = compute_windows_target_mode_for(iw, ih, refresh_hz, dpi_scale_pct);
        push_unique(lw, lh, hz);
        let (pw, ph, _) = compute_windows_target_mode_for(ih, iw, refresh_hz, dpi_scale_pct);
        push_unique(pw, ph, hz);
    }
    for (fw, fh, fhz) in [
        (1920, 1344, 60),
        (1344, 1920, 60),
        (2048, 1536, 60),
        (1536, 2048, 60),
        (1366, 1024, 60),
        (1024, 1366, 60),
        (1194, 834, 60),
        (834, 1194, 60),
        (1180, 820, 60),
        (820, 1180, 60),
        (1920, 1280, 60),
        (1280, 1920, 60),
        (1920, 1080, 60),
        (1080, 1920, 60),
        (2560, 1440, 60),
    ] {
        push_unique(fw, fh, fhz);
    }
    modes
}

#[cfg(any(windows, test))]
mod topology;

#[cfg(any(windows, test))]
fn find_windows_virtual_display_index(
    displays: &[airhand_proto::session::DisplayInfo],
    gdi_source_name: &str,
    allow_headless_primary: bool,
) -> Option<u8> {
    displays
        .iter()
        .enumerate()
        .find(|(_, d)| {
            d.name.eq_ignore_ascii_case(gdi_source_name)
                && (allow_headless_primary || (!d.primary && (d.x != 0 || d.y != 0)))
        })
        .and_then(|(idx, _)| u8::try_from(idx).ok())
}

#[cfg(any(target_os = "macos", test))]
fn find_macos_virtual_display_index(
    displays: &[airhand_proto::session::DisplayInfo],
    display_id: u32,
    is_virtual: bool,
) -> Option<u8> {
    let expected_name = format!("Display {display_id}");
    if let Some(pos) = displays.iter().position(|d| d.name == expected_name) {
        return u8::try_from(pos).ok();
    }
    if displays.len() == 1 && is_virtual {
        return Some(0);
    }
    None
}

#[cfg(target_os = "macos")]
pub(super) mod macos {
    use std::ffi::{CStr, c_void};
    use std::time::{Duration, Instant};

    use airhand_proto::tools::VirtualDisplayReq;
    use dispatch2::DispatchQueue;
    use objc2::msg_send;
    use objc2::rc::{Retained, autoreleasepool};
    use objc2::runtime::{AnyClass, AnyObject};
    use objc2_core_foundation::{CGPoint, CGSize};
    use objc2_foundation::{NSArray, NSString};

    const AIRHAND_VENDOR_ID: u32 = 0x4148;
    const AIRHAND_PRODUCT_ID: u32 = 0x0400;
    const K_CG_CONFIGURE_FOR_SESSION: u32 = 1;

    #[link(name = "CoreGraphics", kind = "framework")]
    unsafe extern "C" {
        fn CGGetOnlineDisplayList(
            max_displays: u32,
            online_displays: *mut u32,
            display_count: *mut u32,
        ) -> i32;
        fn CGDisplayMirrorsDisplay(display: u32) -> u32;
        fn CGDisplayVendorNumber(display: u32) -> u32;
        fn CGDisplayModelNumber(display: u32) -> u32;
        fn CGBeginDisplayConfiguration(config: *mut *mut c_void) -> i32;
        fn CGConfigureDisplayMirrorOfDisplay(config: *mut c_void, display: u32, master: u32) -> i32;
        fn CGConfigureDisplayOrigin(config: *mut c_void, display: u32, x: i32, y: i32) -> i32;
        fn CGCompleteDisplayConfiguration(config: *mut c_void, option: u32) -> i32;
        fn CGCancelDisplayConfiguration(config: *mut c_void) -> i32;
    }

    pub fn is_airhand_virtual_id(display_id: u32) -> bool {
        unsafe {
            CGDisplayVendorNumber(display_id) == AIRHAND_VENDOR_ID
                && CGDisplayModelNumber(display_id) == AIRHAND_PRODUCT_ID
        }
    }

    /// Inspects the unfiltered online display list (which includes mirror slaves excluded by
    /// `host::macos::displays()`). If `display_id` is currently mirroring another display, breaks
    /// the mirror relationship so WindowServer promotes it into an independent extended display.
    fn ensure_unmirrored(display_id: u32) -> bool {
        unsafe {
            let mut ids = [0u32; 32];
            let mut count = 0u32;
            if CGGetOnlineDisplayList(ids.len() as u32, ids.as_mut_ptr(), &mut count) != 0 {
                return false;
            }
            let online = &ids[..(count as usize).min(ids.len())];
            if !online.contains(&display_id) {
                return false;
            }
            let master = CGDisplayMirrorsDisplay(display_id);
            if master == 0 {
                return true;
            }
            let mut cfg: *mut c_void = std::ptr::null_mut();
            if CGBeginDisplayConfiguration(&mut cfg) != 0 || cfg.is_null() {
                tracing::warn!(display_id, master, "CGBeginDisplayConfiguration failed while unmirroring virtual display");
                return false;
            }
            let rc_mirror = CGConfigureDisplayMirrorOfDisplay(cfg, display_id, 0);
            if rc_mirror != 0 {
                let _ = CGCancelDisplayConfiguration(cfg);
                tracing::warn!(display_id, master, rc_mirror, "CGConfigureDisplayMirrorOfDisplay failed");
                return false;
            }
            let rc_complete = CGCompleteDisplayConfiguration(cfg, K_CG_CONFIGURE_FOR_SESSION);
            if rc_complete != 0 {
                // CoreGraphics invalidates `cfg` upon CGCompleteDisplayConfiguration regardless
                // of return code; never call CGCancelDisplayConfiguration after Complete.
                tracing::warn!(display_id, master, rc_complete, "CGCompleteDisplayConfiguration failed while unmirroring virtual display");
                return false;
            }
            tracing::info!(display_id, former_master = master, "broke cached macOS mirror relationship on virtual display");
            true
        }
    }

    pub fn position_virtual_display(
        display_id: u32,
        placement: crate::placement::RelativePlacement,
    ) -> bool {
        let _ = ensure_unmirrored(display_id);
        let list = crate::host::macos::displays();
        let Some(me) = list.iter().find(|d| d.id == display_id) else {
            return false;
        };
        let Some(primary) = list.iter().find(|d| d.primary).or_else(|| list.first()) else {
            return false;
        };
        if primary.id == display_id {
            return false;
        }
        let primary_rect = crate::standby::ScreenRect::new(
            primary.x.round() as i32,
            primary.y.round() as i32,
            (primary.x + primary.points_w).round() as i32,
            (primary.y + primary.points_h).round() as i32,
        );
        let others: Vec<crate::standby::ScreenRect> = list
            .iter()
            .filter(|d| d.id != primary.id && d.id != display_id)
            .map(|d| {
                crate::standby::ScreenRect::new(
                    d.x.round() as i32,
                    d.y.round() as i32,
                    (d.x + d.points_w).round() as i32,
                    (d.y + d.points_h).round() as i32,
                )
            })
            .collect();
        let my_w = (me.points_w.round() as u32).max(320);
        let my_h = (me.points_h.round() as u32).max(240);
        let (tx, ty) =
            crate::placement::compute_placement_origin(primary_rect, &others, my_w, my_h, placement);
        if (me.x.round() as i32) == tx && (me.y.round() as i32) == ty {
            return true;
        }
        unsafe {
            let mut cfg: *mut c_void = std::ptr::null_mut();
            if CGBeginDisplayConfiguration(&mut cfg) != 0 || cfg.is_null() {
                return false;
            }
            // Explicitly break any cached mirror relationship so the virtual display always acts
            // as an independent extended desktop rather than mirroring the primary monitor.
            if CGConfigureDisplayMirrorOfDisplay(cfg, display_id, 0) != 0 {
                let _ = CGCancelDisplayConfiguration(cfg);
                return false;
            }
            if CGConfigureDisplayOrigin(cfg, display_id, tx, ty) != 0 {
                let _ = CGCancelDisplayConfiguration(cfg);
                return false;
            }
            if CGCompleteDisplayConfiguration(cfg, K_CG_CONFIGURE_FOR_SESSION) != 0 {
                return false;
            }
        }
        true
    }

    pub fn reposition_any_active(placement: crate::placement::RelativePlacement) -> bool {
        let list = crate::host::macos::displays();
        let Some(v) = list.iter().find(|d| !d.primary && is_airhand_virtual_id(d.id)) else {
            return false;
        };
        position_virtual_display(v.id, placement)
    }

    pub struct VirtualScreen {
        _display: Retained<AnyObject>,
        pub _display_id: u32,
        pub width: u32,
        pub height: u32,
        pub hi_dpi: bool,
        pub refresh_hz: u16,
        max_w: u32,
        max_h: u32,
    }

    // CoreGraphics 虚拟显示器对象由会话独占持有，仅在会话串行请求中创建与释放
    unsafe impl Send for VirtualScreen {}

    fn cls(name: &CStr) -> Option<&'static AnyClass> {
        AnyClass::get(name)
    }

    pub(super) fn normalize_refresh_hz(refresh_hz: u16) -> u16 {
        if refresh_hz == 0 {
            60
        } else {
            refresh_hz.clamp(30, 120)
        }
    }

    /// 先按目标刷新率尝试设置虚拟显示器模式；若高于 60 Hz 且系统拒绝（`applySettings:` 返回 false 等），
    /// 自动回退至 60 Hz 重试，确保无论 60 Hz 还是 120 Hz iPad 均不会因高刷模式失败而挂载失败。
    pub(super) fn apply_with_60hz_fallback<T, E>(
        requested_hz: u16,
        mut attempt: impl FnMut(u16) -> Result<T, E>,
    ) -> Result<(T, u16), E> {
        let primary = normalize_refresh_hz(requested_hz);
        match attempt(primary) {
            Ok(val) => Ok((val, primary)),
            Err(_) if primary > 60 => {
                tracing::warn!(
                    requested_hz = primary,
                    "CGVirtualDisplay mode at {primary} Hz failed, retrying with 60 Hz fallback"
                );
                attempt(60).map(|val| (val, 60))
            }
            Err(err) => Err(err),
        }
    }

    fn apply_mode_settings(
        disp: &AnyObject,
        logical_w: u32,
        logical_h: u32,
        use_hidpi: bool,
        hz: u16,
    ) -> Result<(), String> {
        let mode_cls = cls(c"CGVirtualDisplayMode")
            .ok_or_else(|| "CGVirtualDisplayMode unavailable".to_string())?;
        let settings_cls = cls(c"CGVirtualDisplaySettings")
            .ok_or_else(|| "CGVirtualDisplaySettings unavailable".to_string())?;
        unsafe {
            let m1_alloc: *mut AnyObject = msg_send![mode_cls, alloc];
            let m1_raw: *mut AnyObject = msg_send![
                m1_alloc,
                initWithWidth: logical_w,
                height: logical_h,
                refreshRate: f64::from(hz)
            ];
            let m1 = Retained::from_raw(m1_raw)
                .ok_or_else(|| "failed to create logical display mode".to_string())?;

            // With hiDPI=1, CGVirtualDisplayMode specifies logical points (macOS renders
            // at 2x backing pixels). Passing a second doubled mode causes macOS 26 to
            // promote the doubled size to 2x logical (e.g. 4776x3336) and stall encoding.
            let modes_vec: Vec<Retained<AnyObject>> = vec![m1];
            let refs: Vec<&AnyObject> = modes_vec.iter().map(|r| &**r).collect();
            let modes_arr = NSArray::from_slice(&refs);

            let settings: Option<Retained<AnyObject>> = msg_send![settings_cls, new];
            let settings =
                settings.ok_or_else(|| "failed to allocate display settings".to_string())?;
            let hidpi_flag: u32 = if use_hidpi { 1 } else { 0 };
            let _: () = msg_send![&settings, setHiDPI: hidpi_flag];
            let _: () = msg_send![&settings, setModes: &*modes_arr];

            let applied: bool = msg_send![disp, applySettings: &*settings];
            if !applied {
                return Err("CGVirtualDisplay applySettings returned false".into());
            }
            Ok(())
        }
    }

    pub fn is_supported() -> bool {
        cls(c"CGVirtualDisplay").is_some()
            && cls(c"CGVirtualDisplayDescriptor").is_some()
            && cls(c"CGVirtualDisplayMode").is_some()
            && cls(c"CGVirtualDisplaySettings").is_some()
    }

    pub fn wait_display_gone() {
        std::thread::sleep(Duration::from_millis(120));
    }

    impl VirtualScreen {
        pub fn create(
            session_id: u64,
            req: &VirtualDisplayReq,
        ) -> Result<(Self, Option<u8>), String> {
            Self::create_screen(session_id, req, false)
        }

        pub(in crate::host) fn create_screen(
            session_id: u64,
            req: &VirtualDisplayReq,
            dedicated: bool,
        ) -> Result<(Self, Option<u8>), String> {
            let logical_w = req.width.clamp(640, 5120) & !1;
            let logical_h = req.height.clamp(480, 3200) & !1;
            let use_hidpi = req.hi_dpi && logical_w <= 3840 && logical_h <= 2400;
            let scale = if use_hidpi { 2 } else { 1 };
            let mode_max_w = logical_w * scale;
            let mode_max_h = logical_h * scale;
            // 预留至 5K 级描述符容量，支持热待命模式下不同尺寸 iPad 扫码时原位切换分辨率而不拔插虚拟屏
            let max_w = mode_max_w.max(5464);
            let max_h = mode_max_h.max(4096);

            let (display, display_id, effective_hz) =
                autoreleasepool(|_| -> Result<(Retained<AnyObject>, u32, u16), String> {
                    let desc_cls = cls(c"CGVirtualDisplayDescriptor")
                        .ok_or_else(|| "CGVirtualDisplayDescriptor unavailable".to_string())?;
                    let disp_cls = cls(c"CGVirtualDisplay")
                        .ok_or_else(|| "CGVirtualDisplay unavailable".to_string())?;

                    unsafe {
                        let desc: Option<Retained<AnyObject>> = msg_send![desc_cls, new];
                        let desc =
                            desc.ok_or_else(|| "failed to allocate descriptor".to_string())?;
                        let name = NSString::from_str(if dedicated { "Airhand Application" } else { "Airhand Secondary Display" });
                        let _: () = msg_send![&desc, setName: &*name];
                        let _: () = msg_send![&desc, setMaxPixelsWide: max_w];
                        let _: () = msg_send![&desc, setMaxPixelsHigh: max_h];
                        let mm = CGSize {
                            width: (f64::from(logical_w) * 0.18).max(200.0),
                            height: (f64::from(logical_h) * 0.18).max(130.0),
                        };
                        let _: () = msg_send![&desc, setSizeInMillimeters: mm];
                        let _: () = msg_send![&desc, setVendorID: 0x4148u32];
                        let product = if dedicated { 0x0401u32 } else { AIRHAND_PRODUCT_ID };
                        let _: () = msg_send![&desc, setProductID: product];
                        let _: () = msg_send![&desc, setSerialNum: (session_id as u32).max(1)];
                        // 标准 sRGB / Display P3 兼容色度坐标
                        let _: () =
                            msg_send![&desc, setRedPrimary: CGPoint { x: 0.6400, y: 0.3300 }];
                        let _: () =
                            msg_send![&desc, setGreenPrimary: CGPoint { x: 0.3000, y: 0.6000 }];
                        let _: () =
                            msg_send![&desc, setBluePrimary: CGPoint { x: 0.1500, y: 0.0600 }];
                        let _: () =
                            msg_send![&desc, setWhitePoint: CGPoint { x: 0.3127, y: 0.3290 }];
                        let main_q = DispatchQueue::main();
                        let q_ptr: *const DispatchQueue = main_q;
                        let q_obj: *const AnyObject = q_ptr.cast();
                        let _: () = msg_send![&desc, setDispatchQueue: q_obj];

                        let disp_alloc: *mut AnyObject = msg_send![disp_cls, alloc];
                        let disp_raw: *mut AnyObject =
                            msg_send![disp_alloc, initWithDescriptor: &*desc];
                        let disp = Retained::from_raw(disp_raw).ok_or_else(|| {
                            "CGVirtualDisplay initWithDescriptor returned nil".to_string()
                        })?;

                        let (display_id, effective_hz) =
                            apply_with_60hz_fallback(req.refresh_hz, |hz| -> Result<u32, String> {
                                apply_mode_settings(&disp, logical_w, logical_h, use_hidpi, hz)?;
                                let display_id: u32 = msg_send![&disp, displayID];
                                if display_id == 0 {
                                    return Err("CGVirtualDisplay returned displayID 0".to_string());
                                }
                                Ok(display_id)
                            })?;
                        Ok((disp, display_id, effective_hz))
                    }
                })?;

            // 合盖锁屏 DarkWake 下挂载 CGVirtualDisplay 后立即推送一次用户活动声明，促使 WindowServer 将虚拟屏激活并渲染锁屏界面
            if !dedicated {
                crate::host::macos::pulse_user_activity_once();
            }

            // 等待 WindowServer 将新虚拟屏登记进 CGGetActiveDisplayList（锁屏/DarkWake 唤醒放宽至 3 秒并适时补推）
            let started = Instant::now();
            let deadline = started + Duration::from_millis(3000);
            let mut appeared = false;
            let mut repulsed = 0u8;
            while Instant::now() < deadline {
                // If macOS attached the newly created virtual display as a mirror slave, break
                // mirroring via the unfiltered online display list BEFORE checking `displays()`
                // (which intentionally filters out mirror slaves).
                let _ = ensure_unmirrored(display_id);
                let list = crate::host::macos::displays();
                if list.iter().any(|d| d.id == display_id) {
                    appeared = true;
                    break;
                }
                let elapsed = started.elapsed();
                if !dedicated && ((repulsed == 0 && elapsed >= Duration::from_millis(600))
                    || (repulsed == 1 && elapsed >= Duration::from_millis(1500)))
                {
                    repulsed += 1;
                    crate::host::macos::pulse_user_activity_once();
                }
                std::thread::sleep(Duration::from_millis(45));
            }
            if appeared {
                let list = crate::host::macos::displays();
                if list.len() > 1 {
                    let placement = crate::placement::ipad_placement();
                    if position_virtual_display(display_id, placement) {
                        crate::placement::bump_arrangement_generation();
                        crate::standby::refresh_after_topology_change();
                    }
                } else if !dedicated {
                    // 唯一无头主屏就绪后补推一次活动声明，确保 loginwindow 立即开始输出首帧
                    crate::host::macos::pulse_user_activity_once();
                }
            }
            // 移位到左侧/上方会改变 displays() 的从左到右排序下标，必须在定位后重新查询序号
            let found_idx = crate::host::macos::displays()
                .iter()
                .position(|d| d.id == display_id)
                .and_then(|pos| u8::try_from(pos).ok());

            Ok((
                Self {
                    _display: display,
                    _display_id: display_id,
                    width: logical_w,
                    height: logical_h,
                    hi_dpi: use_hidpi,
                    refresh_hz: effective_hz,
                    max_w,
                    max_h,
                },
                found_idx,
            ))
        }

        pub fn current_display_index(&self) -> Option<u8> {
            let list = crate::host::macos::displays();
            list.iter()
                .position(|d| d.id == self._display_id)
                .and_then(|pos| u8::try_from(pos).ok())
        }

        /// 热待命复用：分辨率与刷新率相同时应用最新摆位并 0ms 返回序号；变化但在描述符上限内时原位 `applySettings:`（零拔插）
        pub fn reuse_or_apply_mode(&mut self, req: &VirtualDisplayReq) -> Option<u8> {
            let logical_w = req.width.clamp(640, 5120) & !1;
            let logical_h = req.height.clamp(480, 3200) & !1;
            let use_hidpi = req.hi_dpi && logical_w <= 3840 && logical_h <= 2400;
            let requested_hz = normalize_refresh_hz(req.refresh_hz);
            let placement = crate::placement::ipad_placement();
            let _ = ensure_unmirrored(self._display_id);
            if self.width == logical_w
                && self.height == logical_h
                && self.hi_dpi == use_hidpi
                && self.refresh_hz == requested_hz
            {
                if position_virtual_display(self._display_id, placement) {
                    crate::placement::bump_arrangement_generation();
                    crate::standby::refresh_after_topology_change();
                }
                return self.current_display_index();
            }
            let scale = if use_hidpi { 2 } else { 1 };
            let mode_max_w = logical_w * scale;
            let mode_max_h = logical_h * scale;
            if mode_max_w > self.max_w || mode_max_h > self.max_h {
                return None;
            }
            let effective_hz = autoreleasepool(|_| {
                apply_with_60hz_fallback(requested_hz, |hz| {
                    apply_mode_settings(&self._display, logical_w, logical_h, use_hidpi, hz)
                })
                .ok()
                .map(|((), hz)| hz)
            })?;
            let deadline = Instant::now() + Duration::from_millis(320);
            while Instant::now() < deadline {
                let _ = ensure_unmirrored(self._display_id);
                let list = crate::host::macos::displays();
                if list.iter().any(|d| {
                    d.id == self._display_id
                        && (d.points_w.round() as u32) == logical_w
                        && (d.points_h.round() as u32) == logical_h
                }) {
                    self.width = logical_w;
                    self.height = logical_h;
                    self.hi_dpi = use_hidpi;
                    self.refresh_hz = effective_hz;
                    if position_virtual_display(self._display_id, placement) {
                        crate::placement::bump_arrangement_generation();
                        crate::standby::refresh_after_topology_change();
                    }
                    return self.current_display_index();
                }
                std::thread::sleep(Duration::from_millis(25));
            }
            None
        }
    }
}

#[cfg(windows)]
mod win {
    use std::collections::{HashMap, HashSet};
    use std::os::windows::process::CommandExt;
    use std::path::{Path, PathBuf};
    use std::process::Command;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Arc, Condvar, Mutex};
    use std::time::{Duration, Instant};

    use airhand_proto::tools::VirtualDisplayReq;
    use windows::Win32::Devices::Display::{
        DISPLAYCONFIG_DEVICE_INFO_GET_SOURCE_NAME, DISPLAYCONFIG_DEVICE_INFO_GET_TARGET_NAME,
        DISPLAYCONFIG_DEVICE_INFO_HEADER, DISPLAYCONFIG_MODE_INFO,
        DISPLAYCONFIG_MODE_INFO_TYPE_SOURCE, DISPLAYCONFIG_OUTPUT_TECHNOLOGY_INDIRECT_VIRTUAL,
        DISPLAYCONFIG_PATH_INFO, DISPLAYCONFIG_PIXELFORMAT_32BPP, DISPLAYCONFIG_RATIONAL,
        DISPLAYCONFIG_ROTATION_IDENTITY, DISPLAYCONFIG_SCALING_IDENTITY,
        DISPLAYCONFIG_SCANLINE_ORDERING_UNSPECIFIED, DISPLAYCONFIG_SOURCE_DEVICE_NAME,
        DISPLAYCONFIG_SOURCE_MODE, DISPLAYCONFIG_TARGET_DEVICE_NAME, DisplayConfigGetDeviceInfo,
        GetDisplayConfigBufferSizes, QDC_ALL_PATHS, QDC_ONLY_ACTIVE_PATHS,
        QUERY_DISPLAY_CONFIG_FLAGS, QueryDisplayConfig, SDC_ALLOW_CHANGES, SDC_APPLY,
        SDC_USE_SUPPLIED_DISPLAY_CONFIG, SetDisplayConfig,
    };
    use windows::Win32::Devices::Enumeration::Pnp::{
        HSWDEVICE, SW_DEVICE_CREATE_INFO, SWDeviceCapabilitiesDriverRequired,
        SWDeviceCapabilitiesRemovable, SWDeviceCapabilitiesSilentInstall, SwDeviceClose,
        SwDeviceCreate,
    };
    use windows::Win32::Foundation::{LUID, POINTL, WIN32_ERROR};
    use windows::Win32::Security::Cryptography::{
        CERT_CONTEXT, CERT_OPEN_STORE_FLAGS, CERT_QUERY_CONTENT_FLAG_PKCS7_SIGNED,
        CERT_QUERY_ENCODING_TYPE, CERT_QUERY_FORMAT_FLAG_BINARY, CERT_QUERY_OBJECT_FILE,
        CERT_STORE_ADD_REPLACE_EXISTING, CERT_STORE_PROV_SYSTEM_W,
        CERT_SYSTEM_STORE_LOCAL_MACHINE, CertAddCertificateContextToStore, CertCloseStore,
        CertEnumCertificatesInStore, CertFreeCertificateContext, CertOpenStore, CryptQueryObject,
        HCERTSTORE,
    };
    use windows::Win32::System::Registry::{
        HKEY_LOCAL_MACHINE, KEY_READ, REG_SZ, RegCloseKey, RegDeleteKeyValueW, RegOpenKeyExW,
        RegQueryValueExW, RegSetKeyValueW,
    };
    use windows::core::{HRESULT, HSTRING, PCWSTR, w};

    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    const PATH_ACTIVE: u32 = 1;
    const VDD_REG_SUBKEY: &str = r"SOFTWARE\MikeTheTech\VirtualDisplayDriver";
    const VDD_REG_VALUE: &str = "VDDPATH";

    type TargetKey = (i32, u32, u32);
    type SourceKey = (i32, u32, u32);

    static DRIVER_STAGED: AtomicBool = AtomicBool::new(false);

    fn bundled_vdd_dir() -> Option<PathBuf> {
        let exe = std::env::current_exe().ok()?;
        let dir = exe.parent()?.join("vdd");
        (dir.join("MttVDD.inf").is_file() && dir.join("MttVDD.dll").is_file()).then_some(dir)
    }

    fn installed_umdf_dll_exists() -> bool {
        let sys_root = std::env::var_os("SystemRoot")
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from(r"C:\Windows"));
        sys_root
            .join(r"System32\drivers\UMDF\MttVDD.dll")
            .is_file()
    }

    pub fn is_supported() -> bool {
        bundled_vdd_dir().is_some() || installed_umdf_dll_exists()
    }

    pub fn wait_display_gone() {
        std::thread::sleep(Duration::from_millis(240));
        purge_vdd_graphics_cache();
    }

    /// 清理 Windows `GraphicsDrivers\Configuration` 与 `Connectivity` 中包含 `MttVDD` 硬件标识（`MTT1337`）的
    /// 临时多屏拓扑缓存项，防止按需虚拟副屏污染系统物理显示器（如笔记本合盖/单外接屏）的开机记忆拓扑。
    pub fn purge_vdd_graphics_cache() {
        use winreg::{
            RegKey,
            enums::{HKEY_LOCAL_MACHINE as HKLM_PREDEF, KEY_ALL_ACCESS},
        };
        let hklm = RegKey::predef(HKLM_PREDEF);
        for sub in [
            r"SYSTEM\CurrentControlSet\Control\GraphicsDrivers\Configuration",
            r"SYSTEM\CurrentControlSet\Control\GraphicsDrivers\Connectivity",
        ] {
            if let Ok(key) = hklm.open_subkey_with_flags(sub, KEY_ALL_ACCESS) {
                let stale: Vec<String> = key
                    .enum_keys()
                    .filter_map(Result::ok)
                    .filter(|name| name.contains("MTT1337"))
                    .collect();
                for name in stale {
                    let _ = key.delete_subkey_all(&name);
                }
            }
        }
    }

    fn runtime_vdd_dir() -> PathBuf {
        let base = std::env::var_os("ProgramData")
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from(r"C:\ProgramData"));
        base.join("Airhand").join("vdd")
    }

    pub fn cleanup_runtime_config() {
        purge_vdd_graphics_cache();
        let rt_dir = runtime_vdd_dir();
        if let Some(cur) = read_vdd_reg_path()
            && Path::new(&cur) == rt_dir.as_path()
        {
            unsafe {
                let _ = RegDeleteKeyValueW(
                    HKEY_LOCAL_MACHINE,
                    &HSTRING::from(VDD_REG_SUBKEY),
                    &HSTRING::from(VDD_REG_VALUE),
                );
            }
        }
        let _ = std::fs::remove_dir_all(&rt_dir);
    }

    /// 将 `MttVDD.cat` 中的 SignPath 发布者证书（排除自签名根证书）导入 `LocalMachine\TrustedPublisher`，
    /// 使 `pnputil /add-driver` 在静默服务态下零弹窗完成驱动预置。
    fn import_signer_certs_from_cat(cat_path: &Path) -> Result<(), String> {
        let cat_w = HSTRING::from(cat_path.as_os_str());
        unsafe {
            let mut cat_store = HCERTSTORE::default();
            CryptQueryObject(
                CERT_QUERY_OBJECT_FILE,
                cat_w.as_ptr().cast(),
                CERT_QUERY_CONTENT_FLAG_PKCS7_SIGNED,
                CERT_QUERY_FORMAT_FLAG_BINARY,
                0,
                None,
                None,
                None,
                Some(&mut cat_store),
                None,
                None,
            )
            .map_err(|e| format!("CryptQueryObject({}): {e}", cat_path.display()))?;

            let trusted_res = CertOpenStore(
                CERT_STORE_PROV_SYSTEM_W,
                CERT_QUERY_ENCODING_TYPE(0),
                None,
                CERT_OPEN_STORE_FLAGS(CERT_SYSTEM_STORE_LOCAL_MACHINE),
                Some(w!("TrustedPublisher").as_ptr().cast()),
            );
            let trusted = match trusted_res {
                Ok(s) => s,
                Err(e) => {
                    let _ = CertCloseStore(Some(cat_store), 0);
                    return Err(format!("CertOpenStore(TrustedPublisher): {e}"));
                }
            };

            let mut prev: Option<*const CERT_CONTEXT> = None;
            loop {
                let ctx = CertEnumCertificatesInStore(cat_store, prev);
                if ctx.is_null() {
                    break;
                }
                if !(*ctx).pCertInfo.is_null() {
                    let info = &*(*ctx).pCertInfo;
                    let subj = std::slice::from_raw_parts(
                        info.Subject.pbData,
                        info.Subject.cbData as usize,
                    );
                    let iss =
                        std::slice::from_raw_parts(info.Issuer.pbData, info.Issuer.cbData as usize);
                    // 只将非自签名的发布者/中间证书加入 TrustedPublisher，绝不改动系统根证书库
                    if subj != iss {
                        let _ = CertAddCertificateContextToStore(
                            Some(trusted),
                            ctx,
                            CERT_STORE_ADD_REPLACE_EXISTING,
                            None,
                        );
                    }
                }
                prev = Some(ctx);
            }
            if let Some(last) = prev {
                let _ = CertFreeCertificateContext(Some(last));
            }
            let _ = CertCloseStore(Some(trusted), 0);
            let _ = CertCloseStore(Some(cat_store), 0);
        }
        Ok(())
    }

    pub fn ensure_driver_staged() -> Result<(), String> {
        if DRIVER_STAGED.load(Ordering::Acquire) {
            return Ok(());
        }
        let Some(dir) = bundled_vdd_dir() else {
            if installed_umdf_dll_exists() {
                DRIVER_STAGED.store(true, Ordering::Release);
                return Ok(());
            }
            return Err("bundled Windows IddCx driver files (vdd\\MttVDD.inf) not found".into());
        };

        let cat = dir.join("MttVDD.cat");
        if cat.is_file()
            && let Err(e) = import_signer_certs_from_cat(&cat)
        {
            tracing::warn!("TrustedPublisher import warning: {e}");
        }

        let inf = dir.join("MttVDD.inf");
        let sys_root = std::env::var_os("SystemRoot")
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from(r"C:\Windows"));
        let pnputil = sys_root.join(r"System32\pnputil.exe");
        let out = Command::new(&pnputil)
            .args(["/add-driver", &inf.to_string_lossy()])
            .creation_flags(CREATE_NO_WINDOW)
            .output()
            .map_err(|e| format!("can't run pnputil.exe: {e}"))?;
        // pnputil: 0 = 成功加入驱动库，259 (ERROR_NO_MORE_ITEMS) = 已存在最新同版驱动
        let code = out.status.code().unwrap_or(-1);
        if code != 0 && code != 259 && !installed_umdf_dll_exists() {
            let msg = String::from_utf8_lossy(&out.stdout);
            return Err(format!("pnputil /add-driver failed (code {code}): {}", msg.trim()));
        }
        DRIVER_STAGED.store(true, Ordering::Release);
        Ok(())
    }

    fn read_vdd_reg_path() -> Option<String> {
        unsafe {
            let mut key = Default::default();
            if RegOpenKeyExW(
                HKEY_LOCAL_MACHINE,
                &HSTRING::from(VDD_REG_SUBKEY),
                Some(0),
                KEY_READ,
                &mut key,
            )
            .is_err()
            {
                return None;
            }
            let mut buf = [0u16; 512];
            let mut bytes = (buf.len() * 2) as u32;
            let res = RegQueryValueExW(
                key,
                &HSTRING::from(VDD_REG_VALUE),
                None,
                None,
                Some(buf.as_mut_ptr().cast()),
                Some(&mut bytes),
            );
            let _ = RegCloseKey(key);
            if res.is_err() || bytes < 2 {
                return None;
            }
            let len = (bytes as usize / 2).min(buf.len());
            let end = buf[..len].iter().position(|&c| c == 0).unwrap_or(len);
            Some(String::from_utf16_lossy(&buf[..end]))
        }
    }

    fn write_vdd_reg_path(path: &str) -> Result<(), String> {
        let wide: Vec<u16> = path.encode_utf16().chain([0]).collect();
        unsafe {
            RegSetKeyValueW(
                HKEY_LOCAL_MACHINE,
                &HSTRING::from(VDD_REG_SUBKEY),
                &HSTRING::from(VDD_REG_VALUE),
                REG_SZ.0,
                Some(wide.as_ptr().cast()),
                (wide.len() * 2) as u32,
            )
            .ok()
            .map_err(|e| format!("RegSetKeyValueW(VDDPATH): {e}"))
        }
    }

    fn effective_dpi_scale_pct(allow_headless_primary: bool) -> u32 {
        if !allow_headless_primary && crate::config::is_match_primary_dpi_enabled() {
            crate::display_topo::primary_dpi_scale_pct()
        } else {
            100
        }
    }

    fn compute_target_mode(req: &VirtualDisplayReq, allow_headless_primary: bool) -> (u32, u32, u32) {
        super::compute_windows_target_mode_for(
            req.width,
            req.height,
            req.refresh_hz,
            effective_dpi_scale_pct(allow_headless_primary),
        )
    }

    fn write_vdd_settings_xml(
        dir: &Path,
        req: &VirtualDisplayReq,
        allow_headless_primary: bool,
    ) -> Result<(), String> {
        std::fs::create_dir_all(dir)
            .map_err(|e| format!("can't create {}: {e}", dir.display()))?;
        let dpi_pct = effective_dpi_scale_pct(allow_headless_primary);
        let modes = super::build_windows_vdd_modes(
            req.width,
            req.height,
            req.refresh_hz,
            req.hi_dpi,
            dpi_pct,
        );
        let hz = modes.first().map_or(60, |m| m.2);
        let mut res_xml = String::new();
        for (mw, mh, mhz) in modes {
            res_xml.push_str(&format!(
                "        <resolution><width>{mw}</width><height>{mh}</height><refresh_rate>{mhz}</refresh_rate></resolution>\n"
            ));
        }
        let xml = format!(
            r#"<?xml version='1.0' encoding='utf-8'?>
<vdd_settings>
    <monitors><count>1</count></monitors>
    <gpu><friendlyname>default</friendlyname></gpu>
    <global><g_refresh_rate>{hz}</g_refresh_rate></global>
    <resolutions>
{res_xml}    </resolutions>
    <logging>
        <SendLogsThroughPipe>false</SendLogsThroughPipe>
        <logging>false</logging>
        <debuglogging>false</debuglogging>
    </logging>
    <colour>
        <SDR10bit>false</SDR10bit>
        <HDRPlus>false</HDRPlus>
        <ColourFormat>RGB</ColourFormat>
    </colour>
    <cursor>
        <HardwareCursor>true</HardwareCursor>
        <CursorMaxX>128</CursorMaxX>
        <CursorMaxY>128</CursorMaxY>
        <AlphaCursorSupport>true</AlphaCursorSupport>
        <XorCursorSupportLevel>2</XorCursorSupportLevel>
    </cursor>
    <edid>
        <CustomEdid>false</CustomEdid>
        <CustomDisplayId>false</CustomDisplayId>
        <PreventSpoof>false</PreventSpoof>
        <EdidCeaOverride>false</EdidCeaOverride>
    </edid>
    <iddcx>
        <D3D12SwapChain>true</D3D12SwapChain>
        <VirtualI2c>false</VirtualI2c>
        <StaticDesktopReencodeFrameCount>0</StaticDesktopReencodeFrameCount>
    </iddcx>
</vdd_settings>
"#
        );
        std::fs::write(dir.join("vdd_settings.xml"), xml)
            .map_err(|e| format!("can't write vdd_settings.xml: {e}"))
    }

    fn trim_wide(buf: &[u16]) -> String {
        let end = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
        String::from_utf16_lossy(&buf[..end])
    }

    fn target_key(p: &DISPLAYCONFIG_PATH_INFO) -> TargetKey {
        (
            p.targetInfo.adapterId.HighPart,
            p.targetInfo.adapterId.LowPart,
            p.targetInfo.id,
        )
    }

    fn source_key(p: &DISPLAYCONFIG_PATH_INFO) -> SourceKey {
        (
            p.sourceInfo.adapterId.HighPart,
            p.sourceInfo.adapterId.LowPart,
            p.sourceInfo.id,
        )
    }

    fn query_ccd(
        flags: QUERY_DISPLAY_CONFIG_FLAGS,
    ) -> Option<(Vec<DISPLAYCONFIG_PATH_INFO>, Vec<DISPLAYCONFIG_MODE_INFO>)> {
        unsafe {
            let mut n_paths = 0u32;
            let mut n_modes = 0u32;
            if GetDisplayConfigBufferSizes(flags, &mut n_paths, &mut n_modes) != WIN32_ERROR(0) {
                return None;
            }
            if n_paths == 0 {
                return Some((Vec::new(), Vec::new()));
            }
            let mut paths = vec![DISPLAYCONFIG_PATH_INFO::default(); n_paths as usize];
            let mut modes = vec![DISPLAYCONFIG_MODE_INFO::default(); n_modes as usize];
            if QueryDisplayConfig(
                flags,
                &mut n_paths,
                paths.as_mut_ptr(),
                &mut n_modes,
                modes.as_mut_ptr(),
                None,
            ) != WIN32_ERROR(0)
            {
                return None;
            }
            paths.truncate(n_paths as usize);
            modes.truncate(n_modes as usize);
            Some((paths, modes))
        }
    }

    pub(super) fn has_active_physical_display() -> bool {
        crate::host::desktop::on_input_desktop(|| {
            query_ccd(QDC_ONLY_ACTIVE_PATHS)
                .is_some_and(|(paths, _)| paths.iter().any(|p| !is_any_virtual_target(p)))
        })
    }

    pub(super) fn has_any_physical_target() -> bool {
        crate::host::desktop::on_input_desktop(|| {
            query_ccd(QDC_ALL_PATHS).is_some_and(|(paths, _)| {
                paths
                    .iter()
                    .any(|p| p.targetInfo.targetAvailable.as_bool() && !is_any_virtual_target(p))
            })
        })
    }

    fn query_target_names(adapter_id: LUID, target_id: u32) -> (String, String) {
        let mut info = DISPLAYCONFIG_TARGET_DEVICE_NAME {
            header: DISPLAYCONFIG_DEVICE_INFO_HEADER {
                r#type: DISPLAYCONFIG_DEVICE_INFO_GET_TARGET_NAME,
                size: std::mem::size_of::<DISPLAYCONFIG_TARGET_DEVICE_NAME>() as u32,
                adapterId: adapter_id,
                id: target_id,
            },
            ..Default::default()
        };
        if unsafe { DisplayConfigGetDeviceInfo(&mut info.header) } == 0 {
            (
                trim_wide(&info.monitorFriendlyDeviceName),
                trim_wide(&info.monitorDevicePath),
            )
        } else {
            (String::new(), String::new())
        }
    }

    fn query_source_gdi_name(adapter_id: LUID, source_id: u32) -> Option<String> {
        let mut info = DISPLAYCONFIG_SOURCE_DEVICE_NAME {
            header: DISPLAYCONFIG_DEVICE_INFO_HEADER {
                r#type: DISPLAYCONFIG_DEVICE_INFO_GET_SOURCE_NAME,
                size: std::mem::size_of::<DISPLAYCONFIG_SOURCE_DEVICE_NAME>() as u32,
                adapterId: adapter_id,
                id: source_id,
            },
            ..Default::default()
        };
        if unsafe { DisplayConfigGetDeviceInfo(&mut info.header) } != 0 {
            return None;
        }
        let raw = trim_wide(&info.viewGdiDeviceName);
        let trimmed = raw.trim_start_matches(r"\\.\").to_string();
        (!trimmed.is_empty()).then_some(trimmed)
    }

    /// 严格识别 Airhand 管理的 MttVDD 虚拟屏目标（排除 GameViewer / 其它第三方常驻虚拟显卡）。
    /// 注意：Windows 11 WDDM 3.2 下 MttVDD 的 `outputTechnology` 可能上报为 `HDMI (5)` 而非 `INDIRECT_VIRTUAL (17)`，
    /// 必须直接通过 `monitorDevicePath` (`MTT1337`) 与友好名 (`VDD by MTT`) 精确判定。
    pub(super) fn is_mtt_vdd_target(p: &DISPLAYCONFIG_PATH_INFO) -> bool {
        let (friendly, path) = query_target_names(p.targetInfo.adapterId, p.targetInfo.id);
        let path_up = path.to_ascii_uppercase();
        if path_up.contains("MTT1337") || path_up.contains("MTTVDD") || path_up.contains("AIRHAND") {
            return true;
        }
        let friendly_low = friendly.to_ascii_lowercase();
        if friendly_low.contains("gameviewer")
            || friendly_low.contains("parsec")
            || friendly_low.contains("sunshine")
        {
            return false;
        }
        if friendly_low.contains("vdd by mtt") || friendly_low.contains("mttvdd") {
            return true;
        }
        p.targetInfo.outputTechnology == DISPLAYCONFIG_OUTPUT_TECHNOLOGY_INDIRECT_VIRTUAL
            && (friendly_low.contains("virtual display") || friendly_low.contains("idd"))
    }

    pub(super) fn is_any_virtual_target(p: &DISPLAYCONFIG_PATH_INFO) -> bool {
        p.targetInfo.outputTechnology == DISPLAYCONFIG_OUTPUT_TECHNOLOGY_INDIRECT_VIRTUAL
            || is_mtt_vdd_target(p)
    }

    fn compact_paths_and_modes(
        paths: &[DISPLAYCONFIG_PATH_INFO],
        modes: &[DISPLAYCONFIG_MODE_INFO],
    ) -> (Vec<DISPLAYCONFIG_PATH_INFO>, Vec<DISPLAYCONFIG_MODE_INFO>) {
        let mut out_paths = Vec::with_capacity(paths.len());
        let mut out_modes = Vec::new();
        let mut remap: HashMap<u32, u32> = HashMap::new();
        let mut map_idx = |old_idx: u32| -> u32 {
            if old_idx == u32::MAX {
                return u32::MAX;
            }
            if let Some(&mapped) = remap.get(&old_idx) {
                return mapped;
            }
            if let Some(m) = modes.get(old_idx as usize) {
                let new_idx = out_modes.len() as u32;
                out_modes.push(*m);
                remap.insert(old_idx, new_idx);
                new_idx
            } else {
                u32::MAX
            }
        };
        for &p in paths {
            let mut np = p;
            let s_old = unsafe { p.sourceInfo.Anonymous.modeInfoIdx };
            let t_old = unsafe { p.targetInfo.Anonymous.modeInfoIdx };
            np.sourceInfo.Anonymous.modeInfoIdx = map_idx(s_old);
            np.targetInfo.Anonymous.modeInfoIdx = map_idx(t_old);
            out_paths.push(np);
        }
        (out_paths, out_modes)
    }

    /// 使用 WDDM CCD `SetDisplayConfig`（纯内存生效，绝不传 `SDC_SAVE_TO_DATABASE`）将 MttVDD 强制拆为独立桌面源
    /// 并按 `placement` 精准摆放到 `(0, 0)` 主大屏指定边与对齐点。
    /// 若 Windows 11 已抢先将 MttVDD（甚至休眠笔记本屏）编入跨适配器复制组（共享主屏 `sourceInfo`），
    /// 自动先剥离复制组释放 MttVDD 原生独立适配器路径，再一次性提交真扩展拓扑。
    fn extend_and_position_vdd_ccd(
        target: TargetKey,
        allowed_keep_targets: Option<&HashSet<TargetKey>>,
        target_w: u32,
        target_h: u32,
        placement: crate::placement::RelativePlacement,
        allow_headless_primary: bool,
        last_err: &mut Option<String>,
    ) -> Option<TargetKey> {
        let Some((active_paths, active_modes)) = query_ccd(QDC_ONLY_ACTIVE_PATHS) else {
            *last_err = Some("query_ccd(ACTIVE) failed".into());
            return None;
        };
        let Some((all_paths, _)) = query_ccd(QDC_ALL_PATHS) else {
            *last_err = Some("query_ccd(ALL) failed".into());
            return None;
        };

        let raw_kept: Vec<_> = active_paths.iter().copied().filter(|p| {
            let key = target_key(p);
            key != target && allowed_keep_targets.is_none_or(|allowed| allowed.contains(&key))
        }).collect();
        if allowed_keep_targets.is_some_and(|allowed| raw_kept.len() != allowed.len()) {
            *last_err = Some("original display paths not available".into());
            return None;
        }
        let (mut kept_paths, mut kept_modes, used_sources, vx, vy) = if raw_kept.is_empty() {
            if !allow_headless_primary {
                return None;
            }
            // 合盖无外接物理屏模式：直接把 MttVDD 作为 (0, 0) 唯一虚拟主屏挂载
            (Vec::new(), Vec::new(), HashSet::new(), 0i32, 0i32)
        } else {
            let (kept_paths, mut kept_modes) = compact_paths_and_modes(&raw_kept, &active_modes);
            let used_sources: HashSet<SourceKey> = kept_paths.iter().map(source_key).collect();

            // 定位 (0, 0) 主屏；若无 (0, 0) 则把第一个物理源归一化为 (0, 0)
            let primary_src_idx = kept_modes
                .iter()
                .enumerate()
                .find(|(_, m)| {
                    m.infoType == DISPLAYCONFIG_MODE_INFO_TYPE_SOURCE && {
                        let pos = unsafe { m.Anonymous.sourceMode.position };
                        pos.x == 0 && pos.y == 0
                    }
                })
                .or_else(|| {
                    kept_modes
                        .iter()
                        .enumerate()
                        .find(|(_, m)| m.infoType == DISPLAYCONFIG_MODE_INFO_TYPE_SOURCE)
                })
                .map(|(i, _)| i)?;

            let shift = unsafe { kept_modes[primary_src_idx].Anonymous.sourceMode.position };
            if shift.x != 0 || shift.y != 0 {
                for m in &mut kept_modes {
                    if m.infoType == DISPLAYCONFIG_MODE_INFO_TYPE_SOURCE {
                        unsafe {
                            m.Anonymous.sourceMode.position.x -= shift.x;
                            m.Anonymous.sourceMode.position.y -= shift.y;
                        }
                    }
                }
            }

            let primary_rect = unsafe {
                let sm = kept_modes[primary_src_idx].Anonymous.sourceMode;
                crate::standby::ScreenRect::new(
                    sm.position.x,
                    sm.position.y,
                    sm.position.x + (sm.width as i32).max(640),
                    sm.position.y + (sm.height as i32).max(480),
                )
            };
            let mut other_rects = Vec::new();
            for (i, m) in kept_modes.iter().enumerate() {
                if i != primary_src_idx && m.infoType == DISPLAYCONFIG_MODE_INFO_TYPE_SOURCE {
                    let sm = unsafe { m.Anonymous.sourceMode };
                    let r = crate::standby::ScreenRect::new(
                        sm.position.x,
                        sm.position.y,
                        sm.position.x + (sm.width as i32).max(640),
                        sm.position.y + (sm.height as i32).max(480),
                    );
                    if r.is_valid() {
                        other_rects.push(r);
                    }
                }
            }

            let (vx, vy) = crate::placement::compute_placement_origin(
                primary_rect,
                &other_rects,
                target_w,
                target_h,
                placement,
            );
            (kept_paths, kept_modes, used_sources, vx, vy)
        };

        let pick_free_vdd = |paths: &[DISPLAYCONFIG_PATH_INFO]| -> Option<DISPLAYCONFIG_PATH_INFO> {
            paths.iter().copied().find(|p| {
                target_key(p) == target
                    && p.targetInfo.targetAvailable.as_bool()
                    && !used_sources.contains(&source_key(p))
            })
        };

        let mut vdd_path = match pick_free_vdd(&all_paths) {
            Some(p) => p,
            None => {
                if kept_paths.is_empty() {
                    *last_err = Some("no available MttVDD path for headless mount".into());
                    return None;
                }
                // Windows 11 跨适配器复制组会临时将 MttVDD 虚拟映射到主显卡的已占源上并隐藏独立适配器路径：
                // 先单次提交 kept_paths 拆掉复制组，等待 220ms 让独立 IddCx 适配器路径重新出现在 QDC_ALL_PATHS 中
                let break_rc = unsafe {
                    SetDisplayConfig(
                        Some(&kept_paths),
                        Some(&kept_modes),
                        SDC_APPLY | SDC_USE_SUPPLIED_DISPLAY_CONFIG | SDC_ALLOW_CHANGES,
                    )
                };
                if break_rc != 0 {
                    tracing::warn!(break_rc, "failed to break cross-adapter clone group before extending MttVDD");
                    *last_err = Some(format!("break_clone SetDisplayConfig rc={break_rc}"));
                    return None;
                }
                std::thread::sleep(Duration::from_millis(220));
                let (refreshed_paths, _) = query_ccd(QDC_ALL_PATHS)?;
                match pick_free_vdd(&refreshed_paths) {
                    Some(p) => p,
                    None => {
                        *last_err = Some("no free MttVDD path after breaking clone group".into());
                        return None;
                    }
                }
            }
        };

        let src_mode_idx = kept_modes.len() as u32;
        let mut src_info = DISPLAYCONFIG_MODE_INFO {
            infoType: DISPLAYCONFIG_MODE_INFO_TYPE_SOURCE,
            id: vdd_path.sourceInfo.id,
            adapterId: vdd_path.sourceInfo.adapterId,
            ..Default::default()
        };
        src_info.Anonymous.sourceMode = DISPLAYCONFIG_SOURCE_MODE {
            width: target_w,
            height: target_h,
            pixelFormat: DISPLAYCONFIG_PIXELFORMAT_32BPP,
            position: POINTL { x: vx, y: vy },
        };
        kept_modes.push(src_info);

        let actual_key = target_key(&vdd_path);
        vdd_path.sourceInfo.Anonymous.modeInfoIdx = src_mode_idx;
        vdd_path.targetInfo.Anonymous.modeInfoIdx = u32::MAX;
        vdd_path.targetInfo.refreshRate = DISPLAYCONFIG_RATIONAL {
            Numerator: 0,
            Denominator: 0,
        };
        vdd_path.targetInfo.scanLineOrdering = DISPLAYCONFIG_SCANLINE_ORDERING_UNSPECIFIED;
        vdd_path.targetInfo.rotation = DISPLAYCONFIG_ROTATION_IDENTITY;
        vdd_path.targetInfo.scaling = DISPLAYCONFIG_SCALING_IDENTITY;
        vdd_path.flags = PATH_ACTIVE;
        kept_paths.push(vdd_path);

        let rc = unsafe {
            SetDisplayConfig(
                Some(&kept_paths),
                Some(&kept_modes),
                SDC_APPLY | SDC_USE_SUPPLIED_DISPLAY_CONFIG | SDC_ALLOW_CHANGES,
            )
        };
        if rc != 0 {
            tracing::warn!(rc, target_w, target_h, vx, vy, "CCD SetDisplayConfig for MttVDD failed");
            *last_err = Some(format!("SetDisplayConfig({target_w}x{target_h}) rc={rc}"));
            return None;
        }
        Some(actual_key)
    }

    pub fn reposition_any_active(placement: crate::placement::RelativePlacement) -> bool {
        crate::host::desktop::on_input_desktop(move || {
            let Some((active_paths, active_modes)) = query_ccd(QDC_ONLY_ACTIVE_PATHS) else {
                return false;
            };
            let headless_tk = super::headless_target_key();
            // M2：跳过 (0,0) 主屏与 HEADLESS_VD 无头主屏，仅重排独立的 iPad / 扩展虚拟副屏（与 macOS `!d.primary` 一致）
            let Some(vdd_path) = active_paths.iter().find(|p| {
                if !is_mtt_vdd_target(p) || headless_tk == Some(target_key(p)) {
                    return false;
                }
                let src_idx = unsafe { p.sourceInfo.Anonymous.modeInfoIdx } as usize;
                let is_origin = active_modes
                    .get(src_idx)
                    .filter(|m| m.infoType == DISPLAYCONFIG_MODE_INFO_TYPE_SOURCE)
                    .is_some_and(|m| {
                        let pos = unsafe { m.Anonymous.sourceMode.position };
                        pos.x == 0 && pos.y == 0
                    });
                !is_origin
            }) else {
                return false;
            };
            let src_idx = unsafe { vdd_path.sourceInfo.Anonymous.modeInfoIdx } as usize;
            let (cur_w, cur_h) = active_modes
                .get(src_idx)
                .filter(|m| m.infoType == DISPLAYCONFIG_MODE_INFO_TYPE_SOURCE)
                .map(|m| unsafe { (m.Anonymous.sourceMode.width, m.Anonymous.sourceMode.height) })
                .unwrap_or((1920, 1344));
            let mut last_err = None;
            extend_and_position_vdd_ccd(
                target_key(vdd_path),
                None,
                cur_w,
                cur_h,
                placement,
                false,
                &mut last_err,
            )
            .is_some()
        })
    }

    pub(super) fn match_dxgi_vdd<'a>(
        dxgi: &'a [airhand_proto::session::DisplayInfo],
        target: TargetKey,
        baseline: Option<&HashSet<TargetKey>>,
        allow_headless_primary: bool,
    ) -> Option<(u8, &'a airhand_proto::session::DisplayInfo)> {
        let (paths, _) = query_ccd(QDC_ONLY_ACTIVE_PATHS)?;
        if !super::topology::independent(
            paths.iter().map(|p| (target_key(p), source_key(p))),
            target,
            baseline,
        ) {
            return None;
        }
        let p = paths.iter().find(|p| target_key(p) == target)?;
        let src = query_source_gdi_name(p.sourceInfo.adapterId, p.sourceInfo.id)?;
        let idx = super::find_windows_virtual_display_index(dxgi, &src, allow_headless_primary)?;
        Some((idx, &dxgi[idx as usize]))
    }

    type SwWaitState = (Mutex<Option<i32>>, Condvar);

    unsafe extern "system" fn sw_create_callback(
        _hsw: HSWDEVICE,
        create_result: HRESULT,
        pcontext: *const core::ffi::c_void,
        _instance_id: PCWSTR,
    ) {
        if pcontext.is_null() {
            return;
        }
        let arc = unsafe { Arc::from_raw(pcontext.cast::<SwWaitState>()) };
        let (lock, cvar) = &*arc;
        if let Ok(mut guard) = lock.lock() {
            *guard = Some(create_result.0);
            cvar.notify_all();
        }
    }

    fn query_target_refresh_hz(target: TargetKey) -> Option<u16> {
        let (paths, _) = query_ccd(QDC_ONLY_ACTIVE_PATHS)?;
        let p = paths.iter().find(|p| target_key(p) == target)?;
        super::refresh_hz_from_rational(
            p.targetInfo.refreshRate.Numerator,
            p.targetInfo.refreshRate.Denominator,
        )
    }

    pub struct VirtualScreen {
        hsw: HSWDEVICE,
        prev_vdd_path: Option<String>,
        pub target_key: Option<TargetKey>,
        pub width: u32,
        pub height: u32,
        pub refresh_hz: Option<u16>,
    }

    unsafe impl Send for VirtualScreen {}

    impl Drop for VirtualScreen {
        fn drop(&mut self) {
            if !self.hsw.is_invalid() {
                unsafe {
                    SwDeviceClose(self.hsw);
                }
            }
            if let Some(prev) = self.prev_vdd_path.take() {
                let _ = write_vdd_reg_path(&prev);
            }
            purge_vdd_graphics_cache();
        }
    }

    impl VirtualScreen {
        pub fn create(
            session_id: u64,
            req: &VirtualDisplayReq,
        ) -> Result<(Self, Option<u8>), String> {
            Self::create_with_mode(session_id, req, false)
        }

        pub fn create_with_mode(
            session_id: u64,
            req: &VirtualDisplayReq,
            allow_headless_primary: bool,
        ) -> Result<(Self, Option<u8>), String> {
            let req = req.clone();
            // 全部 CCD 查询、SetDisplayConfig 与 DXGI 探测均在当前活跃输入桌面（含锁屏 Winlogon）专用线程执行，
            // 解决合盖冷启动 / 锁屏态下 SetDisplayConfig 返回 ERROR_ACCESS_DENIED (5) 的问题。
            crate::host::desktop::on_input_desktop(move || {
                Self::create_on_input_desktop(session_id, &req, allow_headless_primary, None)
            })
        }

        fn create_on_input_desktop(
            session_id: u64,
            req: &VirtualDisplayReq,
            allow_headless_primary: bool,
            rebuild: Option<super::topology::Rebuild>,
        ) -> Result<(Self, Option<u8>), String> {
            ensure_driver_staged()?;
            let (target_w, target_h, _hz) = compute_target_mode(req, allow_headless_primary);
            let rt_dir = runtime_vdd_dir();
            write_vdd_settings_xml(&rt_dir, req, allow_headless_primary)?;

            let deadline = Instant::now() + Duration::from_secs(2);
            let (before_available, before_active_targets) = loop {
                if let (Some((paths, _)), Some((active, _))) =
                    (query_ccd(QDC_ALL_PATHS), query_ccd(QDC_ONLY_ACTIVE_PATHS))
                {
                    let available = paths.iter().filter(|p| p.targetInfo.targetAvailable.as_bool())
                        .map(target_key).collect();
                    let current = active.iter().map(target_key).collect();
                    if rebuild.as_ref().is_none_or(|r| r.detached(&current, &available)) {
                        break (available, rebuild.map_or(current, |r| r.keep));
                    }
                }
                if Instant::now() >= deadline {
                    return Err("unable to confirm display paths before mounting virtual display".into());
                }
                std::thread::sleep(Duration::from_millis(65));
            };
            if !allow_headless_primary && before_active_targets.is_empty() {
                return Err("no active desktop to extend".into());
            }
            tracing::info!(?before_active_targets, "captured pre-mount display targets");
            let rt_str = rt_dir.to_string_lossy().into_owned();
            let prev_vdd_path = read_vdd_reg_path().filter(|p| p != &rt_str);
            write_vdd_reg_path(&rt_str)?;

            // 双空终止多字符串（REG_MULTI_SZ 格式）："MttVDD\0Root\MttVDD\0\0"
            let hw_ids: Vec<u16> = "MttVDD\0Root\\MttVDD\0\0".encode_utf16().collect();
            let compat_ids: Vec<u16> = "MttVDD\0\0".encode_utf16().collect();
            let inst_id: Vec<u16> = format!("AirhandDisplay{session_id}\0")
                .encode_utf16()
                .collect();
            let desc: Vec<u16> = "Airhand Wireless Extended Display\0"
                .encode_utf16()
                .collect();

            let info = SW_DEVICE_CREATE_INFO {
                cbSize: std::mem::size_of::<SW_DEVICE_CREATE_INFO>() as u32,
                pszInstanceId: PCWSTR(inst_id.as_ptr()),
                pszzHardwareIds: PCWSTR(hw_ids.as_ptr()),
                pszzCompatibleIds: PCWSTR(compat_ids.as_ptr()),
                pContainerId: std::ptr::null(),
                CapabilityFlags: (SWDeviceCapabilitiesRemovable.0
                    | SWDeviceCapabilitiesSilentInstall.0
                    | SWDeviceCapabilitiesDriverRequired.0) as u32,
                pszDeviceDescription: PCWSTR(desc.as_ptr()),
                pszDeviceLocation: PCWSTR::null(),
                pSecurityDescriptor: std::ptr::null(),
            };

            let wait_state: Arc<SwWaitState> = Arc::new((Mutex::new(None), Condvar::new()));
            let cb_ctx = Arc::into_raw(wait_state.clone()).cast::<core::ffi::c_void>();

            let hsw = unsafe {
                match SwDeviceCreate(
                    w!("AirhandVdd"),
                    w!("HTREE\\ROOT\\0"),
                    &info,
                    None,
                    Some(sw_create_callback),
                    Some(cb_ctx),
                ) {
                    Ok(h) => h,
                    Err(e) => {
                        let _ = Arc::from_raw(cb_ctx.cast::<SwWaitState>());
                        if let Some(prev) = prev_vdd_path {
                            let _ = write_vdd_reg_path(&prev);
                        }
                        return Err(format!("SwDeviceCreate failed: {e}"));
                    }
                }
            };

            let (lock, cvar) = &*wait_state;
            let mut guard = lock.lock().unwrap();
            let deadline = Instant::now() + Duration::from_secs(6);
            while guard.is_none() {
                let now = Instant::now();
                if now >= deadline {
                    drop(guard);
                    unsafe { SwDeviceClose(hsw) };
                    if let Some(prev) = prev_vdd_path {
                        let _ = write_vdd_reg_path(&prev);
                    }
                    return Err("timed out waiting for Windows IddCx virtual display device".into());
                }
                let (g, _) = cvar.wait_timeout(guard, deadline - now).unwrap();
                guard = g;
            }
            let hr = guard.unwrap_or(-1);
            drop(guard);
            if hr < 0 {
                unsafe { SwDeviceClose(hsw) };
                if let Some(prev) = prev_vdd_path {
                    let _ = write_vdd_reg_path(&prev);
                }
                return Err(format!(
                    "Windows PnP failed to start virtual display (HRESULT 0x{hr:08x})"
                ));
            }

            let mut screen = Self {
                hsw,
                prev_vdd_path,
                target_key: None,
                width: target_w,
                height: target_h,
                refresh_hz: None,
            };

            // 轮询 QDC_ALL_PATHS 定位新出现的 MttVDD 目标，通过 CCD 拆掉任何默认复制组并精确挂到用户排布位置；
            // 若 Windows 异步热插拔策略短暂重设回复制模式，每 ~450ms 自动重试直到 DXGI 确认为独立非 (0,0) 扩展屏
            let placement = crate::placement::ipad_placement();
            let start = Instant::now();
            let mut settling = super::topology::Settling::default();
            let mut last_ccd_try: Option<Instant> = None;
            let mut last_ccd_err = None;
            let mut found = None;
            let mut applied = false;
            while start.elapsed() < Duration::from_millis(5500) {
                crate::host::desktop::follow();
                if screen.target_key.is_none()
                    && let Some((paths, _)) = query_ccd(QDC_ALL_PATHS)
                {
                    screen.target_key = paths.iter().find(|p| {
                        p.targetInfo.targetAvailable.as_bool()
                            && super::topology::newly_available(
                                target_key(p), &before_available, &before_active_targets,
                            )
                            && is_mtt_vdd_target(p)
                    }).map(target_key);
                }
                if let Some(key) = screen.target_key {
                    let sample = applied.then(|| {
                        let dxgi = crate::host::capture::displays();
                        match_dxgi_vdd(&dxgi, key, Some(&before_active_targets), allow_headless_primary)
                            .map(|(idx, d)| (idx, d.width, d.height))
                    }).flatten();
                    if settling.observe(start.elapsed(), sample) {
                        found = sample;
                        break;
                    }
                    if sample.is_none() && last_ccd_try.is_none_or(|t| t.elapsed() >= Duration::from_millis(450)) {
                        last_ccd_try = Some(Instant::now());
                        applied = extend_and_position_vdd_ccd(
                            key, Some(&before_active_targets), target_w, target_h,
                            placement, allow_headless_primary, &mut last_ccd_err,
                        ).is_some();
                        tracing::info!(?key, applied, ?last_ccd_err, "applying virtual display topology");
                        if applied {
                            crate::placement::bump_arrangement_generation();
                            crate::standby::refresh_after_topology_change();
                        }
                    }
                }
                std::thread::sleep(Duration::from_millis(65));
            }

            let Some((idx, actual_w, actual_h)) = found else {
                let diag = last_ccd_err
                    .map(|e| format!(" ({e})"))
                    .unwrap_or_default();
                return Err(format!(
                    "Windows virtual display did not appear as an independent extended monitor{diag}"
                ));
            };
            screen.width = actual_w;
            screen.height = actual_h;
            screen.refresh_hz = screen.target_key.and_then(query_target_refresh_hz);
            if !allow_headless_primary {
                crate::display_topo::trigger_align_virtual_display_dpi();
            }
            Ok((screen, Some(idx)))
        }

        pub fn current_display_index(&self) -> Option<u8> {
            let tk = self.target_key?;
            crate::host::desktop::on_input_desktop(move || {
                let dxgi = crate::host::capture::displays();
                match_dxgi_vdd(&dxgi, tk, None, false).map(|(idx, _)| idx)
            })
        }

        pub(super) fn configure(
            previous: &mut Option<Self>,
            session_id: u64,
            req: &VirtualDisplayReq,
        ) -> Result<(Self, Option<u8>), String> {
            let Some(existing) = previous.as_ref() else {
                return Self::create(session_id, req);
            };
            let key = existing.target_key.ok_or("missing virtual display key")?;
            let baseline = crate::host::desktop::on_input_desktop(move || {
                let start = Instant::now();
                loop {
                    if let Some((paths, _)) = query_ccd(QDC_ONLY_ACTIVE_PATHS)
                        && let Some(snapshot) = super::topology::Rebuild::capture(key, paths.iter().map(target_key))
                    {
                        return Some(snapshot);
                    }
                    if start.elapsed() >= Duration::from_millis(500) {
                        return None;
                    }
                    std::thread::sleep(Duration::from_millis(65));
                }
            }).ok_or("cannot snapshot active displays; retaining existing virtual display")?;
            let mut screen = previous.take().expect("existing screen held during snapshot");
            let req = req.clone();
            crate::host::desktop::on_input_desktop(move || {
                if let Some(idx) = screen.reuse_or_apply_mode(&req, key, &baseline.keep) {
                    return Ok((screen, Some(idx)));
                }
                drop(screen);
                Self::create_on_input_desktop(session_id, &req, false, Some(baseline))
            })
        }

        fn reuse_or_apply_mode(&mut self, req: &VirtualDisplayReq, vdd_key: TargetKey, baseline: &HashSet<TargetKey>) -> Option<u8> {
            let (target_w, target_h, _hz) = compute_target_mode(req, false);
            let res = (|| {
                let placement = crate::placement::ipad_placement();
                let mut last_err = None;
                extend_and_position_vdd_ccd(
                    vdd_key, Some(baseline), target_w, target_h, placement, false, &mut last_err,
                )?;
                crate::placement::bump_arrangement_generation();
                crate::standby::refresh_after_topology_change();
                let start = Instant::now();
                let mut settling = super::topology::Settling::default();
                while start.elapsed() < Duration::from_millis(1500) {
                    let dxgi = crate::host::capture::displays();
                    let sample = match_dxgi_vdd(&dxgi, vdd_key, Some(baseline), false)
                        .filter(|(_, d)| d.width == target_w && d.height == target_h)
                        .map(|(idx, d)| (idx, d.width, d.height));
                    if settling.observe(start.elapsed(), sample) {
                        return sample;
                    }
                    std::thread::sleep(Duration::from_millis(65));
                }
                tracing::warn!(?vdd_key, "virtual display mode did not stabilize");
                None
            })()?;
            let (idx, w, h) = res;
            self.width = w;
            self.height = h;
            self.refresh_hz = query_target_refresh_hz(vdd_key);
            crate::display_topo::trigger_align_virtual_display_dpi();
            Some(idx)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn headless_request_uses_platform_dpi_units() {
        let hi = headless_request_for(1600);
        let std_res = headless_request_for(1080);
        #[cfg(target_os = "macos")]
        {
            assert!(hi.hi_dpi);
            assert_eq!((hi.width, hi.height), (1920, 1080));
            assert_eq!((std_res.width, std_res.height), (1440, 900));
        }
        #[cfg(not(target_os = "macos"))]
        {
            assert!(!hi.hi_dpi);
            assert_eq!((hi.width, hi.height), (2560, 1440));
            assert_eq!((std_res.width, std_res.height), (1920, 1080));
        }
        assert_eq!(hi.keep_warm, Some(false));
    }

    #[test]
    fn initial_probe_reports_platform_support_cleanly() {
        let vd = SessionVirtualDisplay::new(1);
        let rep = vd.initial_reply();
        #[cfg(target_os = "macos")]
        assert_eq!(rep.state, VirtualDisplayState::Off);
        #[cfg(not(any(target_os = "macos", windows)))]
        assert_eq!(rep.state, VirtualDisplayState::Unsupported);
        #[cfg(windows)]
        assert!(matches!(
            rep.state,
            VirtualDisplayState::Off | VirtualDisplayState::Unsupported
        ));
    }

    #[test]
    fn finds_macos_virtual_display_index_after_left_placement_reorder() {
        let displays = vec![
            airhand_proto::session::DisplayInfo {
                index: 0,
                name: "Main".into(),
                x: 0,
                y: 0,
                width: 2880,
                height: 1800,
                primary: true,
            },
            airhand_proto::session::DisplayInfo {
                index: 1,
                name: "Display 42".into(),
                x: -1194,
                y: 0,
                width: 2388,
                height: 1668,
                primary: false,
            },
            airhand_proto::session::DisplayInfo {
                index: 2,
                name: "Display 99".into(),
                x: 1440,
                y: 0,
                width: 3840,
                height: 2160,
                primary: false,
            },
        ];
        assert_eq!(find_macos_virtual_display_index(&displays, 42, true), Some(1));
        assert_eq!(find_macos_virtual_display_index(&displays, 99, true), Some(2));
        assert_eq!(find_macos_virtual_display_index(&displays, 77, true), None);
        // Single-display headless case where the virtual display itself is primary ("Main").
        assert_eq!(
            find_macos_virtual_display_index(&displays[..1], 42, true),
            Some(0)
        );
        assert_eq!(
            find_macos_virtual_display_index(&displays[..1], 42, false),
            None
        );
    }

    #[test]
    fn windows_vdd_xml_preregisters_clamped_portrait_and_fullscreen_modes() {
        // 13" iPad @ 200% DPI: landscape 1366x1024 -> 2732x2048; portrait 1024x1366 -> clamped 1798x2400.
        let modes_13 = build_windows_vdd_modes(1366, 1024, 60, false, 200);
        let land_13 = compute_windows_target_mode_for(1366, 1024, 60, 200);
        let port_13 = compute_windows_target_mode_for(1024, 1366, 60, 200);
        assert_eq!(land_13, (2732, 2048, 60));
        assert_eq!(port_13, (1798, 2400, 60));
        assert!(modes_13.contains(&land_13));
        assert!(
            modes_13.contains(&port_13),
            "clamped portrait mode {port_13:?} must be pre-registered to avoid MttVDD teardown on rotation"
        );

        // 11" iPad starting in Safari non-fullscreen (1194x712) @ 200% DPI:
        // entering fullscreen (1194x834) and rotating to portrait (834x1194) must both be pre-registered.
        let modes_safari = build_windows_vdd_modes(1194, 712, 60, false, 200);
        let fs_land = compute_windows_target_mode_for(1194, 834, 60, 200);
        let fs_port = compute_windows_target_mode_for(834, 1194, 60, 200);
        assert!(modes_safari.contains(&compute_windows_target_mode_for(1194, 712, 60, 200)));
        assert!(modes_safari.contains(&compute_windows_target_mode_for(712, 1194, 60, 200)));
        assert!(modes_safari.contains(&fs_land));
        assert!(modes_safari.contains(&fs_port));
    }

    #[test]
    fn finds_windows_virtual_display_index_on_three_monitor_left_placement() {
        // DXGI sorts by (!primary, left, top): left-placed virtual DISPLAY3 lands at index 1,
        // shifting right-placed physical DISPLAY2 to index 2.
        let displays = vec![
            airhand_proto::session::DisplayInfo {
                index: 0,
                name: "DISPLAY1".into(),
                x: 0,
                y: 0,
                width: 3840,
                height: 2160,
                primary: true,
            },
            airhand_proto::session::DisplayInfo {
                index: 1,
                name: "DISPLAY3".into(),
                x: -2388,
                y: 0,
                width: 2388,
                height: 1668,
                primary: false,
            },
            airhand_proto::session::DisplayInfo {
                index: 2,
                name: "DISPLAY2".into(),
                x: 3840,
                y: 0,
                width: 2560,
                height: 1440,
                primary: false,
            },
        ];
        assert_eq!(find_windows_virtual_display_index(&displays, "DISPLAY3", false), Some(1));
        assert_eq!(find_windows_virtual_display_index(&displays, "display3", false), Some(1));
        // Primary monitor is rejected when allow_headless_primary is false.
        assert_eq!(find_windows_virtual_display_index(&displays, "DISPLAY1", false), None);
        assert_eq!(find_windows_virtual_display_index(&displays, "DISPLAY1", true), Some(0));
    }

    #[test]
    fn topology_reconciliation_updates_shifted_index_and_fails_when_vanished() {
        let dims = (2388, 1668, false);

        // Unchanged active index emits no redundant receipt.
        assert!(reconcile_reported_topology(true, Some(1), Some(1), dims, Some(60)).is_none());

        // Monitor hotplug shifts virtual display from index 1 to index 2 -> emits updated Active(2) with refresh_hz.
        let (act, idx, rep) =
            reconcile_reported_topology(true, Some(1), Some(2), dims, Some(60)).unwrap();
        assert!(act);
        assert_eq!(idx, Some(2));
        assert_eq!(rep.state, VirtualDisplayState::Active);
        assert_eq!(rep.display_index, Some(2));
        assert_eq!((rep.width, rep.height, rep.hi_dpi), dims);
        assert_eq!(rep.refresh_hz, Some(60));

        // Virtual display vanishes or falls back to mirror/clone -> clears display_index & refresh_hz and emits Failed.
        let (act, idx, rep) =
            reconcile_reported_topology(true, Some(2), None, dims, Some(60)).unwrap();
        assert!(!act);
        assert_eq!(idx, None);
        assert_eq!(rep.state, VirtualDisplayState::Failed);
        assert_eq!(rep.display_index, None);
        assert_eq!(rep.refresh_hz, None);
        assert!(rep.detail.is_some());

        // Subsequent unrelated display ticks while still vanished do not spam duplicate Failed receipts.
        assert!(reconcile_reported_topology(false, None, None, dims, Some(60)).is_none());

        // Returning to extended desktop topology re-emits Active with the new index and refresh_hz.
        let (act, idx, rep) =
            reconcile_reported_topology(false, None, Some(1), dims, Some(120)).unwrap();
        assert!(act);
        assert_eq!(idx, Some(1));
        assert_eq!(rep.state, VirtualDisplayState::Active);
        assert_eq!(rep.display_index, Some(1));
        assert_eq!(rep.refresh_hz, Some(120));
    }

    #[test]
    fn windows_rational_refresh_hz_converts_and_rejects_invalid_values() {
        assert_eq!(refresh_hz_from_rational(60_000, 1_000), Some(60));
        assert_eq!(refresh_hz_from_rational(59_940, 1_000), Some(60));
        assert_eq!(refresh_hz_from_rational(120_000, 1_000), Some(120));
        assert_eq!(refresh_hz_from_rational(0, 1_000), None);
        assert_eq!(refresh_hz_from_rational(60_000, 0), None);
        assert_eq!(refresh_hz_from_rational(0, 0), None);

        // Unconfirmed Windows CCD refresh rate (None) must propagate as refresh_hz: None
        // instead of echoing back an unverified requested 120Hz.
        let unconfirmed = refresh_hz_from_rational(0, 0);
        let (act, idx, rep) =
            reconcile_reported_topology(false, None, Some(1), (2560, 1600, false), unconfirmed)
                .unwrap();
        assert!(act);
        assert_eq!(idx, Some(1));
        assert_eq!(rep.state, VirtualDisplayState::Active);
        assert_eq!(rep.refresh_hz, None);
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn macos_refresh_hz_clamps_and_falls_back_to_60hz() {
        assert_eq!(macos::normalize_refresh_hz(0), 60);
        assert_eq!(macos::normalize_refresh_hz(24), 30);
        assert_eq!(macos::normalize_refresh_hz(30), 30);
        assert_eq!(macos::normalize_refresh_hz(60), 60);
        assert_eq!(macos::normalize_refresh_hz(120), 120);
        assert_eq!(macos::normalize_refresh_hz(144), 120);

        // 120 Hz succeeds directly without invoking 60 Hz fallback
        let mut tried = Vec::new();
        let res = macos::apply_with_60hz_fallback(120, |hz| -> Result<u16, &'static str> {
            tried.push(hz);
            Ok(hz)
        });
        assert_eq!(res, Ok((120, 120)));
        assert_eq!(tried, vec![120]);

        // 120 Hz rejected -> automatically falls back to 60 Hz and reports Some(60) in reply
        let mut tried = Vec::new();
        let (_, effective_hz) = macos::apply_with_60hz_fallback(120, |hz| -> Result<u16, &'static str> {
            tried.push(hz);
            if hz > 60 {
                Err("high refresh unsupported")
            } else {
                Ok(hz)
            }
        })
        .unwrap();
        assert_eq!(effective_hz, 60);
        assert_eq!(tried, vec![120, 60]);
        let reply = VirtualDisplayReply {
            state: VirtualDisplayState::Active,
            display_index: Some(1),
            width: 1194,
            height: 834,
            hi_dpi: true,
            detail: None,
            refresh_hz: Some(effective_hz),
        };
        assert_eq!(reply.refresh_hz, Some(60));

        // 60 Hz or 30 Hz failure does not trigger an extra redundant retry
        let mut tried = Vec::new();
        let res = macos::apply_with_60hz_fallback(60, |hz| -> Result<u16, &'static str> {
            tried.push(hz);
            Err("failed")
        });
        assert_eq!(res, Err("failed"));
        assert_eq!(tried, vec![60]);
    }
}
