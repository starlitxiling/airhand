//! Airhand 客户端：同一个二进制既是被控端也是控制端。
//!
//! * 启动后默认是**被控端**：只有托盘图标，没有任何窗口；
//! * 托盘菜单可切换为**控制端**：打开现代化控制台，可同时控制多台电脑；
//! * Windows 需要安装：被控端作为系统服务运行（见 `winsvc`），托盘只负责显示和操作；
//!   调试构建直接运行时被控端在本进程里运行。macOS / Linux 的被控端一直在本进程里运行；
//! * macOS 的登录时自动启动是系统的登录项（见 [`login_item`]），第一次从"应用程序"文件夹运行时默认打开；
//! * 配置和数据只有一个 `config.toml`（见 [`config`]）：服务器设置、本机的控制码、控制台的"我的设备"
//!   （见 [`devices`]）。Windows 在安装目录，macOS 在 `~/Library/Application Support/app.airhand.client/`，
//!   Linux 在 `~/.config/airhand/`；被删掉了会自动重新生成。其余运行时产生的文件退出时删除（见 [`ephemeral`]）；
//! * 界面支持中文 / 英文，默认跟随系统语言，选过的记在 `config.toml` 里（见 [`i18n`]）。

// 最先声明：其它模块都要用到 `tr!`
#[macro_use]
mod i18n;
mod clipboard;
mod clipboard_history;
mod clipboard_img;
mod clipfiles;
mod config;
mod console;
mod devices;
mod display_topo;
#[cfg(test)]
mod e2e;
mod ephemeral;
mod flow;
mod fullscreen;
pub mod host;
mod ipad_display;
#[cfg(target_os = "macos")]
mod keygrab;
#[cfg(windows)]
mod keygrab_win;
#[cfg(target_os = "macos")]
mod login_item;
pub mod mcp;
mod placement;
mod pointer;
mod popout;
mod single_instance;
mod standby;
pub mod status;
mod sysinfo;
mod tray;
#[cfg(target_os = "macos")]
mod uninstall;
mod unlock;
mod updater;
#[cfg(windows)]
mod winsvc;
mod wol;

use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use airhand_link::secure::Identity;
use airhand_link::{Problem, ServerState};
use serde::Serialize;
use tauri::webview::{PermissionKind, PermissionResponse};
use tauri::{AppHandle, Emitter, Manager, RunEvent, WebviewUrl, WebviewWindowBuilder, WindowEvent};
use tracing::{info, warn};

use host::{HostCmd, HostService};
use i18n::Lang;
use status::{Mode, StatusHub};

const CONSOLE: &str = "main";

/// 正在退出（或卸载）：关掉控制台时不再切回被控端（见 [`on_console_destroyed`]）
static EXITING: AtomicBool = AtomicBool::new(false);

pub struct AppState {
    hub: StatusHub,
    services: Mutex<Services>,
    console_opening: AtomicBool,
    webview_dirs: Mutex<Vec<PathBuf>>,
    /// Windows 安装版：被控端在系统服务里运行（托盘只负责显示和操作）
    #[cfg_attr(not(windows), allow(dead_code))]
    service_mode: bool,
    /// 控制台连过来的 WebSocket 地址（第一次要的时候开始监听，见 [`console`]）
    console: tokio::sync::OnceCell<String>,
    /// 桌面端本机加密解锁熔断器与单会话互斥协调器
    unlock: Arc<unlock::UnlockCoordinator>,
    /// 从托盘点击“打开壁纸预览面板…”冷启动控制台时，待前端就绪后补发打开弹窗事件
    pending_open_privacy_wallpaper_modal: AtomicBool,
}

#[derive(Default)]
struct Services {
    host: Option<Hosting>,
    /// 控制端模式：控制台的身份（端到端加密）。控制端服务每个控制台连接一个，在 [`console`] 里
    controller: Option<Identity>,
}

/// 被控端在哪里运行
enum Hosting {
    /// 本进程里
    InProcess(HostService),
    /// Windows 安装版：系统服务里，托盘经命名管道和它通信
    #[cfg(windows)]
    Service(winsvc::ipc::AgentLink),
}

/// 托盘菜单里对配对的操作
#[derive(Debug, Clone, Copy)]
enum PairingCmd {
    /// 换一个配对码（暂停了的配对随之恢复）
    NewCode,
    /// 忘掉所有配对过的控制端
    Forget,
}

impl Hosting {
    fn send(&self, cmd: HostCmd) {
        match self {
            Hosting::InProcess(h) => h.send(cmd),
            #[cfg(windows)]
            Hosting::Service(link) => link.send(match cmd {
                HostCmd::KickAll => winsvc::ipc::ToAgent::KickAll,
                HostCmd::NewCode => winsvc::ipc::ToAgent::NewCode,
            }),
        }
    }

    fn pairing(&self, cmd: PairingCmd) {
        match self {
            Hosting::InProcess(h) => {
                let gate = h.gate().clone();
                // 要写配置文件，不在主线程上做
                std::thread::spawn(move || match cmd {
                    PairingCmd::NewCode => gate.new_pairing_code(),
                    PairingCmd::Forget => gate.forget_paired(),
                });
            }
            #[cfg(windows)]
            Hosting::Service(link) => link.send(match cmd {
                PairingCmd::NewCode => winsvc::ipc::ToAgent::NewPairingCode,
                PairingCmd::Forget => winsvc::ipc::ToAgent::ForgetPaired,
            }),
        }
    }

    fn disable_privacy(&self) {
        match self {
            Hosting::InProcess(_) => {
                std::thread::spawn(host::privacy::disable_all_local);
            }
            #[cfg(windows)]
            Hosting::Service(link) => link.send(winsvc::ipc::ToAgent::DisablePrivacyScreen),
        }
    }

    fn set_privacy_wallpaper(&self, path: Option<String>) {
        match self {
            Hosting::InProcess(_) => {
                std::thread::spawn(move || {
                    if let Err(e) = host::privacy::select_privacy_wallpaper(path) {
                        warn!("can't update privacy wallpaper: {e:#}");
                    }
                });
            }
            #[cfg(windows)]
            Hosting::Service(link) => {
                link.send(winsvc::ipc::ToAgent::SetPrivacyWallpaper { path });
            }
        }
    }

    fn clear_privacy_wallpaper_history(&self) {
        match self {
            Hosting::InProcess(_) => {
                std::thread::spawn(move || {
                    if let Err(e) = host::privacy::clear_privacy_wallpaper_history() {
                        warn!("can't clear privacy wallpaper history: {e:#}");
                    }
                });
            }
            #[cfg(windows)]
            Hosting::Service(link) => {
                link.send(winsvc::ipc::ToAgent::ClearPrivacyWallpaperHistory);
            }
        }
    }
}

// ───────────────────────────── 模式切换 ─────────────────────────────

/// 切换控制台服务状态（不涉及窗口）。Windows、macOS 与 Linux 上的被控端均全程在后台保持在线，
/// 打开控制台时不再停掉本机被控端，保证本机操控其他设备的同时仍可被远端或 AI MCP 连接。
fn switch_services(app: &AppHandle, mode: Mode) {
    let state = app.state::<AppState>();
    let current = state.hub.borrow().mode;
    if current != mode {
        info!(?mode, "switching mode");
        let mut sv = state.services.lock().unwrap();
        sv.controller = None;
        state.hub.send_modify(|s| {
            s.mode = mode;
            s.controller = ServerState::Connecting;
        });
        if mode == Mode::Controller {
            // 控制台的身份（端到端加密）：第一次用时生成，记进 config.toml。
            // 控制端服务在控制台连上来时启动（见 console）
            let (identity, new_key) = config::controller_identity();
            if let Some(key) = new_key {
                save_controller_key(&sv, key);
            }
            sv.controller = Some(identity);
        }
    }
}

/// 记下控制台新生成的身份。Windows 安装版：配置文件由服务里的被控端维护，经命名管道交给它写
#[cfg_attr(not(windows), allow(unused_variables))]
fn save_controller_key(sv: &Services, key: String) {
    #[cfg(windows)]
    if let Some(Hosting::Service(link)) = &sv.host {
        link.send(winsvc::ipc::ToAgent::SaveControllerKey { key });
        return;
    }
    std::thread::spawn(move || {
        if let Err(e) = config::save_controller_key(&key) {
            warn!("can't save the console's identity: {e:#}");
        }
    });
}

fn set_mode(app: &AppHandle, mode: Mode) {
    switch_services(app, mode);
    match mode {
        Mode::Controller => open_console(app),
        Mode::Host => {
            if let Some(w) = app.get_webview_window(CONSOLE) {
                let _ = w.destroy();
            }
        }
    }
}

/// macOS：是否在程序坞里显示图标（也决定能不能用 Command+Tab 切换到控制台）。
/// 只有托盘图标时是"辅助程序"，打开控制台时变成普通程序。
#[cfg(target_os = "macos")]
fn show_in_dock(app: &AppHandle, visible: bool) {
    let policy = if visible {
        tauri::ActivationPolicy::Regular
    } else {
        tauri::ActivationPolicy::Accessory
    };
    let _ = app.set_activation_policy(policy);
}

fn open_console(app: &AppHandle) {
    #[cfg(target_os = "macos")]
    show_in_dock(app, true);
    if let Some(w) = app.get_webview_window(CONSOLE) {
        let _ = w.unminimize();
        let _ = w.show();
        let _ = w.set_focus();
        return;
    }
    // 双击后的松键也会请求打开控制台；前一次还在异步建窗时不再创建。
    if app
        .state::<AppState>()
        .console_opening
        .swap(true, Ordering::AcqRel)
    {
        return;
    }
    let app = app.clone();
    // Windows 上在主线程同步创建 WebView2 可能死锁，放到异步任务中创建
    tauri::async_runtime::spawn(async move {
        let handle = app.clone();
        let builder =
            WebviewWindowBuilder::new(&app, CONSOLE, WebviewUrl::App("index.html".into()))
                // 把对方的一个显示器放到单独的窗口里（见 popout）
                .on_new_window(move |url, features| popout::on_new_window(&handle, url, features));
        // WebView2 / WebKitGTK 需要一个数据目录（放在临时目录里，用完删除，见 ephemeral）；
        // macOS 的 WKWebView 没有这个概念，隐私模式下不保存网页数据（WebKit 自己在系统临时目录里建的目录见 ephemeral）
        #[cfg(not(target_os = "macos"))]
        let builder = {
            let dir = ephemeral::new_dir();
            app.state::<AppState>()
                .webview_dirs
                .lock()
                .unwrap()
                .push(dir.clone());
            builder.data_directory(dir)
        };
        let builder = builder
            .title(console_title())
            // 首屏就用当前语言（之后的切换通过 lang-changed 事件通知）
            .initialization_script(format!(
                "window.__AIRHAND_LANG__ = {:?};",
                i18n::current().code()
            ))
            .inner_size(1360.0, 860.0)
            .min_inner_size(820.0, 560.0)
            .center()
            .incognito(true)
            .background_color(tauri::window::Color(9, 11, 16, 255))
            .theme(Some(tauri::Theme::Dark));
        // 无边框：标题栏就是控制台顶部的标签栏（拖动、双击最大化、窗口按钮都由界面处理）。
        // macOS 保留系统的红绿灯按钮，叠在标签栏左侧（垂直居中于 40px 高的标签栏）
        #[cfg(target_os = "macos")]
        let builder = builder
            .title_bar_style(tauri::TitleBarStyle::Overlay)
            .hidden_title(true)
            .traffic_light_position(tauri::LogicalPosition::new(16.0, 22.0));
        #[cfg(not(target_os = "macos"))]
        let builder = builder.decorations(false);
        let built = builder.build();
        match built {
            Ok(w) => {
                let _ = w.set_focus();
            }
            Err(e) => warn!("can't open the console: {e}"),
        }
        app.state::<AppState>()
            .console_opening
            .store(false, Ordering::Release);
    });
}

fn console_title() -> String {
    tr!("Airhand 控制台", "Airhand Console")
}

/// 切换界面语言（托盘菜单或控制台），记进配置文件：选过一次之后不再跟随系统语言。
fn set_lang(app: &AppHandle, lang: Lang) {
    let state = app.state::<AppState>();
    if i18n::set(lang) {
        info!(?lang, "switching UI language");
    }
    // 选的和现在的一样也记下：可能只是碰巧和系统语言一样，用户选的是它
    save_language(&state, lang);
    // 总是通知状态循环刷新托盘菜单：勾选项被点击时系统会自动翻转勾选状态，需要重建菜单恢复
    state.hub.send_modify(|_| {});
}

/// 把选的界面语言记进 config.toml。Windows 安装版：配置文件由服务里的被控端维护，经命名管道交给它写
/// （它也换成这个语言：它写进配置文件的说明按这个语言写）
fn save_language(state: &AppState, lang: Lang) {
    #[cfg(windows)]
    if state.service_mode {
        if let Some(Hosting::Service(link)) = &state.services.lock().unwrap().host {
            link.send(winsvc::ipc::ToAgent::SetLanguage { lang });
        }
        return;
    }
    #[cfg(not(windows))]
    let _ = state;
    std::thread::spawn(move || {
        if let Err(e) = config::save_language(lang) {
            warn!("can't save the UI language: {e:#}");
        }
    });
}

fn on_console_destroyed(app: &AppHandle) {
    app.state::<AppState>()
        .pending_open_privacy_wallpaper_modal
        .store(false, Ordering::Release);
    // 关闭控制台 = 回到默认的被控端模式。退出、卸载时关掉的不算：不要再启动被控端
    //（卸载时它连上服务器会把控制码写回配置文件）
    if !EXITING.load(Ordering::Acquire) {
        switch_services(app, Mode::Host);
    }
    // 弹出窗口里的画面是控制台画的，控制台没了它们也就没用了
    popout::close_all(app);
    display_topo::on_console_closed();
    #[cfg(windows)]
    {
        let st = app.state::<AppState>();
        if st.service_mode
            && let Some(Hosting::Service(link)) = &st.services.lock().unwrap().host
        {
            link.send(winsvc::ipc::ToAgent::SetDisplayStandby {
                secondary_standby: None,
                borrow_active: Some(false),
                ipad_warm_standby: None,
                secondary_placement: None,
                ipad_placement: None,
                match_primary_dpi: None,
                ipad_display_autostart: None,
                width: 0,
                height: 0,
            });
        }
    }
    #[cfg(target_os = "macos")]
    {
        // 全屏中被关掉时菜单栏和程序坞还藏着
        keygrab::stop();
        fullscreen::reset(app);
        show_in_dock(app, false);
    }
    #[cfg(windows)]
    keygrab_win::stop();
    let dirs: Vec<PathBuf> =
        std::mem::take(&mut *app.state::<AppState>().webview_dirs.lock().unwrap());
    for d in dirs {
        ephemeral::remove_in_background(d);
    }
}

pub(crate) fn on_menu(app: &AppHandle, id: &str) {
    match id {
        // Windows 安装版从被控端模式打开控制台时，也要启动控制端服务，不能只创建窗口。
        "to_controller" | "console" => set_mode(app, Mode::Controller),
        "to_host" => set_mode(app, Mode::Host),
        "lang_zh" => set_lang(app, Lang::Zh),
        "lang_en" => set_lang(app, Lang::En),
        "check_update" => updater::check_for_updates(app),
        "disable_privacy" => {
            if let Some(h) = &app.state::<AppState>().services.lock().unwrap().host {
                h.disable_privacy();
            }
        }
        "open_privacy_wallpaper_gallery" => {
            let was_open = app.get_webview_window(CONSOLE).is_some();
            set_mode(app, Mode::Controller);
            if was_open {
                let _ = app.emit("airhand://open-privacy-wallpaper-modal", ());
            } else {
                app.state::<AppState>()
                    .pending_open_privacy_wallpaper_modal
                    .store(true, Ordering::Release);
                let handle = app.clone();
                tauri::async_runtime::spawn(async move {
                    // 等待新创建的控制台窗口出现，兜底补发打开事件（正常冷启动由 privacy_wallpaper_state 消费后 180ms 触发）
                    for _ in 0..40 {
                        if handle.get_webview_window(CONSOLE).is_some() {
                            break;
                        }
                        tokio::time::sleep(Duration::from_millis(50)).await;
                    }
                    tokio::time::sleep(Duration::from_millis(1500)).await;
                    if handle
                        .state::<AppState>()
                        .pending_open_privacy_wallpaper_modal
                        .swap(false, Ordering::AcqRel)
                    {
                        let _ = handle.emit("airhand://open-privacy-wallpaper-modal", ());
                    }
                });
            }
        }
        #[cfg(target_os = "macos")]
        "set_privacy_wallpaper" => {
            let handle = app.clone();
            host::privacy::macos::pick_wallpaper_file(app, move |picked| {
                if let Some(path) = picked
                    && let Some(h) = &handle.state::<AppState>().services.lock().unwrap().host
                {
                    h.set_privacy_wallpaper(Some(path));
                }
            });
        }
        #[cfg(windows)]
        "set_privacy_wallpaper" => {
            let handle = app.clone();
            std::thread::spawn(move || {
                if let Some(path) = host::privacy::windows::pick_wallpaper_file()
                    && let Some(h) = &handle.state::<AppState>().services.lock().unwrap().host
                {
                    h.set_privacy_wallpaper(Some(path));
                }
            });
        }
        "privacy_wp_black" | "clear_privacy_wallpaper" => {
            let state = app.state::<AppState>();
            if let Some(h) = &state.services.lock().unwrap().host {
                h.set_privacy_wallpaper(None);
            }
            // 勾选项被点击时系统会自动翻转勾选状态：先按当前状态重建菜单，待后台确认后再刷新
            state.hub.send_modify(|_| {});
        }
        "clear_privacy_wallpaper_history" => {
            if let Some(h) = &app.state::<AppState>().services.lock().unwrap().host {
                h.clear_privacy_wallpaper_history();
            }
        }
        id if id.starts_with("privacy_wp_hist_") => {
            let state = app.state::<AppState>();
            let selected = id
                .strip_prefix("privacy_wp_hist_")
                .and_then(|s| s.parse::<usize>().ok())
                .and_then(|idx| {
                    state
                        .hub
                        .borrow()
                        .host
                        .privacy_wallpaper_history
                        .get(idx)
                        .cloned()
                });
            if let Some(path) = selected
                && let Some(h) = &state.services.lock().unwrap().host
            {
                h.set_privacy_wallpaper(Some(path));
            }
            state.hub.send_modify(|_| {});
        }
        "kick_all" | "new_code" => {
            let cmd = if id == "kick_all" {
                HostCmd::KickAll
            } else {
                HostCmd::NewCode
            };
            if let Some(h) = &app.state::<AppState>().services.lock().unwrap().host {
                h.send(cmd);
            }
        }
        "new_pairing" | "forget_paired" => {
            let cmd = if id == "new_pairing" {
                PairingCmd::NewCode
            } else {
                PairingCmd::Forget
            };
            if let Some(h) = &app.state::<AppState>().services.lock().unwrap().host {
                h.pairing(cmd);
            }
        }
        #[cfg(windows)]
        "autostart" => {
            let state = app.state::<AppState>();
            let current = state.hub.borrow().service.map(|s| s.autostart);
            if let (Some(current), Some(Hosting::Service(link))) =
                (current, &state.services.lock().unwrap().host)
            {
                link.send(winsvc::ipc::ToAgent::SetAutostart { on: !current });
            }
            // 勾选项被点击时系统会自动翻转勾选状态：重建菜单，以被控端确认后的设置为准
            state.hub.send_modify(|_| {});
        }
        #[cfg(windows)]
        "start_service" => {
            std::thread::spawn(|| {
                if let Err(e) = winsvc::start() {
                    warn!("can't start the Airhand service: {e:#}");
                }
            });
        }
        #[cfg(target_os = "macos")]
        "autostart" => {
            let hub = app.state::<AppState>().hub.clone();
            // 等用户允许的也算"打开"：再点一下是去系统设置里允许（菜单里就是这么写的）
            let on = hub.borrow().login_item != Some(login_item::State::On);
            login_item::run_async(move || match login_item::set(on, true) {
                Ok(s) => {
                    info!(state = ?s, "open at login changed");
                    record_login_item(s);
                    hub.send_modify(|st| st.login_item = Some(s));
                }
                Err(e) => {
                    warn!("{e}");
                    hub.send_modify(|_| {});
                }
            });
            // 勾选项被点击时系统会自动翻转勾选状态：先按原来的状态重建菜单，切换完了再刷新
            app.state::<AppState>().hub.send_modify(|_| {});
        }
        #[cfg(target_os = "macos")]
        "receive_files" => {
            let handle = app.clone();
            let _ = app.run_on_main_thread(move || clipfiles::macos::choose(&handle));
        }
        #[cfg(target_os = "macos")]
        "cancel_receive" => clipfiles::macos::cancel(),
        #[cfg(target_os = "macos")]
        "set_auto_receive_dir" => {
            let handle = app.clone();
            let _ =
                app.run_on_main_thread(move || clipfiles::macos::pick_auto_receive_dir(&handle));
        }
        #[cfg(target_os = "macos")]
        "clear_auto_receive_dir" => clipfiles::macos::set_auto_receive_dir(None),
        #[cfg(target_os = "macos")]
        "uninstall" => {
            // 对话框是模态的：等这次菜单事件处理完，再在主线程上弹出来
            let handle = app.clone();
            let _ = app.run_on_main_thread(move || uninstall_app(&handle));
        }
        #[cfg(target_os = "macos")]
        "perm_screen" => {
            host::macos::open_privacy_settings(host::macos::PrivacyPane::ScreenRecording)
        }
        #[cfg(target_os = "macos")]
        "perm_input" => host::macos::open_privacy_settings(host::macos::PrivacyPane::Accessibility),
        #[cfg(target_os = "macos")]
        "upgrade_mac_mic_driver" => {
            let hub = app.state::<AppState>().hub.clone();
            tauri::async_runtime::spawn_blocking(move || {
                match host::mic::mac_driver::install(true) {
                    Ok(st) => info!(state = %st.state, ver = ?st.loaded_version, "upgraded AirhandAudio.driver from tray"),
                    Err(e) if e.to_string() == "cancelled" => {}
                    Err(e) => warn!("upgrading AirhandAudio.driver from tray failed: {e:#}"),
                }
                hub.send_modify(|_| {});
            });
        }
        #[cfg(target_os = "macos")]
        "reload_mac_mic_driver" => {
            let hub = app.state::<AppState>().hub.clone();
            tauri::async_runtime::spawn_blocking(move || {
                match host::mic::mac_driver::reload() {
                    Ok(st) => info!(state = %st.state, ver = ?st.loaded_version, "reloaded AirhandAudio.driver from tray"),
                    Err(e) if e.to_string() == "cancelled" => {}
                    Err(e) => warn!("reloading AirhandAudio.driver from tray failed: {e:#}"),
                }
                hub.send_modify(|_| {});
            });
        }
        "copy_code" => {
            if let Some(code) = app.state::<AppState>().hub.borrow().host.code {
                match clipboard::set_text(&format!("{code:06}")) {
                    Ok(()) => info!("control code copied"),
                    Err(e) => warn!("copying failed: {e}"),
                }
            }
        }
        "copy_pairing" => {
            let pairing = app.state::<AppState>().hub.borrow().host.pairing.clone();
            if let Some(p) = pairing {
                match clipboard::set_text(&p) {
                    Ok(()) => info!("pairing code copied"),
                    Err(e) => warn!("copying failed: {e}"),
                }
            }
        }
        "quit" => {
            let state = app.state::<AppState>();
            // Windows 安装版：退出 = 被控端也停止（和直接运行时一样，退出后本机不能再被控制）
            #[cfg(windows)]
            if state.service_mode
                && let Err(e) = winsvc::stop()
            {
                warn!("can't stop the Airhand service: {e:#}");
            }
            let mut sv = state.services.lock().unwrap();
            sv.host = None;
            sv.controller = None;
            drop(sv);
            app.exit(0);
        }
        _ => {}
    }
}

pub(crate) fn on_tray_left_click(app: &AppHandle) {
    if app.state::<AppState>().hub.borrow().mode == Mode::Controller {
        open_console(app);
    }
}

// ───────────────────────────── 前端命令 ─────────────────────────────

/// 控制台的 `appInfo`（经 WebSocket，见 [`console`]）
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct AppInfo {
    version: &'static str,
    server: String,
    pinned: bool,
    hostname: String,
    lang: Lang,
    /// 配置文件（也保存着我的设备）的路径，控制台的菜单里显示
    config_path: Option<String>,
}

fn app_info() -> AppInfo {
    AppInfo {
        version: config::VERSION,
        server: config::settings().server.clone(),
        pinned: config::pinned(),
        hostname: sysinfo::host_identity().0,
        lang: i18n::current(),
        config_path: config::path().map(|p| p.display().to_string()),
    }
}

/// 我的设备（配置文件里本账户的）
#[tauri::command]
async fn devices_load() -> Vec<devices::Device> {
    tauri::async_runtime::spawn_blocking(devices::load)
        .await
        .unwrap_or_default()
}

/// 保存我的设备（控制台传来整个列表）
#[tauri::command]
#[cfg_attr(not(windows), allow(unused_variables))]
async fn devices_save(
    state: tauri::State<'_, AppState>,
    devices: Vec<devices::Device>,
) -> Result<(), Problem> {
    let list = tauri::async_runtime::spawn_blocking(move || devices::for_file(devices))
        .await
        .map_err(Problem::failed)?
        .map_err(|e| Problem::failed(format!("{e:#}")))?;
    // Windows 安装版：配置文件在安装目录里，由服务里的被控端维护（托盘没有写权限），经命名管道交给它写
    #[cfg(windows)]
    if state.service_mode {
        let connected = state.hub.borrow().service.is_some_and(|s| s.connected);
        let sv = state.services.lock().unwrap();
        return match &sv.host {
            Some(Hosting::Service(link)) if connected => {
                link.send(winsvc::ipc::ToAgent::SaveDevices { devices: list });
                Ok(())
            }
            _ => Err(Problem::failed(
                "the Airhand service isn't reachable from this session",
            )),
        };
    }
    tauri::async_runtime::spawn_blocking(move || config::save_devices(&list))
        .await
        .map_err(Problem::failed)?
        .map_err(|e| Problem::failed(format!("{e:#}")))
}

/// 控制台切换界面语言
#[tauri::command]
fn set_language(app: AppHandle, lang: Lang) {
    set_lang(&app, lang);
}

/// 控制台和控制端服务之间的 WebSocket 地址：会话、画面、声音都走它，不走 Tauri 的 IPC（见 [`console`]）
#[tauri::command]
async fn console_url(app: AppHandle, state: tauri::State<'_, AppState>) -> Result<String, Problem> {
    state
        .console
        .get_or_try_init(|| console::listen(app.clone()))
        .await
        .cloned()
        .map_err(Problem::failed)
}

/// 读取本机剪贴板文本（用于"粘贴到远端"）
#[tauri::command]
fn clipboard_text() -> Result<String, Problem> {
    clipboard::get_text().map_err(|_| Problem::NoClipboardText)
}

/// 列出内存中的多设备剪贴板历史摘要（不含完整正文，仅截断预览与元数据）
#[tauri::command]
fn clipboard_history_list() -> Vec<clipboard_history::ClipboardHistoryEntry> {
    clipboard_history::list()
}

/// 将指定历史条目写入本机剪贴板并同步到活跃会话（置顶刷新顺序）
#[tauri::command]
async fn clipboard_history_apply(id: u64, sid: Option<u32>) -> Result<(), Problem> {
    let text = clipboard_history::get_text(id)
        .ok_or_else(|| Problem::failed("clipboard history entry not found"))?;
    let write_text = text.clone();
    tauri::async_runtime::spawn_blocking(move || clipboard::set_text_from_history(&write_text))
        .await
        .map_err(Problem::failed)?
        .map_err(|e| Problem::failed(format!("failed to write clipboard: {e}")))?;
    let _ = clipboard_history::bump(id);
    if let Some(sid) = sid
        && let Some(svc) = flow::active_service()
        && svc.session_alive(sid)
    {
        let _ = svc.command(airhand_link::controller::Command::Clipboard { sid, text });
    }
    Ok(())
}

/// 置顶 / 取消置顶剪贴板历史条目
#[tauri::command]
fn clipboard_history_pin(id: u64, pinned: bool) -> bool {
    clipboard_history::set_pinned(id, pinned)
}

/// 移除单条剪贴板历史条目
#[tauri::command]
fn clipboard_history_remove(id: u64) -> bool {
    clipboard_history::remove(id)
}

/// 清空所有未置顶的剪贴板历史条目，返回移除条数
#[tauri::command]
fn clipboard_history_clear() -> usize {
    clipboard_history::clear_unpinned()
}

/// 桌面端原生拖拽文件到会话画面时，将本地路径公告给对应远端桌面会话（由远端按需拉取）
#[tauri::command]
async fn session_offer_paths(sid: u32, paths: Vec<String>) -> Result<usize, Problem> {
    let path_bufs: Vec<PathBuf> = paths
        .into_iter()
        .map(|p| p.trim().to_string())
        .filter(|p| !p.is_empty())
        .map(PathBuf::from)
        .collect();
    if path_bufs.is_empty() {
        return Err(Problem::failed("no file paths provided"));
    }
    let svc = flow::active_service().ok_or(Problem::NoSession)?;
    if !svc.session_alive(sid) {
        return Err(Problem::NoSession);
    }
    let (count, fs) = tauri::async_runtime::spawn_blocking(move || {
        use airhand_link::files::Provider as _;
        let existing: Vec<PathBuf> = path_bufs.into_iter().filter(|p| p.exists()).collect();
        let fs = airhand_link::files::LocalFs::new(&existing);
        let count = fs.items().len();
        (count, fs)
    })
    .await
    .map_err(Problem::failed)?;
    if count == 0 || fs.is_empty() {
        return Err(Problem::failed("no readable local files found"));
    }
    svc.offer_files(sid, Arc::new(fs))?;
    Ok(count)
}

/// 控制台窗口进入 / 退出全屏（各系统要额外处理的地方见 [`fullscreen`]）
#[tauri::command]
fn set_fullscreen(window: tauri::WebviewWindow, on: bool) -> Result<(), Problem> {
    fullscreen::set(&window, on).map_err(Problem::failed)
}

/// 控制台窗口是不是全屏（包括 macOS 上自己铺满屏幕的全屏，见 [`fullscreen`]）
#[tauri::command]
fn window_fullscreen(window: tauri::WebviewWindow) -> Result<bool, Problem> {
    fullscreen::is_on(&window).map_err(Problem::failed)
}

/// 弹出窗口进入 / 退出全屏（控制台调用，按 label 找窗口，见 [`popout`]）
#[tauri::command]
fn popout_set_fullscreen(app: AppHandle, label: String, on: bool) -> Result<(), Problem> {
    match popout::window(&app, &label) {
        Some(w) => fullscreen::set(&w, on).map_err(Problem::failed),
        None => Ok(()),
    }
}

/// 弹出窗口是不是全屏（已经关掉了的算不是）
#[tauri::command]
fn popout_fullscreen(app: AppHandle, label: String) -> Result<bool, Problem> {
    match popout::window(&app, &label) {
        Some(w) => fullscreen::is_on(&w).map_err(Problem::failed),
        None => Ok(false),
    }
}

/// 把弹出窗口拿到前面（最小化了的先还原）
#[tauri::command]
fn popout_focus(app: AppHandle, label: String) -> Result<(), Problem> {
    if let Some(w) = popout::window(&app, &label) {
        let _ = w.unminimize();
        w.set_focus().map_err(Problem::failed)?;
    }
    Ok(())
}

/// 关掉弹出窗口
#[tauri::command]
fn popout_close(app: AppHandle, label: String) -> Result<(), Problem> {
    fullscreen::cleanup_window(&app, &label);
    match popout::window(&app, &label) {
        Some(w) => w.destroy().map_err(Problem::failed),
        None => Ok(()),
    }
}

#[cfg(target_os = "macos")]
#[tauri::command]
async fn popout_fit_application(app: AppHandle, label: String, width: u32, height: u32) -> Result<(), Problem> {
    if !label.starts_with(popout::APP_PREFIX) || width == 0 || height == 0 {
        return Err(Problem::failed("invalid application geometry"));
    }
    let window = popout::window(&app, &label).ok_or_else(|| Problem::failed("application window closed"))?;
    let (tx, rx) = tokio::sync::oneshot::channel();
    app.run_on_main_thread(move || {
        let fit = || -> Result<(), Problem> {
            let ptr = window.ns_window().map_err(Problem::failed)?;
            // Tauri owns this NSWindow and the closure executes on its main thread.
            let ns = unsafe { ptr.cast::<objc2_app_kit::NSWindow>().as_ref() }
                .ok_or_else(|| Problem::failed("application window unavailable"))?;
            let monitor = window.current_monitor().map_err(Problem::failed)?
                .ok_or_else(|| Problem::failed("monitor unavailable"))?;
            let area = monitor.work_area().size;
            let current = window.inner_size().map_err(Problem::failed)?;
            let (w, h) = popout::fit_application_size(
                (current.width, current.height),
                (area.width, area.height),
                monitor.scale_factor(),
                (width, height),
            );
            let (min_w, min_h) = popout::app_min_size(w, h, monitor.scale_factor());
            window.set_min_size(Some(tauri::PhysicalSize::new(min_w, min_h))).map_err(Problem::failed)?;
            ns.setContentAspectRatio(objc2_core_foundation::CGSize::new(width.into(), height.into()));
            window.set_size(tauri::PhysicalSize::new(w, h)).map_err(Problem::failed)
        };
        let _ = tx.send(fit());
    }).map_err(Problem::failed)?;
    rx.await.map_err(Problem::failed)?
}

/// 调整手机悬浮小窗（PiP）的紧凑尺寸与置顶状态
#[tauri::command]
fn popout_configure_phone(
    app: AppHandle,
    label: String,
    width: f64,
    height: f64,
    always_on_top: Option<bool>,
) -> Result<(), Problem> {
    popout::configure_phone(&app, &label, width, height, always_on_top)
}

/// 切换弹出窗口的置顶显示
#[tauri::command]
fn popout_set_always_on_top(app: AppHandle, label: String, on: bool) -> Result<(), Problem> {
    popout::set_always_on_top(&app, &label, on)
}

/// 查询某台设备是否已在本机加密保存了锁屏解锁凭据（绝不向前端返回明文）
#[tauri::command]
async fn unlock_secret_has(code: String) -> Result<bool, Problem> {
    let log_code = code.clone();
    tauri::async_runtime::spawn_blocking(move || mcp::store::try_has_unlock_secret(&code))
        .await
        .map_err(Problem::failed)?
        .map_err(|e| {
            tracing::warn!(
                code = %unlock::mask_code(&log_code),
                error = %format!("{e:#}"),
                "unlock credential vault check failed"
            );
            Problem::failed("unlock_secret_unreadable")
        })
}

/// 加密保存（或更新）某台设备的锁屏解锁凭据；仅在落盘成功后清除该设备的已保存凭据熔断锁存（不触发自动重试）
#[tauri::command]
async fn unlock_secret_save(
    state: tauri::State<'_, AppState>,
    code: String,
    secret: String,
) -> Result<(), Problem> {
    let unlock = state.unlock.clone();
    let log_code = code.clone();
    let secret = zeroize::Zeroizing::new(secret);
    let res = tauri::async_runtime::spawn_blocking(move || mcp::store::save_unlock_secret(&code, &secret))
        .await
        .map_err(Problem::failed)?
        .map_err(|e| Problem::failed(format!("{e:#}")));
    match &res {
        Ok(()) => {
            unlock.clear_saved_code(&log_code);
            unlock::log_secret_event(&log_code, "secret_saved", true, None);
        }
        Err(_) => {
            unlock::log_secret_event(&log_code, "secret_saved", false, Some("vault_write_failed"));
        }
    }
    res
}

/// 清除某台设备在本机加密保存的锁屏解锁凭据；仅在删除成功后清除该设备的已保存凭据熔断锁存
#[tauri::command]
async fn unlock_secret_delete(
    state: tauri::State<'_, AppState>,
    code: String,
) -> Result<bool, Problem> {
    let unlock = state.unlock.clone();
    let log_code = code.clone();
    let res = tauri::async_runtime::spawn_blocking(move || mcp::store::delete_unlock_secret(&code))
        .await
        .map_err(Problem::failed)?
        .map_err(|e| Problem::failed(format!("{e:#}")));
    match &res {
        Ok(removed) => {
            unlock.clear_saved_code(&log_code);
            unlock::log_secret_event(
                &log_code,
                "secret_deleted",
                true,
                Some(if *removed { "removed" } else { "absent" }),
            );
        }
        Err(_) => {
            unlock::log_secret_event(&log_code, "secret_deleted", false, Some("vault_delete_failed"));
        }
    }
    res
}

#[tauri::command]
async fn switch_to_host(app: AppHandle) -> Result<(), Problem> {
    let a = app.clone();
    app.run_on_main_thread(move || set_mode(&a, Mode::Host))
        .map_err(Problem::failed)
}

#[tauri::command]
fn warp_pointer(window: tauri::WebviewWindow, x: f64, y: f64) -> Result<(), Problem> {
    pointer::warp(&window, x, y).map_err(|e| Problem::failed(format!("{e:#}")))
}

/// 发送局域网 Wake-on-LAN 魔术包唤醒指定 MAC 地址的远程设备
#[tauri::command]
async fn send_wol(mac: String) -> Result<(), Problem> {
    tauri::async_runtime::spawn_blocking(move || wol::send(&mac))
        .await
        .map_err(Problem::failed)?
        .map(|_| ())
        .map_err(Problem::failed)
}

#[tauri::command]
fn mac_mic_driver_status() -> Option<serde_json::Value> {
    #[cfg(target_os = "macos")]
    {
        serde_json::to_value(host::mic::mac_driver::status()).ok()
    }
    #[cfg(not(target_os = "macos"))]
    {
        None
    }
}

#[tauri::command]
async fn install_mac_mic_driver(
    state: tauri::State<'_, AppState>,
    restart_coreaudiod: bool,
) -> Result<serde_json::Value, String> {
    #[cfg(target_os = "macos")]
    {
        let hub = state.hub.clone();
        let res = tauri::async_runtime::spawn_blocking(move || {
            host::mic::mac_driver::install(restart_coreaudiod)
        })
        .await
        .map_err(|e| e.to_string())?;
        hub.send_modify(|_| {});
        let st = res.map_err(|e| format!("{e:#}"))?;
        serde_json::to_value(st).map_err(|e| e.to_string())
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = (state, restart_coreaudiod);
        Err("macOS only".into())
    }
}

#[tauri::command]
async fn reload_mac_mic_driver(
    state: tauri::State<'_, AppState>,
) -> Result<serde_json::Value, String> {
    #[cfg(target_os = "macos")]
    {
        let hub = state.hub.clone();
        let res = tauri::async_runtime::spawn_blocking(host::mic::mac_driver::reload)
            .await
            .map_err(|e| e.to_string())?;
        hub.send_modify(|_| {});
        let st = res.map_err(|e| format!("{e:#}"))?;
        serde_json::to_value(st).map_err(|e| e.to_string())
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = state;
        Err("macOS only".into())
    }
}

#[tauri::command]
async fn uninstall_mac_mic_driver(
    state: tauri::State<'_, AppState>,
    restart_coreaudiod: bool,
) -> Result<serde_json::Value, String> {
    #[cfg(target_os = "macos")]
    {
        let hub = state.hub.clone();
        let res = tauri::async_runtime::spawn_blocking(move || {
            host::mic::mac_driver::uninstall(restart_coreaudiod)
        })
        .await
        .map_err(|e| e.to_string())?;
        hub.send_modify(|_| {});
        let st = res.map_err(|e| format!("{e:#}"))?;
        serde_json::to_value(st).map_err(|e| e.to_string())
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = (state, restart_coreaudiod);
        Err("macOS only".into())
    }
}

#[tauri::command]
fn standby_status(state: tauri::State<'_, AppState>) -> standby::StandbyStatus {
    standby::status(state.service_mode)
}

#[tauri::command]
#[cfg_attr(not(windows), allow(unused_variables))]
async fn set_secondary_standby(
    state: tauri::State<'_, AppState>,
    enabled: bool,
) -> Result<standby::StandbyStatus, Problem> {
    let service_mode = state.service_mode;
    #[cfg(windows)]
    if service_mode
        && let Some(Hosting::Service(link)) = &state.services.lock().unwrap().host
    {
        link.send(winsvc::ipc::ToAgent::SetDisplayStandby {
            secondary_standby: Some(enabled),
            borrow_active: None,
            ipad_warm_standby: None,
            secondary_placement: None,
            ipad_placement: None,
            match_primary_dpi: None,
            ipad_display_autostart: None,
            width: 0,
            height: 0,
        });
    }
    tauri::async_runtime::spawn_blocking(move || {
        if !service_mode
            && let Err(e) = config::save_secondary_standby(enabled)
        {
            warn!("can't save secondary_standby: {e:#}");
        }
        standby::set_secondary_standby(enabled);
    })
    .await
    .map_err(Problem::failed)?;
    Ok(standby::status(service_mode))
}

#[tauri::command]
fn set_secondary_borrow_active(state: tauri::State<'_, AppState>, active: bool) -> standby::StandbyStatus {
    standby::set_borrow_active(active);
    #[cfg(windows)]
    if state.service_mode
        && let Some(Hosting::Service(link)) = &state.services.lock().unwrap().host
    {
        link.send(winsvc::ipc::ToAgent::SetDisplayStandby {
            secondary_standby: None,
            borrow_active: Some(active),
            ipad_warm_standby: None,
            secondary_placement: None,
            ipad_placement: None,
            match_primary_dpi: None,
            ipad_display_autostart: None,
            width: 0,
            height: 0,
        });
    }
    standby::status(state.service_mode)
}

#[tauri::command]
async fn get_display_arrangement() -> Result<display_topo::DisplayArrangementInfo, Problem> {
    tauri::async_runtime::spawn_blocking(display_topo::get_display_arrangement)
        .await
        .map_err(Problem::failed)
}

#[tauri::command]
#[cfg_attr(not(windows), allow(unused_variables))]
async fn set_secondary_placement(
    state: tauri::State<'_, AppState>,
    placement: placement::RelativePlacement,
) -> Result<display_topo::DisplayArrangementInfo, Problem> {
    let clean = placement::set_secondary_placement_cached(placement);
    let encoded = clean.encode();
    let to_save = (!clean.is_default()).then(|| encoded.clone());
    let service_mode = state.service_mode;
    #[cfg(windows)]
    if service_mode
        && let Some(Hosting::Service(link)) = &state.services.lock().unwrap().host
    {
        link.send(winsvc::ipc::ToAgent::SetDisplayStandby {
            secondary_standby: None,
            borrow_active: None,
            ipad_warm_standby: None,
            secondary_placement: Some(encoded),
            ipad_placement: None,
            match_primary_dpi: None,
            ipad_display_autostart: None,
            width: 0,
            height: 0,
        });
    }
    tauri::async_runtime::spawn_blocking(move || {
        if !service_mode
            && let Err(e) = config::save_secondary_placement(to_save.as_deref())
        {
            warn!("can't save secondary_placement: {e:#}");
        }
        let _ = display_topo::apply_secondary_placement(clean);
        display_topo::get_display_arrangement()
    })
    .await
    .map_err(Problem::failed)
}

#[tauri::command]
#[cfg_attr(not(windows), allow(unused_variables))]
async fn set_ipad_placement(
    state: tauri::State<'_, AppState>,
    placement: placement::RelativePlacement,
) -> Result<display_topo::DisplayArrangementInfo, Problem> {
    let clean = placement::set_ipad_placement_cached(placement);
    let encoded = clean.encode();
    let to_save = (!clean.is_default()).then(|| encoded.clone());
    let service_mode = state.service_mode;
    #[cfg(windows)]
    if service_mode {
        let sent = if let Some(Hosting::Service(link)) = &state.services.lock().unwrap().host {
            link.send(winsvc::ipc::ToAgent::SetDisplayStandby {
                secondary_standby: None,
                borrow_active: None,
                ipad_warm_standby: None,
                secondary_placement: None,
                ipad_placement: Some(encoded),
                match_primary_dpi: None,
                ipad_display_autostart: None,
                width: 0,
                height: 0,
            });
            true
        } else {
            false
        };
        if sent {
            // 等待 --agent 经命名管道执行 CCD 移位后再读最新拓扑坐标，避免返回移位前旧坐标
            tokio::time::sleep(Duration::from_millis(140)).await;
        }
        return tauri::async_runtime::spawn_blocking(display_topo::get_display_arrangement)
            .await
            .map_err(Problem::failed);
    }
    tauri::async_runtime::spawn_blocking(move || {
        if let Err(e) = config::save_ipad_placement(to_save.as_deref()) {
            warn!("can't save ipad_placement: {e:#}");
        }
        let _ = host::vdisplay::reposition_active_virtual(clean);
        display_topo::get_display_arrangement()
    })
    .await
    .map_err(Problem::failed)
}

#[tauri::command]
#[cfg_attr(not(windows), allow(unused_variables))]
async fn set_ipad_warm_standby(
    state: tauri::State<'_, AppState>,
    enabled: bool,
    width: Option<u32>,
    height: Option<u32>,
) -> Result<standby::StandbyStatus, Problem> {
    let service_mode = state.service_mode;
    let w = width.unwrap_or(0);
    let h = height.unwrap_or(0);
    standby::set_cached_ipad_warm_standby(enabled);
    #[cfg(windows)]
    if service_mode {
        if let Some(Hosting::Service(link)) = &state.services.lock().unwrap().host {
            link.send(winsvc::ipc::ToAgent::SetDisplayStandby {
                secondary_standby: None,
                borrow_active: None,
                ipad_warm_standby: Some(enabled),
                secondary_placement: None,
                ipad_placement: None,
                match_primary_dpi: None,
                ipad_display_autostart: None,
                width: w,
                height: h,
            });
        }
        return Ok(standby::status(service_mode));
    }
    tauri::async_runtime::spawn_blocking(move || {
        if let Err(e) = config::save_ipad_warm_standby(enabled) {
            warn!("can't save ipad_warm_standby: {e:#}");
        }
        host::vdisplay::set_warm_standby(enabled, w, h, cfg!(target_os = "macos"))
    })
    .await
    .map_err(Problem::failed)?
    .map_err(Problem::failed)?;
    Ok(standby::status(service_mode))
}

#[tauri::command]
#[cfg_attr(not(windows), allow(unused_variables))]
async fn set_match_primary_dpi(
    state: tauri::State<'_, AppState>,
    enabled: bool,
) -> Result<display_topo::DisplayArrangementInfo, Problem> {
    config::set_match_primary_dpi_cached(enabled);
    let service_mode = state.service_mode;
    #[cfg(windows)]
    if service_mode
        && let Some(Hosting::Service(link)) = &state.services.lock().unwrap().host
    {
        link.send(winsvc::ipc::ToAgent::SetDisplayStandby {
            secondary_standby: None,
            borrow_active: None,
            ipad_warm_standby: None,
            secondary_placement: None,
            ipad_placement: None,
            match_primary_dpi: Some(enabled),
            ipad_display_autostart: None,
            width: 0,
            height: 0,
        });
    }
    tauri::async_runtime::spawn_blocking(move || {
        if !service_mode
            && let Err(e) = config::save_match_primary_dpi(enabled)
        {
            warn!("can't save match_primary_dpi: {e:#}");
        }
        display_topo::on_match_primary_dpi_changed(enabled);
        display_topo::get_display_arrangement()
    })
    .await
    .map_err(Problem::failed)
}

#[tauri::command]
#[cfg_attr(not(windows), allow(unused_variables))]
async fn ipad_display_set_autostart(
    app: AppHandle,
    state: tauri::State<'_, AppState>,
    enabled: bool,
) -> Result<ipad_display::IpadDisplayStatus, Problem> {
    config::set_ipad_display_autostart_cached(enabled);
    let service_mode = state.service_mode;
    #[cfg(windows)]
    if service_mode
        && let Some(Hosting::Service(link)) = &state.services.lock().unwrap().host
    {
        link.send(winsvc::ipc::ToAgent::SetDisplayStandby {
            secondary_standby: None,
            borrow_active: None,
            ipad_warm_standby: None,
            secondary_placement: None,
            ipad_placement: None,
            match_primary_dpi: None,
            ipad_display_autostart: Some(enabled),
            width: 0,
            height: 0,
        });
    }
    tauri::async_runtime::spawn_blocking(move || {
        if !service_mode
            && let Err(e) = config::save_ipad_display_autostart(enabled)
        {
            warn!("can't save ipad_display_autostart: {e:#}");
        }
    })
    .await
    .map_err(Problem::failed)?;
    if enabled {
        let st = ipad_display::ipad_display_status().await?;
        if !st.active {
            return ipad_display::ipad_display_start(app, None, None, true).await;
        }
        return Ok(st);
    }
    ipad_display::ipad_display_status().await
}

/// 隐私屏壁纸预览画廊单条记录（与前端 `PrivacyWallpaperItem` 契约严格一致）
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PrivacyWallpaperItem {
    pub path: String,
    pub name: String,
    pub thumbnail_data_url: String,
    pub width: u32,
    pub height: u32,
}

/// 隐私屏壁纸预览画廊状态（与前端 `PrivacyWallpaperGallery` 契约严格一致）
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PrivacyWallpaperGallery {
    pub supported: bool,
    pub privacy_active: bool,
    pub active_path: Option<String>,
    pub items: Vec<PrivacyWallpaperItem>,
}

fn build_privacy_wallpaper_gallery_sync(
    supported: bool,
    privacy_active: bool,
    active_path: Option<String>,
    history: Vec<String>,
) -> PrivacyWallpaperGallery {
    let paths = config::normalize_privacy_wallpaper_history(active_path.as_deref(), history);
    let mut items = Vec::with_capacity(paths.len());
    for path in paths {
        let name = host::privacy::wallpaper::display_name(&path);
        let (width, height, thumbnail_data_url) =
            host::privacy::wallpaper::thumbnail_entry(std::path::Path::new(&path))
                .unwrap_or((0, 0, String::new()));
        items.push(PrivacyWallpaperItem {
            path,
            name,
            thumbnail_data_url,
            width,
            height,
        });
    }
    PrivacyWallpaperGallery {
        supported,
        privacy_active,
        active_path,
        items,
    }
}

async fn build_privacy_wallpaper_gallery(
    app: &AppHandle,
) -> Result<PrivacyWallpaperGallery, String> {
    let supported = host::privacy::supported();
    if !supported {
        return Ok(PrivacyWallpaperGallery {
            supported: false,
            privacy_active: false,
            active_path: None,
            items: Vec::new(),
        });
    }
    let state = app.state::<AppState>();
    let (privacy_active, active_path, history) = if state.service_mode {
        let host = state.hub.borrow().host.clone();
        (
            host.privacy_screen,
            host.privacy_wallpaper,
            host.privacy_wallpaper_history,
        )
    } else {
        let (active, history) = host::privacy::wallpaper_snapshot();
        let privacy_active =
            host::privacy::snapshot().state == airhand_proto::session::PrivacyState::On;
        (privacy_active, active, history)
    };
    tokio::task::spawn_blocking(move || {
        build_privacy_wallpaper_gallery_sync(supported, privacy_active, active_path, history)
    })
    .await
    .map_err(|e| format!("failed to build privacy wallpaper gallery: {e}"))
}

#[cfg(windows)]
async fn send_privacy_wallpaper_to_service_and_wait<F>(
    state: &AppState,
    msg: winsvc::ipc::ToAgent,
    is_done: F,
) -> Result<(), String>
where
    F: Fn(&status::HostStatus) -> bool,
{
    let mut rx = state.hub.subscribe();
    let before_host = rx.borrow_and_update().host.clone();
    let connected = state.hub.borrow().service.is_some_and(|s| s.connected);
    {
        let sv = state.services.lock().unwrap();
        match &sv.host {
            Some(Hosting::Service(link)) if connected => link.send(msg),
            _ => {
                return Err("the Airhand service isn't reachable from this session".into());
            }
        }
    }
    if is_done(&before_host) {
        return Ok(());
    }
    let deadline = tokio::time::Instant::now() + Duration::from_millis(1500);
    loop {
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        if remaining.is_zero() {
            break;
        }
        match tokio::time::timeout(remaining, rx.changed()).await {
            Ok(Ok(())) => {
                let cur = rx.borrow_and_update().host.clone();
                if is_done(&cur)
                    || cur.privacy_wallpaper != before_host.privacy_wallpaper
                    || cur.privacy_wallpaper_history != before_host.privacy_wallpaper_history
                {
                    break;
                }
            }
            Ok(Err(_)) | Err(_) => break,
        }
    }
    Ok(())
}

#[cfg_attr(not(windows), allow(unused_variables))]
async fn apply_privacy_wallpaper_select(
    app: &AppHandle,
    path: Option<String>,
    already_validated: bool,
) -> Result<PrivacyWallpaperGallery, String> {
    if !host::privacy::supported() {
        return Err("privacy screen isn't supported on this platform".into());
    }
    let clean = path
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    #[cfg(windows)]
    if app.state::<AppState>().service_mode {
        if let Some(ref p) = clean
            && !already_validated
        {
            let check_path = std::path::PathBuf::from(p);
            tokio::task::spawn_blocking(move || host::privacy::wallpaper::validate_file(&check_path))
                .await
                .map_err(|e| e.to_string())?
                .map_err(|e| format!("{e:#}"))?;
        }
        let expected = clean.clone();
        send_privacy_wallpaper_to_service_and_wait(
            &app.state::<AppState>(),
            winsvc::ipc::ToAgent::SetPrivacyWallpaper { path: clean },
            move |h| h.privacy_wallpaper == expected,
        )
        .await?;
        return build_privacy_wallpaper_gallery(app).await;
    }
    tokio::task::spawn_blocking(move || host::privacy::select_privacy_wallpaper(clean))
        .await
        .map_err(|e| e.to_string())?
        .map_err(|e| format!("{e:#}"))?;
    build_privacy_wallpaper_gallery(app).await
}

/// 获取隐私屏壁纸预览画廊状态与缩略图列表
#[tauri::command]
async fn privacy_wallpaper_state(app: AppHandle) -> Result<PrivacyWallpaperGallery, String> {
    let gallery = build_privacy_wallpaper_gallery(&app).await?;
    if app
        .state::<AppState>()
        .pending_open_privacy_wallpaper_modal
        .swap(false, Ordering::AcqRel)
    {
        let handle = app.clone();
        tauri::async_runtime::spawn(async move {
            tokio::time::sleep(Duration::from_millis(180)).await;
            let _ = handle.emit("airhand://open-privacy-wallpaper-modal", ());
        });
    }
    Ok(gallery)
}

/// 选择隐私屏背景：`None` 切回纯黑息屏（保留历史）；`Some(path)` 归档并置顶激活
#[tauri::command]
async fn privacy_wallpaper_select(
    app: AppHandle,
    path: Option<String>,
) -> Result<PrivacyWallpaperGallery, String> {
    apply_privacy_wallpaper_select(&app, path, false).await
}

/// 打开原生图片选择对话框，归档并激活用户选择的壁纸；取消时返回 `Ok(None)`
#[tauri::command]
async fn privacy_wallpaper_pick(app: AppHandle) -> Result<Option<PrivacyWallpaperGallery>, String> {
    if !host::privacy::supported() {
        return Err("privacy screen isn't supported on this platform".into());
    }
    #[cfg(target_os = "macos")]
    let picked = {
        let (tx, rx) = tokio::sync::oneshot::channel();
        host::privacy::macos::pick_wallpaper_file(&app, move |picked| {
            let _ = tx.send(picked);
        });
        rx.await.ok().flatten()
    };
    #[cfg(windows)]
    let picked = tokio::task::spawn_blocking(host::privacy::windows::pick_wallpaper_file)
        .await
        .map_err(|e| e.to_string())?;
    #[cfg(not(any(target_os = "macos", windows)))]
    let picked: Option<String> = {
        let _ = &app;
        None
    };

    match picked {
        Some(path) => apply_privacy_wallpaper_select(&app, Some(path), false)
            .await
            .map(Some),
        None => Ok(None),
    }
}

/// 接收前端拖拽上传的壁纸字节，校验体积与格式后经临时文件归档激活并清理临时文件
#[tauri::command]
async fn privacy_wallpaper_upload(
    app: AppHandle,
    name: String,
    bytes: Vec<u8>,
) -> Result<PrivacyWallpaperGallery, String> {
    if !host::privacy::supported() {
        return Err("privacy screen isn't supported on this platform".into());
    }
    let tmp = tokio::task::spawn_blocking(move || {
        host::privacy::wallpaper::prepare_upload_temp_file(&name, &bytes)
    })
    .await
    .map_err(|e| e.to_string())?
    .map_err(|e| format!("{e:#}"))?;
    let path_str = tmp.path_string();
    let res = apply_privacy_wallpaper_select(&app, Some(path_str), true).await;
    let _ = tokio::task::spawn_blocking(move || tmp.cleanup()).await;
    res
}

/// 从历史列表移除单条隐私屏壁纸；若为当前生效壁纸则切回纯黑息屏并热重载
#[tauri::command]
async fn privacy_wallpaper_remove(
    app: AppHandle,
    path: String,
) -> Result<PrivacyWallpaperGallery, String> {
    if !host::privacy::supported() {
        return Err("privacy screen isn't supported on this platform".into());
    }
    #[cfg(windows)]
    if app.state::<AppState>().service_mode {
        let target = path.trim().to_string();
        let target_check = target.clone();
        send_privacy_wallpaper_to_service_and_wait(
            &app.state::<AppState>(),
            winsvc::ipc::ToAgent::RemovePrivacyWallpaper {
                path: target.clone(),
            },
            move |h| {
                h.privacy_wallpaper.as_deref() != Some(target_check.as_str())
                    && !h.privacy_wallpaper_history.iter().any(|x| x == &target_check)
            },
        )
        .await?;
        host::privacy::wallpaper::evict_thumbnail(std::path::Path::new(&target));
        return build_privacy_wallpaper_gallery(&app).await;
    }
    tokio::task::spawn_blocking(move || host::privacy::remove_privacy_wallpaper_item(&path))
        .await
        .map_err(|e| e.to_string())?
        .map_err(|e| format!("{e:#}"))?;
    build_privacy_wallpaper_gallery(&app).await
}

/// 清空隐私屏历史壁纸（保留当前生效壁纸；纯黑息屏时全部清空）
#[tauri::command]
async fn privacy_wallpaper_clear_history(
    app: AppHandle,
) -> Result<PrivacyWallpaperGallery, String> {
    if !host::privacy::supported() {
        return Err("privacy screen isn't supported on this platform".into());
    }
    #[cfg(windows)]
    if app.state::<AppState>().service_mode {
        send_privacy_wallpaper_to_service_and_wait(
            &app.state::<AppState>(),
            winsvc::ipc::ToAgent::ClearPrivacyWallpaperHistory,
            |h| {
                if h.privacy_wallpaper.is_some() {
                    h.privacy_wallpaper_history.len() <= 1
                } else {
                    h.privacy_wallpaper_history.is_empty()
                }
            },
        )
        .await?;
        let keep = app
            .state::<AppState>()
            .hub
            .borrow()
            .host
            .privacy_wallpaper_history
            .clone();
        host::privacy::wallpaper::retain_thumbnails(&keep);
        return build_privacy_wallpaper_gallery(&app).await;
    }
    tokio::task::spawn_blocking(host::privacy::clear_privacy_wallpaper_history)
        .await
        .map_err(|e| e.to_string())?
        .map_err(|e| format!("{e:#}"))?;
    build_privacy_wallpaper_gallery(&app).await
}

/// 控制端系统快捷键拦截：远程画面激活时在 macOS（`CGEventTap`）拦截 Ctrl+方向键 / Cmd+W/Q/H/M，
/// 在 Windows（`WH_KEYBOARD_LL`）拦截 Win+方向键并转发给远端
#[tauri::command]
#[cfg_attr(not(any(target_os = "macos", windows)), allow(unused_variables))]
fn set_mac_shortcut_capture(app: AppHandle, active: bool) {
    #[cfg(target_os = "macos")]
    {
        if active
            && let Some(w) = app.get_webview_window(CONSOLE)
            && w.is_focused().unwrap_or(false)
        {
            keygrab::set_window_focused(CONSOLE, true);
        }
        keygrab::set_frontend_active(&app, active);
    }
    #[cfg(windows)]
    {
        if active
            && let Some(w) = app.get_webview_window(CONSOLE)
            && w.is_focused().unwrap_or(false)
        {
            keygrab_win::set_window_focused(CONSOLE, true);
        }
        keygrab_win::set_frontend_active(&app, active);
    }
}

// ───────────────────────────── 入口 ─────────────────────────────

pub fn run() {
    // Windows：安装包和服务管理器用的命令行（--install、--service、--agent……）
    #[cfg(windows)]
    if let Some(code) = winsvc::cli() {
        std::process::exit(code);
    }
    // MCP 服务端与本地解锁凭据管理子命令（`airhand mcp ...`）：在单实例锁和临时目录清扫之前独立运行
    if let Some(code) = mcp::cli() {
        std::process::exit(code);
    }
    init_logging();
    let Some(_instance) = single_instance::acquire() else {
        // 已经有一个实例在运行（托盘里），直接退出
        return;
    };
    // Windows：安装好的 Airhand 由系统服务运行被控端；发布版必须安装，调试构建直接运行时被控端在本进程里运行
    #[cfg(windows)]
    let service_mode = winsvc::installed_here();
    #[cfg(all(windows, not(debug_assertions)))]
    if !service_mode {
        winsvc::show_not_installed();
        return;
    }
    #[cfg(not(windows))]
    let service_mode = false;
    // 配置文件由本进程维护（Windows 安装版由服务里的被控端维护，见 winsvc::agent）：
    // 不存在时按默认配置生成，运行中被删掉了也会重新生成
    if !service_mode {
        if let Err(e) = config::ensure_file() {
            warn!("can't create the configuration file: {e:#}");
        }
        config::keep_file();
    }
    enable_dpi_awareness();
    // 先清理上次残留的目录，再创建本次的（同一个前缀）
    ephemeral::sweep_stale();
    #[cfg(target_os = "macos")]
    host::mic::init_deferred_recovery();
    #[cfg(windows)]
    if !service_mode {
        // Run WASAPI/COM startup recovery on a dedicated worker thread so the main UI thread stays
        // clean for WebView2 STA initialization, and arm deferred retries if any record stays pending.
        if std::thread::spawn(host::mic::init_deferred_recovery)
            .join()
            .is_err()
        {
            warn!("recovering stale default microphone panicked");
        }
    }
    #[cfg(any(target_os = "macos", windows))]
    if let Err(e) = host::audio::mute::cleanup_stale() {
        warn!("cleaning up stale host audio mute state: {e}");
    }
    #[cfg(target_os = "linux")]
    ephemeral::isolate_caches();

    let hub = status::new_hub();
    #[cfg(target_os = "macos")]
    clipfiles::macos::init(&hub);
    let app = tauri::Builder::default()
        .manage(AppState {
            hub: hub.clone(),
            services: Mutex::default(),
            console_opening: AtomicBool::new(false),
            webview_dirs: Mutex::default(),
            service_mode,
            console: Default::default(),
            unlock: unlock::UnlockCoordinator::new(),
            pending_open_privacy_wallpaper_modal: AtomicBool::new(false),
        })
        // 控制台的麦克风（把本机的麦克风发给对方，见 client/src/lib/mic.ts）：用户在连接里打开了才会用到，
        // 直接允许，不再弹 WebView 自己的询问（控制台的数据目录是临时的，不然每次打开控制台都要问一遍）
        .on_permission_request(|_, kind| match kind {
            PermissionKind::Microphone => PermissionResponse::Allow,
            _ => PermissionResponse::Default,
        })
        .invoke_handler(tauri::generate_handler![
            console_url,
            set_language,
            clipboard_text,
            clipboard_history_list,
            clipboard_history_apply,
            clipboard_history_pin,
            clipboard_history_remove,
            clipboard_history_clear,
            session_offer_paths,
            set_fullscreen,
            window_fullscreen,
            popout_set_fullscreen,
            popout_fullscreen,
            popout_focus,
            #[cfg(target_os = "macos")]
            popout_fit_application,
            popout_close,
            popout_configure_phone,
            popout_set_always_on_top,
            unlock_secret_has,
            unlock_secret_save,
            unlock_secret_delete,
            switch_to_host,
            warp_pointer,
            set_mac_shortcut_capture,
            send_wol,
            devices_load,
            devices_save,
            display_topo::prepare_secondary_display,
            display_topo::restore_secondary_display,
            display_topo::place_popout_on_secondary,
            flow::flow_configure,
            flow::flow_status,
            flow::flow_switch_peer,
            flow::flow_peer_heartbeat,
            ipad_display::ipad_display_status,
            ipad_display::ipad_display_start,
            ipad_display::ipad_display_stop,
            ipad_display::ipad_display_reset_token,
            ipad_display::ipad_display_set_modal_open,
            ipad_display_set_autostart,
            mac_mic_driver_status,
            install_mac_mic_driver,
            reload_mac_mic_driver,
            uninstall_mac_mic_driver,
            standby_status,
            set_secondary_standby,
            set_secondary_borrow_active,
            set_ipad_warm_standby,
            get_display_arrangement,
            set_secondary_placement,
            set_ipad_placement,
            set_match_primary_dpi,
            privacy_wallpaper_state,
            privacy_wallpaper_select,
            privacy_wallpaper_pick,
            privacy_wallpaper_upload,
            privacy_wallpaper_remove,
            privacy_wallpaper_clear_history,
        ])
        .setup(move |app| {
            let handle = app.handle().clone();
            #[cfg(target_os = "macos")]
            {
                host::privacy::macos::init(handle.clone());
                clipfiles::macos::attach_app(handle.clone());
            }
            if tray::available() {
                tray::create(&handle)?;
            }
            #[cfg(target_os = "linux")]
            exit_on_signals(handle.clone());
            // 默认以被控端启动
            let hosting = if service_mode {
                start_service_link(&handle, &hub)
            } else {
                Hosting::InProcess(HostService::start(hub.clone()))
            };
            app.state::<AppState>().services.lock().unwrap().host = Some(hosting);
            placement::init_from_config();
            flow::init(handle.clone());
            standby::init_from_config(&handle, service_mode);
            display_topo::init_from_config();
            ipad_display::autostart_if_enabled(handle.clone());
            // 仅调试构建：方便开发时直接进入控制端
            let dev_controller =
                cfg!(debug_assertions) && std::env::var_os("AIRHAND_DEV_CONTROLLER").is_some();
            if dev_controller {
                set_mode(&handle, Mode::Controller);
            }
            #[cfg(target_os = "macos")]
            {
                host::macos::request_permissions();
                watch_permissions(hub.clone());
                login_item_startup(hub.clone());
            }

            // 状态（或界面语言）变化 → 刷新托盘 / 通知控制台
            let mut rx = hub.subscribe();
            tauri::async_runtime::spawn(async move {
                let mut lang = None;
                loop {
                    let st = rx.borrow_and_update().clone();
                    tray::refresh(&handle, &st);
                    let cur = i18n::current();
                    if lang.replace(cur) != Some(cur) {
                        if let Some(w) = handle.get_webview_window(CONSOLE) {
                            let _ = w.set_title(&console_title());
                        }
                        let _ = handle.emit_to(CONSOLE, "lang-changed", cur);
                    }
                    if rx.changed().await.is_err() {
                        break;
                    }
                }
            });
            Ok(())
        })
        .on_window_event(|window, event| {
            #[cfg(target_os = "macos")]
            if let WindowEvent::Focused(focused) = event {
                keygrab::set_window_focused(window.label(), *focused);
                if *focused && window.label() == CONSOLE {
                    refresh_login_item(window.app_handle().state::<AppState>().hub.clone());
                }
            }
            #[cfg(windows)]
            if let WindowEvent::Focused(focused) = event {
                keygrab_win::set_window_focused(window.label(), *focused);
            }
            if window.label() == CONSOLE && matches!(event, WindowEvent::Destroyed) {
                on_console_destroyed(window.app_handle());
            }
        })
        .build(tauri::generate_context!())
        .expect("can't initialize Tauri");
    // macOS：和其它平台一样启动后只有托盘（菜单栏）图标，程序坞里没有图标；打开控制台时才显示。
    // 打包的 .app 在 Info.plist 里声明了 LSUIElement，这里是给直接运行的可执行文件用的
    #[cfg(target_os = "macos")]
    let app = {
        let mut app = app;
        app.set_activation_policy(tauri::ActivationPolicy::Accessory);
        app
    };

    app.run(|app, event| match event {
        // 托盘程序：关闭所有窗口时不退出
        RunEvent::ExitRequested {
            code: None, api, ..
        } => api.prevent_exit(),
        RunEvent::Exit => {
            EXITING.store(true, Ordering::Release);
            flow::shutdown();
            host::privacy::shutdown();
            #[cfg(target_os = "macos")]
            keygrab::stop();
            #[cfg(windows)]
            keygrab_win::stop();
            let state = app.state::<AppState>();
            {
                let mut sv = state.services.lock().unwrap();
                sv.host = None;
                sv.controller = None;
            }
            popout::close_all(app);
            host::vdisplay::shutdown_warm_standby();
            display_topo::restore_on_exit();
            if let Some(w) = app.get_webview_window(CONSOLE) {
                let _ = w.destroy();
            }
            let dirs: Vec<PathBuf> = std::mem::take(&mut *state.webview_dirs.lock().unwrap());
            for d in dirs {
                ephemeral::remove_with_retry(&d, Duration::from_secs(3));
            }
            #[cfg(target_os = "macos")]
            if let Err(e) = clipfiles::macos::shutdown() {
                warn!("cleaning up received files: {e}");
            }
            #[cfg(any(target_os = "macos", target_os = "linux"))]
            if let Err(e) = host::mic::shutdown() {
                warn!("stopping the virtual microphone: {e}");
            }
            #[cfg(windows)]
            if !state.service_mode
                && let Err(e) = host::mic::shutdown()
            {
                warn!("stopping the virtual microphone: {e:#}");
            }
            // Linux：托盘图标、GStreamer 缓存所在的目录（内存盘 XDG_RUNTIME_DIR 里），退出时删掉
            #[cfg(target_os = "linux")]
            ephemeral::remove_with_retry(&ephemeral::process_dir(), Duration::from_secs(1));
        }
        _ => {}
    });
}

/// Windows 安装版：被控端在系统服务里运行。打开 Airhand 时服务没有运行就启动它；服务停止后托盘也退出。
#[cfg(windows)]
fn start_service_link(app: &AppHandle, hub: &StatusHub) -> Hosting {
    hub.send_modify(|s| {
        s.service = Some(status::ServiceStatus {
            connected: false,
            running: false,
            elsewhere: false,
            autostart: config::settings().autostart,
        })
    });
    std::thread::spawn(|| {
        if let Err(e) = winsvc::start() {
            warn!("can't start the Airhand service: {e:#}");
        }
    });
    // 剪贴板里的文件：替服务里的被控端（SYSTEM）放进剪贴板、以登录的用户的身份读文件（见 winsvc::clip）
    // 任务一直跑到进程退出（不等它）
    drop(winsvc::clip::start_tray());
    let app = app.clone();
    Hosting::Service(winsvc::ipc::AgentLink::start(hub.clone(), move || {
        app.exit(0)
    }))
}

#[cfg(not(windows))]
fn start_service_link(_app: &AppHandle, _hub: &StatusHub) -> Hosting {
    unreachable!("the host only runs as a service on Windows")
}

/// macOS：屏幕录制、辅助功能权限变化时刷新托盘菜单的未授权提示。
#[cfg(target_os = "macos")]
fn watch_permissions(hub: StatusHub) {
    tauri::async_runtime::spawn(async move {
        let mut last = host::macos::permissions();
        loop {
            tokio::time::sleep(Duration::from_secs(2)).await;
            let now = host::macos::permissions();
            if now != last {
                info!(
                    screen = now.screen,
                    input = now.input,
                    "macOS permissions changed"
                );
                last = now;
                hub.send_modify(|_| {});
            }
        }
    });
}

/// 查询 `SMAppService.status` 可能让 `backgroundtaskmanagementd` 重读整个可执行文件（上游 #194/#248）。
/// 不跟着权限每 2 秒轮询，只在控制台获焦时同步系统设置里的改动，不重新登记。
#[cfg(target_os = "macos")]
fn refresh_login_item(hub: StatusHub) {
    login_item::run_async(move || {
        let before = hub.borrow().login_item;
        if before.is_none() {
            return;
        }
        let item = login_item::state();
        if item == before {
            return;
        }
        info!(state = ?item, "open at login changed in System Settings");
        if let Some(s) = item {
            record_login_item(s);
        }
        hub.send_modify(|st| st.login_item = item);
    });
}

/// macOS：启动时查一下登录时自动启动的状态。第一次从"应用程序"文件夹运行时（config.toml 里还没有 `autostart`）
/// 和 Windows 一样默认打开，只做这一次：之后用户在菜单或者系统设置里关掉了就一直关着（见 [`login_item`]）。
#[cfg(target_os = "macos")]
fn login_item_startup(hub: StatusHub) {
    use login_item::State;
    login_item::run_async(move || {
        let mut state = login_item::state();
        if config::autostart_default_pending() {
            match state {
                Some(State::Off) => match login_item::set(true, false) {
                    Ok(s) => {
                        info!(state = ?s, "open at login: on by default (first run from the Applications folder)");
                        record_login_item(s);
                        state = Some(s);
                    }
                    // 没记下来：下次启动再试
                    Err(e) => warn!("{e}"),
                },
                // 已经登记过（例如删掉重装）：照现在的记下来，不改
                Some(s @ (State::On | State::NeedsApproval)) => record_login_item(s),
                // 不是 App、还不在"应用程序"文件夹里：放进去之后第一次运行时再做
                Some(State::NotInstalled) | None => {}
            }
        }
        hub.send_modify(|st| st.login_item = state);
    });
}

/// macOS：菜单里的"卸载 Airhand…"。确认之后停掉被控端和控制端、配置文件不再写入，再按顺序清理（见 [`uninstall`]），
/// 最后告诉用户结果并退出
#[cfg(target_os = "macos")]
fn uninstall_app(app: &AppHandle) {
    let Some(mtm) = objc2::MainThreadMarker::new() else {
        return;
    };
    if !uninstall::confirm(mtm) {
        return;
    }
    info!("uninstalling");
    EXITING.store(true, Ordering::Release);
    host::privacy::shutdown();
    host::vdisplay::shutdown_warm_standby();
    display_topo::restore_on_exit();
    let state = app.state::<AppState>();
    {
        // 正在控制本机的连接断开，控制台的会话也断开
        let mut sv = state.services.lock().unwrap();
        sv.host = None;
        sv.controller = None;
    }
    if let Some(w) = app.get_webview_window(CONSOLE) {
        let _ = w.destroy();
    }
    // 还没完全停下的被控端不能再把配置文件写回去，删掉也不再重新生成
    config::freeze();
    // 菜单栏图标要在删偏好设置之前拿掉（见 tray::remove）
    tray::remove(app);
    let plan = uninstall::Plan {
        bundle: login_item::bundle(),
        bundle_id: config::BUNDLE_ID.into(),
        exe_name: std::env::current_exe()
            .ok()
            .and_then(|p| Some(p.file_name()?.to_string_lossy().into_owned()))
            .unwrap_or_else(|| "airhand".into()),
        config_dir: config::path().and_then(|p| Some(p.parent()?.to_path_buf())),
    };
    let problems = uninstall::run(&plan);
    uninstall::done(mtm, &problems);
    app.exit(0);
}

/// macOS：把登录时自动启动的状态记进 config.toml（只是记录，以系统设置为准）
#[cfg(target_os = "macos")]
fn record_login_item(s: login_item::State) {
    let on = match s {
        login_item::State::On => true,
        login_item::State::Off | login_item::State::NeedsApproval => false,
        login_item::State::NotInstalled => return,
    };
    if let Err(e) = config::save_autostart(on) {
        warn!("can't save the open at login setting: {e:#}");
    }
}

fn init_logging() {
    let filter = tracing_subscriber::EnvFilter::try_from_env("AIRHAND_LOG")
        .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info,quinn=warn,quinn_proto=warn"));
    // 只输出到 stderr，绝不写日志文件
    let _ = tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_writer(std::io::stderr)
        .try_init();
}

/// Linux：收到 SIGTERM（注销/关机）、SIGINT（终端里按 Ctrl+C）、SIGHUP 时正常退出，照样清理临时目录。
///
/// 信号处理函数里只做一件事：往管道里写一个字节（异步信号安全），由单独的线程读到后通知事件循环退出。
#[cfg(target_os = "linux")]
fn exit_on_signals(app: AppHandle) {
    use std::sync::atomic::{AtomicI32, Ordering};
    static PIPE: AtomicI32 = AtomicI32::new(-1);

    extern "C" fn on_signal(_: libc::c_int) {
        let fd = PIPE.load(Ordering::Relaxed);
        if fd >= 0 {
            unsafe { libc::write(fd, [1u8].as_ptr().cast(), 1) };
        }
    }

    let mut fds = [0; 2];
    if unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_CLOEXEC) } != 0 {
        return;
    }
    PIPE.store(fds[1], Ordering::Relaxed);
    unsafe {
        let mut sa: libc::sigaction = std::mem::zeroed();
        sa.sa_sigaction = on_signal as extern "C" fn(libc::c_int) as libc::sighandler_t;
        sa.sa_flags = libc::SA_RESTART;
        libc::sigemptyset(&mut sa.sa_mask);
        for sig in [libc::SIGTERM, libc::SIGINT, libc::SIGHUP] {
            libc::sigaction(sig, &sa, std::ptr::null_mut());
        }
    }
    std::thread::spawn(move || {
        let mut b = [0u8; 1];
        loop {
            match unsafe { libc::read(fds[0], b.as_mut_ptr().cast(), 1) } {
                1 => break,
                -1 if std::io::Error::last_os_error().kind() == std::io::ErrorKind::Interrupted => {
                    continue;
                }
                _ => return,
            }
        }
        info!("received an exit signal");
        app.exit(0);
    });
}

pub(crate) fn enable_dpi_awareness() {
    #[cfg(windows)]
    unsafe {
        use windows::Win32::UI::HiDpi::{
            DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, SetProcessDpiAwarenessContext,
        };
        // 清单中已声明；这里再设置一次以防万一（已设置时会返回错误，忽略即可）
        let _ = SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
    }
}
