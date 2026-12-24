//! MCP 控制端会话管理器：复用 `ControllerService`，维护并发远控会话、异步请求回执、截图观测表、
//! 0.3.6 旧版 H.264 关键帧/增量帧软件解码兜底，以及单次失败即锁存的解锁熔断器。

use std::collections::{HashMap, HashSet, VecDeque};
use std::io::Cursor;
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, Weak};
use std::time::{Duration, Instant};

use airhand_link::controller::{
    Command, ConnectOptions, ControllerService, Frontend, NoticeView, SessionEvent, SessionUi,
    UiClosed,
};
use airhand_link::{Problem, ServerState};
use airhand_proto::media::{self, VideoHeader};
use airhand_proto::session::{
    AnnotationRequest, ClipboardKind, Codec, ControllerMsg, CropRect, DisplayInfo, HostMsg,
    HostMuteState, ImageFormat, McpInterruptReason, Platform, PrivacyState, QualitySettings,
    ScreenshotReply, ScreenshotRequest, SystemStatusReply, UiNode, UiTreeReply, UiTreeRequest,
    WindowEntry,
};
use airhand_proto::signal::ResumeToken;
use anyhow::{Context, Result, anyhow, bail};
use image::codecs::jpeg::JpegEncoder;
use image::ExtendedColorType;
use openh264::formats::YUVSource;
use sha2::{Digest, Sha256};
use tokio::sync::{Notify, broadcast, oneshot, watch};

use super::keys::{MAX_OBSERVATIONS, Observation};
use crate::devices::Device;

#[derive(Debug, Clone, Copy)]
pub struct InterruptInfo {
    pub reason: McpInterruptReason,
    pub seq: u64,
    pub read_only_engaged: bool,
}

#[derive(Debug, Clone)]
pub struct UiTreeSnapshot {
    pub generation: u64,
    pub window_hwnd: u64,
    pub explicit_hwnd: bool,
    pub display: u8,
    pub display_width: u32,
    pub display_height: u32,
    pub nodes: Vec<UiNode>,
    pub created_at: Instant,
}

const MAX_UI_TREE_SNAPSHOTS: usize = 4;
const UI_TREE_TTL: Duration = Duration::from_secs(120);
/// 跨会话全局单调递增的 UI 树世代号，杜绝不同会话或重连之间 `el_<gen>_<id>` 碰撞。
static NEXT_UI_TREE_GEN: AtomicU64 = AtomicU64::new(1);

pub struct ScreenshotOptions {
    pub display: Option<u8>,
    pub crop: Option<CropRect>,
    pub max_long: u16,
    pub format: ImageFormat,
    pub quality: u8,
    pub draw_cursor: bool,
    pub diff_only: bool,
    pub wait_change_ms: u16,
    pub baseline_only: u8,
}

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
    annotate: HashMap<u32, oneshot::Sender<(bool, Option<String>)>>,
    ui_tree: HashMap<u32, oneshot::Sender<UiTreeReply>>,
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
    pub emergency_stopped: bool,
    pub pending_interrupt: Option<InterruptInfo>,
    pub privacy_wanted: bool,
    pub hello_received: bool,
    pub privacy_state: PrivacyState,
    pub privacy_detail: Option<String>,
    pub host_mute_state: HostMuteState,
    pub host_mute_detail: Option<String>,
    pub last_clipboard_text: Option<String>,
    pub closed_reason: Option<String>,
    pub observations: VecDeque<Observation>,
    pub next_obs_seq: u64,
    pub ui_tree_snapshots: VecDeque<UiTreeSnapshot>,
    pub legacy_frame: Option<LegacyFrame>,
    pub last_cursor: Option<(u8, f32, f32)>,
}

pub struct ActiveSession {
    pub sid: AtomicU32,
    pub code: String,
    pub state: Mutex<SessionState>,
    pub hello_notify: Notify,
    pub interrupt_notify: Notify,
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

    pub fn peek_interrupt(&self) -> Option<InterruptInfo> {
        self.state.lock().unwrap().pending_interrupt
    }

    pub fn take_interrupt(&self) -> Option<InterruptInfo> {
        let mut st = self.state.lock().unwrap();
        let info = st.pending_interrupt;
        if let Some(i) = info
            && !i.read_only_engaged
        {
            st.pending_interrupt = None;
        }
        info
    }

    pub fn clear_soft_interrupt(&self) {
        let mut st = self.state.lock().unwrap();
        if st
            .pending_interrupt
            .is_some_and(|i| !i.read_only_engaged)
        {
            st.pending_interrupt = None;
        }
    }

    pub fn record_ui_tree(&self, rep: &UiTreeReply, explicit_hwnd: bool) -> u64 {
        let mut st = self.state.lock().unwrap();
        st.ui_tree_snapshots
            .retain(|s| s.created_at.elapsed() < UI_TREE_TTL);
        let generation = NEXT_UI_TREE_GEN.fetch_add(1, Ordering::Relaxed);
        st.ui_tree_snapshots.push_back(UiTreeSnapshot {
            generation,
            window_hwnd: rep.window_hwnd,
            explicit_hwnd,
            display: rep.display,
            display_width: rep.display_width,
            display_height: rep.display_height,
            nodes: rep.nodes.clone(),
            created_at: Instant::now(),
        });
        while st.ui_tree_snapshots.len() > MAX_UI_TREE_SNAPSHOTS {
            st.ui_tree_snapshots.pop_front();
        }
        generation
    }

    /// 解析 `el_<gen>_<id>` 为 `(display, nx, ny, window_hwnd, explicit_hwnd, role)`，严格校验快照世代与当前显示器几何一致。
    pub fn resolve_element_ref(&self, el_ref: &str) -> Result<(u8, f32, f32, u64, bool, String)> {
        let parts: Vec<&str> = el_ref.trim().split('_').collect();
        if parts.len() != 3 || parts[0] != "el" {
            bail!("invalid `element_ref` {el_ref:?}; expected format `el_<gen>_<id>` from `airhand_ui_tree`");
        }
        let generation: u64 = parts[1]
            .parse()
            .map_err(|_| anyhow!("invalid generation in `element_ref` {el_ref:?}"))?;
        let node_id: u32 = parts[2]
            .parse()
            .map_err(|_| anyhow!("invalid node id in `element_ref` {el_ref:?}"))?;

        let mut st = self.state.lock().unwrap();
        st.ui_tree_snapshots
            .retain(|s| s.created_at.elapsed() < UI_TREE_TTL);
        let Some(snap) = st
            .ui_tree_snapshots
            .iter()
            .find(|s| s.generation == generation)
            .cloned()
        else {
            bail!(
                "element_ref {el_ref:?} expired or belongs to another session; call `airhand_ui_tree` again"
            );
        };
        if snap.display_width == 0 || snap.display_height == 0 {
            bail!("ui tree snapshot for {el_ref:?} has empty display geometry");
        }
        let disp = st
            .displays
            .iter()
            .find(|d| d.index == snap.display)
            .or_else(|| st.displays.get(snap.display as usize));
        if let Some(d) = disp
            && (d.width != snap.display_width || d.height != snap.display_height)
        {
            bail!(
                "display {} resolution changed ({}x{} -> {}x{}) since `airhand_ui_tree`; refresh the UI tree",
                snap.display,
                snap.display_width,
                snap.display_height,
                d.width,
                d.height
            );
        }
        let Some(node) = snap.nodes.iter().find(|n| n.id == node_id) else {
            bail!("node {node_id} not found in ui tree generation {generation}");
        };
        if node.width == 0 || node.height == 0 {
            bail!("element {el_ref:?} ({}) has zero visible bounds", node.role);
        }
        let cx = f64::from(node.x) + f64::from(node.width) * 0.5;
        let cy = f64::from(node.y) + f64::from(node.height) * 0.5;
        let nx = (cx / f64::from(snap.display_width)).clamp(0.0, 1.0) as f32;
        let ny = (cy / f64::from(snap.display_height)).clamp(0.0, 1.0) as f32;
        Ok((
            snap.display,
            nx,
            ny,
            snap.window_hwnd,
            snap.explicit_hwnd,
            node.role.clone(),
        ))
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
                    st.ui_tree_snapshots.clear();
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
            SessionEvent::Notice {
                notice: NoticeView::PrivacyLocalExit,
            } => {
                self.session.state.lock().unwrap().privacy_wanted = false;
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
                self.session.interrupt_notify.notify_waiters();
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
            HostMsg::McpInterrupt {
                reason,
                seq,
                read_only_engaged,
            } => {
                {
                    let mut st = self.session.state.lock().unwrap();
                    if read_only_engaged {
                        st.read_only = true;
                        st.emergency_stopped = true;
                        st.privacy_wanted = false;
                    }
                    st.pending_interrupt = Some(InterruptInfo {
                        reason,
                        seq,
                        read_only_engaged,
                    });
                }
                self.session.interrupt_notify.notify_waiters();
            }
            HostMsg::AnnotateResult { req_id, ok, detail } => {
                if let Some(tx) = self
                    .session
                    .pending
                    .lock()
                    .unwrap()
                    .annotate
                    .remove(&req_id)
                {
                    let _ = tx.send((ok, detail));
                }
            }
            HostMsg::UiTree(rep) => {
                if let Some(tx) = self
                    .session
                    .pending
                    .lock()
                    .unwrap()
                    .ui_tree
                    .remove(&rep.req_id)
                {
                    let _ = tx.send(rep);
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
    /// 本机回环连接缓存的 `(own_code, ResumeToken)`，避免重复连接触发中转限速；控制码变动或被踢后自动作废
    self_resume: Mutex<Option<(String, ResumeToken)>>,
}

impl Default for McpManager {
    fn default() -> Self {
        Self {
            runtime: tokio::sync::Mutex::new(None),
            sessions: Mutex::new(HashMap::new()),
            failed_unlocks: Mutex::new(HashSet::new()),
            self_resume: Mutex::new(None),
        }
    }
}

/// 本机回环直控目标信息（由本机配置或 Windows 系统服务 IPC 动态聚合）
#[derive(Debug, Clone)]
pub(super) struct LocalSelfTarget {
    pub code: String,
    pub hostname: String,
    pub os: String,
    pub host_key: Option<String>,
    pub pairing: Option<String>,
    pub pairing_locked: bool,
    pub already_paired: bool,
    pub saved_prefs: Option<Device>,
}

/// 统一的设备目标解析结果（供 MCP 工具与 `airhand mcp` CLI 共用）
#[derive(Debug, Clone)]
pub(super) enum ResolvedTarget {
    SavedRemote { dev: Device, all: Vec<Device> },
    LocalSelf(LocalSelfTarget),
}

fn is_self_keyword(s: &str) -> bool {
    s.eq_ignore_ascii_case("self")
        || s.eq_ignore_ascii_case("local")
        || s.eq_ignore_ascii_case("localhost")
        || s == "127.0.0.1"
}

pub(super) fn format_code(code: u32) -> String {
    format!("{code:06}")
}

/// 纯同步读取本机回环信息（用于 CLI `list-devices` / `set-unlock` / `clear-unlock` 离线场景）。
pub(super) fn load_local_self_offline(my_pub_hex: Option<&str>) -> Option<LocalSelfTarget> {
    let code_u32 = crate::config::current_local_code()?;
    let code = format_code(code_u32);
    let (hostname, os) = crate::sysinfo::host_identity();
    let saved_prefs = crate::devices::load()
        .into_iter()
        .find(|d| airhand_proto::parse_code(&d.code) == Some(code_u32));

    #[cfg(not(windows))]
    let (host_key, pairing, pairing_locked, already_paired) = {
        let sec = crate::config::host_security();
        let host_key = sec.key.map(|k| {
            let id = airhand_link::secure::Identity::from_private(k);
            airhand_link::secure::hex(id.public())
        });
        let already_paired = my_pub_hex.is_some_and(|pk| {
            sec.pairing
                .paired
                .iter()
                .any(|p| p.key.eq_ignore_ascii_case(pk))
        });
        let pairing = (!sec.pairing.code.is_empty()).then_some(sec.pairing.code);
        (host_key, pairing, sec.pairing.locked, already_paired)
    };

    #[cfg(windows)]
    let (host_key, pairing, pairing_locked, already_paired) = {
        // 离线态不调用 host_security()，避免 Windows 普通用户解密 SYSTEM DPAPI 刷警告
        let already_paired = my_pub_hex.is_some_and(crate::config::is_paired_controller);
        (None, None, false, already_paired)
    };

    Some(LocalSelfTarget {
        code,
        hostname,
        os,
        host_key,
        pairing,
        pairing_locked,
        already_paired,
        saved_prefs,
    })
}

/// 异步读取最新本机回环信息（Windows 优先走本地命名管道 IPC 取实时控制码/公钥/配对码，离线回退 `config.toml`）。
pub(super) async fn load_local_self(my_pub_hex: Option<&str>) -> Option<LocalSelfTarget> {
    #[cfg(windows)]
    {
        let live = crate::winsvc::ipc::query_local_host_status().await;
        let code_u32 = live
            .as_ref()
            .and_then(|st| st.code)
            .or_else(crate::config::current_local_code)?;
        let code = format_code(code_u32);
        let (hostname, os) = crate::sysinfo::host_identity();
        let saved_prefs = crate::devices::load()
            .into_iter()
            .find(|d| airhand_proto::parse_code(&d.code) == Some(code_u32));
        let already_paired = my_pub_hex.is_some_and(crate::config::is_paired_controller);
        let (host_key, pairing, pairing_locked) = match live {
            Some(st) => (st.host_key, st.pairing, st.pairing_locked),
            None => (None, None, false),
        };
        return Some(LocalSelfTarget {
            code,
            hostname,
            os,
            host_key,
            pairing,
            pairing_locked,
            already_paired,
            saved_prefs,
        });
    }
    #[cfg(not(windows))]
    {
        load_local_self_offline(my_pub_hex)
    }
}

/// 按严格优先级解析目标设备，避免 `find_saved_device` 的子串匹配误命中 `.local` 远端主机或本机重名：
/// 1. 保留关键字（`self` / `local` / `localhost` / `127.0.0.1`）或精确本机 6 位码 -> `LocalSelf`
/// 2. 已保存远端设备（排除本机码）的精确控制码 / 别名 / 主机名 -> `SavedRemote`
/// 3. 精确本机主机名 -> `LocalSelf`
/// 4. 已保存远端设备（排除本机码）的子串模糊匹配 -> `SavedRemote`
pub(super) fn resolve_target_from(
    target: &str,
    all_saved: Vec<Device>,
    local_self: Option<LocalSelfTarget>,
) -> Result<ResolvedTarget> {
    let needle = target.trim();
    if needle.is_empty() {
        bail!("device target cannot be empty");
    }
    let parsed_code = airhand_proto::parse_code(needle).map(format_code);
    let own_code = local_self.as_ref().map(|s| s.code.as_str());

    if is_self_keyword(needle)
        || own_code.is_some_and(|c| parsed_code.as_deref() == Some(c))
    {
        return local_self.map(ResolvedTarget::LocalSelf).ok_or_else(|| {
            anyhow!(
                "local Airhand host has no control code yet; start Airhand on this computer first"
            )
        });
    }

    let remotes: Vec<Device> = all_saved
        .iter()
        .filter(|d| own_code != Some(d.code.as_str()))
        .cloned()
        .collect();

    if let Some(dev) = remotes.iter().find(|d| {
        parsed_code.as_deref() == Some(d.code.as_str())
            || d.alias
                .as_deref()
                .is_some_and(|a| a.eq_ignore_ascii_case(needle))
            || d.name.eq_ignore_ascii_case(needle)
    }) {
        return Ok(ResolvedTarget::SavedRemote {
            dev: dev.clone(),
            all: all_saved,
        });
    }

    if let Some(ref local) = local_self
        && !local.hostname.is_empty()
        && local.hostname.eq_ignore_ascii_case(needle)
    {
        return Ok(ResolvedTarget::LocalSelf(local.clone()));
    }

    let lower = needle.to_lowercase();
    if let Some(dev) = remotes.iter().find(|d| {
        d.alias
            .as_deref()
            .is_some_and(|a| a.to_lowercase().contains(&lower))
            || d.name.to_lowercase().contains(&lower)
    }) {
        return Ok(ResolvedTarget::SavedRemote {
            dev: dev.clone(),
            all: all_saved,
        });
    }

    bail!(
        "no saved device matched {needle:?}; call `airhand_list_devices` to inspect available devices (or pass `\"self\"` for this computer)"
    )
}

pub(super) async fn resolve_target(
    target: &str,
    my_pub_hex: Option<&str>,
) -> Result<ResolvedTarget> {
    let saved = crate::devices::load();
    let local = load_local_self(my_pub_hex).await;
    resolve_target_from(target, saved, local)
}

pub(super) fn resolve_target_offline(target: &str) -> Result<ResolvedTarget> {
    let saved = crate::devices::load();
    let local = load_local_self_offline(None);
    resolve_target_from(target, saved, local)
}

/// 生成去重后的统一设备列表（含本机回环条目），供 `airhand_list_devices` 与 `airhand mcp list-devices` 共用。
pub(super) fn build_device_entries(
    saved: Vec<Device>,
    local_self: Option<LocalSelfTarget>,
    active: &[Arc<ActiveSession>],
) -> Vec<serde_json::Value> {
    use serde_json::json;

    let mut items = Vec::new();
    let own_code = local_self.as_ref().map(|s| s.code.clone());

    if let Some(local) = local_self {
        let matched = active.iter().find(|s| s.code == local.code);
        let sid = matched.map(|s| s.sid());
        let read_only = matched.map(|s| s.state.lock().unwrap().read_only);
        let prefs = local.saved_prefs.as_ref();
        items.push(json!({
            "code": local.code,
            "name": if local.hostname.is_empty() { "localhost".to_string() } else { local.hostname },
            "alias": prefs.and_then(|d| d.alias.clone()),
            "self_aliases": ["self", "local"],
            "os": local.os,
            "is_local_self": true,
            "has_resume": true,
            "has_host_key": local.host_key.is_some(),
            "has_mac": prefs.is_some_and(|d| d.mac.is_some()),
            "mac": prefs.and_then(|d| d.mac.clone()),
            "has_unlock_secret": super::store::has_unlock_secret(&local.code),
            "auto_privacy": prefs.and_then(|d| d.auto_privacy),
            "mute_host_audio": prefs.and_then(|d| d.mute_host_audio),
            "lock_on_disconnect": prefs.and_then(|d| d.lock_on_disconnect),
            "connected_session_id": sid,
            "read_only": read_only,
        }));
    }

    for d in saved {
        if own_code.as_deref() == Some(d.code.as_str()) {
            continue;
        }
        let matched = active.iter().find(|s| s.code == d.code);
        let sid = matched.map(|s| s.sid());
        let read_only = matched.map(|s| s.state.lock().unwrap().read_only);
        let has_unlock = super::store::has_unlock_secret(&d.code);
        items.push(json!({
            "code": d.code,
            "name": d.name,
            "alias": d.alias,
            "os": d.os,
            "is_local_self": false,
            "has_resume": d.resume.is_some(),
            "has_host_key": d.host_key.is_some(),
            "has_mac": d.mac.is_some(),
            "mac": d.mac,
            "has_unlock_secret": has_unlock,
            "auto_privacy": d.auto_privacy,
            "mute_host_audio": d.mute_host_audio,
            "lock_on_disconnect": d.lock_on_disconnect,
            "connected_session_id": sid,
            "read_only": read_only,
        }));
    }

    items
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
    ///
    /// 先获取 `self.runtime` 互斥锁再加载/落盘 `controller_identity()`，防止首次并发生成两把随机密钥，
    /// 且必须确认落盘成功后才允许进入后续配对流程（防止未持久化的临时密钥反复挤爆 `[[paired]]`）。
    pub async fn ensure_service(
        &self,
    ) -> Result<(
        Arc<ControllerService>,
        Arc<Mutex<Option<Arc<ControllerService>>>>,
        broadcast::Receiver<u32>,
    )> {
        self.ensure_service_for(true).await
    }

    async fn ensure_service_for(
        &self,
        require_relay: bool,
    ) -> Result<(
        Arc<ControllerService>,
        Arc<Mutex<Option<Arc<ControllerService>>>>,
        broadcast::Receiver<u32>,
    )> {
        let mut guard = self.runtime.lock().await;
        if guard.is_none() {
            let (identity, unsaved) = crate::config::controller_identity();
            if let Some(sealed) = unsaved {
                #[cfg(not(windows))]
                {
                    crate::config::save_controller_key(&sealed).context(
                        "failed to persist local controller identity to config.toml; open the Airhand console once first",
                    )?;
                }
                #[cfg(windows)]
                {
                    crate::winsvc::ipc::save_controller_key_via_pipe(&sealed)
                        .await
                        .context(
                            "failed to persist local controller identity via Airhand service; ensure the Airhand service is running or open the Airhand console once first",
                        )?;
                }
            }
            let pub_key = *identity.public();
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
            if require_relay {
                tokio::time::timeout(
                    Duration::from_secs(8),
                    rx.wait_for(|s| *s == ServerState::Connected),
                )
                .await
                .map_err(|_| anyhow!("timed out connecting to Airhand relay server"))?
                .map_err(|_| anyhow!("relay state channel closed"))?;
            } else {
                // Paired LAN-direct eligible peer: give Relay a brief 400ms head-start, then
                // proceed to `svc.connect()` so LAN Direct-First works even with Relay offline.
                let _ = tokio::time::timeout(
                    Duration::from_millis(400),
                    rx.wait_for(|s| *s == ServerState::Connected),
                )
                .await;
            }
        }
        Ok((
            rt.service.clone(),
            rt.service_holder.clone(),
            rt.online_tx.subscribe(),
        ))
    }

    pub(super) async fn controller_public_key_hex(&self) -> Result<String> {
        let _ = self.ensure_service_for(false).await?;
        let guard = self.runtime.lock().await;
        let pk = guard
            .as_ref()
            .ok_or_else(|| anyhow!("controller runtime not initialized"))?
            .public_key;
        Ok(airhand_link::secure::hex(&pk))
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
        let (sess, _) = self
            .connect_endpoint_raw(
                &dev.code,
                &dev.name,
                &dev.os,
                dev.resume,
                dev.host_key.clone(),
                None,
            )
            .await?;
        Ok(sess)
    }

    /// 回环连接本机正在运行的 Airhand 被控端（自动复用缓存的 `ResumeToken`，并在 KickAll/ForgetPaired/NewCode 后自动刷新重试一次）。
    pub(super) async fn connect_local_self(
        &self,
        initial: &LocalSelfTarget,
        my_pub_hex: &str,
    ) -> Result<Arc<ActiveSession>> {
        if let Some(existing) = self
            .list_active_sessions()
            .into_iter()
            .find(|s| s.code == initial.code)
        {
            return Ok(existing);
        }

        let mut target = initial.clone();
        let mut cached_resume = {
            let mut guard = self.self_resume.lock().unwrap();
            match guard.as_ref() {
                Some((code, tok)) if code == &target.code => Some(*tok),
                Some(_) => {
                    *guard = None;
                    None
                }
                None => None,
            }
        };

        let mut tried_fresh_pairing = false;
        let mut tried_without_resume = cached_resume.is_none();

        loop {
            // 严禁在缺少本机公钥时降级为无公钥钉扎的 TOFU（Pattern::First）
            let Some(host_key) = target.host_key.clone() else {
                bail!(
                    "local Airhand host ({}) E2EE public key is unavailable; make sure Airhand is running on this computer (macOS: `open -a Airhand`, Windows: `Start-Service Airhand`)",
                    target.code
                );
            };
            let pairing = if target.already_paired && !tried_fresh_pairing {
                None
            } else {
                if target.pairing_locked {
                    bail!(
                        "local Airhand host ({}) has pairing temporarily locked after repeated failures; refresh the pairing code in the Airhand tray menu first",
                        target.code
                    );
                }
                match target.pairing.clone() {
                    Some(p) if !p.is_empty() => Some(p),
                    _ => bail!(
                        "local Airhand host ({}) pairing code is unavailable; make sure Airhand is running on this computer (macOS: `open -a Airhand`, Windows: `Start-Service Airhand`)",
                        target.code
                    ),
                }
            };

            match self
                .connect_endpoint_raw(
                    &target.code,
                    &target.hostname,
                    &target.os,
                    cached_resume,
                    Some(host_key),
                    pairing,
                )
                .await
            {
                Ok((sess, maybe_resume)) => {
                    if let Some(resume_tok) = maybe_resume {
                        *self.self_resume.lock().unwrap() = Some((target.code.clone(), resume_tok));
                    }
                    return Ok(sess);
                }
                Err(Problem::Kicked) if !tried_without_resume => {
                    *self.self_resume.lock().unwrap() = None;
                    cached_resume = None;
                    tried_without_resume = true;
                }
                Err(Problem::PairingRequired | Problem::HostKeyChanged)
                    if !tried_fresh_pairing =>
                {
                    tried_fresh_pairing = true;
                    *self.self_resume.lock().unwrap() = None;
                    cached_resume = None;
                    tried_without_resume = true;
                    if let Some(refreshed) = load_local_self(Some(my_pub_hex)).await {
                        target = refreshed;
                    }
                    target.already_paired = false;
                }
                Err(Problem::CodeNotFound | Problem::HostOffline) => {
                    bail!(
                        "local Airhand host daemon appears offline (code {}); start Airhand on this computer first (macOS: `open -a Airhand`, Windows: `Start-Service Airhand`)",
                        target.code
                    );
                }
                Err(other) => {
                    bail!(
                        "connecting to local Airhand host {} ({}) failed: {other}",
                        target.hostname,
                        target.code
                    );
                }
            }
        }
    }

    async fn connect_endpoint_raw(
        &self,
        code: &str,
        hostname: &str,
        os: &str,
        resume: Option<ResumeToken>,
        host_key: Option<String>,
        pairing: Option<String>,
    ) -> std::result::Result<(Arc<ActiveSession>, Option<ResumeToken>), Problem> {
        // Reuse existing live session to the same device code if already connected
        if let Some(existing) = self
            .list_active_sessions()
            .into_iter()
            .find(|s| s.code == code)
        {
            return Ok((existing, resume));
        }

        let require_relay = host_key.is_none() || pairing.is_some();
        let (svc, holder, _) = self
            .ensure_service_for(require_relay)
            .await
            .map_err(|e| Problem::failed(e.to_string()))?;
        let active = Arc::new(ActiveSession {
            sid: AtomicU32::new(0),
            code: code.to_string(),
            state: Mutex::new(SessionState {
                sid: 0,
                code: code.to_string(),
                hostname: hostname.to_string(),
                os: os.to_string(),
                version: String::new(),
                platform: Platform::Windows,
                displays: Vec::new(),
                shown_display_0: 0,
                mcp_capable: false,
                mcp_version: 0,
                read_only: false,
                emergency_stopped: false,
                pending_interrupt: None,
                privacy_wanted: false,
                hello_received: false,
                privacy_state: PrivacyState::Off,
                privacy_detail: None,
                host_mute_state: HostMuteState::Off,
                host_mute_detail: None,
                last_clipboard_text: None,
                closed_reason: None,
                observations: VecDeque::new(),
                next_obs_seq: 0,
                ui_tree_snapshots: VecDeque::new(),
                legacy_frame: None,
                last_cursor: None,
            }),
            hello_notify: Notify::new(),
            interrupt_notify: Notify::new(),
            pending: Mutex::new(PendingReplies::default()),
            next_req_id: AtomicU32::new(1),
            legacy_decoder: Mutex::new(None),
        });

        // Start with lightweight 5fps 720p H.264; if the host sends McpReady, McpUi immediately pauses video!
        let opts = ConnectOptions {
            resume,
            host_key,
            pairing,
            settings: QualitySettings {
                fps: 5,
                bitrate_kbps: 800,
                max_short: 720,
                adaptive: true,
                codec: Codec::H264,
                draw_cursor: false,
                chroma_444: false,
                video_paused: false,
            },
            audio: false,
            view: Vec::new(),
            application: false,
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
                code,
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
        Ok((active, info.resume))
    }

    /// 同步更新会话只读观测锁状态，并在切换为 `read_only: true` 时立即通知被控端释放已持有的黑屏/静音/按键租约。
    /// 若此前由物理双击 `Esc` 触发了硬急停，必须显式传 `clear_emergency: true` 才能恢复可写。
    pub async fn set_session_read_only(
        &self,
        sess: &Arc<ActiveSession>,
        read_only: bool,
        clear_emergency: bool,
    ) -> Result<()> {
        let (sid, mcp_ver) = {
            let mut st = sess.state.lock().unwrap();
            if !read_only && st.emergency_stopped {
                if clear_emergency {
                    st.emergency_stopped = false;
                    st.pending_interrupt = None;
                } else {
                    bail!(
                        "session {} ({}) is emergency-stopped by physical Double-Esc; call `airhand_power_and_privacy` with `{{\"read_only\": false}}` to explicitly resume control",
                        st.sid,
                        st.code
                    );
                }
            }
            st.read_only = read_only;
            if read_only {
                st.privacy_wanted = false;
            } else if st
                .pending_interrupt
                .is_some_and(|i| !i.read_only_engaged)
            {
                st.pending_interrupt = None;
            }
            (st.sid, st.mcp_version)
        };
        let (svc, _, _) = self.ensure_service().await?;
        if mcp_ver >= 2 {
            svc.send_control(
                sid,
                ControllerMsg::SetMcpSession {
                    read_only,
                    clear_emergency,
                },
            )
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
                display_settling: false,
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

    pub async fn capture_screenshot_v2(
        &self,
        sess: &Arc<ActiveSession>,
        opts: ScreenshotOptions,
    ) -> Result<(ScreenshotReply, Option<Observation>)> {
        let (sid, mcp_capable, mcp_ver, default_disp, displays) = {
            let st = sess.state.lock().unwrap();
            (
                st.sid,
                st.mcp_capable,
                st.mcp_version,
                st.shown_display_0,
                st.displays.clone(),
            )
        };
        let (svc, _, _) = self.ensure_service().await?;

        if mcp_capable {
            let req_id = sess.next_req();
            let (tx, rx) = oneshot::channel();
            sess.pending.lock().unwrap().screenshots.insert(req_id, tx);
            let diff_only = mcp_ver >= 4 && opts.diff_only;
            let wait_change_ms = if mcp_ver >= 4 {
                opts.wait_change_ms.min(10_000)
            } else {
                0
            };
            let baseline_only = if mcp_ver >= 4 { opts.baseline_only } else { 0 };
            if let Err(e) = svc.send_control(
                sid,
                ControllerMsg::CaptureScreenshot(ScreenshotRequest {
                    req_id,
                    display: opts.display,
                    crop: opts.crop,
                    max_long: opts.max_long,
                    format: opts.format,
                    quality: opts.quality,
                    draw_cursor: opts.draw_cursor,
                    diff_only,
                    wait_change_ms,
                    baseline_only,
                }),
            ) {
                sess.pending.lock().unwrap().screenshots.remove(&req_id);
                return Err(anyhow!("{e}"));
            }
            let rpc_timeout =
                Duration::from_secs(10) + Duration::from_millis(u64::from(wait_change_ms));
            let rep = match tokio::time::timeout(rpc_timeout, rx).await {
                Ok(Ok(rep)) => rep,
                Ok(Err(e)) => {
                    sess.pending.lock().unwrap().screenshots.remove(&req_id);
                    return Err(e.into());
                }
                Err(_) => {
                    sess.pending.lock().unwrap().screenshots.remove(&req_id);
                    bail!("timed out waiting for Screenshot reply");
                }
            };
            if let Some(err) = &rep.error {
                bail!("remote screenshot failed: {err}");
            }
            if baseline_only != 0 || rep.data.is_empty() || rep.changed == Some(false) {
                return Ok((rep, None));
            }
            let obs = sess.record_observation(
                rep.display,
                rep.display_width,
                rep.display_height,
                rep.crop,
                rep.image_width,
                rep.image_height,
            );
            return Ok((rep, Some(obs)));
        }

        // Legacy 0.3.6 fallback: request keyframe if no decoded frame yet and encode JPEG from legacy_frame
        if let Some(d) = opts.display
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
        let disp_idx = opts.display.unwrap_or(st.shown_display_0);
        let (dw, dh) = displays
            .iter()
            .find(|d| d.index == disp_idx)
            .map(|d| (d.width, d.height))
            .unwrap_or((frame.width, frame.height));
        let mut jpg = Cursor::new(Vec::new());
        JpegEncoder::new_with_quality(&mut jpg, opts.quality.clamp(50, 92))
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
            changed: Some(true),
            diff_ratio_pct: Some(100),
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
        Ok((rep, Some(obs)))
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
        let (rep, obs) = self
            .capture_screenshot_v2(
                sess,
                ScreenshotOptions {
                    display,
                    crop,
                    max_long,
                    format,
                    quality,
                    draw_cursor,
                    diff_only: false,
                    wait_change_ms: 0,
                    baseline_only: 0,
                },
            )
            .await?;
        let obs = obs.ok_or_else(|| anyhow!("screenshot returned empty image data"))?;
        Ok((rep, obs))
    }

    pub async fn annotate(
        &self,
        sess: &Arc<ActiveSession>,
        mut req: AnnotationRequest,
    ) -> Result<(bool, Option<String>)> {
        let (sid, mcp_ver) = {
            let st = sess.state.lock().unwrap();
            (st.sid, st.mcp_version)
        };
        if mcp_ver < 4 {
            bail!("remote host is running an older Airhand version (mcp_version={mcp_ver} < 4) without screen annotation support; upgrade remote Airhand to >= 0.4.18");
        }
        let (svc, _, _) = self.ensure_service().await?;
        let req_id = sess.next_req();
        req.req_id = req_id;
        let (tx, rx) = oneshot::channel();
        sess.pending.lock().unwrap().annotate.insert(req_id, tx);
        if let Err(e) = svc.send_control(sid, ControllerMsg::Annotate(req)) {
            sess.pending.lock().unwrap().annotate.remove(&req_id);
            return Err(anyhow!("{e}"));
        }
        match tokio::time::timeout(Duration::from_secs(5), rx).await {
            Ok(Ok(res)) => Ok(res),
            Ok(Err(e)) => {
                sess.pending.lock().unwrap().annotate.remove(&req_id);
                Err(e.into())
            }
            Err(_) => {
                sess.pending.lock().unwrap().annotate.remove(&req_id);
                bail!("timed out waiting for AnnotateResult")
            }
        }
    }

    pub async fn query_ui_tree(
        &self,
        sess: &Arc<ActiveSession>,
        mut req: UiTreeRequest,
    ) -> Result<UiTreeReply> {
        let (sid, mcp_ver) = {
            let st = sess.state.lock().unwrap();
            (st.sid, st.mcp_version)
        };
        if mcp_ver < 4 {
            bail!("remote host is running an older Airhand version (mcp_version={mcp_ver} < 4) without native UI tree support; upgrade remote Airhand to >= 0.4.18");
        }
        let (svc, _, _) = self.ensure_service().await?;
        let req_id = sess.next_req();
        req.req_id = req_id;
        let (tx, rx) = oneshot::channel();
        sess.pending.lock().unwrap().ui_tree.insert(req_id, tx);
        if let Err(e) = svc.send_control(sid, ControllerMsg::QueryUiTree(req)) {
            sess.pending.lock().unwrap().ui_tree.remove(&req_id);
            return Err(anyhow!("{e}"));
        }
        match tokio::time::timeout(Duration::from_secs(6), rx).await {
            Ok(Ok(rep)) => Ok(rep),
            Ok(Err(e)) => {
                sess.pending.lock().unwrap().ui_tree.remove(&req_id);
                Err(e.into())
            }
            Err(_) => {
                sess.pending.lock().unwrap().ui_tree.remove(&req_id);
                bail!("timed out waiting for UiTree reply")
            }
        }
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

#[cfg(test)]
mod tests {
    use super::*;

    fn mk_dev(code: &str, name: &str, alias: Option<&str>) -> Device {
        Device {
            code: code.to_string(),
            name: name.to_string(),
            alias: alias.map(str::to_string),
            os: "macOS".to_string(),
            last_used: 0,
            quality: None,
            mouse: None,
            swap_ctrl_command: None,
            invert_scroll: None,
            auto_privacy: None,
            lock_on_disconnect: None,
            mute_host_audio: None,
            auto_unlock: None,
            mac: None,
            resume: None,
            host_key: None,
        }
    }

    fn mk_self(code: &str, hostname: &str) -> LocalSelfTarget {
        LocalSelfTarget {
            code: code.to_string(),
            hostname: hostname.to_string(),
            os: "macOS 27.0".to_string(),
            host_key: Some("aa".repeat(32)),
            pairing: Some("123456".to_string()),
            pairing_locked: false,
            already_paired: false,
            saved_prefs: None,
        }
    }

    #[test]
    fn resolve_target_precedence_avoids_local_substring_collision() {
        let saved = vec![
            mk_dev("111111", "studio.local", Some("studio-local")),
            mk_dev("222222", "MacBook-Pro", Some("work-mac")),
            mk_dev("931258", "self-duplicate", Some("my-self")),
        ];
        let local = Some(mk_self("931258", "MacBook-Pro"));

        // 1. 保留关键字与精确本机码永远解析为 LocalSelf，不被 studio.local 劫持
        for kw in ["self", "SELF", "local", "localhost", "127.0.0.1", "931258", "931 258"] {
            match resolve_target_from(kw, saved.clone(), local.clone()).unwrap() {
                ResolvedTarget::LocalSelf(t) => assert_eq!(t.code, "931258", "kw={kw}"),
                other => panic!("expected LocalSelf for {kw}, got {other:?}"),
            }
        }

        // 2. 精确远端主机名优先于本机重名（MacBook-Pro 同时是远端设备名时优先匹配远端）
        match resolve_target_from("MacBook-Pro", saved.clone(), local.clone()).unwrap() {
            ResolvedTarget::SavedRemote { dev, .. } => assert_eq!(dev.code, "222222"),
            other => panic!("expected SavedRemote for MacBook-Pro, got {other:?}"),
        }

        // 3. 精确远端 .local 主机名正常命中远端
        match resolve_target_from("studio.local", saved.clone(), local.clone()).unwrap() {
            ResolvedTarget::SavedRemote { dev, .. } => assert_eq!(dev.code, "111111"),
            other => panic!("expected SavedRemote for studio.local, got {other:?}"),
        }

        // 4. 若无远端同名，则精确本机主机名命中 LocalSelf
        let local_unique = Some(mk_self("931258", "mac-xiling"));
        match resolve_target_from("mac-xiling", saved.clone(), local_unique.clone()).unwrap() {
            ResolvedTarget::LocalSelf(t) => assert_eq!(t.code, "931258"),
            other => panic!("expected LocalSelf for mac-xiling, got {other:?}"),
        }

        // 5. 子串模糊匹配命中远端，不会把已保存在 devices.toml 里的本机重复条目当远端返回
        match resolve_target_from("studio", saved.clone(), local_unique.clone()).unwrap() {
            ResolvedTarget::SavedRemote { dev, .. } => assert_eq!(dev.code, "111111"),
            other => panic!("expected SavedRemote for studio, got {other:?}"),
        }
        assert!(resolve_target_from("self-duplicate", saved, local_unique).is_err());
    }

    #[test]
    fn build_device_entries_deduplicates_self_code() {
        let mut prefs = mk_dev("931258", "old-name", Some("my-xiling"));
        prefs.auto_privacy = Some(false);
        let saved = vec![prefs.clone(), mk_dev("620796", "DESKTOP-OSQF7E8", None)];
        let mut local = mk_self("931258", "starlitxiling的MacBook Air");
        local.saved_prefs = Some(prefs);

        let entries = build_device_entries(saved, Some(local), &[]);
        assert_eq!(entries.len(), 2);
        assert_eq!(entries[0]["code"], "931258");
        assert_eq!(entries[0]["is_local_self"], true);
        assert_eq!(entries[0]["alias"], "my-xiling");
        assert_eq!(entries[0]["auto_privacy"], false);
        assert_eq!(entries[1]["code"], "620796");
        assert_eq!(entries[1]["is_local_self"], false);
    }

    #[test]
    fn ui_tree_element_ref_resolves_isolates_sessions_and_rejects_geometry_change() {
        let mk_sess = |sid: u32| ActiveSession {
            sid: AtomicU32::new(sid),
            code: "123456".into(),
            state: Mutex::new(SessionState {
                sid,
                code: "123456".into(),
                hostname: "test-host".into(),
                os: "macOS".into(),
                version: "0.4.18".into(),
                platform: Platform::Mac,
                displays: vec![DisplayInfo {
                    index: 0,
                    name: "Main".into(),
                    x: 0,
                    y: 0,
                    width: 2000,
                    height: 1000,
                    primary: true,
                }],
                shown_display_0: 0,
                mcp_capable: true,
                mcp_version: 4,
                read_only: false,
                emergency_stopped: false,
                pending_interrupt: None,
                privacy_wanted: false,
                hello_received: true,
                privacy_state: PrivacyState::Off,
                privacy_detail: None,
                host_mute_state: HostMuteState::Off,
                host_mute_detail: None,
                last_clipboard_text: None,
                closed_reason: None,
                observations: VecDeque::new(),
                next_obs_seq: 0,
                ui_tree_snapshots: VecDeque::new(),
                legacy_frame: None,
                last_cursor: None,
            }),
            hello_notify: Notify::new(),
            interrupt_notify: Notify::new(),
            pending: Mutex::new(PendingReplies::default()),
            next_req_id: AtomicU32::new(1),
            legacy_decoder: Mutex::new(None),
        };
        let sess_a = mk_sess(7);
        let sess_b = mk_sess(8);

        let rep = UiTreeReply {
            req_id: 1,
            window_title: "Demo".into(),
            process_name: "DemoApp".into(),
            window_hwnd: 42,
            display: 0,
            display_width: 2000,
            display_height: 1000,
            nodes: vec![UiNode {
                id: 5,
                parent_id: None,
                role: "button".into(),
                name: "Submit".into(),
                value: None,
                x: 900,
                y: 450,
                width: 200,
                height: 100,
                enabled: true,
                focused: false,
                selected: false,
            }],
            truncated: false,
            error: None,
        };
        let gen_a = sess_a.record_ui_tree(&rep, true);
        let gen_b = sess_b.record_ui_tree(&rep, false);
        assert_ne!(gen_a, gen_b);

        let ref_a = format!("el_{gen_a}_5");
        let (disp, nx, ny, hwnd, explicit, role) = sess_a.resolve_element_ref(&ref_a).unwrap();
        assert_eq!(disp, 0);
        assert_eq!(hwnd, 42);
        assert!(explicit);
        assert_eq!(role, "button");
        assert!((nx - 0.5).abs() < 1e-5);
        assert!((ny - 0.5).abs() < 1e-5);

        // 跨会话引用必须被严格拒绝
        assert!(sess_b.resolve_element_ref(&ref_a).is_err());
        assert!(sess_a.resolve_element_ref("bad_ref").is_err());
        assert!(sess_a.resolve_element_ref(&format!("el_{gen_a}_999")).is_err());

        // 显示器分辨率变更后，旧 element_ref 必须被拒绝
        sess_a.state.lock().unwrap().displays[0].width = 1600;
        assert!(sess_a.resolve_element_ref(&ref_a).is_err());
    }
}
