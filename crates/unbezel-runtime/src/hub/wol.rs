//! Same-Personal-Space Wake-on-LAN (`WoL`) magic packet broadcast and local desktop MAC discovery.
//!
//! Security invariants:
//! - Strictly restricted to authenticated, non-paused members of the same `PersonalSpace`.
//! - Rejects zero, broadcast, and multicast MAC addresses (`is_valid_wol_mac`).
//! - Never accepts arbitrary external MACs from untrusted or `CircleMember` peers.

use std::net::{Ipv4Addr, SocketAddrV4, UdpSocket};

#[cfg(any(target_os = "linux", target_os = "macos", target_os = "windows", test))]
use unbezel_proto::MAX_WOL_MAC_ADDRS;
use unbezel_proto::{
    DisplaySpec, MonitorRect, RemoteDisplayInfo, TLV_TAG_DISPLAY_METADATA, TLV_TAG_WOL_MAC_ADDRS,
    build_wol_magic_packet, encode_display_metadata_tlv, encode_wol_macs_tlv, is_valid_wol_mac,
};
use unbezel_transport::QuicNode;

/// Default IEEE Wake-on-LAN UDP destination port.
pub const DEFAULT_WOL_PORT: u16 = 9;

/// Broadcasts a 102-byte Wake-on-LAN magic packet for `mac` to `broadcast_ipv4` (defaulting to
/// `255.255.255.255`) on `port` (normally UDP port 9).
pub fn send_wol_magic_packet_to(
    mac: [u8; 6],
    broadcast_ipv4: Option<[u8; 4]>,
    port: u16,
) -> Result<(), String> {
    if !is_valid_wol_mac(mac) {
        return Err("invalid Wake-on-LAN MAC address".to_owned());
    }
    let packet = build_wol_magic_packet(mac);
    let target_ip = Ipv4Addr::from(broadcast_ipv4.unwrap_or([255, 255, 255, 255]));
    let dest = SocketAddrV4::new(target_ip, port);
    let sock = UdpSocket::bind(SocketAddrV4::new(Ipv4Addr::UNSPECIFIED, 0))
        .map_err(|e| format!("bind WoL UDP socket failed: {e}"))?;
    sock.set_broadcast(true)
        .map_err(|e| format!("enable UDP broadcast failed: {e}"))?;
    let sent = sock
        .send_to(&packet, dest)
        .map_err(|e| format!("send WoL magic packet failed: {e}"))?;
    if sent != packet.len() {
        return Err(format!("short WoL write ({sent}/{} bytes)", packet.len()));
    }
    Ok(())
}

/// Broadcasts a standard UDP/9 Wake-on-LAN magic packet on the local LAN.
pub fn send_wol_magic_packet(mac: [u8; 6], broadcast_ipv4: Option<[u8; 4]>) -> Result<(), String> {
    send_wol_magic_packet_to(mac, broadcast_ipv4, DEFAULT_WOL_PORT)
}

/// Populates Control Protocol v4 handshake TLVs (`TLV_TAG_DISPLAY_METADATA` and
/// `TLV_TAG_WOL_MAC_ADDRS`) on `node` for future peer handshakes.
pub fn advertise_local_v4_tlvs(
    node: &QuicNode,
    display: &DisplaySpec,
    monitors: &[MonitorRect],
    wol_macs: &[[u8; 6]],
) {
    let displays = RemoteDisplayInfo::from_display_and_monitors(display, monitors);
    if let Ok(encoded) = encode_display_metadata_tlv(&displays) {
        node.upsert_local_capability_tlv(TLV_TAG_DISPLAY_METADATA, encoded);
    }
    if let Ok(encoded_macs) = encode_wol_macs_tlv(wol_macs)
        && !encoded_macs.is_empty()
    {
        node.upsert_local_capability_tlv(TLV_TAG_WOL_MAC_ADDRS, encoded_macs);
    }
}

/// Best-effort discovery of local desktop LAN NIC hardware MAC addresses (returns empty on mobile
/// or sandboxed environments without throwing errors).
#[must_use]
pub fn discover_local_lan_macs() -> Vec<[u8; 6]> {
    #[cfg(target_os = "linux")]
    {
        let mut out = Vec::new();
        let Ok(entries) = std::fs::read_dir("/sys/class/net") else {
            return out;
        };
        for entry in entries.flatten() {
            let name = entry.file_name();
            let name = name.to_string_lossy();
            if name == "lo"
                || name.starts_with("docker")
                || name.starts_with("veth")
                || name.starts_with("br-")
                || name.starts_with("tun")
                || name.starts_with("tap")
            {
                continue;
            }
            let Ok(raw) = std::fs::read_to_string(entry.path().join("address")) else {
                continue;
            };
            if let Some(mac) = unbezel_proto::parse_mac_address(&raw)
                && is_valid_wol_mac(mac)
                && !out.contains(&mac)
            {
                out.push(mac);
                if out.len() >= MAX_WOL_MAC_ADDRS {
                    break;
                }
            }
        }
        out
    }
    #[cfg(target_os = "macos")]
    {
        let Ok(output) = std::process::Command::new("/sbin/ifconfig").output() else {
            return Vec::new();
        };
        if !output.status.success() {
            return Vec::new();
        }
        parse_ifconfig_macs(&String::from_utf8_lossy(&output.stdout))
    }
    #[cfg(target_os = "windows")]
    {
        let Ok(output) = std::process::Command::new("getmac")
            .args(["/FO", "CSV", "/NH"])
            .output()
        else {
            return Vec::new();
        };
        if !output.status.success() {
            return Vec::new();
        }
        let mut out = Vec::new();
        for line in String::from_utf8_lossy(&output.stdout).lines() {
            let first = line
                .split(',')
                .next()
                .unwrap_or("")
                .trim()
                .trim_matches('"');
            if let Some(mac) = unbezel_proto::parse_mac_address(first)
                && is_valid_wol_mac(mac)
                && !out.contains(&mac)
            {
                out.push(mac);
                if out.len() >= MAX_WOL_MAC_ADDRS {
                    break;
                }
            }
        }
        out
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos", target_os = "windows")))]
    {
        Vec::new()
    }
}

#[cfg(any(target_os = "macos", test))]
fn parse_ifconfig_macs(stdout: &str) -> Vec<[u8; 6]> {
    let mut out = Vec::new();
    let mut on_physical_iface = false;
    for line in stdout.lines() {
        if !line.starts_with([' ', '\t']) {
            let iface = line.split(':').next().unwrap_or("");
            on_physical_iface = iface.starts_with("en");
            continue;
        }
        if !on_physical_iface {
            continue;
        }
        let trimmed = line.trim();
        if let Some(rest) = trimmed.strip_prefix("ether ") {
            let token = rest.split_whitespace().next().unwrap_or("");
            if let Some(mac) = unbezel_proto::parse_mac_address(token)
                && is_valid_wol_mac(mac)
                && !out.contains(&mac)
            {
                out.push(mac);
                if out.len() >= MAX_WOL_MAC_ADDRS {
                    break;
                }
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wol_magic_packet_dispatches_102_bytes_and_rejects_invalid_macs() {
        assert!(send_wol_magic_packet_to([0; 6], Some([127, 0, 0, 1]), 9).is_err());
        assert!(send_wol_magic_packet_to([0xff; 6], Some([127, 0, 0, 1]), 9).is_err());
        assert!(
            send_wol_magic_packet_to(
                [0x01, 0x00, 0x5e, 0x00, 0x00, 0x01],
                Some([127, 0, 0, 1]),
                9
            )
            .is_err()
        );

        let rx = UdpSocket::bind(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0)).unwrap();
        rx.set_read_timeout(Some(std::time::Duration::from_secs(1)))
            .unwrap();
        let port = rx.local_addr().unwrap().port();
        let mac = [0x02, 0xaa, 0xbb, 0xcc, 0xdd, 0xee];
        send_wol_magic_packet_to(mac, Some([127, 0, 0, 1]), port).unwrap();

        let mut buf = [0u8; 256];
        let n = rx.recv(&mut buf).unwrap();
        assert_eq!(n, 102);
        assert_eq!(&buf[..n], &build_wol_magic_packet(mac));
    }

    #[test]
    fn parse_ifconfig_macs_filters_to_physical_en_interfaces() {
        let sample = "\
lo0: flags=8049<UP,LOOPBACK> mtu 16384
\tinet 127.0.0.1 netmask 0xff000000
en0: flags=8863<UP,BROADCAST,SMART,RUNNING> mtu 1500
\tether 02:11:22:33:44:55
awdl0: flags=8843<UP,BROADCAST> mtu 1500
\tether 02:99:88:77:66:55
en1: flags=8863<UP,BROADCAST> mtu 1500
\tether 02:aa:bb:cc:dd:ee
";
        let macs = parse_ifconfig_macs(sample);
        assert_eq!(
            macs,
            vec![
                [0x02, 0x11, 0x22, 0x33, 0x44, 0x55],
                [0x02, 0xaa, 0xbb, 0xcc, 0xdd, 0xee]
            ]
        );
    }
}
