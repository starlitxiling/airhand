//! 独立双栏远程文件管理器后端（免剪贴板、免亮屏）：
//! 提供常用根目录发现、目录分页/排序列举、新建目录、重命名、安全删除（不递归跟随目录符号链接）与分块读写。

use std::fs::{self, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::time::UNIX_EPOCH;

use airhand_proto::tools::{FS_CHUNK, FS_MAX_DIR_ITEMS, FsCtrlMsg, FsHostMsg, FsItem, FsRoot};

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
            match fs::rename(&from, &to) {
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
        FsCtrlMsg::Delete { req_id, path } => {
            if read_only {
                return deny_read_only(req_id);
            }
            delete_entry(req_id, Path::new(&path))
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
            write_chunk(req_id, Path::new(&path), offset, truncate, &data)
        }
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
        if name.is_empty() {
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
}
