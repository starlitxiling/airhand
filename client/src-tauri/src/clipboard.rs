//! 剪贴板双向同步（被控端与控制端共用）：文本、内存位图/截图，和复制的文件（只发清单，粘贴时才传，见 `airhand_link::files`）。
//!
//! * 检测到变化后才读取内容：Windows 用 `GetClipboardSequenceNumber`，Linux 用 XFIXES 的
//!   选择所有者变化通知，macOS 用 `NSPasteboard.changeCount`（都不需要读取内容，几乎零开销）；
//! * 记录"双方已一致"的内容哈希与最近一次本进程写入序号，抑制回声（A 写入 B → B 检测到变化 → 又发回 A），
//!   同时保留多会话转发（Session 1 → Host → Session 2）；
//! * 对方复制的文件由 [`crate::clipfiles`] 放进本机剪贴板；本机剪贴板里是自己放的那些时不算本机复制了文件。

use std::hash::{Hash, Hasher};
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock, Weak};
use std::time::{Duration, Instant};

use airhand_link::controller::Clip;
use airhand_link::files::RemoteOffer;
use airhand_proto::files::MAX_CLIPBOARD_IMAGE_BYTES;
use airhand_proto::session::{ClipboardKind, MAX_CLIPBOARD_TEXT};
use bytes::Bytes;

use crate::clipboard_img;

const RECENT_WRITES_CAP: usize = 8;
const ECHO_WINDOW: Duration = Duration::from_millis(1500);
const ECHO_SEQ_TOLERANCE: u32 = 2;
const OVERSIZED_LOG_INTERVAL_MS: u64 = 5_000;
const TRANSIENT_ORIGIN: u64 = 0;

static MONO_START: OnceLock<Instant> = OnceLock::new();
static TRANSIENT_SUPPRESS_UNTIL_MS: AtomicU64 = AtomicU64::new(0);
static LAST_OVERSIZED_LOG_MS: AtomicU64 = AtomicU64::new(0);
static NEXT_SYNC_ID: AtomicU64 = AtomicU64::new(1);

fn lock_unpoison<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

#[derive(Clone, Copy, Debug)]
struct RecentWrite {
    seq: u32,
    hash: u64,
    at: Instant,
    origin: u64,
}

/// 线程安全、定长环形缓冲的近期写入记录：消除分离原子标量撕裂竞态，
/// 并抑制 OS/剪贴板管理器在写入后 `+1/+2` 序号归一化引发的回声（同时保留跨会话转发与用户新复制即刻捕获）。
#[derive(Default)]
struct RecentWrites {
    entries: [Option<RecentWrite>; RECENT_WRITES_CAP],
    next: usize,
}

impl RecentWrites {
    fn record(&mut self, seq: u32, hash: u64, origin: u64, at: Instant) {
        if hash == 0 {
            return;
        }
        self.entries[self.next] = Some(RecentWrite {
            seq,
            hash,
            at,
            origin,
        });
        self.next = (self.next + 1) % RECENT_WRITES_CAP;
    }

    /// 仅在序号完全匹配且当前会话已对齐该哈希时跳过读取，避免 OS `+1/+2` 序号变化掩盖用户刚复制的新内容。
    fn should_skip_read(&self, seq: u32, synced_hash: u64, at: Instant) -> bool {
        if seq == 0 || synced_hash == 0 {
            return false;
        }
        self.entries.iter().flatten().any(|entry| {
            entry.seq == seq
                && entry.hash == synced_hash
                && at.saturating_duration_since(entry.at) <= ECHO_WINDOW
        })
    }

    /// 读取内容哈希后判定是否为本会话近期写入引发的回声（含 OS `+1/+2` 格式归一化抖动与 `u32` 序号回绕）。
    fn is_echo(&self, seq: u32, content_hash: u64, origin: u64, at: Instant) -> bool {
        if content_hash == 0 {
            return false;
        }
        self.entries.iter().flatten().any(|entry| {
            if entry.hash != content_hash {
                return false;
            }
            if entry.origin != origin && entry.origin != TRANSIENT_ORIGIN {
                return false;
            }
            if at.saturating_duration_since(entry.at) > ECHO_WINDOW {
                return false;
            }
            seq == entry.seq
                || (entry.seq != 0 && seq.wrapping_sub(entry.seq) <= ECHO_SEQ_TOLERANCE)
        })
    }
}

fn recent_writes() -> &'static Mutex<RecentWrites> {
    static RECENT: OnceLock<Mutex<RecentWrites>> = OnceLock::new();
    RECENT.get_or_init(Mutex::default)
}

fn record_written(seq: u32, h: u64, origin: u64) {
    lock_unpoison(recent_writes()).record(seq, h, origin, Instant::now());
}

fn should_emit_read_clip(
    seq: u32,
    clip: &Clip,
    origin: u64,
    synced: &AtomicU64,
    recent: &RecentWrites,
    now: Instant,
) -> bool {
    let h = hash_clip(clip);
    if recent.is_echo(seq, h, origin, now) {
        return false;
    }
    synced.swap(h, Ordering::AcqRel) != h
}

fn should_log_oversized(now_ms: u64) -> bool {
    loop {
        let prev = LAST_OVERSIZED_LOG_MS.load(Ordering::Acquire);
        if prev != 0 && now_ms.saturating_sub(prev) < OVERSIZED_LOG_INTERVAL_MS {
            return false;
        }
        if LAST_OVERSIZED_LOG_MS
            .compare_exchange_weak(prev, now_ms.max(1), Ordering::AcqRel, Ordering::Acquire)
            .is_ok()
        {
            return true;
        }
    }
}

fn log_oversized_payload(direction: &'static str, kind: &'static str, bytes: usize, limit: usize) {
    if should_log_oversized(now_mono_ms()) {
        tracing::warn!(
            direction,
            kind,
            bytes,
            limit,
            "ignoring oversized clipboard payload"
        );
    } else {
        tracing::debug!(
            direction,
            kind,
            bytes,
            limit,
            "ignoring oversized clipboard payload"
        );
    }
}

fn filter_clip(clip: Clip) -> Option<Clip> {
    match &clip {
        Clip::Text(t) => {
            if t.is_empty() {
                return None;
            }
            if t.len() > MAX_CLIPBOARD_TEXT {
                log_oversized_payload("read", "text", t.len(), MAX_CLIPBOARD_TEXT);
                return None;
            }
        }
        Clip::Files(f) => {
            if f.is_empty() {
                return None;
            }
        }
        Clip::Image { png, .. } => {
            if png.is_empty() {
                return None;
            }
            if png.len() > MAX_CLIPBOARD_IMAGE_BYTES {
                log_oversized_payload("read", "image", png.len(), MAX_CLIPBOARD_IMAGE_BYTES);
                return None;
            }
        }
    }
    Some(clip)
}

fn now_mono_ms() -> u64 {
    MONO_START
        .get_or_init(Instant::now)
        .elapsed()
        .as_millis() as u64
}

fn suppress_transient_for(ms: u64) {
    let until = now_mono_ms().saturating_add(ms);
    TRANSIENT_SUPPRESS_UNTIL_MS.fetch_max(until, Ordering::AcqRel);
}

fn is_transient_suppressed() -> bool {
    now_mono_ms() < TRANSIENT_SUPPRESS_UNTIL_MS.load(Ordering::Acquire)
}

/// 轮询间隔（被控端与控制端相同）
pub const POLL: Duration = airhand_link::controller::CLIPBOARD_POLL;

pub fn sequence() -> u32 {
    #[cfg(windows)]
    unsafe {
        windows::Win32::System::DataExchange::GetClipboardSequenceNumber()
    }
    #[cfg(target_os = "linux")]
    {
        x11_watch::sequence()
    }
    #[cfg(target_os = "macos")]
    {
        objc2::rc::autoreleasepool(|_| {
            objc2_app_kit::NSPasteboard::generalPasteboard().changeCount() as u32
        })
    }
    #[cfg(not(any(windows, target_os = "linux", target_os = "macos")))]
    0
}

/// 在剪贴板对象上执行操作。
///
/// X11 的剪贴板内容由"所有者"进程提供，arboard 的最后一个实例释放后内容就没了，
/// 所以 Linux 上整个进程共用一个一直存活的实例；Windows 上每次新建即可。
pub(crate) fn with_clipboard<T>(
    f: impl FnOnce(&mut arboard::Clipboard) -> Result<T, arboard::Error>,
) -> Result<T, arboard::Error> {
    #[cfg(target_os = "linux")]
    {
        static SHARED: std::sync::Mutex<Option<arboard::Clipboard>> = std::sync::Mutex::new(None);
        let mut g = SHARED.lock().unwrap_or_else(|e| e.into_inner());
        if g.is_none() {
            *g = Some(arboard::Clipboard::new()?);
        }
        f(g.as_mut().expect("clipboard"))
    }
    #[cfg(not(target_os = "linux"))]
    {
        f(&mut arboard::Clipboard::new()?)
    }
}

pub fn get_text() -> Result<String, arboard::Error> {
    with_clipboard(|c| c.get_text())
}

pub fn set_text(text: &str) -> Result<(), arboard::Error> {
    with_clipboard(|c| c.set_text(text))
}

/// 从剪贴板历史写入本机剪贴板，并在 `RecentWrites` 中以 `TRANSIENT_ORIGIN` 标记回声：
/// 避免紧随其后的 `ClipSync::poll()` 重复向会话发包或将 `Remote` 历史条目误改写为 `Local`。
pub fn set_text_from_history(text: &str) -> Result<(), arboard::Error> {
    set_text(text)?;
    record_written(sequence(), hash(text), TRANSIENT_ORIGIN);
    Ok(())
}

pub fn clear() -> Result<(), arboard::Error> {
    with_clipboard(|c| c.clear())
}

fn has_any_native_format() -> bool {
    #[cfg(windows)]
    unsafe {
        windows::Win32::System::DataExchange::CountClipboardFormats() > 0
    }
    #[cfg(target_os = "macos")]
    {
        objc2::rc::autoreleasepool(|_| {
            objc2_app_kit::NSPasteboard::generalPasteboard()
                .types()
                .is_some_and(|t| !t.is_empty())
        })
    }
    #[cfg(not(any(windows, target_os = "macos")))]
    {
        false
    }
}

/// 判断剪贴板文本是否为有效文本：
/// * 空串 `""` 不算有效文本（允许继续向下探测图片）；
/// * 当剪贴板同时含有原生图片格式时，微信/飞书/Apple Notes/Mail/RTFD 复制单张内联图片常在纯文本槽位塞入
///   `U+FFFC`（`OBJECT REPLACEMENT CHARACTER`）及空白符，此类占位符应视为非文本并回退读取图片；
/// * 富文本段落或 Excel/Numbers 表格（含真实字符 + 渲染位图）仍优先作为文本同步。
fn is_meaningful_text(text: &str, has_image: bool) -> bool {
    if text.is_empty() {
        return false;
    }
    if !has_image {
        return true;
    }
    !text
        .trim_matches(|c: char| c.is_whitespace() || c == '\u{FFFC}')
        .is_empty()
}

/// 供被控端 `ReadClipboard` 精确识别当前剪贴板内容种类（含图片尺寸），防止 MCP 拟人粘贴误覆盖用户的截图或文件。
pub fn inspect_for_mcp() -> (
    ClipboardKind,
    Option<String>,
    Option<String>,
    Option<(u32, u32)>,
) {
    if crate::clipfiles::is_ours() {
        return (ClipboardKind::Files, None, None, None);
    }
    for attempt in 0..3 {
        match get_files() {
            Ok(FilesCheck::User(_) | FilesCheck::Ours) => {
                return (ClipboardKind::Files, None, None, None);
            }
            Ok(FilesCheck::None) => {}
            Err(e) if attempt < 2 => {
                let _ = e;
                std::thread::sleep(Duration::from_millis(35));
                continue;
            }
            Err(e) => return (ClipboardKind::Empty, None, Some(e.to_string()), None),
        }
        let has_img = clipboard_img::has_native_image();
        match get_text() {
            Ok(t) if is_meaningful_text(&t, has_img) => {
                return (ClipboardKind::Text, Some(t), None, None);
            }
            Ok(_) | Err(arboard::Error::ContentNotAvailable) => {
                if has_img {
                    let dims = clipboard_img::inspect_image_dims();
                    return (ClipboardKind::Image, None, None, dims);
                }
                if has_any_native_format() {
                    return (ClipboardKind::Other, None, None, None);
                }
                return (ClipboardKind::Empty, Some(String::new()), None, None);
            }
            Err(_) if attempt < 2 => {
                std::thread::sleep(Duration::from_millis(35));
            }
            Err(e) => return (ClipboardKind::Empty, None, Some(e.to_string()), None),
        }
    }
    (ClipboardKind::Empty, Some(String::new()), None, None)
}

fn hash(s: &str) -> u64 {
    let mut h = std::collections::hash_map::DefaultHasher::new();
    s.hash(&mut h);
    // 0 保留为"未同步"
    h.finish() | 1
}

fn hash_clip(c: &Clip) -> u64 {
    match c {
        Clip::Text(t) => hash(t),
        Clip::Files(paths) => {
            let mut h = std::collections::hash_map::DefaultHasher::new();
            "files".hash(&mut h);
            paths.hash(&mut h);
            h.finish() | 1
        }
        Clip::Image { hash, .. } => *hash,
    }
}

enum FilesCheck {
    User(Vec<std::path::PathBuf>),
    /// 本进程预暂存或虚拟挂载的对端文件：必须立即短路，禁止继续向下回退读取 Finder 文件图标位图
    Ours,
    None,
}

/// 剪贴板里复制的文件
fn get_files() -> Result<FilesCheck, arboard::Error> {
    match with_clipboard(|c| c.get().file_list()) {
        Ok(files) if !files.is_empty() => {
            if files.iter().all(|f| crate::clipfiles::is_our_path(f)) {
                Ok(FilesCheck::Ours)
            } else {
                Ok(FilesCheck::User(files))
            }
        }
        Ok(_) | Err(arboard::Error::ContentNotAvailable) => Ok(FilesCheck::None),
        // 有的平台上剪贴板里不是文件时报的是别的错误：当作没有文件，接着读文本或图片
        Err(arboard::Error::ConversionFailure) => Ok(FilesCheck::None),
        Err(e) => Err(e),
    }
}

/// 剪贴板里是什么：复制的文件 > 有效文本 > 原生内存图片。自己放进去的对方的文件不算（见模块说明）
fn read_clip() -> Result<Option<Clip>, arboard::Error> {
    if crate::clipfiles::is_ours() {
        return Ok(None);
    }
    for attempt in 0..3 {
        let read = get_files().and_then(|files| match files {
            FilesCheck::Ours => Ok(None),
            FilesCheck::User(files) => Ok(Some(Clip::Files(files))),
            FilesCheck::None => {
                let has_img = clipboard_img::has_native_image();
                match get_text() {
                    Ok(t) if is_meaningful_text(&t, has_img) => Ok(Some(Clip::Text(t))),
                    Ok(_) | Err(arboard::Error::ContentNotAvailable) => {
                        if !has_img && cfg!(any(windows, target_os = "macos")) {
                            Ok(None)
                        } else {
                            match clipboard_img::read_image() {
                                Ok(Some(img)) => Ok(Some(Clip::Image {
                                    png: img.png,
                                    width: img.width,
                                    height: img.height,
                                    hash: img.hash,
                                })),
                                Ok(None) => Ok(None),
                                Err(e) => Err(arboard::Error::Unknown { description: e }),
                            }
                        }
                    }
                    Err(e) => Err(e),
                }
            }
        });
        match read {
            Ok(c) => return Ok(c),
            Err(e) if attempt == 2 => return Err(e),
            // 其它程序正占用剪贴板，稍后重试；失败不能被缓存成这个序号没有内容。
            Err(_) => std::thread::sleep(Duration::from_millis(40)),
        }
    }
    unreachable!()
}

fn write_text(t: &str) -> Option<u32> {
    for _ in 0..3 {
        if set_text(t).is_ok() {
            return Some(sequence());
        }
        std::thread::sleep(Duration::from_millis(40));
    }
    None
}

fn write_image(png: &[u8]) -> Option<u32> {
    for _ in 0..3 {
        if let Some(seq) = clipboard_img::write_image_png(png) {
            return Some(seq);
        }
        std::thread::sleep(Duration::from_millis(40));
    }
    None
}

fn clear_clipboard() -> bool {
    for _ in 0..3 {
        if clear().is_ok() {
            return true;
        }
        std::thread::sleep(Duration::from_millis(40));
    }
    false
}

enum WriteOp {
    Text(String),
    Image { png: Bytes, hash: u64 },
    Clear,
}

/// 整个进程只有一个写入任务。正在写一项时，其余更新只保留最新的一项；
/// 通过单调递增的 `latest_gen` 保证异步拉取完成的旧图片绝不会晚于新文本/新文件覆盖剪贴板。
#[derive(Default)]
struct ClipboardWriter(Mutex<Writes>);

#[derive(Default)]
struct Writes {
    running: bool,
    latest_gen: u64,
    pending: Option<Update>,
}

struct Update {
    write_gen: u64,
    origin: u64,
    op: WriteOp,
    synced: Option<Weak<AtomicU64>>,
    transient: bool,
}

impl ClipboardWriter {
    fn busy(&self) -> bool {
        lock_unpoison(&self.0).running
    }

    /// 预留新的剪贴板写入代际（`apply_image`、`apply_files`、`Drop` 调用），使早先在途的异步图片拉取失效。
    fn reserve_gen(&self) -> u64 {
        let mut state = lock_unpoison(&self.0);
        state.latest_gen = state.latest_gen.wrapping_add(1);
        if state.pending.as_ref().is_some_and(|u| !u.transient) {
            state.pending = None;
        }
        state.latest_gen
    }

    /// true 表示调用方需要启动唯一的写任务。
    fn push(
        &self,
        op: WriteOp,
        origin: u64,
        synced: Option<&Arc<AtomicU64>>,
        transient: bool,
    ) -> bool {
        let mut state = lock_unpoison(&self.0);
        state.latest_gen = state.latest_gen.wrapping_add(1);
        let write_gen = state.latest_gen;
        state.pending = Some(Update {
            write_gen,
            origin,
            op,
            synced: synced.map(Arc::downgrade),
            transient,
        });
        !std::mem::replace(&mut state.running, true)
    }

    /// 仅当代际仍等于 `expected_gen` 时入队（`None` 表示已被更新的剪贴板操作取代，直接丢弃旧图片）。
    fn push_if_gen(
        &self,
        expected_gen: u64,
        origin: u64,
        op: WriteOp,
        synced: Option<&Arc<AtomicU64>>,
    ) -> Option<bool> {
        let mut state = lock_unpoison(&self.0);
        if state.latest_gen != expected_gen {
            return None;
        }
        state.pending = Some(Update {
            write_gen: expected_gen,
            origin,
            op,
            synced: synced.map(Arc::downgrade),
            transient: false,
        });
        Some(!std::mem::replace(&mut state.running, true))
    }

    fn drain(
        &self,
        mut write_txt: impl FnMut(&str) -> Option<u32>,
        mut write_img: impl FnMut(&[u8]) -> Option<u32>,
    ) {
        loop {
            let update = {
                let mut state = lock_unpoison(&self.0);
                match state.pending.take() {
                    Some(update) => update,
                    None => {
                        state.running = false;
                        return;
                    }
                }
            };
            if let Some(weak) = &update.synced {
                // 会话已经结束的、尚未开始的常规写入不再执行。
                let Some(synced) = weak.upgrade() else {
                    continue;
                };
                match &update.op {
                    WriteOp::Text(text) => {
                        if let Some(seq) = write_txt(text) {
                            let h = hash(text);
                            record_written(seq, h, update.origin);
                            // 仅在常规远端会话写入（非 TRANSIENT_ORIGIN）成功时记入历史，严格排除 MCP 瞬态凭据。
                            if !update.transient {
                                crate::clipboard_history::record(
                                    text,
                                    crate::clipboard_history::HistorySource::Remote,
                                );
                            }
                            // 仅当代际未被更新的写入/文件覆盖取代时更新 synced，避免在途写回覆盖 apply_files 重置后的状态。
                            if lock_unpoison(&self.0).latest_gen == update.write_gen {
                                synced.store(h, Ordering::Release);
                            }
                        } else {
                            tracing::debug!("writing the clipboard failed");
                        }
                    }
                    WriteOp::Image { png, hash: img_h } => {
                        if let Some(seq) = write_img(png) {
                            record_written(seq, *img_h, update.origin);
                            if lock_unpoison(&self.0).latest_gen == update.write_gen {
                                synced.store(*img_h, Ordering::Release);
                            }
                        } else {
                            tracing::debug!("writing clipboard image failed");
                        }
                    }
                    WriteOp::Clear => {}
                }
                continue;
            }
            if update.transient {
                suppress_transient_for(300);
            }
            match &update.op {
                WriteOp::Text(text) => {
                    if let Some(seq) = write_txt(text) {
                        if update.transient {
                            record_written(seq, hash(text), TRANSIENT_ORIGIN);
                        }
                    } else {
                        tracing::debug!("writing transient clipboard text failed");
                    }
                }
                WriteOp::Image { png, hash: img_h } => {
                    if let Some(seq) = write_img(png) {
                        if update.transient {
                            record_written(seq, *img_h, TRANSIENT_ORIGIN);
                        }
                    } else {
                        tracing::debug!("writing transient clipboard image failed");
                    }
                }
                WriteOp::Clear => {
                    if !clear_clipboard() {
                        tracing::debug!("clearing transient clipboard failed");
                    }
                }
            }
            if update.transient {
                suppress_transient_for(220);
            }
        }
    }
}

fn writer() -> &'static Arc<ClipboardWriter> {
    static WRITER: OnceLock<Arc<ClipboardWriter>> = OnceLock::new();
    WRITER.get_or_init(Arc::default)
}

/// 读取也只允许一个后台任务。所有会话共享按剪贴板序号缓存的结果；
/// poll 只取已经完成的结果，慢的系统调用不能暂停会话或堆积阻塞任务。
#[derive(Default)]
struct ClipboardReader(Mutex<Reads>);

type ReadResult = Result<Option<Arc<Clip>>, ()>;

#[derive(Default)]
struct Reads {
    latest: Option<(u32, Option<Arc<Clip>>)>,
    pending: Option<(u32, tokio::sync::oneshot::Receiver<ReadResult>)>,
}

impl ClipboardReader {
    fn poll(
        &self,
        seq: u32,
        read: impl FnOnce() -> Result<Option<Clip>, arboard::Error> + Send + 'static,
    ) -> Option<Option<Arc<Clip>>> {
        let mut state = lock_unpoison(&self.0);
        if let Some((at, rx)) = &mut state.pending {
            match rx.try_recv() {
                Ok(Ok(text)) => {
                    let at = *at;
                    state.latest = Some((at, text));
                    state.pending = None;
                }
                Err(tokio::sync::oneshot::error::TryRecvError::Empty) => {}
                Ok(Err(())) | Err(tokio::sync::oneshot::error::TryRecvError::Closed) => {
                    state.pending = None
                }
            }
        }
        if let Some((at, text)) = &state.latest
            && *at == seq
        {
            return Some(text.clone());
        }
        if state.pending.is_none() {
            let (tx, rx) = tokio::sync::oneshot::channel();
            state.pending = Some((seq, rx));
            tokio::task::spawn_blocking(move || {
                let clip = read()
                    .map(|clip| clip.and_then(filter_clip).map(Arc::new))
                    .map_err(|_| ());
                let _ = tx.send(clip);
            });
        }
        None
    }
    fn clear_cached_image(&self) {
        let mut state = lock_unpoison(&self.0);
        if let Some((_, Some(clip))) = &state.latest
            && matches!(clip.as_ref(), Clip::Image { .. })
        {
            state.latest = None;
        }
    }
}

fn reader() -> &'static ClipboardReader {
    static READER: OnceLock<ClipboardReader> = OnceLock::new();
    READER.get_or_init(ClipboardReader::default)
}

/// 单个会话的同步状态。
pub struct ClipSync {
    id: u64,
    last_seq: AtomicU32,
    synced: Arc<AtomicU64>,
    /// 最近放进本机剪贴板的对方的文件：会话结束时还在剪贴板里的话拿掉
    applied: Mutex<Option<RemoteOffer>>,
    /// 正在后台经文件流拉取的对端图片任务（被新内容取代或会话断开时立即中止）
    image_fetch: Mutex<Option<tokio::task::AbortHandle>>,
}

impl ClipSync {
    pub fn new() -> Self {
        // 从"当前状态"开始，只同步之后的变化
        Self {
            id: NEXT_SYNC_ID.fetch_add(1, Ordering::Relaxed),
            last_seq: AtomicU32::new(sequence()),
            synced: Arc::new(AtomicU64::new(0)),
            applied: Mutex::new(None),
            image_fetch: Mutex::new(None),
        }
    }

    fn cancel_image_fetch(&self) {
        if let Some(handle) = lock_unpoison(&self.image_fetch).take() {
            handle.abort();
        }
    }

    /// 本机剪贴板有新内容（文本、图片、复制的文件，且不是对端刚写入的）时返回它。
    pub fn poll(&mut self) -> Option<Clip> {
        // 写入过程中或 MCP 瞬态粘贴恢复窗口内不读取中间状态，避免将临时粘贴串回声同步给其他控制端会话。
        if writer().busy() || is_transient_suppressed() {
            return None;
        }
        let seq = sequence();
        if seq == self.last_seq.load(Ordering::Acquire) {
            return None;
        }
        // 本进程刚写完且当前会话已对齐该哈希时直接跳过，省去数 MB 图片的重复读取与解码；
        // 其他并发会话（synced != entry.hash）照常往下读取并转发；
        // 序号出现 +1/+2 归一化变化时仍读取内容并由 `is_echo` 判定，避免掩盖用户刚复制的新内容。
        let synced_hash = self.synced.load(Ordering::Acquire);
        if lock_unpoison(recent_writes()).should_skip_read(seq, synced_hash, Instant::now()) {
            self.last_seq.store(seq, Ordering::Release);
            return None;
        }
        let clip = reader().poll(seq, read_clip)?;
        if writer().busy() || sequence() != seq {
            return None;
        }
        self.last_seq.store(seq, Ordering::Release);
        let clip = clip?;
        let emit = {
            let recent = lock_unpoison(recent_writes());
            should_emit_read_clip(seq, &clip, self.id, &self.synced, &recent, Instant::now())
        };
        if !emit {
            return None;
        }
        if let Clip::Text(text) = clip.as_ref() {
            crate::clipboard_history::record(text, crate::clipboard_history::HistorySource::Local);
        }
        Some((*clip).clone())
    }

    /// 对方复制了文件：放进本机剪贴板（粘贴时才传，见 [`crate::clipfiles`]）
    pub fn apply_files(&self, offer: RemoteOffer) {
        self.cancel_image_fetch();
        let _ = writer().reserve_gen();
        // 之后本机再复制同样的东西也要同步过去
        self.synced.store(0, Ordering::Release);
        *lock_unpoison(&self.applied) = Some(offer.clone());
        crate::clipfiles::apply(offer);
        // 记录应用后的剪贴板序号，避免撤回或应用前的旧本机剪贴板条目被误当新内容回传。
        self.last_seq.store(sequence(), Ordering::Release);
    }

    /// 对方复制了内存图片：后台经文件通道拉取 PNG，校验像素哈希与写入代际后串行写入本机原生图片剪贴板。
    pub fn apply_image(&self, offer: RemoteOffer) {
        self.cancel_image_fetch();
        #[cfg(target_os = "macos")]
        if let Some(prev) = lock_unpoison(&self.applied).take() {
            crate::clipfiles::withdraw(&prev);
            self.last_seq.store(sequence(), Ordering::Release);
        }
        let write_gen = writer().reserve_gen();
        let origin = self.id;
        let synced = self.synced.clone();
        let rt = offer.runtime().clone();
        let task = rt.spawn(async move {
            let Ok(png) = offer.read_image_bytes().await else {
                return;
            };
            if !offer.is_current() {
                return;
            }
            if png.is_empty() || png.len() > MAX_CLIPBOARD_IMAGE_BYTES {
                log_oversized_payload("apply", "image", png.len(), MAX_CLIPBOARD_IMAGE_BYTES);
                return;
            }
            let png_for_decode = png.clone();
            let Ok(Ok((w, h, rgba))) = tokio::task::spawn_blocking(move || {
                clipboard_img::decode_png_checked(&png_for_decode)
            })
            .await
            else {
                tracing::debug!("ignoring malformed remote clipboard PNG");
                return;
            };
            let img_hash = clipboard_img::hash_rgba_canonical(w, h, &rgba);
            drop(rgba);
            if !offer.is_current() {
                return;
            }
            let writer = writer();
            if !writer.busy() && synced.load(Ordering::Acquire) == img_hash {
                return;
            }
            if let Some(true) = writer.push_if_gen(
                write_gen,
                origin,
                WriteOp::Image { png, hash: img_hash },
                Some(&synced),
            ) {
                let writer = writer.clone();
                tokio::task::spawn_blocking(move || writer.drain(write_text, write_image));
            }
        });
        *lock_unpoison(&self.image_fetch) = Some(task.abort_handle());
    }

    /// 串行写入对端的最新文本。只有写入成功才更新同步哈希；写入期间 poll 不回传中间状态。
    pub fn apply(&self, text: String) {
        if text.len() > MAX_CLIPBOARD_TEXT {
            log_oversized_payload("apply", "text", text.len(), MAX_CLIPBOARD_TEXT);
            return;
        }
        self.cancel_image_fetch();
        #[cfg(target_os = "macos")]
        if let Some(offer) = lock_unpoison(&self.applied).take() {
            crate::clipfiles::withdraw(&offer);
            self.last_seq.store(sequence(), Ordering::Release);
        }
        let writer = writer();
        if !writer.busy() && self.synced.load(Ordering::Acquire) == hash(&text) {
            return;
        }
        if writer.push(WriteOp::Text(text), self.id, Some(&self.synced), false) {
            let writer = writer.clone();
            tokio::task::spawn_blocking(move || writer.drain(write_text, write_image));
        }
    }
}

/// MCP 拟人化粘贴专用的瞬态写/清入口（与常规 `ClipSync::apply` 共用单写队列保证严格保序，并抑制其他会话回声）。
pub fn apply_transient_mcp(text: Option<String>) {
    if let Some(ref t) = text
        && t.len() > MAX_CLIPBOARD_TEXT
    {
        log_oversized_payload("apply_transient", "text", t.len(), MAX_CLIPBOARD_TEXT);
        return;
    }
    suppress_transient_for(650);
    let op = match text {
        Some(t) => WriteOp::Text(t),
        None => WriteOp::Clear,
    };
    let writer = writer();
    if writer.push(op, TRANSIENT_ORIGIN, None, true) {
        let writer = writer.clone();
        tokio::task::spawn_blocking(move || writer.drain(write_text, write_image));
    }
}

/// 控制端会话用它同步本机剪贴板（见 `airhand_link::controller::Frontend::Desktop`）
impl airhand_link::controller::ClipboardSync for ClipSync {
    fn poll(&mut self) -> Option<Clip> {
        ClipSync::poll(self)
    }

    fn apply(&self, text: String) {
        ClipSync::apply(self, text)
    }

    fn apply_files(&self, offer: RemoteOffer) {
        ClipSync::apply_files(self, offer)
    }

    fn apply_image(&self, offer: RemoteOffer) {
        ClipSync::apply_image(self, offer)
    }
}

impl Drop for ClipSync {
    /// 会话结束了：本机剪贴板里还是它的文件的话拿掉，并释放空闲图片缓存
    fn drop(&mut self) {
        self.cancel_image_fetch();
        let _ = writer().reserve_gen();
        if let Some(offer) = lock_unpoison(&self.applied).take() {
            crate::clipfiles::withdraw(&offer);
        }
        reader().clear_cached_image();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc;

    #[tokio::test]
    async fn stalled_clipboard_read_is_shared_and_never_blocks_polling() {
        let reader = ClipboardReader::default();
        let (started, ready) = tokio::sync::oneshot::channel();
        let (release, wait) = mpsc::channel();
        assert!(
            reader
                .poll(1, move || {
                    let _ = started.send(());
                    wait.recv().unwrap();
                    Ok(Some(Clip::Text("old".into())))
                })
                .is_none()
        );
        ready.await.unwrap();
        for _ in 0..100 {
            assert!(
                reader
                    .poll(2, || panic!("must not start another blocked read"))
                    .is_none()
            );
        }
        // 同一线程上的会话仍可处理心跳；序号变化后只发布新读数。
        tokio::task::yield_now().await;
        release.send(()).unwrap();
        let text = tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                if let Some(text) = reader.poll(2, || Ok(Some(Clip::Text("new".into())))) {
                    break text;
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        let new = Clip::Text("new".into());
        assert_eq!(text.as_deref(), Some(&new));
        assert_eq!(
            reader
                .poll(2, || panic!("reuse the same sequence"))
                .unwrap()
                .as_deref(),
            Some(&new)
        );
    }

    #[test]
    fn clipboard_writes_are_serial_and_keep_only_the_latest_pending_value() {
        let writer = Arc::new(ClipboardWriter::default());
        let synced = Arc::new(AtomicU64::new(0));
        assert!(writer.push(WriteOp::Text("A".into()), 1, Some(&synced), false));
        let (started, ready) = mpsc::channel();
        let (release, wait) = mpsc::channel();
        let w = writer.clone();
        let task = std::thread::spawn(move || {
            let mut written = Vec::new();
            w.drain(
                |text| {
                    if text == "A" {
                        started.send(()).unwrap();
                        wait.recv().unwrap();
                    }
                    written.push(text.to_string());
                    Some(10)
                },
                |_| Some(11),
            );
            written
        });
        ready.recv_timeout(Duration::from_secs(5)).unwrap();
        assert!(writer.busy());
        assert!(!writer.push(WriteOp::Text("B".into()), 1, Some(&synced), false));
        assert!(!writer.push(WriteOp::Text("C".into()), 1, Some(&synced), false));
        release.send(()).unwrap();
        assert_eq!(task.join().unwrap(), ["A", "C"]);
        assert_eq!(synced.load(Ordering::Acquire), hash("C"));
        assert!(!writer.busy());
        assert!(writer.push(WriteOp::Text("failed".into()), 1, Some(&synced), false));
        writer.drain(|_| None, |_| None);
        assert_eq!(synced.load(Ordering::Acquire), hash("C"));
        assert!(writer.push(WriteOp::Text("cancelled".into()), 1, Some(&synced), false));
        drop(synced);
        writer.drain(
            |_| panic!("a closed session must not write queued text"),
            |_| panic!("a closed session must not write queued image"),
        );
    }

    #[test]
    fn stale_async_image_completion_is_discarded_when_newer_text_arrives() {
        let writer = ClipboardWriter::default();
        let synced = Arc::new(AtomicU64::new(0));
        let img_gen = writer.reserve_gen();
        // Newer text arrives while image download was still finishing
        assert!(writer.push(WriteOp::Text("newer".into()), 1, Some(&synced), false));
        // Late async image completion must be rejected atomically
        assert_eq!(
            writer.push_if_gen(
                img_gen,
                1,
                WriteOp::Image {
                    png: Bytes::from_static(b"png"),
                    hash: 0x1235,
                },
                Some(&synced),
            ),
            None
        );
        let mut texts = Vec::new();
        writer.drain(
            |t| {
                texts.push(t.to_string());
                Some(22)
            },
            |_| panic!("stale image must never execute"),
        );
        assert_eq!(texts, ["newer"]);
        assert_eq!(synced.load(Ordering::Acquire), hash("newer"));
    }

    #[test]
    fn in_flight_write_does_not_clobber_synced_after_newer_generation_reserved() {
        let writer = Arc::new(ClipboardWriter::default());
        let synced = Arc::new(AtomicU64::new(0));
        assert!(writer.push(WriteOp::Text("old".into()), 1, Some(&synced), false));
        let (started, ready) = mpsc::channel();
        let (release, wait) = mpsc::channel();
        let w = writer.clone();
        let task = std::thread::spawn(move || {
            w.drain(
                |_| {
                    started.send(()).unwrap();
                    wait.recv().unwrap();
                    Some(50)
                },
                |_| None,
            );
        });
        ready.recv_timeout(Duration::from_secs(5)).unwrap();
        // Simulate apply_files() reserving a newer generation and clearing synced
        let _ = writer.reserve_gen();
        synced.store(0, Ordering::Release);
        release.send(()).unwrap();
        task.join().unwrap();
        assert_eq!(synced.load(Ordering::Acquire), 0);
    }

    #[test]
    fn recent_writes_suppresses_os_seq_bump_echo_without_blocking_user_copy_or_other_sessions() {
        let mut recent = RecentWrites::default();
        let t0 = Instant::now();
        let h_remote = hash("remote");
        let h_user = hash("user-new");
        let s1 = 101;
        let s2 = 202;

        recent.record(10, h_remote, s1, t0);

        // Exact seq fast-skip only matches when synced equals recorded hash within window
        assert!(recent.should_skip_read(10, h_remote, t0));
        assert!(!recent.should_skip_read(10, h_user, t0));
        assert!(!recent.should_skip_read(11, h_remote, t0));
        assert!(!recent.should_skip_read(10, h_remote, t0 + ECHO_WINDOW + Duration::from_millis(1)));

        // OS +1/+2 format normalization with identical hash is suppressed for originating session
        let s1_synced = AtomicU64::new(0);
        assert!(!should_emit_read_clip(
            10,
            &Clip::Text("remote".into()),
            s1,
            &s1_synced,
            &recent,
            t0 + Duration::from_millis(100),
        ));
        assert!(!should_emit_read_clip(
            11,
            &Clip::Text("remote".into()),
            s1,
            &s1_synced,
            &recent,
            t0 + Duration::from_millis(200),
        ));
        assert!(!should_emit_read_clip(
            12,
            &Clip::Text("remote".into()),
            s1,
            &s1_synced,
            &recent,
            t0 + Duration::from_millis(300),
        ));
        // Preserves cleared synced state so future intentional copy after window can still sync
        assert_eq!(s1_synced.load(Ordering::Acquire), 0);

        // Beyond +2 seq delta or after window, echo tracker expires
        assert!(!recent.is_echo(13, h_remote, s1, t0 + Duration::from_millis(100)));
        assert!(!recent.is_echo(11, h_remote, s1, t0 + ECHO_WINDOW + Duration::from_millis(1)));

        // Genuinely different content copied right after (+1 seq) is emitted immediately
        assert!(should_emit_read_clip(
            11,
            &Clip::Text("user-new".into()),
            s1,
            &s1_synced,
            &recent,
            t0 + Duration::from_millis(50),
        ));
        assert_eq!(s1_synced.load(Ordering::Acquire), h_user);

        // Another session still forwards the written content (Session 1 -> Host -> Session 2)
        let s2_synced = AtomicU64::new(0);
        assert!(should_emit_read_clip(
            11,
            &Clip::Text("remote".into()),
            s2,
            &s2_synced,
            &recent,
            t0 + Duration::from_millis(100),
        ));
        assert_eq!(s2_synced.load(Ordering::Acquire), h_remote);

        // u32::MAX wraparound +1/+2 tolerance (including 0)
        recent.record(u32::MAX, h_remote, s1, t0);
        assert!(recent.is_echo(0, h_remote, s1, t0 + Duration::from_millis(50)));
        assert!(recent.is_echo(1, h_remote, s1, t0 + Duration::from_millis(50)));
        assert!(recent.is_echo(u32::MAX.wrapping_add(1), h_remote, s1, t0));
        assert!(!recent.is_echo(2, h_remote, s1, t0 + Duration::from_millis(50)));

        // TRANSIENT_ORIGIN (used by set_text_from_history & apply_transient_mcp) suppresses echo across all sessions
        let h_hist = hash("from-history");
        recent.record(42, h_hist, TRANSIENT_ORIGIN, t0);
        assert!(recent.is_echo(42, h_hist, s1, t0 + Duration::from_millis(50)));
        assert!(recent.is_echo(42, h_hist, s2, t0 + Duration::from_millis(50)));
    }

    #[test]
    fn filter_clip_rejects_empty_and_oversized_text_and_images() {
        assert!(filter_clip(Clip::Text(String::new())).is_none());
        assert!(filter_clip(Clip::Text("a".repeat(MAX_CLIPBOARD_TEXT))).is_some());
        assert!(filter_clip(Clip::Text("a".repeat(MAX_CLIPBOARD_TEXT + 1))).is_none());

        let img_ok = Clip::Image {
            png: Bytes::from(vec![1u8; 16]),
            width: 1,
            height: 1,
            hash: 1,
        };
        let img_empty = Clip::Image {
            png: Bytes::new(),
            width: 1,
            height: 1,
            hash: 1,
        };
        let img_oversized = Clip::Image {
            png: Bytes::from(vec![1u8; MAX_CLIPBOARD_IMAGE_BYTES + 1]),
            width: 1,
            height: 1,
            hash: 1,
        };
        assert!(filter_clip(img_ok).is_some());
        assert!(filter_clip(img_empty).is_none());
        assert!(filter_clip(img_oversized).is_none());
    }

    #[test]
    fn meaningful_text_filter_handles_empty_and_ufffc_inline_image_placeholders() {
        assert!(!is_meaningful_text("", false));
        assert!(!is_meaningful_text("", true));
        // Pure whitespace without image is still valid copied text
        assert!(is_meaningful_text("   ", false));
        // U+FFFC / whitespace alongside an image is an inline-attachment placeholder, not real text
        assert!(!is_meaningful_text("\u{FFFC}", true));
        assert!(!is_meaningful_text(" \u{FFFC}\n\t ", true));
        // Real rich text or table cells alongside rendered bitmap remain text
        assert!(is_meaningful_text("Hello \u{FFFC} world", true));
        assert!(is_meaningful_text("12\t34\n56\t78", true));
    }
}

/// Linux：监听 CLIPBOARD 选择的所有者变化（XFIXES），每次变化计数加一，作用相当于 Windows 的剪贴板序号。
#[cfg(target_os = "linux")]
mod x11_watch {
    use std::sync::Once;
    use std::sync::atomic::{AtomicU32, Ordering};
    use std::time::Duration;

    use x11rb::connection::Connection;
    use x11rb::protocol::Event;
    use x11rb::protocol::xfixes::{ConnectionExt as _, SelectionEventMask};
    use x11rb::protocol::xproto::ConnectionExt as _;

    static SEQ: AtomicU32 = AtomicU32::new(1);
    static START: Once = Once::new();

    pub fn sequence() -> u32 {
        START.call_once(|| {
            let _ = std::thread::Builder::new()
                .name("airhand-clipboard".into())
                .spawn(|| {
                    let mut failures = 0u32;
                    loop {
                        if let Err(e) = watch() {
                            failures += 1;
                            if failures == 1 || failures.is_multiple_of(60) {
                                tracing::warn!("can't watch the clipboard: {e:#}");
                            }
                        }
                        // 连接断开：可能错过了变化，让下一次轮询重新读取
                        SEQ.fetch_add(1, Ordering::AcqRel);
                        std::thread::sleep(Duration::from_secs(5));
                    }
                });
        });
        SEQ.load(Ordering::Acquire)
    }

    fn watch() -> anyhow::Result<()> {
        let x = crate::host::x11::X11::connect()?;
        x.conn.xfixes_query_version(5, 0)?.reply()?;
        let atom = x.conn.intern_atom(false, b"CLIPBOARD")?.reply()?.atom;
        let mask = SelectionEventMask::SET_SELECTION_OWNER
            | SelectionEventMask::SELECTION_WINDOW_DESTROY
            | SelectionEventMask::SELECTION_CLIENT_CLOSE;
        x.conn.xfixes_select_selection_input(x.root(), atom, mask)?;
        x.conn.flush()?;
        loop {
            if let Event::XfixesSelectionNotify(_) = x.conn.wait_for_event()? {
                SEQ.fetch_add(1, Ordering::AcqRel);
            }
        }
    }
}
