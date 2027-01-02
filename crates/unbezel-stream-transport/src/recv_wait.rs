//! Receiving with a timeout without losing datagrams.
//!
//! On Windows, `SO_RCVTIMEO` drops a datagram that arrives just as the wait times out and reports
//! no error. Short timeouts turn that into steady loss, which looks like congestion. Waiting for
//! readiness first means the timed receive itself never times out.

use std::io;
use std::net::{SocketAddr, UdpSocket};

/// Waits for a datagram for up to the socket's read timeout. Only Windows needs this.
#[cfg(not(windows))]
#[allow(clippy::unnecessary_wraps)]
#[inline]
pub(crate) fn wait_readable(_socket: &UdpSocket) -> io::Result<()> {
    Ok(())
}

/// Waits for a datagram for up to the socket's read timeout. Only Windows needs this.
#[cfg(windows)]
pub(crate) fn wait_readable(socket: &UdpSocket) -> io::Result<()> {
    use rustix::event::{PollFd, PollFlags, Timespec, poll};

    let timeout = socket
        .read_timeout()?
        .map(Timespec::try_from)
        .transpose()
        .map_err(|_| io::Error::from(io::ErrorKind::InvalidInput))?;
    match poll(&mut [PollFd::new(socket, PollFlags::IN)], timeout.as_ref())? {
        0 => Err(io::ErrorKind::TimedOut.into()),
        _ => Ok(()),
    }
}

/// [`UdpSocket::recv_from`] on a blocking socket, honoring its read timeout.
pub(crate) fn recv_from(socket: &UdpSocket, buf: &mut [u8]) -> io::Result<(usize, SocketAddr)> {
    wait_readable(socket)?;
    socket.recv_from(buf)
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::thread;
    use std::time::Duration;

    use super::*;

    #[test]
    fn datagrams_arriving_around_the_timeout_are_kept() {
        const SOCKETS: usize = 32;
        const DATAGRAMS: usize = 80;

        let lost: usize = thread::scope(|scope| {
            let workers: Vec<_> = (0..SOCKETS)
                .map(|_| {
                    scope.spawn(|| {
                        let rx = UdpSocket::bind("127.0.0.1:0").unwrap();
                        rx.set_read_timeout(Some(Duration::from_millis(2))).unwrap();
                        let addr = rx.local_addr().unwrap();
                        let done = AtomicBool::new(false);
                        thread::scope(|scope| {
                            let reader = scope.spawn(|| {
                                let mut buf = [0u8; 16];
                                let mut got = 0;
                                loop {
                                    let finished = done.load(Ordering::Acquire);
                                    match recv_from(&rx, &mut buf) {
                                        Ok(_) => got += 1,
                                        Err(_) if finished => return got,
                                        Err(_) => {}
                                    }
                                }
                            });
                            let tx = UdpSocket::bind("127.0.0.1:0").unwrap();
                            for _ in 0..DATAGRAMS {
                                tx.send_to(b"x", addr).unwrap();
                                thread::sleep(Duration::from_millis(16));
                            }
                            done.store(true, Ordering::Release);
                            DATAGRAMS - reader.join().unwrap()
                        })
                    })
                })
                .collect();
            workers.into_iter().map(|w| w.join().unwrap()).sum()
        });
        assert_eq!(lost, 0);
    }
}
