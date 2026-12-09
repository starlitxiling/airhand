//! macOS receives clipboard offers from the menu bar. The general pasteboard is independent.

mod staging;
mod transfer;

use std::ffi::CString;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use airhand_link::files::RemoteOffer;
use anyhow::Result;
use objc2::MainThreadMarker;
use objc2_app_kit::{NSAlert, NSModalResponseOK, NSOpenPanel};
use objc2_foundation::NSString;
use tauri::AppHandle;
use tokio::sync::oneshot;
use tracing::{info, warn};

use crate::status::StatusHub;
use transfer::ReceiveState;

#[derive(Default)]
struct Inbox {
    offer: Option<RemoteOffer>,
    choosing: bool,
    job: Option<Job>,
    stopped: bool,
}

struct Job {
    cancel: Option<oneshot::Sender<()>>,
    progress: Arc<Mutex<ReceiveState>>,
    worker: JoinHandle<()>,
}

fn inbox() -> &'static Mutex<Inbox> {
    static INBOX: OnceLock<Mutex<Inbox>> = OnceLock::new();
    INBOX.get_or_init(Default::default)
}

fn auto_receive_slot() -> &'static Mutex<Option<PathBuf>> {
    static DIR: OnceLock<Mutex<Option<PathBuf>>> = OnceLock::new();
    DIR.get_or_init(|| Mutex::new(None))
}

static HUB: OnceLock<StatusHub> = OnceLock::new();
static APP: OnceLock<AppHandle> = OnceLock::new();
static PICKING_AUTO_DIR: AtomicBool = AtomicBool::new(false);

const PROGRESS_REFRESH_INTERVAL: Duration = Duration::from_millis(200);

pub fn init(hub: &StatusHub) {
    let _ = HUB.set(hub.clone());
    let configured = crate::config::settings().auto_receive_dir.clone();
    *auto_receive_slot().lock().unwrap() = configured.as_deref().map(PathBuf::from);
    hub.send_modify(|st| st.host.auto_receive_dir = configured);
    if let Err(e) = recover() {
        warn!("cleaning up an interrupted file transfer: {e}");
    }
}

/// 在 Tauri `.setup` 阶段绑定 `AppHandle`，供自动接收文件在出错时回主线程提示用户。
pub fn attach_app(app: AppHandle) {
    let _ = APP.set(app);
}

fn refresh() {
    if let Some(hub) = HUB.get() {
        hub.send_modify(|_| {});
    }
}

fn current_auto_receive_dir() -> Option<PathBuf> {
    auto_receive_slot().lock().unwrap().clone()
}

/// 校验目录存在且当前进程可写（无任何文件系统副作用）。
fn is_writable_dir(path: &Path) -> bool {
    if !std::fs::metadata(path).is_ok_and(|m| m.is_dir()) {
        return false;
    }
    let Ok(cstr) = CString::new(path.as_os_str().as_encoded_bytes()) else {
        return false;
    };
    unsafe { libc::access(cstr.as_ptr(), libc::W_OK | libc::X_OK) == 0 }
}

/// 提取自动接收目录的末级目录名，便于在托盘菜单中紧凑展示。
#[allow(dead_code)]
pub fn folder_display_name(dir: &str) -> &str {
    Path::new(dir)
        .file_name()
        .and_then(|n| n.to_str())
        .filter(|s| !s.is_empty())
        .unwrap_or(dir)
}

/// 更新或清除 macOS 自动接收目录（立即同步托盘状态并在后台写入 `config.toml`）。
pub fn set_auto_receive_dir(dir: Option<PathBuf>) {
    let normalized = dir
        .map(|p| p.to_string_lossy().trim().to_owned())
        .filter(|s| !s.is_empty());
    *auto_receive_slot().lock().unwrap() = normalized.as_deref().map(PathBuf::from);
    if let Some(hub) = HUB.get() {
        let copy = normalized.clone();
        hub.send_modify(|st| st.host.auto_receive_dir = copy);
    }
    std::thread::spawn(move || {
        if let Err(e) = crate::config::save_auto_receive_dir(normalized.as_deref()) {
            warn!("can't save auto_receive_dir: {e:#}");
        }
    });
}

/// 弹出原生目录选择器（`NSOpenPanel`）配置自动接收目录（必须在主线程调用）。
pub fn pick_auto_receive_dir(_app: &AppHandle) {
    let Some(mtm) = MainThreadMarker::new() else {
        return;
    };
    if PICKING_AUTO_DIR
        .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
        .is_err()
    {
        return;
    }
    struct PickGuard;
    impl Drop for PickGuard {
        fn drop(&mut self) {
            PICKING_AUTO_DIR.store(false, Ordering::Release);
        }
    }
    let _guard = PickGuard;

    let panel = NSOpenPanel::openPanel(mtm);
    panel.setCanChooseFiles(false);
    panel.setCanChooseDirectories(true);
    panel.setCanCreateDirectories(true);
    panel.setAllowsMultipleSelection(false);
    panel.setMessage(Some(&NSString::from_str(&tr!(
        "选择自动保存远程剪贴板文件的文件夹。",
        "Choose a folder to automatically save incoming remote files."
    ))));
    panel.setPrompt(Some(&NSString::from_str(&tr!("选择", "Choose"))));
    crate::tray::front_panel(mtm, &panel);
    if panel.runModal() == NSModalResponseOK
        && let Some(dest) = panel.URL().and_then(|u| u.to_file_path())
    {
        if is_writable_dir(&dest) {
            info!(dir = %dest.display(), "configured macOS auto-receive directory");
            set_auto_receive_dir(Some(dest));
        } else {
            message_box(&tr!(
                "所选文件夹不可写，请选择其他文件夹。",
                "The selected folder isn't writable. Please choose another folder."
            ));
        }
    }
}

pub(super) fn apply(offer: RemoteOffer) {
    if offer.stage_for_paste() {
        super::staged::apply_macos(offer);
        return;
    }
    let mut state = inbox().lock().unwrap();
    if !state.stopped && offer.is_current() {
        state.offer = Some(offer.clone());
        if !state.choosing
            && state.job.is_none()
            && !offer.items().is_empty()
            && let Some(dest) = current_auto_receive_dir()
        {
            if is_writable_dir(&dest) {
                if let Some(app) = APP.get().cloned() {
                    match Job::start(app, offer.clone(), dest.clone(), true) {
                        Ok(job) => {
                            info!(
                                dir = %dest.display(),
                                items = offer.items().len(),
                                "auto-receiving remote file offer"
                            );
                            state.job = Some(job);
                        }
                        Err(e) => warn!("can't start auto-receive job: {e}"),
                    }
                }
            } else {
                warn!(
                    dir = %dest.display(),
                    "auto-receive directory is missing or not writable; leaving offer for manual receive"
                );
            }
        }
    }
    drop(state);
    offer.ready();
    refresh();
}

pub(super) fn withdraw(key: u64) {
    let mut state = inbox().lock().unwrap();
    if state.offer.as_ref().is_some_and(|o| o.key() == key) {
        state.offer = None;
        drop(state);
        refresh();
    }
}

impl Inbox {
    fn available(&self) -> Option<&RemoteOffer> {
        self.offer
            .as_ref()
            .filter(|o| !o.items().is_empty() && o.is_current())
    }
}

fn format_bytes(bytes: u64) -> String {
    const KB: f64 = 1024.0;
    const MB: f64 = 1024.0 * 1024.0;
    const GB: f64 = 1024.0 * 1024.0 * 1024.0;
    let b = bytes as f64;
    if bytes < 1024 {
        format!("{bytes} B")
    } else if b < MB {
        format!("{:.1} KB", b / KB)
    } else if b < GB {
        format!("{:.1} MB", b / MB)
    } else {
        format!("{:.2} GB", b / GB)
    }
}

fn format_progress(p: &ReceiveState) -> String {
    if let Some(pct) = p.percent() {
        let done = format_bytes(p.done_bytes.min(p.total_bytes));
        let total = format_bytes(p.total_bytes);
        if p.total_files > 1 {
            let files = format!("{}/{}", p.done_files.min(p.total_files), p.total_files);
            tr!(
                "正在接收文件 {pct}% ({done} / {total} · {files})",
                "Receiving files {pct}% ({done} / {total} · {files})"
            )
        } else {
            tr!(
                "正在接收文件 {pct}% ({done} / {total})",
                "Receiving files {pct}% ({done} / {total})"
            )
        }
    } else if p.total_files > 0 {
        let done = p.done_files.min(p.total_files);
        let total = p.total_files;
        tr!(
            "正在接收文件（{done}/{total}）",
            "Receiving files ({done}/{total})"
        )
    } else {
        tr!("正在接收文件…", "Receiving files…")
    }
}

/// 正在接收文件时返回托盘菜单顶部的进度状态行；空闲时返回 `None`。
pub fn progress_label() -> Option<String> {
    let progress = {
        let state = inbox().lock().unwrap();
        state.job.as_ref().map(|j| j.progress.clone())
    }?;
    let snap = *progress.lock().unwrap();
    Some(format_progress(&snap))
}

pub fn menu_item() -> (&'static str, String, bool) {
    let state = inbox().lock().unwrap();
    if let Some(job) = &state.job {
        (
            "cancel_receive",
            tr!("取消接收文件", "Cancel file transfer"),
            job.cancel.is_some(),
        )
    } else {
        (
            "receive_files",
            tr!("接收文件到…", "Receive files to…"),
            !state.stopped && !state.choosing && state.available().is_some(),
        )
    }
}

pub fn cancel() {
    if let Some(tx) = inbox()
        .lock()
        .unwrap()
        .job
        .as_mut()
        .and_then(|j| j.cancel.take())
    {
        let _ = tx.send(());
    }
    refresh();
}

/// Snapshot before showing the panel. A copy in another session while the panel is open
/// cannot switch which files the user is accepting.
pub fn choose(app: &AppHandle) {
    let Some(mtm) = MainThreadMarker::new() else {
        return;
    };
    let offer = {
        let mut state = inbox().lock().unwrap();
        if state.choosing || state.job.is_some() || state.stopped {
            return;
        }
        let Some(offer) = state.available().cloned() else {
            return;
        };
        state.choosing = true;
        offer
    };
    refresh();
    let panel = NSOpenPanel::openPanel(mtm);
    panel.setCanChooseFiles(false);
    panel.setCanChooseDirectories(true);
    panel.setCanCreateDirectories(true);
    panel.setAllowsMultipleSelection(false);
    let count = offer.items().len();
    let first = offer.items()[0].name();
    panel.setMessage(Some(&NSString::from_str(&tr!(
        "选择接收“{first}”等 {count} 项的文件夹。",
        "Choose a folder for {count} item(s), starting with “{first}”."
    ))));
    panel.setPrompt(Some(&NSString::from_str(&tr!("接收", "Receive"))));
    crate::tray::front_panel(mtm, &panel);
    let dest = (panel.runModal() == NSModalResponseOK)
        .then(|| panel.URL().and_then(|u| u.to_file_path()))
        .flatten();
    let mut state = inbox().lock().unwrap();
    state.choosing = false;
    let result = match dest {
        Some(dest) if !state.stopped && state.available() == Some(&offer) => {
            Job::start(app.clone(), offer, dest, false)
                .map(|job| state.job = Some(job))
                .map_err(|e| e.to_string())
        }
        Some(_) if !state.stopped => Err(tr!(
            "文件清单已改变，请重新选择“接收文件到…”。",
            "The file offer changed. Choose Receive files to… again."
        )),
        _ => Ok(()),
    };
    drop(state);
    refresh();
    if let Err(e) = result {
        message_box(&e);
    }
}

fn message_box(message: &str) {
    if crate::EXITING.load(Ordering::Acquire) {
        return;
    }
    let Some(mtm) = MainThreadMarker::new() else {
        return;
    };
    let alert = NSAlert::new(mtm);
    alert.setMessageText(&NSString::from_str(message));
    alert.addButtonWithTitle(&NSString::from_str(&tr!("好", "OK")));
    crate::tray::front_panel(mtm, &alert.window());
    alert.runModal();
}

impl Job {
    fn start(
        app: AppHandle,
        offer: RemoteOffer,
        dest: PathBuf,
        auto_received: bool,
    ) -> io::Result<Self> {
        let (tx, rx) = oneshot::channel();
        let progress = Arc::new(Mutex::new(ReceiveState::from_items(offer.items())));
        let job_progress = progress.clone();
        let worker = std::thread::Builder::new()
            .name("airhand-receive".into())
            .spawn(move || {
                let mut last_refresh = Instant::now() - PROGRESS_REFRESH_INTERVAL;
                let mut last_pct: Option<u8> = None;
                let mut last_files: (usize, usize) = (0, 0);
                let result = offer.runtime().block_on(async {
                    staging::receive(&staging::config_dir()?, &dest, rx, async |stage| {
                        transfer::download(&offer, stage, job_progress.clone(), |snap| {
                            let pct = snap.percent();
                            let files = (snap.done_files, snap.total_files);
                            let now = Instant::now();
                            if pct != last_pct
                                || files != last_files
                                || now.saturating_duration_since(last_refresh)
                                    >= PROGRESS_REFRESH_INTERVAL
                            {
                                last_pct = pct;
                                last_files = files;
                                last_refresh = now;
                                refresh();
                            }
                        })
                        .await
                    })
                    .await
                });
                Self::finished(&app, result, auto_received);
            })?;
        Ok(Self {
            cancel: Some(tx),
            progress,
            worker,
        })
    }

    fn finished(app: &AppHandle, result: Result<Option<(usize, usize)>>, auto_received: bool) {
        let mut state = inbox().lock().unwrap();
        state.job = None;
        let stopped = state.stopped;
        drop(state);
        if stopped {
            return;
        }
        refresh();
        let message = match result {
            Ok(Some((n, skipped))) if auto_received => {
                info!(received = n, skipped, "auto-received remote files");
                return;
            }
            Ok(Some((n, 0))) => tr!("已接收 {n} 项。", "Received {n} item(s)."),
            Ok(Some((n, skipped))) => tr!(
                "已接收 {n} 项，跳过了 {skipped} 个链接或不支持的项目。",
                "Received {n} item(s). Skipped {skipped} links or unsupported entries."
            ),
            Ok(None) => return,
            Err(e) => tr!(
                "接收文件失败。\n{e:#}",
                "Could not receive the files.\n{e:#}"
            ),
        };
        let _ = app.run_on_main_thread(move || message_box(&message));
    }
}

fn recover() -> io::Result<()> {
    staging::recover(&staging::config_dir()?)
}

/// The worker must finish before uninstall removes its recovery record or resets permissions.
pub fn shutdown() -> io::Result<()> {
    let job = {
        let mut state = inbox().lock().unwrap();
        state.stopped = true;
        state.offer = None;
        state.job.take()
    };
    if let Some(job) = job {
        drop(job.cancel);
        let _ = job.worker.join();
    }
    recover()
}
