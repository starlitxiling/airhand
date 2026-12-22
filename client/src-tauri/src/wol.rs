//! Wake-on-LAN（WOL）魔术包构建与局域网广播发送。
//!
//! * 支持常见 MAC 地址格式：`AA:BB:CC:DD:EE:FF`、`AA-BB-CC-DD-EE-FF`、`AABB.CCDD.EEFF`
//!   及 12 位连续十六进制字符串，并规范化为大写冒号分隔格式；
//! * 魔术包固定 102 字节：6 字节 `0xFF` 同步头 + 目标 MAC 地址重复 16 次；
//! * 通过 `if-addrs` 枚举本机所有非回环 IPv4 网卡的子网定向广播地址（跳过 `/32` 点对点隧道掩码）
//!   以及受限广播 `255.255.255.255`，向 UDP 端口 9 和端口 7 发送魔术包。

use std::cmp::Reverse;
use std::collections::HashMap;
use std::net::{Ipv4Addr, SocketAddrV4, UdpSocket};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use if_addrs::{IfAddr, IfOperStatus, Interface};
use tracing::{debug, info, warn};

const WOL_PORTS: [u16; 2] = [9, 7];
const WOL_COOLDOWN: Duration = Duration::from_secs(3);
const WOL_DEDUP_PRUNE_THRESHOLD: usize = 64;

/// 线程安全、可确定性测试的按 MAC 冷却去重器：避免双击或本机+中继重复触发造成 UDP 广播风暴。
#[derive(Debug)]
struct WolDedup {
    cooldown: Duration,
    last_sent: HashMap<[u8; 6], Instant>,
}

impl WolDedup {
    fn new(cooldown: Duration) -> Self {
        Self {
            cooldown,
            last_sent: HashMap::new(),
        }
    }

    fn try_acquire(&mut self, mac: [u8; 6], now: Instant) -> Result<(), Duration> {
        if self.last_sent.len() > WOL_DEDUP_PRUNE_THRESHOLD {
            let cooldown = self.cooldown;
            self.last_sent
                .retain(|_, ts| now.saturating_duration_since(*ts) < cooldown);
        }
        if let Some(prev) = self.last_sent.get(&mac).copied() {
            let elapsed = now.saturating_duration_since(prev);
            if elapsed < self.cooldown {
                return Err(self.cooldown - elapsed);
            }
        }
        self.last_sent.insert(mac, now);
        Ok(())
    }

    fn release(&mut self, mac: [u8; 6], token: Instant) {
        if self.last_sent.get(&mac).copied() == Some(token) {
            self.last_sent.remove(&mac);
        }
    }
}

fn wol_dedup() -> &'static Mutex<WolDedup> {
    static DEDUP: OnceLock<Mutex<WolDedup>> = OnceLock::new();
    DEDUP.get_or_init(|| Mutex::new(WolDedup::new(WOL_COOLDOWN)))
}

struct WolDedupGuard {
    mac: [u8; 6],
    token: Instant,
    armed: bool,
}

impl Drop for WolDedupGuard {
    fn drop(&mut self) {
        if self.armed {
            wol_dedup()
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .release(self.mac, self.token);
        }
    }
}

/// 虚拟/隧道网卡名称与描述关键字（小写子串匹配），自动探测主物理网卡 MAC 时跳过
#[cfg(any(windows, target_os = "linux", test))]
const VIRTUAL_ADAPTER_KEYWORDS: &[&str] = &[
    "easytier",
    "tap",
    "tun",
    "wintun",
    "wireguard",
    "zerotier",
    "tailscale",
    "hyper-v",
    "vethernet",
    "vmware",
    "virtualbox",
    "vbox",
    "docker",
    "wsl",
    "bluetooth",
    "loopback",
    "pseudo",
    "npcap",
    "hamachi",
    "radmin",
];

/// macOS 非物理接口前缀（仅作辅助过滤；主逻辑还会校验 `en<数字>`）
#[cfg(any(target_os = "macos", test))]
const MACOS_VIRTUAL_PREFIXES: &[&str] = &[
    "lo", "utun", "awdl", "llw", "bridge", "gif", "stf", "anpi", "ap", "feth", "vmenet",
];

/// 解析 MAC 地址为 6 字节数组。
///
/// 支持 `AA:BB:CC:DD:EE:FF`、`AA-BB-CC-DD-EE-FF`、`AABB.CCDD.EEFF` 和 12 位纯十六进制。
pub fn parse_mac(s: &str) -> Result<[u8; 6], String> {
    let trimmed = s.trim();
    if trimmed.is_empty() {
        return Err("MAC address is empty".into());
    }

    let hex: String = if trimmed.contains(':') {
        let parts: Vec<&str> = trimmed.split(':').collect();
        if parts.len() != 6 || parts.iter().any(|p| p.len() != 2) {
            return Err(format!("invalid MAC address: {trimmed}"));
        }
        parts.concat()
    } else if trimmed.contains('-') {
        let parts: Vec<&str> = trimmed.split('-').collect();
        if parts.len() != 6 || parts.iter().any(|p| p.len() != 2) {
            return Err(format!("invalid MAC address: {trimmed}"));
        }
        parts.concat()
    } else if trimmed.contains('.') {
        let parts: Vec<&str> = trimmed.split('.').collect();
        if parts.len() != 3 || parts.iter().any(|p| p.len() != 4) {
            return Err(format!("invalid MAC address: {trimmed}"));
        }
        parts.concat()
    } else if trimmed.len() == 12 {
        trimmed.to_owned()
    } else {
        return Err(format!("invalid MAC address: {trimmed}"));
    };

    if hex.len() != 12 || !hex.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(format!("invalid MAC address: {trimmed}"));
    }

    let mut out = [0u8; 6];
    for (i, slot) in out.iter_mut().enumerate() {
        *slot = u8::from_str_radix(&hex[i * 2..i * 2 + 2], 16)
            .map_err(|_| format!("invalid MAC address: {trimmed}"))?;
    }
    Ok(out)
}

/// 将 6 字节 MAC 地址格式化为大写冒号分隔字符串（`AA:BB:CC:DD:EE:FF`）。
fn format_mac(m: [u8; 6]) -> String {
    format!(
        "{:02X}:{:02X}:{:02X}:{:02X}:{:02X}:{:02X}",
        m[0], m[1], m[2], m[3], m[4], m[5]
    )
}

/// 校验 6 字节 MAC 是否为合法单播物理地址：拒绝全零、广播以及多播位（`(mac[0] & 1) != 0`）。
pub fn is_valid_unicast_mac(mac: [u8; 6]) -> bool {
    mac != [0u8; 6] && mac != [0xFFu8; 6] && (mac[0] & 1) == 0
}

/// 校验并规范化 MAC 地址为大写 `AA:BB:CC:DD:EE:FF` 格式。
pub fn normalize_mac(s: &str) -> Result<String, String> {
    let m = parse_mac(s)?;
    Ok(format_mac(m))
}

/// 网卡名称或描述是否命中已知虚拟/隧道网卡关键字（不区分大小写）。
#[cfg(any(windows, target_os = "linux", test))]
fn is_virtual_adapter_name(text: &str) -> bool {
    let lower = text.to_ascii_lowercase();
    VIRTUAL_ADAPTER_KEYWORDS.iter().any(|kw| lower.contains(kw))
}

/// IPv4 地址是否为非回环、非未指定、非链路本地（`169.254.0.0/16`）的可用局域网/公网地址。
fn is_usable_lan_ipv4(ip: Ipv4Addr) -> bool {
    !ip.is_loopback() && !ip.is_unspecified() && !ip.is_link_local()
}

/// 解析 macOS 物理网卡名 `en<数字>` 的编号，跳过虚拟前缀及非数字后缀。
#[cfg(any(target_os = "macos", test))]
fn parse_macos_en_index(name: &str) -> Option<u32> {
    if MACOS_VIRTUAL_PREFIXES
        .iter()
        .any(|prefix| name.starts_with(prefix))
    {
        return None;
    }
    let digits = name.strip_prefix("en")?;
    if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    digits.parse::<u32>().ok()
}

/// 自动探测物理网卡 MAC 时的候选条目，便于各平台复用同一评分策略并做单元测试。
#[derive(Debug, Clone, PartialEq, Eq)]
struct NicCandidate {
    mac: [u8; 6],
    /// 有线以太网优先于无线 Wi-Fi（有线网卡对 WOL 支持最可靠）
    wired: bool,
    /// 接口处于 UP / RUNNING 状态
    up: bool,
    /// 拥有非回环、非链路本地的 IPv4 地址
    has_ipv4: bool,
    /// 同优先级内的稳定排序键（越小越优先，例如 macOS `en0` < `en1`、Windows `Ipv4Metric`）
    order: u32,
}

/// 从候选物理网卡中挑出最适合用于 WOL 的主 MAC 地址。
fn select_best_mac(candidates: &[NicCandidate]) -> Option<String> {
    candidates
        .iter()
        .filter(|c| is_valid_unicast_mac(c.mac))
        .max_by_key(|c| (c.up, c.has_ipv4, c.wired, Reverse(c.order)))
        .map(|c| format_mac(c.mac))
}

/// 自动探测本机主物理网卡的 MAC 地址（大写 `AA:BB:CC:DD:EE:FF`，优先活跃的有线以太网网卡）。
pub fn detect_primary_mac() -> Option<String> {
    let mac = detect_primary_mac_platform();
    debug!(?mac, "detected primary physical NIC MAC");
    mac
}

#[cfg(target_os = "macos")]
fn detect_primary_mac_platform() -> Option<String> {
    use std::collections::{HashMap, HashSet};
    use std::ffi::CStr;

    let mut head: *mut libc::ifaddrs = std::ptr::null_mut();
    // SAFETY: `getifaddrs` allocates a linked list returned via `head` and must be freed via `freeifaddrs`.
    if unsafe { libc::getifaddrs(&mut head) } != 0 {
        return None;
    }
    struct IfAddrsGuard(*mut libc::ifaddrs);
    impl Drop for IfAddrsGuard {
        fn drop(&mut self) {
            if !self.0.is_null() {
                // SAFETY: `self.0` was returned by `getifaddrs`.
                unsafe { libc::freeifaddrs(self.0) };
            }
        }
    }
    let _guard = IfAddrsGuard(head);

    let mut ipv4_ifaces: HashSet<String> = HashSet::new();
    let mut link_ifaces: HashMap<String, (u32, [u8; 6])> = HashMap::new();

    let mut cur = head;
    while !cur.is_null() {
        // SAFETY: `cur` walks the null-terminated linked list returned by `getifaddrs`.
        let ifa = unsafe { &*cur };
        cur = ifa.ifa_next;

        if ifa.ifa_name.is_null() || ifa.ifa_addr.is_null() {
            continue;
        }
        let flags = ifa.ifa_flags as i32;
        if (flags & libc::IFF_LOOPBACK) != 0
            || (flags & libc::IFF_POINTOPOINT) != 0
            || (flags & libc::IFF_UP) == 0
            || (flags & libc::IFF_RUNNING) == 0
        {
            continue;
        }

        // SAFETY: `ifa_name` is a non-null C string owned by the `ifaddrs` list.
        let Ok(name) = unsafe { CStr::from_ptr(ifa.ifa_name) }.to_str() else {
            continue;
        };
        let Some(en_index) = parse_macos_en_index(name) else {
            continue;
        };

        // SAFETY: `ifa_addr` is non-null and starts with `sa_len` + `sa_family`.
        let family = unsafe { (*ifa.ifa_addr).sa_family } as i32;
        if family == libc::AF_INET {
            // SAFETY: `AF_INET` socket address is `libc::sockaddr_in`.
            let sin = unsafe { &*ifa.ifa_addr.cast::<libc::sockaddr_in>() };
            let ip = Ipv4Addr::from(sin.sin_addr.s_addr.to_ne_bytes());
            if is_usable_lan_ipv4(ip) {
                ipv4_ifaces.insert(name.to_owned());
            }
        } else if family == libc::AF_LINK {
            // SAFETY: `AF_LINK` socket address on macOS is `libc::sockaddr_dl`.
            let sdl = unsafe { &*ifa.ifa_addr.cast::<libc::sockaddr_dl>() };
            let nlen = sdl.sdl_nlen as usize;
            let alen = sdl.sdl_alen as usize;
            let data_offset = std::mem::offset_of!(libc::sockaddr_dl, sdl_data);
            if alen == 6 && (sdl.sdl_len as usize) >= data_offset + nlen + alen {
                let mut mac = [0u8; 6];
                // SAFETY: `sdl_len` covers `data_offset + nlen + 6` bytes within the kernel-allocated sockaddr.
                unsafe {
                    let src = std::ptr::addr_of!(sdl.sdl_data).cast::<u8>().add(nlen);
                    std::ptr::copy_nonoverlapping(src, mac.as_mut_ptr(), 6);
                }
                link_ifaces.insert(name.to_owned(), (en_index, mac));
            }
        }
    }

    let candidates: Vec<NicCandidate> = link_ifaces
        .into_iter()
        .map(|(name, (en_index, mac))| NicCandidate {
            mac,
            wired: true,
            up: true,
            has_ipv4: ipv4_ifaces.contains(&name),
            order: en_index,
        })
        .collect();

    select_best_mac(&candidates)
}

#[cfg(windows)]
fn detect_primary_mac_platform() -> Option<String> {
    use windows::Win32::Foundation::{ERROR_BUFFER_OVERFLOW, ERROR_SUCCESS};
    use windows::Win32::NetworkManagement::IpHelper::{
        GAA_FLAG_SKIP_ANYCAST, GAA_FLAG_SKIP_DNS_SERVER, GAA_FLAG_SKIP_MULTICAST,
        GET_ADAPTERS_ADDRESSES_FLAGS, GetAdaptersAddresses, IF_TYPE_ETHERNET_CSMACD,
        IF_TYPE_IEEE80211, IP_ADAPTER_ADDRESSES_LH,
    };
    use windows::Win32::NetworkManagement::Ndis::IfOperStatusUp;
    use windows::Win32::Networking::WinSock::{AF_INET, AF_UNSPEC, SOCKADDR_IN};

    let flags = GET_ADAPTERS_ADDRESSES_FLAGS(
        GAA_FLAG_SKIP_ANYCAST.0 | GAA_FLAG_SKIP_MULTICAST.0 | GAA_FLAG_SKIP_DNS_SERVER.0,
    );
    let mut size: u32 = 16 * 1024;
    // 用 u64 对齐缓冲，满足 IP_ADAPTER_ADDRESSES_LH 的 8 字节对齐要求
    let mut buf: Vec<u64> = Vec::new();
    let mut ok = false;
    for _ in 0..3 {
        buf.resize((size as usize).div_ceil(std::mem::size_of::<u64>()), 0);
        // SAFETY: `buf` 至少有 `size` 字节且 8 字节对齐；`GetAdaptersAddresses` 写入链表或通过 `size` 返回所需字节数。
        let ret = unsafe {
            GetAdaptersAddresses(
                u32::from(AF_UNSPEC.0),
                flags,
                None,
                Some(buf.as_mut_ptr().cast::<IP_ADAPTER_ADDRESSES_LH>()),
                &mut size,
            )
        };
        if ret == ERROR_SUCCESS.0 {
            ok = true;
            break;
        }
        if ret != ERROR_BUFFER_OVERFLOW.0 {
            debug!(code = ret, "GetAdaptersAddresses failed");
            return None;
        }
    }
    if !ok || (size as usize) < std::mem::size_of::<IP_ADAPTER_ADDRESSES_LH>() {
        return None;
    }

    let mut candidates = Vec::new();
    let mut ptr = buf.as_ptr().cast::<IP_ADAPTER_ADDRESSES_LH>();
    while !ptr.is_null() {
        // SAFETY: `ptr` 沿 `GetAdaptersAddresses` 填充在 `buf` 内的单向链表遍历。
        let adapter = unsafe { &*ptr };
        ptr = adapter.Next.cast_const();

        if adapter.OperStatus != IfOperStatusUp || adapter.PhysicalAddressLength != 6 {
            continue;
        }
        let wired = match adapter.IfType {
            IF_TYPE_ETHERNET_CSMACD => true,
            IF_TYPE_IEEE80211 => false,
            _ => continue,
        };
        // SAFETY: `FriendlyName` / `Description` 为空指针或以 NUL 结尾的 UTF-16 字符串。
        let friendly = unsafe {
            if adapter.FriendlyName.is_null() {
                String::new()
            } else {
                adapter.FriendlyName.to_string().unwrap_or_default()
            }
        };
        let desc = unsafe {
            if adapter.Description.is_null() {
                String::new()
            } else {
                adapter.Description.to_string().unwrap_or_default()
            }
        };
        if is_virtual_adapter_name(&friendly) || is_virtual_adapter_name(&desc) {
            continue;
        }

        let mut mac = [0u8; 6];
        mac.copy_from_slice(&adapter.PhysicalAddress[..6]);

        let mut has_ipv4 = false;
        let mut ua = adapter.FirstUnicastAddress.cast_const();
        while !ua.is_null() {
            // SAFETY: `ua` 沿同一 `buf` 内的单播地址链表遍历。
            let entry = unsafe { &*ua };
            ua = entry.Next.cast_const();
            let sa = entry.Address.lpSockaddr;
            if sa.is_null()
                || (entry.Address.iSockaddrLength as usize) < std::mem::size_of::<SOCKADDR_IN>()
            {
                continue;
            }
            // SAFETY: 已校验 `iSockaddrLength >= sizeof(SOCKADDR_IN)`，且先检查地址族为 `AF_INET`。
            if unsafe { (*sa).sa_family } == AF_INET {
                let sin = unsafe { &*sa.cast::<SOCKADDR_IN>() };
                let ip = Ipv4Addr::from(unsafe { sin.sin_addr.S_un.S_addr }.to_ne_bytes());
                if is_usable_lan_ipv4(ip) {
                    has_ipv4 = true;
                    break;
                }
            }
        }

        candidates.push(NicCandidate {
            mac,
            wired,
            up: true,
            has_ipv4,
            order: adapter.Ipv4Metric,
        });
    }

    select_best_mac(&candidates)
}

#[cfg(target_os = "linux")]
fn detect_primary_mac_platform() -> Option<String> {
    use std::collections::HashSet;
    use std::fs;
    use std::path::Path;

    let ipv4_ifaces: HashSet<String> = if_addrs::get_if_addrs()
        .unwrap_or_default()
        .into_iter()
        .filter_map(|iface| match iface.addr {
            IfAddr::V4(v4) if !iface.is_loopback() && is_usable_lan_ipv4(v4.ip) => Some(iface.name),
            _ => None,
        })
        .collect();

    let mut names: Vec<String> = fs::read_dir("/sys/class/net")
        .ok()?
        .filter_map(|e| e.ok()?.file_name().into_string().ok())
        .collect();
    names.sort();

    let mut candidates = Vec::new();
    for (idx, name) in names.into_iter().enumerate() {
        if is_virtual_adapter_name(&name) {
            continue;
        }
        let dir = Path::new("/sys/class/net").join(&name);
        // 物理网卡在 sysfs 中对应实际硬件设备目录
        if !dir.join("device").exists() {
            continue;
        }
        let Ok(if_type) = fs::read_to_string(dir.join("type")) else {
            continue;
        };
        // ARPHRD_ETHER == 1
        if if_type.trim() != "1" {
            continue;
        }
        let Ok(raw_mac) = fs::read_to_string(dir.join("address")) else {
            continue;
        };
        let Ok(mac) = parse_mac(&raw_mac) else {
            continue;
        };
        let up = fs::read_to_string(dir.join("operstate"))
            .map(|s| s.trim() == "up")
            .unwrap_or(false);
        let wired = !dir.join("wireless").exists();
        candidates.push(NicCandidate {
            mac,
            wired,
            up,
            has_ipv4: ipv4_ifaces.contains(&name),
            order: idx as u32,
        });
    }

    select_best_mac(&candidates)
}

#[cfg(not(any(target_os = "macos", windows, target_os = "linux")))]
fn detect_primary_mac_platform() -> Option<String> {
    None
}

/// 构造标准 102 字节 Wake-on-LAN 魔术包（`[0xFF; 6]` + `mac` 重复 16 次）。
pub fn magic_packet(mac: [u8; 6]) -> [u8; 102] {
    let mut packet = [0xFFu8; 102];
    for chunk in packet[6..].chunks_exact_mut(6) {
        chunk.copy_from_slice(&mac);
    }
    packet
}

/// 计算 IPv4 接口的定向子网广播地址 `(ip & mask) | !mask`；
/// 跳过回环、未指定地址以及 `/32` 点对点隧道或 `/0` 掩码。
fn subnet_broadcast(ip: Ipv4Addr, netmask: Ipv4Addr) -> Option<Ipv4Addr> {
    if ip.is_loopback() || ip.is_unspecified() {
        return None;
    }
    let mask = u32::from(netmask);
    if mask == 0 || mask == u32::MAX {
        return None;
    }
    Some(Ipv4Addr::from((u32::from(ip) & mask) | !mask))
}

fn is_broadcast_eligible_iface(iface: &Interface) -> bool {
    !iface.is_loopback()
        && !iface.is_p2p()
        && !matches!(
            iface.oper_status,
            IfOperStatus::Down
                | IfOperStatus::Dormant
                | IfOperStatus::NotPresent
                | IfOperStatus::LowerLayerDown
        )
}

/// 从网卡清单提取定向子网广播地址（跳过回环、点对点、显式下线及 `/32`/`/0` 接口），并追加受限广播 `255.255.255.255`。
/// 返回 `(去重目标列表, 定向子网广播数量)`。
fn broadcast_targets_from(ifaces: &[Interface]) -> (Vec<Ipv4Addr>, usize) {
    let mut targets = Vec::new();
    for iface in ifaces {
        if !is_broadcast_eligible_iface(iface) {
            continue;
        }
        if let IfAddr::V4(v4) = &iface.addr
            && let Some(bcast) = subnet_broadcast(v4.ip, v4.netmask)
            && !targets.contains(&bcast)
        {
            targets.push(bcast);
        }
    }
    let directed_count = targets.len();
    if !targets.contains(&Ipv4Addr::BROADCAST) {
        targets.push(Ipv4Addr::BROADCAST);
    }
    (targets, directed_count)
}

fn collect_broadcast_targets() -> (Vec<Ipv4Addr>, usize) {
    match if_addrs::get_if_addrs() {
        Ok(ifaces) => broadcast_targets_from(&ifaces),
        Err(e) => {
            warn!("couldn't enumerate network interfaces for WOL broadcast: {e}");
            (vec![Ipv4Addr::BROADCAST], 0)
        }
    }
}

/// 枚举本机所有非回环、非点对点活跃 IPv4 网卡的定向广播地址并追加 `255.255.255.255`（去重）。
#[cfg(test)]
pub fn broadcast_targets() -> Vec<Ipv4Addr> {
    collect_broadcast_targets().0
}

/// 向所有局域网广播目标的 UDP 9 / 7 端口发送 WOL 魔术包，返回成功发送的报文数量。
pub fn send(mac: &str) -> Result<usize, String> {
    let bytes = parse_mac(mac)?;
    send_mac(bytes)
}

/// 按已解析的 6 字节 MAC 地址向所有局域网广播目标发送 WOL 魔术包，返回成功发送的报文数量。
/// 同一 MAC 在冷却窗口内的重复触发会幂等合并并返回 `Ok(0)`。
pub fn send_mac(bytes: [u8; 6]) -> Result<usize, String> {
    if !is_valid_unicast_mac(bytes) {
        return Err("MAC address must be a valid unicast physical address".into());
    }
    let normalized = format_mac(bytes);
    let now = Instant::now();
    {
        let mut dedup = wol_dedup().lock().unwrap_or_else(|e| e.into_inner());
        if let Err(remaining) = dedup.try_acquire(bytes, now) {
            debug!(
                mac = %normalized,
                remaining_ms = remaining.as_millis() as u64,
                "coalesced duplicate Wake-on-LAN trigger within cooldown window"
            );
            return Ok(0);
        }
    }
    let mut guard = WolDedupGuard {
        mac: bytes,
        token: now,
        armed: true,
    };

    let packet = magic_packet(bytes);

    let socket = UdpSocket::bind(SocketAddrV4::new(Ipv4Addr::UNSPECIFIED, 0))
        .map_err(|e| format!("failed to bind UDP socket for WOL: {e}"))?;
    socket
        .set_broadcast(true)
        .map_err(|e| format!("failed to enable UDP broadcast for WOL: {e}"))?;

    let (targets, directed_targets) = collect_broadcast_targets();
    let mut sent = 0usize;
    let mut directed_sent = 0usize;
    let mut limited_sent = 0usize;
    let mut last_err = None;
    for ip in &targets {
        let is_limited = *ip == Ipv4Addr::BROADCAST;
        for port in WOL_PORTS {
            let dest = SocketAddrV4::new(*ip, port);
            match socket.send_to(&packet, dest) {
                Ok(_) => {
                    sent += 1;
                    if is_limited {
                        limited_sent += 1;
                    } else {
                        directed_sent += 1;
                    }
                }
                Err(e) => {
                    debug!(%dest, "WOL send failed: {e}");
                    last_err = Some(format!("{dest}: {e}"));
                }
            }
        }
    }

    if sent == 0 {
        return Err(last_err.unwrap_or_else(|| "no WOL broadcast packets could be sent".into()));
    }
    guard.armed = false;
    if directed_targets == 0 {
        warn!(
            mac = %normalized,
            limited_sent,
            "no eligible non-p2p IPv4 subnet found; sent WOL only to limited broadcast 255.255.255.255"
        );
    } else {
        info!(
            mac = %normalized,
            sent,
            directed_sent,
            limited_sent,
            directed_targets,
            total_targets = targets.len(),
            "sent Wake-on-LAN magic packets"
        );
    }
    Ok(sent)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_valid_mac_formats_and_normalizes() {
        let expected = [0xAA, 0xBB, 0xCC, 0xDD, 0xEE, 0xFF];
        for raw in [
            "AA:BB:CC:DD:EE:FF",
            "aa:bb:cc:dd:ee:ff",
            "  Aa-Bb-Cc-Dd-Ee-Ff  ",
            "aabb.ccdd.eeff",
            "AABB.CCDD.EEFF",
            "aabbccddeeff",
            "AABBCCDDEEFF",
        ] {
            assert_eq!(parse_mac(raw), Ok(expected), "{raw}");
            assert_eq!(normalize_mac(raw), Ok("AA:BB:CC:DD:EE:FF".into()), "{raw}");
        }
        assert_eq!(
            normalize_mac("00-11-22-33-44-55"),
            Ok("00:11:22:33:44:55".into())
        );
    }

    #[test]
    fn rejects_invalid_mac_formats() {
        for bad in [
            "",
            "   ",
            "AA:BB:CC:DD:EE",
            "AA:BB:CC:DD:EE:FF:00",
            "AA:BB:CC:DD:EE:GG",
            "AA:BB-CC:DD:EE:FF",
            "A:BB:CC:DD:EE:FF",
            "AABB.CCDD.EEF",
            "AABB.CCDD.EEFF.0011",
            "AABBCCDDEEF",
            "AABBCCDDEEFF0",
            "not-a-mac",
        ] {
            assert!(parse_mac(bad).is_err(), "expected err for {bad:?}");
            assert!(normalize_mac(bad).is_err(), "expected err for {bad:?}");
        }
    }

    #[test]
    fn builds_standard_102_byte_magic_packet() {
        let mac = [0x01, 0x23, 0x45, 0x67, 0x89, 0xAB];
        let pkt = magic_packet(mac);
        assert_eq!(pkt.len(), 102);
        assert_eq!(&pkt[..6], &[0xFF; 6]);
        for i in 0..16 {
            let start = 6 + i * 6;
            assert_eq!(&pkt[start..start + 6], &mac, "repeat {i}");
        }
    }

    #[test]
    fn computes_directed_subnet_broadcast_and_skips_p2p_and_loopback() {
        assert_eq!(
            subnet_broadcast(
                Ipv4Addr::new(192, 168, 1, 42),
                Ipv4Addr::new(255, 255, 255, 0)
            ),
            Some(Ipv4Addr::new(192, 168, 1, 255))
        );
        assert_eq!(
            subnet_broadcast(Ipv4Addr::new(10, 20, 30, 40), Ipv4Addr::new(255, 255, 0, 0)),
            Some(Ipv4Addr::new(10, 20, 255, 255))
        );
        assert_eq!(
            subnet_broadcast(
                Ipv4Addr::new(172, 16, 15, 7),
                Ipv4Addr::new(255, 255, 240, 0)
            ),
            Some(Ipv4Addr::new(172, 16, 15, 255))
        );
        // /32 点对点或 VPN 隧道接口跳过
        assert_eq!(
            subnet_broadcast(
                Ipv4Addr::new(10, 8, 0, 2),
                Ipv4Addr::new(255, 255, 255, 255)
            ),
            None
        );
        // /0 掩码、回环与未指定地址跳过
        assert_eq!(
            subnet_broadcast(Ipv4Addr::new(192, 168, 1, 10), Ipv4Addr::new(0, 0, 0, 0)),
            None
        );
        assert_eq!(
            subnet_broadcast(Ipv4Addr::new(127, 0, 0, 1), Ipv4Addr::new(255, 0, 0, 0)),
            None
        );
        assert_eq!(
            subnet_broadcast(Ipv4Addr::UNSPECIFIED, Ipv4Addr::new(255, 255, 255, 0)),
            None
        );
    }

    #[test]
    fn broadcast_targets_always_includes_limited_broadcast_without_duplicates() {
        let targets = broadcast_targets();
        assert!(targets.contains(&Ipv4Addr::BROADCAST));
        let unique: std::collections::HashSet<_> = targets.iter().copied().collect();
        assert_eq!(unique.len(), targets.len());
    }

    #[test]
    fn validates_unicast_physical_mac_addresses() {
        assert!(is_valid_unicast_mac([0x00, 0x11, 0x22, 0x33, 0x44, 0x55]));
        assert!(is_valid_unicast_mac([0xAA, 0xBB, 0xCC, 0xDD, 0xEE, 0xFF]));
        assert!(is_valid_unicast_mac([0xEC, 0x1A, 0xC3, 0x5F, 0xCF, 0x6C]));
        // 全零、广播、多播均拒绝
        assert!(!is_valid_unicast_mac([0x00; 6]));
        assert!(!is_valid_unicast_mac([0xFF; 6]));
        assert!(!is_valid_unicast_mac([0x01, 0x00, 0x5E, 0x00, 0x00, 0x01]));
        assert!(!is_valid_unicast_mac([0x33, 0x33, 0x00, 0x00, 0x00, 0x01]));
    }

    #[test]
    fn detects_virtual_adapter_names_and_macos_en_indices() {
        for virt in [
            "EasyTier Tunnel",
            "WireGuard Tunnel",
            "Tailscale",
            "vEthernet (WSL)",
            "VMware Virtual Ethernet Adapter",
            "VirtualBox Host-Only Ethernet Adapter",
            "Bluetooth Device (Personal Area Network)",
            "Npcap Loopback Adapter",
            "ZeroTier One",
            "TAP-Windows Adapter V9",
            "Wintun Userspace Tunnel",
            "Docker0",
            "Radmin VPN",
            "Hamachi",
        ] {
            assert!(is_virtual_adapter_name(virt), "expected virtual: {virt}");
        }
        for phys in [
            "Ethernet",
            "Realtek PCIe 2.5GbE Family Controller",
            "Intel(R) Ethernet Connection (17) I219-V",
            "Intel(R) Wi-Fi 6E AX211 160MHz",
            "en0",
            "en6",
            "eth0",
            "enp4s0",
        ] {
            assert!(!is_virtual_adapter_name(phys), "expected physical: {phys}");
        }

        assert_eq!(parse_macos_en_index("en0"), Some(0));
        assert_eq!(parse_macos_en_index("en6"), Some(6));
        assert_eq!(parse_macos_en_index("en12"), Some(12));
        for skip in [
            "lo0", "utun5", "awdl0", "llw0", "bridge0", "gif0", "stf0", "anpi0", "ap1", "feth0",
            "vmenet0", "en", "enx0",
        ] {
            assert_eq!(parse_macos_en_index(skip), None, "expected None for {skip}");
        }
    }

    #[test]
    fn scores_and_selects_best_physical_nic() {
        let wifi = NicCandidate {
            mac: [0x10, 0x22, 0x33, 0x44, 0x55, 0x01],
            wired: false,
            up: true,
            has_ipv4: true,
            order: 0,
        };
        let eth = NicCandidate {
            mac: [0x10, 0x22, 0x33, 0x44, 0x55, 0x02],
            wired: true,
            up: true,
            has_ipv4: true,
            order: 5,
        };
        let inactive_eth = NicCandidate {
            mac: [0x10, 0x22, 0x33, 0x44, 0x55, 0x03],
            wired: true,
            up: true,
            has_ipv4: false,
            order: 0,
        };
        let multicast = NicCandidate {
            mac: [0x01, 0x22, 0x33, 0x44, 0x55, 0x04],
            wired: true,
            up: true,
            has_ipv4: true,
            order: 0,
        };

        // 有线 + IPv4 严格优于无线 + IPv4，且忽略多播/无效 MAC
        assert_eq!(
            select_best_mac(&[wifi.clone(), eth.clone(), inactive_eth.clone(), multicast]),
            Some("10:22:33:44:55:02".into())
        );
        // 只有无线有 IPv4 时优先选择有 IPv4 的无线而非无 IPv4 的闲置网口
        assert_eq!(
            select_best_mac(&[inactive_eth.clone(), wifi.clone()]),
            Some("10:22:33:44:55:01".into())
        );
        // 同优先级按 order 升序（如 macOS en0 < en1）
        let en1 = NicCandidate {
            mac: [0x10, 0x22, 0x33, 0x44, 0x55, 0x05],
            order: 1,
            ..eth.clone()
        };
        assert_eq!(
            select_best_mac(&[eth, en1]),
            Some("10:22:33:44:55:05".into())
        );
        assert_eq!(select_best_mac(&[]), None);
    }

    #[test]
    fn usable_lan_ipv4_skips_loopback_unspecified_and_link_local() {
        assert!(is_usable_lan_ipv4(Ipv4Addr::new(192, 168, 1, 10)));
        assert!(is_usable_lan_ipv4(Ipv4Addr::new(10, 17, 0, 50)));
        assert!(!is_usable_lan_ipv4(Ipv4Addr::LOCALHOST));
        assert!(!is_usable_lan_ipv4(Ipv4Addr::UNSPECIFIED));
        assert!(!is_usable_lan_ipv4(Ipv4Addr::new(169, 254, 12, 34)));
    }

    #[test]
    fn detect_primary_mac_returns_valid_normalized_unicast_if_present() {
        if let Some(mac) = detect_primary_mac() {
            let bytes = parse_mac(&mac).expect("detected MAC must parse");
            assert!(
                is_valid_unicast_mac(bytes),
                "detected MAC must be valid unicast: {mac}"
            );
            assert_eq!(normalize_mac(&mac), Ok(mac));
        }
    }

    #[test]
    fn wol_dedup_coalesces_within_cooldown_and_keeps_macs_independent() {
        let mut dedup = WolDedup::new(Duration::from_secs(3));
        let t0 = Instant::now();
        let mac_a = [0xAA, 0xBB, 0xCC, 0xDD, 0xEE, 0x01];
        let mac_b = [0xAA, 0xBB, 0xCC, 0xDD, 0xEE, 0x02];

        assert_eq!(dedup.try_acquire(mac_a, t0), Ok(()));
        // Duplicate within cooldown returns remaining time
        let rem = dedup
            .try_acquire(mac_a, t0 + Duration::from_millis(1200))
            .unwrap_err();
        assert_eq!(rem, Duration::from_millis(1800));
        // Still inside boundary (2999ms)
        assert!(
            dedup
                .try_acquire(mac_a, t0 + Duration::from_millis(2999))
                .is_err()
        );
        // Independent MAC is unaffected
        assert_eq!(
            dedup.try_acquire(mac_b, t0 + Duration::from_millis(100)),
            Ok(())
        );
        // Exact cooldown expiry allows re-send for mac_a
        assert_eq!(dedup.try_acquire(mac_a, t0 + Duration::from_secs(3)), Ok(()));
        // mac_b is still inside its own cooldown until 3100ms
        assert!(
            dedup
                .try_acquire(mac_b, t0 + Duration::from_millis(3050))
                .is_err()
        );
        // Release after failed send unlocks immediate retry
        let t_fail = t0 + Duration::from_secs(10);
        assert_eq!(dedup.try_acquire(mac_a, t_fail), Ok(()));
        dedup.release(mac_a, t_fail);
        assert_eq!(dedup.try_acquire(mac_a, t_fail), Ok(()));
        // Stale release token must not erase a newer reservation
        let t_new = t_fail + Duration::from_millis(50);
        dedup.release(mac_a, t_new);
        assert!(dedup.try_acquire(mac_a, t_new).is_err());
    }

    #[test]
    fn broadcast_targets_filters_loopback_p2p_and_down_interfaces() {
        let mk = |name: &str, ip: Ipv4Addr, mask: Ipv4Addr, status: IfOperStatus, is_p2p: bool| {
            Interface {
                name: name.into(),
                addr: IfAddr::V4(if_addrs::Ifv4Addr {
                    ip,
                    netmask: mask,
                    prefixlen: u32::from(mask).count_ones() as u8,
                    broadcast: None,
                }),
                index: None,
                oper_status: status,
                is_p2p,
                #[cfg(windows)]
                adapter_name: name.into(),
            }
        };
        let ifaces = vec![
            mk(
                "lo0",
                Ipv4Addr::LOCALHOST,
                Ipv4Addr::new(255, 0, 0, 0),
                IfOperStatus::Up,
                false,
            ),
            mk(
                "utun5",
                Ipv4Addr::new(10, 8, 0, 2),
                Ipv4Addr::new(255, 255, 255, 0),
                IfOperStatus::Up,
                true,
            ),
            mk(
                "en2",
                Ipv4Addr::new(192, 168, 50, 10),
                Ipv4Addr::new(255, 255, 255, 0),
                IfOperStatus::Down,
                false,
            ),
            mk(
                "en0",
                Ipv4Addr::new(192, 168, 1, 20),
                Ipv4Addr::new(255, 255, 255, 0),
                IfOperStatus::Up,
                false,
            ),
            mk(
                "en1",
                Ipv4Addr::new(192, 168, 1, 21),
                Ipv4Addr::new(255, 255, 255, 0),
                IfOperStatus::Unknown,
                false,
            ),
            mk(
                "en3",
                Ipv4Addr::new(10, 10, 0, 5),
                Ipv4Addr::new(255, 255, 0, 0),
                IfOperStatus::Unknown,
                false,
            ),
        ];
        let (targets, directed) = broadcast_targets_from(&ifaces);
        assert_eq!(directed, 2);
        assert_eq!(
            targets,
            vec![
                Ipv4Addr::new(192, 168, 1, 255),
                Ipv4Addr::new(10, 10, 255, 255),
                Ipv4Addr::BROADCAST,
            ]
        );
    }
}
