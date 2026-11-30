//! Materialize one top-level item at a time. Listings are relative to the offered folder.
//! Only directories we created inside the private stage can become a child's parent.

#[cfg(test)]
#[path = "tests.rs"]
mod tests;

use std::collections::HashMap;
use std::fs::{File, OpenOptions};
use std::io::Write;
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use airhand_link::files::RemoteOffer;
use airhand_proto::files::{CHUNK, FileEntry, FileError, FileKind, MAX_TREE, valid_path};
use anyhow::{Context, Result, ensure};

use super::staging::{Stage, available_name, private_dir};

/// 正在接收远程文件时的进度快照（字节数与文件数）。
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub(super) struct ReceiveState {
    pub done_bytes: u64,
    pub total_bytes: u64,
    pub done_files: usize,
    pub total_files: usize,
}

impl ReceiveState {
    pub(super) fn from_items(items: &[FileEntry]) -> Self {
        let mut state = Self::default();
        for entry in items {
            if entry.kind == FileKind::File {
                state.total_files += 1;
                state.total_bytes = state.total_bytes.saturating_add(entry.size);
            }
        }
        state
    }

    pub(super) fn add_dir_entries(&mut self, entries: &[FileEntry]) {
        for entry in entries {
            if entry.kind == FileKind::File {
                self.total_files += 1;
                self.total_bytes = self.total_bytes.saturating_add(entry.size);
            }
        }
    }

    pub(super) fn advance_bytes(&mut self, n: u64) {
        self.done_bytes = self.done_bytes.saturating_add(n);
    }

    pub(super) fn finish_file(&mut self) {
        self.done_files += 1;
    }

    pub(super) fn percent(&self) -> Option<u8> {
        if self.total_bytes == 0 {
            return None;
        }
        Some(((self.done_bytes.min(self.total_bytes) * 100) / self.total_bytes).min(100) as u8)
    }
}

fn remote_error(e: FileError) -> anyhow::Error {
    anyhow::Error::msg(match e {
        FileError::TooLarge => tr!(
            "超出中转服务器的文件大小上限。",
            "The files exceed the relay's size limit."
        ),
        FileError::Changed | FileError::NotFound => tr!(
            "源文件已改变或被移除，请重新复制。",
            "The source file changed or was removed. Copy it again."
        ),
        FileError::Closed | FileError::Expired => tr!(
            "文件清单已失效，请在连接中重新复制。",
            "The offer expired. Copy the files again while connected."
        ),
        FileError::Denied => tr!(
            "对方没有权限读取源文件。",
            "The other device cannot read the source file."
        ),
        _ => tr!(
            "读取远程文件失败（{e:?}）。",
            "Could not read the remote files ({e:?})."
        ),
    })
}

fn new_file(path: &Path) -> std::io::Result<File> {
    OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)
}

pub(super) async fn download(
    offer: &RemoteOffer,
    stage: &Stage,
    progress: Arc<Mutex<ReceiveState>>,
    mut on_progress: impl FnMut(ReceiveState),
) -> Result<(usize, usize)> {
    let mut buf = vec![0; CHUNK];
    {
        let mut st = progress.lock().unwrap();
        *st = ReceiveState::from_items(offer.items());
        on_progress(*st);
    }
    let progress_for_fill = progress.clone();
    let on_progress = std::cell::RefCell::new(on_progress);
    let notify = |st: ReceiveState| {
        (on_progress.borrow_mut())(st);
    };
    save(
        offer.items(),
        stage,
        async |path| offer.list(path, true).await.map_err(remote_error),
        async |path, entry, mut file| {
            let mut source = offer.open(path, entry.size, entry.mtime);
            while source.position() < entry.size {
                let n = source.read(&mut buf).await.map_err(remote_error)?;
                ensure!(n != 0, "incomplete file");
                file.write_all(&buf[..n])?;
                let snap = {
                    let mut st = progress_for_fill.lock().unwrap();
                    st.advance_bytes(n as u64);
                    *st
                };
                notify(snap);
                tokio::task::yield_now().await;
            }
            file.flush()?;
            let snap = {
                let mut st = progress_for_fill.lock().unwrap();
                st.finish_file();
                *st
            };
            notify(snap);
            Ok(())
        },
        |entries| {
            let snap = {
                let mut st = progress.lock().unwrap();
                st.add_dir_entries(entries);
                *st
            };
            notify(snap);
        },
    )
    .await
}

async fn save(
    items: &[FileEntry],
    stage: &Stage,
    list: impl AsyncFn(&[String]) -> Result<Vec<FileEntry>>,
    mut fill: impl AsyncFnMut(Vec<String>, &FileEntry, File) -> Result<()>,
    mut on_dir_listed: impl FnMut(&[FileEntry]),
) -> Result<(usize, usize)> {
    let mut saved = 0;
    let mut skipped = 0;
    for root in items {
        tokio::task::yield_now().await;
        ensure!(
            root.path.len() == 1 && valid_path(&root.path),
            "invalid offered filename"
        );
        match root.kind {
            FileKind::File => fill(root.path.clone(), root, new_file(&stage.item)?)
                .await
                .with_context(|| root.name().to_owned())?,
            FileKind::Dir => {
                private_dir(&stage.item)?;
                let entries = list(&root.path).await?;
                ensure!(entries.len() <= MAX_TREE, "directory listing too large");
                on_dir_listed(&entries);
                let mut dirs = HashMap::from([(Vec::new(), stage.item.clone())]);
                for entry in entries {
                    tokio::task::yield_now().await;
                    ensure!(valid_path(&entry.path), "invalid path in directory listing");
                    let (name, parents) = entry.path.split_last().expect("validated path");
                    let parent = dirs
                        .get(parents)
                        .context("missing directory in file listing")?;
                    match entry.kind {
                        FileKind::Dir => {
                            let path = available_name(parent, name, |p| {
                                private_dir(p).map(|_| PathBuf::from(p))
                            })?;
                            ensure!(
                                dirs.insert(entry.path, path).is_none(),
                                "duplicate directory in file listing"
                            );
                        }
                        FileKind::File => {
                            let file = available_name(parent, name, new_file)?;
                            let mut remote = root.path.clone();
                            remote.extend_from_slice(&entry.path);
                            fill(remote, &entry, file)
                                .await
                                .with_context(|| entry.name().to_owned())?;
                        }
                        _ => skipped += 1,
                    }
                }
            }
            _ => {
                skipped += 1;
                continue;
            }
        }
        stage
            .publish(root.name())
            .with_context(|| root.name().to_owned())?;
        saved += 1;
    }
    Ok((saved, skipped))
}
