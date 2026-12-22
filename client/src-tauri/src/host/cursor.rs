//! 一个会话的光标。被控端只有一个光标，画面却可能有好几路（同时看好几个显示器，见 `airhand_proto::session` 的"多屏"）：
//! 每一路的采集都报光标（Windows 的桌面复制按显示器报），各报各的会互相打架——光标在第 1 块显示器上拖窗口
//! （画进画面里的软件光标），第 0 块显示器却一直报"显示着、在别的显示器上"，控制端就在两种状态之间来回跳；
//! 形状也只有光标所在的那一块显示器报得对。
//!
//! 所以只听光标所在的那一路（采集报的 [`CursorSnapshot::here`](super::capture::CursorSnapshot::here)）：
//!
//! * 只有一路画面时照旧，它报什么发什么（光标在别的显示器上时是"显示着"，控制端照常用绝对坐标，一动就回来）；
//! * 好几路时，光标在哪一路的显示器上就听哪一路（[`SharedCursor::owner`]）。它离开了（到了别的显示器上）就不再归它，
//!   它报的"在别的显示器上"发出去，然后等光标所在的那一路报；光标到了没在看的显示器上时就停在"显示着"；
//! * 看不出在哪里（隐藏了，X11、macOS 只有一个全局的光标状态）的时候每一路报的都一样，谁报都行。
//!
//! 形状按 [`CursorCache`] 的槽位发：一路刚开始归它管时把它的形状重发一遍（多半已经在控制端的槽位里了，只发引用）。

use airhand_link::host::{CursorCache, Outbox, SendError};
use airhand_proto::session::{CursorShape, CursorVisibility, DisplayInfo};

/// 显示器在宿主全局坐标系（macOS 点坐标 / Windows 物理虚拟屏幕像素坐标）下的矩形区域，
/// 用于将全局物理光标精确归一化到对应显示器。
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct DisplayBounds {
    pub index: u8,
    pub x: f64,
    pub y: f64,
    pub width: f64,
    pub height: f64,
}

/// 将 `capture::displays()` 返回的物理显示器列表转为 [`DisplayBounds`]（供 Windows 120Hz 光标采样与跨平台单测共用）。
#[cfg_attr(not(any(windows, test)), allow(dead_code))]
pub fn display_bounds_from_infos(displays: &[DisplayInfo]) -> Vec<DisplayBounds> {
    displays
        .iter()
        .enumerate()
        .map(|(i, d)| DisplayBounds {
            index: i as u8,
            x: f64::from(d.x),
            y: f64::from(d.y),
            width: f64::from(d.width),
            height: f64::from(d.height),
        })
        .collect()
}

/// 归一化后的宿主物理光标位置（直接对应 `HostDatagram::CursorPos`）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CursorPosSample {
    pub display: u8,
    pub x: u16,
    pub y: u16,
    pub inside: bool,
}

/// 将宿主全局点坐标 `pt` 映射到所在显示器的归一化 `0..=65535` 坐标。
/// 正确处理负 X/Y 显示器原点（例如 `left:0.50` 虚拟副屏 `x = -1080..0`）与 Retina HiDPI 点坐标系。
pub fn map_cursor_point(pt: (f64, f64), displays: &[DisplayBounds]) -> Option<(u8, u16, u16)> {
    if !pt.0.is_finite() || !pt.1.is_finite() {
        return None;
    }
    let hit = displays
        .iter()
        .find(|d| {
            d.width > 0.0
                && d.height > 0.0
                && pt.0 >= d.x
                && pt.0 < d.x + d.width
                && pt.1 >= d.y
                && pt.1 < d.y + d.height
        })
        .or_else(|| {
            displays.iter().find(|d| {
                d.width > 0.0
                    && d.height > 0.0
                    && pt.0 >= d.x
                    && pt.0 <= d.x + d.width
                    && pt.1 >= d.y
                    && pt.1 <= d.y + d.height
            })
        })?;
    let nx = ((pt.0 - hit.x) / hit.width).clamp(0.0, 1.0);
    let ny = ((pt.1 - hit.y) / hit.height).clamp(0.0, 1.0);
    Some((
        hit.index,
        (nx * 65535.0).round() as u16,
        (ny * 65535.0).round() as u16,
    ))
}

/// 单会话光标位置去重与离开状态机：
/// * 光标静止时返回 `None`（0 B/s）；
/// * 光标在会话正在观看的显示器（`watched`）上移动时仅在 `(display, x, y, true)` 变化时输出；
/// * 光标移出 `watched`（例如移回 Mac 主屏）时仅输出一次 `inside: false`，随后在主屏上活动期间保持 0 B/s。
#[derive(Default)]
pub struct CursorPosFilter {
    watched: Vec<u8>,
    last: Option<CursorPosSample>,
}

impl CursorPosFilter {
    pub fn set_watched(&mut self, watched: Vec<u8>) {
        if self.watched == watched {
            return;
        }
        self.watched = watched;
        if let Some(prev) = self.last
            && prev.inside
            && !self.watched.contains(&prev.display)
        {
            return;
        }
        self.last = None;
    }

    pub fn step(&mut self, mapped: Option<(u8, u16, u16)>) -> Option<CursorPosSample> {
        let next = match mapped {
            Some((display, x, y)) if self.watched.contains(&display) => Some(CursorPosSample {
                display,
                x,
                y,
                inside: true,
            }),
            _ => match self.last {
                Some(prev) if prev.inside => Some(CursorPosSample {
                    display: prev.display,
                    x: prev.x,
                    y: prev.y,
                    inside: false,
                }),
                _ => None,
            },
        }?;
        if self.last == Some(next) {
            return None;
        }
        self.last = Some(next);
        Some(next)
    }
}

#[cfg(any(target_os = "macos", windows, test))]
#[derive(Debug, Clone)]
struct CursorPollBackoff {
    last_activity: std::time::Instant,
    last_mapped: Option<(u8, u16, u16)>,
}

#[cfg(any(target_os = "macos", windows, test))]
impl CursorPollBackoff {
    const ACTIVE_PERIOD: std::time::Duration = std::time::Duration::from_millis(8);
    const WARM_PERIOD: std::time::Duration = std::time::Duration::from_millis(16);
    const IDLE_PERIOD: std::time::Duration = std::time::Duration::from_millis(32);
    const IDLE_AFTER: std::time::Duration = std::time::Duration::from_millis(1_500);
    const DEEP_IDLE_AFTER: std::time::Duration = std::time::Duration::from_millis(2_000);

    fn new(now: std::time::Instant) -> Self {
        Self {
            last_activity: now,
            last_mapped: None,
        }
    }

    fn next_interval(
        &mut self,
        mapped: Option<(u8, u16, u16)>,
        activity: bool,
        now: std::time::Instant,
    ) -> std::time::Duration {
        if activity || mapped != self.last_mapped {
            self.last_mapped = mapped;
            self.last_activity = now;
            return Self::ACTIVE_PERIOD;
        }
        let idle = now.saturating_duration_since(self.last_activity);
        if idle >= Self::DEEP_IDLE_AFTER {
            Self::IDLE_PERIOD
        } else if idle >= Self::IDLE_AFTER {
            Self::WARM_PERIOD
        } else {
            Self::ACTIVE_PERIOD
        }
    }
}

#[cfg(any(target_os = "macos", windows))]
mod sampler {
    use std::collections::HashMap;
    use std::sync::{LazyLock, Mutex};
    use std::time::{Duration, Instant};

    use airhand_link::host::CursorPosSender;

    use super::{
        CursorPollBackoff, CursorPosFilter, CursorPosSample, DisplayBounds, map_cursor_point,
    };

    const DISPLAY_REFRESH: Duration = Duration::from_millis(500);

    struct Sub {
        sender: CursorPosSender,
        filter: CursorPosFilter,
    }

    #[derive(Default)]
    struct Hub {
        next_id: u64,
        subs: HashMap<u64, Sub>,
        dirty_displays: bool,
        running: bool,
    }

    static HUB: LazyLock<Mutex<Hub>> = LazyLock::new(Default::default);

    /// 订阅 macOS / Windows 120Hz 全局光标采样；最后一个订阅释放时采样线程自动退出（空闲 0% CPU）。
    pub struct CursorPosLease {
        id: u64,
    }

    impl CursorPosLease {
        pub fn subscribe(sender: CursorPosSender, watched: Vec<u8>) -> Self {
            let mut filter = CursorPosFilter::default();
            filter.set_watched(watched);
            let mut hub = HUB.lock().unwrap();
            hub.next_id = hub.next_id.wrapping_add(1).max(1);
            let id = hub.next_id;
            hub.subs.insert(id, Sub { sender, filter });
            hub.dirty_displays = true;
            if !hub.running {
                hub.running = true;
                if let Err(e) = std::thread::Builder::new()
                    .name("airhand-cursor-pos".into())
                    .spawn(sampler_loop)
                {
                    hub.running = false;
                    tracing::warn!("can't spawn cursor position sampler thread: {e}");
                }
            }
            Self { id }
        }

        pub fn set_watched(&self, watched: Vec<u8>) {
            let mut hub = HUB.lock().unwrap();
            if let Some(sub) = hub.subs.get_mut(&self.id) {
                sub.filter.set_watched(watched);
            }
            hub.dirty_displays = true;
        }

        pub fn refresh_displays(&self) {
            HUB.lock().unwrap().dirty_displays = true;
        }
    }

    impl Drop for CursorPosLease {
        fn drop(&mut self) {
            HUB.lock().unwrap().subs.remove(&self.id);
        }
    }

    fn init_sampler_thread() {
        #[cfg(target_os = "macos")]
        {
            crate::host::macos::raise_thread_qos();
        }
        #[cfg(windows)]
        {
            unsafe {
                use windows::Win32::UI::HiDpi::{
                    DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, SetThreadDpiAwarenessContext,
                };
                let _ = SetThreadDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
            }
            crate::host::desktop::follow();
        }
    }

    fn refresh_sampler_desktop() {
        #[cfg(windows)]
        {
            crate::host::desktop::follow();
        }
    }

    fn current_bounds() -> Vec<DisplayBounds> {
        #[cfg(target_os = "macos")]
        {
            crate::host::macos::displays()
                .into_iter()
                .enumerate()
                .map(|(i, d)| DisplayBounds {
                    index: i as u8,
                    x: d.x,
                    y: d.y,
                    width: d.points_w,
                    height: d.points_h,
                })
                .collect()
        }
        #[cfg(windows)]
        {
            super::display_bounds_from_infos(&crate::host::capture::displays())
        }
    }

    fn sample_cursor_location() -> Option<(f64, f64)> {
        #[cfg(target_os = "macos")]
        {
            crate::host::macos::cursor_location()
        }
        #[cfg(windows)]
        {
            use windows::Win32::UI::WindowsAndMessaging::{
                CURSOR_SHOWING, CURSOR_SUPPRESSED, CURSORINFO, GetCursorInfo,
            };
            let query = || -> windows::core::Result<CURSORINFO> {
                let mut ci = CURSORINFO {
                    cbSize: std::mem::size_of::<CURSORINFO>() as u32,
                    ..Default::default()
                };
                unsafe { GetCursorInfo(&mut ci) }.map(|()| ci)
            };
            let ci = match query() {
                Ok(ci) => ci,
                Err(_) => {
                    crate::host::desktop::follow();
                    query().ok()?
                }
            };
            if (ci.flags.0 & CURSOR_SHOWING.0) == 0
                || (ci.flags.0 & CURSOR_SUPPRESSED.0) != 0
                || ci.hCursor.is_invalid()
            {
                return None;
            }
            Some((f64::from(ci.ptScreenPos.x), f64::from(ci.ptScreenPos.y)))
        }
    }

    fn sampler_loop() {
        init_sampler_thread();
        let mut bounds = current_bounds();
        let mut refreshed_at = Instant::now();
        let mut backoff = CursorPollBackoff::new(refreshed_at);
        let mut to_send: Vec<(CursorPosSender, CursorPosSample)> = Vec::new();
        loop {
            let (dirty, need_refresh) = {
                let mut hub = HUB.lock().unwrap();
                if hub.subs.is_empty() {
                    hub.running = false;
                    return;
                }
                let dirty = std::mem::take(&mut hub.dirty_displays);
                (dirty, dirty || refreshed_at.elapsed() >= DISPLAY_REFRESH)
            };
            if need_refresh {
                refresh_sampler_desktop();
                bounds = current_bounds();
                refreshed_at = Instant::now();
            }
            let mapped = sample_cursor_location().and_then(|pt| map_cursor_point(pt, &bounds));
            to_send.clear();
            {
                let mut hub = HUB.lock().unwrap();
                if hub.subs.is_empty() {
                    hub.running = false;
                    return;
                }
                for sub in hub.subs.values_mut() {
                    if let Some(sample) = sub.filter.step(mapped) {
                        to_send.push((sub.sender.clone(), sample));
                    }
                }
            }
            for (sender, sample) in to_send.drain(..) {
                sender.send(sample.display, sample.x, sample.y, sample.inside);
            }
            std::thread::sleep(backoff.next_interval(mapped, dirty, Instant::now()));
        }
    }
}

#[cfg(any(target_os = "macos", windows))]
pub use sampler::CursorPosLease;

/// 一个会话的光标：形状缓存，以及现在听哪一路（见模块说明）
#[derive(Default)]
pub struct SharedCursor {
    cache: CursorCache,
    /// 光标在哪一路画面的显示器上
    owner: Option<u8>,
    /// 现在有几路画面
    streams: usize,
}

/// 一路报的光标怎么处理了
#[derive(Debug, PartialEq, Eq)]
pub enum Reported {
    /// 发出去了
    Sent,
    /// 不归这一路管（光标在别的显示器上），没发。之后归它管时要把形状重发一遍
    Ignored,
}

impl SharedCursor {
    /// 现在有几路画面（看的显示器变了）
    pub fn set_streams(&mut self, streams: usize) {
        self.streams = streams;
        if self.owner.is_some_and(|o| o as usize >= streams) {
            self.owner = None;
        }
    }

    /// 第 `stream` 路的采集报了光标的最新状态（`here`：光标在它那块显示器上）。发不出去时同 [`CursorCache::send`]
    pub fn report(
        &mut self,
        stream: u8,
        here: bool,
        out: &Outbox,
        visibility: CursorVisibility,
        shape: Option<&CursorShape>,
    ) -> Result<Reported, SendError> {
        if self.streams > 1 {
            if here {
                self.owner = Some(stream);
            } else if self.owner == Some(stream) {
                // 光标离开了这一路的显示器：它报的"在别的显示器上"发出去，之后等光标所在的那一路报
                self.owner = None;
            } else if self.owner.is_some() {
                return Ok(Reported::Ignored);
            }
        }
        self.cache.send(out, visibility, shape)?;
        Ok(Reported::Sent)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use airhand_link::host::queue;
    use airhand_proto::framing;
    use airhand_proto::session::HostMsg;

    fn visibility(m: HostMsg) -> CursorVisibility {
        match m {
            HostMsg::Cursor { visibility, .. } => visibility,
            other => panic!("{other:?}"),
        }
    }

    /// 两路画面：只听光标所在的那一路；它离开了先发它说的"在别的显示器上"，之后另一路接手
    #[test]
    fn only_the_display_with_the_cursor_counts() {
        let (out, mut control, _bulk) = queue::channel();
        let mut c = SharedCursor::default();
        c.set_streams(2);
        let sent = |control: &mut queue::LaneReceiver| -> Vec<CursorVisibility> {
            std::iter::from_fn(|| control.try_recv())
                .map(|b| visibility(framing::decode_known(&b[framing::PREFIX..]).unwrap()))
                .collect()
        };
        use CursorVisibility::*;
        // 光标在第 1 块显示器上拖窗口（画进画面里了），第 0 块一直报"在别的显示器上"
        assert_eq!(c.report(1, true, &out, InFrame, None), Ok(Reported::Sent));
        assert_eq!(c.report(0, false, &out, Shown, None), Ok(Reported::Ignored));
        assert_eq!(sent(&mut control), [InFrame]);
        // 光标回到第 0 块：它接手
        assert_eq!(c.report(0, true, &out, Shown, None), Ok(Reported::Sent));
        assert_eq!(c.report(1, false, &out, Shown, None), Ok(Reported::Ignored));
        assert_eq!(sent(&mut control), [Shown]);
        // 到了没在看的显示器上：第 0 块说"在别的显示器上"，之后谁说都一样
        assert_eq!(c.report(0, false, &out, Shown, None), Ok(Reported::Sent));
        assert_eq!(c.report(1, false, &out, Shown, None), Ok(Reported::Sent));
        // 隐藏了（游戏）：每一路都说隐藏
        assert_eq!(c.report(1, true, &out, Hidden, None), Ok(Reported::Sent));
        assert_eq!(c.report(0, true, &out, Hidden, None), Ok(Reported::Sent));
        assert_eq!(sent(&mut control).last(), Some(&Hidden));
        // 只剩一路：它报什么发什么
        c.set_streams(1);
        assert_eq!(c.report(0, false, &out, Shown, None), Ok(Reported::Sent));
    }

    /// 关键场景：`left:0.50` 虚拟副屏位于负 X 原点（`x = -1080..0, y = 135..945` 点，Retina 2x 物理 `2160×1620`），
    /// 主屏位于 `(0, 0, 1920, 1080)` 点。验证负原点归一化映射、边角钳位、静止去重（0 B/s）与移回主屏时的单次 `inside=false` 过渡。
    #[test]
    fn maps_negative_origin_virtual_display_and_deduplicates_transitions() {
        let displays = [
            DisplayBounds {
                index: 0,
                x: 0.0,
                y: 0.0,
                width: 1920.0,
                height: 1080.0,
            },
            DisplayBounds {
                index: 1,
                x: -1080.0,
                y: 135.0,
                width: 1080.0,
                height: 810.0,
            },
        ];

        // 副屏中心 (-540, 540) -> (32768, 32768)
        assert_eq!(map_cursor_point((-540.0, 540.0), &displays), Some((1, 32768, 32768)));
        // 副屏左上角 (-1080, 135) -> (0, 0)
        assert_eq!(map_cursor_point((-1080.0, 135.0), &displays), Some((1, 0, 0)));
        // 接缝处 x = 0.0 归属主屏（半开区间 [x, x+w)）
        assert_eq!(map_cursor_point((0.0, 540.0), &displays), Some((0, 0, 32768)));
        // 副屏紧贴右边界 (-1.0, 944.0) 归属副屏 1
        let (d, x, y) = map_cursor_point((-1.0, 944.0), &displays).unwrap();
        assert_eq!(d, 1);
        assert!(x > 65_400 && y > 65_400, "got ({x}, {y})");
        // 主屏最右下外沿（闭区间兜底）
        assert_eq!(map_cursor_point((1920.0, 1080.0), &displays), Some((0, 65535, 65535)));
        // 负 Y 上方副屏 (`top:0.50`: y = -810..0)
        let top_displays = [
            displays[0],
            DisplayBounds {
                index: 1,
                x: 420.0,
                y: -810.0,
                width: 1080.0,
                height: 810.0,
            },
        ];
        assert_eq!(
            map_cursor_point((960.0, -405.0), &top_displays),
            Some((1, 32768, 32768))
        );

        // 会话只观看 iPad 虚拟副屏（index 1）
        let mut filter = CursorPosFilter::default();
        filter.set_watched(vec![1]);

        // 初始在 Mac 主屏上移动：0 B/s（不发送）
        assert_eq!(filter.step(map_cursor_point((500.0, 500.0), &displays)), None);
        assert_eq!(filter.step(map_cursor_point((600.0, 500.0), &displays)), None);

        // 移入 iPad 虚拟副屏：立即发出 inside=true
        assert_eq!(
            filter.step(map_cursor_point((-540.0, 540.0), &displays)),
            Some(CursorPosSample {
                display: 1,
                x: 32768,
                y: 32768,
                inside: true,
            })
        );
        // 静止不动：0 B/s
        assert_eq!(filter.step(map_cursor_point((-540.0, 540.0), &displays)), None);

        // 移回 Mac 主屏：仅发出一次 inside=false，之后在主屏移动保持 0 B/s
        assert_eq!(
            filter.step(map_cursor_point((100.0, 500.0), &displays)),
            Some(CursorPosSample {
                display: 1,
                x: 32768,
                y: 32768,
                inside: false,
            })
        );
        assert_eq!(filter.step(map_cursor_point((200.0, 500.0), &displays)), None);

        // 再次移回 iPad 虚拟副屏同一点：inside 从 false -> true，重新发出
        assert_eq!(
            filter.step(map_cursor_point((-540.0, 540.0), &displays)),
            Some(CursorPosSample {
                display: 1,
                x: 32768,
                y: 32768,
                inside: true,
            })
        );
    }

    #[test]
    fn converts_windows_physical_display_infos_with_negative_left_and_top_origins() {
        let win_displays = vec![
            DisplayInfo {
                index: 0,
                name: "DISPLAY1".into(),
                x: 0,
                y: 0,
                width: 3840,
                height: 2160,
                primary: true,
            },
            DisplayInfo {
                index: 1,
                name: "DISPLAY2".into(),
                x: -2388,
                y: -1668,
                width: 2388,
                height: 1668,
                primary: false,
            },
        ];
        let bounds = display_bounds_from_infos(&win_displays);
        assert_eq!(bounds.len(), 2);
        // Center of negative (left, top) Windows virtual monitor (-1194, -834) -> (32768, 32768)
        assert_eq!(
            map_cursor_point((-1194.0, -834.0), &bounds),
            Some((1, 32768, 32768))
        );
        // Top-left corner (-2388, -1668) -> (0, 0)
        assert_eq!(map_cursor_point((-2388.0, -1668.0), &bounds), Some((1, 0, 0)));
        // Primary monitor center (1920, 1080) -> (0, 32768, 32768)
        assert_eq!(
            map_cursor_point((1920.0, 1080.0), &bounds),
            Some((0, 32768, 32768))
        );
    }

    #[test]
    fn adaptive_cursor_poll_backoff_steps_down_and_snaps_back_immediately() {
        use std::time::{Duration, Instant};

        let t0 = Instant::now();
        let mut backoff = CursorPollBackoff::new(t0);
        let p1 = Some((0, 1000, 2000));
        let p2 = Some((0, 1001, 2000));

        // Initial move -> active 8ms
        assert_eq!(backoff.next_interval(p1, false, t0), Duration::from_millis(8));
        // Stationary within 1500ms -> remains at 8ms
        assert_eq!(
            backoff.next_interval(p1, false, t0 + Duration::from_millis(1_499)),
            Duration::from_millis(8)
        );
        // Stationary >= 1500ms -> smoothly steps to 16ms
        assert_eq!(
            backoff.next_interval(p1, false, t0 + Duration::from_millis(1_500)),
            Duration::from_millis(16)
        );
        // Stationary >= 2000ms -> settles at 32ms
        assert_eq!(
            backoff.next_interval(p1, false, t0 + Duration::from_millis(2_000)),
            Duration::from_millis(32)
        );
        assert_eq!(
            backoff.next_interval(p1, false, t0 + Duration::from_millis(10_000)),
            Duration::from_millis(32)
        );
        // First position change snaps immediately back to 8ms
        let t_move = t0 + Duration::from_millis(10_032);
        assert_eq!(backoff.next_interval(p2, false, t_move), Duration::from_millis(8));
        // Stays at 8ms for the next 1500ms after moving
        assert_eq!(
            backoff.next_interval(p2, false, t_move + Duration::from_millis(1_499)),
            Duration::from_millis(8)
        );
        assert_eq!(
            backoff.next_interval(p2, false, t_move + Duration::from_millis(2_000)),
            Duration::from_millis(32)
        );
        // External activity (e.g. shape/display subscription change) also snaps back to 8ms
        assert_eq!(
            backoff.next_interval(p2, true, t_move + Duration::from_millis(2_100)),
            Duration::from_millis(8)
        );
    }
}
