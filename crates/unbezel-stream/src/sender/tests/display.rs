use super::*;
use crate::{ReceiverConfig, UspReceiver};
use std::time::Duration;
use unbezel_stream_transport::QuicDatagramBackend;

fn sender() -> (UspSender, InMemoryQuicDatagramPair) {
    let (client, peer) = InMemoryQuicDatagramPair::connected(64, 1500);
    let wire = Arc::new(QuicDatagramFallback::new(
        client,
        QuicDatagramConfig::default(),
        None,
    ));
    let cfg = SenderConfig::new(64, 64, 60, StreamMode::SharpDesktop);
    (
        UspSender::with_transport(cfg, wire, None, None).unwrap(),
        peer,
    )
}

#[test]
fn lost_dpi_change_is_retried_on_an_idle_desktop() {
    let (mut tx, peer) = sender();
    tx.reconfigure_resolution(64, 64, Some(1.5)).unwrap();
    drop(peer.try_recv_datagram().unwrap().unwrap());
    tx.resolution_retry.as_mut().unwrap().deadline_us = 0;
    tx.poll_feedback().unwrap();
    assert!(
        peer.try_recv_datagram().unwrap().is_some(),
        "no retry after loss"
    );
}

#[test]
fn only_a_sack_covering_the_latest_announcement_stops_retries() {
    let (mut tx, _peer) = sender();
    tx.next_packet_seq = u16::MAX - 1;
    tx.reconfigure_resolution(64, 64, Some(1.5)).unwrap();
    tx.reconfigure_resolution(128, 96, Some(2.0)).unwrap();
    let mut ack = FeedbackAck {
        highest_packet_seq: 0,
        ..FeedbackAck::default()
    };
    assert!(ack.mark_received(u16::MAX - 1));
    tx.handle_feedback_ack(ack, 100);
    assert!(tx.resolution_retry.is_some());
    assert!(ack.mark_received(u16::MAX));
    tx.handle_feedback_ack(ack, 200);
    assert!(tx.resolution_retry.is_none());
}

// Separate links allow dropping the control and its ACK independently.
// Expire the timer directly so the model needs no sleeps or wall clock races.
fn replay(ops: &[u32], [issued, known, flight, pending]: [u32; 4]) {
    let (mut tx, outgoing) = sender();
    tx.next_packet_seq = u16::MAX;
    let (client, incoming) = InMemoryQuicDatagramPair::connected(64, 1500);
    let wire = Arc::new(QuicDatagramFallback::new(
        client,
        QuicDatagramConfig::default(),
        None,
    ));
    let mut cfg = ReceiverConfig::new(64, 64, 60, StreamMode::SharpDesktop);
    cfg.max_symbol_bytes = 1500;
    cfg.reassembler_slots = 8;
    let mut rx = UspReceiver::with_transport(cfg, wire, None).unwrap();
    let configs = [(64, 64, 100), (64, 64, 150), (128, 96, 200)];
    let mut version = 0;
    let mut packet = None;
    for op in ops {
        match op {
            1 => {
                version += 1;
                let (w, h, scale) = configs[version];
                tx.reconfigure_resolution(w, h, Some(f32::from(scale) / 100.0))
                    .unwrap();
                packet = outgoing.try_recv_datagram().unwrap();
            }
            2 | 4 | 7 => {
                incoming.send_datagram(packet.take().unwrap()).unwrap();
                assert!(rx.poll_frame(Duration::ZERO).unwrap().is_none());
                let ack = incoming.try_recv_datagram().unwrap().unwrap();
                if *op == 7 {
                    if let Some(retry) = &mut tx.resolution_retry {
                        retry.deadline_us = 0;
                    }
                    tx.poll_feedback().unwrap();
                    packet = outgoing.try_recv_datagram().unwrap();
                }
                if *op != 4 {
                    outgoing.send_datagram(ack).unwrap();
                    assert_eq!(tx.poll_feedback().unwrap(), 1);
                }
            }
            3 => drop(packet.take().unwrap()),
            5 => {
                if let Some(retry) = &mut tx.resolution_retry {
                    retry.deadline_us = 0;
                }
                tx.poll_feedback().unwrap();
                packet = outgoing.try_recv_datagram().unwrap();
            }
            6 => {} // Fairness assumption on subsequent deliveries.
            _ => unreachable!(),
        }
    }
    assert_eq!(version, issued as usize, "{ops:?}");
    let (w, h, scale) = configs[known as usize];
    assert_eq!(rx.resolution(), (w, h), "{ops:?}");
    assert_eq!(
        (rx.source_scale_factor() * 100.0).round() as u16,
        scale,
        "{ops:?}"
    );
    assert_eq!(packet.is_some(), flight != 0, "{ops:?}");
    assert_eq!(tx.resolution_retry.is_some(), pending != 0, "{ops:?}");
    assert!(outgoing.try_recv_datagram().unwrap().is_none());
}

#[test]
fn loss_of_control_then_ack_eventually_converges_and_goes_idle() {
    replay(&[1, 1, 3, 5, 4, 6, 5, 2, 5], [2, 2, 0, 0]);
}

#[test]
fn ack_crossing_a_retry_still_confirms_the_current_configuration() {
    replay(&[1, 7], [1, 1, 1, 0]);
}

#[test]
#[ignore = "scripts/verify-usp.py supplies the TLC transition table"]
fn tlc_resolution_retry() {
    let dir = std::path::PathBuf::from(std::env::var_os("USP_DISPLAY_DIR").unwrap());
    let table = std::fs::read_to_string(dir.join("ResolutionRetry.txt")).unwrap();
    for row in table.lines() {
        let fields: Vec<u32> = row.split(',').map(|s| s.parse().unwrap()).collect();
        let mut path = fields[0];
        let mut ops = Vec::new();
        while path > 0 {
            ops.push(path % 8);
            path /= 8;
        }
        ops.reverse();
        replay(&ops, fields[1..].try_into().unwrap());
    }
    println!(
        "Checked {} TLC cases for ResolutionRetry",
        table.lines().count()
    );
}
