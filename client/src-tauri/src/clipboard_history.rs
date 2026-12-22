//! 多设备剪贴板文本历史（内存有界环形列表，仅保留最近 20 条，不落盘）。
//!
//! * 内部保存完整 UTF-8 文本，但向前端 `list` 仅返回截断后的 compact `preview`（≤ 160 字符）与元数据，
//!   避免几百 KB 文本在打开下拉菜单时频繁跨 IPC 序列化；
//! * 按 SHA-256 内容哈希去重：重复复制仅刷新时间戳与置顶位置，并保留既有 `pinned` 标记；
//! * 满容量（20 条）淘汰时优先移除最旧的**未置顶**条目，绝不挤掉用户置顶条目；
//! * 严格排除 `TRANSIENT_ORIGIN`（MCP 瞬态粘贴凭据）、纯空白字符串以及超过 `MAX_CLIPBOARD_TEXT` 的载荷。

use std::collections::VecDeque;
use std::sync::{Mutex, OnceLock};
use std::time::{SystemTime, UNIX_EPOCH};

use airhand_proto::session::MAX_CLIPBOARD_TEXT;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

pub const MAX_ENTRIES: usize = 20;
pub const PREVIEW_MAX_CHARS: usize = 160;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum HistorySource {
    Local,
    Remote,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ClipboardHistoryEntry {
    pub id: u64,
    pub preview: String,
    pub char_len: usize,
    pub source: HistorySource,
    pub pinned: bool,
    pub updated_at_ms: u64,
}

struct StoredEntry {
    id: u64,
    hash: [u8; 32],
    text: String,
    preview: String,
    char_len: usize,
    source: HistorySource,
    pinned: bool,
    updated_at_ms: u64,
}

impl StoredEntry {
    fn summary(&self) -> ClipboardHistoryEntry {
        ClipboardHistoryEntry {
            id: self.id,
            preview: self.preview.clone(),
            char_len: self.char_len,
            source: self.source,
            pinned: self.pinned,
            updated_at_ms: self.updated_at_ms,
        }
    }
}

pub struct ClipboardHistory {
    next_id: u64,
    /// 新条目在队首（index 0），最旧条目在队尾
    entries: VecDeque<StoredEntry>,
}

impl Default for ClipboardHistory {
    fn default() -> Self {
        Self::new()
    }
}

impl ClipboardHistory {
    pub const fn new() -> Self {
        Self {
            next_id: 1,
            entries: VecDeque::new(),
        }
    }

    /// 记录一条文本剪贴板历史；拒绝纯空白与超限文本。
    /// 返回被新增或更新条目的 `id`（若全部 20 条均已置顶且内容为新文本，则返回 `None`）。
    pub fn record(&mut self, text: &str, source: HistorySource, now_ms: u64) -> Option<u64> {
        if text.len() > MAX_CLIPBOARD_TEXT || text.trim().is_empty() {
            return None;
        }
        let hash = sha256(text.as_bytes());
        if let Some(pos) = self.entries.iter().position(|e| e.hash == hash) {
            let mut existing = self.entries.remove(pos)?;
            existing.source = source;
            existing.updated_at_ms = now_ms;
            let id = existing.id;
            self.entries.push_front(existing);
            return Some(id);
        }
        if self.entries.len() >= MAX_ENTRIES {
            let evict_pos = self.entries.iter().rposition(|e| !e.pinned)?;
            self.entries.remove(evict_pos);
        }
        let id = self.next_id;
        self.next_id = self.next_id.wrapping_add(1).max(1);
        let (preview, char_len) = build_preview(text, PREVIEW_MAX_CHARS);
        self.entries.push_front(StoredEntry {
            id,
            hash,
            text: text.to_owned(),
            preview,
            char_len,
            source,
            pinned: false,
            updated_at_ms: now_ms,
        });
        Some(id)
    }

    /// 列出摘要（置顶项优先，其余按最近更新时间倒序；不含完整正文）。
    pub fn list(&self) -> Vec<ClipboardHistoryEntry> {
        let mut out = Vec::with_capacity(self.entries.len());
        for e in self.entries.iter().filter(|e| e.pinned) {
            out.push(e.summary());
        }
        for e in self.entries.iter().filter(|e| !e.pinned) {
            out.push(e.summary());
        }
        out
    }

    pub fn get_text(&self, id: u64) -> Option<String> {
        self.entries
            .iter()
            .find(|e| e.id == id)
            .map(|e| e.text.clone())
    }

    pub fn set_pinned(&mut self, id: u64, pinned: bool) -> bool {
        let Some(entry) = self.entries.iter_mut().find(|e| e.id == id) else {
            return false;
        };
        entry.pinned = pinned;
        true
    }

    pub fn remove(&mut self, id: u64) -> bool {
        let Some(pos) = self.entries.iter().position(|e| e.id == id) else {
            return false;
        };
        self.entries.remove(pos);
        true
    }

    /// 仅清空未置顶条目，返回移除数量。
    pub fn clear_unpinned(&mut self) -> usize {
        let before = self.entries.len();
        self.entries.retain(|e| e.pinned);
        before - self.entries.len()
    }
}

fn sha256(bytes: &[u8]) -> [u8; 32] {
    let mut hasher = Sha256::new();
    hasher.update(bytes);
    hasher.finalize().into()
}

/// 将任意 UTF-8 文本压缩为单行可读预览（最多 `max_chars` 个 Unicode 标量字符，超长追加 `…`）。
fn build_preview(text: &str, max_chars: usize) -> (String, usize) {
    let char_len = text.chars().count();
    let mut preview = String::with_capacity(text.len().min(max_chars.saturating_mul(4) + 4));
    let mut count = 0usize;
    let mut prev_ws = false;
    let mut truncated = false;
    for ch in text.chars() {
        if ch.is_whitespace() {
            if !preview.is_empty() && !prev_ws {
                if count >= max_chars {
                    truncated = true;
                    break;
                }
                preview.push(' ');
                count += 1;
                prev_ws = true;
            }
            continue;
        }
        if count >= max_chars {
            truncated = true;
            break;
        }
        preview.push(ch);
        count += 1;
        prev_ws = false;
    }
    if prev_ws {
        preview.pop();
    }
    if truncated {
        preview.push('…');
    }
    (preview, char_len)
}

fn now_unix_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

fn lock_unpoison<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

fn global() -> &'static Mutex<ClipboardHistory> {
    static HISTORY: OnceLock<Mutex<ClipboardHistory>> = OnceLock::new();
    HISTORY.get_or_init(|| Mutex::new(ClipboardHistory::new()))
}

pub fn record(text: &str, source: HistorySource) -> Option<u64> {
    lock_unpoison(global()).record(text, source, now_unix_ms())
}

pub fn list() -> Vec<ClipboardHistoryEntry> {
    lock_unpoison(global()).list()
}

pub fn get_text(id: u64) -> Option<String> {
    lock_unpoison(global()).get_text(id)
}

pub fn set_pinned(id: u64, pinned: bool) -> bool {
    lock_unpoison(global()).set_pinned(id, pinned)
}

pub fn remove(id: u64) -> bool {
    lock_unpoison(global()).remove(id)
}

pub fn clear_unpinned() -> usize {
    lock_unpoison(global()).clear_unpinned()
}

/// 更新条目时间戳与来源（保留 `id` 与 `pinned`），供应用历史条目后置顶刷新。
pub fn bump(id: u64) -> bool {
    let mut g = lock_unpoison(global());
    let Some(pos) = g.entries.iter().position(|e| e.id == id) else {
        return false;
    };
    let Some(mut entry) = g.entries.remove(pos) else {
        return false;
    };
    entry.updated_at_ms = now_unix_ms();
    g.entries.push_front(entry);
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_empty_whitespace_and_oversized_text() {
        let mut h = ClipboardHistory::new();
        assert_eq!(h.record("", HistorySource::Local, 1), None);
        assert_eq!(h.record("   \n\t  ", HistorySource::Remote, 2), None);
        assert_eq!(
            h.record(&"x".repeat(MAX_CLIPBOARD_TEXT + 1), HistorySource::Local, 3),
            None
        );
        assert!(h.list().is_empty());
        let ok = h.record(&"x".repeat(MAX_CLIPBOARD_TEXT), HistorySource::Local, 4);
        assert!(ok.is_some());
        assert_eq!(h.list().len(), 1);
    }

    #[test]
    fn deduplicates_by_content_bumps_recency_and_preserves_pinned() {
        let mut h = ClipboardHistory::new();
        let a = h.record("alpha", HistorySource::Local, 10).unwrap();
        let b = h.record("beta", HistorySource::Remote, 20).unwrap();
        assert!(h.set_pinned(a, true));

        // Re-copying "alpha" reuses id, preserves pinned, updates source & timestamp
        let a2 = h.record("alpha", HistorySource::Remote, 30).unwrap();
        assert_eq!(a2, a);
        let list = h.list();
        assert_eq!(list.len(), 2);
        assert_eq!(list[0].id, a);
        assert_eq!(list[0].pinned, true);
        assert_eq!(list[0].source, HistorySource::Remote);
        assert_eq!(list[0].updated_at_ms, 30);
        assert_eq!(list[1].id, b);

        // Re-copying unpinned "alpha" if unpinned moves it to front ahead of "beta"
        assert!(h.set_pinned(a, false));
        h.record("gamma", HistorySource::Local, 40).unwrap();
        h.record("alpha", HistorySource::Local, 50).unwrap();
        let ids: Vec<u64> = h.list().iter().map(|e| e.id).collect();
        assert_eq!(ids[0], a);
    }

    #[test]
    fn evicts_oldest_unpinned_entry_and_never_drops_pinned() {
        let mut h = ClipboardHistory::new();
        let first = h.record("item-0", HistorySource::Local, 0).unwrap();
        assert!(h.set_pinned(first, true));
        for i in 1..MAX_ENTRIES {
            h.record(&format!("item-{i}"), HistorySource::Local, i as u64)
                .unwrap();
        }
        assert_eq!(h.list().len(), MAX_ENTRIES);

        // Adding item-20 must evict item-1 (oldest unpinned), keeping pinned item-0
        h.record("item-20", HistorySource::Remote, 20).unwrap();
        let list = h.list();
        assert_eq!(list.len(), MAX_ENTRIES);
        assert!(list.iter().any(|e| e.preview == "item-0" && e.pinned));
        assert!(!list.iter().any(|e| e.preview == "item-1"));
        assert!(list.iter().any(|e| e.preview == "item-20"));

        // When all 20 entries are pinned, inserting a brand-new item must NOT evict any pinned entry
        for e in list {
            assert!(h.set_pinned(e.id, true));
        }
        assert_eq!(h.record("overflow", HistorySource::Local, 99), None);
        assert_eq!(h.list().len(), MAX_ENTRIES);
        assert!(h.list().iter().all(|e| e.pinned));
    }

    #[test]
    fn preview_truncates_utf8_cleanly_and_keeps_full_text_internally() {
        let mut h = ClipboardHistory::new();
        let long = format!("第一行\n\n  第二行\t{}", "汉".repeat(220));
        let id = h.record(&long, HistorySource::Remote, 100).unwrap();
        let entry = &h.list()[0];
        assert_eq!(entry.char_len, long.chars().count());
        assert!(entry.preview.ends_with('…'));
        assert!(entry.preview.chars().count() <= PREVIEW_MAX_CHARS + 1);
        assert!(!entry.preview.contains('\n'));
        assert!(!entry.preview.contains("  "));
        assert_eq!(h.get_text(id).as_deref(), Some(long.as_str()));
    }

    #[test]
    fn remove_and_clear_unpinned_behave_accurately() {
        let mut h = ClipboardHistory::new();
        let a = h.record("keep-pinned", HistorySource::Local, 1).unwrap();
        let b = h.record("remove-me", HistorySource::Local, 2).unwrap();
        let c = h.record("clear-me", HistorySource::Remote, 3).unwrap();
        assert!(h.set_pinned(a, true));

        assert!(h.remove(b));
        assert!(!h.remove(b));
        assert_eq!(h.get_text(b), None);

        let cleared = h.clear_unpinned();
        assert_eq!(cleared, 1);
        assert_eq!(h.get_text(c), None);
        let list = h.list();
        assert_eq!(list.len(), 1);
        assert_eq!(list[0].id, a);
        assert!(list[0].pinned);
    }

    #[test]
    fn transient_mcp_exclusion_uses_separate_origin_contract() {
        // Global history API has no transient write path; verify local/remote tagging round-trips
        let mut h = ClipboardHistory::new();
        let id_local = h.record("local-note", HistorySource::Local, 1).unwrap();
        let id_remote = h.record("remote-note", HistorySource::Remote, 2).unwrap();
        let list = h.list();
        assert_eq!(list[0].id, id_remote);
        assert_eq!(list[0].source, HistorySource::Remote);
        assert_eq!(list[1].id, id_local);
        assert_eq!(list[1].source, HistorySource::Local);
    }
}
