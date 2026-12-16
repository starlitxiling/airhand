//! 多屏零黑屏待命引擎（物理副屏息屏待命 + 虚拟副屏热待命鼠标护栏）：
//!
//! * **物理副屏息屏待命（`secondary_standby`）**：
//!   保持系统扩展屏拓扑挂载不插拔显卡通道，闲时（未开启副屏全屏借用且未处于跨屏键鼠直控时）自动为非主屏的
//!   物理副屏铺上无边框纯黑幕布、调暗笔记本内置屏背光，并启用主屏边缘鼠标护栏防止光标误滑进黑着的副屏；
//!   开启副屏借用瞬间撤下黑幕、恢复背光并放开鼠标护栏（全程 0 拓扑切换、0 黑屏闪烁）；
//! * **虚拟副屏热待命鼠标护栏（`ipad_warm_standby`）**：
//!   当虚拟扩展副屏处于热待命且当前无活动虚拟屏会话时，自动拦住误滑向虚拟副屏的光标；iPad 扫码连接瞬间放开，
//!   断开瞬间重新上锁，主屏全程零闪烁且光标永不丢失。
//!
//! # 安全铁律
//! * **绝不遮挡或调暗 `(0, 0)` 主显示器**：无论多屏如何热插拔（包括拔掉外接大屏退回单屏笔记本内置屏），
//!   一旦检测到目标屏成为主屏或系统仅剩单块物理屏，500ms 内立即自动撤下黑幕并恢复保存的背光亮度。

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Condvar, LazyLock, Mutex, OnceLock};
use std::time::Duration;

use serde::Serialize;
use tauri::AppHandle;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ScreenRect {
    pub left: i32,
    pub top: i32,
    pub right: i32,
    pub bottom: i32,
}

impl ScreenRect {
    pub const fn new(left: i32, top: i32, right: i32, bottom: i32) -> Self {
        Self {
            left,
            top,
            right,
            bottom,
        }
    }

    pub const fn is_valid(self) -> bool {
        self.right > self.left && self.bottom > self.top
    }

    pub const fn contains(self, x: i32, y: i32) -> bool {
        x >= self.left && x < self.right && y >= self.top && y < self.bottom
    }

    pub fn clamp_into(self, x: i32, y: i32, inset: i32) -> (i32, i32) {
        let w = self.right.saturating_sub(self.left);
        let h = self.bottom.saturating_sub(self.top);
        let ix = inset.max(0).min((w.saturating_sub(1)) / 2);
        let iy = inset.max(0).min((h.saturating_sub(1)) / 2);
        let min_x = self.left.saturating_add(ix);
        let max_x = self.right.saturating_sub(1).saturating_sub(ix).max(min_x);
        let min_y = self.top.saturating_add(iy);
        let max_y = self.bottom.saturating_sub(1).saturating_sub(iy).max(min_y);
        (x.clamp(min_x, max_x), y.clamp(min_y, max_y))
    }

    pub fn dist_sq_to_point(self, x: i32, y: i32) -> i64 {
        let dx = if x < self.left {
            i64::from(self.left) - i64::from(x)
        } else if x >= self.right {
            i64::from(x) - i64::from(self.right.saturating_sub(1))
        } else {
            0
        };
        let dy = if y < self.top {
            i64::from(self.top) - i64::from(y)
        } else if y >= self.bottom {
            i64::from(y) - i64::from(self.bottom.saturating_sub(1))
        } else {
            0
        };
        dx.saturating_mul(dx).saturating_add(dy.saturating_mul(dy))
    }
}

/// 若光标 `(x, y)` 落入了某个受保护待命屏 `guarded`（且不在任何 `allowed` 活动屏内），
/// 将其拉回距离最近的 `allowed` 屏幕边缘内侧 `2px`；否则返回 `None`（零干扰）。
pub fn clamp_point_out_of_guarded(
    x: i32,
    y: i32,
    allowed: &[ScreenRect],
    guarded: &[ScreenRect],
) -> Option<(i32, i32)> {
    if allowed.is_empty() || guarded.is_empty() {
        return None;
    }
    if allowed.iter().any(|r| r.is_valid() && r.contains(x, y)) {
        return None;
    }
    if !guarded.iter().any(|r| r.is_valid() && r.contains(x, y)) {
        return None;
    }
    let nearest = allowed
        .iter()
        .copied()
        .filter(|r| r.is_valid())
        .min_by_key(|r| r.dist_sq_to_point(x, y))?;
    Some(nearest.clamp_into(x, y, 2))
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct StandbyStatus {
    pub secondary_standby: bool,
    pub borrow_active: bool,
    pub secondary_curtained: bool,
    pub ipad_warm_standby: bool,
    pub ipad_warm_mounted: bool,
    pub guardrail_active: bool,
}

static SECONDARY_STANDBY: AtomicBool = AtomicBool::new(false);
static BORROW_ACTIVE: AtomicBool = AtomicBool::new(false);
static SECONDARY_CURTAINED: AtomicBool = AtomicBool::new(false);
static CACHED_IPAD_WARM: AtomicBool = AtomicBool::new(false);
static CACHED_IPAD_WARM_MOUNTED: AtomicBool = AtomicBool::new(false);
static CACHED_IPAD_WARM_IDLE: AtomicBool = AtomicBool::new(false);
static SERVICE_MODE_TRAY: AtomicBool = AtomicBool::new(false);
static IS_AGENT_PROCESS: AtomicBool = AtomicBool::new(false);
static SHUTTING_DOWN: AtomicBool = AtomicBool::new(false);
static GUARD_NOTIFY: LazyLock<(Mutex<u64>, Condvar)> =
    LazyLock::new(|| (Mutex::new(0), Condvar::new()));
static GUARD_STARTED: OnceLock<()> = OnceLock::new();

#[cfg(target_os = "macos")]
static APP_HANDLE: OnceLock<AppHandle> = OnceLock::new();

pub fn is_secondary_standby_enabled() -> bool {
    SECONDARY_STANDBY.load(Ordering::Acquire)
}

#[cfg(windows)]
pub fn is_borrow_active() -> bool {
    BORROW_ACTIVE.load(Ordering::Acquire)
}

#[cfg(windows)]
pub fn is_service_mode_tray() -> bool {
    SERVICE_MODE_TRAY.load(Ordering::Acquire)
}

pub fn set_cached_ipad_warm_standby(enabled: bool) {
    CACHED_IPAD_WARM.store(enabled, Ordering::Release);
}

#[cfg_attr(not(windows), allow(dead_code))]
pub fn sync_tray_warm_status(mounted: bool, idle: bool) {
    let prev_idle = CACHED_IPAD_WARM_IDLE.swap(idle, Ordering::AcqRel);
    CACHED_IPAD_WARM_MOUNTED.store(mounted, Ordering::Release);
    if prev_idle != idle {
        notify_guardrail_changed();
    }
}

pub fn status(service_mode: bool) -> StandbyStatus {
    let secondary_standby = SECONDARY_STANDBY.load(Ordering::Acquire);
    let borrow_active = BORROW_ACTIVE.load(Ordering::Acquire);
    let secondary_curtained = SECONDARY_CURTAINED.load(Ordering::Acquire);
    let ipad_warm_standby = if service_mode {
        CACHED_IPAD_WARM.load(Ordering::Acquire)
    } else {
        crate::host::vdisplay::is_warm_standby_enabled()
    };
    let ipad_warm_mounted = if service_mode {
        CACHED_IPAD_WARM_MOUNTED.load(Ordering::Acquire)
    } else {
        crate::host::vdisplay::is_warm_standby_mounted()
    };
    let ipad_warm_idle = if service_mode {
        CACHED_IPAD_WARM_IDLE.load(Ordering::Acquire)
    } else {
        crate::host::vdisplay::is_warm_standby_idle()
    };
    let guardrail_active =
        (secondary_standby && !borrow_active && secondary_curtained) || ipad_warm_idle;
    StandbyStatus {
        secondary_standby,
        borrow_active,
        secondary_curtained,
        ipad_warm_standby,
        ipad_warm_mounted,
        guardrail_active,
    }
}

pub fn init_from_config(app: &AppHandle, service_mode: bool) {
    #[cfg(target_os = "macos")]
    {
        let _ = APP_HANDLE.set(app.clone());
    }
    #[cfg(not(target_os = "macos"))]
    let _ = app;

    ensure_guardrail_thread();

    let cfg = crate::config::settings();
    SERVICE_MODE_TRAY.store(service_mode, Ordering::Release);
    CACHED_IPAD_WARM.store(cfg.ipad_warm_standby, Ordering::Release);

    if cfg.secondary_standby {
        // S2：同步置位 SECONDARY_STANDBY，避免紧随其后的 display_topo::init_from_config 误判为未开启待命而并发还原 DPI
        SECONDARY_STANDBY.store(true, Ordering::Release);
        std::thread::spawn(|| {
            set_secondary_standby(true);
        });
    }
    if !service_mode && cfg.ipad_warm_standby {
        crate::host::vdisplay::init_from_config();
    }
}

/// Windows 系统服务 `--agent` 进程启动时调用：按配置初始化排布缓存、同步物理待命标记（防双护栏互弹），
/// 预挂载热待命虚拟显示器并启动虚拟屏鼠标护栏。
#[cfg(windows)]
pub fn init_agent_warm_standby() {
    IS_AGENT_PROCESS.store(true, Ordering::Release);
    crate::placement::init_from_config();
    let cfg = crate::config::settings();
    SECONDARY_STANDBY.store(cfg.secondary_standby, Ordering::Release);
    ensure_guardrail_thread();
    if cfg.ipad_warm_standby {
        crate::host::vdisplay::init_from_config();
    }
}

/// Windows 系统服务 `--agent` 接收来自托盘的物理副屏待命/借屏状态同步（仅用于排除受保护物理屏，不在此进程画黑幕）
#[cfg(windows)]
pub fn sync_agent_secondary_state(secondary_standby: Option<bool>, borrow_active: Option<bool>) {
    if let Some(s) = secondary_standby {
        SECONDARY_STANDBY.store(s, Ordering::Release);
    }
    if let Some(b) = borrow_active {
        BORROW_ACTIVE.store(b, Ordering::Release);
    }
    notify_guardrail_changed();
}

/// 拓扑或屏幕排布坐标变更后立即刷新黑幕位置与鼠标边缘护栏（macOS 追加 120ms 延迟以等 NSScreen 更新完成）
pub fn refresh_after_topology_change() {
    if !IS_AGENT_PROCESS.load(Ordering::Acquire) && SECONDARY_STANDBY.load(Ordering::Acquire) {
        apply_physical_standby_state();
        #[cfg(target_os = "macos")]
        std::thread::spawn(|| {
            std::thread::sleep(Duration::from_millis(120));
            if !SHUTTING_DOWN.load(Ordering::Acquire) && SECONDARY_STANDBY.load(Ordering::Acquire) {
                apply_physical_standby_state();
                notify_guardrail_changed();
            }
        });
    }
    notify_guardrail_changed();
}

pub fn notify_guardrail_changed() {
    ensure_guardrail_thread();
    let (lock, cvar) = &*GUARD_NOTIFY;
    let mut seq = lock.lock().unwrap();
    *seq = seq.wrapping_add(1);
    cvar.notify_all();
}

#[cfg(any(windows, test))]
fn is_windows_virtual_adapter(adapter: &str) -> bool {
    let adapter_low = adapter.to_ascii_lowercase();
    let is_third_party_vdd = adapter_low.contains("gameviewer")
        || adapter_low.contains("parsec")
        || adapter_low.contains("sunshine");
    !is_third_party_vdd
        && (adapter_low.contains("virtual display")
            || adapter_low.contains("mttvdd")
            || adapter_low.contains("iddsample"))
}

#[cfg(any(windows, test))]
fn filter_allowed_display_rects(
    monitors: &[(ScreenRect, bool, bool)],
    guard_phys: bool,
    guard_warm: bool,
) -> Vec<ScreenRect> {
    let mut allowed = Vec::with_capacity(monitors.len());
    for &(rect, is_primary, is_virtual) in monitors {
        if (is_virtual && guard_warm) || (!is_virtual && !is_primary && guard_phys) {
            continue;
        }
        if rect.is_valid() {
            allowed.push(rect);
        }
    }
    allowed
}

/// Return the active (non-standby, non-guarded) local display rectangles shared with Airhand Flow 2.0 (Carbon C3).
pub fn active_allowed_display_rects() -> Vec<ScreenRect> {
    let guard_phys = SECONDARY_STANDBY.load(Ordering::Acquire)
        && !BORROW_ACTIVE.load(Ordering::Acquire);
    let guard_warm = crate::host::vdisplay::is_warm_standby_idle();
    #[cfg(target_os = "macos")]
    {
        const AIRHAND_VIRTUAL_VENDOR: u32 = 0x4148;
        #[link(name = "CoreGraphics", kind = "framework")]
        unsafe extern "C" {
            fn CGDisplayVendorNumber(display: u32) -> u32;
        }
        let list = crate::host::macos::displays();
        let mut allowed = Vec::with_capacity(list.len());
        for d in &list {
            let rect = ScreenRect::new(
                d.x.round() as i32,
                d.y.round() as i32,
                (d.x + d.points_w).round() as i32,
                (d.y + d.points_h).round() as i32,
            );
            let is_virt = unsafe { CGDisplayVendorNumber(d.id) == AIRHAND_VIRTUAL_VENDOR };
            if (is_virt && guard_warm) || (!is_virt && !d.primary && guard_phys) {
                continue;
            }
            if rect.is_valid() {
                allowed.push(rect);
            }
        }
        allowed
    }
    #[cfg(windows)]
    {
        // Windows DXGI `DisplayInfo.name` is always `"DISPLAY1"`/`"DISPLAY2"`, never the driver name;
        // inspect GDI `DISPLAY_DEVICEW.DeviceString` via `win_impl::enum_monitors()` so warm-standby
        // MttVDD monitors are reliably excluded from Flow 2.0 edge rects.
        let effective_guard_warm = if SERVICE_MODE_TRAY.load(Ordering::Acquire) {
            CACHED_IPAD_WARM_IDLE.load(Ordering::Acquire)
        } else {
            guard_warm
        };
        crate::host::dpi_aware(|| {
            let mons: Vec<(ScreenRect, bool, bool)> = win_impl::enum_monitors()
                .into_iter()
                .map(|m| (m.rect, m.is_primary, m.is_virtual))
                .collect();
            filter_allowed_display_rects(&mons, guard_phys, effective_guard_warm)
        })
    }
    #[cfg(not(any(target_os = "macos", windows)))]
    {
        let _ = (guard_phys, guard_warm);
        crate::host::capture::displays()
            .into_iter()
            .map(|d| {
                ScreenRect::new(
                    d.x,
                    d.y,
                    d.x.saturating_add(d.width as i32),
                    d.y.saturating_add(d.height as i32),
                )
            })
            .filter(|r| r.is_valid())
            .collect()
    }
}

pub fn set_secondary_standby(enabled: bool) -> bool {
    if SHUTTING_DOWN.load(Ordering::Acquire) {
        return false;
    }
    ensure_guardrail_thread();
    SECONDARY_STANDBY.store(enabled, Ordering::Release);
    if enabled && !BORROW_ACTIVE.load(Ordering::Acquire) {
        let _ = crate::display_topo::wake_secondary_for_standby();
        // S2：息屏待命态下同样保持物理副屏与主屏 DPI 一致，防止闲时在主大屏使用跨屏截图工具截不全
        #[cfg(windows)]
        if crate::config::is_match_primary_dpi_enabled() {
            let _ = crate::display_topo::align_physical_secondary_dpi();
        }
    }
    apply_physical_standby_state();
    if !enabled && !BORROW_ACTIVE.load(Ordering::Acquire) {
        crate::display_topo::restore_if_saved_sync();
    }
    notify_guardrail_changed();
    SECONDARY_STANDBY.load(Ordering::Acquire)
}

pub fn set_borrow_active(active: bool) {
    let prev = BORROW_ACTIVE.swap(active, Ordering::AcqRel);
    if prev != active || SECONDARY_STANDBY.load(Ordering::Acquire) {
        apply_physical_standby_state();
        notify_guardrail_changed();
    }
}

pub fn shutdown_restore() {
    SHUTTING_DOWN.store(true, Ordering::Release);
    SECONDARY_STANDBY.store(false, Ordering::Release);
    BORROW_ACTIVE.store(false, Ordering::Release);
    SECONDARY_CURTAINED.store(false, Ordering::Release);
    #[cfg(target_os = "macos")]
    mac_impl::shutdown();
    #[cfg(windows)]
    win_impl::shutdown();
    notify_guardrail_changed();
}

fn want_physical_curtain() -> bool {
    !SHUTTING_DOWN.load(Ordering::Acquire)
        && SECONDARY_STANDBY.load(Ordering::Acquire)
        && !BORROW_ACTIVE.load(Ordering::Acquire)
}

fn apply_physical_standby_state() {
    if IS_AGENT_PROCESS.load(Ordering::Acquire) {
        // Windows 系统服务 `--agent` 绝不在 SYSTEM 会话中绘制物理黑幕或运行 WMI 调光脚本（由托盘独占物理副屏 UI）
        return;
    }
    let want = want_physical_curtain();
    #[cfg(target_os = "macos")]
    mac_impl::apply(want);
    #[cfg(windows)]
    win_impl::apply(want);
    #[cfg(not(any(target_os = "macos", windows)))]
    {
        let _ = want;
        SECONDARY_CURTAINED.store(false, Ordering::Release);
    }
}

fn should_guard_any() -> bool {
    if SHUTTING_DOWN.load(Ordering::Acquire) {
        return false;
    }
    if IS_AGENT_PROCESS.load(Ordering::Acquire) {
        crate::host::vdisplay::is_warm_standby_idle()
    } else {
        want_physical_curtain() || crate::host::vdisplay::is_warm_standby_idle()
    }
}

fn ensure_guardrail_thread() {
    GUARD_STARTED.get_or_init(|| {
        let _ = std::thread::Builder::new()
            .name("airhand-standby-guardrail".into())
            .spawn(guardrail_loop);
    });
}

fn guardrail_loop() {
    let mut tick: u32 = 0;
    loop {
        if SHUTTING_DOWN.load(Ordering::Acquire) {
            return;
        }
        if !should_guard_any() {
            let (lock, cvar) = &*GUARD_NOTIFY;
            let mut seq = lock.lock().unwrap();
            let observed = *seq;
            while !SHUTTING_DOWN.load(Ordering::Acquire) && !should_guard_any() && *seq == observed {
                seq = cvar.wait(seq).unwrap();
            }
            tick = 0;
            continue;
        }

        let is_agent = IS_AGENT_PROCESS.load(Ordering::Acquire);
        let guard_phys = !is_agent && want_physical_curtain();
        let guard_warm = crate::host::vdisplay::is_warm_standby_idle();

        #[cfg(target_os = "macos")]
        mac_impl::guard_step(guard_phys, guard_warm, tick.is_multiple_of(25));

        #[cfg(windows)]
        win_impl::guard_step(guard_phys, guard_warm);

        #[cfg(not(any(target_os = "macos", windows)))]
        let _ = (guard_phys, guard_warm, tick);

        tick = tick.wrapping_add(1);
        std::thread::sleep(Duration::from_millis(20));
    }
}

// ───────────────────────────── macOS 实现 ─────────────────────────────

#[cfg(target_os = "macos")]
mod mac_impl {
    use std::cell::RefCell;
    use std::ffi::c_void;
    use std::sync::{Mutex, OnceLock};

    use objc2::rc::Retained;
    use objc2::runtime::AnyObject;
    use objc2::{MainThreadMarker, MainThreadOnly, define_class, msg_send};
    use objc2_app_kit::{
        NSBackingStoreType, NSColor, NSScreen, NSScreenSaverWindowLevel, NSWindow,
        NSWindowAnimationBehavior, NSWindowCollectionBehavior, NSWindowStyleMask,
    };
    use objc2_core_foundation::CGPoint;
    use objc2_core_graphics::{CGDisplayIsMain, CGEvent};
    use objc2_foundation::{NSRect, NSString};

    use super::{APP_HANDLE, SECONDARY_CURTAINED, ScreenRect, clamp_point_out_of_guarded};

    const AIRHAND_VIRTUAL_VENDOR: u32 = 0x4148;

    #[link(name = "CoreGraphics", kind = "framework")]
    unsafe extern "C" {
        fn CGDisplayIsBuiltin(display: u32) -> i32;
        fn CGDisplayVendorNumber(display: u32) -> u32;
        fn CGWarpMouseCursorPosition(point: CGPoint) -> i32;
        fn CGAssociateMouseAndMouseCursorPosition(connected: bool) -> i32;
    }

    struct DisplayServicesApi {
        get_brightness: unsafe extern "C" fn(u32, *mut f32) -> i32,
        set_brightness: unsafe extern "C" fn(u32, f32) -> i32,
    }

    unsafe impl Send for DisplayServicesApi {}
    unsafe impl Sync for DisplayServicesApi {}

    static DISPLAY_SERVICES: OnceLock<Option<DisplayServicesApi>> = OnceLock::new();
    static SAVED_BRIGHTNESS: Mutex<Vec<(u32, f32)>> = Mutex::new(Vec::new());

    fn display_services() -> Option<&'static DisplayServicesApi> {
        DISPLAY_SERVICES
            .get_or_init(|| unsafe {
                let path =
                    c"/System/Library/PrivateFrameworks/DisplayServices.framework/DisplayServices";
                let handle = libc::dlopen(path.as_ptr(), libc::RTLD_LAZY | libc::RTLD_LOCAL);
                if handle.is_null() {
                    return None;
                }
                let get_ptr = libc::dlsym(handle, c"DisplayServicesGetBrightness".as_ptr());
                let set_ptr = libc::dlsym(handle, c"DisplayServicesSetBrightness".as_ptr());
                if get_ptr.is_null() || set_ptr.is_null() {
                    return None;
                }
                Some(DisplayServicesApi {
                    get_brightness: std::mem::transmute::<
                        *mut c_void,
                        unsafe extern "C" fn(u32, *mut f32) -> i32,
                    >(get_ptr),
                    set_brightness: std::mem::transmute::<
                        *mut c_void,
                        unsafe extern "C" fn(u32, f32) -> i32,
                    >(set_ptr),
                })
            })
            .as_ref()
    }

    fn dim_secondary_builtins() {
        let Some(api) = display_services() else {
            return;
        };
        let list = crate::host::macos::displays();
        let has_external_primary = list
            .iter()
            .any(|d| d.primary && unsafe { CGDisplayIsBuiltin(d.id) == 0 });
        if !has_external_primary {
            restore_all_brightness();
            return;
        }
        let mut saved = SAVED_BRIGHTNESS.lock().unwrap();
        // 若此前调暗过的内置屏如今已变成主屏，立即恢复其背光
        let mut idx = 0;
        while idx < saved.len() {
            let (id, prev) = saved[idx];
            if CGDisplayIsMain(id) {
                unsafe {
                    let _ = (api.set_brightness)(id, prev.clamp(0.2, 1.0));
                }
                saved.remove(idx);
            } else {
                idx += 1;
            }
        }
        for d in &list {
            if !d.primary && unsafe { CGDisplayIsBuiltin(d.id) != 0 } {
                let mut cur = 0.0f32;
                let got = unsafe { (api.get_brightness)(d.id, &mut cur) == 0 };
                if got && cur > 0.03 && !saved.iter().any(|(id, _)| *id == d.id) {
                    saved.push((d.id, cur));
                }
                unsafe {
                    let _ = (api.set_brightness)(d.id, 0.0);
                }
            }
        }
    }

    fn restore_all_brightness() {
        let entries: Vec<(u32, f32)> = std::mem::take(&mut *SAVED_BRIGHTNESS.lock().unwrap());
        if entries.is_empty() {
            return;
        }
        if let Some(api) = display_services() {
            for (id, prev) in entries {
                unsafe {
                    let _ = (api.set_brightness)(id, prev.clamp(0.2, 1.0));
                }
            }
        }
    }

    define_class!(
        #[unsafe(super(NSWindow))]
        #[thread_kind = MainThreadOnly]
        #[name = "AirhandStandbyWindow"]
        struct AirhandStandbyWindow;

        impl AirhandStandbyWindow {
            #[unsafe(method(constrainFrameRect:toScreen:))]
            fn constrain_frame_rect(&self, frame: NSRect, _screen: Option<&NSScreen>) -> NSRect {
                frame
            }

            #[unsafe(method(canBecomeKeyWindow))]
            fn can_become_key_window(&self) -> bool {
                false
            }

            #[unsafe(method(canBecomeMainWindow))]
            fn can_become_main_window(&self) -> bool {
                false
            }
        }
    );

    thread_local! {
        static CURTAINS: RefCell<Vec<(u32, Retained<AirhandStandbyWindow>)>> =
            const { RefCell::new(Vec::new()) };
    }

    fn screen_display_id(screen: &NSScreen) -> u32 {
        let desc = screen.deviceDescription();
        let key = NSString::from_str("NSScreenNumber");
        let num_obj: *const AnyObject = unsafe { msg_send![&desc, objectForKey: &*key] };
        if num_obj.is_null() {
            0
        } else {
            unsafe { msg_send![num_obj, unsignedIntValue] }
        }
    }

    fn sync_curtains_on_main(mtm: MainThreadMarker, want: bool) {
        if !want {
            CURTAINS.with(|cell| {
                for (_, win) in cell.borrow_mut().drain(..) {
                    win.orderOut(None);
                }
            });
            SECONDARY_CURTAINED.store(false, std::sync::atomic::Ordering::Release);
            return;
        }

        let screens = NSScreen::screens(mtm);
        let mut targets: Vec<(u32, NSRect)> = Vec::new();
        if screens.len() >= 2 {
            for s in &screens {
                let id = screen_display_id(&s);
                if id != 0
                    && !CGDisplayIsMain(id)
                    && unsafe { CGDisplayVendorNumber(id) != AIRHAND_VIRTUAL_VENDOR }
                {
                    targets.push((id, s.frame()));
                }
            }
        }

        if targets.is_empty() {
            CURTAINS.with(|cell| {
                for (_, win) in cell.borrow_mut().drain(..) {
                    win.orderOut(None);
                }
            });
            SECONDARY_CURTAINED.store(false, std::sync::atomic::Ordering::Release);
            return;
        }

        CURTAINS.with(|cell| {
            let mut list = cell.borrow_mut();
            list.retain(|(id, win)| {
                let keep = targets.iter().any(|(tid, _)| tid == id);
                if !keep {
                    win.orderOut(None);
                }
                keep
            });
            for (tid, frame) in &targets {
                if let Some((_, win)) = list.iter().find(|(id, _)| id == tid) {
                    win.setFrame_display(*frame, true);
                    win.orderFrontRegardless();
                } else {
                    let win: Retained<AirhandStandbyWindow> = unsafe {
                        let alloc = AirhandStandbyWindow::alloc(mtm);
                        msg_send![
                            alloc,
                            initWithContentRect: *frame,
                            styleMask: NSWindowStyleMask::Borderless,
                            backing: NSBackingStoreType::Buffered,
                            defer: false
                        ]
                    };
                    unsafe {
                        win.setReleasedWhenClosed(false);
                    }
                    win.setBackgroundColor(Some(&NSColor::blackColor()));
                    win.setOpaque(true);
                    win.setHasShadow(false);
                    win.setHidesOnDeactivate(false);
                    win.setIgnoresMouseEvents(true);
                    win.setExcludedFromWindowsMenu(true);
                    win.setAnimationBehavior(NSWindowAnimationBehavior::None);
                    win.setLevel(NSScreenSaverWindowLevel);
                    win.setCollectionBehavior(
                        NSWindowCollectionBehavior::CanJoinAllSpaces
                            | NSWindowCollectionBehavior::FullScreenAuxiliary
                            | NSWindowCollectionBehavior::Stationary
                            | NSWindowCollectionBehavior::IgnoresCycle,
                    );
                    win.setFrame_display(*frame, true);
                    win.orderFrontRegardless();
                    list.push((*tid, win));
                }
            }
        });
        SECONDARY_CURTAINED.store(true, std::sync::atomic::Ordering::Release);
    }

    pub fn apply(want_curtain: bool) {
        if want_curtain {
            dim_secondary_builtins();
        } else {
            restore_all_brightness();
        }
        if let Some(app) = APP_HANDLE.get() {
            let _ = app.run_on_main_thread(move || {
                if let Some(mtm) = MainThreadMarker::new() {
                    sync_curtains_on_main(mtm, want_curtain);
                }
            });
        }
    }

    pub fn shutdown() {
        restore_all_brightness();
        if let Some(mtm) = MainThreadMarker::new() {
            sync_curtains_on_main(mtm, false);
        } else if let Some(app) = APP_HANDLE.get() {
            let _ = app.run_on_main_thread(|| {
                if let Some(mtm) = MainThreadMarker::new() {
                    sync_curtains_on_main(mtm, false);
                }
            });
        }
    }

    pub fn guard_step(guard_phys: bool, guard_warm: bool, periodic_reconcile: bool) {
        if crate::flow::is_remote_captured() {
            return;
        }
        if periodic_reconcile && guard_phys {
            apply(true);
        }
        let list = crate::host::macos::displays();
        if list.len() < 2 {
            return;
        }
        let mut allowed = Vec::with_capacity(list.len());
        let mut guarded = Vec::new();
        for d in &list {
            let rect = ScreenRect::new(
                d.x.round() as i32,
                d.y.round() as i32,
                (d.x + d.points_w).round() as i32,
                (d.y + d.points_h).round() as i32,
            );
            let is_virt = unsafe { CGDisplayVendorNumber(d.id) == AIRHAND_VIRTUAL_VENDOR };
            if is_virt {
                if guard_warm {
                    guarded.push(rect);
                } else {
                    allowed.push(rect);
                }
            } else if !d.primary && guard_phys {
                guarded.push(rect);
            } else {
                allowed.push(rect);
            }
        }
        if guarded.is_empty() || allowed.is_empty() {
            return;
        }
        let Some(ev) = CGEvent::new(None) else {
            return;
        };
        let pt = CGEvent::location(Some(&ev));
        let cx = pt.x.round() as i32;
        let cy = pt.y.round() as i32;
        if let Some((nx, ny)) = clamp_point_out_of_guarded(cx, cy, &allowed, &guarded) {
            unsafe {
                let _ = CGWarpMouseCursorPosition(CGPoint {
                    x: f64::from(nx),
                    y: f64::from(ny),
                });
                let _ = CGAssociateMouseAndMouseCursorPosition(true);
            }
        }
    }
}

// ───────────────────────────── Windows 实现 ─────────────────────────────

#[cfg(windows)]
mod win_impl {
    use std::cell::RefCell;
    use std::os::windows::process::CommandExt;
    use std::process::Command;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Mutex, OnceLock, mpsc};

    use windows::Win32::Foundation::{
        COLORREF, ERROR_CLASS_ALREADY_EXISTS, GetLastError, HINSTANCE, HWND, LPARAM, LRESULT,
        POINT, WPARAM,
    };
    use windows::Win32::Graphics::Gdi::{
        BLACK_BRUSH, DEVMODEW, DISPLAY_DEVICE_ATTACHED_TO_DESKTOP, DISPLAY_DEVICE_PRIMARY_DEVICE,
        DISPLAY_DEVICEW, ENUM_CURRENT_SETTINGS, ENUM_DISPLAY_SETTINGS_FLAGS, EnumDisplayDevicesW,
        EnumDisplaySettingsExW, GetStockObject, HBRUSH,
    };
    use windows::Win32::System::LibraryLoader::GetModuleHandleW;
    use windows::Win32::UI::HiDpi::{
        DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, SetThreadDpiAwarenessContext,
    };
    use windows::Win32::UI::WindowsAndMessaging::{
        CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, GetCursorPos,
        GetMessageW, HWND_TOPMOST, KillTimer, LWA_ALPHA, MSG, PostMessageW, PostQuitMessage,
        RegisterClassExW, SW_HIDE, SWP_NOACTIVATE, SWP_SHOWWINDOW, SetCursorPos,
        SetLayeredWindowAttributes, SetTimer, SetWindowPos, ShowWindow, TranslateMessage, WM_APP,
        WM_DISPLAYCHANGE, WM_TIMER, WNDCLASSEXW, WS_EX_LAYERED, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW,
        WS_EX_TOPMOST, WS_EX_TRANSPARENT, WS_POPUP,
    };
    use windows::core::{HSTRING, PCWSTR, w};

    use super::{SECONDARY_CURTAINED, ScreenRect, clamp_point_out_of_guarded};

    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    const WM_APP_SYNC: u32 = WM_APP + 21;
    const WM_APP_QUIT: u32 = WM_APP + 22;
    const TIMER_ID: usize = 7;

    static WANT_CURTAIN: AtomicBool = AtomicBool::new(false);
    static SAVED_BRIGHTNESS: Mutex<Option<u8>> = Mutex::new(None);
    static BRIGHTNESS_TX: OnceLock<mpsc::Sender<bool>> = OnceLock::new();
    static CTRL_HWND: Mutex<Option<isize>> = Mutex::new(None);

    #[derive(Clone, Debug)]
    pub(super) struct MonEntry {
        pub(super) rect: ScreenRect,
        pub(super) is_primary: bool,
        pub(super) is_virtual: bool,
    }

    fn trim_wide(buf: &[u16]) -> String {
        let end = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
        String::from_utf16_lossy(&buf[..end])
    }

    pub(super) fn enum_monitors() -> Vec<MonEntry> {
        let mut out = Vec::new();
        let mut idx = 0u32;
        loop {
            let mut dd = DISPLAY_DEVICEW {
                cb: std::mem::size_of::<DISPLAY_DEVICEW>() as u32,
                ..Default::default()
            };
            let ok = unsafe { EnumDisplayDevicesW(PCWSTR::null(), idx, &mut dd, 0) };
            if !ok.as_bool() {
                break;
            }
            idx += 1;
            if (dd.StateFlags & DISPLAY_DEVICE_ATTACHED_TO_DESKTOP).0 == 0 {
                continue;
            }
            let name = trim_wide(&dd.DeviceName);
            let adapter = trim_wide(&dd.DeviceString);
            let mut dm = DEVMODEW {
                dmSize: std::mem::size_of::<DEVMODEW>() as u16,
                ..Default::default()
            };
            let got = unsafe {
                EnumDisplaySettingsExW(
                    &HSTRING::from(&name),
                    ENUM_CURRENT_SETTINGS,
                    &mut dm,
                    ENUM_DISPLAY_SETTINGS_FLAGS(0),
                )
            };
            if !got.as_bool() || dm.dmPelsWidth == 0 || dm.dmPelsHeight == 0 {
                continue;
            }
            let pos = unsafe { dm.Anonymous1.Anonymous2.dmPosition };
            let is_primary =
                (dd.StateFlags & DISPLAY_DEVICE_PRIMARY_DEVICE).0 != 0 || (pos.x == 0 && pos.y == 0);
            let is_virtual = super::is_windows_virtual_adapter(&adapter);
            let rect = ScreenRect::new(
                pos.x,
                pos.y,
                pos.x.saturating_add(dm.dmPelsWidth as i32),
                pos.y.saturating_add(dm.dmPelsHeight as i32),
            );
            out.push(MonEntry {
                rect,
                is_primary,
                is_virtual,
            });
        }
        out
    }

    fn brightness_worker() -> &'static mpsc::Sender<bool> {
        BRIGHTNESS_TX.get_or_init(|| {
            let (tx, rx) = mpsc::channel::<bool>();
            let _ = std::thread::Builder::new()
                .name("airhand-standby-brightness".into())
                .spawn(move || {
                    while let Ok(mut dim) = rx.recv() {
                        while let Ok(newer) = rx.try_recv() {
                            dim = newer;
                        }
                        if dim {
                            dim_internal_panel_sync();
                        } else {
                            restore_internal_panel_sync();
                        }
                    }
                });
            tx
        })
    }

    fn dim_internal_panel_sync() {
        if !crate::display_topo::has_external_primary_and_internal_secondary() {
            restore_internal_panel_sync();
            return;
        }
        let need_save = SAVED_BRIGHTNESS.lock().unwrap().is_none();
        if need_save
            && let Ok(out) = Command::new("powershell.exe")
                .creation_flags(CREATE_NO_WINDOW)
                .args([
                    "-NoProfile",
                    "-NonInteractive",
                    "-Command",
                    "$b=(Get-CimInstance -Namespace root/wmi -ClassName WmiMonitorBrightness -ErrorAction SilentlyContinue | Select-Object -First 1).CurrentBrightness; if($null -ne $b){Write-Output $b}",
                ])
                .output()
            && let Ok(cur) = String::from_utf8_lossy(&out.stdout).trim().parse::<u8>()
            && cur > 5
        {
            *SAVED_BRIGHTNESS.lock().unwrap() = Some(cur);
        }
        let _ = Command::new("powershell.exe")
            .creation_flags(CREATE_NO_WINDOW)
            .args([
                "-NoProfile",
                "-NonInteractive",
                "-Command",
                "$m=Get-CimInstance -Namespace root/wmi -ClassName WmiMonitorBrightnessMethods -ErrorAction SilentlyContinue | Select-Object -First 1; if($null -ne $m){Invoke-CimMethod -InputObject $m -MethodName WmiSetBrightness -Arguments @{Timeout=1;Brightness=0} | Out-Null}",
            ])
            .status();
    }

    fn restore_internal_panel_sync() {
        let Some(prev) = SAVED_BRIGHTNESS.lock().unwrap().take() else {
            return;
        };
        let target = prev.clamp(25, 100);
        let script = format!(
            "$m=Get-CimInstance -Namespace root/wmi -ClassName WmiMonitorBrightnessMethods -ErrorAction SilentlyContinue | Select-Object -First 1; if($null -ne $m){{Invoke-CimMethod -InputObject $m -MethodName WmiSetBrightness -Arguments @{{Timeout=1;Brightness={target}}} | Out-Null}}"
        );
        let _ = Command::new("powershell.exe")
            .creation_flags(CREATE_NO_WINDOW)
            .args(["-NoProfile", "-NonInteractive", "-Command", &script])
            .status();
    }

    thread_local! {
        static CURTAIN_HWNDS: RefCell<Vec<(ScreenRect, HWND)>> = const { RefCell::new(Vec::new()) };
    }

    unsafe extern "system" fn curtain_wnd_proc(
        hwnd: HWND,
        msg: u32,
        wparam: WPARAM,
        lparam: LPARAM,
    ) -> LRESULT {
        unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
    }

    unsafe extern "system" fn ctrl_wnd_proc(
        hwnd: HWND,
        msg: u32,
        wparam: WPARAM,
        lparam: LPARAM,
    ) -> LRESULT {
        match msg {
            WM_APP_SYNC | WM_DISPLAYCHANGE | WM_TIMER => {
                reconcile_curtains();
                LRESULT(0)
            }
            WM_APP_QUIT => {
                clear_curtains();
                unsafe {
                    let _ = KillTimer(Some(hwnd), TIMER_ID);
                    let _ = DestroyWindow(hwnd);
                    PostQuitMessage(0);
                }
                LRESULT(0)
            }
            _ => unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) },
        }
    }

    fn clear_curtains() {
        CURTAIN_HWNDS.with(|cell| {
            for (_, hwnd) in cell.borrow_mut().drain(..) {
                unsafe {
                    let _ = ShowWindow(hwnd, SW_HIDE);
                    let _ = DestroyWindow(hwnd);
                }
            }
        });
        SECONDARY_CURTAINED.store(false, Ordering::Release);
    }

    fn reconcile_curtains() {
        if !WANT_CURTAIN.load(Ordering::Acquire) {
            clear_curtains();
            return;
        }
        let mons = enum_monitors();
        let has_primary = mons.iter().any(|m| m.is_primary && !m.is_virtual);
        let targets: Vec<ScreenRect> = if has_primary {
            mons.iter()
                .filter(|m| !m.is_primary && !m.is_virtual && m.rect.is_valid())
                .map(|m| m.rect)
                .collect()
        } else {
            Vec::new()
        };

        if targets.is_empty() {
            clear_curtains();
            // 外接主屏被拔掉退回单屏时，立即恢复内置屏背光并还原曾修改的 DPI 缩放覆盖
            let _ = brightness_worker().send(false);
            let _ = crate::display_topo::restore_dpi_overrides_if_any();
            return;
        }

        let hinst: HINSTANCE = unsafe { GetModuleHandleW(PCWSTR::null()) }
            .unwrap_or_default()
            .into();

        CURTAIN_HWNDS.with(|cell| {
            let mut list = cell.borrow_mut();
            while list.len() > targets.len() {
                if let Some((_, hwnd)) = list.pop() {
                    unsafe {
                        let _ = ShowWindow(hwnd, SW_HIDE);
                        let _ = DestroyWindow(hwnd);
                    }
                }
            }
            for (i, rect) in targets.iter().copied().enumerate() {
                if let Some((cur_rect, hwnd)) = list.get_mut(i) {
                    *cur_rect = rect;
                    unsafe {
                        let _ = SetWindowPos(
                            *hwnd,
                            Some(HWND_TOPMOST),
                            rect.left,
                            rect.top,
                            rect.right - rect.left,
                            rect.bottom - rect.top,
                            SWP_NOACTIVATE | SWP_SHOWWINDOW,
                        );
                    }
                } else if let Ok(hwnd) = unsafe {
                    CreateWindowExW(
                        WS_EX_TOPMOST
                            | WS_EX_TOOLWINDOW
                            | WS_EX_NOACTIVATE
                            | WS_EX_TRANSPARENT
                            | WS_EX_LAYERED,
                        w!("AirhandStandbyCurtain"),
                        w!(""),
                        WS_POPUP,
                        rect.left,
                        rect.top,
                        rect.right - rect.left,
                        rect.bottom - rect.top,
                        None,
                        None,
                        Some(hinst),
                        None,
                    )
                } {
                    unsafe {
                        let _ = SetLayeredWindowAttributes(hwnd, COLORREF(0), 255, LWA_ALPHA);
                        let _ = SetWindowPos(
                            hwnd,
                            Some(HWND_TOPMOST),
                            rect.left,
                            rect.top,
                            rect.right - rect.left,
                            rect.bottom - rect.top,
                            SWP_NOACTIVATE | SWP_SHOWWINDOW,
                        );
                    }
                    list.push((rect, hwnd));
                }
            }
        });
        SECONDARY_CURTAINED.store(true, Ordering::Release);
    }

    fn ensure_curtain_thread() -> Option<HWND> {
        {
            let guard = CTRL_HWND.lock().unwrap();
            if let Some(raw) = *guard {
                return Some(HWND(raw as *mut core::ffi::c_void));
            }
        }
        let (tx, rx) = mpsc::channel::<isize>();
        let _ = std::thread::Builder::new()
            .name("airhand-standby-curtain".into())
            .spawn(move || unsafe {
                let _ = SetThreadDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
                let hinst: HINSTANCE = GetModuleHandleW(PCWSTR::null()).unwrap_or_default().into();
                let black_brush = HBRUSH(GetStockObject(BLACK_BRUSH).0);
                let curtain_cls = WNDCLASSEXW {
                    cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
                    lpfnWndProc: Some(curtain_wnd_proc),
                    hInstance: hinst,
                    hbrBackground: black_brush,
                    lpszClassName: w!("AirhandStandbyCurtain"),
                    ..Default::default()
                };
                if RegisterClassExW(&curtain_cls) == 0
                    && GetLastError() != ERROR_CLASS_ALREADY_EXISTS
                {
                    let _ = tx.send(0);
                    return;
                }
                let ctrl_cls = WNDCLASSEXW {
                    cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
                    lpfnWndProc: Some(ctrl_wnd_proc),
                    hInstance: hinst,
                    lpszClassName: w!("AirhandStandbyCtrl"),
                    ..Default::default()
                };
                if RegisterClassExW(&ctrl_cls) == 0
                    && GetLastError() != ERROR_CLASS_ALREADY_EXISTS
                {
                    let _ = tx.send(0);
                    return;
                }
                let Ok(ctrl) = CreateWindowExW(
                    WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE,
                    w!("AirhandStandbyCtrl"),
                    w!(""),
                    WS_POPUP,
                    0,
                    0,
                    0,
                    0,
                    None,
                    None,
                    Some(hinst),
                    None,
                ) else {
                    let _ = tx.send(0);
                    return;
                };
                let _ = SetTimer(Some(ctrl), TIMER_ID, 500, None);
                let _ = tx.send(ctrl.0 as isize);
                reconcile_curtains();
                let mut msg = MSG::default();
                while GetMessageW(&mut msg, None, 0, 0).as_bool() {
                    let _ = TranslateMessage(&msg);
                    DispatchMessageW(&msg);
                }
            });
        let raw = rx.recv().ok().filter(|&v| v != 0)?;
        *CTRL_HWND.lock().unwrap() = Some(raw);
        Some(HWND(raw as *mut core::ffi::c_void))
    }

    pub fn apply(want_curtain: bool) {
        WANT_CURTAIN.store(want_curtain, Ordering::Release);
        let _ = brightness_worker().send(want_curtain);
        if want_curtain {
            if let Some(ctrl) = ensure_curtain_thread() {
                unsafe {
                    let _ = PostMessageW(Some(ctrl), WM_APP_SYNC, WPARAM(0), LPARAM(0));
                }
            }
        } else if let Some(raw) = *CTRL_HWND.lock().unwrap() {
            let ctrl = HWND(raw as *mut core::ffi::c_void);
            unsafe {
                let _ = PostMessageW(Some(ctrl), WM_APP_SYNC, WPARAM(0), LPARAM(0));
            }
        }
    }

    pub fn shutdown() {
        WANT_CURTAIN.store(false, Ordering::Release);
        if let Some(raw) = CTRL_HWND.lock().unwrap().take() {
            let ctrl = HWND(raw as *mut core::ffi::c_void);
            unsafe {
                let _ = PostMessageW(Some(ctrl), WM_APP_QUIT, WPARAM(0), LPARAM(0));
            }
        }
        restore_internal_panel_sync();
    }

    pub fn guard_step(guard_phys: bool, guard_warm: bool) {
        if crate::flow::is_remote_captured() {
            return;
        }
        crate::host::dpi_aware(|| {
            let mons = enum_monitors();
            if mons.len() < 2 {
                return;
            }
            let tray_knows_warm = super::SERVICE_MODE_TRAY.load(Ordering::Acquire)
                && super::CACHED_IPAD_WARM_IDLE.load(Ordering::Acquire);
            let agent_knows_phys_standby = super::IS_AGENT_PROCESS.load(Ordering::Acquire)
                && super::want_physical_curtain();
            let mut allowed = Vec::with_capacity(mons.len());
            let mut guarded = Vec::new();
            for m in &mons {
                if m.is_virtual {
                    if guard_warm {
                        guarded.push(m.rect);
                    } else if !tray_knows_warm {
                        allowed.push(m.rect);
                    }
                    // 注意：Windows 安装版托盘进程在 `ipad_warm_standby` 开启时绝不把虚拟屏当作 allowed 拉回目标，
                    // 防止与 `--agent` 进程里的虚拟屏护栏在三屏共边接缝处形成 50Hz 无限互弹死循环
                } else if !m.is_primary {
                    if guard_phys {
                        guarded.push(m.rect);
                    } else if !agent_knows_phys_standby {
                        allowed.push(m.rect);
                    }
                    // 同理：`--agent` 绝不拦物理屏，但在物理副屏息屏待命期间不把它纳入 allowed 拉回目标
                } else {
                    allowed.push(m.rect);
                }
            }
            if guarded.is_empty() || allowed.is_empty() {
                return;
            }
            unsafe {
                let mut pt = POINT::default();
                if GetCursorPos(&mut pt).is_ok()
                    && let Some((nx, ny)) =
                        clamp_point_out_of_guarded(pt.x, pt.y, &allowed, &guarded)
                {
                    let _ = SetCursorPos(nx, ny);
                }
            }
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn guardrail_leaves_cursor_inside_primary_untouched() {
        let primary = ScreenRect::new(0, 0, 2560, 1440);
        let standby = ScreenRect::new(2560, 0, 4480, 1200);
        assert_eq!(
            clamp_point_out_of_guarded(1200, 700, &[primary], &[standby]),
            None
        );
        assert_eq!(
            clamp_point_out_of_guarded(2559, 700, &[primary], &[standby]),
            None
        );
    }

    #[test]
    fn guardrail_clamps_cursor_entering_right_or_left_standby_screen() {
        let primary = ScreenRect::new(0, 0, 2560, 1440);
        let right_standby = ScreenRect::new(2560, 0, 4480, 1200);
        assert_eq!(
            clamp_point_out_of_guarded(2564, 650, &[primary], &[right_standby]),
            Some((2557, 650))
        );

        let left_standby = ScreenRect::new(-1512, 0, 0, 982);
        assert_eq!(
            clamp_point_out_of_guarded(-5, 420, &[primary], &[left_standby]),
            Some((2, 420))
        );
    }

    #[test]
    fn guardrail_does_not_interfere_with_active_ipad_touch_outside_guarded_rect() {
        let primary = ScreenRect::new(0, 0, 2560, 1440);
        let laptop_standby = ScreenRect::new(2560, 0, 4480, 1200);
        let active_ipad = ScreenRect::new(4480, 0, 6400, 1344);
        // iPad 已连接时属于 allowed，触控落在 iPad 上绝不被拉回主屏
        assert_eq!(
            clamp_point_out_of_guarded(5200, 600, &[primary, active_ipad], &[laptop_standby]),
            None
        );
        // 物理鼠标误滑进暗屏待命的笔记本内屏时仍被拦在主屏边缘
        assert_eq!(
            clamp_point_out_of_guarded(2562, 600, &[primary, active_ipad], &[laptop_standby]),
            Some((2557, 600))
        );
    }

    #[test]
    fn guardrail_never_traps_when_allowed_or_guarded_is_empty() {
        let primary = ScreenRect::new(0, 0, 1920, 1080);
        assert_eq!(clamp_point_out_of_guarded(500, 500, &[], &[primary]), None);
        assert_eq!(clamp_point_out_of_guarded(500, 500, &[primary], &[]), None);
    }

    #[test]
    fn windows_virtual_adapter_detection_and_allowed_rect_exclusion() {
        assert!(is_windows_virtual_adapter("Virtual Display Driver"));
        assert!(is_windows_virtual_adapter("MttVDD Adapter"));
        assert!(is_windows_virtual_adapter("IddSampleDriver Device"));
        assert!(!is_windows_virtual_adapter("NVIDIA GeForce RTX 4090"));
        assert!(!is_windows_virtual_adapter("Parsec Virtual Display Adapter"));
        assert!(!is_windows_virtual_adapter("Sunshine Virtual Display"));

        let primary = ScreenRect::new(0, 0, 3840, 2160);
        let phys_sec = ScreenRect::new(3840, 0, 6400, 1440);
        let vdd = ScreenRect::new(-2388, 0, 0, 1668);
        let mons = [(primary, true, false), (phys_sec, false, false), (vdd, false, true)];

        // Warm-standby idle excludes MttVDD while keeping physical monitors.
        assert_eq!(
            filter_allowed_display_rects(&mons, false, true),
            vec![primary, phys_sec]
        );
        // Active iPad (guard_warm=false) + physical standby excludes physical secondary only.
        assert_eq!(
            filter_allowed_display_rects(&mons, true, false),
            vec![primary, vdd]
        );
        // Both guarded leaves only primary.
        assert_eq!(filter_allowed_display_rects(&mons, true, true), vec![primary]);
    }

    #[test]
    fn service_mode_status_mirrors_agent_warm_mounted_and_idle() {
        sync_tray_warm_status(true, true);
        let st_idle = status(true);
        assert!(st_idle.ipad_warm_mounted);
        assert!(st_idle.guardrail_active);

        sync_tray_warm_status(true, false);
        let st_active = status(true);
        assert!(st_active.ipad_warm_mounted);
        assert!(!st_active.guardrail_active);

        sync_tray_warm_status(false, false);
        let st_off = status(true);
        assert!(!st_off.ipad_warm_mounted);
        assert!(!st_off.guardrail_active);
    }
}
