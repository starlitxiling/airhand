//! 被控端 MCP 辅助能力：按需高清静态抓图、会话桌面状态查询、顶层窗口列表与激活、即时剪贴板读取。

pub mod desktop_state;
pub mod idle;
pub mod windows_ui;

use std::io::Cursor;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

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

/// 每个会话独立的按需抓图工作线程：复用温暖的显示器订阅（macOS 原生分辨率 BGRA），单飞串行编码。
pub struct ScreenshotWorker {
    tx: Option<mpsc::Sender<(ScreenshotRequest, Vec<DisplayInfo>, u8)>>,
    stop: Arc<AtomicBool>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl ScreenshotWorker {
    pub fn spawn(session_id: u64, out: Outbox) -> Self {
        let (tx, mut rx) = mpsc::channel::<(ScreenshotRequest, Vec<DisplayInfo>, u8)>(4);
        let stop = Arc::new(AtomicBool::new(false));
        let worker_stop = stop.clone();
        let thread = std::thread::Builder::new()
            .name(format!("airhand-shot-{session_id}"))
            .spawn(move || {
                let mut warm: Option<(u8, bool, capture::Subscription)> = None;
                while let Some((req, displays, default_display)) = rx.blocking_recv() {
                    if worker_stop.load(Ordering::Acquire) {
                        break;
                    }
                    let reply = capture_once(&req, &displays, default_display, &mut warm);
                    if !send_reply(&out, &worker_stop, &HostMsg::Screenshot(reply)) {
                        let fallback = ScreenshotReply {
                            req_id: req.req_id,
                            display: req.display.unwrap_or(default_display),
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
                            error: Some("send queue full or screenshot too large".into()),
                        };
                        let _ = out.send(&HostMsg::Screenshot(fallback));
                    }
                }
            })
            .ok();
        Self {
            tx: Some(tx),
            stop,
            thread,
        }
    }

    pub fn request(&self, req: ScreenshotRequest, displays: Vec<DisplayInfo>, default_display: u8) {
        if let Some(tx) = &self.tx
            && let Err(mpsc::error::TrySendError::Full((req, _, default_display))) =
                tx.try_send((req, displays, default_display))
        {
            tracing::debug!(req_id = req.req_id, default_display, "screenshot worker busy");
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
    }
}

fn capture_once(
    req: &ScreenshotRequest,
    displays: &[DisplayInfo],
    default_display: u8,
    warm: &mut Option<(u8, bool, capture::Subscription)>,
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
    }
    let sub = &warm.as_ref().expect("just subscribed").2;
    let frame = match sub.slot().try_newer(0, draw) {
        Some((_, f)) => f,
        None => {
            sub.slot()
                .wait_change(0, u64::MAX, Duration::from_secs(2), draw);
            match sub.slot().try_newer(0, draw) {
                Some((_, f)) => f,
                None => {
                    let detail = sub
                        .slot()
                        .error()
                        .unwrap_or_else(|| "timed out waiting for screen frame".into());
                    return error_reply(req.req_id, index, detail);
                }
            }
        }
    };

    let pixels = match frame.pixels() {
        Ok(p) => p,
        Err(e) => return error_reply(req.req_id, index, format!("pixel readback failed: {e:#}")),
    };
    let disp_w = disp.width.max(1);
    let disp_h = disp.height.max(1);
    encode_cropped_bgra(
        req,
        index,
        (disp_w, disp_h),
        (frame.width, frame.height),
        pixels,
    )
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
        };
        let rep = encode_cropped_bgra(&req, 0, (w, h), (w, h), &bgra);
        assert!(rep.error.is_none(), "{:?}", rep.error);
        assert_eq!((rep.image_width, rep.image_height), (400, 300));
        assert!(!rep.data.is_empty() && rep.data.len() <= MAX_SCREENSHOT_BYTES);
    }
}
