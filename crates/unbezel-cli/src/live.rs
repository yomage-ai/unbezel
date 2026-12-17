use std::{
    net::{Ipv4Addr, SocketAddr},
    path::PathBuf,
    time::Duration,
};

use tokio::time::timeout;
use unbezel_platform::{query_primary_display, start_native_platform};
use unbezel_proto::{
    DeviceCapabilities, DeviceId, DeviceInfo, DeviceRole, Edge, Platform,
};
use unbezel_runtime::{LivePeerRuntime, RuntimeConfig, RuntimeNotification};
use unbezel_transport::{
    DiscoveryEvent, DiscoveryService, NodeIdentity, QuicConfig, QuicNode, TrustStore,
};

pub(crate) fn run_live_command(args: &[String]) {
    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .expect("build tokio runtime");

    if let Err(err) = rt.block_on(exec_live(args)) {
        eprintln!("live session error: {err}");
        std::process::exit(1);
    }
}

async fn exec_live(args: &[String]) -> Result<(), String> {
    let mode = parse_flag(args, "--mode").unwrap_or_else(|| "listen".to_owned());
    let id = parse_flag(args, "--id").unwrap_or_else(default_id);
    let side = parse_edge(parse_flag(args, "--side").as_deref().unwrap_or("right"));
    let port: u16 = parse_flag(args, "--port")
        .and_then(|v| v.parse().ok())
        .unwrap_or(0);
    let inbox = parse_flag(args, "--inbox").map_or_else(
        || std::env::temp_dir().join("unbezel-shelf-inbox"),
        PathBuf::from,
    );

    let display = query_primary_display();
    let local_device = DeviceInfo::new(
        DeviceId::new(id.as_str()),
        format!("unbezel-{id}"),
        current_platform(),
        DeviceRole::Control,
        display,
        DeviceCapabilities::desktop_full(),
    );
    let identity = NodeIdentity::generate(&id).map_err(|e| e.to_string())?;
    let fp = identity.fingerprint();
    let node = QuicNode::bind(
        SocketAddr::from((Ipv4Addr::UNSPECIFIED, port)),
        local_device.clone(),
        identity,
        TrustStore::allow_pairing_tofu(),
        QuicConfig::default(),
    )
    .map_err(|e| e.to_string())?;

    print_banner(&local_device, fp, side, &inbox);

    let (session, discovery) =
        establish_live_session(&node, &local_device, fp, &mode, &id, args).await?;

    println!(
        "[+] Linked with {} ({:?}) fp={} | RTT={:.2}ms",
        session.remote_device().id,
        session.remote_device().platform,
        session.remote_fingerprint(),
        session.rtt().as_secs_f64() * 1000.0
    );

    let platform = start_native_platform().map_err(|e| e.to_string())?;
    let mut handle = LivePeerRuntime::spawn(
        local_device,
        session,
        platform,
        RuntimeConfig::new(side, inbox),
    )?;

    println!("Live KVM + Lazy Clipboard + Spatial Shelf active. Press Ctrl+C to quit.");
    loop {
        tokio::select! {
            _ = tokio::signal::ctrl_c() => {
                println!("\nShutting down cleanly...");
                break;
            }
            Some(note) = handle.notifications.recv() => {
                print_notification(&note);
                if matches!(note, RuntimeNotification::Disconnected(_)) {
                    break;
                }
            }
        }
    }

    handle.shutdown().await;
    node.close("user exit");
    if let Some(d) = discovery {
        d.shutdown();
    }
    Ok(())
}

fn print_banner(
    local_device: &DeviceInfo,
    fp: unbezel_transport::PeerFingerprint,
    side: Edge,
    inbox: &std::path::Path,
) {
    let display = local_device.display;
    println!("=== unbezel M2+M3 Live Desk Space ===");
    println!(
        "  Local Device : {} ({:?}) {}x{}px ({:.0}x{:.0}mm)",
        local_device.id,
        local_device.platform,
        display.pixel_width,
        display.pixel_height,
        display.physical_width_mm,
        display.physical_height_mm
    );
    println!("  Fingerprint  : {fp}");
    println!("  Peer Side    : {side:?} | Shelf Inbox: {}", inbox.display());
    println!("  Emergency Esc: Ctrl+Alt+Shift+Backspace or double-tap Esc");
}

async fn establish_live_session(
    node: &QuicNode,
    local_device: &DeviceInfo,
    fp: unbezel_transport::PeerFingerprint,
    mode: &str,
    id: &str,
    args: &[String],
) -> Result<(unbezel_transport::PeerSession, Option<DiscoveryService>), String> {
    let bound_port = node.local_addr().map_err(|e| e.to_string())?.port();
    let lan_ip = unbezel_transport::discovery::detect_local_lan_ipv4()
        .unwrap_or(Ipv4Addr::LOCALHOST);
    let mut discovery = DiscoveryService::new().ok();

    let session = if mode == "listen" {
        if let Some(ref mut d) = discovery {
            let _ = d.advertise(local_device, fp, bound_port);
        }
        println!("Listening on {lan_ip}:{bound_port} (mDNS active). Waiting for peer...");
        node.accept()
            .await
            .map_err(|e| e.to_string())?
            .ok_or_else(|| "endpoint closed before peer connected".to_owned())?
    } else {
        let target_arg = parse_flag(args, "--target").unwrap_or_else(|| "auto".to_owned());
        let addr = if target_arg == "auto" {
            discover_first(id).await?
        } else {
            target_arg
                .parse::<SocketAddr>()
                .map_err(|e| format!("invalid target `{target_arg}`: {e}"))?
        };
        println!("Connecting to peer at {addr}...");
        timeout(Duration::from_secs(5), node.connect(addr))
            .await
            .map_err(|_| "connect timed out after 5s".to_owned())?
            .map_err(|e| e.to_string())?
    };

    Ok((session, discovery))
}

fn print_notification(note: &RuntimeNotification) {
    match note {
        RuntimeNotification::FocusChanged(state) => {
            println!(
                "[focus] active={} (reason={:?}, app={:?})",
                state.active_device, state.reason, state.foreground_app
            );
        }
        RuntimeNotification::ClipboardOfferReceived(offer) => {
            println!(
                "[clipboard] lazy offer #{} from {} ({} bytes, not fetched until paste)",
                offer.id.0, offer.source, offer.total_bytes
            );
        }
        RuntimeNotification::ClipboardMaterialized {
            offer_id,
            mime_type,
            bytes_len,
            blake3_hex,
            elapsed,
        } => {
            println!(
                "[clipboard] materialized #{} ({mime_type}, {bytes_len} B in {:.1}ms, blake3={}..)",
                offer_id.0,
                elapsed.as_secs_f64() * 1000.0,
                &blake3_hex[..12]
            );
        }
        RuntimeNotification::ShelfParked(item) => {
            println!(
                "[shelf] parked #{} from {} ({} bytes on {:?} edge)",
                item.offer.id.0, item.offer.source, item.offer.total_bytes, item.origin_edge
            );
        }
        RuntimeNotification::ShelfFileReceived {
            relative_path,
            saved_path,
            bytes_transferred,
            blake3_hex,
            elapsed,
            ..
        } => {
            println!(
                "[shelf] landed `{relative_path}` -> {} ({bytes_transferred} B in {:.1}ms, blake3={}..)",
                saved_path.display(),
                elapsed.as_secs_f64() * 1000.0,
                &blake3_hex[..12]
            );
        }
        RuntimeNotification::Warning(w) => eprintln!("[warn] {w}"),
        RuntimeNotification::Disconnected(reason) => println!("[disconnected] {reason}"),
    }
}

async fn discover_first(local_id: &str) -> Result<SocketAddr, String> {
    let service = DiscoveryService::new().map_err(|e| e.to_string())?;
    let mut rx = service
        .browse(DeviceId::new(local_id))
        .map_err(|e| e.to_string())?;
    let found = timeout(Duration::from_secs(5), async {
        while let Some(ev) = rx.recv().await {
            if let DiscoveryEvent::PeerFound(peer) = ev
                && let Some(&addr) = peer.addrs.first()
            {
                return Some(addr);
            }
        }
        None
    })
    .await
    .ok()
    .flatten();
    service.shutdown();
    found.ok_or_else(|| "no peer discovered on LAN within 5s".to_owned())
}

fn parse_flag(args: &[String], flag: &str) -> Option<String> {
    args.windows(2)
        .find(|w| w[0] == flag)
        .map(|w| w[1].clone())
}

fn parse_edge(raw: &str) -> Edge {
    match raw.to_ascii_lowercase().as_str() {
        "left" => Edge::Left,
        "top" => Edge::Top,
        "bottom" => Edge::Bottom,
        _ => Edge::Right,
    }
}

fn default_id() -> String {
    if cfg!(target_os = "macos") {
        "mac".to_owned()
    } else if cfg!(target_os = "windows") {
        "win".to_owned()
    } else {
        "linux".to_owned()
    }
}

const fn current_platform() -> Platform {
    if cfg!(target_os = "macos") {
        Platform::MacOs
    } else if cfg!(target_os = "windows") {
        Platform::Windows
    } else {
        Platform::Linux
    }
}
