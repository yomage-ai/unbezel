use std::{
    collections::HashMap,
    net::{IpAddr, Ipv4Addr, SocketAddr, UdpSocket},
};

use mdns_sd::{ServiceDaemon, ServiceEvent, ServiceInfo};
use tokio::sync::mpsc;
use unbezel_proto::{DeviceId, DeviceInfo, PROTOCOL_VERSION};

use crate::{error::TransportError, identity::PeerFingerprint};

/// mDNS service type advertised by all `unbezel` nodes on the local network.
pub const UNBEZEL_MDNS_SERVICE_TYPE: &str = "_unbezel._udp.local.";

/// Peer discovered via zero-config LAN mDNS.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiscoveredPeer {
    pub device_id: DeviceId,
    pub name: String,
    pub platform: String,
    pub fingerprint: String,
    pub addrs: Vec<SocketAddr>,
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
    pub detected_tun_proxy: bool,
    pub udp_bind_ok: bool,
    pub mdns_daemon_ok: bool,
    pub notes: Vec<String>,
}

/// Zero-config mDNS advertiser and browser for LAN discovery.
pub struct DiscoveryService {
    daemon: ServiceDaemon,
    registered_fullname: Option<String>,
}

impl std::fmt::Debug for DiscoveryService {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DiscoveryService")
            .field("registered_fullname", &self.registered_fullname)
            .finish_non_exhaustive()
    }
}

impl DiscoveryService {
    pub fn new() -> Result<Self, TransportError> {
        let daemon = ServiceDaemon::new().map_err(|e| TransportError::Discovery(e.to_string()))?;
        Ok(Self {
            daemon,
            registered_fullname: None,
        })
    }

    /// Advertises this node's QUIC port and identity metadata on the LAN.
    pub fn advertise(
        &mut self,
        device: &DeviceInfo,
        fingerprint: PeerFingerprint,
        port: u16,
    ) -> Result<(), TransportError> {
        let instance = sanitize_instance_name(device.id.as_str());
        let host = format!("{instance}.local.");
        let mut props = HashMap::new();
        props.insert("id".to_owned(), device.id.as_str().to_owned());
        props.insert("name".to_owned(), device.name.clone());
        props.insert("platform".to_owned(), format!("{:?}", device.platform));
        props.insert("fp".to_owned(), fingerprint.short_code());
        props.insert("proto".to_owned(), PROTOCOL_VERSION.to_string());

        let ip = detect_local_lan_ipv4()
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
        Ok(())
    }

    /// Starts browsing for remote `unbezel` nodes on the LAN (skipping `local_device_id`).
    pub fn browse(
        &self,
        local_device_id: DeviceId,
    ) -> Result<mpsc::UnboundedReceiver<DiscoveryEvent>, TransportError> {
        let receiver = self
            .daemon
            .browse(UNBEZEL_MDNS_SERVICE_TYPE)
            .map_err(|e| TransportError::Discovery(e.to_string()))?;

        let (tx, rx) = mpsc::unbounded_channel();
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
                        let port = info.get_port();
                        let mut addrs: Vec<SocketAddr> = info
                            .get_addresses()
                            .iter()
                            .copied()
                            .filter(|ip| match ip {
                                IpAddr::V4(v4) => !v4.is_loopback() && !v4.is_unspecified(),
                                // mdns-sd strips IPv6 scope_id, so link-local fe80::/10 addresses
                                // cannot be dialed via SocketAddr without an interface index.
                                IpAddr::V6(v6) => {
                                    !v6.is_loopback()
                                        && !v6.is_unspecified()
                                        && (v6.segments()[0] & 0xffc0) != 0xfe80
                                }
                            })
                            .map(|ip| SocketAddr::new(ip, port))
                            .collect();
                        // Prefer IPv4 LAN addresses first for predictable Win <-> Mac connectivity.
                        addrs.sort_by_key(|a| !a.is_ipv4());

                        if !addrs.is_empty() {
                            known_fullnames.insert(info.get_fullname().to_owned(), device_id.clone());
                            if tx
                                .send(DiscoveryEvent::PeerFound(DiscoveredPeer {
                                    device_id,
                                    name,
                                    platform,
                                    fingerprint,
                                    addrs,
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
        if let Some(fullname) = self.registered_fullname {
            let _ = self.daemon.unregister(&fullname);
        }
        let _ = self.daemon.shutdown();
    }
}

/// Runs a quick local diagnostic checking LAN IPv4 routing, UDP socket binding, and mDNS.
pub fn run_network_doctor() -> NetworkDiagnostic {
    let (all_lan_ipv4s, detected_tun_proxy) = collect_lan_ipv4s();
    let local_lan_ipv4 = all_lan_ipv4s.first().copied();
    let udp_bind_ok = UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0)).is_ok();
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
    if !udp_bind_ok {
        notes.push("UDP 端口绑定失败，请检查防火墙或安全软件拦截。".to_owned());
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
        detected_tun_proxy,
        udp_bind_ok,
        mdns_daemon_ok,
        notes,
    }
}

/// Finds the preferred real LAN IPv4 address (automatically ignoring loopback, link-local,
/// and proxy TUN fake-IP adapters such as `198.18.0.0/15`).
pub fn detect_local_lan_ipv4() -> Option<Ipv4Addr> {
    collect_lan_ipv4s().0.into_iter().next()
}

fn collect_lan_ipv4s() -> (Vec<Ipv4Addr>, bool) {
    let mut detected_tun = false;
    let mut addrs = Vec::new();

    if let Ok(ifaces) = if_addrs::get_if_addrs() {
        for iface in ifaces {
            if let IpAddr::V4(v4) = iface.ip() {
                if is_tun_fake_ip(v4) {
                    detected_tun = true;
                    continue;
                }
                if v4.is_loopback() || v4.is_link_local() || v4.is_unspecified() {
                    continue;
                }
                if !addrs.contains(&v4) {
                    addrs.push(v4);
                }
            }
        }
    }

    // Prioritize standard RFC1918 LAN ranges (192.168.x.x > 10.x.x.x > 172.16-31.x.x > others).
    addrs.sort_by_key(|ip| lan_ip_rank(*ip));
    (addrs, detected_tun)
}

const fn is_tun_fake_ip(ip: Ipv4Addr) -> bool {
    let [a, b, ..] = ip.octets();
    a == 198 && (b == 18 || b == 19)
}

const fn lan_ip_rank(ip: Ipv4Addr) -> u8 {
    let [a, b, ..] = ip.octets();
    if a == 192 && b == 168 {
        0
    } else if a == 10 {
        1
    } else if a == 172 && matches!(b, 16..=31) {
        2
    } else {
        3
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
