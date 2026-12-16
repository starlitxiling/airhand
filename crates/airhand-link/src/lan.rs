//! Relay-optional LAN direct transport (`LanHub` on host + `lan::connect` on controller).
//!
//! Security model (Carbon C1):
//! * Transport: ephemeral TLS 1.3 QUIC with dedicated ALPN (`LAN_ALPN`), decoupled from the
//!   relay connection and reconnect loop so LAN direct works even when the Relay is offline.
//! * Bootstrap: controller opens one bidirectional stream, sends `[len: u16 BE][HandshakeInit]`;
//!   `LanHub` pre-validates `init.pattern == Pattern::Known` (rejecting unauthenticated TOFU or
//!   pairing attempts on LAN), allocates a disjoint session ID (`>= LAN_SESSION_ID_BASE`), and
//!   replies `[0u8][session_id: u64 BE]`.
//! * Authentication & E2EE: delegates straight into existing `Noise_IK` (`HostStreams::accept` +
//!   `establish_with_paths(..., Paths::new_direct(conn))`), requiring both the controller's pinned
//!   `host_key` and the host's `Gate::is_known(&controller_key)`.

use std::future::Future;
use std::net::{Ipv4Addr, Ipv6Addr, SocketAddr};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::time::Duration;

use airhand_proto::framing;
use airhand_proto::handshake::{HandshakeInit, MAX_MSG, Pattern};
use airhand_proto::session::ByeReason;
use airhand_proto::signal::Peer;
use anyhow::{Context, Result, anyhow, bail};
use quinn::{Connection, Endpoint};
use tokio::sync::watch;
use tokio::task::JoinSet;
use tracing::{debug, info, warn};

use crate::controller::{Established, establish_with_paths};
use crate::direct::tls::{Cert, SERVER_NAME, lan_client_config, lan_server_config};
use crate::host::Incoming;
use crate::lan_discovery::LanAdvertiser;
use crate::lanes::Router;
use crate::paths::Paths;
use crate::secure::Initiator;
use crate::tasks::OwnedTask;

/// Disjoint session ID namespace for LAN direct sessions so they never collide with
/// Relay-assigned session IDs (`1, 2, 3...`) in `DesktopGate` or tray status.
pub(crate) const LAN_SESSION_ID_BASE: u64 = 1u64 << 62;

/// Maximum concurrent LAN direct connections accepted by `LanHub`.
const MAX_CONCURRENT_LAN_SESSIONS: usize = 16;

/// Timeout for the initial 1-RTT `LanInit` / `LanAccepted` bootstrap exchange.
const BOOTSTRAP_TIMEOUT: Duration = Duration::from_secs(5);

const STATUS_OK: u8 = 0;
const STATUS_REJECTED: u8 = 1;

/// Returns `true` if `session_id` belongs to a direct LAN session (not Relay).
pub fn is_lan_session(session_id: u64) -> bool {
    session_id >= LAN_SESSION_ID_BASE
}

struct ActiveGuard(Arc<AtomicUsize>);
impl Drop for ActiveGuard {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::Relaxed);
    }
}

/// Host-side standalone LAN direct listener + mDNS advertiser.
/// Lives outside `host::run`'s relay reconnect loop so LAN direct remains available offline.
pub struct LanHub {
    #[cfg(test)]
    local_addr: SocketAddr,
    _advertiser: Option<LanAdvertiser>,
    _task: OwnedTask<()>,
}

impl LanHub {
    /// Start listening on an ephemeral UDP port and advertise via privacy mDNS.
    pub fn start<S, F>(
        host_pubkey: [u8; 32],
        kick: watch::Receiver<ByeReason>,
        on_ended: Arc<dyn Fn(u64) + Send + Sync>,
        session: S,
    ) -> Result<Self>
    where
        S: Fn(Incoming) -> F + Send + Sync + 'static,
        F: Future<Output = ()> + Send + 'static,
    {
        Self::start_inner(host_pubkey, kick, on_ended, session, true)
    }

    /// Start listening without broadcasting mDNS (used by deterministic loopback tests).
    #[cfg(test)]
    pub(crate) fn start_without_mdns<S, F>(
        host_pubkey: [u8; 32],
        kick: watch::Receiver<ByeReason>,
        on_ended: Arc<dyn Fn(u64) + Send + Sync>,
        session: S,
    ) -> Result<Self>
    where
        S: Fn(Incoming) -> F + Send + Sync + 'static,
        F: Future<Output = ()> + Send + 'static,
    {
        Self::start_inner(host_pubkey, kick, on_ended, session, false)
    }

    fn start_inner<S, F>(
        host_pubkey: [u8; 32],
        kick: watch::Receiver<ByeReason>,
        on_ended: Arc<dyn Fn(u64) + Send + Sync>,
        session: S,
        advertise: bool,
    ) -> Result<Self>
    where
        S: Fn(Incoming) -> F + Send + Sync + 'static,
        F: Future<Output = ()> + Send + 'static,
    {
        let cert = Cert::generate()?;
        let server_cfg = lan_server_config(&cert)?;
        // Prefer dual-stack IPv6+IPv4 socket (matching direct/socket.rs); fallback to IPv4-only.
        let socket = crate::udp::bind(SocketAddr::from((Ipv6Addr::UNSPECIFIED, 0)), true)
            .or_else(|_| crate::udp::bind(SocketAddr::from((Ipv4Addr::UNSPECIFIED, 0)), false))
            .context("can't bind LAN direct UDP socket")?;
        let endpoint = Endpoint::new(
            quinn::EndpointConfig::default(),
            Some(server_cfg),
            socket,
            Arc::new(quinn::TokioRuntime),
        )
        .context("can't create LAN direct QUIC endpoint")?;
        let local_addr = endpoint.local_addr()?;
        let dual_stack = local_addr.is_ipv6();
        let advertiser = if advertise {
            LanAdvertiser::start(host_pubkey, local_addr.port(), dual_stack)
        } else {
            None
        };

        let next_id = Arc::new(AtomicU64::new(LAN_SESSION_ID_BASE + 1));
        let active = Arc::new(AtomicUsize::new(0));
        let session = Arc::new(session);

        let task = tokio::spawn(async move {
            let mut running: JoinSet<()> = JoinSet::new();
            loop {
                tokio::select! {
                    Some(_) = running.join_next(), if !running.is_empty() => {}
                    incoming = endpoint.accept() => {
                        let Some(connecting) = incoming else {
                            break;
                        };
                        if active.load(Ordering::Relaxed) >= MAX_CONCURRENT_LAN_SESSIONS {
                            warn!("LAN direct connection limit reached; rejecting");
                            connecting.refuse();
                            continue;
                        }
                        let guard = ActiveGuard(active.clone());
                        active.fetch_add(1, Ordering::Relaxed);
                        let next_id = next_id.clone();
                        // Mark the cloned watch receiver unchanged so prior KickAll/NewCode
                        // signals do not poison newly accepted LAN sessions.
                        let mut session_kick = kick.clone();
                        session_kick.mark_unchanged();
                        let on_ended = on_ended.clone();
                        let session = session.clone();
                        running.spawn(async move {
                            let _guard = guard;
                            if let Err(e) = handle_lan_conn(connecting, &next_id, session_kick, on_ended, &*session).await {
                                debug!("LAN direct peer finished/rejected: {e:#}");
                            }
                        });
                    }
                }
            }
        });

        info!(port = local_addr.port(), dual_stack, "LAN direct hub listening");
        Ok(Self {
            #[cfg(test)]
            local_addr,
            _advertiser: advertiser,
            _task: OwnedTask(task),
        })
    }

    #[cfg(test)]
    pub(crate) fn local_addr(&self) -> SocketAddr {
        self.local_addr
    }
}

async fn handle_lan_conn<S, F>(
    connecting: quinn::Incoming,
    next_id: &AtomicU64,
    kick: watch::Receiver<ByeReason>,
    on_ended: Arc<dyn Fn(u64) + Send + Sync>,
    session: &S,
) -> Result<()>
where
    S: Fn(Incoming) -> F,
    F: Future<Output = ()> + Send + 'static,
{
    let conn = tokio::time::timeout(BOOTSTRAP_TIMEOUT, connecting)
        .await
        .map_err(|_| anyhow!("LAN QUIC handshake timed out"))??;
    let remote_ip = conn.remote_address().ip().to_canonical();

    let (mut send, mut recv) = tokio::time::timeout(BOOTSTRAP_TIMEOUT, conn.accept_bi())
        .await
        .map_err(|_| anyhow!("LAN init stream timed out"))??;

    let mut len_buf = [0u8; 2];
    tokio::time::timeout(BOOTSTRAP_TIMEOUT, recv.read_exact(&mut len_buf))
        .await
        .map_err(|_| anyhow!("LAN init length timed out"))??;
    let len = u16::from_be_bytes(len_buf) as usize;
    if len == 0 || len > MAX_MSG {
        let _ = send_bootstrap_reply(&mut send, STATUS_REJECTED, 0).await;
        conn.close(1u32.into(), b"bad lan init length");
        bail!("invalid LAN init length: {len}");
    }
    let mut init = vec![0u8; len];
    tokio::time::timeout(BOOTSTRAP_TIMEOUT, recv.read_exact(&mut init))
        .await
        .map_err(|_| anyhow!("LAN init payload timed out"))??;

    // Pre-gate: LAN direct strictly requires Pattern::Known (Noise_IK for already-paired peers).
    let parsed = match framing::decode_known::<HandshakeInit>(&init) {
        Ok(h) if h.pattern == Pattern::Known => h,
        _ => {
            let _ = send_bootstrap_reply(&mut send, STATUS_REJECTED, 0).await;
            conn.close(2u32.into(), b"paired noise_ik required");
            bail!("rejected non-paired LAN handshake from {remote_ip}");
        }
    };
    let _ = parsed;

    let session_id = next_id.fetch_add(1, Ordering::Relaxed);
    let (router, _router_task) = Router::start(&conn);
    send_bootstrap_reply(&mut send, STATUS_OK, session_id).await?;

    info!(session_id, ip = %remote_ip, "accepting LAN direct Noise_IK session");
    session(Incoming {
        conn: conn.clone(),
        router,
        session_id,
        init,
        code: 0,
        peer: Peer {
            name: String::new(),
            ip: remote_ip,
        },
        kick,
        direct: None,
        file_limit: None,
        primary_is_direct: true,
    })
    .await;
    on_ended(session_id);
    // Allow the controller to receive any final HandshakeReply / Bye frame before closing QUIC.
    let _ = tokio::time::timeout(Duration::from_millis(250), conn.closed()).await;
    conn.close(0u32.into(), b"session ended");
    Ok(())
}

async fn send_bootstrap_reply(
    send: &mut quinn::SendStream,
    status: u8,
    session_id: u64,
) -> Result<()> {
    let mut reply = [0u8; 9];
    reply[0] = status;
    reply[1..9].copy_from_slice(&session_id.to_be_bytes());
    send.write_all(&reply).await?;
    send.finish()?;
    Ok(())
}

/// Established controller-side LAN direct session resources.
/// `_endpoint` and `_router` MUST be kept alive for the lifetime of the session.
pub(crate) struct LanConnection {
    pub(crate) established: Established,
    pub(crate) session_id: u64,
    pub(crate) remote_addr: SocketAddr,
    pub(crate) _endpoint: Endpoint,
    pub(crate) _router: OwnedTask<()>,
}

/// Attempt a direct LAN QUIC + `Noise_IK` connection to candidate `addrs` within `timeout`.
/// Tries up to 6 candidates with 50ms Happy-Eyeballs staggering and returns the first established
/// `Connection`, then completes the `Noise_IK` handshake over `Paths::new_direct(conn)`.
pub(crate) async fn connect(
    addrs: &[SocketAddr],
    initiator: Initiator,
    init: Vec<u8>,
    timeout: Duration,
) -> Result<LanConnection> {
    if addrs.is_empty() {
        bail!("no LAN candidate addresses");
    }
    if init.is_empty() || init.len() > MAX_MSG {
        bail!("invalid LAN handshake init size");
    }
    let client_cfg = lan_client_config()?;
    let (conn, endpoint, remote_addr) = tokio::time::timeout(
        timeout,
        race_quic_connect(addrs, client_cfg),
    )
    .await
    .map_err(|_| anyhow!("LAN direct QUIC connect timed out"))??;

    let session_id = tokio::time::timeout(timeout, lan_bootstrap(&conn, &init))
        .await
        .map_err(|_| anyhow!("LAN bootstrap timed out"))??;

    let (router, router_task) = Router::start(&conn);
    let paths = Paths::new_direct(conn.clone());
    let established = tokio::time::timeout(
        timeout.max(Duration::from_secs(3)),
        establish_with_paths(&router, &conn, session_id, initiator, paths),
    )
    .await
    .map_err(|_| anyhow!("LAN Noise_IK handshake timed out"))??;

    Ok(LanConnection {
        established,
        session_id,
        remote_addr,
        _endpoint: endpoint,
        _router: router_task,
    })
}

async fn race_quic_connect(
    addrs: &[SocketAddr],
    client_cfg: quinn::ClientConfig,
) -> Result<(Connection, Endpoint, SocketAddr)> {
    let mut set: JoinSet<Result<(Connection, Endpoint, SocketAddr)>> = JoinSet::new();
    for (idx, &addr) in addrs.iter().take(6).enumerate() {
        let cfg = client_cfg.clone();
        set.spawn(async move {
            if idx > 0 {
                tokio::time::sleep(Duration::from_millis(50 * idx as u64)).await;
            }
            let bind_addr: SocketAddr = if addr.is_ipv4() {
                (Ipv4Addr::UNSPECIFIED, 0).into()
            } else {
                (std::net::Ipv6Addr::UNSPECIFIED, 0).into()
            };
            let socket = crate::udp::bind(bind_addr, false)?;
            let mut ep = Endpoint::new(
                quinn::EndpointConfig::default(),
                None,
                socket,
                Arc::new(quinn::TokioRuntime),
            )?;
            ep.set_default_client_config(cfg);
            let conn = ep.connect(addr, SERVER_NAME)?.await?;
            Ok((conn, ep, addr))
        });
    }
    let mut last_err = anyhow!("all LAN direct attempts failed");
    while let Some(res) = set.join_next().await {
        match res {
            Ok(Ok(win)) => {
                set.abort_all();
                return Ok(win);
            }
            Ok(Err(e)) => last_err = e,
            Err(e) => last_err = anyhow!("LAN connect task failed: {e}"),
        }
    }
    Err(last_err)
}

async fn lan_bootstrap(conn: &Connection, init: &[u8]) -> Result<u64> {
    let (mut send, mut recv) = conn.open_bi().await?;
    let len = u16::try_from(init.len()).context("init too large")?;
    send.write_all(&len.to_be_bytes()).await?;
    send.write_all(init).await?;
    send.finish()?;

    let mut reply = [0u8; 9];
    recv.read_exact(&mut reply).await?;
    if reply[0] != STATUS_OK {
        bail!("LAN host rejected bootstrap (status={})", reply[0]);
    }
    let sid = u64::from_be_bytes(reply[1..9].try_into().unwrap());
    if !is_lan_session(sid) {
        bail!("LAN host returned invalid session id {sid}");
    }
    Ok(sid)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::host::{Gate, HostStreams};
    use crate::secure::{Identity, InitiatorParams, PairingAttempt, controller_intro, initiate};
    use airhand_proto::handshake::PublicKey;
    use airhand_proto::session::{HostMsg, QualitySettings};

    struct PairedOnlyGate {
        identity: Identity,
        allowed: PublicKey,
    }

    impl Gate for PairedOnlyGate {
        fn identity(&self) -> Identity {
            self.identity.clone()
        }
        fn begin_pairing(&self) -> Option<Box<dyn PairingAttempt + '_>> {
            None
        }
        fn is_known(&self, key: &PublicKey) -> bool {
            key == &self.allowed
        }
    }

    #[tokio::test]
    async fn lan_direct_connects_paired_peer_without_relay() {
        let host_id = Identity::generate();
        let ctrl_id = Identity::generate();
        let gate = Arc::new(PairedOnlyGate {
            identity: host_id.clone(),
            allowed: *ctrl_id.public(),
        });
        let (_kick_tx, kick_rx) = watch::channel(ByeReason::Kicked);
        let (done_tx, mut done_rx) = tokio::sync::mpsc::channel::<u64>(2);
        let gate_srv = gate.clone();

        let hub = LanHub::start_without_mdns(
            *host_id.public(),
            kick_rx,
            Arc::new(move |sid| {
                let _ = done_tx.try_send(sid);
            }),
            move |inc| {
                let gate = gate_srv.clone();
                async move {
                    assert!(inc.primary_is_direct);
                    assert!(is_lan_session(inc.session_id));
                    let (mut streams, admitted) = HostStreams::open(&inc, 2, 2, &*gate)
                        .await
                        .expect("paired LAN peer should be admitted");
                    assert_eq!(admitted.name, "LAN-Controller");
                    // Wait for controller confirm then send a HostMsg::Bye to close cleanly.
                    streams.incoming.confirmation().await.expect("confirm");
                    let _ = streams.out.send(&HostMsg::Bye(ByeReason::Kicked));
                    let _ = streams.close(inc.session_id, Ok(())).await;
                }
            },
        )
        .expect("start LanHub");

        let addr = SocketAddr::from((Ipv4Addr::LOCALHOST, hub.local_addr().port()));
        let intro = controller_intro("LAN-Controller", "macOS", QualitySettings::default(), false, vec![]);
        let (initiator, init) = initiate(InitiatorParams {
            code: 0,
            me: &ctrl_id,
            host_key: Some(*host_id.public()),
            pairing: None,
            intro: &intro,
        })
        .unwrap();

        let mut lan = connect(&[addr], initiator, init, Duration::from_secs(3))
            .await
            .expect("LAN connect must succeed without relay");
        assert!(is_lan_session(lan.session_id));
        assert!(lan.established.paths.is_primary_direct());
        assert!(lan.established.paths.is_media_direct());
        assert_eq!(lan.established.peer, *host_id.public());

        // Receive encrypted Bye over the direct QUIC primary connection.
        let msg = lan.established.receiver.recv().await.expect("recv");
        assert!(matches!(
            msg,
            crate::controller::FromHost::Control(HostMsg::Bye(ByeReason::Kicked))
        ));
        drop(lan);
        let ended_sid = tokio::time::timeout(Duration::from_secs(2), done_rx.recv())
            .await
            .expect("on_ended timeout")
            .expect("on_ended sid");
        assert!(is_lan_session(ended_sid));
    }

    #[tokio::test]
    async fn lan_direct_rejects_unknown_key_and_unpaired_patterns() {
        let host_id = Identity::generate();
        let allowed_ctrl = Identity::generate();
        let rogue_ctrl = Identity::generate();
        let gate = Arc::new(PairedOnlyGate {
            identity: host_id.clone(),
            allowed: *allowed_ctrl.public(),
        });
        let (_kick_tx, kick_rx) = watch::channel(ByeReason::Kicked);
        let gate_srv = gate.clone();

        let hub = LanHub::start_without_mdns(
            *host_id.public(),
            kick_rx,
            Arc::new(|_| {}),
            move |inc| {
                let gate = gate_srv.clone();
                async move {
                    let _ = HostStreams::open(&inc, 2, 2, &*gate).await;
                }
            },
        )
        .unwrap();

        let addr = SocketAddr::from((Ipv4Addr::LOCALHOST, hub.local_addr().port()));
        let intro = controller_intro("Rogue", "macOS", QualitySettings::default(), false, vec![]);

        // 1. Rogue controller with Pattern::Known (knows host pubkey, but not in host's Gate::is_known)
        let (init_rogue, bytes_rogue) = initiate(InitiatorParams {
            code: 0,
            me: &rogue_ctrl,
            host_key: Some(*host_id.public()),
            pairing: None,
            intro: &intro,
        })
        .unwrap();
        let err = connect(&[addr], init_rogue, bytes_rogue, Duration::from_secs(3))
            .await
            .err()
            .expect("unknown controller must be rejected");
        assert_eq!(
            err.downcast_ref::<crate::Problem>(),
            Some(&crate::Problem::PairingRequired)
        );

        // 2. Pattern::First (host_key = None) must be rejected at LanHub bootstrap pre-gate
        let (init_first, bytes_first) = initiate(InitiatorParams {
            code: 123456,
            me: &rogue_ctrl,
            host_key: None,
            pairing: None,
            intro: &intro,
        })
        .unwrap();
        assert!(
            connect(&[addr], init_first, bytes_first, Duration::from_secs(3))
                .await
                .is_err(),
            "Pattern::First must be rejected by LanHub pre-gate"
        );
    }

    #[tokio::test]
    async fn lan_direct_accepts_new_session_after_kick_all() {
        let host_id = Identity::generate();
        let ctrl_id = Identity::generate();
        let gate = Arc::new(PairedOnlyGate {
            identity: host_id.clone(),
            allowed: *ctrl_id.public(),
        });
        let (kick_tx, kick_rx) = watch::channel(ByeReason::Kicked);
        // Simulate a prior KickAll before a new LAN peer connects.
        kick_tx.send(ByeReason::Kicked).unwrap();

        let gate_srv = gate.clone();
        let hub = LanHub::start_without_mdns(
            *host_id.public(),
            kick_rx,
            Arc::new(|_| {}),
            move |inc| {
                let gate = gate_srv.clone();
                async move {
                    // The cloned watch receiver for this newly accepted session must NOT
                    // treat the historical KickAll as a fresh kick!
                    assert!(
                        !inc.kick.has_changed().unwrap_or(true),
                        "historical kick must not poison newly accepted LAN session"
                    );
                    let (mut streams, _) = HostStreams::open(&inc, 2, 2, &*gate)
                        .await
                        .expect("paired LAN peer should be admitted after prior kick");
                    streams.incoming.confirmation().await.expect("confirm");
                    let _ = streams.out.send(&HostMsg::Bye(ByeReason::Kicked));
                    let _ = streams.close(inc.session_id, Ok(())).await;
                }
            },
        )
        .unwrap();

        let addr = SocketAddr::from((Ipv4Addr::LOCALHOST, hub.local_addr().port()));
        let intro = controller_intro("PostKick", "macOS", QualitySettings::default(), false, vec![]);
        let (initiator, init) = initiate(InitiatorParams {
            code: 0,
            me: &ctrl_id,
            host_key: Some(*host_id.public()),
            pairing: None,
            intro: &intro,
        })
        .unwrap();
        let mut lan = connect(&[addr], initiator, init, Duration::from_secs(3))
            .await
            .expect("LAN connect after prior KickAll must succeed");
        let msg = lan.established.receiver.recv().await.expect("recv");
        assert!(matches!(
            msg,
            crate::controller::FromHost::Control(HostMsg::Bye(ByeReason::Kicked))
        ));
    }
}
