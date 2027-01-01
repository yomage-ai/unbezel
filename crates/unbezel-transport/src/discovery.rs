use std::{
    collections::HashMap,
    net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, UdpSocket},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

use mdns_sd::{ServiceDaemon, ServiceEvent, ServiceInfo};
use serde::{Deserialize, Serialize};
use tokio::sync::mpsc;
use unbezel_proto::{APP_VERSION, DeviceId, DeviceInfo, DeviceMode, PROTOCOL_VERSION};

use crate::{error::TransportError, identity::PeerFingerprint, space::DiscoveryProfile};

/// mDNS service type advertised by all `unbezel` nodes on the local network.
pub const UNBEZEL_MDNS_SERVICE_TYPE: &str = "_unbezel._udp.local.";

/// Lightweight UDP LAN broadcast discovery beacon port (fallback when Wi-Fi/enterprise routers
/// drop mDNS 224.0.0.251 multicast or Android `NsdManager` misses announcements).
pub const UNBEZEL_BEACON_PORT: u16 = 45_321;

const fn default_legacy_proto() -> u16 {
    1
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct UdpBeaconPacket {
    v: u8,
    #[serde(default)]
    probe: bool,
    #[serde(default)]
    id: String,
    #[serde(default)]
    name: String,
    #[serde(default)]
    platform: String,
    #[serde(default)]
    fp: String,
    #[serde(default)]
    port: u16,
    #[serde(default)]
    ip: String,
    #[serde(default)]
    ips: Vec<String>,
    #[serde(default = "default_legacy_proto")]
    proto: u16,
    #[serde(default)]
    tea: u8,
    #[serde(default)]
    app_ver: String,
    #[serde(default)]
    owner: String,
    #[serde(default)]
    space_fp: String,
    #[serde(default)]
    mode: String,
    #[serde(default)]
    circles: Vec<String>,
}

/// Peer discovered via zero-config LAN mDNS or UDP beacon.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiscoveredPeer {
    pub device_id: DeviceId,
    pub name: String,
    pub platform: String,
    pub fingerprint: String,
    pub addrs: Vec<SocketAddr>,
    pub protocol_version: u16,
    pub supports_tables: bool,
    pub app_version: String,
    pub owner_label: String,
    pub space_fp: String,
    pub device_mode: DeviceMode,
    pub circle_ids: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DiscoveryEvent {
    PeerFound(DiscoveredPeer),
    PeerRemoved(DeviceId),
}

/// Local network readiness summary produced by [`run_network_doctor`].
#[derive(Debug, Clone)]
pub struct NetworkDiagnostic {
    pub local_lan_ipv4: Option<Ipv4Addr>,
    pub all_lan_ipv4s: Vec<Ipv4Addr>,
    pub preferred_global_ipv6: Option<Ipv6Addr>,
    pub all_candidate_ipv6s: Vec<Ipv6Addr>,
    pub default_gateway_ipv4: Option<Ipv4Addr>,
    pub detected_tun_proxy: bool,
    pub udp_bind_ok: bool,
    pub udp_v6_bind_ok: bool,
    pub mdns_daemon_ok: bool,
    pub notes: Vec<String>,
}

/// Zero-config mDNS + UDP LAN broadcast advertiser and browser for LAN discovery.
pub struct DiscoveryService {
    daemon: ServiceDaemon,
    registered_fullname: Option<String>,
    stop_flag: Arc<AtomicBool>,
    advertised_beacon: Arc<Mutex<Option<Vec<u8>>>>,
    beacon_tx_started: bool,
}

impl std::fmt::Debug for DiscoveryService {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DiscoveryService")
            .field("registered_fullname", &self.registered_fullname)
            .finish_non_exhaustive()
    }
}

impl Drop for DiscoveryService {
    fn drop(&mut self) {
        self.stop_flag.store(true, Ordering::Release);
    }
}

impl DiscoveryService {
    pub fn new() -> Result<Self, TransportError> {
        let daemon = ServiceDaemon::new().map_err(|e| TransportError::Discovery(e.to_string()))?;
        Ok(Self {
            daemon,
            registered_fullname: None,
            stop_flag: Arc::new(AtomicBool::new(false)),
            advertised_beacon: Arc::new(Mutex::new(None)),
            beacon_tx_started: false,
        })
    }

    /// Advertises this node's QUIC port and identity metadata on the LAN via mDNS AND UDP broadcast.
    pub fn advertise(
        &mut self,
        device: &DeviceInfo,
        fingerprint: PeerFingerprint,
        port: u16,
    ) -> Result<(), TransportError> {
        self.advertise_with_profile(device, fingerprint, port, &DiscoveryProfile::default())
    }

    /// Advertises this node's QUIC port, identity, and Space/Circle profile metadata on the LAN.
    pub fn advertise_with_profile(
        &mut self,
        device: &DeviceInfo,
        fingerprint: PeerFingerprint,
        port: u16,
        profile: &DiscoveryProfile,
    ) -> Result<(), TransportError> {
        if let Some(prev) = self.registered_fullname.take() {
            let _ = self.daemon.unregister(&prev);
        }
        let instance = sanitize_instance_name(device.id.as_str());
        let host = format!("{instance}.local.");
        let mut props = HashMap::new();
        props.insert("id".to_owned(), device.id.as_str().to_owned());
        props.insert("name".to_owned(), device.name.clone());
        props.insert("platform".to_owned(), format!("{:?}", device.platform));
        props.insert("fp".to_owned(), fingerprint.short_code());
        if profile.supports_tables {
            props.insert("tea".to_owned(), "1".to_owned());
        }
        props.insert("proto".to_owned(), PROTOCOL_VERSION.to_string());
        props.insert("app_ver".to_owned(), APP_VERSION.to_owned());
        if !profile.owner_label.trim().is_empty() {
            props.insert("owner".to_owned(), profile.owner_label.trim().to_owned());
        }
        if !profile.space_fp.trim().is_empty() {
            props.insert("space_fp".to_owned(), profile.space_fp.trim().to_owned());
        }
        props.insert("mode".to_owned(), profile.device_mode.as_str().to_owned());
        if !profile.circle_ids.is_empty() {
            props.insert("circles".to_owned(), profile.circle_ids.join(","));
        }

        let ranked_ips = detect_all_candidate_ipv4s();
        let ip = ranked_ips
            .first()
            .copied()
            .map_or(IpAddr::V4(Ipv4Addr::LOCALHOST), IpAddr::V4);

        let info = ServiceInfo::new(
            UNBEZEL_MDNS_SERVICE_TYPE,
            &instance,
            &host,
            ip,
            port,
            props,
        )
        .map_err(|e| TransportError::Discovery(e.to_string()))?
        .enable_addr_auto();

        let fullname = info.get_fullname().to_owned();
        self.daemon
            .register(info)
            .map_err(|e| TransportError::Discovery(e.to_string()))?;
        self.registered_fullname = Some(fullname);

        // Update UDP LAN broadcast beacon payload with primary + all ranked multi-NIC candidates
        // (Thunderbolt Bridge, RFC1918 LAN, Tailscale/WireGuard CGNAT) for Happy Eyeballs dialing.
        let pkt = UdpBeaconPacket {
            v: 1,
            probe: false,
            id: device.id.as_str().to_owned(),
            name: device.name.clone(),
            platform: format!("{:?}", device.platform),
            fp: fingerprint.short_code(),
            port,
            ip: ip.to_string(),
            ips: ranked_ips.into_iter().map(|v| v.to_string()).collect(),
            proto: PROTOCOL_VERSION,
            app_ver: APP_VERSION.to_owned(),
            owner: profile.owner_label.clone(),
            space_fp: profile.space_fp.clone(),
            mode: profile.device_mode.as_str().to_owned(),
            circles: profile.circle_ids.clone(),
            tea: u8::from(profile.supports_tables),
        };
        if let Ok(bytes) = serde_json::to_vec(&pkt)
            && let Ok(mut guard) = self.advertised_beacon.lock()
        {
            *guard = Some(bytes);
        }

        if !self.beacon_tx_started {
            self.beacon_tx_started = true;
            let stop = Arc::clone(&self.stop_flag);
            let payload = Arc::clone(&self.advertised_beacon);
            std::thread::Builder::new()
                .name("unbezel-beacon-tx".to_owned())
                .spawn(move || run_udp_beacon_broadcaster(&stop, &payload))
                .ok();
        }
        Ok(())
    }

    /// Stops advertising this node while keeping the browser alive.
    pub fn unadvertise(&mut self) {
        if let Some(prev) = self.registered_fullname.take() {
            let _ = self.daemon.unregister(&prev);
        }
        if let Ok(mut guard) = self.advertised_beacon.lock() {
            *guard = None;
        }
    }

    /// Starts browsing for remote `unbezel` nodes on the LAN (skipping `local_device_id`).
    /// Combines mDNS (`_unbezel._udp.local.`) with UDP LAN broadcast beacons on port 45321.
    #[allow(clippy::too_many_lines)]
    pub fn browse(
        &self,
        local_device_id: DeviceId,
    ) -> Result<mpsc::UnboundedReceiver<DiscoveryEvent>, TransportError> {
        let receiver = self
            .daemon
            .browse(UNBEZEL_MDNS_SERVICE_TYPE)
            .map_err(|e| TransportError::Discovery(e.to_string()))?;

        let (tx, rx) = mpsc::unbounded_channel();

        // Spawn UDP broadcast beacon listener & probe responder alongside mDNS.
        let udp_tx = tx.clone();
        let udp_local_id = local_device_id.clone();
        let udp_stop = Arc::clone(&self.stop_flag);
        let udp_beacon = Arc::clone(&self.advertised_beacon);
        std::thread::Builder::new()
            .name("unbezel-beacon-rx".to_owned())
            .spawn(move || {
                run_udp_beacon_listener(&udp_stop, &udp_local_id, &udp_beacon, &udp_tx);
            })
            .ok();

        std::thread::spawn(move || {
            let mut known_fullnames: HashMap<String, DeviceId> = HashMap::new();
            while let Ok(event) = receiver.recv() {
                match event {
                    ServiceEvent::ServiceResolved(info) => {
                        let id_str = info
                            .get_property_val_str("id")
                            .unwrap_or_else(|| info.get_fullname());
                        let device_id = DeviceId::new(id_str);
                        if device_id == local_device_id {
                            continue;
                        }
                        let name = info
                            .get_property_val_str("name")
                            .unwrap_or(id_str)
                            .to_owned();
                        let platform = info
                            .get_property_val_str("platform")
                            .unwrap_or("Unknown")
                            .to_owned();
                        let fingerprint = info
                            .get_property_val_str("fp")
                            .unwrap_or("unknown")
                            .to_owned();
                        let protocol_version = info
                            .get_property_val_str("proto")
                            .and_then(|s| s.trim().parse::<u16>().ok())
                            .unwrap_or(1);
                        let app_version = info
                            .get_property_val_str("app_ver")
                            .unwrap_or("")
                            .to_owned();
                        let owner_label = info
                            .get_property_val_str("owner")
                            .unwrap_or("")
                            .to_owned();
                        let space_fp = info
                            .get_property_val_str("space_fp")
                            .unwrap_or("")
                            .to_owned();
                        let device_mode = info
                            .get_property_val_str("mode")
                            .map_or(DeviceMode::Personal, DeviceMode::from_str_lossy);
                        let circle_ids = info
                            .get_property_val_str("circles")
                            .map_or_default(|raw| {
                                raw.split(',')
                                    .map(str::trim)
                                    .filter(|s| !s.is_empty())
                                    .map(str::to_owned)
                                    .collect::<Vec<_>>()
                            });
                        let port = info.get_port();
                        let mut addrs: Vec<SocketAddr> = info
                            .get_addresses()
                            .iter()
                            .copied()
                            .filter(|ip| is_usable_remote_ip(*ip))
                            .map(|ip| SocketAddr::new(ip, port))
                            .collect();
                        addrs.sort_by_key(|a| socket_addr_rank(*a));
                        addrs.dedup();

                        if !addrs.is_empty() {
                            known_fullnames
                                .insert(info.get_fullname().to_owned(), device_id.clone());
                            if tx
                                .send(DiscoveryEvent::PeerFound(DiscoveredPeer {
                                    device_id,
                                    name,
                                    platform,
                                    fingerprint,
                                    addrs,
                                    protocol_version,
                                    app_version,
                                    owner_label,
                                    space_fp,
                                    device_mode,
                                    circle_ids,
                                    supports_tables: info.get_property_val_str("tea") == Some("1"),
                                }))
                                .is_err()
                            {
                                break;
                            }
                        }
                    }
                    ServiceEvent::ServiceRemoved(_, fullname) => {
                        if let Some(id) = known_fullnames.remove(&fullname)
                            && tx.send(DiscoveryEvent::PeerRemoved(id)).is_err()
                        {
                            break;
                        }
                    }
                    _ => {}
                }
            }
        });

        Ok(rx)
    }

    pub fn shutdown(self) {
        self.stop_flag.store(true, Ordering::Release);
        if let Some(fullname) = &self.registered_fullname {
            let _ = self.daemon.unregister(fullname);
        }
        let _ = self.daemon.shutdown();
    }
}

fn collect_lan_broadcast_targets() -> Vec<SocketAddr> {
    let mut targets = vec![SocketAddr::from((Ipv4Addr::BROADCAST, UNBEZEL_BEACON_PORT))];
    if let Ok(ifaces) = if_addrs::get_if_addrs() {
        for iface in ifaces {
            if is_excluded_interface(&iface.name) {
                continue;
            }
            if let if_addrs::IfAddr::V4(v4_if) = iface.addr {
                let ip = v4_if.ip;
                if ip.is_loopback()
                    || ip.is_unspecified()
                    || is_tun_fake_ip(ip)
                    || is_cgnat_overlay_ip(ip)
                {
                    continue;
                }
                if ip.is_link_local() && !is_wired_or_bridge_interface(&iface.name) {
                    continue;
                }
                let bcast = v4_if.broadcast.unwrap_or_else(|| {
                    let ip_u = u32::from(ip);
                    let mask_u = u32::from(v4_if.netmask);
                    Ipv4Addr::from(ip_u | !mask_u)
                });
                let sock_addr = SocketAddr::from((bcast, UNBEZEL_BEACON_PORT));
                if !targets.contains(&sock_addr) {
                    targets.push(sock_addr);
                }
            }
        }
    }
    targets
}

fn send_to_lan_broadcast(sock: &UdpSocket, bytes: &[u8]) {
    for target in collect_lan_broadcast_targets() {
        let _ = sock.send_to(bytes, target);
    }
}

fn run_udp_beacon_broadcaster(stop: &AtomicBool, advertised: &Mutex<Option<Vec<u8>>>) {
    let Ok(sock) = UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0)) else {
        return;
    };
    let _ = sock.set_broadcast(true);

    while !stop.load(Ordering::Acquire) {
        let payload = advertised.lock().ok().and_then(|g| g.clone());
        if let Some(bytes) = payload {
            send_to_lan_broadcast(&sock, &bytes);
        }
        // Sleep in 250ms slices so shutdown exits promptly.
        for _ in 0..6 {
            if stop.load(Ordering::Acquire) {
                return;
            }
            std::thread::sleep(Duration::from_millis(250));
        }
    }
}

#[allow(clippy::too_many_lines)]
fn run_udp_beacon_listener(
    stop: &AtomicBool,
    local_device_id: &DeviceId,
    advertised: &Mutex<Option<Vec<u8>>>,
    tx: &mpsc::UnboundedSender<DiscoveryEvent>,
) {
    let Ok(sock) = UdpSocket::bind((Ipv4Addr::UNSPECIFIED, UNBEZEL_BEACON_PORT)) else {
        return;
    };
    let _ = sock.set_broadcast(true);
    let _ = sock.set_read_timeout(Some(Duration::from_millis(500)));

    // Anonymous UDP probe packet: never leaks local device ID/version when hidden on public Wi-Fi.
    let probe_bytes = serde_json::to_vec(&UdpBeaconPacket {
        v: 1,
        probe: true,
        id: String::new(),
        name: String::new(),
        platform: String::new(),
        fp: String::new(),
        port: 0,
        ip: String::new(),
        ips: Vec::new(),
        proto: PROTOCOL_VERSION,
        app_ver: String::new(),
        owner: String::new(),
        space_fp: String::new(),
        mode: String::new(),
        circles: Vec::new(),
        tea: 0,
    })
    .unwrap_or_default();

    let mut ticks_since_probe: u32 = 10;
    let mut buf = [0u8; 2048];
    while !stop.load(Ordering::Acquire) {
        if ticks_since_probe >= 10 && !probe_bytes.is_empty() {
            send_to_lan_broadcast(&sock, &probe_bytes);
            ticks_since_probe = 0;
        }
        match sock.recv_from(&mut buf) {
            Ok((len, src)) => {
                let Ok(pkt) = serde_json::from_slice::<UdpBeaconPacket>(&buf[..len]) else {
                    continue;
                };
                if pkt.v != 1 {
                    continue;
                }
                if pkt.probe {
                    if let Ok(guard) = advertised.lock()
                        && let Some(ref bytes) = *guard
                    {
                        let _ = sock.send_to(bytes, src);
                    }
                    continue;
                }
                if pkt.id.is_empty() || pkt.port == 0 || pkt.id == local_device_id.as_str() {
                    continue;
                }
                let mut addrs = Vec::new();
                if let IpAddr::V4(v4) = src.ip()
                    && is_usable_remote_ipv4(v4)
                {
                    addrs.push(SocketAddr::new(IpAddr::V4(v4), pkt.port));
                }
                for raw_ip in std::iter::once(pkt.ip.as_str()).chain(pkt.ips.iter().map(String::as_str)) {
                    if let Ok(ip) = raw_ip.parse::<Ipv4Addr>()
                        && is_usable_remote_ipv4(ip)
                    {
                        let sa = SocketAddr::new(IpAddr::V4(ip), pkt.port);
                        if !addrs.contains(&sa) {
                            addrs.push(sa);
                        }
                    }
                }
                addrs.sort_by_key(|a| socket_addr_rank(*a));
                if addrs.is_empty() {
                    continue;
                }
                let peer = DiscoveredPeer {
                    device_id: DeviceId::new(pkt.id.as_str()),
                    name: if pkt.name.is_empty() {
                        pkt.id
                    } else {
                        pkt.name
                    },
                    platform: if pkt.platform.is_empty() {
                        "Unknown".to_owned()
                    } else {
                        pkt.platform
                    },
                    fingerprint: if pkt.fp.is_empty() {
                        "unknown".to_owned()
                    } else {
                        pkt.fp
                    },
                    addrs,
                    protocol_version: pkt.proto,
                    app_version: pkt.app_ver,
                    owner_label: pkt.owner,
                    space_fp: pkt.space_fp,
                    device_mode: DeviceMode::from_str_lossy(&pkt.mode),
                    circle_ids: pkt.circles,
                    supports_tables: pkt.tea == 1,
                };
                if tx.send(DiscoveryEvent::PeerFound(peer)).is_err() {
                    break;
                }
            }
            Err(e)
                if matches!(
                    e.kind(),
                    std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                ) =>
            {
                ticks_since_probe = ticks_since_probe.saturating_add(1);
            }
            Err(_) => {
                std::thread::sleep(Duration::from_millis(200));
            }
        }
    }
}

/// Runs a quick local diagnostic checking LAN IPv4 routing, global IPv6 availability, default
/// gateway presence, UDP IPv4/IPv6 socket binding, and mDNS.
pub fn run_network_doctor() -> NetworkDiagnostic {
    let (all_lan_ipv4s, detected_tun_proxy) = collect_lan_ipv4s();
    let local_lan_ipv4 = all_lan_ipv4s.first().copied();
    let all_candidate_ipv6s = detect_all_candidate_ipv6s();
    let preferred_global_ipv6 = detect_preferred_global_ipv6()
        .filter(|ip| all_candidate_ipv6s.contains(ip))
        .or_else(|| {
            all_candidate_ipv6s
                .iter()
                .copied()
                .find(|ip| is_global_unicast_ipv6(*ip))
        });
    let default_gateway_ipv4 = crate::quic::detect_default_gateway_ipv4_sync();
    let udp_bind_ok = UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0)).is_ok();
    let udp_v6_bind_ok = UdpSocket::bind((Ipv6Addr::UNSPECIFIED, 0)).is_ok();
    let mdns_daemon_ok = ServiceDaemon::new().is_ok_and(|d| {
        let _ = d.shutdown();
        true
    });

    let mut notes = Vec::new();
    if detected_tun_proxy {
        notes.push("检测到代理 TUN 虚拟网卡 (198.18.0.0/15)，已自动过滤并优先使用真实局域网 IPv4。".to_owned());
    }
    if local_lan_ipv4.is_none() {
        notes.push("未检测到可用局域网 IPv4，请检查 Wi-Fi / 有线网卡是否已连接。".to_owned());
    }
    if let Some(v6) = preferred_global_ipv6 {
        notes.push(format!(
            "已检测到公网全局 IPv6（{v6}），跨网 P2P 将优先尝试 IPv6 直连。"
        ));
    } else {
        notes.push("未检测到公网全局 IPv6，跨网 P2P 将使用 IPv4 端口映射 / NAT 打洞。".to_owned());
    }
    if !udp_bind_ok {
        notes.push("UDP 端口绑定失败，请检查防火墙或安全软件拦截。".to_owned());
    }
    if !udp_v6_bind_ok {
        notes.push("IPv6 UDP 套接字绑定失败（本机可能已禁用 IPv6 协议栈）。".to_owned());
    }
    if !mdns_daemon_ok {
        notes.push("mDNS 守护进程初始化失败（UDP 5353 可能被占用或策略拦截），仍可通过 `net connect <ip:port>` 直连。".to_owned());
    }
    if local_lan_ipv4.is_some() && udp_bind_ok && mdns_daemon_ok {
        notes.push("本机 UDP / mDNS 就绪。若 Win 与 Mac 仍互相发现不到，请确认：1) 同一 Wi-Fi 未开启 AP 隔离；2) Windows 防火墙设为「专用网络」并放行 unbezel-cli.exe；3) macOS 已允许「本地网络」权限。".to_owned());
    }

    NetworkDiagnostic {
        local_lan_ipv4,
        all_lan_ipv4s,
        preferred_global_ipv6,
        all_candidate_ipv6s,
        default_gateway_ipv4,
        detected_tun_proxy,
        udp_bind_ok,
        udp_v6_bind_ok,
        mdns_daemon_ok,
        notes,
    }
}

/// Returns the best physical routable local IPv4 address ONLY when a proxy TUN adapter
/// (`198.18.0.0/15`, e.g., Clash / Mihomo TUN) is present on the host.
///
/// Binding WAN P2P sockets to the physical LAN IPv4 bypasses userspace TUN packet copying,
/// preserves 1:1 NAT source-port mappings, and prevents Fake-IP TUN routing from breaking
/// direct domestic UDP paths. When no TUN adapter is detected, returns `None` so callers keep
/// `0.0.0.0:0` and defer to the OS routing table.
pub(crate) fn detect_physical_wan_ipv4_if_tun_active() -> Option<Ipv4Addr> {
    let mut raw_ifaces: Vec<(String, Ipv4Addr)> = Vec::new();
    if let Ok(ifaces) = if_addrs::get_if_addrs() {
        for iface in ifaces {
            if let IpAddr::V4(v4) = iface.ip() {
                raw_ifaces.push((iface.name, v4));
            }
        }
    }
    detect_physical_wan_ipv4_from_ifaces(&raw_ifaces)
}

fn detect_physical_wan_ipv4_from_ifaces(ifaces: &[(String, Ipv4Addr)]) -> Option<Ipv4Addr> {
    let has_tun_proxy = ifaces.iter().any(|(_, ip)| is_tun_fake_ip(*ip));
    if !has_tun_proxy {
        return None;
    }
    let mut candidates: Vec<(u8, Ipv4Addr)> = Vec::new();
    for (iface_name, ip) in ifaces {
        let v4 = *ip;
        if is_tun_fake_ip(v4)
            || v4.is_loopback()
            || v4.is_unspecified()
            || v4.is_multicast()
            || v4.is_broadcast()
            || v4.is_link_local()
            || is_cgnat_overlay_ip(v4)
            || is_excluded_interface(iface_name)
            || is_virtual_wan_bypass_interface(iface_name)
        {
            continue;
        }
        let [a, b, ..] = v4.octets();
        let rank = if a == 192 && b == 168 {
            0
        } else if a == 10 {
            1
        } else if a == 172 && matches!(b, 16..=31) {
            2
        } else {
            3
        };
        candidates.push((rank, v4));
    }
    candidates.sort_by_key(|(rank, ip)| (*rank, u32::from(*ip)));
    candidates.into_iter().next().map(|(_, ip)| ip)
}

fn is_virtual_wan_bypass_interface(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    lower.starts_with("bridge")
        || lower.contains("thunderbolt")
        || lower.starts_with("utun")
        || lower.starts_with("tun")
        || lower.starts_with("tap")
        || lower.starts_with("wg")
        || lower.starts_with("tailscale")
        || lower.starts_with("zerotier")
        || lower.starts_with("docker")
        || lower.starts_with("br-")
        || lower.starts_with("virbr")
        || lower.contains("vethernet")
        || lower.contains("wsl")
        || lower.contains("hyper-v")
        || lower.contains("vmware")
        || lower.contains("virtualbox")
        || lower.contains("vbox")
        || lower.contains("loopback")
        || lower.contains("meta")
        || lower.contains("clash")
        || lower.contains("mihomo")
        || lower.contains("wintun")
}

/// Finds the highest-priority local IPv4 candidate (Thunderbolt Bridge / wired P2P / RFC1918 LAN
/// preferred over Tailscale/WireGuard CGNAT overlay, excluding loopback/AWDL/TUN `198.18.0.0/15`).
pub fn detect_local_lan_ipv4() -> Option<Ipv4Addr> {
    collect_lan_ipv4s().0.into_iter().next()
}

/// Returns all ranked local candidate IPv4 addresses (Thunderbolt Bridge, RFC1918 LAN, wired P2P
/// link-local on `bridge*`/`en*`, and Tailscale/WireGuard CGNAT `100.64.0.0/10`).
pub fn detect_all_candidate_ipv4s() -> Vec<Ipv4Addr> {
    collect_lan_ipv4s().0
}

/// Returns `true` when `ip` is a routable global unicast IPv6 address (`2000::/3`), excluding
/// Teredo (`2001:0::/32`), 6to4 (`2002::/16`), documentation (`2001:db8::/32`), and IPv4-mapped.
pub const fn is_global_unicast_ipv6(ip: Ipv6Addr) -> bool {
    let segs = ip.segments();
    let is_2000_slash_3 = (segs[0] & 0xE000) == 0x2000;
    let is_teredo = segs[0] == 0x2001 && segs[1] == 0x0000;
    let is_doc = segs[0] == 0x2001 && segs[1] == 0x0DB8;
    let is_6to4 = segs[0] == 0x2002;
    is_2000_slash_3 && !is_teredo && !is_doc && !is_6to4
}

/// Performs a zero-packet OS routing table lookup to identify the host's preferred active global
/// unicast IPv6 egress address (or `None` when the host has no IPv6 default route).
pub fn detect_preferred_global_ipv6() -> Option<Ipv6Addr> {
    const PROBE_TARGETS: &[Ipv6Addr] = &[
        Ipv6Addr::new(0x2400, 0x3200, 0, 0, 0, 0, 0, 1), // Aliyun public IPv6 DNS
        Ipv6Addr::new(0x2001, 0x4860, 0x4860, 0, 0, 0, 0, 0x8888), // Google public IPv6 DNS
    ];
    for &target in PROBE_TARGETS {
        if let Ok(sock) = UdpSocket::bind(SocketAddr::from((Ipv6Addr::UNSPECIFIED, 0)))
            && sock.connect(SocketAddr::from((target, 53))).is_ok()
            && let Ok(SocketAddr::V6(local)) = sock.local_addr()
            && is_global_unicast_ipv6(*local.ip())
        {
            return Some(*local.ip());
        }
    }
    None
}

/// Returns ranked routable local IPv6 candidate addresses on physical interfaces, preferring the
/// OS-selected default-route global unicast IPv6 first, followed by other global unicast (`2000::/3`)
/// addresses and finally Unique Local Addresses (`fc00::/7`).
pub fn detect_all_candidate_ipv6s() -> Vec<Ipv6Addr> {
    let preferred = detect_preferred_global_ipv6();
    let mut raw_ifaces: Vec<(String, Ipv6Addr)> = Vec::new();
    if let Ok(ifaces) = if_addrs::get_if_addrs() {
        for iface in ifaces {
            if let IpAddr::V6(v6) = iface.ip() {
                raw_ifaces.push((iface.name, v6));
            }
        }
    }
    rank_candidate_ipv6s(&raw_ifaces, preferred)
}

fn rank_candidate_ipv6s(
    ifaces: &[(String, Ipv6Addr)],
    preferred_egress: Option<Ipv6Addr>,
) -> Vec<Ipv6Addr> {
    let mut ranked: Vec<(u8, Ipv6Addr)> = Vec::new();

    for (iface_name, ip) in ifaces {
        let v6 = *ip;
        if v6.is_loopback()
            || v6.is_unspecified()
            || v6.is_multicast()
            || v6.is_unicast_link_local()
            || v6.to_ipv4_mapped().is_some()
            || is_excluded_interface(iface_name)
            || is_virtual_wan_bypass_interface(iface_name)
        {
            continue;
        }
        let rank = if Some(v6) == preferred_egress && is_global_unicast_ipv6(v6) {
            0
        } else if is_global_unicast_ipv6(v6) {
            1
        } else if v6.is_unique_local() {
            2
        } else {
            continue;
        };
        if let Some(existing) = ranked
            .iter_mut()
            .find(|(_, existing_ip)| *existing_ip == v6)
        {
            existing.0 = existing.0.min(rank);
        } else {
            ranked.push((rank, v6));
        }
    }

    ranked.sort_by_key(|(rank, ip)| (*rank, ip.octets()));
    ranked.into_iter().map(|(_, ip)| ip).collect()
}

fn collect_lan_ipv4s() -> (Vec<Ipv4Addr>, bool) {
    let mut raw_ifaces: Vec<(String, Ipv4Addr)> = Vec::new();
    if let Ok(ifaces) = if_addrs::get_if_addrs() {
        for iface in ifaces {
            if let IpAddr::V4(v4) = iface.ip() {
                raw_ifaces.push((iface.name, v4));
            }
        }
    }
    rank_candidate_ipv4s(&raw_ifaces)
}

/// Ranks `(interface_name, ipv4)` candidates, preserving Thunderbolt Bridge & wired P2P link-local
/// (`169.254.x.x` on `bridge*`/`en*`) and Tailscale/WireGuard CGNAT (`100.64.0.0/10`) while
/// filtering loopback, AWDL/virtual interfaces, and proxy TUN fake-IPs (`198.18.0.0/15`).
fn rank_candidate_ipv4s(ifaces: &[(String, Ipv4Addr)]) -> (Vec<Ipv4Addr>, bool) {
    let mut detected_tun = false;
    let mut ranked: Vec<(u8, Ipv4Addr)> = Vec::new();

    for (iface_name, ip) in ifaces {
        let v4 = *ip;
        if is_tun_fake_ip(v4) {
            detected_tun = true;
            continue;
        }
        if v4.is_loopback() || v4.is_unspecified() || v4.is_multicast() || v4.is_broadcast() {
            continue;
        }
        if is_excluded_interface(iface_name) {
            continue;
        }
        if v4.is_link_local() && !is_wired_or_bridge_interface(iface_name) {
            continue;
        }

        let rank = candidate_ipv4_rank(iface_name, v4);
        if let Some(existing) = ranked.iter_mut().find(|(_, existing_ip)| *existing_ip == v4) {
            existing.0 = existing.0.min(rank);
        } else {
            ranked.push((rank, v4));
        }
    }

    ranked.sort_by_key(|(rank, ip)| (*rank, u32::from(*ip)));
    (ranked.into_iter().map(|(_, ip)| ip).collect(), detected_tun)
}

fn is_usable_remote_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => is_usable_remote_ipv4(v4),
        // mdns-sd strips IPv6 scope_id, so link-local fe80::/10 addresses
        // cannot be dialed via SocketAddr without an interface index.
        IpAddr::V6(v6) => {
            !v6.is_loopback() && !v6.is_unspecified() && (v6.segments()[0] & 0xffc0) != 0xfe80
        }
    }
}

const fn is_usable_remote_ipv4(v4: Ipv4Addr) -> bool {
    !v4.is_loopback()
        && !v4.is_unspecified()
        && !v4.is_multicast()
        && !v4.is_broadcast()
        && !is_tun_fake_ip(v4)
}

const fn is_tun_fake_ip(ip: Ipv4Addr) -> bool {
    let [a, b, ..] = ip.octets();
    a == 198 && (b == 18 || b == 19)
}

/// Returns `true` for RFC 6598 Shared Address Space (`100.64.0.0/10`), used by Tailscale/WireGuard.
const fn is_cgnat_overlay_ip(ip: Ipv4Addr) -> bool {
    let [a, b, ..] = ip.octets();
    a == 100 && (b & 0xC0) == 64
}

fn is_excluded_interface(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    lower.starts_with("lo")
        || lower.starts_with("awdl")
        || lower.starts_with("llw")
        || lower.starts_with("anpi")
        || lower.starts_with("ap")
        || lower.starts_with("nan")
        || lower.starts_with("gif")
        || lower.starts_with("stf")
}

fn is_thunderbolt_bridge_interface(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    lower.starts_with("bridge") || lower.contains("thunderbolt")
}

fn is_wired_or_bridge_interface(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    lower.starts_with("bridge")
        || lower.starts_with("en")
        || lower.starts_with("eth")
        || lower.contains("ethernet")
        || lower.contains("thunderbolt")
}

fn candidate_ipv4_rank(iface_name: &str, ip: Ipv4Addr) -> u8 {
    let [a, b, ..] = ip.octets();
    let is_rfc1918 = (a == 192 && b == 168) || a == 10 || (a == 172 && matches!(b, 16..=31));

    // Prefer Thunderbolt Bridge (10–40 Gbps P2P) and RFC1918 LAN over CGNAT overlays.
    if is_thunderbolt_bridge_interface(iface_name) && (ip.is_link_local() || is_rfc1918) {
        0
    } else if a == 192 && b == 168 {
        1
    } else if a == 10 {
        2
    } else if a == 172 && matches!(b, 16..=31) {
        3
    } else if ip.is_link_local() {
        4
    } else if is_cgnat_overlay_ip(ip) {
        6
    } else {
        5
    }
}

const fn socket_addr_rank(addr: SocketAddr) -> u8 {
    match addr.ip() {
        IpAddr::V4(ip) => {
            let [a, b, ..] = ip.octets();
            if a == 192 && b == 168 {
                0
            } else if a == 10 {
                1
            } else if a == 172 && matches!(b, 16..=31) {
                2
            } else if ip.is_link_local() {
                3
            } else if is_cgnat_overlay_ip(ip) {
                5
            } else {
                4
            }
        }
        IpAddr::V6(_) => 6,
    }
}

fn sanitize_instance_name(raw: &str) -> String {
    let cleaned: String = raw
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' {
                c
            } else {
                '-'
            }
        })
        .collect();
    if cleaned.is_empty() {
        "unbezel-node".to_owned()
    } else {
        cleaned
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn multi_nic_ranking_preserves_thunderbolt_lan_and_tailscale_while_filtering_awdl_and_tun() {
        let ifaces = vec![
            ("lo0".to_owned(), Ipv4Addr::LOCALHOST),
            ("utun3".to_owned(), Ipv4Addr::new(198, 18, 0, 1)),
            ("awdl0".to_owned(), Ipv4Addr::new(169, 254, 99, 10)),
            ("llw0".to_owned(), Ipv4Addr::new(169, 254, 88, 20)),
            ("utun2".to_owned(), Ipv4Addr::new(169, 254, 77, 30)),
            ("utun4".to_owned(), Ipv4Addr::new(100, 101, 20, 30)),
            ("en5".to_owned(), Ipv4Addr::new(169, 254, 44, 2)),
            ("en1".to_owned(), Ipv4Addr::new(172, 20, 10, 4)),
            ("en0".to_owned(), Ipv4Addr::new(192, 168, 2, 100)),
            ("bridge0".to_owned(), Ipv4Addr::new(169, 254, 10, 2)),
        ];

        let (ranked, detected_tun) = rank_candidate_ipv4s(&ifaces);
        assert!(detected_tun, "must flag 198.18.0.0/15 proxy TUN");
        assert_eq!(
            ranked,
            vec![
                Ipv4Addr::new(169, 254, 10, 2),  // Thunderbolt Bridge (rank 0)
                Ipv4Addr::new(192, 168, 2, 100), // RFC1918 192.168/16 (rank 1)
                Ipv4Addr::new(172, 20, 10, 4),   // RFC1918 172.16/12 (rank 3)
                Ipv4Addr::new(169, 254, 44, 2),  // Wired P2P en5 link-local (rank 4)
                Ipv4Addr::new(100, 101, 20, 30), // Tailscale/WireGuard CGNAT (rank 6)
            ]
        );
    }

    #[test]
    fn cgnat_overlay_bounds_are_exact_slash_10() {
        assert!(!is_cgnat_overlay_ip(Ipv4Addr::new(100, 63, 255, 255)));
        assert!(is_cgnat_overlay_ip(Ipv4Addr::new(100, 64, 0, 1)));
        assert!(is_cgnat_overlay_ip(Ipv4Addr::new(100, 127, 255, 254)));
        assert!(!is_cgnat_overlay_ip(Ipv4Addr::new(100, 128, 0, 1)));
    }

    #[test]
    fn physical_wan_ipv4_activates_only_when_tun_proxy_present_and_skips_virtual_nics() {
        let no_tun = vec![("Ethernet".to_owned(), Ipv4Addr::new(10, 20, 130, 128))];
        assert_eq!(detect_physical_wan_ipv4_from_ifaces(&no_tun), None);

        let with_clash_tun = vec![
            ("Meta".to_owned(), Ipv4Addr::new(198, 18, 0, 1)),
            ("vEthernet (WSL)".to_owned(), Ipv4Addr::new(172, 25, 16, 1)),
            ("bridge0".to_owned(), Ipv4Addr::new(169, 254, 10, 2)),
            ("tailscale0".to_owned(), Ipv4Addr::new(100, 101, 20, 30)),
            ("Ethernet".to_owned(), Ipv4Addr::new(10, 20, 130, 128)),
        ];
        assert_eq!(
            detect_physical_wan_ipv4_from_ifaces(&with_clash_tun),
            Some(Ipv4Addr::new(10, 20, 130, 128))
        );

        let only_virtual = vec![
            ("Meta".to_owned(), Ipv4Addr::new(198, 18, 0, 1)),
            ("docker0".to_owned(), Ipv4Addr::new(172, 17, 0, 1)),
            ("utun4".to_owned(), Ipv4Addr::new(100, 88, 1, 2)),
        ];
        assert_eq!(detect_physical_wan_ipv4_from_ifaces(&only_virtual), None);
    }

    #[test]
    fn ipv6_candidate_ranking_prefers_default_egress_global_unicast_and_filters_link_local_and_virtual()
     {
        let pref = Ipv6Addr::new(0x240e, 0x390, 0x100, 0x1, 0, 0, 0, 0x42);
        let alt_global = Ipv6Addr::new(0x2409, 0x8a00, 0x200, 0x2, 0, 0, 0, 0x11);
        let ula = Ipv6Addr::new(0xfd12, 0x3456, 0x789a, 1, 0, 0, 0, 1);
        let ifaces = vec![
            ("lo0".to_owned(), Ipv6Addr::LOCALHOST),
            ("en0".to_owned(), Ipv6Addr::new(0xfe80, 0, 0, 0, 1, 2, 3, 4)),
            (
                "utun3".to_owned(),
                Ipv6Addr::new(0x240e, 0x999, 0, 0, 0, 0, 0, 9),
            ),
            (
                "en0".to_owned(),
                Ipv6Addr::new(0x2001, 0x0db8, 0, 0, 0, 0, 0, 1),
            ), // RFC 3849 doc
            (
                "en0".to_owned(),
                Ipv6Addr::new(0x2001, 0x0000, 0, 0, 0, 0, 0, 1),
            ), // Teredo
            ("en0".to_owned(), ula),
            ("en0".to_owned(), alt_global),
            ("en0".to_owned(), pref),
        ];
        assert_eq!(
            rank_candidate_ipv6s(&ifaces, Some(pref)),
            vec![pref, alt_global, ula]
        );

        // Preferred egress owned by a VPN/virtual `utun` interface must be excluded rather than
        // promoted ahead of eligible physical interfaces.
        let vpn_pref = Ipv6Addr::new(0x240e, 0x999, 0, 0, 0, 0, 0, 9);
        assert_eq!(
            rank_candidate_ipv6s(&ifaces, Some(vpn_pref)),
            vec![alt_global, pref, ula]
        );
    }
}
