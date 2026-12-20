//! iOS can invalidate UDP sockets during suspension. Quinn 0.11.12's Tokio
//! adapter retries every receive error inside one poll. A permanently readable
//! dead socket then holds the endpoint lock and prevents even `close()` on wake.
//! Keep Quinn's UDP packet handling, but let its driver see terminal failures.

use std::{
    future::Future,
    io::{self, IoSliceMut},
    net::SocketAddr,
    pin::Pin,
    sync::Arc,
    task::{Context, Poll, ready},
};

use quinn::{
    AsyncUdpSocket, UdpPoller,
    udp::{RecvMeta, Transmit, UdpSocketState},
};
use tokio::{io::Interest, net::UdpSocket};

#[derive(Debug)]
struct Socket {
    io: UdpSocket,
    udp: UdpSocketState,
}

pub(super) fn wrap(socket: std::net::UdpSocket) -> io::Result<Arc<dyn AsyncUdpSocket>> {
    let udp = UdpSocketState::new((&socket).into())?;
    let io = UdpSocket::from_std(socket)?;
    Ok(Arc::new(Socket { io, udp }))
}

fn receive(
    io: &UdpSocket,
    cx: &mut Context<'_>,
    mut read: impl FnMut() -> io::Result<usize>,
) -> Poll<io::Result<usize>> {
    loop {
        ready!(io.poll_recv_ready(cx))?;
        match io.try_io(Interest::READABLE, &mut read) {
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => {}
            result => return Poll::Ready(result),
        }
    }
}

impl AsyncUdpSocket for Socket {
    fn poll_recv(
        &self,
        cx: &mut Context<'_>,
        bufs: &mut [IoSliceMut<'_>],
        meta: &mut [RecvMeta],
    ) -> Poll<io::Result<usize>> {
        receive(&self.io, cx, || {
            self.udp.recv((&self.io).into(), bufs, meta)
        })
    }

    fn try_send(&self, packet: &Transmit<'_>) -> io::Result<()> {
        self.io.try_io(Interest::WRITABLE, || {
            self.udp.send((&self.io).into(), packet)
        })
    }

    fn create_io_poller(self: Arc<Self>) -> Pin<Box<dyn UdpPoller>> {
        Box::pin(Writable {
            socket: self,
            wait: None,
        })
    }

    fn local_addr(&self) -> io::Result<SocketAddr> {
        self.io.local_addr()
    }

    fn may_fragment(&self) -> bool {
        self.udp.may_fragment()
    }

    fn max_transmit_segments(&self) -> usize {
        self.udp.max_gso_segments()
    }

    fn max_receive_segments(&self) -> usize {
        self.udp.gro_segments()
    }
}

// Each connection sharing an endpoint needs its own writable waiter.
struct Writable {
    socket: Arc<Socket>,
    wait: Option<Pin<Box<dyn Future<Output = io::Result<()>> + Send + Sync>>>,
}

impl std::fmt::Debug for Writable {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Writable").finish_non_exhaustive()
    }
}

impl UdpPoller for Writable {
    fn poll_writable(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        let this = self.get_mut();
        let wait = this.wait.get_or_insert_with(|| {
            let socket = this.socket.clone();
            Box::pin(async move { socket.io.writable().await })
        });
        let result = ready!(wait.as_mut().poll(cx));
        this.wait = None;
        Poll::Ready(result)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn failed_receive_returns_to_driver_instead_of_spinning_after_wake() {
        let io = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        io.send_to(b"ready", io.local_addr().unwrap())
            .await
            .unwrap();
        let mut attempts = 0;
        let error = std::future::poll_fn(|cx| {
            receive(&io, cx, || {
                attempts += 1;
                assert_eq!(attempts, 1);
                Err(io::ErrorKind::NotConnected.into())
            })
        })
        .await
        .unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::NotConnected);
    }
}
