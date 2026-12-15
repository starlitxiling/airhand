//! 跨平台免截屏透明标注叠加层（`airhand_annotate`）：
//!
//! * 纯软件抗锯齿 RGBA/预乘 BGRA 光栅化（圆圈、高亮矩形、带箭头指向线、数字徽章与高对比度胶囊文字），
//!   不依赖平台字体子系统，在 macOS / Windows 均保持一致清晰的视觉效果；
//! * 严格免截屏（fail-closed）：
//!   - macOS：以 `alphaValue = 0.0` 创建穿透 `NSWindow`，先通过 `sck::set_excluded_windows(ExclusionOwner::Annotation, ...)`
//!     验证已排除出所有活动 SCK 视频流后再显现；
//!   - Windows：在 `winsta0\default` 专用 GUI 线程创建 `WS_EX_LAYERED | WS_EX_TRANSPARENT | WS_EX_TOPMOST | WS_EX_NOACTIVATE`
//!     窗口，先验证 `SetWindowDisplayAffinity(WDA_EXCLUDEFROMCAPTURE)` 成功后再调用 `UpdateLayeredWindow` 显现；
//! * 支持按 `(session_id, generation)` 定时自动消退（TTL）以及断线 / 双击 Esc 急停 / 锁屏即时清空。

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{LazyLock, Mutex};
use std::time::Duration;

use airhand_proto::session::{AnnotationItem, AnnotationKind, AnnotationRequest, DisplayInfo};

/// 渲染目标缓冲（BGRA 或 RGBA，始终 4 字节/像素，采用预乘 alpha 便于 Windows `UpdateLayeredWindow` 与 macOS `CGImage` 共用）
pub(crate) struct Canvas {
    pub(crate) width: u32,
    pub(crate) height: u32,
    /// BGRA 预乘字节流
    pub(crate) bgra: Vec<u8>,
}

fn preset_color(name: Option<&str>) -> [u8; 3] {
    match name.map(|s| s.trim().to_ascii_lowercase()).as_deref() {
        Some("blue") => [59, 130, 246],
        Some("green") => [34, 197, 94],
        Some("amber" | "yellow" | "orange") => [245, 158, 11],
        Some("cyan") => [6, 182, 212],
        _ => [239, 68, 68], // 高对比度 Skydive 红
    }
}

impl Canvas {
    pub(crate) fn new(width: u32, height: u32) -> Self {
        Self {
            width,
            height,
            bgra: vec![0u8; (width as usize).saturating_mul(height as usize).saturating_mul(4)],
        }
    }

    #[inline]
    fn blend_px(&mut self, x: i32, y: i32, rgb: [u8; 3], alpha: u8) {
        if x < 0 || y < 0 || x >= self.width as i32 || y >= self.height as i32 || alpha == 0 {
            return;
        }
        let idx = ((y as usize) * (self.width as usize) + (x as usize)) * 4;
        let sa = u32::from(alpha);
        let inv = 255 - sa;
        let sb = (u32::from(rgb[2]) * sa + 127) / 255;
        let sg = (u32::from(rgb[1]) * sa + 127) / 255;
        let sr = (u32::from(rgb[0]) * sa + 127) / 255;

        let db = u32::from(self.bgra[idx]);
        let dg = u32::from(self.bgra[idx + 1]);
        let dr = u32::from(self.bgra[idx + 2]);
        let da = u32::from(self.bgra[idx + 3]);

        self.bgra[idx] = (sb + (db * inv + 127) / 255).min(255) as u8;
        self.bgra[idx + 1] = (sg + (dg * inv + 127) / 255).min(255) as u8;
        self.bgra[idx + 2] = (sr + (dr * inv + 127) / 255).min(255) as u8;
        self.bgra[idx + 3] = (sa + (da * inv + 127) / 255).min(255) as u8;
    }

    fn fill_rect(&mut self, x0: i32, y0: i32, w: i32, h: i32, rgb: [u8; 3], alpha: u8) {
        let sx = x0.max(0);
        let sy = y0.max(0);
        let ex = (x0 + w).min(self.width as i32);
        let ey = (y0 + h).min(self.height as i32);
        for y in sy..ey {
            for x in sx..ex {
                self.blend_px(x, y, rgb, alpha);
            }
        }
    }

    fn stroke_rect(&mut self, x0: i32, y0: i32, w: i32, h: i32, thickness: i32, rgb: [u8; 3]) {
        let t = thickness.max(1);
        self.fill_rect(x0, y0, w, t, rgb, 240);
        self.fill_rect(x0, y0 + h - t, w, t, rgb, 240);
        self.fill_rect(x0, y0 + t, t, (h - 2 * t).max(0), rgb, 240);
        self.fill_rect(x0 + w - t, y0 + t, t, (h - 2 * t).max(0), rgb, 240);
    }

    fn stroke_circle(&mut self, cx: f32, cy: f32, r: f32, thickness: f32, rgb: [u8; 3]) {
        let half = (thickness * 0.5).max(1.0);
        let outer = r + half + 1.0;
        let sx = (cx - outer).floor() as i32;
        let ex = (cx + outer).ceil() as i32;
        let sy = (cy - outer).floor() as i32;
        let ey = (cy + outer).ceil() as i32;
        for y in sy..=ey {
            for x in sx..=ex {
                let d = ((x as f32 + 0.5 - cx).hypot(y as f32 + 0.5 - cy) - r).abs();
                if d <= half + 1.0 {
                    let cov = (1.0 - (d - half).max(0.0)).clamp(0.0, 1.0);
                    self.blend_px(x, y, rgb, (cov * 240.0) as u8);
                }
            }
        }
    }

    fn fill_circle(&mut self, cx: f32, cy: f32, r: f32, rgb: [u8; 3], alpha: u8) {
        let sx = (cx - r - 1.0).floor() as i32;
        let ex = (cx + r + 1.0).ceil() as i32;
        let sy = (cy - r - 1.0).floor() as i32;
        let ey = (cy + r + 1.0).ceil() as i32;
        for y in sy..=ey {
            for x in sx..=ex {
                let d = (x as f32 + 0.5 - cx).hypot(y as f32 + 0.5 - cy);
                if d <= r + 1.0 {
                    let cov = (r + 1.0 - d).clamp(0.0, 1.0);
                    self.blend_px(x, y, rgb, (cov * f32::from(alpha)) as u8);
                }
            }
        }
    }

    fn draw_line(&mut self, x0: f32, y0: f32, x1: f32, y1: f32, thickness: f32, rgb: [u8; 3]) {
        let dx = x1 - x0;
        let dy = y1 - y0;
        let len = dx.hypot(dy);
        if len < 0.5 {
            self.fill_circle(x0, y0, thickness * 0.5, rgb, 240);
            return;
        }
        let steps = (len * 1.5).ceil() as i32;
        let r = (thickness * 0.5).max(1.0);
        for i in 0..=steps {
            let t = i as f32 / steps as f32;
            self.fill_circle(x0 + dx * t, y0 + dy * t, r, rgb, 240);
        }
    }

    fn draw_arrow(&mut self, x0: f32, y0: f32, x1: f32, y1: f32, thickness: f32, rgb: [u8; 3]) {
        self.draw_line(x0, y0, x1, y1, thickness, rgb);
        let angle = (y1 - y0).atan2(x1 - x0);
        let head = (thickness * 4.2).max(14.0);
        let spread = 0.48f32;
        let ax = x1 - head * (angle - spread).cos();
        let ay = y1 - head * (angle - spread).sin();
        let bx = x1 - head * (angle + spread).cos();
        let by = y1 - head * (angle + spread).sin();
        self.draw_line(x1, y1, ax, ay, thickness, rgb);
        self.draw_line(x1, y1, bx, by, thickness, rgb);
    }

    fn draw_pill_label(&mut self, x: i32, y: i32, text: &str, accent: [u8; 3], scale: i32) {
        let clean: String = text
            .chars()
            .filter(|c| !c.is_control())
            .take(48)
            .collect();
        if clean.is_empty() {
            return;
        }
        let s = scale.max(1);
        let glyph_w = 6 * s;
        let glyph_h = 7 * s;
        let pad_x = 8 * s / 2;
        let pad_y = 6 * s / 2;
        let pill_w = (clean.chars().count() as i32) * glyph_w + pad_x * 2;
        let pill_h = glyph_h + pad_y * 2;
        let px = x.clamp(4, (self.width as i32 - pill_w - 4).max(4));
        let py = y.clamp(4, (self.height as i32 - pill_h - 4).max(4));
        self.fill_rect(px, py, pill_w, pill_h, [18, 22, 28], 220);
        self.stroke_rect(px, py, pill_w, pill_h, (s / 2).max(1), accent);
        let mut cursor = px + pad_x;
        for ch in clean.chars() {
            draw_glyph(self, cursor, py + pad_y, ch, s, [248, 250, 252]);
            cursor += glyph_w;
        }
    }
}

/// 精简内置 5x7 ASCII 位图字模（非 ASCII 字符回退为高对比度圆点框，避免无字体依赖崩溃）
fn glyph_5x7(ch: char) -> [u8; 7] {
    match ch.to_ascii_uppercase() {
        '0' => [0x0E, 0x11, 0x13, 0x15, 0x19, 0x11, 0x0E],
        '1' => [0x04, 0x0C, 0x04, 0x04, 0x04, 0x04, 0x0E],
        '2' => [0x0E, 0x11, 0x01, 0x06, 0x08, 0x10, 0x1F],
        '3' => [0x0E, 0x11, 0x01, 0x06, 0x01, 0x11, 0x0E],
        '4' => [0x02, 0x06, 0x0A, 0x12, 0x1F, 0x02, 0x02],
        '5' => [0x1F, 0x10, 0x1E, 0x01, 0x01, 0x11, 0x0E],
        '6' => [0x06, 0x08, 0x10, 0x1E, 0x11, 0x11, 0x0E],
        '7' => [0x1F, 0x01, 0x02, 0x04, 0x08, 0x08, 0x08],
        '8' => [0x0E, 0x11, 0x11, 0x0E, 0x11, 0x11, 0x0E],
        '9' => [0x0E, 0x11, 0x11, 0x0F, 0x01, 0x02, 0x0C],
        'A' => [0x0E, 0x11, 0x11, 0x1F, 0x11, 0x11, 0x11],
        'B' => [0x1E, 0x11, 0x11, 0x1E, 0x11, 0x11, 0x1E],
        'C' => [0x0E, 0x11, 0x10, 0x10, 0x10, 0x11, 0x0E],
        'D' => [0x1C, 0x12, 0x11, 0x11, 0x11, 0x12, 0x1C],
        'E' => [0x1F, 0x10, 0x10, 0x1E, 0x10, 0x10, 0x1F],
        'F' => [0x1F, 0x10, 0x10, 0x1E, 0x10, 0x10, 0x10],
        'G' => [0x0E, 0x11, 0x10, 0x17, 0x11, 0x11, 0x0F],
        'H' => [0x11, 0x11, 0x11, 0x1F, 0x11, 0x11, 0x11],
        'I' => [0x0E, 0x04, 0x04, 0x04, 0x04, 0x04, 0x0E],
        'J' => [0x07, 0x02, 0x02, 0x02, 0x12, 0x12, 0x0C],
        'K' => [0x11, 0x12, 0x14, 0x18, 0x14, 0x12, 0x11],
        'L' => [0x10, 0x10, 0x10, 0x10, 0x10, 0x10, 0x1F],
        'M' => [0x11, 0x1B, 0x15, 0x15, 0x11, 0x11, 0x11],
        'N' => [0x11, 0x19, 0x15, 0x13, 0x11, 0x11, 0x11],
        'O' => [0x0E, 0x11, 0x11, 0x11, 0x11, 0x11, 0x0E],
        'P' => [0x1E, 0x11, 0x11, 0x1E, 0x10, 0x10, 0x10],
        'Q' => [0x0E, 0x11, 0x11, 0x11, 0x15, 0x12, 0x0D],
        'R' => [0x1E, 0x11, 0x11, 0x1E, 0x14, 0x12, 0x11],
        'S' => [0x0F, 0x10, 0x10, 0x0E, 0x01, 0x01, 0x1E],
        'T' => [0x1F, 0x04, 0x04, 0x04, 0x04, 0x04, 0x04],
        'U' => [0x11, 0x11, 0x11, 0x11, 0x11, 0x11, 0x0E],
        'V' => [0x11, 0x11, 0x11, 0x11, 0x11, 0x0A, 0x04],
        'W' => [0x11, 0x11, 0x11, 0x15, 0x15, 0x1B, 0x11],
        'X' => [0x11, 0x11, 0x0A, 0x04, 0x0A, 0x11, 0x11],
        'Y' => [0x11, 0x11, 0x0A, 0x04, 0x04, 0x04, 0x04],
        'Z' => [0x1F, 0x01, 0x02, 0x04, 0x08, 0x10, 0x1F],
        ' ' => [0x00; 7],
        '.' => [0x00, 0x00, 0x00, 0x00, 0x00, 0x0C, 0x0C],
        ',' => [0x00, 0x00, 0x00, 0x00, 0x06, 0x04, 0x08],
        ':' => [0x00, 0x0C, 0x0C, 0x00, 0x0C, 0x0C, 0x00],
        '-' => [0x00, 0x00, 0x00, 0x1F, 0x00, 0x00, 0x00],
        '+' => [0x00, 0x04, 0x04, 0x1F, 0x04, 0x04, 0x00],
        '!' => [0x04, 0x04, 0x04, 0x04, 0x04, 0x00, 0x04],
        '?' => [0x0E, 0x11, 0x02, 0x04, 0x04, 0x00, 0x04],
        '/' => [0x01, 0x02, 0x02, 0x04, 0x08, 0x08, 0x10],
        '(' => [0x02, 0x04, 0x08, 0x08, 0x08, 0x04, 0x02],
        ')' => [0x08, 0x04, 0x02, 0x02, 0x02, 0x04, 0x08],
        '#' => [0x0A, 0x0A, 0x1F, 0x0A, 0x1F, 0x0A, 0x0A],
        _ => [0x0E, 0x11, 0x15, 0x15, 0x11, 0x0E, 0x00],
    }
}

fn draw_glyph(canvas: &mut Canvas, x: i32, y: i32, ch: char, scale: i32, rgb: [u8; 3]) {
    let rows = glyph_5x7(ch);
    for (ry, bits) in rows.iter().enumerate() {
        for rx in 0..5 {
            if (bits & (1 << (4 - rx))) != 0 {
                canvas.fill_rect(x + rx * scale, y + (ry as i32) * scale, scale, scale, rgb, 255);
            }
        }
    }
}

/// 将归一化标注列表光栅化到目标分辨率的透明画布上。
pub(crate) fn render_annotations(width: u32, height: u32, items: &[AnnotationItem]) -> Canvas {
    let mut canvas = Canvas::new(width, height);
    let wf = width as f32;
    let hf = height as f32;
    let short = wf.min(hf);
    let stroke = (short * 0.004).clamp(3.0, 8.0);
    let text_scale = (short / 540.0).round().clamp(2.0, 4.0) as i32;

    for (idx, item) in items.iter().enumerate() {
        let rgb = preset_color(item.color.as_deref());
        let x = item.x.clamp(0.0, 1.0) * wf;
        let y = item.y.clamp(0.0, 1.0) * hf;
        match item.kind {
            AnnotationKind::Circle => {
                let r = (item.x2.abs().clamp(0.008, 0.45) * short).max(16.0);
                canvas.stroke_circle(x, y, r, stroke, rgb);
                if let Some(label) = item.label.as_deref() {
                    canvas.draw_pill_label((x - r) as i32, (y + r + 8.0) as i32, label, rgb, text_scale);
                }
            }
            AnnotationKind::Rect => {
                let rw = (item.x2.abs().clamp(0.005, 1.0) * wf).max(12.0) as i32;
                let rh = (item.y2.abs().clamp(0.005, 1.0) * hf).max(12.0) as i32;
                canvas.fill_rect(x as i32, y as i32, rw, rh, rgb, 36);
                canvas.stroke_rect(x as i32, y as i32, rw, rh, stroke as i32, rgb);
                if let Some(label) = item.label.as_deref() {
                    canvas.draw_pill_label(x as i32, (y as i32) - (10 * text_scale), label, rgb, text_scale);
                }
            }
            AnnotationKind::Arrow => {
                let tx = item.x2.clamp(0.0, 1.0) * wf;
                let ty = item.y2.clamp(0.0, 1.0) * hf;
                canvas.draw_arrow(x, y, tx, ty, stroke, rgb);
                if let Some(label) = item.label.as_deref() {
                    canvas.draw_pill_label(x as i32, y as i32 - 8 * text_scale, label, rgb, text_scale);
                }
            }
            AnnotationKind::Text => {
                let label = item.label.as_deref().unwrap_or("");
                canvas.draw_pill_label(x as i32, y as i32, label, rgb, text_scale);
            }
            AnnotationKind::Badge | AnnotationKind::Unknown(_) => {
                let r = (short * 0.018).clamp(14.0, 26.0);
                canvas.fill_circle(x, y, r, rgb, 235);
                let num = item
                    .label
                    .as_deref()
                    .filter(|s| !s.is_empty())
                    .map(str::to_string)
                    .unwrap_or_else(|| (idx + 1).to_string());
                let short_num: String = num.chars().take(2).collect();
                let s = (text_scale - 1).max(1);
                let tw = (short_num.len() as i32) * 6 * s;
                let th = 7 * s;
                let mut cx = (x as i32) - tw / 2;
                for ch in short_num.chars() {
                    draw_glyph(&mut canvas, cx, (y as i32) - th / 2, ch, s, [255, 255, 255]);
                    cx += 6 * s;
                }
            }
        }
    }
    canvas
}

// ───────────────────────────── 会话级标注状态与 TTL 管理 ─────────────────────────────

struct ActiveOverlay {
    owner_session: u64,
    generation: u64,
    display: u8,
    items: Vec<AnnotationItem>,
}

static STATE: LazyLock<Mutex<Option<ActiveOverlay>>> = LazyLock::new(|| Mutex::new(None));
/// 串行化平台层 `show`/`clear`：确保迟到的光栅化结果绝不会在 `clear_session` / 双击 Esc 之后把僵尸标注画回屏幕。
static PLATFORM_LOCK: LazyLock<Mutex<()>> = LazyLock::new(|| Mutex::new(()));
static NEXT_GEN: AtomicU64 = AtomicU64::new(1);

/// 应用一次透明标注请求（绘制、替换或清空），支持 TTL 自动消退。
pub fn apply(session_id: u64, req: &AnnotationRequest, displays: &[DisplayInfo]) -> Result<(), String> {
    // 显式清空仅清理本会话持有的标注（非所有者会话绝不可清掉其他会话的标注）
    if req.clear && req.items.is_empty() {
        clear_session(session_id);
        return Ok(());
    }

    let generation = NEXT_GEN.fetch_add(1, Ordering::Relaxed);
    let items: Vec<AnnotationItem> = {
        let mut st = STATE.lock().unwrap();
        let mut next = if req.clear {
            Vec::new()
        } else {
            st.as_ref()
                .filter(|o| o.owner_session == session_id && o.display == req.display)
                .map(|o| o.items.clone())
                .unwrap_or_default()
        };
        for it in &req.items {
            if next.len() >= airhand_proto::session::MAX_ANNOTATIONS {
                break;
            }
            next.push(it.clone());
        }
        *st = Some(ActiveOverlay {
            owner_session: session_id,
            generation,
            display: req.display,
            items: next.clone(),
        });
        next
    };

    if items.is_empty() {
        clear_if_gen(session_id, generation);
        return Ok(());
    }

    let Some(disp) = displays
        .iter()
        .find(|d| d.index == req.display)
        .or_else(|| displays.get(req.display as usize))
        .or_else(|| displays.first())
    else {
        clear_if_gen(session_id, generation);
        return Err("no display available for overlay annotation".into());
    };

    {
        let _plat = PLATFORM_LOCK.lock().unwrap();
        let still_current = STATE
            .lock()
            .unwrap()
            .as_ref()
            .is_some_and(|o| o.owner_session == session_id && o.generation == generation);
        if !still_current {
            return Ok(());
        }
        if let Err(e) = platform::show(disp, &items) {
            let mut st = STATE.lock().unwrap();
            if st
                .as_ref()
                .is_some_and(|o| o.owner_session == session_id && o.generation == generation)
            {
                *st = None;
            }
            platform::clear();
            return Err(e);
        }
    }

    if req.ttl_ms > 0 {
        let ttl = Duration::from_millis(u64::from(
            req.ttl_ms.min(airhand_proto::session::MAX_ANNOTATION_TTL_MS),
        ));
        std::thread::spawn(move || {
            std::thread::sleep(ttl);
            clear_if_gen(session_id, generation);
        });
    }
    Ok(())
}

fn clear_if_gen(session_id: u64, generation: u64) {
    let _plat = PLATFORM_LOCK.lock().unwrap();
    let should_clear = {
        let mut st = STATE.lock().unwrap();
        if st
            .as_ref()
            .is_some_and(|o| o.owner_session == session_id && o.generation == generation)
        {
            *st = None;
            true
        } else {
            false
        }
    };
    if should_clear {
        platform::clear();
    }
}

/// 会话断开或双击 Esc 急停时立即清理该会话持有的透明标注。
pub fn clear_session(session_id: u64) {
    let _plat = PLATFORM_LOCK.lock().unwrap();
    let should_clear = {
        let mut st = STATE.lock().unwrap();
        if st.as_ref().is_some_and(|o| o.owner_session == session_id) {
            *st = None;
            true
        } else {
            false
        }
    };
    if should_clear {
        platform::clear();
    }
}

#[cfg(target_os = "macos")]
mod platform {
    use std::cell::RefCell;
    use std::sync::{Arc, Mutex, mpsc};
    use std::time::Duration;

    use airhand_proto::session::{AnnotationItem, DisplayInfo};
    use objc2::rc::{Retained, autoreleasepool};
    use objc2::runtime::AnyObject;
    use objc2::{AllocAnyThread, MainThreadMarker, MainThreadOnly, msg_send};
    use objc2_app_kit::{
        NSBackingStoreType, NSColor, NSImage, NSImageScaling, NSImageView, NSScreen,
        NSStatusWindowLevel, NSWindow, NSWindowAnimationBehavior, NSWindowCollectionBehavior,
        NSWindowStyleMask,
    };
    use objc2_core_foundation::CFRetained;
    use objc2_core_graphics::{
        CGBitmapContextCreate, CGBitmapContextCreateImage, CGColorSpace, CGImageAlphaInfo,
        CGImageByteOrderInfo, kCGColorSpaceSRGB,
    };
    use objc2_foundation::{NSPoint, NSRect, NSSize, NSString};

    use super::render_annotations;
    use crate::host::sck;

    thread_local! {
        static OVERLAY_WIN: RefCell<Option<Retained<NSWindow>>> = const { RefCell::new(None) };
    }

    static OVERLAY_WID: Mutex<Option<u32>> = Mutex::new(None);

    fn on_main<T: Send + 'static>(
        f: impl FnOnce(MainThreadMarker) -> Result<T, String> + Send + 'static,
    ) -> Result<T, String> {
        if let Some(mtm) = MainThreadMarker::new() {
            return f(mtm);
        }
        let Some(app) = crate::host::privacy::macos::app_handle_clone() else {
            return Err("macOS overlay requires initialized AppHandle".into());
        };
        let (tx, rx) = mpsc::sync_channel::<Result<T, String>>(1);
        app.run_on_main_thread(move || {
            let res = match MainThreadMarker::new() {
                Some(mtm) => autoreleasepool(|_| f(mtm)),
                None => Err("not on main thread".into()),
            };
            let _ = tx.send(res);
        })
        .map_err(|e| format!("dispatch overlay to main thread failed: {e}"))?;
        rx.recv_timeout(Duration::from_secs(4))
            .map_err(|_| "timed out dispatching macOS annotation overlay".to_string())?
    }

    fn make_ns_image(bgra: &[u8], w: u32, h: u32) -> Result<Retained<NSImage>, String> {
        let mut buf = bgra.to_vec();
        let cs = unsafe { CGColorSpace::with_name(Some(kCGColorSpaceSRGB)) }
            .ok_or_else(|| "CGColorSpace sRGB failed".to_string())?;
        let bitmap_info = CGImageAlphaInfo::PremultipliedFirst.0
            | CGImageByteOrderInfo::Order32Little.0;
        let ctx = unsafe {
            CGBitmapContextCreate(
                buf.as_mut_ptr().cast(),
                w as usize,
                h as usize,
                8,
                (w as usize) * 4,
                Some(&cs),
                bitmap_info,
            )
        }
        .ok_or_else(|| "CGBitmapContextCreate failed".to_string())?;
        let cg_img: CFRetained<objc2_core_graphics::CGImage> =
            CGBitmapContextCreateImage(Some(&ctx))
                .ok_or_else(|| "CGBitmapContextCreateImage failed".to_string())?;
        let sz = NSSize::new(w as f64, h as f64);
        Ok(NSImage::initWithCGImage_size(NSImage::alloc(), &cg_img, sz))
    }

    pub(super) fn show(disp: &DisplayInfo, items: &[AnnotationItem]) -> Result<(), String> {
        // 先在后台线程完成光栅化，绝不在主线程做重像素计算
        let target_w = disp.width.clamp(320, 1920);
        let target_h = ((u64::from(disp.height) * u64::from(target_w)) / u64::from(disp.width.max(1)))
            .clamp(180, 1200) as u32;
        let canvas = render_annotations(target_w, target_h, items);
        let bgra = Arc::new(canvas.bgra);
        let want_did = crate::host::macos::display(disp.index).ok().map(|d| d.id);
        let (cw, ch) = (canvas.width, canvas.height);

        // 1. 先在主线程以 alpha=0 创建或更新穿透窗口，按 CGDirectDisplayID 精确匹配 NSScreen，拿到 CGWindowID
        let bgra_main = bgra.clone();
        let wid = on_main(move |mtm| {
            let screens = NSScreen::screens(mtm);
            let mut matched = None;
            if let Some(target_did) = want_did {
                let key = NSString::from_str("NSScreenNumber");
                for i in 0..screens.count() {
                    let s = screens.objectAtIndex(i);
                    let desc = s.deviceDescription();
                    let num_obj: *const AnyObject =
                        unsafe { msg_send![&desc, objectForKey: &*key] };
                    if !num_obj.is_null() {
                        let did: u32 = unsafe { msg_send![num_obj, unsignedIntValue] };
                        if did == target_did {
                            matched = Some(s);
                            break;
                        }
                    }
                }
            }
            let screen = if let Some(s) = matched {
                s
            } else if screens.count() > 0 {
                screens.objectAtIndex(0)
            } else {
                return Err("no NSScreen available".into());
            };
            let frame: NSRect = screen.frame();
            let img = make_ns_image(&bgra_main, cw, ch)?;

            OVERLAY_WIN.with(|cell| {
                let mut slot = cell.borrow_mut();
                let win = match slot.take() {
                    Some(w) => {
                        // 更新内容前先隐藏（fail-closed：待 SCK 排除确认后再显现）
                        w.setAlphaValue(0.0);
                        w.setFrame_display(frame, false);
                        w
                    }
                    None => {
                        let w = unsafe {
                            NSWindow::initWithContentRect_styleMask_backing_defer(
                                NSWindow::alloc(mtm),
                                frame,
                                NSWindowStyleMask::Borderless,
                                NSBackingStoreType::Buffered,
                                false,
                            )
                        };
                        unsafe { w.setReleasedWhenClosed(false) };
                        w.setOpaque(false);
                        w.setHasShadow(false);
                        w.setIgnoresMouseEvents(true);
                        w.setBackgroundColor(Some(&NSColor::clearColor()));
                        w.setLevel(NSStatusWindowLevel + 2);
                        w.setAnimationBehavior(NSWindowAnimationBehavior::None);
                        w.setCollectionBehavior(
                            NSWindowCollectionBehavior::CanJoinAllSpaces
                                | NSWindowCollectionBehavior::Stationary
                                | NSWindowCollectionBehavior::IgnoresCycle,
                        );
                        w.setAlphaValue(0.0);
                        w
                    }
                };
                let iv = NSImageView::initWithFrame(
                    NSImageView::alloc(mtm),
                    NSRect::new(NSPoint::new(0.0, 0.0), frame.size),
                );
                iv.setImageScaling(NSImageScaling::ScaleAxesIndependently);
                iv.setImage(Some(&img));
                win.setContentView(Some(&iv));
                win.orderFrontRegardless();
                let win_num: isize = unsafe { msg_send![&win, windowNumber] };
                let wid = u32::try_from(win_num).unwrap_or(0);
                *slot = Some(win);
                Ok(wid)
            })
        })?;

        if wid == 0 {
            clear();
            return Err("failed to obtain macOS overlay CGWindowID".into());
        }
        *OVERLAY_WID.lock().unwrap() = Some(wid);

        // 2. 先确认已加入 SCK 排除并集（fail-closed：排除失败绝不显示，防止标注入镜）
        let mut excluded_ok = false;
        let mut last_err = String::new();
        for _ in 0..8 {
            match sck::set_excluded_windows(sck::ExclusionOwner::Annotation, vec![wid], &[wid]) {
                Ok(()) => {
                    excluded_ok = true;
                    break;
                }
                Err(e) => {
                    last_err = format!("{e:#}");
                    std::thread::sleep(Duration::from_millis(25));
                }
            }
        }
        if !excluded_ok {
            clear();
            return Err(format!("failed to exclude overlay from SCK: {last_err}"));
        }

        // 3. 确认已排除后显现
        on_main(|_| {
            OVERLAY_WIN.with(|cell| {
                if let Some(win) = cell.borrow().as_ref() {
                    win.setAlphaValue(1.0);
                    win.orderFrontRegardless();
                }
            });
            Ok(())
        })
    }

    pub(super) fn clear() {
        *OVERLAY_WID.lock().unwrap() = None;
        let _ = on_main(|_| {
            OVERLAY_WIN.with(|cell| {
                if let Some(win) = cell.borrow_mut().take() {
                    win.setAlphaValue(0.0);
                    win.orderOut(None);
                    win.close();
                }
            });
            Ok(())
        });
        let _ = sck::set_excluded_windows(sck::ExclusionOwner::Annotation, Vec::new(), &[]);
    }
}

#[cfg(windows)]
mod platform {
    use std::ffi::c_void;
    use std::sync::{LazyLock, Mutex, mpsc};
    use std::time::Duration;

    use airhand_proto::session::{AnnotationItem, DisplayInfo};
    use windows::Win32::Foundation::{COLORREF, HINSTANCE, HWND, LPARAM, LRESULT, POINT, SIZE, WPARAM};
    use windows::Win32::Graphics::Gdi::{
        AC_SRC_ALPHA, AC_SRC_OVER, BI_RGB, BITMAPINFO, BITMAPINFOHEADER, BLENDFUNCTION,
        CreateCompatibleDC, CreateDIBSection, DIB_RGB_COLORS, DeleteDC, DeleteObject, GetDC,
        ReleaseDC, SelectObject,
    };
    use windows::Win32::System::LibraryLoader::GetModuleHandleW;
    use windows::Win32::UI::WindowsAndMessaging::{
        CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, PeekMessageW, PM_REMOVE,
        RegisterClassW, SW_HIDE, SW_SHOWNOACTIVATE, SetWindowDisplayAffinity, ShowWindow,
        TranslateMessage, ULW_ALPHA, UpdateLayeredWindow, WDA_EXCLUDEFROMCAPTURE, WNDCLASSW,
        WS_EX_LAYERED, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_EX_TOPMOST, WS_EX_TRANSPARENT,
        WS_POPUP,
    };
    use windows::core::{PCWSTR, w};

    use super::{Canvas, render_annotations};
    use crate::host::desktop;

    enum Cmd {
        Show {
            x: i32,
            y: i32,
            w: u32,
            h: u32,
            canvas: Canvas,
            reply: mpsc::SyncSender<Result<(), String>>,
        },
        Clear,
    }

    static WORKER: LazyLock<Mutex<Option<mpsc::Sender<Cmd>>>> = LazyLock::new(|| Mutex::new(None));

    unsafe extern "system" fn wnd_proc(
        hwnd: HWND,
        msg: u32,
        wparam: WPARAM,
        lparam: LPARAM,
    ) -> LRESULT {
        unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
    }

    fn ensure_worker() -> Result<mpsc::Sender<Cmd>, String> {
        let mut guard = WORKER.lock().unwrap();
        if let Some(tx) = guard.as_ref() {
            return Ok(tx.clone());
        }
        let (tx, rx) = mpsc::channel::<Cmd>();
        std::thread::Builder::new()
            .name("airhand-mcp-overlay".into())
            .spawn(move || run_overlay_thread(rx))
            .map_err(|e| format!("spawn overlay thread: {e}"))?;
        *guard = Some(tx.clone());
        Ok(tx)
    }

    fn run_overlay_thread(rx: mpsc::Receiver<Cmd>) {
        crate::host::dpi_aware(|| unsafe {
            let hinst: HINSTANCE = GetModuleHandleW(PCWSTR::null()).unwrap_or_default().into();
            let class_name = w!("AirhandMcpAnnotationOverlay");
            let wc = WNDCLASSW {
                lpfnWndProc: Some(wnd_proc),
                hInstance: hinst,
                lpszClassName: class_name,
                ..Default::default()
            };
            let _ = RegisterClassW(&wc);

            let mut hwnd: Option<HWND> = None;

            loop {
                let mut msg = std::mem::zeroed();
                while PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE).as_bool() {
                    let _ = TranslateMessage(&msg);
                    DispatchMessageW(&msg);
                }
                let cmd = match rx.recv_timeout(Duration::from_millis(40)) {
                    Ok(c) => c,
                    Err(mpsc::RecvTimeoutError::Timeout) => {
                        // 锁屏时自动隐藏标注窗口
                        if hwnd.is_some() && !desktop::user_desktop() {
                            if let Some(h) = hwnd.take() {
                                let _ = DestroyWindow(h);
                            }
                        }
                        continue;
                    }
                    Err(mpsc::RecvTimeoutError::Disconnected) => break,
                };
                match cmd {
                    Cmd::Clear => {
                        if let Some(h) = hwnd.take() {
                            let _ = ShowWindow(h, SW_HIDE);
                            let _ = DestroyWindow(h);
                        }
                    }
                    Cmd::Show {
                        x,
                        y,
                        w,
                        h,
                        canvas,
                        reply,
                    } => {
                        let res = (|| -> Result<(), String> {
                            if !desktop::user_desktop() {
                                return Err("desktop is locked".into());
                            }
                            let win = match hwnd {
                                Some(existing) => existing,
                                None => {
                                    let created = CreateWindowExW(
                                        WS_EX_LAYERED
                                            | WS_EX_TRANSPARENT
                                            | WS_EX_TOPMOST
                                            | WS_EX_TOOLWINDOW
                                            | WS_EX_NOACTIVATE,
                                        class_name,
                                        w!("Airhand Annotation"),
                                        WS_POPUP,
                                        x,
                                        y,
                                        w as i32,
                                        h as i32,
                                        None,
                                        None,
                                        Some(hinst),
                                        None,
                                    )
                                    .map_err(|e| format!("CreateWindowExW: {e}"))?;
                                    // 必须先验证 WDA_EXCLUDEFROMCAPTURE 成功，失败立刻销毁绝不显现（fail-closed）
                                    if let Err(e) =
                                        SetWindowDisplayAffinity(created, WDA_EXCLUDEFROMCAPTURE)
                                    {
                                        let _ = DestroyWindow(created);
                                        return Err(format!(
                                            "SetWindowDisplayAffinity(WDA_EXCLUDEFROMCAPTURE) failed: {e}"
                                        ));
                                    }
                                    hwnd = Some(created);
                                    created
                                }
                            };
                            paint_layered(win, x, y, w, h, &canvas)?;
                            let _ = ShowWindow(win, SW_SHOWNOACTIVATE);
                            Ok(())
                        })();
                        let _ = reply.send(res);
                    }
                }
            }
            if let Some(h) = hwnd {
                let _ = DestroyWindow(h);
            }
        });
    }

    unsafe fn paint_layered(
        hwnd: HWND,
        x: i32,
        y: i32,
        w: u32,
        h: u32,
        canvas: &Canvas,
    ) -> Result<(), String> {
        let screen_dc = unsafe { GetDC(None) };
        let mem_dc = unsafe { CreateCompatibleDC(Some(screen_dc)) };
        let bmi = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: canvas.width as i32,
                biHeight: -(canvas.height as i32), // top-down DIB
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB.0,
                ..Default::default()
            },
            ..Default::default()
        };
        let mut bits: *mut c_void = std::ptr::null_mut();
        let hbm = unsafe {
            CreateDIBSection(Some(screen_dc), &bmi, DIB_RGB_COLORS, &mut bits, None, 0)
        }
        .map_err(|e| format!("CreateDIBSection: {e}"))?;
        if bits.is_null() {
            unsafe {
                let _ = DeleteObject(hbm.into());
                let _ = DeleteDC(mem_dc);
                ReleaseDC(None, screen_dc);
            }
            return Err("CreateDIBSection returned null bits".into());
        }
        unsafe {
            std::ptr::copy_nonoverlapping(canvas.bgra.as_ptr(), bits.cast::<u8>(), canvas.bgra.len());
            let old = SelectObject(mem_dc, hbm.into());
            let dst = POINT { x, y };
            let sz = SIZE {
                cx: w as i32,
                cy: h as i32,
            };
            let src = POINT { x: 0, y: 0 };
            let blend = BLENDFUNCTION {
                BlendOp: AC_SRC_OVER as u8,
                BlendFlags: 0,
                SourceConstantAlpha: 255,
                AlphaFormat: AC_SRC_ALPHA as u8,
            };
            let upd = UpdateLayeredWindow(
                hwnd,
                Some(screen_dc),
                Some(&dst),
                Some(&sz),
                Some(mem_dc),
                Some(&src),
                COLORREF(0),
                Some(&blend),
                ULW_ALPHA,
            );
            SelectObject(mem_dc, old);
            let _ = DeleteObject(hbm.into());
            let _ = DeleteDC(mem_dc);
            ReleaseDC(None, screen_dc);
            upd.map_err(|e| format!("UpdateLayeredWindow: {e}"))?;
        }
        Ok(())
    }

    pub(super) fn show(disp: &DisplayInfo, items: &[AnnotationItem]) -> Result<(), String> {
        let tx = ensure_worker()?;
        let canvas = render_annotations(disp.width.max(1), disp.height.max(1), items);
        let (reply_tx, reply_rx) = mpsc::sync_channel(1);
        tx.send(Cmd::Show {
            x: disp.x,
            y: disp.y,
            w: disp.width.max(1),
            h: disp.height.max(1),
            canvas,
            reply: reply_tx,
        })
        .map_err(|_| "overlay worker stopped".to_string())?;
        reply_rx
            .recv_timeout(Duration::from_secs(4))
            .map_err(|_| "timed out updating Windows annotation overlay".to_string())?
    }

    pub(super) fn clear() {
        if let Some(tx) = WORKER.lock().unwrap().as_ref() {
            let _ = tx.send(Cmd::Clear);
        }
    }
}

#[cfg(not(any(target_os = "macos", windows)))]
mod platform {
    use airhand_proto::session::{AnnotationItem, DisplayInfo};

    pub(super) fn show(_disp: &DisplayInfo, _items: &[AnnotationItem]) -> Result<(), String> {
        Err("transparent screen overlay is unsupported on this platform".into())
    }

    pub(super) fn clear() {}
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn renders_circle_rect_arrow_badge_and_text_with_nonzero_alpha() {
        let items = vec![
            AnnotationItem {
                kind: AnnotationKind::Circle,
                x: 0.5,
                y: 0.5,
                x2: 0.1,
                y2: 0.1,
                label: Some("CLICK".into()),
                color: Some("red".into()),
            },
            AnnotationItem {
                kind: AnnotationKind::Rect,
                x: 0.1,
                y: 0.1,
                x2: 0.2,
                y2: 0.15,
                label: Some("INPUT".into()),
                color: Some("blue".into()),
            },
            AnnotationItem {
                kind: AnnotationKind::Arrow,
                x: 0.2,
                y: 0.8,
                x2: 0.45,
                y2: 0.55,
                label: None,
                color: Some("green".into()),
            },
            AnnotationItem {
                kind: AnnotationKind::Badge,
                x: 0.8,
                y: 0.2,
                x2: 0.0,
                y2: 0.0,
                label: Some("1".into()),
                color: Some("amber".into()),
            },
        ];
        let c = render_annotations(640, 360, &items);
        let painted = c.bgra.chunks_exact(4).filter(|p| p[3] > 0).count();
        assert!(painted > 500, "expected painted pixels > 500, got {painted}");
        assert!(painted < (640 * 360) / 2, "overlay should remain mostly transparent");
    }
}
