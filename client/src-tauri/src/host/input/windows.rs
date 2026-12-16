//! Windows `SendInput` 注入。
//!
//! 注入在一个专用线程上进行：`SendInput` 只对调用线程所在的桌面有效，这个线程每次注入前都切到当前的输入桌面
//!（UAC 确认框、锁屏所在的安全桌面也一样，见 [`crate::host::desktop`]）。所有会话共用这个线程，事件按顺序注入。

mod window;
pub(super) use window::WindowInput;

use std::collections::HashSet;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, LazyLock, mpsc};

use airhand_proto::session::{DisplayInfo, InputEvent, MouseButton, StylusPhase};
use windows::Win32::Foundation::POINT;
use windows::Win32::UI::Controls::{
    CreateSyntheticPointerDevice, DestroySyntheticPointerDevice, HSYNTHETICPOINTERDEVICE,
    POINTER_FEEDBACK_DEFAULT, POINTER_TYPE_INFO, POINTER_TYPE_INFO_0,
};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    INPUT, INPUT_0, INPUT_KEYBOARD, INPUT_MOUSE, KEYBD_EVENT_FLAGS, KEYBDINPUT,
    KEYEVENTF_EXTENDEDKEY, KEYEVENTF_KEYUP, KEYEVENTF_SCANCODE, KEYEVENTF_UNICODE,
    MOUSE_EVENT_FLAGS, MOUSEEVENTF_ABSOLUTE, MOUSEEVENTF_HWHEEL, MOUSEEVENTF_LEFTDOWN,
    MOUSEEVENTF_LEFTUP, MOUSEEVENTF_MIDDLEDOWN, MOUSEEVENTF_MIDDLEUP, MOUSEEVENTF_MOVE,
    MOUSEEVENTF_RIGHTDOWN, MOUSEEVENTF_RIGHTUP, MOUSEEVENTF_VIRTUALDESK, MOUSEEVENTF_WHEEL,
    MOUSEEVENTF_XDOWN, MOUSEEVENTF_XUP, MOUSEINPUT, SendInput, VIRTUAL_KEY,
};
use windows::Win32::UI::Input::Pointer::{
    InjectSyntheticPointerInput, POINTER_FLAG_CANCELED, POINTER_FLAG_DOWN, POINTER_FLAG_INCONTACT,
    POINTER_FLAG_INRANGE, POINTER_FLAG_UP, POINTER_FLAG_UPDATE, POINTER_INFO, POINTER_PEN_INFO,
};
use windows::Win32::UI::WindowsAndMessaging::{
    GetSystemMetrics, PT_PEN, SM_CXVIRTUALSCREEN, SM_CYVIRTUALSCREEN, SM_XVIRTUALSCREEN,
    SM_YVIRTUALSCREEN,
};

// Standard Win32 pen flags/masks from winuser.h (PEN_FLAG_* / PEN_MASK_*).
const PEN_FLAG_INVERTED: u32 = 0x0000_0002;
const PEN_FLAG_ERASER: u32 = 0x0000_0004;
const PEN_MASK_PRESSURE: u32 = 0x0000_0001;
const PEN_MASK_ROTATION: u32 = 0x0000_0002;
const PEN_MASK_TILT_X: u32 = 0x0000_0004;
const PEN_MASK_TILT_Y: u32 = 0x0000_0008;

use super::keymap::{self, Key};

const KEY_CTRL_LEFT: Key = Key::Scan(0x1D, false);
const KEY_CTRL_RIGHT: Key = Key::Scan(0x1D, true);
const KEY_ALT_LEFT: Key = Key::Scan(0x38, false);
const KEY_ALT_RIGHT: Key = Key::Scan(0x38, true);
const KEY_DELETE: Key = Key::Scan(0x53, true);

fn has_ctrl_and_alt(pressed_keys: &HashSet<Key>) -> bool {
    let has_ctrl = pressed_keys.contains(&KEY_CTRL_LEFT) || pressed_keys.contains(&KEY_CTRL_RIGHT);
    let has_alt = pressed_keys.contains(&KEY_ALT_LEFT) || pressed_keys.contains(&KEY_ALT_RIGHT);
    has_ctrl && has_alt
}

/// 判断本次 `down == true` 按键是否为首次触发 `Ctrl+Alt+Del`
/// （要求 Ctrl 与 Alt 均处于按下状态、当前键为 Delete，且非按住不放产生的重复按键）。
pub(crate) fn is_ctrl_alt_del(pressed_keys: &HashSet<Key>, key: Key) -> bool {
    key == KEY_DELETE && !pressed_keys.contains(&KEY_DELETE) && has_ctrl_and_alt(pressed_keys)
}

pub struct WinInjector {
    keys: HashSet<Key>,
    buttons: HashSet<MouseButton>,
    batch: Vec<INPUT>,
    cancel_epoch: Arc<AtomicU64>,
    active_epoch: u64,
}

impl Default for WinInjector {
    fn default() -> Self {
        Self::with_cancel_epoch(Arc::new(AtomicU64::new(0)))
    }
}

impl WinInjector {
    pub fn with_cancel_epoch(cancel_epoch: Arc<AtomicU64>) -> Self {
        let active_epoch = cancel_epoch.load(Ordering::Acquire);
        Self {
            keys: HashSet::new(),
            buttons: HashSet::new(),
            batch: Vec::new(),
            cancel_epoch,
            active_epoch,
        }
    }
}

fn mouse(flags: MOUSE_EVENT_FLAGS, dx: i32, dy: i32, data: u32) -> INPUT {
    INPUT {
        r#type: INPUT_MOUSE,
        Anonymous: INPUT_0 {
            mi: MOUSEINPUT {
                dx,
                dy,
                mouseData: data,
                dwFlags: flags,
                time: 0,
                dwExtraInfo: 0,
            },
        },
    }
}

fn keybd(vk: u16, scan: u16, flags: KEYBD_EVENT_FLAGS) -> INPUT {
    INPUT {
        r#type: INPUT_KEYBOARD,
        Anonymous: INPUT_0 {
            ki: KEYBDINPUT {
                wVk: VIRTUAL_KEY(vk),
                wScan: scan,
                dwFlags: flags,
                time: 0,
                dwExtraInfo: 0,
            },
        },
    }
}

fn key_input(k: Key, down: bool) -> INPUT {
    let up = if down {
        KEYBD_EVENT_FLAGS(0)
    } else {
        KEYEVENTF_KEYUP
    };
    match k {
        Key::Scan(sc, ext) => {
            let ext = if ext {
                KEYEVENTF_EXTENDEDKEY
            } else {
                KEYBD_EVENT_FLAGS(0)
            };
            keybd(0, sc, KEYEVENTF_SCANCODE | ext | up)
        }
        Key::Vk(vk) => keybd(vk, 0, up),
    }
}

fn button_flags(b: MouseButton, down: bool) -> (MOUSE_EVENT_FLAGS, u32) {
    match (b, down) {
        (MouseButton::Left, true) => (MOUSEEVENTF_LEFTDOWN, 0),
        (MouseButton::Left, false) => (MOUSEEVENTF_LEFTUP, 0),
        (MouseButton::Right, true) => (MOUSEEVENTF_RIGHTDOWN, 0),
        (MouseButton::Right, false) => (MOUSEEVENTF_RIGHTUP, 0),
        (MouseButton::Middle, true) => (MOUSEEVENTF_MIDDLEDOWN, 0),
        (MouseButton::Middle, false) => (MOUSEEVENTF_MIDDLEUP, 0),
        (MouseButton::Back, true) => (MOUSEEVENTF_XDOWN, 1),
        (MouseButton::Back, false) => (MOUSEEVENTF_XUP, 1),
        (MouseButton::Forward, true) => (MOUSEEVENTF_XDOWN, 2),
        (MouseButton::Forward, false) => (MOUSEEVENTF_XUP, 2),
        // 不会用到：不认识的按钮不注入（见 handle）
        (MouseButton::Unknown(_), _) => (MOUSE_EVENT_FLAGS(0), 0),
    }
}

/// 把显示器内的归一化坐标换算为 SendInput 使用的虚拟桌面绝对坐标（0..=65535）。
fn to_absolute(d: &DisplayInfo, x: f32, y: f32) -> (i32, i32) {
    let (vx, vy, vw, vh) = crate::host::dpi_aware(|| unsafe {
        (
            GetSystemMetrics(SM_XVIRTUALSCREEN),
            GetSystemMetrics(SM_YVIRTUALSCREEN),
            GetSystemMetrics(SM_CXVIRTUALSCREEN).max(2),
            GetSystemMetrics(SM_CYVIRTUALSCREEN).max(2),
        )
    });
    let px = d.x as f64 + x.clamp(0.0, 1.0) as f64 * (d.width.max(1) - 1) as f64;
    let py = d.y as f64 + y.clamp(0.0, 1.0) as f64 * (d.height.max(1) - 1) as f64;
    let nx = ((px - vx as f64) * 65535.0 / (vw - 1) as f64).round() as i32;
    let ny = ((py - vy as f64) * 65535.0 / (vh - 1) as f64).round() as i32;
    (nx.clamp(0, 65535), ny.clamp(0, 65535))
}

impl WinInjector {
    pub fn handle(&mut self, events: &[InputEvent], display: &DisplayInfo) {
        self.active_epoch = self.cancel_epoch.load(Ordering::Acquire);
        self.batch.clear();
        let mut trigger_sas = false;
        let mut buttons_down_in_batch: HashSet<MouseButton> = HashSet::new();
        let mut keys_down_in_batch: HashSet<Key> = HashSet::new();
        for ev in events {
            if self.cancel_epoch.load(Ordering::Acquire) != self.active_epoch {
                self.batch.clear();
                return;
            }
            match ev {
                InputEvent::MouseMove { x, y, .. } => {
                    let (nx, ny) = to_absolute(display, *x, *y);
                    self.batch.push(mouse(
                        MOUSEEVENTF_MOVE | MOUSEEVENTF_ABSOLUTE | MOUSEEVENTF_VIRTUALDESK,
                        nx,
                        ny,
                        0,
                    ));
                }
                // 相对移动：和真鼠标一样注入（游戏读原始输入或者光标的位移都对得上），
                // 光标的移动按系统的指针速度 / 加速设置走
                InputEvent::MouseDelta { dx, dy } => {
                    self.batch.push(mouse(MOUSEEVENTF_MOVE, *dx, *dy, 0));
                }
                InputEvent::MouseButton { button, down } => {
                    // 不认识的按钮（对方版本新增的）HostStreams 已经滤掉了，这里再防一手
                    if !button.is_known() {
                        continue;
                    }
                    if *down {
                        self.buttons.insert(*button);
                        buttons_down_in_batch.insert(*button);
                    } else {
                        self.buttons.remove(button);
                        if buttons_down_in_batch.remove(button) {
                            self.flush();
                            let _ = INJECTOR.send(InjectOp::SleepMs {
                                ms: 28,
                                cancel: self.cancel_epoch.clone(),
                                expected_epoch: self.active_epoch,
                            });
                        }
                    }
                    let (f, data) = button_flags(*button, *down);
                    self.batch.push(mouse(f, 0, 0, data));
                }
                InputEvent::Wheel { dx, dy } => {
                    if *dy != 0 {
                        self.batch
                            .push(mouse(MOUSEEVENTF_WHEEL, 0, 0, *dy as i32 as u32));
                    }
                    if *dx != 0 {
                        self.batch
                            .push(mouse(MOUSEEVENTF_HWHEEL, 0, 0, *dx as i32 as u32));
                    }
                }
                InputEvent::Key { code, down } => {
                    let Some(k) = keymap::lookup(code) else {
                        continue;
                    };
                    if *down {
                        if is_ctrl_alt_del(&self.keys, k) {
                            self.keys.insert(k);
                            trigger_sas = true;
                            continue;
                        }
                        let is_repeat = !self.keys.insert(k);
                        // 按住 Ctrl+Alt+Del 期间的重复 Delete 按下：不再触发 SendSAS，也不向焦点窗口注入 Delete
                        if is_repeat && k == KEY_DELETE && has_ctrl_and_alt(&self.keys) {
                            continue;
                        }
                        keys_down_in_batch.insert(k);
                    } else if !self.keys.remove(&k) {
                        // 没按下过的键不发送抬起，避免干扰本地用户
                        continue;
                    } else if keys_down_in_batch.remove(&k) {
                        self.flush();
                        let _ = INJECTOR.send(InjectOp::SleepMs {
                            ms: 28,
                            cancel: self.cancel_epoch.clone(),
                            expected_epoch: self.active_epoch,
                        });
                    }
                    self.batch.push(key_input(k, *down));
                }
                InputEvent::Text { text } => {
                    for unit in text.encode_utf16() {
                        if self.cancel_epoch.load(Ordering::Acquire) != self.active_epoch {
                            self.batch.clear();
                            return;
                        }
                        self.flush();
                        self.batch.push(keybd(0, unit, KEYEVENTF_UNICODE));
                        self.flush();
                        let _ = INJECTOR.send(InjectOp::SleepMs {
                            ms: 18,
                            cancel: self.cancel_epoch.clone(),
                            expected_epoch: self.active_epoch,
                        });
                        self.batch
                            .push(keybd(0, unit, KEYEVENTF_UNICODE | KEYEVENTF_KEYUP));
                        self.flush();
                        let _ = INJECTOR.send(InjectOp::SleepMs {
                            ms: 22,
                            cancel: self.cancel_epoch.clone(),
                            expected_epoch: self.active_epoch,
                        });
                    }
                }
                InputEvent::ReleaseAll => {
                    self.push_release_all();
                    let _ = INJECTOR.send(InjectOp::ReleaseBatch(std::mem::take(&mut self.batch)));
                }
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
                    self.flush();
                    let px = (display.x as f64
                        + x.clamp(0.0, 1.0) as f64 * (display.width.max(1) - 1) as f64)
                        .round() as i32;
                    let py = (display.y as f64
                        + y.clamp(0.0, 1.0) as f64 * (display.height.max(1) - 1) as f64)
                        .round() as i32;
                    let (abs_x, abs_y) = to_absolute(display, *x, *y);
                    let _ = INJECTOR.send(InjectOp::Stylus {
                        px,
                        py,
                        abs_x,
                        abs_y,
                        pressure: *pressure,
                        tilt_x: *tilt_x,
                        tilt_y: *tilt_y,
                        twist: *twist,
                        phase: *phase,
                        eraser: *eraser,
                        pointer_id: *pointer_id,
                        cancel: self.cancel_epoch.clone(),
                        expected_epoch: self.active_epoch,
                    });
                }
                // 桌面被控端不声明触摸和系统操作（HostHello），控制端不会发；手柄由会话交给虚拟手柄（见 gamepad），不到这里
                InputEvent::Touch { .. }
                | InputEvent::System { .. }
                | InputEvent::Gamepad { .. }
                | InputEvent::GamepadRemoved { .. } => {}
            }
        }
        if trigger_sas {
            // 若控制端只发了按下（尚未抬起 Ctrl/Alt），切到安全桌面之前先释放当前桌面上的修饰键，避免返回后粘键
            for &k in &[KEY_CTRL_LEFT, KEY_CTRL_RIGHT, KEY_ALT_LEFT, KEY_ALT_RIGHT] {
                if self.keys.contains(&k) {
                    self.batch.push(key_input(k, false));
                }
            }
        }
        self.flush();
        if trigger_sas {
            let _ = INJECTOR.send(InjectOp::SendSas {
                cancel: self.cancel_epoch.clone(),
                expected_epoch: self.active_epoch,
            });
        }
    }

    fn push_release_all(&mut self) {
        for k in std::mem::take(&mut self.keys) {
            self.batch.push(key_input(k, false));
        }
        for b in std::mem::take(&mut self.buttons) {
            let (f, data) = button_flags(b, false);
            self.batch.push(mouse(f, 0, 0, data));
        }
    }

    pub fn release_all(&mut self) {
        self.batch.clear();
        self.push_release_all();
        let _ = INJECTOR.send(InjectOp::ReleaseBatch(std::mem::take(&mut self.batch)));
    }

    fn flush(&mut self) {
        if self.batch.is_empty() {
            return;
        }
        let _ = INJECTOR.send(InjectOp::Batch {
            inputs: std::mem::take(&mut self.batch),
            cancel: self.cancel_epoch.clone(),
            expected_epoch: self.active_epoch,
        });
    }
}

/// 动态加载 `sas.dll` 并调用 `SendSAS(FALSE)` 触发安全注意序列（Ctrl+Alt+Del）。
///
/// 普通 `SendInput` 无法合成 SAS；只有在 Windows 系统服务（SYSTEM）上下文中通过 `SendSAS(FALSE)`
/// 才能弹出安全桌面。动态加载避免在缺少 `sas.dll` 的环境下链接失败，任何失败都仅记录警告而不崩溃。
fn send_sas() {
    use windows::Win32::Foundation::{FALSE, FreeLibrary, HMODULE};
    use windows::Win32::System::LibraryLoader::{
        GetProcAddress, LOAD_LIBRARY_SEARCH_SYSTEM32, LoadLibraryExW,
    };
    use windows::core::{BOOL, s, w};

    struct LoadedLibrary(HMODULE);
    impl Drop for LoadedLibrary {
        fn drop(&mut self) {
            unsafe {
                let _ = FreeLibrary(self.0);
            }
        }
    }

    if !crate::winsvc::is_agent() {
        tracing::warn!(
            "Ctrl+Alt+Del requested outside the Windows service (SYSTEM) context; SendSAS may be ignored"
        );
    }

    let module = match unsafe { LoadLibraryExW(w!("sas.dll"), None, LOAD_LIBRARY_SEARCH_SYSTEM32) }
    {
        Ok(h) => LoadedLibrary(h),
        Err(e) => {
            tracing::warn!("failed to load sas.dll for Ctrl+Alt+Del: {e}");
            return;
        }
    };

    let Some(proc) = (unsafe { GetProcAddress(module.0, s!("SendSAS")) }) else {
        tracing::warn!("sas.dll does not export SendSAS");
        return;
    };

    // SAFETY: `sas.dll` 导出的 `SendSAS` 签名为 `VOID WINAPI SendSAS(BOOL AsUser)`；
    // `windows::core::BOOL` 为 `#[repr(transparent)] struct BOOL(pub i32)`，与 Win32 `BOOL` ABI 一致。
    let send_sas_fn = unsafe {
        std::mem::transmute::<unsafe extern "system" fn() -> isize, unsafe extern "system" fn(BOOL)>(
            proc,
        )
    };
    tracing::debug!("triggering Ctrl+Alt+Del via SendSAS(FALSE)");
    unsafe {
        send_sas_fn(FALSE);
    }
}

enum InjectOp {
    Batch {
        inputs: Vec<INPUT>,
        cancel: Arc<AtomicU64>,
        expected_epoch: u64,
    },
    ReleaseBatch(Vec<INPUT>),
    SleepMs {
        ms: u64,
        cancel: Arc<AtomicU64>,
        expected_epoch: u64,
    },
    SendSas {
        cancel: Arc<AtomicU64>,
        expected_epoch: u64,
    },
    Stylus {
        px: i32,
        py: i32,
        abs_x: i32,
        abs_y: i32,
        pressure: f32,
        tilt_x: i8,
        tilt_y: i8,
        twist: u16,
        phase: StylusPhase,
        eraser: bool,
        pointer_id: u32,
        cancel: Arc<AtomicU64>,
        expected_epoch: u64,
    },
}

#[derive(Default)]
struct SyntheticPen {
    device: Option<HSYNTHETICPOINTERDEVICE>,
    last_init_fail: Option<std::time::Instant>,
    in_range: bool,
    pen_down: bool,
    fallback_down: bool,
    last_px: i32,
    last_py: i32,
}

impl SyntheticPen {
    fn ensure_device(&mut self) -> Option<HSYNTHETICPOINTERDEVICE> {
        if self.device.is_some() {
            return self.device;
        }
        if self
            .last_init_fail
            .is_some_and(|t| t.elapsed() < std::time::Duration::from_secs(5))
        {
            return None;
        }
        match unsafe { CreateSyntheticPointerDevice(PT_PEN, 1, POINTER_FEEDBACK_DEFAULT) } {
            Ok(dev) => {
                self.device = Some(dev);
                self.last_init_fail = None;
                Some(dev)
            }
            Err(_) => {
                self.last_init_fail = Some(std::time::Instant::now());
                None
            }
        }
    }

    fn invalidate_device(&mut self) {
        self.in_range = false;
        self.pen_down = false;
        if let Some(dev) = self.device.take() {
            unsafe {
                DestroySyntheticPointerDevice(dev);
            }
        }
        self.last_init_fail = Some(std::time::Instant::now());
    }

    #[allow(clippy::too_many_arguments)]
    fn inject(
        &mut self,
        px: i32,
        py: i32,
        abs_x: i32,
        abs_y: i32,
        pressure: f32,
        tilt_x: i8,
        tilt_y: i8,
        twist: u16,
        phase: StylusPhase,
        eraser: bool,
        _pointer_id: u32,
    ) {
        self.last_px = px;
        self.last_py = py;

        // If the current stroke fell back to SendInput mouse down, finish this stroke on the
        // fallback path so MOUSEEVENTF_LEFTUP is never skipped if synthetic pen recovers mid-stroke.
        if !self.fallback_down
            && let Some(dev) = self.ensure_device()
        {
            let (pointer_flags, next_in_range, next_pen_down) = match phase {
                StylusPhase::Hover => (POINTER_FLAG_INRANGE | POINTER_FLAG_UPDATE, true, false),
                StylusPhase::Down => {
                    let flags = if self.pen_down {
                        POINTER_FLAG_INRANGE | POINTER_FLAG_INCONTACT | POINTER_FLAG_UPDATE
                    } else {
                        POINTER_FLAG_INRANGE | POINTER_FLAG_INCONTACT | POINTER_FLAG_DOWN
                    };
                    (flags, true, true)
                }
                StylusPhase::Move => {
                    let flags = if self.pen_down {
                        POINTER_FLAG_INRANGE | POINTER_FLAG_INCONTACT | POINTER_FLAG_UPDATE
                    } else {
                        POINTER_FLAG_INRANGE | POINTER_FLAG_UPDATE
                    };
                    (flags, true, self.pen_down)
                }
                StylusPhase::Up => {
                    if !self.pen_down {
                        return;
                    }
                    (POINTER_FLAG_INRANGE | POINTER_FLAG_UP, true, false)
                }
                StylusPhase::Cancel => {
                    if self.pen_down {
                        (POINTER_FLAG_CANCELED | POINTER_FLAG_UP, false, false)
                    } else if self.in_range {
                        (POINTER_FLAG_UPDATE, false, false)
                    } else {
                        return;
                    }
                }
                StylusPhase::Unknown(_) => return,
            };

            let pen_flags = if eraser {
                PEN_FLAG_INVERTED | PEN_FLAG_ERASER
            } else {
                0
            };
            let pen_pressure = if next_pen_down {
                (pressure.clamp(0.0, 1.0) * 1024.0).round() as u32
            } else {
                0
            };

            // Single-slot PT_PEN device (maxCount = 1): always use stable pointerId = 0 so
            // monotonically increasing WebKit PointerEvent.pointerId values never collide.
            let info = POINTER_TYPE_INFO {
                r#type: PT_PEN,
                Anonymous: POINTER_TYPE_INFO_0 {
                    penInfo: POINTER_PEN_INFO {
                        pointerInfo: POINTER_INFO {
                            pointerType: PT_PEN,
                            pointerId: 0,
                            pointerFlags: pointer_flags,
                            ptPixelLocation: POINT { x: px, y: py },
                            ..Default::default()
                        },
                        penFlags: pen_flags,
                        penMask: PEN_MASK_PRESSURE
                            | PEN_MASK_ROTATION
                            | PEN_MASK_TILT_X
                            | PEN_MASK_TILT_Y,
                        pressure: pen_pressure,
                        rotation: u32::from(twist % 360),
                        tiltX: i32::from(tilt_x.clamp(-90, 90)),
                        tiltY: i32::from(tilt_y.clamp(-90, 90)),
                    },
                },
            };

            if unsafe { InjectSyntheticPointerInput(dev, &[info]).is_ok() } {
                self.in_range = next_in_range;
                self.pen_down = next_pen_down;
                return;
            }
            // Injection failed (e.g. desktop switch / UIPI): destroy & recreate handle lazily,
            // and fall through to mouse fallback without committing synthetic pen_down state.
            self.invalidate_device();
        }

        // Graceful fallback to standard SendInput mouse when synthetic pen is unavailable.
        let mut fallback = vec![mouse(
            MOUSEEVENTF_MOVE | MOUSEEVENTF_ABSOLUTE | MOUSEEVENTF_VIRTUALDESK,
            abs_x,
            abs_y,
            0,
        )];
        match phase {
            StylusPhase::Down if !self.fallback_down => {
                self.fallback_down = true;
                fallback.push(mouse(MOUSEEVENTF_LEFTDOWN, 0, 0, 0));
            }
            StylusPhase::Up | StylusPhase::Cancel if self.fallback_down => {
                self.fallback_down = false;
                fallback.push(mouse(MOUSEEVENTF_LEFTUP, 0, 0, 0));
            }
            _ => {}
        }
        unsafe {
            SendInput(&fallback, std::mem::size_of::<INPUT>() as i32);
        }
    }

    fn release(&mut self) {
        if (self.pen_down || self.in_range)
            && let Some(dev) = self.device
        {
            let was_down = self.pen_down;
            self.pen_down = false;
            self.in_range = false;
            let flags = if was_down {
                POINTER_FLAG_CANCELED | POINTER_FLAG_UP
            } else {
                POINTER_FLAG_UPDATE
            };
            let info = POINTER_TYPE_INFO {
                r#type: PT_PEN,
                Anonymous: POINTER_TYPE_INFO_0 {
                    penInfo: POINTER_PEN_INFO {
                        pointerInfo: POINTER_INFO {
                            pointerType: PT_PEN,
                            pointerId: 0,
                            pointerFlags: flags,
                            ptPixelLocation: POINT {
                                x: self.last_px,
                                y: self.last_py,
                            },
                            ..Default::default()
                        },
                        ..Default::default()
                    },
                },
            };
            if unsafe { InjectSyntheticPointerInput(dev, &[info]).is_err() } {
                self.invalidate_device();
            }
        }
        if self.fallback_down {
            self.fallback_down = false;
            let up = [mouse(MOUSEEVENTF_LEFTUP, 0, 0, 0)];
            unsafe {
                SendInput(&up, std::mem::size_of::<INPUT>() as i32);
            }
        }
    }
}

#[inline]
fn op_cancelled(cancel: &AtomicU64, expected_epoch: u64) -> bool {
    cancel.load(Ordering::Acquire) != expected_epoch
}

/// 注入线程（第一次使用时启动，随进程退出）
static INJECTOR: LazyLock<mpsc::Sender<InjectOp>> = LazyLock::new(|| {
    let (tx, rx) = mpsc::channel::<InjectOp>();
    std::thread::Builder::new()
        .name("airhand-input".into())
        .spawn(move || {
            let mut pen = SyntheticPen::default();
            while let Ok(op) = rx.recv() {
                match op {
                    InjectOp::Batch {
                        inputs,
                        cancel,
                        expected_epoch,
                    } => {
                        if op_cancelled(&cancel, expected_epoch) {
                            continue;
                        }
                        crate::host::desktop::follow();
                        let _synth = crate::host::automation::idle::begin_synthetic();
                        crate::host::dpi_aware(|| unsafe {
                            SendInput(&inputs, std::mem::size_of::<INPUT>() as i32);
                        });
                    }
                    InjectOp::ReleaseBatch(inputs) => {
                        crate::host::desktop::follow();
                        let _synth = crate::host::automation::idle::begin_synthetic();
                        crate::host::dpi_aware(|| {
                            pen.release();
                            if !inputs.is_empty() {
                                unsafe {
                                    SendInput(&inputs, std::mem::size_of::<INPUT>() as i32);
                                }
                            }
                        });
                    }
                    InjectOp::SleepMs {
                        ms,
                        cancel,
                        expected_epoch,
                    } => {
                        if op_cancelled(&cancel, expected_epoch) {
                            continue;
                        }
                        std::thread::sleep(std::time::Duration::from_millis(ms));
                    }
                    InjectOp::SendSas {
                        cancel,
                        expected_epoch,
                    } => {
                        if op_cancelled(&cancel, expected_epoch) {
                            continue;
                        }
                        send_sas();
                    }
                    InjectOp::Stylus {
                        px,
                        py,
                        abs_x,
                        abs_y,
                        pressure,
                        tilt_x,
                        tilt_y,
                        twist,
                        phase,
                        eraser,
                        pointer_id,
                        cancel,
                        expected_epoch,
                    } => {
                        if op_cancelled(&cancel, expected_epoch) {
                            continue;
                        }
                        crate::host::desktop::follow();
                        let _synth = crate::host::automation::idle::begin_synthetic();
                        crate::host::dpi_aware(|| {
                            pen.inject(
                                px, py, abs_x, abs_y, pressure, tilt_x, tilt_y, twist, phase,
                                eraser, pointer_id,
                            );
                        });
                    }
                }
            }
        })
        .expect("spawn input thread");
    tx
});

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn key_constants_match_keymap() {
        assert_eq!(keymap::lookup("ControlLeft"), Some(KEY_CTRL_LEFT));
        assert_eq!(keymap::lookup("ControlRight"), Some(KEY_CTRL_RIGHT));
        assert_eq!(keymap::lookup("AltLeft"), Some(KEY_ALT_LEFT));
        assert_eq!(keymap::lookup("AltRight"), Some(KEY_ALT_RIGHT));
        assert_eq!(keymap::lookup("Delete"), Some(KEY_DELETE));
    }

    #[test]
    fn detects_ctrl_alt_del_combinations_without_repeat() {
        for ctrl in [KEY_CTRL_LEFT, KEY_CTRL_RIGHT] {
            for alt in [KEY_ALT_LEFT, KEY_ALT_RIGHT] {
                let mut pressed = HashSet::from([ctrl, alt]);
                assert!(is_ctrl_alt_del(&pressed, KEY_DELETE));
                // 按住 Delete 后的重复事件不再触发
                pressed.insert(KEY_DELETE);
                assert!(!is_ctrl_alt_del(&pressed, KEY_DELETE));
            }
        }
    }

    #[test]
    fn rejects_incomplete_or_unrelated_combos() {
        let empty = HashSet::new();
        assert!(!is_ctrl_alt_del(&empty, KEY_DELETE));

        let ctrl_only = HashSet::from([KEY_CTRL_LEFT]);
        assert!(!is_ctrl_alt_del(&ctrl_only, KEY_DELETE));

        let alt_only = HashSet::from([KEY_ALT_LEFT]);
        assert!(!is_ctrl_alt_del(&alt_only, KEY_DELETE));

        let ctrl_alt = HashSet::from([KEY_CTRL_LEFT, KEY_ALT_LEFT]);
        let key_a = keymap::lookup("KeyA").unwrap();
        assert!(!is_ctrl_alt_del(&ctrl_alt, key_a));
        assert!(!is_ctrl_alt_del(&ctrl_alt, KEY_CTRL_LEFT));
        assert!(!is_ctrl_alt_del(&ctrl_alt, KEY_ALT_LEFT));
    }
}
