//! 被控端的直连（见 [`super`] 的模块说明）。
//!
//! * [`DirectHub`]：被控端和服务器的一条连接上一个。在连中转的 endpoint 上接受控制端连过来的直连，按控制端证书的指纹
//!   交给那个会话（有会话在发候选地址时才接受：被控端不是一台随便能连的服务器）；
//! * [`run`]：每个会话一个任务。会话开始之后发一轮候选地址（[`HostMsg::Direct`]，带着本端证书的指纹），等控制端回答
//!   （带着它的指纹）、打洞、等它连过来（它可能从好几个地址都连上了：用它开了流的那一条，见 [`chosen`]）；
//!   通了之后接到会话的 [`Paths`] 上，每 [`PROBE_EVERY`] 在两条路上各探测一次（`HostDatagram::Probe`），
//!   按 [`Selector`] 换路；断了过一会儿再来一轮。

use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, SystemTime};

use airhand_proto::SessionLane;
use airhand_proto::session::{DirectOffer, HostDatagram, HostMsg};
use anyhow::{Context, Result};
use quinn::{Connection, Endpoint, RecvStream};
use tokio::sync::{Notify, Semaphore, mpsc};
use tokio::task::JoinSet;
use tokio::time::Instant;
use tracing::{debug, info, warn};

use super::select::{Selector, Switch};
use super::tls::{self, Cert};
use super::{Punch, Via, candidates, canonical, route_ip, usable};
use crate::clock::now_us;
use crate::host::{Acks, Outbox, Request};
use crate::lanes::{Feed, accept_direct, open_lane};
use crate::paths::{DatagramSender, Paths};
use crate::tasks::OwnedTask;

/// 同时最多这么多条还没交给会话的直连（握手中、等控制端的回答到）
const MAX_ARRIVING: usize = 8;
/// 发了候选地址之后最多等控制端的回答这么久
const ANSWER_TIMEOUT: Duration = Duration::from_secs(10);
/// 收到控制端的回答之后最多等它连过来这么久；连过来的连接最多等它的回答这么久（回答和连接谁先到都可能）
const CONNECT_TIMEOUT: Duration = Duration::from_secs(8);
/// 打洞包每隔这么久发一轮，发这么多轮（之后控制端还在重发 QUIC 的握手包，NAT 上的映射也还在）
const PUNCH_EVERY: Duration = Duration::from_millis(100);
const PUNCHES: usize = 30;
/// 直连断了之后过这么久再来一轮
pub const RETRY_AFTER_LOSS: Duration = Duration::from_secs(2);
/// 打不通（例如对称 NAT）后的周期指数退避序列：10s → 30s → 60s → 120s 封顶。
/// 绝不在会话生命期内永久放弃；网络路径或候选地址变化时重置回快速重试。
pub const RETRY_AFTER_FAILURE: [Duration; 4] = [
    Duration::from_secs(10),
    Duration::from_secs(30),
    Duration::from_secs(60),
    Duration::from_secs(120),
];
/// 长等待期间每隔这么久检查一次本地出口路由与系统休眠跃迁，Wi-Fi 漫游或开盖唤醒后无需死等满 120 秒
const RETRY_WAKE_SLICE: Duration = Duration::from_secs(15);
const SLEEP_JUMP_THRESHOLD: Duration = Duration::from_secs(5);

/// 纯状态机：被控端直连重试退避调度（与时钟、网络 IO 解耦）。
/// 保证永不永久锁死，并在候选地址变更或显式网络变化信号到达时重置为快速重试。
#[derive(Debug, Default, Clone)]
pub struct RetrySchedule {
    failures: usize,
    last_addrs: Vec<SocketAddr>,
}

impl RetrySchedule {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn failures(&self) -> usize {
        self.failures
    }

    /// 观察本轮候选地址集合；相比上一轮发生变化（如 Wi-Fi 切换、获取新 LAN IP）时重置退避并返回 `true`。
    pub fn observe_addrs(&mut self, addrs: &[SocketAddr]) -> bool {
        let mut normalized: Vec<SocketAddr> = addrs.iter().copied().map(canonical).collect();
        normalized.sort_unstable();
        normalized.dedup();
        if self.last_addrs.is_empty() {
            self.last_addrs = normalized;
            return false;
        }
        if self.last_addrs != normalized {
            self.last_addrs = normalized;
            self.failures = 0;
            return true;
        }
        false
    }

    /// 本轮直连曾成功建立并投入使用：清空连续失败计数，按 [`RETRY_AFTER_LOSS`] 快速重探。
    pub fn on_used(&mut self) -> Duration {
        self.failures = 0;
        RETRY_AFTER_LOSS
    }

    /// 本轮打洞/建连失败：按 [`RETRY_AFTER_FAILURE`] 退避并在 `120s` 封顶，永不返回放弃。
    pub fn on_failure(&mut self) -> Duration {
        let idx = self.failures.min(RETRY_AFTER_FAILURE.len() - 1);
        let wait = RETRY_AFTER_FAILURE[idx];
        self.failures = self.failures.saturating_add(1);
        wait
    }

    /// 检测到网络切换或休眠唤醒：重置退避并返回短防抖间隔。
    pub fn on_network_change(&mut self) -> Duration {
        self.failures = 0;
        RETRY_AFTER_LOSS
    }
}

#[derive(Default)]
struct HubState {
    /// 正在发候选地址的会话有几个：只有这时才接受直连
    offering: usize,
    /// 控制端的证书指纹 → 等它连过来的会话
    expecting: HashMap<[u8; 32], mpsc::Sender<Connection>>,
}

/// 被控端和服务器的一条连接上的直连（见模块说明）
pub struct DirectHub {
    endpoint: Endpoint,
    punch: Punch,
    relay: Connection,
    cert: Cert,
    state: Mutex<HubState>,
    /// 有会话开始等控制端了
    expected: Notify,
}

/// 交给每个会话的直连（[`crate::host::Incoming::direct`]）
#[derive(Clone)]
pub struct HostLink {
    pub hub: Arc<DirectHub>,
    /// 服务器看到的本机地址（`ServerMsg::Incoming::observed`）
    pub observed: SocketAddr,
}

/// 一个会话在发候选地址（[`DirectHub::offering`]），丢掉时不再算
struct Offering(Arc<DirectHub>);

impl Drop for Offering {
    fn drop(&mut self) {
        self.0.state.lock().unwrap().offering -= 1;
    }
}

/// 一个会话在等证书指纹是这个的控制端连过来（[`DirectHub::expect`]），丢掉时不再等
struct Expecting(Arc<DirectHub>, [u8; 32]);

impl Drop for Expecting {
    fn drop(&mut self) {
        self.0.state.lock().unwrap().expecting.remove(&self.1);
    }
}

impl DirectHub {
    /// 在被控端和服务器的连接上开始接受直连（`endpoint`、`punch`、`relay` 是 [`crate::net::Signal`] 里的）。
    /// 返回的任务丢掉时停止
    pub fn start(
        endpoint: &Endpoint,
        punch: &Punch,
        relay: &Connection,
    ) -> Result<(Arc<Self>, OwnedTask<()>)> {
        let cert = Cert::generate()?;
        endpoint.set_server_config(Some(tls::server_config(&cert)?));
        let hub = Arc::new(Self {
            endpoint: endpoint.clone(),
            punch: punch.clone(),
            relay: relay.clone(),
            cert,
            state: Mutex::default(),
            expected: Notify::new(),
        });
        let task = OwnedTask(tokio::spawn(hub.clone().accept()));
        Ok((hub, task))
    }

    fn offering(self: &Arc<Self>) -> Offering {
        self.state.lock().unwrap().offering += 1;
        Offering(self.clone())
    }

    fn expect(self: &Arc<Self>, controller: [u8; 32]) -> (mpsc::Receiver<Connection>, Expecting) {
        let (tx, rx) = mpsc::channel(1);
        self.state.lock().unwrap().expecting.insert(controller, tx);
        self.expected.notify_waiters();
        (rx, Expecting(self.clone(), controller))
    }

    async fn accept(self: Arc<Self>) {
        let arriving = Arc::new(Semaphore::new(MAX_ARRIVING));
        while let Some(incoming) = self.endpoint.accept().await {
            let wanted = self.state.lock().unwrap().offering > 0;
            let permit = arriving.clone().try_acquire_owned();
            let (true, Ok(permit)) = (wanted, permit) else {
                incoming.refuse();
                continue;
            };
            let hub = self.clone();
            tokio::spawn(async move {
                let _permit = permit;
                let from = incoming.remote_address();
                match tokio::time::timeout(CONNECT_TIMEOUT, hub.arrive(incoming)).await {
                    Ok(Ok(())) => {}
                    Ok(Err(e)) => debug!(%from, "refused a direct connection: {e:#}"),
                    Err(_) => debug!(%from, "a direct connection isn't expected by any session"),
                }
            });
        }
    }

    /// 控制端连过来：握手，按它证书的指纹交给在等它的会话（会话可能还没收到它的回答：等一会儿）
    async fn arrive(&self, incoming: quinn::Incoming) -> Result<()> {
        let conn = incoming.accept()?.await?;
        let fp = tls::peer_fingerprint(&conn).context("no client certificate")?;
        loop {
            let expected = self.expected.notified();
            let to = self.state.lock().unwrap().expecting.get(&fp).cloned();
            if let Some(to) = to {
                return to.send(conn).await.ok().context("the session ended");
            }
            expected.await;
        }
    }
}

/// 会话的直连任务要的东西（[`crate::host::HostStreams`] 给）
pub(crate) struct Session {
    pub link: HostLink,
    pub session_id: u64,
    /// 会话的两条路：直连通了接上去、断了拿下来，画面、声音走哪条由这里决定
    pub paths: Paths,
    /// 发探测（控制数据报，每条路各一个）
    pub datagrams: DatagramSender,
    /// 弹回来的探测：从哪条路来、发出的时刻（`ControllerDatagram::Echo`，读任务转过来的）
    pub echoes: mpsc::Receiver<(Via, u64)>,
    /// 直连上来的流、数据报交给会话
    pub feed: Feed,
    /// 发 [`HostMsg::Direct`]
    pub out: Outbox,
    /// 控制端的回答（[`airhand_proto::session::ControllerMsg::Direct`]，读任务转过来的）
    pub answers: mpsc::Receiver<DirectOffer>,
    /// 画面的确认交给谁（平台的，会话开始时才有）：换路时告诉它
    pub acks: Arc<OnceLock<Arc<dyn Acks>>>,
    /// 直连断了要一个关键帧：交给会话
    pub keyframe: mpsc::WeakSender<Request>,
    /// 会话开始了（发了 Hello）才开始：之前不把本机的地址告诉控制端
    pub started: Arc<Notify>,
}

/// 会话的直连任务（见模块说明）。会话结束时被丢掉
pub(crate) async fn run(mut s: Session) {
    s.started.notified().await;
    let mut round = 0;
    let mut retry = RetrySchedule::new();
    let relay_addr = super::canonical(s.link.hub.relay.remote_address());
    loop {
        round += 1;
        let hub = s.link.hub.clone();
        let ours = candidates(&hub.endpoint, &hub.relay, s.link.observed, round).await;
        if retry.observe_addrs(&ours) {
            debug!(
                session_id = s.session_id,
                round, "direct candidate addresses changed, resetting retry backoff"
            );
        }
        debug!(
            session_id = s.session_id,
            round,
            ?ours,
            "offering a direct path"
        );
        // 先开始接受再发：控制端一收到就会连过来
        let offering = hub.offering();
        let offer = DirectOffer {
            round,
            addrs: ours,
            cert: hub.cert.fingerprint,
        };
        if s.out.send(&HostMsg::Direct(offer)).is_err() {
            return;
        }
        let conn = establish(&mut s, round).await;
        drop(offering);
        let used = match conn {
            Some((conn, first)) => {
                info!(
                    session_id = s.session_id,
                    peer = %conn.remote_address(),
                    "direct path established"
                );
                serve(&mut s, conn, first).await
            }
            None => false,
        };
        if used {
            let wait = retry.on_used();
            tokio::time::sleep(wait).await;
            continue;
        }
        // 没连上，或者连上了却用不了：周期退避并在 120s 封顶，永不永久放弃
        let wait = retry.on_failure();
        if retry.failures() == RETRY_AFTER_FAILURE.len() {
            info!(
                session_id = s.session_id,
                backoff_secs = wait.as_secs(),
                "no direct path yet (symmetric NAT or firewall?), retrying periodically on the relay"
            );
        } else {
            debug!(
                session_id = s.session_id,
                round,
                failures = retry.failures(),
                backoff_secs = wait.as_secs(),
                "no direct path this round"
            );
        }
        if sleep_or_network_change(wait, relay_addr).await {
            let debounce = retry.on_network_change();
            debug!(
                session_id = s.session_id,
                "network change or wake detected, resetting direct retry backoff"
            );
            tokio::time::sleep(debounce).await;
        }
    }
}

/// 分片等待直连重试间隔：期间若检测到本地默认出口 IP 变化（Wi-Fi 切换/漫游）或系统休眠时钟跃迁，
/// 立即提前结束等待并返回 `true`，由调用方重置退避重新探测。
async fn sleep_or_network_change(wait: Duration, relay_addr: SocketAddr) -> bool {
    let mut remaining = wait;
    let initial_route = route_ip(relay_addr);
    let mut last_mono = Instant::now();
    let mut last_wall = SystemTime::now();
    while !remaining.is_zero() {
        let slice = remaining.min(RETRY_WAKE_SLICE);
        tokio::time::sleep(slice).await;
        remaining = remaining.saturating_sub(slice);
        let now_mono = Instant::now();
        let now_wall = SystemTime::now();
        let mono_elapsed = now_mono.saturating_duration_since(last_mono);
        let wall_elapsed = now_wall.duration_since(last_wall).ok();
        last_mono = now_mono;
        last_wall = now_wall;
        if crate::net::is_clock_jump(slice, mono_elapsed, wall_elapsed, SLEEP_JUMP_THRESHOLD) {
            return true;
        }
        if !remaining.is_zero() && route_ip(relay_addr) != initial_route {
            return true;
        }
    }
    false
}

/// 等控制端回答这一轮、打洞、等它连过来。返回它用的那条连接和它在上面开的第一条流（见 [`chosen`]）
async fn establish(s: &mut Session, round: u32) -> Option<(Connection, RecvStream)> {
    let answer = tokio::time::timeout(ANSWER_TIMEOUT, async {
        loop {
            let a = s.answers.recv().await?;
            if a.round == round {
                return Some(a);
            }
        }
    })
    .await
    .ok()
    .flatten()?;
    let hub = s.link.hub.clone();
    let (mut arrived, _expecting) = hub.expect(answer.cert);
    let addrs = usable(&answer.addrs, &hub.endpoint);
    debug!(session_id = s.session_id, ?addrs, "punching");
    // 往控制端的地址发打洞包（打开本端 NAT 上的映射，控制端的握手包才进得来），同时等它连过来
    let punch = async {
        for _ in 0..PUNCHES {
            for a in &addrs {
                hub.punch.send(*a);
            }
            tokio::time::sleep(PUNCH_EVERY).await;
        }
        std::future::pending::<()>().await;
    };
    tokio::time::timeout(CONNECT_TIMEOUT, async {
        tokio::select! {
            () = punch => None,
            c = chosen(&mut arrived) => c,
        }
    })
    .await
    .ok()
    .flatten()
}

/// 控制端连过来的直连里它用的那一条，和它在上面开的第一条流。
///
/// 它往本端的每个地址都发起连接，好几个地址通到这里时（同一台电脑的不同地址、局域网的 IPv4 和 IPv6……）会连上好几条。
/// 它用它那边先连上的那条，马上在上面开控制通道，其余的关掉；这边要是也拿先连上的那条，两边的"先"不一定是同一条：
/// 这边用着它已经关掉的那条，它用着这边不要的那条，直连通了却用不上。所以这边等的是第一条开了流的连接。
/// 其余的连接随之丢掉（关掉）。`arrived` 没有连接要来了时返回 `None`
async fn chosen(arrived: &mut mpsc::Receiver<Connection>) -> Option<(Connection, RecvStream)> {
    let mut opened = JoinSet::new();
    loop {
        tokio::select! {
            Some(conn) = arrived.recv() => {
                opened.spawn(async move {
                    let first = conn.accept_uni().await;
                    (conn, first)
                });
            }
            // 只匹配 `Some(_)`：没被选中、被关掉的连接不能让这个分支在这一轮 select 里停用（见 lanes 的 Router::run）
            Some(r) = opened.join_next() => {
                if let Ok((conn, Ok(first))) = r {
                    return Some((conn, first));
                }
            }
            else => return None,
        }
    }
}

/// 直连通着的时候：两条路上探测，按 [`Selector`] 换路，直到直连断了。`first`：控制端在它上面开的第一条流。
/// 本端的通道开不了（直连没用上）时返回 false
async fn serve(s: &mut Session, conn: Connection, first: RecvStream) -> bool {
    let mut tasks = JoinSet::new();
    tasks.spawn(accept_direct(
        conn.clone(),
        s.session_id,
        s.feed.clone(),
        Some(first),
    ));
    match open_lane(&conn, s.session_id, SessionLane::Control).await {
        Ok(send) => {
            tasks.spawn(s.paths.attach(conn.clone(), send));
        }
        Err(e) => {
            warn!(
                session_id = s.session_id,
                "can't open the direct lanes: {e:#}"
            );
            conn.close(0u32.into(), b"lanes");
            return false;
        }
    }
    let started = Instant::now();
    let mut sel = Selector::default();
    // 往这条直连上写画面失败了（之前报告的都是别的直连的）
    let mut broken = s.paths.broken();
    // 首连立刻发出第 1 个探测脉冲，随后按 `sel.next_probe_delay()`（30ms → 250ms）动态调度。
    let next_probe = tokio::time::sleep(Duration::ZERO);
    tokio::pin!(next_probe);
    loop {
        let switch = tokio::select! {
            _ = &mut next_probe => {
                let now = Instant::now();
                let t = now.saturating_duration_since(started);
                // 两条路上各发一个探测，控制端从同一条路弹回来
                let probe = HostDatagram::Probe { t: now_us() };
                s.datagrams.send_on(Via::Relay, &probe);
                s.datagrams.send_on(Via::Direct, &probe);
                let sw = sel.decide(t);
                next_probe.as_mut().reset(now + sel.next_probe_delay(t));
                sw
            }
            e = s.echoes.recv() => {
                let Some((via, ts)) = e else { break };
                let now = Instant::now();
                let t = now.saturating_duration_since(started);
                let rtt = now_us().saturating_sub(ts) as f64 / 1000.0;
                sel.sample(via, rtt, t);
                // 收到第 3 个直连回声立刻决策，无需再白等下一个 tick。
                sel.decide(t)
            }
            r = broken.changed() => {
                if r.is_err() {
                    break;
                }
                let now = Instant::now();
                let t = now.saturating_duration_since(started);
                let sw = sel.broken(t);
                next_probe.as_mut().reset(now + sel.next_probe_delay(t));
                Some(sw)
            }
            e = conn.closed() => {
                info!(session_id = s.session_id, "direct path closed: {e}");
                break;
            }
        };
        if let Some(sw) = switch {
            info!(
                session_id = s.session_id,
                to = ?sw.to,
                lost = sw.lost,
                relay_ms = ?sel.rtt(Via::Relay),
                direct_ms = ?sel.rtt(Via::Direct),
                "video and audio switch paths"
            );
            apply(s, sw);
        }
    }
    if sel.media() == Via::Direct {
        apply(
            s,
            Switch {
                to: Via::Relay,
                lost: true,
            },
        );
    }
    s.paths.detach();
    conn.close(0u32.into(), b"closed");
    true
}

/// 换路：画面、声音的写任务下一帧走新的路，告诉平台的码率控制（新的路时延不一样；断了的话在途的帧不会确认了），
/// 断了的话要一个关键帧（接收端不再等断在直连上的帧）
fn apply(s: &Session, sw: Switch) {
    s.paths.set_media(sw.to);
    if let Some(acks) = s.acks.get() {
        acks.path_changed_via(sw.to, sw.lost);
    }
    if sw.lost
        && let Some(tx) = s.keyframe.upgrade()
    {
        let _ = tx.try_send(Request::Keyframe(None));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tests::quic_pair;

    /// 控制端从两个地址都连上了：先到这边的那条它没选（还没来得及关），它在后到的那条上开了控制通道。
    /// 这边要用后那条，而不是先连上的那条（那样两边用的不是同一条，直连通了却用不上）
    #[tokio::test]
    async fn the_host_uses_the_connection_the_controller_chose() {
        let (_ignored, first) = quic_pair().await;
        let (picked, second) = quic_pair().await;
        let want = second.stable_id();
        let (tx, mut arrived) = mpsc::channel(1);
        tokio::spawn(async move {
            tx.send(first).await.unwrap();
            tx.send(second).await.unwrap();
        });
        let controller = async {
            tokio::time::sleep(Duration::from_millis(50)).await;
            let mut lane = picked.open_uni().await.unwrap();
            lane.write_all(b"lane").await.unwrap();
            lane
        };
        let (got, _lane) = tokio::join!(
            tokio::time::timeout(Duration::from_secs(5), chosen(&mut arrived)),
            controller
        );
        let (conn, mut stream) = got.unwrap().unwrap();
        assert_eq!(conn.stable_id(), want);
        let mut b = [0u8; 4];
        stream.read_exact(&mut b).await.unwrap();
        assert_eq!(&b, b"lane");
    }

    /// 一条连接也没来、也不会再来了：不等
    #[tokio::test]
    async fn no_connection_no_choice() {
        let (tx, mut arrived) = mpsc::channel::<Connection>(1);
        drop(tx);
        assert!(chosen(&mut arrived).await.is_none());
    }
}
