//! A worker's stop signal is one-way. Each replacement gets a fresh signal.
use std::{
    sync::{
        Arc, PoisonError,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};
use unbezel_core::{LockRank, OrderedMutex};
use unbezel_proto::ControlMessage;
use unbezel_stream_transport::{
    MediaDatagramTransport, MicrosecondPacer, PacketBuf, PacketPool, ReceivedPacket,
    TelemetrySnapshot, TransportError, TransportKind,
};

#[derive(Debug)]
pub(super) struct WorkerStop {
    pub(super) flag: AtomicBool,
    delivery: OrderedMutex<()>,
}

impl Default for WorkerStop {
    fn default() -> Self {
        Self {
            flag: AtomicBool::new(false),
            delivery: OrderedMutex::new((), LockRank::WORKER_STOP, "WorkerStop::delivery"),
        }
    }
}

impl WorkerStop {
    pub(super) fn cancel(&self) {
        self.flag.store(true, Ordering::Release);
        // Drain at most the current nonblocking enqueue. Never wait here for
        // capture, encoding, transport shutdown or the worker thread itself.
        drop(self.delivery.lock().unwrap_or_else(PoisonError::into_inner));
    }

    pub(super) fn stopped(&self) -> bool {
        self.flag.load(Ordering::Acquire)
    }

    // OS calls admitted before cancellation can return later. Do not hold
    // delivery across a platform call. Its output must still pass submit().
    pub(super) fn admit_capture(&self) -> Result<(), String> {
        if self.stopped() {
            Err("sender stopped".to_owned())
        } else {
            Ok(())
        }
    }

    pub(super) fn submit<T>(&self, enqueue: impl FnOnce() -> T) -> Option<T> {
        let _guard = self.delivery.lock().unwrap_or_else(PoisonError::into_inner);
        (!self.stopped()).then(enqueue)
    }

    pub(super) fn guard_control(
        self: &Arc<Self>,
        send: impl Fn(ControlMessage) -> Result<(), String> + Send + Sync + 'static,
    ) -> Arc<impl Fn(ControlMessage) -> Result<(), String> + Send + Sync + 'static> {
        let stop = Arc::clone(self);
        Arc::new(move |msg| {
            stop.submit(|| send(msg))
                .unwrap_or_else(|| Err("sender stopped".to_owned()))
        })
    }

    pub(super) fn guard_transport(
        self: &Arc<Self>,
        inner: Arc<dyn MediaDatagramTransport>,
    ) -> Arc<dyn MediaDatagramTransport> {
        Arc::new(SenderTransport {
            stop: Arc::clone(self),
            inner,
        })
    }
}

// Common to raw UDP, relay and QUIC, including FEC, retries, audio and cursor.
// Preserve the underlying pacing/backpressure signals and unconditional teardown.
#[derive(Debug)]
struct SenderTransport {
    stop: Arc<WorkerStop>,
    inner: Arc<dyn MediaDatagramTransport>,
}

impl MediaDatagramTransport for SenderTransport {
    fn send_packet(&self, packet: PacketBuf) -> Result<(), TransportError> {
        self.stop
            .submit(|| self.inner.send_packet(packet))
            .unwrap_or(Err(TransportError::Closed))
    }

    fn kind(&self) -> TransportKind {
        self.inner.kind()
    }
    fn pool(&self) -> &PacketPool {
        self.inner.pool()
    }
    fn max_datagram_payload(&self) -> usize {
        self.inner.max_datagram_payload()
    }
    fn active_mtu(&self) -> usize {
        self.inner.active_mtu()
    }
    fn tx_queue_len(&self) -> usize {
        self.inner.tx_queue_len()
    }
    fn tx_queue_capacity(&self) -> usize {
        self.inner.tx_queue_capacity()
    }
    fn pacing_controller(&self) -> Option<Arc<MicrosecondPacer>> {
        self.inner.pacing_controller()
    }
    fn tx_queue_wait_us(&self, packet_seq: u16) -> Option<u32> {
        self.inner.tx_queue_wait_us(packet_seq)
    }
    fn tx_key_epoch_generation(&self) -> u64 {
        self.inner.tx_key_epoch_generation()
    }
    fn on_gso_sack_feedback(&self, stream_id: u8, highest_packet_seq: u16, sack_bitmap: u64) {
        self.inner
            .on_gso_sack_feedback(stream_id, highest_packet_seq, sack_bitmap);
    }
    fn try_recv_packet(&self) -> Result<Option<ReceivedPacket>, TransportError> {
        self.inner.try_recv_packet()
    }
    fn recv_packet_timeout(
        &self,
        timeout: Duration,
    ) -> Result<Option<ReceivedPacket>, TransportError> {
        self.inner.recv_packet_timeout(timeout)
    }
    fn try_recv_batch(
        &self,
        out: &mut Vec<ReceivedPacket>,
        max: usize,
    ) -> Result<usize, TransportError> {
        self.inner.try_recv_batch(out, max)
    }
    fn telemetry(&self) -> TelemetrySnapshot {
        self.inner.telemetry()
    }
    fn shutdown(&self) {
        self.inner.shutdown();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use unbezel_stream_transport::{
        InMemoryQuicDatagramPair, QuicDatagramConfig, QuicDatagramFallback, QuicPacedTxConfig,
        QuicTxPumpOutcome, USP_HEADER_LEN, USP_VERSION,
    };

    #[test]
    fn sender_transport_forwards_tx_queue_wait_us_from_paced_quic_backend() {
        let (tx_ep, _rx_ep) = InMemoryQuicDatagramPair::connected(32, 1500);
        let pacer = Arc::new(MicrosecondPacer::new(10_000_000, 20_000));
        let mut tx_cfg = QuicPacedTxConfig::with_microsecond_pacer(32, pacer, 0);
        tx_cfg.spawn_tx_thread = false;
        let inner = Arc::new(QuicDatagramFallback::new_paced(
            tx_ep,
            QuicDatagramConfig::default(),
            None,
            tx_cfg,
        ));
        let stop = Arc::new(WorkerStop::default());
        let guarded = stop.guard_transport(Arc::clone(&inner) as Arc<dyn MediaDatagramTransport>);

        let mut pkt = guarded.pool().try_acquire().expect("acquire packet");
        let seq = 77u16;
        let mut hdr = [0u8; USP_HEADER_LEN];
        hdr[0] = USP_VERSION << 4; // VideoSlice (Bulk)
        hdr[4..6].copy_from_slice(&seq.to_le_bytes());
        pkt.as_full_mut()[..USP_HEADER_LEN].copy_from_slice(&hdr);
        pkt.set_len(USP_HEADER_LEN + 64);

        guarded.send_packet(pkt).expect("enqueue paced packet");
        std::thread::sleep(Duration::from_millis(2));
        assert_eq!(inner.try_pump_one_tx_packet(), QuicTxPumpOutcome::Sent);

        let inner_wait = inner.tx_queue_wait_us(seq);
        let guarded_wait = guarded.tx_queue_wait_us(seq);
        assert!(
            inner_wait.is_some_and(|w| w >= 500),
            "expected >=500us measured queue wait on paced QUIC transport, got {inner_wait:?}"
        );
        assert_eq!(
            guarded_wait, inner_wait,
            "SenderTransport must forward tx_queue_wait_us verbatim to UspSender"
        );
    }
}
