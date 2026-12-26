use std::time::{Duration, Instant};

use crate::crypto::{
    FLAG_JUMBO_MTU, PACKET_TYPE_CONTROL_SYNC, USP_CRYPTO_OVERHEAD, USP_HEADER_LEN, WireHeader,
};
use crate::error::TransportError;

/// Safe universal minimum UDP payload MTU (IPv6 minimum link MTU minus headers).
pub const SAFE_MIN_MTU: usize = 1200;
/// Standard Ethernet / Wi-Fi IPv4 UDP payload MTU.
pub const SAFE_ETHERNET_MTU: usize = 1452;
/// LAN Jumbo UDP payload MTU (9000B Ethernet jumbo minus IPv6/UDP headers).
pub const JUMBO_MTU: usize = 8952;

/// Ascending Fast Path MTU Discovery ladder probed by [`MtuDiscovery`].
pub const MTU_PROBE_LADDER: [usize; 4] = [SAFE_MIN_MTU, SAFE_ETHERNET_MTU, 4096, JUMBO_MTU];

/// 4-byte magic prefix for USP MTU discovery control payloads.
const MTU_PROBE_MAGIC: [u8; 4] = *b"UMTU";
/// Minimum encoded payload length for an MTU probe/ack control body.
pub const MTU_PROBE_BODY_MIN_LEN: usize = 11;

/// Configuration parameters for [`MtuDiscovery`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MtuConfig {
    /// Initial validated MTU before any probes complete (default `1200`).
    pub initial_mtu: usize,
    /// Upper cap on probed MTU (default `8952`).
    pub max_mtu: usize,
    /// Number of probe attempts per ladder rung before declaring it unsupported.
    pub max_probes_per_step: u8,
    /// Timeout before retransmitting an unacknowledged probe.
    pub probe_timeout: Duration,
    /// Interval after convergence to re-probe higher rungs if below `max_mtu`.
    pub reprobe_interval: Duration,
    /// Consecutive large-packet loss notifications required to trigger black-hole fallback.
    pub black_hole_threshold: u8,
}

impl Default for MtuConfig {
    fn default() -> Self {
        Self {
            initial_mtu: SAFE_MIN_MTU,
            max_mtu: JUMBO_MTU,
            max_probes_per_step: 2,
            probe_timeout: Duration::from_millis(150),
            reprobe_interval: Duration::from_secs(60),
            black_hole_threshold: 4,
        }
    }
}

/// Current phase of the Fast Path MTU Discovery state machine.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MtuDiscoveryState {
    /// Starting state prior to issuing the first upward probe.
    Initial,
    /// Actively probing `candidate_mtu` and awaiting peer ack or timeout/`EMSGSIZE`.
    Probing {
        /// Target UDP payload size in bytes being tested.
        candidate_mtu: usize,
        /// Number of probes sent for this candidate (`1..=max_probes_per_step`).
        attempts: u8,
        /// Correlation ID echoed back in [`MtuProbeKind::Ack`].
        probe_id: u32,
        /// Timestamp of the latest probe transmission.
        sent_at: Instant,
    },
    /// Highest supported ladder rung confirmed.
    Converged {
        /// Confirmed active UDP payload MTU in bytes.
        active_mtu: usize,
        /// Timestamp when convergence occurred.
        converged_at: Instant,
    },
    /// Black-hole detected; dropped back to a safe fallback MTU (`1452` or `1200`).
    BlackHoleRecovery {
        /// Safe fallback MTU currently in force.
        fallback_mtu: usize,
        /// Timestamp when black-hole fallback occurred.
        fell_back_at: Instant,
    },
}

/// Action emitted by [`MtuDiscovery::poll`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MtuAction {
    /// Transmit a padded MTU probe packet of exact wire size `target_mtu` bytes.
    SendProbe {
        /// Unique probe identifier to echo in the peer's ACK.
        probe_id: u32,
        /// Exact wire UDP datagram size in bytes (`16B header + payload + 16B tag`).
        target_mtu: usize,
    },
    /// No probe transmission needed right now.
    None,
}

/// Kind of MTU discovery control message.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MtuProbeKind {
    /// Padded probe sent from prober to peer (exact wire size = `target_mtu`).
    Request = 1,
    /// Compact echo acknowledgement returned by peer confirming receipt of `target_mtu`.
    Ack = 2,
}

/// Decoded USP MTU probe control body.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MtuProbe {
    /// Request or Ack.
    pub kind: MtuProbeKind,
    /// Probe correlation ID.
    pub probe_id: u32,
    /// Probed UDP wire datagram size in bytes.
    pub target_mtu: u16,
}

impl MtuProbe {
    /// Encodes an MTU probe request into `buf` (writing the 16-byte USP header + control body
    /// + zero padding so that after 16-byte AEAD sealing, the wire UDP size equals `target_mtu`).
    ///
    /// Returns the plaintext `payload_len` to pass into `MediaTxCipher::seal_in_place`.
    pub fn encode_request_packet(
        probe_id: u32,
        target_mtu: usize,
        packet_seq: u16,
        stream_id: u8,
        capture_ts_us: u32,
        buf: &mut [u8],
    ) -> Result<usize, TransportError> {
        let target_mtu_u16 =
            u16::try_from(target_mtu).map_err(|_| TransportError::PacketTooLarge {
                len: target_mtu,
                max: usize::from(u16::MAX),
            })?;
        let min_wire = USP_CRYPTO_OVERHEAD + MTU_PROBE_BODY_MIN_LEN;
        if target_mtu < min_wire {
            return Err(TransportError::PacketTooLarge {
                len: min_wire,
                max: target_mtu,
            });
        }
        if buf.len() < target_mtu {
            return Err(TransportError::PacketTooLarge {
                len: target_mtu,
                max: buf.len(),
            });
        }

        let payload_len = target_mtu - USP_CRYPTO_OVERHEAD;
        let flags = if target_mtu > SAFE_ETHERNET_MTU {
            FLAG_JUMBO_MTU
        } else {
            0
        };
        let hdr = WireHeader {
            packet_type: PACKET_TYPE_CONTROL_SYNC,
            flags,
            stream_id,
            codec_mode: 6, // RawControl
            packet_seq,
            frame_id: 0,
            sym_idx: 0,
            data_k: 1,
            parity_m: 0,
            capture_ts_us,
            ..WireHeader::default()
        };
        hdr.encode_into(buf)?;

        let body = &mut buf[USP_HEADER_LEN..USP_HEADER_LEN + payload_len];
        body[0..4].copy_from_slice(&MTU_PROBE_MAGIC);
        body[4] = MtuProbeKind::Request as u8;
        body[5..9].copy_from_slice(&probe_id.to_le_bytes());
        body[9..11].copy_from_slice(&target_mtu_u16.to_le_bytes());
        body[11..].fill(0);
        Ok(payload_len)
    }

    /// Encodes a compact MTU probe ACK packet into `buf`.
    ///
    /// Returns the plaintext `payload_len` (`11` bytes) for `seal_in_place`.
    pub fn encode_ack_packet(
        probe_id: u32,
        acked_mtu: u16,
        packet_seq: u16,
        stream_id: u8,
        capture_ts_us: u32,
        buf: &mut [u8],
    ) -> Result<usize, TransportError> {
        let required = USP_CRYPTO_OVERHEAD + MTU_PROBE_BODY_MIN_LEN;
        if buf.len() < required {
            return Err(TransportError::PacketTooLarge {
                len: required,
                max: buf.len(),
            });
        }
        let hdr = WireHeader {
            packet_type: PACKET_TYPE_CONTROL_SYNC,
            flags: 0,
            stream_id,
            codec_mode: 6, // RawControl
            packet_seq,
            frame_id: 0,
            sym_idx: 0,
            data_k: 1,
            parity_m: 0,
            capture_ts_us,
            ..WireHeader::default()
        };
        hdr.encode_into(buf)?;

        let body = &mut buf[USP_HEADER_LEN..USP_HEADER_LEN + MTU_PROBE_BODY_MIN_LEN];
        body[0..4].copy_from_slice(&MTU_PROBE_MAGIC);
        body[4] = MtuProbeKind::Ack as u8;
        body[5..9].copy_from_slice(&probe_id.to_le_bytes());
        body[9..11].copy_from_slice(&acked_mtu.to_le_bytes());
        Ok(MTU_PROBE_BODY_MIN_LEN)
    }

    /// Attempts to decode an MTU probe/ack control body from plaintext payload bytes.
    #[inline]
    pub fn decode_body(payload: &[u8]) -> Option<Self> {
        if payload.len() < MTU_PROBE_BODY_MIN_LEN || payload[0..4] != MTU_PROBE_MAGIC {
            return None;
        }
        let kind = match payload[4] {
            1 => MtuProbeKind::Request,
            2 => MtuProbeKind::Ack,
            _ => return None,
        };
        let probe_id = u32::from_le_bytes([payload[5], payload[6], payload[7], payload[8]]);
        let target_mtu = u16::from_le_bytes([payload[9], payload[10]]);
        Some(Self {
            kind,
            probe_id,
            target_mtu,
        })
    }
}

/// Fast Path MTU Discovery state machine probing `[1200, 1452, 4096, 8952]` with
/// immediate `EMSGSIZE` clamping and safe fallback to `1452` / `1200` bytes.
#[derive(Debug, Clone)]
pub struct MtuDiscovery {
    config: MtuConfig,
    state: MtuDiscoveryState,
    active_mtu: usize,
    highest_verified_idx: usize,
    failed_upper_bound: Option<usize>,
    next_probe_id: u32,
    consecutive_large_losses: u8,
}

impl MtuDiscovery {
    /// Creates a new discovery engine starting at `config.initial_mtu` (clamped to ladder bounds).
    pub fn new(config: MtuConfig) -> Self {
        let initial_mtu = config.initial_mtu.clamp(SAFE_MIN_MTU, config.max_mtu);
        let highest_verified_idx = MTU_PROBE_LADDER
            .iter()
            .rposition(|&m| m <= initial_mtu)
            .unwrap_or(0);
        Self {
            config,
            state: MtuDiscoveryState::Initial,
            active_mtu: MTU_PROBE_LADDER[highest_verified_idx],
            highest_verified_idx,
            failed_upper_bound: None,
            next_probe_id: 1,
            consecutive_large_losses: 0,
        }
    }

    /// Returns the currently safe active wire UDP MTU in bytes.
    #[inline]
    pub const fn active_mtu(&self) -> usize {
        self.active_mtu
    }

    /// Returns the maximum plaintext USP payload size (bytes) that fits in one encrypted packet.
    #[inline]
    pub const fn max_payload_bytes(&self) -> usize {
        self.active_mtu.saturating_sub(USP_CRYPTO_OVERHEAD)
    }

    /// Returns the current state of the discovery state machine.
    #[inline]
    pub const fn state(&self) -> MtuDiscoveryState {
        self.state
    }

    /// Advances timers and returns the next probe action to take at timestamp `now`.
    pub fn poll(&mut self, now: Instant) -> MtuAction {
        match self.state {
            MtuDiscoveryState::Initial => self.start_next_probe(now),
            MtuDiscoveryState::Probing {
                candidate_mtu,
                attempts,
                probe_id,
                sent_at,
            } => {
                if now.saturating_duration_since(sent_at) < self.config.probe_timeout {
                    return MtuAction::None;
                }
                if attempts < self.config.max_probes_per_step {
                    let next_attempts = attempts + 1;
                    self.state = MtuDiscoveryState::Probing {
                        candidate_mtu,
                        attempts: next_attempts,
                        probe_id,
                        sent_at: now,
                    };
                    MtuAction::SendProbe {
                        probe_id,
                        target_mtu: candidate_mtu,
                    }
                } else {
                    self.record_probe_failure(candidate_mtu, now);
                    MtuAction::None
                }
            }
            MtuDiscoveryState::Converged {
                converged_at,
                active_mtu,
            } => {
                if active_mtu < self.effective_max_mtu()
                    && now.saturating_duration_since(converged_at) >= self.config.reprobe_interval
                {
                    self.failed_upper_bound = None;
                    return self.start_next_probe(now);
                }
                MtuAction::None
            }
            MtuDiscoveryState::BlackHoleRecovery { fell_back_at, .. } => {
                if now.saturating_duration_since(fell_back_at) >= self.config.reprobe_interval {
                    self.failed_upper_bound = None;
                    return self.start_next_probe(now);
                }
                MtuAction::None
            }
        }
    }

    /// Handles a peer's [`MtuProbeKind::Ack`] for `probe_id` / `acked_mtu`.
    ///
    /// Immediately promotes `active_mtu` and emits the next rung's probe action (zero delay
    /// between ladder steps for sub-millisecond LAN convergence).
    pub fn on_probe_ack(&mut self, probe_id: u32, acked_mtu: usize, now: Instant) -> MtuAction {
        let MtuDiscoveryState::Probing {
            candidate_mtu,
            probe_id: expected_id,
            ..
        } = self.state
        else {
            return MtuAction::None;
        };

        if probe_id != expected_id || acked_mtu != candidate_mtu {
            return MtuAction::None;
        }

        self.active_mtu = candidate_mtu;
        self.consecutive_large_losses = 0;
        if let Some(idx) = MTU_PROBE_LADDER.iter().position(|&m| m == candidate_mtu) {
            self.highest_verified_idx = idx;
        }
        self.start_next_probe(now)
    }

    /// Handles an immediate local kernel `EMSGSIZE` error when attempting to transmit a
    /// DF-flagged datagram of `attempted_mtu` bytes.
    pub fn on_send_emsgsize(&mut self, attempted_mtu: usize, now: Instant) {
        self.record_probe_failure(attempted_mtu, now);
    }

    /// Records a successful delivery of a data packet at `wire_len`, clearing black-hole loss streaks.
    #[inline]
    pub fn on_data_acked(&mut self, wire_len: usize) {
        if wire_len > SAFE_MIN_MTU {
            self.consecutive_large_losses = 0;
        }
    }

    /// Reports sustained loss of packets larger than `SAFE_MIN_MTU`.
    ///
    /// After `black_hole_threshold` consecutive losses without acks, falls back safely from
    /// jumbo (`4096`/`8952`) to `1452B`, or from `1452B` to `1200B`.
    pub fn on_large_packet_loss(&mut self, now: Instant) -> bool {
        if self.active_mtu <= SAFE_MIN_MTU {
            return false;
        }
        self.consecutive_large_losses = self.consecutive_large_losses.saturating_add(1);
        if self.consecutive_large_losses < self.config.black_hole_threshold {
            return false;
        }
        self.consecutive_large_losses = 0;
        let fallback_mtu = if self.active_mtu > SAFE_ETHERNET_MTU {
            SAFE_ETHERNET_MTU
        } else {
            SAFE_MIN_MTU
        };
        self.failed_upper_bound = Some(self.active_mtu);
        self.active_mtu = fallback_mtu;
        self.highest_verified_idx = MTU_PROBE_LADDER
            .iter()
            .position(|&m| m == fallback_mtu)
            .unwrap_or(0);
        self.state = MtuDiscoveryState::BlackHoleRecovery {
            fallback_mtu,
            fell_back_at: now,
        };
        true
    }

    fn effective_max_mtu(&self) -> usize {
        self.config.max_mtu.min(JUMBO_MTU)
    }

    fn next_candidate_mtu(&self) -> Option<usize> {
        let next_idx = self.highest_verified_idx + 1;
        let candidate = *MTU_PROBE_LADDER.get(next_idx)?;
        if candidate > self.effective_max_mtu() {
            return None;
        }
        if let Some(bound) = self.failed_upper_bound
            && candidate >= bound
        {
            return None;
        }
        Some(candidate)
    }

    fn start_next_probe(&mut self, now: Instant) -> MtuAction {
        let Some(candidate_mtu) = self.next_candidate_mtu() else {
            self.state = MtuDiscoveryState::Converged {
                active_mtu: self.active_mtu,
                converged_at: now,
            };
            return MtuAction::None;
        };
        let probe_id = self.next_probe_id;
        self.next_probe_id = self.next_probe_id.wrapping_add(1).max(1);
        self.state = MtuDiscoveryState::Probing {
            candidate_mtu,
            attempts: 1,
            probe_id,
            sent_at: now,
        };
        MtuAction::SendProbe {
            probe_id,
            target_mtu: candidate_mtu,
        }
    }

    fn record_probe_failure(&mut self, failed_mtu: usize, now: Instant) {
        self.failed_upper_bound = Some(match self.failed_upper_bound {
            Some(prev) => prev.min(failed_mtu),
            None => failed_mtu,
        });
        if self.active_mtu >= failed_mtu {
            let safe = if failed_mtu > SAFE_ETHERNET_MTU {
                SAFE_ETHERNET_MTU
            } else {
                SAFE_MIN_MTU
            };
            self.active_mtu = safe;
            self.highest_verified_idx = MTU_PROBE_LADDER
                .iter()
                .position(|&m| m == safe)
                .unwrap_or(0);
        }
        self.state = MtuDiscoveryState::Converged {
            active_mtu: self.active_mtu,
            converged_at: now,
        };
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fast_ladder_converges_to_jumbo_and_falls_back_on_black_hole() {
        let t0 = Instant::now();
        let mut mtu = MtuDiscovery::new(MtuConfig::default());
        assert_eq!(mtu.active_mtu(), SAFE_MIN_MTU);

        // 1200 -> probe 1452 -> ack -> probe 4096 -> ack -> probe 8952 -> ack -> converged.
        let MtuAction::SendProbe {
            probe_id: id1,
            target_mtu: m1,
        } = mtu.poll(t0)
        else {
            panic!("expected 1452 probe");
        };
        assert_eq!(m1, SAFE_ETHERNET_MTU);

        let MtuAction::SendProbe {
            probe_id: id2,
            target_mtu: m2,
        } = mtu.on_probe_ack(id1, m1, t0 + Duration::from_micros(200))
        else {
            panic!("expected 4096 probe");
        };
        assert_eq!(m2, 4096);
        assert_eq!(mtu.active_mtu(), SAFE_ETHERNET_MTU);

        let MtuAction::SendProbe {
            probe_id: id3,
            target_mtu: m3,
        } = mtu.on_probe_ack(id2, m2, t0 + Duration::from_micros(400))
        else {
            panic!("expected 8952 probe");
        };
        assert_eq!(m3, JUMBO_MTU);
        assert_eq!(mtu.active_mtu(), 4096);

        let next = mtu.on_probe_ack(id3, m3, t0 + Duration::from_micros(600));
        assert_eq!(next, MtuAction::None);
        assert_eq!(mtu.active_mtu(), JUMBO_MTU);
        assert!(matches!(
            mtu.state(),
            MtuDiscoveryState::Converged {
                active_mtu: JUMBO_MTU,
                ..
            }
        ));

        // Simulate black hole: 4 consecutive losses drop 8952 -> 1452, then 4 more drop 1452 -> 1200.
        let t1 = t0 + Duration::from_secs(1);
        for _ in 0..3 {
            assert!(!mtu.on_large_packet_loss(t1));
        }
        assert!(mtu.on_large_packet_loss(t1));
        assert_eq!(mtu.active_mtu(), SAFE_ETHERNET_MTU);

        for _ in 0..3 {
            assert!(!mtu.on_large_packet_loss(t1));
        }
        assert!(mtu.on_large_packet_loss(t1));
        assert_eq!(mtu.active_mtu(), SAFE_MIN_MTU);
    }

    #[test]
    fn timeout_or_emsgsize_converges_cleanly_to_1452_or_1200() {
        let t0 = Instant::now();
        let mut mtu = MtuDiscovery::new(MtuConfig::default());

        // 1452 succeeds, 4096 hits immediate EMSGSIZE -> converges at 1452.
        let MtuAction::SendProbe {
            probe_id: id1,
            target_mtu: m1,
        } = mtu.poll(t0)
        else {
            panic!("expected 1452 probe");
        };
        let MtuAction::SendProbe { target_mtu: m2, .. } = mtu.on_probe_ack(id1, m1, t0) else {
            panic!("expected 4096 probe");
        };
        assert_eq!(m2, 4096);
        mtu.on_send_emsgsize(m2, t0);
        assert_eq!(mtu.active_mtu(), SAFE_ETHERNET_MTU);
        assert_eq!(mtu.poll(t0), MtuAction::None);

        // Now test immediate timeout at 1452 -> converges safely to 1200.
        let mut mtu2 = MtuDiscovery::new(MtuConfig::default());
        assert!(matches!(
            mtu2.poll(t0),
            MtuAction::SendProbe {
                target_mtu: SAFE_ETHERNET_MTU,
                ..
            }
        ));
        // Retry once on timeout.
        let t_retry = t0 + Duration::from_millis(200);
        assert!(matches!(
            mtu2.poll(t_retry),
            MtuAction::SendProbe {
                target_mtu: SAFE_ETHERNET_MTU,
                ..
            }
        ));
        // Second timeout fails 1452 and stays safely at 1200.
        let t_fail = t_retry + Duration::from_millis(200);
        assert_eq!(mtu2.poll(t_fail), MtuAction::None);
        assert_eq!(mtu2.active_mtu(), SAFE_MIN_MTU);
    }

    #[test]
    fn mtu_probe_wire_encoding_roundtrip() {
        let mut buf = vec![0u8; JUMBO_MTU];
        let payload_len =
            MtuProbe::encode_request_packet(42, 4096, 9, 1, 123_456, &mut buf).unwrap();
        assert_eq!(payload_len + USP_CRYPTO_OVERHEAD, 4096);

        let decoded = MtuProbe::decode_body(&buf[USP_HEADER_LEN..USP_HEADER_LEN + payload_len])
            .expect("valid probe");
        assert_eq!(decoded.kind, MtuProbeKind::Request);
        assert_eq!(decoded.probe_id, 42);
        assert_eq!(decoded.target_mtu, 4096);

        // Reject target_mtu > u16::MAX without silent truncation.
        let overflow_err =
            MtuProbe::encode_request_packet(43, usize::from(u16::MAX) + 1, 10, 1, 0, &mut buf)
                .unwrap_err();
        assert!(matches!(
            overflow_err,
            TransportError::PacketTooLarge {
                max,
                ..
            } if max == usize::from(u16::MAX)
        ));
    }
}
