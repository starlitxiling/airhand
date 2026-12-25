//! macOS 窗口采集几何计算、Retina 缩放选择、坐标换算与标题格式化。

use objc2_core_foundation::{CGPoint, CGRect, CGSize};

use crate::host::macos::{self, Display};

/// 标题最长字符数（与 Windows 160 UTF-16 码元上限对齐）
const MAX_TITLE_CHARS: usize = 160;
/// 过滤掉过小的辅助/工具窗口（逻辑点）
pub(super) const MIN_WINDOW_WIDTH: f64 = 64.0;
pub(super) const MIN_WINDOW_HEIGHT: f64 = 48.0;
/// 独立 `layer == 0` 子窗口（`ChildScope`）的最小逻辑点尺寸阈值（`200 × 140 pt`）。
/// 小于该阈值的任何同进程窗口（无论是否有标题，如 macOS `~46×24` 屏幕共享胶囊指示条、
/// `54×54`/`64×64` 徽标、`120×120` GIF 悬停预览、`153×150` 台前调度缩略图）一律不得作为独立子窗口弹出。
pub(super) const MIN_INDEPENDENT_CHILD_WIDTH: f64 = 200.0;
pub(super) const MIN_INDEPENDENT_CHILD_HEIGHT: f64 = 140.0;

/// 逻辑坐标系矩形（点，主显示器左上角为原点，副屏坐标可为负值）。
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct LogicalRect {
    pub(super) x: f64,
    pub(super) y: f64,
    pub(super) w: f64,
    pub(super) h: f64,
}

impl LogicalRect {
    #[cfg(test)]
    pub(super) fn centered_on(self, display: Self) -> Option<Self> {
        let placed = Self {
            x: display.x + ((display.w - self.w) / 2.).floor(),
            y: display.y + ((display.h - self.h) / 2.).floor(),
            ..self
        };
        placed.local_crop(display).map(|_| placed)
    }

    /// Center `self` inside `display` when smaller than `display`, or clamp top-left to
    /// `display`'s origin when wider/taller than `display`.
    pub(super) fn centered_on_or_clamped(self, display: Self) -> Option<Self> {
        if !self.w.is_finite()
            || !self.h.is_finite()
            || !display.x.is_finite()
            || !display.y.is_finite()
            || !display.w.is_finite()
            || !display.h.is_finite()
            || self.w <= 0.0
            || self.h <= 0.0
            || display.w < 2.0
            || display.h < 2.0
        {
            return None;
        }
        let x = if self.w <= display.w {
            display.x + ((display.w - self.w) * 0.5).floor()
        } else {
            display.x
        };
        let y = if self.h <= display.h {
            display.y + ((display.h - self.h) * 0.5).floor()
        } else {
            display.y
        };
        Some(Self { x, y, ..self })
    }

    #[cfg(test)]
    pub(super) fn local_crop(self, display: Self) -> Option<CGRect> {
        let x = self.x - display.x;
        let y = self.y - display.y;
        (x >= 0.
            && y >= 0.
            && self.w > 0.
            && self.h > 0.
            && x + self.w <= display.w
            && y + self.h <= display.h)
            .then_some(CGRect {
                origin: CGPoint { x, y },
                size: CGSize {
                    width: self.w,
                    height: self.h,
                },
            })
    }

    #[cfg(test)]
    pub(super) fn union(self, other: Self) -> Self {
        if self.w <= 0.0 || self.h <= 0.0 {
            return other;
        }
        if other.w <= 0.0 || other.h <= 0.0 {
            return self;
        }
        let x0 = self.x.min(other.x);
        let y0 = self.y.min(other.y);
        let x1 = (self.x + self.w).max(other.x + other.w);
        let y1 = (self.y + self.h).max(other.y + other.h);
        Self {
            x: x0,
            y: y0,
            w: (x1 - x0).max(0.0),
            h: (y1 - y0).max(0.0),
        }
    }

    #[cfg(test)]
    pub(super) fn union_all(iter: impl IntoIterator<Item = Self>) -> Option<Self> {
        let mut iter = iter.into_iter().filter(|r| r.w > 0.0 && r.h > 0.0);
        let first = iter.next()?;
        Some(iter.fold(first, Self::union))
    }

    pub(super) fn intersect(self, other: Self) -> Option<Self> {
        let x0 = self.x.max(other.x);
        let y0 = self.y.max(other.y);
        let x1 = (self.x + self.w).min(other.x + other.w);
        let y1 = (self.y + self.h).min(other.y + other.h);
        (x1 > x0 && y1 > y0 && (x1 - x0).is_finite() && (y1 - y0).is_finite()).then_some(Self {
            x: x0,
            y: y0,
            w: x1 - x0,
            h: y1 - y0,
        })
    }

    /// Intersect `self` (e.g. a multi-window union bounding box) with `display`, returning
    /// `(global_clamped_rect, display_local_source_rect)` whenever the visible intersection is `>= 2×2` pt.
    pub(super) fn clamped_local_crop(self, display: Self) -> Option<(Self, CGRect)> {
        let clamped = self.intersect(display)?;
        if clamped.w < 2.0 || clamped.h < 2.0 {
            return None;
        }
        let local = CGRect {
            origin: CGPoint {
                x: clamped.x - display.x,
                y: clamped.y - display.y,
            },
            size: CGSize {
                width: clamped.w,
                height: clamped.h,
            },
        };
        Some((clamped, local))
    }

    /// Compute a nudged top-left position inside `display`'s visible frame (below `menubar_h`)
    /// when `self` overhangs outside `display`. Returns `None` when `self` already fits inside.
    pub(super) fn fit_to_display(self, display: Self, menubar_h: f64) -> Option<CGPoint> {
        if !self.x.is_finite()
            || !self.y.is_finite()
            || !self.w.is_finite()
            || !self.h.is_finite()
            || !display.x.is_finite()
            || !display.y.is_finite()
            || !display.w.is_finite()
            || !display.h.is_finite()
            || self.w <= 0.0
            || self.h <= 0.0
            || display.w <= 0.0
            || display.h <= 0.0
        {
            return None;
        }
        let safe_menubar = if menubar_h.is_finite() {
            menubar_h.max(0.0).min(display.h)
        } else {
            0.0
        };
        let top_y = display.y + safe_menubar;
        let avail_h = (display.h - safe_menubar).max(0.0);

        let new_x = if self.w <= display.w {
            self.x.min(display.x + display.w - self.w).max(display.x)
        } else {
            display.x
        };
        let new_y = if self.h <= avail_h {
            self.y.min(display.y + display.h - self.h).max(top_y)
        } else {
            top_y
        };
        if (new_x - self.x).abs() > 0.5 || (new_y - self.y).abs() > 0.5 {
            Some(CGPoint::new(new_x, new_y))
        } else {
            None
        }
    }

    pub(super) fn within_margin(self, other: Self, margin: f64) -> bool {
        self.w > 0.0
            && self.h > 0.0
            && other.w > 0.0
            && other.h > 0.0
            && self.x - margin <= other.x + other.w
            && self.x + self.w + margin >= other.x
            && self.y - margin <= other.y + other.h
            && self.y + self.h + margin >= other.y
    }

    pub(super) fn nearly_equals(self, other: Self, tol: f64) -> bool {
        (self.x - other.x).abs() <= tol
            && (self.y - other.y).abs() <= tol
            && (self.w - other.w).abs() <= tol
            && (self.h - other.h).abs() <= tol
    }

    pub(super) fn contains(self, pt: CGPoint) -> bool {
        self.w > 0.0
            && self.h > 0.0
            && pt.x >= self.x
            && pt.x < self.x + self.w
            && pt.y >= self.y
            && pt.y < self.y + self.h
    }

    pub(super) fn intersection_area(self, other: Self) -> f64 {
        let x0 = self.x.max(other.x);
        let y0 = self.y.max(other.y);
        let x1 = (self.x + self.w).min(other.x + other.w);
        let y1 = (self.y + self.h).min(other.y + other.h);
        if x1 > x0 && y1 > y0 {
            (x1 - x0) * (y1 - y0)
        } else {
            0.0
        }
    }

    pub(super) fn center(self) -> CGPoint {
        CGPoint::new(self.x + self.w * 0.5, self.y + self.h * 0.5)
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) struct DisplayRect {
    pub(super) id: u32,
    pub(super) bounds: LogicalRect,
    pub(super) scale: f64,
    pub(super) primary: bool,
}

#[derive(Clone, Debug)]
pub(super) struct CgWindowInfo {
    pub(super) window_id: u32,
    pub(super) pid: u32,
    pub(super) layer: i64,
    pub(super) owner: String,
    pub(super) name: String,
    pub(super) bounds: LogicalRect,
    pub(super) alpha: f64,
    pub(super) on_screen: bool,
}

pub(super) fn display_rects() -> Vec<DisplayRect> {
    display_rects_from(&macos::displays())
}

pub(super) fn display_rects_from(displays: &[Display]) -> Vec<DisplayRect> {
    displays
        .iter()
        .map(|d| DisplayRect {
            id: d.id,
            bounds: LogicalRect {
                x: d.x,
                y: d.y,
                w: d.points_w,
                h: d.points_h,
            },
            scale: d.scale().clamp(1.0, 4.0),
            primary: d.primary,
        })
        .collect()
}

/// Select the owning display for `rect` by maximum intersection area, falling back to center
/// containment, nearest display center, or primary display.
pub(super) fn best_display_for_rect(
    rect: LogicalRect,
    displays: &[DisplayRect],
) -> Option<DisplayRect> {
    if displays.is_empty() {
        return None;
    }
    let mut best: Option<(f64, DisplayRect)> = None;
    for &d in displays {
        let area = rect.intersection_area(d.bounds);
        if area > 0.0 && best.is_none_or(|(best_area, _)| area > best_area) {
            best = Some((area, d));
        }
    }
    if let Some((_, d)) = best {
        return Some(d);
    }
    let center = rect.center();
    if let Some(&d) = displays.iter().find(|d| d.bounds.contains(center)) {
        return Some(d);
    }
    displays
        .iter()
        .copied()
        .min_by(|a, b| {
            let ca = a.bounds.center();
            let cb = b.bounds.center();
            let da = (ca.x - center.x).powi(2) + (ca.y - center.y).powi(2);
            let db = (cb.x - center.x).powi(2) + (cb.y - center.y).powi(2);
            da.partial_cmp(&db).unwrap_or(std::cmp::Ordering::Equal)
        })
        .or_else(|| displays.iter().copied().find(|d| d.primary))
        .or_else(|| displays.first().copied())
}

/// Infer the active macOS menu bar height (in logical points) at the top of `display` from `on_screen`.
pub(super) fn menubar_height_on_display(display: LogicalRect, on_screen: &[CgWindowInfo]) -> f64 {
    on_screen
        .iter()
        .filter(|w| {
            w.on_screen
                && w.alpha > 0.0
                && w.layer == 24
                && w.name.eq_ignore_ascii_case("Menubar")
                && (w.bounds.y - display.y).abs() <= 4.0
                && w.bounds.h > 0.0
                && w.bounds.h <= 64.0
                && w.bounds.intersection_area(display) > 0.0
        })
        .map(|w| (w.bounds.y + w.bounds.h - display.y).clamp(0.0, 64.0))
        .fold(0.0_f64, f64::max)
}

/// Returns `true` when `rect` lies wholly within the top menu bar strip of `display`
/// (e.g. an `NSStatusItem` tray icon window at `layer == 25` or full-width `30pt` menubar bar).
pub(super) fn is_inside_menubar_strip(
    rect: LogicalRect,
    display: LogicalRect,
    menubar_h: f64,
) -> bool {
    let strip_h = menubar_h.max(36.0);
    rect.h <= 44.0
        && rect.y >= display.y - 2.0
        && rect.y + rect.h <= display.y + strip_h + 2.0
        && rect.x >= display.x - 4.0
        && rect.x + rect.w <= display.x + display.w + 4.0
}

/// Returns `true` when `w` is an untitled top menu-bar proxy strip on ANY display in `displays`
/// (e.g. QQ/WeChat's `(0, 0, 1920, 30)` `layer == 0` bar on the primary monitor, even while `root`
/// is mounted on a negative-coordinate virtual `AppDisplay`).
pub(super) fn is_menubar_proxy_strip(
    w: &CgWindowInfo,
    displays: &[DisplayRect],
    on_screen: &[CgWindowInfo],
) -> bool {
    if !w.name.trim().is_empty() {
        return false;
    }
    displays.iter().any(|d| {
        let mb_h = menubar_height_on_display(d.bounds, on_screen);
        is_inside_menubar_strip(w.bounds, d.bounds, mb_h)
            && ((d.bounds.w > 0.0 && w.bounds.w >= d.bounds.w * 0.85)
                || (w.bounds.h <= 36.0 && w.bounds.w >= 800.0))
    })
}

/// Returns `true` when `w` is an untitled window covering `>= 88%` of ANY display in `displays`.
pub(super) fn is_fullscreen_untitled_overlay(
    w: &CgWindowInfo,
    displays: &[DisplayRect],
) -> bool {
    w.name.trim().is_empty()
        && displays.iter().any(|d| {
            d.bounds.w > 0.0
                && d.bounds.h > 0.0
                && w.bounds.intersection_area(d.bounds) >= 0.88 * d.bounds.w * d.bounds.h
        })
}

/// 按与窗口相交面积最大的显示器取 Retina 像素缩放系数（兼容跨屏与负坐标副屏）。
pub(super) fn scale_for_rect(rect: LogicalRect, displays: &[DisplayRect]) -> f64 {
    best_display_for_rect(rect, displays).map_or(1.0, |d| d.scale)
}

/// 逻辑点尺寸乘以 Retina 缩放系数，并取偶数物理像素（`>= 2` 且不超过 8K 像素预算）。
pub(super) fn even_physical_size(logical_w: f64, logical_h: f64, scale: f64) -> Option<(u32, u32)> {
    if !logical_w.is_finite()
        || !logical_h.is_finite()
        || !scale.is_finite()
        || logical_w <= 0.0
        || logical_h <= 0.0
    {
        return None;
    }
    let s = scale.clamp(1.0, 4.0);
    let round_even = |v: f64| -> u32 {
        let px = (v * s).round().clamp(2.0, 16384.0) as u32;
        (px & !1).max(2)
    };
    let (w, h) = (round_even(logical_w), round_even(logical_h));
    if u64::from(w) * u64::from(h) > 8192 * 4320 {
        return None;
    }
    Some((w, h))
}

fn title_starts_with_owner(title: &str, owner: &str) -> bool {
    if title == owner {
        return true;
    }
    title
        .strip_prefix(owner)
        .is_some_and(|rest| rest.starts_with(|c: char| !c.is_alphanumeric()))
}

/// 智能标题格式化：
/// * 有非空窗口标题且不以应用名开头时格式化为 `"{owner} — {title}"`；
/// * 已以应用名开头或相同则直接保留 `title`；
/// * 标题为空（未授权屏幕录制或无标题窗口）时回退为 `owner`。
pub(super) fn format_window_title(owner: &str, raw_title: &str) -> Option<String> {
    let owner = owner.trim();
    let title = raw_title.trim();
    let combined = match (owner.is_empty(), title.is_empty()) {
        (true, true) => return None,
        (false, true) => owner.to_owned(),
        (true, false) => title.to_owned(),
        (false, false) => {
            if title_starts_with_owner(title, owner) {
                title.to_owned()
            } else {
                format!("{owner} — {title}")
            }
        }
    };
    let truncated: String = combined.chars().take(MAX_TITLE_CHARS).collect();
    let trimmed = truncated.trim();
    (!trimmed.is_empty()).then(|| trimmed.to_owned())
}

/// 将目标窗口内归一化坐标 `[0.0, 1.0]` 映射为全局逻辑点坐标（兼容负坐标副屏）。
pub(super) fn map_normalized_point(bounds: LogicalRect, norm_x: f32, norm_y: f32) -> Option<CGPoint> {
    if !norm_x.is_finite()
        || !norm_y.is_finite()
        || !bounds.x.is_finite()
        || !bounds.y.is_finite()
        || !bounds.w.is_finite()
        || !bounds.h.is_finite()
        || bounds.w <= 0.0
        || bounds.h <= 0.0
    {
        return None;
    }
    let eps = 0.5_f64.min(bounds.w * 0.5).min(bounds.h * 0.5);
    let x = bounds.x + f64::from(norm_x.clamp(0.0, 1.0)) * (bounds.w - eps).max(0.0);
    let y = bounds.y + f64::from(norm_y.clamp(0.0, 1.0)) * (bounds.h - eps).max(0.0);
    Some(CGPoint::new(x, y))
}

/// 将 CoreGraphics 全局逻辑点（主显示器左上角为原点，+Y 向下）转换为 Cocoa 屏幕坐标
/// （主显示器左下角为原点，+Y 向上）。该换算对主屏及上下左右任意排布的副屏（含负坐标）均严格成立。
pub(super) fn cg_to_cocoa_point(pt: CGPoint, primary_display_height: f64) -> Option<CGPoint> {
    if !pt.x.is_finite()
        || !pt.y.is_finite()
        || !primary_display_height.is_finite()
        || primary_display_height <= 0.0
    {
        return None;
    }
    Some(CGPoint::new(pt.x, primary_display_height - pt.y))
}

pub(super) fn primary_display_height() -> f64 {
    objc2_core_graphics::CGDisplayBounds(objc2_core_graphics::CGMainDisplayID())
        .size
        .height
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dedicated_screen_keeps_the_entire_window_on_its_own_display() {
        let screen = LogicalRect {
            x: -1600.,
            y: 100.,
            w: 1600.,
            h: 1000.,
        };
        let window = LogicalRect {
            x: 231.,
            y: 97.,
            w: 1433.,
            h: 859.,
        };
        let placed = window.centered_on(screen).unwrap();
        assert!(placed.local_crop(screen).is_some());
        assert_eq!((placed.w, placed.h), (window.w, window.h));
        assert!(LogicalRect { w: 1800., ..window }.centered_on(screen).is_none());
    }

    #[test]
    fn child_capture_is_display_local_and_clamps_overhanging_or_union_windows() {
        let monitor = LogicalRect {
            x: -1440.,
            y: 50.,
            w: 1440.,
            h: 900.,
        };
        let window = LogicalRect {
            x: -1400.,
            y: 110.,
            w: 800.,
            h: 600.,
        };
        let crop = window.local_crop(monitor).unwrap();
        assert_eq!((crop.origin.x, crop.origin.y), (40., 60.));
        assert_eq!((crop.size.width, crop.size.height), (800., 600.));
        assert!(LogicalRect { x: -790., ..window }.local_crop(monitor).is_none());
        assert!(LogicalRect { y: 40., ..window }.local_crop(monitor).is_none());

        // mac-xiling ground truth: 1920x1080 display (menubar 30pt), QQ wid=37875 overhanging bottom (y=565, h=859 -> 1424 > 1080)
        // and overhanging left (x=-126, y=98, w=1572, h=859).
        let xiling = LogicalRect {
            x: 0.,
            y: 0.,
            w: 1920.,
            h: 1080.,
        };
        let qq_bottom = LogicalRect {
            x: 234.,
            y: 565.,
            w: 1572.,
            h: 859.,
        };
        assert_eq!(
            qq_bottom.fit_to_display(xiling, 30.0),
            Some(CGPoint::new(234., 221.))
        );
        let (clamped_bottom, crop_bottom) = qq_bottom.clamped_local_crop(xiling).unwrap();
        assert_eq!(
            clamped_bottom,
            LogicalRect {
                x: 234.,
                y: 565.,
                w: 1572.,
                h: 515.,
            }
        );
        assert_eq!((crop_bottom.origin.x, crop_bottom.origin.y), (234., 565.));
        assert_eq!(
            (crop_bottom.size.width, crop_bottom.size.height),
            (1572., 515.)
        );

        let qq_left = LogicalRect {
            x: -126.,
            y: 98.,
            w: 1572.,
            h: 859.,
        };
        assert_eq!(
            qq_left.fit_to_display(xiling, 30.0),
            Some(CGPoint::new(0., 98.))
        );
        let (clamped_left, crop_left) = qq_left.clamped_local_crop(xiling).unwrap();
        assert_eq!(
            clamped_left,
            LogicalRect {
                x: 0.,
                y: 98.,
                w: 1446.,
                h: 859.,
            }
        );
        assert_eq!((crop_left.origin.x, crop_left.origin.y), (0., 98.));

        // Already inside visible frame (WeChat on mac-xiling): no nudge required.
        let wechat = LogicalRect {
            x: 362.,
            y: 79.,
            w: 1433.,
            h: 859.,
        };
        assert_eq!(wechat.fit_to_display(xiling, 30.0), None);

        // Oversized window larger than display clamps top-left cleanly below menu bar without panicking.
        let oversized = LogicalRect {
            x: -200.,
            y: 400.,
            w: 2400.,
            h: 1300.,
        };
        assert_eq!(
            oversized.fit_to_display(xiling, 30.0),
            Some(CGPoint::new(0., 30.))
        );
        let (clamped_over, _) = oversized.clamped_local_crop(xiling).unwrap();
        assert_eq!(
            clamped_over,
            LogicalRect {
                x: 0.,
                y: 400.,
                w: 1920.,
                h: 680.,
            }
        );

        // Union of overhanging QQ + centered image viewer clamps cleanly to display.
        let viewer = LogicalRect {
            x: 650.,
            y: 115.,
            w: 620.,
            h: 823.,
        };
        let union = LogicalRect::union_all([qq_bottom, viewer]).unwrap();
        assert_eq!(
            union,
            LogicalRect {
                x: 234.,
                y: 115.,
                w: 1572.,
                h: 1309.,
            }
        );
        let (clamped_union, crop_union) = union.clamped_local_crop(xiling).unwrap();
        assert_eq!(
            clamped_union,
            LogicalRect {
                x: 234.,
                y: 115.,
                w: 1572.,
                h: 965.,
            }
        );
        assert_eq!((crop_union.size.width, crop_union.size.height), (1572., 965.));
    }

    #[test]
    fn title_formatting_handles_owner_prefix_and_empty_titles() {
        assert_eq!(
            format_window_title("Safari", "Apple").as_deref(),
            Some("Safari — Apple")
        );
        assert_eq!(
            format_window_title("Safari", "Safari — Apple").as_deref(),
            Some("Safari — Apple")
        );
        assert_eq!(
            format_window_title("Safari", "Safari").as_deref(),
            Some("Safari")
        );
        assert_eq!(
            format_window_title("Terminal", "").as_deref(),
            Some("Terminal")
        );
        assert_eq!(
            format_window_title("Terminal", "   ").as_deref(),
            Some("Terminal")
        );
        assert_eq!(
            format_window_title("Mail", "Mailbox").as_deref(),
            Some("Mail — Mailbox")
        );
        assert_eq!(
            format_window_title("", "Untitled").as_deref(),
            Some("Untitled")
        );
        assert_eq!(format_window_title("   ", ""), None);
    }

    #[test]
    fn retina_even_physical_dimensions_and_display_scale_selection() {
        assert_eq!(even_physical_size(800.0, 600.0, 2.0), Some((1600, 1200)));
        assert_eq!(even_physical_size(801.0, 603.0, 1.0), Some((800, 602)));
        assert_eq!(even_physical_size(801.0, 603.0, 2.0), Some((1602, 1206)));
        assert_eq!(even_physical_size(1.0, 1.0, 1.0), Some((2, 2)));
        assert_eq!(even_physical_size(0.0, 600.0, 2.0), None);
        assert_eq!(even_physical_size(-10.0, 600.0, 2.0), None);
        assert_eq!(even_physical_size(f64::NAN, 600.0, 2.0), None);

        let displays = vec![
            DisplayRect {
                id: 2,
                bounds: LogicalRect {
                    x: -1920.0,
                    y: 0.0,
                    w: 1920.0,
                    h: 1080.0,
                },
                scale: 1.0,
                primary: false,
            },
            DisplayRect {
                id: 1,
                bounds: LogicalRect {
                    x: 0.0,
                    y: 0.0,
                    w: 1512.0,
                    h: 982.0,
                },
                scale: 2.0,
                primary: true,
            },
        ];
        // Predominantly on the negative-origin 1x external monitor
        assert_eq!(
            scale_for_rect(
                LogicalRect {
                    x: -1000.0,
                    y: 100.0,
                    w: 900.0,
                    h: 600.0
                },
                &displays
            ),
            1.0
        );
        // Straddling boundary, mostly on 2x Retina main display
        assert_eq!(
            scale_for_rect(
                LogicalRect {
                    x: -100.0,
                    y: 100.0,
                    w: 800.0,
                    h: 600.0
                },
                &displays
            ),
            2.0
        );
    }

    #[test]
    fn cg_to_cocoa_point_converts_primary_and_multidisplay_coordinates() {
        let h_main = 956.0;
        assert_eq!(
            cg_to_cocoa_point(CGPoint::new(0.0, 0.0), h_main),
            Some(CGPoint::new(0.0, 956.0))
        );
        assert_eq!(
            cg_to_cocoa_point(CGPoint::new(735.0, 500.0), h_main),
            Some(CGPoint::new(735.0, 456.0))
        );
        assert_eq!(
            cg_to_cocoa_point(CGPoint::new(1470.0, 956.0), h_main),
            Some(CGPoint::new(1470.0, 0.0))
        );
        assert_eq!(
            cg_to_cocoa_point(CGPoint::new(300.0, -400.0), h_main),
            Some(CGPoint::new(300.0, 1356.0))
        );
        assert_eq!(
            cg_to_cocoa_point(CGPoint::new(300.0, 1200.0), h_main),
            Some(CGPoint::new(300.0, -244.0))
        );
        assert_eq!(
            cg_to_cocoa_point(CGPoint::new(-1200.0, 100.0), h_main),
            Some(CGPoint::new(-1200.0, 856.0))
        );
        assert_eq!(cg_to_cocoa_point(CGPoint::new(f64::NAN, 10.0), h_main), None);
        assert_eq!(cg_to_cocoa_point(CGPoint::new(10.0, 10.0), 0.0), None);
        assert_eq!(cg_to_cocoa_point(CGPoint::new(10.0, 10.0), -100.0), None);
    }
}
