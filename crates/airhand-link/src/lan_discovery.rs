//! Privacy-preserving zero-dependency UDP 5353 mDNS discovery for LAN direct connections.
//!
//! Advertises `_airhand._udp.local.` using a daily-rotating 64-bit truncated SHA-256 tag
//! derived solely from the host's static X25519 public key:
//! `tag = hex(SHA256(b"airhand-lan-v1:" || host_pubkey || day_bucket_be64)[..8])`.
//!
//! No plaintext control code, hostname, OS, or permanent identifier ever crosses the LAN.
//! Already-paired controllers know `host_pubkey` and match against a 3-day window
//! (`day - 1`, `day`, `day + 1`) to survive UTC midnight rollover and clock skew.

use std::collections::{HashMap, HashSet};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, SocketAddrV4};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use sha2::{Digest, Sha256};
use socket2::{Domain, Protocol, Socket, Type};
use tokio::net::UdpSocket;
use tokio::sync::Notify;
use tracing::{debug, warn};

use crate::direct::interfaces::usable_lan_ips;
use crate::tasks::OwnedTask;

const MDNS_ADDR_V4: Ipv4Addr = Ipv4Addr::new(224, 0, 0, 251);
const MDNS_PORT: u16 = 5353;
const SERVICE_LABELS: &[&str] = &["_airhand", "_udp", "local"];
const ANNOUNCE_TTL_SECS: u32 = 120;
const REFRESH_EVERY: Duration = Duration::from_secs(30);
const MIN_REPLY_GAP: Duration = Duration::from_millis(250);
const MAX_DNS_JUMPS: usize = 16;
const MAX_DNS_NAME_LEN: usize = 255;

const TYPE_A: u16 = 1;
const TYPE_PTR: u16 = 12;
const TYPE_TXT: u16 = 16;
const TYPE_AAAA: u16 = 28;
const TYPE_SRV: u16 = 33;
const CLASS_IN: u16 = 1;
const CLASS_IN_FLUSH: u16 = 0x8001;

/// Compute the 16-hex-char rotating LAN discovery tag for a host public key and UTC day bucket.
pub fn lan_tag(host_pubkey: &[u8; 32], day_bucket: u64) -> String {
    let mut hasher = Sha256::new();
    hasher.update(b"airhand-lan-v1:");
    hasher.update(host_pubkey);
    hasher.update(day_bucket.to_be_bytes());
    let digest = hasher.finalize();
    let mut out = String::with_capacity(16);
    for b in &digest[..8] {
        use std::fmt::Write as _;
        let _ = write!(&mut out, "{b:02x}");
    }
    out
}

/// Return the accepted rotating tags around `unix_secs` (`day`, `day - 1`, `day + 1`)
/// so UTC midnight rollover and minor clock skew never break LAN discovery.
pub fn valid_lan_tags(host_pubkey: &[u8; 32], unix_secs: u64) -> [String; 3] {
    let day = unix_secs / 86_400;
    [
        lan_tag(host_pubkey, day),
        lan_tag(host_pubkey, day.saturating_sub(1)),
        lan_tag(host_pubkey, day.saturating_add(1)),
    ]
}

fn unix_secs_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// Parsed Airhand mDNS announcement.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LanAnnouncement {
    pub tag: String,
    pub port: u16,
    pub addrs: Vec<IpAddr>,
    pub ttl: u32,
}

fn push_name(buf: &mut Vec<u8>, labels: &[&str]) {
    for &label in labels {
        let bytes = label.as_bytes();
        debug_assert!(bytes.len() <= 63);
        buf.push(bytes.len() as u8);
        buf.extend_from_slice(bytes);
    }
    buf.push(0);
}

/// Encode a standard mDNS PTR query for `_airhand._udp.local.`.
pub fn encode_query() -> Vec<u8> {
    let mut buf = Vec::with_capacity(48);
    // Header: ID=0, Flags=0 (standard query), QDCOUNT=1, AN/NS/AR=0
    buf.extend_from_slice(&[0, 0, 0, 0, 0, 1, 0, 0, 0, 0, 0, 0]);
    push_name(&mut buf, SERVICE_LABELS);
    buf.extend_from_slice(&TYPE_PTR.to_be_bytes());
    buf.extend_from_slice(&CLASS_IN.to_be_bytes());
    buf
}

/// Encode a standard mDNS unsolicited response announcing `<tag>._airhand._udp.local.` on `port`.
/// Pass `ttl = 0` to emit a standard mDNS goodbye packet on shutdown.
pub fn encode_announcement(tag: &str, port: u16, ips: &[IpAddr], ttl: u32) -> Vec<u8> {
    let mut valid_ips: Vec<IpAddr> = Vec::new();
    for &ip in ips {
        if !valid_ips.contains(&ip) && valid_ips.len() < 8 {
            valid_ips.push(ip);
        }
    }
    // PTR + SRV + TXT + A/AAAA records
    let ancount = (3 + valid_ips.len()) as u16;
    let mut buf = Vec::with_capacity(256);
    // Header: ID=0, Flags=0x8400 (QR=1, AA=1), QDCOUNT=0, ANCOUNT=ancount
    buf.extend_from_slice(&0u16.to_be_bytes());
    buf.extend_from_slice(&0x8400u16.to_be_bytes());
    buf.extend_from_slice(&0u16.to_be_bytes());
    buf.extend_from_slice(&ancount.to_be_bytes());
    buf.extend_from_slice(&0u16.to_be_bytes());
    buf.extend_from_slice(&0u16.to_be_bytes());

    let instance = [tag, "_airhand", "_udp", "local"];
    let host = [tag, "local"];

    // 1. PTR: _airhand._udp.local. -> <tag>._airhand._udp.local.
    push_name(&mut buf, SERVICE_LABELS);
    buf.extend_from_slice(&TYPE_PTR.to_be_bytes());
    buf.extend_from_slice(&CLASS_IN.to_be_bytes());
    buf.extend_from_slice(&ttl.to_be_bytes());
    let mut rdata = Vec::new();
    push_name(&mut rdata, &instance);
    buf.extend_from_slice(&(rdata.len() as u16).to_be_bytes());
    buf.extend_from_slice(&rdata);

    // 2. SRV: <tag>._airhand._udp.local. -> priority=0, weight=0, port, <tag>.local.
    push_name(&mut buf, &instance);
    buf.extend_from_slice(&TYPE_SRV.to_be_bytes());
    buf.extend_from_slice(&CLASS_IN_FLUSH.to_be_bytes());
    buf.extend_from_slice(&ttl.to_be_bytes());
    rdata.clear();
    rdata.extend_from_slice(&0u16.to_be_bytes());
    rdata.extend_from_slice(&0u16.to_be_bytes());
    rdata.extend_from_slice(&port.to_be_bytes());
    push_name(&mut rdata, &host);
    buf.extend_from_slice(&(rdata.len() as u16).to_be_bytes());
    buf.extend_from_slice(&rdata);

    // 3. TXT: <tag>._airhand._udp.local. -> "v=1"
    push_name(&mut buf, &instance);
    buf.extend_from_slice(&TYPE_TXT.to_be_bytes());
    buf.extend_from_slice(&CLASS_IN_FLUSH.to_be_bytes());
    buf.extend_from_slice(&ttl.to_be_bytes());
    let txt = b"\x03v=1";
    buf.extend_from_slice(&(txt.len() as u16).to_be_bytes());
    buf.extend_from_slice(txt);

    // 4. A / AAAA records for <tag>.local.
    for ip in valid_ips {
        push_name(&mut buf, &host);
        match ip {
            IpAddr::V4(v4) => {
                buf.extend_from_slice(&TYPE_A.to_be_bytes());
                buf.extend_from_slice(&CLASS_IN_FLUSH.to_be_bytes());
                buf.extend_from_slice(&ttl.to_be_bytes());
                buf.extend_from_slice(&4u16.to_be_bytes());
                buf.extend_from_slice(&v4.octets());
            }
            IpAddr::V6(v6) => {
                buf.extend_from_slice(&TYPE_AAAA.to_be_bytes());
                buf.extend_from_slice(&CLASS_IN_FLUSH.to_be_bytes());
                buf.extend_from_slice(&ttl.to_be_bytes());
                buf.extend_from_slice(&16u16.to_be_bytes());
                buf.extend_from_slice(&v6.octets());
            }
        }
    }
    buf
}

fn read_u16(pkt: &[u8], pos: usize) -> Option<u16> {
    let bytes: [u8; 2] = pkt.get(pos..pos + 2)?.try_into().ok()?;
    Some(u16::from_be_bytes(bytes))
}

fn read_u32(pkt: &[u8], pos: usize) -> Option<u32> {
    let bytes: [u8; 4] = pkt.get(pos..pos + 4)?.try_into().ok()?;
    Some(u32::from_be_bytes(bytes))
}

/// Bounds-checked DNS name decoder with strict compression pointer loop prevention.
/// Returns `(lowercase_labels, next_offset_after_name_in_stream)`.
fn read_name(pkt: &[u8], start: usize) -> Option<(Vec<String>, usize)> {
    let mut labels = Vec::new();
    let mut pos = start;
    let mut end_pos = None;
    let mut jumps = 0usize;
    let mut total_len = 0usize;

    loop {
        let &len_byte = pkt.get(pos)?;
        if len_byte == 0 {
            let next = end_pos.unwrap_or(pos + 1);
            return Some((labels, next));
        }
        match len_byte & 0xC0 {
            0xC0 => {
                // DNS compression pointer
                let b2 = *pkt.get(pos + 1)?;
                let ptr = (((len_byte & 0x3F) as usize) << 8) | (b2 as usize);
                if ptr >= pkt.len() || ptr == pos {
                    return None;
                }
                jumps += 1;
                if jumps > MAX_DNS_JUMPS {
                    return None;
                }
                if end_pos.is_none() {
                    end_pos = Some(pos + 2);
                }
                pos = ptr;
            }
            0x00 => {
                let len = len_byte as usize;
                let raw = pkt.get(pos + 1..pos + 1 + len)?;
                total_len += len + 1;
                if total_len > MAX_DNS_NAME_LEN {
                    return None;
                }
                let s = std::str::from_utf8(raw).ok()?.to_ascii_lowercase();
                labels.push(s);
                pos += 1 + len;
            }
            _ => return None, // Reserved/invalid label type bits
        }
    }
}

fn is_service_name(labels: &[String]) -> bool {
    labels.len() == 3
        && labels[0] == "_airhand"
        && labels[1] == "_udp"
        && labels[2] == "local"
}

fn extract_instance_tag(labels: &[String]) -> Option<String> {
    if labels.len() == 4
        && labels[1] == "_airhand"
        && labels[2] == "_udp"
        && labels[3] == "local"
        && is_hex_tag(&labels[0])
    {
        Some(labels[0].clone())
    } else {
        None
    }
}

fn is_hex_tag(s: &str) -> bool {
    s.len() == 16 && s.bytes().all(|b| b.is_ascii_hexdigit())
}

/// Returns `true` if `pkt` is a valid mDNS query containing a PTR question for `_airhand._udp.local.`.
pub fn is_airhand_query(pkt: &[u8]) -> bool {
    if pkt.len() < 12 {
        return false;
    }
    let flags = read_u16(pkt, 2).unwrap_or(0);
    if (flags & 0x8000) != 0 {
        return false; // Response, not query
    }
    let qdcount = read_u16(pkt, 4).unwrap_or(0) as usize;
    let mut pos = 12;
    for _ in 0..qdcount.min(32) {
        let Some((labels, next)) = read_name(pkt, pos) else {
            return false;
        };
        let Some(qtype) = read_u16(pkt, next) else {
            return false;
        };
        let Some(_qclass) = read_u16(pkt, next + 2) else {
            return false;
        };
        if (qtype == TYPE_PTR || qtype == 255) && is_service_name(&labels) {
            return true;
        }
        pos = next + 4;
    }
    false
}

/// Parse zero or more Airhand mDNS announcements from a raw UDP packet.
/// Strictly bounds-checked; malformed or adversarial packets return an empty `Vec`.
pub fn parse_announcements(pkt: &[u8]) -> Vec<LanAnnouncement> {
    if pkt.len() < 12 {
        return Vec::new();
    }
    let flags = match read_u16(pkt, 2) {
        Some(f) if (f & 0x8000) != 0 => f,
        _ => return Vec::new(),
    };
    let _ = flags;
    let qdcount = read_u16(pkt, 4).unwrap_or(0) as usize;
    let ancount = read_u16(pkt, 6).unwrap_or(0) as usize;
    let nscount = read_u16(pkt, 8).unwrap_or(0) as usize;
    let arcount = read_u16(pkt, 10).unwrap_or(0) as usize;

    let mut pos = 12;
    for _ in 0..qdcount.min(64) {
        let Some((_, next)) = read_name(pkt, pos) else {
            return Vec::new();
        };
        if next + 4 > pkt.len() {
            return Vec::new();
        }
        pos = next + 4;
    }

    let total_rr = ancount.saturating_add(nscount).saturating_add(arcount).min(128);
    // tag -> (port, target_host_fqdn, ttl)
    let mut srvs: HashMap<String, (u16, String, u32)> = HashMap::new();
    let mut ptr_tags: HashMap<String, u32> = HashMap::new();
    let mut host_ips: HashMap<String, Vec<IpAddr>> = HashMap::new();

    for _ in 0..total_rr {
        let Some((name, after_name)) = read_name(pkt, pos) else {
            break;
        };
        let Some(rtype) = read_u16(pkt, after_name) else {
            break;
        };
        let Some(_rclass) = read_u16(pkt, after_name + 2) else {
            break;
        };
        let Some(ttl) = read_u32(pkt, after_name + 4) else {
            break;
        };
        let Some(rdlen) = read_u16(pkt, after_name + 8) else {
            break;
        };
        let rdata_start = after_name + 10;
        let rdata_end = rdata_start + rdlen as usize;
        if rdata_end > pkt.len() {
            break;
        }
        match rtype {
            TYPE_PTR if is_service_name(&name) => {
                if let Some((target, _)) = read_name(pkt, rdata_start)
                    && let Some(tag) = extract_instance_tag(&target)
                {
                    ptr_tags.insert(tag, ttl);
                }
            }
            TYPE_SRV => {
                if let Some(tag) = extract_instance_tag(&name)
                    && rdlen >= 7
                    && let Some(port) = read_u16(pkt, rdata_start + 4)
                    && let Some((target, _)) = read_name(pkt, rdata_start + 6)
                {
                    srvs.insert(tag, (port, target.join("."), ttl));
                }
            }
            TYPE_A if rdlen == 4 => {
                if let Ok(octets) = <[u8; 4]>::try_from(&pkt[rdata_start..rdata_end]) {
                    let fqdn = name.join(".");
                    host_ips
                        .entry(fqdn)
                        .or_default()
                        .push(IpAddr::V4(Ipv4Addr::from(octets)));
                }
            }
            TYPE_AAAA if rdlen == 16 => {
                if let Ok(octets) = <[u8; 16]>::try_from(&pkt[rdata_start..rdata_end]) {
                    let v6 = Ipv6Addr::from(octets);
                    if !v6.is_unicast_link_local() && !v6.is_multicast() && !v6.is_unspecified() {
                        let fqdn = name.join(".");
                        host_ips.entry(fqdn).or_default().push(IpAddr::V6(v6));
                    }
                }
            }
            _ => {}
        }
        pos = rdata_end;
    }

    let mut out = Vec::new();
    for (tag, (port, target, srv_ttl)) in srvs {
        let ttl = ptr_tags
            .get(&tag)
            .copied()
            .map(|p| p.min(srv_ttl))
            .unwrap_or(srv_ttl);
        let addrs = host_ips.remove(&target).unwrap_or_default();
        out.push(LanAnnouncement {
            tag,
            port,
            addrs,
            ttl,
        });
    }
    // Also surface PTR-only goodbye packets (ttl == 0) so caches evict immediately.
    for (tag, ttl) in ptr_tags {
        if ttl == 0 && !out.iter().any(|a| a.tag == tag) {
            out.push(LanAnnouncement {
                tag,
                port: 0,
                addrs: Vec::new(),
                ttl: 0,
            });
        }
    }
    out
}

fn bind_mdns_socket() -> anyhow::Result<(UdpSocket, HashSet<Ipv4Addr>)> {
    let sock = Socket::new(Domain::IPV4, Type::DGRAM, Some(Protocol::UDP))?;
    sock.set_reuse_address(true)?;
    #[cfg(all(unix, not(target_os = "solaris"), not(target_os = "illumos")))]
    {
        let _ = sock.set_reuse_port(true);
    }
    sock.bind(&SocketAddrV4::new(Ipv4Addr::UNSPECIFIED, MDNS_PORT).into())?;
    let _ = sock.set_multicast_loop_v4(true);
    let _ = sock.set_multicast_ttl_v4(255);
    sock.set_nonblocking(true)?;
    let std_sock: std::net::UdpSocket = sock.into();
    let udp = UdpSocket::from_std(std_sock)?;
    let mut joined = HashSet::new();
    sync_multicast_memberships(&udp, &mut joined);
    Ok((udp, joined))
}

/// Idempotently join `224.0.0.251` on the default route and every newly appeared usable IPv4 NIC.
/// Recovers automatically if the process started before Wi-Fi came up or after network roaming.
fn sync_multicast_memberships(sock: &UdpSocket, joined: &mut HashSet<Ipv4Addr>) {
    if !joined.contains(&Ipv4Addr::UNSPECIFIED)
        && sock
            .join_multicast_v4(MDNS_ADDR_V4, Ipv4Addr::UNSPECIFIED)
            .is_ok()
    {
        joined.insert(Ipv4Addr::UNSPECIFIED);
    }
    let ifaces = if_addrs::get_if_addrs().unwrap_or_default();
    let mut current = HashSet::new();
    for ip in usable_lan_ips(&ifaces) {
        if let IpAddr::V4(v4) = ip {
            current.insert(v4);
            if !joined.contains(&v4) && sock.join_multicast_v4(MDNS_ADDR_V4, v4).is_ok() {
                joined.insert(v4);
            }
        }
    }
    // Prune stale NICs so re-acquiring the same IP after roaming re-joins cleanly.
    joined.retain(|ip| ip.is_unspecified() || current.contains(ip));
}

/// Host-side mDNS advertiser. Runs until dropped; sends a `ttl=0` goodbye on drop.
pub(crate) struct LanAdvertiser {
    _task: OwnedTask<()>,
    goodbye: Option<(std::net::UdpSocket, [u8; 32], u16)>,
}

impl LanAdvertiser {
    /// Start advertising `host_pubkey` on `port` over UDP 5353 mDNS.
    /// `dual_stack` controls whether IPv6 `AAAA` records are included (only when `LanHub` is dual-stack).
    /// Returns `None` (with a warning log) if the OS blocks multicast socket binding.
    pub(crate) fn start(host_pubkey: [u8; 32], port: u16, dual_stack: bool) -> Option<Self> {
        let (sock, mut joined) = match bind_mdns_socket() {
            Ok(s) => s,
            Err(e) => {
                warn!("LAN mDNS advertiser unavailable (port 5353): {e:#}");
                return None;
            }
        };
        let goodbye_sock = std::net::UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0)).ok();
        let task = tokio::spawn(async move {
            let target = SocketAddr::from((MDNS_ADDR_V4, MDNS_PORT));
            async fn send_announcement(
                sock: &UdpSocket,
                joined: &mut HashSet<Ipv4Addr>,
                host_pubkey: &[u8; 32],
                port: u16,
                dual_stack: bool,
                target: SocketAddr,
            ) {
                sync_multicast_memberships(sock, joined);
                let tag = lan_tag(host_pubkey, unix_secs_now() / 86_400);
                let ifaces = if_addrs::get_if_addrs().unwrap_or_default();
                let ips: Vec<IpAddr> = usable_lan_ips(&ifaces)
                    .into_iter()
                    .filter(|ip| dual_stack || ip.is_ipv4())
                    .collect();
                let pkt = encode_announcement(&tag, port, &ips, ANNOUNCE_TTL_SECS);
                let _ = sock.send_to(&pkt, target).await;
            }

            // Initial announcement burst: 0ms, 500ms, 2000ms.
            send_announcement(&sock, &mut joined, &host_pubkey, port, dual_stack, target).await;
            let mut buf = [0u8; 2048];
            let mut last_reply = Instant::now() - MIN_REPLY_GAP;
            let mut burst_step = 0u8;
            let mut next_tick = tokio::time::Instant::now() + Duration::from_millis(500);

            loop {
                tokio::select! {
                    _ = tokio::time::sleep_until(next_tick) => {
                        send_announcement(&sock, &mut joined, &host_pubkey, port, dual_stack, target).await;
                        last_reply = Instant::now();
                        burst_step = burst_step.saturating_add(1);
                        let delay = match burst_step {
                            1 => Duration::from_millis(1500),
                            _ => REFRESH_EVERY,
                        };
                        next_tick = tokio::time::Instant::now() + delay;
                    }
                    res = sock.recv_from(&mut buf) => {
                        let Ok((n, _from)) = res else {
                            tokio::time::sleep(Duration::from_millis(200)).await;
                            continue;
                        };
                        if is_airhand_query(&buf[..n]) && last_reply.elapsed() >= MIN_REPLY_GAP {
                            send_announcement(&sock, &mut joined, &host_pubkey, port, dual_stack, target).await;
                            last_reply = Instant::now();
                        }
                    }
                }
            }
        });
        debug!(port, dual_stack, "LAN mDNS advertiser started");
        Some(Self {
            _task: OwnedTask(task),
            goodbye: goodbye_sock.map(|s| (s, host_pubkey, port)),
        })
    }
}

impl Drop for LanAdvertiser {
    fn drop(&mut self) {
        if let Some((sock, key, port)) = self.goodbye.take() {
            let tag = lan_tag(&key, unix_secs_now() / 86_400);
            let pkt = encode_announcement(&tag, port, &[], 0);
            let _ = sock.send_to(&pkt, SocketAddr::from((MDNS_ADDR_V4, MDNS_PORT)));
        }
    }
}

#[derive(Debug, Clone)]
struct CachedPeer {
    addrs: Vec<SocketAddr>,
    expires: Instant,
}

/// Controller-side mDNS browser with in-memory TTL cache and on-demand active query.
pub(crate) struct LanBrowser {
    cache: Arc<Mutex<HashMap<String, CachedPeer>>>,
    notify: Arc<Notify>,
    query_tx: Option<tokio::sync::mpsc::Sender<()>>,
    _task: Option<OwnedTask<()>>,
}

impl LanBrowser {
    /// Start listening for `_airhand._udp.local.` announcements on UDP 5353.
    /// Always succeeds; if UDP 5353 binding fails, returns a passive cache-only browser.
    pub(crate) fn start() -> Arc<Self> {
        let cache: Arc<Mutex<HashMap<String, CachedPeer>>> = Arc::default();
        let notify = Arc::new(Notify::new());
        let (sock, mut joined) = match bind_mdns_socket() {
            Ok(s) => s,
            Err(e) => {
                warn!("LAN mDNS browser unavailable (port 5353): {e:#}");
                return Arc::new(Self {
                    cache,
                    notify,
                    query_tx: None,
                    _task: None,
                });
            }
        };
        let (query_tx, mut query_rx) = tokio::sync::mpsc::channel::<()>(8);
        let cache_bg = cache.clone();
        let notify_bg = notify.clone();
        let task = tokio::spawn(async move {
            let target = SocketAddr::from((MDNS_ADDR_V4, MDNS_PORT));
            let query_pkt = encode_query();
            let _ = sock.send_to(&query_pkt, target).await;
            let mut buf = [0u8; 4096];
            let mut last_query = Instant::now();
            loop {
                tokio::select! {
                    Some(()) = query_rx.recv() => {
                        if last_query.elapsed() >= Duration::from_millis(80) {
                            sync_multicast_memberships(&sock, &mut joined);
                            let _ = sock.send_to(&query_pkt, target).await;
                            last_query = Instant::now();
                        }
                    }
                    res = sock.recv_from(&mut buf) => {
                        let Ok((n, from)) = res else {
                            tokio::time::sleep(Duration::from_millis(200)).await;
                            continue;
                        };
                        let anns = parse_announcements(&buf[..n]);
                        if anns.is_empty() {
                            continue;
                        }
                        let now = Instant::now();
                        let mut changed = false;
                        {
                            let mut map = cache_bg.lock().unwrap();
                            map.retain(|_, v| v.expires > now);
                            for ann in anns {
                                if ann.ttl == 0 || ann.port == 0 {
                                    map.remove(&ann.tag);
                                    continue;
                                }
                                let mut addrs: Vec<SocketAddr> = ann
                                    .addrs
                                    .into_iter()
                                    .map(|ip| SocketAddr::new(ip, ann.port))
                                    .collect();
                                let src_sa = SocketAddr::new(from.ip(), ann.port);
                                if !from.ip().is_unspecified()
                                    && !from.ip().is_multicast()
                                    && !addrs.contains(&src_sa)
                                {
                                    addrs.push(src_sa);
                                }
                                if addrs.is_empty() {
                                    continue;
                                }
                                let ttl = Duration::from_secs(u64::from(ann.ttl).clamp(10, 120));
                                map.insert(
                                    ann.tag,
                                    CachedPeer {
                                        addrs,
                                        expires: now + ttl,
                                    },
                                );
                                changed = true;
                            }
                        }
                        if changed {
                            notify_bg.notify_waiters();
                        }
                    }
                }
            }
        });
        debug!("LAN mDNS browser started");
        Arc::new(Self {
            cache,
            notify,
            query_tx: Some(query_tx),
            _task: Some(OwnedTask(task)),
        })
    }

    /// Evict cached entries for `host_pubkey` (e.g., if a cached IP fails to connect).
    pub(crate) fn evict(&self, host_pubkey: &[u8; 32]) {
        let tags = valid_lan_tags(host_pubkey, unix_secs_now());
        let mut map = self.cache.lock().unwrap();
        for t in &tags {
            map.remove(t);
        }
    }

    fn cached_addrs(&self, tags: &[String; 3]) -> Vec<SocketAddr> {
        let now = Instant::now();
        let mut map = self.cache.lock().unwrap();
        map.retain(|_, v| v.expires > now);
        let mut out = Vec::new();
        for t in tags {
            if let Some(peer) = map.get(t) {
                for &sa in &peer.addrs {
                    if !out.contains(&sa) {
                        out.push(sa);
                    }
                }
            }
        }
        out
    }

    /// Look up LAN addresses for `host_pubkey`. Returns immediately on cache hit;
    /// otherwise fires an active mDNS query and waits up to `wait`.
    pub async fn lookup(&self, host_pubkey: &[u8; 32], wait: Duration) -> Vec<SocketAddr> {
        let tags = valid_lan_tags(host_pubkey, unix_secs_now());
        let immediate = self.cached_addrs(&tags);
        if !immediate.is_empty() || wait.is_zero() {
            return immediate;
        }
        if let Some(tx) = &self.query_tx {
            let _ = tx.try_send(());
        }
        let deadline = tokio::time::Instant::now() + wait;
        let retry_at = tokio::time::Instant::now() + (wait / 2).max(Duration::from_millis(80));
        let mut retried = false;
        loop {
            let notified = self.notify.notified();
            let found = self.cached_addrs(&tags);
            if !found.is_empty() {
                return found;
            }
            let now = tokio::time::Instant::now();
            if now >= deadline {
                return Vec::new();
            }
            let next_wake = if !retried && retry_at < deadline {
                retry_at
            } else {
                deadline
            };
            tokio::select! {
                _ = notified => {}
                _ = tokio::time::sleep_until(next_wake) => {
                    if !retried && next_wake == retry_at {
                        retried = true;
                        if let Some(tx) = &self.query_tx {
                            let _ = tx.try_send(());
                        }
                    } else {
                        return self.cached_addrs(&tags);
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rotating_tag_is_deterministic_and_handles_midnight_rollover() {
        let key_a = [0x11u8; 32];
        let key_b = [0x22u8; 32];
        let day_100 = 100 * 86_400;
        let just_before_midnight = day_100 + 86_399;
        let just_after_midnight = day_100 + 86_400;

        let t1 = lan_tag(&key_a, 100);
        let t2 = lan_tag(&key_a, 101);
        assert_eq!(t1.len(), 16);
        assert!(is_hex_tag(&t1));
        assert_ne!(t1, t2, "tag must rotate across UTC days");
        assert_ne!(t1, lan_tag(&key_b, 100), "different keys must yield distinct tags");

        // A host advertising at 23:59:59 UTC must match a controller whose clock is at 00:00:00 UTC
        // and vice versa.
        let valid_after = valid_lan_tags(&key_a, just_after_midnight);
        assert!(valid_after.contains(&t1));
        assert!(valid_after.contains(&t2));
        let valid_before = valid_lan_tags(&key_a, just_before_midnight);
        assert!(valid_before.contains(&t1));
        assert!(valid_before.contains(&t2));
    }

    #[test]
    fn encode_and_parse_announcement_round_trip() {
        let tag = lan_tag(&[0xABu8; 32], 20_000);
        let ips = vec![
            IpAddr::V4(Ipv4Addr::new(192, 168, 1, 42)),
            IpAddr::V4(Ipv4Addr::new(100, 99, 12, 5)),
            IpAddr::V6("fd7a:115c:a1e0::1".parse().unwrap()),
        ];
        let pkt = encode_announcement(&tag, 54321, &ips, 120);
        let parsed = parse_announcements(&pkt);
        assert_eq!(parsed.len(), 1);
        assert_eq!(parsed[0].tag, tag);
        assert_eq!(parsed[0].port, 54321);
        assert_eq!(parsed[0].ttl, 120);
        assert_eq!(parsed[0].addrs, ips);

        // Goodbye packet (ttl = 0)
        let bye = encode_announcement(&tag, 54321, &[], 0);
        let parsed_bye = parse_announcements(&bye);
        assert_eq!(parsed_bye.len(), 1);
        assert_eq!(parsed_bye[0].ttl, 0);

        // Query detection
        let q = encode_query();
        assert!(is_airhand_query(&q));
        assert!(!is_airhand_query(&pkt));
    }

    #[test]
    fn parser_survives_malformed_and_compression_loop_packets() {
        // Empty / truncated headers
        for len in 0..16 {
            let v = vec![0x84u8; len];
            assert!(parse_announcements(&v).is_empty());
            assert!(!is_airhand_query(&v));
        }

        // Self-referential DNS compression pointer loop at offset 12 (0xC0, 0x0C)
        let loop_pkt = vec![
            0x00, 0x00, 0x84, 0x00, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x00,
            0xC0, 0x0C, 0x00, 0x0C, 0x00, 0x01, 0x00, 0x00, 0x00, 0x3C, 0x00, 0x02,
            0xC0, 0x0C,
        ];
        assert!(parse_announcements(&loop_pkt).is_empty());

        // Mutual two-node pointer loop: offset 12 -> 14 -> 12
        let two_loop = vec![
            0x00, 0x00, 0x84, 0x00, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x00,
            0xC0, 0x0E, 0xC0, 0x0C, 0x00, 0x00,
        ];
        assert!(parse_announcements(&two_loop).is_empty());

        // Truncated valid announcement at every possible prefix length must never panic.
        let full = encode_announcement(
            &lan_tag(&[0x55; 32], 123),
            44444,
            &[IpAddr::V4(Ipv4Addr::new(10, 0, 0, 5))],
            60,
        );
        for cut in 0..full.len() {
            let _ = parse_announcements(&full[..cut]);
            let _ = is_airhand_query(&full[..cut]);
        }
    }
}
