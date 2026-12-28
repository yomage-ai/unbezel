//! Prototype harness: one bounded bootstrap line over an inherited private pipe.
//! No administrative network listener or credential-bearing command-line flags.
#![forbid(unsafe_code)]

use std::io::{self, BufRead, Read, Write};
use unbezel_relay::{Config, Worker};

#[tokio::main(flavor = "current_thread")]
async fn main() -> io::Result<()> {
    if std::env::args().nth(1).as_deref() != Some("serve") {
        return writeln!(
            io::stderr(),
            "Usage: unbezel-relay serve (private stdin pipe, loopback only, see crates/unbezel-relay/README.md)"
        );
    }
    match serve().await {
        // The parent can disappear before reading either the address or the final counters.
        Err(e) if e.kind() == io::ErrorKind::BrokenPipe => Ok(()),
        result => result,
    }
}

async fn serve() -> io::Result<()> {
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
    let (tx, rx) = tokio::sync::oneshot::channel();
    std::thread::spawn(move || {
        let _ = io::stdin().read(&mut [0]);
        let _ = tx.send(());
    });
    writeln!(io::stdout(), "{}", worker.local_addr()?)?;
    io::stdout().flush()?;
    let stats = worker
        .run(async {
            let _ = rx.await;
        })
        .await?;
    writeln!(io::stdout(), "{}", serde_json::to_string(&stats)?)
}
