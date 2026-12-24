//! macOS 远程应用 `Target` 共享短 TTL 快照缓存、AX 焦点记忆化与空间命中测试缓存。
//!
//! 将 `WindowCapture`、`WindowInput` 与 `Application::refresh` 的轮询合并为单一短期快照：
//! * `Active` 态快照 TTL `100ms`，非活跃/最小化/锁屏态 TTL `250ms`；
//! * 跨进程 AX 焦点检查仅在 `(frontmost_pid, same_pid_window_topology_fingerprint)` 变化或超过 `400ms` 时重验；
//! * `MouseMove`/`Wheel` 在无非排除上层重叠窗时 0 主线程派发；存在重叠窗（如全屏透明水印）时按 `24×24 pt` 网格 + `120ms` TTL 缓存 AppKit 命中结果；
//! * 实际点击（`MouseButton { down: true }`）、`activate()` 与实质性 `expect_popup()` 立即失效缓存并走实时未缓存检查。

use std::collections::hash_map::DefaultHasher;
use std::hash::{Hash, Hasher};
use std::sync::Arc;
use std::time::{Duration, Instant};

use airhand_proto::session::ApplicationState;
use objc2_core_foundation::CGPoint;

use super::Window;
use super::geometry::{CgWindowInfo, LogicalRect};
use super::hit_test::{
    is_airhand_overlay_window, is_auxiliary_same_pid_window, is_non_interactive_system_overlay,
    is_tiny_window,
};

pub(super) const ACTIVE_SNAPSHOT_TTL: Duration = Duration::from_millis(100);
pub(super) const IDLE_SNAPSHOT_TTL: Duration = Duration::from_millis(250);
pub(super) const AX_REVALIDATE_TTL: Duration = Duration::from_millis(400);
pub(super) const HIT_CACHE_TTL: Duration = Duration::from_millis(120);
pub(super) const HIT_CELL_SIZE_PT: f64 = 24.0;
const MAX_HIT_CACHE_ENTRIES: usize = 16;

#[derive(Clone, Debug)]
pub(super) struct CachedSnapshot {
    pub(super) captured_at: Instant,
    pub(super) state: ApplicationState,
    pub(super) active_window: Window,
    pub(super) target_info: Option<CgWindowInfo>,
    pub(super) on_screen_windows: Arc<[CgWindowInfo]>,
    pub(super) frontmost_pid: Option<u32>,
}

impl CachedSnapshot {
    pub(super) fn ttl(&self) -> Duration {
        if self.state == ApplicationState::Active {
            ACTIVE_SNAPSHOT_TTL
        } else {
            IDLE_SNAPSHOT_TTL
        }
    }

    pub(super) fn is_fresh(&self, now: Instant) -> bool {
        now.saturating_duration_since(self.captured_at) < self.ttl()
    }
}

#[derive(Clone, Copy, Debug)]
struct AxFocusMemo {
    checked_at: Instant,
    frontmost_pid: Option<u32>,
    topology_fingerprint: u64,
    focus: Option<bool>,
}

#[derive(Clone, Copy, Debug)]
struct HitCacheEntry {
    cell: (i32, i32),
    expected_wid: u32,
    overlay_fingerprint: u64,
    checked_at: Instant,
    allowed: bool,
}

#[derive(Default)]
pub(super) struct TargetCache {
    generation: u64,
    snapshot: Option<CachedSnapshot>,
    ax_memo: Option<AxFocusMemo>,
    hit_entries: Vec<HitCacheEntry>,
}

impl TargetCache {
    pub(super) fn generation(&self) -> u64 {
        self.generation
    }

    pub(super) fn fresh_snapshot(&self, now: Instant) -> Option<CachedSnapshot> {
        self.snapshot
            .as_ref()
            .filter(|snap| snap.is_fresh(now))
            .cloned()
    }

    pub(super) fn store_snapshot(&mut self, expected_gen: u64, snap: CachedSnapshot) {
        if self.generation != expected_gen {
            return;
        }
        if self
            .snapshot
            .as_ref()
            .is_some_and(|cur| snap.captured_at < cur.captured_at)
        {
            return;
        }
        self.snapshot = Some(snap);
    }

    /// 清除快照、AX 记忆化与空间命中缓存（`activate()`、点击按下、弹窗作用域变更时调用）。
    pub(super) fn invalidate(&mut self) {
        self.generation = self.generation.wrapping_add(1);
        self.snapshot = None;
        self.ax_memo = None;
        self.hit_entries.clear();
    }

    /// 读取可复用的 AX 焦点记忆值；返回 `None` 表示调用方应在释放锁后发起跨进程 AX 查询并调用 `store_ax_memo`。
    pub(super) fn lookup_ax_memo(
        &self,
        now: Instant,
        frontmost_pid: Option<u32>,
        target_pid: u32,
        topology_fingerprint: u64,
        force_refresh: bool,
    ) -> Option<Option<bool>> {
        if frontmost_pid != Some(target_pid) {
            return Some(Some(false));
        }
        if !force_refresh
            && let Some(memo) = self.ax_memo
            && memo.frontmost_pid == frontmost_pid
            && memo.topology_fingerprint == topology_fingerprint
            && now.saturating_duration_since(memo.checked_at) < AX_REVALIDATE_TTL
        {
            return Some(memo.focus);
        }
        None
    }

    /// 写入跨进程 AX 焦点查询结果（允许外部在无锁状态下执行 RPC 后按代数与单调时间回写）。
    pub(super) fn store_ax_memo(
        &mut self,
        expected_gen: u64,
        now: Instant,
        frontmost_pid: Option<u32>,
        topology_fingerprint: u64,
        focus: Option<bool>,
    ) {
        if self.generation != expected_gen {
            return;
        }
        if self.ax_memo.is_some_and(|cur| now < cur.checked_at) {
            return;
        }
        self.ax_memo = Some(AxFocusMemo {
            checked_at: now,
            frontmost_pid,
            topology_fingerprint,
            focus,
        });
    }

    /// 计算是否需要发起跨进程 AX 焦点查询；未命中时返回缓存结果（供单测直接驱动）。
    #[cfg(test)]
    pub(super) fn resolve_ax_focus(
        &mut self,
        now: Instant,
        frontmost_pid: Option<u32>,
        target_pid: u32,
        topology_fingerprint: u64,
        force_refresh: bool,
        mut query_ax: impl FnMut() -> Option<bool>,
    ) -> Option<bool> {
        if let Some(hit) =
            self.lookup_ax_memo(now, frontmost_pid, target_pid, topology_fingerprint, force_refresh)
        {
            return hit;
        }
        let expected_gen = self.generation;
        let focus = query_ax();
        self.store_ax_memo(expected_gen, now, frontmost_pid, topology_fingerprint, focus);
        focus
    }

    pub(super) fn lookup_hit(
        &mut self,
        now: Instant,
        pt: CGPoint,
        expected_wid: u32,
        overlay_fingerprint: u64,
    ) -> Option<bool> {
        let cell = quantize_hit_cell(pt);
        self.hit_entries
            .retain(|e| now.saturating_duration_since(e.checked_at) < HIT_CACHE_TTL);
        self.hit_entries
            .iter()
            .find(|e| {
                e.cell == cell
                    && e.expected_wid == expected_wid
                    && e.overlay_fingerprint == overlay_fingerprint
            })
            .map(|e| e.allowed)
    }

    pub(super) fn store_hit(
        &mut self,
        now: Instant,
        pt: CGPoint,
        expected_wid: u32,
        overlay_fingerprint: u64,
        allowed: bool,
    ) {
        let cell = quantize_hit_cell(pt);
        self.hit_entries
            .retain(|e| now.saturating_duration_since(e.checked_at) < HIT_CACHE_TTL);
        if let Some(existing) = self.hit_entries.iter_mut().find(|e| {
            e.cell == cell
                && e.expected_wid == expected_wid
                && e.overlay_fingerprint == overlay_fingerprint
        }) {
            existing.checked_at = now;
            existing.allowed = allowed;
            return;
        }
        if self.hit_entries.len() >= MAX_HIT_CACHE_ENTRIES {
            self.hit_entries.remove(0);
        }
        self.hit_entries.push(HitCacheEntry {
            cell,
            expected_wid,
            overlay_fingerprint,
            checked_at: now,
            allowed,
        });
    }
}

pub(super) fn quantize_hit_cell(pt: CGPoint) -> (i32, i32) {
    (
        (pt.x / HIT_CELL_SIZE_PT).floor() as i32,
        (pt.y / HIT_CELL_SIZE_PT).floor() as i32,
    )
}

/// 生成目标活跃窗口及其所属 PID 在 Z 序上的窗口拓扑指纹（活跃窗口切换、增删、重排、缩放、移动、隐藏、改名均会变化）。
pub(super) fn same_pid_window_topology_fingerprint(
    on_screen_front_to_back: &[CgWindowInfo],
    active_window: Window,
) -> u64 {
    let mut h = DefaultHasher::new();
    active_window.window_id.hash(&mut h);
    active_window.pid.hash(&mut h);
    for w in on_screen_front_to_back {
        if w.pid != active_window.pid {
            continue;
        }
        w.window_id.hash(&mut h);
        w.layer.hash(&mut h);
        (w.bounds.x.round() as i32).hash(&mut h);
        (w.bounds.y.round() as i32).hash(&mut h);
        (w.bounds.w.round() as i32).hash(&mut h);
        (w.bounds.h.round() as i32).hash(&mut h);
        (w.alpha > 0.0).hash(&mut h);
        (!w.name.trim().is_empty()).hash(&mut h);
    }
    h.finish()
}

fn is_menubar_window(w: &CgWindowInfo) -> bool {
    w.layer > 0 && w.name.eq_ignore_ascii_case("Menubar")
}

/// 生成位于目标窗口上方且与目标窗口相交的非排除窗口指纹，用于失活空间命中测试缓存。
pub(super) fn upper_overlay_fingerprint(
    on_screen_front_to_back: &[CgWindowInfo],
    target_wid: u32,
    target_pid: u32,
    target_bounds: LogicalRect,
    self_pid: u32,
) -> u64 {
    let mut h = DefaultHasher::new();
    for w in on_screen_front_to_back {
        if w.window_id == target_wid && w.pid == target_pid {
            break;
        }
        if w.alpha <= 0.0
            || w.layer < 0
            || is_airhand_overlay_window(w, self_pid)
            || (!is_menubar_window(w)
                && (is_tiny_window(w) || is_non_interactive_system_overlay(w)))
        {
            continue;
        }
        if w.bounds.intersection_area(target_bounds) <= 0.0 {
            continue;
        }
        w.window_id.hash(&mut h);
        w.pid.hash(&mut h);
        w.layer.hash(&mut h);
        (w.bounds.x.round() as i32).hash(&mut h);
        (w.bounds.y.round() as i32).hash(&mut h);
        (w.bounds.w.round() as i32).hash(&mut h);
        (w.bounds.h.round() as i32).hash(&mut h);
    }
    h.finish()
}

/// 判断缓存的 Z 序快照中，`pt` 上方是否存在任何需要 AppKit 主线程校验的窗口
/// （如外进程窗口、菜单栏/Dock、Airhand 正常交互窗、同进程独立命名兄弟窗或全屏水印层）。
///
/// 返回 `false` 且目标应用在前台时，悬停 `MouseMove` / `Wheel` 可直接放行，无需主线程往返。
pub(super) fn has_overlapping_upper_blocker(
    on_screen_front_to_back: &[CgWindowInfo],
    target_wid: u32,
    target_pid: u32,
    self_pid: u32,
    pt: CGPoint,
) -> bool {
    for w in on_screen_front_to_back {
        if w.window_id == target_wid && w.pid == target_pid {
            return false;
        }
        if w.alpha <= 0.0 || w.layer < 0 || !w.bounds.contains(pt) {
            continue;
        }
        if is_menubar_window(w) {
            return true;
        }
        if is_airhand_overlay_window(w, self_pid)
            || is_tiny_window(w)
            || is_non_interactive_system_overlay(w)
        {
            continue;
        }
        if w.pid == target_pid && (w.layer > 0 || is_auxiliary_same_pid_window(w)) {
            continue;
        }
        return true;
    }
    // 目标窗口未出现在可见列表里，保守地要求回退校验。
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    fn win(
        wid: u32,
        pid: u32,
        layer: i64,
        owner: &str,
        name: &str,
        (x, y, w, h): (f64, f64, f64, f64),
    ) -> CgWindowInfo {
        CgWindowInfo {
            window_id: wid,
            pid,
            layer,
            owner: owner.into(),
            name: name.into(),
            bounds: LogicalRect { x, y, w, h },
            alpha: 1.0,
            on_screen: true,
        }
    }

    fn snap(at: Instant, state: ApplicationState, windows: Vec<CgWindowInfo>) -> CachedSnapshot {
        let active_window = windows
            .last()
            .map(|w| Window::from_parts(w.window_id, w.pid))
            .unwrap_or_else(|| Window::from_parts(10, 200));
        CachedSnapshot {
            captured_at: at,
            state,
            active_window,
            target_info: windows.last().cloned(),
            on_screen_windows: Arc::from(windows),
            frontmost_pid: Some(200),
        }
    }

    #[test]
    fn snapshot_cache_reuses_within_ttl_and_invalidates_immediately() {
        let base = Instant::now();
        let mut cache = TargetCache::default();
        let target = win(10, 200, 0, "Safari", "Docs", (0.0, 0.0, 800.0, 600.0));
        let gen0 = cache.generation();
        cache.store_snapshot(gen0, snap(base, ApplicationState::Active, vec![target.clone()]));

        assert!(cache.fresh_snapshot(base + Duration::from_millis(50)).is_some());
        assert!(cache.fresh_snapshot(base + Duration::from_millis(99)).is_some());
        assert!(cache.fresh_snapshot(base + Duration::from_millis(100)).is_none());

        // Idle state uses longer 250ms TTL.
        cache.store_snapshot(gen0, snap(base, ApplicationState::Minimized, vec![target.clone()]));
        assert!(cache.fresh_snapshot(base + Duration::from_millis(200)).is_some());
        assert!(cache.fresh_snapshot(base + Duration::from_millis(250)).is_none());

        // Explicit invalidation (activate / click / popup change) clears immediately and rejects stale generation writebacks.
        cache.invalidate();
        assert_ne!(cache.generation(), gen0);
        assert!(cache.fresh_snapshot(base).is_none());
        cache.store_snapshot(
            gen0,
            snap(
                base + Duration::from_millis(10),
                ApplicationState::Inactive,
                vec![target],
            ),
        );
        assert!(cache.fresh_snapshot(base + Duration::from_millis(20)).is_none());
    }

    #[test]
    fn ax_memo_skips_unchanged_topology_and_revalidates_on_change_or_ttl() {
        let base = Instant::now();
        let mut cache = TargetCache::default();
        let target = win(10, 200, 0, "Safari", "Docs", (0.0, 0.0, 800.0, 600.0));
        let sibling = win(11, 200, 0, "Safari", "Other", (50.0, 50.0, 800.0, 600.0));
        let fp1 = same_pid_window_topology_fingerprint(
            std::slice::from_ref(&target),
            Window::from_parts(10, 200),
        );
        let fp2 = same_pid_window_topology_fingerprint(
            &[sibling, target],
            Window::from_parts(10, 200),
        );
        assert_ne!(fp1, fp2);

        let mut calls = 0usize;
        assert_eq!(
            cache.resolve_ax_focus(base, Some(200), 200, fp1, false, || {
                calls += 1;
                Some(true)
            }),
            Some(true)
        );
        assert_eq!(calls, 1);

        // Same frontmost PID & topology within 400ms -> 0 AX calls.
        assert_eq!(
            cache.resolve_ax_focus(
                base + Duration::from_millis(200),
                Some(200),
                200,
                fp1,
                false,
                || {
                    calls += 1;
                    Some(false)
                }
            ),
            Some(true)
        );
        assert_eq!(calls, 1);

        // Non-target frontmost PID -> immediate Some(false), 0 AX calls.
        assert_eq!(
            cache.resolve_ax_focus(
                base + Duration::from_millis(210),
                Some(999),
                200,
                fp1,
                false,
                || {
                    calls += 1;
                    Some(true)
                }
            ),
            Some(false)
        );
        assert_eq!(calls, 1);

        // Topology changed (sibling opened) -> re-queries AX immediately.
        assert_eq!(
            cache.resolve_ax_focus(
                base + Duration::from_millis(220),
                Some(200),
                200,
                fp2,
                false,
                || {
                    calls += 1;
                    Some(false)
                }
            ),
            Some(false)
        );
        assert_eq!(calls, 2);

        // Re-validation TTL expired (400ms) -> re-queries AX.
        assert_eq!(
            cache.resolve_ax_focus(
                base + Duration::from_millis(620),
                Some(200),
                200,
                fp2,
                false,
                || {
                    calls += 1;
                    Some(true)
                }
            ),
            Some(true)
        );
        assert_eq!(calls, 3);
    }

    #[test]
    fn spatial_hit_cache_and_upper_blocker_detection() {
        let self_pid = 9999;
        let target = win(10, 200, 0, "飞书", "Chat", (0.0, 33.0, 1400.0, 900.0));
        let watermark = win(20, 300, 25, "飞连助手", "", (0.0, 0.0, 1400.0, 933.0));
        let airhand_overlay = win(30, self_pid, 25, "Airhand", "", (0.0, 0.0, 1400.0, 933.0));
        let foreign = win(40, 400, 0, "Terminal", "zsh", (500.0, 200.0, 500.0, 400.0));
        let menubar = win(
            50,
            100,
            24,
            "Window Server",
            "Menubar",
            (0.0, 0.0, 1400.0, 34.0),
        );
        let sheet = win(60, 200, 8, "飞书", "Sheet", (100.0, 100.0, 300.0, 200.0));
        let pt = CGPoint::new(200.0, 200.0);

        // Only own overlay + same-PID child sheet above target -> 0 main-thread hops needed.
        assert!(!has_overlapping_upper_blocker(
            &[airhand_overlay.clone(), sheet, target.clone()],
            10,
            200,
            self_pid,
            pt,
        ));

        // Fullscreen transparent watermark or foreign window or menubar -> must check AppKit.
        assert!(has_overlapping_upper_blocker(
            &[watermark.clone(), target.clone()],
            10,
            200,
            self_pid,
            pt,
        ));
        assert!(has_overlapping_upper_blocker(
            &[foreign.clone(), target.clone()],
            10,
            200,
            self_pid,
            CGPoint::new(600.0, 300.0),
        ));
        assert!(has_overlapping_upper_blocker(
            &[menubar, target.clone()],
            10,
            200,
            self_pid,
            CGPoint::new(100.0, 33.0),
        ));

        // Spatial/TTL hit-test cache coalesces jitter inside the same 24x24pt cell for 120ms.
        let base = Instant::now();
        let mut cache = TargetCache::default();
        let fp_wm = upper_overlay_fingerprint(
            &[watermark.clone(), target.clone()],
            10,
            200,
            target.bounds,
            self_pid,
        );
        let fp_wm_foreign = upper_overlay_fingerprint(
            &[watermark, foreign, target.clone()],
            10,
            200,
            target.bounds,
            self_pid,
        );
        assert_ne!(fp_wm, fp_wm_foreign);

        cache.store_hit(base, CGPoint::new(100.0, 100.0), 10, fp_wm, true);
        // Nearby point in same 24x24pt cell hits cache.
        assert_eq!(
            cache.lookup_hit(
                base + Duration::from_millis(60),
                CGPoint::new(118.0, 115.0),
                10,
                fp_wm,
            ),
            Some(true)
        );
        // Foreign occluder changed overlay fingerprint -> cache miss!
        assert_eq!(
            cache.lookup_hit(
                base + Duration::from_millis(60),
                CGPoint::new(118.0, 115.0),
                10,
                fp_wm_foreign,
            ),
            None
        );
        // Moving to adjacent 24x24pt cell -> cache miss!
        assert_eq!(
            cache.lookup_hit(
                base + Duration::from_millis(60),
                CGPoint::new(130.0, 115.0),
                10,
                fp_wm,
            ),
            None
        );
        // TTL expiry (120ms) -> cache miss!
        assert_eq!(
            cache.lookup_hit(
                base + Duration::from_millis(120),
                CGPoint::new(100.0, 100.0),
                10,
                fp_wm,
            ),
            None
        );
    }
}
