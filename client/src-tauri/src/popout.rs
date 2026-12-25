//! 弹出窗口：控制台把对方的一个显示器放到单独的窗口里（多屏，见界面的 `client/src/lib/popout.ts`）。
//! 本机也有好几个显示器时，一个窗口放一个显示器，各自全屏。
//!
//! 界面用 `window.open("about:blank#popout-…")` 打开。Tauri 默认不让网页开新窗口，控制台窗口的
//! `on_new_window`（[`on_new_window`]）把它建成一个普通的 Tauri 窗口，和控制台共用同一个 WebView 环境：
//! 两边的网页互相能访问，窗口里的东西都由控制台建、控制台管（画面也还是控制台的 Worker 画的，
//! 不用另外连一次对方）。
//!
//! 网址 # 后面是界面选好的窗口 label：之后全屏、关闭都由控制台按它调这里的命令
//! （网页全屏不会让 WebView2 的窗口变大；`window.close()` 在 macOS 上没有反应，在 Linux 上只关掉网页、留下空窗口）。
//!
//! 弹出的窗口带系统的标题栏（不像控制台是无边框的），全屏就是窗口本身的全屏：没有控制台那样被拖动边缘
//! 改大小拦住顶端的问题（见 [`crate::fullscreen`]）。macOS 上是系统全屏（单独的桌面空间）。

use airhand_link::Problem;
use tauri::webview::{Color, NewWindowFeatures, NewWindowResponse};
use tauri::{
    AppHandle, LogicalSize, Manager, Monitor, PhysicalPosition, PhysicalSize, Url, WebviewUrl,
    WebviewWindow, WebviewWindowBuilder,
};
use tracing::warn;

/// 弹出窗口的 label 都以它开头（界面在网址的 # 后面给出完整的 label）
const PREFIX: &str = "popout-";
/// 手机悬浮小窗（PiP）的 label 前缀：默认紧贴主控制台所在显示器右侧以紧凑竖屏尺寸打开
const PHONE_PREFIX: &str = "popout-phone-";
/// 远程单应用独立窗口的 label 前缀：优先按远端窗口真实逻辑尺寸与原始宽高比打开
pub(crate) const APP_PREFIX: &str = "popout-app-";
/// 带用户记忆面积的远程单应用独立窗口 label 前缀（仍是 `APP_PREFIX` 子集，首开上限放宽到 92% 工作区）
const APP_SAVED_PREFIX: &str = "popout-app-saved-";
/// 远程应用的独立子窗口（如 `预览` / `图片查看器` / 设置弹窗）label 前缀（`APP_PREFIX` 子集，叠加在主应用窗口所在显示器）
const APP_CHILD_PREFIX: &str = "popout-app-child-";
/// 新窗口占它所在显示器可用区域的多少
const SHARE: f64 = 0.8;
/// 远程单应用独立窗口交互拖拽最小短边（逻辑 pt）：按远端宽高比等比计算最小宽高，避免极端窄高或超宽窗口触发黑边
const APP_MIN_SHORT_EDGE: f64 = 120.0;
/// 远程单应用首次自动打开时的舒适下限（短边 >= 340pt、长边 >= 480pt，受工作区上限严格约束）
const APP_COMFORT_MIN_SHORT_PT: f64 = 340.0;
const APP_COMFORT_MIN_LONG_PT: f64 = 480.0;
/// 未记忆尺寸的远程应用首次打开最大占工作区宽高比例（四周保留舒适边距，避免无边框窗口铺满全屏）
const APP_INITIAL_MAX_SHARE: f64 = 0.85;
/// 已记忆用户拖拽尺寸的远程应用首次打开最大占工作区宽高比例
const APP_SAVED_INITIAL_MAX_SHARE: f64 = 0.92;
/// 会话中远端窗口自动跟随比例/尺寸变化时的工作区上限
const APP_AUTO_FIT_MAX_SHARE: f64 = 0.88;
/// 用户主动放大过窗口后会话内自适应调整的工作区上限
const APP_USER_ZOOM_MAX_SHARE: f64 = 0.96;

/// Accept only the two internal popout routes.
pub fn on_new_window(
    app: &AppHandle,
    url: Url,
    features: NewWindowFeatures,
) -> NewWindowResponse<tauri::Wry> {
    let Some(label) = label_of(&url) else {
        warn!("refusing an unrecognized popout route");
        return NewWindowResponse::Deny;
    };
    if app.get_webview_window(&label).is_some() {
        warn!(label, "popout window already exists");
        return NewWindowResponse::Deny;
    }
    let is_phone = label.starts_with(PHONE_PREFIX);
    let is_app = label.starts_with(APP_PREFIX);
    let app_size = features.size().filter(|_| is_app);
    let (min_w, min_h) = if is_phone {
        (260.0, 240.0)
    } else if is_app {
        (APP_MIN_SHORT_EDGE, APP_MIN_SHORT_EDGE)
    } else {
        (480.0, 300.0)
    };
    // 先不显示：摆好位置再显示，免得先在控制台上面闪一下
    let builder = WebviewWindowBuilder::new(app, &label, WebviewUrl::External(blank()))
        // 和控制台共用 WebView 的环境（Windows）、配置（macOS）、关联的 webview（Linux），界面才能访问它
        .window_features(features)
        .title(if is_app { "" } else { "Airhand" })
        .min_inner_size(min_w, min_h)
        .visible(false)
        .background_color(Color(5, 6, 10, 255))
        .theme(Some(tauri::Theme::Dark))
        // 标题由界面写在网页的 <title> 里（哪台电脑的第几个显示器，跟着界面语言）
        .on_document_title_changed(|window, title| {
            let _ = window.set_title(&title);
        });
    // 控制台是隐私模式（InPrivate）：弹出窗口要和它在同一个配置里，WebView2 才肯把它当作 window.open 的结果
    #[cfg(windows)]
    let builder = builder.incognito(true);
    #[cfg(target_os = "macos")]
    let builder = if is_app {
        builder.title_bar_style(tauri::TitleBarStyle::Overlay).hidden_title(true)
    } else {
        builder
    };
    match builder.build() {
        Ok(window) => {
            #[cfg(target_os = "macos")]
            if is_app {
                use objc2_app_kit::{NSWindow, NSWindowButton};
                // The native window is owned by Tauri during the main-thread creation callback.
                if let Ok(ptr) = window.ns_window() {
                    let ns = unsafe { &*ptr.cast::<NSWindow>() };
                    for kind in [NSWindowButton::CloseButton, NSWindowButton::MiniaturizeButton, NSWindowButton::ZoomButton] {
                        if let Some(button) = ns.standardWindowButton(kind) {
                            button.setHidden(true);
                        }
                    }
                }
            }
            #[cfg(target_os = "macos")]
            {
                let w2 = window.clone();
                tauri::async_runtime::spawn(async move {
                    let _ = w2.with_webview(|wv| unsafe {
                        use objc2::msg_send;
                        use objc2::runtime::{AnyObject, Bool};
                        if let Some(wk) = wv.inner().cast::<AnyObject>().as_ref() {
                            let _: () = msg_send![wk, setAllowsLinkPreview: Bool::NO];
                        }
                    });
                });
            }
            if is_phone {
                place_phone(app, &window);
            } else {
                place(app, &window, app_size);
            }
            let _ = window.show();
            let _ = window.set_focus();
            NewWindowResponse::Create { window }
        }
        Err(e) => {
            warn!("can't open a popout window: {e}");
            NewWindowResponse::Deny
        }
    }
}

fn blank() -> Url {
    Url::parse("about:blank").expect("about:blank is a valid URL")
}

/// Use a real same-origin resource for WKWebView, not a fragment-only navigation.
fn label_of(url: &Url) -> Option<String> {
    let label = if url.scheme() == "about" && url.path() == "blank" && url.query().is_none() {
        url.fragment()?
    } else if cfg!(target_os = "macos")
        && url.host_str() == Some("localhost")
        && url.username().is_empty() && url.password().is_none()
        && ((url.scheme() == "tauri" && url.port().is_none())
            || (cfg!(debug_assertions) && url.scheme() == "http" && url.port() == Some(1420)))
        && url.path() == "/app-window.html" && url.fragment().is_none()
    {
        let query = url.query()?;
        let suffix = query
            .strip_prefix(APP_SAVED_PREFIX)
            .or_else(|| query.strip_prefix(APP_CHILD_PREFIX))
            .or_else(|| query.strip_prefix(APP_PREFIX))?;
        if suffix.is_empty() {
            return None;
        }
        query
    } else {
        return None;
    };
    let rest = label.strip_prefix(PREFIX)?;
    let ok = !rest.is_empty()
        && label.len() <= 64
        && rest
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-');
    ok.then(|| label.to_owned())
}

/// 界面给的 label 对应的弹出窗口（不是弹出窗口的 label 一律当作没有：这些命令不能拿来操作控制台）
pub fn window(app: &AppHandle, label: &str) -> Option<WebviewWindow> {
    if !label.starts_with(PREFIX) {
        return None;
    }
    app.get_webview_window(label)
}

/// 关掉所有弹出窗口（控制台关掉了、程序退出）
pub fn close_all(app: &AppHandle) {
    for (label, window) in app.webview_windows() {
        if label.starts_with(PREFIX) {
            let _ = window.destroy();
        }
    }
}

// Application windows stay with the console. Desktop streams spread across monitors.
fn display_rank(label: &str, console: bool, taken: bool) -> u8 {
    if label.starts_with(APP_PREFIX) {
        u8::from(!console)
    } else if console {
        2
    } else {
        u8::from(taken)
    }
}

fn initial_app_size_for(
    points: LogicalSize<f64>,
    dpr: f64,
    work_w: u32,
    work_h: u32,
    remembered: bool,
    is_child: bool,
) -> (u32, u32) {
    let safe_dpr = if dpr.is_finite() && dpr > 0.0 { dpr } else { 1.0 };
    let w_pt = points.width.max(1.0);
    let h_pt = points.height.max(1.0);
    let short = w_pt.min(h_pt);
    let long = w_pt.max(h_pt);
    // Independent child windows (`popout-app-child-*`) open at exact 1:1 remote logical size
    // without the 340x480 comfortable upscaling floor (clamping only to APP_MIN_SHORT_EDGE = 120 pt).
    let floor_boost = if is_child {
        (APP_MIN_SHORT_EDGE / short).max(1.0)
    } else {
        (APP_COMFORT_MIN_SHORT_PT / short)
            .max(APP_COMFORT_MIN_LONG_PT / long)
            .max(1.0)
    };
    let boosted_w = w_pt * floor_boost * safe_dpr;
    let boosted_h = h_pt * floor_boost * safe_dpr;
    let max_share = if remembered && !is_child {
        APP_SAVED_INITIAL_MAX_SHARE
    } else {
        APP_INITIAL_MAX_SHARE
    };
    let max_w = (f64::from(work_w.max(1)) * max_share).max(1.0);
    let max_h = (f64::from(work_h.max(1)) * max_share).max(1.0);
    let cap = (max_w / boosted_w).min(max_h / boosted_h).min(1.0);
    (
        (boosted_w * cap).round().max(1.0) as u32,
        (boosted_h * cap).round().max(1.0) as u32,
    )
}

#[cfg(test)]
fn initial_app_size(points: LogicalSize<f64>, dpr: f64, width: u32, height: u32) -> (u32, u32) {
    initial_app_size_for(points, dpr, width, height, false, false)
}

fn compute_app_popout_position(
    work_pos: (i32, i32),
    work_size: (u32, u32),
    outer_size: (u32, u32),
    anchor_rect: Option<((i32, i32), (u32, u32))>,
    child_cascade_index: Option<u32>,
    scale: f64,
) -> (i32, i32) {
    let Some(cascade_idx) = child_cascade_index else {
        let x = work_pos.0 + (work_size.0.saturating_sub(outer_size.0) / 2) as i32;
        let y = work_pos.1 + (work_size.1.saturating_sub(outer_size.1) / 2) as i32;
        return (x, y);
    };
    let safe_scale = if scale.is_finite() && scale > 0.0 {
        scale
    } else {
        1.0
    };
    let step = (24.0 * safe_scale).round() as i32;
    let base_nudge = (16.0 * safe_scale).round() as i32;
    let offset = base_nudge + step * ((cascade_idx % 4) as i32);
    let (base_pos, base_size) = anchor_rect.unwrap_or((work_pos, work_size));
    let centered_x =
        base_pos.0 + ((base_size.0 as i64 - outer_size.0 as i64) / 2) as i32 + offset;
    let centered_y =
        base_pos.1 + ((base_size.1 as i64 - outer_size.1 as i64) / 2) as i32 + offset;
    clamp_window_position_in_work_area((centered_x, centered_y), outer_size, work_pos, work_size)
}

fn place(app: &AppHandle, window: &WebviewWindow, size: Option<LogicalSize<f64>>) {
    let monitors = window.available_monitors().unwrap_or_default();
    let is_app = window.label().starts_with(APP_PREFIX);
    let is_app_child = window.label().starts_with(APP_CHILD_PREFIX);
    let other_windows = app.webview_windows();
    let root_app_win = if is_app_child {
        other_windows
            .iter()
            .find(|(label, _)| {
                label.as_str() != window.label()
                    && label.starts_with(APP_PREFIX)
                    && !label.starts_with(APP_CHILD_PREFIX)
            })
            .map(|(_, w)| w)
    } else {
        None
    };
    let existing_child_count = if is_app_child {
        other_windows
            .keys()
            .filter(|label| {
                label.as_str() != window.label() && label.starts_with(APP_CHILD_PREFIX)
            })
            .count() as u32
    } else {
        0
    };
    let console = root_app_win
        .and_then(|w| w.current_monitor().ok().flatten())
        .or_else(|| {
            app.get_webview_window(crate::CONSOLE)
                .and_then(|c| c.current_monitor().ok().flatten())
        });
    let taken: Vec<Monitor> = other_windows
        .iter()
        .filter(|(label, _)| label.starts_with(PREFIX) && label.as_str() != window.label())
        .filter_map(|(_, w)| w.current_monitor().ok().flatten())
        .collect();
    let same = |a: &Monitor, b: &Monitor| a.position() == b.position() && a.size() == b.size();
    let target = monitors
        .iter()
        .min_by_key(|m| display_rank(
            window.label(),
            console.as_ref().is_some_and(|c| same(m, c)),
            taken.iter().any(|t| same(m, t)),
        ))
        .or(console.as_ref());
    let Some(target) = target else {
        return;
    };
    let area = target.work_area();
    let (chrome_w, chrome_h) = match (window.inner_size(), window.outer_size()) {
        (Ok(inner), Ok(outer)) => (
            outer.width.saturating_sub(inner.width),
            outer.height.saturating_sub(inner.height),
        ),
        _ => (0, 0),
    };
    let avail_w = area.size.width.saturating_sub(chrome_w).max(1);
    let avail_h = area.size.height.saturating_sub(chrome_h).max(1);
    let remembered = window.label().starts_with(APP_SAVED_PREFIX);
    let (w, h) = match size {
        Some(s) if s.width > 0.0 && s.height > 0.0 => initial_app_size_for(
            s,
            target.scale_factor(),
            avail_w,
            avail_h,
            remembered,
            is_app_child,
        ),
        _ => (
            (f64::from(avail_w) * SHARE).round() as u32,
            (f64::from(avail_h) * SHARE).round() as u32,
        ),
    };
    let outer_w = w.saturating_add(chrome_w);
    let outer_h = h.saturating_add(chrome_h);
    let anchor_rect = root_app_win.and_then(|rw| {
        let rw_mon = rw.current_monitor().ok().flatten()?;
        if !same(&rw_mon, target) {
            return None;
        }
        let pos = rw.outer_position().ok()?;
        let sz = rw.outer_size().ok()?;
        (sz.width > 0 && sz.height > 0).then_some(((pos.x, pos.y), (sz.width, sz.height)))
    });
    let (x, y) = compute_app_popout_position(
        (area.position.x, area.position.y),
        (area.size.width, area.size.height),
        (outer_w, outer_h),
        anchor_rect,
        is_app_child.then_some(existing_child_count),
        target.scale_factor(),
    );
    // 先挪过去再改大小：两个显示器的缩放不一样时，挪过去之后系统会按新的缩放改一次大小
    let _ = window.set_position(PhysicalPosition::new(x, y));
    if is_app && let Some(s) = size && s.width > 0.0 && s.height > 0.0 && w > 0 && h > 0 {
        let (min_w, min_h) = app_min_size(w, h, target.scale_factor());
        let _ = window.set_min_size(Some(PhysicalSize::new(min_w, min_h)));
        #[cfg(target_os = "macos")]
        if let Ok(ptr) = window.ns_window() {
            let ns = unsafe { &*ptr.cast::<objc2_app_kit::NSWindow>() };
            ns.setContentAspectRatio(objc2_core_foundation::CGSize::new(s.width, s.height));
        }
    }
    let _ = window.set_size(PhysicalSize::new(w, h));
}

/// 手机悬浮小窗摆放在主控制台所在显示器右侧边缘（按所在显示器 DPI 换算逻辑尺寸，不遮挡主工作区中心）
fn place_phone(app: &AppHandle, window: &WebviewWindow) {
    let target = app
        .get_webview_window(crate::CONSOLE)
        .and_then(|c| c.current_monitor().ok().flatten())
        .or_else(|| window.current_monitor().ok().flatten())
        .or_else(|| window.available_monitors().ok()?.into_iter().next());
    let Some(target) = target else {
        return;
    };
    let area = target.work_area();
    let scale = target.scale_factor().max(1.0);
    let margin = (24.0 * scale).round() as u32;
    let max_w = area.size.width.saturating_sub(margin * 2).max(260);
    let max_h = area.size.height.saturating_sub(margin * 2).max(240);
    let w = ((380.0 * scale).round() as u32).min(max_w);
    let h = ((780.0 * scale).round() as u32).min(max_h);
    let x = area.position.x + area.size.width.saturating_sub(w + margin) as i32;
    let y = area.position.y + ((area.size.height.saturating_sub(h)) / 2) as i32;
    let _ = window.set_position(PhysicalPosition::new(x, y));
    let _ = window.set_size(PhysicalSize::new(w, h));
}

/// 按手机实时画面的竖屏/横屏比例调整手机小窗尺寸（并可选同步置顶状态）
pub fn configure_phone(
    app: &AppHandle,
    label: &str,
    logical_w: f64,
    logical_h: f64,
    always_on_top: Option<bool>,
) -> Result<(), Problem> {
    let Some(w) = window(app, label) else {
        return Err(Problem::failed("popout window not found"));
    };
    if logical_w.is_finite() && logical_h.is_finite() && logical_w >= 260.0 && logical_h >= 240.0 {
        let mut target_w = logical_w.clamp(260.0, 1280.0);
        let mut target_h = logical_h.clamp(240.0, 1280.0);
        if let Ok(Some(mon)) = w.current_monitor() {
            let scale = mon.scale_factor().max(1.0);
            let area = mon.work_area();
            let max_w = (f64::from(area.size.width) / scale - 32.0).max(260.0);
            let max_h = (f64::from(area.size.height) / scale - 48.0).max(240.0);
            target_w = target_w.min(max_w);
            target_h = target_h.min(max_h);
        }
        w.set_size(LogicalSize::new(target_w, target_h))
            .map_err(Problem::failed)?;
    }
    if let Some(on) = always_on_top {
        w.set_always_on_top(on).map_err(Problem::failed)?;
    }
    Ok(())
}

/// 切换弹出窗口的「置顶显示」状态
pub fn set_always_on_top(app: &AppHandle, label: &str, on: bool) -> Result<(), Problem> {
    let Some(w) = window(app, label) else {
        return Err(Problem::failed("popout window not found"));
    };
    w.set_always_on_top(on).map_err(Problem::failed)
}

fn app_logical_min_size(ratio: f64) -> (f64, f64) {
    if !ratio.is_finite() || ratio <= 0.0 {
        return (APP_MIN_SHORT_EDGE, APP_MIN_SHORT_EDGE);
    }
    if ratio >= 1.0 {
        (APP_MIN_SHORT_EDGE * ratio, APP_MIN_SHORT_EDGE)
    } else {
        (APP_MIN_SHORT_EDGE, APP_MIN_SHORT_EDGE / ratio)
    }
}

fn app_min_size(w: u32, h: u32, scale: f64) -> (u32, u32) {
    let w_f = f64::from(w.max(1));
    let h_f = f64::from(h.max(1));
    let short = w_f.min(h_f);
    let safe_scale = if scale.is_finite() && scale > 0.0 { scale } else { 1.0 };
    let target_short = (APP_MIN_SHORT_EDGE * safe_scale).min(short);
    let factor = target_short / short;
    (
        (w_f * factor).round().clamp(1.0, w_f) as u32,
        (h_f * factor).round().clamp(1.0, h_f) as u32,
    )
}

fn app_size(current: u32, width: u32, height: u32, scale: f64, ratio: f64) -> (u32, u32) {
    let safe_scale = if scale.is_finite() && scale > 0.0 { scale } else { 1.0 };
    let safe_ratio = if ratio.is_finite() && ratio > 0.0 { ratio } else { 1.0 };
    let (min_w_logical, _) = app_logical_min_size(safe_ratio);
    let min_width = safe_scale * min_w_logical;
    let target = f64::from(current)
        .max(min_width)
        .min(f64::from(width))
        .min(f64::from(height) * safe_ratio);
    (target.round().max(1.) as u32, (target / safe_ratio).round().max(1.) as u32)
}

fn fit_application_size(
    work_area: (u32, u32),
    scale: f64,
    target_logical: LogicalSize<f64>,
    user_zoomed: bool,
) -> (u32, u32) {
    let safe_scale = if scale.is_finite() && scale > 0.0 { scale } else { 1.0 };
    let max_share = if user_zoomed {
        APP_USER_ZOOM_MAX_SHARE
    } else {
        APP_AUTO_FIT_MAX_SHARE
    };
    let max_w = (f64::from(work_area.0.max(1)) * max_share).round().max(1.0) as u32;
    let max_h = (f64::from(work_area.1.max(1)) * max_share).round().max(1.0) as u32;
    let lw = target_logical.width.max(1.0);
    let lh = target_logical.height.max(1.0);
    let ratio = lw / lh;
    let desired_w = (lw * safe_scale).round().max(1.0) as u32;
    app_size(desired_w, max_w, max_h, safe_scale, ratio)
}

fn clamp_window_position_in_work_area(
    pos: (i32, i32),
    outer_size: (u32, u32),
    area_pos: (i32, i32),
    area_size: (u32, u32),
) -> (i32, i32) {
    let min_x = area_pos.0;
    let min_y = area_pos.1;
    let max_x = area_pos.0 + (area_size.0.saturating_sub(outer_size.0)) as i32;
    let max_y = area_pos.1 + (area_size.1.saturating_sub(outer_size.1)) as i32;
    (pos.0.clamp(min_x, max_x), pos.1.clamp(min_y, max_y))
}

/// 按期望逻辑尺寸自适应调整远程单应用弹出窗口大小（支持 macOS / Windows / Linux）
pub async fn fit_application(
    app: &AppHandle,
    label: &str,
    logical_w: f64,
    logical_h: f64,
    user_zoomed: bool,
) -> Result<(), Problem> {
    if !label.starts_with(APP_PREFIX)
        || !logical_w.is_finite()
        || !logical_h.is_finite()
        || logical_w <= 0.0
        || logical_h <= 0.0
    {
        return Err(Problem::failed("invalid application geometry"));
    }
    let window = window(app, label).ok_or_else(|| Problem::failed("application window closed"))?;
    let (tx, rx) = tokio::sync::oneshot::channel();
    app.run_on_main_thread(move || {
        let fit = || -> Result<(), Problem> {
            if window.is_fullscreen().unwrap_or(false) || window.is_minimized().unwrap_or(false) {
                return Ok(());
            }
            let monitor = window
                .current_monitor()
                .map_err(Problem::failed)?
                .ok_or_else(|| Problem::failed("monitor unavailable"))?;
            let area = monitor.work_area();
            let scale = monitor.scale_factor();
            let current = window.inner_size().map_err(Problem::failed)?;
            let outer = window.outer_size().unwrap_or(current);
            let chrome_w = outer.width.saturating_sub(current.width);
            let chrome_h = outer.height.saturating_sub(current.height);
            let avail = (
                area.size.width.saturating_sub(chrome_w).max(1),
                area.size.height.saturating_sub(chrome_h).max(1),
            );
            let (w, h) = fit_application_size(
                avail,
                scale,
                LogicalSize::new(logical_w, logical_h),
                user_zoomed,
            );
            let (min_w, min_h) = app_min_size(w, h, scale);
            window
                .set_min_size(Some(PhysicalSize::new(min_w, min_h)))
                .map_err(Problem::failed)?;
            #[cfg(target_os = "macos")]
            {
                let ptr = window.ns_window().map_err(Problem::failed)?;
                let ns = unsafe { ptr.cast::<objc2_app_kit::NSWindow>().as_ref() }
                    .ok_or_else(|| Problem::failed("application window unavailable"))?;
                ns.setContentAspectRatio(objc2_core_foundation::CGSize::new(logical_w, logical_h));
            }
            window
                .set_size(PhysicalSize::new(w, h))
                .map_err(Problem::failed)?;
            if let Ok(pos) = window.outer_position() {
                let target_outer = (w.saturating_add(chrome_w), h.saturating_add(chrome_h));
                let clamped = clamp_window_position_in_work_area(
                    (pos.x, pos.y),
                    target_outer,
                    (area.position.x, area.position.y),
                    (area.size.width, area.size.height),
                );
                if clamped != (pos.x, pos.y) {
                    let _ = window.set_position(PhysicalPosition::new(clamped.0, clamped.1));
                }
            }
            Ok(())
        };
        let _ = tx.send(fit());
    })
    .map_err(Problem::failed)?;
    rx.await.map_err(Problem::failed)?
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn application_follows_the_console_but_desktop_prefers_an_unused_display() {
        let screens = [(false, true), (false, false), (true, true)];
        let pick = |label: &str| screens.iter().enumerate()
            .min_by_key(|(_, (console, taken))| display_rank(label, *console, *taken))
            .map(|(i, _)| i);
        assert_eq!(pick("popout-app-test"), Some(2));
        assert_eq!(pick("popout-desktop"), Some(1));
        assert!(display_rank("popout-desktop", false, true) < display_rank("popout-desktop", true, false));
    }

    #[test]
    fn initial_app_size_enforces_85_percent_breathing_margin_and_comfortable_floor() {
        let browser = LogicalSize::new(1433., 859.);
        // Large studio display (5120x2800 @2x -> 85% = 4352x2380): opens at exact Retina source size
        assert_eq!(initial_app_size(browser, 2.0, 5120, 2800), (2866, 1718));
        // Laptop Retina work area (2880x1750 @2x -> 85% = 2448x1487.5): leaves >=15% breathing margin
        assert_eq!(initial_app_size(browser, 2.0, 2880, 1750), (2448, 1467));
        // 1.5x HiDPI Windows display (2880x1560 @1.5x -> 85% = 2448x1326): fits at exact 1.5x logical size
        assert_eq!(
            initial_app_size(LogicalSize::new(900., 620.), 1.5, 2880, 1560),
            (1350, 930)
        );
        // 1x 1080p display (1920x1040 -> 85% = 1632x884): 1433x859 fits cleanly at 1:1
        assert_eq!(initial_app_size(browser, 1.0, 1920, 1040), (1433, 859));
        // User-remembered size allows up to 92% of work area (2560x1440 @2x -> 92% = 2355x1325)
        assert_eq!(
            initial_app_size_for(LogicalSize::new(1150., 640.), 2.0, 2560, 1440, true, false),
            (2300, 1280)
        );

        // Compact 300x190 pt child dialog (`is_child = true`) opens at exact 1:1 native size
        // (300x190 @1x, 600x380 @2x), NEVER upscaled by the 340x480 root floor to 537x340!
        assert_eq!(
            initial_app_size_for(LogicalSize::new(300., 190.), 1.0, 1920, 1080, false, true),
            (300, 190)
        );
        assert_eq!(
            initial_app_size_for(LogicalSize::new(300., 190.), 2.0, 2880, 1750, false, true),
            (600, 380)
        );

        // Tiny QR/utility root dialog (240x320 pt, `is_child = false`) boosts proportionally to >=340 short & >=480 long (360x480 pt)
        assert_eq!(
            initial_app_size(LogicalSize::new(240., 320.), 1.0, 1920, 1080),
            (360, 480)
        );
        assert_eq!(
            initial_app_size(LogicalSize::new(240., 320.), 2.0, 2880, 1750),
            (720, 960)
        );
        // Ultra-wide (10:1) & ultra-tall (1:4) windows boosted by floor still strictly obey 85% work-area cap
        let (uw, uh) = initial_app_size(LogicalSize::new(1600., 160.), 1.0, 1440, 860);
        assert_eq!((uw, uh), (1224, 122));
        assert!(uw <= (1440.0 * 0.85) as u32 && uh <= (860.0 * 0.85) as u32);
        let (tw, th) = initial_app_size(LogicalSize::new(160., 640.), 1.0, 1440, 860);
        assert_eq!((tw, th), (183, 731));
        assert!(tw <= (1440.0 * 0.85) as u32 && th <= (860.0 * 0.85) as u32);
    }

    #[test]
    fn application_size_respects_work_area_and_minimum_content_size() {
        assert_eq!(app_size(400, 1920, 1080, 1., 4.), (480, 120));
        assert_eq!(app_size(1200, 1920, 1080, 1., 0.5), (540, 1080));
        assert_eq!(app_size(800, 2560, 1600, 2., 4.), (960, 240));
        assert_eq!(app_size(1200, 1000, 700, 1., 2.), (1000, 500));
        assert_eq!(app_min_size(1440, 144, 1.), (1200, 120));
        assert_eq!(app_min_size(180, 1800, 2.), (180, 1800));
    }

    #[test]
    fn application_min_size_preserves_standard_tall_and_ultrawide_aspect_ratios() {
        let cases = [
            // (name, target_w, target_h, scale, expected_min_w, expected_min_h)
            ("16:10 @1x", 1280u32, 800u32, 1.0, 192u32, 120u32),
            ("16:10 @2x", 2560, 1600, 2.0, 384, 240),
            ("1:3 tall @1x", 360, 1080, 1.0, 120, 360),
            ("1:3 tall @2x capped", 180, 540, 2.0, 180, 540),
            ("8:1 ultrawide @1x", 1600, 200, 1.0, 960, 120),
            ("8:1 ultrawide @1x small work area", 800, 100, 1.0, 800, 100),
            ("8:1 ultrawide @2x", 3200, 400, 2.0, 1920, 240),
        ];
        for (name, w, h, scale, exp_w, exp_h) in cases {
            let (min_w, min_h) = app_min_size(w, h, scale);
            assert_eq!((min_w, min_h), (exp_w, exp_h), "{name}");
            assert!(min_w <= w && min_h <= h, "{name}: min exceeds window");
            let expected_ratio = f64::from(w) / f64::from(h);
            let actual_ratio = f64::from(min_w) / f64::from(min_h);
            assert!(
                (actual_ratio - expected_ratio).abs() < 1e-6,
                "{name}: ratio drift {actual_ratio} vs {expected_ratio}"
            );
        }

        // app_size respects the proportional minimum for 1:3 and 8:1 without inflating above work area
        assert_eq!(app_size(80, 1920, 1080, 1.0, 1.0 / 3.0), (120, 360));
        assert_eq!(app_size(400, 1920, 1080, 1.0, 8.0), (960, 120));
        assert_eq!(app_size(1200, 800, 600, 1.0, 8.0), (800, 100));
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn application_page_requires_own_origin_and_a_valid_window_label() {
        let label = |url: &str| label_of(&Url::parse(url).unwrap());
        assert_eq!(label("tauri://localhost/app-window.html?popout-app-a-1").as_deref(),
            Some("popout-app-a-1"));
        assert_eq!(label("tauri://localhost/app-window.html?popout-app-saved-a-1").as_deref(),
            Some("popout-app-saved-a-1"));
        assert_eq!(label("tauri://localhost/app-window.html?popout-app-child-a-1").as_deref(),
            Some("popout-app-child-a-1"));
        for url in [
            "tauri://localhost/app-window.html?popout-app-",
            "tauri://localhost/app-window.html?popout-app-saved-",
            "tauri://localhost/app-window.html?popout-app-child-",
            "tauri://localhost/app-window.html?popout-app-one%2Ftwo",
            "tauri://localhost/app-window.html?popout-phone-one",
            "tauri://localhost/app-window.html?popout-app-one#other",
            "tauri://localhost/index.html?popout-app-one",
            "https://localhost/app-window.html?popout-app-one",
            "tauri://example.org/app-window.html?popout-app-one",
        ] {
            assert_eq!(label(url), None, "{url}");
        }
    }

    #[test]
    fn only_popout_labels_are_accepted() {
        let label = |s: &str| label_of(&Url::parse(s).unwrap());
        assert_eq!(
            label("about:blank#popout-k2x9-3").as_deref(),
            Some("popout-k2x9-3")
        );
        assert_eq!(label("about:blank"), None);
        assert_eq!(label("about:blank#popout-"), None);
        assert_eq!(label("about:blank#main"), None);
        assert_eq!(label("about:blank#popout-A"), None);
        assert_eq!(label("about:blank#popout-a/b"), None);
        assert_eq!(label("https://example.com/#popout-a"), None);
        assert_eq!(
            label(&format!("about:blank#popout-{}", "a".repeat(64))),
            None
        );
    }

    #[test]
    fn fit_application_size_round_trips_landscape_chat_and_portrait_image_viewer_and_preserves_user_zoom() {
        let area = (2560, 1440);
        let qq_logical = LogicalSize::new(1572.0, 859.0);
        let viewer_logical = LogicalSize::new(620.0, 823.0);

        // Auto-fit caps inside 88% of work_area (2253x1267 px @2x)
        let initial = fit_application_size(area, 2.0, qq_logical, false);
        assert_eq!(initial, (2253, 1231));

        // Tall portrait image viewer clamps height to 88% of work_area (1267 px)
        let viewer = fit_application_size(area, 2.0, viewer_logical, false);
        assert_eq!(viewer, (954, 1267));

        // Closing the portrait viewer restores the full comfortable chat window size rather than staying narrow.
        let restored = fit_application_size(area, 2.0, qq_logical, false);
        assert_eq!(restored, initial);

        // User manually zoomed larger (e.g. 1200x655.5 pt = 2400x1311 px, >88% but <=96% = 2458x1382 px):
        // preserved across fits without being chopped down to 88%.
        let zoomed = fit_application_size(area, 2.0, LogicalSize::new(1200.0, 655.5), true);
        assert_eq!(zoomed, (2400, 1311));
    }

    #[test]
    fn clamp_window_position_pulls_bottom_right_overflow_back_into_work_area() {
        // Already inside work area: untouched
        assert_eq!(
            clamp_window_position_in_work_area((300, 200), (1400, 900), (0, 25), (2560, 1415)),
            (300, 200)
        );
        // Expanded near bottom-right corner: pulled back inside right/bottom edges
        assert_eq!(
            clamp_window_position_in_work_area((2000, 800), (1400, 900), (0, 25), (2560, 1415)),
            (1160, 540)
        );
        // Negative secondary monitor coordinates to the left of primary display
        assert_eq!(
            clamp_window_position_in_work_area((-800, 700), (1200, 800), (-1920, 0), (1920, 1040)),
            (-1200, 240)
        );
    }

    #[test]
    fn child_app_popout_cascades_over_root_window_and_clamps_to_work_area() {
        let work_pos = (0, 30);
        let work_size = (2560, 1410);
        let root_rect = ((480, 200), (1600, 1000));
        let child_outer = (960, 1200);

        // Root window centers in work_area
        assert_eq!(
            compute_app_popout_position(work_pos, work_size, (1600, 1000), None, None, 2.0),
            (480, 235)
        );

        // Child 0 centers over root_rect + 16pt (@2x = 32px) nudge, clamped inside work_area
        let c0 = compute_app_popout_position(
            work_pos,
            work_size,
            child_outer,
            Some(root_rect),
            Some(0),
            2.0,
        );
        // Root center = (1280, 700); child centered = (800, 100) + (32, 32) = (832, 132)
        assert_eq!(c0, (832, 132));

        // Child 1 cascades further by +24pt (@2x = +48px) -> (880, 180)
        let c1 = compute_app_popout_position(
            work_pos,
            work_size,
            child_outer,
            Some(root_rect),
            Some(1),
            2.0,
        );
        assert_eq!(c1, (880, 180));

        // Near bottom-right corner of work_area, child cascade clamps cleanly inside work_area
        let near_edge_root = ((1500, 400), (1000, 900));
        let c_edge = compute_app_popout_position(
            work_pos,
            work_size,
            child_outer,
            Some(near_edge_root),
            Some(2),
            2.0,
        );
        assert!(
            c_edge.0 >= work_pos.0
                && c_edge.0 + child_outer.0 as i32 <= work_pos.0 + work_size.0 as i32
        );
        assert!(
            c_edge.1 >= work_pos.1
                && c_edge.1 + child_outer.1 as i32 <= work_pos.1 + work_size.1 as i32
        );
    }
}
