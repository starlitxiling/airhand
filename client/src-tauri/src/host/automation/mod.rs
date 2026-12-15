//! 被控端 MCP 辅助能力：按需高清静态抓图、会话桌面状态查询、顶层窗口列表与激活、即时剪贴板读取。

pub mod desktop_state;
pub mod guard;
pub mod idle;
pub mod overlay;
pub mod ui_tree;
pub mod windows_ui;

use std::io::Cursor;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use airhand_link::host::{Outbox, SendError};
use airhand_proto::session::{
    CropRect, DisplayInfo, HostMsg, ImageFormat, MAX_SCREENSHOT_BYTES, ScreenshotReply,
    ScreenshotRequest,
};
use fast_image_resize as fir;
use image::codecs::jpeg::JpegEncoder;
use image::codecs::png::PngEncoder;
use image::{ExtendedColorType, ImageEncoder};
use tokio::sync::mpsc;

use super::capture;

/// 向 `Outbox` 发送响应；遇到 `Full` 时短暂退避重试，避免大块通道暂时拥塞导致请求方超时挂起。
pub fn send_reply(out: &Outbox, stop: &AtomicBool, msg: &HostMsg) -> bool {
    for _ in 0..80 {
        if stop.load(Ordering::Acquire) {
            return false;
        }
        match out.send(msg) {
            Ok(()) => return true,
            Err(SendError::Closed | SendError::TooLarge) => return false,
            Err(SendError::Full) => std::thread::sleep(Duration::from_millis(25)),
        }
    }
    false
}

struct CachedBaseline {
    display: u8,
    draw_cursor: bool,
    width: u32,
    height: u32,
    bgra: Vec<u8>,
}

/// 每个会话独立的按需抓图工作线程：复用温暖的显示器订阅（macOS 原生分辨率 BGRA），单飞串行编码，
/// 并支持动作前基线缓存、温热槽 `wait_change` 与 16×16 块差分裁剪。
pub struct ScreenshotWorker {
    tx: Option<mpsc::Sender<(ScreenshotRequest, Vec<DisplayInfo>, u8)>>,
    out: Outbox,
    stop: Arc<AtomicBool>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl ScreenshotWorker {
    pub fn spawn(session_id: u64, out: Outbox) -> Self {
        let (tx, mut rx) = mpsc::channel::<(ScreenshotRequest, Vec<DisplayInfo>, u8)>(4);
        let stop = Arc::new(AtomicBool::new(false));
        let worker_stop = stop.clone();
        let worker_out = out.clone();
        let thread = std::thread::Builder::new()
            .name(format!("airhand-shot-{session_id}"))
            .spawn(move || {
                let mut warm: Option<(u8, bool, capture::Subscription)> = None;
                let mut last_seq = 0u64;
                let mut baseline: Option<CachedBaseline> = None;
                while let Some((req, displays, default_display)) = rx.blocking_recv() {
                    if worker_stop.load(Ordering::Acquire) {
                        break;
                    }
                    let reply = capture_once(
                        &req,
                        &displays,
                        default_display,
                        &mut warm,
                        &mut last_seq,
                        &mut baseline,
                        &worker_stop,
                    );
                    if !send_reply(&worker_out, &worker_stop, &HostMsg::Screenshot(reply)) {
                        let fallback = error_reply(
                            req.req_id,
                            req.display.unwrap_or(default_display),
                            "send queue full or screenshot too large",
                        );
                        let _ = worker_out.send(&HostMsg::Screenshot(fallback));
                    }
                }
            })
            .ok();
        Self {
            tx: Some(tx),
            out,
            stop,
            thread,
        }
    }

    pub fn request(&self, req: ScreenshotRequest, displays: Vec<DisplayInfo>, default_display: u8) {
        if let Some(tx) = &self.tx {
            if let Err(mpsc::error::TrySendError::Full((req, _, default_display))) =
                tx.try_send((req, displays, default_display))
            {
                let disp = req.display.unwrap_or(default_display);
                tracing::debug!(req_id = req.req_id, disp, "screenshot worker busy");
                let _ = self.out.send(&HostMsg::Screenshot(error_reply(
                    req.req_id,
                    disp,
                    "screenshot worker busy",
                )));
            }
        }
    }

    pub async fn stop(mut self) {
        self.stop.store(true, Ordering::Release);
        self.tx = None;
        if let Some(thread) = self.thread.take() {
            let _ = tokio::task::spawn_blocking(move || thread.join()).await;
        }
    }
}

impl Drop for ScreenshotWorker {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        self.tx = None;
    }
}

fn error_reply(req_id: u32, display: u8, msg: impl Into<String>) -> ScreenshotReply {
    ScreenshotReply {
        req_id,
        display,
        display_width: 0,
        display_height: 0,
        crop: CropRect {
            x: 0,
            y: 0,
            width: 0,
            height: 0,
        },
        image_width: 0,
        image_height: 0,
        mime: String::new(),
        data: Vec::new(),
        error: Some(msg.into()),
        changed: None,
        diff_ratio_pct: None,
    }
}

/// 16×16 块差分检测（步长 2px、单通道阈值 > 12、每块至少 4 个变化像素以滤除 1px 光标闪烁）。
/// 返回 `(是否变化, 变化块占比 0..=100, 物理帧坐标系下的脏区域矩形)`。
pub(crate) fn compute_diff_rect(
    prev: &[u8],
    curr: &[u8],
    w: u32,
    h: u32,
) -> (bool, u8, CropRect) {
    let expected = (w as usize).saturating_mul(h as usize).saturating_mul(4);
    if w == 0 || h == 0 || prev.len() < expected || curr.len() < expected {
        return (
            true,
            100,
            CropRect {
                x: 0,
                y: 0,
                width: w,
                height: h,
            },
        );
    }
    const BLOCK: u32 = 16;
    const STRIDE: u32 = 2;
    const THRESH: u8 = 12;
    const MIN_PX_PER_BLOCK: u32 = 4;

    let bx_count = w.div_ceil(BLOCK);
    let by_count = h.div_ceil(BLOCK);
    let total_blocks = (bx_count as u64).saturating_mul(by_count as u64).max(1);
    let mut dirty_blocks = 0u64;
    let mut min_bx = u32::MAX;
    let mut min_by = u32::MAX;
    let mut max_bx = 0u32;
    let mut max_by = 0u32;
    let row_bytes = (w as usize) * 4;

    for by in 0..by_count {
        let y0 = by * BLOCK;
        let y1 = (y0 + BLOCK).min(h);
        for bx in 0..bx_count {
            let x0 = bx * BLOCK;
            let x1 = (x0 + BLOCK).min(w);
            let mut changed_px = 0u32;
            'block: for y in (y0..y1).step_by(STRIDE as usize) {
                let row_off = (y as usize) * row_bytes;
                for x in (x0..x1).step_by(STRIDE as usize) {
                    let off = row_off + (x as usize) * 4;
                    if prev[off].abs_diff(curr[off]) > THRESH
                        || prev[off + 1].abs_diff(curr[off + 1]) > THRESH
                        || prev[off + 2].abs_diff(curr[off + 2]) > THRESH
                    {
                        changed_px += 1;
                        if changed_px >= MIN_PX_PER_BLOCK {
                            dirty_blocks += 1;
                            min_bx = min_bx.min(bx);
                            min_by = min_by.min(by);
                            max_bx = max_bx.max(bx);
                            max_by = max_by.max(by);
                            break 'block;
                        }
                    }
                }
            }
        }
    }

    if dirty_blocks == 0 {
        return (
            false,
            0,
            CropRect {
                x: 0,
                y: 0,
                width: 0,
                height: 0,
            },
        );
    }

    let pct = ((dirty_blocks * 100) / total_blocks).clamp(1, 100) as u8;
    let pad = 32u32;
    let x0 = (min_bx * BLOCK).saturating_sub(pad);
    let y0 = (min_by * BLOCK).saturating_sub(pad);
    let x1 = ((max_bx + 1) * BLOCK + pad).min(w);
    let y1 = ((max_by + 1) * BLOCK + pad).min(h);
    (
        true,
        pct,
        CropRect {
            x: x0,
            y: y0,
            width: x1.saturating_sub(x0).max(1),
            height: y1.saturating_sub(y0).max(1),
        },
    )
}

fn capture_once(
    req: &ScreenshotRequest,
    displays: &[DisplayInfo],
    default_display: u8,
    warm: &mut Option<(u8, bool, capture::Subscription)>,
    last_seq: &mut u64,
    baseline: &mut Option<CachedBaseline>,
    stop: &AtomicBool,
) -> ScreenshotReply {
    let target = req.display.unwrap_or(default_display);
    let Some(disp) = displays
        .iter()
        .find(|d| d.index == target)
        .or_else(|| displays.get(target as usize))
        .or_else(|| displays.first())
    else {
        return error_reply(req.req_id, target, "no display available");
    };
    let index = disp.index;
    let draw = req.draw_cursor;
    let reuse = warm
        .as_ref()
        .is_some_and(|(idx, d, _)| *idx == index && *d == draw);
    if !reuse {
        // max_short = 0, chroma_444 = true ensures native physical BGRA on macOS SCK as well as DXGI/X11
        *warm = Some((index, draw, capture::subscribe(index, 5, 0, draw, true)));
        *last_seq = 0;
        *baseline = None;
    }
    let sub = &warm.as_ref().expect("just subscribed").2;
    let disp_w = disp.width.max(1);
    let disp_h = disp.height.max(1);

    let grab_latest = |seq_cursor: &mut u64, timeout: Duration| -> Result<Arc<capture::Frame>, String> {
        // 温热槽已有最新帧时 0ms 直接返回并同步 seq（静止桌面下 SCK/DXGI 不发新帧，绝不可盲等 2s！）
        if let Some((s, f)) = sub.slot().try_newer(0, draw) {
            *seq_cursor = s;
            return Ok(f);
        }
        // 仅在刚建订阅、尚无首帧的冷启动阶段等待首帧到达
        if timeout > Duration::ZERO {
            sub.slot().wait_change(0, u64::MAX, timeout, draw);
            if let Some((s, f)) = sub.slot().try_newer(0, draw) {
                *seq_cursor = s;
                return Ok(f);
            }
        }
        Err(sub
            .slot()
            .error()
            .unwrap_or_else(|| "timed out waiting for screen frame".into()))
    };

    // 模式 1：仅抓动作前基线帧（不编码、零图像字节）
    if req.baseline_only == 1 {
        let frame = match grab_latest(last_seq, Duration::from_secs(2)) {
            Ok(f) => f,
            Err(e) => return error_reply(req.req_id, index, e),
        };
        let pixels = match frame.pixels() {
            Ok(p) => p,
            Err(e) => return error_reply(req.req_id, index, format!("pixel readback failed: {e:#}")),
        };
        *baseline = Some(CachedBaseline {
            display: index,
            draw_cursor: draw,
            width: frame.width,
            height: frame.height,
            bgra: pixels.to_vec(),
        });
        return ScreenshotReply {
            req_id: req.req_id,
            display: index,
            display_width: disp_w,
            display_height: disp_h,
            crop: CropRect {
                x: 0,
                y: 0,
                width: disp_w,
                height: disp_h,
            },
            image_width: 0,
            image_height: 0,
            mime: String::new(),
            data: Vec::new(),
            error: None,
            changed: None,
            diff_ratio_pct: None,
        };
    }

    // 当 wait_change_ms > 0 时，临时提升采集帧率至 15fps（避免 5fps 的 200ms 间隔拖慢响应），结束即还原 5fps
    let mut waited_changed: Option<bool> = None;
    let mut frame: Option<Arc<capture::Frame>> = None;
    if req.wait_change_ms > 0 {
        sub.set_fps(15);
        let deadline =
            Instant::now() + Duration::from_millis(u64::from(req.wait_change_ms.min(10_000)));
        let mut saw_change = false;
        while Instant::now() < deadline && !stop.load(Ordering::Acquire) {
            let step = deadline
                .saturating_duration_since(Instant::now())
                .min(Duration::from_millis(120));
            if let Some((s, f)) = sub.slot().try_newer(*last_seq, draw) {
                *last_seq = s;
                let has_diff = match (baseline.as_ref(), f.pixels().ok()) {
                    (Some(b), Some(p))
                        if b.display == index
                            && b.draw_cursor == draw
                            && b.width == f.width
                            && b.height == f.height =>
                    {
                        compute_diff_rect(&b.bgra, p, f.width, f.height).0
                    }
                    _ => true,
                };
                frame = Some(f);
                if has_diff {
                    saw_change = true;
                    break;
                }
            } else {
                sub.slot().wait_change(*last_seq, u64::MAX, step, draw);
            }
        }
        if saw_change {
            // 画面刚变化后短暂稳定（最多 120ms，且不超出总预算）让过渡动画落稳
            let settle = deadline
                .saturating_duration_since(Instant::now())
                .min(Duration::from_millis(120));
            if settle > Duration::from_millis(15) {
                std::thread::sleep(settle);
                if let Some((s, f)) = sub.slot().try_newer(*last_seq, draw) {
                    *last_seq = s;
                    frame = Some(f);
                }
            }
        }
        sub.set_fps(5);
        waited_changed = Some(saw_change);
    }

    let fallback_timeout = if req.wait_change_ms > 0 {
        Duration::ZERO
    } else {
        Duration::from_secs(2)
    };
    let frame = match frame {
        Some(f) => f,
        None => match grab_latest(last_seq, fallback_timeout) {
            Ok(f) => f,
            Err(e) => return error_reply(req.req_id, index, e),
        },
    };
    let pixels = match frame.pixels() {
        Ok(p) => p,
        Err(e) => return error_reply(req.req_id, index, format!("pixel readback failed: {e:#}")),
    };

    // 模式 2：批次内 wait_change 步骤，只报告是否变化而不消耗动作前基线帧
    if req.baseline_only == 2 {
        let (did_change, pct) = match baseline.as_ref() {
            Some(b)
                if b.display == index
                    && b.draw_cursor == draw
                    && b.width == frame.width
                    && b.height == frame.height =>
            {
                let (c, pct, _) = compute_diff_rect(&b.bgra, pixels, frame.width, frame.height);
                (c, pct)
            }
            _ => (waited_changed.unwrap_or(true), 100),
        };
        return ScreenshotReply {
            req_id: req.req_id,
            display: index,
            display_width: disp_w,
            display_height: disp_h,
            crop: CropRect {
                x: 0,
                y: 0,
                width: disp_w,
                height: disp_h,
            },
            image_width: 0,
            image_height: 0,
            mime: String::new(),
            data: Vec::new(),
            error: None,
            changed: Some(did_change),
            diff_ratio_pct: Some(pct),
        };
    }

    // 增量差分裁剪模式（diff_only == true 且未显式指定外部 crop）
    let mut effective_req = req.clone();
    let mut changed_flag: Option<bool> = waited_changed;
    let mut diff_ratio_pct: Option<u8> = None;

    if req.diff_only
        && req.crop.is_none()
        && let Some(b) = baseline.as_ref()
        && b.display == index
        && b.draw_cursor == draw
        && b.width == frame.width
        && b.height == frame.height
    {
        let (did_change, pct, frame_rect) =
            compute_diff_rect(&b.bgra, pixels, frame.width, frame.height);
        changed_flag = Some(did_change);
        diff_ratio_pct = Some(pct);
        if !did_change {
            return ScreenshotReply {
                req_id: req.req_id,
                display: index,
                display_width: disp_w,
                display_height: disp_h,
                crop: CropRect {
                    x: 0,
                    y: 0,
                    width: 0,
                    height: 0,
                },
                image_width: 0,
                image_height: 0,
                mime: String::new(),
                data: Vec::new(),
                error: None,
                changed: Some(false),
                diff_ratio_pct: Some(0),
            };
        }
        // 脏面积 <= 65% 时自动把物理帧脏框映射回显示器物理像素坐标裁剪返回
        let dirty_area = u64::from(frame_rect.width) * u64::from(frame_rect.height);
        let full_area = (u64::from(frame.width) * u64::from(frame.height)).max(1);
        if dirty_area * 100 <= full_area * 65 {
            let dx = ((u64::from(frame_rect.x) * u64::from(disp_w)) / u64::from(frame.width))
                .min(u64::from(disp_w.saturating_sub(1))) as u32;
            let dy = ((u64::from(frame_rect.y) * u64::from(disp_h)) / u64::from(frame.height))
                .min(u64::from(disp_h.saturating_sub(1))) as u32;
            let dw = ((u64::from(frame_rect.width) * u64::from(disp_w)).div_ceil(u64::from(frame.width)))
                .clamp(1, u64::from(disp_w - dx)) as u32;
            let dh = ((u64::from(frame_rect.height) * u64::from(disp_h)).div_ceil(u64::from(frame.height)))
                .clamp(1, u64::from(disp_h - dy)) as u32;
            effective_req.crop = Some(CropRect {
                x: dx,
                y: dy,
                width: dw,
                height: dh,
            });
        }
    }

    // 刷新本会话基线帧（每会话仅保留最新 1 份，切屏/分辨率变更自动替换）
    *baseline = Some(CachedBaseline {
        display: index,
        draw_cursor: draw,
        width: frame.width,
        height: frame.height,
        bgra: pixels.to_vec(),
    });

    let mut rep = encode_cropped_bgra(
        &effective_req,
        index,
        (disp_w, disp_h),
        (frame.width, frame.height),
        pixels,
    );
    rep.changed = changed_flag;
    rep.diff_ratio_pct = diff_ratio_pct;
    rep
}

pub(crate) fn encode_cropped_bgra(
    req: &ScreenshotRequest,
    display: u8,
    (disp_w, disp_h): (u32, u32),
    (fw, fh): (u32, u32),
    bgra: &[u8],
) -> ScreenshotReply {
    if fw == 0 || fh == 0 || bgra.len() < (fw as usize).saturating_mul(fh as usize).saturating_mul(4)
    {
        return error_reply(req.req_id, display, "empty captured frame");
    }
    let crop = match req.crop {
        Some(c) if c.width > 0 && c.height > 0 => {
            let x = c.x.min(disp_w.saturating_sub(1));
            let y = c.y.min(disp_h.saturating_sub(1));
            let w = c.width.min(disp_w - x).max(1);
            let h = c.height.min(disp_h - y).max(1);
            CropRect {
                x,
                y,
                width: w,
                height: h,
            }
        }
        _ => CropRect {
            x: 0,
            y: 0,
            width: disp_w,
            height: disp_h,
        },
    };

    // Map physical display crop proportionally onto actual captured frame dimensions
    let fx = ((u64::from(crop.x) * u64::from(fw)) / u64::from(disp_w)).min(u64::from(fw - 1)) as u32;
    let fy = ((u64::from(crop.y) * u64::from(fh)) / u64::from(disp_h)).min(u64::from(fh - 1)) as u32;
    let sub_w = ((u64::from(crop.width) * u64::from(fw)).div_ceil(u64::from(disp_w)))
        .clamp(1, u64::from(fw - fx)) as u32;
    let sub_h = ((u64::from(crop.height) * u64::from(fh)).div_ceil(u64::from(disp_h)))
        .clamp(1, u64::from(fh - fy)) as u32;

    // Convert cropped BGRA -> RGB / RGBA
    let mut rgba = Vec::with_capacity((sub_w as usize) * (sub_h as usize) * 4);
    let stride = (fw as usize) * 4;
    for row in fy..(fy + sub_h) {
        let start = (row as usize) * stride + (fx as usize) * 4;
        let slice = &bgra[start..start + (sub_w as usize) * 4];
        for px in slice.chunks_exact(4) {
            rgba.extend_from_slice(&[px[2], px[1], px[0], 255]);
        }
    }

    let max_long = u32::from(req.max_long.clamp(256, 3840));
    let longest = sub_w.max(sub_h);
    let (mut out_w, mut out_h, mut current_rgba) = if longest > max_long {
        let nw = ((u64::from(sub_w) * u64::from(max_long) + u64::from(longest) / 2)
            / u64::from(longest))
        .max(1) as u32;
        let nh = ((u64::from(sub_h) * u64::from(max_long) + u64::from(longest) / 2)
            / u64::from(longest))
        .max(1) as u32;
        match resize_rgba(&rgba, sub_w, sub_h, nw, nh) {
            Ok(buf) => (nw, nh, buf),
            Err(e) => return error_reply(req.req_id, display, e),
        }
    } else {
        (sub_w, sub_h, rgba)
    };

    if req.format.or_jpeg() == ImageFormat::Png {
        let mut png = Vec::new();
        if PngEncoder::new(&mut png)
            .write_image(&current_rgba, out_w, out_h, ExtendedColorType::Rgba8)
            .is_ok()
            && png.len() <= MAX_SCREENSHOT_BYTES
        {
            return ScreenshotReply {
                req_id: req.req_id,
                display,
                display_width: disp_w,
                display_height: disp_h,
                crop,
                image_width: out_w,
                image_height: out_h,
                mime: "image/png".into(),
                data: png,
                error: None,
                changed: None,
                diff_ratio_pct: None,
            };
        }
    }

    // Encode RGB8 JPEG, stepping down quality / dimensions if needed to stay strictly <= MAX_SCREENSHOT_BYTES
    for attempt in 0..4 {
        let q = match attempt {
            0 => req.quality.clamp(30, 95),
            1 => req.quality.min(72).max(40),
            _ => 55,
        };
        let rgb = rgba_to_rgb(&current_rgba);
        let mut jpg = Cursor::new(Vec::with_capacity(256 * 1024));
        if JpegEncoder::new_with_quality(&mut jpg, q)
            .encode(&rgb, out_w, out_h, ExtendedColorType::Rgb8)
            .is_ok()
        {
            let bytes = jpg.into_inner();
            if bytes.len() <= MAX_SCREENSHOT_BYTES {
                return ScreenshotReply {
                    req_id: req.req_id,
                    display,
                    display_width: disp_w,
                    display_height: disp_h,
                    crop,
                    image_width: out_w,
                    image_height: out_h,
                    mime: "image/jpeg".into(),
                    data: bytes,
                    error: None,
                    changed: None,
                    diff_ratio_pct: None,
                };
            }
        }
        let nw = (out_w * 3 / 4).max(256);
        let nh = (out_h * 3 / 4).max(144);
        if let Ok(shrunk) = resize_rgba(&current_rgba, out_w, out_h, nw, nh) {
            out_w = nw;
            out_h = nh;
            current_rgba = shrunk;
        }
    }

    error_reply(req.req_id, display, "failed to fit screenshot within lane budget")
}

fn rgba_to_rgb(rgba: &[u8]) -> Vec<u8> {
    let mut rgb = Vec::with_capacity(rgba.len() / 4 * 3);
    for px in rgba.chunks_exact(4) {
        rgb.extend_from_slice(&[px[0], px[1], px[2]]);
    }
    rgb
}

fn resize_rgba(src: &[u8], sw: u32, sh: u32, dw: u32, dh: u32) -> Result<Vec<u8>, String> {
    let mut dst_buf = vec![0u8; (dw as usize) * (dh as usize) * 4];
    let src_img = fir::images::ImageRef::new(sw, sh, src, fir::PixelType::U8x4)
        .map_err(|e| format!("src image: {e}"))?;
    let mut dst_img = fir::images::Image::from_slice_u8(dw, dh, &mut dst_buf, fir::PixelType::U8x4)
        .map_err(|e| format!("dst image: {e}"))?;
    let opts = fir::ResizeOptions::new()
        .resize_alg(fir::ResizeAlg::Convolution(fir::FilterType::CatmullRom))
        .use_alpha(false);
    let mut resizer = fir::Resizer::new();
    resizer
        .resize(&src_img, &mut dst_img, &opts)
        .map_err(|e| format!("resize: {e}"))?;
    Ok(dst_buf)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn crops_scales_and_encodes_screenshot_under_budget() {
        let (w, h) = (1920u32, 1080u32);
        let mut bgra = vec![0u8; (w * h * 4) as usize];
        for (i, px) in bgra.chunks_exact_mut(4).enumerate() {
            px[0] = (i % 251) as u8;
            px[1] = ((i / 7) % 251) as u8;
            px[2] = ((i / 13) % 251) as u8;
            px[3] = 255;
        }
        let req = ScreenshotRequest {
            req_id: 9,
            display: Some(0),
            crop: Some(CropRect {
                x: 100,
                y: 50,
                width: 800,
                height: 600,
            }),
            max_long: 400,
            format: ImageFormat::Png,
            quality: 85,
            draw_cursor: false,
            diff_only: false,
            wait_change_ms: 0,
            baseline_only: 0,
        };
        let rep = encode_cropped_bgra(&req, 0, (w, h), (w, h), &bgra);
        assert!(rep.error.is_none(), "{:?}", rep.error);
        assert_eq!((rep.image_width, rep.image_height), (400, 300));
        assert!(!rep.data.is_empty() && rep.data.len() <= MAX_SCREENSHOT_BYTES);
    }

    #[test]
    fn compute_diff_rect_ignores_single_pixel_caret_and_crops_localized_edits() {
        let (w, h) = (320u32, 240u32);
        let prev = vec![40u8; (w * h * 4) as usize];
        let mut curr = prev.clone();
        // Identical -> unchanged
        assert!(!compute_diff_rect(&prev, &curr, w, h).0);
        // Single 1x1 pixel change (caret blink noise) -> ignored
        curr[4] = 250;
        assert!(!compute_diff_rect(&prev, &curr, w, h).0);
        // Localized 40x30 edit around (160, 100) -> detected and tightly padded
        for y in 100..130 {
            for x in 160..200 {
                let off = ((y * w + x) * 4) as usize;
                curr[off] = 220;
                curr[off + 1] = 180;
                curr[off + 2] = 60;
            }
        }
        let (changed, pct, rect) = compute_diff_rect(&prev, &curr, w, h);
        assert!(changed);
        assert!(pct > 0 && pct < 20, "pct={pct}");
        assert!(rect.x <= 160 && rect.y <= 100);
        assert!(rect.x + rect.width >= 200 && rect.y + rect.height >= 130);
    }
}
