use std::fmt;

use ring::{
    aead::{self, Aad, LessSafeKey, Nonce, UnboundKey},
    hkdf,
};
use unbezel_stream_proto::{
    CipherSuite as ProtoCipherSuite, CodecMode, HKDF_DIR_C2S, HKDF_DIR_S2C, HKDF_INFO_PREFIX,
    HKDF_KEY_SEGMENT, HKDF_PATH_SEP, HKDF_SALT_SEGMENT, PacketFlags, PacketHeader, PacketType,
    ProtoError,
};

use crate::error::CryptoError;

/// Unbezel Stream Protocol wire version (`version = 1`).
pub const USP_VERSION: u8 = 1;

/// Fixed 16-byte USP wire header length.
pub const USP_HEADER_LEN: usize = 16;

/// AEAD authentication tag length (AES-128-GCM and ChaCha20-Poly1305 both use 16-byte tags).
pub const USP_AEAD_TAG_LEN: usize = 16;

/// Total wire overhead per encrypted USP datagram (`16B header + 16B tag`, zero wire nonce).
pub const USP_CRYPTO_OVERHEAD: usize = USP_HEADER_LEN + USP_AEAD_TAG_LEN;

/// Deterministic AEAD nonce length in bytes.
pub const USP_NONCE_LEN: usize = 12;

/// Per-direction session salt length in bytes.
pub const USP_SALT_LEN: usize = 4;

/// Maximum number of 4-bit stream identifiers (`0..=15`).
pub const MAX_STREAMS: usize = 16;

/// Header flag: video keyframe / IDR boundary.
pub const FLAG_KEYFRAME: u8 = 0x01;
/// Header flag: final symbol of a slice.
pub const FLAG_END_OF_SLICE: u8 = 0x02;
/// Header flag: final symbol of a frame.
pub const FLAG_END_OF_FRAME: u8 = 0x04;
/// Header flag: Long-Term Reference candidate frame.
pub const FLAG_LTR_CANDIDATE: u8 = 0x08;
/// Header flag: retransmit hint.
pub const FLAG_RETRANSMIT_HINT: u8 = 0x10;
/// Header flag: payload is AEAD-encrypted with 16-byte tag appended.
pub const FLAG_ENCRYPTED: u8 = 0x20;
/// Header flag: jumbo MTU datagram (> 1452 bytes).
pub const FLAG_JUMBO_MTU: u8 = 0x40;
/// Header flag: idle heartbeat / keepalive packet.
pub const FLAG_IDLE_HEARTBEAT: u8 = 0x80;

/// USP packet type constant for `ControlSync` (MTU probes, RTT pings, sync control).
pub const PACKET_TYPE_CONTROL_SYNC: u8 = 7;

/// Exact 16-byte Little-Endian USP v1 wire header.
///
/// Layout:
/// - Byte 0: `(version: 4b << 4) | (packet_type: 4b)` (`version = 1`)
/// - Byte 1: `flags: u8` (`0x20` = `ENCRYPTED`)
/// - Byte 2: `(stream_id: 4b << 4) | (key_epoch: 4b)`
/// - Byte 3: `(slice_id: 4b << 4) | (codec_mode: 4b)`
/// - Bytes 4..6: `packet_seq: u16` LE
/// - Bytes 6..9: `frame_id: u24` LE
/// - Byte 9: `sym_idx: u8`
/// - Byte 10: `data_k: u8`
/// - Byte 11: `parity_m: u8`
/// - Bytes 12..16: `capture_ts_us: u32` LE
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WireHeader {
    /// 4-bit protocol version (`USP_VERSION = 1`).
    pub version: u8,
    /// 4-bit packet type (`0..=7`).
    pub packet_type: u8,
    /// Bitmask of `FLAG_*` bits.
    pub flags: u8,
    /// 4-bit logical stream identifier (`0..=15`).
    pub stream_id: u8,
    /// 4-bit key epoch nibble (`0..=15`).
    pub key_epoch: u8,
    /// 4-bit slice index (`0..=15`).
    pub slice_id: u8,
    /// 4-bit codec mode (`0..=6`).
    pub codec_mode: u8,
    /// Monotonic 16-bit per-stream packet sequence number.
    pub packet_seq: u16,
    /// 24-bit frame identifier (masked to `0x00FF_FFFF` on wire).
    pub frame_id: u32,
    /// FEC symbol index within the current slice/block.
    pub sym_idx: u8,
    /// Number of source data symbols `K`.
    pub data_k: u8,
    /// Number of FEC parity symbols `M`.
    pub parity_m: u8,
    /// Capture timestamp in microseconds (wraps every ~71.5 minutes).
    pub capture_ts_us: u32,
}

impl Default for WireHeader {
    fn default() -> Self {
        Self {
            version: USP_VERSION,
            packet_type: 0,
            flags: 0,
            stream_id: 0,
            key_epoch: 0,
            slice_id: 0,
            codec_mode: 0,
            packet_seq: 0,
            frame_id: 0,
            sym_idx: 0,
            data_k: 1,
            parity_m: 0,
            capture_ts_us: 0,
        }
    }
}

impl WireHeader {
    /// Encodes the header into a 16-byte Little-Endian wire array.
    #[inline]
    pub const fn to_bytes(self) -> [u8; USP_HEADER_LEN] {
        let seq = self.packet_seq.to_le_bytes();
        let frame = self.frame_id.to_le_bytes();
        let ts = self.capture_ts_us.to_le_bytes();
        [
            ((self.version & 0x0F) << 4) | (self.packet_type & 0x0F),
            self.flags,
            ((self.stream_id & 0x0F) << 4) | (self.key_epoch & 0x0F),
            ((self.slice_id & 0x0F) << 4) | (self.codec_mode & 0x0F),
            seq[0],
            seq[1],
            frame[0],
            frame[1],
            frame[2],
            self.sym_idx,
            self.data_k,
            self.parity_m,
            ts[0],
            ts[1],
            ts[2],
            ts[3],
        ]
    }

    /// Writes the 16-byte header directly into the start of `dst` with zero allocations.
    #[inline]
    pub fn encode_into(self, dst: &mut [u8]) -> Result<(), CryptoError> {
        if dst.len() < USP_HEADER_LEN {
            return Err(CryptoError::BufferTooSmall {
                required: USP_HEADER_LEN,
                available: dst.len(),
            });
        }
        dst[..USP_HEADER_LEN].copy_from_slice(&self.to_bytes());
        Ok(())
    }

    /// Decodes a 16-byte header array, verifying `version == USP_VERSION`.
    #[inline]
    pub const fn from_bytes(src: &[u8; USP_HEADER_LEN]) -> Result<Self, CryptoError> {
        let version = src[0] >> 4;
        if version != USP_VERSION {
            return Err(CryptoError::UnsupportedVersion(version));
        }
        Ok(Self {
            version,
            packet_type: src[0] & 0x0F,
            flags: src[1],
            stream_id: src[2] >> 4,
            key_epoch: src[2] & 0x0F,
            slice_id: src[3] >> 4,
            codec_mode: src[3] & 0x0F,
            packet_seq: u16::from_le_bytes([src[4], src[5]]),
            frame_id: u32::from_le_bytes([src[6], src[7], src[8], 0]),
            sym_idx: src[9],
            data_k: src[10],
            parity_m: src[11],
            capture_ts_us: u32::from_le_bytes([src[12], src[13], src[14], src[15]]),
        })
    }

    /// Decodes a header from the leading 16 bytes of `src` with zero allocations.
    #[inline]
    pub fn decode(src: &[u8]) -> Result<Self, CryptoError> {
        if src.len() < USP_HEADER_LEN {
            return Err(CryptoError::PacketTooShort {
                actual: src.len(),
                minimum: USP_HEADER_LEN,
            });
        }
        let mut arr = [0u8; USP_HEADER_LEN];
        arr.copy_from_slice(&src[..USP_HEADER_LEN]);
        Self::from_bytes(&arr)
    }
}

impl From<PacketHeader> for WireHeader {
    #[inline]
    fn from(h: PacketHeader) -> Self {
        Self {
            version: h.version,
            packet_type: h.packet_type.as_u8(),
            flags: h.flags.bits(),
            stream_id: h.stream_id,
            key_epoch: h.key_epoch,
            slice_id: h.slice_id,
            codec_mode: h.codec_mode.as_u8(),
            packet_seq: h.packet_seq,
            frame_id: h.frame_id & unbezel_stream_proto::FRAME_ID_MASK,
            sym_idx: h.sym_idx,
            data_k: h.data_k,
            parity_m: h.parity_m,
            capture_ts_us: h.capture_ts_us,
        }
    }
}

impl From<&PacketHeader> for WireHeader {
    #[inline]
    fn from(h: &PacketHeader) -> Self {
        Self::from(*h)
    }
}

impl TryFrom<WireHeader> for PacketHeader {
    type Error = ProtoError;

    #[inline]
    fn try_from(h: WireHeader) -> Result<Self, Self::Error> {
        if h.version != USP_VERSION {
            return Err(ProtoError::UnsupportedVersion {
                expected: USP_VERSION,
                actual: h.version,
            });
        }
        let packet_type = PacketType::from_u8(h.packet_type)?;
        let codec_mode = CodecMode::from_u8(h.codec_mode)?;
        Ok(Self::new(
            packet_type,
            PacketFlags::from_bits(h.flags),
            h.stream_id & 0x0F,
            h.key_epoch & 0x0F,
            h.slice_id & 0x0F,
            codec_mode,
            h.packet_seq,
            h.frame_id,
            h.sym_idx,
            h.data_k,
            h.parity_m,
            h.capture_ts_us,
        ))
    }
}

/// Builds the deterministic 12-byte AEAD nonce from the 4-byte directional session salt
/// and the 16-byte wire header.
///
/// Exact contract:
/// - `nonce[0..4]  = session_salt[0..4]`
/// - `nonce[4]     = header[2]` (`(stream_id << 4) | (key_epoch & 0x0F)`)
/// - `nonce[5..8]  = header[6..9]` (`frame_id` u24 LE)
/// - `nonce[8..10] = header[4..6]` (`packet_seq` u16 LE)
/// - `nonce[10]    = header[3] >> 4` (`slice_id`)
/// - `nonce[11]    = header[9]` (`sym_idx`)
#[inline]
pub const fn build_nonce(
    session_salt: [u8; USP_SALT_LEN],
    header: &[u8; USP_HEADER_LEN],
) -> [u8; USP_NONCE_LEN] {
    [
        session_salt[0],
        session_salt[1],
        session_salt[2],
        session_salt[3],
        header[2],
        header[6],
        header[7],
        header[8],
        header[4],
        header[5],
        header[3] >> 4,
        header[9],
    ]
}

/// AEAD cipher suite selection for the USP media plane.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum CipherSuite {
    /// AES-128-GCM (default: multi-GB/s hardware acceleration on `ARMv8` Crypto and x86 AES-NI).
    #[default]
    Aes128Gcm,
    /// ChaCha20-Poly1305 (fast constant-time fallback on CPUs without AES instructions).
    ChaCha20Poly1305,
}

impl CipherSuite {
    #[inline]
    fn algorithm(self) -> &'static aead::Algorithm {
        match self {
            Self::Aes128Gcm => &aead::AES_128_GCM,
            Self::ChaCha20Poly1305 => &aead::CHACHA20_POLY1305,
        }
    }

    #[inline]
    const fn label(self) -> &'static [u8] {
        match self {
            Self::Aes128Gcm => ProtoCipherSuite::Aes128Gcm.hkdf_label(),
            Self::ChaCha20Poly1305 => ProtoCipherSuite::ChaCha20Poly1305.hkdf_label(),
        }
    }
}

impl From<ProtoCipherSuite> for CipherSuite {
    #[inline]
    fn from(suite: ProtoCipherSuite) -> Self {
        match suite {
            ProtoCipherSuite::Aes128Gcm => Self::Aes128Gcm,
            ProtoCipherSuite::ChaCha20Poly1305 => Self::ChaCha20Poly1305,
        }
    }
}

impl From<CipherSuite> for ProtoCipherSuite {
    #[inline]
    fn from(suite: CipherSuite) -> Self {
        match suite {
            CipherSuite::Aes128Gcm => Self::Aes128Gcm,
            CipherSuite::ChaCha20Poly1305 => Self::ChaCha20Poly1305,
        }
    }
}

/// Endpoint role determining directional TX/RX key binding for 0-RTT HKDF derivation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SessionRole {
    /// Session initiator/offerer: transmits with `c2s` keys and receives with `s2c` keys.
    Initiator,
    /// Session responder/acceptor: transmits with `s2c` keys and receives with `c2s` keys.
    Responder,
}

impl SessionRole {
    #[inline]
    const fn tx_dir_label(self) -> &'static [u8] {
        match self {
            Self::Initiator => HKDF_DIR_C2S,
            Self::Responder => HKDF_DIR_S2C,
        }
    }

    #[inline]
    const fn rx_dir_label(self) -> &'static [u8] {
        match self {
            Self::Initiator => HKDF_DIR_S2C,
            Self::Responder => HKDF_DIR_C2S,
        }
    }
}

/// 64-packet per-stream anti-replay sliding window over wrap-aware 16-bit sequence numbers.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct ReplayWindow {
    initialized: bool,
    highest_seq: u16,
    bitmap: u64,
}

impl ReplayWindow {
    /// Creates an empty replay window.
    #[inline]
    pub const fn new() -> Self {
        Self {
            initialized: false,
            highest_seq: 0,
            bitmap: 0,
        }
    }

    /// Checks whether `seq` is eligible for acceptance without mutating window state.
    ///
    /// Always call [`Self::check`] before AEAD verification and [`Self::record`] only
    /// after authentication succeeds so forged packets cannot advance the window.
    #[inline]
    pub const fn check(&self, seq: u16) -> bool {
        if !self.initialized {
            return true;
        }
        let delta = seq.wrapping_sub(self.highest_seq).cast_signed();
        if delta > 0 {
            return true;
        }
        let age = self.highest_seq.wrapping_sub(seq) as u32;
        if age >= 64 {
            return false;
        }
        (self.bitmap & (1u64 << age)) == 0
    }

    /// Commits an authenticated packet sequence number into the 64-bit sliding bitmap.
    #[inline]
    pub fn record(&mut self, seq: u16) {
        if !self.initialized {
            self.initialized = true;
            self.highest_seq = seq;
            self.bitmap = 1;
            return;
        }
        let delta = seq.wrapping_sub(self.highest_seq).cast_signed();
        if delta > 0 {
            let shift = delta.cast_unsigned() as u32;
            if shift >= 64 {
                self.bitmap = 1;
            } else {
                self.bitmap = (self.bitmap << shift) | 1;
            }
            self.highest_seq = seq;
        } else {
            let age = self.highest_seq.wrapping_sub(seq) as u32;
            if age < 64 {
                self.bitmap |= 1u64 << age;
            }
        }
    }

    /// Returns the highest authenticated `packet_seq` seen so far, if any.
    #[inline]
    pub const fn highest_seq(&self) -> Option<u16> {
        if self.initialized {
            Some(self.highest_seq)
        } else {
            None
        }
    }
}

/// Custom `ring::hkdf::KeyType` specifying exact output byte length for key + salt expansion.
struct KeyMaterialLen(usize);

impl hkdf::KeyType for KeyMaterialLen {
    fn len(&self) -> usize {
        self.0
    }
}

/// Internal HKDF-SHA256 master key schedule supporting zero-alloc epoch derivation.
struct KeySchedule {
    prk: hkdf::Prk,
    suite: CipherSuite,
    dir_label: &'static [u8],
}

impl KeySchedule {
    fn new(
        exporter_secret: &[u8],
        session_id: &[u8],
        suite: CipherSuite,
        dir_label: &'static [u8],
    ) -> Result<Self, CryptoError> {
        if exporter_secret.is_empty() {
            return Err(CryptoError::InvalidKeyMaterial(
                "exporter_secret must not be empty",
            ));
        }
        if session_id.is_empty() {
            return Err(CryptoError::InvalidKeyMaterial(
                "session_id must not be empty",
            ));
        }
        let salt = hkdf::Salt::new(hkdf::HKDF_SHA256, session_id);
        let prk = salt.extract(exporter_secret);
        Ok(Self {
            prk,
            suite,
            dir_label,
        })
    }

    fn derive_epoch(&self, epoch_counter: u64) -> Result<EpochKey, CryptoError> {
        let alg = self.suite.algorithm();
        let key_len = alg.key_len();
        let epoch_le = epoch_counter.to_le_bytes();

        // Exact RFC §3.1 HKDF-Expand info layout:
        //   key  info = "usp-v1/" || dir || "/" || suite || "/key/"  || epoch_u64_le
        //   salt info = "usp-v1/" || dir || "/" || suite || "/salt/" || epoch_u64_le
        let key_info: [&[u8]; 6] = [
            HKDF_INFO_PREFIX,
            self.dir_label,
            HKDF_PATH_SEP,
            self.suite.label(),
            HKDF_KEY_SEGMENT,
            &epoch_le,
        ];
        let salt_info: [&[u8]; 6] = [
            HKDF_INFO_PREFIX,
            self.dir_label,
            HKDF_PATH_SEP,
            self.suite.label(),
            HKDF_SALT_SEGMENT,
            &epoch_le,
        ];

        let key_okm = self
            .prk
            .expand(&key_info, KeyMaterialLen(key_len))
            .map_err(|_| CryptoError::KeyDerivationFailed)?;
        let salt_okm = self
            .prk
            .expand(&salt_info, KeyMaterialLen(USP_SALT_LEN))
            .map_err(|_| CryptoError::KeyDerivationFailed)?;

        // Maximum key material is 32B (ChaCha20-Poly1305) on stack.
        let mut raw_key = [0u8; 32];
        key_okm
            .fill(&mut raw_key[..key_len])
            .map_err(|_| CryptoError::KeyDerivationFailed)?;
        let mut salt = [0u8; USP_SALT_LEN];
        salt_okm
            .fill(&mut salt)
            .map_err(|_| CryptoError::KeyDerivationFailed)?;

        let unbound = UnboundKey::new(alg, &raw_key[..key_len])
            .map_err(|_| CryptoError::KeyDerivationFailed)?;

        // Clear temporary stack key bytes.
        raw_key.fill(0);
        std::hint::black_box(&raw_key);

        Ok(EpochKey {
            epoch_counter,
            wire_epoch: (epoch_counter & 0x0F) as u8,
            key: LessSafeKey::new(unbound),
            salt,
        })
    }
}

struct EpochKey {
    epoch_counter: u64,
    wire_epoch: u8,
    key: LessSafeKey,
    salt: [u8; USP_SALT_LEN],
}

/// Transmit-side USP AEAD cipher (zero lock contention on a dedicated TX OS thread).
pub struct MediaTxCipher {
    schedule: KeySchedule,
    current: EpochKey,
}

impl fmt::Debug for MediaTxCipher {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("MediaTxCipher")
            .field("suite", &self.schedule.suite)
            .field("epoch_counter", &self.current.epoch_counter)
            .field("wire_epoch", &self.current.wire_epoch)
            .finish_non_exhaustive()
    }
}

impl MediaTxCipher {
    /// Returns the active 4-bit wire `key_epoch` (`0..=15`).
    #[inline]
    pub const fn wire_epoch(&self) -> u8 {
        self.current.wire_epoch
    }

    /// Returns the monotonic TX epoch counter.
    #[inline]
    pub const fn epoch_counter(&self) -> u64 {
        self.current.epoch_counter
    }

    /// Returns the active 4-byte directional session salt (useful for protocol test vectors).
    #[inline]
    pub const fn session_salt(&self) -> [u8; USP_SALT_LEN] {
        self.current.salt
    }

    /// Returns the configured [`CipherSuite`].
    #[inline]
    pub const fn suite(&self) -> CipherSuite {
        self.schedule.suite
    }

    /// Advances to the next key epoch via HKDF-SHA256 and returns the new 4-bit `wire_epoch`.
    pub fn rotate_epoch(&mut self) -> Result<u8, CryptoError> {
        let next_counter = self.current.epoch_counter.wrapping_add(1);
        self.current = self.schedule.derive_epoch(next_counter)?;
        Ok(self.current.wire_epoch)
    }

    /// Encrypts `buf[16 .. 16 + payload_len]` in-place and appends the 16-byte AEAD tag
    /// at `buf[16 + payload_len .. 32 + payload_len]` with ZERO heap allocations.
    ///
    /// Sets `FLAG_ENCRYPTED` (`0x20`) in `buf[1]` and stamps the active 4-bit `wire_epoch`
    /// into `buf[2] & 0x0F`, then authenticates all 16 header bytes as AEAD AAD using the
    /// deterministic 12-byte nonce (zero wire nonce overhead).
    ///
    /// Returns the total encrypted wire length `payload_len + USP_CRYPTO_OVERHEAD`.
    #[inline]
    pub fn seal_in_place(&self, buf: &mut [u8], payload_len: usize) -> Result<usize, CryptoError> {
        let required =
            payload_len
                .checked_add(USP_CRYPTO_OVERHEAD)
                .ok_or(CryptoError::BufferTooSmall {
                    required: usize::MAX,
                    available: buf.len(),
                })?;
        if buf.len() < required {
            return Err(CryptoError::BufferTooSmall {
                required,
                available: buf.len(),
            });
        }
        let version = buf[0] >> 4;
        if version != USP_VERSION {
            return Err(CryptoError::UnsupportedVersion(version));
        }

        buf[1] |= FLAG_ENCRYPTED;
        buf[2] = (buf[2] & 0xF0) | (self.current.wire_epoch & 0x0F);

        let (header_slice, rest) = buf.split_at_mut(USP_HEADER_LEN);
        let (payload, tag_area) = rest.split_at_mut(payload_len);

        let mut header_arr = [0u8; USP_HEADER_LEN];
        header_arr.copy_from_slice(header_slice);
        let nonce_bytes = build_nonce(self.current.salt, &header_arr);
        let nonce = Nonce::assume_unique_for_key(nonce_bytes);
        let aad = Aad::from(&header_arr);

        let tag = self
            .current
            .key
            .seal_in_place_separate_tag(nonce, aad, payload)
            .map_err(|_| CryptoError::SealFailed)?;
        tag_area[..USP_AEAD_TAG_LEN].copy_from_slice(tag.as_ref());

        Ok(required)
    }
}

struct RxEpochSlot {
    epoch: EpochKey,
    replay: [ReplayWindow; MAX_STREAMS],
}

impl RxEpochSlot {
    const fn new(epoch: EpochKey) -> Self {
        Self {
            epoch,
            replay: [ReplayWindow::new(); MAX_STREAMS],
        }
    }
}

/// Receive-side USP AEAD cipher with per-stream 64-bit anti-replay sliding windows and
/// seamless key-epoch rotation (current + previous grace slot + pre-derived next epoch).
pub struct MediaRxCipher {
    schedule: KeySchedule,
    current: RxEpochSlot,
    previous: Option<RxEpochSlot>,
    next: EpochKey,
}

impl fmt::Debug for MediaRxCipher {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("MediaRxCipher")
            .field("suite", &self.schedule.suite)
            .field("epoch_counter", &self.current.epoch.epoch_counter)
            .field("wire_epoch", &self.current.epoch.wire_epoch)
            .field("has_previous_epoch", &self.previous.is_some())
            .finish_non_exhaustive()
    }
}

impl MediaRxCipher {
    /// Returns the active 4-bit wire `key_epoch` (`0..=15`).
    #[inline]
    pub const fn wire_epoch(&self) -> u8 {
        self.current.epoch.wire_epoch
    }

    /// Returns the monotonic RX epoch counter.
    #[inline]
    pub const fn epoch_counter(&self) -> u64 {
        self.current.epoch.epoch_counter
    }

    /// Returns the active 4-byte directional session salt.
    #[inline]
    pub const fn session_salt(&self) -> [u8; USP_SALT_LEN] {
        self.current.epoch.salt
    }

    /// Returns the configured [`CipherSuite`].
    #[inline]
    pub const fn suite(&self) -> CipherSuite {
        self.schedule.suite
    }

    /// Explicitly advances the active RX epoch, retaining the previous epoch for
    /// in-flight reordered packets until the next rotation or [`Self::retire_previous_epoch`].
    pub fn rotate_epoch(&mut self) -> Result<u8, CryptoError> {
        let next_after = self.next.epoch_counter.wrapping_add(1);
        let future_next = self.schedule.derive_epoch(next_after)?;
        let promoted = std::mem::replace(&mut self.next, future_next);
        let old_current = std::mem::replace(&mut self.current, RxEpochSlot::new(promoted));
        self.previous = Some(old_current);
        Ok(self.current.epoch.wire_epoch)
    }

    /// Retires the previous grace epoch key immediately.
    pub fn retire_previous_epoch(&mut self) {
        self.previous = None;
    }

    /// Authenticates the 16-byte header as AAD, enforces per-stream anti-replay, and
    /// decrypts `packet[16..]` in-place with ZERO heap allocations.
    ///
    /// On success, the plaintext occupies `packet[16 .. 16 + payload_len]` and `Ok(payload_len)`
    /// is returned. Forged packets never advance replay windows or trigger epoch rotation.
    #[inline]
    pub fn open_in_place(&mut self, packet: &mut [u8]) -> Result<usize, CryptoError> {
        if packet.len() < USP_CRYPTO_OVERHEAD {
            return Err(CryptoError::PacketTooShort {
                actual: packet.len(),
                minimum: USP_CRYPTO_OVERHEAD,
            });
        }
        let version = packet[0] >> 4;
        if version != USP_VERSION {
            return Err(CryptoError::UnsupportedVersion(version));
        }
        if (packet[1] & FLAG_ENCRYPTED) == 0 {
            return Err(CryptoError::UnencryptedPacket);
        }

        let stream_id = (packet[2] >> 4) as usize;
        let wire_epoch = packet[2] & 0x0F;
        let packet_seq = u16::from_le_bytes([packet[4], packet[5]]);

        let mut header_arr = [0u8; USP_HEADER_LEN];
        header_arr.copy_from_slice(&packet[..USP_HEADER_LEN]);

        if wire_epoch == self.current.epoch.wire_epoch {
            if !self.current.replay[stream_id].check(packet_seq) {
                return Err(CryptoError::ReplayDetected {
                    stream_id: stream_id as u8,
                    packet_seq,
                });
            }
            let payload_len = decrypt_slice(
                &self.current.epoch,
                &header_arr,
                &mut packet[USP_HEADER_LEN..],
            )?;
            self.current.replay[stream_id].record(packet_seq);
            return Ok(payload_len);
        }

        if let Some(prev) = self.previous.as_mut()
            && wire_epoch == prev.epoch.wire_epoch
        {
            if !prev.replay[stream_id].check(packet_seq) {
                return Err(CryptoError::ReplayDetected {
                    stream_id: stream_id as u8,
                    packet_seq,
                });
            }
            let payload_len =
                decrypt_slice(&prev.epoch, &header_arr, &mut packet[USP_HEADER_LEN..])?;
            prev.replay[stream_id].record(packet_seq);
            return Ok(payload_len);
        }

        if wire_epoch == self.next.wire_epoch {
            // Verify authenticity BEFORE promoting epoch or touching replay state.
            let payload_len =
                decrypt_slice(&self.next, &header_arr, &mut packet[USP_HEADER_LEN..])?;
            self.rotate_epoch()?;
            self.current.replay[stream_id].record(packet_seq);
            return Ok(payload_len);
        }

        Err(CryptoError::UnknownKeyEpoch(wire_epoch))
    }
}

#[inline]
fn decrypt_slice(
    epoch: &EpochKey,
    header_arr: &[u8; USP_HEADER_LEN],
    ciphertext_and_tag: &mut [u8],
) -> Result<usize, CryptoError> {
    let nonce_bytes = build_nonce(epoch.salt, header_arr);
    let nonce = Nonce::assume_unique_for_key(nonce_bytes);
    let aad = Aad::from(header_arr);
    let plaintext = epoch
        .key
        .open_in_place(nonce, aad, ciphertext_and_tag)
        .map_err(|_| CryptoError::AuthenticationFailed)?;
    Ok(plaintext.len())
}

/// Combined bidirectional 0-RTT USP media AEAD cipher (can be split into independent
/// lock-free [`MediaTxCipher`] and [`MediaRxCipher`] halves for dedicated OS threads).
#[derive(Debug)]
pub struct MediaCipher {
    tx: MediaTxCipher,
    rx: MediaRxCipher,
}

impl MediaCipher {
    /// Derives bidirectional 0-RTT TX/RX AEAD keys and 4-byte directional salts via
    /// HKDF-SHA256 from an mTLS exporter secret and session identifier.
    pub fn from_exporter_secret(
        exporter_secret: &[u8],
        session_id: &[u8],
        role: SessionRole,
        suite: CipherSuite,
    ) -> Result<Self, CryptoError> {
        let tx_schedule =
            KeySchedule::new(exporter_secret, session_id, suite, role.tx_dir_label())?;
        let rx_schedule =
            KeySchedule::new(exporter_secret, session_id, suite, role.rx_dir_label())?;

        let tx_initial = tx_schedule.derive_epoch(0)?;
        let rx_initial = rx_schedule.derive_epoch(0)?;
        let rx_next = rx_schedule.derive_epoch(1)?;

        Ok(Self {
            tx: MediaTxCipher {
                schedule: tx_schedule,
                current: tx_initial,
            },
            rx: MediaRxCipher {
                schedule: rx_schedule,
                current: RxEpochSlot::new(rx_initial),
                previous: None,
                next: rx_next,
            },
        })
    }

    /// Splits this cipher into independent lock-free TX and RX halves for dedicated OS threads.
    #[inline]
    pub fn split(self) -> (MediaTxCipher, MediaRxCipher) {
        (self.tx, self.rx)
    }

    /// Borrows the transmit cipher half.
    #[inline]
    pub const fn tx(&self) -> &MediaTxCipher {
        &self.tx
    }

    /// Borrows the transmit cipher half mutably.
    #[inline]
    pub fn tx_mut(&mut self) -> &mut MediaTxCipher {
        &mut self.tx
    }

    /// Borrows the receive cipher half.
    #[inline]
    pub const fn rx(&self) -> &MediaRxCipher {
        &self.rx
    }

    /// Borrows the receive cipher half mutably.
    #[inline]
    pub fn rx_mut(&mut self) -> &mut MediaRxCipher {
        &mut self.rx
    }

    /// Encrypts `buf[16 .. 16 + payload_len]` in-place with zero heap allocations.
    #[inline]
    pub fn seal_in_place(&self, buf: &mut [u8], payload_len: usize) -> Result<usize, CryptoError> {
        self.tx.seal_in_place(buf, payload_len)
    }

    /// Authenticates and decrypts `packet` in-place with zero heap allocations.
    #[inline]
    pub fn open_in_place(&mut self, packet: &mut [u8]) -> Result<usize, CryptoError> {
        self.rx.open_in_place(packet)
    }

    /// Rotates the TX key epoch and returns the new 4-bit wire epoch.
    #[inline]
    pub fn rotate_tx_epoch(&mut self) -> Result<u8, CryptoError> {
        self.tx.rotate_epoch()
    }

    /// Explicitly rotates the RX key epoch and returns the new 4-bit wire epoch.
    #[inline]
    pub fn rotate_rx_epoch(&mut self) -> Result<u8, CryptoError> {
        self.rx.rotate_epoch()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_pair(suite: CipherSuite) -> (MediaCipher, MediaCipher) {
        let exporter = [0xA5u8; 32];
        let session_id = b"usp-session-test-0001";
        let client =
            MediaCipher::from_exporter_secret(&exporter, session_id, SessionRole::Initiator, suite)
                .unwrap();
        let server =
            MediaCipher::from_exporter_secret(&exporter, session_id, SessionRole::Responder, suite)
                .unwrap();
        (client, server)
    }

    #[test]
    fn wire_header_and_nonce_exact_byte_contract() {
        let hdr = WireHeader {
            version: USP_VERSION,
            packet_type: 3, // DamageTile
            flags: FLAG_KEYFRAME | FLAG_ENCRYPTED | FLAG_END_OF_FRAME,
            stream_id: 0x0A,
            key_epoch: 0x05,
            slice_id: 0x0C,
            codec_mode: 0x02,
            packet_seq: 0x1234,
            frame_id: 0x00AB_CDEF,
            sym_idx: 0x77,
            data_k: 16,
            parity_m: 4,
            capture_ts_us: 0xDEAD_BEEF,
        };
        let bytes = hdr.to_bytes();
        assert_eq!(bytes[0], 0x13); // (1 << 4) | 3
        assert_eq!(bytes[1], 0x25); // 0x01 | 0x20 | 0x04
        assert_eq!(bytes[2], 0xA5); // (0xA << 4) | 0x5
        assert_eq!(bytes[3], 0xC2); // (0xC << 4) | 0x2
        assert_eq!(&bytes[4..6], &[0x34, 0x12]); // LE u16
        assert_eq!(&bytes[6..9], &[0xEF, 0xCD, 0xAB]); // LE u24
        assert_eq!(bytes[9], 0x77);
        assert_eq!(bytes[10], 16);
        assert_eq!(bytes[11], 4);
        assert_eq!(&bytes[12..16], &[0xEF, 0xBE, 0xAD, 0xDE]); // LE u32

        let decoded = WireHeader::from_bytes(&bytes).unwrap();
        assert_eq!(decoded, hdr);

        let salt = [0x11, 0x22, 0x33, 0x44];
        let nonce = build_nonce(salt, &bytes);
        assert_eq!(&nonce[0..4], &salt);
        assert_eq!(nonce[4], bytes[2]); // 0xA5
        assert_eq!(&nonce[5..8], &bytes[6..9]); // [0xEF, 0xCD, 0xAB]
        assert_eq!(&nonce[8..10], &bytes[4..6]); // [0x34, 0x12]
        assert_eq!(nonce[10], bytes[3] >> 4); // 0x0C
        assert_eq!(nonce[11], bytes[9]); // 0x77

        // Cross-check exact field-based formula from proto-spec against raw header slice indexing:
        let frame_le = hdr.frame_id.to_le_bytes();
        let seq_le = hdr.packet_seq.to_le_bytes();
        let proto_spec_nonce = [
            salt[0],
            salt[1],
            salt[2],
            salt[3],
            (hdr.stream_id << 4) | (hdr.key_epoch & 0x0F),
            frame_le[0],
            frame_le[1],
            frame_le[2],
            seq_le[0],
            seq_le[1],
            hdr.slice_id,
            hdr.sym_idx,
        ];
        assert_eq!(nonce, proto_spec_nonce);
    }

    #[test]
    fn hkdf_derivation_is_deterministic_and_directional() {
        let exporter = [0x42u8; 32];
        let session_a = b"session-alpha";
        let session_b = b"session-beta";

        let i1 = MediaCipher::from_exporter_secret(
            &exporter,
            session_a,
            SessionRole::Initiator,
            CipherSuite::Aes128Gcm,
        )
        .unwrap();
        let i2 = MediaCipher::from_exporter_secret(
            &exporter,
            session_a,
            SessionRole::Initiator,
            CipherSuite::Aes128Gcm,
        )
        .unwrap();
        let r1 = MediaCipher::from_exporter_secret(
            &exporter,
            session_a,
            SessionRole::Responder,
            CipherSuite::Aes128Gcm,
        )
        .unwrap();
        let diff_session = MediaCipher::from_exporter_secret(
            &exporter,
            session_b,
            SessionRole::Initiator,
            CipherSuite::Aes128Gcm,
        )
        .unwrap();

        assert_eq!(i1.tx().session_salt(), i2.tx().session_salt());
        assert_eq!(i1.rx().session_salt(), i2.rx().session_salt());
        assert_eq!(i1.tx().session_salt(), r1.rx().session_salt());
        assert_eq!(i1.rx().session_salt(), r1.tx().session_salt());
        assert_ne!(i1.tx().session_salt(), i1.rx().session_salt());
        assert_ne!(i1.tx().session_salt(), diff_session.tx().session_salt());
    }

    #[test]
    fn seal_open_roundtrip_both_cipher_suites() {
        for suite in [CipherSuite::Aes128Gcm, CipherSuite::ChaCha20Poly1305] {
            let (mut client, mut server) = test_pair(suite);
            let plaintext = b"ultra-low-latency USP video slice payload 1234567890!";

            let mut buf = [0u8; 256];
            let hdr = WireHeader {
                packet_type: 0,
                flags: FLAG_KEYFRAME,
                stream_id: 2,
                slice_id: 3,
                codec_mode: 0,
                packet_seq: 1,
                frame_id: 42,
                sym_idx: 0,
                data_k: 4,
                parity_m: 1,
                capture_ts_us: 999_123,
                ..WireHeader::default()
            };
            hdr.encode_into(&mut buf).unwrap();
            buf[USP_HEADER_LEN..USP_HEADER_LEN + plaintext.len()].copy_from_slice(plaintext);

            let wire_len = client.seal_in_place(&mut buf, plaintext.len()).unwrap();
            assert_eq!(wire_len, plaintext.len() + USP_CRYPTO_OVERHEAD);
            assert_ne!(buf[1] & FLAG_ENCRYPTED, 0);
            // Ciphertext must not match plaintext.
            assert_ne!(
                &buf[USP_HEADER_LEN..USP_HEADER_LEN + plaintext.len()],
                plaintext
            );

            let out_len = server.open_in_place(&mut buf[..wire_len]).unwrap();
            assert_eq!(out_len, plaintext.len());
            assert_eq!(
                &buf[USP_HEADER_LEN..USP_HEADER_LEN + out_len],
                plaintext.as_slice()
            );

            // Reverse direction (server -> client) works with independent directional keys.
            let reply = b"feedback-ack-payload";
            hdr.encode_into(&mut buf).unwrap();
            buf[USP_HEADER_LEN..USP_HEADER_LEN + reply.len()].copy_from_slice(reply);
            let reply_wire = server.seal_in_place(&mut buf, reply.len()).unwrap();
            let reply_len = client.open_in_place(&mut buf[..reply_wire]).unwrap();
            assert_eq!(&buf[USP_HEADER_LEN..USP_HEADER_LEN + reply_len], reply);
        }
    }

    #[test]
    fn tampered_header_aad_is_rejected_for_every_header_byte() {
        for byte_idx in 0..USP_HEADER_LEN {
            let (client, mut server) = test_pair(CipherSuite::Aes128Gcm);
            let mut buf = [0u8; 128];
            let hdr = WireHeader {
                stream_id: 1,
                packet_seq: 7,
                frame_id: 100,
                capture_ts_us: 55_555,
                ..WireHeader::default()
            };
            hdr.encode_into(&mut buf).unwrap();
            let msg = b"authenticated-aad-check";
            buf[USP_HEADER_LEN..USP_HEADER_LEN + msg.len()].copy_from_slice(msg);
            let wire_len = client.seal_in_place(&mut buf, msg.len()).unwrap();

            // Flip a bit in `byte_idx` of the 16-byte header.
            buf[byte_idx] ^= 0x01;
            let res = server.open_in_place(&mut buf[..wire_len]);
            assert!(
                res.is_err(),
                "tampering header byte {byte_idx} must fail decryption"
            );
        }
    }

    #[test]
    fn replay_attack_and_window_wraparound() {
        let (client, mut server) = test_pair(CipherSuite::Aes128Gcm);
        let send_one = |seq: u16, frame_id: u32| -> (Vec<u8>, usize) {
            let mut buf = vec![0u8; 128];
            let hdr = WireHeader {
                stream_id: 3,
                packet_seq: seq,
                frame_id,
                ..WireHeader::default()
            };
            hdr.encode_into(&mut buf).unwrap();
            let payload = b"frame-slice";
            buf[USP_HEADER_LEN..USP_HEADER_LEN + payload.len()].copy_from_slice(payload);
            let wire_len = client.seal_in_place(&mut buf, payload.len()).unwrap();
            (buf, wire_len)
        };

        let (pkt10, len10) = send_one(10, 1);
        let mut copy1 = pkt10.clone();
        assert!(server.open_in_place(&mut copy1[..len10]).is_ok());

        // Exact replay must fail.
        let mut copy2 = pkt10;
        assert_eq!(
            server.open_in_place(&mut copy2[..len10]),
            Err(CryptoError::ReplayDetected {
                stream_id: 3,
                packet_seq: 10
            })
        );

        // Out-of-order within 64 packets behind succeeds once, then fails on replay.
        let (pkt5, len5) = send_one(5, 1);
        let mut copy_a = pkt5.clone();
        assert!(server.open_in_place(&mut copy_a[..len5]).is_ok());
        let mut copy_b = pkt5;
        assert!(matches!(
            server.open_in_place(&mut copy_b[..len5]),
            Err(CryptoError::ReplayDetected { .. })
        ));

        // Advance past wraparound boundary (65530 -> 65535 -> 0 -> 1 -> 2).
        for (idx, seq) in [65_530u16, 65_535, 0, 1, 2].into_iter().enumerate() {
            let (mut pkt, len) = send_one(seq, 2 + idx as u32);
            assert!(
                server.open_in_place(&mut pkt[..len]).is_ok(),
                "wrap seq {seq} should pass"
            );
        }
        // Late packet 65534 (4 behind highest=2) still inside 64-packet window.
        let (mut late, len_late) = send_one(65_534, 99);
        assert!(server.open_in_place(&mut late[..len_late]).is_ok());

        // Ancient packet 65470 (68 behind highest=2) falls outside 64-packet window.
        let (mut ancient, len_ancient) = send_one(65_470, 99);
        assert!(matches!(
            server.open_in_place(&mut ancient[..len_ancient]),
            Err(CryptoError::ReplayDetected { .. })
        ));
    }

    #[test]
    fn key_epoch_rotation_and_in_flight_grace_window() {
        let (mut client, mut server) = test_pair(CipherSuite::Aes128Gcm);

        let seal_pkt = |c: &MediaCipher, seq: u16, frame_id: u32| -> (Vec<u8>, usize) {
            let mut buf = vec![0u8; 128];
            let hdr = WireHeader {
                stream_id: 0,
                packet_seq: seq,
                frame_id,
                ..WireHeader::default()
            };
            hdr.encode_into(&mut buf).unwrap();
            buf[USP_HEADER_LEN..USP_HEADER_LEN + 8].copy_from_slice(b"epoch-ok");
            let len = c.seal_in_place(&mut buf, 8).unwrap();
            (buf, len)
        };

        // Epoch 0 packets: keep one in-flight to deliver AFTER epoch 1 arrives.
        let (mut e0_p1, l0_1) = seal_pkt(&client, 1, 1);
        let (mut e0_late, l0_late) = seal_pkt(&client, 2, 1);
        assert!(server.open_in_place(&mut e0_p1[..l0_1]).is_ok());

        // Rotate client TX to epoch 1 (and test full 16+ wraparound rotations too!).
        assert_eq!(client.rotate_tx_epoch().unwrap(), 1);
        let (mut e1_p1, l1_1) = seal_pkt(&client, 1, 2);

        // Forged epoch 1 packet must NOT promote server's epoch.
        let mut forged = e1_p1.clone();
        forged[USP_HEADER_LEN] ^= 0xFF;
        assert_eq!(
            server.open_in_place(&mut forged[..l1_1]),
            Err(CryptoError::AuthenticationFailed)
        );
        assert_eq!(server.rx().wire_epoch(), 0);

        // Valid epoch 1 packet promotes server cleanly to epoch 1.
        assert!(server.open_in_place(&mut e1_p1[..l1_1]).is_ok());
        assert_eq!(server.rx().wire_epoch(), 1);

        // In-flight epoch 0 packet still decrypts via previous-epoch grace slot!
        assert!(server.open_in_place(&mut e0_late[..l0_late]).is_ok());

        // Rotate across full 4-bit wraparound (epochs 2..=17).
        for step in 2u64..=17 {
            let wire = client.rotate_tx_epoch().unwrap();
            assert_eq!(wire, (step & 0x0F) as u8);
            let (mut pkt, len) = seal_pkt(&client, step as u16, step as u32 + 10);
            assert!(server.open_in_place(&mut pkt[..len]).is_ok());
            assert_eq!(server.rx().epoch_counter(), step);
            assert_eq!(server.rx().wire_epoch(), wire);
        }
    }

    #[test]
    fn hkdf_matches_rfc_section_3_1_byte_for_byte() {
        let exporter = [0x5Au8; 32];
        let session_id = [0x11u8; 16];
        let prk = hkdf::Salt::new(hkdf::HKDF_SHA256, &session_id).extract(&exporter);

        for (suite, suite_str, alg) in [
            (CipherSuite::Aes128Gcm, "aes128gcm", &aead::AES_128_GCM),
            (
                CipherSuite::ChaCha20Poly1305,
                "chacha20poly1305",
                &aead::CHACHA20_POLY1305,
            ),
        ] {
            let mut initiator = MediaCipher::from_exporter_secret(
                &exporter,
                &session_id,
                SessionRole::Initiator,
                suite,
            )
            .unwrap();
            let mut responder = MediaCipher::from_exporter_secret(
                &exporter,
                &session_id,
                SessionRole::Responder,
                suite,
            )
            .unwrap();

            for target_epoch in [0u64, 1, 16] {
                while initiator.tx().epoch_counter() < target_epoch {
                    initiator.rotate_tx_epoch().unwrap();
                    responder.rotate_tx_epoch().unwrap();
                }

                for (dir, tx_cipher) in [("c2s", initiator.tx()), ("s2c", responder.tx())] {
                    let mut expected_key_info =
                        format!("usp-v1/{dir}/{suite_str}/key/").into_bytes();
                    expected_key_info.extend_from_slice(&target_epoch.to_le_bytes());
                    let mut expected_salt_info =
                        format!("usp-v1/{dir}/{suite_str}/salt/").into_bytes();
                    expected_salt_info.extend_from_slice(&target_epoch.to_le_bytes());

                    let mut expected_key = vec![0u8; alg.key_len()];
                    prk.expand(
                        &[expected_key_info.as_slice()],
                        KeyMaterialLen(alg.key_len()),
                    )
                    .unwrap()
                    .fill(&mut expected_key)
                    .unwrap();
                    let mut expected_salt = [0u8; USP_SALT_LEN];
                    prk.expand(
                        &[expected_salt_info.as_slice()],
                        KeyMaterialLen(USP_SALT_LEN),
                    )
                    .unwrap()
                    .fill(&mut expected_salt)
                    .unwrap();

                    assert_eq!(tx_cipher.session_salt(), expected_salt);

                    // Cross-check full AEAD ciphertext + tag against independent RFC derivation.
                    let proto_hdr = PacketHeader::new(
                        PacketType::VideoSlice,
                        PacketFlags::KEYFRAME | PacketFlags::ENCRYPTED,
                        2,
                        (target_epoch & 0x0F) as u8,
                        1,
                        CodecMode::Hevc,
                        42 + target_epoch as u16,
                        99,
                        0,
                        4,
                        1,
                        123_456,
                    );
                    let mut pkt_impl = [0u8; 64];
                    proto_hdr.encode_into(&mut pkt_impl).unwrap();
                    let plaintext = b"rfc-3.1-cross-check";
                    pkt_impl[USP_HEADER_LEN..USP_HEADER_LEN + plaintext.len()]
                        .copy_from_slice(plaintext);
                    let wire_len = tx_cipher
                        .seal_in_place(&mut pkt_impl, plaintext.len())
                        .unwrap();

                    let mut pkt_ref = [0u8; 64];
                    proto_hdr.encode_into(&mut pkt_ref).unwrap();
                    pkt_ref[USP_HEADER_LEN..USP_HEADER_LEN + plaintext.len()]
                        .copy_from_slice(plaintext);
                    let nonce_bytes = proto_hdr.aead_nonce(expected_salt);
                    let ref_key = LessSafeKey::new(UnboundKey::new(alg, &expected_key).unwrap());
                    let mut aad_bytes = [0u8; USP_HEADER_LEN];
                    aad_bytes.copy_from_slice(&pkt_ref[..USP_HEADER_LEN]);
                    let tag = ref_key
                        .seal_in_place_separate_tag(
                            Nonce::assume_unique_for_key(nonce_bytes),
                            Aad::from(&aad_bytes),
                            &mut pkt_ref[USP_HEADER_LEN..USP_HEADER_LEN + plaintext.len()],
                        )
                        .unwrap();
                    pkt_ref[USP_HEADER_LEN + plaintext.len()..wire_len]
                        .copy_from_slice(tag.as_ref());

                    assert_eq!(&pkt_impl[..wire_len], &pkt_ref[..wire_len]);
                }
            }
        }
    }

    #[test]
    fn wire_header_roundtrips_with_proto_packet_header() {
        let proto = PacketHeader::new(
            PacketType::DamageTile,
            PacketFlags::END_OF_SLICE | PacketFlags::ENCRYPTED | PacketFlags::LTR_CANDIDATE,
            7,
            11,
            5,
            CodecMode::YCoCgRLossless,
            0xBEEF,
            0x00C0_FFEE,
            13,
            32,
            6,
            0x1234_5678,
        );
        let wire_hdr = WireHeader::from(proto);
        let mut proto_bytes = [0u8; USP_HEADER_LEN];
        proto.encode_into(&mut proto_bytes).unwrap();
        assert_eq!(wire_hdr.to_bytes(), proto_bytes);
        assert_eq!(PacketHeader::try_from(wire_hdr).unwrap(), proto);

        let salt = [0xDE, 0xAD, 0xCA, 0xFE];
        assert_eq!(build_nonce(salt, &proto_bytes), proto.aead_nonce(salt));
        assert_eq!(
            ProtoCipherSuite::from(CipherSuite::from(ProtoCipherSuite::ChaCha20Poly1305)),
            ProtoCipherSuite::ChaCha20Poly1305
        );
    }
}
