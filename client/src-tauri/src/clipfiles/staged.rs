//! 预暂存剪贴板文件（`stage_for_paste == true`）：先把文件落地到本机用户临时目录，
//! 再把真实本地路径写进系统剪贴板（Windows `CF_HDROP`、macOS `NSPasteboard` 文件 URL），
//! 全部就绪后才回 `Ready`，从而兼容微信等不支持虚拟流格式粘贴的桌面应用。

use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

#[cfg(any(windows, target_os = "macos"))]
use std::collections::HashSet;
#[cfg(any(windows, target_os = "macos"))]
use std::io::Write;
#[cfg(any(windows, target_os = "macos"))]
use airhand_proto::files::{FileError, FileKind};

const STAGE_SUBDIR: &str = "airhand-mcp-paste";
const STAGE_TTL: Duration = Duration::from_secs(30 * 60);
#[cfg(any(windows, target_os = "macos"))]
const MAX_STAGE_FILES: usize = 256;
#[cfg(any(windows, target_os = "macos"))]
const MAX_STAGE_BYTES: u64 = 256 * 1024 * 1024;
#[cfg(any(windows, target_os = "macos"))]
const MAX_STAGE_PATH_CHARS: usize = 240;

pub fn root_dir() -> PathBuf {
    std::env::temp_dir().join(STAGE_SUBDIR)
}

pub fn is_staged_path(p: &Path) -> bool {
    let root = root_dir();
    if p.starts_with(&root) {
        return true;
    }
    if let (Ok(cp), Ok(cr)) = (p.canonicalize(), root.canonicalize()) {
        return cp.starts_with(&cr);
    }
    false
}

pub fn sweep_expired() {
    let root = root_dir();
    let Ok(entries) = std::fs::read_dir(&root) else {
        return;
    };
    let now = SystemTime::now();
    for entry in entries.flatten() {
        let Ok(meta) = entry.metadata() else {
            continue;
        };
        if !meta.is_dir() {
            continue;
        }
        let expired = meta
            .modified()
            .ok()
            .and_then(|m| now.duration_since(m).ok())
            .is_some_and(|age| age > STAGE_TTL);
        if expired {
            let _ = std::fs::remove_dir_all(entry.path());
        }
    }
}

#[cfg(windows)]
pub fn apply_windows(source: std::sync::Arc<dyn super::Source>) {
    std::thread::Builder::new()
        .name("airhand-stage-paste".into())
        .spawn(move || {
            sweep_expired();
            if let Err(e) = stage_windows_inner(source.as_ref()) {
                tracing::warn!(key = source.key(), "staging clipboard files failed: {e}");
            }
            source.ready();
        })
        .unwrap_or_else(|e| {
            tracing::warn!("can't spawn stage-paste thread: {e}");
            source.ready();
            unreachable_handle()
        });
}

#[cfg(windows)]
fn unreachable_handle() -> std::thread::JoinHandle<()> {
    std::thread::spawn(|| {})
}

#[cfg(windows)]
fn stage_windows_inner(source: &dyn super::Source) -> Result<(), String> {
    let stage = root_dir().join(format!("{:016x}", source.key()));
    let _ = std::fs::remove_dir_all(&stage);
    std::fs::create_dir_all(&stage).map_err(|e| format!("create stage dir: {e}"))?;

    let mut plan = Vec::new();
    let mut taken = HashSet::new();
    for item in source.items() {
        let tree = match item.kind {
            FileKind::Dir => source
                .list(&item.path, true)
                .map_err(|e| format!("list {:?}: {e:?}", item.path))?,
            _ => Vec::new(),
        };
        super::local_names(&item, &tree, &mut taken, MAX_STAGE_PATH_CHARS, &mut plan);
    }
    if plan.is_empty() || plan.len() > MAX_STAGE_FILES {
        return Err("empty or oversized file list".into());
    }

    let mut total_bytes = 0u64;
    let mut buf = vec![0u8; 256 * 1024];
    for entry in &plan {
        let mut rel = stage.clone();
        for seg in &entry.local {
            rel.push(seg);
        }
        match entry.kind {
            FileKind::Dir => {
                std::fs::create_dir_all(&rel).map_err(|e| format!("mkdir: {e}"))?;
            }
            FileKind::File => {
                total_bytes = total_bytes.saturating_add(entry.size);
                if total_bytes > MAX_STAGE_BYTES {
                    let _ = std::fs::remove_dir_all(&stage);
                    return Err("staged files exceed 256 MiB limit".into());
                }
                if let Some(parent) = rel.parent() {
                    std::fs::create_dir_all(parent).map_err(|e| format!("mkdir parent: {e}"))?;
                }
                let mut out =
                    std::fs::File::create(&rel).map_err(|e| format!("create file: {e}"))?;
                let mut reader = source.open(entry.remote.clone(), entry.size, entry.mtime);
                loop {
                    let n = reader
                        .read(&mut buf)
                        .map_err(|e: FileError| format!("read remote file: {e:?}"))?;
                    if n == 0 {
                        break;
                    }
                    out.write_all(&buf[..n])
                        .map_err(|e| format!("write staged file: {e}"))?;
                }
                out.flush().map_err(|e| format!("flush: {e}"))?;
            }
            _ => {}
        }
    }

    // Collect top-level staged paths for CF_HDROP
    let mut top_paths = Vec::new();
    let mut seen_top = HashSet::new();
    for entry in &plan {
        if let Some(first) = entry.local.first()
            && seen_top.insert(first.clone())
        {
            top_paths.push(stage.join(first));
        }
    }
    write_cf_hdrop(&top_paths)
}

#[cfg(windows)]
fn write_cf_hdrop(paths: &[PathBuf]) -> Result<(), String> {
    use std::os::windows::ffi::OsStrExt;
    use windows::Win32::Foundation::{HANDLE, HWND};
    use windows::Win32::System::DataExchange::{
        CloseClipboard, EmptyClipboard, OpenClipboard, RegisterClipboardFormatW, SetClipboardData,
    };
    use windows::Win32::System::Memory::{GMEM_MOVEABLE, GMEM_ZEROINIT, GlobalAlloc, GlobalLock, GlobalUnlock};
    use windows::Win32::UI::Shell::DROPFILES;
    use windows::core::w;

    const CF_HDROP_FMT: u32 = 15;

    let mut wide: Vec<u16> = Vec::new();
    for p in paths {
        wide.extend(p.as_os_str().encode_wide());
        wide.push(0);
    }
    wide.push(0);

    let header_bytes = std::mem::size_of::<DROPFILES>();
    let total_bytes = header_bytes + wide.len() * 2;

    unsafe {
        let marker_fmt = RegisterClipboardFormatW(w!("Airhand Remote Files"));
        let mut opened = false;
        for _ in 0..10 {
            if OpenClipboard(Some(HWND::default())).is_ok() {
                opened = true;
                break;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        if !opened {
            return Err("clipboard busy".into());
        }
        let _ = EmptyClipboard();

        let hdrop = GlobalAlloc(GMEM_MOVEABLE | GMEM_ZEROINIT, total_bytes)
            .map_err(|e| {
                let _ = CloseClipboard();
                format!("GlobalAlloc: {e}")
            })?;
        let ptr = GlobalLock(hdrop);
        if ptr.is_null() {
            let _ = CloseClipboard();
            return Err("GlobalLock failed".into());
        }
        let df = ptr as *mut DROPFILES;
        (*df).pFiles = header_bytes as u32;
        (*df).fWide = windows::core::BOOL(1);
        std::ptr::copy_nonoverlapping(
            wide.as_ptr(),
            (ptr as *mut u8).add(header_bytes).cast::<u16>(),
            wide.len(),
        );
        let _ = GlobalUnlock(hdrop);
        if SetClipboardData(CF_HDROP_FMT, Some(HANDLE(hdrop.0))).is_err() {
            let _ = CloseClipboard();
            return Err("SetClipboardData CF_HDROP failed".into());
        }

        if marker_fmt != 0
            && let Ok(hmark) = GlobalAlloc(GMEM_MOVEABLE | GMEM_ZEROINIT, 4)
        {
            let _ = SetClipboardData(marker_fmt, Some(HANDLE(hmark.0)));
        }

        let _ = CloseClipboard();
    }
    Ok(())
}

#[cfg(target_os = "macos")]
pub fn apply_macos(offer: airhand_link::files::RemoteOffer) {
    let _ = std::thread::Builder::new()
        .name("airhand-stage-paste".into())
        .spawn(move || {
            sweep_expired();
            if let Err(e) = stage_macos_inner(&offer) {
                tracing::warn!(clip = offer.clip(), "staging pasteboard files failed: {e}");
            }
            offer.ready();
        });
}

#[cfg(target_os = "macos")]
fn stage_macos_inner(offer: &airhand_link::files::RemoteOffer) -> Result<(), String> {
    use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
    use objc2_app_kit::NSPasteboard;
    use objc2_foundation::{NSArray, NSObject, NSURL};
    use objc2::rc::Retained;

    let stage = root_dir().join(format!("{:016x}", offer.key()));
    let _ = std::fs::remove_dir_all(&stage);
    std::fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(&stage)
        .map_err(|e| format!("create stage dir: {e}"))?;

    let mut plan = Vec::new();
    let mut taken = HashSet::new();
    for item in offer.items() {
        let tree = match item.kind {
            FileKind::Dir => offer
                .list_blocking(&item.path, true)
                .map_err(|e| format!("list {:?}: {e:?}", item.path))?,
            _ => Vec::new(),
        };
        super::local_names(item, &tree, &mut taken, MAX_STAGE_PATH_CHARS, &mut plan);
    }
    if plan.is_empty() || plan.len() > MAX_STAGE_FILES {
        return Err("empty or oversized file list".into());
    }

    let mut total_bytes = 0u64;
    let mut buf = vec![0u8; 256 * 1024];
    for entry in &plan {
        let mut rel = stage.clone();
        for seg in &entry.local {
            rel.push(seg);
        }
        match entry.kind {
            FileKind::Dir => {
                std::fs::DirBuilder::new()
                    .recursive(true)
                    .mode(0o700)
                    .create(&rel)
                    .map_err(|e| format!("mkdir: {e}"))?;
            }
            FileKind::File => {
                total_bytes = total_bytes.saturating_add(entry.size);
                if total_bytes > MAX_STAGE_BYTES {
                    let _ = std::fs::remove_dir_all(&stage);
                    return Err("staged files exceed 256 MiB limit".into());
                }
                if let Some(parent) = rel.parent() {
                    std::fs::DirBuilder::new()
                        .recursive(true)
                        .mode(0o700)
                        .create(parent)
                        .map_err(|e| format!("mkdir parent: {e}"))?;
                }
                let mut out = std::fs::OpenOptions::new()
                    .write(true)
                    .create_new(true)
                    .mode(0o600)
                    .open(&rel)
                    .map_err(|e| format!("create file: {e}"))?;
                let mut reader = offer.open(entry.remote.clone(), entry.size, entry.mtime);
                loop {
                    let n = reader
                        .read_blocking(&mut buf)
                        .map_err(|e: FileError| format!("read remote file: {e:?}"))?;
                    if n == 0 {
                        break;
                    }
                    out.write_all(&buf[..n])
                        .map_err(|e| format!("write staged file: {e}"))?;
                }
                out.flush().map_err(|e| format!("flush: {e}"))?;
            }
            _ => {}
        }
    }

    let mut urls: Vec<Retained<NSObject>> = Vec::new();
    let mut seen_top = HashSet::new();
    for entry in &plan {
        if let Some(first) = entry.local.first()
            && seen_top.insert(first.clone())
            && let Some(url) = NSURL::from_file_path(stage.join(first))
        {
            urls.push(Retained::into_super(url));
        }
    }
    if urls.is_empty() {
        return Err("no file URLs produced".into());
    }
    objc2::rc::autoreleasepool(|_| unsafe {
        let pb = NSPasteboard::generalPasteboard();
        let _: isize = objc2::msg_send![&pb, clearContents];
        let arr = NSArray::from_retained_slice(&urls);
        let ok: bool = objc2::msg_send![&pb, writeObjects: &*arr];
        if !ok {
            return Err("NSPasteboard writeObjects returned false".into());
        }
        Ok(())
    })
}
