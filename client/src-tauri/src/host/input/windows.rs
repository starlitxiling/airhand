//! Windows `SendInput` 注入。
//!
//! 注入在一个专用线程上进行：`SendInput` 只对调用线程所在的桌面有效，这个线程每次注入前都切到当前的输入桌面
//!（UAC 确认框、锁屏所在的安全桌面也一样，见 [`crate::host::desktop`]）。所有会话共用这个线程，事件按顺序注入。

mod window;
pub(super) use window::WindowInput;

use std::collections::HashSet;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, LazyLock, mpsc};

use airhand_proto::session::{DisplayInfo, InputEvent, MouseButton};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    INPUT, INPUT_0, INPUT_KEYBOARD, INPUT_MOUSE, KEYBD_EVENT_FLAGS, KEYBDINPUT,
    KEYEVENTF_EXTENDEDKEY, KEYEVENTF_KEYUP, KEYEVENTF_SCANCODE, KEYEVENTF_UNICODE,
    MOUSE_EVENT_FLAGS, MOUSEEVENTF_ABSOLUTE, MOUSEEVENTF_HWHEEL, MOUSEEVENTF_LEFTDOWN,
    MOUSEEVENTF_LEFTUP, MOUSEEVENTF_MIDDLEDOWN, MOUSEEVENTF_MIDDLEUP, MOUSEEVENTF_MOVE,
    MOUSEEVENTF_RIGHTDOWN, MOUSEEVENTF_RIGHTUP, MOUSEEVENTF_VIRTUALDESK, MOUSEEVENTF_WHEEL,
    MOUSEEVENTF_XDOWN, MOUSEEVENTF_XUP, MOUSEINPUT, SendInput, VIRTUAL_KEY,
};
use windows::Win32::UI::WindowsAndMessaging::{
    GetSystemMetrics, SM_CXVIRTUALSCREEN, SM_CYVIRTUALSCREEN, SM_XVIRTUALSCREEN, SM_YVIRTUALSCREEN,
};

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
                InputEvent::ReleaseAll => self.push_release_all(),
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
        if !self.batch.is_empty() {
            let _ = INJECTOR.send(InjectOp::ReleaseBatch(std::mem::take(&mut self.batch)));
        }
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
                        crate::host::dpi_aware(|| unsafe {
                            SendInput(&inputs, std::mem::size_of::<INPUT>() as i32);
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
