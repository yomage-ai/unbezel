use std::{
    io::{self, IoSliceMut},
    net::{Ipv4Addr, SocketAddr, UdpSocket},
    time::Instant,
};

use quinn_udp::{RecvMeta, UdpSocketState};
use tokio::io::Interest;
use unbezel_relay_proto::MAX_PACKET;

use super::{Config, Router, Stats};

const BATCH: usize = 16;

#[derive(Debug)]
pub struct Worker {
    router: Router,
    socket: UdpSocket,
}

impl Worker {
    pub fn bind(config: Config) -> io::Result<Self> {
        let router = Router::new(config, Instant::now()).map_err(io::Error::other)?;
        let socket = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0))?;
        socket.set_nonblocking(true)?;
        Ok(Self { router, socket })
    }

    pub fn local_addr(&self) -> io::Result<SocketAddr> {
        self.socket.local_addr()
    }

    /// One worker owns its table, receive buffers and counters. No task per packet.
    pub async fn run(mut self, stop: impl Future<Output = ()>) -> io::Result<Stats> {
        let udp = UdpSocketState::new((&self.socket).into())?;
        let _ = udp.set_recv_buffer_size((&self.socket).into(), 4 << 20);
        let _ = udp.set_send_buffer_size((&self.socket).into(), 4 << 20);
        self.router.stats.socket_receive_bytes = udp.recv_buffer_size((&self.socket).into()).ok();
        self.router.stats.socket_send_bytes = udp.send_buffer_size((&self.socket).into()).ok();
        let reader = tokio::net::UdpSocket::from_std(self.socket.try_clone()?)?;
        // An extra byte distinguishes oversized datagrams from valid full ones.
        // GRO can coalesce a complete train. Windows reports oversized UDP as an error.
        let capacity = if udp.gro_segments() > 1 || cfg!(windows) {
            65536
        } else {
            MAX_PACKET + 1
        };
        self.router.stats.receive_pool_bytes = BATCH * capacity;
        let mut histogram = [0_u64; 1025];
        let mut pool = vec![0; BATCH * capacity];
        let mut buffers: Vec<_> = pool
            .chunks_exact_mut(capacity)
            .map(IoSliceMut::new)
            .collect();
        let mut meta = [RecvMeta::default(); BATCH];
        let expiry = tokio::time::sleep_until(self.router.expires.into());
        tokio::pin!(stop, expiry);
        loop {
            tokio::select! {
                biased;
                () = &mut stop => break,
                () = &mut expiry => break,
                ready = reader.readable() => ready?,
            }
            let result = reader.try_io(Interest::READABLE, || {
                udp.recv((&reader).into(), &mut buffers, &mut meta)
            });
            let n = match result {
                Ok(n) => n,
                Err(e)
                    if matches!(
                        e.kind(),
                        io::ErrorKind::WouldBlock
                            | io::ErrorKind::Interrupted
                            | io::ErrorKind::ConnectionReset
                    ) =>
                {
                    continue;
                }
                Err(e) => return Err(e),
            };
            let now = Instant::now();
            for (buf, m) in buffers.iter().zip(&meta[..n]) {
                if m.len == 0 || m.len > buf.len() || m.stride == 0 {
                    self.router.stats.malformed += 1;
                    continue;
                }
                for packet in buf[..m.len].chunks(m.stride) {
                    let before = self.router.stats.forwarded;
                    self.router.forward(now, m.addr, packet, |dest, body| {
                        self.socket
                            .send_to(body, dest)
                            .is_ok_and(|sent| sent == body.len())
                    });
                    if self.router.stats.forwarded != before && before.is_multiple_of(31) {
                        histogram[now.elapsed().as_nanos().div_ceil(1000).min(1024) as usize] += 1;
                    }
                }
            }
        }
        let rank = (histogram.iter().sum::<u64>() * 99).div_ceil(100);
        if rank > 0 {
            let mut count = 0;
            self.router.stats.dispatch_p99_us = histogram
                .iter()
                .position(|n| {
                    count += n;
                    count >= rank
                })
                .map(|i| i as u64);
        }
        Ok(self.router.stats)
    }
}
