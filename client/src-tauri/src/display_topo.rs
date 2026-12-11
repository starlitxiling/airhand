//! 控制端多屏显示拓扑与跨屏键鼠直控（Secondary Screen Borrow & Seamless Edge KVM）：
//!
//! * **Windows 副屏自动点亮与恢复**：当用户平时只开外接大屏（笔记本自带屏处于熄灭的"仅第二屏幕"拓扑）时，
//!   一键调用 Win32 `QueryDisplayConfig` + `SetDisplayConfig(SDC_TOPOLOGY_EXTEND | SDC_APPLY)` 自动唤醒副屏为扩展模式，
//!   将远端画面无边框全屏铺到副屏（大屏上的既有窗口纹丝不动）；关闭借屏或退出程序时自动切回原先保存的单屏拓扑；
//! * **对称副屏就位**：macOS 与 Windows 控制端均可一键定位非主控台所在的副屏并将弹出窗口移入全屏；
//! * **无缝边缘键鼠直控（Edge KVM）**：当远端电脑自己亮着屏幕摆在旁边时，监测系统光标滑到本机屏幕指定边缘
//!   （左/右/上/下），自动聚焦控制台并锚定系统光标，持续采集相对位移与点击滚轮键盘转发给远端；反向滑出边缘时自动放回本机。

use std::sync::Mutex;
use std::time::{Duration, Instant};

use airhand_link::Problem;
use serde::Serialize;
use tauri::{AppHandle, Manager, Monitor, PhysicalPosition, PhysicalSize};

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DisplayBox {
    pub id: String,
    pub name: String,
    pub x: i32,
    pub y: i32,
    pub width: u32,
    pub height: u32,
    pub primary: bool,
    pub is_virtual: bool,
    pub is_internal: bool,
    pub active: bool,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DisplayArrangementInfo {
    pub primary: Option<DisplayBox>,
    pub physical_secondary: Option<DisplayBox>,
    pub virtual_display: Option<DisplayBox>,
    pub others: Vec<DisplayBox>,
    pub secondary_placement: crate::placement::RelativePlacement,
    pub ipad_placement: crate::placement::RelativePlacement,
    pub can_reposition_secondary: bool,
    pub can_reposition_ipad: bool,
    /// Windows 下是否自动把副屏 / iPad 虚拟屏 DPI 缩放对齐到主屏（修复跨屏截图截不全）
    pub match_primary_dpi: bool,
}

/// Windows CCD 标准 DPI 缩放档位表（`min_scale_rel` 对应 100%，`0` 对应推荐档位）。
#[cfg_attr(not(windows), allow(dead_code))]
const WINDOWS_DPI_VALS: [u32; 12] = [100, 125, 150, 175, 200, 225, 250, 300, 350, 400, 450, 500];

/// 将 CCD `DisplayConfigSourceDpiScaleGet` 返回的相对偏移换算为具体缩放百分比。
#[cfg_attr(not(windows), allow(dead_code))]
pub(crate) fn ccd_scale_rel_to_pct(min_rel: i32, rel: i32) -> Option<u32> {
    if min_rel > 0 {
        return None;
    }
    let rec_idx = (-min_rel) as usize;
    if rec_idx >= WINDOWS_DPI_VALS.len() {
        return None;
    }
    let idx = (rec_idx as isize) + (rel as isize);
    if idx < 0 || (idx as usize) >= WINDOWS_DPI_VALS.len() {
        return None;
    }
    Some(WINDOWS_DPI_VALS[idx as usize])
}

/// 计算最接近 `target_pct` 且落在 `[min_rel, max_rel]` 范围内的目标 CCD 相对缩放值。
#[cfg_attr(not(windows), allow(dead_code))]
pub(crate) fn compute_target_scale_rel(min_rel: i32, max_rel: i32, target_pct: u32) -> Option<i32> {
    if min_rel > 0 || max_rel < min_rel {
        return None;
    }
    let rec_idx = (-min_rel) as usize;
    if rec_idx >= WINDOWS_DPI_VALS.len() {
        return None;
    }
    let (target_idx, _) = WINDOWS_DPI_VALS
        .iter()
        .enumerate()
        .min_by_key(|(_, pct)| pct.abs_diff(target_pct))?;
    let desired = (target_idx as i32) - (rec_idx as i32);
    Some(desired.clamp(min_rel, max_rel))
}

/// 启动时清理任何因上次进程异常崩溃残留的副屏 DPI 覆盖记录（仅在未处于副屏息屏待命/借屏态时执行）。
pub fn init_from_config() {
    let _ = crate::config::is_match_primary_dpi_enabled();
    #[cfg(windows)]
    if !crate::standby::is_secondary_standby_enabled() && !crate::standby::is_borrow_active() {
        std::thread::spawn(|| {
            let _ = win_topo::restore_saved_dpi_overrides();
        });
    }
}

/// Windows 交互用户会话内对齐所有已激活物理副屏 DPI 缩放至主屏档位。
#[cfg(windows)]
pub fn align_physical_secondary_dpi() -> bool {
    win_topo::align_active_secondary_dpi_to_primary(false)
}

/// Windows 交互用户会话内对齐已挂载 MttVDD 虚拟副屏 DPI 缩放至主屏档位。
#[cfg(windows)]
pub fn align_virtual_display_dpi() -> bool {
    win_topo::align_active_secondary_dpi_to_primary(true)
}

/// 当 MttVDD 虚拟副屏就绪时触发主屏 DPI 缩放对齐：
/// 在 `--agent`（SYSTEM 服务）里优先经命名管道交由登录用户托盘在交互用户 `HKCU` 下执行；调试直连模式直接本地执行。
#[cfg(windows)]
pub fn trigger_align_virtual_display_dpi() {
    if !crate::config::is_match_primary_dpi_enabled() {
        return;
    }
    if crate::winsvc::ipc::request_align_virtual_display_dpi() {
        return;
    }
    let _ = align_virtual_display_dpi();
}

/// 读取当前 Windows `(0,0)` 主屏的 DPI 缩放百分比（100..=500，读取失败回退 100）。
#[cfg(windows)]
pub fn primary_dpi_scale_pct() -> u32 {
    win_topo::primary_dpi_scale_pct()
}

/// 恢复并清除持久化日志里记录的所有物理副屏原始 DPI 缩放值。
#[cfg_attr(not(windows), allow(dead_code))]
pub fn restore_dpi_overrides_if_any() -> bool {
    #[cfg(windows)]
    {
        win_topo::restore_saved_dpi_overrides()
    }
    #[cfg(not(windows))]
    {
        false
    }
}

/// 切换 `match_primary_dpi` 时即时在当前活跃显示器上生效（关闭时立即还原物理副屏及虚拟屏推荐档位，开启时立即对齐）。
pub fn on_match_primary_dpi_changed(enabled: bool) {
    #[cfg(windows)]
    {
        if !enabled {
            let _ = win_topo::restore_saved_dpi_overrides();
            win_topo::reset_virtual_display_dpi_to_recommended();
        } else {
            let _ = win_topo::align_active_secondary_dpi_to_primary(false);
            let _ = win_topo::align_active_secondary_dpi_to_primary(true);
        }
    }
    #[cfg(not(windows))]
    let _ = enabled;
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SecondaryDisplayPrep {
    /// 本次是否在 Windows 上自动唤醒了原本关闭的笔记本自带屏 / 第二屏幕
    pub woke_secondary: bool,
    /// 当前系统是否存在独立于主控制台所在显示器的副屏
    pub has_secondary: bool,
    pub logical_width: u32,
    pub logical_height: u32,
    pub physical_width: u32,
    pub physical_height: u32,
    pub scale_factor: f64,
    pub hi_dpi: bool,
    pub monitor_name: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct KvmEdgePoll {
    /// 未捕获状态下，系统光标刚刚触碰到了指定屏幕边缘并已完成锚定聚焦
    pub edge_hit: bool,
    /// 已捕获状态下，本次轮询采集到的系统光标相对位移（逻辑像素）
    pub dx: f64,
    pub dy: f64,
    /// 控制台窗口当前是否仍持有焦点（失焦例如 Cmd+Tab 时前端应主动释放捕获）
    pub focused: bool,
}

#[derive(Default)]
struct KvmState {
    cooldown_until: Option<Instant>,
    anchor: Option<(f64, f64)>,
}

static KVM_STATE: Mutex<KvmState> = Mutex::new(KvmState {
    cooldown_until: None,
    anchor: None,
});

fn same_monitor(a: &Monitor, b: &Monitor) -> bool {
    a.position() == b.position() && a.size() == b.size()
}

fn list_monitors(app: &AppHandle) -> (Vec<Monitor>, Option<Monitor>) {
    let console_win = app.get_webview_window(crate::CONSOLE);
    let monitors = console_win
        .as_ref()
        .and_then(|w| w.available_monitors().ok())
        .or_else(|| app.available_monitors().ok())
        .unwrap_or_default();
    let console_mon = console_win
        .and_then(|w| w.current_monitor().ok().flatten())
        .or_else(|| app.primary_monitor().ok().flatten());
    (monitors, console_mon)
}

fn is_origin_primary(m: &Monitor) -> bool {
    m.position().x == 0 && m.position().y == 0
}

fn borrow_locked_to_origin_primary() -> bool {
    #[cfg(windows)]
    {
        win_topo::has_saved_borrow()
    }
    #[cfg(not(windows))]
    {
        false
    }
}

fn ensure_console_on_origin_primary(app: &AppHandle, monitors: &[Monitor]) {
    let Some(console) = app.get_webview_window(crate::CONSOLE) else {
        return;
    };
    let Some(primary) = monitors.iter().find(|m| is_origin_primary(m)) else {
        return;
    };
    if let Ok(Some(cur)) = console.current_monitor()
        && same_monitor(&cur, primary)
    {
        return;
    }
    let area = primary.work_area();
    let sz = console.outer_size().unwrap_or(PhysicalSize::new(1280, 820));
    let w = sz.width.min(area.size.width);
    let h = sz.height.min(area.size.height);
    let x = area.position.x + ((area.size.width.saturating_sub(w)) / 2) as i32;
    let y = area.position.y + ((area.size.height.saturating_sub(h)) / 2) as i32;
    let _ = console.set_position(PhysicalPosition::new(x, y));
}

fn pick_secondary(monitors: &[Monitor], console_mon: Option<&Monitor>) -> (Option<Monitor>, bool) {
    // Windows 自动唤醒副屏期间，原先的外接大屏已被锁死在 (0,0) 主屏坐标，严格选择非 (0,0) 的新点亮副屏，
    // 防止系统热插拔瞬间窗口漂移导致把远控全屏铺到用户正在使用的外接大屏上
    if borrow_locked_to_origin_primary()
        && let Some(sec) = monitors.iter().find(|m| !is_origin_primary(m))
    {
        return (Some(sec.clone()), monitors.len() >= 2);
    }
    if let Some(sec) = monitors
        .iter()
        .find(|m| console_mon.is_none_or(|c| !same_monitor(m, c)))
    {
        return (Some(sec.clone()), monitors.len() >= 2);
    }
    (
        console_mon.cloned().or_else(|| monitors.first().cloned()),
        false,
    )
}

#[tauri::command]
#[cfg_attr(not(windows), allow(unused_mut))]
pub async fn prepare_secondary_display(app: AppHandle) -> Result<SecondaryDisplayPrep, Problem> {
    let (mut monitors, mut console_mon) = list_monitors(&app);
    let mut woke_secondary = false;

    #[cfg(windows)]
    if monitors.len() < 2 {
        let woke = tauri::async_runtime::spawn_blocking(win_topo::wake_secondary_extend)
            .await
            .unwrap_or(false);
        if woke {
            woke_secondary = true;
            let deadline = Instant::now() + Duration::from_millis(2600);
            while Instant::now() < deadline {
                tokio::time::sleep(Duration::from_millis(160)).await;
                let (ms, cm) = list_monitors(&app);
                monitors = ms;
                console_mon = cm;
                if monitors.len() >= 2 {
                    break;
                }
            }
            ensure_console_on_origin_primary(&app, &monitors);
            console_mon = monitors.iter().find(|m| is_origin_primary(m)).cloned().or(console_mon);
        }
    }

    // S3：无论是刚唤醒的副屏还是原本已处于扩展态的双屏，借屏前均执行主屏 DPI 缩放对齐，
    // 并在缩放发生变动后短暂等待 WM_DPICHANGED 生效再回报精确逻辑尺寸（解决 Snow Shot Mini 等跨屏截图截不全）
    #[cfg(windows)]
    if monitors.len() >= 2 && crate::config::is_match_primary_dpi_enabled() {
        let aligned = tauri::async_runtime::spawn_blocking(align_physical_secondary_dpi)
            .await
            .unwrap_or(false);
        if aligned {
            tokio::time::sleep(Duration::from_millis(120)).await;
            let (ms, cm) = list_monitors(&app);
            monitors = ms;
            console_mon = monitors
                .iter()
                .find(|m| is_origin_primary(m))
                .cloned()
                .or(cm);
        }
    }

    let (target, has_secondary) = pick_secondary(&monitors, console_mon.as_ref());
    let Some(target) = target else {
        return Err(Problem::failed("no local monitor detected"));
    };
    if has_secondary {
        crate::standby::set_borrow_active(true);
    }
    let scale = target.scale_factor().max(1.0);
    let pw = target.size().width;
    let ph = target.size().height;
    let lw = (((f64::from(pw) / scale).round() as u32).max(640)) & !1;
    let lh = (((f64::from(ph) / scale).round() as u32).max(480)) & !1;
    Ok(SecondaryDisplayPrep {
        woke_secondary,
        has_secondary,
        logical_width: lw,
        logical_height: lh,
        physical_width: pw,
        physical_height: ph,
        scale_factor: scale,
        hi_dpi: scale >= 1.5,
        monitor_name: target.name().cloned(),
    })
}

#[tauri::command]
pub async fn restore_secondary_display() -> Result<bool, Problem> {
    crate::standby::set_borrow_active(false);
    if crate::standby::is_secondary_standby_enabled() {
        // 息屏待命模式下保持扩展拓扑不拆，直接回落至纯黑幕布 + 背光关闭 + 鼠标边缘锁（0 黑屏闪烁）
        return Ok(false);
    }
    #[cfg(windows)]
    {
        let restored = tauri::async_runtime::spawn_blocking(win_topo::restore_saved)
            .await
            .unwrap_or(false);
        return Ok(restored);
    }
    #[cfg(not(windows))]
    {
        Ok(false)
    }
}

/// 控制台窗口关闭（退回托盘后台运行）时结束借屏状态；若开启了副屏息屏待命则保持待命拓扑不闪屏
pub fn on_console_closed() {
    crate::standby::set_borrow_active(false);
    if !crate::standby::is_secondary_standby_enabled() {
        #[cfg(windows)]
        {
            let _ = win_topo::restore_saved();
        }
    }
}

/// 进程真正退出或卸载时彻底恢复背光、撤下黑幕并恢复曾自动唤醒的 Windows 副屏拓扑
pub fn restore_on_exit() {
    crate::standby::shutdown_restore();
    #[cfg(windows)]
    {
        let _ = win_topo::restore_saved();
        let _ = win_topo::set_host_internal_only(false);
    }
}

pub fn wake_secondary_for_standby() -> bool {
    #[cfg(windows)]
    {
        win_topo::ensure_secondary_extended_for_standby()
    }
    #[cfg(not(windows))]
    {
        false
    }
}

pub fn restore_if_saved_sync() {
    #[cfg(windows)]
    {
        let _ = win_topo::restore_saved();
    }
}

#[cfg(windows)]
pub fn has_external_primary_and_internal_secondary() -> bool {
    win_topo::has_external_primary_and_internal_secondary()
}

/// 被控端（Windows 笔记本）在跨屏键鼠直控期间自动点亮自带内置屏并将桌面切回内置屏，退出或断开时恢复原外接屏拓扑
#[cfg_attr(not(windows), allow(unused_variables))]
pub fn set_host_internal_only(enable: bool) -> bool {
    #[cfg(windows)]
    {
        crate::host::desktop::on_input_desktop(move || win_topo::set_host_internal_only(enable))
    }
    #[cfg(not(windows))]
    {
        false
    }
}

#[tauri::command]
pub fn place_popout_on_secondary(
    app: AppHandle,
    label: String,
    fullscreen: bool,
) -> Result<bool, Problem> {
    let Some(window) = crate::popout::window(&app, &label) else {
        return Ok(false);
    };
    let (monitors, mut console_mon) = list_monitors(&app);
    if borrow_locked_to_origin_primary() {
        ensure_console_on_origin_primary(&app, &monitors);
        console_mon = monitors.iter().find(|m| is_origin_primary(m)).cloned().or(console_mon);
    }
    let (target, has_secondary) = pick_secondary(&monitors, console_mon.as_ref());
    if let Some(target) = target {
        let area = target.work_area();
        let w = (f64::from(area.size.width) * 0.86).round() as u32;
        let h = (f64::from(area.size.height) * 0.86).round() as u32;
        let x = area.position.x + ((area.size.width.saturating_sub(w)) / 2) as i32;
        let y = area.position.y + ((area.size.height.saturating_sub(h)) / 2) as i32;
        let _ = crate::fullscreen::set(&window, false);
        let _ = window.set_position(PhysicalPosition::new(x, y));
        let _ = window.set_size(PhysicalSize::new(w, h));
    }
    let _ = window.unminimize();
    let _ = window.show();
    let _ = window.set_focus();
    if fullscreen {
        crate::fullscreen::set(&window, true).map_err(Problem::failed)?;
    }
    Ok(has_secondary)
}

#[tauri::command]
pub fn kvm_poll_cursor(app: AppHandle, edge: String, captured: bool) -> Option<KvmEdgePoll> {
    let console = app.get_webview_window(crate::CONSOLE)?;
    let mon = console
        .current_monitor()
        .ok()
        .flatten()
        .or_else(|| app.primary_monitor().ok().flatten())?;
    let focused = console.is_focused().unwrap_or(false);
    let (cx, cy) = cursor_ops::get_cursor_logical(&mon)?;
    let (mx, my, mw, mh) = cursor_ops::monitor_logical_rect(&mon);
    let win_anchor = cursor_ops::window_center_logical(&console, &mon)
        .unwrap_or((mx + mw * 0.5, my + mh * 0.5));

    let mut st = KVM_STATE.lock().unwrap();
    if !captured {
        st.anchor = None;
        if st.cooldown_until.is_some_and(|t| Instant::now() < t) {
            return Some(KvmEdgePoll {
                edge_hit: false,
                dx: 0.0,
                dy: 0.0,
                focused,
            });
        }
        let in_y = cy >= my && cy <= my + mh;
        let in_x = cx >= mx && cx <= mx + mw;
        let margin = 4.0;
        let hit = match edge.as_str() {
            "left" => in_y && (cx - mx).abs() <= margin,
            "right" => in_y && (mx + mw - cx).abs() <= margin,
            "top" => in_x && (cy - my).abs() <= margin,
            "bottom" => in_x && (my + mh - cy).abs() <= margin,
            _ => false,
        };
        if !hit {
            return Some(KvmEdgePoll {
                edge_hit: false,
                dx: 0.0,
                dy: 0.0,
                focused,
            });
        }
        let _ = console.unminimize();
        let _ = console.show();
        let _ = console.set_focus();
        cursor_ops::warp_cursor_logical(&mon, win_anchor.0, win_anchor.1);
        st.anchor = Some(win_anchor);
        return Some(KvmEdgePoll {
            edge_hit: true,
            dx: 0.0,
            dy: 0.0,
            focused: true,
        });
    }

    if !focused {
        st.anchor = None;
        return Some(KvmEdgePoll {
            edge_hit: false,
            dx: 0.0,
            dy: 0.0,
            focused: false,
        });
    }

    let anchor = *st.anchor.get_or_insert_with(|| {
        cursor_ops::warp_cursor_logical(&mon, win_anchor.0, win_anchor.1);
        win_anchor
    });
    let dx = cx - anchor.0;
    let dy = cy - anchor.1;
    if dx.abs() >= 0.5 || dy.abs() >= 0.5 {
        cursor_ops::warp_cursor_logical(&mon, anchor.0, anchor.1);
    }
    Some(KvmEdgePoll {
        edge_hit: false,
        dx,
        dy,
        focused: true,
    })
}

#[tauri::command]
pub fn kvm_release_cursor(app: AppHandle, edge: String) -> bool {
    let mut st = KVM_STATE.lock().unwrap();
    st.anchor = None;
    st.cooldown_until = Some(Instant::now() + Duration::from_millis(420));
    drop(st);

    let Some(mon) = app
        .get_webview_window(crate::CONSOLE)
        .and_then(|w| w.current_monitor().ok().flatten())
        .or_else(|| app.primary_monitor().ok().flatten())
    else {
        return false;
    };
    let (mx, my, mw, mh) = cursor_ops::monitor_logical_rect(&mon);
    let inset: f64 = 28.0;
    let (rx, ry) = match edge.as_str() {
        "left" => (mx + inset.min(mw * 0.25), my + mh * 0.5),
        "right" => (mx + mw - inset.min(mw * 0.25), my + mh * 0.5),
        "top" => (mx + mw * 0.5, my + inset.min(mh * 0.25)),
        "bottom" => (mx + mw * 0.5, my + mh - inset.min(mh * 0.25)),
        _ => (mx + mw * 0.5, my + mh * 0.5),
    };
    cursor_ops::warp_cursor_logical(&mon, rx, ry);
    true
}

mod cursor_ops {
    use tauri::{Monitor, WebviewWindow};

    pub fn monitor_logical_rect(mon: &Monitor) -> (f64, f64, f64, f64) {
        let s = mon.scale_factor().max(1.0);
        let p = mon.position();
        let sz = mon.size();
        (
            f64::from(p.x) / s,
            f64::from(p.y) / s,
            f64::from(sz.width) / s,
            f64::from(sz.height) / s,
        )
    }

    pub fn window_center_logical(win: &WebviewWindow, mon: &Monitor) -> Option<(f64, f64)> {
        let s = mon.scale_factor().max(1.0);
        let pos = win.outer_position().ok()?;
        let sz = win.outer_size().ok()?;
        Some((
            (f64::from(pos.x) + f64::from(sz.width) * 0.5) / s,
            (f64::from(pos.y) + f64::from(sz.height) * 0.5) / s,
        ))
    }

    #[cfg(target_os = "macos")]
    #[link(name = "CoreGraphics", kind = "framework")]
    unsafe extern "C" {
        fn CGWarpMouseCursorPosition(point: objc2_core_foundation::CGPoint) -> i32;
        fn CGAssociateMouseAndMouseCursorPosition(connected: bool) -> i32;
    }

    #[cfg(target_os = "macos")]
    pub fn get_cursor_logical(_mon: &Monitor) -> Option<(f64, f64)> {
        use objc2_core_graphics::CGEvent;
        let ev = CGEvent::new(None)?;
        let pt = CGEvent::location(Some(&ev));
        Some((pt.x, pt.y))
    }

    #[cfg(target_os = "macos")]
    pub fn warp_cursor_logical(_mon: &Monitor, x: f64, y: f64) {
        unsafe {
            let _ = CGWarpMouseCursorPosition(objc2_core_foundation::CGPoint { x, y });
            let _ = CGAssociateMouseAndMouseCursorPosition(true);
        }
    }

    #[cfg(windows)]
    pub fn get_cursor_logical(mon: &Monitor) -> Option<(f64, f64)> {
        use windows::Win32::Foundation::POINT;
        use windows::Win32::UI::WindowsAndMessaging::GetCursorPos;
        let s = mon.scale_factor().max(1.0);
        crate::host::dpi_aware(|| unsafe {
            let mut pt = POINT::default();
            GetCursorPos(&mut pt).ok()?;
            Some((f64::from(pt.x) / s, f64::from(pt.y) / s))
        })
    }

    #[cfg(windows)]
    pub fn warp_cursor_logical(mon: &Monitor, x: f64, y: f64) {
        use windows::Win32::UI::WindowsAndMessaging::SetCursorPos;
        let s = mon.scale_factor().max(1.0);
        let px = (x * s).round() as i32;
        let py = (y * s).round() as i32;
        crate::host::dpi_aware(|| unsafe {
            let _ = SetCursorPos(px, py);
        });
    }

    #[cfg(not(any(target_os = "macos", windows)))]
    pub fn get_cursor_logical(_mon: &Monitor) -> Option<(f64, f64)> {
        None
    }

    #[cfg(not(any(target_os = "macos", windows)))]
    pub fn warp_cursor_logical(_mon: &Monitor, _x: f64, _y: f64) {}
}

/// 查询当前本机显示器排布信息（macOS 使用逻辑点，Windows 使用物理像素且包含休眠中的笔记本内置屏预测尺寸）
pub fn get_display_arrangement() -> DisplayArrangementInfo {
    let sec_p = crate::placement::secondary_placement();
    let ipad_p = crate::placement::ipad_placement();
    #[cfg(target_os = "macos")]
    {
        macos_topo::get_display_arrangement(sec_p, ipad_p)
    }
    #[cfg(windows)]
    {
        win_topo::get_display_arrangement(sec_p, ipad_p)
    }
    #[cfg(not(any(target_os = "macos", windows)))]
    {
        DisplayArrangementInfo {
            primary: None,
            physical_secondary: None,
            virtual_display: None,
            others: Vec::new(),
            secondary_placement: sec_p,
            ipad_placement: ipad_p,
            can_reposition_secondary: false,
            can_reposition_ipad: false,
            match_primary_dpi: false,
        }
    }
}

/// 立即将当前活动的物理副屏挪到指定排布位置（若副屏当前休眠，仅保存偏好，下次唤醒时原子挂载到该方位）
pub fn apply_secondary_placement(placement: crate::placement::RelativePlacement) -> bool {
    let clean = crate::placement::set_secondary_placement_cached(placement);
    #[cfg(target_os = "macos")]
    {
        let moved = macos_topo::apply_secondary_placement(clean);
        if moved {
            crate::placement::bump_arrangement_generation();
            crate::standby::refresh_after_topology_change();
        }
        moved
    }
    #[cfg(windows)]
    {
        let moved = win_topo::apply_secondary_placement(clean);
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

#[cfg(target_os = "macos")]
mod macos_topo {
    use std::ffi::c_void;

    use super::{DisplayArrangementInfo, DisplayBox};
    use crate::placement::{RelativePlacement, compute_placement_origin};
    use crate::standby::ScreenRect;

    const AIRHAND_VENDOR_ID: u32 = 0x4148;
    const AIRHAND_PRODUCT_ID: u32 = 0x0400;
    const K_CG_CONFIGURE_PERMANENTLY: u32 = 2;

    #[link(name = "CoreGraphics", kind = "framework")]
    unsafe extern "C" {
        fn CGDisplayIsBuiltin(display: u32) -> i32;
        fn CGDisplayVendorNumber(display: u32) -> u32;
        fn CGDisplayModelNumber(display: u32) -> u32;
        fn CGBeginDisplayConfiguration(config: *mut *mut c_void) -> i32;
        fn CGConfigureDisplayOrigin(config: *mut c_void, display: u32, x: i32, y: i32) -> i32;
        fn CGCompleteDisplayConfiguration(config: *mut c_void, option: u32) -> i32;
        fn CGCancelDisplayConfiguration(config: *mut c_void) -> i32;
    }

    fn is_virtual(id: u32) -> bool {
        unsafe {
            CGDisplayVendorNumber(id) == AIRHAND_VENDOR_ID
                && CGDisplayModelNumber(id) == AIRHAND_PRODUCT_ID
        }
    }

    fn is_builtin(id: u32) -> bool {
        unsafe { CGDisplayIsBuiltin(id) != 0 }
    }

    fn to_box(d: &crate::host::macos::Display) -> DisplayBox {
        let virt = is_virtual(d.id);
        let builtin = !virt && is_builtin(d.id);
        let name = if virt {
            "iPad / Airhand Virtual".to_string()
        } else if builtin {
            "Built-in Display".to_string()
        } else if d.primary {
            "Primary Display".to_string()
        } else {
            format!("Display {}", d.id)
        };
        DisplayBox {
            id: d.id.to_string(),
            name,
            x: d.x.round() as i32,
            y: d.y.round() as i32,
            width: (d.points_w.round() as u32).max(1),
            height: (d.points_h.round() as u32).max(1),
            primary: d.primary,
            is_virtual: virt,
            is_internal: builtin,
            active: true,
        }
    }

    pub fn get_display_arrangement(
        sec_p: RelativePlacement,
        ipad_p: RelativePlacement,
    ) -> DisplayArrangementInfo {
        let list = crate::host::macos::displays();
        let primary_d = list.iter().find(|d| d.primary).or_else(|| list.first());
        let primary_id = primary_d.map(|d| d.id);
        let primary = primary_d.map(to_box);

        let virtual_d = list
            .iter()
            .find(|d| Some(d.id) != primary_id && is_virtual(d.id));
        let virtual_id = virtual_d.map(|d| d.id);
        let virtual_display = virtual_d.map(to_box);

        let phys_sec_d = list
            .iter()
            .filter(|d| Some(d.id) != primary_id && !is_virtual(d.id))
            .max_by_key(|d| u8::from(is_builtin(d.id)));
        let phys_sec_id = phys_sec_d.map(|d| d.id);
        let physical_secondary = phys_sec_d.map(to_box);

        let others = list
            .iter()
            .filter(|d| {
                Some(d.id) != primary_id
                    && Some(d.id) != phys_sec_id
                    && Some(d.id) != virtual_id
            })
            .map(to_box)
            .collect();

        DisplayArrangementInfo {
            primary,
            can_reposition_secondary: physical_secondary.is_some(),
            physical_secondary,
            virtual_display,
            others,
            secondary_placement: sec_p,
            ipad_placement: ipad_p,
            can_reposition_ipad: crate::host::vdisplay::is_supported(),
            match_primary_dpi: false,
        }
    }

    pub fn apply_secondary_placement(placement: RelativePlacement) -> bool {
        let list = crate::host::macos::displays();
        let Some(primary) = list.iter().find(|d| d.primary).or_else(|| list.first()) else {
            return false;
        };
        let Some(target) = list
            .iter()
            .filter(|d| d.id != primary.id && !is_virtual(d.id))
            .max_by_key(|d| u8::from(is_builtin(d.id)))
        else {
            return false;
        };
        let primary_rect = ScreenRect::new(
            primary.x.round() as i32,
            primary.y.round() as i32,
            (primary.x + primary.points_w).round() as i32,
            (primary.y + primary.points_h).round() as i32,
        );
        let others: Vec<ScreenRect> = list
            .iter()
            .filter(|d| d.id != primary.id && d.id != target.id)
            .map(|d| {
                ScreenRect::new(
                    d.x.round() as i32,
                    d.y.round() as i32,
                    (d.x + d.points_w).round() as i32,
                    (d.y + d.points_h).round() as i32,
                )
            })
            .collect();
        let sw = (target.points_w.round() as u32).max(320);
        let sh = (target.points_h.round() as u32).max(240);
        let (tx, ty) = compute_placement_origin(primary_rect, &others, sw, sh, placement);
        if (target.x.round() as i32) == tx && (target.y.round() as i32) == ty {
            return true;
        }
        unsafe {
            let mut cfg: *mut c_void = std::ptr::null_mut();
            if CGBeginDisplayConfiguration(&mut cfg) != 0 || cfg.is_null() {
                return false;
            }
            if CGConfigureDisplayOrigin(cfg, target.id, tx, ty) != 0 {
                let _ = CGCancelDisplayConfiguration(cfg);
                return false;
            }
            if CGCompleteDisplayConfiguration(cfg, K_CG_CONFIGURE_PERMANENTLY) != 0 {
                let _ = CGCancelDisplayConfiguration(cfg);
                return false;
            }
        }
        true
    }
}

#[cfg(windows)]
mod win_topo {
    use std::collections::{BTreeMap, HashMap, HashSet};
    use std::path::PathBuf;
    use std::sync::Mutex;

    use tracing::{info, warn};
    use windows::Win32::Devices::Display::{
        DISPLAYCONFIG_DEVICE_INFO_GET_TARGET_NAME,
        DISPLAYCONFIG_DEVICE_INFO_GET_TARGET_PREFERRED_MODE, DISPLAYCONFIG_DEVICE_INFO_HEADER,
        DISPLAYCONFIG_DEVICE_INFO_TYPE, DISPLAYCONFIG_MODE_INFO,
        DISPLAYCONFIG_MODE_INFO_TYPE_SOURCE, DISPLAYCONFIG_MODE_INFO_TYPE_TARGET,
        DISPLAYCONFIG_OUTPUT_TECHNOLOGY_DISPLAYPORT_EMBEDDED,
        DISPLAYCONFIG_OUTPUT_TECHNOLOGY_INTERNAL, DISPLAYCONFIG_OUTPUT_TECHNOLOGY_LVDS,
        DISPLAYCONFIG_PATH_INFO, DISPLAYCONFIG_PIXELFORMAT_32BPP, DISPLAYCONFIG_RATIONAL,
        DISPLAYCONFIG_ROTATION_IDENTITY, DISPLAYCONFIG_SCALING_IDENTITY,
        DISPLAYCONFIG_SCANLINE_ORDERING_UNSPECIFIED, DISPLAYCONFIG_SOURCE_MODE,
        DISPLAYCONFIG_TARGET_DEVICE_NAME, DISPLAYCONFIG_TARGET_PREFERRED_MODE,
        DisplayConfigGetDeviceInfo, DisplayConfigSetDeviceInfo, GetDisplayConfigBufferSizes,
        QDC_ALL_PATHS, QDC_ONLY_ACTIVE_PATHS, QueryDisplayConfig, SDC_ALLOW_CHANGES, SDC_APPLY,
        SDC_TOPOLOGY_EXTEND, SDC_TOPOLOGY_EXTERNAL, SDC_TOPOLOGY_INTERNAL,
        SDC_USE_SUPPLIED_DISPLAY_CONFIG, SetDisplayConfig,
    };
    use windows::Win32::Foundation::{LUID, POINT, POINTL, WIN32_ERROR};
    use windows::Win32::Graphics::Gdi::{MONITOR_DEFAULTTONEAREST, MonitorFromPoint};
    use windows::Win32::UI::HiDpi::{GetDpiForMonitor, MDT_EFFECTIVE_DPI};

    use super::{
        DisplayArrangementInfo, DisplayBox, ccd_scale_rel_to_pct, compute_target_scale_rel,
    };
    use crate::placement::{RelativePlacement, compute_placement_origin};
    use crate::standby::ScreenRect;

    const DISPLAYCONFIG_DEVICE_INFO_GET_DPI_SCALE: i32 = -3;
    const DISPLAYCONFIG_DEVICE_INFO_SET_DPI_SCALE: i32 = -4;

    #[repr(C)]
    #[derive(Clone, Copy, Default)]
    struct DisplayConfigSourceDpiScaleGet {
        header: DISPLAYCONFIG_DEVICE_INFO_HEADER,
        min_scale_rel: i32,
        cur_scale_rel: i32,
        max_scale_rel: i32,
    }

    #[repr(C)]
    #[derive(Clone, Copy, Default)]
    struct DisplayConfigSourceDpiScaleSet {
        header: DISPLAYCONFIG_DEVICE_INFO_HEADER,
        scale_rel: i32,
    }

    // N2：编译期校验 Windows 未文档化 CCD DPI 结构体的精确 ABI 字节大小
    const _: () = assert!(std::mem::size_of::<DisplayConfigSourceDpiScaleGet>() == 32);
    const _: () = assert!(std::mem::size_of::<DisplayConfigSourceDpiScaleSet>() == 24);

    static DPI_JOURNAL_LOCK: Mutex<()> = Mutex::new(());

    fn dpi_journal_path() -> PathBuf {
        let base = std::env::var_os("LOCALAPPDATA")
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from(r"C:\ProgramData"));
        base.join("Airhand").join("saved-dpi-overrides.json")
    }

    fn load_dpi_journal() -> BTreeMap<String, i32> {
        let path = dpi_journal_path();
        std::fs::read_to_string(&path)
            .ok()
            .and_then(|s| serde_json::from_str::<BTreeMap<String, i32>>(&s).ok())
            .unwrap_or_default()
    }

    fn save_dpi_journal(map: &BTreeMap<String, i32>) {
        let path = dpi_journal_path();
        if map.is_empty() {
            let _ = std::fs::remove_file(&path);
            return;
        }
        if let Some(parent) = path.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        let Ok(json) = serde_json::to_string_pretty(map) else {
            return;
        };
        let tmp = path.with_extension("json.tmp");
        if std::fs::write(&tmp, json).is_ok() {
            let _ = std::fs::rename(&tmp, &path);
        }
    }

    fn query_target_device_path(adapter_id: LUID, target_id: u32) -> Option<String> {
        let mut info = DISPLAYCONFIG_TARGET_DEVICE_NAME {
            header: DISPLAYCONFIG_DEVICE_INFO_HEADER {
                r#type: DISPLAYCONFIG_DEVICE_INFO_GET_TARGET_NAME,
                size: std::mem::size_of::<DISPLAYCONFIG_TARGET_DEVICE_NAME>() as u32,
                adapterId: adapter_id,
                id: target_id,
            },
            ..Default::default()
        };
        if unsafe { DisplayConfigGetDeviceInfo(&mut info.header) } != 0 {
            return None;
        }
        let path = trim_wide(&info.monitorDevicePath);
        (!path.is_empty()).then_some(path)
    }

    fn query_source_dpi_scale(adapter_id: LUID, source_id: u32) -> Option<DisplayConfigSourceDpiScaleGet> {
        let mut req = DisplayConfigSourceDpiScaleGet {
            header: DISPLAYCONFIG_DEVICE_INFO_HEADER {
                r#type: DISPLAYCONFIG_DEVICE_INFO_TYPE(DISPLAYCONFIG_DEVICE_INFO_GET_DPI_SCALE),
                size: std::mem::size_of::<DisplayConfigSourceDpiScaleGet>() as u32,
                adapterId: adapter_id,
                id: source_id,
            },
            ..Default::default()
        };
        if unsafe { DisplayConfigGetDeviceInfo(&mut req.header) } == 0 {
            Some(req)
        } else {
            None
        }
    }

    fn set_source_dpi_scale(adapter_id: LUID, source_id: u32, scale_rel: i32) -> bool {
        let mut req = DisplayConfigSourceDpiScaleSet {
            header: DISPLAYCONFIG_DEVICE_INFO_HEADER {
                r#type: DISPLAYCONFIG_DEVICE_INFO_TYPE(DISPLAYCONFIG_DEVICE_INFO_SET_DPI_SCALE),
                size: std::mem::size_of::<DisplayConfigSourceDpiScaleSet>() as u32,
                adapterId: adapter_id,
                id: source_id,
            },
            scale_rel,
        };
        unsafe { DisplayConfigSetDeviceInfo(&mut req.header) == 0 }
    }

    fn fallback_monitor_dpi_pct_at(pos: POINTL) -> Option<u32> {
        crate::host::dpi_aware(|| unsafe {
            let hmon = MonitorFromPoint(
                POINT {
                    x: pos.x.saturating_add(1),
                    y: pos.y.saturating_add(1),
                },
                MONITOR_DEFAULTTONEAREST,
            );
            if hmon.is_invalid() {
                return None;
            }
            let mut dpi_x = 0u32;
            let mut dpi_y = 0u32;
            if GetDpiForMonitor(hmon, MDT_EFFECTIVE_DPI, &mut dpi_x, &mut dpi_y).is_ok()
                && dpi_x >= 96
            {
                let pct = ((f64::from(dpi_x) / 96.0) * 100.0).round() as u32;
                return Some(pct.clamp(100, 500));
            }
            None
        })
    }

    fn source_mode_for(
        snap: &SavedTopology,
        p: &DISPLAYCONFIG_PATH_INFO,
    ) -> Option<DISPLAYCONFIG_SOURCE_MODE> {
        let idx = unsafe { p.sourceInfo.Anonymous.modeInfoIdx } as usize;
        snap.modes
            .get(idx)
            .filter(|m| m.infoType == DISPLAYCONFIG_MODE_INFO_TYPE_SOURCE)
            .map(|m| unsafe { m.Anonymous.sourceMode })
    }

    pub fn primary_dpi_scale_pct() -> u32 {
        let Some(snap) = snapshot_active() else {
            return 100;
        };
        let Some(prim) = snap
            .paths
            .iter()
            .find(|p| {
                source_mode_for(&snap, p)
                    .is_some_and(|sm| sm.position.x == 0 && sm.position.y == 0)
            })
            .or_else(|| snap.paths.first())
        else {
            return 100;
        };
        if let Some(info) = query_source_dpi_scale(prim.sourceInfo.adapterId, prim.sourceInfo.id)
            && let Some(pct) = ccd_scale_rel_to_pct(info.min_scale_rel, info.cur_scale_rel)
        {
            return pct;
        }
        source_mode_for(&snap, prim)
            .and_then(|sm| fallback_monitor_dpi_pct_at(sm.position))
            .unwrap_or(100)
    }

    /// 对齐已激活的物理副屏（`virtual_only == false`）或 MttVDD 虚拟副屏（`virtual_only == true`）DPI 缩放至主屏档位；
    /// 物理副屏在修改前必先按 `monitorDevicePath` 将原始缩放写入崩溃安全恢复日志（不覆盖已有原始值）。
    pub fn align_active_secondary_dpi_to_primary(virtual_only: bool) -> bool {
        if !crate::config::is_match_primary_dpi_enabled() {
            return false;
        }
        let Some(snap) = snapshot_active() else {
            return false;
        };
        let Some(prim_path) = snap.paths.iter().find(|p| {
            source_mode_for(&snap, p).is_some_and(|sm| sm.position.x == 0 && sm.position.y == 0)
        }) else {
            return false;
        };
        let prim_key = target_key(prim_path);
        let target_pct = primary_dpi_scale_pct();
        let _lock = DPI_JOURNAL_LOCK.lock().unwrap();
        let mut journal = load_dpi_journal();
        let mut journal_dirty = false;
        let mut changed_any = false;

        for p in &snap.paths {
            if target_key(p) == prim_key {
                continue;
            }
            let is_vdd = crate::host::vdisplay::is_mtt_vdd_target(p);
            let is_any_virt = crate::host::vdisplay::is_any_virtual_target(p);
            if virtual_only {
                if !is_vdd {
                    continue;
                }
            } else if is_any_virt {
                continue;
            }
            let Some(cur) = query_source_dpi_scale(p.sourceInfo.adapterId, p.sourceInfo.id) else {
                continue;
            };
            let Some(desired_rel) =
                compute_target_scale_rel(cur.min_scale_rel, cur.max_scale_rel, target_pct)
            else {
                continue;
            };
            if desired_rel == cur.cur_scale_rel {
                continue;
            }
            if !is_vdd
                && let Some(dev_path) =
                    query_target_device_path(p.targetInfo.adapterId, p.targetInfo.id)
                && !journal.contains_key(&dev_path)
            {
                journal.insert(dev_path, cur.cur_scale_rel);
                journal_dirty = true;
            }
            if journal_dirty {
                save_dpi_journal(&journal);
                journal_dirty = false;
            }
            if set_source_dpi_scale(p.sourceInfo.adapterId, p.sourceInfo.id, desired_rel) {
                info!(
                    virtual_only,
                    target_pct,
                    old_rel = cur.cur_scale_rel,
                    new_rel = desired_rel,
                    "aligned Windows secondary display DPI scale to match primary"
                );
                changed_any = true;
            }
        }
        changed_any
    }

    /// 还原崩溃恢复日志里记录的物理副屏原始 DPI 缩放值；仅在确认还原成功或已处于目标档位时才移除日志条目（S2）。
    pub fn restore_saved_dpi_overrides() -> bool {
        let _lock = DPI_JOURNAL_LOCK.lock().unwrap();
        let mut journal = load_dpi_journal();
        if journal.is_empty() {
            return false;
        }
        let Some(snap) = snapshot_active() else {
            return false;
        };
        let mut restored_any = false;
        for p in &snap.paths {
            let Some(dev_path) = query_target_device_path(p.targetInfo.adapterId, p.targetInfo.id)
            else {
                continue;
            };
            let Some(&orig_rel) = journal.get(&dev_path) else {
                continue;
            };
            let Some(cur) = query_source_dpi_scale(p.sourceInfo.adapterId, p.sourceInfo.id) else {
                continue;
            };
            let clamped = orig_rel.clamp(cur.min_scale_rel, cur.max_scale_rel);
            let done = if clamped == cur.cur_scale_rel {
                true
            } else if set_source_dpi_scale(p.sourceInfo.adapterId, p.sourceInfo.id, clamped) {
                info!(
                    dev_path,
                    orig_rel = clamped,
                    "restored saved Windows display DPI scale override"
                );
                restored_any = true;
                true
            } else {
                false
            };
            if done {
                journal.remove(&dev_path);
            }
        }
        save_dpi_journal(&journal);
        restored_any
    }

    /// N2：关闭 `match_primary_dpi` 时顺手把已挂载的 MttVDD 虚拟副屏切回系统推荐档位（scale_rel = 0）。
    pub fn reset_virtual_display_dpi_to_recommended() {
        let Some(snap) = snapshot_active() else {
            return;
        };
        for p in &snap.paths {
            if !crate::host::vdisplay::is_mtt_vdd_target(p) {
                continue;
            }
            if let Some(cur) = query_source_dpi_scale(p.sourceInfo.adapterId, p.sourceInfo.id)
                && cur.cur_scale_rel != 0
            {
                let target = 0i32.clamp(cur.min_scale_rel, cur.max_scale_rel);
                let _ = set_source_dpi_scale(p.sourceInfo.adapterId, p.sourceInfo.id, target);
            }
        }
    }

    const PATH_ACTIVE: u32 = 1;
    type TargetKey = (i32, u32, u32);

    #[derive(Clone)]
    struct SavedTopology {
        paths: Vec<DISPLAYCONFIG_PATH_INFO>,
        modes: Vec<DISPLAYCONFIG_MODE_INFO>,
    }

    static WOKEN_TARGET: Mutex<Option<TargetKey>> = Mutex::new(None);
    static SAVED_HOST_INTERNAL: Mutex<Option<SavedTopology>> = Mutex::new(None);

    pub fn has_saved_borrow() -> bool {
        WOKEN_TARGET.lock().unwrap().is_some()
    }

    fn target_key(p: &DISPLAYCONFIG_PATH_INFO) -> TargetKey {
        (
            p.targetInfo.adapterId.HighPart,
            p.targetInfo.adapterId.LowPart,
            p.targetInfo.id,
        )
    }

    fn is_internal_tech(t: windows::Win32::Devices::Display::DISPLAYCONFIG_VIDEO_OUTPUT_TECHNOLOGY) -> bool {
        t == DISPLAYCONFIG_OUTPUT_TECHNOLOGY_DISPLAYPORT_EMBEDDED
            || t == DISPLAYCONFIG_OUTPUT_TECHNOLOGY_INTERNAL
            || t == DISPLAYCONFIG_OUTPUT_TECHNOLOGY_LVDS
    }

    fn trim_wide(buf: &[u16]) -> String {
        let end = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
        String::from_utf16_lossy(&buf[..end])
    }

    fn target_friendly_name(adapter_id: LUID, target_id: u32, fallback: &str) -> String {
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
            let name = trim_wide(&info.monitorFriendlyDeviceName);
            if !name.trim().is_empty() {
                return name;
            }
        }
        fallback.to_string()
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

    fn query_all_paths() -> Option<Vec<DISPLAYCONFIG_PATH_INFO>> {
        unsafe {
            let mut n_paths = 0u32;
            let mut n_modes = 0u32;
            if GetDisplayConfigBufferSizes(QDC_ALL_PATHS, &mut n_paths, &mut n_modes)
                != WIN32_ERROR(0)
                || n_paths == 0
            {
                return None;
            }
            let mut paths = vec![DISPLAYCONFIG_PATH_INFO::default(); n_paths as usize];
            let mut modes = vec![DISPLAYCONFIG_MODE_INFO::default(); n_modes as usize];
            if QueryDisplayConfig(
                QDC_ALL_PATHS,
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
            Some(paths)
        }
    }

    pub fn get_display_arrangement(
        sec_p: RelativePlacement,
        ipad_p: RelativePlacement,
    ) -> DisplayArrangementInfo {
        let Some(active) = snapshot_active() else {
            return DisplayArrangementInfo {
                primary: None,
                physical_secondary: None,
                virtual_display: None,
                others: Vec::new(),
                secondary_placement: sec_p,
                ipad_placement: ipad_p,
                can_reposition_secondary: false,
                can_reposition_ipad: crate::host::vdisplay::is_supported(),
                match_primary_dpi: crate::config::is_match_primary_dpi_enabled(),
            };
        };

        let mut active_boxes = Vec::new();
        let mut active_targets = HashSet::new();
        let mut third_party_virtual_ids = HashSet::new();
        for p in &active.paths {
            let tk = target_key(p);
            active_targets.insert(tk);
            let s_idx = unsafe { p.sourceInfo.Anonymous.modeInfoIdx } as usize;
            let Some(m) = active
                .modes
                .get(s_idx)
                .filter(|m| m.infoType == DISPLAYCONFIG_MODE_INFO_TYPE_SOURCE)
            else {
                continue;
            };
            let sm = unsafe { m.Anonymous.sourceMode };
            let is_virt = crate::host::vdisplay::is_mtt_vdd_target(p);
            let is_any_virtual = crate::host::vdisplay::is_any_virtual_target(p);
            let is_int = !is_any_virtual && is_internal_tech(p.targetInfo.outputTechnology);
            let is_prim = sm.position.x == 0 && sm.position.y == 0;
            let fallback = if is_virt {
                "iPad / Airhand Virtual"
            } else if is_int {
                "Built-in Display"
            } else if is_prim {
                "Primary Display"
            } else {
                "Secondary Display"
            };
            let name = target_friendly_name(p.targetInfo.adapterId, p.targetInfo.id, fallback);
            let box_id = format!("{}:{}:{}", tk.0, tk.1, tk.2);
            if is_any_virtual && !is_virt {
                third_party_virtual_ids.insert(box_id.clone());
            }
            active_boxes.push(DisplayBox {
                id: box_id,
                name,
                x: sm.position.x,
                y: sm.position.y,
                width: sm.width.max(1),
                height: sm.height.max(1),
                primary: is_prim,
                is_virtual: is_virt,
                is_internal: is_int,
                active: true,
            });
        }

        let primary = active_boxes
            .iter()
            .find(|b| b.primary)
            .or_else(|| active_boxes.first())
            .cloned();
        let primary_id = primary.as_ref().map(|b| b.id.clone());

        let virtual_display = active_boxes
            .iter()
            .find(|b| Some(&b.id) != primary_id.as_ref() && b.is_virtual)
            .cloned();
        let virtual_id = virtual_display.as_ref().map(|b| b.id.clone());

        let mut physical_secondary = active_boxes
            .iter()
            .filter(|b| {
                Some(&b.id) != primary_id.as_ref()
                    && !b.is_virtual
                    && !third_party_virtual_ids.contains(&b.id)
            })
            .max_by_key(|b| u8::from(b.is_internal))
            .cloned();

        // 若物理副屏当前处于休眠（仅第二屏幕模式），从 QDC_ALL_PATHS 查出其原生分辨率供界面预览与拖拽预设
        if physical_secondary.is_none()
            && let Some(ref prim) = primary
            && let Some(all_paths) = query_all_paths()
            && let Some(cand) = all_paths
                .iter()
                .filter(|p| {
                    p.targetInfo.targetAvailable.as_bool()
                        && !crate::host::vdisplay::is_any_virtual_target(p)
                        && !active_targets.contains(&target_key(p))
                })
                .max_by_key(|p| u8::from(is_internal_tech(p.targetInfo.outputTechnology)))
        {
            let mut pref = DISPLAYCONFIG_TARGET_PREFERRED_MODE {
                header: DISPLAYCONFIG_DEVICE_INFO_HEADER {
                    r#type: DISPLAYCONFIG_DEVICE_INFO_GET_TARGET_PREFERRED_MODE,
                    size: std::mem::size_of::<DISPLAYCONFIG_TARGET_PREFERRED_MODE>() as u32,
                    adapterId: cand.targetInfo.adapterId,
                    id: cand.targetInfo.id,
                },
                ..Default::default()
            };
            let got_pref = unsafe { DisplayConfigGetDeviceInfo(&mut pref.header) } == 0
                && pref.width >= 640
                && pref.height >= 480;
            let pw = if got_pref { pref.width } else { 1920 };
            let ph = if got_pref { pref.height } else { 1080 };
            let prim_rect = ScreenRect::new(
                prim.x,
                prim.y,
                prim.x + prim.width as i32,
                prim.y + prim.height as i32,
            );
            let other_rects: Vec<ScreenRect> = active_boxes
                .iter()
                .filter(|b| Some(&b.id) != primary_id.as_ref())
                .map(|b| ScreenRect::new(b.x, b.y, b.x + b.width as i32, b.y + b.height as i32))
                .collect();
            let (sx, sy) = compute_placement_origin(prim_rect, &other_rects, pw, ph, sec_p);
            let tk = target_key(cand);
            let is_int = is_internal_tech(cand.targetInfo.outputTechnology);
            let name = target_friendly_name(
                cand.targetInfo.adapterId,
                cand.targetInfo.id,
                if is_int {
                    "Built-in Display"
                } else {
                    "Secondary Display"
                },
            );
            physical_secondary = Some(DisplayBox {
                id: format!("{}:{}:{}", tk.0, tk.1, tk.2),
                name,
                x: sx,
                y: sy,
                width: pw,
                height: ph,
                primary: false,
                is_virtual: false,
                is_internal: is_int,
                active: false,
            });
        }

        let phys_sec_id = physical_secondary.as_ref().map(|b| b.id.clone());
        let others = active_boxes
            .into_iter()
            .filter(|b| {
                Some(&b.id) != primary_id.as_ref()
                    && Some(&b.id) != phys_sec_id.as_ref()
                    && Some(&b.id) != virtual_id.as_ref()
            })
            .collect();

        DisplayArrangementInfo {
            primary,
            can_reposition_secondary: physical_secondary.is_some(),
            physical_secondary,
            virtual_display,
            others,
            secondary_placement: sec_p,
            ipad_placement: ipad_p,
            can_reposition_ipad: crate::host::vdisplay::is_supported(),
            match_primary_dpi: crate::config::is_match_primary_dpi_enabled(),
        }
    }

    pub fn apply_secondary_placement(placement: RelativePlacement) -> bool {
        let Some(mut active) = snapshot_active() else {
            return false;
        };
        let primary_src_idx = active
            .modes
            .iter()
            .enumerate()
            .find(|(_, m)| {
                m.infoType == DISPLAYCONFIG_MODE_INFO_TYPE_SOURCE && {
                    let pos = unsafe { m.Anonymous.sourceMode.position };
                    pos.x == 0 && pos.y == 0
                }
            })
            .map(|(i, _)| i);
        let Some(primary_src_idx) = primary_src_idx else {
            return false;
        };

        let target_path = active
            .paths
            .iter()
            .filter(|p| {
                !crate::host::vdisplay::is_any_virtual_target(p)
                    && (unsafe { p.sourceInfo.Anonymous.modeInfoIdx } as usize) != primary_src_idx
            })
            .max_by_key(|p| u8::from(is_internal_tech(p.targetInfo.outputTechnology)))
            .copied();
        let Some(target_path) = target_path else {
            return false;
        };
        let target_src_idx = unsafe { target_path.sourceInfo.Anonymous.modeInfoIdx } as usize;
        let Some(target_mode) = active
            .modes
            .get(target_src_idx)
            .filter(|m| m.infoType == DISPLAYCONFIG_MODE_INFO_TYPE_SOURCE)
        else {
            return false;
        };
        let (sw, sh, cur_pos) = unsafe {
            let sm = target_mode.Anonymous.sourceMode;
            (sm.width.max(640), sm.height.max(480), sm.position)
        };
        let prim_rect = unsafe {
            let sm = active.modes[primary_src_idx].Anonymous.sourceMode;
            ScreenRect::new(
                sm.position.x,
                sm.position.y,
                sm.position.x + (sm.width as i32).max(640),
                sm.position.y + (sm.height as i32).max(480),
            )
        };
        let mut other_rects = Vec::new();
        for (i, m) in active.modes.iter().enumerate() {
            if i != primary_src_idx
                && i != target_src_idx
                && m.infoType == DISPLAYCONFIG_MODE_INFO_TYPE_SOURCE
            {
                let sm = unsafe { m.Anonymous.sourceMode };
                let r = ScreenRect::new(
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
        let (nx, ny) = compute_placement_origin(prim_rect, &other_rects, sw, sh, placement);
        if cur_pos.x == nx && cur_pos.y == ny {
            return true;
        }
        active.modes[target_src_idx].Anonymous.sourceMode.position = POINTL { x: nx, y: ny };
        let rc = unsafe {
            SetDisplayConfig(
                Some(&active.paths),
                Some(&active.modes),
                SDC_APPLY | SDC_USE_SUPPLIED_DISPLAY_CONFIG | SDC_ALLOW_CHANGES,
            )
        };
        if rc == 0 {
            info!(nx, ny, "repositioned active Windows secondary display");
            true
        } else {
            warn!(rc, "failed to reposition active Windows secondary display");
            false
        }
    }

    fn count_available_targets() -> usize {
        unsafe {
            let mut n_paths = 0u32;
            let mut n_modes = 0u32;
            if GetDisplayConfigBufferSizes(QDC_ALL_PATHS, &mut n_paths, &mut n_modes)
                != WIN32_ERROR(0)
                || n_paths == 0
            {
                return 0;
            }
            let mut paths = vec![DISPLAYCONFIG_PATH_INFO::default(); n_paths as usize];
            let mut modes = vec![DISPLAYCONFIG_MODE_INFO::default(); n_modes as usize];
            if QueryDisplayConfig(
                QDC_ALL_PATHS,
                &mut n_paths,
                paths.as_mut_ptr(),
                &mut n_modes,
                modes.as_mut_ptr(),
                None,
            ) != WIN32_ERROR(0)
            {
                return 0;
            }
            paths.truncate(n_paths as usize);
            let mut targets = HashSet::new();
            for p in &paths {
                if p.targetInfo.targetAvailable.as_bool() {
                    let key = (
                        p.targetInfo.adapterId.HighPart,
                        p.targetInfo.adapterId.LowPart,
                        p.targetInfo.id,
                    );
                    targets.insert(key);
                }
            }
            targets.len()
        }
    }

    fn snapshot_active() -> Option<SavedTopology> {
        unsafe {
            let mut n_paths = 0u32;
            let mut n_modes = 0u32;
            if GetDisplayConfigBufferSizes(QDC_ONLY_ACTIVE_PATHS, &mut n_paths, &mut n_modes)
                != WIN32_ERROR(0)
                || n_paths == 0
            {
                return None;
            }
            let mut paths = vec![DISPLAYCONFIG_PATH_INFO::default(); n_paths as usize];
            let mut modes = vec![DISPLAYCONFIG_MODE_INFO::default(); n_modes as usize];
            if QueryDisplayConfig(
                QDC_ONLY_ACTIVE_PATHS,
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
            Some(SavedTopology { paths, modes })
        }
    }

    fn find_primary_target_key(topo: &SavedTopology) -> Option<(i32, u32, u32)> {
        for p in &topo.paths {
            let idx = unsafe { p.sourceInfo.Anonymous.modeInfoIdx } as usize;
            if let Some(m) = topo.modes.get(idx)
                && m.infoType == DISPLAYCONFIG_MODE_INFO_TYPE_SOURCE
            {
                let pos = unsafe { m.Anonymous.sourceMode.position };
                if pos.x == 0 && pos.y == 0 {
                    return Some((
                        p.targetInfo.adapterId.HighPart,
                        p.targetInfo.adapterId.LowPart,
                        p.targetInfo.id,
                    ));
                }
            }
        }
        topo.paths.first().map(|p| {
            (
                p.targetInfo.adapterId.HighPart,
                p.targetInfo.adapterId.LowPart,
                p.targetInfo.id,
            )
        })
    }

    /// 当 `SDC_TOPOLOGY_EXTEND` 默认把刚点亮的笔记本内屏抢成 `(0,0)` 主屏时，立即把用户原先正在使用的外接屏恢复为 `(0,0)` 主屏，
    /// 并按用户设定的相对排布方位摆放新点亮的副屏，同时记录被唤醒的目标标识供无损还原。
    fn lock_original_target_as_primary(
        orig_key: TargetKey,
        before_targets: &HashSet<TargetKey>,
        placement: RelativePlacement,
    ) {
        let Some(mut ext) = snapshot_active() else {
            return;
        };
        let Some(orig_path) = ext.paths.iter().find(|p| target_key(p) == orig_key) else {
            return;
        };
        let orig_src_idx = unsafe { orig_path.sourceInfo.Anonymous.modeInfoIdx } as usize;
        let Some(orig_mode) = ext.modes.get(orig_src_idx) else {
            return;
        };
        if orig_mode.infoType != DISPLAYCONFIG_MODE_INFO_TYPE_SOURCE {
            return;
        }
        let orig_w = (unsafe { orig_mode.Anonymous.sourceMode.width } as i32).max(640);
        let orig_h = (unsafe { orig_mode.Anonymous.sourceMode.height } as i32).max(480);
        let orig_pos = unsafe { orig_mode.Anonymous.sourceMode.position };

        // 记录本次新唤醒的物理副屏目标（排除虚拟屏），供 restore_saved 精准摘除；仅对新唤醒副屏应用 secondary_placement
        let woken_path = ext
            .paths
            .iter()
            .find(|p| {
                !before_targets.contains(&target_key(p))
                    && !crate::host::vdisplay::is_any_virtual_target(p)
            })
            .copied();
        let woken_src_idx = woken_path.map(|p| unsafe { p.sourceInfo.Anonymous.modeInfoIdx } as usize);
        if let Some(p) = woken_path {
            let mut guard = WOKEN_TARGET.lock().unwrap();
            if guard.is_none() {
                *guard = Some(target_key(&p));
            }
        }

        // 先按原主屏的偏移量平移所有既有多屏，保持原主屏在 (0,0) 且保留既有虚拟屏/第三屏相对位置
        if orig_pos.x != 0 || orig_pos.y != 0 {
            for mode in &mut ext.modes {
                if mode.infoType == DISPLAYCONFIG_MODE_INFO_TYPE_SOURCE {
                    unsafe {
                        mode.Anonymous.sourceMode.position.x -= orig_pos.x;
                        mode.Anonymous.sourceMode.position.y -= orig_pos.y;
                    }
                }
            }
        }
        ext.modes[orig_src_idx].Anonymous.sourceMode.position = POINTL { x: 0, y: 0 };

        let prim_rect = ScreenRect::new(0, 0, orig_w, orig_h);
        let mut existing_others = Vec::new();
        for (idx, mode) in ext.modes.iter().enumerate() {
            if idx != orig_src_idx
                && Some(idx) != woken_src_idx
                && mode.infoType == DISPLAYCONFIG_MODE_INFO_TYPE_SOURCE
            {
                let sm = unsafe { mode.Anonymous.sourceMode };
                let r = ScreenRect::new(
                    sm.position.x,
                    sm.position.y,
                    sm.position.x + (sm.width as i32).max(640),
                    sm.position.y + (sm.height as i32).max(480),
                );
                if r.is_valid() {
                    existing_others.push(r);
                }
            }
        }
        if let Some(w_idx) = woken_src_idx
            && let Some(mode) = ext.modes.get_mut(w_idx)
            && mode.infoType == DISPLAYCONFIG_MODE_INFO_TYPE_SOURCE
        {
            let w = unsafe { mode.Anonymous.sourceMode.width }.max(640);
            let h = unsafe { mode.Anonymous.sourceMode.height }.max(480);
            let (nx, ny) =
                compute_placement_origin(prim_rect, &existing_others, w, h, placement);
            mode.Anonymous.sourceMode.position = POINTL { x: nx, y: ny };
        }
        let fix_rc = unsafe {
            SetDisplayConfig(
                Some(&ext.paths),
                Some(&ext.modes),
                SDC_APPLY | SDC_USE_SUPPLIED_DISPLAY_CONFIG | SDC_ALLOW_CHANGES,
            )
        };
        if fix_rc == 0 {
            info!("preserved original external display as (0,0) primary and placed woken laptop screen per placement");
        } else {
            warn!(fix_rc, "failed to re-pin original external display as (0,0) primary");
        }
    }

    /// 单次原子拓扑扩展：原封不动保留用户当前外接大屏的活跃 `VidPn` 路径、`(0, 0)` 主屏坐标与刷新率时序，
    /// 直接从 `QDC_ALL_PATHS` 挑选未激活的物理副屏（优先笔记本内置 eDP 面板），查询其原生首选分辨率与时序后
    /// 一次性按 `placement` 摆放到位并单次 `SetDisplayConfig` 提交，彻底消除主副屏互抢与二次黑屏。
    fn try_atomic_single_pass_extend(
        orig_snap: &SavedTopology,
        placement: RelativePlacement,
    ) -> Option<TargetKey> {
        unsafe {
            let mut n_paths = 0u32;
            let mut n_modes = 0u32;
            if GetDisplayConfigBufferSizes(QDC_ALL_PATHS, &mut n_paths, &mut n_modes)
                != WIN32_ERROR(0)
                || n_paths == 0
            {
                return None;
            }
            let mut all_paths = vec![DISPLAYCONFIG_PATH_INFO::default(); n_paths as usize];
            let mut all_modes = vec![DISPLAYCONFIG_MODE_INFO::default(); n_modes as usize];
            if QueryDisplayConfig(
                QDC_ALL_PATHS,
                &mut n_paths,
                all_paths.as_mut_ptr(),
                &mut n_modes,
                all_modes.as_mut_ptr(),
                None,
            ) != WIN32_ERROR(0)
            {
                return None;
            }
            all_paths.truncate(n_paths as usize);

            let active_targets: HashSet<TargetKey> =
                orig_snap.paths.iter().map(target_key).collect();
            let used_sources: HashSet<(i32, u32, u32)> = orig_snap
                .paths
                .iter()
                .map(|p| {
                    (
                        p.sourceInfo.adapterId.HighPart,
                        p.sourceInfo.adapterId.LowPart,
                        p.sourceInfo.id,
                    )
                })
                .collect();

            let prim_idx = orig_snap
                .modes
                .iter()
                .enumerate()
                .find(|(_, m)| {
                    m.infoType == DISPLAYCONFIG_MODE_INFO_TYPE_SOURCE && {
                        let pos = m.Anonymous.sourceMode.position;
                        pos.x == 0 && pos.y == 0
                    }
                })
                .or_else(|| {
                    orig_snap
                        .modes
                        .iter()
                        .enumerate()
                        .find(|(_, m)| m.infoType == DISPLAYCONFIG_MODE_INFO_TYPE_SOURCE)
                })
                .map(|(i, _)| i)?;
            let prim_rect = {
                let sm = orig_snap.modes[prim_idx].Anonymous.sourceMode;
                ScreenRect::new(
                    sm.position.x,
                    sm.position.y,
                    sm.position.x + (sm.width as i32).max(640),
                    sm.position.y + (sm.height as i32).max(480),
                )
            };
            let other_rects: Vec<ScreenRect> = orig_snap
                .modes
                .iter()
                .enumerate()
                .filter(|(i, m)| *i != prim_idx && m.infoType == DISPLAYCONFIG_MODE_INFO_TYPE_SOURCE)
                .map(|(_, m)| {
                    let sm = m.Anonymous.sourceMode;
                    ScreenRect::new(
                        sm.position.x,
                        sm.position.y,
                        sm.position.x + (sm.width as i32).max(640),
                        sm.position.y + (sm.height as i32).max(480),
                    )
                })
                .filter(|r| r.is_valid())
                .collect();

            let candidate = all_paths
                .iter()
                .filter(|p| {
                    p.targetInfo.targetAvailable.as_bool()
                        && !crate::host::vdisplay::is_any_virtual_target(p)
                        && !active_targets.contains(&target_key(p))
                        && !used_sources.contains(&(
                            p.sourceInfo.adapterId.HighPart,
                            p.sourceInfo.adapterId.LowPart,
                            p.sourceInfo.id,
                        ))
                })
                .max_by_key(|p| u8::from(is_internal_tech(p.targetInfo.outputTechnology)))
                .copied();

            let mut new_path = candidate?;
            let woken_key = target_key(&new_path);

            let mut pref = DISPLAYCONFIG_TARGET_PREFERRED_MODE {
                header: DISPLAYCONFIG_DEVICE_INFO_HEADER {
                    r#type: DISPLAYCONFIG_DEVICE_INFO_GET_TARGET_PREFERRED_MODE,
                    size: std::mem::size_of::<DISPLAYCONFIG_TARGET_PREFERRED_MODE>() as u32,
                    adapterId: new_path.targetInfo.adapterId,
                    id: new_path.targetInfo.id,
                },
                ..Default::default()
            };
            let got_pref = DisplayConfigGetDeviceInfo(&mut pref.header) == 0
                && pref.width >= 640
                && pref.height >= 480;
            let pref_w = if got_pref { pref.width } else { 1920 };
            let pref_h = if got_pref { pref.height } else { 1080 };
            let (sx, sy) =
                compute_placement_origin(prim_rect, &other_rects, pref_w, pref_h, placement);

            let mut paths = orig_snap.paths.clone();
            let mut modes = orig_snap.modes.clone();

            let src_mode_idx = modes.len() as u32;
            let mut src_info = DISPLAYCONFIG_MODE_INFO {
                infoType: DISPLAYCONFIG_MODE_INFO_TYPE_SOURCE,
                id: new_path.sourceInfo.id,
                adapterId: new_path.sourceInfo.adapterId,
                ..Default::default()
            };
            src_info.Anonymous.sourceMode = DISPLAYCONFIG_SOURCE_MODE {
                width: pref_w,
                height: pref_h,
                pixelFormat: DISPLAYCONFIG_PIXELFORMAT_32BPP,
                position: POINTL { x: sx, y: sy },
            };
            modes.push(src_info);
            new_path.sourceInfo.Anonymous.modeInfoIdx = src_mode_idx;

            if got_pref {
                let tgt_mode_idx = modes.len() as u32;
                let mut tgt_info = DISPLAYCONFIG_MODE_INFO {
                    infoType: DISPLAYCONFIG_MODE_INFO_TYPE_TARGET,
                    id: new_path.targetInfo.id,
                    adapterId: new_path.targetInfo.adapterId,
                    ..Default::default()
                };
                tgt_info.Anonymous.targetMode = pref.targetMode;
                modes.push(tgt_info);
                new_path.targetInfo.Anonymous.modeInfoIdx = tgt_mode_idx;
            } else {
                new_path.targetInfo.Anonymous.modeInfoIdx = u32::MAX;
                new_path.targetInfo.refreshRate = DISPLAYCONFIG_RATIONAL {
                    Numerator: 0,
                    Denominator: 0,
                };
                new_path.targetInfo.scanLineOrdering = DISPLAYCONFIG_SCANLINE_ORDERING_UNSPECIFIED;
            }
            new_path.targetInfo.rotation = DISPLAYCONFIG_ROTATION_IDENTITY;
            new_path.targetInfo.scaling = DISPLAYCONFIG_SCALING_IDENTITY;
            new_path.flags = PATH_ACTIVE;
            paths.push(new_path);

            let rc = SetDisplayConfig(
                Some(&paths),
                Some(&modes),
                SDC_APPLY | SDC_USE_SUPPLIED_DISPLAY_CONFIG | SDC_ALLOW_CHANGES,
            );
            if rc == 0 {
                info!(
                    width = pref_w,
                    height = pref_h,
                    sx,
                    sy,
                    "woke inactive Windows secondary display in a single atomic SetDisplayConfig pass"
                );
                Some(woken_key)
            } else {
                warn!(rc, "single-pass atomic SetDisplayConfig extend returned non-zero, falling back");
                None
            }
        }
    }

    pub fn wake_secondary_extend() -> bool {
        if count_available_targets() < 2 {
            return false;
        }
        let orig_snap = snapshot_active();
        let orig_primary_key = orig_snap.as_ref().and_then(find_primary_target_key);
        let before_targets: HashSet<TargetKey> = orig_snap
            .as_ref()
            .map(|s| s.paths.iter().map(target_key).collect())
            .unwrap_or_default();
        let placement = crate::placement::secondary_placement();

        if let Some(ref snap) = orig_snap
            && let Some(woken_key) = try_atomic_single_pass_extend(snap, placement)
        {
            let mut guard = WOKEN_TARGET.lock().unwrap();
            if guard.is_none() {
                *guard = Some(woken_key);
            }
            return true;
        }
        let rc = unsafe { SetDisplayConfig(None, None, SDC_TOPOLOGY_EXTEND | SDC_APPLY) };
        if rc == 0 {
            if let Some(key) = orig_primary_key {
                lock_original_target_as_primary(key, &before_targets, placement);
            }
            info!("woke inactive Windows secondary display via fallback SDC_TOPOLOGY_EXTEND");
            true
        } else {
            warn!(rc, "SetDisplayConfig(SDC_TOPOLOGY_EXTEND) failed");
            false
        }
    }

    pub fn ensure_secondary_extended_for_standby() -> bool {
        let Some(active) = snapshot_active() else {
            return false;
        };
        let active_physical = active
            .paths
            .iter()
            .filter(|p| !crate::host::vdisplay::is_any_virtual_target(p))
            .count();
        if active_physical >= 2 {
            return false;
        }
        wake_secondary_extend()
    }

    pub fn has_external_primary_and_internal_secondary() -> bool {
        let Some(active) = snapshot_active() else {
            return false;
        };
        if active.paths.len() < 2 {
            return false;
        }
        let is_internal_tech = |t| {
            t == DISPLAYCONFIG_OUTPUT_TECHNOLOGY_DISPLAYPORT_EMBEDDED
                || t == DISPLAYCONFIG_OUTPUT_TECHNOLOGY_INTERNAL
                || t == DISPLAYCONFIG_OUTPUT_TECHNOLOGY_LVDS
        };
        let mut external_primary = false;
        let mut internal_secondary = false;
        for p in &active.paths {
            let idx = unsafe { p.sourceInfo.Anonymous.modeInfoIdx } as usize;
            let is_origin = active
                .modes
                .get(idx)
                .filter(|m| m.infoType == DISPLAYCONFIG_MODE_INFO_TYPE_SOURCE)
                .is_some_and(|m| {
                    let pos = unsafe { m.Anonymous.sourceMode.position };
                    pos.x == 0 && pos.y == 0
                });
            let internal = is_internal_tech(p.targetInfo.outputTechnology);
            if is_origin {
                if !internal {
                    external_primary = true;
                }
            } else if internal {
                internal_secondary = true;
            }
        }
        external_primary && internal_secondary
    }

    pub fn set_host_internal_only(enable: bool) -> bool {
        if enable {
            if count_available_targets() < 2 {
                return false;
            }
            {
                let mut guard = SAVED_HOST_INTERNAL.lock().unwrap();
                if guard.is_none() {
                    *guard = snapshot_active();
                }
            }
            let rc = unsafe { SetDisplayConfig(None, None, SDC_TOPOLOGY_INTERNAL | SDC_APPLY) };
            if rc == 0 {
                info!("switched Windows host to built-in internal display for cross-screen KVM");
                true
            } else {
                warn!(rc, "SetDisplayConfig(SDC_TOPOLOGY_INTERNAL) failed");
                SAVED_HOST_INTERNAL.lock().unwrap().take();
                false
            }
        } else {
            let Some(saved) = SAVED_HOST_INTERNAL.lock().unwrap().take() else {
                return false;
            };
            let rc = unsafe {
                SetDisplayConfig(
                    Some(&saved.paths),
                    Some(&saved.modes),
                    SDC_APPLY | SDC_USE_SUPPLIED_DISPLAY_CONFIG | SDC_ALLOW_CHANGES,
                )
            };
            if rc == 0 {
                info!("restored Windows host display topology after cross-screen KVM");
                return true;
            }
            warn!(rc, "host display topology restore fell back to SDC_TOPOLOGY_EXTERNAL");
            let fallback =
                unsafe { SetDisplayConfig(None, None, SDC_TOPOLOGY_EXTERNAL | SDC_APPLY) };
            fallback == 0
        }
    }

    /// 精准摘除本次曾自动唤醒的物理副屏目标，而不回放旧快照——确保期间若挂载了 iPad 虚拟副屏不会被连带拔掉
    pub fn restore_saved() -> bool {
        // 先在物理副屏仍处于激活态时还原我们调整过的 DPI 缩放，再将其摘除，确保后续单独开笔记本时恢复原状
        let _ = restore_saved_dpi_overrides();
        let Some(woken_key) = WOKEN_TARGET.lock().unwrap().take() else {
            return false;
        };
        if let Some(cur) = snapshot_active() {
            let kept_raw: Vec<DISPLAYCONFIG_PATH_INFO> = cur
                .paths
                .iter()
                .copied()
                .filter(|p| target_key(p) != woken_key)
                .collect();
            if kept_raw.len() == cur.paths.len() {
                // 目标本就不再活跃，无需重复提交
                return true;
            }
            if !kept_raw.is_empty() {
                let (kept_paths, kept_modes) = compact_paths_and_modes(&kept_raw, &cur.modes);
                let rc = unsafe {
                    SetDisplayConfig(
                        Some(&kept_paths),
                        Some(&kept_modes),
                        SDC_APPLY | SDC_USE_SUPPLIED_DISPLAY_CONFIG | SDC_ALLOW_CHANGES,
                    )
                };
                if rc == 0 {
                    info!("removed woken Windows secondary display while preserving live displays");
                    return true;
                }
                warn!(
                    rc,
                    "targeted secondary display removal failed, falling back to SDC_TOPOLOGY_EXTERNAL"
                );
            }
        }
        let fallback = unsafe { SetDisplayConfig(None, None, SDC_TOPOLOGY_EXTERNAL | SDC_APPLY) };
        fallback == 0
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn maps_ccd_scale_rel_to_percentages_and_clamps_targets() {
        // 典型 4K 屏：推荐 150% (index 2 => min_rel = -2, max_rel = 4 => 300%)
        assert_eq!(ccd_scale_rel_to_pct(-2, 0), Some(150));
        assert_eq!(ccd_scale_rel_to_pct(-2, -2), Some(100));
        assert_eq!(ccd_scale_rel_to_pct(-2, 2), Some(200));

        // 1080p 笔记本屏：推荐 125% (min_rel = -1, max_rel = 2 => 175%)
        assert_eq!(compute_target_scale_rel(-1, 2, 150), Some(1));
        assert_eq!(compute_target_scale_rel(-1, 2, 200), Some(2));
        assert_eq!(compute_target_scale_rel(-1, 2, 100), Some(-1));

        // 异常自定义缩放（min_rel > 0）必须安全拒绝
        assert_eq!(ccd_scale_rel_to_pct(1, 0), None);
        assert_eq!(compute_target_scale_rel(1, 2, 150), None);
    }
}
