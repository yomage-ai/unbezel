//! Prototype harness: one bounded bootstrap line over an inherited private pipe.
//! No administrative network listener or credential-bearing command-line flags.
#![forbid(unsafe_code)]

use std::{
    io::{self, BufRead, Read, Write},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
};
use unbezel_relay::{Config, Worker};

fn main() -> io::Result<()> {
    if std::env::args().nth(1).as_deref() != Some("serve") {
        return writeln!(
            io::stderr(),
            "Usage: unbezel-relay serve (private stdin pipe, loopback only, see crates/unbezel-relay/README.md)"
        );
    }
    match serve() {
        // The parent can disappear before reading either the address or the final counters.
        Err(e) if e.kind() == io::ErrorKind::BrokenPipe => Ok(()),
        result => result,
    }
}

fn serve() -> io::Result<()> {
    let mut bytes = Vec::new();
    io::stdin()
        .lock()
        .take(4 << 20)
        .read_until(b'\n', &mut bytes)?;
    if bytes.last() != Some(&b'\n') {
        return Err(io::Error::other("missing or oversized bootstrap"));
    }
    let config: Config =
        serde_json::from_slice(&bytes).map_err(|_| io::Error::other("invalid bootstrap"))?;
    drop(bytes);
    let worker = Worker::bind(config)?;
    let stop = Arc::new(AtomicBool::new(false));
    let (wake_rx, wake_tx) = io::pipe()?;
    let stop_reader = Arc::clone(&stop);
    std::thread::spawn(move || {
        let _ = io::stdin().read(&mut [0]);
        stop_reader.store(true, Ordering::Release);
        drop(wake_tx);
    });
    writeln!(io::stdout(), "{}", worker.local_addr()?)?;
    io::stdout().flush()?;
    let stats = worker.run_blocking_with_wake(&stop, &wake_rx)?;
    writeln!(io::stdout(), "{}", serde_json::to_string(&stats)?)
}
