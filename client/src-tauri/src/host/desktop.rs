//! Windows：让当前线程跟随"输入桌面"。
//!
//! 同一个会话里有好几个桌面：平时是用户的 `Default`，UAC 提权确认框、锁屏、登录界面、Ctrl+Alt+Del 界面在安全桌面
//! `Winlogon` 上，屏幕保护在 `Screen-saver` 上。DXGI 桌面复制和 `SendInput` 都只对**调用线程所在的桌面**有效，
//! 而线程默认待在进程启动时的桌面上，所以采集线程和注入线程在用之前都要切到当前接收输入的桌面上。
//!
//! 只有 SYSTEM 账户能打开安全桌面：Windows 安装版的被控端以 SYSTEM 身份运行在用户的会话里（见 `crate::winsvc`），
//! 所以能采集和操作 UAC 确认框、锁屏和登录界面；直接运行的调试构建打不开它们，切换失败时保持原样。
//!
//! 线程上有窗口或者钩子时不能切换桌面，所以只在专用的线程上调用（采集线程、注入线程）。

use std::cell::Cell;
use std::sync::{LazyLock, mpsc};
use std::time::{Duration, Instant};

use airhand_proto::session::DisplayInfo;

use tracing::{debug, warn};
use windows::Win32::Foundation::{GENERIC_ALL, HANDLE};
use windows::Win32::System::Power::{
    ES_CONTINUOUS, ES_DISPLAY_REQUIRED, ES_SYSTEM_REQUIRED, EXECUTION_STATE,
    SetThreadExecutionState,
};
use windows::Win32::System::StationsAndDesktops::{
    CloseDesktop, DESKTOP_ACCESS_FLAGS, DESKTOP_CONTROL_FLAGS, GetThreadDesktop,
    GetUserObjectInformationW, HDESK, OpenInputDesktop, SetThreadDesktop, UOI_NAME,
};
use windows::Win32::System::Threading::GetCurrentThreadId;
use windows::Win32::UI::Input::KeyboardAndMouse::{
    INPUT, INPUT_0, INPUT_MOUSE, MOUSEEVENTF_MOVE, MOUSEINPUT, SendInput,
};

thread_local! {
    /// 本线程切换过去的桌面（切到下一个桌面之后才能关闭它）
    static ATTACHED: Cell<Option<HDESK>> = const { Cell::new(None) };
    /// 防止 `on_input_desktop` 内部嵌套调用同一工作线程造成自死锁
    static IN_DESKTOP_WORKER: Cell<bool> = const { Cell::new(false) };
}

type DesktopJob = Box<dyn FnOnce() + Send + 'static>;

/// 专用输入桌面执行线程（Windows 服务态下随时自动切到当前活跃输入桌面——含锁屏 Winlogon / UAC 安全桌面），
/// 供 `SetDisplayConfig` / `QueryDisplayConfig` / `DXGI` 虚拟屏挂载与拓扑切换在锁屏态下零 `ERROR_ACCESS_DENIED` 执行，
/// 同时不污染 Tokio 阻塞线程池、不泄漏 `HDESK` 句柄。
static DESKTOP_WORKER: LazyLock<Option<mpsc::Sender<DesktopJob>>> = LazyLock::new(|| {
    let (tx, rx) = mpsc::channel::<DesktopJob>();
    match std::thread::Builder::new()
        .name("airhand-win-desktop-ops".into())
        .spawn(move || {
            IN_DESKTOP_WORKER.with(|c| c.set(true));
            while let Ok(job) = rx.recv() {
                follow();
                job();
            }
            IN_DESKTOP_WORKER.with(|c| c.set(false));
        }) {
        Ok(_) => Some(tx),
        Err(e) => {
            warn!("failed to spawn Windows input-desktop worker thread: {e}");
            None
        }
    }
});

/// 在当前活跃输入桌面（含锁屏 `Winlogon`）上同步执行闭包 `f` 并返回结果（支持嵌套重入，绝不死锁）。
pub fn on_input_desktop<T: Send + 'static>(f: impl FnOnce() -> T + Send + 'static) -> T {
    if IN_DESKTOP_WORKER.with(Cell::get) {
        follow();
        return f();
    }
    let Some(tx) = DESKTOP_WORKER.as_ref() else {
        return f();
    };
    let (res_tx, res_rx) = mpsc::sync_channel::<T>(1);
    let job: DesktopJob = Box::new(move || {
        let out = f();
        let _ = res_tx.send(out);
    });
    match tx.send(job) {
        Ok(()) => res_rx
            .recv()
            .expect("Windows input-desktop worker exited unexpectedly"),
        Err(mpsc::SendError(job)) => {
            job();
            res_rx
                .recv()
                .expect("inline input-desktop job did not produce a result")
        }
    }
}

fn name(desk: HDESK) -> Option<String> {
    let mut buf = [0u16; 128];
    let mut needed = 0u32;
    unsafe {
        GetUserObjectInformationW(
            HANDLE(desk.0),
            UOI_NAME,
            Some(buf.as_mut_ptr().cast()),
            (buf.len() * 2) as u32,
            Some(&mut needed),
        )
        .ok()?;
    }
    let len = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
    Some(String::from_utf16_lossy(&buf[..len]))
}

/// 把当前线程切到输入桌面。返回线程现在是否在输入桌面上（打不开输入桌面、切换失败时为 false）。
pub fn follow() -> bool {
    unsafe {
        let Ok(input) = OpenInputDesktop(
            DESKTOP_CONTROL_FLAGS(0),
            false,
            DESKTOP_ACCESS_FLAGS(GENERIC_ALL.0),
        ) else {
            return false;
        };
        let current = GetThreadDesktop(GetCurrentThreadId()).ok();
        let target = name(input);
        if target.is_some() && current.and_then(name) == target {
            let _ = CloseDesktop(input);
            return true;
        }
        if let Err(e) = SetThreadDesktop(input) {
            debug!("can't switch to the input desktop {target:?}: {e}");
            let _ = CloseDesktop(input);
            return false;
        }
        debug!("switched to the input desktop {target:?}");
        if let Some(old) = ATTACHED.replace(Some(input)) {
            let _ = CloseDesktop(old);
        }
        true
    }
}

/// 应用会话只在普通用户桌面工作；绝不跟随输入切到登录界面或 UAC。
pub fn user_desktop() -> bool {
    unsafe {
        let Ok(input) = OpenInputDesktop(
            DESKTOP_CONTROL_FLAGS(0),
            false,
            windows::Win32::System::StationsAndDesktops::DESKTOP_READOBJECTS,
        ) else {
            return false;
        };
        let target = name(input);
        let _ = CloseDesktop(input);
        target
            .as_deref()
            .is_some_and(|s| s.eq_ignore_ascii_case("Default"))
            && GetThreadDesktop(GetCurrentThreadId()).ok().and_then(name) == target
    }
}

// ───────────────────────────── 显示器唤醒与防息屏 ─────────────────────────────

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum WakeAction {
    /// 需要保持常亮并唤醒显示器（每次新会话进入或显式 pulse）
    KeepAwakeAndNudge,
    /// 最后一个会话退出，恢复系统默认的息屏/休眠策略
    RestoreDefault,
    /// 仍有其它会话活跃或尚未持有守护，无需变更系统状态
    Noop,
}

#[derive(Default)]
struct WakeTracker {
    active: usize,
}

impl WakeTracker {
    fn acquire(&mut self) -> WakeAction {
        self.active += 1;
        WakeAction::KeepAwakeAndNudge
    }

    fn pulse(&self) -> WakeAction {
        if self.active > 0 {
            WakeAction::KeepAwakeAndNudge
        } else {
            WakeAction::Noop
        }
    }

    fn release(&mut self) -> WakeAction {
        if self.active == 0 {
            return WakeAction::Noop;
        }
        self.active -= 1;
        if self.active == 0 {
            WakeAction::RestoreDefault
        } else {
            WakeAction::Noop
        }
    }
}

enum WakeCmd {
    Acquire(mpsc::SyncSender<()>),
    Pulse,
    Release,
}

fn set_keep_awake(keep_awake: bool) {
    let flags = if keep_awake {
        ES_CONTINUOUS | ES_DISPLAY_REQUIRED | ES_SYSTEM_REQUIRED
    } else {
        ES_CONTINUOUS
    };
    let prev = unsafe { SetThreadExecutionState(flags) };
    if prev == EXECUTION_STATE(0) {
        warn!(keep_awake, "SetThreadExecutionState failed");
    }
}

/// 通过零位移鼠标事件点亮已息屏的显示器：不移动光标、无按键副作用，
/// 在 SYSTEM 服务模式下切到当前输入桌面（含锁屏/Winlogon）同样有效。
fn nudge_display() {
    follow();
    let _synth = crate::host::automation::idle::begin_synthetic();
    let input = INPUT {
        r#type: INPUT_MOUSE,
        Anonymous: INPUT_0 {
            mi: MOUSEINPUT {
                dx: 0,
                dy: 0,
                mouseData: 0,
                dwFlags: MOUSEEVENTF_MOVE,
                time: 0,
                dwExtraInfo: 0,
            },
        },
    };
    let sent = unsafe { SendInput(&[input], std::mem::size_of::<INPUT>() as i32) };
    if sent == 0 {
        debug!("zero-delta SendInput wake nudge returned 0");
    }
}

/// 专用的电源状态维护线程：`SetThreadExecutionState(ES_CONTINUOUS | ...)` 是线程级的，
/// 必须在同一条线程上设置并在所有远控会话结束时用 `ES_CONTINUOUS` 恢复；
/// 同时避免在短生命周期线程上反复 `OpenInputDesktop` 造成桌面句柄泄漏。
static WAKE_WORKER: LazyLock<Option<mpsc::Sender<WakeCmd>>> = LazyLock::new(|| {
    let (tx, rx) = mpsc::channel::<WakeCmd>();
    match std::thread::Builder::new()
        .name("airhand-win-wake".into())
        .spawn(move || {
            let mut tracker = WakeTracker::default();
            while let Ok(cmd) = rx.recv() {
                match cmd {
                    WakeCmd::Acquire(done) => {
                        if tracker.acquire() == WakeAction::KeepAwakeAndNudge {
                            set_keep_awake(true);
                            nudge_display();
                        }
                        let _ = done.send(());
                    }
                    WakeCmd::Pulse => {
                        if tracker.pulse() == WakeAction::KeepAwakeAndNudge {
                            set_keep_awake(true);
                            nudge_display();
                        }
                    }
                    WakeCmd::Release => {
                        if tracker.release() == WakeAction::RestoreDefault {
                            set_keep_awake(false);
                        }
                    }
                }
            }
            if tracker.active > 0 {
                set_keep_awake(false);
            }
        }) {
        Ok(_) => Some(tx),
        Err(e) => {
            warn!("failed to spawn Windows display wake thread: {e}");
            None
        }
    }
});

/// 远控会话期间的显示器唤醒与防息屏守护（RAII）：
/// 建立会话时阻止息屏/休眠并点亮显示器，会话结束（Drop）时自动恢复系统默认电源策略。
pub struct DisplayWakeGuard {
    active: bool,
}

impl DisplayWakeGuard {
    pub fn acquire() -> Self {
        let Some(tx) = WAKE_WORKER.as_ref() else {
            return Self { active: false };
        };
        let (done_tx, done_rx) = mpsc::sync_channel(1);
        if tx.send(WakeCmd::Acquire(done_tx)).is_err() {
            warn!("Windows display wake worker stopped unexpectedly");
            return Self { active: false };
        }
        match done_rx.recv_timeout(Duration::from_secs(2)) {
            Ok(()) => Self { active: true },
            Err(mpsc::RecvTimeoutError::Timeout) => {
                warn!("timed out waiting for Windows display wake worker");
                Self { active: true }
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                warn!("Windows display wake worker exited before acknowledging acquire");
                Self { active: false }
            }
        }
    }

    /// 再次触发显示器唤醒（例如显示器尚未就绪时由会话定时重试）。
    pub fn pulse(&self) {
        if !self.active {
            return;
        }
        if let Some(tx) = WAKE_WORKER.as_ref() {
            let _ = tx.send(WakeCmd::Pulse);
        }
    }
}

impl Drop for DisplayWakeGuard {
    fn drop(&mut self) {
        if !self.active {
            return;
        }
        self.active = false;
        if let Some(tx) = WAKE_WORKER.as_ref() {
            let _ = tx.send(WakeCmd::Release);
        }
    }
}

const WIN_WAKE_POLL: Duration = Duration::from_millis(60);
const WIN_WAKE_PHYSICAL_TIMEOUT: Duration = Duration::from_millis(2600);
const WIN_WAKE_HEADLESS_TIMEOUT: Duration = Duration::from_millis(600);

/// 唤醒后自适应等待显示器就绪：
/// * 已有活跃显示器时立即返回；
/// * 若检测到存在物理显示器目标（例如 DP/HDMI 大屏刚从 Modern Standby/S3 唤醒），最多等 2.6 秒并在 500ms/1500ms 重推唤醒；
/// * 若当前没有任何可用物理目标（例如合盖拔线无外接屏），600ms 快速退出，让会话立即挂载按需虚拟屏。
pub fn wait_for_displays(guard: &DisplayWakeGuard) -> Vec<DisplayInfo> {
    let list = crate::host::capture::displays();
    if !list.is_empty() {
        return list;
    }
    let has_physical = crate::host::vdisplay::has_any_physical_target();
    let timeout = if has_physical {
        WIN_WAKE_PHYSICAL_TIMEOUT
    } else {
        WIN_WAKE_HEADLESS_TIMEOUT
    };
    let started = Instant::now();
    let mut repulsed = 0u8;
    while started.elapsed() < timeout {
        std::thread::sleep(WIN_WAKE_POLL);
        let list = crate::host::capture::displays();
        if !list.is_empty() {
            tracing::info!(
                elapsed_ms = started.elapsed().as_millis() as u64,
                displays = list.len(),
                "Windows displays became active after wake"
            );
            return list;
        }
        let elapsed = started.elapsed();
        if has_physical
            && ((repulsed == 0 && elapsed >= Duration::from_millis(500))
                || (repulsed == 1 && elapsed >= Duration::from_millis(1500)))
        {
            repulsed += 1;
            guard.pulse();
        }
    }
    Vec::new()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wake_tracker_refcounts_concurrent_sessions() {
        let mut tracker = WakeTracker::default();
        assert_eq!(tracker.pulse(), WakeAction::Noop);
        assert_eq!(tracker.release(), WakeAction::Noop);

        assert_eq!(tracker.acquire(), WakeAction::KeepAwakeAndNudge);
        assert_eq!(tracker.pulse(), WakeAction::KeepAwakeAndNudge);
        assert_eq!(tracker.acquire(), WakeAction::KeepAwakeAndNudge);

        // 还有 1 个会话活跃：不恢复默认电源策略
        assert_eq!(tracker.release(), WakeAction::Noop);
        assert_eq!(tracker.pulse(), WakeAction::KeepAwakeAndNudge);

        // 最后一个会话结束：恢复默认电源策略
        assert_eq!(tracker.release(), WakeAction::RestoreDefault);
        assert_eq!(tracker.pulse(), WakeAction::Noop);
        // 再次 release 不下溢
        assert_eq!(tracker.release(), WakeAction::Noop);
    }
}
