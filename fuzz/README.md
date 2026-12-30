# Unbezel Coverage-Guided Fuzzing Suite

Isolated `cargo-fuzz` / `libFuzzer` workspace targeting every untrusted parser and network boundary in Unbezel.

## Targets

| Target | Attack Surface |
| :--- | :--- |
| `fuzz_proto_decode` | `unbezel-proto` postcard decoders (`ControlMessage`, `DatagramFrame`, `AgentAction`) |
| `fuzz_relay_udp` | Public-facing `unbezel-relay` UDP `UBR3`, `UBRC`, RFC 5389 STUN, and `Router::forward` |
| `fuzz_relay_http` | Public-facing `unbezel-relay` HTTP/1.1 header/query parser, token-file parser, and JSON control payloads |
| `fuzz_stream_proto` | `unbezel-stream-proto` 16B USP header, `BlitOp`, `FeedbackAck`, `ControlSync`, `CursorPacket`, `AudioFrameHeader` |
| `fuzz_stream_hybrid` | `unbezel-stream-hybrid` `fast_lz_decompress`, `TileCodec`, and `Compositor` |
| `fuzz_stream_nalu` | `unbezel-stream-hw` H.264/HEVC Annex-B & AVCC/HVCC NALU bitstream parsers |
| `fuzz_transport_paths_and_p2p` | `unbezel-transport` `sanitize_relative_path` and `UBHP` hole-punch decoder |
| `fuzz_p2p_dns` | `unbezel-transport` hand-rolled UDP DNS `A` response parser (`parse_dns_a_response`) |
| `fuzz_mobile_and_space` | `MobileAction` JSON, `MobileUiStore::apply_runtime_event`, `parse_relay_uri`, `parse_ssh_config`, and `extract_sms_otp` |

## Running Locally

Requires `nightly` Rust and `cargo-fuzz` (`cargo install cargo-fuzz`):

```bash
for target in \
  fuzz_proto_decode \
  fuzz_relay_udp \
  fuzz_relay_http \
  fuzz_stream_proto \
  fuzz_stream_hybrid \
  fuzz_stream_nalu \
  fuzz_transport_paths_and_p2p \
  fuzz_p2p_dns \
  fuzz_mobile_and_space; do
  cargo +nightly fuzz run "$target" -- -max_total_time=120
done
```

Nightly CI persists coverage corpora across runs under `fuzz/corpus/` (with automatic `-merge=1` compaction) so coverage accumulates continuously rather than restarting from scratch each night.

Deterministic regression corpora and property fuzz tests also run on every `cargo test --workspace` via:
- `crates/unbezel-proto/tests/fuzz_regression.rs`
- `crates/unbezel-relay/tests/fuzz_regression.rs`
- `crates/unbezel-stream-hw/tests/fuzz_regression.rs`
- `crates/unbezel-stream-hybrid/tests/fuzz_regression.rs`
- `crates/unbezel-transport/tests/fuzz_regression.rs`
