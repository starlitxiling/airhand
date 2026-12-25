//! 独立双栏远程文件管理器后端（免剪贴板、免亮屏）：
//! 提供常用根目录发现、目录分页/排序列举、新建目录、原子重命名替换、安全删除（不递归跟随目录符号链接）与分块读写。
//! 上传默认由控制端先写入同目录隐藏暂存文件 `.airhand-upload-<name>.<nonce>.part`，完整确认后再原子重命名覆盖目标文件；
//! [`FsManager`] 会追踪本会话创建的暂存文件，在会话异常断开（`Drop`）时自动清理残留 `.part` 文件，确保原目标文件零损坏。

use std::collections::HashSet;
use std::fs::{self, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::UNIX_EPOCH;

use airhand_proto::tools::{FS_CHUNK, FS_MAX_DIR_ITEMS, FsCtrlMsg, FsHostMsg, FsItem, FsRoot};

const UPLOAD_PART_PREFIX: &str = ".airhand-upload-";
const UPLOAD_PART_SUFFIX: &str = ".part";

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
/// （供 `host::session` 持有 `Arc<FsManager>` 绑定会话生命周期使用。）
#[allow(dead_code)]
#[derive(Debug, Default)]
pub struct FsManager {
    staging_parts: Mutex<HashSet<PathBuf>>,
}

#[allow(dead_code)]
impl FsManager {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn execute(&self, msg: FsCtrlMsg, read_only: bool) -> FsHostMsg {
        execute_inner(msg, read_only, Some(&self.staging_parts))
    }

    pub fn cleanup_staging(&self) {
        let paths: Vec<PathBuf> = match self.staging_parts.lock() {
            Ok(mut set) => set.drain().collect(),
            Err(poisoned) => poisoned.into_inner().drain().collect(),
        };
        for path in paths {
            remove_staging_part(&path);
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
        let paths: Vec<PathBuf> = match self.staging_parts.get_mut() {
            Ok(set) => set.drain().collect(),
            Err(poisoned) => poisoned.into_inner().drain().collect(),
        };
        for path in paths {
            remove_staging_part(&path);
        }
    }
}

fn remove_staging_part(path: &Path) {
    if !is_upload_part_path(path) || is_protected_root(path) {
        return;
    }
    let Ok(meta) = fs::symlink_metadata(path) else {
        return;
    };
    if meta.file_type().is_symlink() || !meta.is_dir() {
        let _ = fs::remove_file(path);
    }
}

fn track_staging_path(staging: Option<&Mutex<HashSet<PathBuf>>>, path: &Path) {
    if let Some(set) = staging
        && is_upload_part_path(path)
    {
        set.lock()
            .unwrap_or_else(|p| p.into_inner())
            .insert(path.to_path_buf());
    }
}

fn untrack_staging_path(staging: Option<&Mutex<HashSet<PathBuf>>>, path: &Path) {
    if let Some(set) = staging {
        set.lock().unwrap_or_else(|p| p.into_inner()).remove(path);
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

pub fn execute(msg: FsCtrlMsg, read_only: bool) -> FsHostMsg {
    execute_inner(msg, read_only, None)
}

fn execute_inner(
    msg: FsCtrlMsg,
    read_only: bool,
    staging: Option<&Mutex<HashSet<PathBuf>>>,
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
            let p = Path::new(&path);
            let reply = write_chunk(req_id, p, offset, truncate, &data);
            if is_upload_part_path(p)
                && (matches!(reply, FsHostMsg::OpResult { ok: true, .. })
                    || fs::symlink_metadata(p).is_ok())
            {
                track_staging_path(staging, p);
            }
            reply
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
fn clear_hidden_attribute_windows(path: &Path) {
    use std::os::windows::ffi::OsStrExt;
    use windows::Win32::Storage::FileSystem::{
        FILE_ATTRIBUTE_HIDDEN, FILE_ATTRIBUTE_NORMAL, FILE_FLAGS_AND_ATTRIBUTES,
        GetFileAttributesW, INVALID_FILE_ATTRIBUTES, SetFileAttributesW,
    };
    use windows::core::PCWSTR;

    let wide: Vec<u16> = path
        .as_os_str()
        .encode_wide()
        .chain(std::iter::once(0))
        .collect();
    unsafe {
        let attrs = GetFileAttributesW(PCWSTR(wide.as_ptr()));
        if attrs == INVALID_FILE_ATTRIBUTES || (attrs & FILE_ATTRIBUTE_HIDDEN.0) == 0 {
            return;
        }
        let cleaned = attrs & !FILE_ATTRIBUTE_HIDDEN.0;
        let next = if cleaned == 0 {
            FILE_ATTRIBUTE_NORMAL
        } else {
            FILE_FLAGS_AND_ATTRIBUTES(cleaned)
        };
        let _ = SetFileAttributesW(PCWSTR(wide.as_ptr()), next);
    }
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
    staging: Option<&Mutex<HashSet<PathBuf>>>,
) -> FsHostMsg {
    if is_protected_root(from) || is_protected_root(to) {
        return FsHostMsg::OpResult {
            req_id,
            ok: false,
            error: Some("refusing to rename filesystem root".into()),
        };
    }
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
    if let Ok(to_meta) = fs::symlink_metadata(to) {
        let to_is_dir = !to_meta.file_type().is_symlink() && to_meta.is_dir();
        if to_is_dir && !is_same_entry(from, &from_meta, to, &to_meta) {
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

    match atomic_replace_path(from, to, !from_is_dir) {
        Ok(()) => {
            #[cfg(windows)]
            if is_upload_part_path(from) && !is_upload_part_path(to) {
                clear_hidden_attribute_windows(to);
            }
            untrack_staging_path(staging, from);
            if is_upload_part_path(to) {
                track_staging_path(staging, to);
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
    let mut opts = OpenOptions::new();
    opts.create(true).write(true);
    if truncate && offset == 0 {
        opts.truncate(true);
    }
    #[cfg(windows)]
    if offset == 0 && truncate && is_upload_part_path(path) {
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
}
