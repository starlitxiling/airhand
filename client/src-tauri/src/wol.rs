//! Wake-on-LAN（WOL）魔术包构建与局域网广播发送。
//!
//! * 支持常见 MAC 地址格式：`AA:BB:CC:DD:EE:FF`、`AA-BB-CC-DD-EE-FF`、`AABB.CCDD.EEFF`
//!   及 12 位连续十六进制字符串，并规范化为大写冒号分隔格式；
//! * 魔术包固定 102 字节：6 字节 `0xFF` 同步头 + 目标 MAC 地址重复 16 次；
//! * 通过 `if-addrs` 枚举本机所有非回环 IPv4 网卡的子网定向广播地址（跳过 `/32` 点对点隧道掩码）
//!   以及受限广播 `255.255.255.255`，向 UDP 端口 9 和端口 7 发送魔术包。

use std::net::{Ipv4Addr, SocketAddrV4, UdpSocket};

use if_addrs::IfAddr;
use tracing::{debug, info, warn};

const WOL_PORTS: [u16; 2] = [9, 7];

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

/// 校验并规范化 MAC 地址为大写 `AA:BB:CC:DD:EE:FF` 格式。
pub fn normalize_mac(s: &str) -> Result<String, String> {
    let m = parse_mac(s)?;
    Ok(format!(
        "{:02X}:{:02X}:{:02X}:{:02X}:{:02X}:{:02X}",
        m[0], m[1], m[2], m[3], m[4], m[5]
    ))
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

/// 枚举本机所有非回环 IPv4 网卡的定向广播地址并追加 `255.255.255.255`（去重）。
pub fn broadcast_targets() -> Vec<Ipv4Addr> {
    let mut targets = Vec::new();
    match if_addrs::get_if_addrs() {
        Ok(ifaces) => {
            for iface in ifaces {
                if iface.is_loopback() {
                    continue;
                }
                if let IfAddr::V4(v4) = iface.addr
                    && let Some(bcast) = subnet_broadcast(v4.ip, v4.netmask)
                    && !targets.contains(&bcast)
                {
                    targets.push(bcast);
                }
            }
        }
        Err(e) => {
            warn!("couldn't enumerate network interfaces for WOL broadcast: {e}");
        }
    }
    if !targets.contains(&Ipv4Addr::BROADCAST) {
        targets.push(Ipv4Addr::BROADCAST);
    }
    targets
}

/// 向所有局域网广播目标的 UDP 9 / 7 端口发送 WOL 魔术包，返回成功发送的报文数量。
pub fn send(mac: &str) -> Result<usize, String> {
    let bytes = parse_mac(mac)?;
    let normalized = format!(
        "{:02X}:{:02X}:{:02X}:{:02X}:{:02X}:{:02X}",
        bytes[0], bytes[1], bytes[2], bytes[3], bytes[4], bytes[5]
    );
    let packet = magic_packet(bytes);

    let socket = UdpSocket::bind(SocketAddrV4::new(Ipv4Addr::UNSPECIFIED, 0))
        .map_err(|e| format!("failed to bind UDP socket for WOL: {e}"))?;
    socket
        .set_broadcast(true)
        .map_err(|e| format!("failed to enable UDP broadcast for WOL: {e}"))?;

    let targets = broadcast_targets();
    let mut sent = 0usize;
    let mut last_err = None;
    for ip in &targets {
        for port in WOL_PORTS {
            let dest = SocketAddrV4::new(*ip, port);
            match socket.send_to(&packet, dest) {
                Ok(_) => sent += 1,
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
    info!(mac = %normalized, sent, targets = targets.len(), "sent Wake-on-LAN magic packets");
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
}
