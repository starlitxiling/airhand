//! macOS `CGEvent` 注入（需要"辅助功能"权限，没有时系统会悄悄丢掉事件）。
//!
//! * 按键按**物理键码**注入，远端的键盘布局 / 输入法照常工作；修饰键的状态由我们自己维护并写进每个事件；
//! * 按住鼠标键移动时发"拖动"事件，连续点击带上点击次数（否则双击、拖动窗口都不起作用）；
//! * 滚轮按像素发送（触控板的平滑滚动也能还原），120 = 一格 ≈ 3 行；
//! * 坐标：显示器内的归一化坐标 → 全局坐标（点）。

use std::collections::{HashMap, HashSet};
use std::ffi::c_void;
use std::ptr::NonNull;
use std::sync::Arc;
use std::time::{Duration, Instant};

use airhand_proto::session::{DisplayInfo, InputEvent, MouseButton, StylusPhase};
use objc2_core_foundation::{CFArray, CFDictionary, CFNumber, CFRetained, CFString, CGPoint};
use objc2_core_graphics::{
    CGEvent, CGEventField, CGEventFlags, CGEventSource, CGEventSourceStateID, CGEventTapLocation,
    CGEventType, CGMouseButton, CGScrollEventUnit,
};
use tracing::warn;

use super::mac_caps::{self, CapsTracker};
use super::mackeys::{self, Modifier};
use crate::host::macos::{self, Display};
use crate::host::sck;

#[link(name = "CoreGraphics", kind = "framework")]
unsafe extern "C" {
    fn CGWindowListCopyWindowInfo(option: u32, relative_to_window: u32) -> *const CFArray;
}

#[link(name = "CoreFoundation", kind = "framework")]
unsafe extern "C" {
    fn CFGetTypeID(cf: *const c_void) -> usize;
    fn CFBooleanGetTypeID() -> usize;
    fn CFBooleanGetValue(boolean: *const c_void) -> u8;
    fn CFStringGetTypeID() -> usize;
    fn CFNumberGetTypeID() -> usize;
    fn CFDictionaryGetTypeID() -> usize;
}

const K_CG_WINDOW_LIST_OPTION_ON_SCREEN_ONLY: u32 = 1 << 0;
const K_CG_WINDOW_LIST_EXCLUDE_DESKTOP_ELEMENTS: u32 = 1 << 4;
const TCC_PROMPT_OWNER: &str = "UserNotificationCenter";
const TCC_NOTICE_COOLDOWN: Duration = Duration::from_secs(6);
const MIN_VISIBLE_WINDOW_ALPHA: f64 = 0.01;

/// Read-only snapshot of a CoreGraphics window used for topmost TCC prompt hit-testing.
#[derive(Debug, Clone, PartialEq)]
pub(super) struct WindowHitEntry {
    pub(super) owner_pid: i32,
    pub(super) owner_name: String,
    pub(super) layer: i64,
    pub(super) alpha: f64,
    pub(super) on_screen: bool,
    pub(super) excluded: bool,
    /// `(x, y, width, height)` in global CoreGraphics display points.
    pub(super) bounds: (f64, f64, f64, f64),
}

fn point_in_bounds(point: (f64, f64), bounds: (f64, f64, f64, f64)) -> bool {
    let (px, py) = point;
    let (x, y, w, h) = bounds;
    px.is_finite()
        && py.is_finite()
        && x.is_finite()
        && y.is_finite()
        && w.is_finite()
        && h.is_finite()
        && w > 0.0
        && h > 0.0
        && px >= x
        && px < x + w
        && py >= y
        && py < y + h
}

/// Pure front-to-back hit-test for macOS TCC privacy consent dialogs (`UserNotificationCenter`).
///
/// Skips non-interactive click-through overlays (Airhand's own windows / SCK-excluded privacy
/// curtains, `WindowServer` cursor/shield layers, hidden or near-zero-alpha windows, and windows
/// not containing `point`), then inspects ONLY the frontmost remaining window at `point`.
/// Returns `true` strictly when that topmost interactive window belongs to
/// `UserNotificationCenter` with `layer > 0`.
pub(super) fn is_topmost_tcc_prompt_hit(
    point: (f64, f64),
    self_pid: i32,
    windows_front_to_back: &[WindowHitEntry],
) -> bool {
    if !point.0.is_finite() || !point.1.is_finite() {
        return false;
    }
    for w in windows_front_to_back {
        if !w.on_screen || !w.alpha.is_finite() || w.alpha <= MIN_VISIBLE_WINDOW_ALPHA {
            continue;
        }
        if w.excluded || w.owner_pid == self_pid || w.owner_name == "WindowServer" {
            continue;
        }
        if !point_in_bounds(point, w.bounds) {
            continue;
        }
        return w.owner_name == TCC_PROMPT_OWNER && w.layer > 0;
    }
    false
}

fn parse_window_hit_entry(dict: &CFDictionary, excluded_ids: &[u32]) -> Option<WindowHitEntry> {
    let get_val = |k: &'static str| -> *const c_void {
        let key = CFString::from_static_str(k);
        unsafe { dict.value(CFRetained::as_ptr(&key).as_ptr().cast::<c_void>()) }
    };
    let get_i64 = |k: &'static str| -> Option<i64> {
        let v = get_val(k);
        if v.is_null() || unsafe { CFGetTypeID(v) != CFNumberGetTypeID() } {
            return None;
        }
        unsafe { (&*(v as *const CFNumber)).as_i64() }
    };
    let get_f64 = |k: &'static str| -> Option<f64> {
        let v = get_val(k);
        if v.is_null() || unsafe { CFGetTypeID(v) != CFNumberGetTypeID() } {
            return None;
        }
        unsafe { (&*(v as *const CFNumber)).as_f64() }
    };
    let get_bool = |k: &'static str, default: bool| -> bool {
        let v = get_val(k);
        if v.is_null() || unsafe { CFGetTypeID(v) != CFBooleanGetTypeID() } {
            return default;
        }
        unsafe { CFBooleanGetValue(v) != 0 }
    };
    let get_str = |k: &'static str| -> String {
        let v = get_val(k);
        if v.is_null() || unsafe { CFGetTypeID(v) != CFStringGetTypeID() } {
            return String::new();
        }
        unsafe { (&*(v as *const CFString)).to_string() }
    };

    let wid = u32::try_from(get_i64("kCGWindowNumber")?).ok()?;
    let owner_pid = i32::try_from(get_i64("kCGWindowOwnerPID")?).ok()?;
    let layer = get_i64("kCGWindowLayer").unwrap_or(0);
    let alpha = get_f64("kCGWindowAlpha").unwrap_or(1.0);
    let on_screen = get_bool("kCGWindowIsOnscreen", false);
    let owner_name = get_str("kCGWindowOwnerName");

    let bval = get_val("kCGWindowBounds");
    if bval.is_null() || unsafe { CFGetTypeID(bval) != CFDictionaryGetTypeID() } {
        return None;
    }
    let bdict = unsafe { &*(bval as *const CFDictionary) };
    let coord = |ck: &'static str| -> f64 {
        let key = CFString::from_static_str(ck);
        let v = unsafe { bdict.value(CFRetained::as_ptr(&key).as_ptr().cast::<c_void>()) };
        if v.is_null() || unsafe { CFGetTypeID(v) != CFNumberGetTypeID() } {
            0.0
        } else {
            unsafe { (&*(v as *const CFNumber)).as_f64().unwrap_or(0.0) }
        }
    };

    Some(WindowHitEntry {
        owner_pid,
        owner_name,
        layer,
        alpha,
        on_screen,
        excluded: excluded_ids.binary_search(&wid).is_ok(),
        bounds: (coord("X"), coord("Y"), coord("Width"), coord("Height")),
    })
}

fn is_tcc_prompt_at_point(p: CGPoint) -> bool {
    let excluded_ids = sck::all_excluded_window_ids();
    let mut windows = Vec::new();
    unsafe {
        let raw = CGWindowListCopyWindowInfo(
            K_CG_WINDOW_LIST_OPTION_ON_SCREEN_ONLY | K_CG_WINDOW_LIST_EXCLUDE_DESKTOP_ELEMENTS,
            0,
        );
        if raw.is_null() {
            return false;
        }
        let list: CFRetained<CFArray> =
            CFRetained::from_raw(NonNull::new_unchecked(raw.cast_mut()));
        let count = list.len();
        windows.reserve(count);
        for i in 0..count {
            let item_ptr = list.value_at_index(i as isize);
            if item_ptr.is_null() || CFGetTypeID(item_ptr) != CFDictionaryGetTypeID() {
                continue;
            }
            let dict = &*(item_ptr as *const CFDictionary);
            if let Some(entry) = parse_window_hit_entry(dict, &excluded_ids) {
                windows.push(entry);
            }
        }
    }
    is_topmost_tcc_prompt_hit((p.x, p.y), std::process::id() as i32, &windows)
}

#[derive(Default)]
struct TccPromptThrottle {
    last_sent: Option<Instant>,
}

impl TccPromptThrottle {
    fn ready(&self, now: Instant) -> bool {
        self.last_sent
            .is_none_or(|t| now.saturating_duration_since(t) >= TCC_NOTICE_COOLDOWN)
    }

    fn record_sent(&mut self, now: Instant) {
        self.last_sent = Some(now);
    }
}

/// 浏览器滚轮的单位：1 像素 ≈ 1.2（见控制端 session.ts），120 = 一格
const UNITS_PER_PIXEL: f64 = 1.2;
/// 一格（100 像素）≈ 3 行，与 Windows 默认的"一次滚动 3 行"一致
const PIXELS_PER_LINE: f64 = 100.0 / 3.0;
/// 连续点击的判定：时间间隔和位置偏差（系统默认的双击间隔是 0.5 秒）
const MULTI_CLICK_TIME: Duration = Duration::from_millis(500);
const MULTI_CLICK_DISTANCE: f64 = 4.0;
/// 显示器排列缓存的有效期
const DISPLAY_CACHE: Duration = Duration::from_secs(2);
/// 一个事件最多带 20 个 UTF-16 字符（系统的限制）
const TEXT_CHUNK: usize = 20;
/// 检查"辅助功能"权限的间隔（检查要和系统服务通信，不能每个事件都查）
const PERMISSION_CHECK: Duration = Duration::from_secs(10);
/// 鼠标/键盘按下到抬起的最小驻留时长：跨 `InjectorThread` 单事件 `handle` 调用持久化追踪，
/// 防止触控板轻点（Tap-to-Click）或同批点击在 WindowServer 中瞬间把全局 `+[NSEvent pressedMouseButtons]` 清零，
/// 导致 Chromium/WebKit 读到 `buttons = 0` 而拒绝 `setPointerCapture`。
const MIN_BUTTON_HOLD: Duration = Duration::from_millis(28);
const MIN_KEY_HOLD: Duration = Duration::from_millis(28);
/// 末次真实 `MouseDragged` 到 `MouseUp` 的最小排空窗口（约 1 帧）：
/// Chromium (`blink::WebMouseEventBuilder::Build`) 与 WebKit 在目标进程主线程出队 `LeftMouseDragged` 时实时读取
/// WindowServer 全局 `+[NSEvent pressedMouseButtons]`；若紧随其后的 `LeftMouseUp` 在数微秒内先把全局按键位清零，
/// 尾随拖拽帧会被构造成 `buttons = 0`，在 Blink 中先于 `pointerup` 触发 `lostpointercapture`（如 Codex 思考强度滑块弹回）。
const MIN_DRAG_RELEASE_SETTLE: Duration = Duration::from_millis(16);
const SAME_POINT_EPSILON: f64 = 0.01;

pub(super) fn same_point(a: CGPoint, b: CGPoint) -> bool {
    (a.x - b.x).abs() < SAME_POINT_EPSILON && (a.y - b.y).abs() < SAME_POINT_EPSILON
}

pub(super) fn button_release_dwell(
    pressed_at: Option<Instant>,
    last_drag_at: Option<Instant>,
    min_hold: Duration,
    now: Instant,
) -> Duration {
    let hold_rem = pressed_at.map_or(Duration::ZERO, |t| {
        min_hold.saturating_sub(now.saturating_duration_since(t))
    });
    let drag_rem = last_drag_at.map_or(Duration::ZERO, |t| {
        MIN_DRAG_RELEASE_SETTLE.saturating_sub(now.saturating_duration_since(t))
    });
    hold_rem.max(drag_rem)
}

// 设备无关的修饰键标志（`kCGEventFlagMask*`）和左右键的设备相关位（`NX_DEVICE*KEYMASK`）
const FLAG_SHIFT: u64 = 0x0002_0000;
const FLAG_CONTROL: u64 = 0x0004_0000;
const FLAG_OPTION: u64 = 0x0008_0000;
const FLAG_COMMAND: u64 = 0x0010_0000;
const FLAG_FN: u64 = 0x0080_0000;
pub(super) const FLAG_CAPS: u64 = 0x0001_0000;

pub(super) fn modifier_flags(m: Modifier, right: bool) -> u64 {
    match (m, right) {
        (Modifier::Shift, false) => FLAG_SHIFT | 0x02,
        (Modifier::Shift, true) => FLAG_SHIFT | 0x04,
        (Modifier::Control, false) => FLAG_CONTROL | 0x01,
        (Modifier::Control, true) => FLAG_CONTROL | 0x2000,
        (Modifier::Option, false) => FLAG_OPTION | 0x20,
        (Modifier::Option, true) => FLAG_OPTION | 0x40,
        (Modifier::Command, false) => FLAG_COMMAND | 0x08,
        (Modifier::Command, true) => FLAG_COMMAND | 0x10,
        (Modifier::Function, _) => FLAG_FN,
    }
}

/// `CGEventSource` 只在持有注入器的那个线程上使用（会话的注入线程，见 `super::thread`）
struct Source(CFRetained<CGEventSource>);
unsafe impl Send for Source {}

/// 连续点击的计数
struct Clicks {
    button: MouseButton,
    at: Instant,
    pos: CGPoint,
    count: i64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum StylusPointKind {
    Moved,
    Down,
    Dragged,
    Up,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
struct StylusStep {
    /// Emit synthetic `LeftMouseUp` before switching tools or leaving proximity.
    lift_before: bool,
    /// Emit `TabletProximity(enter = false)` for the previous tool (`eraser` flag).
    leave_before: Option<(bool, u32)>,
    /// Emit `TabletProximity(enter = true)` for the new tool (`eraser` flag).
    enter_proximity: Option<(bool, u32)>,
    /// Main tablet-annotated mouse event to post.
    point_event: Option<StylusPointKind>,
    /// Emit `TabletProximity(enter = false)` after handling `Cancel`.
    leave_after: Option<(bool, u32)>,
}

/// Pure macOS TabletProximity / stroke state machine (decoupled from `CGEvent` for unit tests).
#[derive(Debug, Default)]
struct StylusProximityState {
    in_proximity: bool,
    pen_down: bool,
    eraser: bool,
    pointer_id: u32,
}

impl StylusProximityState {
    fn step(&mut self, phase: StylusPhase, eraser: bool, pointer_id: u32) -> StylusStep {
        let mut out = StylusStep::default();
        if self.in_proximity && (self.eraser != eraser || self.pointer_id != pointer_id) {
            if self.pen_down {
                out.lift_before = true;
                self.pen_down = false;
            }
            out.leave_before = Some((self.eraser, self.pointer_id));
            self.in_proximity = false;
        }
        match phase {
            StylusPhase::Hover => {
                if !self.in_proximity {
                    self.in_proximity = true;
                    self.eraser = eraser;
                    self.pointer_id = pointer_id;
                    out.enter_proximity = Some((eraser, pointer_id));
                }
                if self.pen_down {
                    out.lift_before = true;
                    self.pen_down = false;
                }
                out.point_event = Some(StylusPointKind::Moved);
            }
            StylusPhase::Down => {
                if !self.in_proximity {
                    self.in_proximity = true;
                    self.eraser = eraser;
                    self.pointer_id = pointer_id;
                    out.enter_proximity = Some((eraser, pointer_id));
                }
                self.pen_down = true;
                out.point_event = Some(StylusPointKind::Down);
            }
            StylusPhase::Move => {
                if !self.in_proximity {
                    self.in_proximity = true;
                    self.eraser = eraser;
                    self.pointer_id = pointer_id;
                    out.enter_proximity = Some((eraser, pointer_id));
                }
                out.point_event = Some(if self.pen_down {
                    StylusPointKind::Dragged
                } else {
                    StylusPointKind::Moved
                });
            }
            StylusPhase::Up => {
                if self.pen_down {
                    self.pen_down = false;
                    out.point_event = Some(StylusPointKind::Up);
                }
            }
            StylusPhase::Cancel => {
                if self.pen_down {
                    self.pen_down = false;
                    out.point_event = Some(StylusPointKind::Up);
                }
                if self.in_proximity {
                    out.leave_after = Some((self.eraser, self.pointer_id));
                    self.in_proximity = false;
                }
            }
            StylusPhase::Unknown(_) => {}
        }
        out
    }

    fn reset(&mut self) -> StylusStep {
        let mut out = StylusStep::default();
        if self.pen_down {
            self.pen_down = false;
            out.point_event = Some(StylusPointKind::Up);
        }
        if self.in_proximity {
            out.leave_after = Some((self.eraser, self.pointer_id));
            self.in_proximity = false;
        }
        out
    }
}

#[derive(Default)]
pub struct MacInjector {
    source: Option<Source>,
    /// 按下的键（虚拟键码）
    keys: HashSet<u16>,
    key_down_at: HashMap<u16, Instant>,
    buttons: HashSet<MouseButton>,
    button_down_at: HashMap<MouseButton, Instant>,
    last_drag_at: Option<Instant>,
    /// Caps Lock 短按（中/英输入法切换）与长按（真·大写锁定）状态机
    caps: CapsTracker,
    /// Apple Pencil / 压感笔近场与笔触状态机
    stylus: StylusProximityState,
    pos: Option<CGPoint>,
    clicks: Option<Clicks>,
    /// 还不够一像素的滚动量 (水平, 垂直)
    wheel: (f64, f64),
    displays: Vec<Display>,
    displays_at: Option<Instant>,
    displays_gen: u64,
    permission_checked: Option<Instant>,
    /// 已经提示过没有权限（授权之后又收回会再提示一次）
    warned: bool,
    /// 可选回调：左键按下命中系统隐私授权弹窗（`UserNotificationCenter`）时通知会话推送非侵入式提示
    on_tcc_prompt: Option<Arc<dyn Fn() + Send + Sync>>,
    /// 每个会话 6 秒节流，避免连续点击反复发送提示包
    tcc_throttle: TccPromptThrottle,
}

impl MacInjector {
    pub(super) fn with_tcc_notice(on_tcc_prompt: Arc<dyn Fn() + Send + Sync>) -> Self {
        Self {
            on_tcc_prompt: Some(on_tcc_prompt),
            ..Self::default()
        }
    }

    fn maybe_notify_tcc_prompt(&mut self, p: CGPoint) {
        let Some(on_prompt) = &self.on_tcc_prompt else {
            return;
        };
        let now = Instant::now();
        if !self.tcc_throttle.ready(now) {
            return;
        }
        if is_tcc_prompt_at_point(p) {
            self.tcc_throttle.record_sent(now);
            on_prompt();
        }
    }
    pub fn handle(&mut self, events: &[InputEvent], display: &DisplayInfo) {
        self.check_permission();
        for ev in events {
            match ev {
                InputEvent::MouseMove { x, y, .. } => {
                    let p = self.global_point(display, *x, *y);
                    self.mouse_move(p);
                }
                InputEvent::MouseDelta { dx, dy } => self.mouse_delta(*dx, *dy),
                InputEvent::MouseButton { button, down } => {
                    // 不认识的按钮（对方版本新增的）HostStreams 已经滤掉了，这里再防一手
                    if !button.is_known() {
                        continue;
                    }
                    if *down {
                        self.buttons.insert(*button);
                        self.button_down_at.insert(*button, Instant::now());
                    } else if !self.buttons.remove(button) {
                        self.button_down_at.remove(button);
                        continue;
                    } else {
                        let now = Instant::now();
                        let pressed_at = self.button_down_at.remove(button);
                        let drag_at = if self.buttons.is_empty() {
                            self.last_drag_at.take()
                        } else {
                            self.last_drag_at
                        };
                        let dwell =
                            button_release_dwell(pressed_at, drag_at, MIN_BUTTON_HOLD, now);
                        if !dwell.is_zero() {
                            std::thread::sleep(dwell);
                        }
                    }
                    self.mouse_button(*button, *down);
                }
                InputEvent::Wheel { dx, dy } => self.wheel(*dx as f64, *dy as f64),
                InputEvent::Key { code, down } => {
                    let Some(kc) = mackeys::lookup(code) else {
                        continue;
                    };
                    // macOS CapsLock（0x39）：不向 CGEvent 注入伪键事件，也不维护易失步的假 caps 布尔值；
                    // 短按在中文/英文输入法间原生切换（或关闭当前大写锁定），长按 >=450ms 切换系统级大写锁定。
                    if kc == 0x39 {
                        let now = Instant::now();
                        let action = if *down {
                            let repeat = !self.keys.insert(kc);
                            self.caps.on_down(now, repeat)
                        } else {
                            self.keys.remove(&kc);
                            self.caps.on_up(now)
                        };
                        mac_caps::execute(action);
                        continue;
                    }
                    let repeat = if *down {
                        let inserted = self.keys.insert(kc);
                        if inserted {
                            self.key_down_at.insert(kc, Instant::now());
                        }
                        !inserted
                    } else if self.keys.remove(&kc) {
                        let now = Instant::now();
                        if let Some(t) = self.key_down_at.remove(&kc) {
                            let dwell =
                                MIN_KEY_HOLD.saturating_sub(now.saturating_duration_since(t));
                            if !dwell.is_zero() {
                                std::thread::sleep(dwell);
                            }
                        }
                        false
                    } else {
                        // 没按下过的键不发送抬起，避免干扰本地用户
                        self.key_down_at.remove(&kc);
                        continue;
                    };
                    self.key(kc, *down, repeat);
                }
                InputEvent::Text { text } => self.type_text(text),
                InputEvent::ReleaseAll => self.release_all(),
                InputEvent::Stylus {
                    x,
                    y,
                    pressure,
                    tilt_x,
                    tilt_y,
                    twist,
                    phase,
                    eraser,
                    pointer_id,
                    ..
                } => {
                    if !phase.is_known() || !x.is_finite() || !y.is_finite() || !pressure.is_finite()
                    {
                        continue;
                    }
                    let p = self.global_point(display, *x, *y);
                    self.stylus_event(
                        p,
                        *pressure,
                        *tilt_x,
                        *tilt_y,
                        *twist,
                        *phase,
                        *eraser,
                        *pointer_id,
                    );
                }
                // 桌面被控端不声明触摸和系统操作（HostHello），控制端不会发；手柄由会话交给虚拟手柄（见 gamepad），不到这里
                InputEvent::Touch { .. }
                | InputEvent::System { .. }
                | InputEvent::Gamepad { .. }
                | InputEvent::GamepadRemoved { .. } => {}
            }
        }
    }

    pub fn release_all(&mut self) {
        self.release_stylus();
        self.caps.reset();
        self.keys.remove(&0x39);
        self.key_down_at.clear();
        self.button_down_at.clear();
        self.last_drag_at = None;
        // 先抬起普通键，再抬起修饰键（修饰键抬起时 flags 跟着清掉）
        let mut keys: Vec<u16> = self.keys.iter().copied().collect();
        keys.sort_by_key(|&k| mackeys::modifier(k).is_some());
        for kc in keys {
            self.keys.remove(&kc);
            self.key(kc, false, false);
        }
        for b in std::mem::take(&mut self.buttons) {
            self.mouse_button(b, false);
        }
        self.wheel = (0.0, 0.0);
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
                "the Accessibility permission isn't granted, mouse and keyboard input is ignored (System Settings → Privacy & Security → Accessibility)"
            );
        }
        self.warned = !allowed;
    }

    /// 事件源（retain 一份返回，避免和 `&mut self` 冲突）
    fn source(&mut self) -> Option<CFRetained<CGEventSource>> {
        if self.source.is_none() {
            let s = CGEventSource::new(CGEventSourceStateID::CombinedSessionState)?;
            // 默认注入之后会屏蔽本地键鼠 0.25 秒；远程控制时本地用户也可能在操作，不屏蔽
            CGEventSource::set_local_events_suppression_interval(Some(&s), 0.0);
            CGEventSource::set_pixels_per_line(Some(&s), PIXELS_PER_LINE);
            self.source = Some(Source(s));
        }
        self.source.as_ref().map(|s| s.0.clone())
    }

    /// 当前按住的修饰键对应的标志（CapsLock 始终读取 macOS 真实系统态，绝不误加 FLAG_CAPS）
    fn flags(&self) -> u64 {
        let mut f = self
            .keys
            .iter()
            .filter_map(|&k| mackeys::modifier(k))
            .fold(0, |f, (m, right)| f | modifier_flags(m, right));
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

    // ───────────── 鼠标 ─────────────

    /// 显示器内的归一化坐标 → 全局坐标（点）。
    fn global_point(&mut self, d: &DisplayInfo, x: f32, y: f32) -> CGPoint {
        let cur_gen = crate::placement::arrangement_generation();
        let stale = self.displays_gen != cur_gen
            || self.displays_at.is_none_or(|t| t.elapsed() > DISPLAY_CACHE);
        if stale || self.displays.len() <= d.index as usize {
            self.displays = macos::displays();
            self.displays_at = Some(Instant::now());
            self.displays_gen = cur_gen;
        }
        // 非主屏优先按 `Display <CGDirectDisplayID>` 匹配，避免拖拽改变左右方位后因排序序号互换而点错屏幕
        let by_id = d
            .name
            .strip_prefix("Display ")
            .and_then(|s| s.parse::<u32>().ok())
            .and_then(|id| self.displays.iter().find(|m| m.id == id));
        match by_id.or_else(|| self.displays.get(d.index as usize)) {
            Some(m) => to_points(m, x, y),
            // 列不出显示器时按控制端给出的位置大致换算
            None => CGPoint::new(
                d.x as f64 + x.clamp(0.0, 1.0) as f64 * d.width as f64,
                d.y as f64 + y.clamp(0.0, 1.0) as f64 * d.height as f64,
            ),
        }
    }

    fn cursor(&self) -> CGPoint {
        self.pos.unwrap_or_else(|| {
            // 还没有移动过：用当前光标位置
            CGEvent::new(None)
                .map(|e| CGEvent::location(Some(&e)))
                .unwrap_or(CGPoint::new(0.0, 0.0))
        })
    }

    fn post_stylus_proximity(&mut self, enter: bool, eraser: bool, pointer_id: u32) {
        let flags = self.flags();
        let src = self.source();
        let Some(ev) = CGEvent::new(src.as_deref()) else {
            return;
        };
        CGEvent::set_type(Some(&ev), CGEventType::TabletProximity);
        CGEvent::set_integer_value_field(
            Some(&ev),
            CGEventField::TabletProximityEventEnterProximity,
            i64::from(enter),
        );
        // CoreGraphics NX_TABLET_POINTER_PEN = 1, NX_TABLET_POINTER_ERASER = 3
        CGEvent::set_integer_value_field(
            Some(&ev),
            CGEventField::TabletProximityEventPointerType,
            if eraser { 3 } else { 1 },
        );
        CGEvent::set_integer_value_field(Some(&ev), CGEventField::TabletProximityEventDeviceID, 1);
        CGEvent::set_integer_value_field(
            Some(&ev),
            CGEventField::TabletProximityEventPointerID,
            i64::from(pointer_id),
        );
        // Capability mask: pressure | tiltX | tiltY | rotation | deviceID
        CGEvent::set_integer_value_field(
            Some(&ev),
            CGEventField::TabletProximityEventCapabilityMask,
            0x181F,
        );
        self.post(&ev, flags);
    }

    #[allow(clippy::too_many_arguments)]
    fn post_stylus_point(
        &mut self,
        kind: StylusPointKind,
        p: CGPoint,
        dx: i64,
        dy: i64,
        pressure: f32,
        tilt_x: i8,
        tilt_y: i8,
        twist: u16,
    ) {
        let click_state = match kind {
            StylusPointKind::Down => Some(self.click_count(MouseButton::Left, p)),
            StylusPointKind::Up => Some(
                self.clicks
                    .as_ref()
                    .filter(|c| c.button == MouseButton::Left)
                    .map_or(1, |c| c.count),
            ),
            StylusPointKind::Moved | StylusPointKind::Dragged => None,
        };
        let ty = match kind {
            StylusPointKind::Moved => CGEventType::MouseMoved,
            StylusPointKind::Down => CGEventType::LeftMouseDown,
            StylusPointKind::Dragged => CGEventType::LeftMouseDragged,
            StylusPointKind::Up => CGEventType::LeftMouseUp,
        };
        let flags = self.flags();
        let src = self.source();
        let Some(ev) = CGEvent::new_mouse_event(src.as_deref(), ty, p, CGMouseButton::Left) else {
            return;
        };
        if let Some(count) = click_state {
            CGEvent::set_integer_value_field(Some(&ev), CGEventField::MouseEventClickState, count);
        }
        if matches!(kind, StylusPointKind::Moved | StylusPointKind::Dragged) {
            CGEvent::set_integer_value_field(Some(&ev), CGEventField::MouseEventDeltaX, dx);
            CGEvent::set_integer_value_field(Some(&ev), CGEventField::MouseEventDeltaY, dy);
        }
        let eff_pressure = match kind {
            StylusPointKind::Moved | StylusPointKind::Up => 0.0,
            StylusPointKind::Down | StylusPointKind::Dragged => f64::from(pressure.clamp(0.0, 1.0)),
        };
        // kCGEventMouseSubtypeTabletPoint = 1
        CGEvent::set_integer_value_field(Some(&ev), CGEventField::MouseEventSubtype, 1);
        CGEvent::set_integer_value_field(Some(&ev), CGEventField::TabletEventDeviceID, 1);
        CGEvent::set_integer_value_field(
            Some(&ev),
            CGEventField::TabletEventPointButtons,
            i64::from(matches!(kind, StylusPointKind::Down | StylusPointKind::Dragged)),
        );
        CGEvent::set_double_value_field(Some(&ev), CGEventField::MouseEventPressure, eff_pressure);
        CGEvent::set_double_value_field(
            Some(&ev),
            CGEventField::TabletEventPointPressure,
            eff_pressure,
        );
        CGEvent::set_double_value_field(
            Some(&ev),
            CGEventField::TabletEventTiltX,
            (f64::from(tilt_x) / 90.0).clamp(-1.0, 1.0),
        );
        CGEvent::set_double_value_field(
            Some(&ev),
            CGEventField::TabletEventTiltY,
            (f64::from(tilt_y) / 90.0).clamp(-1.0, 1.0),
        );
        CGEvent::set_double_value_field(
            Some(&ev),
            CGEventField::TabletEventRotation,
            f64::from(twist % 360),
        );
        self.post(&ev, flags);
    }

    #[allow(clippy::too_many_arguments)]
    fn stylus_event(
        &mut self,
        p: CGPoint,
        pressure: f32,
        tilt_x: i8,
        tilt_y: i8,
        twist: u16,
        phase: StylusPhase,
        eraser: bool,
        pointer_id: u32,
    ) {
        let prev = self.cursor();
        let (dx, dy) = ((p.x - prev.x).round() as i64, (p.y - prev.y).round() as i64);
        self.pos = Some(p);
        let step = self.stylus.step(phase, eraser, pointer_id);
        if step.lift_before {
            self.post_stylus_point(StylusPointKind::Up, p, 0, 0, 0.0, tilt_x, tilt_y, twist);
        }
        if let Some((old_eraser, old_id)) = step.leave_before {
            self.post_stylus_proximity(false, old_eraser, old_id);
        }
        if let Some((new_eraser, new_id)) = step.enter_proximity {
            self.post_stylus_proximity(true, new_eraser, new_id);
        }
        if let Some(kind) = step.point_event {
            self.post_stylus_point(kind, p, dx, dy, pressure, tilt_x, tilt_y, twist);
        }
        if let Some((leave_eraser, leave_id)) = step.leave_after {
            self.post_stylus_proximity(false, leave_eraser, leave_id);
        }
    }

    fn release_stylus(&mut self) {
        let step = self.stylus.reset();
        if let Some(kind) = step.point_event {
            let p = self.cursor();
            self.post_stylus_point(kind, p, 0, 0, 0.0, 0, 0, 0);
        }
        if let Some((eraser, id)) = step.leave_after {
            self.post_stylus_proximity(false, eraser, id);
        }
    }

    fn mouse_move(&mut self, p: CGPoint) {
        // 按住鼠标键且目标点与上一次注入点重合时（例如 pointerup 同批附带的原地坐标），
        // 不再重复发送零位移的 LeftMouseDragged，避免紧跟的 LeftMouseUp 先清零 WindowServer 按键位、
        // 让目标应用把这帧冗余 Dragged 读成 buttons=0 而提前丢失 pointer capture。
        if !self.buttons.is_empty() && self.pos.is_some_and(|prev| same_point(prev, p)) {
            return;
        }
        let prev = self.cursor();
        self.pos = Some(p);
        // 相对移动量（游戏等程序用它）
        let (dx, dy) = ((p.x - prev.x).round() as i64, (p.y - prev.y).round() as i64);
        self.post_move(p, dx, dy);
    }

    /// 相对移动（被控端光标隐藏时，见 `airhand_proto::session` 的模块说明）：从光标现在真正所在的位置移过去，
    /// 事件里的移动量就是控制端给的。游戏读的是移动量，光标被游戏固定住时也照样有
    fn mouse_delta(&mut self, dx: i32, dy: i32) {
        if dx == 0 && dy == 0 && !self.buttons.is_empty() {
            return;
        }
        // 之后的移动、点击都从光标真正所在的位置算（系统会把光标限制在屏幕里，游戏也会把它拉回去）
        self.pos = None;
        let cur = self.cursor();
        let p = CGPoint::new(cur.x + dx as f64, cur.y + dy as f64);
        self.post_move(p, dx as i64, dy as i64);
    }

    /// 发一个移动事件（按住键时是拖动），带上移动量
    fn post_move(&mut self, p: CGPoint, dx: i64, dy: i64) {
        let is_drag = !self.buttons.is_empty();
        // 按住某个键移动 = 拖动（按住多个键时以左键为准）
        let (ty, button) = if self.buttons.contains(&MouseButton::Left) {
            (CGEventType::LeftMouseDragged, CGMouseButton::Left)
        } else if self.buttons.contains(&MouseButton::Right) {
            (CGEventType::RightMouseDragged, CGMouseButton::Right)
        } else if let Some(b) = self.buttons.iter().next() {
            (CGEventType::OtherMouseDragged, cg_button(*b))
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

    fn mouse_button(&mut self, b: MouseButton, down: bool) {
        let p = self.cursor();
        if b == MouseButton::Left && down {
            self.maybe_notify_tcc_prompt(p);
        }
        let count = if down {
            self.click_count(b, p)
        } else {
            self.clicks
                .as_ref()
                .filter(|c| c.button == b)
                .map_or(1, |c| c.count)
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

    /// 这次按下是第几次连续点击（同一个键、时间间隔和位置都很近时累加）
    fn click_count(&mut self, b: MouseButton, p: CGPoint) -> i64 {
        let now = Instant::now();
        let count = match &self.clicks {
            Some(c)
                if c.button == b
                    && now.duration_since(c.at) <= MULTI_CLICK_TIME
                    && (c.pos.x - p.x).abs() <= MULTI_CLICK_DISTANCE
                    && (c.pos.y - p.y).abs() <= MULTI_CLICK_DISTANCE =>
            {
                c.count + 1
            }
            _ => 1,
        };
        self.clicks = Some(Clicks {
            button: b,
            at: now,
            pos: p,
            count,
        });
        count
    }

    fn wheel(&mut self, dx: f64, dy: f64) {
        // 换方向时丢弃反方向的余量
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
        // wheel1：正数 = 向上；wheel2：正数 = 向左（我们的 dx 正数是向右）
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

    // ───────────── 键盘 ─────────────

    fn key(&mut self, kc: u16, down: bool, repeat: bool) {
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

    /// "以键盘输入方式发送"：换行、Tab 按真实的键，其余字符直接以 Unicode 字符串发送（不受键盘布局和
    /// 输入法影响，中文、表情都可以）。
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
                self.unicode(&chunk);
                chunk.clear();
                self.tap(kc);
                continue;
            }
            let mut buf = [0u16; 2];
            let units = ch.encode_utf16(&mut buf);
            if chunk.len() + units.len() > TEXT_CHUNK {
                self.unicode(&chunk);
                chunk.clear();
            }
            chunk.extend_from_slice(units);
        }
        self.unicode(&chunk);
    }

    fn tap(&mut self, kc: u16) {
        let src = self.source();
        for down in [true, false] {
            if let Some(ev) = CGEvent::new_keyboard_event(src.as_deref(), kc, down) {
                self.post(&ev, 0);
            }
        }
    }

    fn unicode(&mut self, units: &[u16]) {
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
                // 不带修饰键：按住的 Command 之类不会把文字变成快捷键
                self.post(&ev, 0);
            }
        }
    }
}

pub(super) fn cg_button(b: MouseButton) -> CGMouseButton {
    match b {
        MouseButton::Left => CGMouseButton::Left,
        MouseButton::Right => CGMouseButton::Right,
        MouseButton::Middle => CGMouseButton::Center,
        MouseButton::Back => CGMouseButton(3),
        MouseButton::Forward => CGMouseButton(4),
        // 不会用到：不认识的按钮不注入（见 handle）
        MouseButton::Unknown(_) => CGMouseButton::Left,
    }
}

/// 显示器内的归一化坐标 → 全局坐标（点）。
fn to_points(m: &Display, x: f32, y: f32) -> CGPoint {
    // 最右 / 最下的一个像素，而不是显示器外面
    let px = 1.0 / m.scale().max(1.0);
    CGPoint::new(
        m.x + x.clamp(0.0, 1.0) as f64 * (m.points_w - px).max(0.0),
        m.y + y.clamp(0.0, 1.0) as f64 * (m.points_h - px).max(0.0),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn display() -> Display {
        Display {
            id: 2,
            x: -1512.0,
            y: 0.0,
            points_w: 1512.0,
            points_h: 982.0,
            width: 3024,
            height: 1964,
            primary: false,
        }
    }

    #[test]
    fn coordinates() {
        let m = display();
        let p = to_points(&m, 0.0, 0.0);
        assert_eq!((p.x, p.y), (-1512.0, 0.0));
        let p = to_points(&m, 1.0, 1.0);
        assert_eq!((p.x, p.y), (-0.5, 981.5));
        let p = to_points(&m, 2.0, -1.0);
        assert_eq!((p.x, p.y), (-0.5, 0.0));
    }

    #[test]
    fn modifiers_and_clicks() {
        let mut inj = MacInjector::default();
        let base_caps = if mac_caps::is_system_caps_lock_on() {
            FLAG_CAPS
        } else {
            0
        };
        assert_eq!(inj.flags(), base_caps);
        inj.keys.insert(0x38); // 左 Shift
        inj.keys.insert(0x36); // 右 Command
        inj.keys.insert(0x00);
        assert_eq!(
            inj.flags(),
            base_caps | FLAG_SHIFT | 0x02 | FLAG_COMMAND | 0x10
        );

        let p = CGPoint::new(100.0, 100.0);
        assert_eq!(inj.click_count(MouseButton::Left, p), 1);
        assert_eq!(
            inj.click_count(MouseButton::Left, CGPoint::new(102.0, 99.0)),
            2
        );
        assert_eq!(inj.click_count(MouseButton::Left, p), 3);
        assert_eq!(inj.click_count(MouseButton::Right, p), 1, "换了键重新计数");
        assert_eq!(
            inj.click_count(MouseButton::Right, CGPoint::new(200.0, 100.0)),
            1,
            "离得太远"
        );
    }

    #[test]
    fn stylus_proximity_state_machine_handles_stroke_tool_switch_and_reset() {
        let mut st = StylusProximityState::default();

        // 1. Hover enters proximity and posts Moved
        let s1 = st.step(StylusPhase::Hover, false, 1);
        assert_eq!(s1.enter_proximity, Some((false, 1)));
        assert_eq!(s1.point_event, Some(StylusPointKind::Moved));
        assert!(st.in_proximity && !st.pen_down);

        // 2. Down starts stroke without re-entering proximity
        let s2 = st.step(StylusPhase::Down, false, 1);
        assert_eq!(s2.enter_proximity, None);
        assert_eq!(s2.point_event, Some(StylusPointKind::Down));
        assert!(st.pen_down);

        // 3. Move while down posts Dragged
        let s3 = st.step(StylusPhase::Move, false, 1);
        assert_eq!(s3.point_event, Some(StylusPointKind::Dragged));

        // 4. Switching to eraser mid-stroke cleanly lifts pen, leaves old tool, enters eraser
        let s4 = st.step(StylusPhase::Down, true, 1);
        assert!(s4.lift_before);
        assert_eq!(s4.leave_before, Some((false, 1)));
        assert_eq!(s4.enter_proximity, Some((true, 1)));
        assert_eq!(s4.point_event, Some(StylusPointKind::Down));

        // 5. Up lifts pen but stays in proximity
        let s5 = st.step(StylusPhase::Up, true, 1);
        assert_eq!(s5.point_event, Some(StylusPointKind::Up));
        assert_eq!(s5.leave_after, None);
        assert!(st.in_proximity && !st.pen_down);

        // 6. Cancel leaves proximity cleanly
        let s6 = st.step(StylusPhase::Cancel, true, 1);
        assert_eq!(s6.leave_after, Some((true, 1)));
        assert!(!st.in_proximity && !st.pen_down);

        // 7. Reset mid-stroke lifts pen and leaves proximity
        let _ = st.step(StylusPhase::Down, false, 2);
        let r = st.reset();
        assert_eq!(r.point_event, Some(StylusPointKind::Up));
        assert_eq!(r.leave_after, Some((false, 2)));
        assert!(!st.in_proximity && !st.pen_down);
    }

    #[test]
    fn button_release_dwell_protects_cross_slice_taps_and_trailing_drag_frames() {
        let t0 = Instant::now();

        // 1. Instantaneous tap across split 1-event handle() calls gets full 28ms hold padding.
        assert_eq!(
            button_release_dwell(
                Some(t0),
                None,
                MIN_BUTTON_HOLD,
                t0 + Duration::from_millis(2)
            ),
            Duration::from_millis(26)
        );

        // 2. Long drag (held 400ms) whose final LeftMouseDragged arrived 1ms before LeftMouseUp
        //    (e.g. coalesced in the pointerup packet) waits 15ms so Chromium/WebKit dequeues
        //    LeftMouseDragged while WindowServer still reports pressedMouseButtons != 0.
        assert_eq!(
            button_release_dwell(
                Some(t0),
                Some(t0 + Duration::from_millis(399)),
                MIN_BUTTON_HOLD,
                t0 + Duration::from_millis(400),
            ),
            Duration::from_millis(15)
        );

        // 3. Normal drag where the pointer paused >= 16ms at the target tick before release
        //    adds zero release latency.
        assert_eq!(
            button_release_dwell(
                Some(t0),
                Some(t0 + Duration::from_millis(350)),
                MIN_BUTTON_HOLD,
                t0 + Duration::from_millis(400),
            ),
            Duration::ZERO
        );

        // 4. Stationary redundant drag point matching previous injected point within epsilon is detected.
        assert!(same_point(
            CGPoint::new(420.0, 680.0),
            CGPoint::new(420.004, 679.996)
        ));
        assert!(!same_point(
            CGPoint::new(420.0, 680.0),
            CGPoint::new(421.0, 680.0)
        ));
    }

    #[test]
    fn topmost_tcc_prompt_hit_test_cases() {
        let self_pid = 4242;
        let win = |pid: i32,
                   owner: &str,
                   layer: i64,
                   alpha: f64,
                   on_screen: bool,
                   excluded: bool,
                   bounds: (f64, f64, f64, f64)| WindowHitEntry {
            owner_pid: pid,
            owner_name: owner.into(),
            layer,
            alpha,
            on_screen,
            excluded,
            bounds,
        };
        let tcc = win(
            501,
            "UserNotificationCenter",
            8,
            1.0,
            true,
            false,
            (500.0, 300.0, 260.0, 180.0),
        );
        let inside = (600.0, 400.0);
        let outside = (200.0, 200.0);

        // 1. Direct hit on UserNotificationCenter -> true.
        assert!(is_topmost_tcc_prompt_hit(
            inside,
            self_pid,
            std::slice::from_ref(&tcc)
        ));

        // 2. Point outside bounds -> false.
        assert!(!is_topmost_tcc_prompt_hit(
            outside,
            self_pid,
            std::slice::from_ref(&tcc)
        ));

        // 3. Airhand own privacy curtain above UserNotificationCenter -> skips own PID -> true.
        let own_curtain = win(
            self_pid,
            "Airhand",
            1005,
            1.0,
            true,
            false,
            (0.0, 0.0, 1920.0, 1080.0),
        );
        let sck_excluded = win(
            9999,
            "OverlayHelper",
            1004,
            1.0,
            true,
            true,
            (0.0, 0.0, 1920.0, 1080.0),
        );
        let ws_shield = win(
            100,
            "WindowServer",
            2000,
            1.0,
            true,
            false,
            (0.0, 0.0, 1920.0, 1080.0),
        );
        let invisible = win(
            777,
            "SomeApp",
            20,
            0.0,
            true,
            false,
            (0.0, 0.0, 1920.0, 1080.0),
        );
        let offscreen = win(
            778,
            "OffscreenApp",
            20,
            1.0,
            false,
            false,
            (0.0, 0.0, 1920.0, 1080.0),
        );
        assert!(is_topmost_tcc_prompt_hit(
            inside,
            self_pid,
            &[
                ws_shield,
                own_curtain,
                sck_excluded,
                invisible,
                offscreen,
                tcc.clone()
            ],
        ));

        // 4. Clickable system dialogs (SecurityAgent, CoreServicesUIAgent, NotificationCenter) -> false.
        for clickable in ["SecurityAgent", "CoreServicesUIAgent", "NotificationCenter"] {
            let dlg = win(
                600,
                clickable,
                1000,
                1.0,
                true,
                false,
                (500.0, 300.0, 260.0, 180.0),
            );
            assert!(
                !is_topmost_tcc_prompt_hit(inside, self_pid, &[dlg, tcc.clone()]),
                "{clickable} must never trigger TCC notice"
            );
        }

        // 5. Normal app window in front of UserNotificationCenter -> false.
        let finder = win(
            700,
            "Finder",
            10,
            1.0,
            true,
            false,
            (450.0, 250.0, 400.0, 300.0),
        );
        assert!(!is_topmost_tcc_prompt_hit(
            inside,
            self_pid,
            &[finder, tcc.clone()]
        ));

        // 6. UserNotificationCenter with layer <= 0 -> false.
        let tcc_layer0 = win(
            501,
            "UserNotificationCenter",
            0,
            1.0,
            true,
            false,
            (500.0, 300.0, 260.0, 180.0),
        );
        assert!(!is_topmost_tcc_prompt_hit(inside, self_pid, &[tcc_layer0]));
    }

    #[test]
    fn tcc_prompt_throttle_enforces_6s_cooldown() {
        let t0 = Instant::now();
        let mut throttle = TccPromptThrottle::default();
        assert!(throttle.ready(t0));
        throttle.record_sent(t0);
        assert!(!throttle.ready(t0 + Duration::from_secs(1)));
        assert!(!throttle.ready(t0 + Duration::from_millis(5_999)));
        assert!(throttle.ready(t0 + Duration::from_secs(6)));
    }

    /// 需要"辅助功能"权限：把鼠标移到主显示器中心，然后恢复原位置。
    /// `cargo test --lib mac_move_to_center -- --ignored --nocapture`
    #[test]
    #[ignore]
    fn mac_move_to_center() {
        if !macos::input_allowed() {
            println!("没有辅助功能权限，跳过");
            return;
        }
        let here = || CGEvent::location(CGEvent::new(None).as_deref());
        let before = here();
        let d = crate::host::capture::displays()
            .into_iter()
            .find(|d| d.primary)
            .unwrap();
        let m = macos::display(d.index).unwrap();
        let mut inj = MacInjector::default();
        inj.handle(
            &[InputEvent::MouseMove {
                x: 0.5,
                y: 0.5,
                stream: 0,
                window_id: None,
            }],
            &d,
        );
        std::thread::sleep(Duration::from_millis(100));
        let after = here();
        inj.handle(
            &[InputEvent::MouseMove {
                x: ((before.x - m.x) / m.points_w) as f32,
                y: ((before.y - m.y) / m.points_h) as f32,
                stream: 0,
                window_id: None,
            }],
            &d,
        );
        let (ex, ey) = (m.x + m.points_w / 2.0, m.y + m.points_h / 2.0);
        println!("移动后 ({}, {})，期望 ({ex}, {ey})", after.x, after.y);
        assert!((after.x - ex).abs() <= 1.0 && (after.y - ey).abs() <= 1.0);
    }
}
