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

    let (target, has_secondary) = pick_secondary(&monitors, console_mon.as_ref());
    let Some(target) = target else {
        return Err(Problem::failed("no local monitor detected"));
    };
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

/// 控制台销毁或进程退出时兜底恢复曾自动唤醒的 Windows 副屏拓扑
pub fn restore_on_exit() {
    #[cfg(windows)]
    {
        let _ = win_topo::restore_saved();
        let _ = win_topo::set_host_internal_only(false);
    }
}

/// 被控端（Windows 笔记本）在跨屏键鼠直控期间自动点亮自带内置屏并将桌面切回内置屏，退出或断开时恢复原外接屏拓扑
#[cfg_attr(not(windows), allow(unused_variables))]
pub fn set_host_internal_only(enable: bool) -> bool {
    #[cfg(windows)]
    {
        win_topo::set_host_internal_only(enable)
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
        let _ = window.set_fullscreen(false);
        let _ = window.set_position(PhysicalPosition::new(x, y));
        let _ = window.set_size(PhysicalSize::new(w, h));
    }
    let _ = window.unminimize();
    let _ = window.show();
    let _ = window.set_focus();
    if fullscreen {
        window.set_fullscreen(true).map_err(Problem::failed)?;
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

#[cfg(windows)]
mod win_topo {
    use std::collections::HashSet;
    use std::sync::Mutex;

    use tracing::{info, warn};
    use windows::Win32::Devices::Display::{
        DISPLAYCONFIG_MODE_INFO, DISPLAYCONFIG_MODE_INFO_TYPE_SOURCE, DISPLAYCONFIG_PATH_INFO,
        GetDisplayConfigBufferSizes, QDC_ALL_PATHS, QDC_ONLY_ACTIVE_PATHS, QueryDisplayConfig,
        SDC_ALLOW_CHANGES, SDC_APPLY, SDC_TOPOLOGY_EXTEND, SDC_TOPOLOGY_EXTERNAL,
        SDC_TOPOLOGY_INTERNAL, SDC_USE_SUPPLIED_DISPLAY_CONFIG, SetDisplayConfig,
    };
    use windows::Win32::Foundation::{POINTL, WIN32_ERROR};

    struct SavedTopology {
        paths: Vec<DISPLAYCONFIG_PATH_INFO>,
        modes: Vec<DISPLAYCONFIG_MODE_INFO>,
    }

    static SAVED: Mutex<Option<SavedTopology>> = Mutex::new(None);
    static SAVED_HOST_INTERNAL: Mutex<Option<SavedTopology>> = Mutex::new(None);

    pub fn has_saved_borrow() -> bool {
        SAVED.lock().unwrap().is_some()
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
    /// 并将新点亮的笔记本屏排列到外接大屏右侧，保证外接大屏上的任务栏、桌面图标与窗口纹丝不动。
    fn lock_original_target_as_primary(orig_key: (i32, u32, u32)) {
        let Some(mut ext) = snapshot_active() else {
            return;
        };
        let Some(orig_path) = ext.paths.iter().find(|p| {
            (
                p.targetInfo.adapterId.HighPart,
                p.targetInfo.adapterId.LowPart,
                p.targetInfo.id,
            ) == orig_key
        }) else {
            return;
        };
        let orig_src_idx = unsafe { orig_path.sourceInfo.Anonymous.modeInfoIdx } as usize;
        let Some(orig_mode) = ext.modes.get(orig_src_idx) else {
            return;
        };
        if orig_mode.infoType != DISPLAYCONFIG_MODE_INFO_TYPE_SOURCE {
            return;
        }
        let orig_pos = unsafe { orig_mode.Anonymous.sourceMode.position };
        let orig_w = (unsafe { orig_mode.Anonymous.sourceMode.width } as i32).max(640);
        if orig_pos.x == 0 && orig_pos.y == 0 {
            return;
        }
        unsafe {
            ext.modes[orig_src_idx].Anonymous.sourceMode.position = POINTL { x: 0, y: 0 };
        }
        let mut next_x = orig_w;
        for (idx, mode) in ext.modes.iter_mut().enumerate() {
            if idx != orig_src_idx && mode.infoType == DISPLAYCONFIG_MODE_INFO_TYPE_SOURCE {
                let w = (unsafe { mode.Anonymous.sourceMode.width } as i32).max(640);
                unsafe {
                    mode.Anonymous.sourceMode.position = POINTL { x: next_x, y: 0 };
                }
                next_x += w;
            }
        }
        let fix_rc = unsafe {
            SetDisplayConfig(
                Some(&ext.paths),
                Some(&ext.modes),
                SDC_APPLY | SDC_USE_SUPPLIED_DISPLAY_CONFIG | SDC_ALLOW_CHANGES,
            )
        };
        if fix_rc == 0 {
            info!("preserved original external display as (0,0) primary and placed woken laptop screen on the right");
        } else {
            warn!(fix_rc, "failed to re-pin original external display as (0,0) primary");
        }
    }

    pub fn wake_secondary_extend() -> bool {
        if count_available_targets() < 2 {
            return false;
        }
        let orig_snap = snapshot_active();
        let orig_primary_key = orig_snap.as_ref().and_then(find_primary_target_key);
        {
            let mut guard = SAVED.lock().unwrap();
            if guard.is_none() {
                *guard = orig_snap;
            }
        }
        let rc = unsafe { SetDisplayConfig(None, None, SDC_TOPOLOGY_EXTEND | SDC_APPLY) };
        if rc == 0 {
            if let Some(key) = orig_primary_key {
                lock_original_target_as_primary(key);
            }
            info!("woke inactive Windows secondary display via SDC_TOPOLOGY_EXTEND");
            true
        } else {
            warn!(rc, "SetDisplayConfig(SDC_TOPOLOGY_EXTEND) failed");
            SAVED.lock().unwrap().take();
            false
        }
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

    pub fn restore_saved() -> bool {
        let Some(saved) = SAVED.lock().unwrap().take() else {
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
            info!("restored previous Windows display topology");
            return true;
        }
        warn!(
            rc,
            "exact display topology restore failed, falling back to SDC_TOPOLOGY_EXTERNAL"
        );
        let fallback = unsafe { SetDisplayConfig(None, None, SDC_TOPOLOGY_EXTERNAL | SDC_APPLY) };
        fallback == 0
    }
}
