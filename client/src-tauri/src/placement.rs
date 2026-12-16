//! 多屏相对排布模型与碰撞规避算法（供物理副屏借用与 iPad 无线扩展副屏共用）：
//!
//! * 用归一化模型 [`RelativePlacement`]（`edge`: `left | right | top | bottom`，`align`: 沿公共边的对齐比例
//!   `0.0 = 首端齐平 / 0.5 = 居中 / 1.0 = 尾端齐平`，允许适度错位 `[-0.35, 1.35]` 并保证至少有安全公共通道）
//!   描述副屏相对于 `(0, 0)` 主大屏的摆位，天然跨分辨率、跨 DPI（Windows 物理像素 / macOS 逻辑点）与横竖屏旋转保持一致；
//! * 维护进程内实时缓存（避免仅靠启动时读取的 `config::settings()` `LazyLock` 过时），并提供全局排布代数
//!   [`arrangement_generation`] 供 macOS 输入注入器在拖动重排后瞬时刷新显示器坐标缓存。

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{LazyLock, Mutex};

use serde::{Deserialize, Serialize};
use tokio::sync::watch;

use crate::standby::ScreenRect;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum PlacementEdge {
    Left,
    Right,
    Top,
    Bottom,
}

impl PlacementEdge {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Left => "left",
            Self::Right => "right",
            Self::Top => "top",
            Self::Bottom => "bottom",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "left" => Some(Self::Left),
            "right" => Some(Self::Right),
            "top" => Some(Self::Top),
            "bottom" => Some(Self::Bottom),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RelativePlacement {
    pub edge: PlacementEdge,
    /// 沿主屏公共边的对齐比例：`0.0` = 顶/左齐平，`0.5` = 居中，`1.0` = 底/右齐平；允许 `[-0.35, 1.35]` 适度错位
    pub align: f32,
}

impl Default for RelativePlacement {
    fn default() -> Self {
        Self {
            edge: PlacementEdge::Right,
            align: 0.5,
        }
    }
}

impl RelativePlacement {
    pub fn sanitized(self) -> Self {
        let align = if self.align.is_finite() {
            self.align.clamp(-0.35, 1.35)
        } else {
            0.5
        };
        Self {
            edge: self.edge,
            align,
        }
    }

    pub fn is_default(self) -> bool {
        let s = self.sanitized();
        s.edge == PlacementEdge::Right && (s.align - 0.5).abs() < 0.005
    }

    pub fn encode(self) -> String {
        let s = self.sanitized();
        format!("{}:{:.2}", s.edge.as_str(), s.align)
    }

    pub fn parse(raw: &str) -> Option<Self> {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            return None;
        }
        if let Some((edge_s, align_s)) = trimmed.split_once(':') {
            let edge = PlacementEdge::parse(edge_s)?;
            let align = align_s.trim().parse::<f32>().ok()?;
            Some(Self { edge, align }.sanitized())
        } else {
            let edge = PlacementEdge::parse(trimmed)?;
            Some(Self { edge, align: 0.5 })
        }
    }
}

static SECONDARY_PLACEMENT: Mutex<RelativePlacement> = Mutex::new(RelativePlacement {
    edge: PlacementEdge::Right,
    align: 0.5,
});

static IPAD_PLACEMENT: Mutex<RelativePlacement> = Mutex::new(RelativePlacement {
    edge: PlacementEdge::Right,
    align: 0.5,
});

static DISPLAY_ARRANGEMENT_GEN: AtomicU64 = AtomicU64::new(1);
static DISPLAY_ARRANGEMENT_WATCH: LazyLock<watch::Sender<u64>> =
    LazyLock::new(|| watch::channel(1u64).0);

pub fn init_from_config() {
    let cfg = crate::config::settings();
    if let Some(p) = cfg
        .secondary_placement
        .as_deref()
        .and_then(RelativePlacement::parse)
    {
        *SECONDARY_PLACEMENT.lock().unwrap() = p;
    }
    if let Some(p) = cfg
        .ipad_placement
        .as_deref()
        .and_then(RelativePlacement::parse)
    {
        *IPAD_PLACEMENT.lock().unwrap() = p;
    }
}

pub fn secondary_placement() -> RelativePlacement {
    *SECONDARY_PLACEMENT.lock().unwrap()
}

pub fn set_secondary_placement_cached(p: RelativePlacement) -> RelativePlacement {
    let clean = p.sanitized();
    *SECONDARY_PLACEMENT.lock().unwrap() = clean;
    clean
}

pub fn ipad_placement() -> RelativePlacement {
    *IPAD_PLACEMENT.lock().unwrap()
}

pub fn set_ipad_placement_cached(p: RelativePlacement) -> RelativePlacement {
    let clean = p.sanitized();
    *IPAD_PLACEMENT.lock().unwrap() = clean;
    clean
}

pub fn bump_arrangement_generation() {
    let next = DISPLAY_ARRANGEMENT_GEN.fetch_add(1, Ordering::AcqRel) + 1;
    let _ = DISPLAY_ARRANGEMENT_WATCH.send(next);
}

pub fn subscribe_arrangement_generation() -> watch::Receiver<u64> {
    DISPLAY_ARRANGEMENT_WATCH.subscribe()
}

#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
pub fn arrangement_generation() -> u64 {
    DISPLAY_ARRANGEMENT_GEN.load(Ordering::Acquire)
}

fn rects_overlap(a: ScreenRect, b: ScreenRect) -> bool {
    a.left < b.right && a.right > b.left && a.top < b.bottom && a.bottom > b.top
}

fn min_corridor(span_a: i32, span_b: i32) -> i32 {
    let small = span_a.min(span_b).max(1);
    if small <= 64 {
        small
    } else {
        (small / 3).clamp(64, 240).min(small)
    }
}

fn clamp_tangential(val: i32, span: i32, anchor_lo: i32, anchor_hi: i32) -> i32 {
    let anchor_span = (anchor_hi - anchor_lo).max(1);
    let corridor = min_corridor(anchor_span, span);
    let lo = anchor_lo - span + corridor;
    let hi = anchor_hi - corridor;
    if lo <= hi {
        val.clamp(lo, hi)
    } else {
        anchor_lo + (anchor_span - span) / 2
    }
}

fn is_on_perpendicular_side(edge: PlacementEdge, primary: ScreenRect, other: ScreenRect) -> bool {
    match edge {
        PlacementEdge::Left | PlacementEdge::Right => {
            other.bottom <= primary.top || other.top >= primary.bottom
        }
        PlacementEdge::Top | PlacementEdge::Bottom => {
            other.right <= primary.left || other.left >= primary.right
        }
    }
}

/// 根据主屏矩形、其他已存在活动显示器矩形、目标副屏尺寸与用户拖拽的 [`RelativePlacement`]，
/// 计算不会与任何现有屏幕重叠、且保证顺畅跨屏通道的副屏左上角坐标 `(x, y)`。
pub fn compute_placement_origin(
    primary: ScreenRect,
    others: &[ScreenRect],
    sec_w: u32,
    sec_h: u32,
    placement: RelativePlacement,
) -> (i32, i32) {
    let p = placement.sanitized();
    let pw = (primary.right - primary.left).max(1);
    let ph = (primary.bottom - primary.top).max(1);
    let sw = (sec_w as i32).max(1);
    let sh = (sec_h as i32).max(1);

    let (mut x, mut y) = match p.edge {
        PlacementEdge::Right => {
            let raw_y = primary.top + ((f64::from(ph - sh) * f64::from(p.align)).round() as i32);
            (primary.right, clamp_tangential(raw_y, sh, primary.top, primary.bottom))
        }
        PlacementEdge::Left => {
            let raw_y = primary.top + ((f64::from(ph - sh) * f64::from(p.align)).round() as i32);
            (
                primary.left - sw,
                clamp_tangential(raw_y, sh, primary.top, primary.bottom),
            )
        }
        PlacementEdge::Bottom => {
            let raw_x = primary.left + ((f64::from(pw - sw) * f64::from(p.align)).round() as i32);
            (
                clamp_tangential(raw_x, sw, primary.left, primary.right),
                primary.bottom,
            )
        }
        PlacementEdge::Top => {
            let raw_x = primary.left + ((f64::from(pw - sw) * f64::from(p.align)).round() as i32);
            (
                clamp_tangential(raw_x, sw, primary.left, primary.right),
                primary.top - sh,
            )
        }
    };

    let mut valid_others: Vec<ScreenRect> = others.iter().copied().filter(|r| r.is_valid()).collect();
    if valid_others.is_empty() {
        return (x, y);
    }

    // 1. 先处理垂直相邻侧的角部错位重叠：优先沿当前边切向滑开，保持紧贴主屏不断开
    for &o in &valid_others {
        let cand = ScreenRect::new(x, y, x + sw, y + sh);
        if !rects_overlap(cand, o) || !is_on_perpendicular_side(p.edge, primary, o) {
            continue;
        }
        match p.edge {
            PlacementEdge::Top | PlacementEdge::Bottom => {
                let try_x = if o.left >= primary.right {
                    o.left - sw
                } else {
                    o.right
                };
                let slid = clamp_tangential(try_x, sw, primary.left, primary.right);
                let slid_rect = ScreenRect::new(slid, y, slid + sw, y + sh);
                if !rects_overlap(slid_rect, o) {
                    x = slid;
                }
            }
            PlacementEdge::Left | PlacementEdge::Right => {
                let try_y = if o.top >= primary.bottom {
                    o.top - sh
                } else {
                    o.bottom
                };
                let slid = clamp_tangential(try_y, sh, primary.top, primary.bottom);
                let slid_rect = ScreenRect::new(x, slid, x + sw, slid + sh);
                if !rects_overlap(slid_rect, o) {
                    y = slid;
                }
            }
        }
    }

    // 2. 同向多屏链式排布：按沿法线方向距主屏由近到远排序，依次外推并重钳切向公共通道
    valid_others.sort_by_key(|o| match p.edge {
        PlacementEdge::Right => o.left,
        PlacementEdge::Left => -o.right,
        PlacementEdge::Bottom => o.top,
        PlacementEdge::Top => -o.bottom,
    });

    for _ in 0..=valid_others.len() {
        let mut moved = false;
        for &o in &valid_others {
            let cand = ScreenRect::new(x, y, x + sw, y + sh);
            if !rects_overlap(cand, o) {
                continue;
            }
            match p.edge {
                PlacementEdge::Right => {
                    x = o.right;
                    y = clamp_tangential(y, sh, o.top, o.bottom);
                }
                PlacementEdge::Left => {
                    x = o.left - sw;
                    y = clamp_tangential(y, sh, o.top, o.bottom);
                }
                PlacementEdge::Bottom => {
                    y = o.bottom;
                    x = clamp_tangential(x, sw, o.left, o.right);
                }
                PlacementEdge::Top => {
                    y = o.top - sh;
                    x = clamp_tangential(x, sw, o.left, o.right);
                }
            }
            moved = true;
        }
        if !moved {
            break;
        }
    }

    (x, y)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn placement_encode_parse_and_sanitize() {
        let def = RelativePlacement::default();
        assert!(def.is_default());
        assert_eq!(def.encode(), "right:0.50");
        assert_eq!(RelativePlacement::parse("right:0.50"), Some(def));
        assert_eq!(
            RelativePlacement::parse("bottom"),
            Some(RelativePlacement {
                edge: PlacementEdge::Bottom,
                align: 0.5,
            })
        );
        assert_eq!(
            RelativePlacement::parse("LEFT:9.9"),
            Some(RelativePlacement {
                edge: PlacementEdge::Left,
                align: 1.35,
            })
        );
        let nan_sanitized = RelativePlacement {
            edge: PlacementEdge::Top,
            align: f32::NAN,
        }
        .sanitized();
        assert_eq!(nan_sanitized.align, 0.5);
    }

    #[test]
    fn four_edges_centered_and_flush_on_4k_primary() {
        let primary = ScreenRect::new(0, 0, 3840, 2160);
        // Right centered: (3840, (2160-1080)/2 = 540)
        assert_eq!(
            compute_placement_origin(
                primary,
                &[],
                1920,
                1080,
                RelativePlacement {
                    edge: PlacementEdge::Right,
                    align: 0.5,
                }
            ),
            (3840, 540)
        );
        // Bottom centered: ((3840-1920)/2 = 960, 2160)
        assert_eq!(
            compute_placement_origin(
                primary,
                &[],
                1920,
                1080,
                RelativePlacement {
                    edge: PlacementEdge::Bottom,
                    align: 0.5,
                }
            ),
            (960, 2160)
        );
        // Left top-flush: (-1920, 0)
        assert_eq!(
            compute_placement_origin(
                primary,
                &[],
                1920,
                1080,
                RelativePlacement {
                    edge: PlacementEdge::Left,
                    align: 0.0,
                }
            ),
            (-1920, 0)
        );
        // Top right-flush: (1920, -1344)
        assert_eq!(
            compute_placement_origin(
                primary,
                &[],
                1920,
                1344,
                RelativePlacement {
                    edge: PlacementEdge::Top,
                    align: 1.0,
                }
            ),
            (1920, -1344)
        );
    }

    #[test]
    fn perpendicular_corner_overhang_slides_tangentially_keeping_primary_contact() {
        let primary = ScreenRect::new(0, 0, 3840, 2160);
        // 右侧已有副屏向上探出 270px (y = -270..810)
        let right_other = ScreenRect::new(3840, -270, 5760, 810);
        // 上方副屏向右探出（align = 1.35 会触碰 right_other）
        let (x, y) = compute_placement_origin(
            primary,
            &[right_other],
            1920,
            1344,
            RelativePlacement {
                edge: PlacementEdge::Top,
                align: 1.35,
            },
        );
        // 应沿顶边向左切向滑开，继续紧贴主屏顶边 (y = -1344) 且不与 right_other 重叠
        assert_eq!(y, -1344);
        assert!(x + 1920 <= right_other.left);
        assert!(!rects_overlap(ScreenRect::new(x, y, x + 1920, y + 1344), right_other));
    }

    #[test]
    fn codirectional_three_screen_chain_maintains_corridor_and_zero_overlap() {
        let primary = ScreenRect::new(0, 0, 3840, 2160);
        let right_laptop = ScreenRect::new(3840, 540, 5760, 1620);
        let (x, y) = compute_placement_origin(
            primary,
            &[right_laptop],
            1920,
            1344,
            RelativePlacement {
                edge: PlacementEdge::Right,
                align: 0.0,
            },
        );
        assert_eq!(x, 5760);
        let cand = ScreenRect::new(x, y, x + 1920, y + 1344);
        assert!(!rects_overlap(cand, right_laptop));
        let overlap_y = cand.bottom.min(right_laptop.bottom) - cand.top.max(right_laptop.top);
        assert!(overlap_y >= 240, "expected >=240px corridor, got {overlap_y}");
    }
}
