//! 单窗口会话。与桌面会话共用编码、拥塞控制、输入队列与剪贴板（文字/图片/文件）同步，
//! 但没有显示器采集、系统混音或虚拟外设。换窗口、锁屏、断线都先撤掉旧的输入目标。

use std::net::IpAddr;
use std::collections::HashMap;
use std::sync::Arc;
#[cfg(target_os = "macos")]
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use airhand_link::controller::Clip;
use airhand_link::host::{Acks, Admitted, Flows, Platform, Request, Senders, Start};
use airhand_proto::session::{
    AppWindow, ApplicationState as State, HostHello, HostMsg, InputEvent, Notice, QualitySettings,
    stricter_short,
};
use anyhow::Result;
use tokio::time::{Interval, MissedTickBehavior};

use super::capture::{
    Source,
    window::{self, Target, Window},
};
use super::gate::DesktopGate;
use super::input::InjectorThread;
use super::pipeline::{self, Pipeline};
use super::{desktop, session};
use crate::clipboard::{self, ClipSync};

const PASTE_BARRIER_TIMEOUT: Duration = Duration::from_millis(250);
const PASTE_BARRIER_MAX_DEFERRED: usize = 64;

#[derive(Default)]
struct PasteBarrier {
    active: Option<(u64, tokio::time::Instant)>,
    deferred: std::collections::VecDeque<InputEvent>,
}

impl PasteBarrier {
    fn arm(&mut self, seq: u64, now: tokio::time::Instant) {
        self.active = Some((seq, now + PASTE_BARRIER_TIMEOUT));
    }

    fn deadline(&self) -> Option<tokio::time::Instant> {
        self.active.map(|(_, d)| d)
    }

    fn filter(&mut self, events: Vec<InputEvent>) -> Vec<InputEvent> {
        if self.active.is_none() {
            return events;
        }
        let mut immediate = Vec::with_capacity(events.len());
        for ev in events {
            if matches!(
                ev,
                InputEvent::Key { .. } | InputEvent::MouseButton { .. } | InputEvent::Text { .. }
            ) {
                self.deferred.push_back(ev);
                if self.deferred.len() > PASTE_BARRIER_MAX_DEFERRED {
                    immediate.extend(self.flush());
                }
            } else {
                immediate.push(ev);
            }
        }
        immediate
    }

    fn flush(&mut self) -> Vec<InputEvent> {
        self.active = None;
        self.deferred.drain(..).collect()
    }

    fn clear(&mut self) {
        self.active = None;
        self.deferred.clear();
    }
}

async fn wait_paste_barrier(deadline: Option<tokio::time::Instant>) {
    match deadline {
        Some(d) => tokio::time::sleep_until(d).await,
        None => std::future::pending().await,
    }
}

/// 重新激活目标窗口时的异步生效轮询上限（8 × 25ms = 200ms，首次命中 Active 立即返回）。
const ACTIVATE_SETTLE_POLLS: usize = 8;
const ACTIVATE_SETTLE_INTERVAL: Duration = Duration::from_millis(25);
/// 检查系统权限（macOS 屏幕录制 / 辅助功能）变化的间隔，与桌面会话保持一致。
const PERMISSION_CHECK: Duration = Duration::from_secs(2);

async fn wait_for_active(mut check: impl FnMut() -> State) -> State {
    let mut state = check();
    for _ in 0..ACTIVATE_SETTLE_POLLS {
        if !matches!(state, State::Inactive | State::Minimized) {
            break;
        }
        tokio::time::sleep(ACTIVATE_SETTLE_INTERVAL).await;
        state = check();
    }
    state
}

#[cfg(target_os = "macos")]
fn wait_for_active_blocking(
    mut check: impl FnMut() -> State,
    mut cancelled: impl FnMut() -> bool,
) -> Option<State> {
    if cancelled() {
        return None;
    }
    let mut state = check();
    for _ in 0..ACTIVATE_SETTLE_POLLS {
        if !matches!(state, State::Inactive | State::Minimized) {
            break;
        }
        if cancelled() {
            return None;
        }
        std::thread::sleep(ACTIVATE_SETTLE_INTERVAL);
        if cancelled() {
            return None;
        }
        state = check();
    }
    Some(state)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DisplayWakeDecision {
    /// 保持现有 `DisplayWakeGuard`（未变更）。
    KeepCurrent,
    /// 将守护设为 `with_display(false)`（仅防整机休眠，不点亮物理屏）。
    #[cfg_attr(not(target_os = "macos"), allow(dead_code))]
    KeepSystemOnly,
    /// 创建/升级为 `with_display(true)`（`acquire()`），并触发唤醒。
    AcquireAndWake,
    /// 已持有 `with_display(true)` 但物理屏仍处于休眠态，补发唤醒脉冲并等待点亮。
    PulseAndWait,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum WakeContext {
    /// 会话刚通过确认（`confirmed()`），尚未选择窗口。
    #[cfg_attr(not(target_os = "macos"), allow(dead_code))]
    Confirm { locked: bool },
    /// 锁屏路径检查（`list` / `QuerySystemStatus` / `Request::Input` 锁屏解锁前）。
    LockCheck {
        locked: bool,
        has_display_guard: bool,
        has_active_displays: bool,
    },
    /// 用户已解锁并选择了目标窗口（`select(id, dedicated)`）。
    #[cfg_attr(not(target_os = "macos"), allow(dead_code))]
    Select { dedicated: bool },
}

/// 决定单窗口会话在各生命周期节点的显示器防息屏/唤醒策略。
///
/// - 锁屏态必须持有显示器常亮断言并确保显示器点亮，否则 macOS `loginwindow`
///   在息屏态会静默丢弃 `CGEvent::post` 注入的解锁按键（影响一键与手动解锁）。
/// - 已解锁且未选择窗口或使用独立虚拟屏时保留 `with_display(false)`，不无故点亮物理屏。
fn decide_display_wake(ctx: WakeContext) -> DisplayWakeDecision {
    match ctx {
        WakeContext::Confirm { locked: true } => DisplayWakeDecision::AcquireAndWake,
        WakeContext::Confirm { locked: false } => DisplayWakeDecision::KeepSystemOnly,
        WakeContext::LockCheck { locked: false, .. } => DisplayWakeDecision::KeepCurrent,
        WakeContext::LockCheck {
            locked: true,
            has_display_guard: false,
            ..
        } => DisplayWakeDecision::AcquireAndWake,
        WakeContext::LockCheck {
            locked: true,
            has_display_guard: true,
            has_active_displays: false,
        } => DisplayWakeDecision::PulseAndWait,
        WakeContext::LockCheck {
            locked: true,
            has_display_guard: true,
            has_active_displays: true,
        } => DisplayWakeDecision::KeepCurrent,
        WakeContext::Select { dedicated: true } => DisplayWakeDecision::KeepSystemOnly,
        WakeContext::Select { dedicated: false } => DisplayWakeDecision::AcquireAndWake,
    }
}

/// 锁屏原位解锁期间仅放行键盘、文本与释放事件，拦截鼠标、滚轮、触控及桌面级控制事件。
fn filter_lock_screen_unlock_events(events: Vec<InputEvent>) -> Vec<InputEvent> {
    events
        .into_iter()
        .filter(|e| {
            matches!(
                e,
                InputEvent::Key { .. } | InputEvent::Text { .. } | InputEvent::ReleaseAll
            )
        })
        .collect()
}

/// 实时核验宿主机当前是否处于可输入密码的操作系统锁屏（Windows 上明确排除 UAC 提权确认框）。
#[cfg(windows)]
async fn is_unlockable_lock_screen() -> bool {
    if desktop::user_desktop() {
        return false;
    }
    tokio::task::spawn_blocking(|| {
        let st = super::automation::desktop_state::query(0, 0, u64::MAX);
        st.locked && !st.uac_prompt
    })
    .await
    .unwrap_or(false)
}

#[cfg(not(windows))]
async fn is_unlockable_lock_screen() -> bool {
    !desktop::user_desktop()
}

#[cfg(target_os = "macos")]
const MAX_CHILD_STREAMS: usize = (airhand_proto::MAX_STREAMS - 1) as usize;

/// Reconcile active child stream windows against front-to-back `adopted` children:
/// * Caps active child streams to `max_children` (`MAX_STREAMS - 1 = 3`), prioritizing the
///   frontmost `max_children` adopted windows when >3 `layer == 0` children are open;
/// * Preserves the existing relative slot order of surviving open child windows so clicking back
///   and forth between open child windows NEVER swaps their video stream indices!
#[cfg(any(target_os = "macos", test))]
fn reconcile_child_window_slots<W: Copy + PartialEq>(
    existing: &[W],
    adopted_front_to_back: &[W],
    max_children: usize,
) -> Vec<W> {
    if max_children == 0 || adopted_front_to_back.is_empty() {
        return Vec::new();
    }
    let admitted: Vec<W> = adopted_front_to_back
        .iter()
        .copied()
        .take(max_children)
        .collect();
    let mut next = Vec::with_capacity(admitted.len());
    for &w in existing {
        if admitted.contains(&w) && !next.contains(&w) {
            next.push(w);
        }
    }
    for w in admitted {
        if !next.contains(&w) {
            next.push(w);
        }
    }
    next
}

#[cfg(target_os = "macos")]
struct ChildStream {
    id: u32,
    window: Window,
    target: Arc<Target>,
    input: InjectorThread,
    pipeline: Option<Pipeline>,
    info: AppWindow,
    first_seq: u32,
    limit: u16,
    stream_slot: u8,
    started: Instant,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum InputRouteTarget {
    /// Route to root window (`stream 0`).
    Root,
    /// Route to child window at 0-based index `idx` (`stream idx + 1`).
    Child(usize),
    /// Broadcast `ReleaseAll` to root and every open child window.
    All,
    /// Safely drop stale pointer clicks/scrolls or orphaned input after a child window closes.
    Drop,
}

#[cfg_attr(not(any(target_os = "macos", test)), allow(dead_code))]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct ChildReconcileResult {
    /// Window ID of the previously active child window if it disappeared during refresh.
    active_child_closed: Option<u32>,
    /// True when the active child window survived but compacted into a different stream slot.
    slot_shifted: bool,
}

const LEGACY_QUARANTINE_SETTLE: Duration = Duration::from_millis(350);

/// Pure, platform-independent input target router keyed by stable session window ID so child
/// stream compaction (e.g. closing slot 1 shifting `[B, C]` from slots `2, 3` -> `1, 2`) never
/// drifts keyboard/text input onto a sibling window, drops stale pre-shift clicks, and still
/// routes held `MouseUp` and `KeyUp` releases to the window that received the press.
#[derive(Debug, Clone, PartialEq, Eq)]
struct InputRouter {
    root_window_id: u32,
    active_input_stream: u8,
    active_input_window_id: Option<u32>,
    pointer_stream_valid: bool,
    last_child_ids: Vec<u32>,
    /// Per-slot quarantine timestamps for 1-based child slots (`1..=7`) whose owning window ID
    /// changed on compaction; legacy `MouseMove { window_id: None }` targeting a quarantined slot
    /// is dropped until explicit `select(id)` clears that slot or `LEGACY_QUARANTINE_SETTLE`
    /// (350ms) elapses for that slot without later compactions resetting earlier timers.
    quarantined_legacy_at: [Option<Instant>; 8],
    /// Mouse buttons currently held down -> owning window ID so stationary `MouseUp` survives
    /// slot compaction without leaking or getting stuck (retained until `MouseUp` / `ReleaseAll`).
    held_buttons: HashMap<airhand_proto::session::MouseButton, u32>,
    /// Keyboard keys currently held down -> owning window ID so `KeyUp` and key repeats stay
    /// bound to the window that received `KeyDown` (retained after a child closes so OS key
    /// repeats safely `Drop` instead of leaking into a sibling window until `KeyUp` / `ReleaseAll`).
    held_keys: HashMap<String, u32>,
}

impl InputRouter {
    fn new(root_window_id: u32) -> Self {
        Self {
            root_window_id,
            active_input_stream: 0,
            active_input_window_id: Some(root_window_id),
            pointer_stream_valid: true,
            last_child_ids: Vec::new(),
            quarantined_legacy_at: [None; 8],
            held_buttons: HashMap::new(),
            held_keys: HashMap::new(),
        }
    }

    #[cfg_attr(not(any(target_os = "macos", test)), allow(dead_code))]
    fn clear_legacy_quarantine_slot(&mut self, slot: u8) {
        if slot > 0 && slot < 8 {
            self.quarantined_legacy_at[usize::from(slot)] = None;
        }
    }

    fn is_legacy_slot_quarantined(&mut self, slot: usize, now: Instant) -> bool {
        if slot == 0 || slot >= 8 {
            return false;
        }
        if let Some(at) = self.quarantined_legacy_at[slot] {
            if now.saturating_duration_since(at) < LEGACY_QUARANTINE_SETTLE {
                return true;
            }
            self.quarantined_legacy_at[slot] = None;
        }
        false
    }

    fn focus_root(&mut self) {
        self.active_input_stream = 0;
        self.active_input_window_id = Some(self.root_window_id);
        self.pointer_stream_valid = true;
    }

    #[cfg_attr(not(any(target_os = "macos", test)), allow(dead_code))]
    fn focus_child(&mut self, child_idx: usize, child_window_id: u32) {
        self.active_input_stream = (child_idx + 1) as u8;
        self.active_input_window_id = Some(child_window_id);
        self.pointer_stream_valid = true;
    }

    #[cfg_attr(not(any(target_os = "macos", test)), allow(dead_code))]
    fn reconcile_children(&mut self, surviving_child_ids: &[u32]) -> ChildReconcileResult {
        self.reconcile_children_at(surviving_child_ids, Instant::now())
    }

    #[cfg_attr(not(any(target_os = "macos", test)), allow(dead_code))]
    fn reconcile_children_at(
        &mut self,
        surviving_child_ids: &[u32],
        now: Instant,
    ) -> ChildReconcileResult {
        let max_slots = self.last_child_ids.len().max(surviving_child_ids.len());
        for idx in 0..max_slots {
            let prev = self.last_child_ids.get(idx).copied();
            let next = surviving_child_ids.get(idx).copied();
            if prev.is_some() && prev != next && idx + 1 < 8 {
                self.quarantined_legacy_at[idx + 1] = Some(now);
            }
        }
        self.last_child_ids = surviving_child_ids.to_vec();
        // Intentionally retain closed window IDs in `held_keys` and `held_buttons` until the
        // matching `Key { down: false }` / `MouseButton { down: false }` / `ReleaseAll` arrives
        // so auto-repeated `Key { down: true }` events safely `Drop` via `resolve_window_id`
        // rather than leaking as fresh presses into whatever sibling window gained focus.

        if self.active_input_stream == 0 {
            return ChildReconcileResult {
                active_child_closed: None,
                slot_shifted: false,
            };
        }
        let Some(active_wid) = self.active_input_window_id else {
            self.active_input_stream = 0;
            self.pointer_stream_valid = false;
            return ChildReconcileResult {
                active_child_closed: None,
                slot_shifted: false,
            };
        };
        if active_wid == self.root_window_id {
            self.active_input_stream = 0;
            return ChildReconcileResult {
                active_child_closed: None,
                slot_shifted: false,
            };
        }
        if let Some(new_idx) = surviving_child_ids.iter().position(|&id| id == active_wid) {
            let new_stream = (new_idx + 1) as u8;
            let shifted = self.active_input_stream != new_stream;
            self.active_input_stream = new_stream;
            if shifted {
                self.pointer_stream_valid = false;
            }
            ChildReconcileResult {
                active_child_closed: None,
                slot_shifted: shifted,
            }
        } else {
            self.active_input_window_id = None;
            self.active_input_stream = 0;
            self.pointer_stream_valid = false;
            ChildReconcileResult {
                active_child_closed: Some(active_wid),
                slot_shifted: false,
            }
        }
    }

    fn resolve_window_id(&self, wid: u32, child_ids: &[u32]) -> Option<InputRouteTarget> {
        if wid == self.root_window_id {
            return Some(InputRouteTarget::Root);
        }
        child_ids
            .iter()
            .position(|&id| id == wid)
            .map(InputRouteTarget::Child)
    }

    fn resolve_active_target(&self, child_ids: &[u32]) -> InputRouteTarget {
        let Some(active_wid) = self.active_input_window_id else {
            return InputRouteTarget::Drop;
        };
        if active_wid == self.root_window_id {
            return InputRouteTarget::Root;
        }
        let idx = usize::from(self.active_input_stream).checked_sub(1);
        if let Some(i) = idx
            && child_ids.get(i) == Some(&active_wid)
        {
            return InputRouteTarget::Child(i);
        }
        if let Some(i) = child_ids.iter().position(|&id| id == active_wid) {
            return InputRouteTarget::Child(i);
        }
        InputRouteTarget::Drop
    }

    fn route(&mut self, ev: &InputEvent, child_ids: &[u32]) -> InputRouteTarget {
        self.route_at(ev, child_ids, Instant::now())
    }

    fn route_at(&mut self, ev: &InputEvent, child_ids: &[u32], now: Instant) -> InputRouteTarget {
        match ev {
            InputEvent::ReleaseAll => {
                self.held_buttons.clear();
                self.held_keys.clear();
                InputRouteTarget::All
            }
            InputEvent::MouseMove {
                window_id: Some(wid),
                ..
            } => {
                if *wid == self.root_window_id {
                    self.focus_root();
                    InputRouteTarget::Root
                } else if let Some(i) = child_ids.iter().position(|&id| id == *wid) {
                    self.focus_child(i, *wid);
                    InputRouteTarget::Child(i)
                } else {
                    self.active_input_window_id = None;
                    self.active_input_stream = 0;
                    self.pointer_stream_valid = false;
                    InputRouteTarget::Drop
                }
            }
            InputEvent::MouseMove {
                stream,
                window_id: None,
                ..
            } => {
                let idx = usize::from(*stream);
                if idx == 0 {
                    self.focus_root();
                    InputRouteTarget::Root
                } else if self.is_legacy_slot_quarantined(idx, now) {
                    self.active_input_window_id = None;
                    self.active_input_stream = 0;
                    self.pointer_stream_valid = false;
                    InputRouteTarget::Drop
                } else if let Some(&wid) = child_ids.get(idx - 1) {
                    self.focus_child(idx - 1, wid);
                    InputRouteTarget::Child(idx - 1)
                } else {
                    self.active_input_window_id = None;
                    self.active_input_stream = 0;
                    self.pointer_stream_valid = false;
                    InputRouteTarget::Drop
                }
            }
            InputEvent::MouseButton {
                button,
                down: false,
            } => {
                if let Some(holder_wid) = self.held_buttons.remove(button) {
                    return self
                        .resolve_window_id(holder_wid, child_ids)
                        .unwrap_or(InputRouteTarget::Drop);
                }
                if !self.pointer_stream_valid {
                    return InputRouteTarget::Drop;
                }
                self.resolve_active_target(child_ids)
            }
            InputEvent::MouseButton { button, down: true } => {
                if !self.pointer_stream_valid {
                    return InputRouteTarget::Drop;
                }
                let target = self.resolve_active_target(child_ids);
                match target {
                    InputRouteTarget::Root => {
                        self.held_buttons.insert(*button, self.root_window_id);
                    }
                    InputRouteTarget::Child(i) => {
                        if let Some(&wid) = child_ids.get(i) {
                            self.held_buttons.insert(*button, wid);
                        }
                    }
                    InputRouteTarget::All | InputRouteTarget::Drop => {}
                }
                target
            }
            InputEvent::Key { code, down: true } => {
                if let Some(&holder_wid) = self.held_keys.get(code) {
                    return self
                        .resolve_window_id(holder_wid, child_ids)
                        .unwrap_or(InputRouteTarget::Drop);
                }
                let target = self.resolve_active_target(child_ids);
                match target {
                    InputRouteTarget::Root => {
                        self.held_keys.insert(code.clone(), self.root_window_id);
                    }
                    InputRouteTarget::Child(i) => {
                        if let Some(&wid) = child_ids.get(i) {
                            self.held_keys.insert(code.clone(), wid);
                        }
                    }
                    InputRouteTarget::All | InputRouteTarget::Drop => {}
                }
                target
            }
            InputEvent::Key { code, down: false } => {
                if let Some(holder_wid) = self.held_keys.remove(code) {
                    return self
                        .resolve_window_id(holder_wid, child_ids)
                        .unwrap_or(InputRouteTarget::Drop);
                }
                self.resolve_active_target(child_ids)
            }
            InputEvent::Wheel { .. } => {
                if !self.pointer_stream_valid {
                    return InputRouteTarget::Drop;
                }
                self.resolve_active_target(child_ids)
            }
            _ => self.resolve_active_target(child_ids),
        }
    }
}

struct Selected {
    target: Arc<Target>,
    input: InjectorThread,
    pipeline: Option<Pipeline>,
    cursor: Arc<std::sync::Mutex<super::cursor::SharedCursor>>,
    info: AppWindow,
    state: State,
    first_seq: u32,
    limit: u16,
    input_router: InputRouter,
    started: Instant,
    #[cfg(target_os = "macos")]
    children: Vec<ChildStream>,
    #[cfg(target_os = "macos")]
    display: Option<window::AppDisplay>,
}

#[cfg(target_os = "macos")]
pub(super) enum MountOutcome {
    Mounted {
        display: window::AppDisplay,
        state: State,
    },
    List(State),
    Failed,
    Cancelled,
}

#[cfg(target_os = "macos")]
struct PendingMount {
    target: Arc<Target>,
    info: AppWindow,
    cancel: Arc<AtomicBool>,
    task: tokio::task::JoinHandle<MountOutcome>,
}

pub(super) enum AppEvent {
    Tick,
    Clipboard,
    PasteBarrierTimeout,
    #[cfg(target_os = "macos")]
    MountFinished(MountOutcome),
}

pub(super) struct Application {
    session_id: u64,
    #[cfg(target_os = "macos")]
    lifetime: airhand_link::host::session::SessionLifetime,
    gate: Arc<DesktopGate>,
    senders: Senders,
    clip: ClipSync,
    clip_tick: Interval,
    files: Option<airhand_link::files::Files>,
    paste_barrier: PasteBarrier,
    identity: Option<(IpAddr, Admitted)>,
    flows: Arc<Flows>,
    settings: QualitySettings,
    limit: u16,
    tick: Interval,
    _awake: Option<desktop::DisplayWakeGuard>,
    next_id: u32,
    choices: Vec<(Window, AppWindow)>,
    selected: Option<Selected>,
    #[cfg(target_os = "macos")]
    pending_mount: Option<PendingMount>,
    /// 锁屏态原位解锁专用的临时键盘注入线程；桌面一旦解锁或会话结束立即取消并释放全部按键。
    lock_input: Option<InjectorThread>,
    initial_list: bool,
    locked: bool,
    /// 缺少的系统权限（macOS：屏幕录制、辅助功能），见 [`super::missing_permissions`]
    missing: (bool, bool),
    permission_checked: Option<Instant>,
}

impl Application {
    pub(super) fn new(
        session_id: u64,
        #[cfg(target_os = "macos")] lifetime: airhand_link::host::session::SessionLifetime,
        gate: Arc<DesktopGate>,
        ip: IpAddr,
        admitted: Admitted,
        mut senders: Senders,
    ) -> Self {
        let mut tick = tokio::time::interval(Duration::from_millis(300));
        tick.set_missed_tick_behavior(MissedTickBehavior::Skip);
        let mut clip_tick = tokio::time::interval(clipboard::POLL);
        clip_tick.set_missed_tick_behavior(MissedTickBehavior::Skip);
        let files = senders.files.take();
        Self {
            session_id,
            #[cfg(target_os = "macos")]
            lifetime,
            gate,
            senders,
            clip: ClipSync::new(),
            clip_tick,
            files,
            paste_barrier: PasteBarrier::default(),
            identity: Some((ip, admitted)),
            flows: Arc::default(),
            settings: QualitySettings::default(),
            limit: 0,
            tick,
            _awake: None,
            next_id: 0,
            choices: Vec::new(),
            selected: None,
            #[cfg(target_os = "macos")]
            pending_mount: None,
            lock_input: None,
            initial_list: true,
            locked: false,
            missing: (false, false),
            permission_checked: None,
        }
    }

    fn alloc_id(&mut self) -> Result<u32> {
        self.next_id = self
            .next_id
            .checked_add(1)
            .ok_or_else(|| anyhow::anyhow!("window id space exhausted"))?;
        Ok(self.next_id)
    }

    fn dispatch_selected_input(&mut self, events: Vec<InputEvent>) {
        let Some(s) = &mut self.selected else { return };
        if events.iter().any(|e| {
            !matches!(
                e,
                InputEvent::ReleaseAll | InputEvent::GamepadRemoved { .. }
            )
        }) {
            self.gate.record_remote_input(self.session_id);
        }
        let fallback = [session::fallback_display()];
        #[cfg(target_os = "macos")]
        let child_ids: Vec<u32> = s.children.iter().map(|c| c.id).collect();
        #[cfg(not(target_os = "macos"))]
        let child_ids: [u32; 0] = [];

        for ev in events {
            match s.input_router.route(&ev, &child_ids) {
                InputRouteTarget::All => {
                    s.input.handle(vec![InputEvent::ReleaseAll], &fallback);
                    #[cfg(target_os = "macos")]
                    for child in &mut s.children {
                        child.input.handle(vec![InputEvent::ReleaseAll], &fallback);
                    }
                }
                InputRouteTarget::Root => {
                    let normalized = match ev {
                        InputEvent::MouseMove { x, y, .. } => InputEvent::MouseMove {
                            stream: 0,
                            x,
                            y,
                            window_id: None,
                        },
                        other => other,
                    };
                    s.input.handle(vec![normalized], &fallback);
                }
                InputRouteTarget::Child(idx) => {
                    #[cfg(target_os = "macos")]
                    {
                        let normalized = match ev {
                            InputEvent::MouseMove { x, y, .. } => InputEvent::MouseMove {
                                stream: 0,
                                x,
                                y,
                                window_id: None,
                            },
                            other => other,
                        };
                        s.children[idx].input.handle(vec![normalized], &fallback);
                    }
                    #[cfg(not(target_os = "macos"))]
                    let _ = idx;
                }
                InputRouteTarget::Drop => {}
            }
        }
    }

    fn flush_paste_barrier(&mut self) {
        let pending = self.paste_barrier.flush();
        if !pending.is_empty() {
            self.dispatch_selected_input(pending);
        }
    }

    fn sync_permissions(&mut self, force: bool) -> Result<()> {
        if !force
            && self
                .permission_checked
                .is_some_and(|t| t.elapsed() < PERMISSION_CHECK)
        {
            return Ok(());
        }
        self.permission_checked = Some(Instant::now());
        let now = super::missing_permissions();
        if force {
            self.missing = now;
            if now != (false, false) {
                self.senders
                    .out
                    .send(&HostMsg::Notice(Some(Notice::MissingPermissions {
                        screen: now.0,
                        input: now.1,
                    })))?;
            }
        } else if now != self.missing {
            tracing::info!(
                session_id = self.session_id,
                screen = !now.0,
                input = !now.1,
                "application session permissions changed"
            );
            self.missing = now;
            self.senders
                .out
                .send(&HostMsg::Notice(Some(Notice::MissingPermissions {
                    screen: now.0,
                    input: now.1,
                })))?;
        }
        Ok(())
    }

    /// 在锁屏状态下立即发起非阻塞的显示器防息屏断言升级与唤醒脉冲（不等待点亮），
    /// 避免拖慢 `QuerySystemStatus`（部分探测调用方超时仅 600ms）。
    fn request_lock_screen_display_wake(&mut self) {
        #[cfg(target_os = "macos")]
        {
            let has_display_guard = self
                ._awake
                .as_ref()
                .is_some_and(desktop::DisplayWakeGuard::has_display);
            let has_active_displays = if has_display_guard {
                super::macos::has_active_displays()
            } else {
                false
            };
            match decide_display_wake(WakeContext::LockCheck {
                locked: true,
                has_display_guard,
                has_active_displays,
            }) {
                DisplayWakeDecision::AcquireAndWake => {
                    self._awake = Some(desktop::DisplayWakeGuard::acquire());
                }
                DisplayWakeDecision::PulseAndWait => {
                    if let Some(guard) = self._awake.as_mut() {
                        guard.pulse();
                    }
                }
                DisplayWakeDecision::KeepCurrent | DisplayWakeDecision::KeepSystemOnly => {}
            }
        }
        #[cfg(windows)]
        {
            // Windows 上 `DisplayWakeGuard::acquire()` 会同步等待唤醒线程确认（最长 2s），
            // 不能在 `QuerySystemStatus` 热路径同步调用，以免超过 `PEER_PROBE_TIMEOUT`（600ms）：
            // 已有守护时直接非阻塞发送 `pulse()`；缺失守护时留待 `list()` / `Request::Input`
            // 里的 `ensure_lock_screen_display_awake()` 经 `spawn_blocking` 恢复。
            if let Some(guard) = self._awake.as_ref() {
                guard.pulse();
            }
        }
    }

    /// 确保锁屏状态下宿主显示器已持有常亮断言并完成唤醒等待（置于 `spawn_blocking` 中），
    /// 消除息屏状态下向 `loginwindow` 注入解锁按键被静默丢弃的竞态。
    async fn ensure_lock_screen_display_awake(&mut self) {
        #[cfg(target_os = "macos")]
        {
            let has_display_guard = self
                ._awake
                .as_ref()
                .is_some_and(desktop::DisplayWakeGuard::has_display);
            let has_active_displays = if has_display_guard {
                super::macos::has_active_displays()
            } else {
                false
            };
            let decision = decide_display_wake(WakeContext::LockCheck {
                locked: true,
                has_display_guard,
                has_active_displays,
            });
            if decision == DisplayWakeDecision::KeepCurrent {
                return;
            }
            // 已经在接收锁屏解锁按键流（`lock_input.is_some()`）时不再同步等待点亮，仅非阻塞补发唤醒脉冲，
            // 避免热插拔短暂息屏卡住会话请求循环并触发 InputClock 过时丢键。
            if decision == DisplayWakeDecision::PulseAndWait && self.lock_input.is_some() {
                if let Some(guard) = self._awake.as_mut() {
                    guard.pulse();
                }
                return;
            }
            let existing = if decision == DisplayWakeDecision::PulseAndWait {
                self._awake.take()
            } else {
                None
            };
            let session_id = self.session_id;
            match tokio::task::spawn_blocking(move || {
                let mut guard = existing.unwrap_or_else(desktop::DisplayWakeGuard::acquire);
                if decision == DisplayWakeDecision::PulseAndWait {
                    guard.pulse();
                }
                let awake = super::macos::wait_for_awake_displays(&mut guard);
                (guard, awake)
            })
            .await
            {
                Ok((guard, awake)) => {
                    if !awake {
                        tracing::warn!(
                            session_id,
                            "lock screen display remained asleep after wake attempt"
                        );
                    }
                    self._awake = Some(guard);
                }
                Err(error) => {
                    tracing::warn!(session_id, %error, "lock screen display wake task failed");
                }
            }
        }
        #[cfg(windows)]
        {
            let has_display_guard = self._awake.is_some();
            if decide_display_wake(WakeContext::LockCheck {
                locked: true,
                has_display_guard,
                has_active_displays: has_display_guard,
            }) == DisplayWakeDecision::KeepCurrent
            {
                return;
            }
            let session_id = self.session_id;
            match tokio::task::spawn_blocking(|| {
                let guard = desktop::DisplayWakeGuard::acquire();
                let _ = desktop::wait_for_displays(&guard);
                guard
            })
            .await
            {
                Ok(guard) => {
                    self._awake = Some(guard);
                }
                Err(error) => {
                    tracing::warn!(session_id, %error, "lock screen display wake task failed");
                }
            }
        }
    }

    fn clear_lock_input(&mut self) {
        if let Some(mut inp) = self.lock_input.take() {
            inp.abort_and_release_all();
            inp.cancel();
        }
    }

    fn quality_for(&self, limit: u16) -> QualitySettings {
        QualitySettings {
            draw_cursor: false,
            max_short: stricter_short(self.settings.max_short, limit),
            ..self.settings
        }
    }

    #[cfg(target_os = "macos")]
    async fn drop_display_blocking(display: window::AppDisplay) {
        if let Err(error) = tokio::task::spawn_blocking(move || drop(display)).await {
            tracing::warn!(%error, "application display cleanup failed");
        }
    }

    #[cfg(target_os = "macos")]
    async fn cancel_pending_mount(&mut self) {
        if let Some(pending) = self.pending_mount.take() {
            pending.cancel.store(true, Ordering::Release);
            match pending.task.await {
                Ok(MountOutcome::Mounted { display, .. }) => {
                    Self::drop_display_blocking(display).await;
                }
                Ok(_) => {}
                Err(error) => {
                    tracing::warn!(%error, "pending dedicated display mount task failed during cancel");
                }
            }
        }
    }

    async fn clear(&mut self) {
        self.clear_lock_input();
        self.paste_barrier.clear();
        #[cfg(target_os = "macos")]
        self.cancel_pending_mount().await;
        if let Some(mut s) = self.selected.take() {
            s.input.cancel();
            Pipeline::suspend(&mut s.pipeline).await;
            #[cfg(target_os = "macos")]
            for mut child in s.children.drain(..) {
                child.input.cancel();
                Pipeline::suspend(&mut child.pipeline).await;
            }
            #[cfg(target_os = "macos")]
            if let Some(display) = s.display.take() {
                Self::drop_display_blocking(display).await;
            }
        }
        self.limit = 0;
        self.choices.clear();
    }

    async fn list(&mut self, mut state: State) -> Result<()> {
        self.clear().await;
        self.initial_list = false;
        self.locked = !desktop::user_desktop();
        if self.locked {
            state = State::Locked;
            self.ensure_lock_screen_display_awake().await;
        } else {
            let mut choices = tokio::task::spawn_blocking(window::list).await?;
            for (_, item) in &mut choices {
                item.id = self.alloc_id()?;
                item.first_seq = None;
            }
            self.choices = choices;
        }
        self.senders.out.send(&HostMsg::Applications {
            supports_dedicated: Some(dedicated_supported()),
            state,
            windows: self.choices.iter().map(|(_, info)| info.clone()).collect(),
            first_seq: 0,
        })?;
        Ok(())
    }

    fn report(&self) -> Result<()> {
        if let Some(s) = &self.selected {
            let mut root_info = s.info.clone();
            root_info.first_seq = Some(s.first_seq);
            #[cfg(target_os = "macos")]
            let mut windows = Vec::with_capacity(1 + s.children.len());
            #[cfg(not(target_os = "macos"))]
            let mut windows = Vec::with_capacity(1);
            windows.push(root_info);
            #[cfg(target_os = "macos")]
            for child in &s.children {
                let mut ci = child.info.clone();
                ci.first_seq = Some(child.first_seq);
                windows.push(ci);
            }
            self.senders.out.send(&HostMsg::Applications {
                supports_dedicated: Some(dedicated_supported()),
                state: s.state,
                windows,
                first_seq: s.first_seq,
            })?;
        }
        Ok(())
    }

    async fn select(&mut self, id: u32, dedicated: bool) -> Result<()> {
        if let Some(s) = &mut self.selected {
            if s.target.id == id {
                s.input_router.focus_root();
                let target = s.target.clone();
                let activate_target = target.clone();
                tokio::task::spawn_blocking(move || activate_target.activate()).await?;
                let _ = wait_for_active(|| target.state()).await;
                return self.refresh().await;
            }
            #[cfg(target_os = "macos")]
            if let Some((idx, child)) = s.children.iter().enumerate().find(|(_, c)| c.id == id) {
                s.input_router.clear_legacy_quarantine_slot((idx + 1) as u8);
                s.input_router.focus_child(idx, child.id);
                let target = child.target.clone();
                let root_target = s.target.clone();
                let activate_target = target.clone();
                tokio::task::spawn_blocking(move || activate_target.activate()).await?;
                let _ = wait_for_active(|| target.state()).await;
                root_target.invalidate_cache();
                return self.refresh().await;
            }
        }
        #[cfg(target_os = "macos")]
        if dedicated
            && self
                .pending_mount
                .as_ref()
                .is_some_and(|p| p.target.id == id)
        {
            return Ok(());
        }
        let Some((window, info)) = self.choices.iter().find(|(_, info)| info.id == id).cloned()
        else {
            return self.list(State::Closed).await;
        };
        self.clear().await;
        if dedicated && !dedicated_supported() {
            return self.list(State::Failed).await;
        }
        #[cfg(target_os = "macos")]
        {
            if self.lifetime.ended() {
                return Ok(());
            }
            let keep_display = matches!(
                decide_display_wake(WakeContext::Select { dedicated }),
                DisplayWakeDecision::AcquireAndWake
            );
            self._awake = Some(desktop::DisplayWakeGuard::with_display(keep_display));
        }
        let target = Target::new(window, id);
        #[cfg(target_os = "macos")]
        if dedicated {
            let Some(reservation) = window::AppDisplay::reserve() else {
                return self.list(State::Failed).await;
            };
            let session = self.session_id;
            let lifetime = self.lifetime.clone();
            let cancel = Arc::new(AtomicBool::new(false));
            let task_cancel = cancel.clone();
            let task_target = target.clone();
            // Run activation, settle polling, virtual display bring-up, and window placement off
            // the session request path so EOF/kick/stop and newer requests stay immediately responsive.
            let task = tokio::task::spawn_blocking(move || {
                let is_cancelled = || task_cancel.load(Ordering::Acquire) || lifetime.ended();
                if is_cancelled() {
                    return MountOutcome::Cancelled;
                }
                task_target.activate();
                let Some(state) = wait_for_active_blocking(|| task_target.state(), is_cancelled)
                else {
                    return MountOutcome::Cancelled;
                };
                if !matches!(state, State::Active | State::Inactive | State::Minimized) {
                    return MountOutcome::List(state);
                }
                match window::AppDisplay::mount(
                    reservation,
                    session,
                    window,
                    &lifetime,
                    &task_cancel,
                ) {
                    Ok(display) => {
                        if is_cancelled() {
                            drop(display);
                            MountOutcome::Cancelled
                        } else {
                            MountOutcome::Mounted { display, state }
                        }
                    }
                    Err(error) => {
                        if is_cancelled() {
                            MountOutcome::Cancelled
                        } else {
                            tracing::warn!(%error, "dedicated application display unavailable");
                            MountOutcome::Failed
                        }
                    }
                }
            });
            self.pending_mount = Some(PendingMount {
                target,
                info,
                cancel,
                task,
            });
            return Ok(());
        }
        let activate_target = target.clone();
        tokio::task::spawn_blocking(move || activate_target.activate()).await?;
        let state = wait_for_active(|| target.state()).await;
        if !matches!(state, State::Active | State::Inactive | State::Minimized) {
            return self.list(state).await;
        }
        #[cfg(target_os = "macos")]
        if self.lifetime.ended() {
            return Ok(());
        }
        let first_seq = self.flows.get(0).unwrap().next_seq();
        let mut root_info = info;
        root_info.first_seq = Some(first_seq);
        let root_id = target.id;
        self.selected = Some(Selected {
            #[cfg(target_os = "macos")]
            display: None,
            #[cfg(target_os = "macos")]
            children: Vec::new(),
            input: InjectorThread::window(target.clone()),
            target,
            pipeline: None,
            cursor: Arc::default(),
            info: root_info,
            state,
            first_seq,
            limit: self.limit,
            input_router: InputRouter::new(root_id),
            started: Instant::now(),
        });
        self.sync_video().await;
        self.report()
    }

    #[cfg(target_os = "macos")]
    async fn finish_mount(&mut self, outcome: MountOutcome) -> Result<()> {
        let Some(pending) = self.pending_mount.take() else {
            if let MountOutcome::Mounted { display, .. } = outcome {
                Self::drop_display_blocking(display).await;
            }
            return Ok(());
        };
        if self.lifetime.ended() || pending.cancel.load(Ordering::Acquire) {
            if let MountOutcome::Mounted { display, .. } = outcome {
                Self::drop_display_blocking(display).await;
            }
            return Ok(());
        }
        match outcome {
            MountOutcome::Cancelled => Ok(()),
            MountOutcome::Failed => self.list(State::Failed).await,
            MountOutcome::List(state) => self.list(state).await,
            MountOutcome::Mounted { display, state } => {
                pending
                    .target
                    .set_dedicated_display(Some(display.display_id()));
                let first_seq = self.flows.get(0).unwrap().next_seq();
                let mut root_info = pending.info;
                root_info.first_seq = Some(first_seq);
                let root_id = pending.target.id;
                self.selected = Some(Selected {
                    display: Some(display),
                    children: Vec::new(),
                    input: InjectorThread::window(pending.target.clone()),
                    target: pending.target,
                    pipeline: None,
                    cursor: Arc::default(),
                    info: root_info,
                    state,
                    first_seq,
                    limit: self.limit,
                    input_router: InputRouter::new(root_id),
                    started: Instant::now(),
                });
                self.sync_video().await;
                self.report()
            }
        }
    }

    /// 暂停不取消选定的窗口；锁屏、目标关闭等仍由 refresh 处理。
    async fn sync_video(&mut self) {
        let base_paused = self.settings.video_paused;
        let root_limit = self.selected.as_ref().map_or(self.limit, |s| s.limit);
        let root_settings = self.quality_for(root_limit);
        #[cfg(target_os = "macos")]
        let child_settings: Vec<QualitySettings> = self
            .selected
            .as_ref()
            .map(|s| s.children.iter().map(|c| self.quality_for(c.limit)).collect())
            .unwrap_or_default();
        let Some(s) = &mut self.selected else { return };
        #[cfg(target_os = "macos")]
        let active_streams = if base_paused { 0 } else { 1 + s.children.len() };
        #[cfg(not(target_os = "macos"))]
        let active_streams = if base_paused { 0 } else { 1 };
        s.cursor.lock().unwrap().set_streams(active_streams);

        if base_paused {
            Pipeline::suspend(&mut s.pipeline).await;
            #[cfg(target_os = "macos")]
            for child in &mut s.children {
                Pipeline::suspend(&mut child.pipeline).await;
            }
            return;
        }

        if let Some(p) = &s.pipeline {
            p.update_settings(root_settings);
        } else {
            s.started = Instant::now();
            s.pipeline = Some(Pipeline::start(pipeline::Config {
                stream: 0,
                display: Source::Window(s.target.clone()),
                settings: root_settings,
                video: self.senders.video[0].clone(),
                out: self.senders.out.clone(),
                flow: self.flows.get(0).unwrap().clone(),
                cursor: s.cursor.clone(),
            }));
        }

        #[cfg(target_os = "macos")]
        for (idx, (child, c_settings)) in s.children.iter_mut().zip(child_settings).enumerate() {
            let slot = (idx + 1) as u8;
            if child.stream_slot != slot {
                Pipeline::suspend(&mut child.pipeline).await;
                child.stream_slot = slot;
                child.first_seq = self.flows.get(slot).unwrap().next_seq();
                child.info.first_seq = Some(child.first_seq);
            }
            if let Some(p) = &child.pipeline {
                p.update_settings(c_settings);
            } else if let (Some(video), Some(flow)) =
                (self.senders.video.get(slot as usize), self.flows.get(slot))
            {
                child.started = Instant::now();
                child.pipeline = Some(Pipeline::start(pipeline::Config {
                    stream: slot,
                    display: Source::Window(child.target.clone()),
                    settings: c_settings,
                    video: video.clone(),
                    out: self.senders.out.clone(),
                    flow: flow.clone(),
                    cursor: s.cursor.clone(),
                }));
            }
        }
    }

    async fn refresh(&mut self) -> Result<()> {
        self.sync_permissions(false)?;
        #[cfg(target_os = "macos")]
        if self.pending_mount.is_some() {
            if !desktop::user_desktop() {
                return self.list(State::Locked).await;
            }
            return Ok(());
        }
        let Some(s) = &mut self.selected else {
            let locked = !desktop::user_desktop();
            if !locked {
                self.clear_lock_input();
            }
            if self.initial_list || self.locked != locked {
                self.list(State::Choose).await?;
            }
            return Ok(());
        };
        #[cfg(target_os = "macos")]
        let state = s.target.state_cached();
        #[cfg(not(target_os = "macos"))]
        let state = s.target.state();
        #[cfg(target_os = "macos")]
        if matches!(state, State::Active | State::Inactive)
            && let Some(display) = s.display.as_mut()
        {
            display.sync_group_windows(&s.target);
            if !display.contains_window() {
                return self.list(State::Failed).await;
            }
        }
        if !matches!(state, State::Active | State::Inactive | State::Minimized) {
            return self.list(state).await;
        }
        if state == State::Minimized || s.pipeline.is_none() {
            s.started = Instant::now();
        } else if !s.target.ready() && s.started.elapsed() > Duration::from_secs(8) {
            return self.list(State::Failed).await;
        }
        #[cfg(target_os = "macos")]
        let Some(mut info) = super::dpi_aware(|| s.target.describe_cached()) else {
            return self.list(State::Closed).await;
        };
        #[cfg(not(target_os = "macos"))]
        let Some(mut info) = super::dpi_aware(|| s.target.window.describe(s.target.id)) else {
            return self.list(State::Closed).await;
        };
        if state == State::Minimized {
            // 最小化期间保留上次正常宽高与缩放比例，避免控制端独立窗口记录被异常尺寸覆盖。
            info.width = s.info.width;
            info.height = s.info.height;
            info.scale_percent = s.info.scale_percent;
        }
        info.first_seq = Some(s.first_seq);

        #[cfg_attr(not(target_os = "macos"), allow(unused_mut))]
        let mut children_changed = false;
        #[cfg_attr(not(target_os = "macos"), allow(unused_mut))]
        let mut need_sync_video = false;

        #[cfg(target_os = "macos")]
        {
            let adopted = s.target.adopted_children();
            let existing_wins: Vec<Window> = s.children.iter().map(|c| c.window).collect();
            let desired_wins =
                reconcile_child_window_slots(&existing_wins, &adopted, MAX_CHILD_STREAMS);
            let mut next_children: Vec<ChildStream> = Vec::with_capacity(desired_wins.len());
            let mut removed: Vec<ChildStream> = Vec::new();
            for child in s.children.drain(..) {
                if desired_wins.contains(&child.window) {
                    next_children.push(child);
                } else {
                    removed.push(child);
                }
            }
            if !removed.is_empty() {
                children_changed = true;
                need_sync_video = true;
                for mut child in removed {
                    child.input.abort_and_release_all();
                    child.input.cancel();
                    Pipeline::suspend(&mut child.pipeline).await;
                }
            }

            let root_target = s.target.clone();
            let mut new_to_add: Vec<(Window, u8)> = Vec::new();
            for (idx, &win) in desired_wins.iter().enumerate() {
                let slot = (idx + 1) as u8;
                if let Some(existing) = next_children.iter_mut().find(|c| c.window == win) {
                    if existing.stream_slot != slot {
                        children_changed = true;
                        need_sync_video = true;
                    }
                } else {
                    new_to_add.push((win, slot));
                }
            }

            let mut created_children: Vec<ChildStream> = Vec::new();
            for (win, slot) in new_to_add {
                let id = self.alloc_id()?;
                let child_target = Target::new_child(win, id, &root_target);
                if let Some(mut c_info) = super::dpi_aware(|| child_target.describe_cached()) {
                    let first_seq = self.flows.get(slot).map_or(0, |f| f.next_seq());
                    c_info.first_seq = Some(first_seq);
                    created_children.push(ChildStream {
                        id,
                        window: win,
                        input: InjectorThread::window(child_target.clone()),
                        target: child_target,
                        pipeline: None,
                        info: c_info,
                        first_seq,
                        limit: 0,
                        stream_slot: slot,
                        started: Instant::now(),
                    });
                }
            }
            if !created_children.is_empty() {
                children_changed = true;
                need_sync_video = true;
            }

            let s = self.selected.as_mut().expect("selected verified above");
            let mut ordered: Vec<ChildStream> = Vec::with_capacity(desired_wins.len());
            for &win in &desired_wins {
                if let Some(pos) = next_children.iter().position(|c| c.window == win) {
                    ordered.push(next_children.swap_remove(pos));
                } else if let Some(pos) = created_children.iter().position(|c| c.window == win) {
                    ordered.push(created_children.swap_remove(pos));
                }
            }

            // Refresh metadata & liveness for each active child window.
            let mut surviving = Vec::with_capacity(ordered.len());
            for mut child in ordered {
                let c_state = child.target.state_cached();
                let desc = super::dpi_aware(|| child.target.describe_cached());
                if !matches!(c_state, State::Active | State::Inactive) || desc.is_none() {
                    children_changed = true;
                    need_sync_video = true;
                    child.input.abort_and_release_all();
                    child.input.cancel();
                    Pipeline::suspend(&mut child.pipeline).await;
                    continue;
                }
                let mut c_info = desc.unwrap();
                c_info.first_seq = Some(child.first_seq);
                if child.info != c_info {
                    child.info = c_info;
                    children_changed = true;
                }
                surviving.push(child);
            }
            for (idx, child) in surviving.iter().enumerate() {
                if child.stream_slot != (idx + 1) as u8 || child.pipeline.is_none() {
                    children_changed = true;
                    need_sync_video = true;
                }
            }
            let surviving_ids: Vec<u32> = surviving.iter().map(|c| c.id).collect();
            let _ = s.input_router.reconcile_children(&surviving_ids);
            let peer_wins: Vec<Window> = surviving.iter().map(|c| c.window).collect();
            s.target.sync_session_peers(&peer_wins);
            s.children = surviving;
        }

        let s = self.selected.as_mut().expect("selected verified above");
        let root_changed = s.state != state || s.info != info;
        if root_changed {
            // 仅在进入非交互终态时清空输入状态，避免瞬时 Inactive 抖动打断 Cmd+V 等组合键。
            if matches!(state, State::Minimized | State::Closed | State::Locked) {
                s.input.release_all();
            }
            s.state = state;
            s.info = info;
        }
        if need_sync_video {
            self.sync_video().await;
        }
        if root_changed || children_changed {
            self.report()?;
        }
        Ok(())
    }
}

fn dedicated_supported() -> bool {
    #[cfg(target_os = "macos")]
    { objc2::available!(macos = 14.2) && super::vdisplay::is_supported() }
    #[cfg(not(target_os = "macos"))]
    { false }
}

impl Drop for Application {
    fn drop(&mut self) {
        #[cfg(target_os = "macos")]
        if let Some(pending) = &self.pending_mount {
            pending.cancel.store(true, Ordering::Release);
        }
        self.gate.session_ended(self.session_id);
    }
}

impl Platform for Application {
    type Event = AppEvent;

    fn acks(&self) -> Arc<dyn Acks> {
        self.flows.clone()
    }

    async fn start(&mut self, start: Start) -> Result<()> {
        self.settings = start.settings;
        let (hostname, os) = crate::sysinfo::host_identity();
        let (codecs, chroma_444) = tokio::task::spawn_blocking(|| {
            (
                super::encoder::available_codecs(),
                super::encoder::supports_chroma_444(),
            )
        })
        .await?;
        self.senders.out.send(&HostMsg::Hello(HostHello {
            hostname,
            os,
            version: crate::config::VERSION.into(),
            platform: session::PLATFORM,
            displays: vec![],
            current_display: 0,
            shown: vec![],
            streams: airhand_proto::MAX_STREAMS,
            codecs,
            touch: false,
            actions: vec![],
            mac: None,
            chroma_444,
            stylus: false,
            cursor_pos: false,
        }))?;
        self.sync_permissions(true)?;
        Ok(())
    }

    fn confirmed(&mut self) {
        if let Some((ip, admitted)) = self.identity.take() {
            self.gate.admitted(self.session_id, ip, &admitted);
            #[cfg(target_os = "macos")]
            {
                let locked = !desktop::user_desktop();
                let keep_display = matches!(
                    decide_display_wake(WakeContext::Confirm { locked }),
                    DisplayWakeDecision::AcquireAndWake
                );
                self._awake = Some(desktop::DisplayWakeGuard::with_display(keep_display));
            }
            #[cfg(not(target_os = "macos"))]
            { self._awake = Some(desktop::DisplayWakeGuard::acquire()); }
            self.tick.reset_immediately();
        }
    }

    async fn request(&mut self, req: Request) -> Result<()> {
        match req {
            Request::Application(id) if self.identity.is_none() => match id {
                Some((id, dedicated)) => self.select(id, dedicated).await?,
                None => self.list(State::Choose).await?,
            },
            Request::CloseApplicationWindow(id) if self.identity.is_none() => {
                #[cfg(target_os = "macos")]
                if let Some(child_win) = self
                    .selected
                    .as_ref()
                    .and_then(|s| s.children.iter().find(|c| c.id == id).map(|c| c.window))
                {
                    let _ =
                        tokio::task::spawn_blocking(move || window::close_child_window(child_win))
                            .await;
                    if let Some(s) = &self.selected {
                        s.target.invalidate_cache();
                    }
                    self.refresh().await?;
                }
                #[cfg(not(target_os = "macos"))]
                let _ = id;
            }
            Request::Input(events) => {
                if self.selected.is_some() {
                    let ready = self.paste_barrier.filter(events);
                    if !ready.is_empty() {
                        self.dispatch_selected_input(ready);
                    }
                } else if self.identity.is_none() && self.locked {
                    let unlock_events = filter_lock_screen_unlock_events(events);
                    if !unlock_events.is_empty() {
                        if is_unlockable_lock_screen().await {
                            self.ensure_lock_screen_display_awake().await;
                            if unlock_events
                                .iter()
                                .any(|e| !matches!(e, InputEvent::ReleaseAll))
                            {
                                self.gate.record_remote_input(self.session_id);
                            }
                            if self.lock_input.is_none() {
                                tracing::info!(session = self.session_id, "application lock input accepted");
                            }
                            let inp = self.lock_input.get_or_insert_with(InjectorThread::new);
                            inp.handle(unlock_events, &[session::fallback_display()]);
                        } else {
                            self.clear_lock_input();
                        }
                    }
                }
            }
            Request::QuerySystemStatus(req_id) => {
                #[cfg(target_os = "macos")]
                if self.identity.is_none() && !desktop::user_desktop() {
                    self.request_lock_screen_display_wake();
                }
                let (human_controllers, remote_human_idle_ms) =
                    self.gate.co_control_snapshot(self.session_id);
                let out = self.senders.out.clone();
                let status = tokio::task::spawn_blocking(move || {
                    super::automation::desktop_state::query(
                        req_id,
                        human_controllers,
                        remote_human_idle_ms,
                    )
                })
                .await?;
                #[cfg(not(target_os = "macos"))]
                if self.identity.is_none() && status.locked {
                    self.request_lock_screen_display_wake();
                }
                let stop = std::sync::atomic::AtomicBool::new(false);
                let _ = super::automation::send_reply(&out, &stop, &HostMsg::SystemStatus(status));
            }
            Request::Settings(settings) => {
                self.settings = settings;
                self.sync_video().await;
            }
            Request::View(streams) => {
                if let Some(s) = &mut self.selected {
                    let mut changed = false;
                    for v in &streams {
                        if v.display == 0 {
                            if s.limit != v.max_short {
                                s.limit = v.max_short;
                                self.limit = v.max_short;
                                changed = true;
                            }
                        } else {
                            #[cfg(target_os = "macos")]
                            if let Some(child) = s.children.get_mut((v.display - 1) as usize)
                                && child.limit != v.max_short
                            {
                                child.limit = v.max_short;
                                changed = true;
                            }
                        }
                    }
                    if changed {
                        self.sync_video().await;
                    }
                }
            }
            Request::Keyframe(req) => {
                if let Some(s) = &self.selected {
                    match req {
                        None => {
                            if let Some(p) = &s.pipeline {
                                p.request_keyframe(None);
                            }
                            #[cfg(target_os = "macos")]
                            for child in &s.children {
                                if let Some(p) = &child.pipeline {
                                    p.request_keyframe(None);
                                }
                            }
                        }
                        Some((0, after)) => {
                            if let Some(p) = &s.pipeline {
                                p.request_keyframe(Some(after));
                            }
                        }
                        Some((stream, after)) => {
                            #[cfg(target_os = "macos")]
                            if let Some(p) = s
                                .children
                                .get((stream - 1) as usize)
                                .and_then(|c| c.pipeline.as_ref())
                            {
                                p.request_keyframe(Some(after));
                            }
                            #[cfg(not(target_os = "macos"))]
                            let _ = (stream, after);
                        }
                    }
                }
            }
            Request::Clipboard(text) => {
                if self.identity.is_none() && !self.locked && self.selected.is_some() {
                    self.clip.apply(text);
                }
                self.flush_paste_barrier();
            }
            Request::ClipboardFiles(offer) => {
                if self.identity.is_none() && !self.locked && self.selected.is_some() {
                    self.clip.apply_files(offer);
                } else {
                    offer.ready();
                }
                self.flush_paste_barrier();
            }
            Request::ClipboardImage(offer) => {
                if self.identity.is_none() && !self.locked && self.selected.is_some() {
                    self.clip.apply_image(offer);
                }
                self.flush_paste_barrier();
            }
            Request::ClipSyncBegin(seq)
                if self.identity.is_none() && !self.locked && self.selected.is_some() =>
            {
                self.paste_barrier.arm(seq, tokio::time::Instant::now());
            }
            _ => {}
        }
        Ok(())
    }

    async fn next_event(&mut self) -> AppEvent {
        #[cfg(target_os = "macos")]
        if let Some(pending) = &mut self.pending_mount {
            return tokio::select! {
                _ = self.tick.tick() => AppEvent::Tick,
                _ = self.clip_tick.tick() => AppEvent::Clipboard,
                () = wait_paste_barrier(self.paste_barrier.deadline()) => AppEvent::PasteBarrierTimeout,
                res = &mut pending.task => match res {
                    Ok(outcome) => AppEvent::MountFinished(outcome),
                    Err(error) => {
                        tracing::warn!(%error, "dedicated display mount task panicked");
                        AppEvent::MountFinished(MountOutcome::Failed)
                    }
                },
            };
        }
        tokio::select! {
            _ = self.tick.tick() => AppEvent::Tick,
            _ = self.clip_tick.tick() => AppEvent::Clipboard,
            () = wait_paste_barrier(self.paste_barrier.deadline()) => AppEvent::PasteBarrierTimeout,
        }
    }

    async fn event(&mut self, event: AppEvent) -> Result<()> {
        match event {
            AppEvent::Tick => {
                if self.identity.is_none() {
                    self.refresh().await?;
                }
            }
            AppEvent::Clipboard => {
                if self.identity.is_none() && !self.locked && self.selected.is_some() {
                    match self.clip.poll() {
                        Some(Clip::Text(text)) => {
                            if let Some(f) = &self.files {
                                f.withdraw();
                            }
                            if let Err(e) = self.senders.out.send(&HostMsg::Clipboard { text }) {
                                tracing::warn!(
                                    session_id = self.session_id,
                                    "dropped an application clipboard update: {e:#}"
                                );
                            }
                        }
                        Some(Clip::Files(paths)) => {
                            if let Some(f) = self.files.clone()
                                && let Some(provider) = super::clip_provider(paths).await
                            {
                                f.offer(provider);
                            }
                        }
                        Some(Clip::Image {
                            png, width, height, ..
                        }) => {
                            if let Some(f) = &self.files {
                                f.offer_image(png, width, height);
                            }
                        }
                        None => {}
                    }
                }
            }
            AppEvent::PasteBarrierTimeout => {
                self.flush_paste_barrier();
            }
            #[cfg(target_os = "macos")]
            AppEvent::MountFinished(outcome) => {
                self.finish_mount(outcome).await?;
            }
        }
        Ok(())
    }

    fn video_stalled(&self) -> bool {
        let Some(s) = &self.selected else {
            return false;
        };
        if s.pipeline.is_some() && self.flows.get(0).unwrap().ack_stalled() {
            return true;
        }
        #[cfg(target_os = "macos")]
        for (idx, child) in s.children.iter().enumerate() {
            let slot = (idx + 1) as u8;
            if child.pipeline.is_some() && self.flows.get(slot).is_some_and(|f| f.ack_stalled()) {
                return true;
            }
        }
        false
    }

    async fn stop(mut self) {
        self.clear().await;
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};

    use airhand_proto::session::MouseButton;

    use super::*;

    #[test]
    fn wait_for_active_exits_early_on_active_and_terminal_states() {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .build()
            .unwrap();
        rt.block_on(async {
            // Transitions from Inactive -> Active on the 3rd poll (stops immediately without waiting full 200ms)
            let polls = AtomicUsize::new(0);
            let st = wait_for_active(|| {
                let n = polls.fetch_add(1, Ordering::Relaxed);
                if n < 2 {
                    State::Inactive
                } else {
                    State::Active
                }
            })
            .await;
            assert_eq!(st, State::Active);
            assert_eq!(polls.load(Ordering::Relaxed), 3);

            // Terminal state (Closed) exits on the first poll without sleeping
            let closed_polls = AtomicUsize::new(0);
            let st2 = wait_for_active(|| {
                closed_polls.fetch_add(1, Ordering::Relaxed);
                State::Closed
            })
            .await;
            assert_eq!(st2, State::Closed);
            assert_eq!(closed_polls.load(Ordering::Relaxed), 1);

            // Stays Inactive -> bounds polling to initial check + ACTIVATE_SETTLE_POLLS
            let stuck_polls = AtomicUsize::new(0);
            let st3 = wait_for_active(|| {
                stuck_polls.fetch_add(1, Ordering::Relaxed);
                State::Inactive
            })
            .await;
            assert_eq!(st3, State::Inactive);
            assert_eq!(
                stuck_polls.load(Ordering::Relaxed),
                1 + ACTIVATE_SETTLE_POLLS
            );
        });
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn wait_for_active_blocking_exits_promptly_on_cancel() {
        let polls = AtomicUsize::new(0);
        let cancelled = AtomicBool::new(false);
        let res = wait_for_active_blocking(
            || {
                let n = polls.fetch_add(1, Ordering::Relaxed);
                if n == 1 {
                    cancelled.store(true, Ordering::Release);
                }
                State::Inactive
            },
            || cancelled.load(Ordering::Acquire),
        );
        assert_eq!(res, None);
        assert_eq!(polls.load(Ordering::Relaxed), 2);

        // Pre-cancelled never calls check().
        let mut called = false;
        assert_eq!(
            wait_for_active_blocking(
                || {
                    called = true;
                    State::Active
                },
                || true,
            ),
            None
        );
        assert!(!called);
    }

    #[test]
    fn display_wake_policy_covers_lock_and_selection_states() {
        // Confirming a session while locked must immediately keep & wake the display.
        assert_eq!(
            decide_display_wake(WakeContext::Confirm { locked: true }),
            DisplayWakeDecision::AcquireAndWake
        );
        // Confirming while unlocked with no window selected stays system-only (4c08c59).
        assert_eq!(
            decide_display_wake(WakeContext::Confirm { locked: false }),
            DisplayWakeDecision::KeepSystemOnly
        );
        // Unlocked LockCheck never upgrades or pulses the display.
        assert_eq!(
            decide_display_wake(WakeContext::LockCheck {
                locked: false,
                has_display_guard: false,
                has_active_displays: false,
            }),
            DisplayWakeDecision::KeepCurrent
        );
        // Locked with missing or system-only guard upgrades to acquire + wake.
        assert_eq!(
            decide_display_wake(WakeContext::LockCheck {
                locked: true,
                has_display_guard: false,
                has_active_displays: true,
            }),
            DisplayWakeDecision::AcquireAndWake
        );
        assert_eq!(
            decide_display_wake(WakeContext::LockCheck {
                locked: true,
                has_display_guard: false,
                has_active_displays: false,
            }),
            DisplayWakeDecision::AcquireAndWake
        );
        // Locked with display guard held but screen still asleep re-pulses and waits.
        assert_eq!(
            decide_display_wake(WakeContext::LockCheck {
                locked: true,
                has_display_guard: true,
                has_active_displays: false,
            }),
            DisplayWakeDecision::PulseAndWait
        );
        // Locked with display guard held and screen awake is a fast no-op.
        assert_eq!(
            decide_display_wake(WakeContext::LockCheck {
                locked: true,
                has_display_guard: true,
                has_active_displays: true,
            }),
            DisplayWakeDecision::KeepCurrent
        );
        // Unlocked dedicated virtual-display app stays system-only (4c08c59).
        assert_eq!(
            decide_display_wake(WakeContext::Select { dedicated: true }),
            DisplayWakeDecision::KeepSystemOnly
        );
        // Unlocked shared-desktop window keeps the physical display awake.
        assert_eq!(
            decide_display_wake(WakeContext::Select { dedicated: false }),
            DisplayWakeDecision::AcquireAndWake
        );
    }

    #[test]
    fn lock_screen_unlock_filter_keeps_only_keyboard_text_and_release() {
        let input = vec![
            InputEvent::MouseMove {
                stream: 0,
                x: 0.5,
                y: 0.5,
                window_id: None,
            },
            InputEvent::MouseButton {
                button: MouseButton::Left,
                down: true,
            },
            InputEvent::Wheel { dx: 0, dy: 120 },
            InputEvent::Key {
                code: "ShiftLeft".into(),
                down: true,
            },
            InputEvent::Text {
                text: "pw".into(),
            },
            InputEvent::ReleaseAll,
        ];
        let filtered = filter_lock_screen_unlock_events(input);
        assert_eq!(
            filtered,
            vec![
                InputEvent::Key {
                    code: "ShiftLeft".into(),
                    down: true,
                },
                InputEvent::Text {
                    text: "pw".into(),
                },
                InputEvent::ReleaseAll,
            ]
        );
    }

    #[test]
    fn reconcile_child_window_slots_preserves_open_order_and_caps_frontmost_three() {
        // Two open children [A=10, B=20]: clicking B puts B in front in WindowServer [20, 10],
        // which MUST keep A on slot 1 and B on slot 2 (zero stream swaps!).
        assert_eq!(
            reconcile_child_window_slots(&[10u32, 20], &[20, 10], 3),
            vec![10, 20]
        );

        // Opening C=30 in front [30, 20, 10] appends C to slot 3 -> [10, 20, 30].
        assert_eq!(
            reconcile_child_window_slots(&[10u32, 20], &[30, 20, 10], 3),
            vec![10, 20, 30]
        );

        // >3 adopted children [40, 30, 20, 10]: prioritizes the 3 frontmost [40, 30, 20]
        // while keeping [20, 30]'s relative order and placing new 40 after them -> [20, 30, 40].
        assert_eq!(
            reconcile_child_window_slots(&[10u32, 20, 30], &[40, 30, 20, 10], 3),
            vec![20, 30, 40]
        );

        // Closing A=10 from [10, 20] leaves [20] cleanly.
        assert_eq!(
            reconcile_child_window_slots(&[10u32, 20], &[20], 3),
            vec![20]
        );
        assert!(reconcile_child_window_slots(&[10u32], &[], 3).is_empty());
    }

    #[test]
    fn input_router_keeps_focused_child_across_slot_compaction_and_blocks_stale_clicks() {
        // Root=100, children A=101 (slot 1), B=102 (slot 2), C=103 (slot 3).
        let mut router = InputRouter::new(100);
        let initial = [101u32, 102, 103];
        router.reconcile_children(&initial);

        // Focus B via tagged MouseMove on stream 2.
        assert_eq!(
            router.route(
                &InputEvent::MouseMove {
                    stream: 2,
                    x: 0.4,
                    y: 0.5,
                    window_id: Some(102),
                },
                &initial,
            ),
            InputRouteTarget::Child(1)
        );
        assert_eq!(router.active_input_stream, 2);
        assert_eq!(router.active_input_window_id, Some(102));
        assert!(router.pointer_stream_valid);

        // A(101) closes -> surviving children compact to [B(102), C(103)] at slots 1, 2.
        let compacted = [102u32, 103];
        let res = router.reconcile_children(&compacted);
        assert_eq!(
            res,
            ChildReconcileResult {
                active_child_closed: None,
                slot_shifted: true,
            }
        );
        assert_eq!(router.active_input_stream, 1);
        assert_eq!(router.active_input_window_id, Some(102));
        assert!(!router.pointer_stream_valid);

        // Key / Text must stay locked onto B(102) at Child(0) (slot 1), NEVER drifting to C(103)!
        assert_eq!(
            router.route(
                &InputEvent::Key {
                    code: "KeyA".into(),
                    down: true,
                },
                &compacted,
            ),
            InputRouteTarget::Child(0)
        );
        assert_eq!(
            router.route(&InputEvent::Text { text: "hi".into() }, &compacted),
            InputRouteTarget::Child(0)
        );

        // Stale pre-shift MouseButton / Wheel must be dropped so it cannot click C(103).
        assert_eq!(
            router.route(
                &InputEvent::MouseButton {
                    button: MouseButton::Left,
                    down: true,
                },
                &compacted,
            ),
            InputRouteTarget::Drop
        );
        assert_eq!(
            router.route(&InputEvent::Wheel { dx: 0, dy: 120 }, &compacted),
            InputRouteTarget::Drop
        );

        // Stale pre-shift MouseMove tagged with window_id=102 (old stream=2) still resolves to B(102) at Child(0), NEVER C(103)!
        assert_eq!(
            router.route(
                &InputEvent::MouseMove {
                    stream: 2,
                    x: 0.5,
                    y: 0.5,
                    window_id: Some(102),
                },
                &compacted,
            ),
            InputRouteTarget::Child(0)
        );
        assert!(router.pointer_stream_valid);
        assert_eq!(
            router.route(
                &InputEvent::MouseButton {
                    button: MouseButton::Left,
                    down: true,
                },
                &compacted,
            ),
            InputRouteTarget::Child(0)
        );
    }

    #[test]
    fn input_router_quarantines_legacy_compacted_slots_and_preserves_stationary_mouse_up() {
        // Root=100, children A=101 (slot 1), B=102 (slot 2), C=103 (slot 3).
        let t0 = Instant::now();
        let mut router = InputRouter::new(100);
        let initial = [101u32, 102, 103];
        router.reconcile_children_at(&initial, t0);

        // Press Left on B(102) at slot 2.
        assert_eq!(
            router.route_at(
                &InputEvent::MouseMove {
                    stream: 2,
                    x: 0.4,
                    y: 0.5,
                    window_id: None,
                },
                &initial,
                t0,
            ),
            InputRouteTarget::Child(1)
        );
        assert_eq!(
            router.route_at(
                &InputEvent::MouseButton {
                    button: MouseButton::Left,
                    down: true,
                },
                &initial,
                t0,
            ),
            InputRouteTarget::Child(1)
        );

        // A(101) closes at t0 + 10ms -> [B(102), C(103)] compact to slots 1, 2.
        let t_compact = t0 + Duration::from_millis(10);
        let compacted = [102u32, 103];
        router.reconcile_children_at(&compacted, t_compact);
        assert!(!router.pointer_stream_valid);

        // Stationary MouseUp (no preceding MouseMove) MUST still deliver to B(102) at Child(0)!
        assert_eq!(
            router.route_at(
                &InputEvent::MouseButton {
                    button: MouseButton::Left,
                    down: false,
                },
                &compacted,
                t_compact + Duration::from_millis(5),
            ),
            InputRouteTarget::Child(0)
        );

        // Legacy controller (window_id: None) sending stale stream=2 intending B(102) within the
        // 350ms settle window MUST be dropped (NOT routed to C(103)), and subsequent click/key drop.
        let t_stale = t_compact + Duration::from_millis(100);
        assert_eq!(
            router.route_at(
                &InputEvent::MouseMove {
                    stream: 2,
                    x: 0.5,
                    y: 0.5,
                    window_id: None,
                },
                &compacted,
                t_stale,
            ),
            InputRouteTarget::Drop
        );
        assert_eq!(
            router.route_at(
                &InputEvent::MouseButton {
                    button: MouseButton::Left,
                    down: true,
                },
                &compacted,
                t_stale,
            ),
            InputRouteTarget::Drop
        );
        assert_eq!(
            router.route_at(
                &InputEvent::Key {
                    code: "KeyX".into(),
                    down: true,
                },
                &compacted,
                t_stale,
            ),
            InputRouteTarget::Drop
        );

        // Explicit select(C) clears slot 2 quarantine immediately without waiting for 350ms settle.
        router.clear_legacy_quarantine_slot(2);
        assert_eq!(
            router.route_at(
                &InputEvent::MouseMove {
                    stream: 2,
                    x: 0.6,
                    y: 0.6,
                    window_id: None,
                },
                &compacted,
                t_stale,
            ),
            InputRouteTarget::Child(1)
        );
        // Slot 1 is still quarantined until >= 350ms settle window elapses.
        assert_eq!(
            router.route_at(
                &InputEvent::MouseMove {
                    stream: 1,
                    x: 0.3,
                    y: 0.3,
                    window_id: None,
                },
                &compacted,
                t_stale,
            ),
            InputRouteTarget::Drop
        );
        // After 350ms settle window expires, legacy slot 1 resumes cleanly without needing View.
        assert_eq!(
            router.route_at(
                &InputEvent::MouseMove {
                    stream: 1,
                    x: 0.3,
                    y: 0.3,
                    window_id: None,
                },
                &compacted,
                t_compact + LEGACY_QUARANTINE_SETTLE,
            ),
            InputRouteTarget::Child(0)
        );

        // Per-slot quarantine timers are independent: closing C(103) at +300ms after an earlier
        // slot-1 quarantine must NOT reset slot 1's earlier 350ms timer!
        let t_base = t_compact + Duration::from_secs(1);
        let mut per_slot = InputRouter::new(100);
        per_slot.reconcile_children_at(&[101, 102, 103], t_base);
        // Close A(101) at t_base -> [B(102), C(103)] quarantines slots 1, 2, 3 at t_base.
        per_slot.reconcile_children_at(&[102, 103], t_base);
        // At t_base + 300ms, close C(103) -> [B(102)] only changes slot 2 (now None), NOT slot 1!
        let t_second = t_base + Duration::from_millis(300);
        per_slot.reconcile_children_at(&[102], t_second);
        // At t_base + 350ms (only 50ms after second close), slot 1's timer from t_base HAS expired!
        assert_eq!(
            per_slot.route_at(
                &InputEvent::MouseMove {
                    stream: 1,
                    x: 0.2,
                    y: 0.2,
                    window_id: None,
                },
                &[102],
                t_base + LEGACY_QUARANTINE_SETTLE,
            ),
            InputRouteTarget::Child(0)
        );
        // Meanwhile slot 2 was refreshed at t_second -> if a new child D(104) opens in slot 2 before
        // t_second + 350ms, legacy slot 2 remains quarantined until t_second + 350ms!
        per_slot.reconcile_children_at(&[102, 104], t_second + Duration::from_millis(20));
        assert_eq!(
            per_slot.route_at(
                &InputEvent::MouseMove {
                    stream: 2,
                    x: 0.4,
                    y: 0.4,
                    window_id: None,
                },
                &[102, 104],
                t_base + LEGACY_QUARANTINE_SETTLE,
            ),
            InputRouteTarget::Drop
        );
    }

    #[test]
    fn input_router_keeps_held_keys_bound_across_cross_window_moves_and_compaction() {
        let t0 = Instant::now();
        let mut router = InputRouter::new(100);
        let initial = [101u32, 102, 103];
        router.reconcile_children_at(&initial, t0);

        // Focus A(101) at slot 1 and press ShiftLeft.
        assert_eq!(
            router.route_at(
                &InputEvent::MouseMove {
                    stream: 1,
                    x: 0.2,
                    y: 0.2,
                    window_id: Some(101),
                },
                &initial,
                t0,
            ),
            InputRouteTarget::Child(0)
        );
        assert_eq!(
            router.route_at(
                &InputEvent::Key {
                    code: "ShiftLeft".into(),
                    down: true,
                },
                &initial,
                t0,
            ),
            InputRouteTarget::Child(0)
        );

        // Pointer moves over to B(102) while ShiftLeft is still held!
        assert_eq!(
            router.route_at(
                &InputEvent::MouseMove {
                    stream: 2,
                    x: 0.6,
                    y: 0.6,
                    window_id: Some(102),
                },
                &initial,
                t0,
            ),
            InputRouteTarget::Child(1)
        );
        // Key repeat and KeyUp(ShiftLeft) MUST still deliver to A(101) at Child(0), NEVER stuck on A!
        assert_eq!(
            router.route_at(
                &InputEvent::Key {
                    code: "ShiftLeft".into(),
                    down: true,
                },
                &initial,
                t0,
            ),
            InputRouteTarget::Child(0)
        );
        assert_eq!(
            router.route_at(
                &InputEvent::Key {
                    code: "ShiftLeft".into(),
                    down: false,
                },
                &initial,
                t0,
            ),
            InputRouteTarget::Child(0)
        );

        // Press ControlLeft on C(103), then close A(101) compacting [B(102), C(103)] -> slots 1, 2.
        assert_eq!(
            router.route_at(
                &InputEvent::MouseMove {
                    stream: 3,
                    x: 0.5,
                    y: 0.5,
                    window_id: Some(103),
                },
                &initial,
                t0,
            ),
            InputRouteTarget::Child(2)
        );
        assert_eq!(
            router.route_at(
                &InputEvent::Key {
                    code: "ControlLeft".into(),
                    down: true,
                },
                &initial,
                t0,
            ),
            InputRouteTarget::Child(2)
        );
        let compacted = [102u32, 103];
        router.reconcile_children_at(&compacted, t0 + Duration::from_millis(10));
        // Even after compaction (pointer_stream_valid == false) and moving to Root, KeyUp(ControlLeft) delivers to C(103) at Child(1)!
        assert_eq!(
            router.route_at(
                &InputEvent::MouseMove {
                    stream: 0,
                    x: 0.1,
                    y: 0.1,
                    window_id: Some(100),
                },
                &compacted,
                t0 + Duration::from_millis(20),
            ),
            InputRouteTarget::Root
        );
        assert_eq!(
            router.route_at(
                &InputEvent::Key {
                    code: "ControlLeft".into(),
                    down: false,
                },
                &compacted,
                t0 + Duration::from_millis(25),
            ),
            InputRouteTarget::Child(1)
        );

        // Key auto-repeat after target child closes MUST drop instead of leaking into whatever sibling gained focus!
        assert_eq!(
            router.route_at(
                &InputEvent::MouseMove {
                    stream: 1,
                    x: 0.3,
                    y: 0.3,
                    window_id: Some(102),
                },
                &compacted,
                t0 + Duration::from_millis(30),
            ),
            InputRouteTarget::Child(0)
        );
        assert_eq!(
            router.route_at(
                &InputEvent::Key {
                    code: "KeyR".into(),
                    down: true,
                },
                &compacted,
                t0 + Duration::from_millis(31),
            ),
            InputRouteTarget::Child(0)
        );
        // Close B(102) while KeyR is physically held -> only C(103) survives, and cursor moves onto C(103).
        let after_b_close = [103u32];
        router.reconcile_children_at(&after_b_close, t0 + Duration::from_millis(35));
        assert_eq!(
            router.route_at(
                &InputEvent::MouseMove {
                    stream: 1,
                    x: 0.5,
                    y: 0.5,
                    window_id: Some(103),
                },
                &after_b_close,
                t0 + Duration::from_millis(36),
            ),
            InputRouteTarget::Child(0)
        );
        // OS auto-repeat KeyDown(KeyR) MUST drop (NOT leak into C(103)) until KeyUp(KeyR) clears held_keys!
        assert_eq!(
            router.route_at(
                &InputEvent::Key {
                    code: "KeyR".into(),
                    down: true,
                },
                &after_b_close,
                t0 + Duration::from_millis(40),
            ),
            InputRouteTarget::Drop
        );
        assert_eq!(
            router.route_at(
                &InputEvent::Key {
                    code: "KeyR".into(),
                    down: false,
                },
                &after_b_close,
                t0 + Duration::from_millis(45),
            ),
            InputRouteTarget::Drop
        );
        // After physical release, a fresh KeyDown(KeyR) routes cleanly to C(103).
        assert_eq!(
            router.route_at(
                &InputEvent::Key {
                    code: "KeyR".into(),
                    down: true,
                },
                &after_b_close,
                t0 + Duration::from_millis(50),
            ),
            InputRouteTarget::Child(0)
        );
    }

    #[test]
    fn input_router_drops_orphaned_input_when_focused_child_closes() {
        // Root=100, children A=101 (slot 1), B=102 (slot 2), C=103 (slot 3).
        let mut router = InputRouter::new(100);
        let initial = [101u32, 102, 103];
        router.reconcile_children(&initial);
        router.focus_child(1, 102);
        assert_eq!(router.active_input_stream, 2);
        assert_eq!(router.active_input_window_id, Some(102));

        // B(102) closes -> surviving [A(101), C(103)] at slots 1, 2.
        let after_close = [101u32, 103];
        let res = router.reconcile_children(&after_close);
        assert_eq!(
            res,
            ChildReconcileResult {
                active_child_closed: Some(102),
                slot_shifted: false,
            }
        );
        assert_eq!(router.active_input_window_id, None);
        assert_eq!(router.active_input_stream, 0);
        assert!(!router.pointer_stream_valid);

        // Tagged MouseMove for just-closed B(102) also drops and never leaks to sibling C(103).
        assert_eq!(
            router.route(
                &InputEvent::MouseMove {
                    stream: 2,
                    x: 0.4,
                    y: 0.4,
                    window_id: Some(102),
                },
                &after_close,
            ),
            InputRouteTarget::Drop
        );

        // Neither Key/Text nor stale MouseButton/Wheel may leak to sibling C(103) or root(100)!
        assert_eq!(
            router.route(
                &InputEvent::Key {
                    code: "Enter".into(),
                    down: true,
                },
                &after_close,
            ),
            InputRouteTarget::Drop
        );
        assert_eq!(
            router.route(&InputEvent::Text { text: "secret".into() }, &after_close),
            InputRouteTarget::Drop
        );
        assert_eq!(
            router.route(
                &InputEvent::MouseButton {
                    button: MouseButton::Left,
                    down: true,
                },
                &after_close,
            ),
            InputRouteTarget::Drop
        );
        assert_eq!(
            router.route(&InputEvent::Wheel { dx: 0, dy: -120 }, &after_close),
            InputRouteTarget::Drop
        );
        // ReleaseAll still broadcasts to every surviving injector.
        assert_eq!(
            router.route(&InputEvent::ReleaseAll, &after_close),
            InputRouteTarget::All
        );

        // Fresh pointer move into root (stream 0) restores root focus cleanly.
        assert_eq!(
            router.route(
                &InputEvent::MouseMove {
                    stream: 0,
                    x: 0.2,
                    y: 0.3,
                    window_id: Some(100),
                },
                &after_close,
            ),
            InputRouteTarget::Root
        );
        assert_eq!(router.active_input_window_id, Some(100));
        assert_eq!(
            router.route(
                &InputEvent::Key {
                    code: "KeyZ".into(),
                    down: true,
                },
                &after_close,
            ),
            InputRouteTarget::Root
        );
    }

    #[test]
    fn input_router_dst_invariants_across_random_compactions() {
        // Deterministic Seed-driven DST validating three global invariants across 16 seeds × 400 steps:
        // (1) Zero MouseDown/KeyDown/Text ever lands on an unintended window_id (tagged OR legacy within settle window;
        //     in-flight View resizes cannot unmask a quarantined legacy slot).
        // (2) Every MouseDown delivered to a surviving window_id ALWAYS delivers its matching MouseUp on release.
        // (3) Every KeyDown delivered to a surviving window_id ALWAYS delivers its matching KeyUp on release,
        //     even after cross-window MouseMoves or child slot compaction.
        const ROOT: u32 = 100;
        let buttons = [MouseButton::Left, MouseButton::Right, MouseButton::Middle];
        let keys = ["ShiftLeft", "ControlLeft", "KeyA", "KeyB"];

        for seed in 0x5EED_1001u64..0x5EED_1011u64 {
            let mut rng = seed;
            let mut next_u64 = || {
                rng ^= rng << 13;
                rng ^= rng >> 7;
                rng ^= rng << 17;
                rng
            };

            let mut now = Instant::now();
            let mut router = InputRouter::new(ROOT);
            let mut host_children: Vec<u32> = Vec::new();
            let mut ctrl_children: Vec<u32> = Vec::new();
            let mut next_wid: u32 = 200;
            let mut expected_held_btns: HashMap<MouseButton, u32> = HashMap::new();
            let mut expected_held_keys: HashMap<&'static str, u32> = HashMap::new();
            let mut intended_wid: Option<u32> = Some(ROOT);

            let resolve_target_wid = |target: InputRouteTarget, children: &[u32]| -> Option<u32> {
                match target {
                    InputRouteTarget::Root => Some(ROOT),
                    InputRouteTarget::Child(i) => children.get(i).copied(),
                    InputRouteTarget::All | InputRouteTarget::Drop => None,
                }
            };

            for step in 0..400 {
                // Small 5ms step increments (stays inside 350ms settle window until explicit sync/advance)
                now += Duration::from_millis(5);
                let roll = (next_u64() % 100) as u8;
                match roll {
                    // Open a new child window (up to 3 children)
                    0..=12 if host_children.len() < 3 => {
                        let wid = next_wid;
                        next_wid += 1;
                        host_children.push(wid);
                        router.reconcile_children_at(&host_children, now);
                    }
                    // Close a random child window (triggering compaction!)
                    13..=27 if !host_children.is_empty() => {
                        let idx = (next_u64() as usize) % host_children.len();
                        let _closed_wid = host_children.remove(idx);
                        router.reconcile_children_at(&host_children, now);
                        // Keep closed_wid in expected_held_btns / expected_held_keys until physical
                        // MouseUp / KeyUp / ReleaseAll so we verify auto-repeats safely Drop!
                    }
                    // Controller receives updated Applications layout + settle window elapses
                    28..=38 => {
                        ctrl_children = host_children.clone();
                        now += LEGACY_QUARANTINE_SETTLE;
                    }
                    // Explicit SelectWindow on a surviving child clears ONLY that slot's quarantine
                    39..=43 if !host_children.is_empty() => {
                        ctrl_children = host_children.clone();
                        let idx = (next_u64() as usize) % host_children.len();
                        let wid = host_children[idx];
                        router.clear_legacy_quarantine_slot((idx + 1) as u8);
                        router.focus_child(idx, wid);
                        intended_wid = Some(wid);
                    }
                    // MouseMove (tagged with window_id OR legacy window_id: None using controller's possibly-stale view)
                    44..=61 => {
                        let use_tagged = (next_u64() & 1) == 0;
                        let choice_count = 1 + ctrl_children.len();
                        let stream = (next_u64() as usize % choice_count) as u8;
                        let want = if stream == 0 {
                            ROOT
                        } else {
                            ctrl_children[usize::from(stream - 1)]
                        };
                        intended_wid = Some(want);
                        let slot_quarantined = usize::from(stream) > 0
                            && usize::from(stream) < 8
                            && router.quarantined_legacy_at[usize::from(stream)]
                                .is_some_and(|at| now.saturating_duration_since(at) < LEGACY_QUARANTINE_SETTLE);
                        let ev = InputEvent::MouseMove {
                            x: 0.5,
                            y: 0.5,
                            stream,
                            window_id: if use_tagged { Some(want) } else { None },
                        };
                        let target = router.route_at(&ev, &host_children, now);
                        if let Some(actual_wid) = resolve_target_wid(target, &host_children) {
                            if use_tagged || slot_quarantined {
                                assert_eq!(
                                    actual_wid, want,
                                    "seed={seed:#x} step={step}: MouseMove misrouted (tagged={use_tagged}, stream={stream})"
                                );
                            } else {
                                intended_wid = Some(actual_wid);
                            }
                        }
                    }
                    // MouseDown (must NEVER land on unintended window_id)
                    62..=73 => {
                        let btn = buttons[(next_u64() as usize) % buttons.len()];
                        if expected_held_btns.contains_key(&btn) {
                            continue;
                        }
                        let ev = InputEvent::MouseButton {
                            button: btn,
                            down: true,
                        };
                        let target = router.route_at(&ev, &host_children, now);
                        if let Some(actual_wid) = resolve_target_wid(target, &host_children) {
                            assert_eq!(
                                Some(actual_wid),
                                intended_wid,
                                "seed={seed:#x} step={step}: MouseDown landed on unintended window"
                            );
                            expected_held_btns.insert(btn, actual_wid);
                        }
                    }
                    // Stationary MouseUp (every held button on a surviving window MUST deliver its matching MouseUp!)
                    74..=83 => {
                        let btn = buttons[(next_u64() as usize) % buttons.len()];
                        let ev = InputEvent::MouseButton {
                            button: btn,
                            down: false,
                        };
                        let target = router.route_at(&ev, &host_children, now);
                        if let Some(holder_wid) = expected_held_btns.remove(&btn) {
                            let expected = (holder_wid == ROOT || host_children.contains(&holder_wid))
                                .then_some(holder_wid);
                            assert_eq!(
                                resolve_target_wid(target, &host_children),
                                expected,
                                "seed={seed:#x} step={step}: stationary MouseUp mismatch for holder {holder_wid}"
                            );
                        }
                    }
                    // KeyDown (or key repeat while held; repeats for closed holders MUST drop!)
                    84..=90 => {
                        let k = keys[(next_u64() as usize) % keys.len()];
                        let ev = InputEvent::Key {
                            code: k.into(),
                            down: true,
                        };
                        let target = router.route_at(&ev, &host_children, now);
                        if let Some(&holder_wid) = expected_held_keys.get(k) {
                            let expected = (holder_wid == ROOT || host_children.contains(&holder_wid))
                                .then_some(holder_wid);
                            assert_eq!(
                                resolve_target_wid(target, &host_children),
                                expected,
                                "seed={seed:#x} step={step}: KeyDown repeat drifted off holder {holder_wid}"
                            );
                        } else if let Some(actual_wid) = resolve_target_wid(target, &host_children) {
                            assert_eq!(
                                Some(actual_wid),
                                intended_wid,
                                "seed={seed:#x} step={step}: KeyDown landed on unintended window"
                            );
                            expected_held_keys.insert(k, actual_wid);
                        }
                    }
                    // KeyUp (every held key on a surviving window MUST deliver its matching KeyUp; closed holders Drop!)
                    91..=95 => {
                        let k = keys[(next_u64() as usize) % keys.len()];
                        let ev = InputEvent::Key {
                            code: k.into(),
                            down: false,
                        };
                        let target = router.route_at(&ev, &host_children, now);
                        if let Some(holder_wid) = expected_held_keys.remove(k) {
                            let expected = (holder_wid == ROOT || host_children.contains(&holder_wid))
                                .then_some(holder_wid);
                            assert_eq!(
                                resolve_target_wid(target, &host_children),
                                expected,
                                "seed={seed:#x} step={step}: KeyUp mismatch for holder {holder_wid}"
                            );
                        }
                    }
                    // Text (must NEVER land on unintended window_id)
                    96..=97 => {
                        let ev = InputEvent::Text { text: "a".into() };
                        let target = router.route_at(&ev, &host_children, now);
                        if let Some(actual_wid) = resolve_target_wid(target, &host_children) {
                            assert_eq!(
                                Some(actual_wid),
                                intended_wid,
                                "seed={seed:#x} step={step}: Text landed on unintended window"
                            );
                        }
                    }
                    // ReleaseAll
                    _ => {
                        assert_eq!(
                            router.route_at(&InputEvent::ReleaseAll, &host_children, now),
                            InputRouteTarget::All
                        );
                        expected_held_btns.clear();
                        expected_held_keys.clear();
                    }
                }
            }
        }
    }
}
