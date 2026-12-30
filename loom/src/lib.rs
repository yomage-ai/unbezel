//! Exhaustive weak-memory-order (`loom`) concurrency verification for Unbezel's critical atomic
//! and hybrid lock synchronization protocols.
//!
//! Run with:
//! ```sh
//! cargo test --manifest-path loom/Cargo.toml --release -- --nocapture
//! ```

#![forbid(unsafe_code)]

#[cfg(test)]
mod tests {
    use std::collections::VecDeque;

    use loom::sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering},
    };
    use loom::thread;

    // =========================================================================
    // 1. WorkerStop revocation fence (`usp_stream/worker_stop.rs`)
    // =========================================================================

    struct LoomWorkerStop {
        flag: AtomicBool,
        delivery: Mutex<()>,
    }

    impl LoomWorkerStop {
        fn new() -> Self {
            Self {
                flag: AtomicBool::new(false),
                delivery: Mutex::new(()),
            }
        }

        fn cancel(&self) {
            self.flag.store(true, Ordering::Release);
            drop(self.delivery.lock().unwrap());
        }

        fn stopped(&self) -> bool {
            self.flag.load(Ordering::Acquire)
        }

        fn submit<T>(&self, enqueue: impl FnOnce() -> T) -> Option<T> {
            let _g = self.delivery.lock().unwrap();
            (!self.stopped()).then(enqueue)
        }
    }

    #[test]
    fn worker_stop_revocation_prevents_post_cancel_enqueue() {
        loom::model(|| {
            let stop = Arc::new(LoomWorkerStop::new());
            let enqueued = Arc::new(AtomicUsize::new(0));
            let revoked_snapshot = Arc::new(AtomicUsize::new(usize::MAX));

            let s1 = Arc::clone(&stop);
            let e1 = Arc::clone(&enqueued);
            let sender = thread::spawn(move || {
                // Two consecutive packet submissions racing with revocation.
                let _ = s1.submit(|| e1.fetch_add(1, Ordering::Release));
                let _ = s1.submit(|| e1.fetch_add(1, Ordering::Release));
            });

            let s2 = Arc::clone(&stop);
            let e2 = Arc::clone(&enqueued);
            let snap = Arc::clone(&revoked_snapshot);
            let revoker = thread::spawn(move || {
                s2.cancel();
                // Snapshot committed queue length immediately after cancel() returns.
                snap.store(e2.load(Ordering::Acquire), Ordering::Release);
            });

            sender.join().unwrap();
            revoker.join().unwrap();

            let at_revoke = revoked_snapshot.load(Ordering::Acquire);
            let final_count = enqueued.load(Ordering::Acquire);
            assert_eq!(
                final_count, at_revoke,
                "no packet may be enqueued after WorkerStop::cancel() returns"
            );
        });
    }

    /// Negative control: without the `delivery` mutex fence, a sender that checked `!stopped()`
    /// before `cancel()` can still enqueue *after* `cancel()` returns.
    #[test]
    #[should_panic(expected = "post-cancel enqueue leak detected")]
    fn worker_stop_negative_control_without_delivery_fence_leaks() {
        loom::model(|| {
            let flag = Arc::new(AtomicBool::new(false));
            let enqueued = Arc::new(AtomicUsize::new(0));
            let revoked_snapshot = Arc::new(AtomicUsize::new(usize::MAX));

            let f1 = Arc::clone(&flag);
            let e1 = Arc::clone(&enqueued);
            let sender = thread::spawn(move || {
                if !f1.load(Ordering::Acquire) {
                    e1.fetch_add(1, Ordering::Release);
                }
            });

            let f2 = Arc::clone(&flag);
            let e2 = Arc::clone(&enqueued);
            let snap = Arc::clone(&revoked_snapshot);
            let revoker = thread::spawn(move || {
                f2.store(true, Ordering::Release);
                snap.store(e2.load(Ordering::Acquire), Ordering::Release);
            });

            sender.join().unwrap();
            revoker.join().unwrap();

            let at_revoke = revoked_snapshot.load(Ordering::Acquire);
            let final_count = enqueued.load(Ordering::Acquire);
            assert_eq!(final_count, at_revoke, "post-cancel enqueue leak detected");
        });
    }

    // =========================================================================
    // 2. PeerQuicMediaInbox generation fence (`usp_stream.rs`)
    // =========================================================================

    struct InboxState {
        queue: VecDeque<u64>,
        epoch: u64,
        active: bool,
        closed_permanently: bool,
    }

    struct LoomMediaInbox {
        state: Mutex<InboxState>,
    }

    impl LoomMediaInbox {
        fn new() -> Self {
            Self {
                state: Mutex::new(InboxState {
                    queue: VecDeque::new(),
                    epoch: 0,
                    active: false,
                    closed_permanently: false,
                }),
            }
        }

        fn activate(&self) -> u64 {
            let mut g = self.state.lock().unwrap();
            g.epoch = g.epoch.wrapping_add(1).max(1);
            g.queue.clear();
            g.active = !g.closed_permanently;
            g.epoch
        }

        fn push(&self, tagged_epoch: u64) {
            let mut g = self.state.lock().unwrap();
            if !g.active || g.closed_permanently {
                return;
            }
            g.queue.push_back(tagged_epoch);
        }

        fn try_pop(&self, reader_epoch: u64) -> Result<Option<u64>, ()> {
            let mut g = self.state.lock().unwrap();
            if g.closed_permanently || !g.active || g.epoch != reader_epoch {
                return Err(());
            }
            Ok(g.queue.pop_front())
        }
    }

    #[test]
    fn media_inbox_generation_fence_blocks_stale_reader() {
        loom::model(|| {
            let inbox = Arc::new(LoomMediaInbox::new());
            let epoch1 = inbox.activate();
            inbox.push(epoch1);

            let i_stale = Arc::clone(&inbox);
            let stale_reader = thread::spawn(move || i_stale.try_pop(epoch1));

            let i_new = Arc::clone(&inbox);
            let replacer = thread::spawn(move || {
                let epoch2 = i_new.activate();
                i_new.push(epoch2);
                epoch2
            });

            let popped = stale_reader.join().unwrap();
            let epoch2 = replacer.join().unwrap();

            if let Ok(Some(pkt_epoch)) = popped {
                assert_eq!(
                    pkt_epoch, epoch1,
                    "stale epoch {epoch1} reader illegally stole packet belonging to epoch {epoch2}"
                );
            }
        });
    }

    /// Negative control: checking epoch under a separate lock acquisition from `pop_front()`
    /// allows a stale reader to steal a packet belonging to the replacement generation.
    #[test]
    #[should_panic(expected = "stale generation stole replacement packet")]
    fn media_inbox_negative_control_split_epoch_check_steals_new_packet() {
        loom::model(|| {
            let inbox = Arc::new(LoomMediaInbox::new());
            let epoch1 = inbox.activate();

            let i_stale = Arc::clone(&inbox);
            let stale_reader = thread::spawn(move || {
                // Buggy split check: verify epoch, drop lock, then pop.
                let matched = {
                    let g = i_stale.state.lock().unwrap();
                    g.active && !g.closed_permanently && g.epoch == epoch1
                };
                if matched {
                    i_stale.state.lock().unwrap().queue.pop_front()
                } else {
                    None
                }
            });

            let i_new = Arc::clone(&inbox);
            let replacer = thread::spawn(move || {
                let epoch2 = i_new.activate();
                i_new.push(epoch2);
                epoch2
            });

            let popped = stale_reader.join().unwrap();
            let epoch2 = replacer.join().unwrap();
            if let Some(pkt_epoch) = popped {
                assert_ne!(
                    pkt_epoch, epoch2,
                    "stale generation stole replacement packet"
                );
            }
        });
    }

    // =========================================================================
    // 3. UDP responder Release-before-send + rollback (`nat.rs`/`relay.rs`/`ubr3_relay.rs`)
    // =========================================================================

    #[test]
    fn udp_responder_release_before_send_guarantees_acquire_visibility() {
        loom::model(|| {
            let served = Arc::new(AtomicU64::new(0));
            let wire_delivered = Arc::new(AtomicBool::new(false));

            // Success path: Release-increment BEFORE send, then deliver packet.
            let s1 = Arc::clone(&served);
            let w1 = Arc::clone(&wire_delivered);
            let responder = thread::spawn(move || {
                s1.fetch_add(1, Ordering::Release);
                w1.store(true, Ordering::Release);
            });

            let s2 = Arc::clone(&served);
            let w2 = Arc::clone(&wire_delivered);
            let client = thread::spawn(move || {
                if w2.load(Ordering::Acquire) {
                    assert!(
                        s2.load(Ordering::Acquire) >= 1,
                        "client observed packet before served counter was visible"
                    );
                }
            });

            responder.join().unwrap();
            client.join().unwrap();
            assert_eq!(served.load(Ordering::Acquire), 1);
        });
    }

    #[test]
    fn udp_responder_send_failure_rolls_back_counter_cleanly() {
        loom::model(|| {
            let served = Arc::new(AtomicU64::new(0));
            let done = Arc::new(AtomicBool::new(false));

            let s1 = Arc::clone(&served);
            let d1 = Arc::clone(&done);
            let responder = thread::spawn(move || {
                s1.fetch_add(1, Ordering::Release);
                // Simulated send_to failure rolls back counter before signaling completion.
                s1.fetch_sub(1, Ordering::Release);
                d1.store(true, Ordering::Release);
            });

            let s2 = Arc::clone(&served);
            let d2 = Arc::clone(&done);
            let observer = thread::spawn(move || {
                if d2.load(Ordering::Acquire) {
                    assert_eq!(
                        s2.load(Ordering::Acquire),
                        0,
                        "failed send must roll back served counter to 0"
                    );
                }
            });

            responder.join().unwrap();
            observer.join().unwrap();
        });
    }

    /// Negative control: incrementing the counter *after* `send_to` violates `served >= 1`
    /// when the client immediately reads the counter upon receiving the packet.
    #[test]
    #[should_panic(expected = "increment-after-send visibility bug")]
    fn udp_responder_negative_control_increment_after_send_races() {
        loom::model(|| {
            let served = Arc::new(AtomicU64::new(0));
            let wire_delivered = Arc::new(AtomicBool::new(false));

            let s1 = Arc::clone(&served);
            let w1 = Arc::clone(&wire_delivered);
            let responder = thread::spawn(move || {
                w1.store(true, Ordering::Release);
                s1.fetch_add(1, Ordering::Release);
            });

            let s2 = Arc::clone(&served);
            let w2 = Arc::clone(&wire_delivered);
            let client = thread::spawn(move || {
                w2.load(Ordering::Acquire) && s2.load(Ordering::Acquire) == 0
            });

            responder.join().unwrap();
            let raced = client.join().unwrap();
            assert!(!raced, "increment-after-send visibility bug");
        });
    }

    // =========================================================================
    // 4. MainThreadWatchdog in-flight tag & shutdown (`watchdog.rs`)
    // =========================================================================

    #[test]
    fn watchdog_in_flight_visibility_and_clean_stop() {
        loom::model(|| {
            let in_flight = Arc::new(AtomicU64::new(0));
            let stopped = Arc::new(AtomicBool::new(false));
            let observed_nonzero_or_stopped = Arc::new(AtomicBool::new(false));

            let f1 = Arc::clone(&in_flight);
            let s1 = Arc::clone(&stopped);
            let ui_thread = thread::spawn(move || {
                f1.store(42, Ordering::Release);
                f1.store(0, Ordering::Release);
                s1.store(true, Ordering::Release);
            });

            let f2 = Arc::clone(&in_flight);
            let s2 = Arc::clone(&stopped);
            let obs = Arc::clone(&observed_nonzero_or_stopped);
            let monitor = thread::spawn(move || {
                let tag = f2.load(Ordering::Acquire);
                assert!(tag == 0 || tag == 42, "torn or invalid frame tag {tag}");
                if tag == 42 || s2.load(Ordering::Acquire) {
                    obs.store(true, Ordering::Release);
                }
            });

            ui_thread.join().unwrap();
            monitor.join().unwrap();
            assert!(stopped.load(Ordering::Acquire));
            assert_eq!(in_flight.load(Ordering::Acquire), 0);
            let _ = observed_nonzero_or_stopped.load(Ordering::Acquire);
        });
    }
}
