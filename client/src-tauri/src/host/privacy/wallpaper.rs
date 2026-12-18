//! 隐私屏自定义壁纸解码与按显示器比例裁剪缩放（macOS 与 Windows 共用）。
//!
//! * 读取文件前校验体积上限（[`MAX_WALLPAPER_FILE_BYTES`]），解码前限制像素尺寸上限（[`MAX_WALLPAPER_DIM`]），
//!   避免超大图片或畸形压缩炸弹耗尽内存；
//! * [`cover_crop_rect`] 按 CSS `object-fit: cover` 计算居中无畸变裁剪区域；
//! * [`render_bgra_cover`] 使用 SIMD（`fast_image_resize`）裁剪并缩放为目标分辨率的紧密自顶向下 BGRA 缓冲，
//!   半透明像素自动叠在纯黑底色上，直接供 Windows GDI `StretchDIBits` / macOS `CGBitmapContext` 渲染。

use std::collections::{HashMap, HashSet};
use std::io::{Cursor, Read};
use std::path::{Path, PathBuf};
use std::sync::{LazyLock, Mutex};
use std::time::SystemTime;

use anyhow::{Context, Result, bail};
use base64::Engine as _;
use fast_image_resize as fir;
use image::{ImageReader, Limits};
use sha2::{Digest, Sha256};

/// 单个壁纸文件的最大允许体积（32 MiB）
pub const MAX_WALLPAPER_FILE_BYTES: u64 = 32 * 1024 * 1024;
/// 壁纸单边最大允许像素数（16384 px）
pub const MAX_WALLPAPER_DIM: u32 = 16_384;
/// 托管壁纸归档子目录名（位于配置目录下）
pub const ARCHIVE_DIR_NAME: &str = "privacy_wallpapers";
/// 归档文件名中清洗后的最大字符数（保留扩展名）
const MAX_SANITIZED_NAME_CHARS: usize = 80;
/// 预览画廊 16:10 卡片缩略图宽度（2x Retina）
pub const THUMB_WIDTH: u32 = 480;
/// 预览画廊 16:10 卡片缩略图高度（2x Retina）
pub const THUMB_HEIGHT: u32 = 300;
/// 预览缩略图 JPEG 编码质量
const THUMB_JPEG_QUALITY: u8 = 85;
/// 内存中保留的缩略图缓存上限（LRU 淘汰）
const MAX_THUMB_CACHE_ENTRIES: usize = 16;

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

fn read_wallpaper_bytes(path: &Path) -> Result<Vec<u8>> {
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
    Ok(bytes)
}

/// 从本地文件加载并解码壁纸为 RGBA8（带文件大小与分辨率上限校验）。
pub fn load(path: &Path) -> Result<WallpaperImage> {
    let bytes = read_wallpaper_bytes(path)?;
    decode_bytes(&bytes).with_context(|| format!("can't decode wallpaper {}", path.display()))
}

fn validate_bytes(path: &Path, bytes: &[u8]) -> Result<()> {
    match decode_bytes(bytes) {
        Ok(_) => Ok(()),
        Err(e) => {
            #[cfg(target_os = "macos")]
            if super::macos::decode_via_appkit(path).is_some() {
                return Ok(());
            }
            Err(e).with_context(|| format!("can't decode wallpaper {}", path.display()))
        }
    }
}

/// 校验本地壁纸文件是否合法且可解码（macOS 支持 AppKit 兜底，如 HEIC）。
pub fn validate_file(path: &Path) -> Result<()> {
    let bytes = read_wallpaper_bytes(path)?;
    validate_bytes(path, &bytes)
}

/// 默认的托管壁纸归档目录（`<config_dir>/privacy_wallpapers`）。
pub fn archive_dir() -> Option<PathBuf> {
    crate::config::dir().map(|d| d.join(ARCHIVE_DIR_NAME))
}

/// 剥离 `<16位小写十六进制>_` 归档前缀；若不匹配或前缀后为空则原样返回。
fn strip_archive_prefix(name: &str) -> &str {
    let bytes = name.as_bytes();
    if bytes.len() > 17
        && bytes[16] == b'_'
        && bytes[..16]
            .iter()
            .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
    {
        &name[17..]
    } else {
        name
    }
}

/// 从壁纸路径提取供托盘菜单展示的友好文件名（跨平台兼容 `/` 与 `\`，自动剥离 `<16hex>_` 归档前缀）。
pub fn display_name(path: &str) -> String {
    let trimmed = path.trim().trim_end_matches(['/', '\\']);
    let base = trimmed
        .rsplit(['/', '\\'])
        .next()
        .filter(|s| !s.is_empty())
        .unwrap_or(trimmed);
    strip_archive_prefix(base).to_string()
}

/// 清洗文件名用于归档或临时上传落盘：剥离路径与已有归档前缀、剔除非法字符、限制长度并保留扩展名。
fn sanitize_filename_str(raw: &str) -> String {
    let base = raw
        .trim()
        .trim_end_matches(['/', '\\'])
        .rsplit(['/', '\\'])
        .next()
        .unwrap_or("");
    let stripped = strip_archive_prefix(base.trim());
    let cleaned: String = stripped
        .chars()
        .map(|c| {
            if c.is_control()
                || matches!(c, '/' | '\\' | ':' | '*' | '?' | '"' | '<' | '>' | '|')
            {
                '_'
            } else {
                c
            }
        })
        .collect();
    let cleaned = cleaned.trim_matches(|c: char| c.is_whitespace() || c == '.');
    if cleaned.is_empty() {
        return "wallpaper.img".to_string();
    }
    if cleaned.chars().count() <= MAX_SANITIZED_NAME_CHARS {
        return cleaned.to_string();
    }
    match cleaned.rsplit_once('.') {
        Some((stem, ext)) if !stem.is_empty() && !ext.is_empty() && ext.chars().count() <= 12 => {
            let max_stem = MAX_SANITIZED_NAME_CHARS.saturating_sub(ext.chars().count() + 1);
            let short_stem: String = stem.chars().take(max_stem.max(1)).collect();
            format!("{short_stem}.{ext}")
        }
        _ => cleaned.chars().take(MAX_SANITIZED_NAME_CHARS).collect(),
    }
}

/// 清洗文件路径中的文件名部分用于归档落盘。
fn sanitize_filename(path: &Path) -> String {
    let raw = path
        .file_name()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_default();
    sanitize_filename_str(&raw)
}

/// 拖拽上传的临时文件守卫：离开作用域或显式清理时自动删除临时文件及独占临时目录。
pub struct TempUploadFile {
    dir: PathBuf,
    path: PathBuf,
}

impl TempUploadFile {
    pub fn path_string(&self) -> String {
        self.path.to_string_lossy().into_owned()
    }

    pub fn cleanup(self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

impl Drop for TempUploadFile {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

/// 校验拖拽上传的壁纸字节（大小与可解码性，macOS 支持 AppKit 兜底），写入带清洗后文件名的独占临时目录。
pub fn prepare_upload_temp_file(name: &str, bytes: &[u8]) -> Result<TempUploadFile> {
    if bytes.is_empty() {
        bail!("wallpaper file is empty");
    }
    if bytes.len() as u64 > MAX_WALLPAPER_FILE_BYTES {
        bail!(
            "wallpaper file is too large ({} bytes, max {} bytes)",
            bytes.len(),
            MAX_WALLPAPER_FILE_BYTES
        );
    }
    let dir = std::env::temp_dir().join(format!("airhand-wp-upload-{:016x}", rand::random::<u64>()));
    create_archive_dir(&dir)?;
    let sanitized = sanitize_filename_str(name);
    let path = dir.join(sanitized);
    let guard = TempUploadFile { dir, path };
    #[cfg(unix)]
    {
        use std::io::Write;
        use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
        let mut f = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&guard.path)
            .with_context(|| format!("can't create temporary wallpaper {}", guard.path.display()))?;
        f.set_permissions(std::fs::Permissions::from_mode(0o600))?;
        f.write_all(bytes)?;
    }
    #[cfg(not(unix))]
    {
        std::fs::write(&guard.path, bytes)
            .with_context(|| format!("can't write temporary wallpaper {}", guard.path.display()))?;
    }
    validate_bytes(&guard.path, bytes)?;
    Ok(guard)
}

fn sha256_bytes(bytes: &[u8]) -> [u8; 32] {
    let mut h = Sha256::new();
    h.update(bytes);
    h.finalize().into()
}

fn hex_prefix_16(digest: &[u8; 32]) -> String {
    let mut out = String::with_capacity(16);
    for b in &digest[..8] {
        use std::fmt::Write as _;
        let _ = write!(&mut out, "{b:02x}");
    }
    out
}

/// 判断 `path` 是否已位于 `archive_dir` 目录内。
pub fn is_in_archive_dir(path: &Path, archive_dir: &Path) -> bool {
    let Some(parent) = path.parent() else {
        return false;
    };
    if let (Ok(cp), Ok(ca)) = (
        std::fs::canonicalize(parent),
        std::fs::canonicalize(archive_dir),
    ) {
        return cp == ca;
    }
    parent == archive_dir
}

fn create_archive_dir(archive_dir: &Path) -> Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        std::fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(archive_dir)
            .with_context(|| format!("can't create wallpaper archive {}", archive_dir.display()))?;
    }
    #[cfg(not(unix))]
    {
        std::fs::create_dir_all(archive_dir)
            .with_context(|| format!("can't create wallpaper archive {}", archive_dir.display()))?;
    }
    Ok(())
}

fn write_file_atomic(dest: &Path, bytes: &[u8]) -> Result<()> {
    let parent = dest
        .parent()
        .context("archive destination has no parent directory")?;
    let tmp = parent.join(format!(".wallpaper-{:016x}.tmp", rand::random::<u64>()));
    let write_res = (|| -> Result<()> {
        #[cfg(unix)]
        {
            use std::io::Write;
            use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
            let mut f = std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o600)
                .open(&tmp)?;
            f.set_permissions(std::fs::Permissions::from_mode(0o600))?;
            f.write_all(bytes)?;
            f.sync_all()?;
        }
        #[cfg(not(unix))]
        {
            std::fs::write(&tmp, bytes)?;
        }
        std::fs::rename(&tmp, dest)?;
        Ok(())
    })();
    if write_res.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    write_res.with_context(|| format!("can't write archived wallpaper {}", dest.display()))
}

/// 校验壁纸图片并将其归档到 `archive_dir/<16hex>_<sanitized_filename>`。
///
/// * 若 `src` 已位于 `archive_dir` 内且合法，直接复用原路径；
/// * 若 `archive_dir` 中已存在内容 SHA-256 完全一致的归档文件，直接复用不重复拷贝；
/// * 绝不修改或删除 `src` 原文件。
pub fn archive_wallpaper_into(src: &Path, archive_dir: &Path) -> Result<PathBuf> {
    let bytes = read_wallpaper_bytes(src)?;
    validate_bytes(src, &bytes)?;
    create_archive_dir(archive_dir)?;

    if is_in_archive_dir(src, archive_dir) {
        return Ok(src.to_path_buf());
    }

    let digest = sha256_bytes(&bytes);
    let prefix = hex_prefix_16(&digest);
    let prefix_with_sep = format!("{prefix}_");
    let sanitized = sanitize_filename(src);
    let dest = archive_dir.join(format!("{prefix_with_sep}{sanitized}"));

    // 优先检查精确目标名；再按同哈希前缀查找同内容文件实现内容去重
    if dest.is_file()
        && let Ok(existing) = read_wallpaper_bytes(&dest)
        && sha256_bytes(&existing) == digest
    {
        return Ok(dest);
    }
    if let Ok(entries) = std::fs::read_dir(archive_dir) {
        for entry in entries.flatten() {
            let Ok(ft) = entry.file_type() else {
                continue;
            };
            if !ft.is_file() {
                continue;
            }
            let name = entry.file_name();
            if name.to_string_lossy().starts_with(&prefix_with_sep) {
                let candidate = entry.path();
                if let Ok(existing) = read_wallpaper_bytes(&candidate)
                    && sha256_bytes(&existing) == digest
                {
                    return Ok(candidate);
                }
            }
        }
    }

    write_file_atomic(&dest, &bytes)?;
    Ok(dest)
}

/// 清理 `archive_dir` 中不再被 `keep_paths` 引用的归档文件（仅删除 `archive_dir` 内的普通文件，绝不触碰目录外文件）。
pub fn prune_unreferenced_in(archive_dir: &Path, keep_paths: &[String]) {
    let Ok(canon_dir) = std::fs::canonicalize(archive_dir) else {
        return;
    };
    let keep_canon: HashSet<PathBuf> = keep_paths
        .iter()
        .filter_map(|p| std::fs::canonicalize(p).ok())
        .collect();
    let Ok(entries) = std::fs::read_dir(&canon_dir) else {
        return;
    };
    for entry in entries.flatten() {
        let Ok(ft) = entry.file_type() else {
            continue;
        };
        if !ft.is_file() {
            continue;
        }
        let path = entry.path();
        let Ok(canon_entry) = std::fs::canonicalize(&path) else {
            continue;
        };
        // 双重防护：确认文件父目录就是归档目录本身
        if canon_entry.parent() != Some(canon_dir.as_path()) {
            continue;
        }
        if !keep_canon.contains(&canon_entry)
            && let Err(e) = std::fs::remove_file(&path)
        {
            tracing::warn!(
                path = %path.display(),
                "failed to remove unreferenced archived privacy wallpaper: {e}"
            );
        }
    }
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

/// 将 `img` 按居中填满（cover）裁剪并缩放到 `dst_w × dst_h` 的紧密 RGBA8 缓冲。
fn resize_rgba_cover(img: &WallpaperImage, dst_w: u32, dst_h: u32) -> Option<Vec<u8>> {
    if dst_w == 0 || dst_h == 0 {
        return None;
    }
    let out_len = (dst_w as usize)
        .checked_mul(dst_h as usize)?
        .checked_mul(4)?;
    let expected_src_len = (img.width as usize)
        .checked_mul(img.height as usize)
        .and_then(|n| n.checked_mul(4));
    let (cx, cy, cw, ch) = cover_crop_rect(img.width, img.height, dst_w, dst_h);
    if cw == 0 || ch == 0 || expected_src_len != Some(img.rgba.len()) {
        return None;
    }

    if cx == 0 && cy == 0 && img.width == dst_w && img.height == dst_h {
        return Some(img.rgba.clone());
    }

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
    resized.ok().map(|()| buf)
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
    let Some(mut out) = resize_rgba_cover(img, dst_w, dst_h) else {
        return solid_black_bgra(out_len);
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

fn rgba_to_opaque_rgb(pixels: &[u8]) -> Vec<u8> {
    let mut rgb = Vec::with_capacity((pixels.len() / 4) * 3);
    for px in pixels.as_chunks::<4>().0 {
        let [r, g, b, a] = *px;
        if a == 255 {
            rgb.extend_from_slice(&[r, g, b]);
        } else {
            let a = u32::from(a);
            rgb.push(((u32::from(r) * a + 127) / 255) as u8);
            rgb.push(((u32::from(g) * a + 127) / 255) as u8);
            rgb.push(((u32::from(b) * a + 127) / 255) as u8);
        }
    }
    rgb
}

#[derive(Clone)]
struct CachedThumb {
    modified: Option<SystemTime>,
    len: u64,
    last_used: u64,
    width: u32,
    height: u32,
    data_url: String,
}

#[derive(Default)]
struct ThumbCache {
    tick: u64,
    entries: HashMap<PathBuf, CachedThumb>,
}

static THUMB_CACHE: LazyLock<Mutex<ThumbCache>> = LazyLock::new(Default::default);

fn load_for_thumbnail(path: &Path) -> Option<WallpaperImage> {
    match load(path) {
        Ok(img) => Some(img),
        Err(e) => {
            #[cfg(target_os = "macos")]
            if let Some(img) = super::macos::decode_via_appkit(path) {
                return Some(img);
            }
            tracing::debug!(
                path = %path.display(),
                "failed to decode privacy wallpaper thumbnail: {e:#}"
            );
            None
        }
    }
}

fn encode_thumbnail_data_url(img: &WallpaperImage) -> Option<String> {
    let rgba = resize_rgba_cover(img, THUMB_WIDTH, THUMB_HEIGHT)?;
    let rgb = rgba_to_opaque_rgb(&rgba);
    let mut jpeg = Vec::with_capacity(32 * 1024);
    let mut encoder =
        image::codecs::jpeg::JpegEncoder::new_with_quality(&mut jpeg, THUMB_JPEG_QUALITY);
    encoder
        .encode(
            &rgb,
            THUMB_WIDTH,
            THUMB_HEIGHT,
            image::ExtendedColorType::Rgb8,
        )
        .ok()?;
    let b64 = base64::engine::general_purpose::STANDARD.encode(&jpeg);
    Some(format!("data:image/jpeg;base64,{b64}"))
}

/// 生成或从内存 LRU 缓存返回壁纸的 `(orig_width, orig_height, "data:image/jpeg;base64,...")`（`480 × 300` cover 裁剪）。
///
/// 按 `(path, modified, file_len)` 自动失效，最多缓存 [`MAX_THUMB_CACHE_ENTRIES`] 项；
/// macOS 上对 `image` crate 不支持的格式（如 HEIC）自动回退 AppKit 解码。
pub fn thumbnail_entry(path: &Path) -> Option<(u32, u32, String)> {
    let meta = std::fs::metadata(path).ok()?;
    if !meta.is_file() || meta.len() > MAX_WALLPAPER_FILE_BYTES {
        return None;
    }
    let modified = meta.modified().ok();
    let len = meta.len();

    {
        let mut cache = THUMB_CACHE.lock().unwrap_or_else(|e| e.into_inner());
        let next_tick = cache.tick.wrapping_add(1);
        if let Some(entry) = cache.entries.get_mut(path)
            && entry.modified == modified
            && entry.len == len
        {
            entry.last_used = next_tick;
            let hit = (entry.width, entry.height, entry.data_url.clone());
            cache.tick = next_tick;
            return Some(hit);
        }
    }

    let img = load_for_thumbnail(path)?;
    let data_url = encode_thumbnail_data_url(&img)?;
    let result = (img.width, img.height, data_url.clone());

    {
        let mut cache = THUMB_CACHE.lock().unwrap_or_else(|e| e.into_inner());
        if !cache.entries.contains_key(path)
            && cache.entries.len() >= MAX_THUMB_CACHE_ENTRIES
            && let Some(oldest) = cache
                .entries
                .iter()
                .min_by_key(|(_, entry)| entry.last_used)
                .map(|(k, _)| k.clone())
        {
            cache.entries.remove(&oldest);
        }
        cache.tick = cache.tick.wrapping_add(1);
        let tick = cache.tick;
        cache.entries.insert(
            path.to_path_buf(),
            CachedThumb {
                modified,
                len,
                last_used: tick,
                width: img.width,
                height: img.height,
                data_url,
            },
        );
    }

    Some(result)
}

/// 从内存缩略图缓存中移除指定路径。
pub fn evict_thumbnail(path: &Path) {
    let mut cache = THUMB_CACHE.lock().unwrap_or_else(|e| e.into_inner());
    cache.entries.remove(path);
}

/// 仅保留 `keep_paths` 对应的缩略图缓存条目。
pub fn retain_thumbnails(keep_paths: &[String]) {
    let keep: HashSet<&Path> = keep_paths.iter().map(|s| Path::new(s.as_str())).collect();
    let mut cache = THUMB_CACHE.lock().unwrap_or_else(|e| e.into_inner());
    cache.entries.retain(|k, _| keep.contains(k.as_path()));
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

    fn write_solid_png(path: &Path, rgba: [u8; 4]) {
        let mut img = image::RgbaImage::new(2, 2);
        for px in img.pixels_mut() {
            *px = image::Rgba(rgba);
        }
        img.save(path).unwrap();
    }

    #[test]
    fn display_name_strips_archive_prefix_and_handles_cross_platform_paths() {
        assert_eq!(
            display_name(
                "/Users/wujie/Library/Application Support/app.airhand.client/privacy_wallpapers/8f3a1c90e4b12d07_wallpaper.png"
            ),
            "wallpaper.png"
        );
        assert_eq!(
            display_name(r"C:\Program Files\Airhand\privacy_wallpapers\0123456789abcdef_我的壁纸.jpg"),
            "我的壁纸.jpg"
        );
        // Non-archived path keeps original basename
        assert_eq!(
            display_name("/Users/wujie/Library/Application Support/app.airhand.client/privacy-wallpaper.png"),
            "privacy-wallpaper.png"
        );
        // Uppercase or wrong-length prefix is not stripped
        assert_eq!(display_name("/tmp/8F3A1C90E4B12D07_photo.png"), "8F3A1C90E4B12D07_photo.png");
        assert_eq!(display_name("/tmp/8f3a1c90_photo.png"), "8f3a1c90_photo.png");
        // Prefix with nothing after underscore is preserved as-is
        assert_eq!(display_name("/tmp/8f3a1c90e4b12d07_"), "8f3a1c90e4b12d07_");
    }

    #[test]
    fn archive_deduplicates_by_content_and_prune_only_touches_archive_dir() {
        let dir = TempDirGuard::new("archive");
        let external = dir.0.join("external");
        let archive = dir.0.join(ARCHIVE_DIR_NAME);
        std::fs::create_dir_all(&external).unwrap();

        let src_a = external.join("壁纸 A.png");
        let src_a_copy = external.join("renamed_copy.png");
        let src_b = external.join("other.png");
        write_solid_png(&src_a, [10, 20, 30, 255]);
        std::fs::copy(&src_a, &src_a_copy).unwrap();
        write_solid_png(&src_b, [200, 100, 50, 255]);

        // First archive copies and prefixes with <16hex>_
        let archived_a = archive_wallpaper_into(&src_a, &archive).unwrap();
        assert!(archived_a.is_file());
        assert!(is_in_archive_dir(&archived_a, &archive));
        assert_eq!(display_name(&archived_a.to_string_lossy()), "壁纸 A.png");
        // Original external file stays untouched
        assert!(src_a.is_file());

        // Same content under a different filename reuses the exact same archived file
        let archived_a_again = archive_wallpaper_into(&src_a_copy, &archive).unwrap();
        assert_eq!(archived_a_again, archived_a);

        // Archiving an already-archived file is a no-op without double-prefixing
        let archived_a_self = archive_wallpaper_into(&archived_a, &archive).unwrap();
        assert_eq!(archived_a_self, archived_a);
        assert_eq!(display_name(&archived_a_self.to_string_lossy()), "壁纸 A.png");

        // Different content produces a distinct archived file
        let archived_b = archive_wallpaper_into(&src_b, &archive).unwrap();
        assert_ne!(archived_a, archived_b);
        assert_eq!(display_name(&archived_b.to_string_lossy()), "other.png");

        // Corrupt image is rejected before writing anything to archive
        let corrupt = external.join("bad.png");
        std::fs::write(&corrupt, b"corrupt").unwrap();
        assert!(archive_wallpaper_into(&corrupt, &archive).is_err());

        // Prune keeping only archived_a deletes archived_b, preserves archived_a AND external files
        prune_unreferenced_in(&archive, &[archived_a.to_string_lossy().into_owned()]);
        assert!(archived_a.is_file());
        assert!(!archived_b.exists());
        assert!(src_a.is_file());
        assert!(src_b.is_file());

        // Prune with empty keep list removes remaining archived files, still preserving external files
        prune_unreferenced_in(&archive, &[]);
        assert!(!archived_a.exists());
        assert!(src_a.is_file());
        assert!(src_b.is_file());
    }

    fn write_png_sized(path: &Path, w: u32, h: u32, rgba: [u8; 4]) {
        let mut img = image::RgbaImage::new(w, h);
        for px in img.pixels_mut() {
            *px = image::Rgba(rgba);
        }
        img.save(path).unwrap();
    }

    #[test]
    fn thumbnail_entry_generates_cover_cropped_jpeg_and_hits_cache() {
        let dir = TempDirGuard::new("thumb");
        let path = dir.0.join("landscape.png");
        write_png_sized(&path, 640, 360, [30, 120, 210, 255]);

        let (w1, h1, url1) = thumbnail_entry(&path).expect("thumbnail should generate");
        assert_eq!((w1, h1), (640, 360));
        assert!(
            url1.starts_with("data:image/jpeg;base64,"),
            "unexpected data url prefix: {}",
            &url1[..url1.len().min(40)]
        );
        // Decode returned base64 JPEG and confirm exact 480x300 Retina thumbnail dimensions
        let b64 = url1.strip_prefix("data:image/jpeg;base64,").unwrap();
        let raw_jpeg = base64::engine::general_purpose::STANDARD
            .decode(b64)
            .expect("valid base64");
        let decoded = image::load_from_memory(&raw_jpeg).expect("valid jpeg");
        assert_eq!((decoded.width(), decoded.height()), (THUMB_WIDTH, THUMB_HEIGHT));

        // Second call hits cache and bumps last_used tick without changing output
        let tick_before = {
            let cache = THUMB_CACHE.lock().unwrap();
            cache.entries.get(&path).expect("entry cached").last_used
        };
        let (w2, h2, url2) = thumbnail_entry(&path).expect("cached thumbnail");
        let tick_after = {
            let cache = THUMB_CACHE.lock().unwrap();
            cache.entries.get(&path).expect("entry cached").last_used
        };
        assert_eq!((w2, h2), (640, 360));
        assert_eq!(url2, url1);
        assert!(tick_after > tick_before, "cache hit must refresh LRU tick");

        // Updating the file to a new size invalidates the cache entry
        write_png_sized(&path, 800, 600, [220, 50, 40, 255]);
        let (w3, h3, url3) = thumbnail_entry(&path).expect("regenerated thumbnail");
        assert_eq!((w3, h3), (800, 600));
        assert_ne!(url3, url1);

        // Cache stays strictly bounded to MAX_THUMB_CACHE_ENTRIES
        for i in 0..(MAX_THUMB_CACHE_ENTRIES + 4) {
            let p = dir.0.join(format!("extra-{i}.png"));
            write_png_sized(&p, 32, 20, [i as u8 * 10, 40, 80, 255]);
            assert!(thumbnail_entry(&p).is_some());
        }
        assert!(THUMB_CACHE.lock().unwrap().entries.len() <= MAX_THUMB_CACHE_ENTRIES);

        // Missing/corrupt file returns None safely
        assert!(thumbnail_entry(&dir.0.join("missing.png")).is_none());
        let bad = dir.0.join("bad.png");
        std::fs::write(&bad, b"not an image").unwrap();
        assert!(thumbnail_entry(&bad).is_none());
    }

    #[test]
    fn prepare_upload_temp_file_validates_and_cleans_up() {
        // Empty payload rejected
        assert!(prepare_upload_temp_file("empty.png", &[]).is_err());

        // Corrupt bytes rejected
        assert!(prepare_upload_temp_file("bad.png", b"not an image").is_err());

        // Oversized payload (> MAX_WALLPAPER_FILE_BYTES) rejected immediately
        let oversized = vec![0u8; (MAX_WALLPAPER_FILE_BYTES as usize) + 1];
        let err = prepare_upload_temp_file("huge.png", &oversized)
            .err()
            .expect("oversized upload must fail");
        assert!(
            format!("{err:#}").contains("too large"),
            "unexpected error: {err:#}"
        );

        // Valid PNG bytes with unsafe traversal name succeeds, sanitizes filename, and cleans up on drop
        let mut png_bytes = Vec::new();
        let img = image::RgbaImage::from_pixel(16, 10, image::Rgba([20, 40, 60, 255]));
        image::DynamicImage::ImageRgba8(img)
            .write_to(&mut Cursor::new(&mut png_bytes), image::ImageFormat::Png)
            .unwrap();
        let tmp = prepare_upload_temp_file("../../evil:photo?.png", &png_bytes).unwrap();
        let tmp_path = PathBuf::from(tmp.path_string());
        assert!(tmp_path.is_file());
        assert_eq!(
            tmp_path.file_name().and_then(|s| s.to_str()),
            Some("evil_photo_.png")
        );
        drop(tmp);
        assert!(!tmp_path.exists());
    }
}
