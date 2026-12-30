# USP v1 — Unbezel Stream Protocol Specification (RFC)

- **Status:** Draft Normative Specification (Phase 0 / Phase 1)
- **Protocol Version:** `USP_VERSION = 1`
- **Reference Crate:** `crates/unbezel-stream-proto` (`#![forbid(unsafe_code)]`, zero-alloc hot plane)
- **Byte Order:** All multi-byte wire integers are **Little-Endian (LE)** unless explicitly stated otherwise.

---

## 1. Design Goals & Architecture Overview

USP (Unbezel Stream Protocol v1) is the ultra-low-latency desktop and video media plane paired with Unbezel's existing mTLS QUIC control plane (`unbezel/1`). It is engineered for local-area wired, Wi-Fi 5/6/6E, and direct peer-to-peer screen streaming with native-monitor responsiveness:

1. **Zero Head-of-Line Blocking:** Media frames travel over dedicated raw UDP datagrams (with seamless fallback to RFC 9221 QUIC unreliable datagrams when UDP ports are blocked).
2. **Zero-Allocation Fixed Wire Plane:** Every hot-path header and payload descriptor uses fixed Little-Endian binary layouts directly readable/writable on caller-provided `&[u8]` / `&mut [u8]` slices — never `serde`/`postcard` on the media data plane.
3. **Zero Wire Nonce Overhead (32B Total Crypto+Header Overhead):** A 16-byte plaintext header serves as AEAD AAD and deterministically constructs the 12-byte AEAD nonce alongside a 4-byte directional HKDF salt, appending only a 16-byte AEAD tag.
4. **0-RTT Setup & 0-RTT Loss Recovery:** Session keys derive immediately via TLS 1.3 keying material exporter from the existing mTLS QUIC session; packet losses recover in 0-RTT via systematic Cauchy Reed-Solomon FEC over GF(2^8), escalating to Long-Term Reference (LTR) delta frames on extreme bursts rather than giant IDR bitrate spikes.
5. **Hybrid Desktop 4:4:4 + Hardware Video:** Combines static-idle 0-byte silence, 16-byte `BlitOp` scroll/move commands, lossless 4:4:4 `YCoCg-R` `DamageTile` patches for crisp subpixel text/UI, decoupled cached `CursorShape` overlays, and sub-frame hardware `VideoSlice` streaming for sustained motion.

---

## 2. Exact 16-Byte Little-Endian Wire Header (`HEADER_LEN = 16`)

Every USP v1 media datagram begins with the exact 16-byte header below. The 16 bytes are transmitted unencrypted and authenticated as AEAD Associated Data (AAD) when `PacketFlags::ENCRYPTED` (`0x20`) is set.

```text
 0                   1                   2                   3
 0 1 2 3 4 5 6 7 8 9 0 1 2 3 4 5 6 7 8 9 0 1 2 3 4 5 6 7 8 9 0 1
+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+
|version|pkt_typ|     flags     |strm_id|k_epoch|slc_id | codec |  Bytes 0..4
+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+
|       packet_seq (u16 LE)     |        frame_id[0..2]         |  Bytes 4..8
+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+
|  frame_id[2]  |    sym_idx    |    data_k     |   parity_m    |  Bytes 8..12
+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+
|                      capture_ts_us (u32 LE)                   |  Bytes 12..16
+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+
```

### 2.1 Field Specification

| Offset | Size | Field | Layout / Semantics |
| :--- | :---: | :--- | :--- |
| `0` | 1 B | `version` / `packet_type` | `(version: 4b << 4) \| (packet_type: 4b)`. `version` MUST be `1` (`USP_VERSION`). |
| `1` | 1 B | `flags` | 8-bit bitmask (`PacketFlags`, see §2.3). |
| `2` | 1 B | `stream_id` / `key_epoch` | `(stream_id: 4b << 4) \| (key_epoch: 4b)`. Both in `0..=15`. |
| `3` | 1 B | `slice_id` / `codec_mode` | `(slice_id: 4b << 4) \| (codec_mode: 4b)`. `slice_id` in `0..=15`. |
| `4..6` | 2 B | `packet_seq` | `u16` LE per-stream wrapping packet sequence number. |
| `6..9` | 3 B | `frame_id` | `u24` LE counter stored in `u32` masked to `0x00FF_FFFF`. Desktop and video share one counter that advances per FEC block and wraps after 16,777,216 blocks. |
| `9` | 1 B | `sym_idx` | Frame-wide symbol index within the `(stream_id, frame_id)` FEC block: `0..data_k` for source symbols, `data_k..(data_k + parity_m)` for parity symbols. |
| `10` | 1 B | `data_k` | Number of source data symbols in this FEC block (`0` for non-FEC packets, `1..=128` for FEC blocks). |
| `11` | 1 B | `parity_m` | Number of Reed-Solomon parity symbols in this FEC block (`0..=64`). |
| `12..16` | 4 B | `capture_ts_us` | `u32` LE sender monotonic microsecond timestamp at capture/generation (wraps every ~71.58 minutes). |

### 2.2 `PacketType` (Low Nibble of Byte 0)

| Value | Variant | Payload Structure |
| :---: | :--- | :--- |
| `0` | `VideoSlice` | Compressed hardware/software video slice bitstream (see §4.1) |
| `1` | `FecParity` | Systematic Cauchy RS GF(2^8) parity symbol bytes (see §4.2, §5) |
| `2` | `BlitOp` | Packed sequence of 16-byte `BlitOp` records (see §4.3) |
| `3` | `DamageTile` | 12-byte `DamageTileHeader` + encoded 4:4:4 tile payload (see §4.4) |
| `4` | `CursorShape` | 20-byte `CursorShapeHeader` + optional cursor bitmap (see §4.5) |
| `5` | `AudioFrame` | Raw Opus audio packet bytes (see §4.6) |
| `6` | `FeedbackAck` | Fixed 28-byte receiver SACK / OWD / LTR telemetry (see §4.7) |
| `7` | `ControlSync` | Fixed 16-byte in-band sync command + optional MTU probe padding (see §4.8) |
| `8..=15` | *Reserved* | Receiver MUST reject with `UnknownPacketType` |

### 2.3 `PacketFlags` (Byte 1)

| Bit | Hex | Name | Meaning |
| :---: | :---: | :--- | :--- |
| `0` | `0x01` | `KEYFRAME` | Packet belongs to an IDR or the first block of a desktop keyframe |
| `1` | `0x02` | `END_OF_SLICE` | Final packet of the current sub-frame `slice_id` |
| `2` | `0x04` | `END_OF_FRAME` | Last source symbol and any parity symbols of the final block of a logical frame |
| `3` | `0x08` | `LTR_CANDIDATE` | Frame is eligible for retention in decoder LTR reference pool |
| `4` | `0x10` | `RETRANSMIT_HINT` | Advisory flag indicating recovery / retransmission emission |
| `5` | `0x20` | `ENCRYPTED` | Payload is AEAD-encrypted with 16-byte tag appended |
| `6` | `0x40` | `JUMBO_MTU` | Packet uses LAN Jumbo MTU (`> 1500` bytes) |
| `7` | `0x80` | `IDLE_HEARTBEAT` | Keepalive / static-idle heartbeat carrying no new pixel updates |

### 2.4 `CodecMode` (Low Nibble of Byte 3)

| Value | Variant | Description |
| :---: | :--- | :--- |
| `0` | `Hevc` | H.265 / HEVC Annex-B hardware video bitstream |
| `1` | `H264` | H.264 / AVC Annex-B hardware video bitstream |
| `2` | `Av1` | AV1 OBU video bitstream |
| `3` | `YCoCgRLossless` | Reversible integer 4:4:4 `YCoCg-R` micro-tile codec |
| `4` | `BlitOps` | Framebuffer rectangle copy / scroll operations |
| `5` | `Opus` | Opus low-latency audio stream |
| `6` | `RawControl` | Fixed binary control, feedback, or cursor metadata |
| `7..=15` | *Reserved* | Receiver MUST reject with `UnknownCodecMode` |

### 2.5 Wrap-Aware Serial Arithmetic (`frame_id` & `packet_seq`)

Both `frame_id` (24-bit) and `packet_seq` (16-bit) follow RFC 1982 serial-number arithmetic:

- `frame_id_diff(a, b) = (((a.wrapping_sub(b) & 0x00FF_FFFF) << 8) as i32) >> 8` yielding signed distance in `[-8_388_608, +8_388_607]`.
- `a` is strictly newer than `b` iff `frame_id_diff(a, b) > 0`.
- `seq_wrapping_diff(a, b) = a.wrapping_sub(b) as i16` yielding signed distance in `[-32768, +32767]`.

---

## 3. Security, 0-RTT HKDF-SHA256 Key Schedule & Deterministic AEAD Nonce

USP does **not** perform a separate public-key handshake on the UDP port. Authentication and forward secrecy are inherited in **0-RTT** from Unbezel's existing mTLS 1.3 QUIC control connection.

### 3.1 Keying Material Export & HKDF-SHA256 Derivation

1. Both peers export a 32-byte `exporter_secret` from the active mTLS TLS 1.3 session (RFC 8446 §7.5):
   - **Label:** `"EXPORTER-unbezel-usp-v1"` (`HKDF_EXPORTER_LABEL`)
   - **Context:** `session_id[0..16]` (16 random bytes generated by the offerer in `StreamOffer`)
2. Extract session PRK with `HKDF-SHA256`:
   ```text
   PRK = HKDF-Extract(salt = session_id[0..16], IKM = exporter_secret[0..32])
   ```
3. For each direction `dir in {"c2s", "s2c"}` (`c2s` = initiator/offerer-to-responder/acceptor, `s2c` = responder/acceptor-to-initiator/offerer), negotiated cipher suite label `suite in {"aes128gcm", "chacha20poly1305"}`, and monotonic 64-bit little-endian key epoch counter `epoch_u64_le` (whose low 4 bits `wire_epoch = (epoch_counter & 0x0F) as u8` travel on the wire in header byte 2), expand independent key and salt material:
   ```text
   key(dir, suite, epoch)  = HKDF-Expand(PRK, info = "usp-v1/" || dir || "/" || suite || "/key/"  || epoch_u64_le, L = key_len)
   salt(dir, suite, epoch) = HKDF-Expand(PRK, info = "usp-v1/" || dir || "/" || suite || "/salt/" || epoch_u64_le, L = 4)
   ```
   where `key_len = 16` for `CipherSuite::Aes128Gcm` (default; hardware AES-NI / ARMv8 Crypto multi-GB/s) and `key_len = 32` for `CipherSuite::ChaCha20Poly1305`. Using the 64-bit monotonic `epoch_counter` ensures keys never repeat even after wrapping the 4-bit wire `key_epoch` nibble (`epoch_counter >= 16`).

### 3.2 Deterministic 12-Byte AEAD Nonce (Zero Wire Nonce Bytes)

The 96-bit AEAD nonce is reconstructed identically at sender and receiver from the 4-byte directional `session_salt` and the 16-byte wire header:

| Nonce Bytes | Derivation from Struct Fields | Equivalent Raw Wire Header Slice |
| :--- | :--- | :--- |
| `nonce[0..4]` | `session_salt[0..4]` | *(derived via HKDF, never on wire)* |
| `nonce[4]` | `(stream_id << 4) \| (key_epoch & 0x0F)` | `header[2]` |
| `nonce[5..8]` | `frame_id_le[0..3]` | `header[6..9]` |
| `nonce[8..10]` | `packet_seq_le[0..2]` | `header[4..6]` |
| `nonce[10]` | `slice_id & 0x0F` | `header[3] >> 4` |
| `nonce[11]` | `sym_idx` | `header[9]` |

### 3.3 AEAD Wire Framing, Nonce Uniqueness & Anti-Replay

```text
+-----------------------+-----------------------------------+-------------------+
| 16B USP Header (AAD)  | Encrypted Payload (N bytes)       | 16B AEAD Tag      |
+-----------------------+-----------------------------------+-------------------+
|<-------------------- Total wire packet = N + 32 bytes ----------------------->|
```

- **AEAD Construction:** `ciphertext || tag = AEAD_Seal(key, nonce, aad = header[0..16], plaintext = payload)` performed strictly **in-place** inside pre-allocated MTU buffers.
- **Uniqueness Invariant:** Under a fixed `(dir, key_epoch)`, every transmitted packet MUST carry a unique `(stream_id, frame_id, packet_seq, slice_id, sym_idx)` tuple. Even retransmitted packets increment `packet_seq`, guaranteeing strict nonce uniqueness.
- **Mandatory Epoch Rotation:** Senders MUST rotate `key_epoch = (key_epoch + 1) & 0x0F` (signaled via `ControlSync::KeyEpochRotate` or monotonically observed on incoming authenticated headers) well before `frame_id` wraps `2^24` or before `2^28` packets are sealed under a single AES-GCM key (per NIST SP 800-38D). Receivers retain `(current_epoch - 1)` for a brief reorder grace window (~200 ms) and then zeroize old key material.
- **Anti-Replay Window:** Each `(stream_id)` maintains a 64-bit sliding anti-replay bitmap keyed on monotonic `(frame_id, packet_seq)`. Packets older than the window or already marked are dropped *before* touching decoder state; the bitmap is updated **only after** AEAD tag authentication succeeds.

---

## 4. Packet Payload Binary Layouts (All 8 `PacketType`s)

All payload layouts below represent the plaintext payload following the 16-byte USP header (before AEAD encryption / after AEAD decryption).

### 4.1 `PacketType::VideoSlice` (`0`)

- Carries a hardware/software encoded video slice (`CodecMode::Hevc`, `H264`, or `Av1`).
- For `Hevc` / `H264`, keyframes (`PacketFlags::KEYFRAME`) MUST prepend Annex-B parameter sets (VPS/SPS/PPS for HEVC; SPS/PPS for H.264) before the IDR slice NALU so decoders can recover cleanly on stream start or reset.
- When `data_k == 1 && parity_m == 0`, the payload is the raw slice bitstream with no extra framing header. When `data_k > 1 || parity_m > 0`, the payload uses FEC symbol framing (§5).

### 4.2 `PacketType::FecParity` (`1`)

- Carries a raw Cauchy Reed-Solomon parity symbol of length `S` bytes for the frame-wide `(stream_id, frame_id)` FEC block identified in the 16-byte header, with `sym_idx in data_k..(data_k + parity_m)`. See §5.

### 4.3 `PacketType::BlitOp` (`2`) — Packed 16-Byte Records (`BLIT_OP_LEN = 16`)

A `BlitOp` packet payload contains `N >= 1` contiguous 16-byte `BlitOp` records (`payload.len() == N * 16`; non-multiples of 16 MUST be rejected). Receivers apply operations strictly in array order using **overlap-safe copy (`memmove`) semantics** before compositing any `DamageTile` patches for the same logical desktop update.

The optional blit block and subsequent tile batches use consecutive `frame_id` values and share one `capture_ts_us`. A desktop keyframe starts with a `KEYFRAME` tile block. A delta requires a complete reference image. Receivers stage the blocks in order and publish one image only after decoding through `END_OF_FRAME`. A gap that outlasts the reorder window invalidates the reference and triggers `REQUEST_KEYFRAME`, even when the sender goes idle. See the [executable desktop model and regression cases](../formal/usp/README.md).

```text
Offset  Size  Field        Description
------  ----  -----------  -------------------------------------------------
 0..2    2 B  src_x        u16 LE source top-left X coordinate (pixels)
 2..4    2 B  src_y        u16 LE source top-left Y coordinate (pixels)
 4..6    2 B  dst_x        u16 LE destination top-left X coordinate (pixels)
 6..8    2 B  dst_y        u16 LE destination top-left Y coordinate (pixels)
 8..10   2 B  width        u16 LE rectangle width (pixels)
10..12   2 B  height       u16 LE rectangle height (pixels)
12..14   2 B  surface_id   u16 LE surface/display ID (0 = primary framebuffer)
14..16   2 B  flags        u16 LE BlitFlags (0x01 OVERLAP_SAFE, 0x02 VSCROLL, 0x04 HSCROLL)
```

### 4.4 `PacketType::DamageTile` (`3`) — 12-Byte `DamageTileHeader` + Tile Bytes

```text
Offset  Size  Field        Description
------  ----  -----------  -------------------------------------------------
 0..2    2 B  x            u16 LE destination top-left X coordinate (pixels)
 2..4    2 B  y            u16 LE destination top-left Y coordinate (pixels)
 4..6    2 B  width        u16 LE tile width (pixels)
 6..8    2 B  height       u16 LE tile height (pixels)
 8       1 B  encoding     TileEncoding: 0=RawPixels, 1=YCoCgRLossless,
                                         2=YCoCgRPaletteRle, 3=SolidFill, 4=HistoryRef
 9       1 B  flags        TileFlags: 0x01=SETTLE_REFINEMENT, 0x02=ALPHA_OPAQUE,
                                      0x04=BGR_ORDER, 0x08=HISTORY_INSERT
10..12   2 B  payload_len  u16 LE exact byte length of tile data immediately following
12..     N B  tile_data    Encoded pixel bytes (N == payload_len)
```

Multiple `DamageTile` records MAY be packed back-to-back in a single UDP datagram when MTU permits (each advancing by `12 + payload_len` bytes). Because `payload_len` is `u16` (max `65,535` bytes), encoders bound merged tile areas to `<= 16,320` pixels (`16,320 * 4 = 65,280 <= 65,535`) and fall back to `TileEncoding::RawPixels` if lossless coding ever expands beyond `65,535` bytes.

A `HISTORY_INSERT` stores the decoded tile in a synchronized 1,024-slot, two-way cache. A `HistoryRef` carries a little-endian 16-bit slot and 16-bit tag. Only committed writes may survive a fallback to video. If a reference cannot be resolved, abort the desktop update and request a new keyframe.

With lossless refinement enabled, track the entire area replaced by decoded video, including static pixels outside the detected motion regions. A later lossless update of a pending tile must cover the tile in full. Exclude pending tiles from `BlitOp` sources until repaired. See the [tile history and refinement models](../formal/usp/README.md#第八阶段图块历史缓存与渐进细化).

### 4.5 `PacketType::CursorShape` (`4`) — 20-Byte `CursorShapeHeader` + Optional Bitmap

Cursor positions fly on Unbezel's existing sub-millisecond KVM pointer datagram lane. `CursorShape` pushes only shape changes and leverages a receiver LRU cache keyed by `shape_hash`.

```text
Offset  Size  Field        Description
------  ----  -----------  -------------------------------------------------
 0..8    8 B  shape_hash   u64 LE deterministic 64-bit hash for receiver LRU cache
 8..10   2 B  width        u16 LE cursor width (pixels)
10..12   2 B  height       u16 LE cursor height (pixels)
12..14   2 B  hotspot_x    u16 LE click hotspot X offset (pixels)
14..16   2 B  hotspot_y    u16 LE click hotspot Y offset (pixels)
16       1 B  format       CursorPixelFormat: 0=Rgba8Premul, 1=Bgra8Premul,
                                              2=MonochromeMask, 3=CachedReference
17       1 B  flags        CursorFlags: 0x01=VISIBLE, 0x02=HIDPI_2X, 0x04=COMPRESSED_RLE
18..20   2 B  payload_len  u16 LE exact byte length of bitmap (0 if hidden/CachedReference)
20..     N B  bitmap       Optional cursor pixel data (N == payload_len)
```

### 4.6 `PacketType::AudioFrame` (`5`)

- Carries a 12-byte Little-Endian `AudioFrameHeader` (`codec_tag`, `channels`, `sample_rate_khz`, `flags`, `frame_samples`, `seq`, `capture_ts_us`) followed by encoded audio bytes (`Opus` low-latency CELT default via pure-Rust `rusty-opus`, `ImaAdpcm`, or lossless `Pcm16`).
- When `AUDIO_FLAG_HAS_RED` (`0x08`) is set in `AudioFrameHeader::flags`, a 6-byte LE subheader (`primary_len: u16`, `prev_len: u16`, `prev_frame_samples: u16`) precedes `[primary_bytes | prev_bytes]`, piggybacking frame `seq - 1` for 0-RTT single-drop recovery with zero extra packets.
- Audio frames travel in the `Urgent` transmit queue with pacer bypass so video IDR bursts never delay audio playout. Packet ordering and A/V synchronization use `seq`, `packet_seq`, and `capture_ts_us`.

### 4.7 `PacketType::FeedbackAck` (`6`) — Fixed 28-Byte Binary Payload (`FEEDBACK_ACK_LEN = 28`)

Emitted periodically by the receiver (e.g. every frame or every 5–10 ms during activity) to drive `UspCc` delay-gradient congestion control, Gilbert-Elliott adaptive FEC, and `LtrController`.

```text
Offset  Size  Field               Description
------  ----  ------------------  --------------------------------------------------
 0..2    2 B  highest_packet_seq  u16 LE highest received packet_seq (SACK anchor)
 2       1 B  decode_queue_depth  u8 frames/slices queued in receiver decode pipeline
 3       1 B  flags               FeedbackFlags: 0x01=LTR_ACK_VALID,
                                    0x02=REQUEST_LTR_RECOVERY, 0x04=REQUEST_KEYFRAME,
                                    0x08=FEC_RECOVERED, 0x10=CONGESTION_WARNING
 4..8    4 B  echo_capture_ts_us  u32 LE echoed sender capture_ts_us for RTT/OWD
 8..16   8 B  sack_bitmap         u64 LE 64-bit SACK for [highest-64 .. highest-1];
                                    bit i == 1 iff (highest_packet_seq - (i + 1)) received
16..20   4 B  owd_gradient_us     i32 LE filtered one-way delay gradient (us; >0 = queue)
20..23   3 B  ltr_frame_id        u24 LE last verified decoded LTR frame_id (0..0x00FF_FFFF)
23       1 B  ltr_slot_id         u8 LTR reference slot index (0..=15, or 0xFF if none)
24..28   4 B  recv_rate_kbps      u32 LE receiver-measured media goodput (kbps)
```

### 4.8 `PacketType::ControlSync` (`7`) — Fixed 16-Byte Tagged Binary Payload (`CONTROL_SYNC_LEN = 16`)

All variants encode into a fixed 16-byte Little-Endian envelope (`kind: u8`, `subflag: u8`, `aux_u16: u16`, `param0: u32`, `param1: u32`, `param2: u32`):

| `kind` | Variant | `subflag` (B1) | `aux_u16` (B2..4) | `param0` (B4..8) | `param1` (B8..12) | `param2` (B12..16) |
| :---: | :--- | :--- | :--- | :--- | :--- | :--- |
| `0` | `MtuProbe` | `is_jumbo` (0/1) | `probe_mtu` | `probe_id` | `0` | `0` |
| `1` | `MtuProbeReply` | `0` | `acked_mtu` | `probe_id` | `rx_ts_us` | `0` |
| `2` | `VsyncPhase` | `0` | `0` | `phase_error_us` (`i32`) | `refresh_interval_us` | `vblank_seq` |
| `3` | `LtrRequest` | `force_idr` (0/1) | `ltr_slot_id` (`u8`) | `base_ltr_frame_id` (`u24`) | `target_bitrate_kbps` | `0` |
| `4` | `Pause` | `0` | `reason_code` | `0` | `0` | `0` |
| `5` | `Resume` | `request_keyframe` (0/1) | `resume_epoch` (`0..=15`) | `0` | `0` | `0` |
| `6` | `KeyEpochRotate` | `next_epoch` (`0..=15`) | `0` | `effective_frame_id` (`u24`) | `0` | `0` |
| `7` | `ResolutionChange` | `0` | source scale × 100 (0 keeps previous) | width in pixels | height in pixels | `effective_frame_id` (`u24`) |
| `8` | `VideoRegionRect` | `bit0=reset_regions`, `bit1=clear_all` | `x` (pixels) | `(y: u16) \| (width: u16 << 16)` | `(height: u16) \| (tile_size: u16 << 16)` | `effective_frame_id` (`u24`) |

In `HybridAdaptive` mode, when sustained motion is confined to a strict sub-region of the screen, senders announce the active ROI rectangles via `ControlSync::VideoRegionRect` ahead of the hardware video frame. Receivers build an R8UI tile mask (`0` = bit-exact 4:4:4 `Compositor`, `1` = hardware video) so static text/UI stays razor-sharp alongside live video, and clear the mask once motion settles.

Senders prioritize outbound datagrams across 3 strict queues (`Urgent`: `CursorShape`/`AudioFrame`/`FeedbackAck`/`ControlSync` with pacer bypass and urgent-preemptible pacing waits; `Interactive`: `BlitOp` and single-packet uncoded `DamageTile`; `Bulk`: `VideoSlice`/`FecParity`/multi-packet `DamageTile`). Congestion control calibrates `FeedbackAck::owd_gradient_us` with a sender-side TWCC transmit-timestamp table (removing encode jitter spikes) and consumes `FeedbackAck::decode_queue_depth` to throttle frame cadence when a receiver's decoder falls behind. On encoders without hardware LTR slots, loss recovery prefers gradual non-IDR `Intra-Refresh` waves with strict VBV limits before falling back to full IDR keyframes.

Receivers order display changes by the wrapping 24-bit effective frame ID, breaking ties with the wrapping 16-bit packet sequence. Duplicate or older announcements cannot roll back size or DPI. On a scale-only change, the viewer can update the logical size of its last frame even if no more media arrives. A pixel resize invalidates that frame, including a round trip to the original dimensions. Receivers send immediate SACK feedback so an idle desktop can confirm the change.

Senders retry the current configuration during feedback polling until a SACK covers either of its last two successful attempts. A new configuration replaces the retry history. The initial delay is 250 ms and doubles up to 2 s. A delivery ACK does not establish that the new canvas is ready. Only a valid keyframe can seed a resized canvas. See the [display and decoder models](../formal/usp/README.md#第六阶段动态分辨率dpi-与异步解码).

- **Path MTU Probing:** Senders probe the canonical ladder `[1200, 1452, 4096, 8952]` bytes (`MTU_PROBE_LADDER`) by appending zero-padding after byte 16 of `MtuProbe` so the total UDP payload equals `probe_mtu` (with IP `DF` bit set where supported). Receivers reply with `MtuProbeReply` (unpadded 16B) echoing `probe_id` and `acked_mtu`. Failure at higher steps falls back safely to `1452` or `1200` bytes.

---

## 5. FEC Block Framing & 0-RTT Recovery

For a single-block update, skip empty encoder slices before assigning consecutive slice IDs starting at zero. If all slices are empty, transmit nothing. Select the raw or length-prefixed format from the resulting wire geometry. In particular, one nonempty slice that fits one uncoded packet carries no length prefix even when the encoder supplied additional empty slices. See the [FEC model, erasure tests and matrix argument](../formal/usp/README.md#第二阶段传输与纠删码).

An empty encoder output consumes no video block ID. Once packetization begins, keep allocated IDs even if a later send fails. Commit the video reference update only after the transport accepts the entire access unit. A partial send requires a fresh keyframe. While waiting for an IDR, discard queued dependent frames and retry the request even if the external encoder has already read it.

When switching from GPU video to CPU desktop updates without a valid CPU reference, send a full image. Apply WAN backoff before updating the desktop reference. Retry the latest deferred capture when the compositor goes idle. See the [sender commit models and replay tests](../formal/usp/README.md#第七阶段混合编码与发送端提交).

USP protects latency-sensitive frames using **Systematic Cauchy Reed-Solomon FEC over GF(2^8)** (irreducible polynomial `0x11D`):

1. **Frame-Wide Block Identity & Slice Tagging:** Every FEC block is uniquely scoped to a **frame** `(stream_id, frame_id)` with `data_k in 1..=128` frame-wide source symbols (`sym_idx in 0..data_k`) and `parity_m in 0..=64` frame-wide Cauchy RS parity symbols (`sym_idx in data_k..(data_k + parity_m)`). Each source symbol also tags its 4-bit sub-frame `slice_id` (`0..=15`) in header byte 3, and the final source symbol of each slice sets `PacketFlags::END_OF_SLICE` (`0x02`). Scoping RS parity frame-wide protects against localized burst losses spanning an entire sub-frame slice without duplicating parity per slice.
2. **Fast Uncoded Path (`data_k == 1 && parity_m == 0`):** Single-packet frames carry raw payload directly with zero extra bytes.
3. **FEC-Coded Symbol Framing (`data_k > 1 || parity_m > 0`):**
   - Choose uniform symbol payload length `S <= effective_mtu - MEDIA_OVERHEAD_LEN` (32B).
   - Each source symbol begins with a 2-byte LE `valid_len: u16` (`FEC_SYMBOL_PREFIX_LEN = 2`), followed by `valid_len` data bytes (`valid_len <= S - 2`), zero-padded to exactly `S` bytes for GF(2^8) parity calculation.
   - On the wire, any shorter/final source symbol MAY be truncated after `2 + valid_len` bytes when sent (receiver zero-pads to `S` before RS matrix inversion); parity symbols are always transmitted at full length `S`.
   - Upon receiving any `data_k` out of `data_k + parity_m` symbols for `(stream_id, frame_id)`, the receiver recovers all missing source symbols in **0-RTT** and strips each symbol to its exact `valid_len`.
4. **Incremental Sub-Frame Slice Pipelining (`SliceReady`):** Even while the frame's remaining symbols are still in flight, as soon as all contiguous source symbols belonging to `slice_id` (`prev_slice_end + 1 ..= slice_end`, delimited by `PacketFlags::END_OF_SLICE`) have arrived intact, the receiver (`FrameRingReassembler`) immediately emits `IngestEvent::SliceReady(SliceSpan)` so the decoder starts decoding slice `s` before later slices of the same frame even finish encoding or transmitting. If a slice suffers loss, frame-wide 0-RTT FEC completes all symbols on `IngestEvent::FrameReady(CompletedFrame)`.
5. **LTR Recovery Escalation:** If more than `parity_m` symbols in a block are lost (extreme Wi-Fi outage), the receiver sets `FeedbackFlags::REQUEST_LTR_RECOVERY` (or sends `ControlSync::LtrRequest`) referencing the latest verified `ltr_frame_id`. The sender encodes a compact inter-frame delta from that LTR slot instead of bursting a massive IDR keyframe.

A clean decode alone does not confirm retention. Only explicit LTR feedback for a pending candidate makes that candidate eligible for recovery. Each IDR starts a fresh reference pool, including scene cuts, encoder-initiated keyframes and IDR fallback after a loss. Discard prior candidates and confirmed slots even when an old acknowledgement arrives later. A decoder that flushes its reference buffer clears `LTR_ACK_VALID` until a new anchor is available. See the [LTR model and replay tests](../formal/usp/README.md#第三阶段长时参考帧恢复).

---

## 6. 0-RTT QUIC Control-Plane Session Negotiation

Session setup runs over Unbezel's existing authenticated `unbezel/1` QUIC high-priority reliable control stream using `serde` (`postcard` binary encoding):

```text
  Sender (Host)                                    Receiver (Viewer)
       |                                                   |
       |  1. Bind local UDP media socket (port S)          |
       |  2. Generate random session_id[16]                |
       |  3. Export mTLS secret -> derive TX/RX keys       |
       |  --- QUIC Reliable: StreamOffer(session_id, S) -->|
       |                                                   | 4. Validate & bind UDP port R
       |                                                   | 5. Derive identical TX/RX keys
       |  <-- QUIC Reliable: StreamAccept(R, codec, mtu) --|
       |                                                   |
       |  === Direct Raw UDP (0-RTT AEAD Media Plane) ===> | (or QuicDatagramFallback)
       |  <== FeedbackAck (28B) + ControlSync (16B) ====== |
```

The viewer matches responses by peer and session ID. A duplicate accept for the active viewer is idempotent. An accept for a superseded session triggers a stop for that session only. A rejection can resolve only a pending offer.

The host requires the agent switch and the viewer’s effective screen capture permission throughout setup and streaming. Revocation invalidates any pending relay setup for that viewer and closes the active sender. The host sends `StreamRejected` for pending setup or `StreamStop` for a registered sender with the reason `permission_revoked`. A later grant requires a fresh offer. Each control or media enqueue is serialized with cancellation. An already admitted platform call may finish and previously queued datagrams may still arrive. See the [permission and revocation models](../formal/usp/README.md#第九阶段串流权限与撤权).

For relayed peers, UBR3 and the QUIC backup share a transport tag. When a side needs the other to use QUIC, it must enqueue the fallback hint on the ordered control channel before sending the offer or accept. Failure to enqueue aborts negotiation. Each peer tracks only the latest outstanding relay setup. Replacing or cancelling it invalidates late completions. The local QUIC inbox checks reader ownership under the queue lock before dequeue, including after wakeup. See the [session and relay models](../formal/usp/README.md#第四阶段会话生命周期与传输切换).

- **`StreamMode` Options:**
  - `HybridAdaptive` *(default)*: Static-idle `0 B`, `BlitOp` scroll moves, lossless 4:4:4 `YCoCg-R` for sharp text/UI, hardware `VideoSlice` for sustained motion with automatic 1-frame 4:4:4 settle refinement.
  - `UltraLowLatencyVideo`: Pure hardware `VideoSlice` pipeline minimizing motion-to-photon latency for full-screen games/video.
  - `SharpDesktop`: Strict 4:4:4 lossless `DamageTile` + `BlitOp` compositing for color-critical, CAD, and retina coding workflows.
- **QUIC Datagram Fallback:** If direct UDP `MtuProbe` packets do not receive `MtuProbeReply` within 150 ms (e.g., strict NAT/firewall), endpoints seamlessly switch `MediaDatagramTransport` to `TransportMode::QuicDatagramFallback` over the existing QUIC connection while keeping identical 16-byte USP headers and framing.

---

## 7. Honest Performance Budget & Engineering Targets

Following Unbezel's `docs/perf-budget.md` methodology, we separate **deterministic invariants** (always enforced in CI), **isolated microbenchmark gates** (enforced in `--release`), and **honest end-to-end physical latency budgets**.

### 7.1 Deterministic & Release Microbenchmark Gates (Enforced by Automated Tests)

| Metric | Target | Hard Gate | Layer / Enforcement |
| :--- | :---: | :---: | :--- |
| Wire header size | `16 B` | **`16 B`** | `unbezel-stream-proto` (`wire_contract`) |
| Total AEAD + header overhead (0 wire nonce) | `32 B` | **`32 B`** | `unbezel-stream-proto` / `transport` |
| Hot-plane codec heap allocations | `0 allocs` | **`0 allocs`** | `unbezel-stream-proto` (`zero_alloc_perf`) |
| Header encode + decode throughput (release) | `>= 50M/s` | **`> 10M/s`** | `unbezel-stream-proto` (`zero_alloc_perf`) |
| Cauchy RS GF(2^8) FEC throughput (pure Rust) | `>= 2 GB/s` | **`>= 1 GB/s`** | `unbezel-stream-core` |
| Reassembler + USP-CC packet rate | `>= 5M pkt/s` | **`>= 3M pkt/s`** | `unbezel-stream-core` |
| Encrypted UDP loopback RTT (p99) | `<= 150 us` | **`<= 300 us`** | `unbezel-stream-transport` |
| 0-RTT session key + socket setup | `<= 1 ms` | **`<= 3 ms`** | `unbezel-stream-transport` |
| Static desktop frame wire bytes | `0 B` | **`0 B`** | `unbezel-stream-hybrid` |
| IDE/terminal scroll bandwidth vs 20 Mbps video | `>= 150x less` | **`>= 100x less`** | `unbezel-stream-hybrid` |

### 7.2 Honest End-to-End Motion-to-Photon Latency Budget (1080p–4K @ 120 Hz)

End-to-end latency cannot beat physics, OS compositor scanout, or hardware codec pipelines. The table below states **realistic, honest stage budgets** on modern Apple Silicon / Windows D3D11 hardware (excluding monitor panel pixel response, typically 1–5 ms):

| Pipeline Stage | Wired 1–2.5 Gbps LAN (p50 / p99) | Clean 5/6 GHz Wi-Fi (p50 / p99) | Honest Engineering Notes |
| :--- | :---: | :---: | :--- |
| OS Display Capture (SCK / DXGI DD) | `0.8 ms / 2.0 ms` | `0.8 ms / 2.0 ms` | Paced by `VsyncPll` to minimize wait after compositor commit |
| Hardware Encode (VT / NVENC / AMF, low-latency) | `1.5 ms / 3.5 ms` | `1.5 ms / 3.5 ms` | 1080p HEVC ≈ 1–2.5 ms; 4K HEVC ≈ 2.5–5 ms; hybrid `BlitOp`+tile ≈ 0.3–1.2 ms |
| Packetize + FEC + AES-128-GCM Seal | `0.05 ms / 0.15 ms` | `0.05 ms / 0.15 ms` | Zero-alloc in-place AEAD + slice pacing |
| Network Transit (One-Way) | `0.2 ms / 0.6 ms` | `1.5 ms / 6.0 ms` | Wi-Fi airtime contention / DFS / power-save dominates tail p99 |
| UDP Burst Drain + AEAD Open + FEC Reassembly | `0.05 ms / 0.2 ms` | `0.1 ms / 0.8 ms` | 0-RTT FEC eliminates RTT wait on single/short burst drops |
| Hardware Decode (VT / D3D11VA zero-copy) | `1.2 ms / 2.8 ms` | `1.2 ms / 2.8 ms` | Zero-copy `IOSurface` / `ID3D11Texture2D` avoids CPU readback |
| Present / Scanout Wait (with `VsyncPll`) | `0.6 ms / 1.5 ms` | `1.0 ms / 4.2 ms` | Without VSync PLL, average wait is `0.5 * refresh` (4.2 ms @ 120 Hz, 8.3 ms @ 60 Hz) |
| **Total Software-to-Present Budget** | **`~4.4 ms / ~10.8 ms`** | **`~6.2 ms / ~19.5 ms`** | **Sub-frame (< 8.3 ms @ 120 Hz) median on wired & clean Wi-Fi** |

### 7.3 Explicit Caveats & Non-Goals

- **Wi-Fi Tail Reality:** On congested 2.4 GHz or roaming 5 GHz links, radio layer retries can inject 15–50 ms spikes regardless of transport protocol. USP mitigates freeze duration via 0-RTT FEC + LTR recovery and zero-queue USP-CC, but cannot eliminate L2 radio stalls.
- **4K 4:4:4 Full-Screen Video:** Full-screen 4K high-entropy video is always routed to hardware HEVC/H.264 `VideoSlice` (4:2:0/4:2:2 HW pipeline), not lossless `YCoCg-R`; lossless 4:4:4 `DamageTile` is selectively applied to sharp `TextUi` regions and 1-frame post-motion settle passes.
- **Hardware Cursor Advantage:** Because pointer motion travels on Unbezel's dedicated KVM datagram lane (< 1 ms p99) and renders via local OS/overlay cursor (`CursorShape`), cursor responsiveness feels instantaneous (~1–2 ms) even during heavy video decode load.
