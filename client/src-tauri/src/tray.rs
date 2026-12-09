//! 系统托盘：图标 + 一个很短的菜单。所有设置、配对码、谁在控制本机这些都在主窗口里（见 `client/src/components/HomeView.tsx`、
//! `SettingsView.tsx`），托盘只留随手要用的：
//!
//! * 第一行是本机的控制码（没连上服务器时是现在的状态），一眼看得到；
//! * 打开 Airhand（Windows / Linux 上单击图标也是）、复制控制码；
//! * 有人在控制本机时：谁在控制、一键全部断开；防窥隐私屏开着时可一键关闭；
//! * 有要处理的事（macOS 没给权限、被控端服务没运行、配对暂停了）：一项"打开 Airhand 处理"；
//! * 检查更新与退出 Airhand。
//!
//! 被控端一直运行，打开主窗口也不停：菜单和图标显示的总是被控端的状态（主窗口的控制端自己显示它和服务器的连接）。

use std::sync::OnceLock;

use tauri::image::Image;
use tauri::menu::{Menu, MenuItem, PredefinedMenuItem};
use tauri::tray::{MouseButton, MouseButtonState, TrayIcon, TrayIconBuilder, TrayIconEvent};
use tauri::{AppHandle, Wry};

use crate::status::AppStatus;
use airhand_link::ServerState;

const TRAY_ID: &str = "airhand";
static ICON_PNG: &[u8] = include_bytes!("../icons/tray.png");

fn icon_online() -> Image<'static> {
    static IMG: OnceLock<Image<'static>> = OnceLock::new();
    IMG.get_or_init(|| Image::from_bytes(ICON_PNG).expect("tray icon").to_owned())
        .clone()
}

/// 未连接时使用灰色图标（运行时由彩色图标去色生成，不需要额外资源文件）。
fn icon_offline() -> Image<'static> {
    static IMG: OnceLock<Image<'static>> = OnceLock::new();
    IMG.get_or_init(|| {
        let src = icon_online();
        let mut rgba = src.rgba().to_vec();
        for px in rgba.as_chunks_mut::<4>().0 {
            let l = (px[0] as u32 * 30 + px[1] as u32 * 59 + px[2] as u32 * 11) / 100;
            let l = (l * 3 / 4 + 40).min(255) as u8;
            px[0] = l;
            px[1] = l;
            px[2] = l;
            px[3] = (px[3] as u32 * 85 / 100) as u8;
        }
        Image::new_owned(rgba, src.width(), src.height())
    })
    .clone()
}

/// 能否显示托盘图标。
///
/// Linux 的托盘图标依赖 AppIndicator 库（运行时动态加载），没有安装时 tray-icon 会直接 panic
/// （发布版 panic 即退出），所以先检查一下：没有的话不显示托盘，被控端照常工作，控制码写在日志里。
pub fn available() -> bool {
    #[cfg(target_os = "linux")]
    {
        let names = [
            c"libayatana-appindicator3.so.1",
            c"libappindicator3.so.1",
            c"libayatana-appindicator3.so",
            c"libappindicator3.so",
        ];
        let found = names.iter().any(|n| unsafe {
            let h = libc::dlopen(n.as_ptr(), libc::RTLD_LAZY | libc::RTLD_LOCAL);
            if !h.is_null() {
                libc::dlclose(h);
            }
            !h.is_null()
        });
        if !found {
            tracing::warn!(
                "AppIndicator library not found, can't show the tray icon (install libayatana-appindicator3-1); the control code is logged below"
            );
        }
        found
    }
    #[cfg(not(target_os = "linux"))]
    true
}

pub fn create(app: &AppHandle) -> tauri::Result<TrayIcon> {
    let st = AppStatus::default();
    let builder = TrayIconBuilder::with_id(TRAY_ID);
    // Linux 的 AppIndicator 只接受图标文件：放到单独的临时目录里，退出时整个删掉
    #[cfg(target_os = "linux")]
    let builder = builder.temp_dir_path(crate::ephemeral::process_dir().join("tray"));
    builder
        .icon(icon_offline())
        .tooltip("Airhand")
        .menu(&build_menu(app, &st)?)
        // macOS 的菜单栏图标点一下就是菜单（菜单里有"打开 Airhand"）；Windows / Linux 左键单击打开主窗口，右键是菜单
        .show_menu_on_left_click(cfg!(target_os = "macos"))
        .on_menu_event(|app, event| crate::on_menu(app, event.id().as_ref()))
        .on_tray_icon_event(|tray, event| {
            if cfg!(target_os = "macos") {
                return;
            }
            if let TrayIconEvent::Click {
                button: MouseButton::Left,
                button_state: MouseButtonState::Up,
                ..
            } = event
            {
                crate::open_console(tray.app_handle());
            }
        })
        .build(app)
}

/// macOS 卸载时：先拿掉菜单栏图标。AppKit 移除图标时会改写 App 自己的偏好设置（清掉图标的位置等），
/// 要在删偏好设置之前做，删完之后再移除会留下一个空的偏好设置文件（见 `uninstall::remove_preferences`）
#[cfg(target_os = "macos")]
pub fn remove(app: &AppHandle) {
    drop(app.remove_tray_by_id(TRAY_ID));
}

/// 菜单栏程序没有前台窗口，把选目录面板、提示和卸载确认带到用户面前。
#[cfg(target_os = "macos")]
pub fn front_panel(mtm: objc2::MainThreadMarker, window: &objc2_app_kit::NSWindow) {
    #[allow(deprecated)]
    objc2_app_kit::NSApplication::sharedApplication(mtm).activateIgnoringOtherApps(true);
    window.setLevel(objc2_app_kit::NSModalPanelWindowLevel);
}

fn label(app: &AppHandle, text: impl AsRef<str>) -> tauri::Result<MenuItem<Wry>> {
    MenuItem::new(app, text, false, None::<&str>)
}

fn item(app: &AppHandle, id: &str, text: String) -> tauri::Result<MenuItem<Wry>> {
    MenuItem::with_id(app, id, text, true, None::<&str>)
}

/// Windows 安装版：没连上服务里的被控端时，被控端的状态没有意义
fn host_known(st: &AppStatus) -> bool {
    st.service.is_none_or(|s| s.connected)
}

/// 菜单第一行：控制码，或者现在为什么没有
fn headline(st: &AppStatus) -> String {
    if !host_known(st) {
        return match st.service {
            Some(s) if !s.running => tr!("被控端服务未运行", "Host service isn't running"),
            Some(s) if s.elsewhere => tr!(
                "被控端在屏幕前的另一个用户那里运行",
                "The host runs for the other user at the screen"
            ),
            _ => tr!("被控端服务正在启动…", "Host service is starting…"),
        };
    }
    match (&st.host.server, st.host.code) {
        (ServerState::Connected, Some(code)) => {
            let code = airhand_proto::format_code(code);
            tr!("控制码  {code}", "Control code  {code}")
        }
        (ServerState::Connected, None) | (ServerState::Connecting, _) => {
            tr!("正在连接服务器…", "Connecting to the server…")
        }
        (ServerState::Disconnected { .. }, _) => {
            tr!("未连接服务器", "Not connected to the server")
        }
    }
}

/// 有要用户处理的事：菜单里提示，点一下打开主窗口（主窗口的主页上说明了怎么办）
fn needs_attention(st: &AppStatus) -> bool {
    if st.service.is_some_and(|s| !s.connected && !s.running) {
        return true;
    }
    if host_known(st) && st.host.pairing_locked {
        return true;
    }
    #[cfg(target_os = "macos")]
    {
        let p = crate::host::macos::permissions();
        if !p.screen || !p.input {
            return true;
        }
    }
    false
}

fn build_menu(app: &AppHandle, st: &AppStatus) -> tauri::Result<Menu<Wry>> {
    let menu = Menu::new(app)?;
    menu.append(&label(app, headline(st))?)?;
    let controllers = if host_known(st) {
        st.host.controllers.len()
    } else {
        0
    };
    if controllers > 0 {
        menu.append(&label(app, format!("● {}", controlled_by(controllers)))?)?;
    }
    menu.append(&PredefinedMenuItem::separator(app)?)?;

    if needs_attention(st) {
        menu.append(&item(
            app,
            "attention",
            tr!(
                "⚠ 有需要处理的问题，打开 Airhand 查看",
                "⚠ Something needs your attention, open Airhand"
            ),
        )?)?;
    }
    menu.append(&item(app, "open", tr!("打开 Airhand", "Open Airhand"))?)?;
    if host_known(st) && st.host.server == ServerState::Connected && st.host.code.is_some() {
        menu.append(&item(app, "copy_code", tr!("复制控制码", "Copy control code"))?)?;
    }
    if controllers > 0 {
        menu.append(&item(
            app,
            "kick_all",
            tr!("断开所有控制端", "Disconnect all controllers"),
        )?)?;
    }
    if host_known(st) && st.host.privacy_screen {
        menu.append(&item(
            app,
            "disable_privacy",
            tr!("关闭隐私屏", "Disable privacy screen"),
        )?)?;
    }
    // macOS：对方复制了文件、本机要粘贴时选个地方存（见 clipfiles::macos）。只在有文件可接收、正在接收时出现
    #[cfg(target_os = "macos")]
    {
        if let Some(progress) = crate::clipfiles::macos::progress_label() {
            menu.append(&label(app, progress)?)?;
        }
        let (id, title, enabled) = crate::clipfiles::macos::menu_item();
        if enabled {
            menu.append(&MenuItem::with_id(app, id, title, true, None::<&str>)?)?;
        }
    }
    menu.append(&item(
        app,
        "check_update",
        tr!("检查更新…", "Check for Updates…"),
    )?)?;

    menu.append(&PredefinedMenuItem::separator(app)?)?;
    menu.append(&item(app, "quit", tr!("退出 Airhand", "Quit Airhand"))?)?;
    Ok(menu)
}

fn controlled_by(n: usize) -> String {
    match n {
        1 => tr!("正在被 1 个控制端控制", "Being controlled by 1 controller"),
        _ => tr!(
            "正在被 {n} 个控制端控制",
            "Being controlled by {n} controllers"
        ),
    }
}

pub fn refresh(app: &AppHandle, st: &AppStatus) {
    let Some(tray) = app.tray_by_id(TRAY_ID) else {
        return;
    };
    if let Ok(menu) = build_menu(app, st) {
        let _ = tray.set_menu(Some(menu));
    }
    let online = host_known(st) && st.host.server == ServerState::Connected;
    let _ = tray.set_icon(Some(if online {
        icon_online()
    } else {
        icon_offline()
    }));
    let controllers = st.host.controllers.len();
    let mut tip = format!("Airhand · {}", headline(st));
    if host_known(st) && controllers > 0 {
        tip = format!("{tip}\n{}", controlled_by(controllers));
    }
    let _ = tray.set_tooltip(Some(tip));
}
