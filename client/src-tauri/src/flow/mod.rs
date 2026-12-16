//! Airhand Flow 2.0 — Rust native background borderless KM router.
//!
//! Replaces the legacy 16ms WebView `kvm_poll_cursor` + `console.show()/set_focus()` loop:
//! * Background OS hooks (`capture_macos` / `capture_win`) detect outer-edge light push across
//!   active displays (shared with `standby.rs`) without ever waking or focusing any Airhand window.
//! * Directly dispatches `InputEvent` and Copy-Flick-Paste (`ClipSyncBegin` + `Clipboard`)
//!   into the attached `ControllerService` at 0-IPC overhead.
//! * Enforces pure hook-thread escape hatches (`Esc×2` / `Ctrl+Alt+K`), 600ms peer-alive
//!   watchdog, and multi-hook coordination (`is_remote_captured()` for `keygrab` & `standby`).

#[cfg(target_os = "macos")]
mod capture_macos;
#[cfg(windows)]
mod capture_win;
pub(crate) mod geometry;
mod keymap;
pub(crate) mod router;

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, LazyLock, Mutex, OnceLock, mpsc};
use std::time::{Duration, Instant};

use airhand_link::controller::{Command, ControllerService};
use airhand_proto::session::{ControllerMsg, MouseButton};
use serde::Serialize;
use tauri::{AppHandle, Emitter};
use tracing::{debug, info};

use self::geometry::{FlowNeighbor, FlowRect};
use self::router::{FlowAction, FlowInput, FlowRouter, FlowSnapshot};

/// Lock-free flag queried by `keygrab`, `keygrab_win`, and `standby` (Carbon C3).
pub(crate) static REMOTE_CAPTURED: AtomicBool = AtomicBool::new(false);

pub fn is_remote_captured() -> bool {
    REMOTE_CAPTURED.load(Ordering::Acquire)
}

#[derive(Debug)]
pub(crate) enum HookEvent {
    MouseMove { cx: f64, cy: f64, dx: f64, dy: f64 },
    MouseButton { button: MouseButton, down: bool },
    Wheel { dx: i32, dy: i32 },
    Key { code: String, down: bool },
    EscapeHatch,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct FlowUiEvent {
    #[serde(flatten)]
    status: FlowSnapshot,
    #[serde(skip_serializing_if = "Option::is_none")]
    clamshell_peer_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    clamshell_label: Option<String>,
}

struct FlowRuntime {
    epoch: Instant,
    router: Mutex<FlowRouter>,
    service: Mutex<Option<Arc<ControllerService>>>,
    last_clip_sent: Mutex<Option<(u32, String)>>,
    worker_started: AtomicBool,
    tx: Mutex<Option<mpsc::Sender<HookEvent>>>,
}

static RUNTIME: LazyLock<FlowRuntime> = LazyLock::new(|| FlowRuntime {
    epoch: Instant::now(),
    router: Mutex::new(FlowRouter::new()),
    service: Mutex::new(None),
    last_clip_sent: Mutex::new(None),
    worker_started: AtomicBool::new(false),
    tx: Mutex::new(None),
});

static APP_HANDLE: OnceLock<AppHandle> = OnceLock::new();

fn now_ms() -> u64 {
    RUNTIME.epoch.elapsed().as_millis() as u64
}

pub fn init(app: AppHandle) {
    let _ = APP_HANDLE.set(app);
}

/// Attach or detach the active desktop `ControllerService` (invoked via `Setup::on_service`).
pub fn attach_service(svc: Option<Arc<ControllerService>>) {
    let detached = svc.is_none();
    *RUNTIME.service.lock().unwrap() = svc;
    if detached {
        *RUNTIME.last_clip_sent.lock().unwrap() = None;
        let actions = RUNTIME
            .router
            .lock()
            .unwrap()
            .configure(false, Vec::new(), now_ms());
        execute_actions(actions);
        stop_platform_hook();
    }
}

/// Immediately release any active capture and uninstall background hooks (called on app exit).
pub fn shutdown() {
    let actions = RUNTIME
        .router
        .lock()
        .unwrap()
        .configure(false, Vec::new(), now_ms());
    execute_actions(actions);
    stop_platform_hook();
}

fn current_local_display_rects() -> Vec<FlowRect> {
    let rects = crate::standby::active_allowed_display_rects();
    rects
        .into_iter()
        .map(|r| {
            FlowRect::new(
                f64::from(r.left),
                f64::from(r.top),
                f64::from(r.right.saturating_sub(r.left)),
                f64::from(r.bottom.saturating_sub(r.top)),
            )
        })
        .collect()
}

fn ensure_worker_running() -> mpsc::Sender<HookEvent> {
    if let Some(tx) = RUNTIME.tx.lock().unwrap().clone() {
        return tx;
    }
    let (tx, rx) = mpsc::channel::<HookEvent>();
    *RUNTIME.tx.lock().unwrap() = Some(tx.clone());
    if !RUNTIME.worker_started.swap(true, Ordering::AcqRel) {
        let _ = std::thread::Builder::new()
            .name("airhand-flow-worker".into())
            .spawn(move || {
                let mut last_display_refresh = Instant::now() - Duration::from_secs(5);
                loop {
                    let timeout = if is_remote_captured() {
                        Duration::from_millis(150)
                    } else {
                        Duration::from_millis(500)
                    };
                    match rx.recv_timeout(timeout) {
                        Ok(ev) => {
                            if !is_remote_captured()
                                && last_display_refresh.elapsed() >= Duration::from_secs(2)
                            {
                                let rects = current_local_display_rects();
                                if !rects.is_empty() {
                                    RUNTIME.router.lock().unwrap().set_local_displays(rects);
                                }
                                last_display_refresh = Instant::now();
                            }
                            let input = match ev {
                                HookEvent::MouseMove { cx, cy, dx, dy } => {
                                    FlowInput::MouseMove { cx, cy, dx, dy }
                                }
                                HookEvent::MouseButton { button, down } => {
                                    FlowInput::MouseButton { button, down }
                                }
                                HookEvent::Wheel { dx, dy } => FlowInput::Wheel { dx, dy },
                                HookEvent::Key { code, down } => FlowInput::Key { code, down },
                                HookEvent::EscapeHatch => {
                                    FlowInput::DirectSwitch { peer_id: None }
                                }
                            };
                            let actions = RUNTIME.router.lock().unwrap().handle(input, now_ms());
                            execute_actions(actions);
                        }
                        Err(mpsc::RecvTimeoutError::Timeout) => {
                            if is_remote_captured() {
                                let active_peer = match RUNTIME.router.lock().unwrap().owner() {
                                    router::FlowOwner::Remote { peer_id, sid, .. } => {
                                        Some((peer_id.clone(), *sid))
                                    }
                                    router::FlowOwner::Local => None,
                                };
                                let svc = RUNTIME.service.lock().unwrap().clone();
                                let actions = if let Some((peer_id, sid)) = active_peer {
                                    match svc {
                                        Some(s) if s.session_alive(sid) => RUNTIME
                                            .router
                                            .lock()
                                            .unwrap()
                                            .handle(FlowInput::PeerAlive { peer_id }, now_ms()),
                                        Some(_) => RUNTIME
                                            .router
                                            .lock()
                                            .unwrap()
                                            .handle(FlowInput::PeerLost { peer_id }, now_ms()),
                                        None => RUNTIME
                                            .router
                                            .lock()
                                            .unwrap()
                                            .handle(FlowInput::WatchdogTick, now_ms()),
                                    }
                                } else {
                                    Vec::new()
                                };
                                execute_actions(actions);
                            }
                        }
                        Err(mpsc::RecvTimeoutError::Disconnected) => break,
                    }
                }
            });
    }
    tx
}

fn start_platform_hook() {
    let tx = ensure_worker_running();
    #[cfg(target_os = "macos")]
    {
        let _ = capture_macos::start(tx);
    }
    #[cfg(windows)]
    {
        let _ = capture_win::start(tx);
    }
    #[cfg(not(any(target_os = "macos", windows)))]
    let _ = tx;
}

fn stop_platform_hook() {
    #[cfg(target_os = "macos")]
    capture_macos::stop();
    #[cfg(windows)]
    capture_win::stop();
    REMOTE_CAPTURED.store(false, Ordering::Release);
}

fn engage_platform_capture() {
    #[cfg(target_os = "macos")]
    capture_macos::engage_remote_capture();
    #[cfg(windows)]
    capture_win::engage_remote_capture();
    #[cfg(not(any(target_os = "macos", windows)))]
    REMOTE_CAPTURED.store(true, Ordering::Release);
}

fn release_platform_capture(warp_to: Option<(f64, f64)>) {
    #[cfg(target_os = "macos")]
    capture_macos::release_remote_capture(warp_to);
    #[cfg(windows)]
    capture_win::release_remote_capture(warp_to);
    #[cfg(not(any(target_os = "macos", windows)))]
    {
        let _ = warp_to;
        REMOTE_CAPTURED.store(false, Ordering::Release);
    }
}

fn emit_ui_state(clamshell: Option<(String, String)>) {
    let Some(app) = APP_HANDLE.get() else {
        return;
    };
    let status = RUNTIME.router.lock().unwrap().snapshot();
    let payload = FlowUiEvent {
        status,
        clamshell_peer_id: clamshell.as_ref().map(|(id, _)| id.clone()),
        clamshell_label: clamshell.map(|(_, l)| l),
    };
    let _ = app.emit("flow-state", payload);
}

fn execute_actions(actions: Vec<FlowAction>) {
    if actions.is_empty() {
        return;
    }
    let svc = RUNTIME.service.lock().unwrap().clone();
    for action in actions {
        match action {
            FlowAction::EnterRemote {
                peer_id,
                sid,
                label,
                ..
            } => {
                info!(%peer_id, sid, %label, "Flow 2.0 entered remote peer");
                engage_platform_capture();
                emit_ui_state(None);
            }
            FlowAction::ReturnLocal {
                return_x,
                return_y,
                reason,
            } => {
                info!(?reason, "Flow 2.0 returned to local host");
                release_platform_capture(Some((return_x, return_y)));
                emit_ui_state(None);
            }
            FlowAction::SendInput { sid, events } => {
                if let Some(svc) = &svc {
                    if let Err(e) = svc.command(Command::Input { sid, events }) {
                        debug!(sid, ?e, "Flow 2.0 send input failed; releasing capture");
                        let peer_id = match RUNTIME.router.lock().unwrap().owner() {
                            router::FlowOwner::Remote { peer_id, .. } => Some(peer_id.clone()),
                            router::FlowOwner::Local => None,
                        };
                        if let Some(peer_id) = peer_id {
                            let release = RUNTIME
                                .router
                                .lock()
                                .unwrap()
                                .handle(FlowInput::PeerLost { peer_id }, now_ms());
                            execute_actions(release);
                        }
                    }
                }
            }
            FlowAction::SyncClipboard { sid, seq } => {
                if let Some(svc) = &svc {
                    // Copy-Flick-Paste: read local text clipboard off-hook on the Flow worker thread.
                    // Send Control-lane `ClipSyncBegin` BEFORE Bulk-lane `Clipboard` so the host arms
                    // its non-blocking 250ms Paste Barrier (Carbon C2).
                    if let Some(text) = read_local_clipboard_text()
                        && !text.is_empty()
                    {
                        let mut last = RUNTIME.last_clip_sent.lock().unwrap();
                        let unchanged = last
                            .as_ref()
                            .is_some_and(|(prev_sid, prev_text)| *prev_sid == sid && *prev_text == text);
                        if !unchanged {
                            *last = Some((sid, text.clone()));
                            drop(last);
                            let _ = svc.send_control(sid, ControllerMsg::ClipSyncBegin { seq });
                            let _ = svc.command(Command::Clipboard { sid, text });
                        }
                    }
                }
            }
            FlowAction::NotifyClamshell { peer_id, label } => {
                info!(%peer_id, %label, "Flow 2.0 neighbor is in clamshell mode");
                emit_ui_state(Some((peer_id, label)));
            }
        }
    }
}

fn read_local_clipboard_text() -> Option<String> {
    let mut cb = arboard::Clipboard::new().ok()?;
    let text = cb.get_text().ok()?;
    if text.len() > airhand_proto::session::MAX_CLIPBOARD_TEXT {
        return None;
    }
    Some(text)
}

#[tauri::command]
pub fn flow_configure(enabled: bool, neighbors: Vec<FlowNeighbor>) -> FlowSnapshot {
    let rects = current_local_display_rects();
    let actions = {
        let mut r = RUNTIME.router.lock().unwrap();
        if !rects.is_empty() {
            r.set_local_displays(rects);
        }
        r.configure(enabled, neighbors, now_ms())
    };
    execute_actions(actions);
    let snap = RUNTIME.router.lock().unwrap().snapshot();
    if enabled && snap.neighbors_count > 0 {
        start_platform_hook();
    } else {
        stop_platform_hook();
    }
    emit_ui_state(None);
    snap
}

#[tauri::command]
pub fn flow_status() -> FlowSnapshot {
    RUNTIME.router.lock().unwrap().snapshot()
}

#[tauri::command]
pub fn flow_switch_peer(peer_id: Option<String>) -> FlowSnapshot {
    let rects = current_local_display_rects();
    let actions = {
        let mut r = RUNTIME.router.lock().unwrap();
        if !rects.is_empty() {
            r.set_local_displays(rects);
        }
        r.handle(FlowInput::DirectSwitch { peer_id }, now_ms())
    };
    execute_actions(actions);
    RUNTIME.router.lock().unwrap().snapshot()
}

#[tauri::command]
pub fn flow_peer_heartbeat(
    peer_id: String,
    online: bool,
    clamshell: bool,
    locked_or_uac: Option<bool>,
) -> FlowSnapshot {
    let actions = {
        let mut r = RUNTIME.router.lock().unwrap();
        let mut out = r.update_peer_state(&peer_id, online, clamshell, now_ms());
        if locked_or_uac == Some(true) {
            out.extend(r.handle(FlowInput::PeerLockedOrUac { peer_id }, now_ms()));
        }
        out
    };
    execute_actions(actions);
    RUNTIME.router.lock().unwrap().snapshot()
}
