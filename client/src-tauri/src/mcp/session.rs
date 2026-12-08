//! MCP 控制端会话管理器：复用 `ControllerService`，维护并发远控会话、异步请求回执、截图观测表、
//! 0.3.6 旧版 H.264 关键帧/增量帧软件解码兜底，以及单次失败即锁存的解锁熔断器。

use std::collections::{HashMap, HashSet, VecDeque};
use std::io::Cursor;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex, Weak};
use std::time::{Duration, Instant};

use airhand_link::controller::{
    Command, ConnectOptions, ControllerService, Frontend, SessionEvent, SessionUi, UiClosed,
};
use airhand_link::{Problem, ServerState};
use airhand_proto::media::{self, VideoHeader};
use airhand_proto::session::{
    ClipboardKind, Codec, ControllerMsg, CropRect, DisplayInfo, HostMsg, HostMuteState,
    ImageFormat, Platform, PrivacyState, QualitySettings, ScreenshotReply, ScreenshotRequest,
    SystemStatusReply, WindowEntry,
};
use anyhow::{Result, anyhow, bail};
use image::codecs::jpeg::JpegEncoder;
use image::ExtendedColorType;
use openh264::formats::YUVSource;
use sha2::{Digest, Sha256};
use tokio::sync::{Notify, broadcast, oneshot, watch};

use super::keys::{MAX_OBSERVATIONS, Observation};
use crate::devices::Device;

#[derive(Default)]
struct PendingReplies {
    screenshots: HashMap<u32, oneshot::Sender<ScreenshotReply>>,
    system_status: HashMap<u32, oneshot::Sender<SystemStatusReply>>,
    windows_list: HashMap<u32, oneshot::Sender<(Vec<WindowEntry>, Option<String>)>>,
    focus_window: HashMap<u32, oneshot::Sender<(bool, Option<String>)>>,
    clipboard: HashMap<
        u32,
        oneshot::Sender<(
            ClipboardKind,
            Option<String>,
            Option<String>,
            Option<(u32, u32)>,
        )>,
    >,
}

pub struct LegacyFrame {
    pub width: u32,
    pub height: u32,
    pub rgb: Vec<u8>,
}

pub struct SessionState {
    pub sid: u32,
    pub code: String,
    pub hostname: String,
    pub os: String,
    pub version: String,
    pub platform: Platform,
    pub displays: Vec<DisplayInfo>,
    pub shown_display_0: u8,
    pub mcp_capable: bool,
    pub mcp_version: u16,
    pub read_only: bool,
    pub hello_received: bool,
    pub privacy_state: PrivacyState,
    pub privacy_detail: Option<String>,
    pub host_mute_state: HostMuteState,
    pub host_mute_detail: Option<String>,
    pub last_clipboard_text: Option<String>,
    pub closed_reason: Option<String>,
    pub observations: VecDeque<Observation>,
    pub next_obs_seq: u64,
    pub legacy_frame: Option<LegacyFrame>,
    pub last_cursor: Option<(u8, f32, f32)>,
}

pub struct ActiveSession {
    pub sid: AtomicU32,
    pub code: String,
    pub state: Mutex<SessionState>,
    pub hello_notify: Notify,
    pending: Mutex<PendingReplies>,
    next_req_id: AtomicU32,
    legacy_decoder: Mutex<Option<openh264::decoder::Decoder>>,
}

impl ActiveSession {
    pub fn sid(&self) -> u32 {
        self.sid.load(Ordering::Acquire)
    }

    pub fn next_req(&self) -> u32 {
        self.next_req_id.fetch_add(1, Ordering::Relaxed).max(1)
    }

    pub fn record_observation(
        &self,
        display: u8,
        display_width: u32,
        display_height: u32,
        crop: CropRect,
        image_width: u32,
        image_height: u32,
    ) -> Observation {
        let mut st = self.state.lock().unwrap();
        st.observations.retain(|o| !o.is_expired());
        st.next_obs_seq += 1;
        let id = format!("obs_{}_{}", self.sid(), st.next_obs_seq);
        let obs = Observation {
            id,
            display,
            display_width,
            display_height,
            crop,
            image_width,
            image_height,
            created_at: Instant::now(),
        };
        st.observations.push_back(obs.clone());
        while st.observations.len() > MAX_OBSERVATIONS {
            st.observations.pop_front();
        }
        obs
    }

    pub fn resolve_observation(&self, obs_id: &str) -> Result<Observation> {
        let mut st = self.state.lock().unwrap();
        st.observations.retain(|o| !o.is_expired());
        let Some(obs) = st.observations.iter().find(|o| o.id == obs_id).cloned() else {
            bail!(
                "observation_id {obs_id:?} expired or belongs to another session; take a fresh screenshot first"
            );
        };
        let disp = st
            .displays
            .iter()
            .find(|d| d.index == obs.display)
            .or_else(|| st.displays.get(obs.display as usize));
        if let Some(d) = disp
            && (d.width != obs.display_width || d.height != obs.display_height)
        {
            bail!(
                "display {} resolution changed ({}x{} -> {}x{}); take a fresh screenshot first",
                obs.display,
                obs.display_width,
                obs.display_height,
                d.width,
                d.height
            );
        }
        Ok(obs)
    }
}

struct McpUi {
    sid: u32,
    session: Arc<ActiveSession>,
    svc: Weak<Mutex<Option<Arc<ControllerService>>>>,
}

impl SessionUi for McpUi {
    fn packet(&self, packet: Vec<u8>) -> Result<(), UiClosed> {
        if media::Kind::of(&packet) == Some(media::Kind::Video)
            && let Some(h) = VideoHeader::decode_any(&packet)
        {
            if let Some(holder) = self.svc.upgrade()
                && let Some(svc) = holder.lock().unwrap().clone()
            {
                let _ = svc.ack(self.sid, h.stream, h.seq);
            }
            let mcp_capable = self.session.state.lock().unwrap().mcp_capable;
            if !mcp_capable
                && h.codec == Codec::H264
                && let Some(payload) = media::payload(&packet)
            {
                let mut dec_guard = self.session.legacy_decoder.lock().unwrap();
                if dec_guard.is_none() {
                    *dec_guard = openh264::decoder::Decoder::new().ok();
                }
                if let Some(dec) = dec_guard.as_mut()
                    && let Ok(Some(yuv)) = dec.decode(payload)
                {
                    let (w, hh) = yuv.dimensions();
                    let mut rgb = vec![0u8; w * hh * 3];
                    yuv.write_rgb8(&mut rgb);
                    self.session.state.lock().unwrap().legacy_frame = Some(LegacyFrame {
                        width: w as u32,
                        height: hh as u32,
                        rgb,
                    });
                }
            }
        }
        Ok(())
    }

    fn event(&self, event: SessionEvent) -> Result<(), UiClosed> {
        match event {
            SessionEvent::Hello {
                hostname,
                os,
                version,
                displays,
                current,
                shown,
                platform,
                ..
            } => {
                let mut st = self.session.state.lock().unwrap();
                st.hostname = hostname;
                st.os = os;
                st.version = version;
                st.displays = displays;
                st.shown_display_0 = shown.first().copied().unwrap_or(current);
                st.platform = platform;
                st.hello_received = true;
                drop(st);
                self.session.hello_notify.notify_waiters();
            }
            SessionEvent::Displays {
                displays,
                current,
                shown,
            } => {
                let mut st = self.session.state.lock().unwrap();
                if st.displays != displays {
                    st.observations.clear();
                }
                st.displays = displays;
                st.shown_display_0 = shown.first().copied().unwrap_or(current);
            }
            SessionEvent::Clipboard { text } => {
                self.session.state.lock().unwrap().last_clipboard_text = Some(text);
            }
            SessionEvent::Privacy { state, detail } => {
                let mut st = self.session.state.lock().unwrap();
                st.privacy_state = state;
                st.privacy_detail = detail;
            }
            SessionEvent::HostMute { state, detail } => {
                let mut st = self.session.state.lock().unwrap();
                st.host_mute_state = state;
                st.host_mute_detail = detail;
            }
            SessionEvent::Closed { reason, .. } => {
                let mut st = self.session.state.lock().unwrap();
                st.closed_reason = Some(reason.to_string());
                drop(st);
                self.session.hello_notify.notify_waiters();
            }
            _ => {}
        }
        Ok(())
    }

    fn host_reply(&self, msg: HostMsg) -> Result<(), UiClosed> {
        match msg {
            HostMsg::McpReady { version } => {
                {
                    let mut st = self.session.state.lock().unwrap();
                    st.mcp_version = version;
                    st.mcp_capable = version >= 1;
                }
                self.session.hello_notify.notify_waiters();
                if let Some(holder) = self.svc.upgrade()
                    && let Some(svc) = holder.lock().unwrap().clone()
                {
                    let _ = svc.send_control(
                        self.sid,
                        ControllerMsg::SetVideoEnabled { enabled: false },
                    );
                }
            }
            HostMsg::Screenshot(rep) => {
                if let Some(tx) = self
                    .session
                    .pending
                    .lock()
                    .unwrap()
                    .screenshots
                    .remove(&rep.req_id)
                {
                    let _ = tx.send(rep);
                }
            }
            HostMsg::SystemStatus(rep) => {
                if let Some(tx) = self
                    .session
                    .pending
                    .lock()
                    .unwrap()
                    .system_status
                    .remove(&rep.req_id)
                {
                    let _ = tx.send(rep);
                }
            }
            HostMsg::WindowsList {
                req_id,
                windows,
                error,
            } => {
                if let Some(tx) = self
                    .session
                    .pending
                    .lock()
                    .unwrap()
                    .windows_list
                    .remove(&req_id)
                {
                    let _ = tx.send((windows, error));
                }
            }
            HostMsg::FocusWindowResult { req_id, ok, detail } => {
                if let Some(tx) = self
                    .session
                    .pending
                    .lock()
                    .unwrap()
                    .focus_window
                    .remove(&req_id)
                {
                    let _ = tx.send((ok, detail));
                }
            }
            HostMsg::ClipboardContent {
                req_id,
                text,
                error,
                kind,
                image_dims,
            } => {
                if let Some(tx) = self
                    .session
                    .pending
                    .lock()
                    .unwrap()
                    .clipboard
                    .remove(&req_id)
                {
                    let _ = tx.send((kind, text, error, image_dims));
                }
            }
            _ => {}
        }
        Ok(())
    }
}

struct ClientRuntime {
    public_key: [u8; 32],
    service_holder: Arc<Mutex<Option<Arc<ControllerService>>>>,
    service: Arc<ControllerService>,
    server_rx: watch::Receiver<ServerState>,
    online_tx: broadcast::Sender<u32>,
}

pub struct McpManager {
    runtime: tokio::sync::Mutex<Option<ClientRuntime>>,
    sessions: Mutex<HashMap<u32, Arc<ActiveSession>>>,
    failed_unlocks: Mutex<HashSet<(String, [u8; 32])>>,
}

impl Default for McpManager {
    fn default() -> Self {
        Self {
            runtime: tokio::sync::Mutex::new(None),
            sessions: Mutex::new(HashMap::new()),
            failed_unlocks: Mutex::new(HashSet::new()),
        }
    }
}

impl McpManager {
    pub fn secret_hash(secret: &str) -> [u8; 32] {
        let mut h = Sha256::new();
        h.update(secret.as_bytes());
        h.finalize().into()
    }

    pub fn is_unlock_latched(&self, code: &str, secret: &str) -> bool {
        self.failed_unlocks
            .lock()
            .unwrap()
            .contains(&(code.to_string(), Self::secret_hash(secret)))
    }

    pub fn latch_unlock_failure(&self, code: &str, secret: &str) {
        self.failed_unlocks
            .lock()
            .unwrap()
            .insert((code.to_string(), Self::secret_hash(secret)));
    }

    pub fn clear_unlock_latch_for_device(&self, code: &str) {
        self.failed_unlocks
            .lock()
            .unwrap()
            .retain(|(c, _)| c != code);
    }

    /// 获取已连接上中转服务器的 `ControllerService`（首次或切换控制器密钥时启动，最多等待 8s 连上中转）。
    pub async fn ensure_service(
        &self,
    ) -> Result<(
        Arc<ControllerService>,
        Arc<Mutex<Option<Arc<ControllerService>>>>,
        broadcast::Receiver<u32>,
    )> {
        let (identity, unsaved) = crate::config::controller_identity();
        if unsaved.is_some() {
            bail!(
                "local controller identity is not initialized yet; please open the Airhand console once and pair your target computer first"
            );
        }
        let pub_key = *identity.public();
        let mut guard = self.runtime.lock().await;
        let need_new = guard.as_ref().is_none_or(|rt| rt.public_key != pub_key);
        if need_new {
            let (server_tx, server_rx) = watch::channel(ServerState::Connecting);
            let (online_tx, _) = broadcast::channel(32);
            let online_cb = online_tx.clone();
            let holder: Arc<Mutex<Option<Arc<ControllerService>>>> = Arc::new(Mutex::new(None));
            let svc = Arc::new(ControllerService::start(
                crate::config::link_readonly(),
                tokio::runtime::Handle::current(),
                Arc::new(move |s| {
                    let _ = server_tx.send(s);
                }),
                Arc::new(move |code| {
                    let _ = online_cb.send(code);
                }),
                identity,
            ));
            *holder.lock().unwrap() = Some(svc.clone());
            *guard = Some(ClientRuntime {
                public_key: pub_key,
                service_holder: holder,
                service: svc,
                server_rx,
                online_tx,
            });
        }
        let rt = guard.as_ref().expect("initialized");
        let mut rx = rt.server_rx.clone();
        if *rx.borrow() != ServerState::Connected {
            tokio::time::timeout(
                Duration::from_secs(8),
                rx.wait_for(|s| *s == ServerState::Connected),
            )
            .await
            .map_err(|_| anyhow!("timed out connecting to Airhand relay server"))?
            .map_err(|_| anyhow!("relay state channel closed"))?;
        }
        Ok((
            rt.service.clone(),
            rt.service_holder.clone(),
            rt.online_tx.subscribe(),
        ))
    }

    /// 查找匹配 `target`（别名、主机名或 6 位控制码，忽略大小写与空格）的已保存设备。
    pub fn find_saved_device(target: &str) -> Result<(Device, Vec<Device>)> {
        let all = crate::devices::load();
        let needle = target.trim();
        if needle.is_empty() {
            bail!("device target cannot be empty");
        }
        let digits: String = needle.chars().filter(|c| c.is_ascii_digit()).collect();
        let found = all
            .iter()
            .find(|d| {
                d.code == digits
                    || d.alias
                        .as_deref()
                        .is_some_and(|a| a.eq_ignore_ascii_case(needle))
                    || d.name.eq_ignore_ascii_case(needle)
            })
            .or_else(|| {
                let lower = needle.to_lowercase();
                all.iter().find(|d| {
                    d.alias
                        .as_deref()
                        .is_some_and(|a| a.to_lowercase().contains(&lower))
                        || d.name.to_lowercase().contains(&lower)
                })
            })
            .cloned();
        let Some(dev) = found else {
            bail!(
                "no saved device matched {needle:?}; call `airhand_list_devices` to inspect available saved devices"
            );
        };
        Ok((dev, all))
    }

    pub fn get_session(&self, sid: Option<u32>) -> Result<Arc<ActiveSession>> {
        let mut map = self.sessions.lock().unwrap();
        map.retain(|_, s| s.state.lock().unwrap().closed_reason.is_none());
        if let Some(sid) = sid {
            return map
                .get(&sid)
                .cloned()
                .ok_or_else(|| anyhow!("session {sid} is not active"));
        }
        if map.len() == 1 {
            return Ok(map.values().next().unwrap().clone());
        }
        if map.is_empty() {
            bail!("no active remote session; call `airhand_connect` first");
        }
        bail!(
            "multiple sessions are active ({:?}); please pass explicit `session_id`",
            map.keys().collect::<Vec<_>>()
        )
    }

    pub fn list_active_sessions(&self) -> Vec<Arc<ActiveSession>> {
        let mut map = self.sessions.lock().unwrap();
        map.retain(|_, s| s.state.lock().unwrap().closed_reason.is_none());
        map.values().cloned().collect()
    }

    pub fn remove_session(&self, sid: u32) -> Option<Arc<ActiveSession>> {
        self.sessions.lock().unwrap().remove(&sid)
    }

    pub async fn connect_device(&self, dev: &Device) -> Result<Arc<ActiveSession>> {
        self.connect_device_raw(dev)
            .await
            .map_err(|p| anyhow!("connecting to {} ({}) failed: {p}", dev.name, dev.code))
    }

    pub async fn connect_device_raw(
        &self,
        dev: &Device,
    ) -> std::result::Result<Arc<ActiveSession>, Problem> {
        // Reuse existing live session to the same device code if already connected
        if let Some(existing) = self
            .list_active_sessions()
            .into_iter()
            .find(|s| s.code == dev.code)
        {
            return Ok(existing);
        }

        let (svc, holder, _) = self
            .ensure_service()
            .await
            .map_err(|e| Problem::failed(e.to_string()))?;
        let active = Arc::new(ActiveSession {
            sid: AtomicU32::new(0),
            code: dev.code.clone(),
            state: Mutex::new(SessionState {
                sid: 0,
                code: dev.code.clone(),
                hostname: dev.name.clone(),
                os: dev.os.clone(),
                version: String::new(),
                platform: Platform::Windows,
                displays: Vec::new(),
                shown_display_0: 0,
                mcp_capable: false,
                mcp_version: 0,
                read_only: false,
                hello_received: false,
                privacy_state: PrivacyState::Off,
                privacy_detail: None,
                host_mute_state: HostMuteState::Off,
                host_mute_detail: None,
                last_clipboard_text: None,
                closed_reason: None,
                observations: VecDeque::new(),
                next_obs_seq: 0,
                legacy_frame: None,
                last_cursor: None,
            }),
            hello_notify: Notify::new(),
            pending: Mutex::new(PendingReplies::default()),
            next_req_id: AtomicU32::new(1),
            legacy_decoder: Mutex::new(None),
        });

        // Start with lightweight 5fps 720p H.264; if the host sends McpReady, McpUi immediately pauses video!
        let opts = ConnectOptions {
            resume: dev.resume,
            host_key: dev.host_key.clone(),
            pairing: None,
            settings: QualitySettings {
                fps: 5,
                bitrate_kbps: 800,
                max_short: 720,
                adaptive: true,
                codec: Codec::H264,
                draw_cursor: false,
                chroma_444: false,
            },
            audio: false,
            view: Vec::new(),
        };

        let ui_session = active.clone();
        let ui_holder = Arc::downgrade(&holder);

        struct DeferredUi {
            session: Arc<ActiveSession>,
            svc: Weak<Mutex<Option<Arc<ControllerService>>>>,
        }
        impl SessionUi for DeferredUi {
            fn packet(&self, packet: Vec<u8>) -> Result<(), UiClosed> {
                McpUi {
                    sid: self.session.sid(),
                    session: self.session.clone(),
                    svc: self.svc.clone(),
                }
                .packet(packet)
            }
            fn event(&self, event: SessionEvent) -> Result<(), UiClosed> {
                McpUi {
                    sid: self.session.sid(),
                    session: self.session.clone(),
                    svc: self.svc.clone(),
                }
                .event(event)
            }
            fn host_reply(&self, msg: HostMsg) -> Result<(), UiClosed> {
                McpUi {
                    sid: self.session.sid(),
                    session: self.session.clone(),
                    svc: self.svc.clone(),
                }
                .host_reply(msg)
            }
        }

        let info = svc
            .connect(
                &dev.code,
                opts,
                Arc::new(DeferredUi {
                    session: ui_session,
                    svc: ui_holder,
                }),
                Frontend::Browser,
            )
            .await?;

        active.sid.store(info.sid, Ordering::Release);
        {
            let mut st = active.state.lock().unwrap();
            st.sid = info.sid;
        }
        // Wait for Hello + McpReady (event-driven via hello_notify so high-latency relays never race McpReady)
        let deadline = Instant::now() + Duration::from_secs(3);
        let mut hello_seen_at: Option<Instant> = None;
        while Instant::now() < deadline {
            let (mcp_ver, hello_done, host_ver, closed) = {
                let st = active.state.lock().unwrap();
                (
                    st.mcp_version,
                    st.hello_received,
                    st.version.clone(),
                    st.closed_reason.is_some(),
                )
            };
            if closed || mcp_ver > 0 {
                break;
            }
            if hello_done {
                if host_ver == "0.3.6" {
                    break;
                }
                let since_hello = *hello_seen_at.get_or_insert_with(Instant::now);
                if since_hello.elapsed() >= Duration::from_millis(900) {
                    break;
                }
            }
            let _ = tokio::time::timeout(
                Duration::from_millis(120),
                active.hello_notify.notified(),
            )
            .await;
        }
        {
            let st = active.state.lock().unwrap();
            if st.mcp_capable {
                let _ = svc.send_control(info.sid, ControllerMsg::SetVideoEnabled { enabled: false });
            }
        }
        self.sessions.lock().unwrap().insert(info.sid, active.clone());
        Ok(active)
    }

    /// 同步更新会话只读观测锁状态，并在切换为 `read_only: true` 时立即通知被控端释放已持有的黑屏/静音/按键租约。
    pub async fn set_session_read_only(
        &self,
        sess: &Arc<ActiveSession>,
        read_only: bool,
    ) -> Result<()> {
        let (sid, mcp_ver) = {
            let mut st = sess.state.lock().unwrap();
            st.read_only = read_only;
            (st.sid, st.mcp_version)
        };
        let (svc, _, _) = self.ensure_service().await?;
        if mcp_ver >= 2 {
            svc.send_control(sid, ControllerMsg::SetMcpSession { read_only })
                .map_err(|e| anyhow!("{e}"))?;
        } else if read_only {
            let _ = svc.command(Command::LockOnDisconnect {
                sid,
                enabled: false,
            });
            let _ = svc.command(Command::Privacy {
                sid,
                enabled: false,
            });
            let _ = svc.command(Command::HostMute {
                sid,
                enabled: false,
            });
        }
        Ok(())
    }

    pub async fn query_system_status(
        &self,
        sess: &Arc<ActiveSession>,
    ) -> Result<SystemStatusReply> {
        let sid = sess.state.lock().unwrap().sid;
        let mcp_capable = sess.state.lock().unwrap().mcp_capable;
        if !mcp_capable {
            return Ok(SystemStatusReply {
                req_id: 0,
                locked: false,
                uac_prompt: false,
                user_logged_in: true,
                desktop_name: "legacy-host".into(),
                caps_lock: false,
                sas_required: false,
                tray_ready: true,
                local_idle_ms: 0,
                human_controllers: 0,
                remote_human_idle_ms: u64::MAX,
            });
        }
        let (svc, _, _) = self.ensure_service().await?;
        let req_id = sess.next_req();
        let (tx, rx) = oneshot::channel();
        sess.pending
            .lock()
            .unwrap()
            .system_status
            .insert(req_id, tx);
        svc.send_control(sid, ControllerMsg::QuerySystemStatus { req_id })
            .map_err(|e| anyhow!("{e}"))?;
        let rep = tokio::time::timeout(Duration::from_secs(5), rx)
            .await
            .map_err(|_| anyhow!("timed out waiting for SystemStatus reply"))??;
        if !rep.locked {
            self.clear_unlock_latch_for_device(&sess.code);
        }
        Ok(rep)
    }

    pub async fn capture_screenshot(
        &self,
        sess: &Arc<ActiveSession>,
        display: Option<u8>,
        crop: Option<CropRect>,
        max_long: u16,
        format: ImageFormat,
        quality: u8,
        draw_cursor: bool,
    ) -> Result<(ScreenshotReply, Observation)> {
        let (sid, mcp_capable, default_disp, displays) = {
            let st = sess.state.lock().unwrap();
            (
                st.sid,
                st.mcp_capable,
                st.shown_display_0,
                st.displays.clone(),
            )
        };
        let (svc, _, _) = self.ensure_service().await?;

        if mcp_capable {
            let req_id = sess.next_req();
            let (tx, rx) = oneshot::channel();
            sess.pending.lock().unwrap().screenshots.insert(req_id, tx);
            svc.send_control(
                sid,
                ControllerMsg::CaptureScreenshot(ScreenshotRequest {
                    req_id,
                    display,
                    crop,
                    max_long,
                    format,
                    quality,
                    draw_cursor,
                }),
            )
            .map_err(|e| anyhow!("{e}"))?;
            let rep = tokio::time::timeout(Duration::from_secs(10), rx)
                .await
                .map_err(|_| anyhow!("timed out waiting for Screenshot reply"))??;
            if let Some(err) = &rep.error {
                bail!("remote screenshot failed: {err}");
            }
            let obs = sess.record_observation(
                rep.display,
                rep.display_width,
                rep.display_height,
                rep.crop,
                rep.image_width,
                rep.image_height,
            );
            return Ok((rep, obs));
        }

        // Legacy 0.3.6 fallback: request keyframe if no decoded frame yet and encode JPEG from legacy_frame
        if let Some(d) = display
            && d != default_disp
        {
            let _ = svc.command(Command::Display { sid, index: d });
            tokio::time::sleep(Duration::from_millis(250)).await;
        }
        if sess.state.lock().unwrap().legacy_frame.is_none() {
            let _ = svc.command(Command::Keyframe { sid, stream: 0 });
            for _ in 0..25 {
                tokio::time::sleep(Duration::from_millis(80)).await;
                if sess.state.lock().unwrap().legacy_frame.is_some() {
                    break;
                }
            }
        }
        let st = sess.state.lock().unwrap();
        let Some(frame) = &st.legacy_frame else {
            bail!("no video frame received from legacy 0.3.6 host yet");
        };
        let disp_idx = display.unwrap_or(st.shown_display_0);
        let (dw, dh) = displays
            .iter()
            .find(|d| d.index == disp_idx)
            .map(|d| (d.width, d.height))
            .unwrap_or((frame.width, frame.height));
        let mut jpg = Cursor::new(Vec::new());
        JpegEncoder::new_with_quality(&mut jpg, quality.clamp(50, 92))
            .encode(&frame.rgb, frame.width, frame.height, ExtendedColorType::Rgb8)?;
        let full_crop = CropRect {
            x: 0,
            y: 0,
            width: dw,
            height: dh,
        };
        let rep = ScreenshotReply {
            req_id: 0,
            display: disp_idx,
            display_width: dw,
            display_height: dh,
            crop: full_crop,
            image_width: frame.width,
            image_height: frame.height,
            mime: "image/jpeg".into(),
            data: jpg.into_inner(),
            error: None,
        };
        drop(st);
        let obs = sess.record_observation(
            rep.display,
            rep.display_width,
            rep.display_height,
            rep.crop,
            rep.image_width,
            rep.image_height,
        );
        Ok((rep, obs))
    }

    pub async fn list_windows(&self, sess: &Arc<ActiveSession>) -> Result<Vec<WindowEntry>> {
        let (sid, mcp_capable) = {
            let st = sess.state.lock().unwrap();
            (st.sid, st.mcp_capable)
        };
        if !mcp_capable {
            bail!("remote host is running an older Airhand version (< 0.3.7) without window listing support");
        }
        let (svc, _, _) = self.ensure_service().await?;
        let req_id = sess.next_req();
        let (tx, rx) = oneshot::channel();
        sess.pending.lock().unwrap().windows_list.insert(req_id, tx);
        svc.send_control(sid, ControllerMsg::ListWindows { req_id })
            .map_err(|e| anyhow!("{e}"))?;
        let (windows, err) = tokio::time::timeout(Duration::from_secs(5), rx)
            .await
            .map_err(|_| anyhow!("timed out waiting for WindowsList"))??;
        if let Some(e) = err {
            bail!("{e}");
        }
        Ok(windows)
    }

    pub async fn focus_window(
        &self,
        sess: &Arc<ActiveSession>,
        hwnd: u64,
    ) -> Result<(bool, Option<String>)> {
        let (sid, mcp_capable) = {
            let st = sess.state.lock().unwrap();
            (st.sid, st.mcp_capable)
        };
        if !mcp_capable {
            bail!("remote host is running an older Airhand version (< 0.3.7) without window focus support");
        }
        let (svc, _, _) = self.ensure_service().await?;
        let req_id = sess.next_req();
        let (tx, rx) = oneshot::channel();
        sess.pending.lock().unwrap().focus_window.insert(req_id, tx);
        svc.send_control(sid, ControllerMsg::FocusWindow { req_id, hwnd })
            .map_err(|e| anyhow!("{e}"))?;
        tokio::time::timeout(Duration::from_secs(5), rx)
            .await
            .map_err(|_| anyhow!("timed out waiting for FocusWindowResult"))?
            .map_err(Into::into)
    }

    pub async fn read_clipboard_info(
        &self,
        sess: &Arc<ActiveSession>,
    ) -> Result<(ClipboardKind, String, Option<(u32, u32)>)> {
        let (sid, mcp_capable, cached) = {
            let st = sess.state.lock().unwrap();
            (st.sid, st.mcp_capable, st.last_clipboard_text.clone())
        };
        if !mcp_capable {
            let t = cached.unwrap_or_default();
            let k = if t.is_empty() {
                ClipboardKind::Legacy
            } else {
                ClipboardKind::Text
            };
            return Ok((k, t, None));
        }
        let (svc, _, _) = self.ensure_service().await?;
        let req_id = sess.next_req();
        let (tx, rx) = oneshot::channel();
        sess.pending.lock().unwrap().clipboard.insert(req_id, tx);
        svc.send_control(sid, ControllerMsg::ReadClipboard { req_id })
            .map_err(|e| anyhow!("{e}"))?;
        let (kind, text, err, dims) = tokio::time::timeout(Duration::from_secs(5), rx)
            .await
            .map_err(|_| anyhow!("timed out waiting for ClipboardContent"))??;
        if let Some(e) = err {
            bail!("{e}");
        }
        Ok((kind, text.unwrap_or_default(), dims))
    }

    pub async fn read_clipboard_full(
        &self,
        sess: &Arc<ActiveSession>,
    ) -> Result<(ClipboardKind, String)> {
        let (kind, text, _) = self.read_clipboard_info(sess).await?;
        Ok((kind, text))
    }

    pub async fn read_clipboard(&self, sess: &Arc<ActiveSession>) -> Result<String> {
        let (_, text) = self.read_clipboard_full(sess).await?;
        Ok(text)
    }

    /// 执行瞬态剪贴板写/清操作（`mcp_version >= 2` 走无回声 `TransientClipboard`，旧版回退常规 `Command::Clipboard`）。
    pub async fn write_transient_clipboard(
        &self,
        sess: &Arc<ActiveSession>,
        text: Option<String>,
    ) -> Result<()> {
        let (sid, mcp_ver) = {
            let st = sess.state.lock().unwrap();
            (st.sid, st.mcp_version)
        };
        let (svc, _, _) = self.ensure_service().await?;
        if mcp_ver >= 2 {
            svc.send_control(sid, ControllerMsg::TransientClipboard { text })
                .map_err(|e| anyhow!("{e}"))?;
        } else if let Some(t) = text {
            svc.command(Command::Clipboard { sid, text: t })
                .map_err(|e| anyhow!("{e}"))?;
        }
        Ok(())
    }
}
