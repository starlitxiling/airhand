//! Controller unlock attempts are serialized by session and device.

use std::collections::HashSet;
use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use airhand_link::Problem;
use airhand_link::console::{ConsoleUnlock, UnlockAction};
use airhand_link::controller::{Command, ControllerService};
use airhand_proto::session::{InputEvent, Platform, TouchPhase};
use anyhow::{Result, anyhow, bail};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tracing::{info, warn};

use crate::mcp::{human, keys, store};

/// 跨会话共享的解锁熔断器与单会话并发互斥锁
#[derive(Default)]
pub struct UnlockCoordinator {
    failed: Mutex<HashSet<(String, [u8; 32])>>,
    in_flight: Mutex<HashSet<(u32, String)>>,
}

struct InFlightGuard {
    coord: Arc<UnlockCoordinator>,
    key: (u32, String),
}

impl Drop for InFlightGuard {
    fn drop(&mut self) {
        self.coord.in_flight.lock().unwrap().remove(&self.key);
    }
}

fn clean_code(code: &str) -> String {
    code.chars().filter(|c| c.is_ascii_digit()).collect()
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

    pub fn is_latched(&self, code: &str, secret: &str) -> bool {
        let key = (clean_code(code), secret_hash(secret));
        self.failed.lock().unwrap().contains(&key)
    }

    fn record_submission(&self, code: &str, secret: &str, platform: Platform, enter_queued: bool) {
        if platform == Platform::Windows || enter_queued {
            self.latch_failure(code, secret);
        }
    }

    fn latch_failure(&self, code: &str, secret: &str) {
        let key = (clean_code(code), secret_hash(secret));
        self.failed.lock().unwrap().insert(key);
    }

    fn clear_code(&self, code: &str) {
        let clean = clean_code(code);
        self.failed.lock().unwrap().retain(|(c, _)| c != &clean);
    }

    fn confirm_status(&self, code: &str, locked: bool, logged_in: bool, blocked: bool) -> bool {
        if locked || !logged_in || blocked {
            return false;
        }
        self.clear_code(code);
        true
    }

    fn try_acquire(self: &Arc<Self>, sid: u32, code: &str) -> Option<InFlightGuard> {
        let key = (sid, clean_code(code));
        let mut set = self.in_flight.lock().unwrap();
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
            let Some(_guard) = coord.try_acquire(sid, &code) else {
                return Ok(json!({ "status": "in_progress" }));
            };
            if check {
                let st = svc.query_system_status(sid, Duration::from_secs(5)).await?;
                let confirmed = coord.confirm_status(&code, st.locked, st.user_logged_in, st.uac_prompt || st.sas_required);
                info!(sid, confirmed, "application lock rechecked");
                return Ok(json!({ "status": if confirmed { "already_unlocked" } else { "unconfirmed" }, "systemStatus": st }));
            }
            let res = match platform {
                Platform::Android => perform_android_pin_unlock(&svc, sid, &code).await,
                Platform::Windows | Platform::Mac => {
                    perform_desktop_unlock(&svc, sid, &code, platform, &coord, manual).await
                }
                Platform::Linux | Platform::Unknown(_) => {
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

/// 桌面控制台解锁 Windows / macOS 锁屏（与 MCP 解锁逻辑完全一致并共享熔断策略）
pub async fn perform_desktop_unlock(
    svc: &ControllerService,
    sid: u32,
    code: &str,
    platform: Platform,
    coord: &UnlockCoordinator,
    manual: Option<zeroize::Zeroizing<String>>,
) -> Result<Value> {
    ensure_can_inject(svc, sid)?;

    let st0 = svc
        .query_system_status(sid, Duration::from_secs(5))
        .await
        .map_err(|e| anyhow!("failed to verify lock state: {e}"))?;
    if coord.confirm_status(code, st0.locked, st0.user_logged_in, st0.uac_prompt || st0.sas_required) {
        return Ok(json!({
            "status": "already_unlocked",
            "systemStatus": st0,
        }));
    }
    if !st0.locked {
        bail!("unlock_not_submitted");
    }
    if st0.uac_prompt {
        bail!("remote desktop is showing a UAC elevation dialog; refusing to fill password");
    }
    if st0.sas_required {
        bail!("remote Windows requires Ctrl+Alt+Del before sign-in");
    }

    let temporary = manual.is_some();
    let secret = match manual {
        Some(text) if text.is_empty() || text.len() > 1024 || text.chars().any(char::is_control) => {
            bail!("invalid manual password");
        }
        Some(text) => text,
        None => store::load_unlock_secret(code)?
            .ok_or_else(|| anyhow!("no encrypted unlock credential saved for this device"))?,
    };

    if coord.is_latched(code, &secret) {
        warn!(sid, temporary, "unlock blocked before submission");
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

    // 1. Lift Windows Spotlight curtain / gently wake macOS lock screen without sleeping display
    for &(key, wait_ms) in wake_curtain_steps(platform) {
        send_key_tap(svc, sid, key).await?;
        tokio::time::sleep(Duration::from_millis(wait_ms)).await;
    }

    // 2. Re-check status (passwordless unlock, UAC switch, CapsLock state)
    ensure_can_inject(svc, sid)?;
    let st1 = svc
        .query_system_status(sid, Duration::from_secs(5))
        .await
        .map_err(|e| anyhow!("failed to re-check lock state: {e}"))?;
    if coord.confirm_status(code, st1.locked, st1.user_logged_in, st1.uac_prompt || st1.sas_required) {
        return Ok(json!({
            "status": "unlocked",
            "method": "curtain_dismiss",
            "systemStatus": st1,
        }));
    }
    if !st1.locked || st1.uac_prompt || st1.sas_required {
        bail!("remote desktop requires local confirmation; aborting unlock");
    }
    if st1.caps_lock {
        send_key_tap(svc, sid, "CapsLock").await?;
        tokio::time::sleep(Duration::from_millis(100)).await;
    }

    // 3. Clear any existing characters in the focused PIN/password field
    let mod_key = if platform == Platform::Mac {
        "MetaLeft"
    } else {
        "ControlLeft"
    };
    send_chord(svc, sid, &[mod_key, "KeyA"]).await?;
    tokio::time::sleep(Duration::from_millis(40)).await;
    send_key_tap(svc, sid, "Backspace").await?;
    tokio::time::sleep(Duration::from_millis(80)).await;

    // 4. Inject hardware scancodes character-by-character
    ensure_can_inject(svc, sid)?;
    if secret.is_ascii() {
        human::type_ascii_scancodes(svc, sid, &secret).await?;
    } else {
        for ch in secret.chars() {
            ensure_can_inject(svc, sid)?;
            let evs = keys::char_to_key_events(ch);
            svc.command(Command::Input { sid, events: evs })
                .map_err(|e| anyhow!("{e}"))?;
            tokio::time::sleep(Duration::from_millis(55)).await;
        }
    }

    // Windows Hello may submit a PIN before the next status query.
    coord.record_submission(code, &secret, platform, false);
    if platform == Platform::Windows {
        tokio::time::sleep(Duration::from_millis(400)).await;
        ensure_can_inject(svc, sid).map_err(|_| anyhow!("unlock_unconfirmed"))?;
        let st2 = svc
            .query_system_status(sid, Duration::from_secs(5))
            .await
            .map_err(|_| anyhow!("unlock_unconfirmed"))?;
        if coord.confirm_status(code, st2.locked, st2.user_logged_in, st2.uac_prompt || st2.sas_required) {
            return Ok(json!({
                "status": "unlocked",
                "method": "pin_auto_submit",
                "systemStatus": st2,
            }));
        }
        if !st2.locked || st2.uac_prompt || st2.sas_required {
            bail!("unlock_unconfirmed");
        }
    } else {
        tokio::time::sleep(Duration::from_millis(120)).await;
    }

    // Once key-down is queued, even a missing key-up cannot rule out submission.
    press_key(svc, sid, "Enter").map_err(|_| {
        if platform == Platform::Windows { anyhow!("unlock_unconfirmed") } else { anyhow!("unlock_not_submitted") }
    })?;
    if platform != Platform::Windows {
        coord.record_submission(code, &secret, platform, true);
    }
    info!(sid, temporary, "unlock awaiting confirmation");
    release_key(svc, sid, "Enter").await.map_err(|_| anyhow!("unlock_unconfirmed"))?;
    for _ in 0..25 {
        tokio::time::sleep(Duration::from_millis(400)).await;
        ensure_can_inject(svc, sid).map_err(|_| anyhow!("unlock_unconfirmed"))?;
        let st = svc
            .query_system_status(sid, Duration::from_secs(5))
            .await
            .map_err(|_| anyhow!("unlock_unconfirmed"))?;
        if coord.confirm_status(code, st.locked, st.user_logged_in, st.uac_prompt || st.sas_required) {
            info!(sid, ?platform, "desktop unlock succeeded via enter_submit");
            return Ok(json!({
                "status": "unlocked",
                "method": "enter_submit",
                "systemStatus": st,
            }));
        }
    }

    warn!(sid, ?platform, "unlock confirmation timed out; protection remains active");
    bail!("unlock_unconfirmed")
}

/// 桌面控制台手动触发 Android 手机解锁 PIN 填充（绝不自动触发，避免误输入普通输入框）
pub async fn perform_android_pin_unlock(
    svc: &ControllerService,
    sid: u32,
    code: &str,
) -> Result<Value> {
    ensure_can_inject(svc, sid)?;

    let Some(secret) = store::load_unlock_secret(code)? else {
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

    Ok(json!({
        "status": "sent",
        "method": "android_pin",
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn circuit_breaker_latches_and_clears_per_device() {
        let coord = UnlockCoordinator::new();
        assert!(!coord.is_latched("620 796", "secret1"));
        coord.latch_failure("620 796", "secret1");
        assert!(coord.is_latched("620796", "secret1"));
        // Changing password immediately unlatches
        assert!(!coord.is_latched("620796", "secret2"));
        assert!(coord.confirm_status("620796", false, true, false));
        assert!(!coord.is_latched("620796", "secret1"));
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
            coord.record_submission("620796", "same", platform, enter_queued);
            drop(guard);
            let _next = coord.try_acquire(2, "620796").unwrap();
            assert_eq!(coord.is_latched("620796", "same"), protected);
            assert!(coord.confirm_status("620796", false, true, false));
            assert!(!coord.is_latched("620796", "same"));
        }
    }

    #[test]
    fn device_guard_and_late_confirmation_dst() {
        for seed in 1..=64u32 {
            let coord = UnlockCoordinator::new();
            let mut pending = None;
            let mut protected = false;
            let mut x = seed;
            for step in 0..128 {
                x = x.wrapping_mul(1664525).wrapping_add(1013904223);
                match x >> 29 {
                    0 if pending.is_none() => pending = Some(coord.try_acquire(42, "620 796").unwrap()),
                    1 if pending.is_some() => {
                        coord.latch_failure("620796", "same");
                        protected = true;
                    }
                    2 => pending = None,
                    3 if pending.is_none() => {
                        let _check = coord.try_acquire(43, "620796").unwrap();
                        coord.confirm_status("620796", false, true, false);
                        protected = false;
                    }
                    4 => assert!(!coord.confirm_status("620796", true, true, false)),
                    5 => assert!(!coord.confirm_status("620796", false, false, false)),
                    6 => assert!(!coord.confirm_status("620796", false, true, true)),
                    _ => {}
                }
                assert_eq!(coord.try_acquire(43, "620796").is_none(), pending.is_some(), "seed={seed} step={step}");
                assert!(coord.try_acquire(44, "123456").is_some());
                assert_eq!(coord.is_latched("620 796", "same"), protected, "seed={seed} step={step}");
            }
        }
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
}
