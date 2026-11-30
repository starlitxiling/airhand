//! 隐私屏自定义壁纸解码与按显示器比例裁剪缩放（macOS 与 Windows 共用）。
//!
//! * 读取文件前校验体积上限（[`MAX_WALLPAPER_FILE_BYTES`]），解码前限制像素尺寸上限（[`MAX_WALLPAPER_DIM`]），
//!   避免超大图片或畸形压缩炸弹耗尽内存；
//! * [`cover_crop_rect`] 按 CSS `object-fit: cover` 计算居中无畸变裁剪区域；
//! * [`render_bgra_cover`] 使用 SIMD（`fast_image_resize`）裁剪并缩放为目标分辨率的紧密自顶向下 BGRA 缓冲，
//!   半透明像素自动叠在纯黑底色上，直接供 Windows GDI `StretchDIBits` / macOS `CGBitmapContext` 渲染。

use std::io::{Cursor, Read};
use std::path::Path;

use anyhow::{Context, Result, bail};
use fast_image_resize as fir;
use image::{ImageReader, Limits};

/// 单个壁纸文件的最大允许体积（32 MiB）
pub const MAX_WALLPAPER_FILE_BYTES: u64 = 32 * 1024 * 1024;
/// 壁纸单边最大允许像素数（16384 px）
pub const MAX_WALLPAPER_DIM: u32 = 16_384;

/// 已解码为紧密 RGBA8 的壁纸原图（一次解码后可按各显示器分辨率分别裁剪缩放）
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WallpaperImage {
    pub width: u32,
    pub height: u32,
    pub rgba: Vec<u8>,
}

/// 按居中填满（aspect-fill / `object-fit: cover`）计算源图裁剪框 `(x, y, w, h)`。
///
/// 任一输入维度为 0 时返回 `(0, 0, 0, 0)`。使用 64 位整数交叉相乘比较宽高比，无浮点精度偏差。
pub fn cover_crop_rect(src_w: u32, src_h: u32, dst_w: u32, dst_h: u32) -> (u32, u32, u32, u32) {
    if src_w == 0 || src_h == 0 || dst_w == 0 || dst_h == 0 {
        return (0, 0, 0, 0);
    }
    let lhs = u64::from(src_w) * u64::from(dst_h);
    let rhs = u64::from(dst_w) * u64::from(src_h);
    if lhs > rhs {
        // 源图比目标更宽：保留完整高度，水平居中裁掉左右多余部分
        let crop_w = ((u64::from(src_h) * u64::from(dst_w) + u64::from(dst_h) / 2)
            / u64::from(dst_h))
        .clamp(1, u64::from(src_w)) as u32;
        let crop_x = (src_w - crop_w) / 2;
        (crop_x, 0, crop_w, src_h)
    } else if lhs < rhs {
        // 源图比目标更高：保留完整宽度，垂直居中裁掉上下多余部分
        let crop_h = ((u64::from(src_w) * u64::from(dst_h) + u64::from(dst_w) / 2)
            / u64::from(dst_w))
        .clamp(1, u64::from(src_h)) as u32;
        let crop_y = (src_h - crop_h) / 2;
        (0, crop_y, src_w, crop_h)
    } else {
        (0, 0, src_w, src_h)
    }
}

/// 从本地文件加载并解码壁纸为 RGBA8（带文件大小与分辨率上限校验）。
pub fn load(path: &Path) -> Result<WallpaperImage> {
    let meta = std::fs::metadata(path)
        .with_context(|| format!("can't access wallpaper {}", path.display()))?;
    if !meta.is_file() {
        bail!("wallpaper path is not a regular file: {}", path.display());
    }
    if meta.len() > MAX_WALLPAPER_FILE_BYTES {
        bail!(
            "wallpaper file is too large ({} bytes, max {} bytes)",
            meta.len(),
            MAX_WALLPAPER_FILE_BYTES
        );
    }

    let file = std::fs::File::open(path)
        .with_context(|| format!("can't open wallpaper {}", path.display()))?;
    let mut bytes = Vec::with_capacity(meta.len().min(MAX_WALLPAPER_FILE_BYTES) as usize);
    file.take(MAX_WALLPAPER_FILE_BYTES + 1)
        .read_to_end(&mut bytes)
        .with_context(|| format!("can't read wallpaper {}", path.display()))?;
    if bytes.len() as u64 > MAX_WALLPAPER_FILE_BYTES {
        bail!(
            "wallpaper file exceeded size limit ({} bytes)",
            MAX_WALLPAPER_FILE_BYTES
        );
    }

    decode_bytes(&bytes).with_context(|| format!("can't decode wallpaper {}", path.display()))
}

/// 从内存字节解码壁纸为 RGBA8（带分辨率与分配上限校验）。
fn decode_bytes(bytes: &[u8]) -> Result<WallpaperImage> {
    let mut reader = ImageReader::new(Cursor::new(bytes))
        .with_guessed_format()
        .context("failed to guess wallpaper image format")?;
    let mut limits = Limits::default();
    limits.max_image_width = Some(MAX_WALLPAPER_DIM);
    limits.max_image_height = Some(MAX_WALLPAPER_DIM);
    limits.max_alloc = Some(512 * 1024 * 1024);
    reader.limits(limits);

    let decoded = reader.decode().context("image decode failed")?;
    let rgba = decoded.to_rgba8();
    let (width, height) = rgba.dimensions();
    if width == 0 || height == 0 || width > MAX_WALLPAPER_DIM || height > MAX_WALLPAPER_DIM {
        bail!("wallpaper dimensions out of bounds: {width}x{height}");
    }
    Ok(WallpaperImage {
        width,
        height,
        rgba: rgba.into_raw(),
    })
}

/// 将 `img` 按居中填满（cover）裁剪并缩放到 `dst_w × dst_h` 的紧密自顶向下 BGRA 缓冲（每像素 4 字节，全不透明）。
///
/// 若原图含透明通道，透明像素按纯黑底色预乘合成，保证隐私屏绝不透底。
pub fn render_bgra_cover(img: &WallpaperImage, dst_w: u32, dst_h: u32) -> Vec<u8> {
    if dst_w == 0 || dst_h == 0 {
        return Vec::new();
    }
    let out_len = match (dst_w as usize)
        .checked_mul(dst_h as usize)
        .and_then(|n| n.checked_mul(4))
    {
        Some(len) => len,
        None => return Vec::new(),
    };
    let expected_src_len = (img.width as usize)
        .checked_mul(img.height as usize)
        .and_then(|n| n.checked_mul(4));
    let (cx, cy, cw, ch) = cover_crop_rect(img.width, img.height, dst_w, dst_h);
    if cw == 0 || ch == 0 || expected_src_len != Some(img.rgba.len()) {
        return solid_black_bgra(out_len);
    }

    let mut out = if cx == 0 && cy == 0 && img.width == dst_w && img.height == dst_h {
        img.rgba.clone()
    } else {
        let mut buf = vec![0u8; out_len];
        let resized = (|| -> Result<()> {
            let src =
                fir::images::ImageRef::new(img.width, img.height, &img.rgba, fir::PixelType::U8x4)?;
            let mut dst =
                fir::images::Image::from_slice_u8(dst_w, dst_h, &mut buf, fir::PixelType::U8x4)?;
            let opts = fir::ResizeOptions::new()
                .resize_alg(fir::ResizeAlg::Convolution(fir::FilterType::Lanczos3))
                .use_alpha(true)
                .crop(f64::from(cx), f64::from(cy), f64::from(cw), f64::from(ch));
            let mut resizer = fir::Resizer::new();
            resizer.resize(&src, &mut dst, &opts)?;
            Ok(())
        })();
        if resized.is_err() {
            return solid_black_bgra(out_len);
        }
        buf
    };

    rgba_to_opaque_bgra_in_place(&mut out);
    out
}

fn solid_black_bgra(byte_len: usize) -> Vec<u8> {
    let mut buf = vec![0u8; byte_len];
    for px in buf.as_chunks_mut::<4>().0 {
        px[3] = 255;
    }
    buf
}

fn rgba_to_opaque_bgra_in_place(pixels: &mut [u8]) {
    for px in pixels.as_chunks_mut::<4>().0 {
        let [r, g, b, a] = *px;
        if a == 255 {
            *px = [b, g, r, 255];
        } else {
            let a = u32::from(a);
            let r = ((u32::from(r) * a + 127) / 255) as u8;
            let g = ((u32::from(g) * a + 127) / 255) as u8;
            let b = ((u32::from(b) * a + 127) / 255) as u8;
            *px = [b, g, r, 255];
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    struct TempDirGuard(PathBuf);
    impl TempDirGuard {
        fn new(label: &str) -> Self {
            let dir = std::env::temp_dir().join(format!(
                "airhand-wallpaper-{label}-{:016x}",
                rand::random::<u64>()
            ));
            std::fs::create_dir_all(&dir).unwrap();
            Self(dir)
        }
    }
    impl Drop for TempDirGuard {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn cover_crop_rect_handles_common_and_edge_aspect_ratios() {
        // 16:9 -> 16:10 (source wider: horizontal crop centered)
        assert_eq!(cover_crop_rect(1920, 1080, 1920, 1200), (96, 0, 1728, 1080));
        // 16:10 -> 16:9 (source taller: vertical crop centered)
        assert_eq!(cover_crop_rect(1920, 1200, 1920, 1080), (0, 60, 1920, 1080));
        // Ultrawide 21:9 -> 16:9
        assert_eq!(
            cover_crop_rect(3440, 1440, 1920, 1080),
            (440, 0, 2560, 1440)
        );
        // Portrait -> Landscape
        let (x, y, w, h) = cover_crop_rect(1080, 1920, 1920, 1080);
        assert_eq!((x, w), (0, 1080));
        assert_eq!(h, 608);
        assert_eq!(y, (1920 - 608) / 2);
        assert!(y + h <= 1920);
        // Square -> Square (no crop)
        assert_eq!(cover_crop_rect(1000, 1000, 500, 500), (0, 0, 1000, 1000));
        // Same aspect ratio 16:9 -> 16:9 (no crop)
        assert_eq!(cover_crop_rect(3840, 2160, 1920, 1080), (0, 0, 3840, 2160));
        // Degenerate zero dimensions
        assert_eq!(cover_crop_rect(0, 1080, 1920, 1080), (0, 0, 0, 0));
        assert_eq!(cover_crop_rect(1920, 0, 1920, 1080), (0, 0, 0, 0));
        assert_eq!(cover_crop_rect(1920, 1080, 0, 1080), (0, 0, 0, 0));
        assert_eq!(cover_crop_rect(1920, 1080, 1920, 0), (0, 0, 0, 0));
    }

    #[test]
    fn load_and_render_bgra_cover_roundtrips_png_and_composites_alpha() {
        let dir = TempDirGuard::new("ok");
        let path = dir.0.join("sample.png");
        // Create a 4x2 PNG: left half red opaque, right half green 50% alpha
        let mut img = image::RgbaImage::new(4, 2);
        for y in 0..2 {
            for x in 0..2 {
                img.put_pixel(x, y, image::Rgba([200, 40, 20, 255]));
            }
            for x in 2..4 {
                img.put_pixel(x, y, image::Rgba([0, 200, 0, 128]));
            }
        }
        img.save(&path).unwrap();

        let loaded = load(&path).unwrap();
        assert_eq!((loaded.width, loaded.height), (4, 2));
        assert_eq!(loaded.rgba.len(), 4 * 2 * 4);

        // Exact 4x2 render: verify RGBA -> BGRA swizzle and alpha composite over black
        let exact = render_bgra_cover(&loaded, 4, 2);
        assert_eq!(exact.len(), 4 * 2 * 4);
        // Pixel (0, 0): RGBA(200, 40, 20, 255) -> BGRA(20, 40, 200, 255)
        assert_eq!(&exact[0..4], &[20, 40, 200, 255]);
        // Pixel (2, 0): RGBA(0, 200, 0, 128) composited over black -> g = (200*128 + 127)/255 = 100
        assert_eq!(&exact[8..12], &[0, 100, 0, 255]);

        // Aspect-fill square render (4x2 -> 6x6 crops center 2x2): exact buffer length & all opaque
        let covered = render_bgra_cover(&loaded, 6, 6);
        assert_eq!(covered.len(), 6 * 6 * 4);
        assert!(covered.as_chunks::<4>().0.iter().all(|px| px[3] == 255));

        // Zero target size returns empty buffer safely
        assert!(render_bgra_cover(&loaded, 0, 10).is_empty());
        assert!(render_bgra_cover(&loaded, 10, 0).is_empty());
    }

    #[test]
    fn load_rejects_missing_corrupt_and_oversized_files() {
        let dir = TempDirGuard::new("err");

        // Missing file
        assert!(load(&dir.0.join("missing.png")).is_err());

        // Directory instead of file
        assert!(load(&dir.0).is_err());

        // Corrupt image bytes
        let corrupt = dir.0.join("corrupt.png");
        std::fs::write(&corrupt, b"not a valid image file").unwrap();
        assert!(load(&corrupt).is_err());

        // Oversized sparse file (> MAX_WALLPAPER_FILE_BYTES)
        let huge = dir.0.join("huge.png");
        let f = std::fs::File::create(&huge).unwrap();
        f.set_len(MAX_WALLPAPER_FILE_BYTES + 1).unwrap();
        drop(f);
        let err = load(&huge).unwrap_err();
        assert!(
            format!("{err:#}").contains("too large"),
            "unexpected error: {err:#}"
        );
    }
}
