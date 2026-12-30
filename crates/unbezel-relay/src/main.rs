//! Unbezel UDP relay daemon:
//! - `unbezel-relay node`: production multi-core public UDP relay + TLS 1.3 control/signaling server.
//! - `unbezel-relay serve`: Phase 1 loopback stdin-pipe harness (used by integration tests).
//! - `unbezel-relay gen-token`: print a fresh 256-bit URL-safe token for token files.
#![forbid(unsafe_code)]

use std::{
    io::{self, BufRead, Read, Write},
    net::{Ipv4Addr, SocketAddr},
    path::PathBuf,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
};

use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
use ring::rand::{SecureRandom, SystemRandom};
use unbezel_relay::{
    Config, DynamicConfig, RelayServer, ServerConfig, TlsMode, Worker, load_token_file,
};

fn install_relay_panic_hook() {
    let previous = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        let thread = std::thread::current();
        let thread_name = thread.name().unwrap_or("unnamed");
        let loc = info.location().map_or_else(
            || "<unknown>".to_owned(),
            |l| format!("{}:{}:{}", l.file(), l.line(), l.column()),
        );
        // Never print arbitrary panic payloads verbatim on a public relay server in case an
        // upstream error formatted a bearer token or ticket material.
        let payload = if let Some(s) = info.payload().downcast_ref::<&str>() {
            *s
        } else if let Some(s) = info.payload().downcast_ref::<String>() {
            s.as_str()
        } else {
            "non-string panic payload"
        };
        let redacted = if payload.to_ascii_lowercase().contains("bearer")
            || payload.to_ascii_lowercase().contains("token")
            || payload.to_ascii_lowercase().contains("secret")
        {
            "[redacted-sensitive-panic-message]"
        } else {
            let cut = payload.len().min(256);
            let mut end = cut;
            while end > 0 && !payload.is_char_boundary(end) {
                end -= 1;
            }
            &payload[..end]
        };
        let _ = writeln!(
            io::stderr(),
            "[unbezel-relay] unexpected panic on thread `{thread_name}` at {loc}: {redacted}"
        );
        previous(info);
    }));
}

fn main() -> io::Result<()> {
    install_relay_panic_hook();
    let args: Vec<String> = std::env::args().skip(1).collect();
    match args.first().map(String::as_str) {
        Some("serve") => match serve() {
            // The parent can disappear before reading either the address or the final counters.
            Err(e) if e.kind() == io::ErrorKind::BrokenPipe => Ok(()),
            result => result,
        },
        Some("node") => run_node(&args[1..]),
        Some("gen-token") => gen_token(),
        _ => print_usage(),
    }
}

fn print_usage() -> io::Result<()> {
    writeln!(
        io::stderr(),
        "Unbezel UDP Relay\n\n\
         Subcommands:\n\
         \x20 unbezel-relay node [options]   Production multi-core UDP relay + TLS 1.3 control server\n\
         \x20 unbezel-relay gen-token        Generate a fresh 256-bit bearer token\n\
         \x20 unbezel-relay serve            Loopback stdin-pipe harness (integration tests)\n\n\
         Run `unbezel-relay node --help` for production server options."
    )
}

fn print_node_help() -> io::Result<()> {
    writeln!(
        io::stdout(),
        "Unbezel Production Multi-Core UDP Relay (`UBR3` + `UBRC` + TLS 1.3)\n\n\
         Usage:\n\
         \x20 unbezel-relay node --token-file <path> [options]\n\n\
         Options:\n\
         \x20 --udp-listen <ip:port>          Base UDP bind addr (default: 0.0.0.0:44780)\n\
         \x20 --public-host <ip|host>         Public host advertised in udp_addr (default: udp-listen IP)\n\
         \x20 --control-listen <ip:port>      TLS 1.3 control/signaling addr (default: 0.0.0.0:44781)\n\
         \x20 --metrics-listen <ip:port>      Optional loopback Prometheus /metrics addr (e.g. 127.0.0.1:9100)\n\
         \x20 --workers <1..64>               Share-Nothing UDP worker threads (default: 1)\n\
         \x20 --max-circuits <n>              Max active circuits per worker (default: 8192)\n\
         \x20 --max-circuits-per-account <n>  Max concurrent circuits per account (default: 32)\n\
         \x20 --ttl-secs <30..86400>          Default circuit TTL seconds (default: 3600)\n\
         \x20 --pps <n>                       Per-account packet rate limit/s (default: 100000)\n\
         \x20 --bps <n>                       Per-account byte rate limit/s (default: 128000000)\n\
         \x20 --allowance-bytes <n>           Per-account egress byte allowance (default: 107374182400)\n\
         \x20 --token-file <path>             Required 0600 file with `admin:<tok>` / `<acct_id>:<tok>` lines\n\
         \x20 --tls-cert <pem>                Operator PEM certificate chain (requires --tls-key)\n\
         \x20 --tls-key <pem>                 Operator PEM private key (requires --tls-cert)\n\
         \x20 --tls-self-signed-dir <dir>     Auto-generate & persist ECDSA P-256 cert + pin SHA-256\n\
         \x20 --tls-san <ip|dns>              Extra SAN for self-signed cert (repeatable)"
    )
}

fn gen_token() -> io::Result<()> {
    let mut raw = [0_u8; 32];
    SystemRandom::new()
        .fill(&mut raw)
        .map_err(|_| io::Error::other("system entropy unavailable"))?;
    writeln!(io::stdout(), "{}", URL_SAFE_NO_PAD.encode(raw))
}

fn next_arg<'a>(args: &'a [String], i: usize, flag: &str) -> io::Result<&'a str> {
    args.get(i + 1)
        .map(String::as_str)
        .ok_or_else(|| io::Error::other(format!("{flag} requires a value")))
}

#[allow(clippy::too_many_lines)]
fn parse_node_config(args: &[String]) -> io::Result<Option<ServerConfig>> {
    if args
        .iter()
        .any(|a| matches!(a.as_str(), "-h" | "--help" | "help"))
    {
        print_node_help()?;
        return Ok(None);
    }

    let mut udp_listen = SocketAddr::from((Ipv4Addr::UNSPECIFIED, 44_780));
    let mut public_host: Option<String> = None;
    let mut control_listen = SocketAddr::from((Ipv4Addr::UNSPECIFIED, 44_781));
    let mut metrics_listen: Option<SocketAddr> = None;
    let mut workers = 1_usize;
    let mut dynamic = DynamicConfig::default();
    let mut default_ttl_secs = 3_600_u32;
    let mut token_file: Option<PathBuf> = None;
    let mut tls_cert: Option<PathBuf> = None;
    let mut tls_key: Option<PathBuf> = None;
    let mut tls_self_signed_dir: Option<PathBuf> = None;
    let mut tls_sans: Vec<String> = Vec::new();

    let mut i = 0;
    while i < args.len() {
        let flag = args[i].as_str();
        match flag {
            "--udp-listen" => {
                let v = next_arg(args, i, flag)?;
                udp_listen = v
                    .parse()
                    .map_err(|e| io::Error::other(format!("invalid {flag} `{v}`: {e}")))?;
                i += 2;
            }
            "--public-host" => {
                public_host = Some(next_arg(args, i, flag)?.to_owned());
                i += 2;
            }
            "--control-listen" => {
                let v = next_arg(args, i, flag)?;
                control_listen = v
                    .parse()
                    .map_err(|e| io::Error::other(format!("invalid {flag} `{v}`: {e}")))?;
                i += 2;
            }
            "--metrics-listen" => {
                let v = next_arg(args, i, flag)?;
                metrics_listen = Some(
                    v.parse()
                        .map_err(|e| io::Error::other(format!("invalid {flag} `{v}`: {e}")))?,
                );
                i += 2;
            }
            "--workers" => {
                let v = next_arg(args, i, flag)?;
                workers = v
                    .parse()
                    .map_err(|e| io::Error::other(format!("invalid {flag} `{v}`: {e}")))?;
                i += 2;
            }
            "--max-circuits" => {
                let v = next_arg(args, i, flag)?;
                dynamic.max_circuits = v
                    .parse()
                    .map_err(|e| io::Error::other(format!("invalid {flag} `{v}`: {e}")))?;
                i += 2;
            }
            "--max-circuits-per-account" => {
                let v = next_arg(args, i, flag)?;
                dynamic.max_circuits_per_account = v
                    .parse()
                    .map_err(|e| io::Error::other(format!("invalid {flag} `{v}`: {e}")))?;
                i += 2;
            }
            "--ttl-secs" => {
                let v = next_arg(args, i, flag)?;
                default_ttl_secs = v
                    .parse()
                    .map_err(|e| io::Error::other(format!("invalid {flag} `{v}`: {e}")))?;
                i += 2;
            }
            "--pps" => {
                let v = next_arg(args, i, flag)?;
                dynamic.default_packets_per_second = v
                    .parse()
                    .map_err(|e| io::Error::other(format!("invalid {flag} `{v}`: {e}")))?;
                i += 2;
            }
            "--bps" => {
                let v = next_arg(args, i, flag)?;
                dynamic.default_bytes_per_second = v
                    .parse()
                    .map_err(|e| io::Error::other(format!("invalid {flag} `{v}`: {e}")))?;
                i += 2;
            }
            "--allowance-bytes" => {
                let v = next_arg(args, i, flag)?;
                dynamic.default_allowance_bytes = v
                    .parse()
                    .map_err(|e| io::Error::other(format!("invalid {flag} `{v}`: {e}")))?;
                i += 2;
            }
            "--token-file" => {
                token_file = Some(PathBuf::from(next_arg(args, i, flag)?));
                i += 2;
            }
            "--tls-cert" => {
                tls_cert = Some(PathBuf::from(next_arg(args, i, flag)?));
                i += 2;
            }
            "--tls-key" => {
                tls_key = Some(PathBuf::from(next_arg(args, i, flag)?));
                i += 2;
            }
            "--tls-self-signed-dir" => {
                tls_self_signed_dir = Some(PathBuf::from(next_arg(args, i, flag)?));
                i += 2;
            }
            "--tls-san" => {
                tls_sans.push(next_arg(args, i, flag)?.to_owned());
                i += 2;
            }
            other => {
                return Err(io::Error::other(format!(
                    "unknown node option `{other}` (run `unbezel-relay node --help`)"
                )));
            }
        }
    }

    let token_path = token_file
        .ok_or_else(|| io::Error::other("--token-file is required (never pass tokens on CLI)"))?;
    let creds = load_token_file(&token_path)?;

    if let Some(ref host) = public_host
        && !tls_sans.contains(host)
    {
        tls_sans.push(host.clone());
    }
    if !tls_sans.iter().any(|s| s == "127.0.0.1") {
        tls_sans.push("127.0.0.1".to_owned());
    }
    if !tls_sans.iter().any(|s| s == "localhost") {
        tls_sans.push("localhost".to_owned());
    }

    let tls = match (tls_cert, tls_key, tls_self_signed_dir) {
        (Some(cert_path), Some(key_path), None) => TlsMode::PemFiles {
            cert_path,
            key_path,
        },
        (None, None, Some(dir)) => TlsMode::SelfSignedDir {
            dir,
            sans: tls_sans,
        },
        (None, None, None) => {
            return Err(io::Error::other(
                "specify either --tls-cert + --tls-key or --tls-self-signed-dir",
            ));
        }
        _ => {
            return Err(io::Error::other(
                "conflicting TLS options: use either --tls-cert + --tls-key or --tls-self-signed-dir",
            ));
        }
    };

    Ok(Some(ServerConfig {
        udp_listen,
        public_host,
        control_listen,
        metrics_listen,
        workers,
        dynamic,
        default_ttl_secs,
        admin_token: creds.admin_token,
        account_tokens: creds.account_tokens,
        tls,
    }))
}

fn run_node(args: &[String]) -> io::Result<()> {
    let Some(cfg) = parse_node_config(args)? else {
        return Ok(());
    };
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    rt.block_on(async move {
        let server = RelayServer::start(cfg).await?;
        let udp_list: Vec<String> = server.udp_addrs().iter().map(ToString::to_string).collect();
        println!(
            "unbezel-relay node started\n  control_https = {}\n  udp_shards    = {}\n  metrics_http  = {}\n  tls_sha256    = {}",
            server.control_addr(),
            udp_list.join(", "),
            server
                .metrics_addr()
                .map_or_else(|| "disabled".to_owned(), |a| a.to_string()),
            server.tls_sha256_hex(),
        );
        let _ = io::stdout().flush();

        wait_for_shutdown_signal().await;
        println!("unbezel-relay node shutting down...");
        let stats = server.shutdown().await;
        println!(
            "unbezel-relay stopped (uptime={}s forwarded_pkts={} forwarded_bytes={} bindings={} denied={} limited={})",
            stats.uptime_secs,
            stats.total.forwarded,
            stats.total.bytes,
            stats.total.bindings_completed,
            stats.total.denied,
            stats.total.limited,
        );
        Ok(())
    })
}

async fn wait_for_shutdown_signal() {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{SignalKind, signal};
        let mut sigterm = signal(SignalKind::terminate()).ok();
        tokio::select! {
            _ = tokio::signal::ctrl_c() => {}
            () = async {
                if let Some(ref mut s) = sigterm {
                    s.recv().await;
                } else {
                    std::future::pending::<()>().await;
                }
            } => {}
        }
    }
    #[cfg(not(unix))]
    {
        let _ = tokio::signal::ctrl_c().await;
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
