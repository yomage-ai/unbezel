//! Ultra-low-latency raw UDP media transport plane, 0-RTT AEAD cipher, and QUIC
//! datagram fallback adapter for the Unbezel Stream Protocol (`USP v1`).
//!
//! All modules in this crate are written in 100% safe Rust (`#![forbid(unsafe_code)]`)
//! with zero heap allocations on the steady-state packet hot path.

#![forbid(unsafe_code)]

pub mod crypto;
pub mod error;
pub mod fallback;
pub mod mtu;
pub mod nat;
pub mod pool;
mod recv_wait;
pub mod relay;
pub mod ubr3_relay;
pub mod udp;

pub use bytes::Bytes;
pub use crypto::{
    CipherSuite, FLAG_ENCRYPTED, FLAG_END_OF_FRAME, FLAG_END_OF_SLICE, FLAG_IDLE_HEARTBEAT,
    FLAG_JUMBO_MTU, FLAG_KEYFRAME, FLAG_LTR_CANDIDATE, FLAG_RETRANSMIT_HINT, MediaCipher,
    MediaRxCipher, MediaTxCipher, ReplayWindow, SessionRole, USP_AEAD_TAG_LEN, USP_CRYPTO_OVERHEAD,
    USP_HEADER_LEN, USP_NONCE_LEN, USP_SALT_LEN, USP_VERSION, WireHeader, build_nonce,
};
pub use error::{CryptoError, TransportError};
pub use fallback::{
    InMemoryQuicDatagramPair, MediaDatagramTransport, QuicDatagramBackend, QuicDatagramConfig,
    QuicDatagramFallback, QuicPacedTxConfig, QuicTxPumpOutcome, QuinnConnectionBackend,
    TransportKind,
};
pub use mtu::{
    JUMBO_MTU, MTU_PROBE_LADDER, MtuAction, MtuConfig, MtuDiscovery, MtuDiscoveryState, MtuProbe,
    MtuProbeKind, SAFE_ETHERNET_MTU, SAFE_MIN_MTU,
};
pub use nat::{
    PUNCH_MAGIC, PUNCH_OP_ACK, PUNCH_OP_PROBE, PUNCH_PACKET_LEN, STUN_BINDING_REQUEST,
    STUN_BINDING_SUCCESS, STUN_HEADER_LEN, STUN_MAGIC_COOKIE, StunResponder, decode_punch_packet,
    decode_stun_binding_response, derive_punch_token, discover_reflexive_addr, encode_punch_packet,
    encode_stun_binding_request, encode_stun_binding_response, punch_udp_hole,
};
pub use pool::{
    LAN_JUMBO_MTU_BYTES, MIN_MTU_BYTES, PacketBuf, PacketPool, PacketPoolStats, STANDARD_MTU_BYTES,
};
pub use relay::{
    RELAY_HEADER_LEN, RELAY_MAGIC, RELAY_OP_DATA, RELAY_OP_REGISTER, RELAY_OP_REGISTER_ACK,
    RelayMediaTransport, RelayServerConfig, RelayServerStats, RelayTransportConfig, UdpRelayServer,
    derive_relay_session_id,
};
pub use ubr3_relay::{
    UBR3_DEFAULT_KEEPALIVE_INTERVAL, UBR3_SAFE_INNER_MTU, Ubr3MediaTransport, Ubr3TransportConfig,
};
pub use udp::{
    MicrosecondPacer, NoopPacer, PacerHook, PollMode, RX_BURST_MAX, ReceivedPacket, RttStats,
    RttTracker, SocketBufferReport, TelemetrySnapshot, TransportTelemetry, TxPriority,
    UDP_SOCKET_BUFFER_TARGETS, UdpMediaTransport, UdpTransportConfig, bind_tuned_udp_socket,
    classify_usp_packet_priority, usp_packet_bypasses_pacer,
};
