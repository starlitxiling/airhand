//! Controller unlock attempts are serialized by session and device.
//!
//! Saved-secret and one-time manual unlock latches are decoupled so an explicit
//! manual attempt is never silently blocked by a stale saved-secret failure (and
//! vice versa). A secret-free diagnostic timeline is persisted to
//! `<config_dir>/logs/unlock.log` (rotated at `<= 128 KiB`).

use std::collections::HashSet;
use std::future::Future;
use std::path::Path;
use std::pin::Pin;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use airhand_link::Problem;
use airhand_link::console::{ConsoleUnlock, UnlockAction};
use airhand_link::controller::{Command, ControllerService};
use airhand_proto::session::{InputEvent, Platform, SystemStatusReply, TouchPhase};
use anyhow::{Result, anyhow, bail};
use serde::Serialize;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tracing::{info, warn};

use crate::mcp::{human, keys, store};

const MAX_UNLOCK_LOG_BYTES: u64 = 128 * 1024;
static LOG_WRITE_LOCK: Mutex<()> = Mutex::new(());

fn lock_unpoisoned<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum UnlockMode {
    Saved,
    Manual,
}

impl UnlockMode {
    fn as_str(self) -> &'static str {
        match self {
            UnlockMode::Saved => "saved",
            UnlockMode::Manual => "manual",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PrecheckOutcome {
    AlreadyUnlocked,
    NotLocked,
    UacPrompt,
    SasRequired,
    Proceed,
}

/// 纯函数锁屏前置状态判定（供生产流程与确定性模拟测试共用）
fn eval_desktop_precheck(
    locked: bool,
    user_logged_in: bool,
    uac_prompt: bool,
    sas_required: bool,
) -> PrecheckOutcome {
    if !locked && user_logged_in && !uac_prompt && !sas_required {
        return PrecheckOutcome::AlreadyUnlocked;
    }
    if uac_prompt {
        return PrecheckOutcome::UacPrompt;
    }
    if sas_required {
        return PrecheckOutcome::SasRequired;
    }
    if !locked {
        return PrecheckOutcome::NotLocked;
    }
    PrecheckOutcome::Proceed
}

/// 跨会话共享的解锁熔断器与单会话/单设备并发互斥锁。
/// `saved_failed` 与 `manual_failed` 分离保存，避免已保存凭据失败误拦截一次性手动解锁。
#[derive(Default)]
pub struct UnlockCoordinator {
    saved_failed: Mutex<HashSet<(String, [u8; 32])>>,
    manual_failed: Mutex<HashSet<(String, [u8; 32])>>,
    in_flight: Mutex<HashSet<(u32, String)>>,
}

struct InFlightGuard {
    coord: Arc<UnlockCoordinator>,
    key: (u32, String),
}

impl Drop for InFlightGuard {
    fn drop(&mut self) {
        lock_unpoisoned(&self.coord.in_flight).remove(&self.key);
    }
}

fn clean_code(code: &str) -> String {
    code.chars().filter(|c| c.is_ascii_digit()).collect()
}

/// 对控制码脱敏用于诊断日志（仅保留末 2 位数字，避免完整控制码落盘）
pub(crate) fn mask_code(code: &str) -> String {
    let clean = clean_code(code);
    if clean.is_empty() {
        return "<empty>".to_string();
    }
    let len = clean.len();
    if len <= 2 {
        return "*".repeat(len);
    }
    format!("{}{}", "*".repeat(len - 2), &clean[len - 2..])
}

fn secret_hash(secret: &str) -> [u8; 32] {
    let mut h = Sha256::new();
    h.update(secret.as_bytes());
    h.finalize().into()
}

impl UnlockCoordinator {
    pub fn new() -> Arc<Self> {
        Arc::new(Self::default())
    }

    fn latch_set(&self, mode: UnlockMode) -> &Mutex<HashSet<(String, [u8; 32])>> {
        match mode {
            UnlockMode::Saved => &self.saved_failed,
            UnlockMode::Manual => &self.manual_failed,
        }
    }

    #[cfg(test)]
    pub fn is_latched(&self, code: &str, secret: &str) -> bool {
        self.is_mode_latched(UnlockMode::Saved, code, secret)
    }

    fn is_mode_latched(&self, mode: UnlockMode, code: &str, secret: &str) -> bool {
        let key = (clean_code(code), secret_hash(secret));
        lock_unpoisoned(self.latch_set(mode)).contains(&key)
    }

    fn record_submission(
        &self,
        mode: UnlockMode,
        code: &str,
        secret: &str,
        platform: Platform,
        enter_queued: bool,
    ) {
        if platform == Platform::Windows || enter_queued {
            self.latch_failure(mode, code, secret);
        }
    }

    fn latch_failure(&self, mode: UnlockMode, code: &str, secret: &str) {
        let key = (clean_code(code), secret_hash(secret));
        lock_unpoisoned(self.latch_set(mode)).insert(key);
    }

    /// 显式更新或删除已保存解锁凭据后清除该设备的已保存凭据锁存（不影响一次性手动解锁锁存，也不触发自动重试）
    pub fn clear_saved_code(&self, code: &str) {
        let clean = clean_code(code);
        lock_unpoisoned(&self.saved_failed).retain(|(c, _)| c != &clean);
    }

    fn clear_all_for_code(&self, code: &str) {
        let clean = clean_code(code);
        lock_unpoisoned(&self.saved_failed).retain(|(c, _)| c != &clean);
        lock_unpoisoned(&self.manual_failed).retain(|(c, _)| c != &clean);
    }

    fn confirm_status(&self, code: &str, locked: bool, logged_in: bool, blocked: bool) -> bool {
        if locked || !logged_in || blocked {
            return false;
        }
        self.clear_all_for_code(code);
        true
    }

    fn try_acquire(self: &Arc<Self>, sid: u32, code: &str) -> Option<InFlightGuard> {
        let key = (sid, clean_code(code));
        let mut set = lock_unpoisoned(&self.in_flight);
        if !set.iter().any(|(id, device)| *id == sid || *device == key.1) {
            set.insert(key.clone());
            Some(InFlightGuard {
                coord: self.clone(),
                key,
            })
        } else {
            None
        }
    }
}

#[derive(Serialize)]
struct StatusSnapshot {
    locked: bool,
    logged_in: bool,
    uac: bool,
    sas: bool,
    caps: bool,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    settling: bool,
    desktop: String,
}

impl StatusSnapshot {
    fn from_reply(st: &SystemStatusReply) -> Self {
        Self {
            locked: st.locked,
            logged_in: st.user_logged_in,
            uac: st.uac_prompt,
            sas: st.sas_required,
            caps: st.caps_lock,
            settling: st.display_settling,
            desktop: st.desktop_name.clone(),
        }
    }
}

/// 严格脱敏的解锁时间线日志条目：禁止包含密码/PIN 明文、长度或哈希
#[derive(Serialize)]
struct UnlockLogEntry {
    ts: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    sid: Option<u32>,
    device: String,
    mode: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    platform: Option<&'static str>,
    event: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pre: Option<StatusSnapshot>,
    #[serde(skip_serializing_if = "Option::is_none")]
    post: Option<StatusSnapshot>,
    #[serde(skip_serializing_if = "Option::is_none")]
    step_ok: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    reason: Option<&'static str>,
}

fn platform_label(platform: Platform) -> &'static str {
    match platform {
        Platform::Windows => "windows",
        Platform::Mac => "mac",
        Platform::Android => "android",
        Platform::Linux => "linux",
        Platform::Unknown(_) => "unknown",
    }
}

/// 将 `SystemTime` 格式化为紧凑 UTC ISO-8601 时间戳（无外部日期库依赖）
fn format_utc_timestamp(now: SystemTime) -> String {
    let dur = now.duration_since(UNIX_EPOCH).unwrap_or_default();
    let total_secs = dur.as_secs();
    let millis = dur.subsec_millis();
    let days = (total_secs / 86_400) as i64;
    let secs_of_day = total_secs % 86_400;
    let hour = secs_of_day / 3_600;
    let minute = (secs_of_day % 3_600) / 60;
    let second = secs_of_day % 60;

    // Howard Hinnant's civil_from_days algorithm
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = y + i64::from(month <= 2);

    format!("{year:04}-{month:02}-{day:02}T{hour:02}:{minute:02}:{second:02}.{millis:03}Z")
}

fn append_log_line(path: &Path, line: &str, max_bytes: u64) -> Result<()> {
    use std::io::Write;

    if let Some(parent) = path.parent() {
        #[cfg(unix)]
        {
            use std::os::unix::fs::DirBuilderExt;
            std::fs::DirBuilder::new()
                .recursive(true)
                .mode(0o700)
                .create(parent)?;
        }
        #[cfg(not(unix))]
        std::fs::create_dir_all(parent)?;
    }

    let capped_line = if max_bytes > 1 && (line.len() as u64) + 1 > max_bytes {
        let mut end = (max_bytes - 1) as usize;
        while end > 0 && !line.is_char_boundary(end) {
            end -= 1;
        }
        &line[..end]
    } else {
        line
    };
    let incoming = capped_line.len() as u64 + 1;

    let current_len = std::fs::metadata(path).map(|m| m.len()).unwrap_or(0);
    if current_len > 0 && current_len.saturating_add(incoming) > max_bytes {
        let backup = path.with_extension("log.1");
        let _ = std::fs::rename(path, &backup);
    }

    let mut opts = std::fs::OpenOptions::new();
    opts.create(true).append(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    let mut f = opts.open(path)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = f.set_permissions(std::fs::Permissions::from_mode(0o600));
    }
    f.write_all(capped_line.as_bytes())?;
    f.write_all(b"\n")?;
    Ok(())
}

fn write_log_entry(entry: &UnlockLogEntry) {
    let Some(dir) = crate::config::dir() else {
        return;
    };
    let Ok(line) = serde_json::to_string(entry) else {
        return;
    };
    let path = dir.join("logs").join("unlock.log");
    let _guard = lock_unpoisoned(&LOG_WRITE_LOCK);
    if let Err(e) = append_log_line(&path, &line, MAX_UNLOCK_LOG_BYTES) {
        warn!(error = %format!("{e:#}"), "failed to persist unlock diagnostic log");
    }
}

#[allow(clippy::too_many_arguments)]
fn log_unlock_event(
    sid: Option<u32>,
    code: &str,
    mode: &'static str,
    platform: Option<Platform>,
    event: &'static str,
    pre: Option<&SystemStatusReply>,
    post: Option<&SystemStatusReply>,
    step_ok: Option<bool>,
    reason: Option<&'static str>,
) {
    let entry = UnlockLogEntry {
        ts: format_utc_timestamp(SystemTime::now()),
        sid,
        device: mask_code(code),
        mode,
        platform: platform.map(platform_label),
        event,
        pre: pre.map(StatusSnapshot::from_reply),
        post: post.map(StatusSnapshot::from_reply),
        step_ok,
        reason,
    };
    write_log_entry(&entry);
}

/// 记录保存/删除解锁凭据时的脱敏状态事件（绝不记录凭据内容、长度或哈希）
pub(crate) fn log_secret_event(
    code: &str,
    event: &'static str,
    ok: bool,
    reason: Option<&'static str>,
) {
    log_unlock_event(
        None,
        code,
        "secret_mgmt",
        None,
        event,
        None,
        None,
        Some(ok),
        reason,
    );
}

/// 注入到 `airhand_link::console::Setup::unlock` 的适配器
pub struct ConsoleUnlockRunner(pub Arc<UnlockCoordinator>);

impl ConsoleUnlock for ConsoleUnlockRunner {
    fn unlock_session(
        &self,
        svc: Arc<ControllerService>,
        sid: u32,
        code: String,
        platform: Platform,
        action: UnlockAction,
    ) -> Pin<Box<dyn Future<Output = Result<Value, Problem>> + Send>> {
        let check = matches!(action, UnlockAction::Check);
        let manual = match action {
            UnlockAction::Manual(text) => Some(zeroize::Zeroizing::new(text)),
            _ => None,
        };
        let coord = self.0.clone();
        Box::pin(async move {
            let mode_str = if check {
                "check"
            } else if manual.is_some() {
                "manual"
            } else {
                "saved"
            };
            let Some(_guard) = coord.try_acquire(sid, &code) else {
                log_unlock_event(
                    Some(sid),
                    &code,
                    mode_str,
                    Some(platform),
                    "in_progress",
                    None,
                    None,
                    Some(false),
                    Some("device_or_session_busy"),
                );
                return Ok(json!({ "status": "in_progress" }));
            };
            if check {
                let st = match svc.query_system_status(sid, Duration::from_secs(5)).await {
                    Ok(st) => st,
                    Err(e) => {
                        log_unlock_event(
                            Some(sid),
                            &code,
                            "check",
                            Some(platform),
                            "check_result",
                            None,
                            None,
                            Some(false),
                            Some("query_failed"),
                        );
                        return Err(e);
                    }
                };
                let confirmed = coord.confirm_status(
                    &code,
                    st.locked,
                    st.user_logged_in,
                    st.uac_prompt || st.sas_required,
                );
                log_unlock_event(
                    Some(sid),
                    &code,
                    "check",
                    Some(platform),
                    "check_result",
                    None,
                    Some(&st),
                    Some(confirmed),
                    if confirmed { None } else { Some("still_locked_or_blocked") },
                );
                info!(sid, confirmed, "application lock rechecked");
                return Ok(json!({
                    "status": if confirmed { "already_unlocked" } else { "unconfirmed" },
                    "systemStatus": st,
                }));
            }
            let res = match platform {
                Platform::Android => perform_android_pin_unlock(&svc, sid, &code).await,
                Platform::Windows | Platform::Mac => {
                    perform_desktop_unlock(&svc, sid, &code, platform, &coord, manual).await
                }
                Platform::Linux | Platform::Unknown(_) => {
                    log_unlock_event(
                        Some(sid),
                        &code,
                        mode_str,
                        Some(platform),
                        "aborted",
                        None,
                        None,
                        Some(false),
                        Some("unsupported_platform"),
                    );
                    Err(anyhow!("lock-screen auto-unlock is not supported on Linux hosts"))
                }
            };
            res.map_err(|e| Problem::failed(format!("{e:#}")))
        })
    }
}

fn ensure_can_inject(svc: &ControllerService, sid: u32) -> Result<()> {
    if !svc.has_session(sid) {
        bail!("session disconnected");
    }
    if svc.is_view_only(sid) {
        bail!("cannot unlock while View-Only mode is enabled");
    }
    Ok(())
}

async fn send_key_tap(svc: &ControllerService, sid: u32, code: &str) -> Result<()> {
    press_key(svc, sid, code)?;
    release_key(svc, sid, code).await
}

fn press_key(svc: &ControllerService, sid: u32, code: &str) -> Result<()> {
    ensure_can_inject(svc, sid)?;
    svc.command(Command::Input {
        sid,
        events: vec![InputEvent::Key {
            code: code.to_string(),
            down: true,
        }],
    })
    .map_err(|e| anyhow!("{e}"))
}

async fn release_key(svc: &ControllerService, sid: u32, code: &str) -> Result<()> {
    tokio::time::sleep(Duration::from_millis(58)).await;
    ensure_can_inject(svc, sid)?;
    svc.command(Command::Input {
        sid,
        events: vec![InputEvent::Key {
            code: code.to_string(),
            down: false,
        }],
    })
    .map_err(|e| anyhow!("{e}"))?;
    tokio::time::sleep(Duration::from_millis(45)).await;
    Ok(())
}

async fn send_chord(svc: &ControllerService, sid: u32, codes: &[&str]) -> Result<()> {
    if codes.is_empty() {
        return Ok(());
    }
    let mut pressed: Vec<&str> = Vec::with_capacity(codes.len());
    for (idx, &code) in codes.iter().enumerate() {
        ensure_can_inject(svc, sid)?;
        if let Err(e) = svc.command(Command::Input {
            sid,
            events: vec![InputEvent::Key {
                code: code.to_string(),
                down: true,
            }],
        }) {
            for p in pressed.into_iter().rev() {
                let _ = svc.command(Command::Input {
                    sid,
                    events: vec![InputEvent::Key {
                        code: p.to_string(),
                        down: false,
                    }],
                });
            }
            return Err(anyhow!("{e}"));
        }
        pressed.push(code);
        if idx + 1 < codes.len() {
            tokio::time::sleep(Duration::from_millis(45)).await;
        }
    }
    tokio::time::sleep(Duration::from_millis(65)).await;
    for (idx, &p) in pressed.iter().rev().enumerate() {
        ensure_can_inject(svc, sid)?;
        svc.command(Command::Input {
            sid,
            events: vec![InputEvent::Key {
                code: p.to_string(),
                down: false,
            }],
        })
        .map_err(|e| anyhow!("{e}"))?;
        if idx + 1 < pressed.len() {
            tokio::time::sleep(Duration::from_millis(32)).await;
        }
    }
    tokio::time::sleep(Duration::from_millis(55)).await;
    Ok(())
}

/// 生成供 Android 锁屏上滑使用的平滑插值触摸序列（克服 `InputService` 40ms 单段截断）
pub(crate) fn android_swipe_up_points(steps: usize) -> Vec<(f32, f32)> {
    let steps = steps.max(2);
    let start_y = 0.82f32;
    let end_y = 0.25f32;
    (0..=steps)
        .map(|i| {
            let t = i as f32 / steps as f32;
            (0.5f32, start_y + (end_y - start_y) * t)
        })
        .collect()
}

/// 桌面锁屏唤醒前导键序：
/// * Windows：`Escape` + `Space` 抬起 Spotlight 锁屏幕布；
/// * macOS：`Escape` 在锁屏页会直接熄屏并丢失 `loginwindow` 密码框焦点，改用无害修饰键 `ShiftLeft` 唤醒屏幕/屏保且绝不熄屏、不输入字符。
pub(crate) fn wake_curtain_steps(platform: Platform) -> &'static [(&'static str, u64)] {
    match platform {
        Platform::Mac => &[("ShiftLeft", 500)],
        _ => &[("Escape", 150), ("Space", 650)],
    }
}

pub(crate) const MAC_SETTLE_POLL_INTERVAL: Duration = Duration::from_millis(250);
pub(crate) const MAC_SETTLE_MAX_POLLS: usize = 26;
pub(crate) const MAC_PRE_ENTER_SETTLE_MS: u64 = 180;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ClearFieldStep {
    Tap(&'static str, u64),
    Chord(&'static [&'static str], u64),
}

/// 锁屏密码框清空与显隐唤醒键序（供 GUI 与 MCP 解锁共用）：
/// * macOS `LWDefaultScreenLockUI` 在刚唤醒/重配后默认隐藏密码框（`ShiftLeft` 仅发 `FlagsChanged` 不会展开密码框），
///   需先敲击无修饰 `Backspace` 触发 `showPasswordFieldMakingFirstResponder:` 并等待焦点与 `ABC` 安全输入源就绪，再全选清空残留圆点；
/// * Windows 保持 `Ctrl+A` → `Backspace`。
fn clear_field_steps(platform: Platform) -> &'static [ClearFieldStep] {
    const WIN_STEPS: &[ClearFieldStep] = &[
        ClearFieldStep::Chord(&["ControlLeft", "KeyA"], 40),
        ClearFieldStep::Tap("Backspace", 80),
    ];
    const MAC_STEPS: &[ClearFieldStep] = &[
        ClearFieldStep::Tap("Backspace", 180),
        ClearFieldStep::Chord(&["MetaLeft", "KeyA"], 40),
        ClearFieldStep::Tap("Backspace", 150),
    ];
    match platform {
        Platform::Mac => MAC_STEPS,
        _ => WIN_STEPS,
    }
}

pub(crate) async fn run_clear_field_steps(
    svc: &ControllerService,
    sid: u32,
    platform: Platform,
) -> std::result::Result<(), (anyhow::Error, &'static str)> {
    for step in clear_field_steps(platform) {
        match *step {
            ClearFieldStep::Tap(key, wait_ms) => {
                send_key_tap(svc, sid, key)
                    .await
                    .map_err(|e| (e, "backspace_failed"))?;
                tokio::time::sleep(Duration::from_millis(wait_ms)).await;
            }
            ClearFieldStep::Chord(keys, wait_ms) => {
                send_chord(svc, sid, keys)
                    .await
                    .map_err(|e| (e, "select_all_failed"))?;
                tokio::time::sleep(Duration::from_millis(wait_ms)).await;
            }
        }
    }
    Ok(())
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum MacSettleDecision {
    AlreadyUnlocked,
    Abort(&'static str),
    WaitMore,
    Proceed,
}

pub(crate) fn eval_mac_settle_poll(
    platform: Platform,
    st: &SystemStatusReply,
    timed_out: bool,
) -> MacSettleDecision {
    match eval_desktop_precheck(st.locked, st.user_logged_in, st.uac_prompt, st.sas_required) {
        PrecheckOutcome::AlreadyUnlocked => MacSettleDecision::AlreadyUnlocked,
        PrecheckOutcome::UacPrompt => MacSettleDecision::Abort("uac_prompt"),
        PrecheckOutcome::SasRequired => MacSettleDecision::Abort("sas_required"),
        PrecheckOutcome::NotLocked => MacSettleDecision::Abort("not_locked_unconfirmed"),
        PrecheckOutcome::Proceed => {
            if platform == Platform::Mac && (st.display_settling || !st.user_logged_in) {
                if !timed_out {
                    MacSettleDecision::WaitMore
                } else if !st.user_logged_in {
                    MacSettleDecision::Abort("off_console_timeout")
                } else {
                    MacSettleDecision::Proceed
                }
            } else {
                MacSettleDecision::Proceed
            }
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum MacPostTypeDecision {
    AlreadyUnlocked,
    RetryClean,
    AbortUnsubmitted(&'static str),
    SubmitEnter,
}

pub(crate) fn eval_mac_post_type(
    st: &SystemStatusReply,
    can_retry: bool,
) -> MacPostTypeDecision {
    match eval_desktop_precheck(st.locked, st.user_logged_in, st.uac_prompt, st.sas_required) {
        PrecheckOutcome::AlreadyUnlocked => MacPostTypeDecision::AlreadyUnlocked,
        PrecheckOutcome::UacPrompt => MacPostTypeDecision::AbortUnsubmitted("uac_prompt"),
        PrecheckOutcome::SasRequired => MacPostTypeDecision::AbortUnsubmitted("sas_required"),
        PrecheckOutcome::NotLocked => MacPostTypeDecision::AbortUnsubmitted("not_locked_unconfirmed"),
        PrecheckOutcome::Proceed => {
            if st.display_settling || !st.user_logged_in {
                if can_retry {
                    MacPostTypeDecision::RetryClean
                } else {
                    MacPostTypeDecision::AbortUnsubmitted("display_reconfigured_during_typing")
                }
            } else {
                MacPostTypeDecision::SubmitEnter
            }
        }
    }
}

/// 桌面控制台解锁 Windows / macOS 锁屏（与 MCP 解锁逻辑完全一致，saved/manual 熔断互不干扰）
pub async fn perform_desktop_unlock(
    svc: &ControllerService,
    sid: u32,
    code: &str,
    platform: Platform,
    coord: &UnlockCoordinator,
    manual: Option<zeroize::Zeroizing<String>>,
) -> Result<Value> {
    let mode = if manual.is_some() {
        UnlockMode::Manual
    } else {
        UnlockMode::Saved
    };
    let mode_str = mode.as_str();

    if let Err(e) = ensure_can_inject(svc, sid) {
        let reason = if !svc.has_session(sid) {
            "disconnected"
        } else {
            "view_only"
        };
        log_unlock_event(
            Some(sid),
            code,
            mode_str,
            Some(platform),
            "aborted",
            None,
            None,
            Some(false),
            Some(reason),
        );
        return Err(e);
    }

    let st0 = match svc.query_system_status(sid, Duration::from_secs(5)).await {
        Ok(st) => st,
        Err(e) => {
            log_unlock_event(
                Some(sid),
                code,
                mode_str,
                Some(platform),
                "pre_check",
                None,
                None,
                Some(false),
                Some("query_timeout"),
            );
            return Err(anyhow!("failed to verify lock state: {e}"));
        }
    };
    log_unlock_event(
        Some(sid),
        code,
        mode_str,
        Some(platform),
        "pre_check",
        Some(&st0),
        None,
        Some(true),
        None,
    );

    match eval_desktop_precheck(st0.locked, st0.user_logged_in, st0.uac_prompt, st0.sas_required) {
        PrecheckOutcome::AlreadyUnlocked => {
            coord.confirm_status(code, st0.locked, st0.user_logged_in, false);
            log_unlock_event(
                Some(sid),
                code,
                mode_str,
                Some(platform),
                "already_unlocked",
                Some(&st0),
                Some(&st0),
                Some(true),
                None,
            );
            return Ok(json!({
                "status": "already_unlocked",
                "systemStatus": st0,
            }));
        }
        PrecheckOutcome::NotLocked => {
            log_unlock_event(
                Some(sid),
                code,
                mode_str,
                Some(platform),
                "aborted",
                Some(&st0),
                None,
                Some(false),
                Some("not_locked_unconfirmed"),
            );
            bail!("unlock_not_submitted");
        }
        PrecheckOutcome::UacPrompt => {
            log_unlock_event(
                Some(sid),
                code,
                mode_str,
                Some(platform),
                "aborted",
                Some(&st0),
                None,
                Some(false),
                Some("uac_prompt"),
            );
            bail!("remote desktop is showing a UAC elevation dialog; refusing to fill password");
        }
        PrecheckOutcome::SasRequired => {
            log_unlock_event(
                Some(sid),
                code,
                mode_str,
                Some(platform),
                "aborted",
                Some(&st0),
                None,
                Some(false),
                Some("sas_required"),
            );
            bail!("remote Windows requires Ctrl+Alt+Del before sign-in");
        }
        PrecheckOutcome::Proceed => {}
    }

    let temporary = mode == UnlockMode::Manual;
    let secret = match manual {
        Some(text) if text.is_empty() || text.len() > 1024 || text.chars().any(char::is_control) => {
            log_unlock_event(
                Some(sid),
                code,
                mode_str,
                Some(platform),
                "aborted",
                Some(&st0),
                None,
                Some(false),
                Some("invalid_manual_input"),
            );
            bail!("invalid manual password");
        }
        Some(text) => text,
        None => match store::load_unlock_secret(code) {
            Ok(Some(s)) => s,
            Ok(None) => {
                log_unlock_event(
                    Some(sid),
                    code,
                    mode_str,
                    Some(platform),
                    "aborted",
                    Some(&st0),
                    None,
                    Some(false),
                    Some("no_saved_secret"),
                );
                bail!("no encrypted unlock credential saved for this device");
            }
            Err(e) => {
                log_unlock_event(
                    Some(sid),
                    code,
                    mode_str,
                    Some(platform),
                    "aborted",
                    Some(&st0),
                    None,
                    Some(false),
                    Some("vault_error"),
                );
                return Err(e);
            }
        },
    };

    if coord.is_mode_latched(mode, code, &secret) {
        warn!(sid, temporary, "unlock blocked before submission");
        log_unlock_event(
            Some(sid),
            code,
            mode_str,
            Some(platform),
            "blocked_latched",
            Some(&st0),
            None,
            Some(false),
            Some("unlock_latched"),
        );
        bail!("unlock_latched");
    }

    info!(
        sid,
        ?platform,
        temporary,
        caps_lock = st0.caps_lock,
        desktop = %st0.desktop_name,
        "desktop unlock starting"
    );
    log_unlock_event(
        Some(sid),
        code,
        mode_str,
        Some(platform),
        "attempt_start",
        Some(&st0),
        None,
        Some(true),
        None,
    );

    // 1. Lift Windows Spotlight curtain / gently wake macOS lock screen without sleeping display
    for &(key, wait_ms) in wake_curtain_steps(platform) {
        if let Err(e) = send_key_tap(svc, sid, key).await {
            log_unlock_event(
                Some(sid),
                code,
                mode_str,
                Some(platform),
                "wake_curtain",
                Some(&st0),
                None,
                Some(false),
                Some("input_failed"),
            );
            return Err(e);
        }
        tokio::time::sleep(Duration::from_millis(wait_ms)).await;
    }
    log_unlock_event(
        Some(sid),
        code,
        mode_str,
        Some(platform),
        "wake_curtain",
        Some(&st0),
        None,
        Some(true),
        None,
    );

    // 2. Re-check status (passwordless unlock, UAC switch, CapsLock state, and macOS display wake/HPD settle)
    let max_settle_polls = if platform == Platform::Mac {
        MAC_SETTLE_MAX_POLLS
    } else {
        0
    };
    let mut st1 = None;
    for poll_idx in 0..=max_settle_polls {
        if let Err(e) = ensure_can_inject(svc, sid) {
            log_unlock_event(
                Some(sid),
                code,
                mode_str,
                Some(platform),
                "aborted",
                Some(&st0),
                None,
                Some(false),
                Some("cannot_inject_after_wake"),
            );
            return Err(e);
        }
        let st_cur = match svc.query_system_status(sid, Duration::from_secs(5)).await {
            Ok(st) => st,
            Err(e) => {
                log_unlock_event(
                    Some(sid),
                    code,
                    mode_str,
                    Some(platform),
                    "recheck_status",
                    Some(&st0),
                    None,
                    Some(false),
                    Some("query_timeout"),
                );
                return Err(anyhow!("failed to re-check lock state: {e}"));
            }
        };
        if poll_idx == 0 {
            log_unlock_event(
                Some(sid),
                code,
                mode_str,
                Some(platform),
                "recheck_status",
                Some(&st0),
                Some(&st_cur),
                Some(true),
                None,
            );
        }
        match eval_mac_settle_poll(platform, &st_cur, poll_idx >= max_settle_polls) {
            MacSettleDecision::AlreadyUnlocked => {
                coord.confirm_status(code, st_cur.locked, st_cur.user_logged_in, false);
                log_unlock_event(
                    Some(sid),
                    code,
                    mode_str,
                    Some(platform),
                    "unlocked_curtain_dismiss",
                    Some(&st0),
                    Some(&st_cur),
                    Some(true),
                    None,
                );
                return Ok(json!({
                    "status": "unlocked",
                    "method": "curtain_dismiss",
                    "systemStatus": st_cur,
                }));
            }
            MacSettleDecision::Abort(reason) => {
                log_unlock_event(
                    Some(sid),
                    code,
                    mode_str,
                    Some(platform),
                    "aborted",
                    Some(&st0),
                    Some(&st_cur),
                    Some(false),
                    Some(reason),
                );
                if reason == "off_console_timeout" {
                    bail!("unlock_not_submitted");
                }
                bail!("remote desktop requires local confirmation; aborting unlock");
            }
            MacSettleDecision::WaitMore => {
                tokio::time::sleep(MAC_SETTLE_POLL_INTERVAL).await;
            }
            MacSettleDecision::Proceed => {
                if poll_idx > 0 {
                    log_unlock_event(
                        Some(sid),
                        code,
                        mode_str,
                        Some(platform),
                        "display_settled",
                        Some(&st0),
                        Some(&st_cur),
                        Some(true),
                        None,
                    );
                }
                st1 = Some(st_cur);
                break;
            }
        }
    }
    let mut st1 = st1.expect("settle loop terminates on max_settle_polls");
    if st1.caps_lock {
        if let Err(e) = send_key_tap(svc, sid, "CapsLock").await {
            log_unlock_event(
                Some(sid),
                code,
                mode_str,
                Some(platform),
                "capslock_toggle",
                Some(&st0),
                Some(&st1),
                Some(false),
                Some("input_failed"),
            );
            return Err(e);
        }
        log_unlock_event(
            Some(sid),
            code,
            mode_str,
            Some(platform),
            "capslock_toggle",
            Some(&st0),
            Some(&st1),
            Some(true),
            Some("caps_lock_on"),
        );
        tokio::time::sleep(Duration::from_millis(100)).await;
    }

    // 3 & 4. Clear password field and inject full credential; on macOS, verify via post-type
    // control-stream barrier that no mid-typing display HPD hotplug truncated the password before Enter.
    let max_type_attempts = if platform == Platform::Mac { 2 } else { 1 };
    for type_attempt in 0..max_type_attempts {
        if type_attempt > 0 {
            let mut settled = None;
            for poll_idx in 0..=MAC_SETTLE_MAX_POLLS {
                if let Err(e) = ensure_can_inject(svc, sid) {
                    log_unlock_event(
                        Some(sid),
                        code,
                        mode_str,
                        Some(platform),
                        "aborted",
                        Some(&st0),
                        Some(&st1),
                        Some(false),
                        Some("cannot_inject"),
                    );
                    return Err(e);
                }
                let st_cur = match svc.query_system_status(sid, Duration::from_secs(5)).await {
                    Ok(st) => st,
                    Err(_) => {
                        log_unlock_event(
                            Some(sid),
                            code,
                            mode_str,
                            Some(platform),
                            "aborted",
                            Some(&st0),
                            Some(&st1),
                            Some(false),
                            Some("query_timeout"),
                        );
                        bail!("unlock_not_submitted");
                    }
                };
                match eval_mac_settle_poll(platform, &st_cur, poll_idx >= MAC_SETTLE_MAX_POLLS) {
                    MacSettleDecision::AlreadyUnlocked => {
                        coord.confirm_status(code, st_cur.locked, st_cur.user_logged_in, false);
                        log_unlock_event(
                            Some(sid),
                            code,
                            mode_str,
                            Some(platform),
                            "unlocked_curtain_dismiss",
                            Some(&st0),
                            Some(&st_cur),
                            Some(true),
                            None,
                        );
                        return Ok(json!({
                            "status": "unlocked",
                            "method": "curtain_dismiss",
                            "systemStatus": st_cur,
                        }));
                    }
                    MacSettleDecision::Abort(reason) => {
                        log_unlock_event(
                            Some(sid),
                            code,
                            mode_str,
                            Some(platform),
                            "aborted",
                            Some(&st0),
                            Some(&st_cur),
                            Some(false),
                            Some(reason),
                        );
                        bail!("unlock_not_submitted");
                    }
                    MacSettleDecision::WaitMore => {
                        tokio::time::sleep(MAC_SETTLE_POLL_INTERVAL).await;
                    }
                    MacSettleDecision::Proceed => {
                        settled = Some(st_cur);
                        break;
                    }
                }
            }
            st1 = settled.expect("retry settle loop terminates");
        }

        if let Err((e, reason)) = run_clear_field_steps(svc, sid, platform).await {
            log_unlock_event(
                Some(sid),
                code,
                mode_str,
                Some(platform),
                "clear_field",
                Some(&st0),
                Some(&st1),
                Some(false),
                Some(reason),
            );
            return Err(e);
        }
        log_unlock_event(
            Some(sid),
            code,
            mode_str,
            Some(platform),
            "clear_field",
            Some(&st0),
            Some(&st1),
            Some(true),
            None,
        );

        if let Err(e) = ensure_can_inject(svc, sid) {
            log_unlock_event(
                Some(sid),
                code,
                mode_str,
                Some(platform),
                "type_credential",
                Some(&st0),
                Some(&st1),
                Some(false),
                Some("cannot_inject"),
            );
            return Err(e);
        }
        let type_res: Result<()> = if secret.is_ascii() {
            human::type_ascii_scancodes(svc, sid, &secret).await
        } else {
            let mut r = Ok(());
            for ch in secret.chars() {
                if let Err(e) = ensure_can_inject(svc, sid) {
                    r = Err(e);
                    break;
                }
                let evs = keys::char_to_key_events(ch);
                if let Err(e) = svc.command(Command::Input { sid, events: evs }) {
                    r = Err(anyhow!("{e}"));
                    break;
                }
                tokio::time::sleep(Duration::from_millis(55)).await;
            }
            r
        };
        if let Err(e) = type_res {
            log_unlock_event(
                Some(sid),
                code,
                mode_str,
                Some(platform),
                "type_credential",
                Some(&st0),
                Some(&st1),
                Some(false),
                Some("input_failed"),
            );
            return Err(e);
        }
        log_unlock_event(
            Some(sid),
            code,
            mode_str,
            Some(platform),
            "type_credential",
            Some(&st0),
            Some(&st1),
            Some(true),
            None,
        );

        if platform != Platform::Mac {
            break;
        }

        tokio::time::sleep(Duration::from_millis(MAC_PRE_ENTER_SETTLE_MS)).await;
        if ensure_can_inject(svc, sid).is_err() {
            log_unlock_event(
                Some(sid),
                code,
                mode_str,
                Some(platform),
                "pre_submit_verify",
                Some(&st0),
                Some(&st1),
                Some(false),
                Some("cannot_inject"),
            );
            bail!("unlock_not_submitted");
        }
        let st_post = match svc.query_system_status(sid, Duration::from_secs(5)).await {
            Ok(st) => st,
            Err(_) => {
                log_unlock_event(
                    Some(sid),
                    code,
                    mode_str,
                    Some(platform),
                    "pre_submit_verify",
                    Some(&st0),
                    Some(&st1),
                    Some(false),
                    Some("query_timeout"),
                );
                bail!("unlock_not_submitted");
            }
        };
        match eval_mac_post_type(&st_post, type_attempt + 1 < max_type_attempts) {
            MacPostTypeDecision::AlreadyUnlocked => {
                coord.confirm_status(code, st_post.locked, st_post.user_logged_in, false);
                log_unlock_event(
                    Some(sid),
                    code,
                    mode_str,
                    Some(platform),
                    "unlocked_curtain_dismiss",
                    Some(&st0),
                    Some(&st_post),
                    Some(true),
                    None,
                );
                return Ok(json!({
                    "status": "unlocked",
                    "method": "curtain_dismiss",
                    "systemStatus": st_post,
                }));
            }
            MacPostTypeDecision::RetryClean => {
                log_unlock_event(
                    Some(sid),
                    code,
                    mode_str,
                    Some(platform),
                    "retype_after_display_reconfig",
                    Some(&st0),
                    Some(&st_post),
                    Some(true),
                    None,
                );
                st1 = st_post;
            }
            MacPostTypeDecision::AbortUnsubmitted(reason) => {
                if st_post.locked && st_post.user_logged_in {
                    let _ = run_clear_field_steps(svc, sid, platform).await;
                }
                log_unlock_event(
                    Some(sid),
                    code,
                    mode_str,
                    Some(platform),
                    "aborted",
                    Some(&st0),
                    Some(&st_post),
                    Some(false),
                    Some(reason),
                );
                bail!("unlock_not_submitted");
            }
            MacPostTypeDecision::SubmitEnter => {
                st1 = st_post;
                break;
            }
        }
    }

    // Windows Hello may submit a PIN before the next status query.
    coord.record_submission(mode, code, &secret, platform, false);
    if platform == Platform::Windows {
        tokio::time::sleep(Duration::from_millis(400)).await;
        if ensure_can_inject(svc, sid).is_err() {
            log_unlock_event(
                Some(sid),
                code,
                mode_str,
                Some(platform),
                "pin_auto_submit_check",
                Some(&st0),
                None,
                Some(false),
                Some("cannot_inject"),
            );
            bail!("unlock_unconfirmed");
        }
        let st2 = match svc.query_system_status(sid, Duration::from_secs(5)).await {
            Ok(st) => st,
            Err(_) => {
                log_unlock_event(
                    Some(sid),
                    code,
                    mode_str,
                    Some(platform),
                    "pin_auto_submit_check",
                    Some(&st0),
                    None,
                    Some(false),
                    Some("query_timeout"),
                );
                bail!("unlock_unconfirmed");
            }
        };
        if coord.confirm_status(
            code,
            st2.locked,
            st2.user_logged_in,
            st2.uac_prompt || st2.sas_required,
        ) {
            log_unlock_event(
                Some(sid),
                code,
                mode_str,
                Some(platform),
                "unlocked_pin_auto_submit",
                Some(&st0),
                Some(&st2),
                Some(true),
                None,
            );
            return Ok(json!({
                "status": "unlocked",
                "method": "pin_auto_submit",
                "systemStatus": st2,
            }));
        }
        if !st2.locked || st2.uac_prompt || st2.sas_required {
            log_unlock_event(
                Some(sid),
                code,
                mode_str,
                Some(platform),
                "pin_auto_submit_check",
                Some(&st0),
                Some(&st2),
                Some(false),
                Some("unlock_unconfirmed"),
            );
            bail!("unlock_unconfirmed");
        }
    } else if platform != Platform::Mac {
        tokio::time::sleep(Duration::from_millis(120)).await;
    }

    // Once key-down is queued, even a missing key-up cannot rule out submission.
    if press_key(svc, sid, "Enter").is_err() {
        let reason = if platform == Platform::Windows {
            "unlock_unconfirmed"
        } else {
            "unlock_not_submitted"
        };
        log_unlock_event(
            Some(sid),
            code,
            mode_str,
            Some(platform),
            "enter_queued",
            Some(&st0),
            Some(&st1),
            Some(false),
            Some(reason),
        );
        bail!("{reason}");
    }
    if platform != Platform::Windows {
        coord.record_submission(mode, code, &secret, platform, true);
    }
    log_unlock_event(
        Some(sid),
        code,
        mode_str,
        Some(platform),
        "enter_queued",
        Some(&st0),
        Some(&st1),
        Some(true),
        None,
    );
    info!(sid, temporary, "unlock awaiting confirmation");
    if release_key(svc, sid, "Enter").await.is_err() {
        log_unlock_event(
            Some(sid),
            code,
            mode_str,
            Some(platform),
            "enter_released",
            Some(&st0),
            Some(&st1),
            Some(false),
            Some("unlock_unconfirmed"),
        );
        bail!("unlock_unconfirmed");
    }
    let mut last_post: Option<SystemStatusReply> = None;
    for _ in 0..25 {
        tokio::time::sleep(Duration::from_millis(400)).await;
        if ensure_can_inject(svc, sid).is_err() {
            log_unlock_event(
                Some(sid),
                code,
                mode_str,
                Some(platform),
                "await_confirm_abort",
                Some(&st0),
                last_post.as_ref(),
                Some(false),
                Some("disconnected_or_view_only"),
            );
            bail!("unlock_unconfirmed");
        }
        let st = match svc.query_system_status(sid, Duration::from_secs(5)).await {
            Ok(st) => st,
            Err(_) => {
                log_unlock_event(
                    Some(sid),
                    code,
                    mode_str,
                    Some(platform),
                    "await_confirm_abort",
                    Some(&st0),
                    last_post.as_ref(),
                    Some(false),
                    Some("query_timeout"),
                );
                bail!("unlock_unconfirmed");
            }
        };
        if coord.confirm_status(
            code,
            st.locked,
            st.user_logged_in,
            st.uac_prompt || st.sas_required,
        ) {
            info!(sid, ?platform, "desktop unlock succeeded via enter_submit");
            log_unlock_event(
                Some(sid),
                code,
                mode_str,
                Some(platform),
                "await_confirm_ok",
                Some(&st0),
                Some(&st),
                Some(true),
                None,
            );
            return Ok(json!({
                "status": "unlocked",
                "method": "enter_submit",
                "systemStatus": st,
            }));
        }
        last_post = Some(st);
    }

    warn!(
        sid,
        ?platform,
        "unlock confirmation timed out; protection remains active"
    );
    log_unlock_event(
        Some(sid),
        code,
        mode_str,
        Some(platform),
        "await_confirm_timeout",
        Some(&st0),
        last_post.as_ref(),
        Some(false),
        Some("unlock_unconfirmed"),
    );
    bail!("unlock_unconfirmed")
}

/// 桌面控制台手动触发 Android 手机解锁 PIN 填充（绝不自动触发，避免误输入普通输入框）
pub async fn perform_android_pin_unlock(
    svc: &ControllerService,
    sid: u32,
    code: &str,
) -> Result<Value> {
    if let Err(e) = ensure_can_inject(svc, sid) {
        log_unlock_event(
            Some(sid),
            code,
            "android_pin",
            Some(Platform::Android),
            "aborted",
            None,
            None,
            Some(false),
            Some("cannot_inject"),
        );
        return Err(e);
    }

    let Some(secret) = store::load_unlock_secret(code).map_err(|e| {
        log_unlock_event(
            Some(sid),
            code,
            "android_pin",
            Some(Platform::Android),
            "aborted",
            None,
            None,
            Some(false),
            Some("vault_error"),
        );
        e
    })?
    else {
        log_unlock_event(
            Some(sid),
            code,
            "android_pin",
            Some(Platform::Android),
            "aborted",
            None,
            None,
            Some(false),
            Some("no_saved_secret"),
        );
        bail!("no encrypted unlock PIN saved for this phone");
    };

    // 1. Smoothly swipe up to dismiss Android lock curtain (11 paced Move steps * 20ms ≈ 220ms)
    let pts = android_swipe_up_points(11);
    for (idx, (x, y)) in pts.iter().enumerate() {
        ensure_can_inject(svc, sid)?;
        let phase = if idx == 0 {
            TouchPhase::Down
        } else if idx + 1 == pts.len() {
            TouchPhase::Up
        } else {
            TouchPhase::Move
        };
        svc.command(Command::Input {
            sid,
            events: vec![InputEvent::Touch {
                id: 1,
                phase,
                x: *x,
                y: *y,
            }],
        })
        .map_err(|e| anyhow!("{e}"))?;
        if idx + 1 < pts.len() {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }
    log_unlock_event(
        Some(sid),
        code,
        "android_pin",
        Some(Platform::Android),
        "android_swipe",
        None,
        None,
        Some(true),
        None,
    );

    // Wait for Keyguard PIN keypad / password prompt animation
    tokio::time::sleep(Duration::from_millis(550)).await;

    // 2. Inject PIN digits / password characters (Android InputService handles both IME & Keyguard keypad)
    for ch in secret.chars() {
        ensure_can_inject(svc, sid)?;
        let evs = keys::char_to_key_events(ch);
        svc.command(Command::Input { sid, events: evs })
            .map_err(|e| anyhow!("{e}"))?;
        tokio::time::sleep(Duration::from_millis(90)).await;
    }

    // 3. Tap Enter for PINs / passwords that do not auto-confirm
    tokio::time::sleep(Duration::from_millis(120)).await;
    send_key_tap(svc, sid, "Enter").await?;
    log_unlock_event(
        Some(sid),
        code,
        "android_pin",
        Some(Platform::Android),
        "android_enter",
        None,
        None,
        Some(true),
        None,
    );

    Ok(json!({
        "status": "sent",
        "method": "android_pin",
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicU64, Ordering};

    struct TestDir(PathBuf);

    impl TestDir {
        fn new(label: &str) -> Self {
            static SEQ: AtomicU64 = AtomicU64::new(0);
            let dir = std::env::temp_dir().join(format!(
                "airhand-unlock-test-{label}-{}-{}",
                std::process::id(),
                SEQ.fetch_add(1, Ordering::Relaxed)
            ));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).unwrap();
            Self(dir)
        }
    }

    impl Drop for TestDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn circuit_breaker_latches_and_clears_per_device_and_mode() {
        let coord = UnlockCoordinator::new();
        assert!(!coord.is_latched("620 796", "secret1"));
        coord.latch_failure(UnlockMode::Saved, "620 796", "secret1");
        assert!(coord.is_latched("620796", "secret1"));
        // Manual mode is decoupled from saved latch
        assert!(!coord.is_mode_latched(UnlockMode::Manual, "620796", "secret1"));
        // Changing password immediately unlatches
        assert!(!coord.is_latched("620796", "secret2"));

        coord.latch_failure(UnlockMode::Manual, "620796", "secret3");
        assert!(coord.is_mode_latched(UnlockMode::Manual, "620796", "secret3"));
        assert!(!coord.is_latched("620796", "secret3"));

        assert!(coord.confirm_status("620796", false, true, false));
        assert!(!coord.is_latched("620796", "secret1"));
        assert!(!coord.is_mode_latched(UnlockMode::Manual, "620796", "secret3"));
    }

    #[test]
    fn clear_saved_code_only_resets_saved_latch() {
        let coord = UnlockCoordinator::new();
        coord.latch_failure(UnlockMode::Saved, "620 796", "saved_pw");
        coord.latch_failure(UnlockMode::Manual, "620 796", "manual_pw");
        coord.latch_failure(UnlockMode::Saved, "931258", "other_pw");

        coord.clear_saved_code("620796");

        assert!(!coord.is_mode_latched(UnlockMode::Saved, "620796", "saved_pw"));
        assert!(coord.is_mode_latched(UnlockMode::Manual, "620796", "manual_pw"));
        assert!(coord.is_mode_latched(UnlockMode::Saved, "931258", "other_pw"));
    }

    #[test]
    fn poisoned_mutex_does_not_panic_coordinator() {
        let coord = UnlockCoordinator::new();
        let c = coord.clone();
        let _ = std::thread::spawn(move || {
            let _g = c.saved_failed.lock().unwrap();
            panic!("simulate mutex poison");
        })
        .join();
        assert!(!coord.is_latched("620796", "secret"));
        coord.latch_failure(UnlockMode::Saved, "620796", "secret");
        assert!(coord.is_latched("620796", "secret"));
        coord.clear_saved_code("620796");
        assert!(!coord.is_latched("620796", "secret"));
    }

    #[test]
    fn submission_boundaries_survive_disconnect_until_verified() {
        let coord = UnlockCoordinator::new();
        for (platform, enter_queued, protected) in [
            (Platform::Mac, false, false),
            (Platform::Mac, true, true),
            (Platform::Windows, false, true),
        ] {
            let guard = coord.try_acquire(1, "620796").unwrap();
            coord.record_submission(UnlockMode::Saved, "620796", "same", platform, enter_queued);
            drop(guard);
            let _next = coord.try_acquire(2, "620796").unwrap();
            assert_eq!(coord.is_latched("620796", "same"), protected);
            assert!(coord.confirm_status("620796", false, true, false));
            assert!(!coord.is_latched("620796", "same"));
        }
    }

    #[test]
    fn device_guard_and_decoupled_unlock_state_machine_dst() {
        const SECRETS: [&str; 3] = ["pw-a", "pw-b", "pw-c"];
        const DEVICES: [&str; 2] = ["620 796", "931258"];

        for seed in 1..=128u64 {
            let coord = UnlockCoordinator::new();
            let mut rng = seed.wrapping_mul(0x9E37_79B9_7F4A_7C15).max(1);
            let mut next = || {
                rng ^= rng << 13;
                rng ^= rng >> 7;
                rng ^= rng << 17;
                rng
            };

            let mut in_flight: [Option<(u32, InFlightGuard)>; 2] = [None, None];
            let mut saved_model: [[bool; 3]; 2] = [[false; 3]; 2];
            let mut manual_model: [[bool; 3]; 2] = [[false; 3]; 2];

            for step in 0..200 {
                let d = (next() as usize) % DEVICES.len();
                let other_d = 1 - d;
                let s = (next() as usize) % SECRETS.len();
                let dev = DEVICES[d];
                let clean_dev = clean_code(dev);
                let sec = SECRETS[s];
                let sid = 100 + (d as u32) * 10 + (next() as u32 % 3);

                match next() % 11 {
                    // Acquire for device d
                    0 | 1 => {
                        let got = coord.try_acquire(sid, dev);
                        if in_flight[d].is_some() {
                            assert!(got.is_none(), "seed={seed} step={step} double acquire on device {clean_dev}");
                        } else {
                            let guard = got.expect("free device must acquire");
                            in_flight[d] = Some((sid, guard));
                        }
                    }
                    // Release (disconnect/finish) for device d
                    2 => {
                        in_flight[d] = None;
                    }
                    // Saved submission boundary (Mac Enter queued or Windows PIN)
                    3 if in_flight[d].is_some() => {
                        let platform = if next() % 2 == 0 { Platform::Mac } else { Platform::Windows };
                        let enter_queued = next() % 2 == 0;
                        coord.record_submission(UnlockMode::Saved, dev, sec, platform, enter_queued);
                        if platform == Platform::Windows || enter_queued {
                            saved_model[d][s] = true;
                        }
                    }
                    // Manual one-time submission boundary (decoupled from saved latch)
                    4 if in_flight[d].is_some() => {
                        let platform = if next() % 2 == 0 { Platform::Mac } else { Platform::Windows };
                        let enter_queued = next() % 2 == 0;
                        coord.record_submission(UnlockMode::Manual, dev, sec, platform, enter_queued);
                        if platform == Platform::Windows || enter_queued {
                            manual_model[d][s] = true;
                        }
                    }
                    // Secret replaced / deleted: clears saved latch ONLY for device d
                    5 => {
                        coord.clear_saved_code(dev);
                        saved_model[d] = [false; 3];
                    }
                    // Verified unlocked confirmation: clears BOTH latches for device d
                    6 => {
                        assert!(
                            coord.confirm_status(dev, false, true, false),
                            "seed={seed} step={step}"
                        );
                        saved_model[d] = [false; 3];
                        manual_model[d] = [false; 3];
                    }
                    // Unconfirmed / blocked statuses must NEVER clear either latch
                    7 => assert!(
                        !coord.confirm_status(dev, true, true, false),
                        "seed={seed} step={step}"
                    ),
                    8 => assert!(
                        !coord.confirm_status(dev, false, false, false),
                        "seed={seed} step={step}"
                    ),
                    9 => assert!(
                        !coord.confirm_status(dev, false, true, true),
                        "seed={seed} step={step}"
                    ),
                    // Verify precheck decision table matches invariants
                    _ => {
                        assert_eq!(eval_desktop_precheck(false, true, false, false), PrecheckOutcome::AlreadyUnlocked);
                        assert_eq!(eval_desktop_precheck(true, true, true, false), PrecheckOutcome::UacPrompt);
                        assert_eq!(eval_desktop_precheck(true, true, false, true), PrecheckOutcome::SasRequired);
                        assert_eq!(eval_desktop_precheck(false, false, false, false), PrecheckOutcome::NotLocked);
                        assert_eq!(eval_desktop_precheck(true, false, false, false), PrecheckOutcome::Proceed);
                    }
                }

                // Global invariants checked after EVERY step:
                // 1) Normalized device mutex exclusivity + cross-device independence
                assert_eq!(
                    coord.try_acquire(999, &clean_dev).is_none(),
                    in_flight[d].is_some(),
                    "seed={seed} step={step} mutex mismatch for {clean_dev}"
                );
                if in_flight[other_d].is_none() {
                    let probe = coord.try_acquire(888, DEVICES[other_d]);
                    assert!(probe.is_some(), "seed={seed} step={step} cross-device block");
                }
                // 2) Saved & manual latches match model exactly for all devices and secrets
                for di in 0..DEVICES.len() {
                    for si in 0..SECRETS.len() {
                        assert_eq!(
                            coord.is_mode_latched(UnlockMode::Saved, DEVICES[di], SECRETS[si]),
                            saved_model[di][si],
                            "seed={seed} step={step} saved latch mismatch d={di} s={si}"
                        );
                        assert_eq!(
                            coord.is_mode_latched(UnlockMode::Manual, DEVICES[di], SECRETS[si]),
                            manual_model[di][si],
                            "seed={seed} step={step} manual latch mismatch d={di} s={si}"
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn mask_code_masks_all_but_last_two_digits() {
        assert_eq!(mask_code("620 796"), "****96");
        assert_eq!(mask_code("12"), "**");
        assert_eq!(mask_code("7"), "*");
        assert_eq!(mask_code("  "), "<empty>");
    }

    #[test]
    fn utc_timestamp_formats_known_epoch() {
        assert_eq!(format_utc_timestamp(UNIX_EPOCH), "1970-01-01T00:00:00.000Z");
        let ts = format_utc_timestamp(UNIX_EPOCH + Duration::from_secs(1_700_000_000) + Duration::from_millis(42));
        assert_eq!(ts, "2023-11-14T22:13:20.042Z");
    }

    #[test]
    fn unlock_log_rotates_and_never_leaks_secret_content_length_or_hash() {
        let dir = TestDir::new("log");
        let log_path = dir.0.join("logs").join("unlock.log");
        let fake_secret = "S3cr3t!Pass987654321";
        let secret_len = fake_secret.len().to_string();
        let hash_hex: String = secret_hash(fake_secret)
            .iter()
            .take(4)
            .map(|b| format!("{b:02x}"))
            .collect();

        let entry = UnlockLogEntry {
            ts: format_utc_timestamp(UNIX_EPOCH + Duration::from_secs(1_700_000_000)),
            sid: Some(42),
            device: mask_code("620 796"),
            mode: "manual",
            platform: Some(platform_label(Platform::Mac)),
            event: "type_credential",
            pre: Some(StatusSnapshot {
                locked: true,
                logged_in: false,
                uac: false,
                sas: false,
                caps: false,
                settling: false,
                desktop: "loginwindow".to_string(),
            }),
            post: None,
            step_ok: Some(true),
            reason: None,
        };
        let line = serde_json::to_string(&entry).unwrap();
        assert!(!line.contains(fake_secret));
        assert!(!line.contains(&hash_hex));
        assert!(!line.contains("620796"));
        assert!(!line.contains("620 796"));
        assert!(!line.contains(&format!("\"len\":{secret_len}")));
        assert!(!line.contains(&format!("len={secret_len}")));
        assert!(line.contains("****96"));

        // Verify rotation keeps active unlock.log <= max_bytes
        let max_bytes = 512u64;
        for _ in 0..12 {
            append_log_line(&log_path, &line, max_bytes).unwrap();
        }
        let active_len = std::fs::metadata(&log_path).unwrap().len();
        assert!(active_len <= max_bytes, "active_len={active_len} > max_bytes={max_bytes}");
        assert!(log_path.with_extension("log.1").exists());
    }

    #[test]
    fn android_swipe_up_is_paced_monotonically_upward() {
        let pts = android_swipe_up_points(11);
        assert_eq!(pts.len(), 12);
        assert!((pts[0].1 - 0.82).abs() < 1e-4);
        assert!((pts.last().unwrap().1 - 0.25).abs() < 1e-4);
        for w in pts.windows(2) {
            assert!(w[1].1 < w[0].1);
        }
    }

    #[test]
    fn macos_wake_curtain_never_sends_escape_or_space() {
        let mac_steps = wake_curtain_steps(Platform::Mac);
        assert!(!mac_steps.is_empty());
        assert!(mac_steps.iter().all(|(k, _)| *k != "Escape" && *k != "Space"));
        assert_eq!(mac_steps[0].0, "ShiftLeft");

        let win_steps = wake_curtain_steps(Platform::Windows);
        assert_eq!(win_steps.len(), 2);
        assert_eq!(win_steps[0].0, "Escape");
        assert_eq!(win_steps[1].0, "Space");
    }

    #[test]
    fn macos_clear_field_unhides_password_box_before_select_all_and_settles() {
        let mac_clear = clear_field_steps(Platform::Mac);
        // Must start with an unmodified Backspace tap + >=150ms settle to unhide LWDefaultScreenLockUI
        // and let SecureEventInput / ABC input source settle before Cmd+A + Backspace.
        assert_eq!(mac_clear.len(), 3);
        match mac_clear[0] {
            ClearFieldStep::Tap(key, wait_ms) => {
                assert_eq!(key, "Backspace");
                assert!(wait_ms >= 150, "unhide settle too short: {wait_ms}ms");
            }
            other => panic!("expected leading Backspace tap, got {other:?}"),
        }
        assert_eq!(
            mac_clear[1],
            ClearFieldStep::Chord(&["MetaLeft", "KeyA"], 40)
        );
        match mac_clear[2] {
            ClearFieldStep::Tap(key, wait_ms) => {
                assert_eq!(key, "Backspace");
                assert!(wait_ms >= 140, "post-clear settle too short: {wait_ms}ms");
            }
            other => panic!("expected final Backspace tap, got {other:?}"),
        }
    }

    #[test]
    fn macos_settle_and_post_type_guards_prevent_truncated_password_submission_dst() {
        let mk_status = |locked: bool, on_console: bool, settling: bool, uac: bool| SystemStatusReply {
            req_id: 1,
            locked,
            uac_prompt: uac,
            user_logged_in: on_console,
            desktop_name: if locked { "loginwindow".into() } else { "Aqua".into() },
            caps_lock: false,
            sas_required: false,
            tray_ready: true,
            local_idle_ms: 0,
            human_controllers: 1,
            remote_human_idle_ms: 0,
            display_settling: settling,
        };

        // Direct 10:42 regression: while external monitor is settling or off-console, must wait;
        // if off-console persists after timeout, must abort unsubmitted (never type or latch).
        assert_eq!(
            eval_mac_settle_poll(Platform::Mac, &mk_status(true, true, true, false), false),
            MacSettleDecision::WaitMore
        );
        assert_eq!(
            eval_mac_settle_poll(Platform::Mac, &mk_status(true, false, false, false), false),
            MacSettleDecision::WaitMore
        );
        assert_eq!(
            eval_mac_settle_poll(Platform::Mac, &mk_status(true, false, false, false), true),
            MacSettleDecision::Abort("off_console_timeout")
        );
        assert_eq!(
            eval_mac_settle_poll(Platform::Mac, &mk_status(true, true, true, false), true),
            MacSettleDecision::Proceed
        );
        assert_eq!(
            eval_mac_settle_poll(Platform::Mac, &mk_status(true, true, false, false), false),
            MacSettleDecision::Proceed
        );

        // Post-type pre-Enter barrier: if HPD hotplug / off-console happened during typing,
        // NEVER press Enter on a truncated password (retry once cleanly, then abort unsubmitted).
        assert_eq!(
            eval_mac_post_type(&mk_status(true, true, true, false), true),
            MacPostTypeDecision::RetryClean
        );
        assert_eq!(
            eval_mac_post_type(&mk_status(true, false, false, false), true),
            MacPostTypeDecision::RetryClean
        );
        assert_eq!(
            eval_mac_post_type(&mk_status(true, true, true, false), false),
            MacPostTypeDecision::AbortUnsubmitted("display_reconfigured_during_typing")
        );
        assert_eq!(
            eval_mac_post_type(&mk_status(false, true, false, false), true),
            MacPostTypeDecision::AlreadyUnlocked
        );
        assert_eq!(
            eval_mac_post_type(&mk_status(true, true, false, false), false),
            MacPostTypeDecision::SubmitEnter
        );

        // Seed-driven DST coupling Mac post-type barrier with UnlockCoordinator 1-strike circuit breaker:
        // Invariant: a mid-typing display reconfiguration NEVER latches the 1-strike circuit breaker
        // and NEVER submits Enter until a clean settled typing pass succeeds!
        for seed in 1..=64u64 {
            let coord = UnlockCoordinator::new();
            let mut rng = seed.wrapping_mul(0x9E37_79B9_7F4A_7C15).max(1);
            let mut next = || {
                rng ^= rng << 13;
                rng ^= rng >> 7;
                rng ^= rng << 17;
                rng
            };

            let secret = "FullLengthPass12!";
            let dev = "620 796";
            for step in 0..80 {
                let locked = (next() % 5) != 0;
                let on_console = (next() % 3) != 0;
                let settling = (next() % 2) == 0;
                let uac = (next() % 11) == 0;
                let can_retry = (next() % 2) == 0;
                let st = mk_status(locked, on_console, settling, uac);
                let decision = eval_mac_post_type(&st, can_retry);

                if decision == MacPostTypeDecision::SubmitEnter {
                    assert!(
                        st.locked && st.user_logged_in && !st.display_settling && !st.uac_prompt,
                        "seed={seed} step={step} submitted Enter in unsafe state {st:?}"
                    );
                } else {
                    // Without SubmitEnter, Mac never queues Enter, so 1-strike latch stays false!
                    coord.record_submission(UnlockMode::Saved, dev, secret, Platform::Mac, false);
                    assert!(
                        !coord.is_latched(dev, secret),
                        "seed={seed} step={step} unsubmitted Mac attempt must never latch"
                    );
                }
            }
        }
    }
}
