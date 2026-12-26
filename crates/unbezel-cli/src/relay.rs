use std::{
    net::{Ipv4Addr, SocketAddr},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

use unbezel_runtime::{RelayServerConfig, StunResponder, UdpRelayServer};

const DEFAULT_RELAY_PORT: u16 = 44_780;

struct RelayCliArgs {
    listen: SocketAddr,
    stun_listen: Option<SocketAddr>,
    max_sessions: usize,
    ttl_secs: u64,
}

fn parse_relay_args(args: &[String]) -> Option<RelayCliArgs> {
    if args
        .iter()
        .any(|a| matches!(a.as_str(), "-h" | "--help" | "help"))
    {
        print_relay_help();
        return None;
    }

    let mut parsed = RelayCliArgs {
        listen: SocketAddr::from((Ipv4Addr::UNSPECIFIED, DEFAULT_RELAY_PORT)),
        stun_listen: None,
        max_sessions: 4_096,
        ttl_secs: 60,
    };

    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--listen" => {
                let Some(val) = args.get(i + 1) else {
                    eprintln!("--listen requires a socket address (e.g. 0.0.0.0:44780)");
                    std::process::exit(2);
                };
                parsed.listen = val.parse().unwrap_or_else(|e| {
                    eprintln!("invalid --listen address `{val}`: {e}");
                    std::process::exit(2);
                });
                i += 2;
            }
            "--stun-listen" => {
                let Some(val) = args.get(i + 1) else {
                    eprintln!("--stun-listen requires a socket address (e.g. 0.0.0.0:3478)");
                    std::process::exit(2);
                };
                parsed.stun_listen = Some(val.parse().unwrap_or_else(|e| {
                    eprintln!("invalid --stun-listen address `{val}`: {e}");
                    std::process::exit(2);
                }));
                i += 2;
            }
            "--max-sessions" => {
                let Some(val) = args.get(i + 1) else {
                    eprintln!("--max-sessions requires an integer");
                    std::process::exit(2);
                };
                parsed.max_sessions = val.parse().unwrap_or_else(|e| {
                    eprintln!("invalid --max-sessions `{val}`: {e}");
                    std::process::exit(2);
                });
                i += 2;
            }
            "--ttl-secs" => {
                let Some(val) = args.get(i + 1) else {
                    eprintln!("--ttl-secs requires an integer");
                    std::process::exit(2);
                };
                parsed.ttl_secs = val.parse().unwrap_or_else(|e| {
                    eprintln!("invalid --ttl-secs `{val}`: {e}");
                    std::process::exit(2);
                });
                i += 2;
            }
            other => {
                eprintln!("Unknown relay option: {other}\n");
                print_relay_help();
                std::process::exit(2);
            }
        }
    }

    Some(parsed)
}

pub(crate) fn run_relay_command(args: &[String]) {
    let Some(opts) = parse_relay_args(args) else {
        return;
    };

    let mut relay = UdpRelayServer::bind(RelayServerConfig {
        bind_addr: opts.listen,
        max_sessions: opts.max_sessions.max(1),
        session_ttl: Duration::from_secs(opts.ttl_secs.max(5)),
    })
    .unwrap_or_else(|e| {
        eprintln!("Failed to bind Unbezel E2E UDP relay on {}: {e}", opts.listen);
        std::process::exit(1);
    });

    let mut stun = opts.stun_listen.map(|addr| {
        StunResponder::bind(addr).unwrap_or_else(|e| {
            eprintln!("Failed to bind RFC 5389 STUN responder on {addr}: {e}");
            relay.shutdown();
            std::process::exit(1);
        })
    });

    println!(
        "Unbezel Zero-Trust E2E UDP Relay (`UBRL`) listening on {}",
        relay.local_addr()
    );
    if let Some(ref s) = stun {
        println!("Unbezel RFC 5389 STUN responder listening on {}", s.local_addr());
    }
    println!(
        "Note: Relay forwards opaque AEAD ciphertext only (zero plaintext visibility). Press Ctrl+C to stop."
    );

    let running = Arc::new(AtomicBool::new(true));
    let running_sig = Arc::clone(&running);
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("build tokio runtime for relay signal handling");

    rt.block_on(async {
        let ctrl_c = async {
            let _ = tokio::signal::ctrl_c().await;
            running_sig.store(false, Ordering::Release);
        };
        tokio::pin!(ctrl_c);
        let mut last_report = Instant::now();
        while running.load(Ordering::Acquire) {
            tokio::select! {
                () = &mut ctrl_c => break,
                () = tokio::time::sleep(Duration::from_secs(1)) => {
                    if last_report.elapsed() >= Duration::from_secs(30) {
                        let st = relay.stats();
                        println!(
                            "[relay] sessions={} forwarded_pkts={} forwarded_bytes={} regs={} dropped_unpaired={}",
                            st.active_sessions,
                            st.packets_forwarded,
                            st.bytes_forwarded,
                            st.registrations,
                            st.packets_dropped_unpaired,
                        );
                        last_report = Instant::now();
                    }
                }
            }
        }
    });

    let final_stats = relay.stats();
    relay.shutdown();
    if let Some(mut s) = stun.take() {
        s.shutdown();
    }
    println!(
        "Relay stopped cleanly (forwarded {} packets / {} bytes).",
        final_stats.packets_forwarded, final_stats.bytes_forwarded
    );
}

fn print_relay_help() {
    println!(
        "Unbezel Zero-Trust E2E Encrypted UDP Relay & STUN Server\n\n\
         Usage:\n\
         \x20 unbezel-cli relay [options]\n\n\
         Options:\n\
         \x20 --listen <addr>        UDP bind address for UBRL encrypted relay (default: 0.0.0.0:44780)\n\
         \x20 --stun-listen <addr>   Optional UDP bind address for RFC 5389 STUN responder (e.g. 0.0.0.0:3478)\n\
         \x20 --max-sessions <n>     Maximum concurrent paired relay sessions (default: 4096)\n\
         \x20 --ttl-secs <secs>      Idle session expiration TTL in seconds (default: 60)\n\
         \x20 -h, --help             Print this help message\n\n\
         Example:\n\
         \x20 unbezel-cli relay --listen 0.0.0.0:44780 --stun-listen 0.0.0.0:3478"
    );
}
