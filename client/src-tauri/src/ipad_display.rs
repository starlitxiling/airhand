//! 内嵌局域网 iPad / 平板 Safari 无线扩展副屏服务（HTTPS + WebSocket 桥接）：
//!
//! * 浏览器只在安全上下文（`https://` 或 `localhost`）中暴露 WebCodecs 硬件视频解码，因此本模块在 `0.0.0.0:18443`
//!   （端口被占用时自动回退随机端口）启动双协议监听：
//!   * 首字节 `0x16`：TLS 1.3 握手后提供内嵌 Web 控制台静态资源与 `/ws?token=...` 控制端会话通道；
//!   * 普通 HTTP 请求：自动按 `Host` 头 302 跳转到带一次性认证参数与自动连接哈希的 `https://` 地址，哪怕用户在 iPad
//!     地址栏手输 `192.168.x.x:18443` 也能免输控制码与配对码直连；
//! * 自签名证书保存在配置目录（`ipad-display-cert.pem` / `ipad-display-key.pem`），包含当前所有局域网/组网 IP 的 SAN，
//!   在 iPad Safari 首次点一次"显示详细信息 → 访问此网站"后即可持续复用；
//! * 连接目标既可以是**本机**（自动读取本机被控端控制码与配对码，macOS 下自动挂载匹配 iPad 视口的 Retina 虚拟扩展副屏），
//!   也可以是当前正在远控的**另一台电脑**（自动复用本机已保存的设备公钥与重连凭证）。

use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::{Arc, LazyLock, Mutex};
use std::task::{Context, Poll};
use std::time::Duration;

use airhand_link::Problem;
use airhand_link::console::{self, MAX_MESSAGE, Setup, WsMessage};
use airhand_link::secure::Identity;
use futures_util::{SinkExt, StreamExt, future};
use rustls::pki_types::pem::PemObject;
use rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer};
use serde::Serialize;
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

static LOCAL_IPAD_IDENTITY: LazyLock<Identity> = LazyLock::new(Identity::generate);
static RUNNING: Mutex<Option<RunningServer>> = Mutex::new(None);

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
    pub endpoints: Vec<IpadEndpoint>,
}

struct TargetLaunch {
    code: String,
    name: String,
    is_local_host: bool,
    supports_virtual_display: bool,
    extend_display: bool,
    pairing: Option<String>,
    host_key: Option<String>,
    resume: Option<String>,
    use_local_identity: bool,
}

struct RunningServer {
    port: u16,
    token: String,
    ips: Vec<(String, Ipv4Addr)>,
    target: Arc<Mutex<TargetLaunch>>,
    stop_tx: watch::Sender<bool>,
}

impl RunningServer {
    fn hash_fragment(&self) -> String {
        let t = self.target.lock().unwrap();
        let mut parts = vec![
            "ipad=1".to_string(),
            format!("token={}", self.token),
            format!("code={}", url_encode(&t.code)),
            format!("ext={}", if t.extend_display { "1" } else { "0" }),
        ];
        if !t.name.is_empty() {
            parts.push(format!("name={}", url_encode(&t.name)));
        }
        if let Some(pair) = &t.pairing
            && !pair.is_empty()
        {
            parts.push(format!("pair={}", url_encode(pair)));
        }
        if let Some(hk) = &t.host_key
            && !hk.is_empty()
        {
            parts.push(format!("hk={}", url_encode(hk)));
        }
        if let Some(res) = &t.resume
            && !res.is_empty()
        {
            parts.push(format!("resume={}", url_encode(res)));
        }
        parts.join("&")
    }

    fn to_status(&self) -> IpadDisplayStatus {
        let frag = self.hash_fragment();
        let t = self.target.lock().unwrap();
        let endpoints = self
            .ips
            .iter()
            .map(|(label, ip)| IpadEndpoint {
                label: label.clone(),
                ip: ip.to_string(),
                https_url: format!("https://{ip}:{}/#{frag}", self.port),
                short_http: format!("http://{ip}:{}", self.port),
            })
            .collect();
        IpadDisplayStatus {
            active: true,
            port: self.port,
            target_code: t.code.clone(),
            target_name: t.name.clone(),
            is_local_host: t.is_local_host,
            supports_virtual_display: t.supports_virtual_display,
            extend_display: t.extend_display,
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
        endpoints: Vec::new(),
    }
}

fn url_encode(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

/// 枚举本机可用的局域网 / 组网 IPv4 地址（物理局域网 Wi-Fi/以太网排在前面，Tailscale / 组网排在后面）
fn detect_lan_ipv4s() -> Vec<(String, Ipv4Addr)> {
    let mut list: Vec<(u8, String, Ipv4Addr)> = Vec::new();
    if let Ok(addrs) = if_addrs::get_if_addrs() {
        for iface in addrs {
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
            let name_low = iface.name.to_ascii_lowercase();
            if name_low.starts_with("utun")
                || name_low.starts_with("tun")
                || name_low.starts_with("tailscale")
                || oct[0] == 100
                || (oct[0] == 10 && oct[1] == 144)
            {
                list.push((2, format!("组网 ({})", iface.name), v4));
            } else if oct[0] == 192 && oct[1] == 168 {
                list.push((0, "局域网 Wi-Fi / 有线".into(), v4));
            } else if oct[0] == 172 && (16..=31).contains(&oct[1]) {
                list.push((1, format!("局域网 ({})", iface.name), v4));
            } else if oct[0] == 10 {
                list.push((1, format!("局域网 ({})", iface.name), v4));
            } else {
                list.push((3, iface.name.clone(), v4));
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

fn load_or_create_tls(ips: &[Ipv4Addr]) -> anyhow::Result<TlsAcceptor> {
    let mut names: Vec<String> = vec!["localhost".into(), "127.0.0.1".into()];
    for ip in ips {
        let s = ip.to_string();
        if !names.contains(&s) {
            names.push(s);
        }
    }
    names.sort();
    let stamp = names.join(",");

    // Windows 安装版 config.toml 在受保护的 Program Files 下，非提权托盘进程无写权限；
    // 将自签名证书持久化到 %LOCALAPPDATA%\Airhand，保证重启后 iPad Safari 无需每次重新信任证书
    #[cfg(windows)]
    let base_dir: PathBuf = std::env::var_os("LOCALAPPDATA")
        .map(|d| PathBuf::from(d).join("Airhand"))
        .unwrap_or_else(std::env::temp_dir);
    #[cfg(not(windows))]
    let base_dir: PathBuf = config::path()
        .and_then(|p| p.parent().map(PathBuf::from))
        .unwrap_or_else(std::env::temp_dir);
    let cert_path = base_dir.join("ipad-display-cert.pem");
    let key_path = base_dir.join("ipad-display-key.pem");
    let san_path = base_dir.join("ipad-display-sans.txt");

    let reuse = cert_path.is_file()
        && key_path.is_file()
        && std::fs::read_to_string(&san_path).ok().as_deref() == Some(stamp.as_str());

    let (chain, key) = if reuse
        && let Ok(iter) = CertificateDer::pem_file_iter(&cert_path)
        && let Ok(certs) = iter.collect::<Result<Vec<_>, _>>()
        && !certs.is_empty()
        && let Ok(k) = PrivateKeyDer::from_pem_file(&key_path)
    {
        (certs, k)
    } else {
        let ck = rcgen::generate_simple_self_signed(names)?;
        let _ = std::fs::create_dir_all(&base_dir);
        let _ = std::fs::write(&cert_path, ck.cert.pem());
        let _ = std::fs::write(&key_path, ck.signing_key.serialize_pem());
        let _ = std::fs::write(&san_path, &stamp);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(&key_path, std::fs::Permissions::from_mode(0o600));
        }
        let der = ck.cert.der().clone();
        let pk = PrivatePkcs8KeyDer::from(ck.signing_key.serialize_der());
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

fn resolve_target(
    app: &AppHandle,
    requested_code: Option<String>,
    remote_platform: Option<String>,
    extend_display: bool,
) -> Result<TargetLaunch, Problem> {
    let state = app.state::<AppState>();
    let host = state.hub.borrow().host.clone();
    let local_code_num = host
        .code
        .or_else(|| config::settings().code().map(|r| r.code));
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
        let Some(code) = local_code_str else {
            return Err(Problem::failed(
                "local host control code is not ready yet (check server connection)",
            ));
        };
        let supports_vd = cfg!(any(target_os = "macos", windows));
        return Ok(TargetLaunch {
            code,
            name: crate::app_info().hostname,
            is_local_host: true,
            supports_virtual_display: supports_vd,
            extend_display: extend_display && supports_vd,
            pairing: host.pairing,
            host_key: None,
            resume: None,
            use_local_identity: true,
        });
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
        use_local_identity: false,
    })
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
    let prev = RUNNING.lock().unwrap().take();
    if let Some(srv) = prev {
        let _ = srv.stop_tx.send(true);
        info!(port = srv.port, "stopped embedded iPad display web service");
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
    let launch = resolve_target(&app, target_code, remote_platform, extend_display)?;

    // 已经在运行时直接热更新目标与扩展模式，保持端口、TLS 证书和 iPad 主屏幕书签不变
    {
        let mut guard = RUNNING.lock().unwrap();
        if let Some(srv) = guard.as_mut() {
            srv.ips = detect_lan_ipv4s();
            *srv.target.lock().unwrap() = launch;
            return Ok(srv.to_status());
        }
    }

    let ips = detect_lan_ipv4s();
    let raw_ips: Vec<Ipv4Addr> = ips.iter().map(|(_, ip)| *ip).collect();
    let tls = load_or_create_tls(&raw_ips)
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

    let token: String = rand::random::<[u8; 16]>()
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect();
    let target = Arc::new(Mutex::new(launch));
    let (stop_tx, stop_rx) = watch::channel(false);

    let srv = RunningServer {
        port,
        token: token.clone(),
        ips,
        target: target.clone(),
        stop_tx,
    };
    let status = srv.to_status();
    *RUNNING.lock().unwrap() = Some(srv);

    info!(port, "started embedded iPad wireless display HTTPS service");
    let app_clone = app.clone();
    tauri::async_runtime::spawn(accept_loop(
        listener,
        tls,
        token,
        port,
        target,
        app_clone,
        stop_rx,
    ));

    Ok(status)
}

async fn accept_loop(
    listener: TcpListener,
    tls: TlsAcceptor,
    token: String,
    port: u16,
    target: Arc<Mutex<TargetLaunch>>,
    app: AppHandle,
    mut stop_rx: watch::Receiver<bool>,
) {
    loop {
        let accepted = tokio::select! {
            r = listener.accept() => r,
            _ = stop_rx.changed() => {
                if *stop_rx.borrow() {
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
        let tls_c = tls.clone();
        let tok_c = token.clone();
        let tgt_c = target.clone();
        let app_c = app.clone();
        let stop_c = stop_rx.clone();
        tauri::async_runtime::spawn(async move {
            handle_conn(tcp, peer, tls_c, tok_c, port, tgt_c, app_c, stop_c).await;
        });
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

fn parse_request_line_and_headers(raw: &[u8]) -> Option<(String, String, bool)> {
    let head_end = raw.windows(4).position(|w| w == b"\r\n\r\n")?;
    let text = std::str::from_utf8(&raw[..head_end]).ok()?;
    let mut lines = text.split("\r\n");
    let first = lines.next()?;
    let mut parts = first.split_whitespace();
    let _method = parts.next()?;
    let target = parts.next()?.to_string();
    let mut host = String::new();
    let mut is_ws = false;
    for line in lines {
        if let Some((k, v)) = line.split_once(':') {
            let k = k.trim();
            let v = v.trim();
            if k.eq_ignore_ascii_case("host") {
                host = v.to_string();
            } else if k.eq_ignore_ascii_case("upgrade") && v.eq_ignore_ascii_case("websocket") {
                is_ws = true;
            }
        }
    }
    Some((target, host, is_ws))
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

fn load_embedded_asset(app: &AppHandle, raw_path: &str) -> Option<(Vec<u8>, String)> {
    let clean = raw_path.trim_start_matches('/');
    let rel = if clean.is_empty() { "index.html" } else { clean };
    if rel.contains("..") {
        return None;
    }
    for candidate in [rel.to_string(), format!("/{rel}")] {
        if let Some(asset) = app.asset_resolver().get(candidate) {
            return Some((asset.bytes, asset.mime_type));
        }
    }
    // 开发模式兜底：直接从 client/dist 读取
    let dist = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../dist").join(rel);
    if dist.is_file()
        && let Ok(bytes) = std::fs::read(&dist)
    {
        return Some((bytes, guess_mime(rel).to_string()));
    }
    None
}

async fn handle_conn(
    mut tcp: TcpStream,
    peer: SocketAddr,
    tls: TlsAcceptor,
    token: String,
    port: u16,
    target: Arc<Mutex<TargetLaunch>>,
    app: AppHandle,
    mut stop_rx: watch::Receiver<bool>,
) {
    let _ = tcp.set_nodelay(true);
    let mut first = [0u8; 1];
    match tokio::time::timeout(HANDSHAKE_TIMEOUT, tcp.peek(&mut first)).await {
        Ok(Ok(1..)) => {}
        _ => return,
    }

    // 普通 HTTP：自动跳转到带完整免输认证哈希的 HTTPS 页面
    if first[0] != 0x16 {
        let Some(raw) = read_http_head(&mut tcp).await else {
            return;
        };
        let (_, host_hdr, _) = parse_request_line_and_headers(&raw).unwrap_or_default();
        let host_part = if host_hdr.is_empty() {
            format!("localhost:{port}")
        } else if host_hdr.contains(':') {
            host_hdr
        } else {
            format!("{host_hdr}:{port}")
        };
        let frag = {
            let guard = RUNNING.lock().unwrap();
            guard
                .as_ref()
                .map(RunningServer::hash_fragment)
                .unwrap_or_else(|| format!("ipad=1&token={token}"))
        };
        let https_target = format!("https://{host_part}/#{frag}");
        let body = format!(
            "<!doctype html><meta charset=\"utf-8\"><meta name=\"viewport\" content=\"width=device-width,initial-scale=1\"><title>Airhand iPad 副屏</title><body style=\"background:#07080e;color:#eef0f8;font-family:-apple-system,sans-serif;display:grid;place-items:center;min-height:90vh;margin:0;padding:24px;text-align:center\"><div><h2 style=\"margin:0 0 12px\">正在进入 Airhand 无线扩展副屏…</h2><p style=\"color:#9aa2bd;font-size:14px;line-height:1.6;max-width:420px;margin:0 auto 20px\">首次打开若 Safari 提示“此连接非私人连接”，请点左下角<b>“显示详细信息” → “访问此网站”</b>以开启硬件视频解码。</p><a href=\"{https_target}\" style=\"display:inline-block;background:#6d86ff;color:#fff;text-decoration:none;padding:12px 24px;border-radius:10px;font-weight:600\">打开加密副屏</a></div><script>location.replace({https_target:?});</script></body>"
        );
        let resp = format!(
            "HTTP/1.1 302 Found\r\nLocation: {https_target}\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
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
    let Some((req_target, _, is_ws)) = parse_request_line_and_headers(&raw) else {
        return;
    };
    let (path, query) = req_target
        .split_once('?')
        .map_or((req_target.as_str(), ""), |(p, q)| (p, q));

    if is_ws && path == "/ws" {
        let provided = query_param(query, "token").unwrap_or("");
        if !constant_time_eq(provided.as_bytes(), token.as_bytes()) {
            let _ = tls_stream
                .write_all(b"HTTP/1.1 403 Forbidden\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
                .await;
            return;
        }
        let prefixed = PrefixedStream {
            prefix: raw,
            pos: 0,
            inner: tls_stream,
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

        let use_local_id = target.lock().unwrap().use_local_identity;
        let identity = if use_local_id {
            LOCAL_IPAD_IDENTITY.clone()
        } else {
            app.state::<AppState>()
                .services
                .lock()
                .unwrap()
                .controller
                .clone()
                .unwrap_or_else(|| config::controller_identity().0)
        };
        let setup = Setup {
            link: config::link(),
            identity,
            info: serde_json::to_value(crate::app_info()).unwrap_or_default(),
            report: None,
            clipboard: None,
            // 允许 iPad 连接到本机被控端的虚拟扩展副屏
            local_code: None,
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
            _ = stop_rx.wait_for(|stopped| *stopped) => {}
        }
        return;
    }

    let asset = load_embedded_asset(&app, path)
        .or_else(|| load_embedded_asset(&app, "index.html"));
    match asset {
        Some((bytes, mime)) => {
            let cache = if path.starts_with("/assets/") || path.starts_with("/fonts/") {
                "public, max-age=31536000, immutable"
            } else {
                "no-cache"
            };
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
        let (target, host, is_ws) = parse_request_line_and_headers(raw).unwrap();
        assert_eq!(target, "/ws?token=deadbeef0123");
        assert_eq!(host, "192.168.1.10:18443");
        assert!(is_ws);
        let (_, q) = target.split_once('?').unwrap();
        assert_eq!(query_param(q, "token"), Some("deadbeef0123"));
        assert!(constant_time_eq(b"deadbeef0123", b"deadbeef0123"));
        assert!(!constant_time_eq(b"deadbeef0123", b"deadbeef0124"));
    }

    #[test]
    fn self_signed_tls_generates_cleanly() {
        let ips = vec![Ipv4Addr::new(192, 168, 1, 88)];
        assert!(load_or_create_tls(&ips).is_ok());
        assert!(!detect_lan_ipv4s().is_empty());
    }
}
