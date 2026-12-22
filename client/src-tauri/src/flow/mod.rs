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

use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, LazyLock, Mutex, OnceLock, mpsc};
use std::time::{Duration, Instant};

use airhand_link::Problem;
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

const WATCHDOG_TICK_INTERVAL_MS: u64 = 150;
const PEER_PROBE_INTERVAL_MS: u64 = 1_000;
const PEER_PROBE_TIMEOUT: Duration = Duration::from_millis(600);
const PEER_PROBE_MAX_CONSECUTIVE_FAILURES: u8 = 2;

/// Pure monotonic-timestamp scheduler for Flow 2.0 liveness probes & watchdog ticks.
/// Driven from BOTH `Ok(ev)` and `RecvTimeoutError::Timeout` branches so 60–125Hz active
/// mouse/keyboard input never starves probes or prevents stalled-session detection.
#[derive(Debug, Default)]
struct ProbeScheduler {
    generation: u64,
    in_flight: bool,
    last_probe_at_ms: Option<u64>,
    last_tick_at_ms: Option<u64>,
    consecutive_failures: u8,
}

impl ProbeScheduler {
    fn reset(&mut self) {
        self.generation = self.generation.wrapping_add(1);
        self.in_flight = false;
        self.last_probe_at_ms = None;
        self.last_tick_at_ms = None;
        self.consecutive_failures = 0;
    }

    fn should_tick(&mut self, now_ms: u64) -> bool {
        let due = self
            .last_tick_at_ms
            .is_none_or(|prev| now_ms.saturating_sub(prev) >= WATCHDOG_TICK_INTERVAL_MS);
        if due {
            self.last_tick_at_ms = Some(now_ms);
        }
        due
    }

    fn try_begin_probe(&mut self, now_ms: u64, force: bool) -> Option<u64> {
        if self.in_flight {
            return None;
        }
        if !force
            && self
                .last_probe_at_ms
                .is_some_and(|prev| now_ms.saturating_sub(prev) < PEER_PROBE_INTERVAL_MS)
        {
            return None;
        }
        self.in_flight = true;
        self.last_probe_at_ms = Some(now_ms);
        Some(self.generation)
    }

    fn on_probe_aborted(&mut self, gen_id: u64) {
        if self.generation == gen_id {
            self.in_flight = false;
        }
    }

    /// Returns `Some(exceeded_failures)` if `gen_id` matches the active capture generation.
    fn on_probe_finished(&mut self, gen_id: u64, ok: bool) -> Option<bool> {
        if self.generation != gen_id {
            return None;
        }
        self.in_flight = false;
        if ok {
            self.consecutive_failures = 0;
            Some(false)
        } else {
            self.consecutive_failures = self.consecutive_failures.saturating_add(1);
            // Allow immediate retry after a single transient timeout/error.
            self.last_probe_at_ms = None;
            Some(self.consecutive_failures >= PEER_PROBE_MAX_CONSECUTIVE_FAILURES)
        }
    }
}

fn lock_unpoison<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

#[derive(Debug)]
pub(crate) enum HookEvent {
    MouseMove { cx: f64, cy: f64, dx: f64, dy: f64 },
    MouseButton { button: MouseButton, down: bool },
    Wheel { dx: i32, dy: i32 },
    Key { code: String, down: bool },
    EscapeHatch,
    PeerProbeResult {
        gen_id: u64,
        peer_id: String,
        sid: u32,
        ok: bool,
        locked_or_uac: bool,
        session_ended: bool,
    },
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
    probe: Mutex<ProbeScheduler>,
    worker_started: AtomicBool,
    tx: Mutex<Option<mpsc::Sender<HookEvent>>>,
}

static RUNTIME: LazyLock<FlowRuntime> = LazyLock::new(|| FlowRuntime {
    epoch: Instant::now(),
    router: Mutex::new(FlowRouter::new()),
    service: Mutex::new(None),
    last_clip_sent: Mutex::new(None),
    probe: Mutex::new(ProbeScheduler::default()),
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
    *lock_unpoison(&RUNTIME.service) = svc;
    if detached {
        *lock_unpoison(&RUNTIME.last_clip_sent) = None;
        lock_unpoison(&RUNTIME.probe).reset();
        let actions = lock_unpoison(&RUNTIME.router).configure(false, Vec::new(), now_ms());
        execute_actions(actions);
        stop_platform_hook();
    }
}

/// Return the currently attached desktop `ControllerService` (if a console connection is live).
pub(crate) fn active_service() -> Option<Arc<ControllerService>> {
    lock_unpoison(&RUNTIME.service).clone()
}

/// Immediately release any active capture and uninstall background hooks (called on app exit).
pub fn shutdown() {
    lock_unpoison(&RUNTIME.probe).reset();
    let actions = lock_unpoison(&RUNTIME.router).configure(false, Vec::new(), now_ms());
    execute_actions(actions);
    stop_platform_hook();
}

/// Dispatch a real, bounded control-lane liveness probe so stalled/hung sessions release
/// instead of receiving synthetic `PeerAlive` heartbeats from `session_alive()`.
fn maybe_spawn_peer_probe(
    svc: Arc<ControllerService>,
    peer_id: String,
    sid: u32,
    now: u64,
    force: bool,
) {
    let Some(tx) = lock_unpoison(&RUNTIME.tx).clone() else {
        return;
    };
    let Some(gen_id) = lock_unpoison(&RUNTIME.probe).try_begin_probe(now, force) else {
        return;
    };
    tauri::async_runtime::spawn(async move {
        struct ProbeGuard {
            gen_id: u64,
            delivered: bool,
        }
        impl Drop for ProbeGuard {
            fn drop(&mut self) {
                if !self.delivered {
                    lock_unpoison(&RUNTIME.probe).on_probe_aborted(self.gen_id);
                }
            }
        }
        let mut guard = ProbeGuard {
            gen_id,
            delivered: false,
        };
        let res = svc.query_system_status(sid, PEER_PROBE_TIMEOUT).await;
        let (ok, locked_or_uac, session_ended) = match res {
            Ok(reply) => (true, reply.locked || reply.uac_prompt, false),
            Err(Problem::NoSession | Problem::SessionEnded) => (false, false, true),
            Err(_) => (false, false, false),
        };
        if tx
            .send(HookEvent::PeerProbeResult {
                gen_id,
                peer_id,
                sid,
                ok,
                locked_or_uac,
                session_ended,
            })
            .is_ok()
        {
            guard.delivered = true;
        }
    });
}

fn run_liveness_check(force_tick: bool) {
    if !is_remote_captured() {
        return;
    }
    let now = now_ms();
    if !force_tick && !lock_unpoison(&RUNTIME.probe).should_tick(now) {
        return;
    }
    let active_peer = match lock_unpoison(&RUNTIME.router).owner() {
        router::FlowOwner::Remote { peer_id, sid, .. } => Some((peer_id.clone(), *sid)),
        router::FlowOwner::Local => None,
    };
    let Some((peer_id, sid)) = active_peer else {
        return;
    };
    let svc = lock_unpoison(&RUNTIME.service).clone();
    let actions = match svc {
        Some(s) if s.session_alive(sid) => {
            maybe_spawn_peer_probe(s, peer_id, sid, now, false);
            lock_unpoison(&RUNTIME.router).handle(FlowInput::WatchdogTick, now)
        }
        Some(_) => lock_unpoison(&RUNTIME.router).handle(FlowInput::PeerLost { peer_id }, now),
        None => lock_unpoison(&RUNTIME.router).handle(FlowInput::WatchdogTick, now),
    };
    execute_actions(actions);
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
    if let Some(tx) = lock_unpoison(&RUNTIME.tx).clone() {
        return tx;
    }
    let (tx, rx) = mpsc::channel::<HookEvent>();
    *lock_unpoison(&RUNTIME.tx) = Some(tx.clone());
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
                                    lock_unpoison(&RUNTIME.router).set_local_displays(rects);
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
                                HookEvent::PeerProbeResult {
                                    gen_id,
                                    peer_id,
                                    sid,
                                    ok,
                                    locked_or_uac,
                                    session_ended,
                                } => {
                                    let Some(exceeded_failures) = lock_unpoison(&RUNTIME.probe)
                                        .on_probe_finished(gen_id, ok && !session_ended)
                                    else {
                                        continue;
                                    };
                                    let matches_active = matches!(
                                        lock_unpoison(&RUNTIME.router).owner(),
                                        router::FlowOwner::Remote {
                                            peer_id: active_id,
                                            sid: active_sid,
                                            ..
                                        } if *active_id == peer_id && *active_sid == sid
                                    );
                                    if !matches_active {
                                        continue;
                                    }
                                    if session_ended || (!ok && exceeded_failures) {
                                        FlowInput::PeerLost { peer_id }
                                    } else if locked_or_uac {
                                        FlowInput::PeerLockedOrUac { peer_id }
                                    } else if ok {
                                        FlowInput::PeerAlive { peer_id }
                                    } else {
                                        // Single transient timeout/error: retry immediately & tick watchdog.
                                        FlowInput::WatchdogTick
                                    }
                                }
                            };
                            let actions = lock_unpoison(&RUNTIME.router).handle(input, now_ms());
                            execute_actions(actions);
                            // Also check liveness during active 60–125Hz mouse/key input so
                            // continuous motion neither starves probes nor hides stalled peers.
                            run_liveness_check(false);
                        }
                        Err(mpsc::RecvTimeoutError::Timeout) => {
                            run_liveness_check(true);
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
    let status = lock_unpoison(&RUNTIME.router).snapshot();
    let payload = FlowUiEvent {
        status,
        clamshell_peer_id: clamshell.as_ref().map(|(id, _)| id.clone()),
        clamshell_label: clamshell.map(|(_, l)| l),
    };
    let _ = app.emit("flow-state", payload);
}

fn execute_actions(initial_actions: Vec<FlowAction>) {
    if initial_actions.is_empty() {
        return;
    }
    let mut queue: VecDeque<FlowAction> = initial_actions.into();
    let svc = lock_unpoison(&RUNTIME.service).clone();
    while let Some(action) = queue.pop_front() {
        match action {
            FlowAction::EnterRemote {
                peer_id,
                sid,
                label,
                ..
            } => {
                info!(%peer_id, sid, %label, "Flow 2.0 entered remote peer");
                lock_unpoison(&RUNTIME.probe).reset();
                engage_platform_capture();
                if let Some(svc) = &svc {
                    maybe_spawn_peer_probe(svc.clone(), peer_id, sid, now_ms(), true);
                }
                emit_ui_state(None);
            }
            FlowAction::ReturnLocal {
                return_x,
                return_y,
                reason,
            } => {
                info!(?reason, "Flow 2.0 returned to local host");
                lock_unpoison(&RUNTIME.probe).reset();
                release_platform_capture(Some((return_x, return_y)));
                emit_ui_state(None);
            }
            FlowAction::SendInput { sid, events } => {
                if let Some(svc) = &svc
                    && let Err(e) = svc.command(Command::Input { sid, events })
                {
                    debug!(sid, ?e, "Flow 2.0 send input failed; releasing capture");
                    let peer_id = match lock_unpoison(&RUNTIME.router).owner() {
                        router::FlowOwner::Remote {
                            peer_id,
                            sid: active_sid,
                            ..
                        } if *active_sid == sid => Some(peer_id.clone()),
                        _ => None,
                    };
                    if let Some(peer_id) = peer_id {
                        let release = lock_unpoison(&RUNTIME.router)
                            .handle(FlowInput::PeerLost { peer_id }, now_ms());
                        queue.extend(release);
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
                        let mut last = lock_unpoison(&RUNTIME.last_clip_sent);
                        let unchanged = last.as_ref().is_some_and(|(prev_sid, prev_text)| {
                            *prev_sid == sid && *prev_text == text
                        });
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
        let mut r = lock_unpoison(&RUNTIME.router);
        if !rects.is_empty() {
            r.set_local_displays(rects);
        }
        r.configure(enabled, neighbors, now_ms())
    };
    execute_actions(actions);
    let snap = lock_unpoison(&RUNTIME.router).snapshot();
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
    lock_unpoison(&RUNTIME.router).snapshot()
}

#[tauri::command]
pub fn flow_switch_peer(peer_id: Option<String>) -> FlowSnapshot {
    let rects = current_local_display_rects();
    let actions = {
        let mut r = lock_unpoison(&RUNTIME.router);
        if !rects.is_empty() {
            r.set_local_displays(rects);
        }
        r.handle(FlowInput::DirectSwitch { peer_id }, now_ms())
    };
    execute_actions(actions);
    lock_unpoison(&RUNTIME.router).snapshot()
}

#[tauri::command]
pub fn flow_peer_heartbeat(
    peer_id: String,
    online: bool,
    clamshell: bool,
    locked_or_uac: Option<bool>,
) -> FlowSnapshot {
    let actions = {
        let mut r = lock_unpoison(&RUNTIME.router);
        let mut out = r.update_peer_state(&peer_id, online, clamshell, now_ms());
        if locked_or_uac == Some(true) {
            out.extend(r.handle(FlowInput::PeerLockedOrUac { peer_id }, now_ms()));
        }
        out
    };
    execute_actions(actions);
    lock_unpoison(&RUNTIME.router).snapshot()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::flow::geometry::FlowEdge;

    fn mk_peer() -> FlowNeighbor {
        FlowNeighbor {
            peer_id: "win-right".into(),
            sid: 10,
            label: "Win".into(),
            edge: FlowEdge::Right,
            align: 0.5,
            span: 1.0,
            remote_w: 1920.0,
            remote_h: 1080.0,
            online: true,
            clamshell: false,
            swap_ctrl_cmd: true,
            invert_scroll: false,
        }
    }

    /// Reproduces the exact `#344` P0 scenario:
    /// 1) Continuous 120Hz MouseMove for 1500ms followed by a 200ms idle pause on a healthy peer
    ///    MUST stay Remote (probes are NOT starved by active input).
    /// 2) A single transient probe timeout followed by recovery MUST NOT eject the user.
    /// 3) A stalled/timed-out peer during continuous 120Hz MouseMove MUST release back to Local.
    #[test]
    fn active_120hz_motion_runs_probes_and_handles_transient_vs_stalled_peer() {
        let mut router = FlowRouter::new();
        router.set_local_displays(vec![FlowRect::new(0.0, 0.0, 2560.0, 1440.0)]);
        router.configure(true, vec![mk_peer()], 0);

        let mut sched = ProbeScheduler::default();
        let mut now_ms = 0u64;
        let _ = router.handle(
            FlowInput::DirectSwitch {
                peer_id: Some("win-right".into()),
            },
            now_ms,
        );
        assert!(router.is_remote_captured());

        // EnterRemote kicks probe #1 immediately.
        let mut active_gen = sched.try_begin_probe(now_ms, true).expect("initial probe");
        let mut probe_due_at_ms = Some(now_ms + 30);

        // 1) Continuous 120Hz motion (~8ms step) for 1500ms on a healthy peer (30ms RTT).
        for _ in 0..188 {
            now_ms += 8;
            let _ = router.handle(
                FlowInput::MouseMove {
                    cx: 1280.0,
                    cy: 720.0,
                    dx: 1.0,
                    dy: 0.0,
                },
                now_ms,
            );
            if probe_due_at_ms.is_some_and(|due| now_ms >= due) {
                probe_due_at_ms = None;
                assert_eq!(sched.on_probe_finished(active_gen, true), Some(false));
                let _ = router.handle(
                    FlowInput::PeerAlive {
                        peer_id: "win-right".into(),
                    },
                    now_ms,
                );
            }
            if sched.should_tick(now_ms) {
                if let Some(g) = sched.try_begin_probe(now_ms, false) {
                    active_gen = g;
                    probe_due_at_ms = Some(now_ms + 30);
                }
                let _ = router.handle(FlowInput::WatchdogTick, now_ms);
            }
            assert!(
                router.is_remote_captured(),
                "healthy peer ejected during active 120Hz motion at now_ms={now_ms}"
            );
        }

        // Idle pause for 200ms after 1500ms of continuous motion -> MUST remain Remote!
        now_ms += 200;
        let _ = router.handle(FlowInput::WatchdogTick, now_ms);
        assert!(
            router.is_remote_captured(),
            "healthy peer must survive 200ms idle pause after active 120Hz motion"
        );

        // 2) Single transient probe timeout (600ms) followed by healthy recovery -> MUST stay Remote!
        active_gen = sched.try_begin_probe(now_ms, true).expect("transient probe");
        now_ms += 600;
        assert_eq!(
            sched.on_probe_finished(active_gen, false),
            Some(false),
            "single transient probe timeout must allow immediate retry"
        );
        active_gen = sched
            .try_begin_probe(now_ms, false)
            .expect("retry must fire immediately");
        now_ms += 50;
        assert_eq!(sched.on_probe_finished(active_gen, true), Some(false));
        let _ = router.handle(
            FlowInput::PeerAlive {
                peer_id: "win-right".into(),
            },
            now_ms,
        );
        let _ = router.handle(FlowInput::WatchdogTick, now_ms);
        assert!(router.is_remote_captured());

        // Stale probe from a previous capture generation must be ignored completely.
        let old_gen = active_gen;
        sched.reset();
        let new_gen = sched.try_begin_probe(now_ms, true).expect("new gen probe");
        assert_ne!(old_gen, new_gen);
        assert_eq!(sched.on_probe_finished(old_gen, false), None);
        assert!(sched.in_flight);
        assert_eq!(sched.on_probe_finished(new_gen, true), Some(false));

        // 3) Stalled peer during continuous 120Hz motion (2 consecutive probe timeouts) -> MUST release!
        let mut released_on_stall = false;
        let mut active_probe: Option<(u64, u64)> = sched
            .try_begin_probe(now_ms, true)
            .map(|g| (g, now_ms + 600));
        for _ in 0..250 {
            now_ms += 8;
            let _ = router.handle(
                FlowInput::MouseMove {
                    cx: 1280.0,
                    cy: 720.0,
                    dx: 1.0,
                    dy: 0.0,
                },
                now_ms,
            );
            if active_probe.is_some_and(|(_, due)| now_ms >= due) {
                let (g, _) = active_probe.take().unwrap();
                if sched.on_probe_finished(g, false) == Some(true) {
                    let _ = router.handle(
                        FlowInput::PeerLost {
                            peer_id: "win-right".into(),
                        },
                        now_ms,
                    );
                    released_on_stall = !router.is_remote_captured();
                    break;
                }
            }
            if sched.should_tick(now_ms) {
                if let Some(g) = sched.try_begin_probe(now_ms, false) {
                    active_probe = Some((g, now_ms + 600));
                }
                let _ = router.handle(FlowInput::WatchdogTick, now_ms);
                if !router.is_remote_captured() {
                    released_on_stall = true;
                    break;
                }
            }
        }
        assert!(
            released_on_stall && !router.is_remote_captured(),
            "stalled peer must release back to Local during continuous 120Hz motion"
        );
    }
}
