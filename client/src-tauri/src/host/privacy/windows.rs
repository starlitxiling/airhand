//! Windows 防窥隐私屏：在 `winsta0\default` 上为每块物理显示器分别创建带 `WDA_EXCLUDEFROMCAPTURE` 的全屏黑幕窗口。
//!
//! * 仅在 Windows 10 2004（Build 19041）及以上版本启用：`WDA_EXCLUDEFROMCAPTURE` 从该版本起才生效，
//!   老版本会退回 `WDA_MONITOR`（会导致远端 DXGI 采集也变黑），因此启动前先通过 `RtlGetVersion` 校验版本号；
//! * 每块显示器独立窗口：在 `DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2` 专用 GUI 线程上通过
//!   `EnumDisplayMonitors` + `GetMonitorInfoW` 枚举所有物理显示器矩形（枚举为空时回退虚拟桌面矩形），
//!   按 `(left, top, right, bottom)` 确定性排序，完美覆盖混合 DPI 与 L 型多屏布局，并为逐屏壁纸绘制奠定基础；
//! * 独立隐藏控制窗口：使用顶层隐藏 `WS_POPUP` 控制窗口（不采用 `HWND_MESSAGE`，确保能收到 `WM_DISPLAYCHANGE`
//!   广播）集中处理 `WM_DISPLAYCHANGE`、`WM_APP_SYNC_DISPLAYS`、`WM_TIMER`（500ms 遍历所有黑幕重申置顶）、
//!   `WM_APP_STOP`、`WM_APP_LOCAL_EXIT` 与 `WH_KEYBOARD_LL` 回调目标；
//! * 零闪屏开启顺序：先为所有显示器创建隐藏窗口 → `SetLayeredWindowAttributes(255, LWA_ALPHA)` →
//!   `SetWindowDisplayAffinity(WDA_EXCLUDEFROMCAPTURE)`（初次开启时任意一块失败即销毁全部并返回错误，
//!   绝不显示未排除的窗口）→ `ShowWindow(SW_SHOWNOACTIVATE)` + `SetWindowPos(HWND_TOPMOST, SWP_NOACTIVATE | SWP_SHOWWINDOW)`；
//! * 窗口带 `WS_EX_TRANSPARENT | WS_EX_LAYERED | WS_EX_NOACTIVATE | WS_EX_TOOLWINDOW | WS_EX_TOPMOST`，
//!   本地鼠标与远端 `SendInput` 均直接穿透到底层应用，且不抢占焦点、不出现在任务栏/Alt+Tab；
//! * 本机物理退出逃生通道：在同一条 GUI 消息循环线程上挂载 `WH_KEYBOARD_LL`，忽略 `LLKHF_INJECTED`
//!   （远端注入的按键），物理键盘 1.5 秒内连续按 3 次 `Esc` 立即撤下全部黑幕并通知协调器。

use std::cell::{Cell, RefCell};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, OnceLock, mpsc};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use tracing::{debug, warn};
use windows::Win32::Foundation::{
    COLORREF, ERROR_CLASS_ALREADY_EXISTS, GetLastError, HINSTANCE, HWND, LPARAM, LRESULT, RECT,
    TRUE, WPARAM,
};
use windows::Win32::Graphics::Gdi::{
    BLACK_BRUSH, EnumDisplayMonitors, GetMonitorInfoW, GetStockObject, HBRUSH, HDC, HMONITOR,
    MONITORINFO,
};
use windows::Win32::System::LibraryLoader::{GetModuleHandleW, GetProcAddress};
use windows::Win32::System::SystemInformation::OSVERSIONINFOW;
use windows::Win32::UI::HiDpi::{
    DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, SetThreadDpiAwarenessContext,
};
use windows::Win32::UI::Input::KeyboardAndMouse::VK_ESCAPE;
use windows::Win32::UI::WindowsAndMessaging::{
    CallNextHookEx, CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, GetMessageW,
    GetSystemMetrics, HC_ACTION, HHOOK, HWND_TOPMOST, KBDLLHOOKSTRUCT, KillTimer, LLKHF_INJECTED,
    LLKHF_LOWER_IL_INJECTED, LWA_ALPHA, MSG, PostMessageW, PostQuitMessage, RegisterClassExW,
    SM_CXVIRTUALSCREEN, SM_CYVIRTUALSCREEN, SM_XVIRTUALSCREEN, SM_YVIRTUALSCREEN,
    SW_SHOWNOACTIVATE, SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOSIZE, SWP_NOZORDER, SWP_SHOWWINDOW,
    SetLayeredWindowAttributes, SetTimer, SetWindowDisplayAffinity, SetWindowPos,
    SetWindowsHookExW, ShowWindow, TranslateMessage, UnhookWindowsHookEx, UnregisterClassW,
    WDA_EXCLUDEFROMCAPTURE, WH_KEYBOARD_LL, WINDOWPOS, WM_APP, WM_DESTROY, WM_DISPLAYCHANGE,
    WM_KEYDOWN, WM_KEYUP, WM_SYSKEYDOWN, WM_SYSKEYUP, WM_TIMER, WM_WINDOWPOSCHANGING, WNDCLASSEXW,
    WS_EX_LAYERED, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_EX_TOPMOST, WS_EX_TRANSPARENT, WS_POPUP,
};
use windows::core::{BOOL, PCWSTR, s, w};

/// `WDA_EXCLUDEFROMCAPTURE` 要求的最低 Windows 10 构建号（2004 / 20H1）。
const MIN_WIN10_BUILD: u32 = 19041;
/// 物理 `Esc` 三连击的时间窗口。
const ESC_WINDOW: Duration = Duration::from_millis(1500);
const ESC_COUNT: usize = 3;
/// 周期性重申 `HWND_TOPMOST`，防止任务栏或开始菜单浮到任意黑幕之上。
const TOPMOST_TIMER_ID: usize = 1;
const TOPMOST_INTERVAL_MS: u32 = 500;

const WM_APP_SYNC_DISPLAYS: u32 = WM_APP + 1;
const WM_APP_STOP: u32 = WM_APP + 2;
const WM_APP_LOCAL_EXIT: u32 = WM_APP + 3;

const CONTROLLER_CLASS: PCWSTR = w!("AirhandPrivacyController");
const CURTAIN_CLASS: PCWSTR = w!("AirhandPrivacyCurtain");

fn is_supported_windows_version(major: u32, build: u32) -> bool {
    major > 10 || (major == 10 && build >= MIN_WIN10_BUILD)
}

/// 物理像素坐标系下的显示器矩形（与 `DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2` 一致）。
///
/// 派生的 `Ord` 严格按 `(left, top, right, bottom)` 字段顺序确定性排序。
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
struct MonitorRect {
    left: i32,
    top: i32,
    right: i32,
    bottom: i32,
}

impl MonitorRect {
    const fn new(left: i32, top: i32, right: i32, bottom: i32) -> Self {
        Self {
            left,
            top,
            right,
            bottom,
        }
    }

    fn from_xywh(x: i32, y: i32, w: i32, h: i32) -> Self {
        Self {
            left: x,
            top: y,
            right: x.saturating_add(w.max(1)),
            bottom: y.saturating_add(h.max(1)),
        }
    }

    const fn width(self) -> i32 {
        self.right.saturating_sub(self.left)
    }

    const fn height(self) -> i32 {
        self.bottom.saturating_sub(self.top)
    }

    const fn is_valid(self) -> bool {
        self.right > self.left && self.bottom > self.top
    }
}

/// 过滤无效/退化矩形，按 `(left, top, right, bottom)` 确定性排序并去重；
/// 若结果为空，回退到虚拟桌面外接矩形 `fallback`。
fn normalize_monitor_rects(mut raw: Vec<MonitorRect>, fallback: MonitorRect) -> Vec<MonitorRect> {
    raw.retain(|r| r.is_valid());
    raw.sort();
    raw.dedup();
    if raw.is_empty() && fallback.is_valid() {
        raw.push(fallback);
    }
    raw
}

/// 将当前黑幕列表对齐到最新显示器矩形列表的变更计划（纯逻辑，便于单元测试）。
#[derive(Debug, Default, PartialEq, Eq)]
struct ReconcilePlan {
    /// 已有黑幕窗口（按 `current` 索引）需要就地移动到新的显示器矩形。
    update: Vec<(usize, MonitorRect)>,
    /// 需要新建（隐藏 → 配置分层与防采集亲和性 → 显示）的显示器矩形。
    create: Vec<MonitorRect>,
    /// 需要销毁的多余黑幕窗口（按 `current` 索引，降序排列方便安全移除）。
    destroy: Vec<usize>,
}

impl ReconcilePlan {
    fn is_noop(&self) -> bool {
        self.update.is_empty() && self.create.is_empty() && self.destroy.is_empty()
    }
}

/// 计算从 `current` 到 `desired` 的最小变更计划：
/// 1. 与目标矩形完全一致的已有黑幕原位保留，避免无关屏幕闪烁；
/// 2. 其余未匹配的已有黑幕优先按相同左上角 `(left, top)` 就地复用（同屏改分辨率/DPI），再按序复用；
/// 3. 仍多出的目标矩形新建黑幕，仍多出的已有黑幕按降序索引销毁。
fn plan_reconcile(current: &[MonitorRect], desired: &[MonitorRect]) -> ReconcilePlan {
    if current == desired {
        return ReconcilePlan::default();
    }

    let mut matched_current = vec![false; current.len()];
    let mut matched_desired = vec![false; desired.len()];
    let mut plan = ReconcilePlan::default();

    // 阶段 1：完全相同矩形原位保留
    for (i, cur_rect) in current.iter().enumerate() {
        if let Some(j) = desired
            .iter()
            .enumerate()
            .position(|(j, d)| !matched_desired[j] && d == cur_rect)
        {
            matched_current[i] = true;
            matched_desired[j] = true;
        }
    }

    // 阶段 2：同左上角 `(left, top)` 优先就地更新（典型场景：某块屏幕改分辨率）
    for (i, cur_rect) in current.iter().enumerate() {
        if matched_current[i] {
            continue;
        }
        if let Some(j) = desired.iter().enumerate().position(|(j, d)| {
            !matched_desired[j] && d.left == cur_rect.left && d.top == cur_rect.top
        }) {
            matched_current[i] = true;
            matched_desired[j] = true;
            plan.update.push((i, desired[j]));
        }
    }

    // 阶段 3：剩余未匹配窗口按序就地复用，超出部分分别新建或销毁
    let unmatched_current: Vec<usize> = (0..current.len())
        .filter(|&i| !matched_current[i])
        .collect();
    let unmatched_desired: Vec<MonitorRect> = desired
        .iter()
        .enumerate()
        .filter_map(|(j, &rect)| (!matched_desired[j]).then_some(rect))
        .collect();

    let reuse_count = unmatched_current.len().min(unmatched_desired.len());
    for k in 0..reuse_count {
        plan.update
            .push((unmatched_current[k], unmatched_desired[k]));
    }
    plan.create
        .extend_from_slice(&unmatched_desired[reuse_count..]);
    plan.destroy
        .extend_from_slice(&unmatched_current[reuse_count..]);
    plan.destroy.sort_unstable_by(|a, b| b.cmp(a));
    plan
}

/// 物理键盘 `Esc` 三连击检测器（带防长按重复与滑动时间窗口）。
#[derive(Default)]
struct EscEscapeHatch {
    esc_down: bool,
    presses: [Option<Instant>; ESC_COUNT],
    len: usize,
}

impl EscEscapeHatch {
    /// 收到一次非注入的 `Esc` 按下/抬起事件；在 [`ESC_WINDOW`] 内累计 3 次独立按下时返回 `true`。
    fn on_esc_key(&mut self, down: bool, now: Instant) -> bool {
        if !down {
            self.esc_down = false;
            return false;
        }
        if self.esc_down {
            // 过滤按住 Esc 不放产生的自动重复
            return false;
        }
        self.esc_down = true;

        let mut kept = [None; ESC_COUNT];
        let mut count = 0usize;
        for ts in self.presses[..self.len].iter().flatten().copied() {
            if now.saturating_duration_since(ts) <= ESC_WINDOW {
                kept[count] = Some(ts);
                count += 1;
            }
        }
        if count < ESC_COUNT {
            kept[count] = Some(now);
            count += 1;
        } else {
            // 滑动窗口满时左移保留最新的时间戳
            kept.copy_within(1..ESC_COUNT, 0);
            kept[ESC_COUNT - 1] = Some(now);
        }
        self.presses = kept;
        self.len = count;

        if self.len >= ESC_COUNT {
            self.presses = [None; ESC_COUNT];
            self.len = 0;
            true
        } else {
            false
        }
    }
}

/// 通过 `ntdll.dll!RtlGetVersion` 读取真实的 Windows 版本号（不受兼容性 manifest 欺骗）。
fn windows_version() -> Option<(u32, u32)> {
    let ntdll = unsafe { GetModuleHandleW(w!("ntdll.dll")) }.ok()?;
    let proc = unsafe { GetProcAddress(ntdll, s!("RtlGetVersion")) }?;
    // SAFETY: `RtlGetVersion` 签名为 `NTSTATUS WINAPI RtlGetVersion(PRTL_OSVERSIONINFOW)`，
    // `OSVERSIONINFOW` 与 `RTL_OSVERSIONINFOW` 内存布局完全一致。
    let rtl_get_version = unsafe {
        std::mem::transmute::<
            unsafe extern "system" fn() -> isize,
            unsafe extern "system" fn(*mut OSVERSIONINFOW) -> i32,
        >(proc)
    };
    let mut info = OSVERSIONINFOW {
        dwOSVersionInfoSize: std::mem::size_of::<OSVERSIONINFOW>() as u32,
        ..Default::default()
    };
    let status = unsafe { rtl_get_version(&mut info) };
    (status == 0).then_some((info.dwMajorVersion, info.dwBuildNumber))
}

/// 当前 Windows 版本是否支持 `WDA_EXCLUDEFROMCAPTURE`（Windows 10 Build 19041+ / Windows 11）。
pub(super) fn supported() -> bool {
    static SUPPORTED: OnceLock<bool> = OnceLock::new();
    *SUPPORTED.get_or_init(|| match windows_version() {
        Some((major, build)) => {
            let ok = is_supported_windows_version(major, build);
            if !ok {
                debug!(
                    major,
                    build, "Windows privacy screen requires build >= {MIN_WIN10_BUILD}"
                );
            }
            ok
        }
        None => {
            warn!("failed to query Windows version via RtlGetVersion; disabling privacy screen");
            false
        }
    })
}

struct CurtainWin {
    hwnd: HWND,
    rect: MonitorRect,
}

struct CurtainHandle {
    id: u64,
    controller_hwnd_raw: usize,
    thread: Option<JoinHandle<()>>,
}

impl CurtainHandle {
    fn controller_hwnd(&self) -> HWND {
        HWND(self.controller_hwnd_raw as *mut core::ffi::c_void)
    }
}

static NEXT_ID: AtomicU64 = AtomicU64::new(1);
static STATE: Mutex<Option<CurtainHandle>> = Mutex::new(None);

struct HookCtx {
    controller_hwnd: HWND,
    hatch: EscEscapeHatch,
    triggered: bool,
}

thread_local! {
    static HOOK_CTX: RefCell<Option<HookCtx>> = const { RefCell::new(None) };
    static CURTAINS: RefCell<Vec<CurtainWin>> = const { RefCell::new(Vec::new()) };
    static THREAD_HINSTANCE: Cell<usize> = const { Cell::new(0) };
    static SYNCING_DISPLAYS: Cell<bool> = const { Cell::new(false) };
    static LOCAL_EXIT_REQUESTED: Cell<bool> = const { Cell::new(false) };
    static CONTROLLER_DESTROYED: Cell<bool> = const { Cell::new(false) };
}

fn virtual_screen_rect() -> MonitorRect {
    unsafe {
        let x = GetSystemMetrics(SM_XVIRTUALSCREEN);
        let y = GetSystemMetrics(SM_YVIRTUALSCREEN);
        let w = GetSystemMetrics(SM_CXVIRTUALSCREEN);
        let h = GetSystemMetrics(SM_CYVIRTUALSCREEN);
        MonitorRect::from_xywh(x, y, w, h)
    }
}

unsafe extern "system" fn monitor_enum_proc(
    hmonitor: HMONITOR,
    _hdc: HDC,
    _clip_rect: *mut RECT,
    lparam: LPARAM,
) -> BOOL {
    if lparam.0 == 0 {
        return TRUE;
    }
    let rects = unsafe { &mut *(lparam.0 as *mut Vec<MonitorRect>) };
    let mut info = MONITORINFO {
        cbSize: std::mem::size_of::<MONITORINFO>() as u32,
        ..Default::default()
    };
    if unsafe { GetMonitorInfoW(hmonitor, &mut info) }.as_bool() {
        let rc = info.rcMonitor;
        rects.push(MonitorRect::new(rc.left, rc.top, rc.right, rc.bottom));
    }
    TRUE
}

fn enumerate_monitor_rects() -> Vec<MonitorRect> {
    let mut raw = Vec::new();
    let ptr = &mut raw as *mut Vec<MonitorRect>;
    let ok =
        unsafe { EnumDisplayMonitors(None, None, Some(monitor_enum_proc), LPARAM(ptr as isize)) };
    if !ok.as_bool() {
        warn!("EnumDisplayMonitors returned FALSE; falling back to virtual screen rect");
        raw.clear();
    }
    normalize_monitor_rects(raw, virtual_screen_rect())
}

fn create_hidden_curtain(hinstance: HINSTANCE, rect: MonitorRect) -> Result<CurtainWin, String> {
    let ex_style =
        WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_TRANSPARENT | WS_EX_LAYERED | WS_EX_NOACTIVATE;
    let hwnd = unsafe {
        CreateWindowExW(
            ex_style,
            CURTAIN_CLASS,
            PCWSTR::null(),
            WS_POPUP,
            rect.left,
            rect.top,
            rect.width(),
            rect.height(),
            None,
            None,
            Some(hinstance),
            None,
        )
    }
    .map_err(|e| format!("CreateWindowExW(curtain) failed: {e}"))?;

    // 零闪屏开启：先配置透明属性与防采集亲和性，全部成功后再由调用方显示窗口
    if let Err(e) = unsafe { SetLayeredWindowAttributes(hwnd, COLORREF(0), 255, LWA_ALPHA) } {
        unsafe {
            let _ = DestroyWindow(hwnd);
        }
        return Err(format!("SetLayeredWindowAttributes failed: {e}"));
    }

    if let Err(e) = unsafe { SetWindowDisplayAffinity(hwnd, WDA_EXCLUDEFROMCAPTURE) } {
        unsafe {
            let _ = DestroyWindow(hwnd);
        }
        return Err(format!(
            "SetWindowDisplayAffinity(WDA_EXCLUDEFROMCAPTURE) failed: {e}"
        ));
    }

    Ok(CurtainWin { hwnd, rect })
}

fn reveal_curtain(hwnd: HWND, rect: MonitorRect) {
    unsafe {
        let _ = ShowWindow(hwnd, SW_SHOWNOACTIVATE);
        let _ = SetWindowPos(
            hwnd,
            Some(HWND_TOPMOST),
            rect.left,
            rect.top,
            rect.width(),
            rect.height(),
            SWP_NOACTIVATE | SWP_SHOWWINDOW,
        );
    }
}

fn position_curtain(hwnd: HWND, rect: MonitorRect) {
    unsafe {
        let _ = SetWindowPos(
            hwnd,
            Some(HWND_TOPMOST),
            rect.left,
            rect.top,
            rect.width(),
            rect.height(),
            SWP_NOACTIVATE | SWP_SHOWWINDOW,
        );
    }
}

fn create_initial_curtains(hinstance: HINSTANCE) -> Result<Vec<CurtainWin>, String> {
    let rects = enumerate_monitor_rects();
    let mut created = Vec::with_capacity(rects.len());
    for rect in rects {
        match create_hidden_curtain(hinstance, rect) {
            Ok(win) => created.push(win),
            Err(e) => {
                for win in created {
                    unsafe {
                        let _ = DestroyWindow(win.hwnd);
                    }
                }
                return Err(e);
            }
        }
    }

    for win in &created {
        reveal_curtain(win.hwnd, win.rect);
    }
    Ok(created)
}

fn destroy_all_curtains() {
    let curtains = CURTAINS.with(|cell| std::mem::take(&mut *cell.borrow_mut()));
    for win in curtains {
        unsafe {
            let _ = DestroyWindow(win.hwnd);
        }
    }
}

fn reconcile_curtains_in_place(
    hinstance: HINSTANCE,
    curtains: &mut Vec<CurtainWin>,
    desired: &[MonitorRect],
) {
    let current_rects: Vec<MonitorRect> = curtains.iter().map(|c| c.rect).collect();
    let plan = plan_reconcile(&current_rects, desired);
    if plan.is_noop() {
        return;
    }

    debug!(
        current = current_rects.len(),
        desired = desired.len(),
        updates = plan.update.len(),
        creates = plan.create.len(),
        destroys = plan.destroy.len(),
        "reconciling Windows privacy curtains for display change"
    );

    // 1. 先为新接入显示器按零闪屏顺序建隐藏+排除再显示（新元素追加在末尾，不影响原有下标）
    for rect in plan.create {
        match create_hidden_curtain(hinstance, rect) {
            Ok(win) => {
                reveal_curtain(win.hwnd, win.rect);
                curtains.push(win);
            }
            Err(e) => {
                warn!(
                    ?rect,
                    "failed to create privacy curtain for hotplugged monitor: {e}"
                );
            }
        }
    }

    // 2. 就地更新需要移动/缩放的已有黑幕窗口（已具备 WDA_EXCLUDEFROMCAPTURE）
    for (idx, rect) in plan.update {
        let win = &mut curtains[idx];
        win.rect = rect;
        position_curtain(win.hwnd, rect);
    }

    // 3. 销毁已拔出显示器对应的多余黑幕窗口（索引已按降序排列）
    for idx in plan.destroy {
        let removed = curtains.remove(idx);
        unsafe {
            let _ = DestroyWindow(removed.hwnd);
        }
    }

    curtains.sort_by_key(|c| c.rect);
}

fn sync_curtains_on_thread(controller_hwnd: HWND) {
    if CONTROLLER_DESTROYED.get() {
        return;
    }
    if SYNCING_DISPLAYS.replace(true) {
        unsafe {
            let _ = PostMessageW(
                Some(controller_hwnd),
                WM_APP_SYNC_DISPLAYS,
                WPARAM(0),
                LPARAM(0),
            );
        }
        return;
    }

    struct SyncGuard;
    impl Drop for SyncGuard {
        fn drop(&mut self) {
            SYNCING_DISPLAYS.set(false);
        }
    }
    let _guard = SyncGuard;

    let hinstance = HINSTANCE(THREAD_HINSTANCE.get() as *mut core::ffi::c_void);
    let desired = enumerate_monitor_rects();
    // 先移出线程局部 Vec 再调 Win32 API，杜绝 wnd_proc 同步重入触发 RefCell 借用冲突
    let mut curtains = CURTAINS.with(|cell| std::mem::take(&mut *cell.borrow_mut()));
    reconcile_curtains_in_place(hinstance, &mut curtains, &desired);

    if CONTROLLER_DESTROYED.get() {
        for win in curtains {
            unsafe {
                let _ = DestroyWindow(win.hwnd);
            }
        }
    } else {
        CURTAINS.with(|cell| {
            *cell.borrow_mut() = curtains;
        });
    }
}

unsafe extern "system" fn curtain_wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    match msg {
        WM_WINDOWPOSCHANGING => {
            if lparam.0 != 0 {
                let wp = unsafe { &mut *(lparam.0 as *mut WINDOWPOS) };
                if !wp.flags.contains(SWP_NOZORDER) {
                    wp.hwndInsertAfter = HWND_TOPMOST;
                }
            }
            LRESULT(0)
        }
        _ => unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) },
    }
}

unsafe extern "system" fn controller_wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    match msg {
        WM_DISPLAYCHANGE | WM_APP_SYNC_DISPLAYS => {
            sync_curtains_on_thread(hwnd);
            LRESULT(0)
        }
        WM_TIMER => {
            if wparam.0 == TOPMOST_TIMER_ID {
                let hwnds: Vec<HWND> =
                    CURTAINS.with(|cell| cell.borrow().iter().map(|win| win.hwnd).collect());
                for curtain_hwnd in hwnds {
                    unsafe {
                        let _ = SetWindowPos(
                            curtain_hwnd,
                            Some(HWND_TOPMOST),
                            0,
                            0,
                            0,
                            0,
                            SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE,
                        );
                    }
                }
            }
            LRESULT(0)
        }
        WM_APP_LOCAL_EXIT => {
            LOCAL_EXIT_REQUESTED.set(true);
            destroy_all_curtains();
            unsafe {
                let _ = DestroyWindow(hwnd);
            }
            LRESULT(0)
        }
        WM_APP_STOP => {
            destroy_all_curtains();
            unsafe {
                let _ = DestroyWindow(hwnd);
            }
            LRESULT(0)
        }
        WM_DESTROY => {
            CONTROLLER_DESTROYED.set(true);
            destroy_all_curtains();
            unsafe {
                let _ = KillTimer(Some(hwnd), TOPMOST_TIMER_ID);
                PostQuitMessage(0);
            }
            LRESULT(0)
        }
        _ => unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) },
    }
}

unsafe extern "system" fn kb_hook_proc(code: i32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    if code == HC_ACTION as i32 && lparam.0 != 0 {
        let down = match wparam.0 as u32 {
            WM_KEYDOWN | WM_SYSKEYDOWN => Some(true),
            WM_KEYUP | WM_SYSKEYUP => Some(false),
            _ => None,
        };
        if let Some(down) = down {
            let kb = unsafe { &*(lparam.0 as *const KBDLLHOOKSTRUCT) };
            let injected =
                kb.flags.contains(LLKHF_INJECTED) || kb.flags.contains(LLKHF_LOWER_IL_INJECTED);
            if !injected && kb.vkCode == VK_ESCAPE.0 as u32 {
                let trigger_hwnd = HOOK_CTX.with(|cell| {
                    let Ok(mut slot) = cell.try_borrow_mut() else {
                        return None;
                    };
                    let ctx = slot.as_mut()?;
                    if !ctx.triggered && ctx.hatch.on_esc_key(down, Instant::now()) {
                        ctx.triggered = true;
                        Some(ctx.controller_hwnd)
                    } else {
                        None
                    }
                });
                if let Some(hwnd) = trigger_hwnd {
                    unsafe {
                        let _ = PostMessageW(Some(hwnd), WM_APP_LOCAL_EXIT, WPARAM(0), LPARAM(0));
                    }
                }
            }
        }
    }
    unsafe { CallNextHookEx(None, code, wparam, lparam) }
}

fn register_window_class(wc: &WNDCLASSEXW, name: &str) -> Result<(), String> {
    let atom = unsafe { RegisterClassExW(wc) };
    if atom == 0 {
        let err = unsafe { GetLastError() };
        if err != ERROR_CLASS_ALREADY_EXISTS {
            return Err(format!("RegisterClassExW({name}) failed: {err:?}"));
        }
    }
    Ok(())
}

fn register_window_classes(hinstance: HINSTANCE) -> Result<(), String> {
    let controller_wc = WNDCLASSEXW {
        cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
        lpfnWndProc: Some(controller_wnd_proc),
        hInstance: hinstance,
        lpszClassName: CONTROLLER_CLASS,
        ..Default::default()
    };
    register_window_class(&controller_wc, "controller")?;

    let curtain_wc = WNDCLASSEXW {
        cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
        lpfnWndProc: Some(curtain_wnd_proc),
        hInstance: hinstance,
        hbrBackground: HBRUSH(unsafe { GetStockObject(BLACK_BRUSH) }.0),
        lpszClassName: CURTAIN_CLASS,
        ..Default::default()
    };
    if let Err(e) = register_window_class(&curtain_wc, "curtain") {
        unsafe {
            let _ = UnregisterClassW(CONTROLLER_CLASS, Some(hinstance));
        }
        return Err(e);
    }
    Ok(())
}

fn unregister_window_classes(hinstance: HINSTANCE) {
    unsafe {
        let _ = UnregisterClassW(CURTAIN_CLASS, Some(hinstance));
        let _ = UnregisterClassW(CONTROLLER_CLASS, Some(hinstance));
    }
}

fn create_controller_window(hinstance: HINSTANCE) -> Result<HWND, String> {
    // 隐藏顶层 WS_POPUP 窗口（不挂到 HWND_MESSAGE，确保能收到 WM_DISPLAYCHANGE 广播消息）
    unsafe {
        CreateWindowExW(
            WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE,
            CONTROLLER_CLASS,
            PCWSTR::null(),
            WS_POPUP,
            0,
            0,
            0,
            0,
            None,
            None,
            Some(hinstance),
            None,
        )
    }
    .map_err(|e| format!("CreateWindowExW(controller) failed: {e}"))
}

fn run_curtain_thread(
    id: u64,
    on_local_exit: fn(),
    ready: mpsc::SyncSender<Result<usize, String>>,
) {
    unsafe {
        let _ = SetThreadDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
    }
    LOCAL_EXIT_REQUESTED.set(false);
    CONTROLLER_DESTROYED.set(false);
    SYNCING_DISPLAYS.set(false);
    CURTAINS.with(|cell| cell.borrow_mut().clear());

    let hinstance = match unsafe { GetModuleHandleW(PCWSTR::null()) } {
        Ok(m) => HINSTANCE(m.0),
        Err(e) => {
            let _ = ready.send(Err(format!("GetModuleHandleW failed: {e}")));
            return;
        }
    };
    THREAD_HINSTANCE.set(hinstance.0 as usize);

    if let Err(e) = register_window_classes(hinstance) {
        THREAD_HINSTANCE.set(0);
        let _ = ready.send(Err(e));
        return;
    }

    let controller_hwnd = match create_controller_window(hinstance) {
        Ok(hwnd) => hwnd,
        Err(e) => {
            unregister_window_classes(hinstance);
            THREAD_HINSTANCE.set(0);
            let _ = ready.send(Err(e));
            return;
        }
    };

    let curtains = match create_initial_curtains(hinstance) {
        Ok(curtains) => curtains,
        Err(e) => {
            unsafe {
                let _ = DestroyWindow(controller_hwnd);
            }
            unregister_window_classes(hinstance);
            THREAD_HINSTANCE.set(0);
            let _ = ready.send(Err(e));
            return;
        }
    };
    CURTAINS.with(|cell| {
        *cell.borrow_mut() = curtains;
    });

    unsafe {
        let _ = SetTimer(
            Some(controller_hwnd),
            TOPMOST_TIMER_ID,
            TOPMOST_INTERVAL_MS,
            None,
        );
    }

    HOOK_CTX.with(|cell| {
        *cell.borrow_mut() = Some(HookCtx {
            controller_hwnd,
            hatch: EscEscapeHatch::default(),
            triggered: false,
        });
    });

    let hook: Option<HHOOK> = match unsafe {
        SetWindowsHookExW(WH_KEYBOARD_LL, Some(kb_hook_proc), Some(hinstance), 0)
    } {
        Ok(h) => Some(h),
        Err(e) => {
            warn!("failed to install WH_KEYBOARD_LL for privacy screen escape hatch: {e}");
            None
        }
    };

    if ready.send(Ok(controller_hwnd.0 as usize)).is_err() {
        // 调用方已放弃等待，立即清理退出
        if let Some(h) = hook {
            unsafe {
                let _ = UnhookWindowsHookEx(h);
            }
        }
        HOOK_CTX.with(|cell| *cell.borrow_mut() = None);
        destroy_all_curtains();
        unsafe {
            if !CONTROLLER_DESTROYED.get() {
                let _ = DestroyWindow(controller_hwnd);
            }
        }
        unregister_window_classes(hinstance);
        THREAD_HINSTANCE.set(0);
        return;
    }

    let mut msg = MSG::default();
    while unsafe { GetMessageW(&mut msg, None, 0, 0) }.0 > 0 {
        unsafe {
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    }

    if let Some(h) = hook {
        unsafe {
            let _ = UnhookWindowsHookEx(h);
        }
    }
    HOOK_CTX.with(|cell| *cell.borrow_mut() = None);
    destroy_all_curtains();
    unsafe {
        if !CONTROLLER_DESTROYED.get() {
            let _ = DestroyWindow(controller_hwnd);
        }
    }
    unregister_window_classes(hinstance);
    THREAD_HINSTANCE.set(0);

    let local_exit = LOCAL_EXIT_REQUESTED.replace(false);
    let should_notify = {
        let mut guard = STATE.lock().unwrap_or_else(|e| e.into_inner());
        if guard.as_ref().is_some_and(|h| h.id == id) {
            guard.take();
            local_exit
        } else {
            false
        }
    };
    if should_notify {
        // 在独立线程通知协调器，避免与 `set_enabled(false)` 的 `join()` 发生锁顺序死锁
        let _ = std::thread::Builder::new()
            .name("airhand-win-privacy-exit".into())
            .spawn(on_local_exit);
    }
}

/// 开启或关闭 Windows 防窥黑幕。
pub(super) fn set_enabled(on: bool, on_local_exit: fn()) -> Result<(), String> {
    if on {
        if !supported() {
            return Err(format!(
                "Windows 10 build {MIN_WIN10_BUILD}+ is required for privacy screen"
            ));
        }
        let mut guard = STATE.lock().unwrap_or_else(|e| e.into_inner());
        if guard.is_some() {
            return Ok(());
        }
        let id = NEXT_ID.fetch_add(1, Ordering::Relaxed);
        let (ready_tx, ready_rx) = mpsc::sync_channel(1);
        let thread = std::thread::Builder::new()
            .name("airhand-win-privacy".into())
            .spawn(move || run_curtain_thread(id, on_local_exit, ready_tx))
            .map_err(|e| format!("failed to spawn privacy curtain thread: {e}"))?;

        match ready_rx.recv_timeout(Duration::from_secs(3)) {
            Ok(Ok(controller_hwnd_raw)) => {
                *guard = Some(CurtainHandle {
                    id,
                    controller_hwnd_raw,
                    thread: Some(thread),
                });
                Ok(())
            }
            Ok(Err(e)) => {
                let _ = thread.join();
                Err(e)
            }
            Err(e) => Err(format!("privacy curtain thread did not start: {e}")),
        }
    } else {
        let handle = {
            let mut guard = STATE.lock().unwrap_or_else(|e| e.into_inner());
            guard.take()
        };
        if let Some(mut handle) = handle {
            unsafe {
                let _ = PostMessageW(
                    Some(handle.controller_hwnd()),
                    WM_APP_STOP,
                    WPARAM(0),
                    LPARAM(0),
                );
            }
            if let Some(thread) = handle.thread.take() {
                let _ = thread.join();
            }
        }
        Ok(())
    }
}

/// 通知黑幕控制窗口重新枚举全部物理显示器并同步对齐每块黑幕。
pub(super) fn sync_displays() {
    let hwnd = {
        let guard = STATE.lock().unwrap_or_else(|e| e.into_inner());
        guard.as_ref().map(CurtainHandle::controller_hwnd)
    };
    if let Some(hwnd) = hwnd {
        unsafe {
            let _ = PostMessageW(Some(hwnd), WM_APP_SYNC_DISPLAYS, WPARAM(0), LPARAM(0));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn checks_windows_build_support() {
        assert!(!is_supported_windows_version(6, 7601)); // Windows 7
        assert!(!is_supported_windows_version(6, 9600)); // Windows 8.1
        assert!(!is_supported_windows_version(10, 18363)); // Windows 10 1909
        assert!(!is_supported_windows_version(10, 19040));
        assert!(is_supported_windows_version(10, 19041)); // Windows 10 2004
        assert!(is_supported_windows_version(10, 19045)); // Windows 10 22H2
        assert!(is_supported_windows_version(10, 22631)); // Windows 11 23H2
        assert!(is_supported_windows_version(10, 26100)); // Windows 11 24H2
        assert!(is_supported_windows_version(11, 0)); // Future major version
    }

    #[test]
    fn esc_triple_press_within_window_triggers_and_resets() {
        let t0 = Instant::now();
        let mut hatch = EscEscapeHatch::default();

        assert!(!hatch.on_esc_key(true, t0));
        assert!(!hatch.on_esc_key(false, t0 + Duration::from_millis(50)));
        assert!(!hatch.on_esc_key(true, t0 + Duration::from_millis(400)));
        assert!(!hatch.on_esc_key(false, t0 + Duration::from_millis(450)));
        assert!(hatch.on_esc_key(true, t0 + Duration::from_millis(1200)));
        assert!(!hatch.on_esc_key(false, t0 + Duration::from_millis(1250)));

        // 触发后重置，单次再按不会立即二次触发
        assert!(!hatch.on_esc_key(true, t0 + Duration::from_millis(1300)));
    }

    #[test]
    fn esc_autorepeat_does_not_trigger() {
        let t0 = Instant::now();
        let mut hatch = EscEscapeHatch::default();

        assert!(!hatch.on_esc_key(true, t0));
        assert!(!hatch.on_esc_key(true, t0 + Duration::from_millis(100)));
        assert!(!hatch.on_esc_key(true, t0 + Duration::from_millis(200)));
        assert!(!hatch.on_esc_key(true, t0 + Duration::from_millis(300)));
    }

    #[test]
    fn esc_sliding_window_expires_old_presses() {
        let t0 = Instant::now();
        let mut hatch = EscEscapeHatch::default();

        // 第一次按下距后续两次超过 1.5s，应过期
        assert!(!hatch.on_esc_key(true, t0));
        assert!(!hatch.on_esc_key(false, t0 + Duration::from_millis(50)));

        let t1 = t0 + Duration::from_millis(1600);
        assert!(!hatch.on_esc_key(true, t1));
        assert!(!hatch.on_esc_key(false, t1 + Duration::from_millis(50)));

        let t2 = t1 + Duration::from_millis(400);
        assert!(!hatch.on_esc_key(true, t2));
        assert!(!hatch.on_esc_key(false, t2 + Duration::from_millis(50)));

        // 第三次落在 [t1, t1+1500ms] 内，触发退出
        let t3 = t1 + Duration::from_millis(900);
        assert!(hatch.on_esc_key(true, t3));
    }

    #[test]
    fn normalizes_sorts_dedups_and_filters_monitor_rects() {
        let primary = MonitorRect::new(0, 0, 3840, 2160);
        let left = MonitorRect::new(-1920, 0, 0, 1080);
        let top = MonitorRect::new(0, -1440, 2560, 0);
        let zero_width = MonitorRect::new(100, 100, 100, 500);
        let inverted = MonitorRect::new(500, 200, 400, 600);
        let fallback = MonitorRect::new(-1920, -1440, 3840, 2160);

        let normalized = normalize_monitor_rects(
            vec![primary, left, zero_width, top, primary, inverted],
            fallback,
        );
        assert_eq!(normalized, vec![left, top, primary]);
        assert_eq!(left.width(), 1920);
        assert_eq!(left.height(), 1080);
    }

    #[test]
    fn falls_back_to_virtual_screen_when_enumeration_empty_or_invalid() {
        let fallback = MonitorRect::from_xywh(-1920, 0, 3840, 1080);
        assert_eq!(
            normalize_monitor_rects(Vec::new(), fallback),
            vec![fallback]
        );

        let invalid = vec![
            MonitorRect::new(0, 0, 0, 1080),
            MonitorRect::new(10, 20, 10, 20),
            MonitorRect::new(100, 100, 50, 200),
        ];
        assert_eq!(normalize_monitor_rects(invalid, fallback), vec![fallback]);
    }

    #[test]
    fn reconcile_noop_when_monitor_rects_unchanged() {
        let a = MonitorRect::new(0, 0, 1920, 1080);
        let b = MonitorRect::new(1920, 0, 3840, 1080);
        let plan = plan_reconcile(&[a, b], &[a, b]);
        assert!(plan.is_noop());
    }

    #[test]
    fn reconcile_hotplug_preserves_existing_curtains_and_creates_only_new() {
        let a = MonitorRect::new(0, 0, 1920, 1080);
        let b = MonitorRect::new(1920, 0, 3840, 1080);
        let left = MonitorRect::new(-1920, 0, 0, 1080);

        // 新显示器插在最左侧导致排序下标前移，但原有 A/B 窗口不应被移动或重建
        let plan = plan_reconcile(&[a, b], &[left, a, b]);
        assert!(plan.update.is_empty());
        assert!(plan.destroy.is_empty());
        assert_eq!(plan.create, vec![left]);
    }

    #[test]
    fn reconcile_unplug_preserves_remaining_curtains_and_destroys_descending() {
        let left = MonitorRect::new(-1920, 0, 0, 1080);
        let a = MonitorRect::new(0, 0, 1920, 1080);
        let b = MonitorRect::new(1920, 0, 3840, 1080);

        let plan = plan_reconcile(&[left, a, b], &[a]);
        assert!(plan.update.is_empty());
        assert!(plan.create.is_empty());
        // 索引降序排列，保证按序 remove 不破坏后续下标
        assert_eq!(plan.destroy, vec![2, 0]);
    }

    #[test]
    fn reconcile_resize_reuses_unmatched_curtain_in_place() {
        let a = MonitorRect::new(0, 0, 1920, 1080);
        let b_old = MonitorRect::new(1920, 0, 3840, 1080);
        let b_new = MonitorRect::new(1920, 0, 4480, 1440);

        let plan = plan_reconcile(&[a, b_old], &[a, b_new]);
        assert_eq!(plan.update, vec![(1, b_new)]);
        assert!(plan.create.is_empty());
        assert!(plan.destroy.is_empty());
    }

    #[test]
    fn reconcile_mixed_resize_with_hotplug_and_unplug() {
        let a = MonitorRect::new(0, 0, 1920, 1080);
        let b_old = MonitorRect::new(1920, 0, 3840, 1080);
        let b_new = MonitorRect::new(1920, 0, 4480, 1440);
        let c = MonitorRect::new(0, -1080, 1920, 0);

        // 2 屏 -> 3 屏（A 不变，B 同左上角改分辨率就地复用，C 新建）
        let grow = plan_reconcile(&[a, b_old], &[c, a, b_new]);
        assert_eq!(grow.update, vec![(1, b_new)]);
        assert_eq!(grow.create, vec![c]);
        assert!(grow.destroy.is_empty());

        // 3 屏 -> 2 屏（A 不变，B 同左上角改分辨率就地复用，已拔出的 C 销毁）
        let shrink = plan_reconcile(&[c, a, b_old], &[a, b_new]);
        assert_eq!(shrink.update, vec![(2, b_new)]);
        assert!(shrink.create.is_empty());
        assert_eq!(shrink.destroy, vec![0]);

        // 替换显示器位置（旧屏拔出且新屏挂在不同坐标）：直接复用原窗口
        let relocated = MonitorRect::new(0, 1080, 2560, 2520);
        let swap = plan_reconcile(&[c, a], &[a, relocated]);
        assert_eq!(swap.update, vec![(0, relocated)]);
        assert!(swap.create.is_empty());
        assert!(swap.destroy.is_empty());
    }
}
