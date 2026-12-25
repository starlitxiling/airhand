//! macOS 单窗口会话输入注入：只向目标可见窗口注入键鼠与文本事件，拦截跨应用的桌面级逃逸快捷键。
//!
//! * 每次点击/滚轮/移动前实时执行 `Target::point` Z 序遮挡检查，防止点穿到上层其他程序；
//! * 维护已按下的键鼠状态：切换为非活跃、最小化、锁屏、断线或 `Drop` 时按“普通键 → 修饰键 → 鼠标键”顺序全部释放，绝不粘键；
//! * 所有合成 `CGEvent` 均携带 `AIRHAND_INJECTED_TAG` 并包裹 `idle::begin_synthetic()`。

use std::collections::HashSet;
use std::sync::Arc;
use std::time::{Duration, Instant};

use airhand_proto::session::{ApplicationState as State, DisplayInfo, InputEvent, MouseButton};
use objc2_core_foundation::{CFRetained, CGPoint};
use objc2_core_graphics::{
    CGEvent, CGEventField, CGEventFlags, CGEventSource, CGEventSourceStateID, CGEventTapLocation,
    CGEventType, CGMouseButton, CGScrollEventUnit,
};
use tracing::warn;

use super::mac_caps::{self, CapsTracker};
use super::mackeys;
use super::macos::{FLAG_CAPS, button_release_dwell, cg_button, modifier_flags, same_point};
use super::thread::Inject;
use crate::host::capture::window::{LogicalRect, ResolvedPoint, Target};
use crate::host::macos;

const UNITS_PER_PIXEL: f64 = 1.2;
const PIXELS_PER_LINE: f64 = 100.0 / 3.0;
const MULTI_CLICK_TIME: Duration = Duration::from_millis(500);
const MULTI_CLICK_DISTANCE: f64 = 5.0;
const TEXT_CHUNK: usize = 20;
const PERMISSION_CHECK: Duration = Duration::from_secs(10);
const ACTIVATE_SETTLE_STEP: Duration = Duration::from_millis(20);
const ACTIVATE_SETTLE_ATTEMPTS: usize = 12;

const VK_COMMAND_LEFT: u16 = 0x37;
const VK_COMMAND_RIGHT: u16 = 0x36;
const VK_OPTION_LEFT: u16 = 0x3A;
const VK_OPTION_RIGHT: u16 = 0x3D;
const VK_CONTROL_LEFT: u16 = 0x3B;
const VK_CONTROL_RIGHT: u16 = 0x3E;
const VK_CAPS_LOCK: u16 = 0x39;

struct Source(CFRetained<CGEventSource>);
unsafe impl Send for Source {}

struct Clicks {
    window_id: u32,
    button: MouseButton,
    at: Instant,
    pos: CGPoint,
    count: i64,
}

#[derive(Default)]
struct ClickTracker {
    last: Option<Clicks>,
}

impl ClickTracker {
    fn on_down(&mut self, now: Instant, window_id: u32, button: MouseButton, pos: CGPoint) -> i64 {
        let count = match &self.last {
            Some(c)
                if c.window_id == window_id
                    && c.button == button
                    && now.saturating_duration_since(c.at) <= MULTI_CLICK_TIME
                    && (c.pos.x - pos.x).abs() <= MULTI_CLICK_DISTANCE
                    && (c.pos.y - pos.y).abs() <= MULTI_CLICK_DISTANCE =>
            {
                c.count + 1
            }
            _ => 1,
        };
        self.last = Some(Clicks {
            window_id,
            button,
            at: now,
            pos,
            count,
        });
        count
    }

    fn on_up(&self, window_id: u32, button: MouseButton) -> i64 {
        self.last
            .as_ref()
            .filter(|c| c.window_id == window_id && c.button == button)
            .map_or(1, |c| c.count)
    }
}

const MIN_TAP_HOLD: Duration = Duration::from_millis(20);

#[cfg(test)]
fn remaining_tap_dwell(pressed_at: Option<Instant>, now: Instant) -> Duration {
    button_release_dwell(pressed_at, None, MIN_TAP_HOLD, now)
}

fn remaining_release_dwell(
    pressed_at: Option<Instant>,
    last_drag_at: Option<Instant>,
    now: Instant,
) -> Duration {
    button_release_dwell(pressed_at, last_drag_at, MIN_TAP_HOLD, now)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum Control {
    Key(u16),
    Button(MouseButton),
}

/// 已按下键鼠控制项集合（与 CGEvent 解耦以便单测验证释放顺序与粘键防护）。
#[derive(Default)]
struct HeldControls {
    controls: HashSet<Control>,
}

impl HeldControls {
    fn press(&mut self, control: Control) -> bool {
        self.controls.insert(control)
    }

    fn release(&mut self, control: Control) -> bool {
        self.controls.remove(&control)
    }

    #[cfg(test)]
    fn contains_key(&self, kc: u16) -> bool {
        self.controls.contains(&Control::Key(kc))
    }

    fn contains_button(&self, b: MouseButton) -> bool {
        self.controls.contains(&Control::Button(b))
    }

    fn any_button(&self) -> Option<MouseButton> {
        self.controls.iter().find_map(|c| match *c {
            Control::Button(b) => Some(b),
            Control::Key(_) => None,
        })
    }

    fn modifier_flags(&self) -> u64 {
        self.controls
            .iter()
            .filter_map(|c| match *c {
                Control::Key(kc) => mackeys::modifier(kc),
                Control::Button(_) => None,
            })
            .fold(0u64, |acc, (m, right)| acc | modifier_flags(m, right))
    }

    /// 取出全部需要释放的键鼠控制项，按“普通键 → 修饰键 → 鼠标键”顺序排列，避免释放期间触发误快捷键或粘键。
    fn drain_release_order(&mut self) -> Vec<Control> {
        let mut keys = Vec::new();
        let mut buttons = Vec::new();
        for c in self.controls.drain() {
            match c {
                Control::Key(VK_CAPS_LOCK) => {}
                Control::Key(kc) => keys.push(kc),
                Control::Button(b) => buttons.push(b),
            }
        }
        keys.sort_by_key(|&k| (mackeys::modifier(k).is_some(), k));
        let mut out = Vec::with_capacity(keys.len() + buttons.len());
        out.extend(keys.into_iter().map(Control::Key));
        out.extend(buttons.into_iter().map(Control::Button));
        out
    }

    #[cfg(test)]
    fn is_empty(&self) -> bool {
        self.controls.is_empty()
    }
}

/// 拦截会逃逸出目标单窗口的 macOS 桌面级/系统级快捷键，同时放行标准应用内快捷键
/// （如 `Cmd+C/V/X/Z/A/S/F/T/W/N`）。
fn is_blocked_shortcut(code: &str, held_keys: &HashSet<u16>) -> bool {
    let cmd = held_keys.contains(&VK_COMMAND_LEFT) || held_keys.contains(&VK_COMMAND_RIGHT);
    let opt = held_keys.contains(&VK_OPTION_LEFT) || held_keys.contains(&VK_OPTION_RIGHT);
    let ctrl = held_keys.contains(&VK_CONTROL_LEFT) || held_keys.contains(&VK_CONTROL_RIGHT);

    matches!(
        code,
        "Sleep" | "Power" | "Eject" | "WakeUp" | "PrintScreen"
    ) || code.starts_with("Audio")
        || code.starts_with("Media")
        || code.starts_with("Launch")
        || code.starts_with("Brightness")
        || (cmd && matches!(code, "Tab" | "Space" | "KeyH"))
        || (cmd && opt && code == "Escape")
        || (cmd && ctrl && code == "KeyQ")
        || (ctrl && matches!(code, "ArrowUp" | "ArrowDown" | "ArrowLeft" | "ArrowRight"))
}

/// macOS 支持光标悬停在非前台可见窗口上直接滚轮滚动；仅对 `Active` 与 `Inactive` 放行，
/// 实际发送前仍由 `move_to_target()` 执行实时 Z 序遮挡校验。
fn allows_wheel_in_state(state: State) -> bool {
    matches!(state, State::Active | State::Inactive)
}

/// 通用激活生效等待轮询：先触发 `activate()`，再最多轮询 `attempts` 次直到 `is_settled()` 为真。
fn settle_after_activate(
    attempts: usize,
    step: Duration,
    mut activate: impl FnMut(),
    mut is_settled: impl FnMut() -> bool,
) -> bool {
    activate();
    for i in 0..attempts {
        if is_settled() {
            return true;
        }
        if i + 1 < attempts && !step.is_zero() {
            std::thread::sleep(step);
        }
    }
    is_settled()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum InactiveAction {
    /// 目标处于 Active：直接处理事件。
    Proceed,
    /// 目标处于 Inactive，且当前为键按下或非空文本输入：暂不释放已按下的修饰键，
    /// 先尝试激活目标窗口；仅当激活失败时再释放控制项并丢弃该事件。
    ActivateKeepingHeld,
    /// 目标处于 Inactive，其余事件按既有策略先释放已按下的键鼠控制项。
    ReleaseThenProceed,
    /// 目标处于非交互终态（Minimized / Locked / Closed / Failed）：释放全部状态并丢弃。
    ReleaseAllAndDrop,
}

fn classify_inactive_action(state: State, event: &InputEvent) -> InactiveAction {
    if !matches!(state, State::Active | State::Inactive) {
        return InactiveAction::ReleaseAllAndDrop;
    }
    if state == State::Active {
        return InactiveAction::Proceed;
    }
    match event {
        InputEvent::Key { down: true, .. } => InactiveAction::ActivateKeepingHeld,
        InputEvent::Text { text } if !text.is_empty() => InactiveAction::ActivateKeepingHeld,
        // 瞬时 Inactive 期间的触控板微动或滚轮不应清空已按下的修饰键，避免打断 Cmd+V 等组合键。
        InputEvent::MouseMove { .. } | InputEvent::Wheel { .. } => InactiveAction::Proceed,
        _ => InactiveAction::ReleaseThenProceed,
    }
}

/// 键盘/文本事件到达时的窗口激活策略：
/// * 已处于 `Active` 直接放行（不重复触发 `activate`）；
/// * 处于 `Inactive` 且允许激活（有效键按下或非空文本）时尝试激活并等待目标变为 `Active`；
/// * 若激活后仍未成为 `Active`（如目标被阻塞或用户切往其他应用），返回 `false` 拒绝投递，绝不泄漏按键到其他前台程序；
/// * 按键抬起（`allow_activate == false`）在 `Inactive` 下不触发激活。
fn ensure_active_for_keyboard(
    state: State,
    allow_activate: bool,
    mut activate_and_settle: impl FnMut() -> bool,
) -> bool {
    match state {
        State::Active => true,
        State::Inactive if allow_activate => activate_and_settle(),
        _ => false,
    }
}

pub(crate) struct WindowInput {
    target: Arc<Target>,
    source: Option<Source>,
    held: HeldControls,
    caps: CapsTracker,
    position: Option<(f32, f32)>,
    last_point: Option<CGPoint>,
    drag_origin: Option<LogicalRect>,
    clicks: ClickTracker,
    button_down_at: std::collections::HashMap<MouseButton, Instant>,
    last_drag_at: Option<Instant>,
    pressed_window_id: Option<u32>,
    wheel: (f64, f64),
    permission_checked: Option<Instant>,
    warned: bool,
}

impl WindowInput {
    pub(crate) fn new(target: Arc<Target>) -> Self {
        Self {
            target,
            source: None,
            held: HeldControls::default(),
            caps: CapsTracker::default(),
            position: None,
            last_point: None,
            drag_origin: None,
            clicks: ClickTracker::default(),
            button_down_at: std::collections::HashMap::new(),
            last_drag_at: None,
            pressed_window_id: None,
            wheel: (0.0, 0.0),
            permission_checked: None,
            warned: false,
        }
    }

    fn check_permission(&mut self) {
        if self
            .permission_checked
            .is_some_and(|t| t.elapsed() < PERMISSION_CHECK)
        {
            return;
        }
        self.permission_checked = Some(Instant::now());
        let allowed = macos::input_allowed();
        if !allowed && !self.warned {
            warn!(
                "the Accessibility permission isn't granted, window input is ignored (System Settings → Privacy & Security → Accessibility)"
            );
        }
        self.warned = !allowed;
    }

    fn source(&mut self) -> Option<CFRetained<CGEventSource>> {
        if self.source.is_none() {
            let s = CGEventSource::new(CGEventSourceStateID::CombinedSessionState)?;
            CGEventSource::set_local_events_suppression_interval(Some(&s), 0.0);
            CGEventSource::set_pixels_per_line(Some(&s), PIXELS_PER_LINE);
            self.source = Some(Source(s));
        }
        self.source.as_ref().map(|s| s.0.clone())
    }

    fn flags(&self) -> u64 {
        let mut f = self.held.modifier_flags();
        if mac_caps::is_system_caps_lock_on() {
            f |= FLAG_CAPS;
        }
        f
    }

    fn post(&self, ev: &CGEvent, flags: u64) {
        let _synth = crate::host::automation::idle::begin_synthetic();
        CGEvent::set_integer_value_field(
            Some(ev),
            CGEventField::EventSourceUserData,
            crate::host::privacy::macos::AIRHAND_INJECTED_TAG,
        );
        CGEvent::set_flags(Some(ev), CGEventFlags(flags));
        CGEvent::post(CGEventTapLocation::HIDEventTap, Some(ev));
    }

    fn held_key_set(&self) -> HashSet<u16> {
        self.held
            .controls
            .iter()
            .filter_map(|c| match *c {
                Control::Key(kc) => Some(kc),
                Control::Button(_) => None,
            })
            .collect()
    }

    fn cursor_point(&self) -> CGPoint {
        self.last_point.unwrap_or_else(|| {
            CGEvent::new(None)
                .map(|e| CGEvent::location(Some(&e)))
                .unwrap_or(CGPoint::new(0.0, 0.0))
        })
    }

    /// 校验当前归一化坐标是否落在未被遮挡的目标合成窗口组内，并将光标移至该点（按住鼠标键时发送 Dragged）。
    /// * `live == true`：强制走实时未缓存 AppKit 命中测试（仅用于实际点击按下）；
    /// * 拖拽中（`dragging == true`）：直接按按下时捕获的 `drag_origin`（`capture_rect`）换算坐标（0 主线程派发、0 AX IPC）。
    fn move_to_target(&mut self, dragging: bool, live: bool) -> Option<ResolvedPoint> {
        let (x, y) = self.position?;
        let resolved = if dragging {
            let (point, capture_rect) = self.target.drag_point(x, y, self.drag_origin)?;
            ResolvedPoint {
                point,
                capture_rect,
                window: self.target.window,
            }
        } else if live {
            self.target.point(x, y, None)?
        } else {
            self.target.point_fast(x, y)?
        };
        if dragging && self.last_point.is_some_and(|prev| same_point(prev, resolved.point)) {
            return Some(resolved);
        }
        let prev = self.cursor_point();
        self.last_point = Some(resolved.point);
        let (dx, dy) = (
            (resolved.point.x - prev.x).round() as i64,
            (resolved.point.y - prev.y).round() as i64,
        );
        self.post_move(resolved.point, dx, dy);
        Some(resolved)
    }

    fn post_move(&mut self, p: CGPoint, dx: i64, dy: i64) {
        let is_drag = self.held.any_button().is_some();
        let (ty, button) = if self.held.contains_button(MouseButton::Left) {
            (CGEventType::LeftMouseDragged, CGMouseButton::Left)
        } else if self.held.contains_button(MouseButton::Right) {
            (CGEventType::RightMouseDragged, CGMouseButton::Right)
        } else if let Some(b) = self.held.any_button() {
            (CGEventType::OtherMouseDragged, cg_button(b))
        } else {
            (CGEventType::MouseMoved, CGMouseButton::Left)
        };
        let flags = self.flags();
        let src = self.source();
        let Some(ev) = CGEvent::new_mouse_event(src.as_deref(), ty, p, button) else {
            return;
        };
        CGEvent::set_integer_value_field(Some(&ev), CGEventField::MouseEventDeltaX, dx);
        CGEvent::set_integer_value_field(Some(&ev), CGEventField::MouseEventDeltaY, dy);
        self.post(&ev, flags);
        if is_drag {
            self.last_drag_at = Some(Instant::now());
        }
    }

    fn post_mouse_button(
        &mut self,
        b: MouseButton,
        down: bool,
        p: CGPoint,
        clicked_wid: Option<u32>,
    ) {
        let now = Instant::now();
        let wid = if down {
            let active = clicked_wid.unwrap_or_else(|| self.target.window.id());
            self.pressed_window_id = Some(active);
            self.button_down_at.insert(b, now);
            active
        } else {
            let pressed_at = self.button_down_at.remove(&b);
            let drag_at = if self.held.any_button().is_none() {
                self.last_drag_at.take()
            } else {
                self.last_drag_at
            };
            let dwell = remaining_release_dwell(pressed_at, drag_at, now);
            if !dwell.is_zero() {
                std::thread::sleep(dwell);
            }
            self.pressed_window_id
                .unwrap_or_else(|| self.target.window.id())
        };
        let count = if down {
            self.clicks.on_down(now, wid, b, p)
        } else {
            self.clicks.on_up(wid, b)
        };
        let ty = match (b, down) {
            (MouseButton::Left, true) => CGEventType::LeftMouseDown,
            (MouseButton::Left, false) => CGEventType::LeftMouseUp,
            (MouseButton::Right, true) => CGEventType::RightMouseDown,
            (MouseButton::Right, false) => CGEventType::RightMouseUp,
            (_, true) => CGEventType::OtherMouseDown,
            (_, false) => CGEventType::OtherMouseUp,
        };
        let flags = self.flags();
        let src = self.source();
        let button = cg_button(b);
        let Some(ev) = CGEvent::new_mouse_event(src.as_deref(), ty, p, button) else {
            return;
        };
        CGEvent::set_integer_value_field(Some(&ev), CGEventField::MouseEventClickState, count);
        CGEvent::set_integer_value_field(
            Some(&ev),
            CGEventField::MouseEventButtonNumber,
            button.0 as i64,
        );
        self.post(&ev, flags);
    }

    fn post_wheel(&mut self, dx: f64, dy: f64) {
        let acc = |a: f64, d: f64| if a * d < 0.0 { d } else { a + d };
        self.wheel.0 = acc(self.wheel.0, dx / UNITS_PER_PIXEL);
        self.wheel.1 = acc(self.wheel.1, dy / UNITS_PER_PIXEL);
        let (px, py) = (self.wheel.0.trunc(), self.wheel.1.trunc());
        if px == 0.0 && py == 0.0 {
            return;
        }
        self.wheel.0 -= px;
        self.wheel.1 -= py;
        let flags = self.flags();
        let src = self.source();
        let Some(ev) = CGEvent::new_scroll_wheel_event2(
            src.as_deref(),
            CGScrollEventUnit::Pixel,
            2,
            py as i32,
            -px as i32,
            0,
        ) else {
            return;
        };
        self.post(&ev, flags);
    }

    fn post_key(&mut self, kc: u16, down: bool, repeat: bool) {
        let flags = self.flags() | mackeys::extra_flags(kc);
        let src = self.source();
        let Some(ev) = CGEvent::new_keyboard_event(src.as_deref(), kc, down) else {
            return;
        };
        if repeat {
            CGEvent::set_integer_value_field(Some(&ev), CGEventField::KeyboardEventAutorepeat, 1);
        }
        self.post(&ev, flags);
    }

    fn type_text(&mut self, text: &str) {
        let mut chunk: Vec<u16> = Vec::with_capacity(TEXT_CHUNK + 1);
        for ch in text.chars() {
            let special = match ch {
                '\r' | '\n' => Some(0x24u16), // Return
                '\t' => Some(0x30),           // Tab
                c if c.is_control() => continue,
                _ => None,
            };
            if let Some(kc) = special {
                self.post_unicode(&chunk);
                chunk.clear();
                self.tap_key(kc);
                continue;
            }
            let mut buf = [0u16; 2];
            let units = ch.encode_utf16(&mut buf);
            if chunk.len() + units.len() > TEXT_CHUNK {
                self.post_unicode(&chunk);
                chunk.clear();
            }
            chunk.extend_from_slice(units);
        }
        self.post_unicode(&chunk);
    }

    fn tap_key(&mut self, kc: u16) {
        let src = self.source();
        for down in [true, false] {
            if let Some(ev) = CGEvent::new_keyboard_event(src.as_deref(), kc, down) {
                self.post(&ev, 0);
            }
        }
    }

    fn post_unicode(&mut self, units: &[u16]) {
        if units.is_empty() {
            return;
        }
        let src = self.source();
        for (i, down) in [true, false].into_iter().enumerate() {
            if i == 1 {
                std::thread::sleep(Duration::from_millis(18));
            }
            if let Some(ev) = CGEvent::new_keyboard_event(src.as_deref(), 0, down) {
                unsafe {
                    CGEvent::keyboard_set_unicode_string(
                        Some(&ev),
                        units.len() as _,
                        units.as_ptr(),
                    )
                };
                self.post(&ev, 0);
            }
        }
    }

    fn release_controls(&mut self) {
        self.drag_origin = None;
        self.button_down_at.clear();
        self.last_drag_at = None;
        self.pressed_window_id = None;
        self.caps.reset();
        let to_release = self.held.drain_release_order();
        let p = self.cursor_point();
        for control in to_release {
            match control {
                Control::Key(kc) => self.post_key(kc, false, false),
                Control::Button(b) => self.post_mouse_button(b, false, p, None),
            }
        }
    }

    fn activate_and_settle(&self) {
        let Some((x, y)) = self.position else {
            self.target.activate();
            return;
        };
        // macOS 的 AXFrontmost + AXRaise + activate 经 WindowServer 异步生效，
        // 传入当前点击坐标使点击 `图片查看器` 时聚焦 `图片查看器`、点击裸露主窗时聚焦主窗，不强行覆盖彼此 Z 序。
        let _ = settle_after_activate(
            ACTIVATE_SETTLE_ATTEMPTS,
            ACTIVATE_SETTLE_STEP,
            || self.target.activate_at(Some((x, y))),
            || self.target.state() == State::Active && self.target.point(x, y, None).is_some(),
        );
    }

    fn activate_and_settle_for_keyboard(&self) -> bool {
        // 键盘输入不依赖鼠标坐标，只要目标窗口成为前台 Active 即可安全投递按键，绝不泄漏到其他应用。
        settle_after_activate(
            ACTIVATE_SETTLE_ATTEMPTS,
            ACTIVATE_SETTLE_STEP,
            || self.target.activate(),
            || self.target.state() == State::Active,
        )
    }

    fn event(&mut self, event: &InputEvent) {
        if matches!(event, InputEvent::ReleaseAll) || !self.target.ready() {
            self.release_all();
            return;
        }
        let is_button_down = matches!(
            event,
            InputEvent::MouseButton { button, down: true } if button.is_known()
        );
        let state = if is_button_down {
            // 每次实际点击按下都必须失效快照并执行实时未缓存检查，确保防点穿安全。
            self.target.invalidate_cache();
            self.target.state()
        } else {
            self.target.state_cached()
        };
        match classify_inactive_action(state, event) {
            InactiveAction::ReleaseAllAndDrop => {
                self.release_all();
                return;
            }
            InactiveAction::ReleaseThenProceed => {
                self.release_controls();
            }
            InactiveAction::ActivateKeepingHeld | InactiveAction::Proceed => {}
        }
        match event {
            InputEvent::MouseMove { stream: 0, x, y, .. } => {
                self.position = Some((*x, *y));
                if state == State::Active {
                    let dragging = self.held.any_button().is_some();
                    let _ = self.move_to_target(dragging, false);
                }
            }
            InputEvent::MouseButton { button, down } if button.is_known() => {
                if *down {
                    if state == State::Inactive {
                        self.activate_and_settle();
                    } else if state == State::Active {
                        self.target.raise_above_session_peers();
                    }
                    let Some(resolved) = self.move_to_target(false, true) else {
                        return;
                    };
                    self.target.focus_clicked_window(resolved.window);
                    self.drag_origin.get_or_insert(resolved.capture_rect);
                    self.target.arm_pointer_interaction(resolved.point);
                    self.held.press(Control::Button(*button));
                    self.post_mouse_button(
                        *button,
                        true,
                        resolved.point,
                        Some(resolved.window.id()),
                    );
                } else if self.held.release(Control::Button(*button)) {
                    let pt = self
                        .position
                        .and_then(|(x, y)| {
                            self.target
                                .drag_point(x, y, self.drag_origin)
                                .map(|p| p.0)
                        })
                        .unwrap_or_else(|| self.cursor_point());
                    let up_wid = self.pressed_window_id;
                    if self.held.any_button().is_none() {
                        self.drag_origin = None;
                        self.pressed_window_id = None;
                    }
                    self.last_point = Some(pt);
                    self.post_mouse_button(*button, false, pt, up_wid);
                    self.target.extend_child_interaction();
                }
            }
            InputEvent::Wheel { dx, dy } if allows_wheel_in_state(state) => {
                if state == State::Active {
                    self.target.raise_above_session_peers();
                }
                if self.move_to_target(false, false).is_some() {
                    self.post_wheel(*dx as f64, *dy as f64);
                }
            }
            InputEvent::Key { code, down } => {
                let Some(kc) = mackeys::lookup(code) else {
                    return;
                };
                if *down && is_blocked_shortcut(code, &self.held_key_set()) {
                    return;
                }
                if !ensure_active_for_keyboard(state, *down, || {
                    self.activate_and_settle_for_keyboard()
                }) {
                    if state == State::Inactive && *down {
                        self.release_controls();
                    }
                    return;
                }
                if *down {
                    let expect_ime =
                        code.starts_with("Key") || code == "Space" || kc == VK_CAPS_LOCK;
                    let allow_child = mackeys::modifier(kc).is_none() && code != "Escape";
                    if expect_ime || allow_child {
                        self.target.arm_key_interaction(expect_ime, allow_child);
                    }
                }
                if kc == VK_CAPS_LOCK {
                    let now = Instant::now();
                    let action = if *down {
                        let repeat = !self.held.press(Control::Key(kc));
                        self.caps.on_down(now, repeat)
                    } else {
                        self.held.release(Control::Key(kc));
                        self.caps.on_up(now)
                    };
                    mac_caps::execute(action);
                    return;
                }
                let repeat = if *down {
                    !self.held.press(Control::Key(kc))
                } else if self.held.release(Control::Key(kc)) {
                    false
                } else {
                    return;
                };
                self.post_key(kc, *down, repeat);
            }
            InputEvent::Text { text } => {
                if text.is_empty() {
                    return;
                }
                if !ensure_active_for_keyboard(state, true, || {
                    self.activate_and_settle_for_keyboard()
                }) {
                    if state == State::Inactive {
                        self.release_controls();
                    }
                    return;
                }
                self.target.arm_key_interaction(false, true);
                self.type_text(text);
            }
            // 不转发相对鼠标、压感笔、手柄、系统操作等桌面级输入。
            _ => {}
        }
    }
}

impl Inject for WindowInput {
    fn handle(&mut self, events: &[InputEvent], _: &DisplayInfo) {
        self.check_permission();
        for event in events {
            self.event(event);
        }
    }

    fn release_all(&mut self) {
        self.release_controls();
        self.position = None;
        self.last_point = None;
        self.wheel = (0.0, 0.0);
    }
}

impl Drop for WindowInput {
    fn drop(&mut self) {
        self.release_all();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shortcut_filter_blocks_global_escapes_and_allows_in_app_shortcuts() {
        let cmd_only = HashSet::from([VK_COMMAND_LEFT]);
        let cmd_right = HashSet::from([VK_COMMAND_RIGHT]);
        let cmd_opt = HashSet::from([VK_COMMAND_LEFT, VK_OPTION_LEFT]);
        let cmd_ctrl = HashSet::from([VK_COMMAND_LEFT, VK_CONTROL_LEFT]);
        let ctrl_only = HashSet::from([VK_CONTROL_LEFT]);
        let empty = HashSet::new();

        // Standard in-app Cmd shortcuts MUST be allowed
        for code in [
            "KeyC", "KeyV", "KeyX", "KeyZ", "KeyA", "KeyS", "KeyF", "KeyT", "KeyW", "KeyN",
        ] {
            assert!(
                !is_blocked_shortcut(code, &cmd_only),
                "Cmd+{code} should be allowed"
            );
            assert!(
                !is_blocked_shortcut(code, &cmd_right),
                "RightCmd+{code} should be allowed"
            );
        }

        // Plain keys without Cmd/Ctrl modifiers must be allowed
        for code in ["Tab", "Space", "KeyH", "Escape", "KeyQ"] {
            assert!(
                !is_blocked_shortcut(code, &empty),
                "plain {code} should be allowed"
            );
        }

        // Desktop / system escape shortcuts MUST be blocked
        assert!(is_blocked_shortcut("Tab", &cmd_only));
        assert!(is_blocked_shortcut("Tab", &HashSet::from([VK_COMMAND_LEFT, 0x38]))); // Cmd+Shift+Tab
        assert!(is_blocked_shortcut("Space", &cmd_only));
        assert!(is_blocked_shortcut("KeyH", &cmd_only));
        assert!(is_blocked_shortcut("KeyH", &cmd_opt)); // Cmd+Opt+H Hide Others
        assert!(is_blocked_shortcut("Escape", &cmd_opt));
        assert!(is_blocked_shortcut("KeyQ", &cmd_ctrl));
        for arrow in ["ArrowUp", "ArrowDown", "ArrowLeft", "ArrowRight"] {
            assert!(
                is_blocked_shortcut(arrow, &ctrl_only),
                "Ctrl+{arrow} Mission Control/Spaces should be blocked"
            );
            // Plain arrows without Ctrl are allowed
            assert!(!is_blocked_shortcut(arrow, &empty));
        }

        // Media / power / sleep keys blocked regardless of modifiers
        for code in [
            "Sleep",
            "Power",
            "AudioVolumeUp",
            "AudioVolumeMute",
            "MediaPlayPause",
            "LaunchApp1",
            "BrightnessUp",
            "PrintScreen",
        ] {
            assert!(
                is_blocked_shortcut(code, &empty),
                "{code} should be blocked"
            );
        }
    }

    #[test]
    fn held_controls_release_regular_keys_before_modifiers_and_buttons() {
        let mut held = HeldControls::default();
        assert!(held.press(Control::Key(VK_COMMAND_LEFT)));
        assert!(held.press(Control::Key(0x38))); // ShiftLeft
        assert!(held.press(Control::Key(0x08))); // KeyC
        assert!(held.press(Control::Key(VK_CAPS_LOCK)));
        assert!(held.press(Control::Button(MouseButton::Left)));
        assert!(held.contains_key(VK_COMMAND_LEFT));
        assert!(held.contains_button(MouseButton::Left));
        assert_ne!(held.modifier_flags(), 0);

        let order = held.drain_release_order();
        assert!(held.is_empty());
        assert_eq!(held.modifier_flags(), 0);
        // CapsLock is never synthesized as a key-up; regular KeyC must precede modifiers; mouse button last.
        assert_eq!(
            order,
            vec![
                Control::Key(0x08),
                Control::Key(VK_COMMAND_LEFT),
                Control::Key(0x38),
                Control::Button(MouseButton::Left),
            ]
        );
    }

    #[test]
    fn unready_target_releases_all_without_injecting() {
        let target = Target::new(crate::host::capture::window::Window::from_parts(999_999, 999_999), 1);
        assert!(!target.ready());
        let mut input = WindowInput::new(target);
        input.position = Some((0.5, 0.5));
        input.wheel = (1.5, 2.5);
        input.event(&InputEvent::MouseMove {
            stream: 0,
            x: 0.25,
            y: 0.25,
            window_id: None,
        });
        assert!(input.position.is_none());
        assert_eq!(input.wheel, (0.0, 0.0));
        assert!(input.held.is_empty());
    }

    #[test]
    fn activate_settle_budget_and_unfocused_wheel_policy() {
        assert_eq!(ACTIVATE_SETTLE_ATTEMPTS, 12);
        assert_eq!(ACTIVATE_SETTLE_STEP, Duration::from_millis(20));
        assert!(allows_wheel_in_state(State::Active));
        assert!(allows_wheel_in_state(State::Inactive));
        assert!(!allows_wheel_in_state(State::Minimized));
        assert!(!allows_wheel_in_state(State::Locked));
        assert!(!allows_wheel_in_state(State::Closed));
    }

    #[test]
    fn keyboard_activation_settles_inactive_target_without_leaking_when_unsettled() {
        // 1. Already Active -> allowed immediately without calling activate()
        let mut activate_calls = 0usize;
        assert!(ensure_active_for_keyboard(State::Active, true, || {
            activate_calls += 1;
            true
        }));
        assert_eq!(activate_calls, 0);

        // 2. Inactive + key-down/Text -> activates and settles to Active on 3rd poll -> allowed!
        let mut polls = 0usize;
        let settled = ensure_active_for_keyboard(State::Inactive, true, || {
            settle_after_activate(
                ACTIVATE_SETTLE_ATTEMPTS,
                Duration::ZERO,
                || activate_calls += 1,
                || {
                    polls += 1;
                    polls >= 3
                },
            )
        });
        assert!(settled);
        assert_eq!(activate_calls, 1);
        assert_eq!(polls, 3);

        // 3. Inactive + key-down/Text where target NEVER becomes Active -> refused (never leaks keys to foreign app!)
        let mut fail_polls = 0usize;
        let not_settled = ensure_active_for_keyboard(State::Inactive, true, || {
            settle_after_activate(
                4,
                Duration::ZERO,
                || activate_calls += 1,
                || {
                    fail_polls += 1;
                    false
                },
            )
        });
        assert!(!not_settled);
        assert_eq!(activate_calls, 2);
        assert_eq!(fail_polls, 5); // 4 loop checks + final check

        // 4. Inactive + key-up (allow_activate == false) -> does NOT activate and returns false
        assert!(!ensure_active_for_keyboard(State::Inactive, false, || {
            activate_calls += 1;
            true
        }));
        assert_eq!(activate_calls, 2);

        // 5. Minimized / Locked / Closed -> never activates
        for st in [State::Minimized, State::Locked, State::Closed] {
            assert!(!ensure_active_for_keyboard(st, true, || {
                activate_calls += 1;
                true
            }));
        }
        assert_eq!(activate_calls, 2);
    }

    #[test]
    fn cmd_v_chord_preserves_command_modifier_across_transient_inactive_state() {
        let cmd_flag = {
            let (m, right) = mackeys::modifier(VK_COMMAND_LEFT).unwrap();
            modifier_flags(m, right)
        };
        let mut held = HeldControls::default();
        // Step 1: MetaLeft down while Active -> Command modifier held.
        assert!(held.press(Control::Key(VK_COMMAND_LEFT)));
        assert_ne!(held.modifier_flags() & cmd_flag, 0);

        // Intervening 1px trackpad MouseMove / Wheel jitter while Inactive MUST NOT release MetaLeft!
        for jitter in [
            InputEvent::MouseMove {
                stream: 0,
                x: 0.501,
                y: 0.501,
                window_id: None,
            },
            InputEvent::Wheel { dx: 0, dy: 1 },
        ] {
            assert_eq!(
                classify_inactive_action(State::Inactive, &jitter),
                InactiveAction::Proceed
            );
        }
        assert!(held.contains_key(VK_COMMAND_LEFT));

        // Step 2: KeyV down arrives while target momentarily flickered to Inactive.
        let key_v_down = InputEvent::Key {
            code: "KeyV".into(),
            down: true,
        };
        assert_eq!(
            classify_inactive_action(State::Inactive, &key_v_down),
            InactiveAction::ActivateKeepingHeld
        );

        // Non-empty Text also keeps modifiers pending activation; key-up & terminal states release.
        assert_eq!(
            classify_inactive_action(
                State::Inactive,
                &InputEvent::Text {
                    text: "hi".into(),
                }
            ),
            InactiveAction::ActivateKeepingHeld
        );
        assert_eq!(
            classify_inactive_action(
                State::Inactive,
                &InputEvent::Key {
                    code: "KeyV".into(),
                    down: false,
                }
            ),
            InactiveAction::ReleaseThenProceed
        );
        assert_eq!(
            classify_inactive_action(State::Minimized, &key_v_down),
            InactiveAction::ReleaseAllAndDrop
        );

        // Step 3: Activation settles to Active -> held MetaLeft was NOT drained, so KeyV keeps Command flag!
        let mut released_on_failure = false;
        let activated = ensure_active_for_keyboard(State::Inactive, true, || true);
        if !activated {
            released_on_failure = true;
            let _ = held.drain_release_order();
        }
        assert!(activated);
        assert!(!released_on_failure);
        assert!(held.contains_key(VK_COMMAND_LEFT));
        assert_ne!(
            held.modifier_flags() & cmd_flag,
            0,
            "KeyV must carry Command modifier instead of typing literal 'v'"
        );

        // Step 4: If activation FAILS, held modifiers MUST be released immediately to avoid sticky keys.
        let failed = ensure_active_for_keyboard(State::Inactive, true, || false);
        assert!(!failed);
        let drained = held.drain_release_order();
        assert_eq!(drained, vec![Control::Key(VK_COMMAND_LEFT)]);
        assert!(held.is_empty());
    }

    #[test]
    fn click_tracker_increments_double_click_and_resets_across_child_window_switch() {
        let t0 = Instant::now();
        let pt = CGPoint::new(520.0, 640.0);
        let mut tracker = ClickTracker::default();

        // Double-click on parent chat window (wid = 37875) yields clickState 1 then 2.
        assert_eq!(tracker.on_down(t0, 37875, MouseButton::Left, pt), 1);
        assert_eq!(tracker.on_up(37875, MouseButton::Left), 1);
        assert_eq!(
            tracker.on_down(
                t0 + Duration::from_millis(140),
                37875,
                MouseButton::Left,
                CGPoint::new(522.0, 641.5),
            ),
            2
        );
        assert_eq!(tracker.on_up(37875, MouseButton::Left), 2);

        // Child viewer window (wid = 48777) opens at overlapping screen coordinates within 500ms:
        // first click inside the viewer MUST reset to clickState = 1 rather than bleeding 3!
        assert_eq!(
            tracker.on_down(
                t0 + Duration::from_millis(260),
                48777,
                MouseButton::Left,
                pt,
            ),
            1
        );
        assert_eq!(tracker.on_up(48777, MouseButton::Left), 1);
    }

    #[test]
    fn tap_to_click_dwell_pads_instantaneous_release_without_delaying_held_clicks() {
        let t0 = Instant::now();
        assert_eq!(
            remaining_tap_dwell(Some(t0), t0 + Duration::from_millis(1)),
            Duration::from_millis(19)
        );
        assert_eq!(
            remaining_tap_dwell(Some(t0), t0 + Duration::from_millis(35)),
            Duration::ZERO
        );
        assert_eq!(remaining_tap_dwell(None, t0), Duration::ZERO);
        assert_eq!(
            remaining_release_dwell(
                Some(t0),
                Some(t0 + Duration::from_millis(299)),
                t0 + Duration::from_millis(300),
            ),
            Duration::from_millis(15)
        );
        assert_eq!(
            remaining_release_dwell(
                Some(t0),
                Some(t0 + Duration::from_millis(260)),
                t0 + Duration::from_millis(300),
            ),
            Duration::ZERO
        );
    }
}
