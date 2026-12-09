//! 控制端的手柄（见 `airhand_proto::session` 的"手柄"）：在本机插上虚拟的有线 Xbox 360 手柄，游戏看到的就是
//! 一个插在 USB 上的真手柄（XInput、DirectInput、Windows.Gaming.Input、SDL、Steam、evdev……）。
//!
//! 用的是 [airhand-dock](https://github.com/sqlpxc/airhand-dock)：Windows 经 usbip-win2（要先装好，不用管理员权限，
//! 系统服务里的被控端也能用），Linux 是 root 时经 vhci-hcd，不是 root 时经 uinput（要能读写 `/dev/uinput`）。
//! macOS 没有办法插虚拟手柄：告诉控制端不支持。
//!
//! * 虚拟手柄属于控制端（按它在端到端握手里的身份），不属于某一个会话：同一个控制端断线重连之后接着用原来的
//!   几个手柄，游戏不会以为手柄断开了。控制端的最后一个会话结束时：正常结束的（控制端断开、本机断开了它）
//!   马上拔掉（[`ended`]）；断掉的等 [`KEEP`]，这期间连回来就接着用，等不到再拔掉；
//! * 会话收到手柄的状态就交给虚拟手柄（[`Gamepads::handle`]：状态变了才给系统一个报告，很快），第一次收到某个手柄时
//!   创建它、交给插拔线程去插（插一个要几十毫秒，usbip-win2 最多等 10 秒），插上之前收到的状态插上时一起给系统；
//! * 插拔都在一个线程上（[`worker`]）：拔掉要等系统放开设备（最多两秒），不能在会话的任务里等。插不上的手柄
//!   [`RETRY`] 之后再收到它的状态时再试；
//! * 游戏让手柄震动（airhand-dock 的回调，在 USB/IP 连接的线程上）：发给这个控制端最新的会话（`HostMsg::Rumble`，
//!   每个手柄只留最新值）；
//! * 能不能接是整台电脑的事（[`status`]）：会话开始时看一次（不插手柄），插不上时变成插不上的原因，插上了又变回
//!   能接；每个会话把变化告诉自己的控制端。缺驱动、没有权限时会话定时再看（[`probe`]），例如对方刚装好 usbip-win2。

use airhand_proto::session::{GamepadSupport, InputEvent};
use tokio::sync::watch;

/// 这台电脑能不能接手柄，以及出错时的技术信息（英文）
pub type Status = (GamepadSupport, Option<String>);

/// 控制端的身份（端到端握手里的公钥）
pub type Controller = [u8; 32];

/// 控制端的会话断掉之后（不是它自己断开的），它的虚拟手柄留这么久，等它重连（和远程控制结束的等待一样，见 `ending`）
#[allow(dead_code)]
pub const KEEP: std::time::Duration = std::time::Duration::from_secs(30);

/// 插不上的手柄过这么久再试
#[cfg_attr(not(any(windows, target_os = "linux")), allow(dead_code))]
const RETRY: std::time::Duration = std::time::Duration::from_secs(5);

/// 这台电脑现在能不能接手柄。还没看过时（[`probe`]）是不支持
static STATUS: std::sync::LazyLock<watch::Sender<Status>> =
    std::sync::LazyLock::new(|| watch::Sender::new((GamepadSupport::Unsupported, None)));

/// 能不能接手柄变了（插不上、又插上了、装好了驱动……）
pub fn status_changes() -> watch::Receiver<Status> {
    STATUS.subscribe()
}

/// 现在能不能接手柄（上次 [`probe`] 或者插手柄时知道的）
pub fn status() -> Status {
    STATUS.borrow().clone()
}

#[cfg_attr(not(any(windows, target_os = "linux")), allow(dead_code))]
fn set_status(s: Status) {
    STATUS.send_if_modified(|now| {
        let changed = *now != s;
        *now = s;
        changed
    });
}

/// 看一下这台电脑能不能接手柄（不插手柄、没有副作用），记下来。会阻塞（Windows 上要打开 usbip-win2 的设备）：
/// 不要在异步任务里直接调用
pub fn probe() -> Status {
    let s = imp::probe();
    set_status(s.clone());
    s
}

/// 这个状态是缺了什么（驱动、权限）：会话定时再看一下，装好了就能用
pub fn missing(s: &Status) -> bool {
    matches!(s.0, GamepadSupport::NoDriver | GamepadSupport::NoPermission)
}

/// 一个会话里控制端的手柄。丢掉时（会话结束）离开：见模块说明
pub struct Gamepads {
    #[cfg(any(windows, target_os = "linux"))]
    inner: imp::Session,
}

impl Gamepads {
    /// 控制端 `controller` 的会话 `session_id`：震动从 `out` 发给它
    #[allow(unused_variables)]
    pub fn new(controller: Controller, session_id: u64, out: airhand_link::host::Outbox) -> Self {
        Self {
            #[cfg(any(windows, target_os = "linux"))]
            inner: imp::Session::new(controller, session_id, out),
        }
    }

    /// 控制端确认了握手：从现在起这个控制端的手柄震动发给这个会话。确认之前（可能是重放的握手消息）不接手，
    /// 第一次收到手柄的输入时也算
    pub fn confirmed(&mut self) {
        #[cfg(any(windows, target_os = "linux"))]
        self.inner.join();
    }

    /// 一批输入里和手柄有关的：手柄的状态、拔掉了，以及"释放所有按键"（手柄都放回原位）。别的不管
    #[allow(unused_variables)]
    pub fn handle(&mut self, events: &[InputEvent]) {
        #[cfg(any(windows, target_os = "linux"))]
        self.inner.handle(events);
    }
}

/// 会话结束了：`normal` 是正常结束的（控制端断开、本机断开了它）。这个控制端没有别的会话了的话，马上拔掉它的
/// 手柄，不等它重连（会话断掉的，丢掉 [`Gamepads`] 时已经开始等了）
#[allow(unused_variables)]
pub fn ended(session_id: u64, normal: bool) {
    #[cfg(any(windows, target_os = "linux"))]
    if normal {
        imp::ended(session_id);
    }
}

/// 这批输入里有没有手柄的事件（没有的话不用交给 [`Gamepads`]）
pub fn involves_gamepads(events: &[InputEvent]) -> bool {
    events.iter().any(|e| {
        matches!(
            e,
            InputEvent::Gamepad { .. } | InputEvent::GamepadRemoved { .. } | InputEvent::ReleaseAll
        )
    })
}

#[cfg(not(any(windows, target_os = "linux")))]
mod imp {
    use super::Status;
    use airhand_proto::session::GamepadSupport;

    /// macOS：没有虚拟 USB 设备（或者 uinput）这样的办法插手柄
    pub fn probe() -> Status {
        (GamepadSupport::Unsupported, None)
    }
}

#[cfg(any(windows, target_os = "linux"))]
mod imp {
    use std::collections::HashMap;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::sync::{LazyLock, Mutex, MutexGuard, mpsc};
    use std::time::Instant;

    use airhand_dock::{BackendKind, Buttons, Dock, ErrorKind, GamepadState, Plugged, Xbox360};
    use airhand_link::host::Outbox;
    use airhand_proto::session::{GamepadSupport, HostMsg, InputEvent, MAX_GAMEPADS};
    use tracing::{info, warn};

    use super::{Controller, KEEP, RETRY, Status, set_status};

    pub fn probe() -> Status {
        let s = Dock::status(BackendKind::Auto);
        if s.available {
            (GamepadSupport::Ready, None)
        } else {
            (support(s.reason), s.problem)
        }
    }

    /// airhand-dock 说的原因 → 告诉控制端的
    fn support(reason: Option<ErrorKind>) -> GamepadSupport {
        match reason {
            Some(ErrorKind::BackendUnavailable) => GamepadSupport::NoDriver,
            Some(ErrorKind::PermissionDenied) => GamepadSupport::NoPermission,
            Some(ErrorKind::Unsupported) => GamepadSupport::Unsupported,
            _ => GamepadSupport::Failed,
        }
    }

    /// 一个虚拟手柄
    struct Pad {
        device: Xbox360,
        /// 插拔线程插好之后放进来。丢掉它就是拔掉（会阻塞）：只在插拔线程上丢（[`discard`]）
        plugged: Option<Plugged>,
        /// 插拔线程正在插
        plugging: bool,
        /// 插不上：这之前不再试
        retry_at: Option<Instant>,
        /// 认出插拔线程插好的是不是还是这一个（插的期间可能被拔掉、又换了一个）
        generation: u64,
    }

    /// 一个控制端（按身份）的虚拟手柄和会话
    struct Owner {
        /// 它的会话和发给它的队列（震动发给最后一个）
        sessions: Vec<(u64, Outbox)>,
        pads: [Option<Pad>; MAX_GAMEPADS as usize],
        /// 最后离开的会话（[`ended`] 据此认出它）
        last_session: u64,
    }

    impl Owner {
        fn take_pads(&mut self) -> Vec<Pad> {
            self.pads.iter_mut().filter_map(Option::take).collect()
        }
    }

    static OWNERS: LazyLock<Mutex<HashMap<Controller, Owner>>> = LazyLock::new(Mutex::default);
    static GENERATION: AtomicU64 = AtomicU64::new(1);

    fn owners() -> MutexGuard<'static, HashMap<Controller, Owner>> {
        OWNERS.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// 插拔线程的活
    enum Job {
        Plug {
            controller: Controller,
            index: u8,
            generation: u64,
            device: Xbox360,
        },
        /// 拔掉（丢掉）这些
        Discard(Vec<Pad>),
    }

    static WORKER: Mutex<Option<mpsc::Sender<Job>>> = Mutex::new(None);

    /// 交给插拔线程（第一次用时启动它）
    fn submit(job: Job) {
        let mut w = WORKER.lock().unwrap_or_else(|e| e.into_inner());
        // 线程意外结束了（不会发生）就再起一个
        let job = match w.as_ref() {
            Some(tx) => match tx.send(job) {
                Ok(()) => return,
                Err(mpsc::SendError(job)) => job,
            },
            None => job,
        };
        let (tx, rx) = mpsc::channel();
        match std::thread::Builder::new()
            .name("airhand-gamepads".into())
            .spawn(move || worker(rx))
        {
            Ok(_) => {
                let _ = tx.send(job);
                *w = Some(tx);
            }
            Err(e) => warn!("can't start the gamepad thread: {e}"),
        }
    }

    /// 拔掉这些手柄：在插拔线程上（拔掉会阻塞）
    fn discard(pads: Vec<Pad>) {
        if pads.iter().any(|p| p.plugged.is_some()) {
            submit(Job::Discard(pads));
        }
    }

    /// 插拔线程：整个进程一个，插拔都在这里一个一个做。airhand-dock 的 [`Dock`] 也在这里，第一次插手柄时打开
    /// （Windows 上会顺便拔掉之前崩溃的进程留下的），之后一直留着
    fn worker(rx: mpsc::Receiver<Job>) {
        let mut dock: Option<Dock> = None;
        for job in rx {
            match job {
                Job::Plug {
                    controller,
                    index,
                    generation,
                    device,
                } => {
                    let result = match &dock {
                        Some(d) => Ok(d.clone()),
                        None => Dock::new().inspect(|d| {
                            info!(backend = %d.backend(), "opened the gamepad dock");
                            dock = Some(d.clone());
                        }),
                    }
                    .and_then(|d| d.plug(&device));
                    let mut owners = owners();
                    let pad = owners
                        .get_mut(&controller)
                        .and_then(|o| o.pads[index as usize].as_mut())
                        .filter(|p| p.generation == generation);
                    match (result, pad) {
                        (Ok(plugged), Some(pad)) => {
                            info!(pad = index, ?plugged, "plugged a virtual gamepad");
                            pad.plugged = Some(plugged);
                            pad.plugging = false;
                            drop(owners);
                            set_status((GamepadSupport::Ready, None));
                        }
                        // 插的期间拔掉了（控制端拔掉了手柄、会话结束了）
                        (Ok(plugged), None) => {
                            drop(owners);
                            drop(plugged);
                        }
                        (Err(e), pad) => {
                            if let Some(pad) = pad {
                                pad.plugging = false;
                                pad.retry_at = Some(Instant::now() + RETRY);
                            }
                            drop(owners);
                            warn!(pad = index, "can't plug a virtual gamepad: {e}");
                            set_status((support(Some(e.kind())), Some(e.to_string())));
                        }
                    }
                }
                Job::Discard(pads) => drop(pads),
            }
        }
    }

    /// 游戏让第 `index` 个手柄震动（airhand-dock 的回调，在 USB/IP 连接的线程上）：发给这个控制端最新的会话
    fn rumble(controller: &Controller, index: u8, generation: u64, large: u8, small: u8) {
        let out = {
            let owners = owners();
            let Some(owner) = owners.get(controller) else {
                return;
            };
            // 已经换成另一个手柄了（这是旧的拔掉时的回调）
            if owner.pads[index as usize]
                .as_ref()
                .is_none_or(|p| p.generation != generation)
            {
                return;
            }
            owner.sessions.last().map(|(_, out)| out.clone())
        };
        if let Some(out) = out {
            let _ = out.send(&HostMsg::Rumble {
                pad: index,
                large,
                small,
            });
        }
    }

    /// 一个会话：见 [`super::Gamepads`]
    pub struct Session {
        controller: Controller,
        session_id: u64,
        /// 还没接手时拿着（接手时放进 [`OWNERS`]）
        out: Option<Outbox>,
    }

    impl Session {
        pub fn new(controller: Controller, session_id: u64, out: Outbox) -> Self {
            Self {
                controller,
                session_id,
                out: Some(out),
            }
        }

        /// 接手这个控制端的手柄：它的震动发给这个会话；在等它重连的手柄不再等了
        pub fn join(&mut self) {
            let Some(out) = self.out.take() else { return };
            let mut owners = owners();
            let owner = owners.entry(self.controller).or_insert_with(|| Owner {
                sessions: Vec::new(),
                pads: Default::default(),
                last_session: 0,
            });
            if owner.sessions.is_empty() && owner.pads.iter().any(Option::is_some) {
                info!(
                    session_id = self.session_id,
                    "the controller is back, it keeps its virtual gamepads"
                );
            }
            owner.sessions.push((self.session_id, out));
        }

        pub fn handle(&mut self, events: &[InputEvent]) {
            for e in events {
                match *e {
                    InputEvent::Gamepad {
                        pad,
                        buttons,
                        left_trigger,
                        right_trigger,
                        left_x,
                        left_y,
                        right_x,
                        right_y,
                    } => self.set(
                        pad,
                        GamepadState {
                            buttons: Buttons(buttons),
                            left_trigger,
                            right_trigger,
                            left_x,
                            left_y,
                            right_x,
                            right_y,
                        },
                    ),
                    InputEvent::GamepadRemoved { pad } => self.remove(pad),
                    InputEvent::ReleaseAll => self.neutral(),
                    _ => {}
                }
            }
        }

        /// 第 `index` 个手柄现在是 `state`：还没有就创建它、交给插拔线程去插
        fn set(&mut self, index: u8, state: GamepadState) {
            if index >= MAX_GAMEPADS {
                return;
            }
            self.join();
            let mut job = None;
            let device = {
                let mut owners = owners();
                let Some(owner) = owners.get_mut(&self.controller) else {
                    return;
                };
                let pad = owner.pads[index as usize].get_or_insert_with(|| {
                    let generation = GENERATION.fetch_add(1, Ordering::Relaxed);
                    let device = Xbox360::new();
                    let controller = self.controller;
                    // 刚创建的手柄还没有连接，设置回调不会等谁（见 Xbox360::on_output）
                    device.on_output(move |o| {
                        rumble(&controller, index, generation, o.large_motor, o.small_motor)
                    });
                    Pad {
                        device,
                        plugged: None,
                        plugging: false,
                        retry_at: None,
                        generation,
                    }
                });
                let now = Instant::now();
                if pad.plugged.is_none() && !pad.plugging && pad.retry_at.is_none_or(|t| now >= t) {
                    pad.plugging = true;
                    pad.retry_at = None;
                    job = Some(Job::Plug {
                        controller: self.controller,
                        index,
                        generation: pad.generation,
                        device: pad.device.clone(),
                    });
                }
                pad.device.clone()
            };
            // 不拿着锁：状态变了会马上给系统一个报告（经 USB/IP 连接写出去）
            device.set_state(&state);
            if let Some(job) = job {
                submit(job);
            }
        }

        /// 控制端拔掉了第 `index` 个手柄
        fn remove(&mut self, index: u8) {
            if index >= MAX_GAMEPADS {
                return;
            }
            let pad = owners()
                .get_mut(&self.controller)
                .and_then(|o| o.pads[index as usize].take());
            if let Some(pad) = pad {
                info!(pad = index, "the controller unplugged a gamepad");
                discard(vec![pad]);
            }
        }

        /// 所有手柄放回原位（不拔掉）
        fn neutral(&mut self) {
            let devices: Vec<Xbox360> = owners()
                .get(&self.controller)
                .map(|o| o.pads.iter().flatten().map(|p| p.device.clone()).collect())
                .unwrap_or_default();
            for d in devices {
                d.set_state(&GamepadState::default());
            }
        }
    }

    impl Drop for Session {
        /// 会话结束：这个控制端没有别的会话了的话，手柄放回原位，等它 [`KEEP`] 重连（正常结束的由 [`ended`] 马上拔掉）
        fn drop(&mut self) {
            if self.out.is_some() {
                // 没接手过：没有手柄
                return;
            }
            let mut owners = owners();
            let Some(owner) = owners.get_mut(&self.controller) else {
                return;
            };
            owner.sessions.retain(|(id, _)| *id != self.session_id);
            if !owner.sessions.is_empty() {
                return;
            }
            owner.last_session = self.session_id;
            if owner.pads.iter().all(Option::is_none) {
                owners.remove(&self.controller);
                return;
            }
            let devices: Vec<Xbox360> = owner
                .pads
                .iter()
                .flatten()
                .map(|p| p.device.clone())
                .collect();
            drop(owners);
            for d in devices {
                d.set_state(&GamepadState::default());
            }
            let (controller, session_id) = (self.controller, self.session_id);
            let spawned = std::thread::Builder::new()
                .name("airhand-gamepads-keep".into())
                .spawn(move || {
                    std::thread::sleep(KEEP);
                    expire(&controller, session_id);
                });
            if spawned.is_err() {
                expire(&controller, self.session_id);
            }
        }
    }

    /// 控制端在 [`KEEP`] 之内没有连回来：拔掉它的手柄（在调用的线程上）
    fn expire(controller: &Controller, session_id: u64) {
        let pads = {
            let mut owners = owners();
            match owners.get(controller) {
                Some(o) if o.sessions.is_empty() && o.last_session == session_id => {
                    owners.remove(controller).map(|mut o| o.take_pads())
                }
                _ => None,
            }
        };
        if let Some(pads) = pads {
            info!(
                count = pads.len(),
                "the controller didn't come back, unplugging its virtual gamepads"
            );
            drop(pads);
        }
    }

    /// 会话 `session_id` 正常结束了：它是这个控制端的最后一个会话的话，马上拔掉手柄
    pub fn ended(session_id: u64) {
        let pads: Vec<Pad> = {
            let mut owners = owners();
            let gone: Vec<Controller> = owners
                .iter()
                .filter(|(_, o)| o.sessions.is_empty() && o.last_session == session_id)
                .map(|(k, _)| *k)
                .collect();
            gone.iter()
                .filter_map(|k| owners.remove(k))
                .flat_map(|mut o| o.take_pads())
                .collect()
        };
        if !pads.is_empty() {
            info!(
                count = pads.len(),
                "the controller disconnected, unplugging its virtual gamepads"
            );
            discard(pads);
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn reasons_become_what_the_controller_is_told() {
            assert_eq!(
                support(Some(ErrorKind::BackendUnavailable)),
                GamepadSupport::NoDriver
            );
            assert_eq!(
                support(Some(ErrorKind::PermissionDenied)),
                GamepadSupport::NoPermission
            );
            assert_eq!(
                support(Some(ErrorKind::Unsupported)),
                GamepadSupport::Unsupported
            );
            assert_eq!(support(Some(ErrorKind::Timeout)), GamepadSupport::Failed);
            assert_eq!(support(None), GamepadSupport::Failed);
        }

        /// 会话结束了，手柄等控制端重连：同一个控制端的新会话接着用；正常结束的马上没有了
        #[test]
        fn pads_belong_to_the_controller() {
            let controller = [7u8; 32];
            let (out, _control, _bulk) = airhand_link::host::queue::channel();
            let mut first = Session::new(controller, 101, out.clone());
            first.join();
            // 一个还没插上的手柄（插拔线程在后台插，这里不等它）
            {
                let mut owners = owners();
                let owner = owners.get_mut(&controller).unwrap();
                owner.pads[0] = Some(Pad {
                    device: Xbox360::new(),
                    plugged: None,
                    plugging: false,
                    retry_at: None,
                    generation: 1,
                });
            }
            drop(first);
            assert!(owners().get(&controller).is_some(), "kept for a reconnect");
            let mut second = Session::new(controller, 102, out.clone());
            second.join();
            assert!(owners()[&controller].pads[0].is_some(), "the same pad");
            drop(second);
            ended(102);
            assert!(
                owners().get(&controller).is_none(),
                "gone after a normal end"
            );
        }

        /// 游戏让手柄震动：发给这个控制端最新的会话；已经换成另一个手柄的（旧手柄拔掉时的回调）不发
        #[test]
        fn rumble_goes_to_the_latest_session() {
            let controller = [8u8; 32];
            let (old, mut old_rx, _b1) = airhand_link::host::queue::channel();
            let (new, mut new_rx, _b2) = airhand_link::host::queue::channel();
            let mut a = Session::new(controller, 301, old);
            a.join();
            let mut b = Session::new(controller, 302, new);
            b.join();
            owners().get_mut(&controller).unwrap().pads[1] = Some(Pad {
                device: Xbox360::new(),
                plugged: None,
                plugging: false,
                retry_at: None,
                generation: 77,
            });
            rumble(&controller, 1, 77, 200, 10);
            rumble(&controller, 1, 76, 1, 1);
            let got: Vec<HostMsg> = std::iter::from_fn(|| new_rx.try_recv())
                .map(|f| {
                    airhand_proto::framing::decode_known(&f[airhand_proto::framing::PREFIX..])
                        .unwrap()
                })
                .collect();
            assert!(
                matches!(
                    got[..],
                    [HostMsg::Rumble {
                        pad: 1,
                        large: 200,
                        small: 10
                    }]
                ),
                "{got:?}"
            );
            assert!(old_rx.try_recv().is_none());
            drop(b);
            drop(a);
            ended(301);
            assert!(owners().get(&controller).is_none());
        }

        /// 真的插一个虚拟手柄、再拔掉（Windows 要装好 usbip-win2；Linux 要 root，或者能用 `/dev/uinput`）：
        /// `cargo test --lib plugs_a_virtual_gamepad -- --ignored --nocapture`，跑的时候开着 joy.cpl 或者 `evtest` 能看到它
        #[test]
        #[ignore = "needs usbip-win2 (Windows) or vhci-hcd / uinput access (Linux)"]
        fn plugs_a_virtual_gamepad() {
            use std::time::Duration;
            let status = super::super::probe();
            assert_eq!(status.0, GamepadSupport::Ready, "{status:?}");
            let controller = [9u8; 32];
            let (out, _control, _bulk) = airhand_link::host::queue::channel();
            let mut s = Session::new(controller, 201, out);
            s.join();
            let pad = |buttons, left_x| InputEvent::Gamepad {
                pad: 0,
                buttons,
                left_trigger: 0,
                right_trigger: 0,
                left_x,
                left_y: 0,
                right_x: 0,
                right_y: 0,
            };
            s.handle(&[pad(0x1000, 1000)]);
            let wait = |what: &str, done: &dyn Fn() -> bool| {
                let deadline = Instant::now() + Duration::from_secs(15);
                while !done() {
                    assert!(
                        Instant::now() < deadline,
                        "{what}: {:?}",
                        super::super::status()
                    );
                    std::thread::sleep(Duration::from_millis(20));
                }
            };
            let device = || {
                owners()
                    .get(&controller)
                    .and_then(|o| o.pads[0].as_ref())
                    .filter(|p| p.plugged.is_some())
                    .map(|p| p.device.clone())
            };
            wait("plugged", &|| device().is_some());
            let d = device().unwrap();
            wait("connected", &|| d.is_connected());
            println!("plugged: {d:?}");
            assert_eq!(d.state().left_x, 1000);
            s.handle(&[pad(0, -2000)]);
            assert_eq!(d.state().left_x, -2000);
            s.handle(&[InputEvent::ReleaseAll]);
            assert_eq!(d.state(), GamepadState::default());
            std::thread::sleep(Duration::from_secs(2));
            s.handle(&[InputEvent::GamepadRemoved { pad: 0 }]);
            wait("unplugged", &|| !d.is_connected());
            drop(s);
            ended(201);
        }
    }
}
