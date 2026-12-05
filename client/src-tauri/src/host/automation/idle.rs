//! 本机物理 HID 键鼠空闲时长追踪器（排除远端 `SendInput` / `CGEvent` 注入与防息屏唤醒脉冲）。
//!
//! 解决的核心陷阱：
//! 1. Windows `SendInput`（含 `DisplayWakeGuard` 的 `0,0` 唤醒微动、`WinInjector`、`mask_start_menu`）会立即将
//!    `GetLastInputInfo()` 重置为当前 `GetTickCount()`；
//! 2. macOS `CGEvent::post(HIDEventTap)` 会将 `CGEventSource::seconds_since_last_event_type(HIDSystemState)`
//!    重置为 `0.0s`，而 `IOPMAssertionDeclareUserActivity` 会重置 IOKit `HIDIdleTime`；
//! 3. 因此每当被控端自己发起合成注入/唤醒调用时，必须通过 [`begin_synthetic`] 先采样注入前的真实物理空闲基准，
//!    并在后续读取系统空闲计数器时滤除落在合成时间窗内的跳变，只有真正的本地人类键鼠操作才会重置空闲时长。

use std::sync::{LazyLock, Mutex};
use std::time::Instant;

const SYNTH_RING_CAP: usize = 8;

struct IdleState {
    base_idle_ms: u64,
    sampled_at: Instant,
    active_synth: u32,
    #[cfg(windows)]
    last_dw_time: Option<u32>,
    #[cfg(windows)]
    win_synth_ticks: [(u32, u32); SYNTH_RING_CAP],
    #[cfg(windows)]
    win_synth_idx: usize,
    #[cfg(target_os = "macos")]
    mac_synth_spans: [Option<(Instant, Instant)>; SYNTH_RING_CAP],
    #[cfg(target_os = "macos")]
    mac_synth_idx: usize,
}

impl IdleState {
    fn tracked_ms(&self, now: Instant) -> u64 {
        self.base_idle_ms
            .saturating_add(now.saturating_duration_since(self.sampled_at).as_millis() as u64)
    }
}

static STATE: LazyLock<Mutex<Option<IdleState>>> = LazyLock::new(|| Mutex::new(None));

#[cfg(windows)]
fn os_win_last_input() -> Option<(u32, u32)> {
    use windows::Win32::System::SystemInformation::GetTickCount;
    use windows::Win32::UI::Input::KeyboardAndMouse::{GetLastInputInfo, LASTINPUTINFO};

    let mut lii = LASTINPUTINFO {
        cbSize: std::mem::size_of::<LASTINPUTINFO>() as u32,
        dwTime: 0,
    };
    unsafe {
        if GetLastInputInfo(&mut lii).as_bool() {
            Some((GetTickCount(), lii.dwTime))
        } else {
            None
        }
    }
}

#[cfg(windows)]
fn tick_in_synth_ring(dw_time: u32, ring: &[(u32, u32); SYNTH_RING_CAP]) -> bool {
    ring.iter().any(|&(t0, t1)| {
        if t0 == 0 && t1 == 0 {
            return false;
        }
        // 允许 32ms 系统时钟粒度容差，全程使用 u32 wrapping_sub 避免 49.7 天溢出陷阱
        let span = t1.wrapping_sub(t0).saturating_add(32);
        dw_time.wrapping_sub(t0) <= span
    })
}

#[cfg(target_os = "macos")]
fn os_mac_idle_ms() -> Option<u64> {
    use objc2_core_graphics::{CGEventSource, CGEventSourceStateID, CGEventType};

    let secs = CGEventSource::seconds_since_last_event_type(
        CGEventSourceStateID::HIDSystemState,
        CGEventType(u32::MAX),
    );
    if secs.is_finite() && secs >= 0.0 {
        Some((secs * 1000.0).min(u64::MAX as f64) as u64)
    } else {
        None
    }
}

#[cfg(target_os = "macos")]
fn age_in_synth_ring(
    os_idle_ms: u64,
    now: Instant,
    ring: &[Option<(Instant, Instant)>; SYNTH_RING_CAP],
) -> bool {
    ring.iter().flatten().any(|&(start, end)| {
        let age_start = now.saturating_duration_since(start).as_millis() as u64;
        let age_end = now.saturating_duration_since(end).as_millis() as u64;
        // 合成事件发生时刻距今约为 [age_end, age_start]，给出 45ms 调度容差
        os_idle_ms.saturating_add(45) >= age_end && os_idle_ms <= age_start.saturating_add(45)
    })
}

fn ensure_and_reconcile(guard: &mut Option<IdleState>, now: Instant) -> &mut IdleState {
    if guard.is_none() {
        #[cfg(windows)]
        let (base_idle_ms, last_dw_time) = match os_win_last_input() {
            Some((now_tick, dw)) => (u64::from(now_tick.wrapping_sub(dw)), Some(dw)),
            None => (u64::MAX, None),
        };
        #[cfg(target_os = "macos")]
        let base_idle_ms = os_mac_idle_ms().unwrap_or(u64::MAX);
        #[cfg(not(any(windows, target_os = "macos")))]
        let base_idle_ms = u64::MAX;

        *guard = Some(IdleState {
            base_idle_ms,
            sampled_at: now,
            active_synth: 0,
            #[cfg(windows)]
            last_dw_time,
            #[cfg(windows)]
            win_synth_ticks: [(0, 0); SYNTH_RING_CAP],
            #[cfg(windows)]
            win_synth_idx: 0,
            #[cfg(target_os = "macos")]
            mac_synth_spans: [None; SYNTH_RING_CAP],
            #[cfg(target_os = "macos")]
            mac_synth_idx: 0,
        });
        return guard.as_mut().expect("initialized");
    }

    let st = guard.as_mut().expect("checked");

    #[cfg(windows)]
    if let Some((now_tick, dw)) = os_win_last_input()
        && st.last_dw_time != Some(dw)
    {
        st.last_dw_time = Some(dw);
        if st.active_synth == 0 && !tick_in_synth_ring(dw, &st.win_synth_ticks) {
            st.base_idle_ms = u64::from(now_tick.wrapping_sub(dw));
            st.sampled_at = now;
        }
    }

    #[cfg(target_os = "macos")]
    if let Some(os_idle_ms) = os_mac_idle_ms() {
        let tracked = st.tracked_ms(now);
        if os_idle_ms.saturating_add(45) < tracked
            && st.active_synth == 0
            && !age_in_synth_ring(os_idle_ms, now, &st.mac_synth_spans)
        {
            st.base_idle_ms = os_idle_ms;
            st.sampled_at = now;
        }
    }

    st
}

/// 在执行合成输入（`SendInput` / `CGEvent::post`）或显示器唤醒脉冲之前获取守卫：
/// 先锁定调用前的真实物理空闲时长，再把本次合成调用的时间窗记入过滤环。
pub struct SynthGuard {
    #[cfg(target_os = "macos")]
    started_at: Instant,
    #[cfg(windows)]
    tick_before: u32,
}

pub fn begin_synthetic() -> SynthGuard {
    let now = Instant::now();
    let mut g = STATE.lock().unwrap_or_else(|e| e.into_inner());
    let st = ensure_and_reconcile(&mut g, now);
    st.active_synth = st.active_synth.saturating_add(1);
    #[cfg(windows)]
    let tick_before = unsafe {
        windows::Win32::System::SystemInformation::GetTickCount().max(1)
    };
    SynthGuard {
        #[cfg(target_os = "macos")]
        started_at: now,
        #[cfg(windows)]
        tick_before,
    }
}

impl Drop for SynthGuard {
    fn drop(&mut self) {
        #[cfg(any(windows, target_os = "macos"))]
        let now = Instant::now();
        let mut g = STATE.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(st) = g.as_mut() {
            st.active_synth = st.active_synth.saturating_sub(1);
            #[cfg(windows)]
            {
                let tick_after = unsafe {
                    windows::Win32::System::SystemInformation::GetTickCount().max(1)
                };
                let idx = st.win_synth_idx % SYNTH_RING_CAP;
                st.win_synth_ticks[idx] = (self.tick_before, tick_after);
                st.win_synth_idx = st.win_synth_idx.wrapping_add(1);
            }
            #[cfg(target_os = "macos")]
            {
                let idx = st.mac_synth_idx % SYNTH_RING_CAP;
                st.mac_synth_spans[idx] = Some((self.started_at, now));
                st.mac_synth_idx = st.mac_synth_idx.wrapping_add(1);
            }
        }
    }
}

/// 由本机钩子（`keygrab` 等已确认非远端注入的物理事件）直接上报一次本地人类活动。
pub fn record_physical_input() {
    let now = Instant::now();
    let mut g = STATE.lock().unwrap_or_else(|e| e.into_inner());
    let st = ensure_and_reconcile(&mut g, now);
    st.base_idle_ms = 0;
    st.sampled_at = now;
}

/// 查询排除本进程合成注入/唤醒脉冲后的真实物理键鼠空闲毫秒数。
pub fn local_idle_ms() -> u64 {
    let now = Instant::now();
    let mut g = STATE.lock().unwrap_or_else(|e| e.into_inner());
    let st = ensure_and_reconcile(&mut g, now);
    st.tracked_ms(now)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(target_os = "macos")]
    #[test]
    fn synth_ring_matches_recent_span_and_rejects_newer_human_event() {
        let base = Instant::now();
        let mut ring = [None; SYNTH_RING_CAP];
        ring[0] = Some((base, base + std::time::Duration::from_millis(5)));
        let now = base + std::time::Duration::from_millis(505);
        // Synthetic event 500ms ago -> os_idle_ms ~500ms matches
        assert!(age_in_synth_ring(500, now, &ring));
        // Real human moved mouse 80ms ago -> os_idle_ms = 80ms does NOT match
        assert!(!age_in_synth_ring(80, now, &ring));
    }
}
