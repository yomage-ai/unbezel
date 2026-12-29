# Unbezel Coverage-Guided Fuzzing Suite

Isolated `cargo-fuzz` / `libFuzzer` workspace targeting every untrusted parser and network boundary in Unbezel.

## Targets

| Target | Attack Surface |
| :--- | :--- |
| `fuzz_proto_decode` | `unbezel-proto` postcard decoders (`ControlMessage`, `DatagramFrame`, `AgentAction`) |
| `fuzz_relay_udp` | Public-facing `unbezel-relay` UDP `UBR3`, `UBRC`, RFC 5389 STUN, and `Router::forward` |
| `fuzz_stream_proto` | `unbezel-stream-proto` 16B USP header, `BlitOp`, `FeedbackAck`, `ControlSync`, `CursorPacket`, `AudioFrameHeader` |
| `fuzz_stream_hybrid` | `unbezel-stream-hybrid` `fast_lz_decompress`, `TileCodec`, and `Compositor` |
| `fuzz_transport_paths_and_p2p` | `unbezel-transport` `sanitize_relative_path` and `UBHP` hole-punch decoder |

## Running Locally

Requires `nightly` Rust and `cargo-fuzz` (`cargo install cargo-fuzz`):

```bash
cargo +nightly fuzz run fuzz_relay_udp -- -max_total_time=120
cargo +nightly fuzz run fuzz_proto_decode -- -max_total_time=120
cargo +nightly fuzz run fuzz_stream_proto -- -max_total_time=120
cargo +nightly fuzz run fuzz_stream_hybrid -- -max_total_time=120
cargo +nightly fuzz run fuzz_transport_paths_and_p2p -- -max_total_time=120
```

Deterministic regression corpora and property fuzz tests also run on every `cargo test --workspace` via:
- `crates/unbezel-proto/tests/fuzz_regression.rs`
- `crates/unbezel-relay/tests/fuzz_regression.rs`
- `crates/unbezel-stream-hybrid/tests/fuzz_regression.rs`
- `crates/unbezel-transport/tests/fuzz_regression.rs`
