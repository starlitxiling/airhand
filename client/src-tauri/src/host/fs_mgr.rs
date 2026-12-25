//! 独立双栏远程文件管理器后端（免剪贴板、免亮屏）：
//! 提供常用根目录发现、目录分页/排序列举、新建目录、原子重命名替换、安全删除（不递归跟随目录符号链接）与分块读写。
//! 上传默认由控制端先写入同目录隐藏暂存文件 `.airhand-upload-<name>.<nonce>.part`，完整确认后再原子重命名覆盖目标文件；
//! [`FsManager`] 会追踪本会话创建的暂存文件，在会话异常断开（`Drop`）时自动清理残留 `.part` 文件，确保原目标文件零损坏。

use std::collections::HashMap;
use std::fs::{self, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
#[cfg(unix)]
use std::sync::OnceLock;
use std::time::UNIX_EPOCH;

use airhand_proto::tools::{FS_CHUNK, FS_MAX_DIR_ITEMS, FsCtrlMsg, FsHostMsg, FsItem, FsRoot};

const UPLOAD_PART_PREFIX: &str = ".airhand-upload-";
const UPLOAD_PART_SUFFIX: &str = ".part";
const RESERVED_STAGING_ERR: &str = "reserved upload staging filename";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct StagingEntry {
    #[cfg(unix)]
    dev: u64,
    #[cfg(unix)]
    ino: u64,
    #[cfg(windows)]
    vol_serial: u32,
    #[cfg(windows)]
    file_index_high: u32,
    #[cfg(windows)]
    file_index_low: u32,
}

#[cfg(windows)]
fn windows_file_id_from_handle(file: &fs::File) -> Option<(u32, u32, u32)> {
    use std::os::windows::io::AsRawHandle;
    use windows::Win32::Foundation::HANDLE;
    use windows::Win32::Storage::FileSystem::{
        BY_HANDLE_FILE_INFORMATION, FILE_ATTRIBUTE_DIRECTORY, FILE_ATTRIBUTE_REPARSE_POINT,
        GetFileInformationByHandle,
    };

    let mut info = BY_HANDLE_FILE_INFORMATION::default();
    let ok = unsafe { GetFileInformationByHandle(HANDLE(file.as_raw_handle()), &mut info).is_ok() };
    if !ok {
        return None;
    }
    if (info.dwFileAttributes & (FILE_ATTRIBUTE_DIRECTORY.0 | FILE_ATTRIBUTE_REPARSE_POINT.0)) != 0
    {
        return None;
    }
    Some((
        info.dwVolumeSerialNumber,
        info.nFileIndexHigh,
        info.nFileIndexLow,
    ))
}

impl StagingEntry {
    fn from_file(file: &fs::File) -> std::io::Result<Self> {
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            let meta = file.metadata()?;
            if !meta.file_type().is_file() {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidInput,
                    "staging path is not a regular file",
                ));
            }
            Ok(Self {
                dev: meta.dev(),
                ino: meta.ino(),
            })
        }
        #[cfg(windows)]
        {
            let (vol_serial, file_index_high, file_index_low) =
                windows_file_id_from_handle(file).ok_or_else(|| {
                    std::io::Error::new(
                        std::io::ErrorKind::InvalidInput,
                        "unable to verify Windows staging file identity",
                    )
                })?;
            Ok(Self {
                vol_serial,
                file_index_high,
                file_index_low,
            })
        }
        #[cfg(not(any(unix, windows)))]
        {
            let meta = file.metadata()?;
            if !meta.file_type().is_file() {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidInput,
                    "staging path is not a regular file",
                ));
            }
            Ok(Self {})
        }
    }

    fn matches_file(&self, file: &fs::File) -> bool {
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            file.metadata().is_ok_and(|meta| {
                meta.file_type().is_file() && meta.dev() == self.dev && meta.ino() == self.ino
            })
        }
        #[cfg(windows)]
        {
            windows_file_id_from_handle(file)
                == Some((self.vol_serial, self.file_index_high, self.file_index_low))
        }
        #[cfg(not(any(unix, windows)))]
        {
            file.metadata().is_ok_and(|meta| meta.file_type().is_file())
        }
    }

    fn matches_path(&self, path: &Path) -> bool {
        let Ok(meta) = fs::symlink_metadata(path) else {
            return false;
        };
        if !meta.file_type().is_file() {
            return false;
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            meta.dev() == self.dev && meta.ino() == self.ino
        }
        #[cfg(windows)]
        {
            fs::File::open(path).is_ok_and(|file| self.matches_file(&file))
        }
        #[cfg(not(any(unix, windows)))]
        {
            true
        }
    }
}

#[cfg(unix)]
fn default_unix_file_mode() -> u32 {
    static DEFAULT_MODE: OnceLock<u32> = OnceLock::new();
    *DEFAULT_MODE.get_or_init(|| {
        use std::os::unix::fs::PermissionsExt;
        let base = std::env::temp_dir();
        let pid = std::process::id();
        let nanos = std::time::SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        for attempt in 0u32..8 {
            let probe = base.join(format!(".airhand-mode-probe-{pid}-{nanos}-{attempt}"));
            match OpenOptions::new().write(true).create_new(true).open(&probe) {
                Ok(file) => {
                    let mode = file
                        .metadata()
                        .map(|m| m.permissions().mode() & 0o666)
                        .unwrap_or(0o644);
                    drop(file);
                    let _ = fs::remove_file(&probe);
                    return if mode == 0 { 0o644 } else { mode };
                }
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(_) => break,
            }
        }
        0o644
    })
}

fn is_upload_part_name(name: &str) -> bool {
    name.starts_with(UPLOAD_PART_PREFIX)
        && name.ends_with(UPLOAD_PART_SUFFIX)
        && name.len() > UPLOAD_PART_PREFIX.len() + UPLOAD_PART_SUFFIX.len()
}

fn is_upload_part_path(path: &Path) -> bool {
    path.file_name()
        .and_then(|n| n.to_str())
        .is_some_and(is_upload_part_name)
}

/// 会话级远程文件管理器：追踪本会话写入的 `.airhand-upload-*.part` 暂存文件，
/// 在会话意外断开（`Drop`）时自动清扫所有未提交的半成品，确保原有目标文件完整无损。
#[derive(Debug, Default)]
pub struct FsManager {
    staging_parts: Mutex<HashMap<PathBuf, StagingEntry>>,
}

impl FsManager {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn execute(&self, msg: FsCtrlMsg, read_only: bool) -> FsHostMsg {
        execute_inner(msg, read_only, Some(&self.staging_parts))
    }

    fn cleanup_staging(&self) {
        let entries: Vec<(PathBuf, StagingEntry)> = match self.staging_parts.lock() {
            Ok(mut map) => map.drain().collect(),
            Err(poisoned) => poisoned.into_inner().drain().collect(),
        };
        for (path, entry) in entries {
            remove_staging_part(&path, &entry);
        }
    }

    #[cfg(test)]
    fn tracked_staging_count(&self) -> usize {
        self.staging_parts
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .len()
    }
}

impl Drop for FsManager {
    fn drop(&mut self) {
        self.cleanup_staging();
    }
}

fn remove_staging_part(path: &Path, entry: &StagingEntry) {
    if !is_upload_part_path(path) || is_protected_root(path) {
        return;
    }
    if entry.matches_path(path) {
        let _ = fs::remove_file(path);
    }
}

fn track_staging_path(
    staging: Option<&Mutex<HashMap<PathBuf, StagingEntry>>>,
    path: &Path,
    entry: StagingEntry,
) {
    if let Some(map) = staging
        && is_upload_part_path(path)
    {
        map.lock()
            .unwrap_or_else(|p| p.into_inner())
            .insert(path.to_path_buf(), entry);
    }
}

fn lookup_staging_path(
    staging: Option<&Mutex<HashMap<PathBuf, StagingEntry>>>,
    path: &Path,
) -> Option<StagingEntry> {
    staging.and_then(|map| {
        map.lock()
            .unwrap_or_else(|p| p.into_inner())
            .get(path)
            .copied()
    })
}

fn untrack_staging_path(staging: Option<&Mutex<HashMap<PathBuf, StagingEntry>>>, path: &Path) {
    if let Some(map) = staging {
        map.lock().unwrap_or_else(|p| p.into_inner()).remove(path);
    }
}

fn home_dir() -> Option<PathBuf> {
    #[cfg(not(windows))]
    {
        dirs::home_dir()
    }
    #[cfg(windows)]
    {
        std::env::var_os("USERPROFILE")
            .map(PathBuf::from)
            .filter(|p| p.is_dir())
            .or_else(|| {
                // 若在无 USERPROFILE 的服务上下文中运行，自动定位 C:\Users 下最近的真实用户目录
                let users = Path::new(r"C:\Users");
                let mut best: Option<(std::time::SystemTime, PathBuf)> = None;
                if let Ok(rd) = fs::read_dir(users) {
                    for entry in rd.flatten() {
                        let name = entry.file_name();
                        let s = name.to_string_lossy();
                        if matches!(
                            s.as_ref(),
                            "Public" | "Default" | "Default User" | "All Users"
                        ) {
                            continue;
                        }
                        let path = entry.path();
                        if path.join("Desktop").is_dir() {
                            let mt = entry
                                .metadata()
                                .and_then(|m| m.modified())
                                .unwrap_or(UNIX_EPOCH);
                            if best.as_ref().is_none_or(|(b, _)| mt > *b) {
                                best = Some((mt, path));
                            }
                        }
                    }
                }
                best.map(|(_, p)| p)
            })
    }
}

fn is_protected_root(path: &Path) -> bool {
    path.parent().is_none() || path.as_os_str().is_empty()
}

#[cfg(test)]
pub fn execute(msg: FsCtrlMsg, read_only: bool) -> FsHostMsg {
    execute_inner(msg, read_only, None)
}

fn execute_inner(
    msg: FsCtrlMsg,
    read_only: bool,
    staging: Option<&Mutex<HashMap<PathBuf, StagingEntry>>>,
) -> FsHostMsg {
    match msg {
        FsCtrlMsg::ListRoots { req_id } => list_roots(req_id),
        FsCtrlMsg::ListDir { req_id, path } => list_dir(req_id, &path),
        FsCtrlMsg::ReadChunk {
            req_id,
            path,
            offset,
            len,
        } => read_chunk(req_id, &path, offset, len),
        FsCtrlMsg::Mkdir { req_id, path } => {
            if read_only {
                return deny_read_only(req_id);
            }
            if is_upload_part_path(Path::new(&path)) {
                return FsHostMsg::OpResult {
                    req_id,
                    ok: false,
                    error: Some(RESERVED_STAGING_ERR.into()),
                };
            }
            match fs::create_dir_all(&path) {
                Ok(()) => FsHostMsg::OpResult {
                    req_id,
                    ok: true,
                    error: None,
                },
                Err(e) => FsHostMsg::OpResult {
                    req_id,
                    ok: false,
                    error: Some(e.to_string()),
                },
            }
        }
        FsCtrlMsg::Rename { req_id, from, to } => {
            if read_only {
                return deny_read_only(req_id);
            }
            rename_entry(req_id, Path::new(&from), Path::new(&to), staging)
        }
        FsCtrlMsg::Delete { req_id, path } => {
            if read_only {
                return deny_read_only(req_id);
            }
            let p = Path::new(&path);
            if is_upload_part_path(p) && staging.is_some() {
                let Some(entry) = lookup_staging_path(staging, p) else {
                    return FsHostMsg::OpResult {
                        req_id,
                        ok: false,
                        error: Some("untracked or mismatched upload staging file".into()),
                    };
                };
                if !entry.matches_path(p) {
                    return FsHostMsg::OpResult {
                        req_id,
                        ok: false,
                        error: Some("untracked or mismatched upload staging file".into()),
                    };
                }
                return match fs::remove_file(p) {
                    Ok(()) => {
                        untrack_staging_path(staging, p);
                        FsHostMsg::OpResult {
                            req_id,
                            ok: true,
                            error: None,
                        }
                    }
                    Err(e) => {
                        if e.kind() == std::io::ErrorKind::NotFound {
                            untrack_staging_path(staging, p);
                        }
                        FsHostMsg::OpResult {
                            req_id,
                            ok: false,
                            error: Some(e.to_string()),
                        }
                    }
                };
            }
            let reply = delete_entry(req_id, p);
            if matches!(reply, FsHostMsg::OpResult { ok: true, .. }) || !p.exists() {
                untrack_staging_path(staging, p);
            }
            reply
        }
        FsCtrlMsg::WriteChunk {
            req_id,
            path,
            offset,
            truncate,
            data,
        } => {
            if read_only {
                return deny_read_only(req_id);
            }
            write_chunk(req_id, Path::new(&path), offset, truncate, &data, staging)
        }
    }
}

fn is_same_entry(
    from: &Path,
    from_meta: &fs::Metadata,
    to: &Path,
    to_meta: &fs::Metadata,
) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let _ = (from, to);
        from_meta.dev() == to_meta.dev() && from_meta.ino() == to_meta.ino()
    }
    #[cfg(windows)]
    {
        let _ = (from_meta, to_meta);
        fs::canonicalize(from)
            .ok()
            .zip(fs::canonicalize(to).ok())
            .is_some_and(|(a, b)| a == b)
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = (from, from_meta, to, to_meta);
        false
    }
}

#[cfg(windows)]
fn get_file_attributes_windows(path: &Path) -> Option<u32> {
    use std::os::windows::ffi::OsStrExt;
    use windows::Win32::Storage::FileSystem::{GetFileAttributesW, INVALID_FILE_ATTRIBUTES};
    use windows::core::PCWSTR;

    let wide: Vec<u16> = path
        .as_os_str()
        .encode_wide()
        .chain(std::iter::once(0))
        .collect();
    let attrs = unsafe { GetFileAttributesW(PCWSTR(wide.as_ptr())) };
    if attrs == INVALID_FILE_ATTRIBUTES {
        None
    } else {
        Some(attrs)
    }
}

#[cfg(windows)]
fn set_file_attributes_windows(path: &Path, attrs: u32) -> std::io::Result<()> {
    use std::os::windows::ffi::OsStrExt;
    use windows::Win32::Storage::FileSystem::{
        FILE_ATTRIBUTE_NORMAL, FILE_FLAGS_AND_ATTRIBUTES, SetFileAttributesW,
    };
    use windows::core::PCWSTR;

    let wide: Vec<u16> = path
        .as_os_str()
        .encode_wide()
        .chain(std::iter::once(0))
        .collect();
    let next = if attrs == 0 {
        FILE_ATTRIBUTE_NORMAL
    } else {
        FILE_FLAGS_AND_ATTRIBUTES(attrs)
    };
    unsafe { SetFileAttributesW(PCWSTR(wide.as_ptr()), next) }
        .map_err(|_| std::io::Error::last_os_error())
}

#[cfg(windows)]
fn clear_hidden_attribute_windows(path: &Path) -> std::io::Result<()> {
    use windows::Win32::Storage::FileSystem::FILE_ATTRIBUTE_HIDDEN;

    let attrs = get_file_attributes_windows(path).ok_or_else(std::io::Error::last_os_error)?;
    if (attrs & FILE_ATTRIBUTE_HIDDEN.0) == 0 {
        return Ok(());
    }
    set_file_attributes_windows(path, attrs & !FILE_ATTRIBUTE_HIDDEN.0)
}

/// 跨平台原子重命名替换：
/// * Unix：`std::fs::rename` 对应 POSIX `rename(2)`，同目录内原子覆盖已有常规文件；
/// * Windows：Rust `std::fs::rename` 底层使用 `FileRenameInfoEx (REPLACE_IF_EXISTS | POSIX_SEMANTICS)`
///   回退 `MoveFileExW (MOVEFILE_REPLACE_EXISTING)`；若目标常规文件带有只读属性导致 `PermissionDenied`，
///   则临时清除只读位再原子替换，若仍失败（如文件正被占用）则立即还原只读位，确保原文件完好无损。
fn atomic_replace_path(
    from: &Path,
    to: &Path,
    #[cfg_attr(not(windows), allow(unused_variables))] from_is_non_dir: bool,
) -> std::io::Result<()> {
    match fs::rename(from, to) {
        Ok(()) => Ok(()),
        #[cfg(windows)]
        Err(e) if from_is_non_dir && e.kind() == std::io::ErrorKind::PermissionDenied => {
            if let Ok(to_meta) = fs::symlink_metadata(to)
                && to_meta.file_type().is_file()
                && to_meta.permissions().readonly()
            {
                let mut writable = to_meta.permissions();
                writable.set_readonly(false);
                if fs::set_permissions(to, writable).is_ok() {
                    match fs::rename(from, to) {
                        Ok(()) => return Ok(()),
                        Err(retry_err) => {
                            let mut restored = to_meta.permissions();
                            restored.set_readonly(true);
                            let _ = fs::set_permissions(to, restored);
                            return Err(retry_err);
                        }
                    }
                }
            }
            Err(e)
        }
        Err(e) => Err(e),
    }
}

fn rename_entry(
    req_id: u32,
    from: &Path,
    to: &Path,
    staging: Option<&Mutex<HashMap<PathBuf, StagingEntry>>>,
) -> FsHostMsg {
    if is_protected_root(from) || is_protected_root(to) {
        return FsHostMsg::OpResult {
            req_id,
            ok: false,
            error: Some("refusing to rename filesystem root".into()),
        };
    }
    if is_upload_part_path(to) {
        return FsHostMsg::OpResult {
            req_id,
            ok: false,
            error: Some(RESERVED_STAGING_ERR.into()),
        };
    }
    let from_is_staging_part = is_upload_part_path(from);
    let staged_entry = if from_is_staging_part && staging.is_some() {
        let Some(entry) = lookup_staging_path(staging, from) else {
            return FsHostMsg::OpResult {
                req_id,
                ok: false,
                error: Some("untracked or mismatched upload staging file".into()),
            };
        };
        if !entry.matches_path(from) {
            return FsHostMsg::OpResult {
                req_id,
                ok: false,
                error: Some("untracked or mismatched upload staging file".into()),
            };
        }
        Some(entry)
    } else {
        None
    };

    let from_meta = match fs::symlink_metadata(from) {
        Ok(m) => m,
        Err(e) => {
            return FsHostMsg::OpResult {
                req_id,
                ok: false,
                error: Some(e.to_string()),
            };
        }
    };
    if from == to {
        return FsHostMsg::OpResult {
            req_id,
            ok: true,
            error: None,
        };
    }

    let from_is_dir = !from_meta.file_type().is_symlink() && from_meta.is_dir();
    let to_meta_res = fs::symlink_metadata(to);
    if let Ok(ref to_meta) = to_meta_res {
        let to_is_dir = !to_meta.file_type().is_symlink() && to_meta.is_dir();
        if to_is_dir && !is_same_entry(from, &from_meta, to, to_meta) {
            let reason = if from_is_dir {
                "refusing to overwrite existing directory"
            } else {
                "refusing to overwrite existing directory with a file"
            };
            return FsHostMsg::OpResult {
                req_id,
                ok: false,
                error: Some(reason.into()),
            };
        }
    }

    #[cfg(unix)]
    if from_is_staging_part && from_meta.file_type().is_file() {
        use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
        let target_mode = match &to_meta_res {
            Ok(to_meta) if to_meta.file_type().is_file() => {
                Some(to_meta.permissions().mode() & 0o777)
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Some(default_unix_file_mode()),
            _ => None,
        };
        if let Some(mode) = target_mode {
            let from_file = match OpenOptions::new()
                .read(true)
                .custom_flags(libc::O_NOFOLLOW)
                .open(from)
            {
                Ok(f) => f,
                Err(e) => {
                    return FsHostMsg::OpResult {
                        req_id,
                        ok: false,
                        error: Some(e.to_string()),
                    };
                }
            };
            if let Some(entry) = staged_entry
                && !entry.matches_file(&from_file)
            {
                return FsHostMsg::OpResult {
                    req_id,
                    ok: false,
                    error: Some("untracked or mismatched upload staging file".into()),
                };
            }
            if let Err(e) = from_file.set_permissions(fs::Permissions::from_mode(mode)) {
                return FsHostMsg::OpResult {
                    req_id,
                    ok: false,
                    error: Some(e.to_string()),
                };
            }
        }
    }

    #[cfg(not(unix))]
    let _ = staged_entry;

    #[cfg(windows)]
    enum WinCommitAttr {
        None,
        Restore(u32),
        ClearHidden,
    }
    #[cfg(windows)]
    let win_commit_attr = if from_is_staging_part {
        match &to_meta_res {
            Ok(to_meta) if to_meta.file_type().is_file() => match get_file_attributes_windows(to) {
                Some(attrs) => WinCommitAttr::Restore(attrs),
                None => {
                    return FsHostMsg::OpResult {
                        req_id,
                        ok: false,
                        error: Some(std::io::Error::last_os_error().to_string()),
                    };
                }
            },
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => WinCommitAttr::ClearHidden,
            _ => WinCommitAttr::None,
        }
    } else {
        WinCommitAttr::None
    };

    let rename_res = if from_is_staging_part {
        atomic_replace_path(from, to, !from_is_dir)
    } else {
        fs::rename(from, to)
    };

    match rename_res {
        Ok(()) => {
            untrack_staging_path(staging, from);
            #[cfg(windows)]
            {
                let attr_res = match win_commit_attr {
                    WinCommitAttr::Restore(attrs) => set_file_attributes_windows(to, attrs),
                    WinCommitAttr::ClearHidden => clear_hidden_attribute_windows(to),
                    WinCommitAttr::None => Ok(()),
                };
                if let Err(e) = attr_res {
                    return FsHostMsg::OpResult {
                        req_id,
                        ok: false,
                        error: Some(e.to_string()),
                    };
                }
            }
            FsHostMsg::OpResult {
                req_id,
                ok: true,
                error: None,
            }
        }
        Err(e) => FsHostMsg::OpResult {
            req_id,
            ok: false,
            error: Some(e.to_string()),
        },
    }
}

fn deny_read_only(req_id: u32) -> FsHostMsg {
    FsHostMsg::OpResult {
        req_id,
        ok: false,
        error: Some("session is in view-only / read-only mode".into()),
    }
}

fn list_roots(req_id: u32) -> FsHostMsg {
    let sep = std::path::MAIN_SEPARATOR.to_string();
    let mut roots = Vec::new();
    let home = home_dir().unwrap_or_else(|| PathBuf::from(&sep));
    let home_str = home.to_string_lossy().into_owned();

    if home.is_dir() {
        roots.push(FsRoot {
            name: "Home".into(),
            path: home_str.clone(),
            kind: "home".into(),
        });
        for (label, sub, kind) in [
            ("Desktop", "Desktop", "desktop"),
            ("Downloads", "Downloads", "downloads"),
            ("Documents", "Documents", "documents"),
        ] {
            let p = home.join(sub);
            if p.is_dir() {
                roots.push(FsRoot {
                    name: label.into(),
                    path: p.to_string_lossy().into_owned(),
                    kind: kind.into(),
                });
            }
        }
    }

    #[cfg(not(windows))]
    {
        roots.push(FsRoot {
            name: "/".into(),
            path: "/".into(),
            kind: "drive".into(),
        });
    }
    #[cfg(windows)]
    {
        for letter in b'A'..=b'Z' {
            let drive = format!("{}:\\", letter as char);
            if Path::new(&drive).is_dir() {
                roots.push(FsRoot {
                    name: format!("{}:", letter as char),
                    path: drive,
                    kind: "drive".into(),
                });
            }
        }
    }

    FsHostMsg::Roots {
        req_id,
        roots,
        home: home_str,
        sep,
        error: None,
    }
}

fn list_dir(req_id: u32, raw_path: &str) -> FsHostMsg {
    let target = if raw_path.trim().is_empty() {
        home_dir().unwrap_or_else(|| PathBuf::from(std::path::MAIN_SEPARATOR_STR))
    } else {
        PathBuf::from(raw_path)
    };
    let canonical = fs::canonicalize(&target).unwrap_or_else(|_| target.clone());
    let parent = canonical
        .parent()
        .filter(|p| !p.as_os_str().is_empty() && *p != canonical)
        .map(|p| p.to_string_lossy().into_owned());
    let path_str = canonical.to_string_lossy().into_owned();

    let rd = match fs::read_dir(&canonical) {
        Ok(rd) => rd,
        Err(e) => {
            return FsHostMsg::Dir {
                req_id,
                path: path_str,
                parent,
                items: Vec::new(),
                error: Some(e.to_string()),
            };
        }
    };

    let mut items = Vec::new();
    for entry in rd.flatten() {
        if items.len() >= FS_MAX_DIR_ITEMS {
            break;
        }
        let name = entry.file_name().to_string_lossy().into_owned();
        if name.is_empty() || is_upload_part_name(&name) {
            continue;
        }
        let entry_path = entry.path();
        let sym_meta = fs::symlink_metadata(&entry_path);
        let is_symlink = sym_meta
            .as_ref()
            .is_ok_and(|m| m.file_type().is_symlink());
        let meta = fs::metadata(&entry_path).or(sym_meta);
        let (is_dir, size, mtime_ms) = match meta {
            Ok(m) => {
                let mtime = m
                    .modified()
                    .ok()
                    .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
                    .map(|d| d.as_millis() as u64);
                (m.is_dir(), if m.is_dir() { 0 } else { m.len() }, mtime)
            }
            Err(_) => (false, 0, None),
        };
        items.push(FsItem {
            name,
            path: entry_path.to_string_lossy().into_owned(),
            is_dir,
            is_symlink,
            size,
            mtime_ms,
        });
    }

    items.sort_by(|a, b| {
        b.is_dir
            .cmp(&a.is_dir)
            .then_with(|| a.name.to_lowercase().cmp(&b.name.to_lowercase()))
    });

    FsHostMsg::Dir {
        req_id,
        path: path_str,
        parent,
        items,
        error: None,
    }
}

fn delete_entry(req_id: u32, path: &Path) -> FsHostMsg {
    if is_protected_root(path) {
        return FsHostMsg::OpResult {
            req_id,
            ok: false,
            error: Some("refusing to delete filesystem root".into()),
        };
    }
    let meta = match fs::symlink_metadata(path) {
        Ok(m) => m,
        Err(e) => {
            return FsHostMsg::OpResult {
                req_id,
                ok: false,
                error: Some(e.to_string()),
            };
        }
    };
    // 符号链接（哪怕指向目录）一律用 remove_file 删除链接本身，绝不跟随递归删除目标目录
    let res = if meta.file_type().is_symlink() || !meta.is_dir() {
        fs::remove_file(path)
    } else {
        fs::remove_dir_all(path)
    };
    match res {
        Ok(()) => FsHostMsg::OpResult {
            req_id,
            ok: true,
            error: None,
        },
        Err(e) => FsHostMsg::OpResult {
            req_id,
            ok: false,
            error: Some(e.to_string()),
        },
    }
}

fn read_chunk(req_id: u32, path: &str, offset: u64, len: u32) -> FsHostMsg {
    let mut file = match fs::File::open(path) {
        Ok(f) => f,
        Err(e) => {
            return FsHostMsg::ReadResult {
                req_id,
                data: Vec::new(),
                eof: true,
                total_size: 0,
                error: Some(e.to_string()),
            };
        }
    };
    let total_size = file.metadata().map(|m| m.len()).unwrap_or(0);
    if let Err(e) = file.seek(SeekFrom::Start(offset)) {
        return FsHostMsg::ReadResult {
            req_id,
            data: Vec::new(),
            eof: true,
            total_size,
            error: Some(e.to_string()),
        };
    }
    let cap = len.clamp(1, FS_CHUNK as u32) as usize;
    let mut buf = vec![0u8; cap];
    let mut read_total = 0;
    while read_total < cap {
        match file.read(&mut buf[read_total..]) {
            Ok(0) => break,
            Ok(n) => read_total += n,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(e) => {
                return FsHostMsg::ReadResult {
                    req_id,
                    data: Vec::new(),
                    eof: true,
                    total_size,
                    error: Some(e.to_string()),
                };
            }
        }
    }
    buf.truncate(read_total);
    let eof = read_total == 0 || offset.saturating_add(read_total as u64) >= total_size;
    FsHostMsg::ReadResult {
        req_id,
        data: buf,
        eof,
        total_size,
        error: None,
    }
}

fn write_chunk(
    req_id: u32,
    path: &Path,
    offset: u64,
    truncate: bool,
    data: &[u8],
    staging: Option<&Mutex<HashMap<PathBuf, StagingEntry>>>,
) -> FsHostMsg {
    if data.len() > FS_CHUNK * 2 {
        return FsHostMsg::OpResult {
            req_id,
            ok: false,
            error: Some("write chunk exceeds maximum allowed size".into()),
        };
    }
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
        && !parent.exists()
        && let Err(e) = fs::create_dir_all(parent)
    {
        return FsHostMsg::OpResult {
            req_id,
            ok: false,
            error: Some(e.to_string()),
        };
    }

    if is_upload_part_path(path) {
        if offset == 0 && truncate {
            let mut opts = OpenOptions::new();
            opts.write(true).create_new(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt;
                opts.mode(0o600);
            }
            #[cfg(windows)]
            {
                use std::os::windows::fs::OpenOptionsExt;
                use windows::Win32::Storage::FileSystem::FILE_ATTRIBUTE_HIDDEN;
                opts.attributes(FILE_ATTRIBUTE_HIDDEN.0);
            }
            let mut file = match opts.open(path) {
                Ok(f) => f,
                Err(e) => {
                    return FsHostMsg::OpResult {
                        req_id,
                        ok: false,
                        error: Some(e.to_string()),
                    };
                }
            };
            if let Err(e) = file.write_all(data) {
                drop(file);
                let _ = fs::remove_file(path);
                return FsHostMsg::OpResult {
                    req_id,
                    ok: false,
                    error: Some(e.to_string()),
                };
            }
            let entry = match StagingEntry::from_file(&file) {
                Ok(entry) => entry,
                Err(e) => {
                    drop(file);
                    let _ = fs::remove_file(path);
                    return FsHostMsg::OpResult {
                        req_id,
                        ok: false,
                        error: Some(e.to_string()),
                    };
                }
            };
            track_staging_path(staging, path, entry);
            return FsHostMsg::OpResult {
                req_id,
                ok: true,
                error: None,
            };
        }

        let tracked = if staging.is_some() {
            let Some(entry) = lookup_staging_path(staging, path) else {
                return FsHostMsg::OpResult {
                    req_id,
                    ok: false,
                    error: Some("untracked upload staging file".into()),
                };
            };
            if !entry.matches_path(path) {
                return FsHostMsg::OpResult {
                    req_id,
                    ok: false,
                    error: Some("upload staging file identity mismatch".into()),
                };
            }
            Some(entry)
        } else {
            None
        };

        let mut file = match OpenOptions::new().write(true).open(path) {
            Ok(f) => f,
            Err(e) => {
                return FsHostMsg::OpResult {
                    req_id,
                    ok: false,
                    error: Some(e.to_string()),
                };
            }
        };
        if let Some(entry) = tracked
            && !entry.matches_file(&file)
        {
            return FsHostMsg::OpResult {
                req_id,
                ok: false,
                error: Some("upload staging file identity mismatch".into()),
            };
        }
        if offset > 0
            && let Err(e) = file.seek(SeekFrom::Start(offset))
        {
            return FsHostMsg::OpResult {
                req_id,
                ok: false,
                error: Some(e.to_string()),
            };
        }
        return match file.write_all(data) {
            Ok(()) => FsHostMsg::OpResult {
                req_id,
                ok: true,
                error: None,
            },
            Err(e) => FsHostMsg::OpResult {
                req_id,
                ok: false,
                error: Some(e.to_string()),
            },
        };
    }

    let mut opts = OpenOptions::new();
    opts.create(true).write(true);
    if truncate && offset == 0 {
        opts.truncate(true);
    }
    let mut file = match opts.open(path) {
        Ok(f) => f,
        Err(e) => {
            return FsHostMsg::OpResult {
                req_id,
                ok: false,
                error: Some(e.to_string()),
            };
        }
    };
    if offset > 0
        && let Err(e) = file.seek(SeekFrom::Start(offset))
    {
        return FsHostMsg::OpResult {
            req_id,
            ok: false,
            error: Some(e.to_string()),
        };
    }
    match file.write_all(data) {
        Ok(()) => FsHostMsg::OpResult {
            req_id,
            ok: true,
            error: None,
        },
        Err(e) => FsHostMsg::OpResult {
            req_id,
            ok: false,
            error: Some(e.to_string()),
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fs_manager_crud_chunks_and_read_only_guard() {
        let base = std::env::temp_dir().join(format!("airhand-fs-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        fs::create_dir_all(&base).unwrap();

        // Read-only blocks mutations
        let blocked = execute(
            FsCtrlMsg::Mkdir {
                req_id: 1,
                path: base.join("blocked").to_string_lossy().into_owned(),
            },
            true,
        );
        assert!(matches!(blocked, FsHostMsg::OpResult { ok: false, .. }));

        // Mkdir + chunked Write + Read + ListDir + Rename + Delete
        let sub = base.join("sub");
        assert!(matches!(
            execute(
                FsCtrlMsg::Mkdir {
                    req_id: 2,
                    path: sub.to_string_lossy().into_owned(),
                },
                false,
            ),
            FsHostMsg::OpResult { ok: true, .. }
        ));

        let file_path = sub.join("hello.bin");
        let fp = file_path.to_string_lossy().into_owned();
        assert!(matches!(
            execute(
                FsCtrlMsg::WriteChunk {
                    req_id: 3,
                    path: fp.clone(),
                    offset: 0,
                    truncate: true,
                    data: b"Hello ".to_vec(),
                },
                false,
            ),
            FsHostMsg::OpResult { ok: true, .. }
        ));
        assert!(matches!(
            execute(
                FsCtrlMsg::WriteChunk {
                    req_id: 4,
                    path: fp.clone(),
                    offset: 6,
                    truncate: false,
                    data: b"Airhand 0.4.0!".to_vec(),
                },
                false,
            ),
            FsHostMsg::OpResult { ok: true, .. }
        ));

        match execute(
            FsCtrlMsg::ReadChunk {
                req_id: 5,
                path: fp.clone(),
                offset: 0,
                len: 1024,
            },
            true,
        ) {
            FsHostMsg::ReadResult {
                data,
                eof,
                total_size,
                error: None,
                ..
            } => {
                assert_eq!(data, b"Hello Airhand 0.4.0!");
                assert!(eof);
                assert_eq!(total_size, 20);
            }
            other => panic!("unexpected read reply: {other:?}"),
        }

        match execute(
            FsCtrlMsg::ListDir {
                req_id: 6,
                path: base.to_string_lossy().into_owned(),
            },
            true,
        ) {
            FsHostMsg::Dir {
                items, error: None, ..
            } => {
                assert_eq!(items.len(), 1);
                assert_eq!(items[0].name, "sub");
                assert!(items[0].is_dir);
            }
            other => panic!("unexpected dir reply: {other:?}"),
        }

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn fs_manager_drop_cleans_uncommitted_part_and_preserves_existing_file() {
        let base = std::env::temp_dir().join(format!(
            "airhand-fs-atomic-drop-{}-1",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&base);
        fs::create_dir_all(&base).unwrap();

        let target = base.join("foo.txt");
        let original = b"ORIGINAL-USER-DATA-MUST-REMAIN-INTACT";
        fs::write(&target, original).unwrap();

        let part = base.join(".airhand-upload-foo.txt.deadbeef.part");
        let part_str = part.to_string_lossy().into_owned();

        {
            let mgr = FsManager::new();
            assert!(matches!(
                mgr.execute(
                    FsCtrlMsg::WriteChunk {
                        req_id: 10,
                        path: part_str.clone(),
                        offset: 0,
                        truncate: true,
                        data: b"partial-chunk-1-".to_vec(),
                    },
                    false,
                ),
                FsHostMsg::OpResult { ok: true, .. }
            ));
            assert!(matches!(
                mgr.execute(
                    FsCtrlMsg::WriteChunk {
                        req_id: 11,
                        path: part_str.clone(),
                        offset: 16,
                        truncate: false,
                        data: b"partial-chunk-2".to_vec(),
                    },
                    false,
                ),
                FsHostMsg::OpResult { ok: true, .. }
            ));

            assert!(part.exists(), "staging .part file should exist mid-upload");
            assert_eq!(mgr.tracked_staging_count(), 1);

            // list_dir 隐藏进行中的 .airhand-upload-*.part 暂存文件
            match mgr.execute(
                FsCtrlMsg::ListDir {
                    req_id: 12,
                    path: base.to_string_lossy().into_owned(),
                },
                true,
            ) {
                FsHostMsg::Dir {
                    items, error: None, ..
                } => {
                    assert_eq!(items.len(), 1);
                    assert_eq!(items[0].name, "foo.txt");
                }
                other => panic!("unexpected list_dir reply: {other:?}"),
            }
            // 模拟会话突然断连：FsManager 在未 Rename 前 Drop
        }

        assert!(
            !part.exists(),
            "FsManager::drop must automatically sweep uncommitted .part staging file"
        );
        assert_eq!(
            fs::read(&target).unwrap(),
            original,
            "existing target file must remain byte-for-byte untouched"
        );

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn fs_manager_staged_upload_and_atomic_rename_replaces_existing_file() {
        let base = std::env::temp_dir().join(format!(
            "airhand-fs-atomic-commit-{}-2",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&base);
        fs::create_dir_all(&base).unwrap();

        let target = base.join("foo.txt");
        fs::write(&target, b"old-file-contents-to-replace").unwrap();

        // 验证覆盖只读常规文件也能原子替换（Unix/Windows 行为一致）
        let mut perms = fs::metadata(&target).unwrap().permissions();
        perms.set_readonly(true);
        fs::set_permissions(&target, perms).unwrap();

        let part = base.join(".airhand-upload-foo.txt.cafe1234.part");
        let part_str = part.to_string_lossy().into_owned();
        let target_str = target.to_string_lossy().into_owned();

        let mgr = FsManager::new();
        assert!(matches!(
            mgr.execute(
                FsCtrlMsg::WriteChunk {
                    req_id: 20,
                    path: part_str.clone(),
                    offset: 0,
                    truncate: true,
                    data: b"NEW-CONTENT-".to_vec(),
                },
                false,
            ),
            FsHostMsg::OpResult { ok: true, .. }
        ));
        assert!(matches!(
            mgr.execute(
                FsCtrlMsg::WriteChunk {
                    req_id: 21,
                    path: part_str.clone(),
                    offset: 12,
                    truncate: false,
                    data: b"COMMITTED-ATOMICALLY!".to_vec(),
                },
                false,
            ),
            FsHostMsg::OpResult { ok: true, .. }
        ));
        assert_eq!(mgr.tracked_staging_count(), 1);

        assert!(matches!(
            mgr.execute(
                FsCtrlMsg::Rename {
                    req_id: 22,
                    from: part_str.clone(),
                    to: target_str.clone(),
                },
                false,
            ),
            FsHostMsg::OpResult {
                ok: true,
                error: None,
                ..
            }
        ));

        assert!(!part.exists(), "staging .part file must be moved away");
        assert_eq!(
            mgr.tracked_staging_count(),
            0,
            "committed .part path must be removed from session staging set"
        );
        assert_eq!(
            fs::read(&target).unwrap(),
            b"NEW-CONTENT-COMMITTED-ATOMICALLY!"
        );

        // 清理前确保非只读，便于 remove_dir_all
        let mut rw = fs::metadata(&target).unwrap().permissions();
        rw.set_readonly(false);
        let _ = fs::set_permissions(&target, rw);
        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn fs_manager_rename_refuses_to_overwrite_existing_directory() {
        let base = std::env::temp_dir().join(format!(
            "airhand-fs-atomic-dir-collision-{}-3",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&base);
        fs::create_dir_all(&base).unwrap();

        let dir_target = base.join("important_dir");
        fs::create_dir_all(&dir_target).unwrap();
        let sentinel = dir_target.join("keep.txt");
        fs::write(&sentinel, b"do-not-delete-this-dir").unwrap();

        let part = base.join(".airhand-upload-important_dir.ab12cd34.part");
        let part_str = part.to_string_lossy().into_owned();
        let dir_str = dir_target.to_string_lossy().into_owned();

        {
            let mgr = FsManager::new();
            assert!(matches!(
                mgr.execute(
                    FsCtrlMsg::WriteChunk {
                        req_id: 30,
                        path: part_str.clone(),
                        offset: 0,
                        truncate: true,
                        data: b"incoming-file".to_vec(),
                    },
                    false,
                ),
                FsHostMsg::OpResult { ok: true, .. }
            ));

            match mgr.execute(
                FsCtrlMsg::Rename {
                    req_id: 31,
                    from: part_str.clone(),
                    to: dir_str,
                },
                false,
            ) {
                FsHostMsg::OpResult {
                    ok: false,
                    error: Some(err),
                    ..
                } => {
                    assert!(
                        err.contains("directory"),
                        "expected directory collision error, got: {err}"
                    );
                }
                other => panic!("expected rename over directory to fail cleanly, got: {other:?}"),
            }

            assert!(dir_target.is_dir(), "existing directory must survive");
            assert_eq!(
                fs::read(&sentinel).unwrap(),
                b"do-not-delete-this-dir",
                "directory contents must remain intact"
            );
            assert!(
                part.exists(),
                "staging .part remains until explicitly deleted or session drops"
            );
        }

        // Drop 后自动清理失败的 .part，目录依然完好无损
        assert!(!part.exists());
        assert!(dir_target.is_dir());
        assert_eq!(fs::read(&sentinel).unwrap(), b"do-not-delete-this-dir");

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn fs_manager_delete_cleans_part_and_zero_byte_commit_works() {
        let base = std::env::temp_dir().join(format!(
            "airhand-fs-atomic-del-zero-{}-4",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&base);
        fs::create_dir_all(&base).unwrap();

        let mgr = FsManager::new();

        // 1. 显式 Delete 清理 .part 并移出追踪表
        let cancel_part = base.join(".airhand-upload-cancel.bin.001122.part");
        let cancel_str = cancel_part.to_string_lossy().into_owned();
        assert!(matches!(
            mgr.execute(
                FsCtrlMsg::WriteChunk {
                    req_id: 40,
                    path: cancel_str.clone(),
                    offset: 0,
                    truncate: true,
                    data: b"aborted".to_vec(),
                },
                false,
            ),
            FsHostMsg::OpResult { ok: true, .. }
        ));
        assert_eq!(mgr.tracked_staging_count(), 1);
        assert!(matches!(
            mgr.execute(
                FsCtrlMsg::Delete {
                    req_id: 41,
                    path: cancel_str,
                },
                false,
            ),
            FsHostMsg::OpResult { ok: true, .. }
        ));
        assert!(!cancel_part.exists());
        assert_eq!(mgr.tracked_staging_count(), 0);

        // 2. 0 字节空文件暂存并原子覆盖已有非空文件
        let empty_target = base.join("empty.txt");
        fs::write(&empty_target, b"previously-non-empty").unwrap();
        let empty_part = base.join(".airhand-upload-empty.txt.998877.part");
        let empty_part_str = empty_part.to_string_lossy().into_owned();
        let empty_target_str = empty_target.to_string_lossy().into_owned();

        assert!(matches!(
            mgr.execute(
                FsCtrlMsg::WriteChunk {
                    req_id: 42,
                    path: empty_part_str.clone(),
                    offset: 0,
                    truncate: true,
                    data: Vec::new(),
                },
                false,
            ),
            FsHostMsg::OpResult { ok: true, .. }
        ));
        assert!(matches!(
            mgr.execute(
                FsCtrlMsg::Rename {
                    req_id: 43,
                    from: empty_part_str,
                    to: empty_target_str,
                },
                false,
            ),
            FsHostMsg::OpResult { ok: true, .. }
        ));
        assert!(!empty_part.exists());
        assert_eq!(fs::read(&empty_target).unwrap(), b"");
        assert_eq!(mgr.tracked_staging_count(), 0);

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn reserved_staging_names_rejected_and_unowned_part_survives_drop() {
        let base = std::env::temp_dir().join(format!("airhand-fs-reserved-{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        fs::create_dir_all(&base).unwrap();

        let original = base.join("report.txt");
        fs::write(&original, b"important-report").unwrap();
        let reserved_dest = base.join(".airhand-upload-report.part");
        let foreign_part = base.join(".airhand-upload-foreign.abc123.part");
        fs::write(&foreign_part, b"pre-existing-unowned").unwrap();
        let reserved_dir = base.join(".airhand-upload-folder.part");

        {
            let mgr = FsManager::new();

            // 1. Renaming a normal file to `.airhand-upload-*.part` must be rejected; original survives Drop
            let rn = mgr.execute(
                FsCtrlMsg::Rename {
                    req_id: 50,
                    from: original.to_string_lossy().into_owned(),
                    to: reserved_dest.to_string_lossy().into_owned(),
                },
                false,
            );
            assert!(
                matches!(rn, FsHostMsg::OpResult { ok: false, error: Some(ref e), .. } if e.contains("reserved")),
                "expected reserved staging error, got {rn:?}"
            );
            assert!(original.exists());
            assert!(!reserved_dest.exists());
            assert_eq!(mgr.tracked_staging_count(), 0);

            // 2. Mkdir using `.airhand-upload-*.part` must be rejected
            let mk = mgr.execute(
                FsCtrlMsg::Mkdir {
                    req_id: 51,
                    path: reserved_dir.to_string_lossy().into_owned(),
                },
                false,
            );
            assert!(matches!(mk, FsHostMsg::OpResult { ok: false, .. }));
            assert!(!reserved_dir.exists());

            // 3. Pre-existing unowned `.part` file cannot be overwritten (create_new fails) or appended (untracked)
            let collide_first = mgr.execute(
                FsCtrlMsg::WriteChunk {
                    req_id: 52,
                    path: foreign_part.to_string_lossy().into_owned(),
                    offset: 0,
                    truncate: true,
                    data: b"hijack".to_vec(),
                },
                false,
            );
            assert!(matches!(collide_first, FsHostMsg::OpResult { ok: false, .. }));

            let collide_append = mgr.execute(
                FsCtrlMsg::WriteChunk {
                    req_id: 53,
                    path: foreign_part.to_string_lossy().into_owned(),
                    offset: 4,
                    truncate: false,
                    data: b"tail".to_vec(),
                },
                false,
            );
            assert!(matches!(collide_append, FsHostMsg::OpResult { ok: false, .. }));
            assert_eq!(mgr.tracked_staging_count(), 0);
        }

        // After FsManager drops, both original report and pre-existing unowned `.part` file survive intact
        assert_eq!(fs::read(&original).unwrap(), b"important-report");
        assert_eq!(fs::read(&foreign_part).unwrap(), b"pre-existing-unowned");

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn staging_ownership_blocks_unowned_delete_and_external_replacement_rename_or_delete() {
        let base = std::env::temp_dir().join(format!("airhand-fs-ownership-{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        fs::create_dir_all(&base).unwrap();

        let mgr = FsManager::new();

        // 1. Pre-existing unowned `.part` file AND `.part` directory survive WriteChunk(0, truncate) collision + Delete
        let foreign_file = base.join(".airhand-upload-other.111111.part");
        fs::write(&foreign_file, b"keep-foreign-file").unwrap();
        let foreign_dir = base.join(".airhand-upload-dir.222222.part");
        fs::create_dir_all(foreign_dir.join("nested")).unwrap();
        fs::write(foreign_dir.join("nested/data.txt"), b"keep-nested").unwrap();

        assert!(matches!(
            mgr.execute(
                FsCtrlMsg::WriteChunk {
                    req_id: 70,
                    path: foreign_file.to_string_lossy().into_owned(),
                    offset: 0,
                    truncate: true,
                    data: b"collide".to_vec(),
                },
                false,
            ),
            FsHostMsg::OpResult { ok: false, .. }
        ));
        assert!(matches!(
            mgr.execute(
                FsCtrlMsg::Delete {
                    req_id: 71,
                    path: foreign_file.to_string_lossy().into_owned(),
                },
                false,
            ),
            FsHostMsg::OpResult { ok: false, .. }
        ));
        assert!(matches!(
            mgr.execute(
                FsCtrlMsg::Delete {
                    req_id: 72,
                    path: foreign_dir.to_string_lossy().into_owned(),
                },
                false,
            ),
            FsHostMsg::OpResult { ok: false, .. }
        ));
        assert_eq!(fs::read(&foreign_file).unwrap(), b"keep-foreign-file");
        assert_eq!(
            fs::read(foreign_dir.join("nested/data.txt")).unwrap(),
            b"keep-nested"
        );

        // 2. Mid-upload external replacement of `.part` makes BOTH Delete and Rename refuse without touching replacement or target
        let target = base.join("config.toml");
        fs::write(&target, b"original-config").unwrap();
        let owned_part = base.join(".airhand-upload-config.toml.333333.part");
        assert!(matches!(
            mgr.execute(
                FsCtrlMsg::WriteChunk {
                    req_id: 73,
                    path: owned_part.to_string_lossy().into_owned(),
                    offset: 0,
                    truncate: true,
                    data: b"chunk1".to_vec(),
                },
                false,
            ),
            FsHostMsg::OpResult { ok: true, .. }
        ));

        // External process removes & recreates the `.part` path with a different inode/identity
        fs::remove_file(&owned_part).unwrap();
        fs::write(&owned_part, b"externally-replaced").unwrap();

        assert!(matches!(
            mgr.execute(
                FsCtrlMsg::Delete {
                    req_id: 74,
                    path: owned_part.to_string_lossy().into_owned(),
                },
                false,
            ),
            FsHostMsg::OpResult { ok: false, .. }
        ));
        assert!(matches!(
            mgr.execute(
                FsCtrlMsg::Rename {
                    req_id: 75,
                    from: owned_part.to_string_lossy().into_owned(),
                    to: target.to_string_lossy().into_owned(),
                },
                false,
            ),
            FsHostMsg::OpResult { ok: false, .. }
        ));
        assert_eq!(fs::read(&owned_part).unwrap(), b"externally-replaced");
        assert_eq!(fs::read(&target).unwrap(), b"original-config");

        // 3. Ordinary user Rename works normally without staging check interference
        let src = base.join("plain-a.txt");
        let dst = base.join("plain-b.txt");
        fs::write(&src, b"plain-data").unwrap();
        assert!(matches!(
            mgr.execute(
                FsCtrlMsg::Rename {
                    req_id: 76,
                    from: src.to_string_lossy().into_owned(),
                    to: dst.to_string_lossy().into_owned(),
                },
                false,
            ),
            FsHostMsg::OpResult { ok: true, .. }
        ));
        assert!(!src.exists());
        assert_eq!(fs::read(&dst).unwrap(), b"plain-data");

        drop(mgr);
        // External replacement still survives FsManager::drop because identity mismatched!
        assert_eq!(fs::read(&owned_part).unwrap(), b"externally-replaced");

        let _ = fs::remove_dir_all(&base);
    }

    #[cfg(unix)]
    #[test]
    fn unix_atomic_upload_preserves_0755_and_0600_modes_and_uses_default_mode_for_new_files() {
        use std::os::unix::fs::PermissionsExt;

        let base = std::env::temp_dir().join(format!("airhand-fs-perms-{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        fs::create_dir_all(&base).unwrap();

        let mgr = FsManager::new();

        // 1. Overwriting an existing 0755 executable script preserves 0755
        let script = base.join("deploy.sh");
        fs::write(&script, b"#!/bin/sh\necho old\n").unwrap();
        fs::set_permissions(&script, fs::Permissions::from_mode(0o755)).unwrap();
        let script_part = base.join(".airhand-upload-deploy.sh.aaa111.part");
        assert!(matches!(
            mgr.execute(
                FsCtrlMsg::WriteChunk {
                    req_id: 60,
                    path: script_part.to_string_lossy().into_owned(),
                    offset: 0,
                    truncate: true,
                    data: b"#!/bin/sh\necho new\n".to_vec(),
                },
                false,
            ),
            FsHostMsg::OpResult { ok: true, .. }
        ));
        // While staged, `.part` is strictly private (0600)
        assert_eq!(
            fs::metadata(&script_part).unwrap().permissions().mode() & 0o777,
            0o600
        );
        assert!(matches!(
            mgr.execute(
                FsCtrlMsg::Rename {
                    req_id: 61,
                    from: script_part.to_string_lossy().into_owned(),
                    to: script.to_string_lossy().into_owned(),
                },
                false,
            ),
            FsHostMsg::OpResult { ok: true, .. }
        ));
        assert_eq!(
            fs::metadata(&script).unwrap().permissions().mode() & 0o777,
            0o755
        );

        // 2. Overwriting an existing 0600 private key preserves 0600 (never widens to 0644)
        let secret = base.join("id_ed25519");
        fs::write(&secret, b"old-secret").unwrap();
        fs::set_permissions(&secret, fs::Permissions::from_mode(0o600)).unwrap();
        let secret_part = base.join(".airhand-upload-id_ed25519.bbb222.part");
        assert!(matches!(
            mgr.execute(
                FsCtrlMsg::WriteChunk {
                    req_id: 62,
                    path: secret_part.to_string_lossy().into_owned(),
                    offset: 0,
                    truncate: true,
                    data: b"new-secret".to_vec(),
                },
                false,
            ),
            FsHostMsg::OpResult { ok: true, .. }
        ));
        assert!(matches!(
            mgr.execute(
                FsCtrlMsg::Rename {
                    req_id: 63,
                    from: secret_part.to_string_lossy().into_owned(),
                    to: secret.to_string_lossy().into_owned(),
                },
                false,
            ),
            FsHostMsg::OpResult { ok: true, .. }
        ));
        assert_eq!(
            fs::metadata(&secret).unwrap().permissions().mode() & 0o777,
            0o600
        );

        // 3. Brand-new uploaded file receives the process's normal default creation mode (e.g. 0644), not 0600
        let expected_default = default_unix_file_mode();
        let fresh = base.join("notes.txt");
        let fresh_part = base.join(".airhand-upload-notes.txt.ccc333.part");
        assert!(matches!(
            mgr.execute(
                FsCtrlMsg::WriteChunk {
                    req_id: 64,
                    path: fresh_part.to_string_lossy().into_owned(),
                    offset: 0,
                    truncate: true,
                    data: b"hello".to_vec(),
                },
                false,
            ),
            FsHostMsg::OpResult { ok: true, .. }
        ));
        assert!(matches!(
            mgr.execute(
                FsCtrlMsg::Rename {
                    req_id: 65,
                    from: fresh_part.to_string_lossy().into_owned(),
                    to: fresh.to_string_lossy().into_owned(),
                },
                false,
            ),
            FsHostMsg::OpResult { ok: true, .. }
        ));
        assert_eq!(
            fs::metadata(&fresh).unwrap().permissions().mode() & 0o777,
            expected_default
        );

        let _ = fs::remove_dir_all(&base);
    }
}
