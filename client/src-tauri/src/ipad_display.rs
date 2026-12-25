//! 内嵌局域网 iPad / 平板 Safari 无线扩展副屏服务（HTTPS + WebSocket 桥接）：
//!
//! * 浏览器只在安全上下文（`https://` 或 `localhost`）中暴露 WebCodecs 硬件视频解码，因此本模块在 `0.0.0.0:18443`
//!   （端口被占用时自动回退随机端口）启动双协议监听：
//!   * 首字节 `0x16`：TLS 1.3 握手后提供内嵌 Web 控制台静态资源、动态引导接口 `GET /api/ipad-launch?token=...`、
//!     手动输入配对接口 `POST /api/ipad-pair` 与 `/ws?token=...` 控制端会话通道；
//!   * 普通 HTTP 请求：严格校验 `Host` 头后 302 跳转到不携带任何令牌/配对码的 `https://<host>/#ipad=1`；
//! * 持久化令牌（`ipad-display-token.txt`）、持久化控制端身份密钥（`ipad-display-identity.key`）与自签名证书
//!   （`ipad-display-cert.pem` / `ipad-display-key.pem` / 单调并集 SAN `ipad-display-sans.txt`，包含 `.local` mDNS 域名
//!   与局域网 IP）保存在本机用户目录，支持“首次扫码添加到主屏幕、以后永久一键直连免重新扫码”；
//! * 界面随时支持一键重置连接密钥（原地轮换并踢掉旧令牌连接，无需重启端口）、开启随 Airhand 自动保持副屏服务就绪，
//!   以及仅在弹窗打开期间有效的 6 位一次性手输配对码（防局域网未授权探测）。

use std::collections::BTreeSet;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::{Arc, LazyLock, Mutex, RwLock};
use std::task::{Context, Poll};
use std::time::{Duration, Instant};

use airhand_link::Problem;
use airhand_link::console::{self, MAX_MESSAGE, Setup, WsMessage};
use airhand_link::secure::{self, Identity};
use futures_util::{SinkExt, StreamExt, future};
use rustls::pki_types::pem::PemObject;
use rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tauri::{AppHandle, Manager};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, ReadBuf};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::watch;
use tokio_rustls::TlsAcceptor;
use tokio_tungstenite::tungstenite::protocol::WebSocketConfig;
use tokio_tungstenite::tungstenite::{self, Message};
use tracing::{debug, info, warn};

use crate::{AppState, config, devices};

const PREFERRED_PORT: u16 = 18443;
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);
const MAX_HTTP_HEAD: usize = 16 * 1024;
const MAX_PAIR_BODY: usize = 512;
const MAX_SAN_ENTRIES: usize = 16;
const MAX_PIN_ATTEMPTS: u8 = 5;
const PAIR_COOLDOWN: Duration = Duration::from_secs(60);

static LOCAL_IPAD_IDENTITY: LazyLock<Identity> = LazyLock::new(load_or_create_ipad_identity);
static LIFECYCLE_LOCK: LazyLock<tokio::sync::Mutex<()>> =
    LazyLock::new(|| tokio::sync::Mutex::new(()));
static RUNNING: Mutex<Option<RunningServer>> = Mutex::new(None);
static PAIR_PIN: LazyLock<Arc<Mutex<PairPinState>>> =
    LazyLock::new(|| Arc::new(Mutex::new(PairPinState::default())));

#[derive(Default)]
struct PairPinState {
    modal_open: bool,
    pin: Option<String>,
    modal_attempts: u8,
    host_attempts: u8,
    host_cooldown_until: Option<Instant>,
}

impl PairPinState {
    fn generate_pin() -> String {
        let n = rand::random::<u32>() % 1_000_000;
        format!("{n:06}")
    }

    fn set_modal_open(&mut self, open: bool) {
        self.modal_open = open;
        self.modal_attempts = 0;
        if open {
            if self.pin.is_none() {
                self.pin = Some(Self::generate_pin());
            }
        } else {
            self.pin = None;
        }
    }

    fn current_pin(&self) -> Option<String> {
        if self.modal_open {
            self.pin.clone()
        } else {
            None
        }
    }

    #[cfg(test)]
    fn verify(&mut self, submitted: &str) -> Result<(), &'static str> {
        self.verify_with_host_pairing(submitted, None, Instant::now())
    }

    fn verify_with_host_pairing(
        &mut self,
        submitted: &str,
        host_pairing: Option<&str>,
        now: Instant,
    ) -> Result<(), &'static str> {
        let clean: String = submitted
            .chars()
            .filter(|c| c.is_ascii_digit())
            .collect();

        if self.modal_open
            && let Some(expected) = self.pin.as_deref()
            && clean.len() == 6
            && constant_time_eq(clean.as_bytes(), expected.as_bytes())
        {
            self.modal_attempts = 0;
            return Ok(());
        }

        let host_in_cooldown = self
            .host_cooldown_until
            .is_some_and(|until| now < until);
        if !host_in_cooldown && self.host_cooldown_until.is_some() {
            self.host_cooldown_until = None;
            self.host_attempts = 0;
        }
        let valid_host_pairing: Option<String> = host_pairing
            .map(|p| p.chars().filter(|c| c.is_ascii_digit()).collect::<String>())
            .filter(|p| p.len() == 6);

        if !host_in_cooldown
            && let Some(expected_host) = valid_host_pairing.as_deref()
            && clean.len() == 6
            && constant_time_eq(clean.as_bytes(), expected_host.as_bytes())
        {
            self.host_attempts = 0;
            self.host_cooldown_until = None;
            if self.modal_open {
                self.modal_attempts = 0;
            }
            return Ok(());
        }

        if valid_host_pairing.is_some() && !host_in_cooldown {
            self.host_attempts = self.host_attempts.saturating_add(1);
            if self.host_attempts >= MAX_PIN_ATTEMPTS {
                self.host_attempts = 0;
                self.host_cooldown_until = Some(now + PAIR_COOLDOWN);
            }
        }

        if self.modal_open {
            self.modal_attempts = self.modal_attempts.saturating_add(1);
            if self.modal_attempts >= MAX_PIN_ATTEMPTS {
                self.modal_attempts = 0;
                self.pin = Some(Self::generate_pin());
                return Err("pin_rotated");
            }
            return Err("invalid_pin");
        }

        if host_in_cooldown || self.host_cooldown_until.is_some() {
            return Err("rate_limited");
        }
        if valid_host_pairing.is_none() {
            return Err("pairing_closed");
        }
        Err("invalid_pin")
    }
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct IpadEndpoint {
    pub label: String,
    pub ip: String,
    pub https_url: String,
    pub short_http: String,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct IpadDisplayStatus {
    pub active: bool,
    pub port: u16,
    pub target_code: String,
    pub target_name: String,
    pub is_local_host: bool,
    pub supports_virtual_display: bool,
    pub extend_display: bool,
    pub autostart: bool,
    pub mdns_host: Option<String>,
    /// 仅在电脑端「iPad 副屏」弹窗打开时返回 6 位临时配对码，供 iPad 手动输入网址时安全换取持久令牌
    pub pair_pin: Option<String>,
    pub endpoints: Vec<IpadEndpoint>,
}

#[derive(Debug, Clone)]
struct TargetSpec {
    requested_code: Option<String>,
    remote_platform: Option<String>,
    extend_display: bool,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct TargetLaunch {
    code: String,
    name: String,
    is_local_host: bool,
    supports_virtual_display: bool,
    extend_display: bool,
    pairing: Option<String>,
    host_key: Option<String>,
    resume: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    build_id: Option<String>,
    #[serde(skip_serializing)]
    use_local_identity: bool,
}

struct RunningServer {
    port: u16,
    token: Arc<RwLock<String>>,
    token_gen_tx: watch::Sender<u64>,
    target_spec: Arc<Mutex<TargetSpec>>,
    last_launch: Arc<Mutex<TargetLaunch>>,
    stop_tx: watch::Sender<bool>,
}

impl RunningServer {
    fn update_target(&self, spec: TargetSpec, launch: TargetLaunch) -> IpadDisplayStatus {
        *self.target_spec.lock().unwrap() = spec;
        *self.last_launch.lock().unwrap() = launch;
        self.to_status()
    }

    fn to_status(&self) -> IpadDisplayStatus {
        let token = self.token.read().unwrap().clone();
        let frag = format!("ipad=1&token={token}");
        let t = self.last_launch.lock().unwrap().clone();
        let mdns = detect_mdns_hostname();
        let lan_ips = detect_lan_ipv4s();
        let endpoints = build_endpoints(self.port, &frag, mdns.as_deref(), &lan_ips);
        let pair_pin = PAIR_PIN.lock().unwrap().current_pin();
        IpadDisplayStatus {
            active: true,
            port: self.port,
            target_code: t.code,
            target_name: t.name,
            is_local_host: t.is_local_host,
            supports_virtual_display: t.supports_virtual_display,
            extend_display: t.extend_display,
            autostart: config::is_ipad_display_autostart_enabled(),
            mdns_host: mdns,
            pair_pin,
            endpoints,
        }
    }
}

fn empty_status() -> IpadDisplayStatus {
    IpadDisplayStatus {
        active: false,
        port: 0,
        target_code: String::new(),
        target_name: String::new(),
        is_local_host: true,
        supports_virtual_display: cfg!(any(target_os = "macos", windows)),
        extend_display: true,
        autostart: config::is_ipad_display_autostart_enabled(),
        mdns_host: detect_mdns_hostname(),
        pair_pin: PAIR_PIN.lock().unwrap().current_pin(),
        endpoints: Vec::new(),
    }
}

fn ipad_data_dir() -> PathBuf {
    // Windows 安装版 config.toml 在受保护的 Program Files 下，非提权托盘进程无写权限；
    // 将自签名证书、持久令牌与身份密钥持久化到 %LOCALAPPDATA%\Airhand
    #[cfg(windows)]
    {
        std::env::var_os("LOCALAPPDATA")
            .map(|d| PathBuf::from(d).join("Airhand"))
            .unwrap_or_else(std::env::temp_dir)
    }
    #[cfg(not(windows))]
    {
        config::path()
            .and_then(|p| p.parent().map(PathBuf::from))
            .unwrap_or_else(std::env::temp_dir)
    }
}

/// 原子写入敏感文件（Unix 下在创建临时文件阶段即设 0o600 权限后再重命名替换，避免 0o644 竞争窗口）。
fn write_secret_file(path: &PathBuf, content: &str) {
    if let Some(parent) = path.parent() {
        #[cfg(unix)]
        {
            use std::os::unix::fs::DirBuilderExt;
            let _ = std::fs::DirBuilder::new()
                .recursive(true)
                .mode(0o700)
                .create(parent);
        }
        #[cfg(not(unix))]
        {
            let _ = std::fs::create_dir_all(parent);
        }
    }
    let tmp = path.with_extension("tmp");
    #[cfg(unix)]
    {
        use std::io::Write;
        use std::os::unix::fs::OpenOptionsExt;
        let _ = std::fs::remove_file(&tmp);
        if let Ok(mut f) = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&tmp)
        {
            if f.write_all(content.as_bytes()).is_ok() && f.sync_all().is_ok() {
                let _ = std::fs::rename(&tmp, path);
                return;
            }
        }
        let _ = std::fs::remove_file(&tmp);
    }
    #[cfg(not(unix))]
    {
        if std::fs::write(&tmp, content).is_ok() && std::fs::rename(&tmp, path).is_ok() {
            return;
        }
        let _ = std::fs::remove_file(&tmp);
        let _ = std::fs::write(path, content);
    }
}

fn generate_hex_token() -> String {
    rand::random::<[u8; 16]>()
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

fn has_valid_ipad_token_in(dir: &Path) -> bool {
    std::fs::read_to_string(dir.join("ipad-display-token.txt"))
        .ok()
        .is_some_and(|raw| {
            let trimmed = raw.trim();
            trimmed.len() == 32 && trimmed.bytes().all(|b| b.is_ascii_hexdigit())
        })
}

pub(crate) fn has_saved_ipad_token() -> bool {
    has_valid_ipad_token_in(&ipad_data_dir())
}

fn load_or_create_token() -> String {
    let path = ipad_data_dir().join("ipad-display-token.txt");
    if let Ok(raw) = std::fs::read_to_string(&path) {
        let trimmed = raw.trim();
        if trimmed.len() == 32 && trimmed.bytes().all(|b| b.is_ascii_hexdigit()) {
            return trimmed.to_ascii_lowercase();
        }
    }
    let tok = generate_hex_token();
    write_secret_file(&path, &tok);
    tok
}

fn save_new_token() -> String {
    let tok = generate_hex_token();
    let path = ipad_data_dir().join("ipad-display-token.txt");
    write_secret_file(&path, &tok);
    tok
}

fn load_or_create_ipad_identity() -> Identity {
    let path = ipad_data_dir().join("ipad-display-identity.key");
    if let Ok(raw) = std::fs::read_to_string(&path)
        && let Some(priv_bytes) = secure::unhex32(raw.trim())
    {
        return Identity::from_private(priv_bytes);
    }
    let id = Identity::generate();
    write_secret_file(&path, &secure::hex(id.private()));
    id
}

/// 严格按 RFC 1123 校验并构造 `<label>.local` mDNS 域名（拒绝空格、中文、下划线与首尾连字符）。
pub(crate) fn sanitize_mdns_label(raw: &str) -> Option<String> {
    let stripped = raw
        .trim()
        .trim_end_matches('.')
        .strip_suffix(".local")
        .or_else(|| raw.trim().trim_end_matches('.').strip_suffix(".LOCAL"))
        .unwrap_or_else(|| raw.trim().trim_end_matches('.'));
    let label = stripped.trim();
    if label.is_empty() || label.len() > 63 {
        return None;
    }
    if label.starts_with('-') || label.ends_with('-') {
        return None;
    }
    if !label
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || b == b'-')
    {
        return None;
    }
    Some(format!("{label}.local"))
}

#[cfg(target_os = "macos")]
fn detect_mdns_hostname() -> Option<String> {
    use std::ffi::c_void;
    use objc2_core_foundation::{CFRetained, CFString};

    #[link(name = "SystemConfiguration", kind = "framework")]
    unsafe extern "C" {
        fn SCDynamicStoreCopyLocalHostName(store: *const c_void) -> *const CFString;
    }

    let raw = unsafe { SCDynamicStoreCopyLocalHostName(std::ptr::null()) };
    if raw.is_null() {
        return None;
    }
    let cf = unsafe { CFRetained::from_raw(std::ptr::NonNull::new_unchecked(raw.cast_mut())) };
    sanitize_mdns_label(&cf.to_string())
}

#[cfg(windows)]
fn detect_mdns_hostname() -> Option<String> {
    use windows::Win32::System::SystemInformation::{
        ComputerNameDnsHostname, GetComputerNameExW,
    };
    use windows::core::PWSTR;

    let mut len = 0u32;
    let _ = unsafe { GetComputerNameExW(ComputerNameDnsHostname, None, &mut len) };
    if len == 0 || len > 256 {
        return None;
    }
    let mut buf = vec![0u16; len as usize];
    if unsafe {
        GetComputerNameExW(
            ComputerNameDnsHostname,
            Some(PWSTR(buf.as_mut_ptr())),
            &mut len,
        )
    }
    .is_err()
    {
        return None;
    }
    let s = String::from_utf16_lossy(&buf[..(len as usize).min(buf.len())]);
    sanitize_mdns_label(&s)
}

#[cfg(not(any(target_os = "macos", windows)))]
fn detect_mdns_hostname() -> Option<String> {
    let raw = std::fs::read_to_string("/etc/hostname")
        .ok()
        .unwrap_or_else(|| crate::sysinfo::host_identity().0);
    sanitize_mdns_label(&raw)
}

/// 严格校验并清洗普通 HTTP 请求里的 `Host` 头，只提取主机名/IP（支持 `[ipv6]`）并强制拼接本服务 `port`，
/// 防止 CRLF / XSS / 端口覆盖与无端口 IPv6 跳转异常（S6）。
pub(crate) fn sanitize_host_header(raw: &str, port: u16) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty()
        || trimmed.len() > 255
        || !trimmed
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b':' | b'[' | b']'))
    {
        return format!("localhost:{port}");
    }
    let host_only = if trimmed.starts_with('[') {
        match trimmed.find(']') {
            Some(end) if end > 1 => {
                let after = &trimmed[end + 1..];
                if !after.is_empty()
                    && !(after.starts_with(':')
                        && after.len() > 1
                        && after[1..].bytes().all(|b| b.is_ascii_digit()))
                {
                    return format!("localhost:{port}");
                }
                &trimmed[..=end]
            }
            _ => return format!("localhost:{port}"),
        }
    } else if let Some((h, p)) = trimmed.rsplit_once(':') {
        if h.is_empty() || h.contains(':') || p.is_empty() || !p.bytes().all(|b| b.is_ascii_digit()) {
            return format!("localhost:{port}");
        }
        h
    } else {
        trimmed
    };
    format!("{host_only}:{port}")
}

fn build_endpoints(
    port: u16,
    frag: &str,
    mdns: Option<&str>,
    lan_ips: &[(String, Ipv4Addr)],
) -> Vec<IpadEndpoint> {
    let mut out = Vec::new();
    let make_mdns = |host: &str| IpadEndpoint {
        label: "本机局域网域名 (.local)".into(),
        ip: host.to_string(),
        https_url: format!("https://{host}:{port}/#{frag}"),
        short_http: format!("http://{host}:{port}"),
    };

    // macOS 与 Windows 统一将物理局域网首选 IPv4（`detect_lan_ipv4s` 中 tier 0 的 `192.168.x.x`）置顶为
    // `endpoints[0]` 默认二维码与直连地址，`.local` mDNS 域名紧随其后作为 `endpoints[1]`。
    let mut inserted_mdns = false;
    for (idx, (label, ip)) in lan_ips.iter().enumerate() {
        out.push(IpadEndpoint {
            label: label.clone(),
            ip: ip.to_string(),
            https_url: format!("https://{ip}:{port}/#{frag}"),
            short_http: format!("http://{ip}:{port}"),
        });
        if idx == 0
            && !inserted_mdns
            && let Some(host) = mdns
        {
            out.push(make_mdns(host));
            inserted_mdns = true;
        }
    }

    if !inserted_mdns
        && let Some(host) = mdns
    {
        out.push(make_mdns(host));
    }

    out
}

/// 枚举本机可用的局域网 / 组网 IPv4 地址（复用 `airhand_link::direct::interfaces` 单一真源网卡分级：
/// 自动剔除 Docker/OrbStack/WSL/Fake-IP，物理局域网排前，Tailscale/ZeroTier/Thunderbolt 排后）
fn detect_lan_ipv4s() -> Vec<(String, Ipv4Addr)> {
    use airhand_link::direct::interfaces::{InterfaceTier, classify_interface};

    let mut list: Vec<(u8, String, Ipv4Addr)> = Vec::new();
    if let Ok(addrs) = if_addrs::get_if_addrs() {
        for iface in addrs.into_iter().filter(|i| i.is_oper_up()) {
            if iface.is_loopback() {
                continue;
            }
            let IpAddr::V4(v4) = iface.ip() else {
                continue;
            };
            let oct = v4.octets();
            if oct[0] == 127 || (oct[0] == 169 && oct[1] == 254) {
                continue;
            }
            match classify_interface(&iface.name, IpAddr::V4(v4), iface.is_p2p()) {
                InterfaceTier::Excluded => continue,
                InterfaceTier::Overlay => {
                    list.push((2, format!("组网 ({})", iface.name), v4));
                }
                InterfaceTier::PhysicalLan => {
                    if oct[0] == 192 && oct[1] == 168 {
                        list.push((0, "局域网 Wi-Fi / 有线".into(), v4));
                    } else if (oct[0] == 172 && (16..=31).contains(&oct[1])) || oct[0] == 10 {
                        list.push((1, format!("局域网 ({})", iface.name), v4));
                    } else {
                        list.push((3, iface.name.clone(), v4));
                    }
                }
                InterfaceTier::PhysicalPublic => {
                    list.push((3, iface.name.clone(), v4));
                }
            }
        }
    }
    list.sort_by_key(|x| x.0);
    let mut dedup = Vec::new();
    for (_, label, ip) in list {
        if !dedup.iter().any(|(_, existing)| *existing == ip) {
            dedup.push((label, ip));
        }
    }
    if dedup.is_empty() {
        dedup.push(("本机回环".into(), Ipv4Addr::LOCALHOST));
    }
    dedup
}

/// 计算单调并集 SAN 列表：优先保留 `current` 中的全部地址与 `.local` 域名，并并入历史 SAN（上限 16 条），
/// 避免开机 Wi-Fi 尚未就绪时抹掉旧证书 SAN 导致 iPad 重复弹出证书信任提示。
pub(crate) fn merge_san_union(saved: &[String], current: &[String]) -> (Vec<String>, bool) {
    let saved_set: BTreeSet<&str> = saved.iter().map(String::as_str).collect();
    let all_covered = !saved.is_empty()
        && current.iter().all(|entry| saved_set.contains(entry.as_str()));
    if all_covered {
        return (saved.to_vec(), false);
    }
    let mut merged: Vec<String> = Vec::new();
    for entry in current.iter().chain(saved.iter()) {
        let clean = entry.trim();
        if clean.is_empty() {
            continue;
        }
        if !merged.iter().any(|e| e == clean) {
            merged.push(clean.to_string());
        }
        if merged.len() >= MAX_SAN_ENTRIES {
            break;
        }
    }
    merged.sort();
    (merged, true)
}

fn load_or_create_tls(ips: &[Ipv4Addr], mdns_host: Option<&str>) -> anyhow::Result<TlsAcceptor> {
    load_or_create_tls_in(&ipad_data_dir(), ips, mdns_host)
}

fn load_or_create_tls_in(
    base_dir: &std::path::Path,
    ips: &[Ipv4Addr],
    mdns_host: Option<&str>,
) -> anyhow::Result<TlsAcceptor> {
    let mut current: Vec<String> = vec!["localhost".into(), "127.0.0.1".into()];
    if let Some(host) = mdns_host
        && !current.iter().any(|x| x == host)
    {
        current.push(host.to_string());
    }
    for ip in ips {
        let s = ip.to_string();
        if !current.contains(&s) {
            current.push(s);
        }
    }

    let cert_path = base_dir.join("ipad-display-cert.pem");
    let key_path = base_dir.join("ipad-display-key.pem");
    let san_path = base_dir.join("ipad-display-sans.txt");

    let saved: Vec<String> = std::fs::read_to_string(&san_path)
        .ok()
        .map(|s| {
            s.split(',')
                .map(str::trim)
                .filter(|v| !v.is_empty())
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default();

    let (merged_sans, needs_regen) = merge_san_union(&saved, &current);
    let reuse = !needs_regen && cert_path.is_file() && key_path.is_file();

    let (chain, key) = if reuse
        && let Ok(iter) = CertificateDer::pem_file_iter(&cert_path)
        && let Ok(certs) = iter.collect::<Result<Vec<_>, _>>()
        && !certs.is_empty()
        && let Ok(k) = PrivateKeyDer::from_pem_file(&key_path)
    {
        (certs, k)
    } else {
        // M7：复用已有私钥签发扩展 SAN 后的新证书，保持密钥稳定
        let key_pair = std::fs::read_to_string(&key_path)
            .ok()
            .and_then(|pem| rcgen::KeyPair::from_pem(&pem).ok())
            .unwrap_or_else(|| rcgen::KeyPair::generate().expect("generate ECDSA keypair"));
        let params = rcgen::CertificateParams::new(merged_sans.clone())?;
        let cert = params.self_signed(&key_pair)?;
        let _ = std::fs::create_dir_all(&base_dir);
        let _ = std::fs::write(&cert_path, cert.pem());
        write_secret_file(&key_path, &key_pair.serialize_pem());
        let _ = std::fs::write(&san_path, merged_sans.join(","));
        let der = cert.der().clone();
        let pk = PrivatePkcs8KeyDer::from(key_pair.serialize_der());
        (vec![der], pk.into())
    };

    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let mut cfg = rustls::ServerConfig::builder_with_provider(provider)
        .with_protocol_versions(&[&rustls::version::TLS13])?
        .with_no_client_auth()
        .with_single_cert(chain, key)?;
    cfg.alpn_protocols = vec![b"http/1.1".to_vec()];
    Ok(TlsAcceptor::from(Arc::new(cfg)))
}

fn resolve_local_target_launch(
    host_code: Option<u32>,
    fallback_local_code: Option<u32>,
    host_key: Option<String>,
    host_pairing: Option<String>,
    already_paired: bool,
    hostname: String,
    supports_vd: bool,
    extend_display: bool,
) -> Result<TargetLaunch, Problem> {
    let Some(code_num) = host_code.or(fallback_local_code) else {
        return Err(Problem::failed(
            "local host control code is not ready yet (check server connection)",
        ));
    };
    Ok(TargetLaunch {
        code: format!("{code_num:06}"),
        name: hostname,
        is_local_host: true,
        supports_virtual_display: supports_vd,
        extend_display: extend_display && supports_vd,
        // Already-paired local iPad satisfies `host_key.is_some() && pairing.is_none()`
        // so airhand-link enters 1ms LanHub LAN Direct-First even when Relay is offline.
        pairing: if already_paired { None } else { host_pairing },
        host_key,
        resume: None,
        build_id: None,
        use_local_identity: true,
    })
}

fn resolve_target(
    app: &AppHandle,
    requested_code: Option<String>,
    remote_platform: Option<String>,
    extend_display: bool,
) -> Result<TargetLaunch, Problem> {
    let build_id = Some(resolve_web_build_id(app));
    let state = app.state::<AppState>();
    let host = state.hub.borrow().host.clone();
    let fallback_code = if host.code.is_none() {
        config::current_local_code()
    } else {
        None
    };
    let local_code_num = host.code.or(fallback_code);
    let local_code_str = local_code_num.map(|c| format!("{c:06}"));

    let clean_req = requested_code
        .map(|s| s.chars().filter(|c| c.is_ascii_digit()).collect::<String>())
        .filter(|s| s.len() == 6);

    let is_local = match (&clean_req, &local_code_str) {
        (None, _) => true,
        (Some(req), Some(loc)) if req == loc => true,
        _ => false,
    };

    if is_local {
        let already_paired =
            config::is_paired_controller(&secure::hex(LOCAL_IPAD_IDENTITY.public()));
        let mut launch = resolve_local_target_launch(
            host.code,
            fallback_code,
            host.host_key,
            host.pairing,
            already_paired,
            crate::app_info().hostname,
            cfg!(any(target_os = "macos", windows)),
            extend_display,
        )?;
        launch.build_id = build_id;
        return Ok(launch);
    }

    let code = clean_req.unwrap();
    let saved = devices::load().into_iter().find(|d| d.code == code);
    let supports_vd = matches!(remote_platform.as_deref(), Some("mac" | "windows"));
    let resume_json = saved
        .as_ref()
        .and_then(|d| d.resume.as_ref())
        .and_then(|r| serde_json::to_string(r).ok());
    Ok(TargetLaunch {
        name: saved
            .as_ref()
            .map(|d| d.alias.clone().unwrap_or_else(|| d.name.clone()))
            .unwrap_or_else(|| code.clone()),
        code,
        is_local_host: false,
        supports_virtual_display: supports_vd,
        extend_display: extend_display && supports_vd,
        pairing: None,
        host_key: saved.and_then(|d| d.host_key),
        resume: resume_json,
        build_id,
        use_local_identity: false,
    })
}

/// 随 Airhand 启动自动在后台拉起 iPad 无线副屏服务（S5：服务模式下跳过用户态 DPAPI 读取避免警告刷屏；
/// 冷启动网络或中转注册慢时按退避持续等待而不永久放弃）。
pub fn autostart_if_enabled(app: AppHandle) {
    if !config::is_ipad_display_autostart_enabled() {
        return;
    }
    tauri::async_runtime::spawn(async move {
        let mut attempt: u32 = 0;
        loop {
            if !config::is_ipad_display_autostart_enabled() {
                return;
            }
            if RUNNING.lock().unwrap().is_some() {
                return;
            }
            let ready = {
                let st = app.state::<AppState>();
                let code_ok = st.hub.borrow().host.code.is_some()
                    || config::current_local_code().is_some();
                let net_ok = detect_lan_ipv4s()
                    .iter()
                    .any(|(_, ip)| !ip.is_loopback());
                code_ok && net_ok
            };
            if ready {
                match ipad_display_start(app.clone(), None, None, true).await {
                    Ok(st) => {
                        info!(port = st.port, "auto-started embedded iPad wireless display service");
                        return;
                    }
                    Err(e) => {
                        warn!("could not auto-start iPad display service (will retry): {e:?}");
                    }
                }
            }
            attempt = attempt.saturating_add(1);
            let delay = if attempt < 30 {
                Duration::from_millis(500)
            } else {
                Duration::from_secs(3)
            };
            tokio::time::sleep(delay).await;
        }
    });
}

#[tauri::command]
pub async fn ipad_display_status() -> Result<IpadDisplayStatus, Problem> {
    let guard = RUNNING.lock().unwrap();
    Ok(match guard.as_ref() {
        Some(srv) => srv.to_status(),
        None => empty_status(),
    })
}

#[tauri::command]
pub async fn ipad_display_stop() -> Result<IpadDisplayStatus, Problem> {
    let _lifecycle = LIFECYCLE_LOCK.lock().await;
    let prev = RUNNING.lock().unwrap().take();
    if let Some(srv) = prev {
        let _ = srv.stop_tx.send(true);
        info!(port = srv.port, "stopped embedded iPad display web service");
    }
    Ok(empty_status())
}

#[tauri::command]
pub async fn ipad_display_set_modal_open(open: bool) -> Result<IpadDisplayStatus, Problem> {
    PAIR_PIN.lock().unwrap().set_modal_open(open);
    ipad_display_status().await
}

#[tauri::command]
pub async fn ipad_display_reset_token() -> Result<IpadDisplayStatus, Problem> {
    let new_token = tauri::async_runtime::spawn_blocking(save_new_token)
        .await
        .map_err(Problem::failed)?;
    let guard = RUNNING.lock().unwrap();
    if let Some(srv) = guard.as_ref() {
        *srv.token.write().unwrap() = new_token;
        let next_gen = srv.token_gen_tx.borrow().wrapping_add(1);
        let _ = srv.token_gen_tx.send(next_gen);
        info!(port = srv.port, "rotated persistent iPad display token in-place");
        return Ok(srv.to_status());
    }
    Ok(empty_status())
}

#[tauri::command]
pub async fn ipad_display_start(
    app: AppHandle,
    target_code: Option<String>,
    remote_platform: Option<String>,
    extend_display: bool,
) -> Result<IpadDisplayStatus, Problem> {
    let _lifecycle = LIFECYCLE_LOCK.lock().await;
    let spec = TargetSpec {
        requested_code: target_code.clone(),
        remote_platform: remote_platform.clone(),
        extend_display,
    };
    let launch = resolve_target(&app, target_code, remote_platform, extend_display)?;

    // 已经在运行时直接热更新目标与扩展模式，保持端口、TLS 证书、持久令牌与活跃连接不变
    {
        let guard = RUNNING.lock().unwrap();
        if let Some(srv) = guard.as_ref() {
            return Ok(srv.update_target(spec, launch));
        }
    }

    let ips = detect_lan_ipv4s();
    let mdns = detect_mdns_hostname();
    let raw_ips: Vec<Ipv4Addr> = ips.iter().map(|(_, ip)| *ip).collect();
    let tls = load_or_create_tls(&raw_ips, mdns.as_deref())
        .map_err(|e| Problem::failed(format!("can't initialize HTTPS certificate: {e:#}")))?;

    let listener = match TcpListener::bind((Ipv4Addr::UNSPECIFIED, PREFERRED_PORT)).await {
        Ok(l) => l,
        Err(_) => TcpListener::bind((Ipv4Addr::UNSPECIFIED, 0))
            .await
            .map_err(|e| Problem::failed(format!("can't bind iPad display port: {e}")))?,
    };
    let port = listener
        .local_addr()
        .map_err(|e| Problem::failed(e.to_string()))?
        .port();

    let token_str = tauri::async_runtime::spawn_blocking(load_or_create_token)
        .await
        .map_err(Problem::failed)?;
    if !config::is_ipad_display_autostart_explicit() {
        config::set_ipad_display_autostart_cached(true);
        let service_mode = app.state::<AppState>().service_mode;
        if !service_mode {
            let _ = tauri::async_runtime::spawn_blocking(|| {
                config::save_ipad_display_autostart(true)
            })
            .await;
        }
    }
    let token = Arc::new(RwLock::new(token_str));
    let (token_gen_tx, token_gen_rx) = watch::channel(0u64);
    let target_spec = Arc::new(Mutex::new(spec));
    let last_launch = Arc::new(Mutex::new(launch));
    let (stop_tx, stop_rx) = watch::channel(false);

    let srv = RunningServer {
        port,
        token: token.clone(),
        token_gen_tx,
        target_spec: target_spec.clone(),
        last_launch: last_launch.clone(),
        stop_tx,
    };
    let status = srv.to_status();
    *RUNNING.lock().unwrap() = Some(srv);

    info!(port, mdns = ?mdns, "started embedded iPad wireless display HTTPS service");
    let app_clone = app.clone();
    tauri::async_runtime::spawn(accept_loop(
        listener,
        tls,
        token,
        token_gen_rx,
        port,
        target_spec,
        last_launch,
        app_clone,
        stop_rx,
    ));

    Ok(status)
}

#[allow(clippy::too_many_arguments)]
async fn accept_loop(
    listener: TcpListener,
    tls: TlsAcceptor,
    token: Arc<RwLock<String>>,
    token_gen_rx: watch::Receiver<u64>,
    port: u16,
    target_spec: Arc<Mutex<TargetSpec>>,
    last_launch: Arc<Mutex<TargetLaunch>>,
    app: AppHandle,
    stop_rx: watch::Receiver<bool>,
) {
    accept_loop_with(listener, stop_rx, move |tcp, peer, stop_c| {
        let tls_c = tls.clone();
        let tok_c = token.clone();
        let gen_c = token_gen_rx.clone();
        let spec_c = target_spec.clone();
        let launch_c = last_launch.clone();
        let app_c = app.clone();
        tauri::async_runtime::spawn(async move {
            handle_conn(
                tcp, peer, tls_c, tok_c, gen_c, port, spec_c, launch_c, app_c, stop_c,
            )
            .await;
        });
    })
    .await;
}

async fn accept_loop_with<F>(
    listener: TcpListener,
    mut stop_rx: watch::Receiver<bool>,
    mut on_accept: F,
) where
    F: FnMut(TcpStream, SocketAddr, watch::Receiver<bool>),
{
    if *stop_rx.borrow() {
        return;
    }
    loop {
        let accepted = tokio::select! {
            r = listener.accept() => r,
            res = stop_rx.changed() => {
                if res.is_err() || *stop_rx.borrow() {
                    return;
                }
                continue;
            }
        };
        let (tcp, peer) = match accepted {
            Ok(v) => v,
            Err(e) => {
                warn!("iPad display accept failed: {e}");
                tokio::time::sleep(Duration::from_millis(100)).await;
                continue;
            }
        };
        on_accept(tcp, peer, stop_rx.clone());
    }
}

/// 为 `/ws` WebSocket 底层 TCP 连接设置低延迟与防缓冲膨胀选项：
/// * 保持 `TCP_NODELAY = true`；
/// * 在 macOS / Linux 上尽力设置 `TCP_NOTSENT_LOWAT = 64 KiB`，抑制内核 TCP 发送缓冲过度预排。
fn tune_ws_tcp_socket(tcp: &TcpStream) {
    let _ = tcp.set_nodelay(true);
    #[cfg(target_os = "macos")]
    {
        use std::os::fd::AsRawFd;
        const TCP_NOTSENT_LOWAT: libc::c_int = 0x201;
        let lowat: libc::c_int = 64 * 1024;
        let rc = unsafe {
            libc::setsockopt(
                tcp.as_raw_fd(),
                libc::IPPROTO_TCP,
                TCP_NOTSENT_LOWAT,
                (&raw const lowat).cast(),
                std::mem::size_of::<libc::c_int>() as libc::socklen_t,
            )
        };
        if rc != 0 {
            debug!(
                err = %std::io::Error::last_os_error(),
                "TCP_NOTSENT_LOWAT best-effort tuning skipped"
            );
        }
    }
    #[cfg(target_os = "linux")]
    {
        use std::os::fd::AsRawFd;
        let lowat: libc::c_int = 64 * 1024;
        let rc = unsafe {
            libc::setsockopt(
                tcp.as_raw_fd(),
                libc::IPPROTO_TCP,
                libc::TCP_NOTSENT_LOWAT,
                (&raw const lowat).cast(),
                std::mem::size_of::<libc::c_int>() as libc::socklen_t,
            )
        };
        if rc != 0 {
            debug!(
                err = %std::io::Error::last_os_error(),
                "TCP_NOTSENT_LOWAT best-effort tuning skipped"
            );
        }
    }
}

#[cfg(unix)]
type TrackedFd = std::os::fd::RawFd;
#[cfg(not(unix))]
type TrackedFd = i32;

/// 线程安全、FD 生命周期安全的内核 TCP 发送缓冲积压探针（macOS `SO_NWRITE`）。
///
/// * 绝不 `dup()` 持有延长 TCP `FIN` 的 `OwnedFd`；
/// * 绝不在 `TcpStream` 关闭后裸调 `getsockopt`（规避 FD 复用串读 bug）；
/// * 读取期间持 `RwLock` 读锁，[`FdProbeGuard`] 在连接底层流释放**之前**持写锁置为 `None`。
#[derive(Clone, Default)]
struct FdProbe {
    fd: Arc<RwLock<Option<TrackedFd>>>,
}

struct FdProbeGuard {
    fd: Arc<RwLock<Option<TrackedFd>>>,
}

impl FdProbe {
    fn track_tcp(tcp: &TcpStream) -> (Self, FdProbeGuard) {
        #[cfg(unix)]
        {
            use std::os::fd::AsRawFd;
            Self::track_raw(tcp.as_raw_fd())
        }
        #[cfg(not(unix))]
        {
            let _ = tcp;
            let fd = Arc::new(RwLock::new(None));
            (Self { fd: fd.clone() }, FdProbeGuard { fd })
        }
    }

    #[cfg(any(unix, test))]
    fn track_raw(raw_fd: TrackedFd) -> (Self, FdProbeGuard) {
        let fd = Arc::new(RwLock::new(Some(raw_fd)));
        (Self { fd: fd.clone() }, FdProbeGuard { fd })
    }

    fn unsent_bytes(&self) -> usize {
        let guard = self.fd.read().unwrap_or_else(|e| e.into_inner());
        let Some(fd) = *guard else {
            return 0;
        };
        #[cfg(target_os = "macos")]
        {
            const SO_NWRITE: libc::c_int = 0x1024;
            let mut nwrite: libc::c_int = 0;
            let mut len = std::mem::size_of::<libc::c_int>() as libc::socklen_t;
            let rc = unsafe {
                libc::getsockopt(
                    fd,
                    libc::SOL_SOCKET,
                    SO_NWRITE,
                    (&raw mut nwrite).cast(),
                    &raw mut len,
                )
            };
            if rc == 0 && nwrite > 0 {
                nwrite as usize
            } else {
                0
            }
        }
        #[cfg(not(target_os = "macos"))]
        {
            let _ = fd;
            0
        }
    }

    #[cfg(test)]
    fn is_active(&self) -> bool {
        self.fd.read().unwrap_or_else(|e| e.into_inner()).is_some()
    }
}

impl Drop for FdProbeGuard {
    fn drop(&mut self) {
        *self.fd.write().unwrap_or_else(|e| e.into_inner()) = None;
    }
}

/// 包装底层流以确保字段 0（`_fd_guard`）严格先于字段 1（`inner`，持有 `TcpStream`）析构：
/// 在 `TcpStream` 关闭操作系统文件描述符之前，写锁已将 `FdProbe` 原子清零为 `None`。
struct GuardedStream<S> {
    _fd_guard: FdProbeGuard,
    inner: S,
}

impl<S: AsyncRead + Unpin> AsyncRead for GuardedStream<S> {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.inner).poll_read(cx, buf)
    }
}

impl<S: AsyncWrite + Unpin> AsyncWrite for GuardedStream<S> {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        data: &[u8],
    ) -> Poll<std::io::Result<usize>> {
        Pin::new(&mut self.inner).poll_write(cx, data)
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.inner).poll_flush(cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.inner).poll_shutdown(cx)
    }
}

/// 把已预读的 HTTP 请求头字节拼回底层异步流前面，以便直接交给 `tokio_tungstenite::accept_async` 完成标准握手
struct PrefixedStream<S> {
    prefix: Vec<u8>,
    pos: usize,
    inner: S,
}

impl<S: AsyncRead + Unpin> AsyncRead for PrefixedStream<S> {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<std::io::Result<()>> {
        if self.pos < self.prefix.len() {
            let rem = &self.prefix[self.pos..];
            let n = rem.len().min(buf.remaining());
            buf.put_slice(&rem[..n]);
            self.pos += n;
            return Poll::Ready(Ok(()));
        }
        Pin::new(&mut self.inner).poll_read(cx, buf)
    }
}

impl<S: AsyncWrite + Unpin> AsyncWrite for PrefixedStream<S> {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        data: &[u8],
    ) -> Poll<std::io::Result<usize>> {
        Pin::new(&mut self.inner).poll_write(cx, data)
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.inner).poll_flush(cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.inner).poll_shutdown(cx)
    }
}

async fn read_http_head<S: AsyncRead + Unpin>(stream: &mut S) -> Option<Vec<u8>> {
    let mut buf = Vec::with_capacity(1024);
    let mut tmp = [0u8; 1024];
    loop {
        if buf.len() >= MAX_HTTP_HEAD {
            return None;
        }
        let n = match tokio::time::timeout(HANDSHAKE_TIMEOUT, stream.read(&mut tmp)).await {
            Ok(Ok(n)) if n > 0 => n,
            _ => return None,
        };
        buf.extend_from_slice(&tmp[..n]);
        if buf.windows(4).any(|w| w == b"\r\n\r\n") {
            return Some(buf);
        }
    }
}

struct ParsedHttpHead {
    method: String,
    target: String,
    host: String,
    is_ws: bool,
    content_length: usize,
    body_offset: usize,
}

fn parse_request_line_and_headers(raw: &[u8]) -> Option<ParsedHttpHead> {
    let head_end = raw.windows(4).position(|w| w == b"\r\n\r\n")?;
    let text = std::str::from_utf8(&raw[..head_end]).ok()?;
    let mut lines = text.split("\r\n");
    let first = lines.next()?;
    let mut parts = first.split_whitespace();
    let method = parts.next()?.to_string();
    let target = parts.next()?.to_string();
    let mut host = String::new();
    let mut is_ws = false;
    let mut content_length = 0usize;
    for line in lines {
        if let Some((k, v)) = line.split_once(':') {
            let k = k.trim();
            let v = v.trim();
            if k.eq_ignore_ascii_case("host") {
                host = v.to_string();
            } else if k.eq_ignore_ascii_case("upgrade") && v.eq_ignore_ascii_case("websocket") {
                is_ws = true;
            } else if k.eq_ignore_ascii_case("content-length") {
                content_length = v.parse::<usize>().unwrap_or(0);
            }
        }
    }
    Some(ParsedHttpHead {
        method,
        target,
        host,
        is_ws,
        content_length,
        body_offset: head_end + 4,
    })
}

async fn read_body_bytes<S: AsyncRead + Unpin>(
    stream: &mut S,
    raw: &[u8],
    head: &ParsedHttpHead,
    max_len: usize,
) -> Option<Vec<u8>> {
    if head.content_length > max_len {
        return None;
    }
    let mut body = raw.get(head.body_offset..)?.to_vec();
    while body.len() < head.content_length {
        let mut tmp = [0u8; 256];
        let want = (head.content_length - body.len()).min(tmp.len());
        let n = match tokio::time::timeout(HANDSHAKE_TIMEOUT, stream.read(&mut tmp[..want])).await {
            Ok(Ok(n)) if n > 0 => n,
            _ => return None,
        };
        body.extend_from_slice(&tmp[..n]);
    }
    body.truncate(head.content_length);
    Some(body)
}

fn query_param<'a>(query: &'a str, key: &str) -> Option<&'a str> {
    for pair in query.split('&') {
        if let Some((k, v)) = pair.split_once('=')
            && k == key
        {
            return Some(v);
        }
    }
    None
}

fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    a.len() == b.len() && a.iter().zip(b).fold(0, |acc, (x, y)| acc | (x ^ y)) == 0
}

#[cfg(debug_assertions)]
fn guess_mime(path: &str) -> &'static str {
    if path.ends_with(".html") {
        "text/html; charset=utf-8"
    } else if path.ends_with(".js") || path.ends_with(".mjs") {
        "text/javascript; charset=utf-8"
    } else if path.ends_with(".css") {
        "text/css; charset=utf-8"
    } else if path.ends_with(".svg") {
        "image/svg+xml"
    } else if path.ends_with(".webmanifest") || path.ends_with(".json") {
        "application/json; charset=utf-8"
    } else if path.ends_with(".ttf") {
        "font/ttf"
    } else if path.ends_with(".woff2") {
        "font/woff2"
    } else if path.ends_with(".png") {
        "image/png"
    } else if path.ends_with(".wasm") {
        "application/wasm"
    } else {
        "application/octet-stream"
    }
}

#[cfg_attr(not(debug_assertions), allow(dead_code))]
fn is_safe_relative_asset_path(rel: &str) -> bool {
    if rel.is_empty()
        || rel.contains("..")
        || rel.contains('\\')
        || rel.contains(':')
        || rel.contains('\0')
    {
        return false;
    }
    std::path::Path::new(rel)
        .components()
        .all(|c| matches!(c, std::path::Component::Normal(_)))
}

const IPAD_DISPLAY_META: &str = r#"<meta name="airhand-ipad-display" content="1" />"#;

fn compute_web_build_id(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    digest[..8].iter().map(|b| format!("{b:02x}")).collect()
}

fn resolve_web_build_id(app: &AppHandle) -> String {
    if let Some((bytes, _)) = load_embedded_asset(app, "index.html") {
        compute_web_build_id(&bytes)
    } else {
        compute_web_build_id(env!("CARGO_PKG_VERSION").as_bytes())
    }
}

fn html_or_asset_cache_control(path: &str, mime: &str) -> &'static str {
    if path.starts_with("/assets/") || path.starts_with("/fonts/") {
        "public, max-age=31536000, immutable"
    } else if mime.starts_with("text/html") {
        "no-store, no-cache, must-revalidate"
    } else {
        "no-cache"
    }
}

/// Marks HTML served by the embedded iPad wireless display server with both
/// `airhand-ipad-display` (auto-entering iPad mode on bare `https://<host>:18443/`)
/// and `airhand-build-id` (enabling already-open Safari / Web Clip tabs to detect
/// `Airhand.app` upgrades and reload automatically).
fn inject_ipad_display_meta(bytes: Vec<u8>, build_id: &str) -> Vec<u8> {
    let valid_build_id = !build_id.is_empty() && build_id.bytes().all(|b| b.is_ascii_hexdigit());
    match String::from_utf8(bytes) {
        Ok(html) => {
            let need_ipad = !html.contains(r#"name="airhand-ipad-display""#);
            let need_build = valid_build_id && !html.contains(r#"name="airhand-build-id""#);
            if !need_ipad && !need_build {
                return html.into_bytes();
            }
            if let Some(pos) = html.find("</head>") {
                let mut out = String::with_capacity(html.len() + 144);
                out.push_str(&html[..pos]);
                if need_ipad {
                    out.push_str(IPAD_DISPLAY_META);
                    out.push('\n');
                }
                if need_build {
                    out.push_str(&format!(
                        r#"<meta name="airhand-build-id" content="{build_id}" />"#
                    ));
                    out.push('\n');
                }
                out.push_str(&html[pos..]);
                return out.into_bytes();
            }
            html.into_bytes()
        }
        Err(e) => e.into_bytes(),
    }
}

fn load_embedded_asset(app: &AppHandle, raw_path: &str) -> Option<(Vec<u8>, String)> {
    let clean = raw_path.trim_start_matches('/');
    let rel = if clean.is_empty() { "index.html" } else { clean };
    if !is_safe_relative_asset_path(rel) {
        return None;
    }
    for candidate in [rel.to_string(), format!("/{rel}")] {
        if let Some(asset) = app.asset_resolver().get(candidate) {
            return Some((asset.bytes, asset.mime_type));
        }
    }
    // M1：仅在 debug 构建下启用本地 `../dist` 文件回退，发布版严格只从编译内嵌的 `asset_resolver()` 提供静态资源，
    // 并同时验证规范化路径严格落在 `dist_root` 目录之内，彻底杜绝 Windows 盘符路径绕过读取任意本地文件。
    #[cfg(debug_assertions)]
    {
        let dist_root = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../dist")
            .canonicalize()
            .ok()?;
        let dist = dist_root.join(rel).canonicalize().ok()?;
        if dist.starts_with(&dist_root)
            && dist.is_file()
            && let Ok(bytes) = std::fs::read(&dist)
        {
            return Some((bytes, guess_mime(rel).to_string()));
        }
    }
    None
}

async fn write_json_response<S: AsyncWrite + Unpin>(
    stream: &mut S,
    status: &str,
    body: &str,
) {
    let resp = format!(
        "HTTP/1.1 {status}\r\nContent-Type: application/json; charset=utf-8\r\nContent-Length: {}\r\nCache-Control: no-store\r\nX-Content-Type-Options: nosniff\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    let _ = stream.write_all(resp.as_bytes()).await;
    let _ = stream.shutdown().await;
}

#[derive(Deserialize)]
struct PairPinPayload {
    pin: String,
}

#[allow(clippy::too_many_arguments)]
async fn handle_conn(
    mut tcp: TcpStream,
    peer: SocketAddr,
    tls: TlsAcceptor,
    token: Arc<RwLock<String>>,
    mut token_gen_rx: watch::Receiver<u64>,
    port: u16,
    target_spec: Arc<Mutex<TargetSpec>>,
    last_launch: Arc<Mutex<TargetLaunch>>,
    app: AppHandle,
    mut stop_rx: watch::Receiver<bool>,
) {
    let _ = tcp.set_nodelay(true);
    let mut first = [0u8; 1];
    match tokio::time::timeout(HANDSHAKE_TIMEOUT, tcp.peek(&mut first)).await {
        Ok(Ok(1..)) => {}
        _ => return,
    }

    // M1：普通明文 HTTP 绝不携带任何 token / 配对码 / 密钥；严格清洗 Host 头后仅重定向到 `https://<host>/#ipad=1`
    if first[0] != 0x16 {
        let Some(raw) = read_http_head(&mut tcp).await else {
            return;
        };
        let host_hdr = parse_request_line_and_headers(&raw)
            .map(|h| h.host)
            .unwrap_or_default();
        let host_part = sanitize_host_header(&host_hdr, port);
        let https_target = format!("https://{host_part}/#ipad=1");
        let body = format!(
            "<!doctype html><meta charset=\"utf-8\"><meta name=\"viewport\" content=\"width=device-width,initial-scale=1\"><title>Airhand iPad 副屏</title><body style=\"background:#07080e;color:#eef0f8;font-family:-apple-system,sans-serif;display:grid;place-items:center;min-height:90vh;margin:0;padding:24px;text-align:center\"><div><h2 style=\"margin:0 0 12px\">正在进入 Airhand 无线扩展副屏…</h2><p style=\"color:#9aa2bd;font-size:14px;line-height:1.6;max-width:420px;margin:0 auto 20px\">首次打开若 Safari 提示“此连接非私人连接”，请点左下角<b>“显示详细信息” → “访问此网站”</b>以开启硬件视频解码。</p><a href=\"{https_target}\" style=\"display:inline-block;background:#6d86ff;color:#fff;text-decoration:none;padding:12px 24px;border-radius:10px;font-weight:600\">打开加密副屏</a></div><script>location.replace({https_target:?});</script></body>"
        );
        let resp = format!(
            "HTTP/1.1 302 Found\r\nLocation: {https_target}\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nCache-Control: no-store\r\nConnection: close\r\n\r\n{body}",
            body.len()
        );
        let _ = tcp.write_all(resp.as_bytes()).await;
        let _ = tcp.shutdown().await;
        return;
    }

    let mut tls_stream = match tokio::time::timeout(HANDSHAKE_TIMEOUT, tls.accept(tcp)).await {
        Ok(Ok(s)) => s,
        Ok(Err(e)) => {
            debug!(%peer, "iPad TLS handshake awaiting user certificate trust: {e}");
            return;
        }
        Err(_) => return,
    };

    let Some(raw) = read_http_head(&mut tls_stream).await else {
        return;
    };
    let Some(head) = parse_request_line_and_headers(&raw) else {
        return;
    };
    let (path, query) = head
        .target
        .split_once('?')
        .map_or((head.target.as_str(), ""), |(p, q)| (p, q));

    if head.method.eq_ignore_ascii_case("GET") && path == "/api/web-build" {
        let build_id = resolve_web_build_id(&app);
        let body = serde_json::json!({ "buildId": build_id }).to_string();
        write_json_response(&mut tls_stream, "200 OK", &body).await;
        return;
    }

    // 动态引导接口：凭持久令牌实时拉取最新本机控制码、配对凭证与扩展设置，彻底告别过期重扫
    if head.method.eq_ignore_ascii_case("GET") && path == "/api/ipad-launch" {
        let provided = query_param(query, "token").unwrap_or("");
        let current_tok = token.read().unwrap().clone();
        if !constant_time_eq(provided.as_bytes(), current_tok.as_bytes()) {
            let body = serde_json::json!({
                "error": "invalid_token",
                "buildId": resolve_web_build_id(&app),
            })
            .to_string();
            write_json_response(&mut tls_stream, "403 Forbidden", &body).await;
            return;
        }
        let spec = target_spec.lock().unwrap().clone();
        match resolve_target(
            &app,
            spec.requested_code,
            spec.remote_platform,
            spec.extend_display,
        ) {
            Ok(launch) => {
                *last_launch.lock().unwrap() = launch.clone();
                let json = serde_json::to_string(&launch).unwrap_or_else(|_| "{}".into());
                write_json_response(&mut tls_stream, "200 OK", &json).await;
            }
            Err(_) => {
                let body = serde_json::json!({
                    "error": "host_not_ready",
                    "buildId": resolve_web_build_id(&app),
                })
                .to_string();
                write_json_response(&mut tls_stream, "503 Service Unavailable", &body).await;
            }
        }
        return;
    }

    // M1：手输 HTTPS 网址时凭电脑弹窗里显示的 6 位一次性配对码（或本机未锁定的 6 位固定配对码）换取持久令牌
    if head.method.eq_ignore_ascii_case("POST") && path == "/api/ipad-pair" {
        let Some(body_bytes) = read_body_bytes(&mut tls_stream, &raw, &head, MAX_PAIR_BODY).await
        else {
            write_json_response(&mut tls_stream, "400 Bad Request", r#"{"error":"bad_body"}"#)
                .await;
            return;
        };
        let Ok(payload) = serde_json::from_slice::<PairPinPayload>(&body_bytes) else {
            write_json_response(&mut tls_stream, "400 Bad Request", r#"{"error":"bad_json"}"#)
                .await;
            return;
        };
        let host_pairing = {
            let st = app.state::<AppState>();
            let host = &st.hub.borrow().host;
            if host.pairing_locked {
                None
            } else {
                host.pairing.clone()
            }
        };
        let verdict = PAIR_PIN.lock().unwrap().verify_with_host_pairing(
            &payload.pin,
            host_pairing.as_deref(),
            Instant::now(),
        );
        match verdict {
            Ok(()) => {
                let current_tok = token.read().unwrap().clone();
                let body = serde_json::json!({ "token": current_tok }).to_string();
                write_json_response(&mut tls_stream, "200 OK", &body).await;
            }
            Err(code) => {
                let body = serde_json::json!({ "error": code }).to_string();
                write_json_response(&mut tls_stream, "403 Forbidden", &body).await;
            }
        }
        return;
    }

    if head.is_ws && path == "/ws" {
        let provided = query_param(query, "token").unwrap_or("");
        let (current_tok, initial_gen) = {
            let t = token.read().unwrap().clone();
            let g = *token_gen_rx.borrow_and_update();
            (t, g)
        };
        if !constant_time_eq(provided.as_bytes(), current_tok.as_bytes()) {
            let _ = tls_stream
                .write_all(b"HTTP/1.1 403 Forbidden\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
                .await;
            return;
        }
        let tcp_ref = tls_stream.get_ref().0;
        tune_ws_tcp_socket(tcp_ref);
        let (fd_probe, fd_guard) = FdProbe::track_tcp(tcp_ref);
        let guarded_tls = GuardedStream {
            _fd_guard: fd_guard,
            inner: tls_stream,
        };
        let prefixed = PrefixedStream {
            prefix: raw,
            pos: 0,
            inner: guarded_tls,
        };
        let ws_cfg = WebSocketConfig::default().max_message_size(Some(MAX_MESSAGE));
        let Ok(Ok(ws)) = tokio::time::timeout(
            HANDSHAKE_TIMEOUT,
            tokio_tungstenite::accept_async_with_config(prefixed, Some(ws_cfg)),
        )
        .await
        else {
            return;
        };

        let use_local_id = last_launch.lock().unwrap().use_local_identity;
        let (identity, local_host) = {
            let st = app.state::<AppState>();
            let sv = st.services.lock().unwrap();
            let id = if use_local_id {
                LOCAL_IPAD_IDENTITY.clone()
            } else {
                sv.controller
                    .clone()
                    .unwrap_or_else(|| config::controller_identity().0)
            };
            let lh = sv.host.as_ref().and_then(crate::Hosting::local_connector);
            (id, lh)
        };
        let setup = Setup {
            link: config::link(),
            identity,
            info: serde_json::to_value(crate::app_info()).unwrap_or_default(),
            report: None,
            clipboard: None,
            // 允许 iPad 连接到本机被控端的虚拟扩展副屏
            local_code: None,
            unlock: None,
            on_service: None,
            local_host,
            transport_backlog: Some(Arc::new(move || fd_probe.unsent_bytes())),
        };
        let socket = ws
            .with(|m| future::ready(Ok::<_, tungstenite::Error>(to_tungstenite(m))))
            .map(|m| m.map(from_tungstenite));
        info!(%peer, "iPad wireless display connected");
        tokio::select! {
            r = console::serve(socket, setup) => match r {
                Ok(()) => info!(%peer, "iPad wireless display disconnected"),
                Err(e) => info!(%peer, "iPad wireless display disconnected: {e:#}"),
            },
            _ = token_gen_rx.wait_for(|g| *g != initial_gen) => {
                info!(%peer, "iPad wireless display disconnected due to token rotation");
            },
            _ = stop_rx.wait_for(|stopped| *stopped) => {}
        }
        return;
    }

    let asset = load_embedded_asset(&app, path)
        .or_else(|| load_embedded_asset(&app, "index.html"));
    match asset {
        Some((mut bytes, mime)) => {
            if mime.starts_with("text/html") {
                let build_id = resolve_web_build_id(&app);
                bytes = inject_ipad_display_meta(bytes, &build_id);
            }
            let cache = html_or_asset_cache_control(path, &mime);
            let header = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: {mime}\r\nContent-Length: {}\r\nCache-Control: {cache}\r\nX-Content-Type-Options: nosniff\r\nConnection: close\r\n\r\n",
                bytes.len()
            );
            let _ = tls_stream.write_all(header.as_bytes()).await;
            let _ = tls_stream.write_all(&bytes).await;
            let _ = tls_stream.shutdown().await;
        }
        None => {
            let _ = tls_stream
                .write_all(b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
                .await;
            let _ = tls_stream.shutdown().await;
        }
    }
}

fn from_tungstenite(m: Message) -> WsMessage {
    match m {
        Message::Text(t) => WsMessage::Text(t.as_str().to_owned()),
        Message::Binary(b) => WsMessage::Binary(b),
        Message::Close(_) => WsMessage::Close,
        // Transport-level Ping/Pong only refreshes transport liveness in `console::serve`
        // (preserving active static-screen sessions) without keeping sessionless orphans alive.
        Message::Ping(_) | Message::Pong(_) | Message::Frame(_) => WsMessage::Ping,
    }
}

fn to_tungstenite(m: WsMessage) -> Message {
    match m {
        WsMessage::Text(t) => Message::Text(t.into()),
        WsMessage::Binary(b) => Message::Binary(b),
        WsMessage::Ping => Message::Ping(Default::default()),
        WsMessage::Close => Message::Close(None),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_http_headers_and_ws_token() {
        let raw = b"GET /ws?token=deadbeef0123 HTTP/1.1\r\nHost: 192.168.1.10:18443\r\nUpgrade: websocket\r\nConnection: Upgrade\r\n\r\n";
        let head = parse_request_line_and_headers(raw).unwrap();
        assert_eq!(head.method, "GET");
        assert_eq!(head.target, "/ws?token=deadbeef0123");
        assert_eq!(head.host, "192.168.1.10:18443");
        assert!(head.is_ws);
        let (_, q) = head.target.split_once('?').unwrap();
        assert_eq!(query_param(q, "token"), Some("deadbeef0123"));
        assert!(constant_time_eq(b"deadbeef0123", b"deadbeef0123"));
        assert!(!constant_time_eq(b"deadbeef0123", b"deadbeef0124"));
    }

    #[test]
    fn sanitizes_mdns_labels_per_rfc1123() {
        assert_eq!(sanitize_mdns_label("mac-wujie"), Some("mac-wujie.local".into()));
        assert_eq!(sanitize_mdns_label("DESKTOP-OSQF7E8.local."), Some("DESKTOP-OSQF7E8.local".into()));
        assert_eq!(sanitize_mdns_label("my_host"), None);
        assert_eq!(sanitize_mdns_label("-leading"), None);
        assert_eq!(sanitize_mdns_label("trailing-"), None);
        assert_eq!(sanitize_mdns_label("Mac's Book"), None);
        assert_eq!(sanitize_mdns_label("测试主机"), None);
    }

    #[test]
    fn sanitizes_http_host_header_against_injection() {
        assert_eq!(sanitize_host_header("192.168.1.10", 18443), "192.168.1.10:18443");
        assert_eq!(sanitize_host_header("mac-wujie.local:18443", 18443), "mac-wujie.local:18443");
        assert_eq!(sanitize_host_header("mac-wujie.local:443", 18443), "mac-wujie.local:18443");
        assert_eq!(sanitize_host_header("[::1]", 18443), "[::1]:18443");
        assert_eq!(sanitize_host_header("[::1]:9999", 18443), "[::1]:18443");
        assert_eq!(sanitize_host_header("evil.com/foo?x=1", 18443), "localhost:18443");
        assert_eq!(sanitize_host_header("a.com\r\nX-Inject: 1", 18443), "localhost:18443");
        assert_eq!(sanitize_host_header("", 18443), "localhost:18443");
    }

    #[test]
    fn blocks_windows_drive_and_traversal_asset_paths() {
        assert!(is_safe_relative_asset_path("index.html"));
        assert!(is_safe_relative_asset_path("assets/app-123.js"));
        assert!(!is_safe_relative_asset_path("C:\\Users\\x\\ipad-display-token.txt"));
        assert!(!is_safe_relative_asset_path("C:/Users/x/ipad-display-token.txt"));
        assert!(!is_safe_relative_asset_path("\\Windows\\win.ini"));
        assert!(!is_safe_relative_asset_path("../secret.txt"));
        assert!(!is_safe_relative_asset_path(""));
    }

    #[test]
    fn merges_san_union_monotonically() {
        let saved = vec!["127.0.0.1".into(), "192.168.1.10".into(), "localhost".into()];
        let subset = vec!["127.0.0.1".into(), "localhost".into()];
        let (res, regen) = merge_san_union(&saved, &subset);
        assert!(!regen);
        assert_eq!(res, saved);

        let with_new = vec!["127.0.0.1".into(), "192.168.1.25".into(), "mac-wujie.local".into(), "localhost".into()];
        let (res2, regen2) = merge_san_union(&saved, &with_new);
        assert!(regen2);
        assert!(res2.contains(&"192.168.1.10".to_string()));
        assert!(res2.contains(&"192.168.1.25".to_string()));
        assert!(res2.contains(&"mac-wujie.local".to_string()));
    }

    #[test]
    fn pair_pin_modal_lifecycle_and_rate_limit() {
        let mut st = PairPinState::default();
        assert_eq!(st.verify("123456"), Err("pairing_closed"));
        st.set_modal_open(true);
        let pin1 = st.current_pin().unwrap();
        assert_eq!(pin1.len(), 6);
        assert_eq!(st.verify(&pin1), Ok(()));
        for _ in 0..(MAX_PIN_ATTEMPTS - 1) {
            assert_eq!(st.verify("000000"), Err("invalid_pin"));
        }
        assert_eq!(st.verify("000000"), Err("pin_rotated"));
        st.set_modal_open(false);
        assert_eq!(st.current_pin(), None);
        assert_eq!(st.verify(&pin1), Err("pairing_closed"));
    }

    #[test]
    fn self_signed_tls_generates_cleanly() {
        let dir = std::env::temp_dir().join(format!("airhand-tls-test-{}", rand::random::<u64>()));
        let ips = vec![Ipv4Addr::new(192, 168, 1, 88)];
        assert!(load_or_create_tls_in(&dir, &ips, Some("mac-test.local")).is_ok());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn injects_ipad_display_and_build_id_meta_into_index_html() {
        let src = b"<!doctype html><html><head><title>Airhand</title></head><body></body></html>"
            .to_vec();
        let bid = compute_web_build_id(&src);
        assert_eq!(bid.len(), 16);
        assert!(bid.bytes().all(|b| b.is_ascii_hexdigit()));
        assert_eq!(bid, compute_web_build_id(&src));

        let injected = inject_ipad_display_meta(src, &bid);
        let text = String::from_utf8(injected.clone()).unwrap();
        assert!(text.contains(IPAD_DISPLAY_META));
        assert!(text.contains(&format!(
            r#"<meta name="airhand-build-id" content="{bid}" />"#
        )));
        assert!(text.contains("</head>"));
        // Idempotent if called again.
        let again = inject_ipad_display_meta(injected, "ffffffffffffffff");
        let text2 = String::from_utf8(again).unwrap();
        assert_eq!(text2.matches(r#"name="airhand-ipad-display""#).count(), 1);
        assert_eq!(text2.matches(r#"name="airhand-build-id""#).count(), 1);
        assert!(text2.contains(&bid));

        // Cache-Control rules: HTML uses strict no-store, hashed assets remain immutable.
        assert_eq!(
            html_or_asset_cache_control("/", "text/html; charset=utf-8"),
            "no-store, no-cache, must-revalidate"
        );
        assert_eq!(
            html_or_asset_cache_control("/index.html", "text/html; charset=utf-8"),
            "no-store, no-cache, must-revalidate"
        );
        assert_eq!(
            html_or_asset_cache_control("/assets/index-abc123.js", "text/javascript; charset=utf-8"),
            "public, max-age=31536000, immutable"
        );
        assert_eq!(
            html_or_asset_cache_control("/manifest.webmanifest", "application/json; charset=utf-8"),
            "no-cache"
        );
    }

    #[test]
    fn build_endpoints_prioritizes_primary_lan_ipv4_ahead_of_mdns_on_all_platforms() {
        let lan = vec![
            ("局域网 Wi-Fi / 有线".into(), Ipv4Addr::new(192, 168, 1, 224)),
            ("组网 (utun4)".into(), Ipv4Addr::new(10, 144, 144, 2)),
        ];
        let eps = build_endpoints(
            18443,
            "ipad=1&token=deadbeef",
            Some("starlitxilingMacBook-Air.local"),
            &lan,
        );
        assert_eq!(eps.len(), 3);
        assert_eq!(eps[0].ip, "192.168.1.224");
        assert!(eps[0].https_url.starts_with("https://192.168.1.224:18443/#"));
        assert_eq!(eps[1].ip, "starlitxilingMacBook-Air.local");
        assert_eq!(eps[2].ip, "10.144.144.2");
    }

    #[test]
    fn pair_pin_accepts_unlocked_host_pairing_when_modal_closed_with_cooldown() {
        let mut st = PairPinState::default();
        let t0 = Instant::now();

        // Modal closed + host pairing locked/absent -> pairing_closed
        assert_eq!(
            st.verify_with_host_pairing("654321", None, t0),
            Err("pairing_closed")
        );

        // Modal closed + unlocked host pairing -> accepts matching 6-digit code (including spaces)
        assert_eq!(
            st.verify_with_host_pairing("654 321", Some("654321"), t0),
            Ok(())
        );

        // Wrong guesses against host pairing while modal is closed trigger 60s cooldown on 5th attempt
        for _ in 0..(MAX_PIN_ATTEMPTS - 1) {
            assert_eq!(
                st.verify_with_host_pairing("000000", Some("654321"), t0),
                Err("invalid_pin")
            );
        }
        assert_eq!(
            st.verify_with_host_pairing("000000", Some("654321"), t0),
            Err("rate_limited")
        );
        // Even the real host pairing code is rejected during the 60s cooldown window
        assert_eq!(
            st.verify_with_host_pairing("654321", Some("654321"), t0 + Duration::from_secs(30)),
            Err("rate_limited")
        );
        // Opening the local desktop modal still allows the physical user's modal PIN immediately
        st.set_modal_open(true);
        let modal_pin = st.current_pin().unwrap();
        assert_eq!(
            st.verify_with_host_pairing(&modal_pin, Some("654321"), t0 + Duration::from_secs(31)),
            Ok(())
        );
        st.set_modal_open(false);
        // Once the 60s cooldown elapses, host pairing is accepted again
        assert_eq!(
            st.verify_with_host_pairing("654321", Some("654321"), t0 + PAIR_COOLDOWN),
            Ok(())
        );
    }

    #[test]
    fn local_target_launch_enables_lan_direct_when_paired_and_falls_back_offline() {
        let host_key = Some("ab".repeat(32));
        let pairing = Some("123456".to_string());

        // Paired local iPad while Relay is offline: falls back to plaintext local code,
        // keeps host_key, and clears pairing so LanHub LAN Direct-First triggers immediately.
        let paired_offline = resolve_local_target_launch(
            None,
            Some(654_321),
            host_key.clone(),
            pairing.clone(),
            true,
            "WIN-WORKSTATION".into(),
            true,
            true,
        )
        .unwrap();
        assert_eq!(paired_offline.code, "654321");
        assert!(paired_offline.is_local_host);
        assert_eq!(paired_offline.host_key, host_key);
        assert_eq!(paired_offline.pairing, None);
        assert!(paired_offline.extend_display);
        assert!(paired_offline.use_local_identity);

        // Unpaired local iPad keeps pairing code alongside host_key for first-time pairing.
        let unpaired = resolve_local_target_launch(
            Some(111_222),
            Some(654_321),
            host_key.clone(),
            pairing.clone(),
            false,
            "WIN-WORKSTATION".into(),
            true,
            false,
        )
        .unwrap();
        assert_eq!(unpaired.code, "111222");
        assert_eq!(unpaired.host_key, host_key);
        assert_eq!(unpaired.pairing, pairing);
        assert!(!unpaired.extend_display);

        // Missing both live and fallback code returns an error.
        assert!(
            resolve_local_target_launch(
                None,
                None,
                None,
                None,
                false,
                "WIN-WORKSTATION".into(),
                true,
                true,
            )
            .is_err()
        );
    }

    #[test]
    fn hot_updating_extend_display_preserves_token_and_generation() {
        let initial_token = "0123456789abcdef0123456789abcdef".to_string();
        let (token_gen_tx, token_gen_rx) = watch::channel(0u64);
        let (stop_tx, _stop_rx) = watch::channel(false);
        let launch_extend = resolve_local_target_launch(
            Some(123_456),
            None,
            Some("cd".repeat(32)),
            None,
            true,
            "TEST-HOST".into(),
            true,
            true,
        )
        .unwrap();
        let srv = RunningServer {
            port: 18443,
            token: Arc::new(RwLock::new(initial_token.clone())),
            token_gen_tx,
            target_spec: Arc::new(Mutex::new(TargetSpec {
                requested_code: None,
                remote_platform: None,
                extend_display: true,
            })),
            last_launch: Arc::new(Mutex::new(launch_extend)),
            stop_tx,
        };

        let launch_mirror = resolve_local_target_launch(
            Some(123_456),
            None,
            Some("cd".repeat(32)),
            None,
            true,
            "TEST-HOST".into(),
            true,
            false,
        )
        .unwrap();
        let st_mirror = srv.update_target(
            TargetSpec {
                requested_code: None,
                remote_platform: None,
                extend_display: false,
            },
            launch_mirror,
        );
        assert!(!st_mirror.extend_display);
        assert!(!srv.target_spec.lock().unwrap().extend_display);
        assert_eq!(*srv.token.read().unwrap(), initial_token);
        assert_eq!(*token_gen_rx.borrow(), 0);
        assert!(
            st_mirror
                .endpoints
                .iter()
                .all(|ep| ep.https_url.contains(&initial_token))
        );
    }

    #[test]
    fn accept_loop_exits_immediately_on_stop_signal_or_closed_stop_channel() {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_io()
            .enable_time()
            .build()
            .unwrap();
        rt.block_on(async {
            // Case 1: dropping `stop_tx` without sending `true` must exit immediately without spinning.
            let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
            let (stop_tx, stop_rx) = watch::channel(false);
            let task = tokio::spawn(accept_loop_with(listener, stop_rx, |_, _, _| {}));
            tokio::task::yield_now().await;
            drop(stop_tx);
            tokio::time::timeout(Duration::from_millis(500), task)
                .await
                .expect("accept_loop must terminate cleanly when stop_tx is dropped")
                .unwrap();

            // Case 2: sending `false` keeps accepting, and sending `true` terminates cleanly.
            let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
            let addr = listener.local_addr().unwrap();
            let (stop_tx, stop_rx) = watch::channel(false);
            let accepted = Arc::new(Mutex::new(0usize));
            let accepted_c = accepted.clone();
            let task = tokio::spawn(accept_loop_with(listener, stop_rx, move |_tcp, _peer, _| {
                *accepted_c.lock().unwrap() += 1;
            }));
            stop_tx.send(false).unwrap();
            let _client = TcpStream::connect(addr).await.unwrap();
            tokio::time::sleep(Duration::from_millis(20)).await;
            assert_eq!(*accepted.lock().unwrap(), 1);
            stop_tx.send(true).unwrap();
            tokio::time::timeout(Duration::from_millis(500), task)
                .await
                .expect("accept_loop must terminate cleanly on stop_tx.send(true)")
                .unwrap();
        });
    }

    #[test]
    fn fd_probe_clears_strictly_before_inner_stream_closes_and_reads_macos_so_nwrite() {
        use std::sync::atomic::{AtomicBool, Ordering};

        // 1. Verify GuardedStream drops `_fd_guard` (clearing `FdProbe`) strictly BEFORE `inner::drop()` runs!
        struct DropOrderObserver {
            probe: FdProbe,
            was_cleared_before_inner_drop: Arc<AtomicBool>,
        }
        impl Drop for DropOrderObserver {
            fn drop(&mut self) {
                let cleared = !self.probe.is_active() && self.probe.unsent_bytes() == 0;
                self.was_cleared_before_inner_drop
                    .store(cleared, Ordering::SeqCst);
            }
        }

        let (probe, guard) = FdProbe::track_raw(42);
        assert!(probe.is_active());
        let cleared_before_close = Arc::new(AtomicBool::new(false));
        let guarded = GuardedStream {
            _fd_guard: guard,
            inner: DropOrderObserver {
                probe: probe.clone(),
                was_cleared_before_inner_drop: cleared_before_close.clone(),
            },
        };
        drop(guarded);
        assert!(
            cleared_before_close.load(Ordering::SeqCst),
            "FdProbeGuard MUST clear RawFd under write lock before inner TcpStream closes its OS descriptor"
        );
        assert!(!probe.is_active());
        assert_eq!(probe.unsent_bytes(), 0);

        // 2. Verify tune_ws_tcp_socket + live SO_NWRITE probe on a real loopback TcpStream
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_io()
            .build()
            .unwrap();
        rt.block_on(async {
            let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
            let addr = listener.local_addr().unwrap();
            let (client_res, accept_res) =
                tokio::join!(TcpStream::connect(addr), listener.accept());
            let _client = client_res.unwrap();
            let (mut server, _) = accept_res.unwrap();
            tune_ws_tcp_socket(&server);
            assert!(server.nodelay().unwrap_or(false));

            let (live_probe, live_guard) = FdProbe::track_tcp(&server);
            assert_eq!(live_probe.unsent_bytes(), 0);
            server.write_all(&vec![0x5au8; 32 * 1024]).await.unwrap();
            let _ = live_probe.unsent_bytes();
            drop(live_guard);
            drop(server);
            assert!(!live_probe.is_active());
            assert_eq!(live_probe.unsent_bytes(), 0);
        });
    }
}
