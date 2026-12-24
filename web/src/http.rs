//! HTTP(S) 服务：控制台网页（静态文件）+ WebSocket（`/ws`）。
//!
//! 同一个端口同时支持 HTTP 和 HTTPS：看连接的第一个字节，是 TLS 握手（0x16）就按 HTTPS 处理。
//! 本机用 `http://localhost:端口`（浏览器把 localhost 当作安全页面），其它电脑用 `https://地址:端口`。

use std::future::Future;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use airhand_link::LinkConfig;
use axum::Router;
use axum::extract::{ConnectInfo, Request};
use axum::http::HeaderValue;
use axum::http::header::{
    CACHE_CONTROL, CONTENT_SECURITY_POLICY, CONTENT_TYPE, REFERRER_POLICY,
    X_CONTENT_TYPE_OPTIONS, X_FRAME_OPTIONS,
};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use hyper::body::Incoming;
use hyper_util::rt::{TokioIo, TokioTimer};
use hyper_util::service::TowerToHyperService;
use sha2::{Digest, Sha256};
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::net::{TcpListener, TcpStream};
use tokio_rustls::TlsAcceptor;
use tower::ServiceExt;
use tower_http::services::ServeDir;
use tracing::{debug, warn};

use crate::auth::{self, Auth};
use crate::console;

pub struct App {
    pub link: Arc<LinkConfig>,
    pub auth: Option<Auth>,
    /// 网页控制台的身份（端到端加密，见 [`crate::identity`]）：所有标签页共用，配对过的电脑靠它认出这个控制台
    pub identity: airhand_link::secure::Identity,
}

/// 连接信息（放在请求的 extensions 里）
#[derive(Debug, Clone, Copy)]
pub struct Conn {
    /// 是否是 HTTPS
    pub tls: bool,
}

/// 与桌面版（`client/src-tauri/tauri.conf.json`）相同的内容安全策略；`connect-src 'self'` 包括同源的 WebSocket
const CSP: &str = "default-src 'self'; script-src 'self'; style-src 'self' 'unsafe-inline'; img-src 'self' data: blob:; font-src 'self' data:; worker-src 'self' blob:; connect-src 'self'; frame-ancestors 'none'; base-uri 'none'; form-action 'none'";

const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);

struct IndexState {
    index_path: PathBuf,
    fallback_build_id: String,
    fallback_html: Vec<u8>,
}

impl IndexState {
    fn from_root(root: &Path) -> Self {
        let index_path = root.join("index.html");
        match std::fs::read(&index_path) {
            Ok(raw) => {
                let build_id = compute_web_build_id(&raw);
                let html = inject_build_id_meta(raw, &build_id);
                Self {
                    index_path,
                    fallback_build_id: build_id,
                    fallback_html: html,
                }
            }
            Err(_) => {
                let build_id = compute_web_build_id(env!("CARGO_PKG_VERSION").as_bytes());
                Self {
                    index_path,
                    fallback_build_id: build_id,
                    fallback_html: Vec::new(),
                }
            }
        }
    }

    async fn load_live(&self) -> (String, Vec<u8>) {
        match tokio::fs::read(&self.index_path).await {
            Ok(raw) => {
                let build_id = compute_web_build_id(&raw);
                let html = inject_build_id_meta(raw, &build_id);
                (build_id, html)
            }
            Err(_) => (self.fallback_build_id.clone(), self.fallback_html.clone()),
        }
    }
}

fn compute_web_build_id(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    digest[..8].iter().map(|b| format!("{b:02x}")).collect()
}

fn inject_build_id_meta(bytes: Vec<u8>, build_id: &str) -> Vec<u8> {
    if build_id.is_empty() || !build_id.bytes().all(|b| b.is_ascii_hexdigit()) {
        return bytes;
    }
    match String::from_utf8(bytes) {
        Ok(html) => {
            if html.contains(r#"name="airhand-build-id""#) {
                return html.into_bytes();
            }
            if let Some(pos) = html.find("</head>") {
                let tag = format!(r#"<meta name="airhand-build-id" content="{build_id}" />"#);
                let mut out = String::with_capacity(html.len() + tag.len() + 1);
                out.push_str(&html[..pos]);
                out.push_str(&tag);
                out.push('\n');
                out.push_str(&html[pos..]);
                return out.into_bytes();
            }
            html.into_bytes()
        }
        Err(e) => e.into_bytes(),
    }
}

async fn serve_index(index: Arc<IndexState>) -> Response {
    let (_, html) = index.load_live().await;
    (
        [
            (
                CONTENT_TYPE,
                HeaderValue::from_static("text/html; charset=utf-8"),
            ),
            (
                CACHE_CONTROL,
                HeaderValue::from_static("no-store, no-cache, must-revalidate"),
            ),
        ],
        html,
    )
        .into_response()
}

async fn web_build(index: Arc<IndexState>) -> Response {
    let (build_id, _) = index.load_live().await;
    let body = serde_json::json!({ "buildId": build_id }).to_string();
    (
        [
            (
                CONTENT_TYPE,
                HeaderValue::from_static("application/json; charset=utf-8"),
            ),
            (CACHE_CONTROL, HeaderValue::from_static("no-store")),
        ],
        body,
    )
        .into_response()
}

pub fn router(app: Arc<App>, root: &Path) -> Router {
    let index = Arc::new(IndexState::from_root(root));
    let idx_root = index.clone();
    let idx_html = index.clone();
    let idx_build = index;
    Router::new()
        .route("/", get(move || serve_index(idx_root.clone())))
        .route("/index.html", get(move || serve_index(idx_html.clone())))
        .route("/api/web-build", get(move || web_build(idx_build.clone())))
        .route("/ws", get(console::upgrade))
        .fallback_service(ServeDir::new(root))
        .layer(middleware::from_fn_with_state(app.clone(), auth::check))
        .layer(middleware::from_fn(headers))
        .with_state(app)
}

async fn headers(req: Request, next: Next) -> Response {
    // Vite 输出的 assets/ 与 fonts/ 带内容哈希或长效缓存；HTML 强制 no-store 防止升级后陈旧入口页残留
    let path = req.uri().path();
    let immutable = path.contains("/assets/") || path.contains("/fonts/");
    let is_web_build = path == "/api/web-build";
    let is_html_path = path == "/" || path.ends_with(".html");
    let mut res = next.run(req).await;
    let h = res.headers_mut();
    let is_html_ct = h
        .get(CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|ct| ct.starts_with("text/html"));
    h.insert(CONTENT_SECURITY_POLICY, HeaderValue::from_static(CSP));
    h.insert(X_CONTENT_TYPE_OPTIONS, HeaderValue::from_static("nosniff"));
    h.insert(REFERRER_POLICY, HeaderValue::from_static("no-referrer"));
    h.insert(X_FRAME_OPTIONS, HeaderValue::from_static("DENY"));
    if !h.contains_key(CACHE_CONTROL) {
        h.insert(
            CACHE_CONTROL,
            HeaderValue::from_static(if is_web_build {
                "no-store"
            } else if immutable {
                "public, max-age=31536000, immutable"
            } else if is_html_path || is_html_ct {
                "no-store, no-cache, must-revalidate"
            } else {
                "no-cache"
            }),
        );
    }
    res
}

pub async fn serve(
    listener: TcpListener,
    router: Router,
    tls: TlsAcceptor,
    shutdown: impl Future<Output = ()>,
) {
    tokio::pin!(shutdown);
    loop {
        let (tcp, peer) = tokio::select! {
            r = listener.accept() => match r {
                Ok(c) => c,
                Err(e) => {
                    // 例如文件描述符用完了：稍等再试，不要空转
                    warn!("accepting a connection failed: {e}");
                    tokio::time::sleep(Duration::from_millis(100)).await;
                    continue;
                }
            },
            _ = &mut shutdown => return,
        };
        tokio::spawn(connection(tcp, peer, router.clone(), tls.clone()));
    }
}

async fn connection(tcp: TcpStream, peer: SocketAddr, router: Router, tls: TlsAcceptor) {
    // 输入事件、画面确认都是小消息，不能被 Nagle 算法攒着
    let _ = tcp.set_nodelay(true);
    let mut first = [0u8; 1];
    match tokio::time::timeout(HANDSHAKE_TIMEOUT, tcp.peek(&mut first)).await {
        Ok(Ok(1..)) => {}
        _ => return,
    }
    if first[0] == 0x16 {
        match tokio::time::timeout(HANDSHAKE_TIMEOUT, tls.accept(tcp)).await {
            Ok(Ok(stream)) => http1(stream, peer, true, router).await,
            // 多半是浏览器还不信任自签名证书，用户确认之后会重新连接
            Ok(Err(e)) => debug!(%peer, "TLS handshake failed: {e}"),
            Err(_) => debug!(%peer, "TLS handshake timed out"),
        }
    } else {
        http1(tcp, peer, false, router).await;
    }
}

async fn http1<I>(io: I, peer: SocketAddr, tls: bool, router: Router)
where
    I: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    let service = router.map_request(move |mut req: Request<Incoming>| {
        req.extensions_mut().insert(ConnectInfo(peer));
        req.extensions_mut().insert(Conn { tls });
        req
    });
    let conn = hyper::server::conn::http1::Builder::new()
        .timer(TokioTimer::new())
        .header_read_timeout(Duration::from_secs(30))
        .serve_connection(TokioIo::new(io), TowerToHyperService::new(service))
        .with_upgrades();
    if let Err(e) = conn.await {
        debug!(%peer, "HTTP connection ended: {e}");
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::{Body, to_bytes};

    #[tokio::test]
    async fn injects_build_id_meta_and_exposes_web_build_with_no_store_headers() {
        let dir = std::env::temp_dir().join(format!(
            "airhand-web-http-test-{:016x}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos() as u64
        ));
        std::fs::create_dir_all(dir.join("assets")).unwrap();
        let raw_html = b"<!doctype html><html><head><title>Airhand</title></head><body><script src=\"/assets/index-v1.js\"></script></body></html>";
        std::fs::write(dir.join("index.html"), raw_html).unwrap();
        std::fs::write(dir.join("assets/index-v1.js"), b"console.log(1);").unwrap();

        let expected_id = compute_web_build_id(raw_html);
        assert_eq!(expected_id.len(), 16);

        let app = Arc::new(App {
            link: Arc::new(
                LinkConfig::new("127.0.0.1:4433", "", "Airhand Web", "test").unwrap(),
            ),
            auth: None,
            identity: airhand_link::secure::Identity::generate(),
        });
        let r = router(app, &dir);

        let res_html = r
            .clone()
            .oneshot(Request::builder().uri("/").body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(res_html.status(), 200);
        assert_eq!(
            res_html.headers().get(CACHE_CONTROL).unwrap(),
            "no-store, no-cache, must-revalidate"
        );
        let html_body = String::from_utf8(
            to_bytes(res_html.into_body(), 64 * 1024)
                .await
                .unwrap()
                .to_vec(),
        )
        .unwrap();
        assert!(html_body.contains(&format!(
            r#"<meta name="airhand-build-id" content="{expected_id}" />"#
        )));
        assert!(!html_body.contains("airhand-ipad-display"));

        let res_build = r
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/api/web-build")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(res_build.status(), 200);
        assert_eq!(res_build.headers().get(CACHE_CONTROL).unwrap(), "no-store");
        let build_json: serde_json::Value = serde_json::from_slice(
            &to_bytes(res_build.into_body(), 4096).await.unwrap(),
        )
        .unwrap();
        assert_eq!(build_json["buildId"], expected_id);

        let res_js = r
            .oneshot(
                Request::builder()
                    .uri("/assets/index-v1.js")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(res_js.status(), 200);
        assert_eq!(
            res_js.headers().get(CACHE_CONTROL).unwrap(),
            "public, max-age=31536000, immutable"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }
}
