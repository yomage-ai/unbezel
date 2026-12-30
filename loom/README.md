# Unbezel Loom Weak-Memory-Order Concurrency Suite

Isolated `loom` exhaustive concurrency verification workspace checking Unbezel's lock-free and
hybrid atomic/mutex synchronization primitives across all C11 / ARM64 weak-memory-order thread
interleavings.

## Checked Primitives & Negative Controls

| Model | Production Code | Proven Property | Negative Control |
| :--- | :--- | :--- | :--- |
| `worker_stop_revocation` | `crates/unbezel-runtime/src/usp_stream/worker_stop.rs` | Once `cancel()` returns, zero subsequent `submit()` calls can enqueue into transport or control queues | Removing the delivery mutex fence triggers a post-revocation enqueue counterexample |
| `media_inbox_generation_fence` | `crates/unbezel-runtime/src/usp_stream.rs` (`PeerQuicMediaInbox`) | Stale epoch readers can never pop packets enqueued after a newer generation activates or permanent close occurs | Checking epoch without holding the queue lock leaks new-generation packets to stale readers |
| `udp_counter_release_before_send` | `crates/unbezel-stream-transport/src/{nat,relay,ubr3_relay}.rs` | Any client observing a response packet sees `served >= 1` via `Acquire`, and send failure rolls back cleanly to `0` | Incrementing counter *after* `send_to` violates `served >= 1` on packet receipt |
| `watchdog_in_flight_visibility` | `crates/unbezel-runtime/src/watchdog.rs` (`MainThreadWatchdog`) | Monitor thread observes active frame start tags monotonically and never misses a stop signal on drop | — |

## Running Locally

```bash
cargo test --manifest-path loom/Cargo.toml --release -- --nocapture
```
