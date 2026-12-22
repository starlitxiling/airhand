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
/// 远程单应用独立窗口的 label 前缀：优先按远端窗口原始像素比例打开
pub(crate) const APP_PREFIX: &str = "popout-app-";
/// 新窗口占它所在显示器可用区域的多少
const SHARE: f64 = 0.8;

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
        (260.0, 160.0)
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
        .disable_drag_drop_handler()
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
        if query.strip_prefix(APP_PREFIX)?.is_empty() {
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

#[cfg(target_os = "macos")]
fn initial_app_size(points: LogicalSize<f64>, dpr: f64, width: u32, height: u32) -> (u32, u32) {
    let scale = dpr.min(f64::from(width) / points.width).min(f64::from(height) / points.height);
    ((points.width * scale).round() as u32, (points.height * scale).round() as u32)
}

fn place(app: &AppHandle, window: &WebviewWindow, size: Option<LogicalSize<f64>>) {
    let monitors = window.available_monitors().unwrap_or_default();
    let console = app
        .get_webview_window(crate::CONSOLE)
        .and_then(|c| c.current_monitor().ok().flatten());
    let taken: Vec<Monitor> = app
        .webview_windows()
        .into_iter()
        .filter(|(label, _)| label.starts_with(PREFIX) && label != window.label())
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
    let (w, h) = match size {
        #[cfg(target_os = "macos")]
        Some(s) if s.width > 0.0 && s.height > 0.0 => {
            initial_app_size(s, target.scale_factor(), area.size.width, area.size.height)
        }
        #[cfg(not(target_os = "macos"))]
        Some(s) if s.width > 0.0 && s.height > 0.0 => {
            let scale = target
                .scale_factor()
                .min(f64::from(area.size.width) * 0.9 / s.width)
                .min(f64::from(area.size.height) * 0.85 / s.height);
            (
                (s.width * scale).round() as u32,
                (s.height * scale).round() as u32,
            )
        }
        _ => (
            (f64::from(area.size.width) * SHARE).round() as u32,
            (f64::from(area.size.height) * SHARE).round() as u32,
        ),
    };
    let x = area.position.x + ((area.size.width.saturating_sub(w)) / 2) as i32;
    let y = area.position.y + ((area.size.height.saturating_sub(h)) / 2) as i32;
    // 先挪过去再改大小：两个显示器的缩放不一样时，挪过去之后系统会按新的缩放改一次大小
    let _ = window.set_position(PhysicalPosition::new(x, y));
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

#[cfg(target_os = "macos")]
pub(super) fn app_min_size(w: u32, h: u32, scale: f64) -> (u32, u32) {
    (w.min((260. * scale).round() as u32), h.min((160. * scale).round() as u32))
}

#[cfg(target_os = "macos")]
pub(super) fn app_size(current: u32, width: u32, height: u32, scale: f64, ratio: f64) -> (u32, u32) {
    let min_width = scale * 260_f64.max(160. * ratio);
    let target = f64::from(current).max(min_width).min(width.into()).min(f64::from(height) * ratio);
    (target.round().max(1.) as u32, (target / ratio).round().max(1.) as u32)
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

    #[cfg(target_os = "macos")]
    #[test]
    fn open_at_retina_source_size_if_it_fits_the_work_area() {
        let points = LogicalSize::new(1433., 859.);
        assert_eq!(initial_app_size(points, 2., 2940, 1790), (2866, 1718));
        assert_eq!(initial_app_size(points, 2., 2560, 1440), (2402, 1440));
        assert_eq!(initial_app_size(points, 1., 1920, 1080), (1433, 859));
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn application_size_respects_work_area_and_minimum_content_size() {
        assert_eq!(app_size(400, 1920, 1080, 1., 4.), (640, 160));
        assert_eq!(app_size(1200, 1920, 1080, 1., 0.5), (540, 1080));
        assert_eq!(app_size(800, 2560, 1600, 2., 4.), (1280, 320));
        assert_eq!(app_size(1200, 1000, 700, 1., 2.), (1000, 500));
        assert_eq!(app_min_size(1440, 144, 1.), (260, 144));
        assert_eq!(app_min_size(180, 1800, 2.), (180, 320));
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn application_page_requires_own_origin_and_a_valid_window_label() {
        let label = |url: &str| label_of(&Url::parse(url).unwrap());
        assert_eq!(label("tauri://localhost/app-window.html?popout-app-a-1").as_deref(),
            Some("popout-app-a-1"));
        for url in [
            "tauri://localhost/app-window.html?popout-app-",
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
}
