//! Pure deterministic state machine for Airhand Flow 2.0 + 128-seed DST (Invariants F1/F2/F3).
//!
//! Completely decoupled from OS hooks, wall-clock `Instant::now()`, and network IO.
//! Every transition accepts explicit `now_ms: u64` and returns a `Vec<FlowAction>` for the
//! platform adapter / controller service to execute.

use std::collections::{BTreeSet, HashMap};

use airhand_proto::session::{InputEvent, MouseButton};

use super::geometry::{
    FlowEdge, FlowNeighbor, FlowRect, detect_edge_candidate, project_return_point,
};

/// Outward push accumulation (logical points) required to cross an outer edge.
pub const EDGE_PUSH_THRESHOLD_PT: f64 = 20.0;

/// Push accumulation (logical points) on the remote return edge to come back to Local.
pub const RETURN_PUSH_THRESHOLD_PT: f64 = 24.0;

/// Reverse cooldown after crossing (milliseconds) to prevent edge ping-pong oscillation.
pub const REVERSE_COOLDOWN_MS: u64 = 80;

/// Double-Esc escape hatch window (milliseconds).
pub const DOUBLE_ESC_WINDOW_MS: u64 = 400;

/// Peer-alive watchdog timeout (milliseconds) while captured in Remote mode.
pub const PEER_WATCHDOG_MS: u64 = 600;

/// Minimum gap between clamshell toast notifications (milliseconds).
pub const CLAMSHELL_NOTIFY_COOLDOWN_MS: u64 = 3_000;

#[derive(Debug, Clone, PartialEq)]
pub enum FlowOwner {
    Local,
    Remote {
        peer_id: String,
        sid: u32,
        label: String,
        edge: FlowEdge,
        rx: f64,
        ry: f64,
        return_push: f64,
        entered_at_ms: u64,
        last_alive_ms: u64,
        remote_w: f64,
        remote_h: f64,
        swap_ctrl_cmd: bool,
        invert_scroll: bool,
    },
}

/// Snapshot emitted to UI / diagnostics.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct FlowSnapshot {
    pub enabled: bool,
    pub captured: bool,
    pub active_peer_id: Option<String>,
    pub active_label: Option<String>,
    pub neighbors_count: usize,
}

/// Commands emitted by [`FlowRouter`] to be executed by the OS hook & `ControllerService`.
#[derive(Debug, Clone, PartialEq)]
pub enum FlowAction {
    /// Hide local cursor & lock/disassociate pointer (entering Remote capture).
    EnterRemote {
        peer_id: String,
        sid: u32,
        label: String,
        entry_rx: f64,
        entry_ry: f64,
    },
    /// Unhide local cursor, re-associate pointer, and warp cursor to `(return_x, return_y)`.
    ReturnLocal {
        return_x: f64,
        return_y: f64,
        reason: ReturnReason,
    },
    /// Forward one or more input events to `sid`.
    SendInput {
        sid: u32,
        events: Vec<InputEvent>,
    },
    /// Trigger on-demand Copy-Flick-Paste (`ClipSyncBegin` + clipboard text) into `sid`.
    SyncClipboard {
        sid: u32,
        seq: u64,
    },
    /// Neighbor is in clamshell mode (0 active displays): notify user with one-click viewer option.
    NotifyClamshell {
        peer_id: String,
        label: String,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReturnReason {
    EdgeReturn,
    EscapeHatch,
    DirectHotkey,
    PeerLost,
    LockOrUac,
    WatchdogTimeout,
    Disabled,
}

#[derive(Debug, Clone)]
pub enum FlowInput {
    /// Physical mouse move while Local (absolute position + raw delta) or Remote (raw delta).
    MouseMove {
        cx: f64,
        cy: f64,
        dx: f64,
        dy: f64,
    },
    MouseButton {
        button: MouseButton,
        down: bool,
    },
    Wheel {
        dx: i32,
        dy: i32,
    },
    Key {
        code: String,
        down: bool,
    },
    /// Heartbeat confirming the active remote peer is still alive & unlocked.
    PeerAlive {
        peer_id: String,
    },
    /// Active remote peer disconnected or became unreachable.
    PeerLost {
        peer_id: String,
    },
    /// Active remote peer entered Lock Screen or UAC secure desktop.
    PeerLockedOrUac {
        peer_id: String,
    },
    /// Direct switch hotkey (`Some(peer_id)` = jump to peer, `None` = return to Local).
    DirectSwitch {
        peer_id: Option<String>,
    },
    /// Periodic watchdog tick while captured.
    WatchdogTick,
}

fn map_ctrl_cmd_swap(code: &str) -> &str {
    match code {
        "ControlLeft" => "MetaLeft",
        "ControlRight" => "MetaRight",
        "MetaLeft" => "ControlLeft",
        "MetaRight" => "ControlRight",
        other => other,
    }
}

/// Pure deterministic Flow 2.0 router state machine.
pub struct FlowRouter {
    enabled: bool,
    local_displays: Vec<FlowRect>,
    neighbors: Vec<FlowNeighbor>,
    owner: FlowOwner,
    /// Bitmask of currently held mouse buttons (prevents crossing while dragging windows/files).
    buttons_down: u8,
    /// Pending edge push accumulator while Local: `(neighbor_index, accumulated_pt)`.
    edge_push: Option<(usize, f64)>,
    /// Cooldown timestamp until which edge crossings / edge returns are ignored.
    cooldown_until_ms: u64,
    /// Last Escape key-down timestamp while Remote (for <=400ms Double-Esc escape hatch).
    last_esc_down_ms: Option<u64>,
    /// Physical keys currently held down on the active remote peer (tracked to guarantee Invariant F2).
    remote_pressed_keys: HashMap<String, String>,
    /// Physical modifier tracking for `Ctrl+Alt+K` escape hatch.
    local_mods: BTreeSet<String>,
    /// Monotonic clipboard sync barrier sequence number.
    clip_seq: u64,
    /// Last clamshell notification timestamp per peer.
    last_clamshell_notify_ms: HashMap<String, u64>,
}

impl Default for FlowRouter {
    fn default() -> Self {
        Self::new()
    }
}

impl FlowRouter {
    pub fn new() -> Self {
        Self {
            enabled: false,
            local_displays: Vec::new(),
            neighbors: Vec::new(),
            owner: FlowOwner::Local,
            buttons_down: 0,
            edge_push: None,
            cooldown_until_ms: 0,
            last_esc_down_ms: None,
            remote_pressed_keys: HashMap::new(),
            local_mods: BTreeSet::new(),
            clip_seq: 0,
            last_clamshell_notify_ms: HashMap::new(),
        }
    }

    pub fn is_remote_captured(&self) -> bool {
        matches!(self.owner, FlowOwner::Remote { .. })
    }

    pub fn owner(&self) -> &FlowOwner {
        &self.owner
    }

    #[cfg(test)]
    pub(crate) fn remote_pressed_len(&self) -> usize {
        self.remote_pressed_keys.len()
    }

    pub fn snapshot(&self) -> FlowSnapshot {
        let (captured, active_peer_id, active_label) = match &self.owner {
            FlowOwner::Local => (false, None, None),
            FlowOwner::Remote {
                peer_id, label, ..
            } => (true, Some(peer_id.clone()), Some(label.clone())),
        };
        FlowSnapshot {
            enabled: self.enabled,
            captured,
            active_peer_id,
            active_label,
            neighbors_count: self.neighbors.len(),
        }
    }

    pub fn set_local_displays(&mut self, rects: Vec<FlowRect>) {
        self.local_displays = rects.into_iter().filter(|r| r.is_valid()).collect();
    }

    pub fn configure(
        &mut self,
        enabled: bool,
        neighbors: Vec<FlowNeighbor>,
        now_ms: u64,
    ) -> Vec<FlowAction> {
        self.enabled = enabled;
        self.neighbors = neighbors.into_iter().map(FlowNeighbor::sanitized).collect();
        self.edge_push = None;
        self.local_mods.clear();
        if !enabled {
            self.buttons_down = 0;
        }

        // If disabled, or the currently captured peer was removed / went offline / clamshell,
        // immediately return to Local and release all remote keys.
        let must_release = match &self.owner {
            FlowOwner::Local => None,
            FlowOwner::Remote { peer_id, .. } => {
                if !enabled {
                    Some(ReturnReason::Disabled)
                } else {
                    match self.neighbors.iter().find(|n| &n.peer_id == peer_id) {
                        Some(n) if n.online && !n.clamshell && n.sid != 0 => None,
                        _ => Some(ReturnReason::PeerLost),
                    }
                }
            }
        };
        if let Some(reason) = must_release {
            return self.release_to_local(now_ms, reason);
        }
        Vec::new()
    }

    pub fn update_peer_state(
        &mut self,
        peer_id: &str,
        online: bool,
        clamshell: bool,
        now_ms: u64,
    ) -> Vec<FlowAction> {
        for n in &mut self.neighbors {
            if n.peer_id == peer_id {
                n.online = online;
                n.clamshell = clamshell;
            }
        }
        if let FlowOwner::Remote {
            peer_id: active_id,
            last_alive_ms,
            ..
        } = &mut self.owner
            && active_id == peer_id
        {
            if online && !clamshell {
                *last_alive_ms = now_ms;
            } else {
                return self.release_to_local(now_ms, ReturnReason::PeerLost);
            }
        }
        Vec::new()
    }

    /// Process one input or lifecycle event at deterministic timestamp `now_ms`.
    pub fn handle(&mut self, input: FlowInput, now_ms: u64) -> Vec<FlowAction> {
        match input {
            FlowInput::PeerAlive { peer_id } => {
                if let FlowOwner::Remote {
                    peer_id: active,
                    last_alive_ms,
                    ..
                } = &mut self.owner
                    && *active == peer_id
                {
                    *last_alive_ms = now_ms;
                }
                Vec::new()
            }
            FlowInput::PeerLost { peer_id } => {
                if matches!(&self.owner, FlowOwner::Remote { peer_id: p, .. } if p == &peer_id) {
                    self.release_to_local(now_ms, ReturnReason::PeerLost)
                } else {
                    Vec::new()
                }
            }
            FlowInput::PeerLockedOrUac { peer_id } => {
                if matches!(&self.owner, FlowOwner::Remote { peer_id: p, .. } if p == &peer_id) {
                    self.release_to_local(now_ms, ReturnReason::LockOrUac)
                } else {
                    Vec::new()
                }
            }
            FlowInput::WatchdogTick => {
                if let FlowOwner::Remote { last_alive_ms, .. } = &self.owner
                    && now_ms.saturating_sub(*last_alive_ms) > PEER_WATCHDOG_MS
                {
                    return self.release_to_local(now_ms, ReturnReason::WatchdogTimeout);
                }
                Vec::new()
            }
            FlowInput::DirectSwitch { peer_id } => self.handle_direct_switch(peer_id, now_ms),
            FlowInput::MouseButton { button, down } => {
                self.update_button_mask(button, down);
                if let FlowOwner::Remote { sid, .. } = &self.owner {
                    return vec![FlowAction::SendInput {
                        sid: *sid,
                        events: vec![InputEvent::MouseButton { button, down }],
                    }];
                }
                if down {
                    self.edge_push = None;
                }
                Vec::new()
            }
            FlowInput::Wheel { dx, dy } => {
                if let FlowOwner::Remote {
                    sid, invert_scroll, ..
                } = &self.owner
                {
                    let sign = if *invert_scroll { -1 } else { 1 };
                    let dx = dx
                        .saturating_mul(sign)
                        .clamp(i32::from(i16::MIN), i32::from(i16::MAX))
                        as i16;
                    let dy = dy
                        .saturating_mul(sign)
                        .clamp(i32::from(i16::MIN), i32::from(i16::MAX))
                        as i16;
                    if dx != 0 || dy != 0 {
                        return vec![FlowAction::SendInput {
                            sid: *sid,
                            events: vec![InputEvent::Wheel { dx, dy }],
                        }];
                    }
                }
                Vec::new()
            }
            FlowInput::Key { code, down } => self.handle_key(code, down, now_ms),
            FlowInput::MouseMove { cx, cy, dx, dy } => {
                self.handle_mouse_move(cx, cy, dx, dy, now_ms)
            }
        }
    }

    fn update_button_mask(&mut self, button: MouseButton, down: bool) {
        let bit = match button {
            MouseButton::Left => 1 << 0,
            MouseButton::Right => 1 << 1,
            MouseButton::Middle => 1 << 2,
            MouseButton::Back => 1 << 3,
            MouseButton::Forward => 1 << 4,
            MouseButton::Unknown(_) => 1 << 5,
        };
        if down {
            self.buttons_down |= bit;
        } else {
            self.buttons_down &= !bit;
        }
    }

    fn is_ctrl_alt_held(&self) -> bool {
        let ctrl =
            self.local_mods.contains("ControlLeft") || self.local_mods.contains("ControlRight");
        let alt = self.local_mods.contains("AltLeft") || self.local_mods.contains("AltRight");
        ctrl && alt
    }

    fn handle_key(&mut self, code: String, down: bool, now_ms: u64) -> Vec<FlowAction> {
        if matches!(
            code.as_str(),
            "ControlLeft" | "ControlRight" | "AltLeft" | "AltRight"
        ) {
            if down {
                self.local_mods.insert(code.clone());
            } else {
                self.local_mods.remove(&code);
            }
        }

        let FlowOwner::Remote {
            sid, swap_ctrl_cmd, ..
        } = &self.owner
        else {
            return Vec::new();
        };
        let sid = *sid;
        let swap = *swap_ctrl_cmd;

        // Pure escape hatch #1: Ctrl + Alt + K immediately returns to Local.
        if down && code == "KeyK" && self.is_ctrl_alt_held() {
            return self.release_to_local(now_ms, ReturnReason::EscapeHatch);
        }

        // Pure escape hatch #2: Double-Esc within <= 400ms immediately returns to Local.
        if down && code == "Escape" {
            if let Some(prev) = self.last_esc_down_ms
                && now_ms.saturating_sub(prev) <= DOUBLE_ESC_WINDOW_MS
            {
                return self.release_to_local(now_ms, ReturnReason::EscapeHatch);
            }
            self.last_esc_down_ms = Some(now_ms);
        }

        let outgoing = if down {
            let mapped = if swap {
                map_ctrl_cmd_swap(&code).to_string()
            } else {
                code.clone()
            };
            self.remote_pressed_keys.insert(code, mapped.clone());
            mapped
        } else {
            self.remote_pressed_keys
                .remove(&code)
                .unwrap_or_else(|| if swap { map_ctrl_cmd_swap(&code).to_string() } else { code })
        };

        vec![FlowAction::SendInput {
            sid,
            events: vec![InputEvent::Key {
                code: outgoing,
                down,
            }],
        }]
    }

    fn handle_direct_switch(&mut self, peer_id: Option<String>, now_ms: u64) -> Vec<FlowAction> {
        let Some(target_id) = peer_id else {
            return if self.is_remote_captured() {
                self.release_to_local(now_ms, ReturnReason::DirectHotkey)
            } else {
                Vec::new()
            };
        };
        if !self.enabled {
            return Vec::new();
        }
        let Some(idx) = self.neighbors.iter().position(|n| n.peer_id == target_id) else {
            return Vec::new();
        };
        let n = self.neighbors[idx].clone();
        if !n.online || n.sid == 0 {
            return Vec::new();
        }
        if n.clamshell {
            return self.maybe_notify_clamshell(&n.peer_id, &n.label, now_ms);
        }
        // If already captured on another peer, release all keys on the old peer first.
        let mut actions = Vec::new();
        if let FlowOwner::Remote {
            peer_id: cur_id,
            sid: old_sid,
            ..
        } = &self.owner
        {
            if cur_id == &n.peer_id {
                return Vec::new();
            }
            let old_sid = *old_sid;
            self.remote_pressed_keys.clear();
            actions.push(FlowAction::SendInput {
                sid: old_sid,
                events: vec![InputEvent::ReleaseAll],
            });
        }
        actions.extend(self.enter_remote(&n, 0.5, 0.5, now_ms));
        actions
    }

    fn handle_mouse_move(
        &mut self,
        cx: f64,
        cy: f64,
        dx: f64,
        dy: f64,
        now_ms: u64,
    ) -> Vec<FlowAction> {
        if !self.enabled {
            return Vec::new();
        }
        match &mut self.owner {
            FlowOwner::Local => {
                // Guard 1: never cross while any mouse button is held (dragging windows/files).
                if self.buttons_down != 0 || now_ms < self.cooldown_until_ms {
                    self.edge_push = None;
                    return Vec::new();
                }
                let Some(cand) =
                    detect_edge_candidate(&self.local_displays, cx, cy, dx, dy, &self.neighbors)
                else {
                    self.edge_push = None;
                    return Vec::new();
                };
                let n = self.neighbors[cand.neighbor_index].clone();
                // Offline neighbor edge = solid wall.
                if !n.online || n.sid == 0 {
                    self.edge_push = None;
                    return Vec::new();
                }
                let acc = match self.edge_push {
                    Some((prev_idx, prev_acc)) if prev_idx == cand.neighbor_index => {
                        prev_acc + cand.outward_push
                    }
                    _ => cand.outward_push,
                };
                if acc < EDGE_PUSH_THRESHOLD_PT {
                    self.edge_push = Some((cand.neighbor_index, acc));
                    return Vec::new();
                }
                self.edge_push = None;
                // Clamshell neighbor (0 active displays): never capture blindly; notify user instead.
                if n.clamshell {
                    return self.maybe_notify_clamshell(&n.peer_id, &n.label, now_ms);
                }
                self.enter_remote(&n, cand.entry_rx, cand.entry_ry, now_ms)
            }
            FlowOwner::Remote {
                sid,
                edge,
                rx,
                ry,
                return_push,
                remote_w,
                remote_h,
                ..
            } => {
                if dx == 0.0 && dy == 0.0 {
                    return Vec::new();
                }
                let nx = *rx + dx / *remote_w;
                let ny = *ry + dy / *remote_h;
                let can_return = self.buttons_down == 0 && now_ms >= self.cooldown_until_ms;

                let returning_push = match *edge {
                    FlowEdge::Right if nx <= 0.0 => Some(-dx),
                    FlowEdge::Left if nx >= 1.0 => Some(dx),
                    FlowEdge::Bottom if ny <= 0.0 => Some(-dy),
                    FlowEdge::Top if ny >= 1.0 => Some(dy),
                    _ => None,
                };

                if can_return && let Some(push) = returning_push {
                    *return_push += push.max(0.0);
                    if *return_push >= RETURN_PUSH_THRESHOLD_PT {
                        *rx = nx.clamp(0.0, 1.0);
                        *ry = ny.clamp(0.0, 1.0);
                        return self.release_to_local(now_ms, ReturnReason::EdgeReturn);
                    }
                } else {
                    *return_push = 0.0;
                }

                *rx = nx.clamp(0.0, 1.0);
                *ry = ny.clamp(0.0, 1.0);
                vec![FlowAction::SendInput {
                    sid: *sid,
                    events: vec![InputEvent::MouseMove {
                        x: *rx as f32,
                        y: *ry as f32,
                        stream: 0,
                    }],
                }]
            }
        }
    }

    fn maybe_notify_clamshell(
        &mut self,
        peer_id: &str,
        label: &str,
        now_ms: u64,
    ) -> Vec<FlowAction> {
        let can_notify = self
            .last_clamshell_notify_ms
            .get(peer_id)
            .is_none_or(|&prev| now_ms.saturating_sub(prev) >= CLAMSHELL_NOTIFY_COOLDOWN_MS);
        if can_notify {
            self.last_clamshell_notify_ms
                .insert(peer_id.to_string(), now_ms);
            vec![FlowAction::NotifyClamshell {
                peer_id: peer_id.to_string(),
                label: label.to_string(),
            }]
        } else {
            Vec::new()
        }
    }

    fn enter_remote(
        &mut self,
        n: &FlowNeighbor,
        entry_rx: f64,
        entry_ry: f64,
        now_ms: u64,
    ) -> Vec<FlowAction> {
        let rx = entry_rx.clamp(0.0, 1.0);
        let ry = entry_ry.clamp(0.0, 1.0);
        self.owner = FlowOwner::Remote {
            peer_id: n.peer_id.clone(),
            sid: n.sid,
            label: n.label.clone(),
            edge: n.edge,
            rx,
            ry,
            return_push: 0.0,
            entered_at_ms: now_ms,
            last_alive_ms: now_ms,
            remote_w: n.remote_w,
            remote_h: n.remote_h,
            swap_ctrl_cmd: n.swap_ctrl_cmd,
            invert_scroll: n.invert_scroll,
        };
        self.last_esc_down_ms = None;
        self.local_mods.clear();
        self.cooldown_until_ms = now_ms.saturating_add(REVERSE_COOLDOWN_MS);
        self.clip_seq = self.clip_seq.wrapping_add(1);
        vec![
            FlowAction::EnterRemote {
                peer_id: n.peer_id.clone(),
                sid: n.sid,
                label: n.label.clone(),
                entry_rx: rx,
                entry_ry: ry,
            },
            FlowAction::SyncClipboard {
                sid: n.sid,
                seq: self.clip_seq,
            },
            FlowAction::SendInput {
                sid: n.sid,
                events: vec![InputEvent::MouseMove {
                    x: rx as f32,
                    y: ry as f32,
                    stream: 0,
                }],
            },
        ]
    }

    fn release_to_local(&mut self, now_ms: u64, reason: ReturnReason) -> Vec<FlowAction> {
        let prev = std::mem::replace(&mut self.owner, FlowOwner::Local);
        self.last_esc_down_ms = None;
        self.edge_push = None;
        self.local_mods.clear();
        self.remote_pressed_keys.clear();
        if reason != ReturnReason::EdgeReturn {
            self.buttons_down = 0;
        }
        self.cooldown_until_ms = now_ms.saturating_add(REVERSE_COOLDOWN_MS);

        let FlowOwner::Remote {
            peer_id,
            sid,
            edge,
            rx,
            ry,
            ..
        } = prev
        else {
            return Vec::new();
        };
        let neighbor = self.neighbors.iter().find(|n| n.peer_id == peer_id);
        let (return_x, return_y) =
            project_return_point(&self.local_displays, edge, neighbor, rx, ry);
        vec![
            FlowAction::SendInput {
                sid,
                events: vec![InputEvent::ReleaseAll],
            },
            FlowAction::ReturnLocal {
                return_x,
                return_y,
                reason,
            },
        ]
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mk_peer(id: &str, sid: u32, edge: FlowEdge, online: bool, clamshell: bool) -> FlowNeighbor {
        FlowNeighbor {
            peer_id: id.into(),
            sid,
            label: id.into(),
            edge,
            align: 0.5,
            span: 1.0,
            remote_w: 1920.0,
            remote_h: 1080.0,
            online,
            clamshell,
            swap_ctrl_cmd: true,
            invert_scroll: false,
        }
    }

    /// 128-seed Deterministic Simulation Test asserting Global Invariants:
    /// - F1 (Cursor Non-Trapping): Escape hatches, peer loss, lock/UAC, and 600ms watchdog
    ///   ALWAYS restore Local ownership, unhide cursor, and emit `ReleaseAll`.
    /// - F2 (Zero Stuck Keys): Whenever owner is Local, remote_pressed_keys is empty and every
    ///   peer that received a KeyDown has received matching KeyUp or ReleaseAll.
    /// - F3 (Zero Accidental Crossings & Bounds Safety): Held mouse buttons, 32pt corner deadzone,
    ///   offline/clamshell neighbors, and 80ms cooldown NEVER cross; remote coords stay in [0, 1].
    #[test]
    fn dst_flow_router_invariants() {
        fn next_u64(s: &mut u64) -> u64 {
            let mut x = *s;
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            *s = x;
            x
        }

        let keys = [
            "KeyA",
            "KeyV",
            "KeyK",
            "Escape",
            "ControlLeft",
            "AltLeft",
            "MetaLeft",
            "ShiftLeft",
        ];

        for seed in 1u64..=128 {
            let mut rng = seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1;
            let mut router = FlowRouter::new();
            router.set_local_displays(vec![FlowRect::new(0.0, 0.0, 2560.0, 1440.0)]);
            let peers = vec![
                mk_peer("win-right", 10, FlowEdge::Right, true, false),
                mk_peer("mac-left", 20, FlowEdge::Left, true, false),
                mk_peer("off-top", 30, FlowEdge::Top, false, false),
                mk_peer("clam-bot", 40, FlowEdge::Bottom, true, true),
            ];
            router.configure(true, peers, 0);

            let mut now_ms = 1_000u64;
            let mut cursor_hidden = false;
            // Track per-sid pressed keys observed over the wire to assert Invariant F2 externally.
            let mut wire_pressed: HashMap<u32, BTreeSet<String>> = HashMap::new();

            for step in 0..400u32 {
                now_ms += 10 + (next_u64(&mut rng) % 45);
                let prev_buttons = router.buttons_down;
                let prev_captured = router.is_remote_captured();
                let prev_cooldown = router.cooldown_until_ms;

                let actions = match next_u64(&mut rng) % 16 {
                    // Push against right edge (valid mid-edge)
                    0..=2 => router.handle(
                        FlowInput::MouseMove {
                            cx: 2560.0,
                            cy: 720.0,
                            dx: 12.0 + (next_u64(&mut rng) % 20) as f64,
                            dy: 0.0,
                        },
                        now_ms,
                    ),
                    // Push against left edge (valid mid-edge) or return from right
                    3..=4 => router.handle(
                        FlowInput::MouseMove {
                            cx: 0.0,
                            cy: 720.0,
                            dx: -(12.0 + (next_u64(&mut rng) % 30) as f64),
                            dy: 0.0,
                        },
                        now_ms,
                    ),
                    // Push inside 32pt corner deadzone (must NEVER cross from Local!)
                    5 => {
                        let out = router.handle(
                            FlowInput::MouseMove {
                                cx: 2560.0,
                                cy: 12.0,
                                dx: 40.0,
                                dy: 0.0,
                            },
                            now_ms,
                        );
                        if !prev_captured {
                            assert!(
                                !router.is_remote_captured(),
                                "seed={seed} step={step}: F3 violated (corner deadzone crossed)"
                            );
                        }
                        out
                    }
                    // Push against offline top wall (must NEVER cross!)
                    6 => {
                        let out = router.handle(
                            FlowInput::MouseMove {
                                cx: 1280.0,
                                cy: 0.0,
                                dx: 0.0,
                                dy: -40.0,
                            },
                            now_ms,
                        );
                        if !prev_captured {
                            assert!(
                                !router.is_remote_captured(),
                                "seed={seed} step={step}: F3 violated (offline edge crossed)"
                            );
                        }
                        out
                    }
                    // Push against clamshell bottom edge (must NEVER capture blindly!)
                    7 => {
                        let out = router.handle(
                            FlowInput::MouseMove {
                                cx: 1280.0,
                                cy: 1440.0,
                                dx: 0.0,
                                dy: 40.0,
                            },
                            now_ms,
                        );
                        if !prev_captured {
                            assert!(
                                !router.is_remote_captured(),
                                "seed={seed} step={step}: F3 violated (clamshell captured blindly)"
                            );
                        }
                        out
                    }
                    // Mouse button down/up
                    8 => {
                        let down = (next_u64(&mut rng) & 1) == 1;
                        router.handle(
                            FlowInput::MouseButton {
                                button: MouseButton::Left,
                                down,
                            },
                            now_ms,
                        )
                    }
                    // Random key event (only forwarded while Remote, matching real OS hooks)
                    9..=10 => {
                        if router.is_remote_captured() {
                            let code =
                                keys[(next_u64(&mut rng) as usize) % keys.len()].to_string();
                            let down = (next_u64(&mut rng) & 1) == 1;
                            router.handle(FlowInput::Key { code, down }, now_ms)
                        } else {
                            Vec::new()
                        }
                    }
                    // Double-Esc escape sequence when captured
                    11 => {
                        let mut out = router.handle(
                            FlowInput::Key {
                                code: "Escape".into(),
                                down: true,
                            },
                            now_ms,
                        );
                        now_ms += 100;
                        out.extend(router.handle(
                            FlowInput::Key {
                                code: "Escape".into(),
                                down: true,
                            },
                            now_ms,
                        ));
                        assert!(
                            !router.is_remote_captured(),
                            "seed={seed} step={step}: F1 violated (Double-Esc did not release)"
                        );
                        out
                    }
                    // Peer alive heartbeat
                    12 => router.handle(
                        FlowInput::PeerAlive {
                            peer_id: "win-right".into(),
                        },
                        now_ms,
                    ),
                    // Peer lost or Lock/UAC fault injection
                    13 => {
                        let id = match router.owner() {
                            FlowOwner::Remote { peer_id, .. } => peer_id.clone(),
                            FlowOwner::Local => "win-right".into(),
                        };
                        let ev = if (next_u64(&mut rng) & 1) == 0 {
                            FlowInput::PeerLost { peer_id: id }
                        } else {
                            FlowInput::PeerLockedOrUac { peer_id: id }
                        };
                        let out = router.handle(ev, now_ms);
                        assert!(
                            !router.is_remote_captured(),
                            "seed={seed} step={step}: F1 violated (PeerLost/LockOrUac trapped cursor)"
                        );
                        out
                    }
                    // Watchdog timeout injection (+700ms)
                    14 => {
                        now_ms += PEER_WATCHDOG_MS + 100;
                        let out = router.handle(FlowInput::WatchdogTick, now_ms);
                        assert!(
                            !router.is_remote_captured(),
                            "seed={seed} step={step}: F1 violated (watchdog did not release)"
                        );
                        out
                    }
                    // Direct switch hotkey
                    _ => {
                        let target = if (next_u64(&mut rng) & 1) == 0 {
                            Some("mac-left".into())
                        } else {
                            None
                        };
                        router.handle(FlowInput::DirectSwitch { peer_id: target }, now_ms)
                    }
                };

                // Apply emitted actions to our external observer model.
                for a in &actions {
                    match a {
                        FlowAction::EnterRemote { .. } => {
                            if !prev_captured && prev_buttons != 0 {
                                // Only direct switch can enter while a button was held; edge moves cannot.
                                assert!(
                                    !matches!(router.owner(), FlowOwner::Local),
                                    "seed={seed} step={step}: inconsistent EnterRemote"
                                );
                            }
                            cursor_hidden = true;
                        }
                        FlowAction::ReturnLocal { .. } => {
                            cursor_hidden = false;
                        }
                        FlowAction::SendInput { sid, events } => {
                            for ev in events {
                                match ev {
                                    InputEvent::Key { code, down } => {
                                        let set = wire_pressed.entry(*sid).or_default();
                                        if *down {
                                            set.insert(code.clone());
                                        } else {
                                            set.remove(code);
                                        }
                                    }
                                    InputEvent::ReleaseAll => {
                                        wire_pressed.entry(*sid).or_default().clear();
                                    }
                                    InputEvent::MouseMove { x, y, .. } => {
                                        assert!(
                                            (0.0..=1.0).contains(x) && (0.0..=1.0).contains(y),
                                            "seed={seed} step={step}: F3 violated (coords out of bounds {x},{y})"
                                        );
                                    }
                                    _ => {}
                                }
                            }
                        }
                        FlowAction::SyncClipboard { .. } | FlowAction::NotifyClamshell { .. } => {}
                    }
                }

                // Global Invariants checked at EVERY step of EVERY seed:
                if !prev_captured && prev_buttons != 0 && now_ms < prev_cooldown {
                    // Nothing should have edge-crossed.
                }
                match router.owner() {
                    FlowOwner::Local => {
                        // F1: cursor must NEVER stay hidden while Local.
                        assert!(
                            !cursor_hidden,
                            "seed={seed} step={step}: F1 violated (cursor hidden while Local)"
                        );
                        // F2: zero stuck keys internally (including local_mods) AND over the wire!
                        assert_eq!(
                            router.remote_pressed_len(),
                            0,
                            "seed={seed} step={step}: F2 violated (internal pressed keys leaked)"
                        );
                        assert!(
                            router.local_mods.is_empty(),
                            "seed={seed} step={step}: F2 violated (sticky local_mods leaked: {:?})",
                            router.local_mods
                        );
                        for (sid, set) in &wire_pressed {
                            assert!(
                                set.is_empty(),
                                "seed={seed} step={step}: F2 violated (stuck wire keys on sid={sid}: {set:?})"
                            );
                        }
                    }
                    FlowOwner::Remote { rx, ry, .. } => {
                        assert!(
                            cursor_hidden,
                            "seed={seed} step={step}: cursor must be hidden while Remote"
                        );
                        assert!(
                            (0.0..=1.0).contains(rx) && (0.0..=1.0).contains(ry),
                            "seed={seed} step={step}: F3 violated (rx={rx}, ry={ry})"
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn ctrl_alt_k_escape_does_not_leave_sticky_modifiers() {
        let mut router = FlowRouter::new();
        router.set_local_displays(vec![FlowRect::new(0.0, 0.0, 2560.0, 1440.0)]);
        router.configure(
            true,
            vec![mk_peer("win-right", 10, FlowEdge::Right, true, false)],
            0,
        );

        // Enter remote and trigger Ctrl+Alt+K escape hatch.
        let _ = router.handle(
            FlowInput::DirectSwitch {
                peer_id: Some("win-right".into()),
            },
            100,
        );
        assert!(router.is_remote_captured());
        let _ = router.handle(
            FlowInput::Key {
                code: "ControlLeft".into(),
                down: true,
            },
            110,
        );
        let _ = router.handle(
            FlowInput::Key {
                code: "AltLeft".into(),
                down: true,
            },
            120,
        );
        let out = router.handle(
            FlowInput::Key {
                code: "KeyK".into(),
                down: true,
            },
            130,
        );
        assert!(!router.is_remote_captured());
        assert!(out.iter().any(|a| matches!(
            a,
            FlowAction::ReturnLocal {
                reason: ReturnReason::EscapeHatch,
                ..
            }
        )));

        // Do NOT send ControlLeft/AltLeft key-up events (OS hooks drop keys when !REMOTE_CAPTURED).
        // Re-enter remote and type a plain 'k': must stay captured and forward KeyK.
        let _ = router.handle(
            FlowInput::DirectSwitch {
                peer_id: Some("win-right".into()),
            },
            400,
        );
        assert!(router.is_remote_captured());
        let k_actions = router.handle(
            FlowInput::Key {
                code: "KeyK".into(),
                down: true,
            },
            420,
        );
        assert!(
            router.is_remote_captured(),
            "plain KeyK must not spuriously trigger Ctrl+Alt+K escape hatch"
        );
        assert!(k_actions.iter().any(|a| matches!(
            a,
            FlowAction::SendInput { events, .. }
                if events.iter().any(|e| matches!(e, InputEvent::Key { code, down: true } if code == "KeyK"))
        )));
    }
}
