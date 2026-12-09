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
mod clipboard_img;
mod clipfiles;
mod config;
mod console;
mod devices;
mod display_topo;
#[cfg(test)]
mod e2e;
mod ephemeral;
mod fullscreen;
pub mod host;
#[cfg(target_os = "macos")]
mod keygrab;
#[cfg(windows)]
mod keygrab_win;
#[cfg(target_os = "macos")]
mod login_item;
pub mod mcp;
mod pointer;
mod popout;
mod single_instance;
pub mod status;
mod sysinfo;
mod theme;
mod tray;
#[cfg(target_os = "macos")]
mod uninstall;
mod updater;
#[cfg(windows)]
mod winsvc;
mod wol;

use std::path::PathBuf;
use std::sync::Mutex;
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

/// 登录时自动启动用的命令行参数：只在托盘里运行，不打开主窗口（Windows 的 Run 项带着它，见 `winsvc`）
pub(crate) const BACKGROUND_ARG: &str = "--background";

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
    /// 主窗口的外观（见 [`theme`]）
    theme: Mutex<theme::Theme>,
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
                    if let Err(e) = config::save_privacy_wallpaper(path.as_deref()) {
                        warn!("can't save privacy wallpaper: {e:#}");
                    }
                    host::privacy::reload_wallpaper(path);
                });
            }
            #[cfg(windows)]
            Hosting::Service(link) => {
                link.send(winsvc::ipc::ToAgent::SetPrivacyWallpaper { path });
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

/// macOS：是否在程序坞里显示图标（也决定能不能用 Command+Tab 切换到主窗口）。
/// 只有托盘图标时是"辅助程序"，打开主窗口时变成普通程序。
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
    switch_services(app, Mode::Controller);
    #[cfg(target_os = "macos")]
    show_in_dock(app, true);
    if let Some(w) = app.get_webview_window(CONSOLE) {
        let _ = w.unminimize();
        let _ = w.show();
        let _ = w.set_focus();
        return;
    }
    // 双击后的松键也会请求打开主窗口；前一次还在异步建窗时不再创建。
    if app
        .state::<AppState>()
        .console_opening
        .swap(true, Ordering::AcqRel)
    {
        return;
    }
    let app = app.clone();
    let theme = *app.state::<AppState>().theme.lock().unwrap();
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
            // 首屏就用当前语言和外观（之后语言的切换通过 lang-changed 事件通知，外观由界面自己切换）
            .initialization_script(format!(
                "window.__AIRHAND_LANG__ = {:?}; window.__AIRHAND_THEME__ = {:?};",
                i18n::current().code(),
                theme.code()
            ))
            .inner_size(1240.0, 820.0)
            .min_inner_size(780.0, 540.0)
            .center()
            .incognito(true)
            .disable_drag_drop_handler()
            .theme(theme.native());
        // 网页画出来之前的底色和界面的背景一样。跟随系统、又问不到系统时，窗口建好之后再按窗口的外观定
        let builder = match theme.dark() {
            Some(dark) => builder.background_color(theme::background(dark)),
            None => builder,
        };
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
                if theme.dark().is_none()
                    && let Ok(t) = w.theme()
                {
                    let _ = w.set_background_color(Some(theme::background(t == tauri::Theme::Dark)));
                }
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
    "Airhand".into()
}

/// 主窗口里换了外观：窗口本身跟着换（macOS 的标题栏、窗口的底色），记进 config.toml
fn apply_theme(app: &AppHandle, theme: theme::Theme) {
    let state = app.state::<AppState>();
    *state.theme.lock().unwrap() = theme;
    if let Some(w) = app.get_webview_window(CONSOLE) {
        let _ = w.set_theme(theme.native());
        let dark = theme
            .dark()
            .or_else(|| w.theme().ok().map(|t| t == tauri::Theme::Dark));
        if let Some(dark) = dark {
            let _ = w.set_background_color(Some(theme::background(dark)));
        }
    }
    #[cfg(windows)]
    if state.service_mode {
        if let Some(Hosting::Service(link)) = &state.services.lock().unwrap().host {
            link.send(winsvc::ipc::ToAgent::SetTheme { theme });
        }
        return;
    }
    std::thread::spawn(move || {
        if let Err(e) = config::save_theme(theme) {
            warn!("can't save the theme: {e:#}");
        }
    });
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
    // 关闭控制台 = 回到默认的被控端模式。退出、卸载时关掉的不算：不要再启动被控端
    //（卸载时它连上服务器会把控制码写回配置文件）
    if !EXITING.load(Ordering::Acquire) {
        switch_services(app, Mode::Host);
    }
    // 弹出窗口里的画面是控制台画的，控制台没了它们也就没用了
    popout::close_all(app);
    display_topo::restore_on_exit();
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

// ───────────────────────────── 操作 ─────────────────────────────

/// 主窗口里对本机（被控端）和 Airhand 本身的操作（`app_action` 命令）。托盘菜单里的几项也走这里。
#[derive(Debug, Clone, Copy, serde::Deserialize)]
#[serde(tag = "cmd", rename_all = "camelCase")]
enum Action {
    /// 断开所有正在控制本机的控制端
    KickAll,
    /// 更换控制码（旧码立即失效，配对也全部作废）
    NewCode,
    /// 换一个配对码（暂停了的配对随之恢复）
    NewPairing,
    /// 忘掉所有配对过的控制端
    ForgetPaired,
    /// 开机 / 登录时自动启动（Windows、macOS）
    SetAutostart {
        on: bool,
    },
    /// Windows 安装版：启动被控端服务
    StartService,
    /// macOS：打开系统设置里对应的隐私页面
    OpenPermission {
        pane: PermissionPane,
    },
    /// 关闭防窥隐私屏
    DisablePrivacy,
    /// 选择防窥隐私屏自定义壁纸图片
    SetPrivacyWallpaper,
    /// 清除防窥隐私屏自定义壁纸（恢复默认黑屏）
    ClearPrivacyWallpaper,
    /// macOS：选择自动接收远程文件的保存目录
    SetAutoReceiveDir,
    /// macOS：关闭自动接收远程文件（恢复手动点击托盘接收）
    ClearAutoReceiveDir,
    /// 检查更新
    CheckUpdate,
    /// macOS：卸载 Airhand（先确认）
    Uninstall,
    /// 退出 Airhand：被控端也停下，本机不能再被控制
    Quit,
}

#[derive(Debug, Clone, Copy, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
enum PermissionPane {
    /// 屏幕与系统录音
    Screen,
    /// 辅助功能
    Input,
}

#[cfg_attr(not(target_os = "macos"), allow(unused_variables))]
fn do_action(app: &AppHandle, action: Action) {
    info!(?action, "action from the main window");
    let state = app.state::<AppState>();
    match action {
        Action::KickAll | Action::NewCode => {
            let cmd = match action {
                Action::KickAll => HostCmd::KickAll,
                _ => HostCmd::NewCode,
            };
            if let Some(h) = &state.services.lock().unwrap().host {
                h.send(cmd);
            }
        }
        Action::NewPairing | Action::ForgetPaired => {
            let cmd = match action {
                Action::NewPairing => PairingCmd::NewCode,
                _ => PairingCmd::Forget,
            };
            if let Some(h) = &state.services.lock().unwrap().host {
                h.pairing(cmd);
            }
        }
        Action::SetAutostart { on } => set_autostart(app, on),
        Action::StartService => {
            #[cfg(windows)]
            std::thread::spawn(|| {
                if let Err(e) = winsvc::start() {
                    warn!("can't start the Airhand service: {e:#}");
                }
            });
        }
        Action::OpenPermission { pane } => {
            #[cfg(target_os = "macos")]
            host::macos::open_privacy_settings(match pane {
                PermissionPane::Screen => host::macos::PrivacyPane::ScreenRecording,
                PermissionPane::Input => host::macos::PrivacyPane::Accessibility,
            });
        }
        Action::DisablePrivacy => {
            if let Some(h) = &state.services.lock().unwrap().host {
                h.disable_privacy();
            }
        }
        Action::SetPrivacyWallpaper => {
            #[cfg(target_os = "macos")]
            {
                let handle = app.clone();
                let handle2 = app.clone();
                let _ = app.run_on_main_thread(move || {
                    host::privacy::macos::pick_wallpaper_file(&handle2, move |picked| {
                        if let Some(path) = picked
                            && let Some(h) = &handle.state::<AppState>().services.lock().unwrap().host
                        {
                            h.set_privacy_wallpaper(Some(path));
                        }
                    });
                });
            }
            #[cfg(windows)]
            {
                let handle = app.clone();
                std::thread::spawn(move || {
                    if let Some(path) = host::privacy::windows::pick_wallpaper_file()
                        && let Some(h) = &handle.state::<AppState>().services.lock().unwrap().host
                    {
                        h.set_privacy_wallpaper(Some(path));
                    }
                });
            }
        }
        Action::ClearPrivacyWallpaper => {
            if let Some(h) = &state.services.lock().unwrap().host {
                h.set_privacy_wallpaper(None);
            }
        }
        Action::SetAutoReceiveDir => {
            #[cfg(target_os = "macos")]
            {
                let handle = app.clone();
                let _ = app.run_on_main_thread(move || {
                    clipfiles::macos::pick_auto_receive_dir(&handle);
                });
            }
        }
        Action::ClearAutoReceiveDir => {
            #[cfg(target_os = "macos")]
            clipfiles::macos::set_auto_receive_dir(None);
        }
        Action::CheckUpdate => updater::check_for_updates(app),
        Action::Uninstall => {
            #[cfg(target_os = "macos")]
            if login_item::bundle().is_some() {
                let handle = app.clone();
                let _ = app.run_on_main_thread(move || uninstall_app(&handle));
            }
        }
        Action::Quit => quit(app),
    }
}

/// 开机 / 登录时自动启动
#[cfg_attr(target_os = "linux", allow(unused_variables))]
fn set_autostart(app: &AppHandle, on: bool) {
    #[cfg(windows)]
    {
        let state = app.state::<AppState>();
        if let Some(Hosting::Service(link)) = &state.services.lock().unwrap().host {
            link.send(winsvc::ipc::ToAgent::SetAutostart { on });
        }
    }
    #[cfg(target_os = "macos")]
    {
        let hub = app.state::<AppState>().hub.clone();
        // 会经 XPC 问系统，不在主线程上等。要在系统设置里允许时，打开的是系统设置
        std::thread::spawn(move || match login_item::set(on, true) {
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
    }
}

/// 退出 Airhand。Windows 安装版：被控端也停止（和直接运行时一样，退出后本机不能再被控制）
fn quit(app: &AppHandle) {
    let state = app.state::<AppState>();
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

/// 托盘菜单（见 [`tray`]）
pub(crate) fn on_menu(app: &AppHandle, id: &str) {
    match id {
        "open" | "attention" => open_console(app),
        "copy_code" => {
            if let Some(code) = app.state::<AppState>().hub.borrow().host.code {
                match clipboard::set_text(&format!("{code:06}")) {
                    Ok(()) => info!("control code copied"),
                    Err(e) => warn!("copying failed: {e}"),
                }
            }
        }
        "kick_all" => do_action(app, Action::KickAll),
        "disable_privacy" => do_action(app, Action::DisablePrivacy),
        "check_update" => do_action(app, Action::CheckUpdate),
        #[cfg(target_os = "macos")]
        "receive_files" => {
            let handle = app.clone();
            let _ = app.run_on_main_thread(move || clipfiles::macos::choose(&handle));
        }
        #[cfg(target_os = "macos")]
        "cancel_receive" => clipfiles::macos::cancel(),
        "quit" => quit(app),
        _ => {}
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

/// 主窗口切换界面语言
#[tauri::command]
fn set_language(app: AppHandle, lang: Lang) {
    set_lang(&app, lang);
}

/// 主窗口切换外观（跟随系统 / 浅色 / 深色）
#[tauri::command]
fn set_theme(app: AppHandle, theme: theme::Theme) {
    apply_theme(&app, theme);
}

/// 主窗口里"本机"显示的（之后的变化是 `host-changed` 事件）
#[tauri::command]
fn host_state(state: tauri::State<'_, AppState>) -> status::HostView {
    host_view(&state)
}

fn host_view(state: &AppState) -> status::HostView {
    let hosting = state.services.lock().unwrap().host.is_some();
    status::HostView::of(&state.hub.borrow(), hosting)
}

/// 主窗口里对本机和 Airhand 本身的操作（见 [`Action`]）
#[tauri::command]
fn app_action(app: AppHandle, action: Action) {
    do_action(&app, action);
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
        Some(w) => w.set_fullscreen(on).map_err(Problem::failed),
        None => Ok(()),
    }
}

/// 弹出窗口是不是全屏（已经关掉了的算不是）
#[tauri::command]
fn popout_fullscreen(app: AppHandle, label: String) -> Result<bool, Problem> {
    match popout::window(&app, &label) {
        Some(w) => w.is_fullscreen().map_err(Problem::failed),
        None => Ok(false),
    }
}

/// 把系统指针移到控制台网页里的 (x, y)（物理像素）。移不了时返回错误，界面改为持续滚动（见 [`pointer`]）
#[tauri::command]
fn warp_pointer(window: tauri::WebviewWindow, x: f64, y: f64) -> Result<(), Problem> {
    pointer::warp(&window, x, y).map_err(|e| Problem::failed(format!("{e:#}")))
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
    match popout::window(&app, &label) {
        Some(w) => w.destroy().map_err(Problem::failed),
        None => Ok(()),
    }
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
    // 登录时自动启动的（Windows 的 Run 项带着它）：只在托盘里，不打开主窗口
    let background = std::env::args().skip(1).any(|a| a == BACKGROUND_ARG);
    let Some(instance) = single_instance::acquire(!background) else {
        // 已经有一个实例在运行（托盘里）：请它打开主窗口（用户打开的话），这一个退出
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
    if let Err(e) = host::mic::cleanup_stale() {
        warn!("removing a stale virtual microphone: {e}");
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
            theme: Mutex::new(config::settings().theme),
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
            set_theme,
            host_state,
            app_action,
            clipboard_text,
            set_fullscreen,
            window_fullscreen,
            warp_pointer,
            popout_set_fullscreen,
            popout_fullscreen,
            popout_focus,
            popout_close,
            set_mac_shortcut_capture,
            send_wol,
            devices_load,
            devices_save,
            display_topo::prepare_secondary_display,
            display_topo::restore_secondary_display,
            display_topo::place_popout_on_secondary,
            display_topo::kvm_poll_cursor,
            display_topo::kvm_release_cursor,
        ])
        .setup(move |app| {
            let handle = app.handle().clone();
            // macOS：第一次从"应用程序"文件夹运行（在 login_item_startup 记下 autostart 之前看）
            #[cfg(target_os = "macos")]
            let first_run = config::autostart_default_pending();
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
            // 用户打开了 Airhand：打开主窗口；登录时自动启动的只在托盘里。macOS 是菜单栏程序，登录时自动启动分辨不出来，
            // 只在第一次运行时打开（之后在访达里再打开一次 Airhand 时打开，见下面的 RunEvent::Reopen）
            let dev_controller =
                cfg!(debug_assertions) && std::env::var_os("AIRHAND_DEV_CONTROLLER").is_some();
            #[cfg(not(target_os = "macos"))]
            let show = !background;
            #[cfg(target_os = "macos")]
            let show = !background && first_run;
            if dev_controller || show {
                open_console(&handle);
            }
            #[cfg(target_os = "macos")]
            {
                host::macos::request_permissions();
                watch_permissions(hub.clone());
                login_item_startup(hub.clone());
            }

            // 状态（或界面语言）变化 → 刷新托盘 / 通知主窗口
            let mut rx = hub.subscribe();
            tauri::async_runtime::spawn(async move {
                let mut lang = None;
                let mut host = None;
                loop {
                    let st = rx.borrow_and_update().clone();
                    tray::refresh(&handle, &st);
                    // 主窗口的"本机"：只在变了的时候发（主窗口打开时自己取一次，见 host_state）
                    let view = host_view(&handle.state::<AppState>());
                    if host.as_ref() != Some(&view) {
                        let _ = handle.emit_to(CONSOLE, "host-changed", &view);
                        host = Some(view);
                    }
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
    // 用户又打开了一次 Airhand（这一个已经在托盘里运行）：打开主窗口
    {
        let h = app.handle().clone();
        instance.on_activate(move || {
            let handle = h.clone();
            let _ = h.run_on_main_thread(move || open_console(&handle));
        });
    }
    let _instance = instance;
    // macOS：启动后只有菜单栏图标，程序坞里没有图标；打开主窗口时才显示。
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
        // macOS：在访达、启动台里又打开了一次 Airhand（系统不启动第二个，而是告诉这一个）、点了程序坞里的图标
        #[cfg(target_os = "macos")]
        RunEvent::Reopen { .. } => open_console(app),
        RunEvent::Exit => {
            EXITING.store(true, Ordering::Release);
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

/// macOS：用户在系统设置里授予 / 收回权限、打开 / 关掉登录时自动启动时刷新托盘菜单
/// （菜单里有未授权的提示、登录时自动启动的勾选）。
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
            // 问系统要几毫秒到几十毫秒（XPC），不占用异步运行时的线程
            let Ok(item) = tokio::task::spawn_blocking(login_item::state).await else {
                continue;
            };
            let before = hub.borrow().login_item;
            // 还没查过（启动时由 login_item_startup 查）或者没变：不动
            if before.is_none() || item == before {
                continue;
            }
            info!(state = ?item, "open at login changed in System Settings");
            if let Some(s) = item {
                record_login_item(s);
            }
            hub.send_modify(|st| st.login_item = item);
        }
    });
}

/// macOS：启动时查一下登录时自动启动的状态。第一次从"应用程序"文件夹运行时（config.toml 里还没有 `autostart`）
/// 和 Windows 一样默认打开，只做这一次：之后用户在菜单或者系统设置里关掉了就一直关着（见 [`login_item`]）。
#[cfg(target_os = "macos")]
fn login_item_startup(hub: StatusHub) {
    use login_item::State;
    std::thread::spawn(move || {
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
