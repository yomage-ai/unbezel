//! Pure safe-Rust automatic LAN gateway UDP port mapping (PCP RFC 6887, NAT-PMP RFC 6886,
//! and `UPnP` IGD SSDP/SOAP).
//!
//! Security & lifecycle properties:
//! - `#![forbid(unsafe_code)]`, zero external crate dependencies.
//! - Resolves the active OS IPv4 default gateway (Linux `/proc/net/route` verifying both
//!   `Destination == 00000000` and `Mask == 00000000`, macOS `/sbin/route -n get default`,
//!   Windows `route print -4 0.0.0.0`), derives the exact OS route-associated local IPv4 address
//!   reaching that gateway (preventing multihomed interface mismatch), validates RFC 1918 bounds,
//!   and fails closed when gateway identity cannot be established.
//! - Restricts all PCP, NAT-PMP, and `UPnP` HTTP/SOAP control traffic strictly to that verified
//!   default gateway IP. (`UPnP` SSDP discovery sends standard multicast `239.255.255.250:1900`
//!   alongside gateway unicast solely for router discovery compatibility, while strictly ignoring
//!   every response whose source IP or `LOCATION` host does not equal the verified default gateway.)
//! - Runs PCP -> NAT-PMP -> `UPnP` IGD sequentially and reconciles confirmed non-public/CGNAT
//!   mappings before aborting fallback so at most one gateway mapping exists per attempt.
//! - Wraps acquired leases in [`OwnedPortMapping`], a unique RAII guard that schedules lock-free
//!   asynchronous deletion whenever a bundle, punched path, cancelled future, or session ends.
//! - Enforces strict HTTP/1.1 framing (<= 8 KiB headers verified at header boundary, exact
//!   `Content-Length` reads, RFC 9112 §7.1 chunked decoding, 64 KiB body cap, truncation/oversize
//!   rejection) and validates complete SOAP action elements inside `<Body>` after stripping XML
//!   comments while rejecting SOAP faults on HTTP 200.

use std::{
    net::{IpAddr, Ipv4Addr, SocketAddr, SocketAddrV4, UdpSocket as StdUdpSocket},
    time::{Duration, Instant},
};

use ring::rand::{SecureRandom, SystemRandom};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpStream, UdpSocket as TokioUdpSocket},
    time::{Instant as TokioInstant, timeout},
};

use super::path::PortMapProtocol;

/// Standard UDP port for both NAT-PMP (RFC 6886) and PCP (RFC 6887).
const NAT_PMP_PCP_PORT: u16 = 5351;
/// Standard SSDP UDP port for `UPnP` IGD discovery.
const SSDP_PORT: u16 = 1900;
/// Standard SSDP multicast destination for `UPnP` IGD discovery.
const SSDP_MULTICAST_ADDR: SocketAddr = SocketAddr::V4(SocketAddrV4::new(
    Ipv4Addr::new(239, 255, 255, 250),
    SSDP_PORT,
));
/// Requested UDP port-mapping lease lifetime (30 minutes).
pub const DEFAULT_PORT_MAP_LIFETIME_SECS: u32 = 1_800;
/// Maximum HTTP header block size accepted from a LAN `UPnP` IGD gateway (8 KiB).
const MAX_UPNP_HEADER_BYTES: usize = 8 * 1024;
/// Maximum HTTP response body size accepted from a LAN `UPnP` IGD gateway (64 KiB).
const MAX_UPNP_HTTP_BYTES: usize = 64 * 1024;

#[derive(Debug, Clone, PartialEq, Eq)]
struct UpnpControlTarget {
    service_type: String,
    control_path: String,
    allow_loopback_for_test: bool,
}

/// Active UDP port mapping lease granted by the local LAN default gateway.
///
/// Retains protocol-specific renewal and deletion metadata (e.g., RFC 6887 PCP mapping nonce,
/// route-associated `local_ipv4`, and `UPnP` SOAP control endpoint) so active sessions can renew
/// leases before expiry and release mappings promptly when ownership ends.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PortMappingLease {
    pub protocol: PortMapProtocol,
    pub gateway: SocketAddr,
    pub internal_port: u16,
    pub external_addr: SocketAddr,
    pub lifetime: Duration,
    pub acquired_at: Instant,
    local_ipv4: Ipv4Addr,
    pcp_nonce: Option<[u8; 12]>,
    upnp_control: Option<UpnpControlTarget>,
}

impl PortMappingLease {
    /// Returns the route-associated local IPv4 address bound to this gateway mapping.
    pub const fn local_ipv4(&self) -> Ipv4Addr {
        self.local_ipv4
    }

    /// Returns `true` when `socket` is an IPv4 socket whose bound port matches `self.internal_port`
    /// and whose bound IP is either unspecified (`0.0.0.0`) or equals `self.local_ipv4`.
    pub fn matches_socket(&self, socket: &StdUdpSocket) -> bool {
        socket.local_addr().is_ok_and(|addr| {
            matches!(
                addr,
                SocketAddr::V4(v4)
                    if v4.port() == self.internal_port
                        && (v4.ip().is_unspecified() || *v4.ip() == self.local_ipv4)
            )
        })
    }

    /// Returns `true` when the granted lease lifetime has fully elapsed.
    pub fn is_expired(&self, now: Instant) -> bool {
        now.saturating_duration_since(self.acquired_at) >= self.lifetime
    }

    /// Returns `true` when more than half of the granted lease lifetime has elapsed and the lease
    /// is still active.
    pub fn needs_renewal(&self, now: Instant) -> bool {
        !self.is_expired(now)
            && now.saturating_duration_since(self.acquired_at) >= self.lifetime / 2
    }

    /// Attempts to renew this mapping on the originating gateway, reusing the original RFC 6887
    /// PCP nonce when applicable.
    ///
    /// Renewal never deletes the currently active mapping on a transient query failure.
    pub async fn renew(&self, op_timeout: Duration) -> Option<Self> {
        let requested_secs =
            self.lifetime
                .as_secs()
                .clamp(1, u64::from(DEFAULT_PORT_MAP_LIFETIME_SECS)) as u32;
        let suggested_ext_port = self.external_addr.port();
        let existing_ext_ip = match self.external_addr.ip() {
            IpAddr::V4(ip) if is_public_ipv4_addr(ip) => Some(ip),
            _ => None,
        };
        match self.protocol {
            PortMapProtocol::Pcp => {
                let nonce = self.pcp_nonce?;
                match try_pcp_map_udp_with_nonce(
                    self.local_ipv4,
                    self.gateway,
                    nonce,
                    self.internal_port,
                    suggested_ext_port,
                    requested_secs,
                    op_timeout,
                    false,
                )
                .await
                {
                    ProtocolMapOutcome::Mapped(lease) => Some(lease),
                    ProtocolMapOutcome::NonPublicWan | ProtocolMapOutcome::Failed => None,
                }
            }
            PortMapProtocol::NatPmp => {
                match try_nat_pmp_map_udp(
                    self.local_ipv4,
                    self.gateway,
                    self.internal_port,
                    suggested_ext_port,
                    requested_secs,
                    op_timeout,
                    false,
                    existing_ext_ip,
                )
                .await
                {
                    ProtocolMapOutcome::Mapped(lease) => Some(lease),
                    ProtocolMapOutcome::NonPublicWan | ProtocolMapOutcome::Failed => None,
                }
            }
            PortMapProtocol::UpnpIgd => {
                let target = self.upnp_control.as_ref()?;
                let control = LanHttpUrl {
                    addr: self.gateway,
                    path: target.control_path.clone(),
                };
                upnp_add_and_query_mapping(
                    &control,
                    &target.service_type,
                    self.local_ipv4,
                    self.internal_port,
                    suggested_ext_port,
                    requested_secs,
                    op_timeout,
                    target.allow_loopback_for_test,
                    false,
                    existing_ext_ip,
                )
                .await
            }
        }
    }

    /// Releases (deletes) this port mapping on the originating gateway within `op_timeout`.
    ///
    /// Returns `true` when the gateway explicitly acknowledged deletion.
    pub async fn release(&self, op_timeout: Duration) -> bool {
        let budget = op_timeout.clamp(Duration::from_millis(80), Duration::from_millis(1_500));
        match self.protocol {
            PortMapProtocol::Pcp => {
                let Some(nonce) = self.pcp_nonce else {
                    return false;
                };
                pcp_delete_udp_mapping(
                    self.local_ipv4,
                    self.gateway,
                    nonce,
                    self.internal_port,
                    budget,
                )
                .await
            }
            PortMapProtocol::NatPmp => {
                nat_pmp_delete_udp_mapping(
                    self.local_ipv4,
                    self.gateway,
                    self.internal_port,
                    budget,
                )
                .await
            }
            PortMapProtocol::UpnpIgd => {
                let Some(ref target) = self.upnp_control else {
                    return false;
                };
                let control = LanHttpUrl {
                    addr: self.gateway,
                    path: target.control_path.clone(),
                };
                upnp_delete_mapping(
                    &control,
                    &target.service_type,
                    self.external_addr.port(),
                    budget,
                )
                .await
            }
        }
    }
}

/// Unique RAII owner for a live [`PortMappingLease`].
///
/// Guarantees that any unused, cancelled, or dropped mapping across discovery -> punching ->
/// handshake -> session lifecycle automatically schedules lock-free asynchronous cleanup on the
/// gateway.
#[derive(Debug)]
pub(crate) struct OwnedPortMapping(Option<PortMappingLease>);

impl OwnedPortMapping {
    pub(crate) const fn new(lease: PortMappingLease) -> Self {
        Self(Some(lease))
    }

    pub(crate) const fn lease(&self) -> Option<&PortMappingLease> {
        self.0.as_ref()
    }

    pub(crate) fn replace(&mut self, renewed: PortMappingLease) {
        // Replaces metadata for the same refreshed mapping without deleting it on the gateway.
        self.0 = Some(renewed);
    }

    pub(crate) async fn release_now(mut self, op_timeout: Duration) -> bool {
        match self.0.take() {
            Some(lease) => lease.release(op_timeout).await,
            None => false,
        }
    }
}

impl Drop for OwnedPortMapping {
    fn drop(&mut self) {
        if let Some(lease) = self.0.take() {
            spawn_release_port_mapping(lease);
        }
    }
}

/// Spawns a bounded asynchronous cleanup task for an unused [`PortMappingLease`] when a Tokio
/// runtime handle is active. Safe to call from `Drop` (acquires no locks and never panics).
pub(crate) fn spawn_release_port_mapping(lease: PortMappingLease) {
    if let Ok(handle) = tokio::runtime::Handle::try_current() {
        handle.spawn(async move {
            let _ = lease.release(Duration::from_millis(400)).await;
        });
    }
}

#[derive(Debug)]
enum ProtocolMapOutcome {
    Mapped(PortMappingLease),
    /// Gateway confirmed its WAN address is non-public (e.g. CGNAT / double NAT) and any created
    /// mapping was reconciled; do not probe additional protocols on the same gateway.
    NonPublicWan,
    Failed,
}

const fn is_rfc1918_ipv4(ip: Ipv4Addr) -> bool {
    let [a, b, ..] = ip.octets();
    a == 10 || (a == 172 && matches!(b, 16..=31)) || (a == 192 && b == 168)
}

const fn is_public_ipv4_addr(ip: Ipv4Addr) -> bool {
    let [a, b, ..] = ip.octets();
    !ip.is_loopback()
        && !ip.is_unspecified()
        && !ip.is_private()
        && !ip.is_link_local()
        && !ip.is_multicast()
        && !ip.is_broadcast()
        && !ip.is_documentation()
        && !(a == 198 && (b == 18 || b == 19))
        && !(a == 100 && (b & 0xC0) == 64)
}

// ---------------------------------------------------------------------------
// OS Default IPv4 Gateway & Route-Associated Local IPv4 Discovery
// ---------------------------------------------------------------------------

/// Parses Linux `/proc/net/route` and returns the lowest-metric active `0.0.0.0/0` default gateway.
///
/// Requires BOTH `Destination == 00000000` AND `Mask == 00000000` plus `RTF_UP | RTF_GATEWAY` so
/// more-specific zero-based routes (e.g. `0.0.0.0/1` VPN split-routes) are never misclassified as
/// the physical LAN default gateway.
#[allow(dead_code)]
pub(crate) fn parse_linux_proc_net_route(contents: &str) -> Option<Ipv4Addr> {
    let mut best: Option<(u32, Ipv4Addr)> = None;
    for line in contents.lines().skip(1) {
        let cols: Vec<&str> = line.split_whitespace().collect();
        if cols.len() < 8 {
            continue;
        }
        // Destination == 00000000 AND Mask == 00000000 (true default route 0.0.0.0/0).
        if cols[1] != "00000000" || cols[7] != "00000000" {
            continue;
        }
        let Ok(flags) = u32::from_str_radix(cols[3], 16) else {
            continue;
        };
        if (flags & 0x3) != 0x3 {
            continue;
        }
        let Ok(gw_raw) = u32::from_str_radix(cols[2], 16) else {
            continue;
        };
        let gw = Ipv4Addr::from(gw_raw.to_ne_bytes());
        if gw.is_unspecified() {
            continue;
        }
        let metric = cols[6].parse::<u32>().unwrap_or(u32::MAX);
        if best.is_none_or(|(best_m, _)| metric < best_m) {
            best = Some((metric, gw));
        }
    }
    best.map(|(_, gw)| gw)
}

/// Parses macOS `/sbin/route -n get default` output for its IPv4 default gateway.
#[allow(dead_code)]
pub(crate) fn parse_macos_route_get_default(output: &str) -> Option<Ipv4Addr> {
    for line in output.lines() {
        if let Some((key, val)) = line.split_once(':')
            && key.trim().eq_ignore_ascii_case("gateway")
            && let Ok(ip) = val.trim().parse::<Ipv4Addr>()
            && !ip.is_unspecified()
        {
            return Some(ip);
        }
    }
    None
}

/// Parses Windows `route print -4 0.0.0.0` output and returns the lowest-metric default gateway.
#[allow(dead_code)]
pub(crate) fn parse_windows_route_print(output: &str) -> Option<Ipv4Addr> {
    let mut best: Option<(u32, Ipv4Addr)> = None;
    for line in output.lines() {
        let cols: Vec<&str> = line.split_whitespace().collect();
        if cols.len() < 5 {
            continue;
        }
        if cols[0] == "0.0.0.0" && cols[1] == "0.0.0.0" {
            let Ok(gw) = cols[2].parse::<Ipv4Addr>() else {
                continue;
            };
            if gw.is_unspecified() {
                continue;
            }
            let metric = cols[4].parse::<u32>().unwrap_or(u32::MAX);
            if best.is_none_or(|(best_m, _)| metric < best_m) {
                best = Some((metric, gw));
            }
        }
    }
    best.map(|(_, gw)| gw)
}

/// Performs a zero-packet OS route lookup to determine the exact local IPv4 address on the
/// interface that routes to `gateway_ip`.
fn detect_route_local_ipv4_for_gateway(gateway_ip: Ipv4Addr) -> Option<Ipv4Addr> {
    let sock = StdUdpSocket::bind(SocketAddr::from((Ipv4Addr::UNSPECIFIED, 0))).ok()?;
    sock.connect(SocketAddr::from((gateway_ip, NAT_PMP_PCP_PORT)))
        .ok()?;
    match sock.local_addr().ok()? {
        SocketAddr::V4(v4) => {
            let ip = *v4.ip();
            (is_rfc1918_ipv4(ip) && ip != gateway_ip).then_some(ip)
        }
        SocketAddr::V6(_) => None,
    }
}

/// Resolves `(route_local_ipv4, verified_gateway_ipv4)` for the active OS IPv4 default gateway,
/// failing closed (`None`) whenever gateway identity or its matching local RFC 1918 interface IP
/// cannot be verified.
async fn detect_verified_gateway_and_local_ip(
    required_local_ipv4: Option<Ipv4Addr>,
    budget: Duration,
) -> Option<(Ipv4Addr, Ipv4Addr)> {
    let gw = query_os_default_gateway_ipv4(budget).await?;
    if !is_rfc1918_ipv4(gw) {
        return None;
    }
    let route_local = detect_route_local_ipv4_for_gateway(gw)?;
    if let Some(required) = required_local_ipv4
        && required != route_local
    {
        // Caller's bound socket is pinned to a different interface than the default gateway's LAN.
        return None;
    }
    Some((route_local, gw))
}

#[cfg(any(target_os = "linux", target_os = "android"))]
async fn query_os_default_gateway_ipv4(_budget: Duration) -> Option<Ipv4Addr> {
    let raw = tokio::fs::read_to_string("/proc/net/route").await.ok()?;
    parse_linux_proc_net_route(&raw)
}

#[cfg(target_os = "macos")]
async fn query_os_default_gateway_ipv4(budget: Duration) -> Option<Ipv4Addr> {
    let mut cmd = tokio::process::Command::new("/sbin/route");
    cmd.args(["-n", "get", "default"])
        .kill_on_drop(true)
        .stdin(std::process::Stdio::null())
        .stderr(std::process::Stdio::null());
    let output = timeout(budget.min(Duration::from_millis(180)), cmd.output())
        .await
        .ok()?
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let text = String::from_utf8_lossy(&output.stdout);
    parse_macos_route_get_default(&text)
}

#[cfg(target_os = "windows")]
async fn query_os_default_gateway_ipv4(budget: Duration) -> Option<Ipv4Addr> {
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    let mut cmd = tokio::process::Command::new("route");
    cmd.args(["print", "-4", "0.0.0.0"])
        .creation_flags(CREATE_NO_WINDOW)
        .kill_on_drop(true)
        .stdin(std::process::Stdio::null())
        .stderr(std::process::Stdio::null());
    let output = timeout(budget.min(Duration::from_millis(200)), cmd.output())
        .await
        .ok()?
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let text = String::from_utf8_lossy(&output.stdout);
    parse_windows_route_print(&text)
}

#[cfg(not(any(
    target_os = "linux",
    target_os = "android",
    target_os = "macos",
    target_os = "windows"
)))]
#[allow(clippy::unused_async)]
async fn query_os_default_gateway_ipv4(_budget: Duration) -> Option<Ipv4Addr> {
    // Sandboxed platforms (e.g. iOS) cannot reliably inspect the routing table in pure safe Rust:
    // fail closed instead of guessing arbitrary LAN addresses.
    None
}

/// Synchronous OS IPv4 default-gateway lookup for blocking network diagnostics (`run_network_doctor`).
///
/// Reuses the exact same strict route-table parsers as [`query_os_default_gateway_ipv4`] and
/// validates RFC 1918 bounds.
#[cfg(any(target_os = "linux", target_os = "android"))]
pub(crate) fn detect_default_gateway_ipv4_sync() -> Option<Ipv4Addr> {
    let raw = std::fs::read_to_string("/proc/net/route").ok()?;
    parse_linux_proc_net_route(&raw).filter(|gw| is_rfc1918_ipv4(*gw))
}

#[cfg(target_os = "macos")]
pub(crate) fn detect_default_gateway_ipv4_sync() -> Option<Ipv4Addr> {
    let output = std::process::Command::new("/sbin/route")
        .args(["-n", "get", "default"])
        .stdin(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let text = String::from_utf8_lossy(&output.stdout);
    parse_macos_route_get_default(&text).filter(|gw| is_rfc1918_ipv4(*gw))
}

#[cfg(target_os = "windows")]
pub(crate) fn detect_default_gateway_ipv4_sync() -> Option<Ipv4Addr> {
    use std::os::windows::process::CommandExt as _;
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    let output = std::process::Command::new("route")
        .args(["print", "-4", "0.0.0.0"])
        .creation_flags(CREATE_NO_WINDOW)
        .stdin(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let text = String::from_utf8_lossy(&output.stdout);
    parse_windows_route_print(&text).filter(|gw| is_rfc1918_ipv4(*gw))
}

#[cfg(not(any(
    target_os = "linux",
    target_os = "android",
    target_os = "macos",
    target_os = "windows"
)))]
pub(crate) fn detect_default_gateway_ipv4_sync() -> Option<Ipv4Addr> {
    None
}

/// Attempts to acquire a single automatic UDP port mapping on the verified LAN default gateway for
/// `(local_ipv4, local_port)`.
///
/// Protocols are tried sequentially (PCP RFC 6887 -> NAT-PMP RFC 6886 -> `UPnP` IGD) strictly
/// against the verified default gateway IP.
pub async fn try_map_udp_port(
    local_ipv4: Ipv4Addr,
    local_port: u16,
    overall_timeout: Duration,
) -> Option<PortMappingLease> {
    if local_port == 0 || !is_rfc1918_ipv4(local_ipv4) {
        return None;
    }
    let mut owned = try_map_udp_port_owned(Some(local_ipv4), local_port, overall_timeout).await?;
    owned.0.take()
}

/// Internal RAII-guarded gateway mapping acquisition used by [`super::p2p::P2pPathBundle`].
///
/// When `explicit_bind_ipv4` is `None` (socket bound to `0.0.0.0:local_port`), derives the exact
/// local RFC 1918 interface IP routing to the verified default gateway so multihomed hosts never
/// advertise an unrelated interface (e.g. Thunderbolt Bridge) to the router.
pub(crate) async fn try_map_udp_port_owned(
    explicit_bind_ipv4: Option<Ipv4Addr>,
    local_port: u16,
    overall_timeout: Duration,
) -> Option<OwnedPortMapping> {
    if local_port == 0 {
        return None;
    }
    if let Some(ip) = explicit_bind_ipv4
        && !is_rfc1918_ipv4(ip)
    {
        return None;
    }
    let budget = overall_timeout.clamp(Duration::from_millis(120), Duration::from_millis(2_500));
    let deadline = TokioInstant::now() + budget;

    let (route_local_ipv4, gateway_ip) =
        detect_verified_gateway_and_local_ip(explicit_bind_ipv4, budget).await?;
    let lease =
        try_map_udp_port_on_gateway(route_local_ipv4, gateway_ip, local_port, deadline).await?;
    Some(OwnedPortMapping::new(lease))
}

async fn try_map_udp_port_on_gateway(
    local_ipv4: Ipv4Addr,
    gateway_ip: Ipv4Addr,
    local_port: u16,
    deadline: TokioInstant,
) -> Option<PortMappingLease> {
    let gw_pcp_addr = SocketAddr::new(IpAddr::V4(gateway_ip), NAT_PMP_PCP_PORT);

    // 1. PCP (RFC 6887) — 1 RTT (~1-5ms on LAN).
    let rem = deadline.saturating_duration_since(TokioInstant::now());
    if rem >= Duration::from_millis(40) {
        match try_pcp_map_udp_outcome(
            local_ipv4,
            gw_pcp_addr,
            local_port,
            DEFAULT_PORT_MAP_LIFETIME_SECS,
            rem.min(Duration::from_millis(160)),
        )
        .await
        {
            ProtocolMapOutcome::Mapped(lease) => return Some(lease),
            ProtocolMapOutcome::NonPublicWan => return None,
            ProtocolMapOutcome::Failed => {}
        }
    }

    // 2. NAT-PMP (RFC 6886) — 1 RTT (~1-5ms on LAN).
    let rem = deadline.saturating_duration_since(TokioInstant::now());
    if rem >= Duration::from_millis(40) {
        match try_nat_pmp_map_udp(
            local_ipv4,
            gw_pcp_addr,
            local_port,
            local_port,
            DEFAULT_PORT_MAP_LIFETIME_SECS,
            rem.min(Duration::from_millis(150)),
            true,
            None,
        )
        .await
        {
            ProtocolMapOutcome::Mapped(lease) => return Some(lease),
            ProtocolMapOutcome::NonPublicWan => return None,
            ProtocolMapOutcome::Failed => {}
        }
    }

    // 3. UPnP IGD (strictly filtered to `gateway_ip`).
    let rem = deadline.saturating_duration_since(TokioInstant::now());
    if rem >= Duration::from_millis(60) {
        return try_upnp_igd_map_udp(
            local_ipv4,
            gateway_ip,
            local_port,
            DEFAULT_PORT_MAP_LIFETIME_SECS,
            rem,
        )
        .await;
    }

    None
}

// ---------------------------------------------------------------------------
// PCP (RFC 6887) MAP opcode
// ---------------------------------------------------------------------------

/// Encodes a 60-byte RFC 6887 PCP `MAP` request for UDP `internal_port`.
pub(crate) fn encode_pcp_map_request(
    client_ip: Ipv4Addr,
    nonce: [u8; 12],
    internal_port: u16,
    suggested_external_port: u16,
    lifetime_secs: u32,
) -> [u8; 60] {
    let mut pkt = [0u8; 60];
    pkt[0] = 2; // PCP version 2
    pkt[1] = 1; // R=0 (request), Opcode=1 (MAP)
    pkt[4..8].copy_from_slice(&lifetime_secs.to_be_bytes());
    // Client IP as IPv4-mapped IPv6 (`::ffff:a.b.c.d`)
    pkt[18] = 0xFF;
    pkt[19] = 0xFF;
    pkt[20..24].copy_from_slice(&client_ip.octets());
    // MAP opcode-specific payload (36 bytes at offset 24..60)
    pkt[24..36].copy_from_slice(&nonce);
    pkt[36] = 17; // UDP protocol number
    pkt[40..42].copy_from_slice(&internal_port.to_be_bytes());
    pkt[42..44].copy_from_slice(&suggested_external_port.to_be_bytes());
    // Suggested external IP: unspecified IPv4-mapped `::ffff:0.0.0.0`
    pkt[54] = 0xFF;
    pkt[55] = 0xFF;
    pkt
}

/// Decodes a 60-byte RFC 6887 PCP `MAP` response verifying nonce, opcode, protocol, and result code.
///
/// When `allow_zero_lifetime` is `true`, accepts `lifetime == 0` (used for RFC 6887 §15.1 deletion).
pub(crate) fn decode_pcp_map_response(
    pkt: &[u8],
    expected_nonce: [u8; 12],
    expected_internal_port: u16,
    allow_zero_lifetime: bool,
) -> Option<(SocketAddr, u32)> {
    if pkt.len() < 60 {
        return None;
    }
    if pkt[0] != 2 || pkt[1] != (0x80 | 1) || pkt[3] != 0 {
        return None;
    }
    let lifetime = u32::from_be_bytes([pkt[4], pkt[5], pkt[6], pkt[7]]);
    if !allow_zero_lifetime && lifetime == 0 {
        return None;
    }
    if pkt[24..36] != expected_nonce || pkt[36] != 17 {
        return None;
    }
    let internal_port = u16::from_be_bytes([pkt[40], pkt[41]]);
    let external_port = u16::from_be_bytes([pkt[42], pkt[43]]);
    if internal_port != expected_internal_port {
        return None;
    }
    if !allow_zero_lifetime && external_port == 0 {
        return None;
    }
    if pkt[44..54] != [0u8; 10] || pkt[54] != 0xFF || pkt[55] != 0xFF {
        return None;
    }
    let ext_ip = Ipv4Addr::new(pkt[56], pkt[57], pkt[58], pkt[59]);
    Some((SocketAddr::new(IpAddr::V4(ext_ip), external_port), lifetime))
}

#[cfg(test)]
pub(crate) async fn try_pcp_map_udp(
    local_ipv4: Ipv4Addr,
    gateway: SocketAddr,
    internal_port: u16,
    lifetime_secs: u32,
    op_timeout: Duration,
) -> Option<PortMappingLease> {
    match try_pcp_map_udp_outcome(
        local_ipv4,
        gateway,
        internal_port,
        lifetime_secs,
        op_timeout,
    )
    .await
    {
        ProtocolMapOutcome::Mapped(lease) => Some(lease),
        ProtocolMapOutcome::NonPublicWan | ProtocolMapOutcome::Failed => None,
    }
}

async fn try_pcp_map_udp_outcome(
    local_ipv4: Ipv4Addr,
    gateway: SocketAddr,
    internal_port: u16,
    lifetime_secs: u32,
    op_timeout: Duration,
) -> ProtocolMapOutcome {
    let mut nonce = [0u8; 12];
    if SystemRandom::new().fill(&mut nonce).is_err() {
        return ProtocolMapOutcome::Failed;
    }
    try_pcp_map_udp_with_nonce(
        local_ipv4,
        gateway,
        nonce,
        internal_port,
        internal_port,
        lifetime_secs,
        op_timeout,
        true,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
async fn try_pcp_map_udp_with_nonce(
    local_ipv4: Ipv4Addr,
    gateway: SocketAddr,
    nonce: [u8; 12],
    internal_port: u16,
    suggested_external_port: u16,
    lifetime_secs: u32,
    op_timeout: Duration,
    delete_on_non_public: bool,
) -> ProtocolMapOutcome {
    let req = encode_pcp_map_request(
        local_ipv4,
        nonce,
        internal_port,
        suggested_external_port,
        lifetime_secs,
    );
    let Ok(sock) = TokioUdpSocket::bind(SocketAddr::new(IpAddr::V4(local_ipv4), 0)).await else {
        return ProtocolMapOutcome::Failed;
    };
    if sock.send_to(&req, gateway).await.is_err() {
        return ProtocolMapOutcome::Failed;
    }
    let mut buf = [0u8; 128];
    let deadline = TokioInstant::now() + op_timeout;
    while TokioInstant::now() < deadline {
        let rem = deadline.saturating_duration_since(TokioInstant::now());
        match timeout(rem, sock.recv_from(&mut buf)).await {
            Ok(Ok((n, src))) if src == gateway => {
                if let Some((external_addr, lifetime)) =
                    decode_pcp_map_response(&buf[..n], nonce, internal_port, false)
                {
                    if matches!(external_addr.ip(), IpAddr::V4(ip) if is_public_ipv4_addr(ip)) {
                        return ProtocolMapOutcome::Mapped(PortMappingLease {
                            protocol: PortMapProtocol::Pcp,
                            gateway,
                            internal_port,
                            external_addr,
                            lifetime: Duration::from_secs(u64::from(lifetime)),
                            acquired_at: Instant::now(),
                            local_ipv4,
                            pcp_nonce: Some(nonce),
                            upnp_control: None,
                        });
                    }
                    // Router created a mapping behind a private/CGNAT WAN: reconcile immediately!
                    if delete_on_non_public {
                        let _ = pcp_delete_udp_mapping(
                            local_ipv4,
                            gateway,
                            nonce,
                            internal_port,
                            Duration::from_millis(200),
                        )
                        .await;
                    }
                    return ProtocolMapOutcome::NonPublicWan;
                }
                return ProtocolMapOutcome::Failed;
            }
            Ok(Ok(_)) => {}
            _ => break,
        }
    }
    ProtocolMapOutcome::Failed
}

async fn pcp_delete_udp_mapping(
    local_ipv4: Ipv4Addr,
    gateway: SocketAddr,
    nonce: [u8; 12],
    internal_port: u16,
    op_timeout: Duration,
) -> bool {
    let req = encode_pcp_map_request(local_ipv4, nonce, internal_port, 0, 0);
    let Ok(sock) = TokioUdpSocket::bind(SocketAddr::new(IpAddr::V4(local_ipv4), 0)).await else {
        return false;
    };
    if sock.send_to(&req, gateway).await.is_err() {
        return false;
    }
    let mut buf = [0u8; 128];
    let deadline = TokioInstant::now() + op_timeout;
    while TokioInstant::now() < deadline {
        let rem = deadline.saturating_duration_since(TokioInstant::now());
        match timeout(rem, sock.recv_from(&mut buf)).await {
            Ok(Ok((n, src))) if src == gateway => {
                return decode_pcp_map_response(&buf[..n], nonce, internal_port, true)
                    .is_some_and(|(_, lifetime)| lifetime == 0);
            }
            Ok(Ok(_)) => {}
            _ => break,
        }
    }
    false
}

// ---------------------------------------------------------------------------
// NAT-PMP (RFC 6886)
// ---------------------------------------------------------------------------

/// Encodes a 12-byte RFC 6886 NAT-PMP UDP mapping request.
pub(crate) fn encode_nat_pmp_map_request(
    internal_port: u16,
    suggested_external_port: u16,
    lifetime_secs: u32,
) -> [u8; 12] {
    let mut pkt = [0u8; 12];
    pkt[0] = 0; // version 0
    pkt[1] = 1; // opcode 1 = map UDP
    pkt[4..6].copy_from_slice(&internal_port.to_be_bytes());
    pkt[6..8].copy_from_slice(&suggested_external_port.to_be_bytes());
    pkt[8..12].copy_from_slice(&lifetime_secs.to_be_bytes());
    pkt
}

/// Decodes a 12-byte NAT-PMP external IPv4 response (`version=0, opcode=128`).
pub(crate) fn decode_nat_pmp_ext_ip_response(pkt: &[u8]) -> Option<Ipv4Addr> {
    if pkt.len() < 12 || pkt[0] != 0 || pkt[1] != 128 {
        return None;
    }
    let result_code = u16::from_be_bytes([pkt[2], pkt[3]]);
    if result_code != 0 {
        return None;
    }
    Some(Ipv4Addr::new(pkt[8], pkt[9], pkt[10], pkt[11]))
}

/// Decodes a 16-byte NAT-PMP UDP map response (`version=0, opcode=129`).
pub(crate) fn decode_nat_pmp_map_response(
    pkt: &[u8],
    expected_internal_port: u16,
    allow_zero_lifetime: bool,
) -> Option<(u16, u32)> {
    if pkt.len() < 16 || pkt[0] != 0 || pkt[1] != 129 {
        return None;
    }
    let result_code = u16::from_be_bytes([pkt[2], pkt[3]]);
    if result_code != 0 {
        return None;
    }
    let internal_port = u16::from_be_bytes([pkt[8], pkt[9]]);
    let external_port = u16::from_be_bytes([pkt[10], pkt[11]]);
    let lifetime = u32::from_be_bytes([pkt[12], pkt[13], pkt[14], pkt[15]]);
    if internal_port != expected_internal_port {
        return None;
    }
    if !allow_zero_lifetime && (external_port == 0 || lifetime == 0) {
        return None;
    }
    Some((external_port, lifetime))
}

#[allow(clippy::too_many_arguments)]
async fn try_nat_pmp_map_udp(
    local_ipv4: Ipv4Addr,
    gateway: SocketAddr,
    internal_port: u16,
    suggested_external_port: u16,
    lifetime_secs: u32,
    op_timeout: Duration,
    delete_on_non_public: bool,
    fallback_ext_ip: Option<Ipv4Addr>,
) -> ProtocolMapOutcome {
    let Ok(sock) = TokioUdpSocket::bind(SocketAddr::new(IpAddr::V4(local_ipv4), 0)).await else {
        return ProtocolMapOutcome::Failed;
    };
    let ext_ip_req = [0u8, 0u8]; // version 0, opcode 0 (External Address)
    let map_req = encode_nat_pmp_map_request(internal_port, suggested_external_port, lifetime_secs);
    if sock.send_to(&ext_ip_req, gateway).await.is_err()
        || sock.send_to(&map_req, gateway).await.is_err()
    {
        return ProtocolMapOutcome::Failed;
    }

    let mut ext_ip: Option<Ipv4Addr> = None;
    let mut mapped: Option<(u16, u32)> = None;
    let mut buf = [0u8; 64];
    let deadline = TokioInstant::now() + op_timeout;
    while TokioInstant::now() < deadline && (ext_ip.is_none() || mapped.is_none()) {
        let rem = deadline.saturating_duration_since(TokioInstant::now());
        match timeout(rem, sock.recv_from(&mut buf)).await {
            Ok(Ok((n, src))) if src == gateway => {
                if ext_ip.is_none()
                    && let Some(ip) = decode_nat_pmp_ext_ip_response(&buf[..n])
                {
                    ext_ip = Some(ip);
                }
                if mapped.is_none()
                    && let Some(pair) = decode_nat_pmp_map_response(&buf[..n], internal_port, false)
                {
                    mapped = Some(pair);
                }
            }
            Ok(Ok(_)) => {}
            _ => break,
        }
    }

    let Some((external_port, lifetime)) = mapped else {
        if ext_ip.is_some_and(|ip| !is_public_ipv4_addr(ip)) {
            return ProtocolMapOutcome::NonPublicWan;
        }
        return ProtocolMapOutcome::Failed;
    };

    if let Some(ip) = ext_ip {
        if !is_public_ipv4_addr(ip) {
            if delete_on_non_public {
                let _ = nat_pmp_delete_udp_mapping(
                    local_ipv4,
                    gateway,
                    internal_port,
                    Duration::from_millis(200),
                )
                .await;
            }
            return ProtocolMapOutcome::NonPublicWan;
        }
        return ProtocolMapOutcome::Mapped(PortMappingLease {
            protocol: PortMapProtocol::NatPmp,
            gateway,
            internal_port,
            external_addr: SocketAddr::new(IpAddr::V4(ip), external_port),
            lifetime: Duration::from_secs(u64::from(lifetime)),
            acquired_at: Instant::now(),
            local_ipv4,
            pcp_nonce: None,
            upnp_control: None,
        });
    }

    // During renewal (`fallback_ext_ip.is_some()`), keep the refreshed mapping if the external-IP
    // query packet dropped transiently; never delete an active mapping during renewal!
    if let Some(prev_ip) = fallback_ext_ip.filter(|ip| is_public_ipv4_addr(*ip)) {
        return ProtocolMapOutcome::Mapped(PortMappingLease {
            protocol: PortMapProtocol::NatPmp,
            gateway,
            internal_port,
            external_addr: SocketAddr::new(IpAddr::V4(prev_ip), external_port),
            lifetime: Duration::from_secs(u64::from(lifetime)),
            acquired_at: Instant::now(),
            local_ipv4,
            pcp_nonce: None,
            upnp_control: None,
        });
    }

    if delete_on_non_public {
        let _ = nat_pmp_delete_udp_mapping(
            local_ipv4,
            gateway,
            internal_port,
            Duration::from_millis(200),
        )
        .await;
    }
    ProtocolMapOutcome::Failed
}

async fn nat_pmp_delete_udp_mapping(
    local_ipv4: Ipv4Addr,
    gateway: SocketAddr,
    internal_port: u16,
    op_timeout: Duration,
) -> bool {
    let Ok(sock) = TokioUdpSocket::bind(SocketAddr::new(IpAddr::V4(local_ipv4), 0)).await else {
        return false;
    };
    let del_req = encode_nat_pmp_map_request(internal_port, 0, 0);
    if sock.send_to(&del_req, gateway).await.is_err() {
        return false;
    }
    let mut buf = [0u8; 64];
    let deadline = TokioInstant::now() + op_timeout;
    while TokioInstant::now() < deadline {
        let rem = deadline.saturating_duration_since(TokioInstant::now());
        match timeout(rem, sock.recv_from(&mut buf)).await {
            Ok(Ok((n, src))) if src == gateway => {
                return decode_nat_pmp_map_response(&buf[..n], internal_port, true)
                    .is_some_and(|(_, lifetime)| lifetime == 0);
            }
            Ok(Ok(_)) => {}
            _ => break,
        }
    }
    false
}

// ---------------------------------------------------------------------------
// UPnP IGD (verified-gateway SSDP M-SEARCH + strict bounded HTTP/1.1 & SOAP)
// ---------------------------------------------------------------------------

/// Parsed HTTP URL strictly constrained to a literal private LAN IPv4 host.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct LanHttpUrl {
    pub addr: SocketAddr,
    pub path: String,
}

/// Parses an `http://<ipv4>[:port][/path]` URL, rejecting non-HTTP schemes, hostnames, and
/// non-RFC1918 destinations (anti-SSRF). When `allow_loopback_for_test` is `true`, `127.0.0.1`
/// is permitted for deterministic unit tests.
pub(crate) fn parse_lan_http_url(url: &str, allow_loopback_for_test: bool) -> Option<LanHttpUrl> {
    let trimmed = url.trim();
    let rest = trimmed
        .strip_prefix("http://")
        .or_else(|| trimmed.strip_prefix("HTTP://"))?;
    let (authority, path) = match rest.find('/') {
        Some(idx) => (&rest[..idx], &rest[idx..]),
        None => (rest, "/"),
    };
    if authority.is_empty() || authority.contains('@') || path.contains(['\r', '\n', ' ']) {
        return None;
    }
    let (host_str, port) = match authority.rsplit_once(':') {
        Some((h, p)) => (h, p.parse::<u16>().ok()?),
        None => (authority, 80),
    };
    if port == 0 {
        return None;
    }
    let ip: Ipv4Addr = host_str.parse().ok()?;
    let allowed = is_rfc1918_ipv4(ip) || (allow_loopback_for_test && ip.is_loopback());
    if !allowed {
        return None;
    }
    Some(LanHttpUrl {
        addr: SocketAddr::new(IpAddr::V4(ip), port),
        path: path.to_owned(),
    })
}

pub(crate) fn extract_ssdp_location(response: &str) -> Option<&str> {
    for line in response.lines() {
        if let Some((name, value)) = line.split_once(':')
            && name.trim().eq_ignore_ascii_case("location")
        {
            let v = value.trim();
            if !v.is_empty() {
                return Some(v);
            }
        }
    }
    None
}

/// Filters an SSDP response so ONLY responses originating from `expected_gateway` AND whose
/// `LOCATION` URL resolves to that exact same IPv4 address are accepted.
pub(crate) fn parse_verified_gateway_ssdp_location(
    response: &str,
    src: SocketAddr,
    expected_gateway: Ipv4Addr,
    allow_loopback_for_test: bool,
) -> Option<LanHttpUrl> {
    if src.ip() != IpAddr::V4(expected_gateway) {
        return None;
    }
    let raw_loc = extract_ssdp_location(response)?;
    let parsed = parse_lan_http_url(raw_loc, allow_loopback_for_test)?;
    (parsed.addr.ip() == IpAddr::V4(expected_gateway)).then_some(parsed)
}

/// Extracts `(service_type, control_url_path)` for `WANIPConnection` or `WANPPPConnection`
/// from a `UPnP` IGD device description XML document without any external XML parser.
pub(crate) fn parse_upnp_igd_control_url(xml: &str) -> Option<(String, String)> {
    const SERVICE_TYPES: &[&str] = &[
        "urn:schemas-upnp-org:service:WANIPConnection:2",
        "urn:schemas-upnp-org:service:WANIPConnection:1",
        "urn:schemas-upnp-org:service:WANPPPConnection:1",
    ];

    let stripped = strip_xml_comments(xml)?;
    let mut search_from = 0usize;
    while let Some(rel_start) = stripped[search_from..].find("<service>") {
        let start = search_from + rel_start;
        let Some(rel_end) = stripped[start..].find("</service>") else {
            break;
        };
        let block = &stripped[start..start + rel_end];
        if let Some(st) = extract_xml_tag_value(block, "serviceType")
            && SERVICE_TYPES.contains(&st)
            && let Some(ctrl) = extract_xml_tag_value(block, "controlURL")
        {
            return Some((st.to_owned(), ctrl.to_owned()));
        }
        search_from = start + rel_end + "</service>".len();
    }
    None
}

pub(crate) fn extract_xml_tag_value<'a>(xml: &'a str, tag: &str) -> Option<&'a str> {
    let open = format!("<{tag}>");
    let close = format!("</{tag}>");
    let start = xml.find(&open)? + open.len();
    let end = start + xml[start..].find(&close)?;
    let val = xml[start..end].trim();
    (!val.is_empty()).then_some(val)
}

/// Removes `<!-- ... -->` XML comments; returns `None` on unclosed comment blocks.
fn strip_xml_comments(xml: &str) -> Option<String> {
    let mut out = String::with_capacity(xml.len());
    let mut rest = xml;
    while let Some(start) = rest.find("<!--") {
        out.push_str(&rest[..start]);
        let after = &rest[start + 4..];
        let end = after.find("-->")?;
        rest = &after[end + 3..];
    }
    out.push_str(rest);
    Some(out)
}

/// Extracts the inner content of a `<Body>` / `<prefix:Body>` SOAP element.
fn extract_soap_body(xml: &str) -> Option<&str> {
    let bytes = xml.as_bytes();
    let mut offset = 0usize;
    while let Some(rel) = xml[offset..].find('<') {
        let lt = offset + rel;
        let after_lt = lt + 1;
        let gt_rel = xml[after_lt..].find('>')?;
        let gt = after_lt + gt_rel;
        let tag_inner = xml[after_lt..gt].trim();
        if !tag_inner.starts_with('/') && !tag_inner.starts_with('?') && !tag_inner.ends_with('/') {
            let tag_name = tag_inner.split_whitespace().next().unwrap_or("");
            let local_name = tag_name
                .rsplit_once(':')
                .map_or(tag_name, |(_, local)| local);
            if local_name.eq_ignore_ascii_case("Body") {
                let close_tag = format!("</{tag_name}>");
                if let Some(end_rel) = xml[gt + 1..].find(&close_tag) {
                    return Some(&xml[gt + 1..gt + 1 + end_rel]);
                }
                // Also tolerate case-insensitive closing local `Body` match when prefix matches.
                let lower_rest = xml[gt + 1..].to_ascii_lowercase();
                let lower_close = close_tag.to_ascii_lowercase();
                if let Some(end_rel) = lower_rest.find(&lower_close) {
                    return Some(&xml[gt + 1..gt + 1 + end_rel]);
                }
                return None;
            }
        }
        offset = gt + 1;
        if offset >= bytes.len() {
            break;
        }
    }
    None
}

/// Validates that a `UPnP` SOAP XML response contains a complete expected action response element
/// inside `<Body>...</Body>` (either self-closing `<u:ActionResponse .../>` or paired
/// `<u:ActionResponse ...>...</u:ActionResponse>`), after stripping XML comments and rejecting
/// any SOAP/UPnP fault elements.
pub(crate) fn is_valid_soap_action_response(xml: &str, action_response_name: &str) -> bool {
    let Some(stripped) = strip_xml_comments(xml) else {
        return false;
    };
    let Some(body) = extract_soap_body(&stripped) else {
        return false;
    };
    let lower_body = body.to_ascii_lowercase();
    if lower_body.contains(":fault")
        || lower_body.contains("<fault")
        || lower_body.contains("<upnperror")
        || lower_body.contains("<errorcode")
    {
        return false;
    }

    let mut offset = 0usize;
    while let Some(rel) = body[offset..].find('<') {
        let lt = offset + rel;
        let after_lt = lt + 1;
        let Some(gt_rel) = body[after_lt..].find('>') else {
            return false;
        };
        let gt = after_lt + gt_rel;
        let raw_tag = body[after_lt..gt].trim();
        if !raw_tag.starts_with('/') && !raw_tag.starts_with('?') {
            let self_closing = raw_tag.ends_with('/');
            let trimmed = raw_tag.trim_end_matches('/').trim();
            let full_name = trimmed.split_whitespace().next().unwrap_or("");
            let local_name = full_name
                .rsplit_once(':')
                .map_or(full_name, |(_, local)| local);
            if local_name == action_response_name {
                if self_closing {
                    return true;
                }
                let close_tag = format!("</{full_name}>");
                if body[gt + 1..].contains(&close_tag) {
                    return true;
                }
            }
        }
        offset = gt + 1;
    }
    false
}

fn resolve_control_path(
    base_path: &str,
    control_url: &str,
    base_addr: SocketAddr,
    allow_loopback: bool,
) -> Option<LanHttpUrl> {
    if control_url.starts_with("http://") || control_url.starts_with("HTTP://") {
        let parsed = parse_lan_http_url(control_url, allow_loopback)?;
        // Pin control requests strictly to the same LAN gateway IP that served the description.
        return (parsed.addr.ip() == base_addr.ip()).then_some(parsed);
    }
    if control_url.contains(['\r', '\n', ' ']) {
        return None;
    }
    let path = if control_url.starts_with('/') {
        control_url.to_owned()
    } else {
        let dir = base_path.rsplit_once('/').map_or("/", |(prefix, _)| prefix);
        if dir.is_empty() || dir == "/" {
            format!("/{control_url}")
        } else {
            format!("{dir}/{control_url}")
        }
    };
    Some(LanHttpUrl {
        addr: base_addr,
        path,
    })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum HttpBodyFraming {
    ContentLength(usize),
    Chunked,
    CloseDelimited,
}

fn parse_http_response_head(head_bytes: &[u8]) -> Option<(u16, HttpBodyFraming)> {
    let head_str = std::str::from_utf8(head_bytes).ok()?;
    let mut lines = head_str.split("\r\n");
    let status_line = lines.next()?;
    let mut status_parts = status_line.split_whitespace();
    let version = status_parts.next()?;
    if !version.starts_with("HTTP/1.") {
        return None;
    }
    let code = status_parts.next()?.parse::<u16>().ok()?;

    let mut content_length: Option<usize> = None;
    let mut chunked = false;
    for line in lines {
        if line.is_empty() {
            continue;
        }
        let (name, raw_val) = line.split_once(':')?;
        let name = name.trim();
        let val = raw_val.trim();
        if name.eq_ignore_ascii_case("transfer-encoding") {
            let lower = val.to_ascii_lowercase();
            let encodings: Vec<&str> = lower
                .split(',')
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .collect();
            if encodings.last() != Some(&"chunked") || encodings.iter().any(|&enc| enc != "chunked")
            {
                return None;
            }
            chunked = true;
        } else if name.eq_ignore_ascii_case("content-length") {
            let len = val.parse::<usize>().ok()?;
            if len > MAX_UPNP_HTTP_BYTES {
                return None;
            }
            if let Some(prev) = content_length
                && prev != len
            {
                return None;
            }
            content_length = Some(len);
        }
    }

    let framing = if chunked {
        if content_length.is_some() {
            return None;
        }
        HttpBodyFraming::Chunked
    } else if let Some(len) = content_length {
        HttpBodyFraming::ContentLength(len)
    } else {
        HttpBodyFraming::CloseDelimited
    };
    Some((code, framing))
}

/// Strictly decodes an RFC 9112 §7.1 `Transfer-Encoding: chunked` body up to `max_bytes`,
/// returning `None` on malformed hex sizes, missing CRLFs, truncated chunks, missing terminator,
/// or payloads exceeding `max_bytes`.
pub(crate) fn decode_http_chunked_body(raw: &[u8], max_bytes: usize) -> Option<Vec<u8>> {
    let mut out = Vec::new();
    let mut pos = 0usize;
    loop {
        let crlf_rel = raw[pos..].windows(2).position(|w| w == b"\r\n")?;
        let size_line = std::str::from_utf8(&raw[pos..pos + crlf_rel]).ok()?;
        let size_hex = size_line.split(';').next().unwrap_or(size_line).trim();
        if size_hex.is_empty() {
            return None;
        }
        let chunk_size = usize::from_str_radix(size_hex, 16).ok()?;
        pos += crlf_rel + 2;

        if chunk_size == 0 {
            if raw[pos..].starts_with(b"\r\n") {
                return Some(out);
            }
            let _ = raw[pos..].windows(4).position(|w| w == b"\r\n\r\n")?;
            return Some(out);
        }

        let new_len = out.len().checked_add(chunk_size)?;
        if new_len > max_bytes {
            return None;
        }
        let data_end = pos.checked_add(chunk_size)?;
        if data_end.checked_add(2)? > raw.len() {
            return None;
        }
        if &raw[data_end..data_end + 2] != b"\r\n" {
            return None;
        }
        out.extend_from_slice(&raw[pos..data_end]);
        pos = data_end + 2;
    }
}

/// Strict bounded HTTP/1.1 exchange enforcing <= 8 KiB header boundary, exact `Content-Length`
/// reads, RFC 9112 chunked decoding, and rejection of truncated or oversized bodies.
async fn http_exchange_bounded(
    addr: SocketAddr,
    request_bytes: &[u8],
    op_timeout: Duration,
) -> Option<(u16, String)> {
    timeout(op_timeout, async {
        let mut stream = TcpStream::connect(addr).await.ok()?;
        stream.write_all(request_bytes).await.ok()?;
        let _ = stream.shutdown().await;

        let mut buf = Vec::with_capacity(4096);
        let mut scratch = vec![0u8; 2048];
        let header_end = loop {
            if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                if pos > MAX_UPNP_HEADER_BYTES {
                    return None;
                }
                break pos;
            }
            if buf.len() > MAX_UPNP_HEADER_BYTES + 3 {
                return None;
            }
            let n = stream.read(&mut scratch).await.ok()?;
            if n == 0 {
                return None;
            }
            buf.extend_from_slice(&scratch[..n]);
        };

        let (code, framing) = parse_http_response_head(&buf[..header_end])?;
        let mut body_raw = buf.split_off(header_end + 4);

        let body_bytes = match framing {
            HttpBodyFraming::ContentLength(expected_len) => {
                while body_raw.len() < expected_len {
                    let rem = expected_len - body_raw.len();
                    let to_read = rem.min(scratch.len());
                    let n = stream.read(&mut scratch[..to_read]).await.ok()?;
                    if n == 0 {
                        return None;
                    }
                    body_raw.extend_from_slice(&scratch[..n]);
                }
                body_raw.truncate(expected_len);
                body_raw
            }
            HttpBodyFraming::Chunked => {
                let max_wire = MAX_UPNP_HTTP_BYTES + 8 * 1024;
                loop {
                    if body_raw.len() > max_wire {
                        return None;
                    }
                    if let Some(decoded) = decode_http_chunked_body(&body_raw, MAX_UPNP_HTTP_BYTES)
                    {
                        break decoded;
                    }
                    let n = stream.read(&mut scratch).await.ok()?;
                    if n == 0 {
                        return None;
                    }
                    body_raw.extend_from_slice(&scratch[..n]);
                }
            }
            HttpBodyFraming::CloseDelimited => {
                loop {
                    if body_raw.len() > MAX_UPNP_HTTP_BYTES {
                        return None;
                    }
                    let n = stream.read(&mut scratch).await.ok()?;
                    if n == 0 {
                        break;
                    }
                    if body_raw.len() + n > MAX_UPNP_HTTP_BYTES {
                        return None;
                    }
                    body_raw.extend_from_slice(&scratch[..n]);
                }
                body_raw
            }
        };

        let body = String::from_utf8(body_bytes).ok()?;
        Some((code, body))
    })
    .await
    .ok()
    .flatten()
}

#[allow(clippy::too_many_arguments)]
async fn upnp_add_and_query_mapping(
    control: &LanHttpUrl,
    service_type: &str,
    local_ipv4: Ipv4Addr,
    internal_port: u16,
    external_port: u16,
    lifetime_secs: u32,
    op_timeout: Duration,
    allow_loopback_for_test: bool,
    delete_on_ext_ip_failure: bool,
    fallback_ext_ip: Option<Ipv4Addr>,
) -> Option<PortMappingLease> {
    let deadline = TokioInstant::now() + op_timeout;

    // 1. AddPortMapping (UDP internal_port -> external_port)
    let add_body = format!(
        "<?xml version=\"1.0\"?>\
         <s:Envelope xmlns:s=\"http://schemas.xmlsoap.org/soap/envelope/\" s:encodingStyle=\"http://schemas.xmlsoap.org/soap/encoding/\">\
         <s:Body><u:AddPortMapping xmlns:u=\"{service_type}\">\
         <NewRemoteHost></NewRemoteHost>\
         <NewExternalPort>{external_port}</NewExternalPort>\
         <NewProtocol>UDP</NewProtocol>\
         <NewInternalPort>{internal_port}</NewInternalPort>\
         <NewInternalClient>{local_ipv4}</NewInternalClient>\
         <NewEnabled>1</NewEnabled>\
         <NewPortMappingDescription>Unbezel P2P</NewPortMappingDescription>\
         <NewLeaseDuration>{lifetime_secs}</NewLeaseDuration>\
         </u:AddPortMapping></s:Body></s:Envelope>"
    );
    let add_req = format!(
        "POST {} HTTP/1.1\r\nHost: {}\r\nContent-Type: text/xml; charset=\"utf-8\"\r\nSOAPACTION: \"{service_type}#AddPortMapping\"\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{add_body}",
        control.path,
        control.addr,
        add_body.len()
    );
    let rem = deadline.saturating_duration_since(TokioInstant::now());
    let (add_status, add_xml) =
        http_exchange_bounded(control.addr, add_req.as_bytes(), rem).await?;
    if add_status != 200 || !is_valid_soap_action_response(&add_xml, "AddPortMappingResponse") {
        return None;
    }

    // 2. GetExternalIPAddress
    let ext_body = format!(
        "<?xml version=\"1.0\"?>\
         <s:Envelope xmlns:s=\"http://schemas.xmlsoap.org/soap/envelope/\" s:encodingStyle=\"http://schemas.xmlsoap.org/soap/encoding/\">\
         <s:Body><u:GetExternalIPAddress xmlns:u=\"{service_type}\"/></s:Body></s:Envelope>"
    );
    let ext_req = format!(
        "POST {} HTTP/1.1\r\nHost: {}\r\nContent-Type: text/xml; charset=\"utf-8\"\r\nSOAPACTION: \"{service_type}#GetExternalIPAddress\"\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{ext_body}",
        control.path,
        control.addr,
        ext_body.len()
    );
    let rem = deadline.saturating_duration_since(TokioInstant::now());
    let queried_ext_ip = match http_exchange_bounded(control.addr, ext_req.as_bytes(), rem).await {
        Some((200, ext_xml))
            if is_valid_soap_action_response(&ext_xml, "GetExternalIPAddressResponse") =>
        {
            extract_xml_tag_value(&ext_xml, "NewExternalIPAddress")
                .and_then(|s| s.parse::<Ipv4Addr>().ok())
                .filter(|ip| is_public_ipv4_addr(*ip))
        }
        _ => None,
    };

    let ext_ip = match queried_ext_ip {
        Some(ip) => ip,
        None => {
            // During active renewal (`delete_on_ext_ip_failure == false`), keep the refreshed
            // mapping with the previously verified public IP on transient GetExternalIPAddress
            // errors instead of deleting the live mapping serving the session!
            if !delete_on_ext_ip_failure
                && let Some(prev) = fallback_ext_ip.filter(|ip| is_public_ipv4_addr(*ip))
            {
                prev
            } else {
                if delete_on_ext_ip_failure {
                    let _ = upnp_delete_mapping(
                        control,
                        service_type,
                        external_port,
                        Duration::from_millis(250),
                    )
                    .await;
                }
                return None;
            }
        }
    };

    Some(PortMappingLease {
        protocol: PortMapProtocol::UpnpIgd,
        gateway: control.addr,
        internal_port,
        external_addr: SocketAddr::new(IpAddr::V4(ext_ip), external_port),
        lifetime: Duration::from_secs(u64::from(lifetime_secs)),
        acquired_at: Instant::now(),
        local_ipv4,
        pcp_nonce: None,
        upnp_control: Some(UpnpControlTarget {
            service_type: service_type.to_owned(),
            control_path: control.path.clone(),
            allow_loopback_for_test,
        }),
    })
}

async fn upnp_delete_mapping(
    control: &LanHttpUrl,
    service_type: &str,
    external_port: u16,
    op_timeout: Duration,
) -> bool {
    let del_body = format!(
        "<?xml version=\"1.0\"?>\
         <s:Envelope xmlns:s=\"http://schemas.xmlsoap.org/soap/envelope/\" s:encodingStyle=\"http://schemas.xmlsoap.org/soap/encoding/\">\
         <s:Body><u:DeletePortMapping xmlns:u=\"{service_type}\">\
         <NewRemoteHost></NewRemoteHost>\
         <NewExternalPort>{external_port}</NewExternalPort>\
         <NewProtocol>UDP</NewProtocol>\
         </u:DeletePortMapping></s:Body></s:Envelope>"
    );
    let del_req = format!(
        "POST {} HTTP/1.1\r\nHost: {}\r\nContent-Type: text/xml; charset=\"utf-8\"\r\nSOAPACTION: \"{service_type}#DeletePortMapping\"\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{del_body}",
        control.path,
        control.addr,
        del_body.len()
    );
    matches!(
        http_exchange_bounded(control.addr, del_req.as_bytes(), op_timeout).await,
        Some((200, xml)) if is_valid_soap_action_response(&xml, "DeletePortMappingResponse")
    )
}

async fn upnp_map_via_location(
    location: &LanHttpUrl,
    local_ipv4: Ipv4Addr,
    internal_port: u16,
    lifetime_secs: u32,
    op_timeout: Duration,
    allow_loopback_for_test: bool,
) -> Option<PortMappingLease> {
    let deadline = TokioInstant::now() + op_timeout;
    let get_req = format!(
        "GET {} HTTP/1.1\r\nHost: {}\r\nConnection: close\r\n\r\n",
        location.path, location.addr
    );
    let rem = deadline.saturating_duration_since(TokioInstant::now());
    let (status, desc_xml) = http_exchange_bounded(location.addr, get_req.as_bytes(), rem).await?;
    if status != 200 {
        return None;
    }
    let (service_type, raw_control) = parse_upnp_igd_control_url(&desc_xml)?;
    let control = resolve_control_path(
        &location.path,
        &raw_control,
        location.addr,
        allow_loopback_for_test,
    )?;

    let rem = deadline.saturating_duration_since(TokioInstant::now());
    upnp_add_and_query_mapping(
        &control,
        &service_type,
        local_ipv4,
        internal_port,
        internal_port,
        lifetime_secs,
        rem,
        allow_loopback_for_test,
        true,
        None,
    )
    .await
}

async fn try_upnp_igd_map_udp(
    local_ipv4: Ipv4Addr,
    expected_gateway: Ipv4Addr,
    internal_port: u16,
    lifetime_secs: u32,
    overall_timeout: Duration,
) -> Option<PortMappingLease> {
    let deadline = TokioInstant::now() + overall_timeout;
    let sock = TokioUdpSocket::bind(SocketAddr::new(IpAddr::V4(local_ipv4), 0))
        .await
        .ok()?;
    let unicast_gw = SocketAddr::new(IpAddr::V4(expected_gateway), SSDP_PORT);
    let search_targets = [
        "urn:schemas-upnp-org:device:InternetGatewayDevice:2",
        "urn:schemas-upnp-org:device:InternetGatewayDevice:1",
        "urn:schemas-upnp-org:service:WANIPConnection:1",
    ];
    for st in search_targets {
        let msg = format!(
            "M-SEARCH * HTTP/1.1\r\nHOST: 239.255.255.250:1900\r\nMAN: \"ssdp:discover\"\r\nMX: 1\r\nST: {st}\r\n\r\n"
        );
        // Send gateway unicast + standard SSDP multicast (permitted discovery exception because
        // many consumer routers ignore unicast M-SEARCH); ALL responses & HTTP/SOAP endpoints are
        // strictly pinned to `expected_gateway`.
        let _ = sock.send_to(msg.as_bytes(), unicast_gw).await;
        let _ = sock.send_to(msg.as_bytes(), SSDP_MULTICAST_ADDR).await;
    }

    let ssdp_deadline = (TokioInstant::now() + Duration::from_millis(260)).min(deadline);
    let mut buf = vec![0u8; 2048];
    let mut location: Option<LanHttpUrl> = None;
    while TokioInstant::now() < ssdp_deadline {
        let rem = ssdp_deadline.saturating_duration_since(TokioInstant::now());
        match timeout(rem, sock.recv_from(&mut buf)).await {
            Ok(Ok((n, src))) => {
                let text = String::from_utf8_lossy(&buf[..n]);
                if let Some(parsed) =
                    parse_verified_gateway_ssdp_location(&text, src, expected_gateway, false)
                {
                    location = Some(parsed);
                    break;
                }
            }
            _ => break,
        }
    }

    let loc = location?;
    let rem = deadline.saturating_duration_since(TokioInstant::now());
    upnp_map_via_location(&loc, local_ipv4, internal_port, lifetime_secs, rem, false).await
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    };
    use tokio::net::TcpListener;

    #[test]
    fn os_default_gateway_parsers_extract_lowest_metric_default_route_and_check_linux_mask() {
        let gw1 = Ipv4Addr::new(192, 168, 50, 1);
        let gw2 = Ipv4Addr::new(10, 0, 0, 1);
        let vpn_split_gw = Ipv4Addr::new(10, 8, 0, 1);
        let hex1 = format!("{:08X}", u32::from_ne_bytes(gw1.octets()));
        let hex2 = format!("{:08X}", u32::from_ne_bytes(gw2.octets()));
        let hex_vpn = format!("{:08X}", u32::from_ne_bytes(vpn_split_gw.octets()));
        // Entry 1 has Destination=00000000, lower metric=10, BUT Mask=00000080 (0.0.0.0/1 split route)
        // -> MUST be ignored in favor of true 0.0.0.0/0 (`Mask=00000000`).
        let proc_route = format!(
            "Iface\tDestination\tGateway\tFlags\tRefCnt\tUse\tMetric\tMask\tMTU\tWindow\tIRTT\n\
             tun0\t00000000\t{hex_vpn}\t0003\t0\t0\t10\t00000080\t0\t0\t0\n\
             eth0\t00000000\t{hex2}\t0003\t0\t0\t600\t00000000\t0\t0\t0\n\
             wlan0\t00000000\t{hex1}\t0003\t0\t0\t100\t00000000\t0\t0\t0\n\
             eth0\t0001A8C0\t00000000\t0001\t0\t0\t100\t00FFFFFF\t0\t0\t0\n"
        );
        assert_eq!(parse_linux_proc_net_route(&proc_route), Some(gw1));

        let mac_out = "\
   route to: default
destination: default
       mask: default
    gateway: 192.168.31.1
  interface: en0
      flags: <UP,GATEWAY,DONE,STATIC,PRCLONING,GLOBAL>
";
        assert_eq!(
            parse_macos_route_get_default(mac_out),
            Some(Ipv4Addr::new(192, 168, 31, 1))
        );
        assert_eq!(
            parse_macos_route_get_default("   route to: default\n"),
            None
        );

        let win_out = "\
IPv4 Route Table
===========================================================================
Active Routes:
Network Destination        Netmask          Gateway       Interface  Metric
          0.0.0.0          0.0.0.0      172.16.10.254    172.16.10.12     55
          0.0.0.0          0.0.0.0       192.168.2.1     192.168.2.100     25
";
        assert_eq!(
            parse_windows_route_print(win_out),
            Some(Ipv4Addr::new(192, 168, 2, 1))
        );
    }

    #[test]
    fn ssdp_location_filter_rejects_non_gateway_rfc1918_responders() {
        let verified_gw = Ipv4Addr::new(192, 168, 1, 1);
        let rogue_host = SocketAddr::from((Ipv4Addr::new(192, 168, 1, 99), 1900));
        let gw_src = SocketAddr::from((verified_gw, 1900));

        let rogue_resp = "HTTP/1.1 200 OK\r\nLOCATION: http://192.168.1.99:8080/evil.xml\r\n\r\n";
        assert!(
            parse_verified_gateway_ssdp_location(rogue_resp, rogue_host, verified_gw, false)
                .is_none()
        );

        let redirect_resp =
            "HTTP/1.1 200 OK\r\nLOCATION: http://192.168.1.99:8080/evil.xml\r\n\r\n";
        assert!(
            parse_verified_gateway_ssdp_location(redirect_resp, gw_src, verified_gw, false)
                .is_none()
        );

        let ok_resp = "HTTP/1.1 200 OK\r\nLOCATION: http://192.168.1.1:5000/rootDesc.xml\r\n\r\n";
        let loc = parse_verified_gateway_ssdp_location(ok_resp, gw_src, verified_gw, false)
            .expect("verified gateway location");
        assert_eq!(loc.addr, SocketAddr::from((verified_gw, 5000)));
        assert_eq!(loc.path, "/rootDesc.xml");
    }

    #[test]
    fn lan_http_url_parser_blocks_ssrf_and_public_hosts() {
        assert!(parse_lan_http_url("http://192.168.1.1:5000/rootDesc.xml", false).is_some());
        assert!(parse_lan_http_url("http://10.0.0.1/igd.xml", false).is_some());
        assert!(parse_lan_http_url("http://1.1.1.1:5000/rootDesc.xml", false).is_none());
        assert!(parse_lan_http_url("http://router.local:5000/rootDesc.xml", false).is_none());
        assert!(parse_lan_http_url("https://192.168.1.1:5000/rootDesc.xml", false).is_none());
        assert!(parse_lan_http_url("http://127.0.0.1:5000/rootDesc.xml", false).is_none());
        assert!(parse_lan_http_url("http://192.168.1.1/a\r\nEvil: 1", false).is_none());
    }

    #[test]
    fn chunked_decoder_and_soap_validator_reject_comments_incomplete_tags_faults_and_truncation() {
        let chunked = b"14\r\n<s:Envelope><s:Body>\r\n10\r\n<u:AddPortMappin\r\n1c\r\ngResponse/></s:Body></s:Enve\r\n5\r\nlope>\r\n0\r\n\r\n";
        let decoded = decode_http_chunked_body(chunked, 4096).expect("valid chunked body");
        let xml = String::from_utf8(decoded).unwrap();
        assert!(is_valid_soap_action_response(
            &xml,
            "AddPortMappingResponse"
        ));

        // Truncated & oversized chunked bodies rejected.
        assert!(decode_http_chunked_body(b"10\r\n<u:AddPortMappin\r\n", 4096).is_none());
        assert!(decode_http_chunked_body(chunked, 16).is_none());

        // Commented-out action response inside SOAP Body must be rejected.
        let commented =
            "<s:Envelope><s:Body><!-- <u:AddPortMappingResponse/> --></s:Body></s:Envelope>";
        assert!(!is_valid_soap_action_response(
            commented,
            "AddPortMappingResponse"
        ));

        // Unclosed / incomplete element must be rejected.
        let unclosed = "<s:Envelope><s:Body><u:AddPortMappingResponse></s:Body></s:Envelope>";
        assert!(!is_valid_soap_action_response(
            unclosed,
            "AddPortMappingResponse"
        ));

        // Action response outside SOAP Body must be rejected.
        let outside_body = "<s:Envelope><u:AddPortMappingResponse/></s:Envelope>";
        assert!(!is_valid_soap_action_response(
            outside_body,
            "AddPortMappingResponse"
        ));

        // SOAP Fault on HTTP 200 rejected.
        let soap_fault = "<s:Envelope><s:Body><s:Fault><detail><UPnPError><errorCode>718</errorCode></UPnPError></detail></s:Fault></s:Body></s:Envelope>";
        assert!(!is_valid_soap_action_response(
            soap_fault,
            "AddPortMappingResponse"
        ));
    }

    #[tokio::test]
    #[allow(clippy::too_many_lines)]
    async fn pcp_and_nat_pmp_acquire_renew_reconcile_non_public_and_release_cleanly() {
        let public_ip = Ipv4Addr::new(114, 114, 114, 42);

        // 1. Mock PCP responder verifying acquire -> renew (same nonce) -> release (lifetime=0).
        let pcp_gw = TokioUdpSocket::bind((Ipv4Addr::LOCALHOST, 0))
            .await
            .unwrap();
        let pcp_gw_addr = pcp_gw.local_addr().unwrap();
        let pcp_seen_nonces = Arc::new(std::sync::Mutex::new(Vec::<([u8; 12], u32)>::new()));
        let pcp_seen_clone = Arc::clone(&pcp_seen_nonces);
        let pcp_task = tokio::spawn(async move {
            let mut rx = [0u8; 128];
            for _ in 0..3 {
                if let Ok(Ok((n, src))) =
                    timeout(Duration::from_secs(2), pcp_gw.recv_from(&mut rx)).await
                    && n >= 60
                    && rx[0] == 2
                    && rx[1] == 1
                {
                    let req_lifetime = u32::from_be_bytes([rx[4], rx[5], rx[6], rx[7]]);
                    let mut nonce = [0u8; 12];
                    nonce.copy_from_slice(&rx[24..36]);
                    pcp_seen_clone.lock().unwrap().push((nonce, req_lifetime));
                    let mut resp = [0u8; 60];
                    resp[0] = 2;
                    resp[1] = 0x81;
                    resp[3] = 0;
                    resp[4..8].copy_from_slice(&req_lifetime.to_be_bytes());
                    resp[24..36].copy_from_slice(&nonce);
                    resp[36] = 17;
                    resp[40..42].copy_from_slice(&rx[40..42]);
                    let assigned_ext = if req_lifetime == 0 { 0u16 } else { 45_678u16 };
                    resp[42..44].copy_from_slice(&assigned_ext.to_be_bytes());
                    resp[54] = 0xFF;
                    resp[55] = 0xFF;
                    resp[56..60].copy_from_slice(&public_ip.octets());
                    let _ = pcp_gw.send_to(&resp, src).await;
                }
            }
        });

        let pcp_lease = try_pcp_map_udp(
            Ipv4Addr::LOCALHOST,
            pcp_gw_addr,
            51_234,
            1_800,
            Duration::from_secs(1),
        )
        .await
        .expect("PCP acquire");
        assert_eq!(pcp_lease.protocol, PortMapProtocol::Pcp);
        let renewed = pcp_lease
            .renew(Duration::from_secs(1))
            .await
            .expect("PCP renew");
        assert_eq!(renewed.pcp_nonce, pcp_lease.pcp_nonce);
        assert!(renewed.release(Duration::from_secs(1)).await);
        pcp_task.abort();

        let recorded = pcp_seen_nonces.lock().unwrap().clone();
        assert_eq!(recorded.len(), 3);
        assert_eq!(recorded[0].0, recorded[1].0);
        assert_eq!(recorded[0].0, recorded[2].0);
        assert_eq!(recorded[2].1, 0);

        // 2. PCP returning a CGNAT (100.64.0.10) mapping MUST delete it immediately and return NonPublicWan.
        let cgnat_gw = TokioUdpSocket::bind((Ipv4Addr::LOCALHOST, 0))
            .await
            .unwrap();
        let cgnat_addr = cgnat_gw.local_addr().unwrap();
        let cgnat_deletes = Arc::new(AtomicUsize::new(0));
        let cgnat_del_clone = Arc::clone(&cgnat_deletes);
        let cgnat_task = tokio::spawn(async move {
            let mut rx = [0u8; 128];
            for _ in 0..2 {
                if let Ok(Ok((n, src))) =
                    timeout(Duration::from_secs(2), cgnat_gw.recv_from(&mut rx)).await
                    && n >= 60
                {
                    let req_lifetime = u32::from_be_bytes([rx[4], rx[5], rx[6], rx[7]]);
                    if req_lifetime == 0 {
                        cgnat_del_clone.fetch_add(1, Ordering::Relaxed);
                    }
                    let mut resp = [0u8; 60];
                    resp[0] = 2;
                    resp[1] = 0x81;
                    resp[4..8].copy_from_slice(&req_lifetime.to_be_bytes());
                    resp[24..36].copy_from_slice(&rx[24..36]);
                    resp[36] = 17;
                    resp[40..42].copy_from_slice(&rx[40..42]);
                    let ext = if req_lifetime == 0 { 0u16 } else { 40_000u16 };
                    resp[42..44].copy_from_slice(&ext.to_be_bytes());
                    resp[54] = 0xFF;
                    resp[55] = 0xFF;
                    resp[56..60].copy_from_slice(&[100, 64, 0, 10]); // RFC 6598 CGNAT
                    let _ = cgnat_gw.send_to(&resp, src).await;
                }
            }
        });
        let outcome = try_pcp_map_udp_outcome(
            Ipv4Addr::LOCALHOST,
            cgnat_addr,
            51_240,
            1_800,
            Duration::from_secs(1),
        )
        .await;
        assert!(matches!(outcome, ProtocolMapOutcome::NonPublicWan));
        assert_eq!(
            cgnat_deletes.load(Ordering::Relaxed),
            1,
            "confirmed non-public PCP mapping must be deleted immediately"
        );
        cgnat_task.abort();

        // 3. Mock NAT-PMP responder verifying acquire -> renew -> release.
        let pmp_gw = TokioUdpSocket::bind((Ipv4Addr::LOCALHOST, 0))
            .await
            .unwrap();
        let pmp_gw_addr = pmp_gw.local_addr().unwrap();
        let pmp_deletes = Arc::new(AtomicUsize::new(0));
        let pmp_deletes_clone = Arc::clone(&pmp_deletes);
        let pmp_task = tokio::spawn(async move {
            let mut rx = [0u8; 64];
            for _ in 0..5 {
                if let Ok(Ok((n, src))) =
                    timeout(Duration::from_secs(2), pmp_gw.recv_from(&mut rx)).await
                {
                    if n == 2 && rx[0] == 0 && rx[1] == 0 {
                        let mut resp = [0u8; 12];
                        resp[1] = 128;
                        resp[8..12].copy_from_slice(&public_ip.octets());
                        let _ = pmp_gw.send_to(&resp, src).await;
                    } else if n >= 12 && rx[0] == 0 && rx[1] == 1 {
                        let req_lifetime = u32::from_be_bytes([rx[8], rx[9], rx[10], rx[11]]);
                        if req_lifetime == 0 {
                            pmp_deletes_clone.fetch_add(1, Ordering::Relaxed);
                        }
                        let mut resp = [0u8; 16];
                        resp[1] = 129;
                        resp[8..10].copy_from_slice(&rx[4..6]);
                        let ext = if req_lifetime == 0 { 0u16 } else { 46_789u16 };
                        resp[10..12].copy_from_slice(&ext.to_be_bytes());
                        resp[12..16].copy_from_slice(&req_lifetime.to_be_bytes());
                        let _ = pmp_gw.send_to(&resp, src).await;
                    }
                }
            }
        });
        let pmp_lease = match try_nat_pmp_map_udp(
            Ipv4Addr::LOCALHOST,
            pmp_gw_addr,
            51_235,
            51_235,
            1_800,
            Duration::from_secs(1),
            true,
            None,
        )
        .await
        {
            ProtocolMapOutcome::Mapped(l) => l,
            other => panic!("expected Mapped NAT-PMP lease, got {other:?}"),
        };
        let pmp_renewed = pmp_lease
            .renew(Duration::from_secs(1))
            .await
            .expect("NAT-PMP renew");
        assert!(pmp_renewed.release(Duration::from_secs(1)).await);
        assert_eq!(pmp_deletes.load(Ordering::Relaxed), 1);
        pmp_task.abort();
    }

    #[tokio::test]
    #[allow(clippy::too_many_lines)]
    async fn upnp_igd_chunked_renew_without_deleting_on_transient_ext_ip_error_and_reject_oversized_headers()
     {
        let public_ip = Ipv4Addr::new(223, 5, 5, 77);
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
        let addr = listener.local_addr().unwrap();
        let deleted = Arc::new(AtomicUsize::new(0));
        let deleted_clone = Arc::clone(&deleted);
        let ext_calls = Arc::new(AtomicUsize::new(0));
        let ext_calls_clone = Arc::clone(&ext_calls);

        let server = tokio::spawn(async move {
            for _ in 0..8 {
                let Ok(Ok((mut sock, _))) =
                    timeout(Duration::from_secs(2), listener.accept()).await
                else {
                    break;
                };
                let mut req_buf = vec![0u8; 4096];
                let n = sock.read(&mut req_buf).await.unwrap_or(0);
                let req = String::from_utf8_lossy(&req_buf[..n]);
                let (status_line, chunked, body) = if req.starts_with("GET /rootDesc.xml") {
                    (
                        "HTTP/1.1 200 OK",
                        true,
                        "<root><device><serviceList><service>\
                         <serviceType>urn:schemas-upnp-org:service:WANIPConnection:1</serviceType>\
                         <controlURL>/ctl/IPConn</controlURL>\
                         </service></serviceList></device></root>"
                            .to_owned(),
                    )
                } else if req.contains("#AddPortMapping") {
                    (
                        "HTTP/1.1 200 OK",
                        true,
                        "<s:Envelope><s:Body><u:AddPortMappingResponse xmlns:u=\"urn:schemas-upnp-org:service:WANIPConnection:1\"/></s:Body></s:Envelope>"
                            .to_owned(),
                    )
                } else if req.contains("#GetExternalIPAddress") {
                    let count = ext_calls_clone.fetch_add(1, Ordering::Relaxed);
                    if count == 1 {
                        // Simulate transient HTTP 500 during renewal's GetExternalIPAddress!
                        ("HTTP/1.1 500 Internal Server Error", false, String::new())
                    } else {
                        (
                            "HTTP/1.1 200 OK",
                            false,
                            format!(
                                "<s:Envelope><s:Body><u:GetExternalIPAddressResponse><NewExternalIPAddress>{public_ip}</NewExternalIPAddress></u:GetExternalIPAddressResponse></s:Body></s:Envelope>"
                            ),
                        )
                    }
                } else if req.contains("#DeletePortMapping") {
                    deleted_clone.fetch_add(1, Ordering::Relaxed);
                    (
                        "HTTP/1.1 200 OK",
                        false,
                        "<s:Envelope><s:Body><u:DeletePortMappingResponse/></s:Body></s:Envelope>"
                            .to_owned(),
                    )
                } else {
                    ("HTTP/1.1 404 Not Found", false, String::new())
                };
                if chunked {
                    let split = body.len() / 2;
                    let (p1, p2) = body.split_at(split);
                    let resp = format!(
                        "{status_line}\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n{:x}\r\n{p1}\r\n{:x}\r\n{p2}\r\n0\r\n\r\n",
                        p1.len(),
                        p2.len()
                    );
                    let _ = sock.write_all(resp.as_bytes()).await;
                } else {
                    let resp = format!(
                        "{status_line}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    let _ = sock.write_all(resp.as_bytes()).await;
                }
                let _ = sock.shutdown().await;
            }
        });

        let loc = LanHttpUrl {
            addr,
            path: "/rootDesc.xml".to_owned(),
        };
        let lease = upnp_map_via_location(
            &loc,
            Ipv4Addr::LOCALHOST,
            54_321,
            1_800,
            Duration::from_secs(2),
            true,
        )
        .await
        .expect("UPnP IGD chunked mapping lease");

        // Renewal when GetExternalIPAddress transiently returns 500 MUST keep the live mapping
        // (zero DeletePortMapping calls!) and preserve the verified public IP.
        let renewed = lease
            .renew(Duration::from_secs(2))
            .await
            .expect("UPnP renew must survive transient GetExternalIPAddress failure");
        assert_eq!(renewed.external_addr, lease.external_addr);
        assert_eq!(
            deleted.load(Ordering::Relaxed),
            0,
            "renewal must NEVER delete an active session's mapping on transient ext-ip error"
        );
        assert!(renewed.release(Duration::from_secs(2)).await);
        assert_eq!(deleted.load(Ordering::Relaxed), 1);
        server.abort();

        // Verify oversized (> 8 KiB) header in one write, truncated body, and HTTP 200 SOAP Fault are rejected.
        let bad_listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
        let bad_addr = bad_listener.local_addr().unwrap();
        let bad_server = tokio::spawn(async move {
            // 1) Oversized headers (> 8 KiB) delivered in one write containing `\r\n\r\n`.
            if let Ok((mut s, _)) = bad_listener.accept().await {
                let mut tmp = [0u8; 512];
                let _ = s.read(&mut tmp).await;
                let big_hdr = "X-Pad: ".to_owned() + &"a".repeat(MAX_UPNP_HEADER_BYTES + 256);
                let resp = format!("HTTP/1.1 200 OK\r\n{big_hdr}\r\nContent-Length: 2\r\n\r\nok");
                let _ = s.write_all(resp.as_bytes()).await;
                let _ = s.shutdown().await;
            }
            // 2) Truncated body.
            if let Ok((mut s, _)) = bad_listener.accept().await {
                let mut tmp = [0u8; 512];
                let _ = s.read(&mut tmp).await;
                let _ = s
                    .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 200\r\n\r\n<root>truncated")
                    .await;
                let _ = s.shutdown().await;
            }
            // 3) HTTP 200 containing a SOAP Fault.
            if let Ok((mut s, _)) = bad_listener.accept().await {
                let mut tmp = [0u8; 512];
                let _ = s.read(&mut tmp).await;
                let fault = "<s:Envelope><s:Body><s:Fault><detail><UPnPError><errorCode>718</errorCode></UPnPError></detail></s:Fault></s:Body></s:Envelope>";
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n{fault}",
                    fault.len()
                );
                let _ = s.write_all(resp.as_bytes()).await;
                let _ = s.shutdown().await;
            }
        });

        assert!(
            http_exchange_bounded(
                bad_addr,
                b"GET /big HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n\r\n",
                Duration::from_secs(1),
            )
            .await
            .is_none(),
            "headers > 8 KiB must be rejected even when terminator arrives in same read"
        );
        assert!(
            http_exchange_bounded(
                bad_addr,
                b"GET /desc HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n\r\n",
                Duration::from_secs(1),
            )
            .await
            .is_none(),
            "truncated Content-Length response must fail"
        );
        let fault_ctrl = LanHttpUrl {
            addr: bad_addr,
            path: "/ctl/IPConn".to_owned(),
        };
        assert!(
            upnp_add_and_query_mapping(
                &fault_ctrl,
                "urn:schemas-upnp-org:service:WANIPConnection:1",
                Ipv4Addr::LOCALHOST,
                54_322,
                54_322,
                1_800,
                Duration::from_secs(1),
                true,
                true,
                None,
            )
            .await
            .is_none(),
            "HTTP 200 SOAP Fault must fail"
        );
        bad_server.abort();
    }
}
