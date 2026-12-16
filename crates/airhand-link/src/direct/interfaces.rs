//! 用活动网卡补全直连候选并作为全项目网卡分层打分单一真源。
//! 系统访问中转或公网时选择的出口可能全在 VPN 上；同时开发机常存在 Docker/OrbStack/WSL
//! 等纯本机虚网桥，必须过滤以免挤占候选槽位或向自己发打洞包，但绝不能误杀 Tailscale/ZeroTier/雷电桥接。

use std::collections::{BTreeMap, BTreeSet};
use std::net::{IpAddr, Ipv4Addr, SocketAddr};

use airhand_proto::session::MAX_DIRECT_ADDRS;
use if_addrs::Interface;
use tracing::debug;

/// 网卡分层优先级（数值越小越优先；`Excluded` 直接剔除）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum InterfaceTier {
    /// 物理局域网（RFC1918 / 雷电直连 169.254 / ULA IPv6）
    PhysicalLan = 0,
    /// 物理公网地址
    PhysicalPublic = 1,
    /// Overlay 虚拟组网（Tailscale 100.64/10、ZeroTier、WireGuard、其他点对点隧道）
    Overlay = 2,
    /// 明确识别的本机容器/虚拟机内网桥或代理 Fake-IP 虚网卡（绝不作为对端候选）
    Excluded = 3,
}

fn is_rfc1918(ip: Ipv4Addr) -> bool {
    let [a, b, _, _] = ip.octets();
    a == 10 || (a == 172 && (16..=31).contains(&b)) || (a == 192 && b == 168)
}

fn is_cgnat(ip: Ipv4Addr) -> bool {
    let [a, b, _, _] = ip.octets();
    a == 100 && (64..=127).contains(&b)
}

/// OrbStack (`198.19.248.0/21`) and Clash/Mihomo Fake-IP TUN (`198.18.0.0/15`, RFC 2544 benchmark).
fn is_benchmark_or_orbstack(ip: Ipv4Addr) -> bool {
    let [a, b, _, _] = ip.octets();
    a == 198 && (b == 18 || b == 19)
}

fn is_excluded_name(name_lower: &str) -> bool {
    // Container & Linux/macOS hypervisor local bridges.
    name_lower.starts_with("docker")
        || name_lower.starts_with("br-")
        || name_lower.starts_with("veth")
        || name_lower.starts_with("cni")
        || name_lower.starts_with("flannel")
        || name_lower.starts_with("podman")
        || name_lower.starts_with("virbr")
        || name_lower == "bridge100"
        || name_lower.starts_with("vmenet")
        || name_lower.starts_with("vmnet")
        || name_lower.starts_with("vboxnet")
        || name_lower.starts_with("feth")
        || name_lower.starts_with("anpi")
        || name_lower.starts_with("awdl")
        || name_lower.starts_with("llw")
        || name_lower.starts_with("ap")
        // Windows Hyper-V / WSL / Docker / VMware / VirtualBox virtual switches.
        || name_lower.contains("vethernet (wsl")
        || name_lower.contains("vethernet (default switch")
        || name_lower.contains("vethernet (dockernat")
        || name_lower.contains("vethernet (nat")
        || name_lower.contains("hyper-v virtual")
        || name_lower.contains("virtualbox host-only")
        || name_lower.contains("vmware network adapter")
        || name_lower.contains("npcap loopback")
        || name_lower.contains("teredo")
        || name_lower.contains("isatap")
}

fn is_overlay_name(name_lower: &str) -> bool {
    name_lower.contains("tailscale")
        || name_lower.contains("zerotier")
        || name_lower.starts_with("zt")
        || name_lower.starts_with("wg")
        || name_lower.starts_with("utun")
        || name_lower.starts_with("tun")
        || name_lower.starts_with("tap")
}

/// 对任意网卡与 IP 进行分层打分：统一供直连候选、mDNS 局域网广播与 iPad 副屏使用。
pub fn classify_interface(name: &str, ip: IpAddr, is_p2p: bool) -> InterfaceTier {
    let ip = ip.to_canonical();
    if ip.is_loopback() || !super::usable_ip(ip) {
        return InterfaceTier::Excluded;
    }
    let lower = name.to_ascii_lowercase();
    if is_excluded_name(&lower) {
        return InterfaceTier::Excluded;
    }
    match ip {
        IpAddr::V4(v4) => {
            if is_benchmark_or_orbstack(v4) {
                return InterfaceTier::Excluded;
            }
            if is_cgnat(v4) || is_p2p || is_overlay_name(&lower) {
                return InterfaceTier::Overlay;
            }
            if is_rfc1918(v4) || v4.is_link_local() {
                InterfaceTier::PhysicalLan
            } else {
                InterfaceTier::PhysicalPublic
            }
        }
        IpAddr::V6(v6) => {
            if is_p2p || is_overlay_name(&lower) {
                return InterfaceTier::Overlay;
            }
            // Unique Local Address (fc00::/7) is LAN-scoped.
            if (v6.segments()[0] & 0xfe00) == 0xfc00 {
                InterfaceTier::PhysicalLan
            } else {
                InterfaceTier::PhysicalPublic
            }
        }
    }
}

/// 返回按优先级排好序的可用于局域网通信的本机 IP 列表（剔除容器/VM 虚网桥与 Fake-IP）。
pub(crate) fn usable_lan_ips(interfaces: &[Interface]) -> Vec<IpAddr> {
    let mut ranked = Vec::new();
    for iface in interfaces.iter().filter(|i| i.is_oper_up()) {
        let ip = iface.ip().to_canonical();
        let tier = classify_interface(&iface.name, ip, iface.is_p2p());
        if tier == InterfaceTier::Excluded {
            continue;
        }
        // Prefer IPv4 over IPv6 within the same tier.
        ranked.push((tier, ip.is_ipv6(), ip));
    }
    ranked.sort_unstable();
    let mut seen = BTreeSet::new();
    ranked
        .into_iter()
        .filter_map(|(_, _, ip)| seen.insert(ip).then_some(ip))
        .collect()
}

/// 系统枚举可能阻塞。枚举失败时照样发中转观察到的地址和路由选出的地址。
pub(super) async fn add(out: &mut Vec<SocketAddr>, local: SocketAddr, round: u32) {
    let interfaces = tokio::task::spawn_blocking(if_addrs::get_if_addrs)
        .await
        .map_err(std::io::Error::other)
        .and_then(|r| r);
    match interfaces {
        Ok(interfaces) => append(out, local, round, &interfaces),
        Err(e) => debug!(%e, "couldn't enumerate network interfaces for the direct path"),
    }
}

fn append(out: &mut Vec<SocketAddr>, local: SocketAddr, round: u32, interfaces: &[Interface]) {
    let mut by_interface: BTreeMap<(InterfaceTier, &str), BTreeSet<SocketAddr>> = BTreeMap::new();
    for iface in interfaces.iter().filter(|i| i.is_oper_up()) {
        let ip = iface.ip().to_canonical();
        if ip.is_ipv6() && local.is_ipv4() {
            continue;
        }
        let tier = classify_interface(&iface.name, ip, iface.is_p2p());
        if tier == InterfaceTier::Excluded {
            continue;
        }
        by_interface
            .entry((tier, &iface.name))
            .or_default()
            .insert(SocketAddr::new(ip, local.port()));
    }

    // 每块网卡先取一个地址，再取第二个。同一层里按 Tier（物理 LAN → 物理公网 → Overlay）且 IPv4 优先于 IPv6。
    // 固定顺序也使下一轮可以从上次没发到的地方继续，与系统枚举地址的先后无关。
    let mut extra = Vec::new();
    for ((tier, _), addrs) in by_interface {
        for (ordinal, addr) in addrs.into_iter().enumerate() {
            extra.push((ordinal, tier, addr.is_ipv6(), addr));
        }
    }
    extra.sort_unstable();
    let mut seen: BTreeSet<_> = out.iter().copied().collect();
    extra.retain(|(_, _, _, addr)| seen.insert(*addr));

    let room = MAX_DIRECT_ADDRS - out.len();
    if extra.len() > room {
        let skip = u64::from(round.saturating_sub(1)) * room as u64 % extra.len() as u64;
        extra.rotate_left(skip as usize);
    }
    out.extend(extra.into_iter().take(room).map(|(_, _, _, addr)| addr));
}

#[cfg(test)]
mod tests {
    use super::*;
    use if_addrs::{IfAddr, IfOperStatus, Ifv4Addr, Ifv6Addr};
    use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};

    fn iface(name: &str, ip: &str) -> Interface {
        let addr = match ip.parse().unwrap() {
            IpAddr::V4(ip) => IfAddr::V4(Ifv4Addr {
                ip,
                netmask: Ipv4Addr::UNSPECIFIED,
                prefixlen: 0,
                broadcast: None,
            }),
            IpAddr::V6(ip) => IfAddr::V6(Ifv6Addr {
                ip,
                netmask: Ipv6Addr::UNSPECIFIED,
                prefixlen: 0,
                broadcast: None,
            }),
        };
        Interface {
            name: name.to_owned(),
            addr,
            index: None,
            oper_status: IfOperStatus::Up,
            is_p2p: false,
            #[cfg(windows)]
            adapter_name: name.to_owned(),
        }
    }

    #[test]
    fn a_vpn_default_route_still_offers_the_other_lan_interfaces() {
        let observed = "203.0.113.10:43000".parse().unwrap();
        let vpn = "10.8.0.2:5000".parse().unwrap();
        let mut out = vec![observed, vpn];
        let mut tunnel = iface("vpn", "10.8.0.2");
        tunnel.is_p2p = true;
        let interfaces = [
            tunnel,
            iface("ethernet", "192.168.50.4"),
            iface("ethernet", "::ffff:192.168.50.4"),
            iface("wifi", "fd00::4"),
            iface("wan", "203.0.113.10"),
        ];
        append(&mut out, "[::]:5000".parse().unwrap(), 1, &interfaces);
        assert_eq!(out[..2], [observed, vpn]);
        assert_eq!(out.len(), 5);
        for a in ["192.168.50.4:5000", "[fd00::4]:5000", "203.0.113.10:5000"] {
            assert!(out.contains(&a.parse().unwrap()));
        }
    }

    #[test]
    fn filters_inactive_interfaces_and_unusable_addresses_for_the_socket() {
        let mut down = iface("offline", "192.168.1.4");
        down.oper_status = IfOperStatus::Down;
        let mut interfaces = vec![down];
        for ip in [
            "0.0.0.0",
            "127.0.0.1",
            "224.0.0.1",
            "255.255.255.255",
            "::",
            "::1",
            "ff02::1",
            "fe80::1",
            "169.254.1.2",
            "fd00::2",
        ] {
            interfaces.push(iface("ethernet", ip));
        }
        let mut out = Vec::new();
        append(&mut out, "0.0.0.0:5000".parse().unwrap(), 1, &interfaces);
        let v4 = "169.254.1.2:5000".parse().unwrap();
        assert_eq!(out, [v4]);
        out.clear();
        append(&mut out, "[::]:5000".parse().unwrap(), 1, &interfaces);
        assert_eq!(out, [v4, "[fd00::2]:5000".parse().unwrap()]);
    }

    #[test]
    fn retries_rotate_overflow_without_filling_the_first_offer_with_aliases() {
        let mut interfaces: Vec<_> = (1..=12)
            .map(|n| iface("virtual", &format!("10.0.0.{n}")))
            .collect();
        let lan = "192.168.1.4:5000".parse().unwrap();
        interfaces.push(iface("ethernet", "192.168.1.4"));
        let observed = "203.0.113.7:45000".parse().unwrap();
        let route = "10.8.0.1:5000".parse().unwrap();
        let mut offered = BTreeSet::new();
        for round in 1..=3 {
            let mut out = vec![observed, route];
            append(&mut out, "[::]:5000".parse().unwrap(), round, &interfaces);
            assert_eq!(out.len(), MAX_DIRECT_ADDRS);
            assert_eq!(out[..2], [observed, route]);
            if round == 1 {
                assert!(out.contains(&lan));
            }
            offered.extend(out);
            interfaces.reverse();
        }
        assert_eq!(offered.len(), interfaces.len() + 2);
    }

    #[test]
    fn excludes_docker_orbstack_wsl_fakeip_and_keeps_tailscale_and_thunderbolt() {
        let mut tailscale = iface("utun4", "100.64.0.5");
        tailscale.is_p2p = true;
        let mut fakeip = iface("utun3", "198.18.0.1");
        fakeip.is_p2p = true;
        let interfaces = [
            iface("docker0", "172.17.0.1"),
            iface("br-abc123", "172.18.0.1"),
            iface("bridge100", "192.168.64.1"),
            iface("en7", "198.19.249.2"), // OrbStack subnet
            iface("vEthernet (WSL (Hyper-V firewall))", "172.24.80.1"),
            iface("vmnet8", "192.168.155.1"),
            iface("awdl0", "fe80::1"),
            fakeip,
            tailscale,
            iface("bridge0", "169.254.12.34"), // Thunderbolt Bridge
            iface("en0", "192.168.1.50"),
        ];
        let mut out = Vec::new();
        append(&mut out, "[::]:5000".parse().unwrap(), 1, &interfaces);
        // Physical LAN & Thunderbolt Bridge come before Tailscale overlay; all container/VM/Fake-IP bridges excluded.
        assert_eq!(
            out,
            vec![
                "169.254.12.34:5000".parse().unwrap(),
                "192.168.1.50:5000".parse().unwrap(),
                "100.64.0.5:5000".parse().unwrap(),
            ]
        );
        let lan_ips = usable_lan_ips(&interfaces);
        assert_eq!(
            lan_ips,
            vec![
                "169.254.12.34".parse::<IpAddr>().unwrap(),
                "192.168.1.50".parse::<IpAddr>().unwrap(),
                "100.64.0.5".parse::<IpAddr>().unwrap(),
            ]
        );
    }
}
