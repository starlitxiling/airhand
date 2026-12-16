//! Multi-display 2D geometry & continuous overlap projection for Airhand Flow 2.0.
//!
//! Pure math with zero OS dependencies so both macOS/Windows hooks and the 128-seed
//! deterministic simulation tests share a single source of truth.

use serde::{Deserialize, Serialize};

/// Corner deadzone (logical points) preventing accidental edge crossings at macOS Hot Corners,
/// Windows close buttons, or Start menu corners.
pub const CORNER_DEADZONE_PT: f64 = 32.0;

/// Distance from outer display boundary (logical points) considered "touching the edge".
pub const EDGE_TOLERANCE_PT: f64 = 2.0;

/// Inset (logical points) applied when returning the local cursor back onto the host screen
/// so it does not immediately re-trigger the same outer boundary.
pub const RETURN_INSET_PT: f64 = 12.0;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum FlowEdge {
    Left,
    Right,
    Top,
    Bottom,
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FlowRect {
    pub x: f64,
    pub y: f64,
    pub w: f64,
    pub h: f64,
}

impl FlowRect {
    pub const fn new(x: f64, y: f64, w: f64, h: f64) -> Self {
        Self { x, y, w, h }
    }

    pub fn is_valid(self) -> bool {
        self.w > 0.0 && self.h > 0.0 && self.x.is_finite() && self.y.is_finite()
    }

    pub fn right(self) -> f64 {
        self.x + self.w
    }

    pub fn bottom(self) -> f64 {
        self.y + self.h
    }
}

/// Configured neighboring computer attached to one outer edge of the local active display union.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FlowNeighbor {
    pub peer_id: String,
    /// Active `ControllerService` session ID (`0` when offline/disconnected).
    pub sid: u32,
    pub label: String,
    pub edge: FlowEdge,
    /// Normalized center (`0.0..=1.0`) along the shared edge (default `0.5`).
    #[serde(default = "default_align")]
    pub align: f64,
    /// Normalized span (`0.2..=1.0`) along the shared edge (default `1.0`).
    #[serde(default = "default_span")]
    pub span: f64,
    /// Remote display logical width (used for relative delta scaling).
    #[serde(default = "default_remote_w")]
    pub remote_w: f64,
    /// Remote display logical height (used for relative delta scaling).
    #[serde(default = "default_remote_h")]
    pub remote_h: f64,
    /// Offline neighbor edges behave as a solid wall (never capture).
    #[serde(default = "default_true")]
    pub online: bool,
    /// Clamshell / 0 active displays neighbor: emit toast instead of blind capture.
    #[serde(default)]
    pub clamshell: bool,
    #[serde(default)]
    pub swap_ctrl_cmd: bool,
    #[serde(default)]
    pub invert_scroll: bool,
}

fn default_align() -> f64 {
    0.5
}
fn default_span() -> f64 {
    1.0
}
fn default_remote_w() -> f64 {
    1920.0
}
fn default_remote_h() -> f64 {
    1080.0
}
fn default_true() -> bool {
    true
}

impl FlowNeighbor {
    pub fn sanitized(mut self) -> Self {
        self.align = if self.align.is_finite() {
            self.align.clamp(0.0, 1.0)
        } else {
            0.5
        };
        self.span = if self.span.is_finite() {
            self.span.clamp(0.15, 1.0)
        } else {
            1.0
        };
        self.remote_w = if self.remote_w.is_finite() && self.remote_w >= 320.0 {
            self.remote_w.min(15360.0)
        } else {
            1920.0
        };
        self.remote_h = if self.remote_h.is_finite() && self.remote_h >= 240.0 {
            self.remote_h.min(8640.0)
        } else {
            1080.0
        };
        self
    }

    /// Normalized `[lo, hi]` interval covered by this neighbor along its shared edge.
    pub fn edge_interval(&self) -> (f64, f64) {
        let half = (self.span * 0.5).clamp(0.075, 0.5);
        let lo = (self.align - half).clamp(0.0, 1.0);
        let hi = (self.align + half).clamp(lo, 1.0);
        (lo, hi)
    }
}

/// Compute the bounding box union of active local displays.
pub fn bounds_union(rects: &[FlowRect]) -> Option<FlowRect> {
    let mut min_x = f64::INFINITY;
    let mut min_y = f64::INFINITY;
    let mut max_x = f64::NEG_INFINITY;
    let mut max_y = f64::NEG_INFINITY;
    let mut any = false;
    for r in rects.iter().copied().filter(|r| r.is_valid()) {
        min_x = min_x.min(r.x);
        min_y = min_y.min(r.y);
        max_x = max_x.max(r.right());
        max_y = max_y.max(r.bottom());
        any = true;
    }
    any.then_some(FlowRect::new(min_x, min_y, max_x - min_x, max_y - min_y))
}

#[derive(Debug, Clone, PartialEq)]
pub struct EdgeCandidate {
    pub neighbor_index: usize,
    pub edge: FlowEdge,
    /// Outward push component (> 0) for this move event.
    pub outward_push: f64,
    /// Projected normalized entry point `(rx, ry)` on the remote peer (`0.0..=1.0`).
    pub entry_rx: f64,
    pub entry_ry: f64,
}

/// Detect whether the cursor at `(cx, cy)` moving by `(dx, dy)` is pushing against an outer
/// boundary of `local_displays` that has a neighboring peer, respecting the 32pt corner deadzone.
pub fn detect_edge_candidate(
    local_displays: &[FlowRect],
    cx: f64,
    cy: f64,
    dx: f64,
    dy: f64,
    neighbors: &[FlowNeighbor],
) -> Option<EdgeCandidate> {
    if neighbors.is_empty() || local_displays.is_empty() {
        return None;
    }
    let union = bounds_union(local_displays)?;
    if union.w <= 2.0 * CORNER_DEADZONE_PT || union.h <= 2.0 * CORNER_DEADZONE_PT {
        return None;
    }

    // Check which outer edge is being pushed and ensure cursor is outside the 32pt corner deadzone.
    let mut candidates: Vec<(FlowEdge, f64, f64)> = Vec::with_capacity(2);
    if dx < 0.0 && (cx - union.x).abs() <= EDGE_TOLERANCE_PT {
        let local_y = cy - union.y;
        if local_y >= CORNER_DEADZONE_PT && (union.h - local_y) >= CORNER_DEADZONE_PT {
            let t = (local_y / union.h).clamp(0.0, 1.0);
            candidates.push((FlowEdge::Left, -dx, t));
        }
    }
    if dx > 0.0 && (union.right() - cx).abs() <= EDGE_TOLERANCE_PT {
        let local_y = cy - union.y;
        if local_y >= CORNER_DEADZONE_PT && (union.h - local_y) >= CORNER_DEADZONE_PT {
            let t = (local_y / union.h).clamp(0.0, 1.0);
            candidates.push((FlowEdge::Right, dx, t));
        }
    }
    if dy < 0.0 && (cy - union.y).abs() <= EDGE_TOLERANCE_PT {
        let local_x = cx - union.x;
        if local_x >= CORNER_DEADZONE_PT && (union.w - local_x) >= CORNER_DEADZONE_PT {
            let t = (local_x / union.w).clamp(0.0, 1.0);
            candidates.push((FlowEdge::Top, -dy, t));
        }
    }
    if dy > 0.0 && (union.bottom() - cy).abs() <= EDGE_TOLERANCE_PT {
        let local_x = cx - union.x;
        if local_x >= CORNER_DEADZONE_PT && (union.w - local_x) >= CORNER_DEADZONE_PT {
            let t = (local_x / union.w).clamp(0.0, 1.0);
            candidates.push((FlowEdge::Bottom, dy, t));
        }
    }

    // Prefer the edge with the largest outward push.
    candidates.sort_by(|a, b| b.1.total_cmp(&a.1));

    for (edge, push, t) in candidates {
        // Match the neighbor on `edge` whose overlap interval contains `t` (tie-break: closest center).
        let mut best: Option<(usize, f64, f64)> = None;
        for (idx, n) in neighbors.iter().enumerate() {
            if n.edge != edge {
                continue;
            }
            let (lo, hi) = n.edge_interval();
            if t >= lo && t <= hi {
                let dist = (t - n.align).abs();
                let local_t = if (hi - lo) > 1e-6 {
                    ((t - lo) / (hi - lo)).clamp(0.0, 1.0)
                } else {
                    0.5
                };
                if best.is_none_or(|(_, best_dist, _)| dist < best_dist) {
                    best = Some((idx, dist, local_t));
                }
            }
        }
        if let Some((neighbor_index, _, mapped_t)) = best {
            let (entry_rx, entry_ry) = match edge {
                // Crossing local Left -> enter remote Right edge
                FlowEdge::Left => (0.992, mapped_t),
                // Crossing local Right -> enter remote Left edge
                FlowEdge::Right => (0.008, mapped_t),
                // Crossing local Top -> enter remote Bottom edge
                FlowEdge::Top => (mapped_t, 0.992),
                // Crossing local Bottom -> enter remote Top edge
                FlowEdge::Bottom => (mapped_t, 0.008),
            };
            return Some(EdgeCandidate {
                neighbor_index,
                edge,
                outward_push: push,
                entry_rx,
                entry_ry,
            });
        }
    }
    None
}

/// Project a remote cursor returning across `edge.opposite()` back to a local screen point
/// (inset by [`RETURN_INSET_PT`] so the local cursor does not immediately bounce back).
pub fn project_return_point(
    local_displays: &[FlowRect],
    edge: FlowEdge,
    neighbor: Option<&FlowNeighbor>,
    remote_rx: f64,
    remote_ry: f64,
) -> (f64, f64) {
    let Some(union) = bounds_union(local_displays) else {
        return (100.0, 100.0);
    };
    let (lo, hi) = neighbor.map(|n| n.edge_interval()).unwrap_or((0.0, 1.0));
    let span = (hi - lo).max(0.05);
    let inset_x = RETURN_INSET_PT.min(union.w * 0.25);
    let inset_y = RETURN_INSET_PT.min(union.h * 0.25);
    match edge {
        FlowEdge::Left => {
            let t = (lo + remote_ry.clamp(0.0, 1.0) * span).clamp(0.05, 0.95);
            (union.x + inset_x, union.y + union.h * t)
        }
        FlowEdge::Right => {
            let t = (lo + remote_ry.clamp(0.0, 1.0) * span).clamp(0.05, 0.95);
            (union.right() - inset_x, union.y + union.h * t)
        }
        FlowEdge::Top => {
            let t = (lo + remote_rx.clamp(0.0, 1.0) * span).clamp(0.05, 0.95);
            (union.x + union.w * t, union.y + inset_y)
        }
        FlowEdge::Bottom => {
            let t = (lo + remote_rx.clamp(0.0, 1.0) * span).clamp(0.05, 0.95);
            (union.x + union.w * t, union.bottom() - inset_y)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn peer(id: &str, edge: FlowEdge, align: f64, span: f64) -> FlowNeighbor {
        FlowNeighbor {
            peer_id: id.into(),
            sid: 1,
            label: id.into(),
            edge,
            align,
            span,
            remote_w: 1920.0,
            remote_h: 1080.0,
            online: true,
            clamshell: false,
            swap_ctrl_cmd: false,
            invert_scroll: false,
        }
    }

    #[test]
    fn corner_deadzone_blocks_edge_crossing_within_32pt() {
        let local = [FlowRect::new(0.0, 0.0, 2560.0, 1440.0)];
        let peers = [peer("win", FlowEdge::Right, 0.5, 1.0)];
        // Top-right corner (y = 10 < 32) and bottom-right corner (y = 1425, 15 < 32) must NOT trigger.
        assert!(detect_edge_candidate(&local, 2560.0, 10.0, 8.0, 0.0, &peers).is_none());
        assert!(detect_edge_candidate(&local, 2560.0, 1425.0, 8.0, 0.0, &peers).is_none());
        // Mid-edge triggers cleanly.
        let hit = detect_edge_candidate(&local, 2560.0, 720.0, 8.0, 0.0, &peers).unwrap();
        assert_eq!(hit.neighbor_index, 0);
        assert_eq!(hit.edge, FlowEdge::Right);
        assert!((hit.entry_ry - 0.5).abs() < 0.01);
    }

    #[test]
    fn multi_peer_2d_overlap_projection_routes_to_matching_segment() {
        let local = [FlowRect::new(0.0, 0.0, 2000.0, 1000.0)];
        // Two peers stacked on the right edge: top half ("mac-mini") and bottom half ("win-pc").
        let peers = [
            peer("mac-mini", FlowEdge::Right, 0.25, 0.5),
            peer("win-pc", FlowEdge::Right, 0.75, 0.5),
        ];
        let top_hit = detect_edge_candidate(&local, 2000.0, 250.0, 10.0, 0.0, &peers).unwrap();
        assert_eq!(top_hit.neighbor_index, 0);
        assert!((top_hit.entry_ry - 0.5).abs() < 0.01);

        let bot_hit = detect_edge_candidate(&local, 2000.0, 750.0, 10.0, 0.0, &peers).unwrap();
        assert_eq!(bot_hit.neighbor_index, 1);
        assert!((bot_hit.entry_ry - 0.5).abs() < 0.01);

        // Return projection maps remote center back to the matching local segment with inset.
        let (rx, ry) = project_return_point(&local, FlowEdge::Right, Some(&peers[1]), 0.0, 0.5);
        assert!((rx - (2000.0 - RETURN_INSET_PT)).abs() < 0.01);
        assert!((ry - 750.0).abs() < 1.0);
    }
}
