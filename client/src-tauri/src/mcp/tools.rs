//! 12 个 MCP 工具的执行逻辑：设备发现、跨网唤醒、免密直连、钥匙串盲输解锁、按需高清抓图、
//! 多步 GUI 键鼠动作、窗口枚举与微信托盘唤醒、剪贴板文本与预暂存文件粘贴、防窥隐私屏控制。

use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use airhand_link::Problem;
use airhand_link::controller::{Command, ControllerService};
use airhand_link::files::LocalFs;
use airhand_proto::session::{
    AnnotationItem, AnnotationKind, AnnotationRequest, CropRect, ImageFormat, InputEvent,
    MAX_ANNOTATIONS, MAX_ANNOTATION_TTL_MS, MAX_CLIPBOARD_TEXT, MAX_UI_DEPTH, MAX_UI_NODES,
    McpInterruptReason, MouseButton, Platform, PowerAction, UiTreeRequest, WindowEntry,
};
use airhand_proto::signal::WolRelayPeer;
use anyhow::{Context, Result, anyhow, bail};
use base64::Engine;
use base64::engine::general_purpose::STANDARD as BASE64;
use serde_json::{Value, json};

use super::human;
use super::keys;
use super::session::{
    ActiveSession, InterruptInfo, McpManager, ResolvedTarget, ScreenshotOptions,
    build_device_entries, load_local_self, resolve_target,
};
use super::store;

pub async fn dispatch_tool(mgr: &Arc<McpManager>, name: &str, args: Value) -> Result<Value> {
    match name {
        "airhand_list_devices" => tool_list_devices(mgr).await,
        "airhand_wake" => tool_wake(mgr, args).await,
        "airhand_connect" => tool_connect(mgr, args).await,
        "airhand_disconnect" => tool_disconnect(mgr, args).await,
        "airhand_status" => tool_status(mgr, args).await,
        "airhand_unlock" => tool_unlock(mgr, args).await,
        "airhand_screenshot" => tool_screenshot(mgr, args).await,
        "airhand_action" => tool_action(mgr, args).await,
        "airhand_annotate" => tool_annotate(mgr, args).await,
        "airhand_ui_tree" => tool_ui_tree(mgr, args).await,
        "airhand_windows" => tool_windows(mgr, args).await,
        "airhand_clipboard_get" => tool_clipboard_get(mgr, args).await,
        "airhand_clipboard_set" => tool_clipboard_set(mgr, args).await,
        "airhand_power_and_privacy" => tool_power_and_privacy(mgr, args).await,
        _ => bail!("unknown tool: {name}"),
    }
}

fn text_content(val: Value) -> Value {
    json!({
        "content": [{
            "type": "text",
            "text": serde_json::to_string_pretty(&val).unwrap_or_else(|_| val.to_string())
        }]
    })
}

fn opt_u32(args: &Value, key: &str) -> Result<Option<u32>> {
    let Some(v) = args.get(key) else {
        return Ok(None);
    };
    if v.is_null() {
        return Ok(None);
    }
    let n = v
        .as_u64()
        .ok_or_else(|| anyhow!("`{key}` must be a non-negative integer"))?;
    Ok(Some(u32::try_from(n).context("integer out of u32 range")?))
}

const UNATTENDED_IDLE_THRESHOLD_MS: u64 = 120_000;
const HUMAN_YIELD_THRESHOLD_MS: u64 = 1_500;

fn ensure_writable(sess: &Arc<ActiveSession>, tool_name: &str) -> Result<()> {
    let st = sess.state.lock().unwrap();
    if st.emergency_stopped {
        bail!(
            "`{tool_name}` is blocked because session {} ({}) was emergency-stopped by physical Double-Esc; wait for human confirmation and call `airhand_power_and_privacy` with `{{\"read_only\": false}}` to explicitly resume control",
            st.sid,
            st.code
        );
    }
    if st.read_only {
        bail!(
            "`{tool_name}` is blocked because session {} ({}) is in `read_only: true` observation mode; call `airhand_power_and_privacy` with `{{\"read_only\": false}}` or reconnect with `read_only: false` to allow control actions",
            st.sid,
            st.code
        );
    }
    Ok(())
}

async fn tool_list_devices(mgr: &Arc<McpManager>) -> Result<Value> {
    let devices = crate::devices::load();
    let active = mgr.list_active_sessions();
    let local_self = load_local_self(None).await;
    let items = build_device_entries(devices, local_self, &active);
    Ok(text_content(json!({ "devices": items })))
}

async fn tool_wake(mgr: &Arc<McpManager>, args: Value) -> Result<Value> {
    let target = args
        .get("device")
        .and_then(Value::as_str)
        .ok_or_else(|| anyhow!("`device` is required"))?;
    let wait_sec = args
        .get("wait_online_sec")
        .and_then(Value::as_u64)
        .unwrap_or(90)
        .min(180);

    let (dev, all) = match resolve_target(target, None).await? {
        ResolvedTarget::SavedRemote { dev, all } => (dev, all),
        ResolvedTarget::LocalSelf(local) => {
            bail!(
                "cannot Wake-on-LAN this computer itself ({} / {}): it is already running",
                local.hostname,
                local.code
            );
        }
    };
    let Some(mac_str) = dev.mac.as_deref() else {
        bail!(
            "device {} ({}) has no saved Wake-on-LAN MAC address; connect to it once so Airhand records its primary NIC MAC",
            dev.name,
            dev.code
        );
    };
    let mac_bytes = crate::wol::parse_mac(mac_str).map_err(|e| anyhow!("{e}"))?;

    let local_res = crate::wol::send_mac(mac_bytes);
    let (svc, _, mut online_rx) = mgr.ensure_service().await?;

    let relays: Vec<WolRelayPeer> = all
        .iter()
        .filter(|d| d.code != dev.code)
        .filter_map(|d| {
            Some(WolRelayPeer {
                code: airhand_proto::parse_code(&d.code)?,
                resume: d.resume?,
            })
        })
        .collect();
    let relay_candidates = relays.len();
    let relay_forwarded = match svc.wake_relay(mac_bytes, relays).await {
        Ok(n) => Some(n),
        Err(_) => None,
    };

    let started = Instant::now();
    let mut online = mgr.list_active_sessions().iter().any(|s| s.code == dev.code);
    let mut probe_note: Option<String> = None;

    if !online && wait_sec > 0 {
        if let (Some(_), Some(target_code_u32)) = (dev.resume, airhand_proto::parse_code(&dev.code))
        {
            let deadline = started + Duration::from_secs(wait_sec);
            while Instant::now() < deadline {
                match mgr.connect_device_raw(&dev).await {
                    Ok(sess) => {
                        let sid = sess.sid();
                        svc.disconnect(sid);
                        mgr.remove_session(sid);
                        online = true;
                        break;
                    }
                    Err(Problem::HostOffline) => {
                        let rem = deadline.saturating_duration_since(Instant::now());
                        if rem.is_zero() {
                            break;
                        }
                        let step = rem.min(Duration::from_secs(4));
                        let wait_fut = async {
                            loop {
                                match online_rx.recv().await {
                                    Ok(c) if c == target_code_u32 => break,
                                    Ok(_) => continue,
                                    Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {
                                        break;
                                    }
                                    Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
                                }
                            }
                        };
                        let _ = tokio::time::timeout(step, wait_fut).await;
                    }
                    Err(other) => {
                        probe_note = Some(other.to_string());
                        break;
                    }
                }
            }
        } else {
            probe_note =
                Some("device has no saved ResumeToken to watch online status".to_string());
        }
    }

    Ok(text_content(json!({
        "device": dev.name,
        "alias": dev.alias,
        "code": dev.code,
        "mac": mac_str,
        "local_packets_sent": local_res.as_ref().ok().copied(),
        "local_error": local_res.err(),
        "relay_candidates": relay_candidates,
        "relay_forwarded": relay_forwarded,
        "online": online,
        "elapsed_ms": started.elapsed().as_millis() as u64,
        "note": probe_note,
    })))
}

async fn tool_connect(mgr: &Arc<McpManager>, args: Value) -> Result<Value> {
    let target = args
        .get("device")
        .and_then(Value::as_str)
        .ok_or_else(|| anyhow!("`device` is required"))?;

    let read_only = args
        .get("read_only")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let explicit_privacy = args.get("privacy").and_then(Value::as_bool);
    let explicit_mute = args.get("mute_host").and_then(Value::as_bool);
    let explicit_lod = args.get("lock_on_disconnect").and_then(Value::as_bool);
    let auto_unlock = args
        .get("auto_unlock")
        .and_then(Value::as_bool)
        .unwrap_or(false);

    if read_only
        && (explicit_privacy == Some(true)
            || explicit_mute == Some(true)
            || explicit_lod == Some(true)
            || auto_unlock)
    {
        bail!(
            "cannot enable `privacy`, `mute_host`, `lock_on_disconnect`, or `auto_unlock` when `read_only: true`"
        );
    }

    let (svc, _, _) = mgr.ensure_service().await?;
    let my_pub_hex = mgr.controller_public_key_hex().await?;
    let resolved = resolve_target(target, Some(&my_pub_hex)).await?;

    let (sess, saved_auto_privacy, saved_mute_host_audio, is_local_self) = match resolved {
        ResolvedTarget::SavedRemote { dev, .. } => {
            if dev.resume.is_none() || dev.host_key.is_none() {
                bail!(
                    "device {} ({}) does not have both a saved ResumeToken and E2EE host_key; pair it once in the Airhand console first",
                    dev.name,
                    dev.code
                );
            }
            let sess = mgr.connect_device(&dev).await?;
            (sess, dev.auto_privacy, dev.mute_host_audio, false)
        }
        ResolvedTarget::LocalSelf(local) => {
            let ap = local.saved_prefs.as_ref().and_then(|d| d.auto_privacy);
            let mh = local.saved_prefs.as_ref().and_then(|d| d.mute_host_audio);
            let sess = mgr.connect_local_self(&local, &my_pub_hex).await?;
            (sess, ap, mh, true)
        }
    };
    let sid = sess.sid();

    // 1. Register MCP session identity & read_only flag BEFORE querying SystemStatus
    mgr.set_session_read_only(&sess, read_only, false).await?;

    // 2. Query SystemStatus first so we never flash a black screen onto an active human's monitor
    let mut status = mgr.query_system_status(&sess).await?;
    let mcp_version = sess.state.lock().unwrap().mcp_version;
    let human_present = mcp_version >= 2
        && !status.locked
        && (status.human_controllers > 0 || status.local_idle_ms < UNATTENDED_IDLE_THRESHOLD_MS);

    let (privacy, mute_host, lock_on_disconnect, presence_mode) = if read_only {
        (false, false, false, "read_only_observation")
    } else {
        let default_priv = if human_present {
            false
        } else {
            saved_auto_privacy.unwrap_or(true)
        };
        let priv_val = explicit_privacy.unwrap_or(default_priv);
        let default_mute = if human_present {
            false
        } else {
            saved_mute_host_audio.unwrap_or(priv_val)
        };
        let mute_val = explicit_mute.unwrap_or(default_mute);
        let lod_val = explicit_lod.unwrap_or(false);
        let mode = if mcp_version < 2 {
            "legacy_host"
        } else if human_present {
            "co_control_human_active"
        } else {
            "unattended"
        };
        (priv_val, mute_val, lod_val, mode)
    };

    sess.state.lock().unwrap().privacy_wanted = privacy;

    if !read_only {
        let _ = svc.command(Command::LockOnDisconnect {
            sid,
            enabled: lock_on_disconnect,
        });
        let _ = svc.command(Command::Privacy {
            sid,
            enabled: privacy,
        });
        let _ = svc.command(Command::HostMute {
            sid,
            enabled: mute_host,
        });
        if privacy || mute_host {
            tokio::time::sleep(Duration::from_millis(120)).await;
        }
    }

    let mut unlock_result: Option<Value> = None;
    if !read_only && auto_unlock && status.locked {
        match perform_unlock(mgr, &svc, &sess).await {
            Ok(v) => {
                status = mgr.query_system_status(&sess).await.unwrap_or(status);
                if !status.locked {
                    ensure_privacy_after_unlock(&svc, &sess).await;
                }
                unlock_result = Some(v);
            }
            Err(e) => {
                unlock_result = Some(json!({
                    "status": "error",
                    "error": format!("{e:#}")
                }));
            }
        }
    }

    let snap = session_snapshot(&sess, Some(status));
    Ok(text_content(json!({
        "session": snap,
        "is_local_self": is_local_self,
        "read_only": read_only,
        "presence_mode": presence_mode,
        "privacy_requested": privacy,
        "mute_host_requested": mute_host,
        "lock_on_disconnect": lock_on_disconnect,
        "unlock_result": unlock_result,
    })))
}

async fn tool_disconnect(mgr: &Arc<McpManager>, args: Value) -> Result<Value> {
    let lock = args.get("lock").and_then(Value::as_bool).unwrap_or(false);
    let all = args.get("all").and_then(Value::as_bool).unwrap_or(false);
    let sid_arg = opt_u32(&args, "session_id")?;

    let targets = if all {
        mgr.list_active_sessions()
    } else {
        vec![mgr.get_session(sid_arg)?]
    };
    if targets.is_empty() {
        return Ok(text_content(json!({ "disconnected": [] })));
    }

    if lock {
        for sess in &targets {
            ensure_writable(sess, "airhand_disconnect(lock=true)")?;
        }
    }

    let (svc, _, _) = mgr.ensure_service().await?;
    let mut closed_ids = Vec::new();
    for sess in targets {
        let sid = sess.sid();
        let is_ro = sess.state.lock().unwrap().read_only;
        if lock {
            let _ = svc.command(Command::Power {
                sid,
                action: PowerAction::Lock,
            });
            tokio::time::sleep(Duration::from_millis(150)).await;
        } else if !is_ro {
            let _ = svc.command(Command::Privacy {
                sid,
                enabled: false,
            });
            let _ = svc.command(Command::HostMute {
                sid,
                enabled: false,
            });
            tokio::time::sleep(Duration::from_millis(80)).await;
        }
        svc.disconnect(sid);
        mgr.remove_session(sid);
        closed_ids.push(sid);
    }

    Ok(text_content(json!({
        "disconnected": closed_ids,
        "locked": lock,
    })))
}

async fn tool_status(mgr: &Arc<McpManager>, args: Value) -> Result<Value> {
    let sid_arg = opt_u32(&args, "session_id")?;
    let sessions = if let Some(sid) = sid_arg {
        vec![mgr.get_session(Some(sid))?]
    } else {
        mgr.list_active_sessions()
    };
    let mut list = Vec::with_capacity(sessions.len());
    for sess in sessions {
        let sys = mgr.query_system_status(&sess).await.ok();
        list.push(session_snapshot(&sess, sys));
    }
    Ok(text_content(json!({ "active_sessions": list })))
}

fn session_snapshot(
    sess: &Arc<ActiveSession>,
    sys: Option<airhand_proto::session::SystemStatusReply>,
) -> Value {
    let st = sess.state.lock().unwrap();
    let has_unlock = store::has_unlock_secret(&st.code);
    json!({
        "session_id": st.sid,
        "code": st.code,
        "hostname": st.hostname,
        "os": st.os,
        "version": st.version,
        "platform": format!("{:?}", st.platform),
        "mcp_capable": st.mcp_capable,
        "mcp_version": st.mcp_version,
        "read_only": st.read_only,
        "emergency_stopped": st.emergency_stopped,
        "shown_display": st.shown_display_0,
        "displays": st.displays,
        "privacy_state": st.privacy_state,
        "privacy_detail": st.privacy_detail,
        "host_mute_state": st.host_mute_state,
        "host_mute_detail": st.host_mute_detail,
        "has_unlock_secret": has_unlock,
        "system_status": sys,
    })
}

/// macOS 锁屏/熄屏期间预开启隐私屏可能因 `NSScreen::screens` 为空或 `SCShareableContent` 看不到
/// `loginwindow` 下的用户窗而进入 `Failed`；解锁进入桌面后若会话仍请求隐私屏，立即补发一次 `Privacy(true)` 盖上黑幕。
async fn ensure_privacy_after_unlock(svc: &ControllerService, sess: &Arc<ActiveSession>) {
    let (sid, need_retry) = {
        let st = sess.state.lock().unwrap();
        (
            st.sid,
            st.privacy_wanted
                && !st.read_only
                && st.privacy_state != airhand_proto::session::PrivacyState::On,
        )
    };
    if need_retry {
        let _ = svc.command(Command::Privacy { sid, enabled: true });
        tokio::time::sleep(Duration::from_millis(180)).await;
    }
}

async fn tool_unlock(mgr: &Arc<McpManager>, args: Value) -> Result<Value> {
    let sid_arg = opt_u32(&args, "session_id")?;
    let sess = mgr.get_session(sid_arg)?;
    ensure_writable(&sess, "airhand_unlock")?;
    let (svc, _, _) = mgr.ensure_service().await?;
    let res = perform_unlock(mgr, &svc, &sess).await?;
    if res.get("status").and_then(Value::as_str) == Some("unlocked") {
        ensure_privacy_after_unlock(&svc, &sess).await;
    }
    Ok(text_content(res))
}

async fn send_key_tap(svc: &ControllerService, sid: u32, code: &str) -> Result<()> {
    human::key_press(svc, sid, None, code).await
}

async fn send_chord(svc: &ControllerService, sid: u32, codes: &[String]) -> Result<()> {
    human::hotkey(svc, sid, None, codes).await
}

async fn perform_unlock(
    mgr: &Arc<McpManager>,
    svc: &ControllerService,
    sess: &Arc<ActiveSession>,
) -> Result<Value> {
    let (sid, mcp_capable, platform, hostname) = {
        let st = sess.state.lock().unwrap();
        (st.sid, st.mcp_capable, st.platform, st.hostname.clone())
    };
    if !mcp_capable {
        bail!(
            "remote host {} is running Airhand < 0.3.7 without SystemStatus lock verification; upgrade remote Airhand before using blind unlock",
            hostname
        );
    }

    let st0 = mgr.query_system_status(sess).await?;
    if !st0.locked {
        return Ok(json!({
            "status": "already_unlocked",
            "system_status": st0,
        }));
    }
    if st0.uac_prompt {
        bail!(
            "remote desktop is showing a UAC / secure elevation dialog (`uac_prompt: true`), not the OS lock screen; refusing to inject unlock credentials"
        );
    }
    if st0.sas_required {
        bail!(
            "remote Windows requires Secure Attention Sequence (Ctrl+Alt+Del) before sign-in (`sas_required: true`)"
        );
    }

    let Some(secret) = store::load_unlock_secret(&sess.code)? else {
        bail!(
            "no local unlock credential stored for {} ({}); run `airhand mcp set-unlock {}` in your local terminal once",
            hostname,
            sess.code,
            sess.code
        );
    };

    if mgr.is_unlock_latched(&sess.code, &secret) {
        bail!(
            "1-strike unlock circuit breaker is latched for {} ({}) after a previous failed unlock attempt; verify or update your credential via `airhand mcp set-unlock {}` before retrying",
            hostname,
            sess.code,
            sess.code
        );
    }

    // 1. Lift Windows Spotlight curtain / gently wake macOS lock screen without sleeping display
    for &(key, wait_ms) in crate::unlock::wake_curtain_steps(platform) {
        send_key_tap(svc, sid, key).await?;
        tokio::time::sleep(Duration::from_millis(wait_ms)).await;
    }

    // 2. Re-check status: curtain lift alone may unlock passwordless screens, verify CapsLock,
    //    and wait for macOS display wake / external monitor HPD reconfiguration to settle.
    let max_settle_polls = if platform == Platform::Mac {
        crate::unlock::MAC_SETTLE_MAX_POLLS
    } else {
        0
    };
    let mut st1 = None;
    for poll_idx in 0..=max_settle_polls {
        let st_cur = mgr.query_system_status(sess).await?;
        match crate::unlock::eval_mac_settle_poll(platform, &st_cur, poll_idx >= max_settle_polls) {
            crate::unlock::MacSettleDecision::AlreadyUnlocked => {
                return Ok(json!({
                    "status": "unlocked",
                    "method": "curtain_dismiss",
                    "system_status": st_cur,
                }));
            }
            crate::unlock::MacSettleDecision::Abort(reason) => {
                bail!("remote desktop cannot accept unlock credentials right now ({reason}); aborting without latching");
            }
            crate::unlock::MacSettleDecision::WaitMore => {
                tokio::time::sleep(crate::unlock::MAC_SETTLE_POLL_INTERVAL).await;
            }
            crate::unlock::MacSettleDecision::Proceed => {
                st1 = Some(st_cur);
                break;
            }
        }
    }
    let st1 = st1.expect("settle loop terminates");
    if st1.caps_lock {
        send_key_tap(svc, sid, "CapsLock").await?;
        tokio::time::sleep(Duration::from_millis(100)).await;
    }

    // 3 & 4. Unhide/clear password field and inject hardware scancodes character-by-character;
    // on macOS verify via post-type status barrier that no mid-typing display hotplug truncated the password.
    let max_type_attempts = if platform == Platform::Mac { 2 } else { 1 };
    for type_attempt in 0..max_type_attempts {
        if type_attempt > 0 {
            for poll_idx in 0..=crate::unlock::MAC_SETTLE_MAX_POLLS {
                let st_cur = mgr.query_system_status(sess).await?;
                match crate::unlock::eval_mac_settle_poll(
                    platform,
                    &st_cur,
                    poll_idx >= crate::unlock::MAC_SETTLE_MAX_POLLS,
                ) {
                    crate::unlock::MacSettleDecision::AlreadyUnlocked => {
                        return Ok(json!({
                            "status": "unlocked",
                            "method": "curtain_dismiss",
                            "system_status": st_cur,
                        }));
                    }
                    crate::unlock::MacSettleDecision::Abort(reason) => {
                        bail!("remote desktop cannot accept unlock credentials after display change ({reason}); aborting without latching");
                    }
                    crate::unlock::MacSettleDecision::WaitMore => {
                        tokio::time::sleep(crate::unlock::MAC_SETTLE_POLL_INTERVAL).await;
                    }
                    crate::unlock::MacSettleDecision::Proceed => break,
                }
            }
        }

        crate::unlock::run_clear_field_steps(svc, sid, platform)
            .await
            .map_err(|(e, _)| e)?;

        if secret.is_ascii() {
            human::type_ascii_scancodes(svc, sid, &secret).await?;
        } else {
            for ch in secret.chars() {
                let evs = keys::char_to_key_events(ch);
                svc.command(Command::Input { sid, events: evs })
                    .map_err(|e| anyhow!("{e}"))?;
                tokio::time::sleep(Duration::from_millis(55)).await;
            }
        }

        if platform != Platform::Mac {
            break;
        }

        tokio::time::sleep(Duration::from_millis(crate::unlock::MAC_PRE_ENTER_SETTLE_MS)).await;
        let st_post = mgr.query_system_status(sess).await?;
        match crate::unlock::eval_mac_post_type(&st_post, type_attempt + 1 < max_type_attempts) {
            crate::unlock::MacPostTypeDecision::AlreadyUnlocked => {
                return Ok(json!({
                    "status": "unlocked",
                    "method": "curtain_dismiss",
                    "system_status": st_post,
                }));
            }
            crate::unlock::MacPostTypeDecision::RetryClean => {}
            crate::unlock::MacPostTypeDecision::AbortUnsubmitted(reason) => {
                if st_post.locked && st_post.user_logged_in {
                    let _ = crate::unlock::run_clear_field_steps(svc, sid, platform).await;
                }
                bail!(
                    "remote macOS display reconfigured while typing unlock credential ({reason}); aborted before pressing Enter so 1-strike circuit breaker was not latched"
                );
            }
            crate::unlock::MacPostTypeDecision::SubmitEnter => break,
        }
    }

    // 5. Windows Hello PIN auto-submits on the final digit without Enter; macOS always submits with Enter
    if platform == Platform::Windows {
        tokio::time::sleep(Duration::from_millis(400)).await;
        let st2 = mgr.query_system_status(sess).await?;
        if !st2.locked {
            return Ok(json!({
                "status": "unlocked",
                "method": "pin_auto_submit",
                "system_status": st2,
            }));
        }
    } else if platform != Platform::Mac {
        tokio::time::sleep(Duration::from_millis(120)).await;
    }

    // 6. Submit password with Enter and poll up to 10s
    send_key_tap(svc, sid, "Enter").await?;
    for _ in 0..25 {
        tokio::time::sleep(Duration::from_millis(400)).await;
        let st = mgr.query_system_status(sess).await?;
        if !st.locked {
            return Ok(json!({
                "status": "unlocked",
                "method": "enter_submit",
                "system_status": st,
            }));
        }
    }

    mgr.latch_unlock_failure(&sess.code, &secret);
    bail!(
        "remote screen remained locked 10s after submitting credential; 1-strike circuit breaker is now latched for {} ({}) to prevent OS account lockout. Check the PIN/password with `airhand mcp set-unlock {}`",
        hostname,
        sess.code,
        sess.code
    )
}

async fn capture_screenshot_blocks(
    mgr: &Arc<McpManager>,
    sess: &Arc<ActiveSession>,
    display: Option<u8>,
    crop: Option<CropRect>,
    max_long: u16,
    format: ImageFormat,
    quality: u8,
    draw_cursor: bool,
) -> Result<(Value, Value)> {
    let (rep, obs) = mgr
        .capture_screenshot(sess, display, crop, max_long, format, quality, draw_cursor)
        .await?;
    let b64 = BASE64.encode(&rep.data);
    let img_block = json!({
        "type": "image",
        "data": b64,
        "mimeType": rep.mime,
    });
    let meta = json!({
        "observation_id": obs.id,
        "session_id": sess.sid(),
        "display": rep.display,
        "display_width": rep.display_width,
        "display_height": rep.display_height,
        "crop": rep.crop,
        "image_width": rep.image_width,
        "image_height": rep.image_height,
        "mime": rep.mime,
        "bytes": rep.data.len(),
        "coordinate_space": "pixel coordinates (x, y) within [0..image_width, 0..image_height)",
    });
    Ok((img_block, meta))
}

async fn tool_screenshot(mgr: &Arc<McpManager>, args: Value) -> Result<Value> {
    let sid_arg = opt_u32(&args, "session_id")?;
    let sess = mgr.get_session(sid_arg)?;
    let display = opt_u32(&args, "display")?.map(|d| d as u8);
    let crop = if let Some(c) = args.get("crop").filter(|v| !v.is_null()) {
        Some(CropRect {
            x: opt_u32(c, "x")?.ok_or_else(|| anyhow!("crop.x required"))?,
            y: opt_u32(c, "y")?.ok_or_else(|| anyhow!("crop.y required"))?,
            width: opt_u32(c, "width")?.ok_or_else(|| anyhow!("crop.width required"))?,
            height: opt_u32(c, "height")?.ok_or_else(|| anyhow!("crop.height required"))?,
        })
    } else {
        None
    };
    let max_long = opt_u32(&args, "max_long")?
        .unwrap_or(1568)
        .clamp(256, 3840) as u16;
    let format = match args.get("format").and_then(Value::as_str) {
        Some("png") => ImageFormat::Png,
        Some("jpeg" | "jpg") => ImageFormat::Jpeg,
        Some(other) => bail!("unsupported image format: {other:?}"),
        None => {
            if crop.is_some() {
                ImageFormat::Png
            } else {
                ImageFormat::Jpeg
            }
        }
    };
    let quality = opt_u32(&args, "quality")?.unwrap_or(84).clamp(35, 95) as u8;
    let draw_cursor = args
        .get("draw_cursor")
        .and_then(Value::as_bool)
        .unwrap_or(false);

    let (img_block, meta) = capture_screenshot_blocks(
        mgr,
        &sess,
        display,
        crop,
        max_long,
        format,
        quality,
        draw_cursor,
    )
    .await?;
    Ok(json!({
        "content": [
            img_block,
            {
                "type": "text",
                "text": serde_json::to_string_pretty(&meta)?
            }
        ]
    }))
}

async fn ensure_stream0_display(
    svc: &ControllerService,
    sess: &Arc<ActiveSession>,
    target_display: u8,
) -> Result<()> {
    let sid = sess.sid();
    let need_switch = {
        let mut st = sess.state.lock().unwrap();
        if st.shown_display_0 != target_display {
            st.shown_display_0 = target_display;
            true
        } else {
            false
        }
    };
    if need_switch {
        svc.command(Command::Display {
            sid,
            index: target_display,
        })
        .map_err(|e| anyhow!("{e}"))?;
        tokio::time::sleep(Duration::from_millis(40)).await;
    }
    Ok(())
}

async fn resolve_step_target(
    mgr: &Arc<McpManager>,
    sess: &Arc<ActiveSession>,
    step: &Value,
    default_obs_id: Option<&str>,
    default_el_ref: Option<&str>,
    x_key: &str,
    y_key: &str,
) -> Result<(u8, f32, f32)> {
    if x_key == "x"
        && let Some(el_ref) = step
            .get("element_ref")
            .and_then(Value::as_str)
            .or(default_el_ref)
    {
        let (disp, nx, ny, hwnd, explicit_hwnd, _) = sess.resolve_element_ref(el_ref)?;
        // 若该 element_ref 来自显式指定后台窗口的 UI 树，操作前强制拉起到前台并校验成功，防止误点/误输入到遮挡窗口
        if explicit_hwnd && hwnd != 0 {
            let (ok, detail) = mgr.focus_window(sess, hwnd).await?;
            if !ok {
                bail!(
                    "target window {hwnd} for `{el_ref}` could not be focused ({}); refresh `airhand_ui_tree` before acting",
                    detail.as_deref().unwrap_or("window unavailable")
                );
            }
            human::sleep_interruptible(sess, Duration::from_millis(80)).await?;
        }
        return Ok((disp, nx, ny));
    }
    let obs_id = step
        .get("observation_id")
        .and_then(Value::as_str)
        .or(default_obs_id)
        .ok_or_else(|| {
            anyhow!(
                "coordinate action requires `observation_id` from a recent `airhand_screenshot` (or `element_ref` from `airhand_ui_tree`)"
            )
        })?;
    let x = step
        .get(x_key)
        .and_then(Value::as_f64)
        .ok_or_else(|| anyhow!("missing numeric `{x_key}`"))?;
    let y = step
        .get(y_key)
        .and_then(Value::as_f64)
        .ok_or_else(|| anyhow!("missing numeric `{y_key}`"))?;
    let obs = sess.resolve_observation(obs_id)?;
    let (nx, ny) = obs.map_to_normalized(x, y)?;
    Ok((obs.display, nx, ny))
}

fn interrupt_reason_str(reason: McpInterruptReason) -> &'static str {
    match reason {
        McpInterruptReason::HumanMouse => "human_mouse",
        McpInterruptReason::HumanKey => "human_key",
        McpInterruptReason::DoubleEsc => "double_esc",
        McpInterruptReason::Unknown(_) => "unknown",
    }
}

fn interrupted_payload(info: InterruptInfo, executed: usize) -> Value {
    let msg = if info.read_only_engaged {
        "Human triggered emergency stop (Double-Esc). All queued inputs were aborted, keys released, overlays cleared, and the session is now latched read-only until explicitly resumed via airhand_power_and_privacy { read_only: false }."
    } else {
        "Human physically moved the mouse or pressed a key. Aborted remaining action steps immediately and yielded control to the human."
    };
    text_content(json!({
        "status": "interrupted_by_human",
        "reason": interrupt_reason_str(info.reason),
        "seq": info.seq,
        "steps_executed": executed,
        "read_only_engaged": info.read_only_engaged,
        "message": msg,
    }))
}

async fn await_human_idle_window(
    mgr: &Arc<McpManager>,
    sess: &Arc<ActiveSession>,
) -> Result<Option<airhand_proto::session::SystemStatusReply>> {
    if sess.state.lock().unwrap().mcp_version < 2 {
        return Ok(None);
    }
    let deadline = Instant::now() + Duration::from_millis(3_200);
    loop {
        let st = mgr.query_system_status(sess).await?;
        let human_busy = !st.locked
            && (st.local_idle_ms < HUMAN_YIELD_THRESHOLD_MS
                || st.remote_human_idle_ms < HUMAN_YIELD_THRESHOLD_MS);
        if !human_busy {
            return Ok(None);
        }
        if Instant::now() >= deadline {
            return Ok(Some(st));
        }
        tokio::time::sleep(Duration::from_millis(400)).await;
    }
}

async fn tool_action(mgr: &Arc<McpManager>, args: Value) -> Result<Value> {
    let sid_arg = opt_u32(&args, "session_id")?;
    let sess = mgr.get_session(sid_arg)?;
    ensure_writable(&sess, "airhand_action")?;
    let sid = sess.sid();
    let mcp_version = sess.state.lock().unwrap().mcp_version;
    let default_obs_id = args.get("observation_id").and_then(Value::as_str);
    let default_el_ref = args.get("element_ref").and_then(Value::as_str);
    let top_typing_mode = args.get("typing_mode").and_then(Value::as_str);
    let yield_to_human = args
        .get("yield_to_human")
        .and_then(Value::as_bool)
        .unwrap_or(true);
    let observe_after = args
        .get("observe_after")
        .and_then(Value::as_bool)
        .unwrap_or(true);
    let return_frame = match args.get("return_frame").and_then(Value::as_str) {
        Some("changed") => "changed",
        Some("full") => "full",
        Some("none") => "none",
        Some(other) => {
            bail!("unsupported `return_frame` {other:?}; expected \"changed\", \"full\", or \"none\"")
        }
        None => {
            if observe_after {
                "full"
            } else {
                "none"
            }
        }
    };

    let steps: Vec<Value> = if let Some(seq) = args.get("sequence").filter(|v| !v.is_null()) {
        let arr = seq
            .as_array()
            .ok_or_else(|| anyhow!("`sequence` must be an array"))?;
        if arr.is_empty() || arr.len() > 12 {
            bail!("`sequence` must contain between 1 and 12 steps");
        }
        arr.clone()
    } else if args.get("action").is_some() {
        vec![args.clone()]
    } else {
        bail!("either `action` or `sequence` must be provided");
    };

    let (svc, _, _) = mgr.ensure_service().await?;

    // 在 v4 被控端开始新一轮显式动作前清除旧软中断（绝不绕过 Double-Esc 硬急停）
    if mcp_version >= 4 {
        mgr.set_session_read_only(&sess, false, false).await?;
    } else {
        sess.clear_soft_interrupt();
    }

    // 预推断本轮目标显示器，并在需要 changed 差帧或 wait_change 时于动作前预存基线帧
    let initial_display: Option<u8> = steps.iter().find_map(|s| {
        if let Some(el) = s.get("element_ref").and_then(Value::as_str).or(default_el_ref)
            && let Ok((d, _, _, _, _, _)) = sess.resolve_element_ref(el)
        {
            return Some(d);
        }
        if let Some(obs_id) = s
            .get("observation_id")
            .and_then(Value::as_str)
            .or(default_obs_id)
            && let Ok(obs) = sess.resolve_observation(obs_id)
        {
            return Some(obs.display);
        }
        None
    });
    let has_wait_change = steps
        .iter()
        .any(|s| s.get("action").and_then(Value::as_str) == Some("wait_change"));
    let mut baseline_ready = false;
    if mcp_version >= 4 && (return_frame == "changed" || has_wait_change) {
        baseline_ready = mgr
            .capture_screenshot_v2(
                &sess,
                ScreenshotOptions {
                    display: initial_display,
                    crop: None,
                    max_long: 1568,
                    format: ImageFormat::Jpeg,
                    quality: 84,
                    draw_cursor: false,
                    diff_only: false,
                    wait_change_ms: 0,
                    baseline_only: 1,
                },
            )
            .await
            .is_ok();
    }

    let mut touched_display: Option<u8> = initial_display;
    let mut executed = 0usize;
    let mut prev_was_text = false;
    let mut last_yield_check: Option<Instant> = None;
    let mut wait_change_results: Vec<Value> = Vec::new();

    for step in &steps {
        if let Some(info) = sess.take_interrupt() {
            let _ = svc.command(Command::Input {
                sid,
                events: vec![InputEvent::ReleaseAll],
            });
            return Ok(interrupted_payload(info, executed));
        }

        let action = step
            .get("action")
            .and_then(Value::as_str)
            .ok_or_else(|| anyhow!("step is missing `action`"))?;
        if yield_to_human
            && action != "wait_ms"
            && action != "wait_change"
            && last_yield_check.is_none_or(|t| t.elapsed() >= Duration::from_millis(600))
        {
            if let Some(busy) = await_human_idle_window(mgr, &sess).await? {
                let mut payload = json!({
                    "status": "yielded_to_human",
                    "steps_executed": executed,
                    "local_idle_ms": busy.local_idle_ms,
                    "remote_human_idle_ms": busy.remote_human_idle_ms,
                    "human_controllers": busy.human_controllers,
                    "message": "Human operator is actively moving mouse or typing (< 1.5s idle); yielded without injecting input so cursor/focus was not hijacked. Wait briefly before retrying, or set yield_to_human=false only if simultaneous input is explicitly desired.",
                });
                if return_frame != "none" {
                    let max_long = opt_u32(&args, "screenshot_max_long")?
                        .unwrap_or(1568)
                        .clamp(256, 3840) as u16;
                    if let Ok((img_block, mut meta)) = capture_screenshot_blocks(
                        mgr,
                        &sess,
                        touched_display,
                        None,
                        max_long,
                        ImageFormat::Jpeg,
                        84,
                        false,
                    )
                    .await
                    {
                        if let (Some(dst), Some(src)) =
                            (meta.as_object_mut(), payload.as_object_mut())
                        {
                            for (k, v) in src.iter() {
                                dst.insert(k.clone(), v.clone());
                            }
                        }
                        return Ok(json!({
                            "content": [
                                img_block,
                                {
                                    "type": "text",
                                    "text": serde_json::to_string_pretty(&meta)?
                                }
                            ]
                        }));
                    }
                }
                return Ok(text_content(payload));
            }
            last_yield_check = Some(Instant::now());
        }

        let step_el_ref = if steps.len() == 1 {
            default_el_ref
        } else {
            None
        };
        let step_res: Result<()> = async {
            match action {
                "move" => {
                    let (disp, nx, ny) = resolve_step_target(
                        mgr,
                        &sess,
                        step,
                        default_obs_id,
                        step_el_ref,
                        "x",
                        "y",
                    )
                    .await?;
                    ensure_stream0_display(&svc, &sess, disp).await?;
                    touched_display = Some(disp);
                    human::move_cursor(&svc, &sess, disp, nx, ny).await?;
                    prev_was_text = false;
                }
                "click" | "right_click" | "middle_click" => {
                    let (disp, nx, ny) = resolve_step_target(
                        mgr,
                        &sess,
                        step,
                        default_obs_id,
                        step_el_ref,
                        "x",
                        "y",
                    )
                    .await?;
                    ensure_stream0_display(&svc, &sess, disp).await?;
                    touched_display = Some(disp);
                    let button = match action {
                        "right_click" => MouseButton::Right,
                        "middle_click" => MouseButton::Middle,
                        _ => MouseButton::Left,
                    };
                    human::click(&svc, &sess, disp, nx, ny, button).await?;
                    prev_was_text = false;
                }
                "double_click" => {
                    let (disp, nx, ny) = resolve_step_target(
                        mgr,
                        &sess,
                        step,
                        default_obs_id,
                        step_el_ref,
                        "x",
                        "y",
                    )
                    .await?;
                    ensure_stream0_display(&svc, &sess, disp).await?;
                    touched_display = Some(disp);
                    human::double_click(&svc, &sess, disp, nx, ny).await?;
                    prev_was_text = false;
                }
                "drag" => {
                    let (disp1, sx, sy) = resolve_step_target(
                        mgr,
                        &sess,
                        step,
                        default_obs_id,
                        step_el_ref,
                        "x",
                        "y",
                    )
                    .await?;
                    let (disp2, ex, ey) = resolve_step_target(
                        mgr,
                        &sess,
                        step,
                        default_obs_id,
                        None,
                        "to_x",
                        "to_y",
                    )
                    .await?;
                    if disp1 != disp2 {
                        bail!("drag start and destination must be on the same display");
                    }
                    ensure_stream0_display(&svc, &sess, disp1).await?;
                    touched_display = Some(disp1);
                    human::drag(&svc, &sess, disp1, sx, sy, ex, ey).await?;
                    prev_was_text = false;
                }
                "scroll" => {
                    let has_target = step.get("element_ref").is_some()
                        || step_el_ref.is_some()
                        || (step.get("x").is_some() && step.get("y").is_some());
                    if has_target {
                        let (disp, nx, ny) = resolve_step_target(
                            mgr,
                            &sess,
                            step,
                            default_obs_id,
                            step_el_ref,
                            "x",
                            "y",
                        )
                        .await?;
                        ensure_stream0_display(&svc, &sess, disp).await?;
                        touched_display = Some(disp);
                        human::move_cursor(&svc, &sess, disp, nx, ny).await?;
                    }
                    let dx = if let Some(cx) = step.get("clicks_x").and_then(Value::as_f64) {
                        (cx * 120.0)
                            .round()
                            .clamp(f64::from(i16::MIN), f64::from(i16::MAX))
                            as i16
                    } else {
                        step.get("dx")
                            .and_then(Value::as_i64)
                            .unwrap_or(0)
                            .clamp(i64::from(i16::MIN), i64::from(i16::MAX))
                            as i16
                    };
                    let dy = if let Some(cy) = step.get("clicks_y").and_then(Value::as_f64) {
                        (cy * 120.0)
                            .round()
                            .clamp(f64::from(i16::MIN), f64::from(i16::MAX))
                            as i16
                    } else {
                        step.get("dy")
                            .and_then(Value::as_i64)
                            .unwrap_or(0)
                            .clamp(i64::from(i16::MIN), i64::from(i16::MAX))
                            as i16
                    };
                    human::scroll(&svc, sid, Some(sess.as_ref()), dx, dy).await?;
                    prev_was_text = false;
                }
                "type_text" => {
                    let has_target = step.get("element_ref").is_some()
                        || step_el_ref.is_some()
                        || (step.get("x").is_some() && step.get("y").is_some());
                    if has_target {
                        let (disp, nx, ny) = resolve_step_target(
                            mgr,
                            &sess,
                            step,
                            default_obs_id,
                            step_el_ref,
                            "x",
                            "y",
                        )
                        .await?;
                        ensure_stream0_display(&svc, &sess, disp).await?;
                        touched_display = Some(disp);
                        human::click(&svc, &sess, disp, nx, ny, MouseButton::Left).await?;
                    }
                    let text = step
                        .get("text")
                        .and_then(Value::as_str)
                        .ok_or_else(|| anyhow!("`type_text` requires `text`"))?;
                    let mode = step
                        .get("typing_mode")
                        .and_then(Value::as_str)
                        .or(top_typing_mode);
                    human::type_text(&svc, mgr, &sess, text, mode).await?;
                    prev_was_text = true;
                }
                "key_press" => {
                    let raw = step
                        .get("key")
                        .and_then(Value::as_str)
                        .ok_or_else(|| anyhow!("`key_press` requires `key`"))?;
                    let code = keys::normalize_key_code(raw)?;
                    if prev_was_text && code == "Enter" {
                        human::sleep_interruptible(&sess, Duration::from_millis(160)).await?;
                    }
                    human::key_press(&svc, sid, Some(sess.as_ref()), &code).await?;
                    prev_was_text = false;
                }
                "hotkey" => {
                    let arr = step
                        .get("keys")
                        .and_then(Value::as_array)
                        .ok_or_else(|| anyhow!("`hotkey` requires `keys` array"))?;
                    if arr.is_empty() || arr.len() > 6 {
                        bail!("`hotkey` `keys` must have 1..=6 key names");
                    }
                    let mut codes = Vec::with_capacity(arr.len());
                    for v in arr {
                        let s = v
                            .as_str()
                            .ok_or_else(|| anyhow!("each item in `keys` must be a string"))?;
                        codes.push(keys::normalize_key_code(s)?);
                    }
                    human::hotkey(&svc, sid, Some(sess.as_ref()), &codes).await?;
                    prev_was_text = false;
                }
                "wait_ms" => {
                    let ms = step
                        .get("ms")
                        .and_then(Value::as_u64)
                        .unwrap_or(200)
                        .min(10_000);
                    human::sleep_interruptible(&sess, Duration::from_millis(ms)).await?;
                    prev_was_text = false;
                }
                "wait_change" => {
                    let timeout_ms = step
                        .get("timeout_ms")
                        .or_else(|| step.get("ms"))
                        .and_then(Value::as_u64)
                        .unwrap_or(3_000)
                        .clamp(100, 10_000) as u16;
                    if mcp_version >= 4 {
                        let notified = sess.interrupt_notify.notified();
                        tokio::pin!(notified);
                        human::check_interrupt(&sess)?;
                        let fut = mgr.capture_screenshot_v2(
                            &sess,
                            ScreenshotOptions {
                                display: touched_display,
                                crop: None,
                                max_long: 1568,
                                format: ImageFormat::Jpeg,
                                quality: 84,
                                draw_cursor: false,
                                diff_only: true,
                                wait_change_ms: timeout_ms,
                                baseline_only: 2,
                            },
                        );
                        tokio::select! {
                            biased;
                            _ = &mut notified => {
                                human::check_interrupt(&sess)?;
                            }
                            res = fut => {
                                let (rep, _) = res?;
                                wait_change_results.push(json!({
                                    "step_index": executed,
                                    "changed": rep.changed.unwrap_or(false),
                                    "diff_ratio_pct": rep.diff_ratio_pct.unwrap_or(0),
                                }));
                            }
                        }
                    } else {
                        human::sleep_interruptible(
                            &sess,
                            Duration::from_millis(u64::from(timeout_ms).min(500)),
                        )
                        .await?;
                    }
                    prev_was_text = false;
                }
                other => bail!("unknown step action: {other:?}"),
            }
            Ok(())
        }
        .await;

        if let Err(e) = step_res {
            if let Some(interrupted) = e.downcast_ref::<human::InterruptedByHuman>() {
                let info = sess.take_interrupt().unwrap_or(interrupted.0);
                let _ = svc.command(Command::Input {
                    sid,
                    events: vec![InputEvent::ReleaseAll],
                });
                return Ok(interrupted_payload(info, executed));
            }
            return Err(e);
        }
        executed += 1;
    }

    if let Some(info) = sess.take_interrupt() {
        let _ = svc.command(Command::Input {
            sid,
            events: vec![InputEvent::ReleaseAll],
        });
        return Ok(interrupted_payload(info, executed));
    }

    let effective_return = if return_frame == "changed" && (mcp_version < 4 || !baseline_ready) {
        "full"
    } else {
        return_frame
    };

    if effective_return == "changed" {
        let settle_ms = args
            .get("screenshot_after_ms")
            .and_then(Value::as_u64)
            .unwrap_or(350)
            .min(5_000);
        let pre_wait = settle_ms.min(140);
        if pre_wait > 0
            && let Err(e) =
                human::sleep_interruptible(&sess, Duration::from_millis(pre_wait)).await
            && let Some(interrupted) = e.downcast_ref::<human::InterruptedByHuman>()
        {
            let info = sess.take_interrupt().unwrap_or(interrupted.0);
            return Ok(interrupted_payload(info, executed));
        }
        let detect_ms = if settle_ms == 0 {
            0u16
        } else {
            settle_ms.saturating_sub(pre_wait).clamp(180, 4_800) as u16
        };
        let max_long = opt_u32(&args, "screenshot_max_long")?
            .unwrap_or(1568)
            .clamp(256, 3840) as u16;
        let (rep, obs) = mgr
            .capture_screenshot_v2(
                &sess,
                ScreenshotOptions {
                    display: touched_display,
                    crop: None,
                    max_long,
                    format: ImageFormat::Jpeg,
                    quality: 84,
                    draw_cursor: false,
                    diff_only: true,
                    wait_change_ms: detect_ms,
                    baseline_only: 0,
                },
            )
            .await?;

        if let Some(obs) = obs {
            let b64 = BASE64.encode(&rep.data);
            let img_block = json!({
                "type": "image",
                "data": b64,
                "mimeType": rep.mime,
            });
            let mut meta = json!({
                "status": "ok",
                "steps_executed": executed,
                "return_frame": "changed",
                "changed": rep.changed.unwrap_or(true),
                "diff_ratio_pct": rep.diff_ratio_pct,
                "observation_id": obs.id,
                "session_id": sess.sid(),
                "display": rep.display,
                "display_width": rep.display_width,
                "display_height": rep.display_height,
                "crop": rep.crop,
                "image_width": rep.image_width,
                "image_height": rep.image_height,
                "mime": rep.mime,
                "bytes": rep.data.len(),
                "coordinate_space": "pixel coordinates (x, y) within [0..image_width, 0..image_height) of this cropped delta observation (auto-mapped to full display)",
            });
            if !wait_change_results.is_empty()
                && let Some(obj) = meta.as_object_mut()
            {
                obj.insert("wait_change_results".into(), json!(wait_change_results));
            }
            return Ok(json!({
                "content": [
                    img_block,
                    {
                        "type": "text",
                        "text": serde_json::to_string_pretty(&meta)?
                    }
                ]
            }));
        }

        let mut meta = json!({
            "status": "ok",
            "steps_executed": executed,
            "return_frame": "changed",
            "changed": false,
            "diff_ratio_pct": rep.diff_ratio_pct.unwrap_or(0),
            "session_id": sess.sid(),
            "display": rep.display,
            "display_width": rep.display_width,
            "display_height": rep.display_height,
            "message": "No visible screen change detected after action; omitted redundant image. Reuse previous observation_id or call airhand_screenshot if a full refresh is needed.",
        });
        if !wait_change_results.is_empty()
            && let Some(obj) = meta.as_object_mut()
        {
            obj.insert("wait_change_results".into(), json!(wait_change_results));
        }
        return Ok(text_content(meta));
    }

    if effective_return == "full" {
        let settle_ms = args
            .get("screenshot_after_ms")
            .and_then(Value::as_u64)
            .unwrap_or(350)
            .min(5_000);
        if settle_ms > 0
            && let Err(e) =
                human::sleep_interruptible(&sess, Duration::from_millis(settle_ms)).await
            && let Some(interrupted) = e.downcast_ref::<human::InterruptedByHuman>()
        {
            let info = sess.take_interrupt().unwrap_or(interrupted.0);
            return Ok(interrupted_payload(info, executed));
        }
        let max_long = opt_u32(&args, "screenshot_max_long")?
            .unwrap_or(1568)
            .clamp(256, 3840) as u16;
        let (img_block, mut meta) = capture_screenshot_blocks(
            mgr,
            &sess,
            touched_display,
            None,
            max_long,
            ImageFormat::Jpeg,
            84,
            false,
        )
        .await?;
        if let Some(obj) = meta.as_object_mut() {
            obj.insert("steps_executed".into(), json!(executed));
            obj.insert("return_frame".into(), json!("full"));
            if return_frame == "changed" && mcp_version >= 4 && !baseline_ready {
                obj.insert("baseline_fallback".into(), json!(true));
            }
            if !wait_change_results.is_empty() {
                obj.insert("wait_change_results".into(), json!(wait_change_results));
            }
        }
        return Ok(json!({
            "content": [
                img_block,
                {
                    "type": "text",
                    "text": serde_json::to_string_pretty(&meta)?
                }
            ]
        }));
    }

    let mut out = json!({
        "status": "ok",
        "steps_executed": executed,
        "return_frame": "none",
    });
    if !wait_change_results.is_empty()
        && let Some(obj) = out.as_object_mut()
    {
        obj.insert("wait_change_results".into(), json!(wait_change_results));
    }
    Ok(text_content(out))
}

async fn tool_annotate(mgr: &Arc<McpManager>, args: Value) -> Result<Value> {
    let sid_arg = opt_u32(&args, "session_id")?;
    let sess = mgr.get_session(sid_arg)?;
    let action = args
        .get("action")
        .and_then(Value::as_str)
        .unwrap_or("show");
    let display_arg = opt_u32(&args, "display")?.map(|d| d as u8);
    let default_disp = sess.state.lock().unwrap().shown_display_0;

    if action == "clear" {
        let req = AnnotationRequest {
            req_id: 0,
            display: display_arg.unwrap_or(default_disp),
            clear: true,
            ttl_ms: 0,
            items: Vec::new(),
        };
        let (ok, detail) = mgr.annotate(&sess, req).await?;
        return Ok(text_content(json!({
            "action": "clear",
            "ok": ok,
            "detail": detail,
        })));
    }
    if action != "show" {
        bail!("unsupported `action` {action:?}; expected \"show\" or \"clear\"");
    }

    ensure_writable(&sess, "airhand_annotate")?;

    let obs = match args.get("observation_id").and_then(Value::as_str) {
        Some(id) => Some(sess.resolve_observation(id)?),
        None => None,
    };
    let target_display = display_arg
        .or_else(|| obs.as_ref().map(|o| o.display))
        .unwrap_or(default_disp);
    let ttl_ms = opt_u32(&args, "ttl_ms")?
        .unwrap_or(3_500)
        .min(MAX_ANNOTATION_TTL_MS);

    let raw_items = args
        .get("items")
        .and_then(Value::as_array)
        .ok_or_else(|| anyhow!("`items` array is required when `action` is \"show\""))?;
    if raw_items.is_empty() || raw_items.len() > MAX_ANNOTATIONS {
        bail!("`items` must contain between 1 and {MAX_ANNOTATIONS} shapes");
    }

    let mut items = Vec::with_capacity(raw_items.len());
    for raw in raw_items {
        let kind = match raw.get("kind").and_then(Value::as_str) {
            Some("circle") => AnnotationKind::Circle,
            Some("rect") => AnnotationKind::Rect,
            Some("arrow") => AnnotationKind::Arrow,
            Some("text") => AnnotationKind::Text,
            Some("badge") => AnnotationKind::Badge,
            other => bail!("unsupported annotation `kind`: {other:?}"),
        };
        let x_in = raw
            .get("x")
            .and_then(Value::as_f64)
            .ok_or_else(|| anyhow!("annotation item missing numeric `x`"))?;
        let y_in = raw
            .get("y")
            .and_then(Value::as_f64)
            .ok_or_else(|| anyhow!("annotation item missing numeric `y`"))?;
        let w_in = raw.get("w").and_then(Value::as_f64).unwrap_or(0.0);
        let h_in = raw.get("h").and_then(Value::as_f64).unwrap_or(0.0);
        let x2_in = raw.get("x2").and_then(Value::as_f64);
        let y2_in = raw.get("y2").and_then(Value::as_f64);

        let (nx, ny, ax2, ay2) = if let Some(ref o) = obs {
            let (nx0, ny0) = o.map_to_normalized(x_in, y_in)?;
            let scale_x = (f64::from(o.crop.width) / f64::from(o.image_width.max(1)))
                / f64::from(o.display_width.max(1));
            let scale_y = (f64::from(o.crop.height) / f64::from(o.image_height.max(1)))
                / f64::from(o.display_height.max(1));
            let (ax2, ay2) = match kind {
                AnnotationKind::Arrow => {
                    let tx = x2_in.unwrap_or(x_in);
                    let ty = y2_in.unwrap_or(y_in);
                    o.map_to_normalized(tx, ty)?
                }
                AnnotationKind::Circle => {
                    let short_disp = f64::from(o.display_width.min(o.display_height).max(1));
                    let r_px = w_in.max(0.0)
                        * (f64::from(o.crop.width) / f64::from(o.image_width.max(1)));
                    let r_norm = (r_px / short_disp).clamp(0.008, 0.45) as f32;
                    (r_norm, 0.0)
                }
                _ => (
                    (w_in.max(0.0) * scale_x).clamp(0.0, 1.0) as f32,
                    (h_in.max(0.0) * scale_y).clamp(0.0, 1.0) as f32,
                ),
            };
            (nx0, ny0, ax2, ay2)
        } else {
            let (ax2, ay2) = match kind {
                AnnotationKind::Arrow => (
                    x2_in.unwrap_or(x_in).clamp(0.0, 1.0) as f32,
                    y2_in.unwrap_or(y_in).clamp(0.0, 1.0) as f32,
                ),
                AnnotationKind::Circle => {
                    let r = if w_in > 0.0 { w_in } else { 0.03 };
                    (r.clamp(0.008, 0.45) as f32, 0.0)
                }
                _ => (
                    w_in.clamp(0.0, 1.0) as f32,
                    h_in.clamp(0.0, 1.0) as f32,
                ),
            };
            (
                x_in.clamp(0.0, 1.0) as f32,
                y_in.clamp(0.0, 1.0) as f32,
                ax2,
                ay2,
            )
        };

        items.push(AnnotationItem {
            kind,
            x: nx,
            y: ny,
            x2: ax2,
            y2: ay2,
            label: raw.get("label").and_then(Value::as_str).map(String::from),
            color: raw.get("color").and_then(Value::as_str).map(String::from),
        });
    }

    let count = items.len();
    let req = AnnotationRequest {
        req_id: 0,
        display: target_display,
        clear: true,
        ttl_ms,
        items,
    };
    let (ok, detail) = mgr.annotate(&sess, req).await?;
    Ok(text_content(json!({
        "action": "show",
        "ok": ok,
        "detail": detail,
        "display": target_display,
        "count": count,
        "ttl_ms": ttl_ms,
    })))
}

async fn tool_ui_tree(mgr: &Arc<McpManager>, args: Value) -> Result<Value> {
    let sid_arg = opt_u32(&args, "session_id")?;
    let sess = mgr.get_session(sid_arg)?;
    let hwnd = args.get("hwnd").and_then(Value::as_u64).filter(|&h| h != 0);
    let max_depth = opt_u32(&args, "max_depth")?
        .unwrap_or(6)
        .clamp(1, u32::from(MAX_UI_DEPTH)) as u8;
    let max_nodes = opt_u32(&args, "max_nodes")?
        .unwrap_or(120)
        .clamp(1, u32::from(MAX_UI_NODES)) as u16;
    let interactive_only = args
        .get("interactive_only")
        .and_then(Value::as_bool)
        .unwrap_or(true);
    let query = args
        .get("query")
        .and_then(Value::as_str)
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());

    let rep = mgr
        .query_ui_tree(
            &sess,
            UiTreeRequest {
                req_id: 0,
                hwnd,
                max_depth,
                max_nodes,
                interactive_only,
                query,
            },
        )
        .await?;

    if let Some(err) = &rep.error {
        bail!("remote UI tree query failed: {err}");
    }

    let generation = sess.record_ui_tree(&rep, hwnd.is_some());
    let nodes: Vec<Value> = rep
        .nodes
        .iter()
        .map(|n| {
            let mut obj = json!({
                "element_ref": format!("el_{}_{}", generation, n.id),
                "id": n.id,
                "parent_id": n.parent_id,
                "role": n.role,
                "name": n.name,
                "x": n.x,
                "y": n.y,
                "width": n.width,
                "height": n.height,
                "cx": n.x + (n.width as i32) / 2,
                "cy": n.y + (n.height as i32) / 2,
                "enabled": n.enabled,
                "focused": n.focused,
                "selected": n.selected,
            });
            if let Some(v) = &n.value
                && let Some(m) = obj.as_object_mut()
            {
                m.insert("value".into(), json!(v));
            }
            obj
        })
        .collect();

    Ok(text_content(json!({
        "session_id": sess.sid(),
        "tree_generation": generation,
        "window_title": rep.window_title,
        "process_name": rep.process_name,
        "window_hwnd": rep.window_hwnd,
        "display": rep.display,
        "display_width": rep.display_width,
        "display_height": rep.display_height,
        "node_count": nodes.len(),
        "truncated": rep.truncated,
        "nodes": nodes,
    })))
}

fn is_wechat_query(q: &str) -> bool {
    let l = q.trim().to_lowercase();
    l == "wechat"
        || l == "weixin"
        || l == "wechat.exe"
        || l == "weixin.exe"
        || l.contains("微信")
}

fn window_matches(w: &WindowEntry, q: &str) -> bool {
    let l = q.trim().to_lowercase();
    if l.is_empty() {
        return true;
    }
    if w.title.to_lowercase().contains(&l)
        || w.process_name.to_lowercase().contains(&l)
        || w.class_name.to_lowercase().contains(&l)
    {
        return true;
    }
    is_wechat_query(q)
        && (w.process_name.eq_ignore_ascii_case("Weixin.exe")
            || w.process_name.eq_ignore_ascii_case("WeChat.exe")
            || w.title.contains("微信")
            || w.title.eq_ignore_ascii_case("WeChat"))
}

fn pick_best_window<'a>(candidates: &[&'a WindowEntry]) -> Option<&'a WindowEntry> {
    candidates.iter().copied().max_by_key(|w| {
        let area = i64::from(w.width.max(0)) * i64::from(w.height.max(0));
        let main_sized = w.width >= 260 && w.height >= 260;
        (w.visible, main_sized, !w.minimized, area)
    })
}

async fn tool_windows(mgr: &Arc<McpManager>, args: Value) -> Result<Value> {
    let sid_arg = opt_u32(&args, "session_id")?;
    let sess = mgr.get_session(sid_arg)?;
    let sid = sess.sid();
    let action = args
        .get("action")
        .and_then(Value::as_str)
        .unwrap_or("list");
    let query = args.get("query").and_then(Value::as_str);

    match action {
        "list" => {
            let mut windows = mgr.list_windows(&sess).await?;
            if let Some(q) = query {
                windows.retain(|w| window_matches(w, q));
            }
            Ok(text_content(json!({ "windows": windows })))
        }
        "focus" => {
            ensure_writable(&sess, "airhand_windows(action=\"focus\")")?;
            let explicit_hwnd = args.get("hwnd").and_then(Value::as_u64);
            let wechat_fallback = args
                .get("wechat_hotkey_fallback")
                .and_then(Value::as_bool)
                .unwrap_or(true);

            let windows = mgr.list_windows(&sess).await?;
            let matched: Vec<&WindowEntry> = if let Some(h) = explicit_hwnd {
                windows.iter().filter(|w| w.hwnd == h).collect()
            } else if let Some(q) = query {
                windows.iter().filter(|w| window_matches(w, q)).collect()
            } else {
                bail!("`focus` requires either `hwnd` or `query`");
            };

            let target_hwnd = explicit_hwnd.or_else(|| pick_best_window(&matched).map(|w| w.hwnd));
            let mut need_wechat_hotkey = false;
            let mut focus_detail: Option<String> = None;

            if let Some(hwnd) = target_hwnd {
                let (ok, detail) = mgr.focus_window(&sess, hwnd).await?;
                focus_detail = detail.clone();
                if ok {
                    tokio::time::sleep(Duration::from_millis(120)).await;
                    let updated = mgr
                        .list_windows(&sess)
                        .await
                        .ok()
                        .and_then(|ws| ws.into_iter().find(|w| w.hwnd == hwnd));
                    return Ok(text_content(json!({
                        "ok": true,
                        "hwnd": hwnd,
                        "used_wechat_hotkey": false,
                        "detail": focus_detail,
                        "window": updated,
                    })));
                }
                if detail.as_deref() == Some("tray_hidden_use_hotkey")
                    || query.is_some_and(is_wechat_query)
                {
                    need_wechat_hotkey = wechat_fallback;
                }
            } else if query.is_some_and(is_wechat_query) && wechat_fallback {
                need_wechat_hotkey = true;
            }

            if need_wechat_hotkey {
                let (svc, _, _) = mgr.ensure_service().await?;
                let platform = sess.state.lock().unwrap().platform;
                let chord = if platform == Platform::Mac {
                    vec![
                        "ControlLeft".to_string(),
                        "MetaLeft".to_string(),
                        "KeyW".to_string(),
                    ]
                } else {
                    vec![
                        "ControlLeft".to_string(),
                        "AltLeft".to_string(),
                        "KeyW".to_string(),
                    ]
                };
                send_chord(&svc, sid, &chord).await?;
                tokio::time::sleep(Duration::from_millis(450)).await;

                let after = mgr.list_windows(&sess).await?;
                let q_str = query.unwrap_or("微信");
                let cands: Vec<&WindowEntry> = after
                    .iter()
                    .filter(|w| window_matches(w, q_str) && w.visible)
                    .collect();
                if let Some(best) = pick_best_window(&cands).cloned() {
                    let _ = mgr.focus_window(&sess, best.hwnd).await;
                    return Ok(text_content(json!({
                        "ok": true,
                        "hwnd": best.hwnd,
                        "used_wechat_hotkey": true,
                        "window": best,
                    })));
                }
            }

            Ok(text_content(json!({
                "ok": false,
                "used_wechat_hotkey": need_wechat_hotkey,
                "detail": focus_detail.unwrap_or_else(|| "no matching top-level window found".into()),
            })))
        }
        other => bail!("unknown windows action: {other:?}"),
    }
}

async fn tool_clipboard_get(mgr: &Arc<McpManager>, args: Value) -> Result<Value> {
    let sid_arg = opt_u32(&args, "session_id")?;
    let sess = mgr.get_session(sid_arg)?;
    let (kind, text, image_dims) = mgr.read_clipboard_info(&sess).await?;
    let mut out = json!({
        "kind": kind,
        "text": text,
    });
    if let Some((w, h)) = image_dims {
        out["image_width"] = json!(w);
        out["image_height"] = json!(h);
    }
    Ok(text_content(out))
}

async fn tool_clipboard_set(mgr: &Arc<McpManager>, args: Value) -> Result<Value> {
    let sid_arg = opt_u32(&args, "session_id")?;
    let sess = mgr.get_session(sid_arg)?;
    ensure_writable(&sess, "airhand_clipboard_set")?;
    let sid = sess.sid();
    let has_text = args.get("text").is_some_and(|v| !v.is_null());
    let has_files = args.get("files").is_some_and(|v| !v.is_null());
    if has_text == has_files {
        bail!("provide exactly one of `text` or `files`");
    }

    let (svc, _, _) = mgr.ensure_service().await?;

    if has_text {
        let text = args
            .get("text")
            .and_then(Value::as_str)
            .ok_or_else(|| anyhow!("`text` must be a string"))?;
        if text.is_empty() {
            bail!("`text` cannot be empty");
        }
        if text.len() > MAX_CLIPBOARD_TEXT {
            bail!(
                "`text` exceeds maximum clipboard size ({} > {MAX_CLIPBOARD_TEXT} bytes)",
                text.len()
            );
        }
        svc.command(Command::Clipboard {
            sid,
            text: text.to_string(),
        })
        .map_err(|e| anyhow!("{e}"))?;
        tokio::time::sleep(Duration::from_millis(80)).await;
        return Ok(text_content(json!({
            "status": "ok",
            "kind": "text",
            "bytes": text.len(),
        })));
    }

    let (mcp_capable, platform) = {
        let st = sess.state.lock().unwrap();
        (st.mcp_capable, st.platform)
    };
    if !mcp_capable {
        bail!(
            "remote host is running Airhand < 0.3.7 without eager CF_HDROP / NSURL file staging; upgrade remote Airhand first"
        );
    }

    let arr = args
        .get("files")
        .and_then(Value::as_array)
        .ok_or_else(|| anyhow!("`files` must be an array of local file paths"))?;
    if arr.is_empty() {
        bail!("`files` array cannot be empty");
    }
    let mut paths = Vec::with_capacity(arr.len());
    for v in arr {
        let s = v
            .as_str()
            .ok_or_else(|| anyhow!("each item in `files` must be a path string"))?;
        let pb = PathBuf::from(s);
        if !pb.exists() {
            bail!("local file does not exist: {s}");
        }
        paths.push(pb);
    }

    let provider = LocalFs::new(&paths);
    if provider.is_empty() {
        bail!("none of the specified local paths could be prepared for transfer");
    }

    if platform == Platform::Windows {
        let mut ready = false;
        for _ in 0..20 {
            let st = mgr.query_system_status(&sess).await?;
            if st.locked {
                bail!("remote Windows screen is locked; unlock it before staging clipboard files");
            }
            if st.tray_ready {
                ready = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(250)).await;
        }
        if !ready {
            bail!(
                "remote Windows user tray agent is not connected yet (`tray_ready: false`); wait a moment after login/unlock and retry"
            );
        }
    }

    let (clip_id, files_handle) = svc
        .offer_staged_files(sid, Arc::new(provider))
        .map_err(|e| anyhow!("{e}"))?;
    let Some(clip) = clip_id else {
        bail!("failed to announce staged files to remote host");
    };
    if !files_handle.await_ready(Duration::from_secs(60)).await {
        bail!("timed out waiting for remote host to finish staging files onto clipboard");
    }

    let paste_shortcut = if platform == Platform::Mac {
        "[\"Cmd\", \"V\"]"
    } else {
        "[\"Ctrl\", \"V\"]"
    };
    Ok(text_content(json!({
        "status": "ready_to_paste",
        "kind": "files",
        "clip": clip,
        "count": paths.len(),
        "paste_hint": format!("Files are eagerly staged on the remote clipboard; focus the target input/chat window and send hotkey {paste_shortcut}"),
    })))
}

async fn tool_power_and_privacy(mgr: &Arc<McpManager>, args: Value) -> Result<Value> {
    let sid_arg = opt_u32(&args, "session_id")?;
    let sess = mgr.get_session(sid_arg)?;
    let sid = sess.sid();
    let (svc, _, _) = mgr.ensure_service().await?;

    let mut changed = false;
    if let Some(ro) = args.get("read_only").and_then(Value::as_bool) {
        mgr.set_session_read_only(&sess, ro, !ro).await?;
        changed = true;
    }

    let has_mutations = args.get("privacy").is_some_and(|v| !v.is_null())
        || args.get("mute_host").is_some_and(|v| !v.is_null())
        || args.get("lock_on_disconnect").is_some_and(|v| !v.is_null())
        || args.get("select_display").is_some_and(|v| !v.is_null())
        || args.get("power").is_some_and(|v| !v.is_null());
    if has_mutations {
        ensure_writable(&sess, "airhand_power_and_privacy")?;
    }

    if let Some(enabled) = args.get("privacy").and_then(Value::as_bool) {
        sess.state.lock().unwrap().privacy_wanted = enabled;
        svc.command(Command::Privacy { sid, enabled })
            .map_err(|e| anyhow!("{e}"))?;
        changed = true;
    }
    if let Some(enabled) = args.get("mute_host").and_then(Value::as_bool) {
        svc.command(Command::HostMute { sid, enabled })
            .map_err(|e| anyhow!("{e}"))?;
        changed = true;
    }
    if let Some(enabled) = args.get("lock_on_disconnect").and_then(Value::as_bool) {
        svc.command(Command::LockOnDisconnect { sid, enabled })
            .map_err(|e| anyhow!("{e}"))?;
        changed = true;
    }
    if let Some(index) = opt_u32(&args, "select_display")? {
        ensure_stream0_display(&svc, &sess, index as u8).await?;
        changed = true;
    }
    if let Some(p) = args.get("power").and_then(Value::as_str) {
        let action = match p {
            "lock" => PowerAction::Lock,
            "sleep" => PowerAction::Sleep,
            "reboot" => PowerAction::Reboot,
            "shutdown" => PowerAction::Shutdown,
            other => bail!("unsupported power action: {other:?}"),
        };
        svc.command(Command::Power { sid, action })
            .map_err(|e| anyhow!("{e}"))?;
        changed = true;
    }

    if changed {
        tokio::time::sleep(Duration::from_millis(120)).await;
    }
    let sys = mgr.query_system_status(&sess).await.ok();
    Ok(text_content(session_snapshot(&sess, sys)))
}
