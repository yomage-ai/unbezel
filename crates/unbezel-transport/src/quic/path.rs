//! Transport path abstraction, candidate metadata, NAT behavior classification, and
//! path-switching policy primitives.
//!
//! This module separates *path discovery / racing / selection policy* from individual
//! hole-punching and QUIC handshake mechanics so future seamless path switching (e.g.,
//! Relay <-> IPv6 Direct <-> IPv4 Direct <-> LAN, or mid-session degradation fallback) can
//! reuse the exact same candidate, NAT profile, and quality-evaluation types.

use std::{
    net::{IpAddr, SocketAddr},
    time::{Duration, Instant},
};

use serde::{Deserialize, Serialize};

use super::ConnectionPath;

/// Fine-grained network path classification distinguishing LAN, IPv6 P2P, IPv4 P2P, and Relay.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TransportPathKind {
    DirectLan,
    DirectWanIpv6,
    DirectWanIpv4,
    Relay,
}

impl TransportPathKind {
    /// Derives the fine-grained path kind from a [`ConnectionPath`] and peer [`SocketAddr`].
    pub const fn from_connection_path(path: &ConnectionPath, remote_addr: SocketAddr) -> Self {
        match path {
            ConnectionPath::DirectLan => Self::DirectLan,
            ConnectionPath::Relay { .. } => Self::Relay,
            ConnectionPath::DirectWan => match remote_addr.ip() {
                IpAddr::V6(_) => Self::DirectWanIpv6,
                IpAddr::V4(_) => Self::DirectWanIpv4,
            },
        }
    }

    /// Static preference rank (higher is preferred when quality is healthy).
    pub const fn preference_rank(self) -> u8 {
        match self {
            Self::DirectLan => 4,
            Self::DirectWanIpv6 => 3,
            Self::DirectWanIpv4 => 2,
            Self::Relay => 1,
        }
    }

    pub const fn is_direct(self) -> bool {
        !matches!(self, Self::Relay)
    }

    pub const fn is_ipv6(self) -> bool {
        matches!(self, Self::DirectWanIpv6)
    }

    pub const fn label_zh(self) -> &'static str {
        match self {
            Self::DirectLan => "局域网直连",
            Self::DirectWanIpv6 => "P2P 直连 (IPv6)",
            Self::DirectWanIpv4 => "P2P 直连 (IPv4)",
            Self::Relay => "中继转发",
        }
    }
}

/// How a local P2P candidate address was discovered.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CandidateOrigin {
    /// Global unicast IPv6 bound directly on a local physical interface (zero NAT).
    HostIpv6,
    /// Reflexive IPv6 address discovered via an IPv6 STUN server.
    StunIpv6,
    /// Public IPv4 mapping acquired on the LAN gateway via `UPnP` IGD, PCP, or NAT-PMP.
    PortMappedIpv4,
    /// Direct-path IPv4 reflexive mapping from an auxiliary domestic STUN reflector.
    StunDirectIpv4,
    /// Reflexive IPv4 mapping reported by the primary configured relay STUN responder.
    StunPrimaryIpv4,
    /// Predicted port candidate for a sequential-allocation symmetric NAT.
    PredictedSymmetricIpv4,
    /// Split-route fallback pairing the reflexive IPv4 with the local bound UDP port.
    LocalPortFallbackIpv4,
    /// Same-LAN or overlay shortcut (avoids NAT hairpinning failures).
    LanShortcut,
}

impl CandidateOrigin {
    /// Default base priority used to order candidates on the wire and during probing.
    pub const fn base_priority(self) -> u16 {
        match self {
            Self::HostIpv6 => 950,
            Self::StunIpv6 => 920,
            Self::PortMappedIpv4 => 860,
            Self::StunDirectIpv4 => 800,
            Self::StunPrimaryIpv4 => 760,
            Self::PredictedSymmetricIpv4 => 680,
            Self::LocalPortFallbackIpv4 => 620,
            Self::LanShortcut => 500,
        }
    }
}

/// Ranked P2P UDP candidate with provenance metadata.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct P2pCandidate {
    pub addr: SocketAddr,
    pub origin: CandidateOrigin,
    pub priority: u16,
}

impl P2pCandidate {
    pub const fn new(addr: SocketAddr, origin: CandidateOrigin) -> Self {
        Self {
            addr,
            origin,
            priority: origin.base_priority(),
        }
    }

    pub const fn with_priority(addr: SocketAddr, origin: CandidateOrigin, priority: u16) -> Self {
        Self {
            addr,
            origin,
            priority,
        }
    }
}

/// Automatic gateway port-mapping protocol used to establish an inbound-reachable IPv4 pinhole.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PortMapProtocol {
    Pcp,
    NatPmp,
    UpnpIgd,
}

impl PortMapProtocol {
    pub const fn label(self) -> &'static str {
        match self {
            Self::Pcp => "PCP",
            Self::NatPmp => "NAT-PMP",
            Self::UpnpIgd => "UPnP",
        }
    }
}

/// Observed IPv4 NAT port-mapping behavior inferred from multi-destination STUN / port mapping.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum NatMappingBehavior {
    #[default]
    Unknown,
    /// Same public `(IP, port)` across destinations (Full/Restricted/Port-Restricted Cone, direct, or port-mapped).
    EndpointIndependent,
    /// Different public port per destination with a small predictable step (e.g., `+1` / `+2`).
    SequentialSymmetric { stride: i32 },
    /// Unpredictable port allocation or multi-IP egress pool.
    RandomSymmetric,
}

impl NatMappingBehavior {
    pub const fn is_symmetric(self) -> bool {
        matches!(
            self,
            Self::SequentialSymmetric { .. } | Self::RandomSymmetric
        )
    }

    pub fn label_zh(self) -> String {
        match self {
            Self::Unknown => "未知".to_owned(),
            Self::EndpointIndependent => "锥形/直连".to_owned(),
            Self::SequentialSymmetric { stride } => format!("顺序对称({stride:+})"),
            Self::RandomSymmetric => "随机对称".to_owned(),
        }
    }
}

/// Summary of local NAT and dual-stack capabilities discovered before punching.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct NatProfile {
    pub ipv4_behavior: NatMappingBehavior,
    pub ipv6_available: bool,
    pub port_mapped: bool,
    pub port_map_protocol: Option<PortMapProtocol>,
    pub bypassed_tun: bool,
    pub primary_stun_rtt: Option<Duration>,
}

impl NatProfile {
    /// Compact human-readable diagnostic summary for logs and telemetry.
    pub fn summary_zh(&self) -> String {
        let mut parts = Vec::with_capacity(4);
        if self.ipv6_available {
            parts.push("IPv6可用".to_owned());
        }
        if let Some(proto) = self.port_map_protocol {
            parts.push(format!("{}映射", proto.label()));
        }
        parts.push(format!("IPv4={}", self.ipv4_behavior.label_zh()));
        if self.bypassed_tun {
            parts.push("TUN绕过".to_owned());
        }
        parts.join(" · ")
    }
}

/// Strategy that established a direct P2P pinhole.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PunchStrategy {
    DirectIpv6,
    SimultaneousIpv4,
    PortMappedIpv4,
    SymmetricBirthdayIpv4,
}

impl PunchStrategy {
    pub const fn label_zh(self) -> &'static str {
        match self {
            Self::DirectIpv6 => "IPv6 直连",
            Self::SimultaneousIpv4 => "IPv4 打洞",
            Self::PortMappedIpv4 => "IPv4 端口映射",
            Self::SymmetricBirthdayIpv4 => "IPv4 对称穿透",
        }
    }
}

/// Instantaneous link-quality observation for a candidate or active transport path.
///
/// Designed for future seamless path switching (e.g., background probing of backup paths and
/// hysteresis-guarded failover between LAN, IPv6 P2P, IPv4 P2P, and Relay).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct PathQualitySample {
    pub kind: TransportPathKind,
    pub rtt: Duration,
    /// Observed packet loss ratio in `0.0..=1.0`.
    pub loss_rate: f32,
    pub observed_at: Instant,
}

impl PathQualitySample {
    /// Returns `true` when `loss_rate` is a valid finite ratio in `0.0..=1.0`.
    pub fn has_valid_loss(&self) -> bool {
        self.loss_rate.is_finite() && (0.0..=1.0).contains(&self.loss_rate)
    }

    /// Returns `true` when `observed_at` is neither in the future nor older than `policy.max_sample_age`.
    pub fn is_fresh(&self, policy: &PathSwitchPolicy, now: Instant) -> bool {
        self.observed_at <= now && now.duration_since(self.observed_at) <= policy.max_sample_age
    }

    pub fn is_healthy(&self, policy: &PathSwitchPolicy) -> bool {
        self.has_valid_loss()
            && self.loss_rate < policy.degrade_loss_threshold
            && self.rtt < policy.degrade_rtt_threshold
    }
}

/// Hysteresis-guarded policy for deciding when to seamlessly upgrade or fail over transport paths.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct PathSwitchPolicy {
    /// Maximum extra RTT tolerated to prefer a higher-priority direct path over a lower-priority relay.
    pub prefer_direct_max_rtt_penalty: Duration,
    /// Sustained loss rate above which an active path is considered degraded.
    pub degrade_loss_threshold: f32,
    /// RTT above which an active path is considered degraded.
    pub degrade_rtt_threshold: Duration,
    /// Minimum RTT improvement required for a fallback path to preempt a degraded active path.
    pub fallback_min_rtt_advantage: Duration,
    /// Minimum dwell time between path switches to prevent route flapping.
    pub min_switch_interval: Duration,
    /// Maximum sample age considered fresh for switching decisions.
    pub max_sample_age: Duration,
}

impl Default for PathSwitchPolicy {
    fn default() -> Self {
        Self {
            prefer_direct_max_rtt_penalty: Duration::from_millis(35),
            degrade_loss_threshold: 0.08,
            degrade_rtt_threshold: Duration::from_millis(220),
            fallback_min_rtt_advantage: Duration::from_millis(25),
            min_switch_interval: Duration::from_secs(15),
            max_sample_age: Duration::from_secs(30),
        }
    }
}

/// Decision produced by [`PathSwitchPolicy::evaluate`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PathSwitchDecision {
    KeepCurrent,
    UpgradeTo(TransportPathKind),
    FallbackTo(TransportPathKind),
}

impl PathSwitchPolicy {
    /// Evaluates whether the transport should stay on `current`, upgrade to a healthier higher-rank
    /// path, or fail over from a degraded direct path to a healthier backup (such as Relay).
    pub fn evaluate(
        &self,
        current: &PathQualitySample,
        alternatives: &[PathQualitySample],
        last_switch_at: Option<Instant>,
        now: Instant,
    ) -> PathSwitchDecision {
        let current_fresh = current.is_fresh(self, now);
        let current_valid = current_fresh && current.has_valid_loss();
        let current_healthy = current_fresh && current.is_healthy(self);
        if current_healthy
            && last_switch_at.is_some_and(|prev| {
                prev <= now && now.duration_since(prev) < self.min_switch_interval
            })
        {
            return PathSwitchDecision::KeepCurrent;
        }

        let fresh_alts = || {
            alternatives.iter().filter(|alt| {
                alt.kind != current.kind && alt.is_fresh(self, now) && alt.is_healthy(self)
            })
        };

        // 1. Prefer upgrading to the highest-priority healthy path whose RTT is competitive.
        if let Some(best_upgrade) = fresh_alts()
            .filter(|alt| {
                alt.kind.preference_rank() > current.kind.preference_rank()
                    && (!current_healthy
                        || alt.rtt
                            <= current
                                .rtt
                                .saturating_add(self.prefer_direct_max_rtt_penalty))
            })
            .max_by(|a, b| {
                a.kind
                    .preference_rank()
                    .cmp(&b.kind.preference_rank())
                    .then_with(|| b.rtt.cmp(&a.rtt))
            })
        {
            return PathSwitchDecision::UpgradeTo(best_upgrade.kind);
        }

        // 2. If the current path is degraded, stale, or carries an invalid measurement,
        //    fail over to the healthiest backup (e.g., BGP Relay).
        if !current_healthy
            && let Some(best_fallback) = fresh_alts()
                .filter(|alt| {
                    !current_valid
                        || alt.loss_rate + 0.03 < current.loss_rate
                        || alt.rtt.saturating_add(self.fallback_min_rtt_advantage) < current.rtt
                })
                .min_by(|a, b| {
                    a.rtt
                        .cmp(&b.rtt)
                        .then_with(|| b.kind.preference_rank().cmp(&a.kind.preference_rank()))
                })
        {
            return PathSwitchDecision::FallbackTo(best_fallback.kind);
        }

        PathSwitchDecision::KeepCurrent
    }
}

/// Classifies IPv4 NAT mapping behavior from a list of `(stun_server, observed_reflexive)` pairs
/// obtained from the same bound local UDP socket.
pub fn classify_ipv4_nat_behavior(
    observations: &[(SocketAddr, SocketAddr)],
    port_mapped: bool,
) -> NatMappingBehavior {
    if port_mapped {
        return NatMappingBehavior::EndpointIndependent;
    }
    // Deduplicate by distinct STUN server destination.
    let mut distinct: Vec<(SocketAddr, SocketAddr)> = Vec::with_capacity(observations.len());
    for &(srv, mapped) in observations {
        if !distinct.iter().any(|(s, _)| *s == srv) {
            distinct.push((srv, mapped));
        }
    }
    if distinct.len() < 2 {
        return NatMappingBehavior::Unknown;
    }

    let first_mapped = distinct[0].1;
    if distinct.iter().all(|(_, m)| *m == first_mapped) {
        return NatMappingBehavior::EndpointIndependent;
    }

    // All mappings share the same public IP but ports vary: check for small sequential stride.
    if distinct.iter().all(|(_, m)| m.ip() == first_mapped.ip()) {
        let mut deltas = Vec::with_capacity(distinct.len() - 1);
        for pair in distinct.windows(2) {
            let delta = i32::from(pair[1].1.port()) - i32::from(pair[0].1.port());
            deltas.push(delta);
        }
        if let Some(&first_delta) = deltas.first()
            && first_delta != 0
            && first_delta.abs() <= 16
            && deltas.iter().all(|&d| d == first_delta)
        {
            return NatMappingBehavior::SequentialSymmetric {
                stride: first_delta,
            };
        }
    }

    NatMappingBehavior::RandomSymmetric
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::{Ipv4Addr, Ipv6Addr};

    #[test]
    fn nat_behavior_classifier_distinguishes_cone_sequential_and_random_symmetric() {
        let s1 = SocketAddr::from((Ipv4Addr::new(1, 1, 1, 1), 3478));
        let s2 = SocketAddr::from((Ipv4Addr::new(2, 2, 2, 2), 3478));
        let s3 = SocketAddr::from((Ipv4Addr::new(3, 3, 3, 3), 3478));
        let pub_ip = Ipv4Addr::new(203, 0, 113, 10);

        // Port-mapped overrides single STUN observation to EndpointIndependent.
        assert_eq!(
            classify_ipv4_nat_behavior(&[(s1, SocketAddr::from((pub_ip, 50_000)))], true),
            NatMappingBehavior::EndpointIndependent
        );

        // Same mapped port across distinct STUN servers -> Cone (EndpointIndependent).
        assert_eq!(
            classify_ipv4_nat_behavior(
                &[
                    (s1, SocketAddr::from((pub_ip, 50_000))),
                    (s2, SocketAddr::from((pub_ip, 50_000))),
                ],
                false
            ),
            NatMappingBehavior::EndpointIndependent
        );

        // Constant +2 stride across 3 destinations -> SequentialSymmetric(+2).
        assert_eq!(
            classify_ipv4_nat_behavior(
                &[
                    (s1, SocketAddr::from((pub_ip, 50_000))),
                    (s2, SocketAddr::from((pub_ip, 50_002))),
                    (s3, SocketAddr::from((pub_ip, 50_004))),
                ],
                false
            ),
            NatMappingBehavior::SequentialSymmetric { stride: 2 }
        );

        // Large unpredictable port jump -> RandomSymmetric.
        assert_eq!(
            classify_ipv4_nat_behavior(
                &[
                    (s1, SocketAddr::from((pub_ip, 50_000))),
                    (s2, SocketAddr::from((pub_ip, 61_423))),
                ],
                false
            ),
            NatMappingBehavior::RandomSymmetric
        );

        // Multi-IP NAT egress pool -> RandomSymmetric.
        assert_eq!(
            classify_ipv4_nat_behavior(
                &[
                    (s1, SocketAddr::from((pub_ip, 50_000))),
                    (
                        s2,
                        SocketAddr::from((Ipv4Addr::new(203, 0, 113, 11), 50_001))
                    ),
                ],
                false
            ),
            NatMappingBehavior::RandomSymmetric
        );
    }

    #[test]
    fn path_switch_policy_prefers_ipv6_upgrade_respects_hysteresis_and_falls_back_on_qos_loss() {
        let policy = PathSwitchPolicy::default();
        let now = Instant::now();
        let relay = PathQualitySample {
            kind: TransportPathKind::Relay,
            rtt: Duration::from_millis(28),
            loss_rate: 0.0,
            observed_at: now,
        };
        let ipv6 = PathQualitySample {
            kind: TransportPathKind::DirectWanIpv6,
            rtt: Duration::from_millis(32),
            loss_rate: 0.0,
            observed_at: now,
        };
        let ipv4 = PathQualitySample {
            kind: TransportPathKind::DirectWanIpv4,
            rtt: Duration::from_millis(30),
            loss_rate: 0.0,
            observed_at: now,
        };

        // Relay -> prefers DirectWanIpv6 over DirectWanIpv4 when both are healthy and competitive.
        assert_eq!(
            policy.evaluate(&relay, &[ipv4, ipv6], None, now),
            PathSwitchDecision::UpgradeTo(TransportPathKind::DirectWanIpv6)
        );

        // Hysteresis blocks unnecessary switch right after a previous switch when current is healthy.
        assert_eq!(
            policy.evaluate(
                &relay,
                &[ipv6],
                Some(now.checked_sub(Duration::from_secs(5)).unwrap_or(now)),
                now
            ),
            PathSwitchDecision::KeepCurrent
        );

        // Degraded P2P (cross-ISP UDP QoS 14% loss) immediately falls back to healthy Relay even
        // inside the hysteresis window.
        let degraded_ipv4 = PathQualitySample {
            kind: TransportPathKind::DirectWanIpv4,
            rtt: Duration::from_millis(90),
            loss_rate: 0.14,
            observed_at: now,
        };
        assert_eq!(
            policy.evaluate(
                &degraded_ipv4,
                &[relay],
                Some(now.checked_sub(Duration::from_secs(2)).unwrap_or(now)),
                now
            ),
            PathSwitchDecision::FallbackTo(TransportPathKind::Relay)
        );

        assert_eq!(
            TransportPathKind::from_connection_path(
                &ConnectionPath::DirectWan,
                SocketAddr::from((Ipv6Addr::new(0x240e, 0x390, 0, 0, 0, 0, 0, 1), 1234))
            ),
            TransportPathKind::DirectWanIpv6
        );
    }

    #[test]
    fn path_switch_policy_rejects_negative_loss_stale_current_and_future_samples() {
        let policy = PathSwitchPolicy::default();
        let base = Instant::now();
        let now = base + Duration::from_secs(60);

        let neg_loss = PathQualitySample {
            kind: TransportPathKind::DirectWanIpv4,
            rtt: Duration::from_millis(15),
            loss_rate: -0.05,
            observed_at: now,
        };
        assert!(!neg_loss.is_healthy(&policy));
        let over_loss = PathQualitySample {
            loss_rate: 1.2,
            ..neg_loss
        };
        assert!(!over_loss.is_healthy(&policy));

        let healthy_relay = PathQualitySample {
            kind: TransportPathKind::Relay,
            rtt: Duration::from_millis(35),
            loss_rate: 0.0,
            observed_at: now,
        };
        // Negative-loss current sample is treated as invalid/unhealthy -> falls back to healthy Relay.
        let recent_switch = now.checked_sub(Duration::from_secs(2)).unwrap();
        assert_eq!(
            policy.evaluate(&neg_loss, &[healthy_relay], Some(recent_switch), now),
            PathSwitchDecision::FallbackTo(TransportPathKind::Relay)
        );

        // Stale current sample (> max_sample_age) must NOT suppress switching inside hysteresis window.
        let stale_current = PathQualitySample {
            kind: TransportPathKind::DirectWanIpv4,
            rtt: Duration::from_millis(12),
            loss_rate: 0.0,
            observed_at: base,
        };
        assert!(!stale_current.is_fresh(&policy, now));
        assert_eq!(
            policy.evaluate(&stale_current, &[healthy_relay], Some(recent_switch), now),
            PathSwitchDecision::FallbackTo(TransportPathKind::Relay)
        );

        // Future-dated alternative sample must be ignored; future-dated current sample is not fresh.
        let future_ipv6 = PathQualitySample {
            kind: TransportPathKind::DirectWanIpv6,
            rtt: Duration::from_millis(10),
            loss_rate: 0.0,
            observed_at: now + Duration::from_secs(10),
        };
        assert!(!future_ipv6.is_fresh(&policy, now));
        assert_eq!(
            policy.evaluate(&healthy_relay, &[future_ipv6], None, now),
            PathSwitchDecision::KeepCurrent
        );
    }
}
