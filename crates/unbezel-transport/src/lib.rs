//! LAN discovery, mutual-TLS QUIC 3-lane transport, and self-healing peer sessions for `unbezel`.
//!
//! Enforces channel isolation directly at the QUIC layer:
//! - Lane 1 (`UnreliableDatagram`): pointer deltas, scroll, microsecond RTT probes.
//! - Lane 2 (`ReliableHighPriority`, priority +100): keys, focus transitions, heartbeats, clipboard offers.
//! - Lane 3 (`ReliableBulk`, priority -100): file transfers and large clipboard payloads.

#![forbid(unsafe_code)]

pub mod bulk;
pub mod compress;
pub mod discovery;
pub mod error;
pub mod framing;
pub mod identity;
pub mod quic;
pub mod reconnect;
pub mod space;
pub mod storage;

pub use bulk::{
    BulkPayloadKind, ClipboardBulkMatch, IncomingBulkStream, ReceivedBulkPayload,
    STREAM_TAG_STRIPED_BULK, STREAM_TAG_TYPED_BULK, STREAM_TAG_TYPED_BULK_V2, STRIPE_COUNT,
    STRIPED_MIN_BYTES, SentBulkSummary, sanitize_relative_path,
};

pub use discovery::{
    DiscoveredPeer, DiscoveryEvent, DiscoveryService, NetworkDiagnostic, UNBEZEL_BEACON_PORT,
    UNBEZEL_MDNS_SERVICE_TYPE, detect_all_candidate_ipv4s, detect_all_candidate_ipv6s,
    detect_local_lan_ipv4, detect_preferred_global_ipv6, is_global_unicast_ipv6,
    run_network_doctor,
};
pub use error::TransportError;
pub use framing::{BulkStats, STREAM_TAG_BULK, STREAM_TAG_CONTROL, STREAM_TAG_CONTROL_V4};
pub use identity::{
    NodeIdentity, PeerFingerprint, TrustMode, TrustStore, default_identity_path,
};
pub use quic::{
    CandidateOrigin, ConnectionPath, DEFAULT_PORT_MAP_LIFETIME_SECS, MAX_P2P_CANDIDATES,
    MAX_P2P_WIRE_CANDIDATES, MAX_RELAY_DISCOVERY_FIELD_BYTES, NatMappingBehavior, NatProfile,
    P2pBundleTelemetry, P2pCandidate, P2pDiscoveryOptions, P2pPathBundle, P2pPunchOptions,
    P2pV2Secret, PathQualitySample, PathSwitchDecision, PathSwitchPolicy, PeerSession,
    PersonalLink, PortMapProtocol, PortMappingLease, PunchRole, PunchStrategy, PunchedPath,
    QuicConfig, QuicNode, RelayConnectionInfo, RelayControlEndpoint, RelayDiscoveryCard,
    RelayLease, RelayPathStatus, RelayPresenceClient, RelayPresenceEvent, RelayPresenceHandle,
    RelayPresencePeer, RelayProbeReport, RelayProfileUri, TransportPathKind, UNBEZEL_ALPN,
    UNBEZEL_BULK_ALPN, UNBEZEL_V2_ALPN, WanP2pCandidates, bind_and_discover_wan_udp_candidates,
    bind_p2p_udp_socket, classify_ipv4_nat_behavior, decode_relay_discovery_query,
    discover_wan_udp_candidates, encode_relay_discovery_query, generate_p2p_punch_token,
    parse_relay_presence_payload, probe_relay_endpoint, punch_udp_hole_async,
    rendezvous_pair_via_relay, rendezvous_via_relay, rendezvous_via_relay_purpose,
    renew_relay_circuit, revoke_relay_circuit, sanitize_p2p_candidates, try_map_udp_port,
    validate_relay_path,
};
pub use reconnect::{LinkEvent, ManagedPeerLink, ReconnectPolicy};
pub use space::{
    CircleInvite, CircleMembership, DiscoveryProfile, SpaceIdentity, SpaceInvite,
    default_circle_name, default_owner_label, default_space_path, space_fp_from_raw_pubkey,
    verify_space_attestation,
};
