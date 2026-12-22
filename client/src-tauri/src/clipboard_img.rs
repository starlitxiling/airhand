//! 原生图片剪贴板读写与编解码（控制端与被控端共用）：
//!
//! * **macOS**：优先读取 `NSPasteboardTypePNG`（`public.png`，零重编码保留 Display P3 色域与 Retina `@2x` DPI），
//!   回退读取 `NSPasteboardTypeTIFF`（`public.tiff`）；写入时仅写 `NSPasteboardTypePNG`（与系统 `screencapture -c` 一致，
//!   避免未压缩 TIFF 撑大 Maccy SQLite 数据库或覆盖 P3/Retina 元数据）。
//! * **Windows**：优先读取注册格式 `"PNG"`（零重编码直传），回退解析 `CF_DIBV5` / `CF_DIB`（兼容 32 位 `BI_RGB`
//!   透明通道、GDI `BitBlt` 全零 Alpha 自动提亮、`win32k` 124/136 字节掩码偏移）；写入时以线程专属 `HWND_MESSAGE`
//!   依次写入 `"PNG"` 与底部朝上 `BI_RGB` `CF_DIBV5`（兼容 `Win+V` 历史记录、微信、飞书、浏览器与 Word）。
//! * **Linux**：通过 X11 `arboard` `image-data` 读写 RGBA 位图并无损编解码 PNG。
//! * **安全边界**：解码前强制校验像素总数（`<= 64 MP`）与解码器内存上限（`<= 512 MiB`），拦截解压炸弹与 16-bit/HDR 巨幅缓冲。

use std::hash::{Hash, Hasher};
use std::io::Cursor;

use airhand_proto::files::{MAX_CLIPBOARD_IMAGE_BYTES, MAX_CLIPBOARD_IMAGE_PIXELS};
use bytes::Bytes;
use image::codecs::png::{PngDecoder, PngEncoder};
use image::{DynamicImage, ExtendedColorType, ImageDecoder, ImageEncoder, Limits};

/// 16-bit / Float TIFF 或 PNG 解码为 `DynamicImage` 时的瞬态内存硬上限（512 MiB）
const MAX_DECODE_ALLOC_BYTES: u64 = 512 * 1024 * 1024;

#[derive(Debug, Clone)]
pub struct ClipboardImage {
    pub png: Bytes,
    pub width: u32,
    pub height: u32,
    pub hash: u64,
}

/// 归一化 RGBA 像素哈希：全透明像素（`alpha == 0`）统一归零 RGB 底色，消除跨平台 `PNG <-> DIBV5 <-> TIFF`
/// 往返后的透明底色差异，杜绝 `A -> B -> A` 循环回声。返回值最低位置 1（0 保留为“未同步”）。
pub fn hash_rgba_canonical(width: u32, height: u32, rgba: &[u8]) -> u64 {
    let mut h = std::collections::hash_map::DefaultHasher::new();
    "image".hash(&mut h);
    width.hash(&mut h);
    height.hash(&mut h);
    for px in rgba.chunks_exact(4) {
        if px[3] == 0 {
            [0u8, 0, 0, 0].hash(&mut h);
        } else {
            px.hash(&mut h);
        }
    }
    h.finish() | 1
}

fn check_dimensions(width: u32, height: u32) -> Result<(), String> {
    if width == 0 || height == 0 {
        return Err("image has zero dimensions".into());
    }
    if u64::from(width) * u64::from(height) > MAX_CLIPBOARD_IMAGE_PIXELS {
        return Err(format!(
            "image dimensions {width}x{height} exceed {MAX_CLIPBOARD_IMAGE_PIXELS} pixels"
        ));
    }
    Ok(())
}

fn decoder_limits() -> Limits {
    let mut limits = Limits::default();
    limits.max_alloc = Some(MAX_DECODE_ALLOC_BYTES);
    limits
}

/// 校验并解码 PNG 为 8-bit RGBA（拦截超限像素与 16-bit 超大缓冲，兼容灰度/调色板/RGB/16-bit PNG）。
pub fn decode_png_checked(png: &[u8]) -> Result<(u32, u32, Vec<u8>), String> {
    if png.is_empty() || png.len() > MAX_CLIPBOARD_IMAGE_BYTES {
        return Err(format!(
            "PNG size out of bounds ({} bytes, max {MAX_CLIPBOARD_IMAGE_BYTES})",
            png.len()
        ));
    }
    let mut decoder = PngDecoder::new(Cursor::new(png)).map_err(|e| format!("invalid PNG: {e}"))?;
    let (w, h) = decoder.dimensions();
    check_dimensions(w, h)?;
    if decoder.total_bytes() > MAX_DECODE_ALLOC_BYTES {
        return Err("PNG decoded allocation exceeds limit".into());
    }
    decoder
        .set_limits(decoder_limits())
        .map_err(|e| format!("PNG limits rejected: {e}"))?;
    let rgba = DynamicImage::from_decoder(decoder)
        .map_err(|e| format!("PNG decode failed: {e}"))?
        .into_rgba8()
        .into_raw();
    Ok((w, h, rgba))
}

/// 仅读取 PNG 头部尺寸（供 MCP `inspect_for_mcp` 零解码探测）。
#[cfg_attr(not(any(windows, target_os = "macos", test)), allow(dead_code))]
pub fn inspect_png_dims(png: &[u8]) -> Option<(u32, u32)> {
    let decoder = PngDecoder::new(Cursor::new(png)).ok()?;
    let (w, h) = decoder.dimensions();
    check_dimensions(w, h).ok()?;
    Some((w, h))
}

/// 将 RGBA8 像素编码为无损 PNG（校验编码结果不超过 `MAX_CLIPBOARD_IMAGE_BYTES`）。
pub fn encode_rgba_to_png(width: u32, height: u32, rgba: &[u8]) -> Result<Bytes, String> {
    check_dimensions(width, height)?;
    let expected = (width as usize)
        .checked_mul(height as usize)
        .and_then(|px| px.checked_mul(4))
        .ok_or_else(|| "RGBA size overflow".to_string())?;
    if rgba.len() != expected {
        return Err("RGBA buffer length mismatch".into());
    }
    let mut buf = Vec::new();
    PngEncoder::new(&mut buf)
        .write_image(rgba, width, height, ExtendedColorType::Rgba8)
        .map_err(|e| format!("PNG encode failed: {e}"))?;
    if buf.is_empty() || buf.len() > MAX_CLIPBOARD_IMAGE_BYTES {
        return Err(format!(
            "encoded PNG exceeds size limit ({} bytes, max {MAX_CLIPBOARD_IMAGE_BYTES})",
            buf.len()
        ));
    }
    Ok(Bytes::from(buf))
}

/// 解析 Windows `CF_DIBV5` / `CF_DIB` 为顶朝上 RGBA8：
/// * 32-bpp 未压缩（`BI_RGB` 或标准 BGRA `BI_BITFIELDS`）直接走边界检查转换：
///   保留 Chromium 32-bpp `BI_RGB` Alpha 通道、自动将 GDI `BitBlt` 全零 Alpha（`BGR0`）提亮为 `0xFF`，
///   并兼容 `win32k` 合成 `CF_DIBV5` 时可能出现的 124 vs 136 字节额外掩码偏移；
/// * 其余位深（1/4/8/16/24-bpp 或 RLE）委托给 `image` crate `BmpDecoder::new_without_file_header`。
#[cfg_attr(not(any(windows, test)), allow(dead_code))]
pub(crate) fn decode_win_dib(dib: &[u8]) -> Result<(u32, u32, Vec<u8>), String> {
    if dib.len() < 40 {
        return Err("DIB smaller than BITMAPINFOHEADER".into());
    }
    let header_size = u32::from_le_bytes([dib[0], dib[1], dib[2], dib[3]]) as usize;
    if header_size < 40 || dib.len() < header_size {
        return Err("invalid DIB header size".into());
    }
    let bi_width = i32::from_le_bytes([dib[4], dib[5], dib[6], dib[7]]);
    let bi_height = i32::from_le_bytes([dib[8], dib[9], dib[10], dib[11]]);
    let bit_count = u16::from_le_bytes([dib[14], dib[15]]);
    let compression = u32::from_le_bytes([dib[16], dib[17], dib[18], dib[19]]);

    if bi_width <= 0 || bi_height == 0 || bi_height == i32::MIN {
        return Err("invalid DIB dimensions".into());
    }
    let w = bi_width as u32;
    let h = bi_height.unsigned_abs();
    check_dimensions(w, h)?;

    const BI_RGB_VAL: u32 = 0;
    const BI_BITFIELDS_VAL: u32 = 3;

    if bit_count == 32 && (compression == BI_RGB_VAL || compression == BI_BITFIELDS_VAL) {
        let standard_bgra_masks = if compression == BI_BITFIELDS_VAL {
            if dib.len() < 52 {
                return Err("DIB BITFIELDS truncated".into());
            }
            let r_mask = u32::from_le_bytes([dib[40], dib[41], dib[42], dib[43]]);
            let g_mask = u32::from_le_bytes([dib[44], dib[45], dib[46], dib[47]]);
            let b_mask = u32::from_le_bytes([dib[48], dib[49], dib[50], dib[51]]);
            r_mask == 0x00FF_0000 && g_mask == 0x0000_FF00 && b_mask == 0x0000_00FF
        } else {
            true
        };

        if standard_bgra_masks {
            let row_bytes = (w as usize)
                .checked_mul(4)
                .ok_or_else(|| "DIB row overflow".to_string())?;
            let pixel_bytes = row_bytes
                .checked_mul(h as usize)
                .ok_or_else(|| "DIB size overflow".to_string())?;
            if pixel_bytes as u64 > MAX_DECODE_ALLOC_BYTES {
                return Err("DIB pixel buffer exceeds limit".into());
            }

            let offset = if compression == BI_BITFIELDS_VAL {
                if header_size == 40 {
                    if dib.len() == 56 + pixel_bytes {
                        56
                    } else {
                        52
                    }
                } else if dib.len() != header_size + pixel_bytes
                    && dib.len() >= header_size + 12 + pixel_bytes
                {
                    header_size + 12
                } else {
                    header_size
                }
            } else {
                header_size
            };

            let Some(pixels) = dib.get(offset..offset + pixel_bytes) else {
                return Err("DIB pixel data truncated".into());
            };

            let bottom_up = bi_height > 0;
            let mut rgba = vec![0u8; pixel_bytes];
            let mut any_nonzero_alpha = false;
            for dst_y in 0..(h as usize) {
                let src_y = if bottom_up {
                    (h as usize) - 1 - dst_y
                } else {
                    dst_y
                };
                let src_row = &pixels[src_y * row_bytes..(src_y + 1) * row_bytes];
                let dst_row = &mut rgba[dst_y * row_bytes..(dst_y + 1) * row_bytes];
                for (src_px, dst_px) in src_row.chunks_exact(4).zip(dst_row.chunks_exact_mut(4)) {
                    dst_px[0] = src_px[2];
                    dst_px[1] = src_px[1];
                    dst_px[2] = src_px[0];
                    dst_px[3] = src_px[3];
                    any_nonzero_alpha |= src_px[3] != 0;
                }
            }
            if !any_nonzero_alpha {
                for px in rgba.chunks_exact_mut(4) {
                    px[3] = 0xFF;
                }
            }
            return Ok((w, h, rgba));
        }
    }

    let mut decoder = image::codecs::bmp::BmpDecoder::new_without_file_header(Cursor::new(dib))
        .map_err(|e| format!("BMP/DIB decode error: {e}"))?;
    let (dw, dh) = decoder.dimensions();
    check_dimensions(dw, dh)?;
    if decoder.total_bytes() > MAX_DECODE_ALLOC_BYTES {
        return Err("DIB decoded allocation exceeds limit".into());
    }
    decoder
        .set_limits(decoder_limits())
        .map_err(|e| format!("DIB limits rejected: {e}"))?;
    let rgba = DynamicImage::from_decoder(decoder)
        .map_err(|e| format!("DIB decode failed: {e}"))?
        .into_rgba8()
        .into_raw();
    Ok((dw, dh, rgba))
}

/// 构造 Windows `CF_DIBV5`（124 字节 `BITMAPV5HEADER` + 底部朝上 32-bpp BGRA `BI_RGB` + `LCS_sRGB`），
/// 避免 `BI_BITFIELDS` 124/136 偏移歧义并兼容 Word / Paint / 微信 / 飞书。
#[cfg_attr(not(any(windows, test)), allow(dead_code))]
pub(crate) fn encode_win_dibv5(width: u32, height: u32, rgba: &[u8]) -> Result<Vec<u8>, String> {
    check_dimensions(width, height)?;
    if width > i32::MAX as u32 || height > i32::MAX as u32 {
        return Err("DIBV5 dimensions overflow i32".into());
    }
    let row_bytes = (width as usize)
        .checked_mul(4)
        .ok_or_else(|| "row overflow".to_string())?;
    let pixel_bytes = row_bytes
        .checked_mul(height as usize)
        .ok_or_else(|| "pixel size overflow".to_string())?;
    if rgba.len() != pixel_bytes || pixel_bytes > u32::MAX as usize {
        return Err("RGBA size mismatch for DIBV5".into());
    }

    const HEADER_LEN: usize = 124;
    const LCS_SRGB: u32 = 0x7352_4742;
    const LCS_GM_IMAGES_VAL: u32 = 4;

    let mut out = vec![0u8; HEADER_LEN + pixel_bytes];
    out[0..4].copy_from_slice(&(HEADER_LEN as u32).to_le_bytes());
    out[4..8].copy_from_slice(&(width as i32).to_le_bytes());
    out[8..12].copy_from_slice(&(height as i32).to_le_bytes()); // 正数：标准底部朝上行序
    out[12..14].copy_from_slice(&1u16.to_le_bytes()); // bV5Planes = 1
    out[14..16].copy_from_slice(&32u16.to_le_bytes()); // bV5BitCount = 32
    out[16..20].copy_from_slice(&0u32.to_le_bytes()); // bV5Compression = BI_RGB (0)
    out[20..24].copy_from_slice(&(pixel_bytes as u32).to_le_bytes()); // bV5SizeImage
    out[40..44].copy_from_slice(&0x00FF_0000u32.to_le_bytes()); // bV5RedMask
    out[44..48].copy_from_slice(&0x0000_FF00u32.to_le_bytes()); // bV5GreenMask
    out[48..52].copy_from_slice(&0x0000_00FFu32.to_le_bytes()); // bV5BlueMask
    out[52..56].copy_from_slice(&0xFF00_0000u32.to_le_bytes()); // bV5AlphaMask
    out[56..60].copy_from_slice(&LCS_SRGB.to_le_bytes()); // bV5CSType
    out[108..112].copy_from_slice(&LCS_GM_IMAGES_VAL.to_le_bytes()); // bV5Intent

    let dst_pixels = &mut out[HEADER_LEN..];
    for src_y in 0..(height as usize) {
        let dst_y = (height as usize) - 1 - src_y;
        let src_row = &rgba[src_y * row_bytes..(src_y + 1) * row_bytes];
        let dst_row = &mut dst_pixels[dst_y * row_bytes..(dst_y + 1) * row_bytes];
        for (src_px, dst_px) in src_row.chunks_exact(4).zip(dst_row.chunks_exact_mut(4)) {
            dst_px[0] = src_px[2]; // B
            dst_px[1] = src_px[1]; // G
            dst_px[2] = src_px[0]; // R
            dst_px[3] = src_px[3]; // A
        }
    }
    Ok(out)
}

// ───────────────────────────── macOS (NSPasteboard + Maccy) ─────────────────────────────

#[cfg(target_os = "macos")]
mod platform {
    use super::*;
    use objc2::rc::autoreleasepool;
    use objc2_app_kit::{NSPasteboard, NSPasteboardTypePNG, NSPasteboardTypeTIFF};
    use objc2_foundation::{NSArray, NSData};

    pub fn has_native_image() -> bool {
        autoreleasepool(|_| {
            let pb = NSPasteboard::generalPasteboard();
            let types =
                NSArray::from_slice(&[unsafe { NSPasteboardTypePNG }, unsafe { NSPasteboardTypeTIFF }]);
            pb.availableTypeFromArray(&types).is_some()
        })
    }

    pub fn inspect_image_dims() -> Option<(u32, u32)> {
        autoreleasepool(|_| {
            let pb = NSPasteboard::generalPasteboard();
            if let Some(data) = pb.dataForType(unsafe { NSPasteboardTypePNG }) {
                let bytes = unsafe { data.as_bytes_unchecked() };
                if let Some(dims) = inspect_png_dims(bytes) {
                    return Some(dims);
                }
            }
            if let Some(data) = pb.dataForType(unsafe { NSPasteboardTypeTIFF }) {
                let bytes = unsafe { data.as_bytes_unchecked() };
                if let Ok(decoder) = image::codecs::tiff::TiffDecoder::new(Cursor::new(bytes)) {
                    let (w, h) = decoder.dimensions();
                    if check_dimensions(w, h).is_ok() {
                        return Some((w, h));
                    }
                }
            }
            None
        })
    }

    pub fn read_image() -> Result<Option<ClipboardImage>, String> {
        // 1. 优先读取 public.png：Maccy 历史图片、PixPin、系统截图与浏览器均提供 PNG，可零重编码直传
        let png_raw = autoreleasepool(|_| {
            let pb = NSPasteboard::generalPasteboard();
            pb.dataForType(unsafe { NSPasteboardTypePNG })
                .map(|d| unsafe { d.as_bytes_unchecked() }.to_vec())
        });
        if let Some(raw) = png_raw {
            if raw.len() > MAX_CLIPBOARD_IMAGE_BYTES {
                tracing::warn!(
                    bytes = raw.len(),
                    limit = MAX_CLIPBOARD_IMAGE_BYTES,
                    "ignoring oversized macOS pasteboard PNG"
                );
                return Err(format!(
                    "pasteboard PNG exceeds size limit ({} bytes, max {MAX_CLIPBOARD_IMAGE_BYTES})",
                    raw.len()
                ));
            }
            if let Ok((width, height, rgba)) = decode_png_checked(&raw) {
                let hash = hash_rgba_canonical(width, height, &rgba);
                return Ok(Some(ClipboardImage {
                    png: Bytes::from(raw),
                    width,
                    height,
                    hash,
                }));
            }
        }

        // 2. 回退读取 public.tiff：解码校验后无损编码为 PNG
        let tiff_raw = autoreleasepool(|_| {
            let pb = NSPasteboard::generalPasteboard();
            pb.dataForType(unsafe { NSPasteboardTypeTIFF })
                .map(|d| unsafe { d.as_bytes_unchecked() }.to_vec())
        });
        if let Some(raw) = tiff_raw {
            let mut decoder = image::codecs::tiff::TiffDecoder::new(Cursor::new(&raw))
                .map_err(|e| format!("invalid pasteboard TIFF: {e}"))?;
            let (width, height) = decoder.dimensions();
            check_dimensions(width, height)?;
            if decoder.total_bytes() > MAX_DECODE_ALLOC_BYTES {
                return Err("pasteboard TIFF exceeds allocation limit".into());
            }
            decoder
                .set_limits(decoder_limits())
                .map_err(|e| format!("TIFF limits rejected: {e}"))?;
            let rgba = DynamicImage::from_decoder(decoder)
                .map_err(|e| format!("TIFF decode failed: {e}"))?
                .into_rgba8()
                .into_raw();
            let hash = hash_rgba_canonical(width, height, &rgba);
            let png = encode_rgba_to_png(width, height, &rgba)?;
            return Ok(Some(ClipboardImage {
                png,
                width,
                height,
                hash,
            }));
        }

        Ok(None)
    }

    /// 仅写入 `NSPasteboardTypePNG`（`public.png`），保持 Maccy SQLite 紧凑并完整保留 Display P3 与 Retina `@2x` DPI。
    pub fn write_image_png(png: &[u8]) -> Option<u32> {
        let _ = decode_png_checked(png).ok()?;
        autoreleasepool(|_| {
            let pb = NSPasteboard::generalPasteboard();
            let _ = pb.clearContents();
            let data = NSData::with_bytes(png);
            if !pb.setData_forType(Some(&data), unsafe { NSPasteboardTypePNG }) {
                return None;
            }
            Some(pb.changeCount() as u32)
        })
    }
}

// ───────────────────────────── Windows (PNG + CF_DIBV5 + Win+V) ─────────────────────────────

#[cfg(windows)]
mod platform {
    use super::*;
    use std::time::Duration;
    use windows::Win32::Foundation::{GlobalFree, HANDLE, HGLOBAL, HWND};
    use windows::Win32::System::DataExchange::{
        CloseClipboard, EmptyClipboard, GetClipboardData, GetClipboardSequenceNumber,
        IsClipboardFormatAvailable, OpenClipboard, RegisterClipboardFormatW, SetClipboardData,
    };
    use windows::Win32::System::Memory::{
        GMEM_MOVEABLE, GlobalAlloc, GlobalLock, GlobalSize, GlobalUnlock,
    };
    use windows::Win32::UI::WindowsAndMessaging::{
        CreateWindowExW, DestroyWindow, HWND_MESSAGE, WINDOW_EX_STYLE, WINDOW_STYLE,
    };
    use windows::core::w;

    const CF_DIB_FMT: u32 = 8;
    const CF_DIBV5_FMT: u32 = 17;

    fn png_format_id() -> u32 {
        unsafe { RegisterClipboardFormatW(w!("PNG")) }
    }

    /// 线程本地 `HWND_MESSAGE` 宿主窗口：确保 `OpenClipboard` + `EmptyClipboard` 始终持有合法的当线程窗口句柄，
    /// 线程退出时自动 `DestroyWindow`，避免 Tokio 阻塞工作线程回收后句柄悬空。
    struct ThreadMsgHwnd(HWND);

    impl ThreadMsgHwnd {
        fn new() -> Option<Self> {
            let hwnd = unsafe {
                CreateWindowExW(
                    WINDOW_EX_STYLE::default(),
                    w!("STATIC"),
                    w!("airhand-clip-img"),
                    WINDOW_STYLE::default(),
                    0,
                    0,
                    0,
                    0,
                    Some(HWND_MESSAGE),
                    None,
                    None,
                    None,
                )
            }
            .ok()?;
            if hwnd.is_invalid() {
                None
            } else {
                Some(Self(hwnd))
            }
        }
    }

    impl Drop for ThreadMsgHwnd {
        fn drop(&mut self) {
            unsafe {
                let _ = DestroyWindow(self.0);
            }
        }
    }

    thread_local! {
        static CLIP_OWNER_HWND: Option<ThreadMsgHwnd> = ThreadMsgHwnd::new();
    }

    struct ClipboardGuard;

    impl ClipboardGuard {
        fn open(for_write: bool) -> Option<Self> {
            let owner = if for_write {
                CLIP_OWNER_HWND.with(|w| w.as_ref().map(|h| h.0))?
            } else {
                HWND::default()
            };
            for attempt in 0..4 {
                if unsafe { OpenClipboard(Some(owner)) }.is_ok() {
                    return Some(Self);
                }
                if attempt < 3 {
                    std::thread::sleep(Duration::from_millis(35));
                }
            }
            None
        }
    }

    impl Drop for ClipboardGuard {
        fn drop(&mut self) {
            unsafe {
                let _ = CloseClipboard();
            }
        }
    }

    unsafe fn read_format_bytes(fmt: u32, max_bytes: usize) -> Option<Vec<u8>> {
        if unsafe { IsClipboardFormatAvailable(fmt) }.is_err() {
            return None;
        }
        let handle = unsafe { GetClipboardData(fmt) }.ok()?;
        if handle.is_invalid() || handle.0.is_null() {
            return None;
        }
        let hglobal = HGLOBAL(handle.0);
        let size = unsafe { GlobalSize(hglobal) };
        if size == 0 || size > max_bytes {
            return None;
        }
        let ptr = unsafe { GlobalLock(hglobal) };
        if ptr.is_null() {
            return None;
        }
        let bytes = unsafe { std::slice::from_raw_parts(ptr as *const u8, size) }.to_vec();
        let _ = unsafe { GlobalUnlock(hglobal) };
        Some(bytes)
    }

    unsafe fn alloc_and_set_format(fmt: u32, data: &[u8]) -> Result<(), String> {
        let hglobal = unsafe { GlobalAlloc(GMEM_MOVEABLE, data.len()) }
            .map_err(|e| format!("GlobalAlloc failed: {e}"))?;
        let ptr = unsafe { GlobalLock(hglobal) };
        if ptr.is_null() {
            let _ = unsafe { GlobalFree(Some(hglobal)) };
            return Err("GlobalLock failed".into());
        }
        unsafe {
            std::ptr::copy_nonoverlapping(data.as_ptr(), ptr as *mut u8, data.len());
            let _ = GlobalUnlock(hglobal);
        }
        if let Err(e) = unsafe { SetClipboardData(fmt, Some(HANDLE(hglobal.0))) } {
            let _ = unsafe { GlobalFree(Some(hglobal)) };
            return Err(format!("SetClipboardData({fmt}) failed: {e}"));
        }
        Ok(())
    }

    pub fn has_native_image() -> bool {
        let png = png_format_id();
        unsafe {
            (png != 0 && IsClipboardFormatAvailable(png).is_ok())
                || IsClipboardFormatAvailable(CF_DIBV5_FMT).is_ok()
                || IsClipboardFormatAvailable(CF_DIB_FMT).is_ok()
        }
    }

    pub fn inspect_image_dims() -> Option<(u32, u32)> {
        if !has_native_image() {
            return None;
        }
        let _guard = ClipboardGuard::open(false)?;
        let png_fmt = png_format_id();
        if png_fmt != 0
            && let Some(raw) = unsafe { read_format_bytes(png_fmt, MAX_CLIPBOARD_IMAGE_BYTES) }
        {
            let trimmed = trim_png_trailing(&raw);
            if let Some(dims) = inspect_png_dims(trimmed) {
                return Some(dims);
            }
        }
        for fmt in [CF_DIBV5_FMT, CF_DIB_FMT] {
            if let Some(raw) =
                unsafe { read_format_bytes(fmt, MAX_DECODE_ALLOC_BYTES as usize + 256) }
                && raw.len() >= 16
            {
                let hdr = u32::from_le_bytes([raw[0], raw[1], raw[2], raw[3]]) as usize;
                let w = i32::from_le_bytes([raw[4], raw[5], raw[6], raw[7]]);
                let h = i32::from_le_bytes([raw[8], raw[9], raw[10], raw[11]]);
                if hdr >= 40 && w > 0 && h != 0 && h != i32::MIN {
                    let (wu, hu) = (w as u32, h.unsigned_abs());
                    if check_dimensions(wu, hu).is_ok() {
                        return Some((wu, hu));
                    }
                }
            }
        }
        None
    }

    /// `GlobalSize` 按页/块对齐可能略大于实际 PNG 流长度，截取到 PNG `IEND` 块结尾保证直传字节干净。
    fn trim_png_trailing(raw: &[u8]) -> &[u8] {
        const IEND: &[u8; 12] = b"\x00\x00\x00\x00IEND\xae\x42\x60\x82";
        if let Some(pos) = raw.windows(IEND.len()).rposition(|w| w == IEND) {
            &raw[..pos + IEND.len()]
        } else {
            raw
        }
    }

    pub fn read_image() -> Result<Option<ClipboardImage>, String> {
        if !has_native_image() {
            return Ok(None);
        }
        let Some(_guard) = ClipboardGuard::open(false) else {
            return Err("Windows clipboard busy".into());
        };

        let png_fmt = png_format_id();
        if png_fmt != 0
            && let Some(raw) = unsafe { read_format_bytes(png_fmt, MAX_CLIPBOARD_IMAGE_BYTES + 4096) }
        {
            let clean = trim_png_trailing(&raw);
            if clean.len() > MAX_CLIPBOARD_IMAGE_BYTES {
                tracing::warn!(
                    bytes = clean.len(),
                    limit = MAX_CLIPBOARD_IMAGE_BYTES,
                    "ignoring oversized Windows clipboard PNG"
                );
                return Err(format!(
                    "clipboard PNG exceeds size limit ({} bytes, max {MAX_CLIPBOARD_IMAGE_BYTES})",
                    clean.len()
                ));
            }
            if let Ok((width, height, rgba)) = decode_png_checked(clean) {
                let hash = hash_rgba_canonical(width, height, &rgba);
                return Ok(Some(ClipboardImage {
                    png: Bytes::copy_from_slice(clean),
                    width,
                    height,
                    hash,
                }));
            }
        }

        for fmt in [CF_DIBV5_FMT, CF_DIB_FMT] {
            if let Some(dib) =
                unsafe { read_format_bytes(fmt, MAX_DECODE_ALLOC_BYTES as usize + 256) }
            {
                let (width, height, rgba) = decode_win_dib(&dib)?;
                let hash = hash_rgba_canonical(width, height, &rgba);
                let png = encode_rgba_to_png(width, height, &rgba)?;
                return Ok(Some(ClipboardImage {
                    png,
                    width,
                    height,
                    hash,
                }));
            }
        }

        Ok(None)
    }

    pub fn write_image_png(png: &[u8]) -> Option<u32> {
        let (width, height, rgba) = decode_png_checked(png).ok()?;
        let dibv5 = encode_win_dibv5(width, height, &rgba).ok()?;
        let png_fmt = png_format_id();
        if png_fmt == 0 {
            return None;
        }
        let _guard = ClipboardGuard::open(true)?;
        unsafe {
            EmptyClipboard().ok()?;
            // 优先注册紧凑无损的 "PNG"（保证 Win+V cbdhsvc 不会因 >4 MiB 未压缩位图丢弃历史记录），再写入 CF_DIBV5
            alloc_and_set_format(png_fmt, png).ok()?;
            alloc_and_set_format(CF_DIBV5_FMT, &dibv5).ok()?;
            Some(GetClipboardSequenceNumber())
        }
    }
}

// ───────────────────────────── Linux (X11 arboard image-data) ─────────────────────────────

#[cfg(target_os = "linux")]
mod platform {
    use super::*;
    use std::borrow::Cow;

    pub fn has_native_image() -> bool {
        super::super::with_clipboard(|c| c.get_image()).is_ok()
    }

    pub fn inspect_image_dims() -> Option<(u32, u32)> {
        let img = super::super::with_clipboard(|c| c.get_image()).ok()?;
        let (w, h) = (u32::try_from(img.width).ok()?, u32::try_from(img.height).ok()?);
        check_dimensions(w, h).ok()?;
        Some((w, h))
    }

    pub fn read_image() -> Result<Option<ClipboardImage>, String> {
        match super::super::with_clipboard(|c| c.get_image()) {
            Ok(img) => {
                let width = u32::try_from(img.width).map_err(|_| "width overflow".to_string())?;
                let height =
                    u32::try_from(img.height).map_err(|_| "height overflow".to_string())?;
                check_dimensions(width, height)?;
                let hash = hash_rgba_canonical(width, height, &img.bytes);
                let png = encode_rgba_to_png(width, height, &img.bytes)?;
                Ok(Some(ClipboardImage {
                    png,
                    width,
                    height,
                    hash,
                }))
            }
            Err(arboard::Error::ContentNotAvailable | arboard::Error::ConversionFailure) => {
                Ok(None)
            }
            Err(e) => Err(e.to_string()),
        }
    }

    pub fn write_image_png(png: &[u8]) -> Option<u32> {
        let (width, height, rgba) = decode_png_checked(png).ok()?;
        super::super::with_clipboard(|c| {
            c.set_image(arboard::ImageData {
                width: width as usize,
                height: height as usize,
                bytes: Cow::Borrowed(&rgba),
            })
        })
        .ok()?;
        Some(super::super::sequence())
    }
}

#[cfg(not(any(windows, target_os = "macos", target_os = "linux")))]
mod platform {
    use super::*;

    pub fn has_native_image() -> bool {
        false
    }

    pub fn inspect_image_dims() -> Option<(u32, u32)> {
        None
    }

    pub fn read_image() -> Result<Option<ClipboardImage>, String> {
        Ok(None)
    }

    pub fn write_image_png(_png: &[u8]) -> Option<u32> {
        None
    }
}

pub use platform::{has_native_image, inspect_image_dims, read_image, write_image_png};

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn canonical_rgba_hash_ignores_rgb_garbage_on_transparent_pixels() {
        let rgba_a = [
            255, 10, 20, 255, // opaque pixel
            123, 45, 67, 0, // fully transparent with garbage RGB
        ];
        let rgba_b = [
            255, 10, 20, 255, // identical opaque pixel
            0, 0, 0, 0, // fully transparent zeroed RGB
        ];
        let rgba_c = [
            255, 10, 21, 255, // different opaque pixel
            0, 0, 0, 0,
        ];
        assert_eq!(
            hash_rgba_canonical(2, 1, &rgba_a),
            hash_rgba_canonical(2, 1, &rgba_b)
        );
        assert_ne!(
            hash_rgba_canonical(2, 1, &rgba_a),
            hash_rgba_canonical(2, 1, &rgba_c)
        );
        assert_ne!(hash_rgba_canonical(2, 1, &rgba_a), 0);
    }

    #[test]
    fn png_encode_decode_and_dibv5_roundtrip_preserve_pixels_and_alpha() {
        let width = 3u32;
        let height = 2u32;
        let rgba = vec![
            240, 20, 30, 255, 10, 200, 50, 128, 99, 88, 77, 0, // row 0
            1, 2, 3, 255, 4, 5, 6, 64, 250, 251, 252, 255, // row 1
        ];
        let png = encode_rgba_to_png(width, height, &rgba).unwrap();
        assert_eq!(inspect_png_dims(&png), Some((3, 2)));

        let (dw, dh, decoded_rgba) = decode_png_checked(&png).unwrap();
        assert_eq!((dw, dh), (3, 2));
        assert_eq!(decoded_rgba, rgba);

        // Encode to Win32 CF_DIBV5 (32-bpp BI_RGB bottom-up BGRA) and decode back
        let dibv5 = encode_win_dibv5(width, height, &rgba).unwrap();
        let (bw, bh, dib_rgba) = decode_win_dib(&dibv5).unwrap();
        assert_eq!((bw, bh), (3, 2));
        assert_eq!(dib_rgba, rgba);
        assert_eq!(
            hash_rgba_canonical(width, height, &rgba),
            hash_rgba_canonical(bw, bh, &dib_rgba)
        );
    }

    #[test]
    fn gdi_bitblt_all_zero_alpha_dib_is_promoted_to_opaque_and_136_offset_is_handled() {
        // 2x1 GDI BitBlt 32-bpp BI_BITFIELDS with win32k 124 + 12 = 136 byte pixel offset and alpha=0x00
        let mut dib = vec![0u8; 136 + 8];
        dib[0..4].copy_from_slice(&124u32.to_le_bytes());
        dib[4..8].copy_from_slice(&2i32.to_le_bytes());
        dib[8..12].copy_from_slice(&1i32.to_le_bytes());
        dib[12..14].copy_from_slice(&1u16.to_le_bytes());
        dib[14..16].copy_from_slice(&32u16.to_le_bytes());
        dib[16..20].copy_from_slice(&3u32.to_le_bytes()); // BI_BITFIELDS
        dib[40..44].copy_from_slice(&0x00FF_0000u32.to_le_bytes());
        dib[44..48].copy_from_slice(&0x0000_FF00u32.to_le_bytes());
        dib[48..52].copy_from_slice(&0x0000_00FFu32.to_le_bytes());
        // Pixels at offset 136 (BGRA with 0 alpha): blue=(255,0,0,0), green=(0,255,0,0)
        dib[136..140].copy_from_slice(&[255, 0, 0, 0]);
        dib[140..144].copy_from_slice(&[0, 255, 0, 0]);

        let (w, h, rgba) = decode_win_dib(&dib).unwrap();
        assert_eq!((w, h), (2, 1));
        assert_eq!(rgba, vec![0, 0, 255, 255, 0, 255, 0, 255]);
    }
}
