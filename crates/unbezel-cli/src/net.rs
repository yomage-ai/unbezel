use std::{
    net::{Ipv4Addr, SocketAddr},
    time::{Duration, Instant},
};

use tokio::time::timeout;
use unbezel_proto::{
    DatagramFrame, DeviceCapabilities, DeviceId, DeviceInfo, DeviceRole, DisplaySpec, Platform,
};
use unbezel_transport::{
    DiscoveryEvent, DiscoveryService, NodeIdentity, PeerFingerprint, QuicConfig, QuicNode,
    RelayControlEndpoint, TrustStore, run_network_doctor, storage::data_dir,
};

pub(crate) fn run_net_command(args: &[String]) {
    let sub = args.first().map_or("help", String::as_str);
    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .expect("build tokio runtime");

    let result = match sub {
        "doctor" => {
            cmd_doctor();
            Ok(())
        }
        "listen" => rt.block_on(cmd_listen(&args[1..])),
        "discover" => rt.block_on(cmd_discover(&args[1..])),
        "connect" => rt.block_on(cmd_connect(&args[1..])),
        "relay-id" => cmd_relay_id(&args[1..]),
        "relay-listen" => rt.block_on(cmd_relay_listen(&args[1..])),
        "relay-connect" => rt.block_on(cmd_relay_connect(&args[1..])),
        _ => {
            print_net_help();
            Ok(())
        }
    };

    if let Err(err) = result {
        eprintln!("net command error: {err}");
        std::process::exit(1);
    }
}

fn print_net_help() {
    println!(
        "Usage: unbezel-cli net <subcommand>\n\
         \x20 doctor                                    Check local LAN IPv4, UDP bind, and mDNS readiness\n\
         \x20 listen [--id <id>] [--port <port>]        Start QUIC listener + mDNS beacon (Win/Mac responder)\n\
         \x20 discover [--timeout <sec>]                Discover nearby unbezel peers via mDNS\n\
         \x20 connect <auto|ip:port> [--id <id>] [--pings <n>] [--bulk-mb <mb>]\n\
         \x20                                           Connect to peer, measure Datagram RTT & optional bulk isolation\n\
         \x20 relay-id [--name <name>]                  Print or create persistent identity fingerprint for WAN relay test\n\
         \x20 relay-listen --control <host:port> --tls-pin <sha256> --peer-fp <64-hex> [--token <t>|--token-file <f>] [--name <n>] [--wait-secs <n>]\n\
         \x20                                           Bind via production relay (TLS 1.3 + UBRC) and accept mTLS QUIC peer\n\
         \x20 relay-connect --control <host:port> --tls-pin <sha256> --peer-fp <64-hex> [--token <t>|--token-file <f>] [--name <n>] [--pings <n>] [--bulk-mb <mb>]\n\
         \x20                                           Connect through production relay and measure WAN RTT & bulk throughput"
    );
}

fn cmd_doctor() {
    let diag = run_network_doctor();
    println!("=== unbezel Network Doctor ===");
    println!("  Primary LAN IP : {:?}", diag.local_lan_ipv4);
    println!("  All LAN IPv4s  : {:?}", diag.all_lan_ipv4s);
    println!("  Global IPv6    : {:?}", diag.preferred_global_ipv6);
    println!("  All IPv6s      : {:?}", diag.all_candidate_ipv6s);
    println!("  Default GW IPv4: {:?}", diag.default_gateway_ipv4);
    println!(
        "  TUN Proxy NIC  : {}",
        if diag.detected_tun_proxy {
            "detected (filtered)"
        } else {
            "none"
        }
    );
    println!(
        "  UDP Socket Bind: {}",
        if diag.udp_bind_ok { "OK" } else { "FAIL" }
    );
    println!(
        "  UDP v6 Bind    : {}",
        if diag.udp_v6_bind_ok { "OK" } else { "FAIL" }
    );
    println!(
        "  mDNS Daemon    : {}",
        if diag.mdns_daemon_ok { "OK" } else { "FAIL" }
    );
    for note in diag.notes {
        println!("  Note: {note}");
    }
}

async fn cmd_listen(args: &[String]) -> Result<(), String> {
    let id = parse_flag(args, "--id").unwrap_or_else(default_device_id);
    let port: u16 = parse_flag(args, "--port")
        .and_then(|p| p.parse().ok())
        .unwrap_or(0);

    let device = local_device_info(&id);
    let identity = NodeIdentity::generate(&id).map_err(|e| e.to_string())?;
    let fp = identity.fingerprint();
    let bind_addr = SocketAddr::from((Ipv4Addr::UNSPECIFIED, port));

    let node = QuicNode::bind(
        bind_addr,
        device.clone(),
        identity,
        TrustStore::allow_pairing_tofu(),
        QuicConfig::default(),
    )
    .map_err(|e| e.to_string())?;

    let bound_port = node.local_addr().map_err(|e| e.to_string())?.port();
    let lan_ip = unbezel_transport::discovery::detect_local_lan_ipv4()
        .unwrap_or(Ipv4Addr::LOCALHOST);

    let mut discovery = DiscoveryService::new().ok();
    if let Some(ref mut d) = discovery
        && let Err(e) = d.advertise(&device, fp, bound_port)
    {
        eprintln!("warning: mDNS advertise failed ({e}); direct IP connect still works.");
    }

    println!("=== unbezel M1 QUIC Listener Ready ===");
    println!("  Device ID   : {} ({:?})", device.id, device.platform);
    println!("  Fingerprint : {fp} (TOFU pairing enabled)");
    println!("  Direct Addr : {lan_ip}:{bound_port}");
    println!("  mDNS Service: _unbezel._udp.local. (port {bound_port})");
    println!("Waiting for peers... (Press Ctrl+C to stop)");

    loop {
        match node.accept().await {
            Ok(Some(session)) => {
                println!(
                    "[+] Peer connected: id={} ({:?}) fp={} addr={} rtt={:.2}ms",
                    session.remote_device().id,
                    session.remote_device().platform,
                    session.remote_fingerprint(),
                    session.remote_addr(),
                    session.rtt().as_secs_f64() * 1000.0
                );
                let peer_id = session.remote_device().id.clone();
                let handle = session.spawn_responder();
                tokio::spawn(async move {
                    let _ = handle.await;
                    println!("[-] Peer disconnected: id={peer_id}");
                });
            }
            Ok(None) => break,
            Err(e) => eprintln!("[!] Accept failed: {e}"),
        }
    }

    if let Some(d) = discovery {
        d.shutdown();
    }
    Ok(())
}

async fn cmd_discover(args: &[String]) -> Result<(), String> {
    let secs: u64 = parse_flag(args, "--timeout")
        .and_then(|v| v.parse().ok())
        .unwrap_or(5);
    let self_id = DeviceId::new(format!("discover-{}", std::process::id()));

    let service = DiscoveryService::new().map_err(|e| e.to_string())?;
    let mut rx = service.browse(self_id).map_err(|e| e.to_string())?;
    println!("Browsing `_unbezel._udp.local.` for {secs}s...");

    let deadline = Instant::now() + Duration::from_secs(secs);
    let mut found = 0usize;
    while let Some(rem) = deadline.checked_duration_since(Instant::now()) {
        match timeout(rem, rx.recv()).await {
            Ok(Some(DiscoveryEvent::PeerFound(peer))) => {
                found += 1;
                println!(
                    "  * {} [{}] name=\"{}\" fp={} addrs={:?}",
                    peer.device_id, peer.platform, peer.name, peer.fingerprint, peer.addrs
                );
            }
            Ok(Some(DiscoveryEvent::PeerRemoved(id))) => {
                println!("  - removed {id}");
            }
            Ok(None) | Err(_) => break,
        }
    }

    if found == 0 {
        println!("No peers discovered within {secs}s. Run `unbezel-cli net doctor` to diagnose.");
    }
    service.shutdown();
    Ok(())
}

async fn cmd_connect(args: &[String]) -> Result<(), String> {
    let target_arg = args
        .first()
        .ok_or_else(|| "missing target: pass `auto` or `<ip:port>`".to_owned())?;
    let id = parse_flag(args, "--id").unwrap_or_else(default_device_id);
    let pings: u32 = parse_flag(args, "--pings")
        .and_then(|v| v.parse().ok())
        .unwrap_or(200);
    let bulk_mb: u64 = parse_flag(args, "--bulk-mb")
        .and_then(|v| v.parse().ok())
        .unwrap_or(0);

    let target_addr = if target_arg == "auto" {
        discover_first_peer(&id).await?
    } else {
        target_arg
            .parse::<SocketAddr>()
            .map_err(|e| format!("invalid address `{target_arg}`: {e}"))?
    };

    let device = local_device_info(&id);
    let identity = NodeIdentity::generate(&id).map_err(|e| e.to_string())?;
    let node = QuicNode::bind(
        SocketAddr::from((Ipv4Addr::UNSPECIFIED, 0)),
        device,
        identity,
        TrustStore::allow_pairing_tofu(),
        QuicConfig::default(),
    )
    .map_err(|e| e.to_string())?;

    println!("Connecting to {target_addr}...");
    let session = timeout(Duration::from_secs(5), node.connect(target_addr))
        .await
        .map_err(|_| "connect timed out after 5s".to_owned())?
        .map_err(|e| e.to_string())?;

    println!(
        "Connected to {} ({:?}) fp={} | initial QUIC RTT={:.2}ms",
        session.remote_device().id,
        session.remote_device().platform,
        session.remote_fingerprint(),
        session.rtt().as_secs_f64() * 1000.0
    );

    let bulk_handle = if bulk_mb > 0 {
        println!("Starting concurrent Lane-3 Bulk flood ({bulk_mb} MiB) during Datagram RTT test...");
        let bulk_session = session.clone();
        let bytes = bulk_mb * 1024 * 1024;
        Some(tokio::spawn(async move {
            bulk_session.send_bulk_stream(1, bytes, 64 * 1024).await
        }))
    } else {
        None
    };

    let rtts = measure_datagram_rtts(&session, pings).await?;
    print_rtt_summary(&rtts);

    if let Some(handle) = bulk_handle {
        let stats = handle
            .await
            .map_err(|e| e.to_string())?
            .map_err(|e| e.to_string())?;
        println!(
            "Bulk transfer finished: {:.1} MiB in {:.2}s ({:.1} MiB/s)",
            stats.bytes_transferred as f64 / (1024.0 * 1024.0),
            stats.elapsed.as_secs_f64(),
            stats.mib_per_sec()
        );
    }

    session.close("benchmark complete");
    node.close("done");
    Ok(())
}

async fn discover_first_peer(local_id: &str) -> Result<SocketAddr, String> {
    println!("Auto-discovering peer via mDNS (timeout 5s)...");
    let service = DiscoveryService::new().map_err(|e| e.to_string())?;
    let mut rx = service
        .browse(DeviceId::new(local_id))
        .map_err(|e| e.to_string())?;
    let found = timeout(Duration::from_secs(5), async {
        loop {
            if let Some(DiscoveryEvent::PeerFound(peer)) = rx.recv().await
                && let Some(&addr) = peer.addrs.iter().find(|a| a.is_ipv4())
            {
                println!("Discovered {} ({}) at {addr}", peer.device_id, peer.platform);
                return Some(addr);
            }
        }
    })
    .await
    .ok()
    .flatten();
    service.shutdown();
    found.ok_or_else(|| "no peer discovered on LAN within 5s".to_owned())
}

async fn measure_datagram_rtts(
    session: &unbezel_transport::PeerSession,
    count: u32,
) -> Result<Vec<u64>, String> {
    let origin = Instant::now();
    let mut rtts_us = Vec::with_capacity(count as usize);

    for seq in 0..count {
        let sent_us = origin.elapsed().as_micros() as u32;
        session
            .send_datagram(&DatagramFrame::Ping {
                seq,
                sent_at_us: sent_us,
            })
            .map_err(|e| e.to_string())?;

        let matched = timeout(Duration::from_secs(3), async {
            loop {
                match session.recv_datagram().await {
                    Ok(DatagramFrame::Pong {
                        seq: r_seq,
                        sent_at_us,
                    }) if r_seq == seq => {
                        let now_us = origin.elapsed().as_micros() as u32;
                        return Ok(u64::from(now_us.wrapping_sub(sent_at_us)));
                    }
                    Ok(_) => {}
                    Err(e) => return Err(e.to_string()),
                }
            }
        })
        .await
        .map_err(|_| format!("datagram ping seq={seq} timed out"))??;

        rtts_us.push(matched);
    }
    Ok(rtts_us)
}

fn print_rtt_summary(rtts_us: &[u64]) {
    if rtts_us.is_empty() {
        return;
    }
    let mut sorted = rtts_us.to_vec();
    sorted.sort_unstable();
    let p = |pct: usize| sorted[((sorted.len() - 1) * pct) / 100];
    println!(
        "Datagram RTT ({} probes): p50={:.2}ms | p95={:.2}ms | p99={:.2}ms | max={:.2}ms",
        sorted.len(),
        p(50) as f64 / 1000.0,
        p(95) as f64 / 1000.0,
        p(99) as f64 / 1000.0,
        *sorted.last().unwrap_or(&0) as f64 / 1000.0
    );
}

fn relay_identity_path(name: &str) -> Result<std::path::PathBuf, String> {
    let clean: String = name
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_'))
        .collect();
    if clean.is_empty() {
        return Err("invalid --name for relay identity".to_owned());
    }
    let dir = data_dir().join("relay-test");
    std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    Ok(dir.join(format!("{clean}.json")))
}

fn load_relay_identity(args: &[String]) -> Result<(String, NodeIdentity), String> {
    let name = parse_flag(args, "--name")
        .or_else(|| parse_flag(args, "--id"))
        .unwrap_or_else(default_device_id);
    let path = match parse_flag(args, "--identity") {
        Some(p) => std::path::PathBuf::from(p),
        None => relay_identity_path(&name)?,
    };
    let identity = NodeIdentity::load_or_create(&path, &name).map_err(|e| e.to_string())?;
    Ok((name, identity))
}

fn parse_relay_endpoint(args: &[String]) -> Result<RelayControlEndpoint, String> {
    let control_addr = parse_flag(args, "--control")
        .ok_or_else(|| "missing --control <host:port>".to_owned())?;
    let tls_sha256_pin = parse_flag(args, "--tls-pin")
        .ok_or_else(|| "missing --tls-pin <64-hex-sha256>".to_owned())?;
    let bearer_token = if let Some(tok) = parse_flag(args, "--token") {
        tok
    } else if let Some(path) = parse_flag(args, "--token-file") {
        std::fs::read_to_string(&path)
            .map_err(|e| format!("failed to read --token-file `{path}`: {e}"))?
            .trim()
            .to_owned()
    } else if let Ok(tok) = std::env::var("UNBEZEL_RELAY_TOKEN") {
        tok.trim().to_owned()
    } else {
        return Err(
            "missing relay token: pass --token <tok>, --token-file <path>, or set UNBEZEL_RELAY_TOKEN"
                .to_owned(),
        );
    };
    Ok(RelayControlEndpoint {
        control_addr,
        bearer_token,
        tls_sha256_pin,
    })
}

fn parse_peer_fingerprint(args: &[String]) -> Result<PeerFingerprint, String> {
    let hex = parse_flag(args, "--peer-fp")
        .ok_or_else(|| "missing --peer-fp <64-hex-fingerprint>".to_owned())?;
    let s = hex.trim();
    if s.len() != 64 {
        return Err("invalid --peer-fp (expected 64 hex characters)".to_owned());
    }
    let mut bytes = [0u8; 32];
    for (i, slot) in bytes.iter_mut().enumerate() {
        *slot = u8::from_str_radix(&s[2 * i..2 * i + 2], 16)
            .map_err(|_| "invalid hex in --peer-fp".to_owned())?;
    }
    Ok(PeerFingerprint(bytes))
}

fn cmd_relay_id(args: &[String]) -> Result<(), String> {
    let (name, identity) = load_relay_identity(args)?;
    let fp = identity.fingerprint();
    println!("=== Unbezel WAN Relay Identity ===");
    println!("  Name        : {name}");
    println!("  Fingerprint : {}", fp.full_hex());
    println!("  Short Code  : {}", fp.short_code());
    Ok(())
}

async fn cmd_relay_listen(args: &[String]) -> Result<(), String> {
    let endpoint = parse_relay_endpoint(args)?;
    let peer_fp = parse_peer_fingerprint(args)?;
    let wait_secs: u64 = parse_flag(args, "--wait-secs")
        .and_then(|v| v.parse().ok())
        .unwrap_or(120);
    let replace = args.iter().any(|a| a == "--replace");
    let (name, identity) = load_relay_identity(args)?;
    let local_fp = identity.fingerprint();
    let device = local_device_info(&name);

    let trust = TrustStore::pinned_only();
    trust.trust(peer_fp);
    let cfg = QuicConfig {
        heartbeat_interval: Duration::from_millis(500),
        idle_timeout: Duration::from_secs(15),
        ..QuicConfig::app_listener()
    };
    let node = QuicNode::bind(
        SocketAddr::from((Ipv4Addr::LOCALHOST, 0)),
        device,
        identity,
        trust,
        cfg,
    )
    .map_err(|e| e.to_string())?;

    println!("=== Unbezel WAN Relay Responder ===");
    println!("  Local Name  : {name}");
    println!("  Local FP    : {}", local_fp.full_hex());
    println!("  Peer FP     : {}", peer_fp.full_hex());
    println!("  Relay Ctrl  : {}", endpoint.control_addr);
    println!("Waiting up to {wait_secs}s for peer to rendezvous & bind...");

    let started = Instant::now();
    let (session, info) = node
        .resume_via_public_relay(
            &endpoint,
            peer_fp,
            Some(3600),
            replace,
            Duration::from_secs(wait_secs),
        )
        .await
        .map_err(|e| e.to_string())?;

    println!(
        "[+] Relay session established in {:.1}ms | circuit={}:{} side={} udp={} | rendezvous={:.1}ms bind={:.1}ms quic_rtt={:.2}ms",
        started.elapsed().as_secs_f64() * 1000.0,
        info.circuit.id,
        info.circuit.generation,
        info.side,
        info.udp_addr,
        info.rendezvous_rtt.as_secs_f64() * 1000.0,
        info.bind_rtt.as_secs_f64() * 1000.0,
        session.rtt().as_secs_f64() * 1000.0,
    );
    println!("Serving Ping/Pong datagrams and Bulk streams until peer disconnects...");

    let responder = session.spawn_responder();
    let _ = responder.await;
    println!("[-] Peer disconnected.");
    node.close("done");
    Ok(())
}

async fn cmd_relay_connect(args: &[String]) -> Result<(), String> {
    let endpoint = parse_relay_endpoint(args)?;
    let peer_fp = parse_peer_fingerprint(args)?;
    let wait_secs: u64 = parse_flag(args, "--wait-secs")
        .and_then(|v| v.parse().ok())
        .unwrap_or(60);
    let pings: u32 = parse_flag(args, "--pings")
        .and_then(|v| v.parse().ok())
        .unwrap_or(100);
    let bulk_mb: u64 = parse_flag(args, "--bulk-mb")
        .and_then(|v| v.parse().ok())
        .unwrap_or(0);
    let replace = args.iter().any(|a| a == "--replace");
    let (name, identity) = load_relay_identity(args)?;
    let local_fp = identity.fingerprint();
    let device = local_device_info(&name);

    let trust = TrustStore::pinned_only();
    trust.trust(peer_fp);
    let cfg = QuicConfig {
        heartbeat_interval: Duration::from_millis(500),
        idle_timeout: Duration::from_secs(15),
        ..QuicConfig::app_listener()
    };
    let node = QuicNode::bind(
        SocketAddr::from((Ipv4Addr::LOCALHOST, 0)),
        device,
        identity,
        trust,
        cfg,
    )
    .map_err(|e| e.to_string())?;

    println!("=== Unbezel WAN Relay Connector ===");
    println!("  Local Name  : {name}");
    println!("  Local FP    : {}", local_fp.full_hex());
    println!("  Peer FP     : {}", peer_fp.full_hex());
    println!("  Relay Ctrl  : {}", endpoint.control_addr);

    let started = Instant::now();
    let (session, info) = node
        .resume_via_public_relay(
            &endpoint,
            peer_fp,
            Some(3600),
            replace,
            Duration::from_secs(wait_secs),
        )
        .await
        .map_err(|e| e.to_string())?;

    println!(
        "[+] Connected to {} ({:?}) via {} in {:.1}ms | circuit={}:{} side={} | rendezvous={:.1}ms bind={:.1}ms quic_rtt={:.2}ms",
        session.remote_device().id,
        session.remote_device().platform,
        info.udp_addr,
        started.elapsed().as_secs_f64() * 1000.0,
        info.circuit.id,
        info.circuit.generation,
        info.side,
        info.rendezvous_rtt.as_secs_f64() * 1000.0,
        info.bind_rtt.as_secs_f64() * 1000.0,
        session.rtt().as_secs_f64() * 1000.0,
    );

    let bulk_handle = if bulk_mb > 0 {
        println!("Starting concurrent Lane-3 Bulk transfer ({bulk_mb} MiB) during WAN Datagram RTT probes...");
        let bulk_session = session.clone();
        let bytes = bulk_mb * 1024 * 1024;
        Some(tokio::spawn(async move {
            bulk_session.send_bulk_stream(1, bytes, 64 * 1024).await
        }))
    } else {
        None
    };

    let rtts = measure_datagram_rtts(&session, pings).await?;
    print_rtt_summary(&rtts);

    if let Some(handle) = bulk_handle {
        let stats = handle
            .await
            .map_err(|e| e.to_string())?
            .map_err(|e| e.to_string())?;
        let mbps = stats.mib_per_sec() * 8.388_608;
        println!(
            "Bulk transfer finished: {:.2} MiB in {:.2}s ({:.2} MiB/s / {:.1} Mbps)",
            stats.bytes_transferred as f64 / (1024.0 * 1024.0),
            stats.elapsed.as_secs_f64(),
            stats.mib_per_sec(),
            mbps
        );
    }

    session.close("wan relay test complete");
    node.close("done");
    Ok(())
}

fn parse_flag(args: &[String], flag: &str) -> Option<String> {
    args.windows(2)
        .find(|w| w[0] == flag)
        .map(|w| w[1].clone())
}

fn default_device_id() -> String {
    if cfg!(target_os = "macos") {
        "mac".to_owned()
    } else if cfg!(target_os = "windows") {
        "win".to_owned()
    } else {
        "linux".to_owned()
    }
}

fn local_device_info(id: &str) -> DeviceInfo {
    let platform = if cfg!(target_os = "macos") {
        Platform::MacOs
    } else if cfg!(target_os = "windows") {
        Platform::Windows
    } else {
        Platform::Linux
    };
    DeviceInfo::new(
        DeviceId::new(id),
        format!("unbezel-{id}"),
        platform,
        DeviceRole::Control,
        DisplaySpec::from_diagonal_inches(2560, 1440, 27.0, 1.5),
        DeviceCapabilities::desktop_full(),
    )
}
