//! macOS 窗口列表过滤、AppKit / Z 序命中测试与活跃状态判定。

use std::time::Duration;

use airhand_proto::session::ApplicationState;
use objc2::MainThreadMarker;
use objc2::rc::autoreleasepool;
use objc2_app_kit::NSWindow;
use objc2_core_foundation::CGPoint;

use super::Window;
use super::geometry::{
    CgWindowInfo, LogicalRect, MIN_INDEPENDENT_CHILD_HEIGHT, MIN_INDEPENDENT_CHILD_WIDTH,
    MIN_WINDOW_HEIGHT, MIN_WINDOW_WIDTH, cg_to_cocoa_point, primary_display_height,
};
use super::popup_scope::GroupWindow;

const EXCLUDED_OWNERS: &[&str] = &[
    "Dock",
    "WindowServer",
    "Window Server",
    "SystemUIServer",
    "ControlCenter",
    "Control Center",
    "NotificationCenter",
    "Notification Center",
    "Spotlight",
    "loginwindow",
    "TextInputMenuAgent",
    "TextInputSwitcher",
    "SCIM",
    "TCIM",
    "TrackpadIM",
    "PressAndHold",
    "CursorUIViewService",
    "Wallpaper",
    "WindowManager",
    "UniversalControl",
    "ScreenCaptureKit",
];

/// 系统级被动/输入法/合成器透明覆盖层：无论处于哪个 layer 都不应遮挡目标窗口的活跃判定或点击命中。
const PASSIVE_OVERLAY_OWNERS: &[&str] = &[
    "WindowServer",
    "Window Server",
    "TextInputMenuAgent",
    "TextInputSwitcher",
    "SCIM",
    "TCIM",
    "TrackpadIM",
    "PressAndHold",
    "CursorUIViewService",
    "Wallpaper",
    "WindowManager",
    "UniversalControl",
    "ScreenCaptureKit",
];

/// `belowWindowWithWindowNumber` 穿透 Airhand 自有非交互覆盖层的最大步进次数。
const MAX_HIT_TEST_STEPS: usize = 8;
/// 在后台注入/枚举线程向主线程派发 AppKit 命中测试的超时上限（超时则平滑回退 Z 序判定，绝不死锁）。
const HIT_TEST_MAIN_THREAD_TIMEOUT: Duration = Duration::from_millis(50);

pub(super) fn is_excluded_owner(owner: &str) -> bool {
    let trimmed = owner.trim();
    EXCLUDED_OWNERS
        .iter()
        .any(|&ex| trimmed.eq_ignore_ascii_case(ex))
}

pub(super) fn is_tiny_window(w: &CgWindowInfo) -> bool {
    w.bounds.w < MIN_WINDOW_WIDTH || w.bounds.h < MIN_WINDOW_HEIGHT
}

pub(super) fn is_auxiliary_same_pid_window(w: &CgWindowInfo) -> bool {
    w.bounds.w < MIN_INDEPENDENT_CHILD_WIDTH
        || w.bounds.h < MIN_INDEPENDENT_CHILD_HEIGHT
        || w.name.trim().is_empty()
}

pub(super) fn is_listable_window(w: &CgWindowInfo, self_pid: u32) -> bool {
    w.window_id != 0
        && w.pid != 0
        && w.pid != self_pid
        && w.layer == 0
        && w.alpha > 0.0
        && !is_tiny_window(w)
        && !is_excluded_owner(&w.owner)
}

pub(super) fn is_non_interactive_system_overlay(w: &CgWindowInfo) -> bool {
    let trimmed = w.owner.trim();
    if PASSIVE_OVERLAY_OWNERS
        .iter()
        .any(|&ex| trimmed.eq_ignore_ascii_case(ex))
    {
        return true;
    }
    // Dock / Control Center / Notification Center / SystemUIServer / Spotlight 在 layer == 0 的占位窗不视为遮挡；
    // 其高层交互弹层（如 Spotlight、菜单栏下拉、通知横幅等）仍视为遮挡层防止误点穿。
    w.layer == 0 && is_excluded_owner(&w.owner)
}

/// 属于本进程且不是正常交互主窗/独立窗的覆盖层（如标注浮层、隐私遮罩、无标题辅助层等）。
/// 若 AppKit 命中到 Airhand 的正常交互窗口（`layer == 0` 且有标题、正常尺寸），则不应穿透点击。
pub(super) fn is_airhand_overlay_window(w: &CgWindowInfo, self_pid: u32) -> bool {
    w.pid == self_pid && (w.layer != 0 || w.name.trim().is_empty() || is_tiny_window(w))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum AppKitHit {
    /// 首次查询返回 `<= 0`（如无头/测试进程未初始化 `NSApplication` 或点在所有屏幕之外），需回退 Z 序判断。
    Unavailable,
    /// 已穿透至少一个覆盖层但下方无任何可交互窗口，或步进耗尽。
    None,
    /// 命中的真实可交互窗口号。
    Window(u32),
}

pub(super) fn step_appkit_hit_test(
    self_overlay_ids: &[u32],
    mut query_hit: impl FnMut(isize) -> isize,
) -> AppKitHit {
    let mut below: isize = 0;
    for step in 0..MAX_HIT_TEST_STEPS {
        let hit = query_hit(below);
        if hit <= 0 {
            return if step == 0 {
                AppKitHit::Unavailable
            } else {
                AppKitHit::None
            };
        }
        let hit_wid = hit as u32;
        if self_overlay_ids.contains(&hit_wid) {
            if hit == below {
                return AppKitHit::None;
            }
            below = hit;
            continue;
        }
        return AppKitHit::Window(hit_wid);
    }
    AppKitHit::None
}

fn resolve_group_appkit_hit_result(
    hit: AppKitHit,
    windows_front_to_back: &[CgWindowInfo],
    expected: GroupWindow,
    presented_group: &[GroupWindow],
    self_pid: u32,
    pt: CGPoint,
) -> bool {
    if !expected.bounds.contains(pt) {
        return false;
    }
    match hit {
        AppKitHit::Unavailable => z_order_group_hit_test(
            windows_front_to_back,
            expected,
            presented_group,
            self_pid,
            pt,
        ),
        AppKitHit::None => false,
        AppKitHit::Window(hit_wid) => {
            if hit_wid == expected.id {
                return true;
            }
            let Some(hit_win) = windows_front_to_back
                .iter()
                .find(|w| w.window_id == hit_wid)
            else {
                return false;
            };
            // Allow tiny (< MIN_WINDOW) internal sub-surfaces belonging to the exact same PID as `expected`
            // (e.g. AppKit remote titlebar widget sub-views), while blocking any unpresented popup/child
            // or foreign window so unseen surfaces cannot be clicked before they render in `Presented`.
            hit_win.pid == expected.pid
                && !presented_group.iter().any(|g| g.id == hit_wid)
                && is_tiny_window(hit_win)
                && expected.bounds.contains(pt)
        }
    }
}

pub(super) fn appkit_group_hit_test(
    windows_front_to_back: &[CgWindowInfo],
    expected: GroupWindow,
    presented_group: &[GroupWindow],
    self_pid: u32,
    pt: CGPoint,
) -> bool {
    if !expected.bounds.contains(pt) {
        return false;
    }
    let Some(cocoa_pt) = cg_to_cocoa_point(pt, primary_display_height()) else {
        return z_order_group_hit_test(
            windows_front_to_back,
            expected,
            presented_group,
            self_pid,
            pt,
        );
    };
    let self_overlay_ids: Vec<u32> = windows_front_to_back
        .iter()
        .filter(|w| is_airhand_overlay_window(w, self_pid))
        .map(|w| w.window_id)
        .collect();
    if let Some(hit) = run_on_main_for_hit_test(move |mtm| {
        step_appkit_hit_test(&self_overlay_ids, |below| {
            NSWindow::windowNumberAtPoint_belowWindowWithWindowNumber(cocoa_pt, below, mtm)
        })
    }) {
        return resolve_group_appkit_hit_result(
            hit,
            windows_front_to_back,
            expected,
            presented_group,
            self_pid,
            pt,
        );
    }
    z_order_group_hit_test(
        windows_front_to_back,
        expected,
        presented_group,
        self_pid,
        pt,
    )
}

pub(super) fn z_order_group_hit_test(
    windows_front_to_back: &[CgWindowInfo],
    expected: GroupWindow,
    presented_group: &[GroupWindow],
    self_pid: u32,
    pt: CGPoint,
) -> bool {
    for w in windows_front_to_back {
        if w.pid == self_pid || w.alpha <= 0.0 || w.layer < 0 {
            continue;
        }
        if !w.bounds.contains(pt) {
            continue;
        }
        if w.window_id == expected.id && w.pid == expected.pid {
            return true;
        }
        if is_non_interactive_system_overlay(w) {
            continue;
        }
        if is_tiny_window(w) && !presented_group.iter().any(|g| g.id == w.window_id) {
            continue;
        }
        return false;
    }
    false
}

/// Group-aware active state classification for multi-window composition (`组合显示`):
/// returns `ApplicationState::Active` when the frontmost application belongs to the app/bundle
/// (`app_is_frontmost`) and no foreign standard window or unadopted sibling window occludes above
/// the frontmost window of `group`.
#[allow(clippy::too_many_arguments)]
pub(super) fn classify_group_active_state(
    on_screen_front_to_back: &[CgWindowInfo],
    group: &[GroupWindow],
    session_peers: &[Window],
    capture_rect: LogicalRect,
    root_pid: u32,
    self_pid: u32,
    frontmost_pid: Option<u32>,
    app_is_frontmost: bool,
    ax_confirmed_active: bool,
) -> ApplicationState {
    if frontmost_pid.is_some() && !app_is_frontmost {
        return ApplicationState::Inactive;
    }
    let is_group_member = |w: &CgWindowInfo| {
        group.iter().any(|g| g.id == w.window_id && g.pid == w.pid)
            || session_peers
                .iter()
                .any(|p| p.window_id == w.window_id && p.pid == w.pid)
    };
    for w in on_screen_front_to_back {
        if is_group_member(w) {
            return ApplicationState::Active;
        }
        if w.pid == self_pid
            || w.alpha <= 0.0
            || w.layer != 0
            || is_excluded_owner(&w.owner)
            || is_tiny_window(w)
        {
            continue;
        }
        if app_is_frontmost && w.bounds.intersection_area(capture_rect) == 0.0 {
            continue;
        }
        if w.pid != root_pid
            && !group.iter().any(|g| g.pid == w.pid)
            && !session_peers.iter().any(|p| p.pid == w.pid)
        {
            return ApplicationState::Inactive;
        }
        if app_is_frontmost && (ax_confirmed_active || is_auxiliary_same_pid_window(w)) {
            continue;
        }
        return ApplicationState::Inactive;
    }
    ApplicationState::Inactive
}

#[cfg(test)]
fn resolve_appkit_hit_result(
    hit: AppKitHit,
    windows_front_to_back: &[CgWindowInfo],
    target_wid: u32,
    target_pid: u32,
    target_bounds: LogicalRect,
    self_pid: u32,
    pt: CGPoint,
) -> bool {
    if !target_bounds.contains(pt) {
        return false;
    }
    match hit {
        AppKitHit::Unavailable => {
            z_order_hit_test(windows_front_to_back, target_wid, target_pid, self_pid, pt)
        }
        AppKitHit::None => false,
        AppKitHit::Window(hit_wid) => {
            if hit_wid == target_wid {
                return true;
            }
            let Some(hit_win) = windows_front_to_back
                .iter()
                .find(|w| w.window_id == hit_wid)
            else {
                return false;
            };
            if hit_win.pid == target_pid {
                // 目标应用的弹出菜单、Sheet、Popover 或无独立标题附属表面（而非独立命名兄弟文档窗）
                let is_child_overlay = hit_win.layer > 0 || is_auxiliary_same_pid_window(hit_win);
                return is_child_overlay && target_bounds.contains(pt);
            }
            false
        }
    }
}

/// 使用公开 AppKit `NSWindow::windowNumberAtPoint_belowWindowWithWindowNumber` 的语义解析坐标命中：
/// * 首次命中 `<= 0` 时回退到 `z_order_hit_test`；
/// * 命中 `target_wid` 本人直接放行；
/// * 命中本进程非交互覆盖层（如标注/隐私遮罩）时 via `belowWindowWithWindowNumber` 向下步进（最多 8 次）；
/// * 命中目标同进程的菜单/Sheet/Popover/附属表面（非独立命名兄弟窗）且 `target_bounds.contains(pt)` 时放行；
/// * 其余（其他进程交互窗、Menubar/Dock/Spotlight、本进程正常交互窗、同进程独立命名兄弟窗）一律拒绝。
#[cfg(test)]
fn resolve_hit_test(
    windows_front_to_back: &[CgWindowInfo],
    target_wid: u32,
    target_pid: u32,
    target_bounds: LogicalRect,
    self_pid: u32,
    pt: CGPoint,
    query_hit: impl FnMut(isize) -> isize,
) -> bool {
    if !target_bounds.contains(pt) {
        return false;
    }
    let self_overlay_ids: Vec<u32> = windows_front_to_back
        .iter()
        .filter(|w| is_airhand_overlay_window(w, self_pid))
        .map(|w| w.window_id)
        .collect();
    let hit = step_appkit_hit_test(&self_overlay_ids, query_hit);
    resolve_appkit_hit_result(
        hit,
        windows_front_to_back,
        target_wid,
        target_pid,
        target_bounds,
        self_pid,
        pt,
    )
}

pub(super) fn run_on_main_for_hit_test<T: Send + 'static>(
    f: impl FnOnce(MainThreadMarker) -> T + Send + 'static,
) -> Option<T> {
    if let Some(mtm) = MainThreadMarker::new() {
        return Some(autoreleasepool(|_| f(mtm)));
    }
    let app = crate::host::privacy::macos::app_handle_clone()?;
    let (tx, rx) = std::sync::mpsc::sync_channel::<Option<T>>(1);
    if app
        .run_on_main_thread(move || {
            let res = MainThreadMarker::new().map(|mtm| autoreleasepool(|_| f(mtm)));
            let _ = tx.send(res);
        })
        .is_err()
    {
        return None;
    }
    rx.recv_timeout(HIT_TEST_MAIN_THREAD_TIMEOUT).ok().flatten()
}

/// 判定列表中的无标题 `layer == 0` 候选窗口是否为非交互点击穿透覆盖层（如飞书 `WatermarkWidget`）：
/// * 若 AppKit 在其内部采样点（中点或左上四分点）命中了该窗口本身，则确认其可交互并保留；
/// * 若 AppKit 在两个采样点均穿透到 Z 序位于其**后方**的其他窗口，则确认为点击穿透浮层并过滤；
/// * 若 AppKit 不可用/返回 0，则检查其 Z 序后方是否存在同进程、有标题且矩形几乎重合的标准窗口，
///   且辅助功能未将该无标题窗口标记为 `AXStandardWindow` 时过滤，同时保留合法的单窗无标题应用。
pub(super) fn is_non_interactive_untitled_overlay(
    on_screen: &[CgWindowInfo],
    resolved_titles: &[&str],
    idx: usize,
    self_pid: u32,
    sample_hits: Option<(isize, isize)>,
    mut is_ax_standard_window: impl FnMut(&CgWindowInfo) -> Option<bool>,
) -> bool {
    let w = &on_screen[idx];
    if !resolved_titles[idx].trim().is_empty() {
        return false;
    }
    if let Some((hit_center, hit_quarter)) = sample_hits {
        let wid = w.window_id as isize;
        if hit_center == wid || hit_quarter == wid {
            return false;
        }
        let hit_is_behind = |hit: isize| -> bool {
            hit > 0
                && on_screen
                    .iter()
                    .position(|other| other.window_id == hit as u32)
                    .is_some_and(|pos| pos > idx)
        };
        if hit_is_behind(hit_center) && hit_is_behind(hit_quarter) {
            return true;
        }
    }
    let w_area = w.bounds.w * w.bounds.h;
    if w_area <= 0.0 {
        return false;
    }
    let covers_titled_same_pid_sibling = on_screen.iter().enumerate().skip(idx + 1).any(|(j, other)| {
        other.pid == w.pid
            && other.window_id != w.window_id
            && is_listable_window(other, self_pid)
            && !resolved_titles[j].trim().is_empty()
            && w.bounds.intersection_area(other.bounds) >= 0.9 * w_area
    });
    if !covers_titled_same_pid_sibling {
        return false;
    }
    // 仅当存在同进程重合有标题主窗时才询问 AXSubrole，确认不是标准文档窗则过滤。
    is_ax_standard_window(w) != Some(true)
}

/// 前到后 Z 序遮挡命中测试（AppKit 不可用时的兜底回退）：
/// * 忽略本进程（Airhand 标注/隐私遮罩）窗口、`layer < 0` 桌面底层、`alpha <= 0` 透明占位及非交互高层系统覆盖；
/// * 若覆盖 `pt` 的最顶层交互窗口是 `target_wid`，返回 `true`；
/// * 若最顶层覆盖 `pt` 的是紧邻 `target_wid` 上方的同进程子面板/Sheet/Popover（`layer > 0`，或紧挨着目标且无独立标题的附属层）
///   且 `target_wid` 位于其下方并覆盖 `pt`，同样允许点击；
/// * 若被其他进程窗口或同进程的独立命名兄弟窗口遮挡，返回 `false` 防止点穿。
#[cfg(test)]
pub(super) fn z_order_hit_test(
    windows_front_to_back: &[CgWindowInfo],
    target_wid: u32,
    target_pid: u32,
    self_pid: u32,
    pt: CGPoint,
) -> bool {
    for w in windows_front_to_back {
        if w.pid == self_pid || w.alpha <= 0.0 || w.layer < 0 {
            continue;
        }
        if !w.bounds.contains(pt) {
            continue;
        }
        if w.window_id == target_wid && w.pid == target_pid {
            return true;
        }
        if is_tiny_window(w) || is_non_interactive_system_overlay(w) {
            continue;
        }
        if w.pid == target_pid {
            // 同进程的浮动菜单/弹出框/Sheet（layer > 0）或紧邻目标上方的无标题/小尺寸附属层：
            // 允许继续向下确认目标窗口是否紧随其后且覆盖该点。
            let is_child_overlay = w.layer > 0 || is_auxiliary_same_pid_window(w);
            if is_child_overlay {
                continue;
            }
            // 同进程另一个独立命名兄弟窗口覆盖在目标之上：禁止点穿。
            return false;
        }
        // 其他进程（或系统交互菜单/Spotlight/浮动窗）覆盖在目标之上：禁止点穿。
        return false;
    }
    false
}

/// 基于前到后可见窗口列表、目标矩形、前台应用 PID 与 Accessibility 焦点确认判定 `Active` / `Inactive`。
#[cfg(test)]
pub(super) fn classify_active_state(
    on_screen_front_to_back: &[CgWindowInfo],
    target_wid: u32,
    target_pid: u32,
    target_bounds: LogicalRect,
    self_pid: u32,
    frontmost_pid: Option<u32>,
    ax_confirmed_active: bool,
) -> ApplicationState {
    if frontmost_pid.is_some_and(|fp| fp != target_pid) {
        return ApplicationState::Inactive;
    }
    let target_is_frontmost_app = frontmost_pid == Some(target_pid);
    for w in on_screen_front_to_back {
        if w.window_id == target_wid && w.pid == target_pid {
            return ApplicationState::Active;
        }
        if w.pid == self_pid
            || w.alpha <= 0.0
            || w.layer != 0
            || is_excluded_owner(&w.owner)
            || is_tiny_window(w)
        {
            continue;
        }
        // 目标应用正是前台应用时，位于其他显示器（与目标窗口无交集）的窗口绝不应将目标误判为 Inactive。
        if target_is_frontmost_app && w.bounds.intersection_area(target_bounds) == 0.0 {
            continue;
        }
        // 其他进程的标准窗口位于目标之上（目标非前台或确实与目标重叠）→ Inactive。
        if w.pid != target_pid {
            return ApplicationState::Inactive;
        }
        // 同进程但不是目标窗口：
        // * 若辅助功能已明确确认目标窗口正是该前台应用的 AXMain/AXFocused 窗口，跳过同进程上层辅助/浮层窗；
        // * 纯 CGWindowList 回退路径下，跳过同进程的无标题或小尺寸辅助条窗（如微信浮层/工具条）。
        if target_is_frontmost_app && (ax_confirmed_active || is_auxiliary_same_pid_window(w)) {
            continue;
        }
        return ApplicationState::Inactive;
    }
    ApplicationState::Inactive
}

#[cfg(test)]
mod tests {
    use super::super::geometry::map_normalized_point;
    use super::*;

    fn win(
        wid: u32,
        pid: u32,
        layer: i64,
        owner: &str,
        name: &str,
        (x, y, w, h): (f64, f64, f64, f64),
    ) -> CgWindowInfo {
        CgWindowInfo {
            window_id: wid,
            pid,
            layer,
            owner: owner.into(),
            name: name.into(),
            bounds: LogicalRect { x, y, w, h },
            alpha: 1.0,
            on_screen: true,
        }
    }

    #[test]
    fn z_order_hit_test_blocks_overlap_and_allows_child_sheets_and_negative_displays() {
        let self_pid = 9999;
        let target_wid = 100;
        let target_pid = 200;

        let target = win(
            target_wid,
            target_pid,
            0,
            "Safari",
            "Docs",
            (-1512.0, 50.0, 800.0, 600.0),
        );
        let foreign = win(
            101,
            300,
            0,
            "Terminal",
            "zsh",
            (-1112.0, 50.0, 600.0, 600.0),
        );
        let airhand_overlay = win(
            102,
            self_pid,
            1000,
            "Airhand",
            "Overlay",
            (-1512.0, 0.0, 3000.0, 1200.0),
        );
        let cursor_layer = win(
            103,
            88,
            2000,
            "WindowServer",
            "",
            (-1512.0, 0.0, 3000.0, 1200.0),
        );

        let stack = vec![cursor_layer, airhand_overlay, foreign, target.clone()];

        let left_pt = map_normalized_point(target.bounds, 0.1, 0.5).unwrap();
        assert!(left_pt.x < -1112.0);
        assert!(z_order_hit_test(
            &stack,
            target_wid,
            target_pid,
            self_pid,
            left_pt
        ));

        let right_pt = map_normalized_point(target.bounds, 0.8, 0.5).unwrap();
        assert!(right_pt.x > -1112.0);
        assert!(!z_order_hit_test(
            &stack,
            target_wid,
            target_pid,
            self_pid,
            right_pt
        ));

        let popover = win(
            104,
            target_pid,
            8,
            "Safari",
            "Save Sheet",
            (-1450.0, 100.0, 300.0, 200.0),
        );
        let stack_with_sheet = vec![popover, target.clone()];
        let sheet_pt = CGPoint::new(-1350.0, 180.0);
        assert!(z_order_hit_test(
            &stack_with_sheet,
            target_wid,
            target_pid,
            self_pid,
            sheet_pt
        ));

        let tiny_helper = win(
            106,
            400,
            0,
            "HelperApp",
            "1x1",
            (-1450.0, 150.0, 20.0, 20.0),
        );
        let ime_overlay = win(
            107,
            401,
            20,
            "SCIM",
            "Candidate",
            (-1500.0, 50.0, 400.0, 300.0),
        );
        let cursor_ui = win(
            108,
            402,
            0,
            "CursorUIViewService",
            "",
            (-1512.0, 0.0, 1512.0, 982.0),
        );
        let stack_with_overlays = vec![tiny_helper, ime_overlay, cursor_ui, target.clone()];
        assert!(z_order_hit_test(
            &stack_with_overlays,
            target_wid,
            target_pid,
            self_pid,
            sheet_pt
        ));

        let sibling = win(
            105,
            target_pid,
            0,
            "Safari",
            "Other Tab Window",
            (-1500.0, 50.0, 800.0, 600.0),
        );
        let stack_with_sibling = vec![sibling, target];
        assert!(!z_order_hit_test(
            &stack_with_sibling,
            target_wid,
            target_pid,
            self_pid,
            sheet_pt
        ));
    }

    #[test]
    fn active_state_classification_distinguishes_front_sibling_and_foreign() {
        let self_pid = 9999;
        let target = win(10, 200, 0, "Safari", "Main", (0.0, 0.0, 800.0, 600.0));
        let sibling = win(11, 200, 0, "Safari", "Other", (50.0, 50.0, 800.0, 600.0));
        let sheet = win(12, 200, 0, "Safari", "", (100.0, 100.0, 300.0, 200.0));
        let foreign = win(20, 300, 0, "Terminal", "zsh", (0.0, 0.0, 800.0, 600.0));
        let dock = win(30, 50, 0, "Dock", "", (0.0, 900.0, 1512.0, 80.0));
        let own = win(40, self_pid, 0, "Airhand", "Airhand", (0.0, 0.0, 400.0, 300.0));

        assert_eq!(
            classify_active_state(
                &[own, dock, target.clone(), foreign.clone()],
                10,
                200,
                target.bounds,
                self_pid,
                Some(200),
                false,
            ),
            ApplicationState::Active
        );
        assert_eq!(
            classify_active_state(
                &[foreign, target.clone()],
                10,
                200,
                target.bounds,
                self_pid,
                Some(300),
                false,
            ),
            ApplicationState::Inactive
        );
        assert_eq!(
            classify_active_state(
                &[sheet, target.clone()],
                10,
                200,
                target.bounds,
                self_pid,
                Some(200),
                false,
            ),
            ApplicationState::Active
        );
        assert_eq!(
            classify_active_state(
                &[sibling, target],
                10,
                200,
                LogicalRect {
                    x: 0.0,
                    y: 0.0,
                    w: 800.0,
                    h: 600.0,
                },
                self_pid,
                Some(200),
                false,
            ),
            ApplicationState::Inactive
        );
    }

    #[test]
    fn active_state_ignores_helpers_ime_multidisplay_and_wechat_subwindows() {
        let self_pid = 9999;
        let wechat_main = win(
            500,
            2000,
            0,
            "WeChat",
            "朋友圈",
            (100.0, 60.0, 1396.0, 837.0),
        );

        let tiny_helper = win(501, 3001, 0, "SomeDaemon", "Helper", (200.0, 200.0, 1.0, 1.0));
        let scim_ime = win(502, 3002, 0, "SCIM", "Candidate", (300.0, 300.0, 240.0, 80.0));
        let text_input = win(
            503,
            3003,
            0,
            "TextInputMenuAgent",
            "",
            (0.0, 0.0, 1512.0, 982.0),
        );
        let cursor_ui = win(
            504,
            3004,
            0,
            "CursorUIViewService",
            "Cursor",
            (100.0, 60.0, 400.0, 400.0),
        );
        let wallpaper = win(
            505,
            3005,
            0,
            "Wallpaper",
            "Wallpaper",
            (0.0, 0.0, 1512.0, 982.0),
        );
        let window_mgr = win(
            506,
            3006,
            0,
            "WindowManager",
            "Stage",
            (0.0, 0.0, 1512.0, 982.0),
        );
        let sck_overlay = win(
            507,
            3007,
            0,
            "ScreenCaptureKit",
            "Badge",
            (0.0, 0.0, 300.0, 80.0),
        );
        let win_server_space = win(
            508,
            3008,
            0,
            "Window Server",
            "Overlay",
            (0.0, 0.0, 1512.0, 982.0),
        );
        let floating_layer = win(
            509,
            3009,
            3,
            "PictureInPicture",
            "PiP",
            (150.0, 100.0, 320.0, 180.0),
        );

        assert_eq!(
            classify_active_state(
                &[
                    tiny_helper,
                    scim_ime,
                    text_input,
                    cursor_ui,
                    wallpaper,
                    window_mgr,
                    sck_overlay,
                    win_server_space,
                    floating_layer,
                    wechat_main.clone(),
                ],
                500,
                2000,
                wechat_main.bounds,
                self_pid,
                Some(2000),
                false,
            ),
            ApplicationState::Active
        );

        let other_display_foreign = win(
            510,
            4000,
            0,
            "Terminal",
            "zsh",
            (-1920.0, 0.0, 1200.0, 800.0),
        );
        assert_eq!(
            classify_active_state(
                &[other_display_foreign.clone(), wechat_main.clone()],
                500,
                2000,
                wechat_main.bounds,
                self_pid,
                Some(2000),
                false,
            ),
            ApplicationState::Active
        );
        assert_eq!(
            classify_active_state(
                &[other_display_foreign, wechat_main.clone()],
                500,
                2000,
                wechat_main.bounds,
                self_pid,
                Some(4000),
                false,
            ),
            ApplicationState::Inactive
        );

        let wechat_strip = win(
            511,
            2000,
            0,
            "WeChat",
            "MiniToolbar",
            (200.0, 100.0, 120.0, 60.0),
        );
        let wechat_other_screen = win(
            512,
            2000,
            0,
            "WeChat",
            "Chat",
            (1600.0, 100.0, 800.0, 600.0),
        );
        assert_eq!(
            classify_active_state(
                &[wechat_strip, wechat_other_screen, wechat_main.clone()],
                500,
                2000,
                wechat_main.bounds,
                self_pid,
                Some(2000),
                false,
            ),
            ApplicationState::Active
        );

        let wechat_named_sub = win(
            513,
            2000,
            0,
            "WeChat",
            "Settings",
            (300.0, 200.0, 480.0, 360.0),
        );
        assert_eq!(
            classify_active_state(
                &[wechat_named_sub.clone(), wechat_main.clone()],
                500,
                2000,
                wechat_main.bounds,
                self_pid,
                Some(2000),
                true,
            ),
            ApplicationState::Active
        );
        assert_eq!(
            classify_active_state(
                &[wechat_named_sub, wechat_main.clone()],
                500,
                2000,
                wechat_main.bounds,
                self_pid,
                Some(2000),
                false,
            ),
            ApplicationState::Inactive
        );

        let overlapping_foreign = win(
            514,
            4001,
            0,
            "Finder",
            "Copy Progress",
            (300.0, 200.0, 420.0, 240.0),
        );
        assert_eq!(
            classify_active_state(
                &[overlapping_foreign, wechat_main.clone()],
                500,
                2000,
                LogicalRect {
                    x: 100.0,
                    y: 60.0,
                    w: 1396.0,
                    h: 837.0,
                },
                self_pid,
                Some(2000),
                true,
            ),
            ApplicationState::Inactive
        );

        // Finder desktop / menu-bar app is frontmost (no layer == 0 window above QQ/WeChat):
        // target window is unfocused and MUST report Inactive so WindowInput activates it before
        // injecting the image click rather than letting AppKit/Electron swallow it as click-to-focus.
        let finder_desktop = win(
            109,
            757,
            -2147483603,
            "访达",
            "",
            (0.0, 0.0, 1920.0, 1080.0),
        );
        assert_eq!(
            classify_active_state(
                &[wechat_main.clone(), finder_desktop],
                500,
                2000,
                wechat_main.bounds,
                self_pid,
                Some(757),
                false,
            ),
            ApplicationState::Inactive
        );
    }

    #[test]
    fn listable_window_filters_system_processes_self_and_tiny_helpers() {
        let self_pid = 9999;
        assert!(is_listable_window(
            &win(1, 200, 0, "Safari", "Docs", (0.0, 0.0, 800.0, 600.0)),
            self_pid
        ));
        assert!(!is_listable_window(
            &win(2, self_pid, 0, "Airhand", "Main", (0.0, 0.0, 800.0, 600.0)),
            self_pid
        ));
        assert!(!is_listable_window(
            &win(3, 50, 0, "Dock", "", (0.0, 0.0, 800.0, 600.0)),
            self_pid
        ));
        assert!(!is_listable_window(
            &win(4, 51, 0, "Control Center", "", (0.0, 0.0, 800.0, 600.0)),
            self_pid
        ));
        assert!(!is_listable_window(
            &win(5, 200, 3, "Safari", "Popup", (0.0, 0.0, 800.0, 600.0)),
            self_pid
        ));
        assert!(!is_listable_window(
            &win(6, 200, 0, "Safari", "Tiny", (0.0, 0.0, 40.0, 40.0)),
            self_pid
        ));
    }

    #[test]
    fn appkit_hit_test_sees_through_fullscreen_overlays_and_blocks_foreign_interactive_windows() {
        let self_pid = 49840;
        let feishu_pid = 5369;
        let feishu_wid = 47655;

        let ibar = win(88953, 18413, 101, "iBar", "", (0.0, -1.0, 1470.0, 34.0));
        let corplink_watermark = win(
            88961,
            19318,
            25,
            "飞连助手",
            "",
            (0.0, 0.0, 1470.0, 956.0),
        );
        let menubar = win(
            88877,
            168,
            24,
            "Window Server",
            "Menubar",
            (0.0, 0.0, 1470.0, 33.0),
        );
        let feishu_watermark = win(
            47660,
            feishu_pid,
            0,
            "飞书",
            "",
            (0.0, 33.0, 1470.0, 923.0),
        );
        let feishu_main = win(
            feishu_wid,
            feishu_pid,
            0,
            "飞书",
            "无界动力",
            (0.0, 33.0, 1470.0, 923.0),
        );
        let terminal = win(
            90001,
            7777,
            0,
            "Terminal",
            "zsh",
            (500.0, 200.0, 600.0, 400.0),
        );
        let feishu_popover = win(
            47690,
            feishu_pid,
            8,
            "飞书",
            "Menu",
            (100.0, 100.0, 220.0, 180.0),
        );
        let feishu_sibling = win(
            47699,
            feishu_pid,
            0,
            "飞书",
            "飞书文档",
            (200.0, 100.0, 900.0, 700.0),
        );
        let airhand_overlay = win(
            91001,
            self_pid,
            25,
            "Airhand",
            "",
            (0.0, 0.0, 1470.0, 956.0),
        );
        let airhand_console = win(
            91002,
            self_pid,
            0,
            "Airhand",
            "Airhand",
            (100.0, 100.0, 800.0, 600.0),
        );

        let stack = vec![
            ibar,
            corplink_watermark,
            menubar,
            airhand_overlay,
            airhand_console,
            terminal,
            feishu_popover,
            feishu_sibling,
            feishu_watermark,
            feishu_main.clone(),
        ];
        let pt = CGPoint::new(735.0, 500.0);

        assert!(!z_order_hit_test(
            &stack,
            feishu_wid,
            feishu_pid,
            self_pid,
            pt
        ));
        assert!(resolve_hit_test(
            &stack,
            feishu_wid,
            feishu_pid,
            feishu_main.bounds,
            self_pid,
            pt,
            |_| feishu_wid as isize,
        ));
        assert!(!resolve_hit_test(
            &stack,
            feishu_wid,
            feishu_pid,
            feishu_main.bounds,
            self_pid,
            pt,
            |_| 90001,
        ));
        assert!(!resolve_hit_test(
            &stack,
            feishu_wid,
            feishu_pid,
            feishu_main.bounds,
            self_pid,
            pt,
            |_| 88877,
        ));
        assert!(resolve_hit_test(
            &stack,
            feishu_wid,
            feishu_pid,
            feishu_main.bounds,
            self_pid,
            CGPoint::new(150.0, 150.0),
            |_| 47690,
        ));
        assert!(!resolve_hit_test(
            &stack,
            feishu_wid,
            feishu_pid,
            feishu_main.bounds,
            self_pid,
            pt,
            |_| 47699,
        ));

        let mut seen_below = Vec::new();
        assert!(resolve_hit_test(
            &stack,
            feishu_wid,
            feishu_pid,
            feishu_main.bounds,
            self_pid,
            pt,
            |below| {
                seen_below.push(below);
                if below == 0 { 91001 } else { feishu_wid as isize }
            },
        ));
        assert_eq!(seen_below, vec![0, 91001]);

        assert!(!resolve_hit_test(
            &stack,
            feishu_wid,
            feishu_pid,
            feishu_main.bounds,
            self_pid,
            pt,
            |_| 91002,
        ));

        let clean_stack = vec![feishu_main.clone()];
        assert!(resolve_hit_test(
            &clean_stack,
            feishu_wid,
            feishu_pid,
            feishu_main.bounds,
            self_pid,
            pt,
            |_| 0,
        ));
    }

    #[test]
    fn same_pid_overlapping_popups_and_sibling_hit_test() {
        let self_pid = 9999;
        let app_pid = 48482;
        let main = win(10, app_pid, 0, "WeChat", "Chat", (0.0, 0.0, 900.0, 700.0));
        let parent_menu = win(20, app_pid, 101, "WeChat", "", (100.0, 100.0, 180.0, 260.0));
        let submenu = win(21, app_pid, 101, "WeChat", "", (200.0, 140.0, 180.0, 220.0));
        let sibling = win(30, app_pid, 0, "WeChat", "Settings", (150.0, 150.0, 400.0, 300.0));
        let overlap_pt = CGPoint::new(220.0, 180.0);
        let stack = vec![submenu, parent_menu, sibling, main.clone()];

        // AppKit hitting overlapping submenu (layer > 0) allows click within main bounds.
        assert!(resolve_hit_test(
            &stack,
            main.window_id,
            app_pid,
            main.bounds,
            self_pid,
            overlap_pt,
            |_| 21,
        ));
        // Once submenu closes and AppKit hits parent_menu, still allowed.
        assert!(resolve_hit_test(
            &stack[1..],
            main.window_id,
            app_pid,
            main.bounds,
            self_pid,
            overlap_pt,
            |_| 20,
        ));
        // If both popups close and a named sibling covers the point, click is blocked.
        assert!(!resolve_hit_test(
            &stack[2..],
            main.window_id,
            app_pid,
            main.bounds,
            self_pid,
            overlap_pt,
            |_| 30,
        ));
        // Once sibling is gone and AppKit hits main directly, fallback hits main cleanly.
        assert!(resolve_hit_test(
            &stack[3..],
            main.window_id,
            app_pid,
            main.bounds,
            self_pid,
            overlap_pt,
            |_| main.window_id as isize,
        ));
    }

    #[test]
    fn untitled_overlay_filter_removes_click_through_watermarks_and_keeps_legitimate_windows() {
        let self_pid = 49840;
        let feishu_pid = 5369;
        let feishu_watermark = win(47660, feishu_pid, 0, "飞书", "", (0.0, 33.0, 1470.0, 923.0));
        let feishu_main = win(
            47655,
            feishu_pid,
            0,
            "飞书",
            "无界动力",
            (0.0, 33.0, 1470.0, 923.0),
        );
        let electron_untitled = win(
            60001,
            8888,
            0,
            "UtilityApp",
            "",
            (100.0, 100.0, 640.0, 480.0),
        );
        let on_screen = vec![feishu_watermark, feishu_main, electron_untitled];
        let titles = ["", "无界动力", ""];

        assert!(is_non_interactive_untitled_overlay(
            &on_screen,
            &titles,
            0,
            self_pid,
            Some((47655, 47655)),
            |_| None,
        ));
        let empty_titles = ["", "", ""];
        assert!(is_non_interactive_untitled_overlay(
            &on_screen,
            &empty_titles,
            0,
            self_pid,
            Some((47655, 47655)),
            |_| None,
        ));
        assert!(!is_non_interactive_untitled_overlay(
            &on_screen,
            &empty_titles,
            1,
            self_pid,
            Some((47655, 47655)),
            |_| None,
        ));
        assert!(is_non_interactive_untitled_overlay(
            &on_screen,
            &titles,
            0,
            self_pid,
            Some((0, 0)),
            |_| Some(false),
        ));
        assert!(!is_non_interactive_untitled_overlay(
            &on_screen,
            &titles,
            0,
            self_pid,
            Some((0, 0)),
            |_| Some(true),
        ));
        assert!(!is_non_interactive_untitled_overlay(
            &on_screen,
            &titles,
            2,
            self_pid,
            Some((60001, 60001)),
            |_| None,
        ));
        assert!(!is_non_interactive_untitled_overlay(
            &on_screen,
            &titles,
            2,
            self_pid,
            None,
            |_| None,
        ));
        assert!(!is_non_interactive_untitled_overlay(
            &on_screen,
            &titles,
            2,
            self_pid,
            Some((47655, 47655)),
            |_| None,
        ));
    }

    #[test]
    fn group_active_state_and_hit_test_support_multi_window_z_order_and_sticker_focus() {
        let self_pid = 9999;
        let wechat_pid = 48482;
        let appex_pid = 86062;
        let foreign_pid = 5555;

        let root = win(10, wechat_pid, 0, "微信", "微信", (100.0, 150.0, 1100.0, 750.0));
        let viewer = win(
            11,
            appex_pid,
            0,
            "微信",
            "图片查看器",
            (550.0, 100.0, 750.0, 680.0),
        );
        let sticker = win(
            12,
            wechat_pid,
            8,
            "微信",
            "表情",
            (180.0, 320.0, 480.0, 380.0),
        );
        let unadopted_sibling = win(
            19,
            wechat_pid,
            0,
            "微信",
            "独立聊天窗",
            (200.0, 200.0, 600.0, 500.0),
        );
        let foreign = win(
            30,
            foreign_pid,
            0,
            "Terminal",
            "zsh",
            (400.0, 200.0, 700.0, 500.0),
        );
        let feilian_wm = win(40, 1666, 25, "飞连助手", "", (0.0, 0.0, 1920.0, 1080.0));
        let airhand_ov = win(41, self_pid, 25, "Airhand", "", (0.0, 0.0, 1920.0, 1080.0));

        let g_sticker = GroupWindow {
            id: 12,
            pid: wechat_pid,
            layer: 8,
            bounds: sticker.bounds,
        };
        let g_viewer = GroupWindow {
            id: 11,
            pid: appex_pid,
            layer: 0,
            bounds: viewer.bounds,
        };
        let g_root = GroupWindow {
            id: 10,
            pid: wechat_pid,
            layer: 0,
            bounds: root.bounds,
        };
        let group = [g_sticker, g_viewer, g_root];
        let capture_rect = LogicalRect {
            x: 100.0,
            y: 100.0,
            w: 1200.0,
            h: 800.0,
        };

        // 1. Sticker search box or bundled helper viewer focused -> group remains Active!
        let stack_active = [
            feilian_wm,
            airhand_ov,
            sticker.clone(),
            viewer.clone(),
            root.clone(),
        ];
        assert_eq!(
            classify_group_active_state(
                &stack_active,
                &group,
                &[],
                capture_rect,
                wechat_pid,
                self_pid,
                Some(wechat_pid),
                true,
                false,
            ),
            ApplicationState::Active
        );
        assert_eq!(
            classify_group_active_state(
                &stack_active,
                &group,
                &[],
                capture_rect,
                wechat_pid,
                self_pid,
                Some(appex_pid),
                true,
                true,
            ),
            ApplicationState::Active
        );

        // 1b. Independent child stream `viewer` in front of `root` keeps `root`'s single-window group Active!
        assert_eq!(
            classify_group_active_state(
                &[viewer.clone(), root.clone()],
                &[g_root],
                &[Window::from_parts(11, appex_pid)],
                capture_rect,
                wechat_pid,
                self_pid,
                Some(appex_pid),
                true,
                true,
            ),
            ApplicationState::Active
        );

        // 2. Raising `root` above `viewer` (user clicked exposed chat area) also stays Active!
        let stack_root_front = [root.clone(), viewer.clone()];
        assert_eq!(
            classify_group_active_state(
                &stack_root_front,
                &[g_root, g_viewer],
                &[],
                capture_rect,
                wechat_pid,
                self_pid,
                Some(wechat_pid),
                true,
                true,
            ),
            ApplicationState::Active
        );

        // 3. Unadopted sibling or foreign window overlapping above all group windows -> Inactive.
        assert_eq!(
            classify_group_active_state(
                &[unadopted_sibling, viewer.clone(), root.clone()],
                &[g_viewer, g_root],
                &[],
                capture_rect,
                wechat_pid,
                self_pid,
                Some(wechat_pid),
                true,
                false,
            ),
            ApplicationState::Inactive
        );
        assert_eq!(
            classify_group_active_state(
                &[foreign.clone(), viewer.clone(), root.clone()],
                &[g_viewer, g_root],
                &[],
                capture_rect,
                wechat_pid,
                self_pid,
                Some(foreign_pid),
                false,
                false,
            ),
            ApplicationState::Inactive
        );

        // 4. Group hit-test pierces 飞连助手 + Airhand overlays, routes each group member accurately,
        // and blocks foreign occluders or unpresented popups.
        assert!(resolve_group_appkit_hit_result(
            AppKitHit::Window(12),
            &stack_active,
            g_sticker,
            &group,
            self_pid,
            CGPoint::new(300.0, 450.0),
        ));
        assert!(resolve_group_appkit_hit_result(
            AppKitHit::Window(11),
            &stack_active,
            g_viewer,
            &group,
            self_pid,
            CGPoint::new(900.0, 300.0),
        ));
        assert!(resolve_group_appkit_hit_result(
            AppKitHit::Window(10),
            &stack_active,
            g_root,
            &group,
            self_pid,
            CGPoint::new(150.0, 800.0),
        ));
        // Foreign window blocking `g_viewer` at (600, 300) is rejected.
        let occluded_stack = [foreign, viewer, root];
        assert!(!resolve_group_appkit_hit_result(
            AppKitHit::Window(30),
            &occluded_stack,
            g_viewer,
            &group,
            self_pid,
            CGPoint::new(600.0, 300.0),
        ));
        assert!(!z_order_group_hit_test(
            &occluded_stack,
            g_viewer,
            &group,
            self_pid,
            CGPoint::new(600.0, 300.0),
        ));
    }
}
