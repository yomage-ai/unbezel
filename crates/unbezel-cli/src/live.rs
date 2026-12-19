use std::{
    net::{Ipv4Addr, SocketAddr},
    path::PathBuf,
    sync::Arc,
    time::Duration,
};

use tokio::time::timeout;
use unbezel_platform::{MockPlatform, query_primary_display, start_native_platform};
use unbezel_proto::{
    DeviceCapabilities, DeviceId, DeviceInfo, DeviceRole, Edge, PermissionPolicy, Platform,
};
use unbezel_runtime::{
    DaemonControlState, LivePeerRuntime, RuntimeConfig, RuntimeNotification, UnbezelLogStore,
    default_control_path, default_log_file_path, split_platform_bundle, start_ipc_server,
};
use unbezel_transport::{
    DiscoveryEvent, DiscoveryService, NodeIdentity, PeerSession, QuicConfig, QuicNode, TrustStore,
    default_identity_path,
};

pub(crate) fn run_live_command(args: &[String]) {
    if args
        .iter()
        .any(|a| matches!(a.as_str(), "-h" | "--help" | "help"))
    {
        print_run_help();
        return;
    }

    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .expect("build tokio runtime");

    if let Err(err) = rt.block_on(exec_live(args)) {
        eprintln!("live session error: {err}");
        std::process::exit(1);
    }
}

fn print_run_help() {
    println!(
        "Usage: unbezel-cli run [options]\n\n\
         Options:\n\
         \x20 --mode <listen|connect>   运行模式（默认 listen）\n\
         \x20 --target <auto|ip:port>   connect 模式的目标设备（默认 auto 局域网发现）\n\
         \x20 --id <name>               本机设备名称（默认按系统自动生成）\n\
         \x20 --side <left|right|top|bottom>  对端屏幕相对本机的默认方向（默认 right）\n\
         \x20 --port <n>                监听端口（默认 0 自动分配）\n\
         \x20 --inbox <dir>             接收文件保存目录（默认 ~/Downloads/Unbezel）\n\
         \x20 --allow-agent             允许远端截屏、输入与授权目录读文件（默认关闭）\n\
         \x20 --allow-command-exec      允许远端执行原生 Shell 命令（默认关闭）\n\
         \x20 --allow-file-write        允许远端写入授权目录文件（默认关闭）\n\
         \x20 --allow-file-root <dir>   授权读写目录白名单\n\
         \x20 --headless                跳过本机原生键鼠捕获（适合纯控制端 / CI）\n\
         \x20 --once                    单次会话结束后退出，不自动等待重连"
    );
}

#[allow(clippy::too_many_lines)]
async fn exec_live(args: &[String]) -> Result<(), String> {
    let mode = parse_flag(args, "--mode").unwrap_or_else(|| "listen".to_owned());
    let id = parse_flag(args, "--id").unwrap_or_else(default_id);
    let side = parse_edge(parse_flag(args, "--side").as_deref().unwrap_or("right"));
    let port: u16 = parse_flag(args, "--port")
        .and_then(|v| v.parse().ok())
        .unwrap_or(0);
    let ctl_port: u16 = parse_flag(args, "--ctl-port")
        .and_then(|v| v.parse().ok())
        .unwrap_or(0);
    let allow_agent = has_flag(args, "--allow-agent");
    let allow_command_exec = has_flag(args, "--allow-command-exec");
    let allow_file_write = has_flag(args, "--allow-file-write");
    let allowed_file_root = parse_flag(args, "--allow-file-root");
    let headless = has_flag(args, "--headless");
    let once = has_flag(args, "--once");
    let inbox = parse_flag(args, "--inbox").map_or_else(default_cli_inbox_dir, PathBuf::from);

    // Pre-flight native platform initialization BEFORE connecting/listening so permission errors
    // fail fast and OS hooks persist seamlessly across peer reconnects.
    // `--headless` uses MockPlatform locally so AI/CI controllers can drive remote peers without OS hook permissions.
    let platform = if headless {
        let (_mock, bundle) = MockPlatform::create();
        bundle
    } else {
        start_native_platform().map_err(|e| e.to_string())?
    };
    let (services, mut plat_rx) = split_platform_bundle(platform)?;

    let display = query_primary_display();
    let local_device = DeviceInfo::new(
        DeviceId::new(id.as_str()),
        format!("unbezel-{id}"),
        current_platform(),
        DeviceRole::Control,
        display,
        DeviceCapabilities::desktop_full(),
    );
    let identity = NodeIdentity::load_or_generate(&default_identity_path(), &id)
        .or_else(|_| NodeIdentity::generate(&id))
        .map_err(|e| e.to_string())?;
    let fp = identity.fingerprint();
    let mut perm_policy = PermissionPolicy::from_allow_agent(allow_agent);
    perm_policy.command_exec = allow_command_exec;
    perm_policy.file_write = allow_file_write;
    if let Some(root) = allowed_file_root {
        perm_policy.allowed_file_roots.push(root);
    }
    let node = QuicNode::bind(
        SocketAddr::from((Ipv4Addr::UNSPECIFIED, port)),
        local_device.clone(),
        identity,
        TrustStore::allow_pairing_tofu(),
        QuicConfig::default(),
    )
    .map_err(|e| e.to_string())?;

    let daemon_state = Arc::new(DaemonControlState::new(
        local_device.clone(),
        allow_agent || allow_command_exec || allow_file_write,
        Some(services.clone()),
    ));
    *daemon_state.local_fingerprint.write().await = fp.short_code();
    *daemon_state.permission_policy.write().await = perm_policy.clone();
    *daemon_state.inbox_dir.write().await = inbox.clone();
    *daemon_state.log_store.write().await =
        Arc::new(UnbezelLogStore::with_file(default_log_file_path()));
    let ipc_guard = start_ipc_server(Arc::clone(&daemon_state), ctl_port, default_control_path())
        .await?;

    print_banner(&local_device, fp, side, &inbox, ipc_guard.info.port, allow_agent);

    let bound_port = node.local_addr().map_err(|e| e.to_string())?.port();
    let lan_ip = unbezel_transport::discovery::detect_local_lan_ipv4()
        .unwrap_or(Ipv4Addr::LOCALHOST);
    let mut discovery = DiscoveryService::new().ok();
    if mode == "listen"
        && let Some(ref mut d) = discovery
        && let Err(e) = d.advertise(&local_device, fp, bound_port)
    {
        eprintln!("[warn] mDNS advertise failed ({e}); direct IP connect still works.");
    }

    let mut reconnect_backoff_ms = 200u64;
    let max_reconnect_backoff_ms = 10_000u64;

    loop {
        let session = if mode == "listen" {
            println!("Listening on {lan_ip}:{bound_port} (mDNS active). Waiting for peer...");
            tokio::select! {
                _ = tokio::signal::ctrl_c() => {
                    println!("\nShutting down cleanly...");
                    break;
                }
                accepted = node.accept() => {
                    match accepted.map_err(|e| e.to_string())? {
                        Some(s) => s,
                        None => break,
                    }
                }
            }
        } else {
            let connect_res = tokio::select! {
                _ = tokio::signal::ctrl_c() => {
                    println!("\nShutting down cleanly...");
                    break;
                }
                res = connect_to_peer(&node, &id, args) => res,
            };
            match connect_res {
                Ok(s) => {
                    reconnect_backoff_ms = 200;
                    s
                }
                Err(err) => {
                    if once {
                        return Err(err);
                    }
                    eprintln!(
                        "[warn] connect failed ({err}); retrying in {reconnect_backoff_ms}ms..."
                    );
                    let wait = Duration::from_millis(reconnect_backoff_ms);
                    reconnect_backoff_ms = (reconnect_backoff_ms * 2).min(max_reconnect_backoff_ms);
                    tokio::select! {
                        _ = tokio::signal::ctrl_c() => {
                            println!("\nShutting down cleanly...");
                            break;
                        }
                        () = tokio::time::sleep(wait) => continue,
                    }
                }
            }
        };

        // Drain stale idle OS events collected before peer connected.
        while plat_rx.try_recv().is_ok() {}

        println!(
            "[+] Linked with {} ({:?}) fp={} | RTT={:.2}ms",
            session.remote_device().id,
            session.remote_device().platform,
            session.remote_fingerprint(),
            session.rtt().as_secs_f64() * 1000.0
        );

        let mut runtime_cfg = RuntimeConfig::new(side, inbox.clone());
        runtime_cfg.allow_agent = allow_agent || allow_command_exec || allow_file_write;
        runtime_cfg.permission_policy = daemon_state.permission_policy.read().await.clone();
        runtime_cfg.local_fingerprint = fp.short_code();

        let mut handle = LivePeerRuntime::spawn_reusable(
            local_device.clone(),
            session,
            services.clone(),
            plat_rx,
            runtime_cfg,
        )?;
        *daemon_state.active_peer.write().await = Some(handle.control());

        println!("Live KVM + Lazy Clipboard + Spatial Shelf active. Press Ctrl+C to quit.");
        let mut user_exit = false;
        loop {
            tokio::select! {
                _ = tokio::signal::ctrl_c() => {
                    println!("\nShutting down cleanly...");
                    user_exit = true;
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

        *daemon_state.active_peer.write().await = None;
        plat_rx = handle.shutdown_reusable().await?;

        if user_exit || once {
            break;
        }
        if mode == "listen" {
            println!("[*] Peer disconnected; staying active and waiting for next connection...");
        } else {
            println!(
                "[*] Peer disconnected; reconnecting in {reconnect_backoff_ms}ms (Ctrl+C to quit)..."
            );
            let wait = Duration::from_millis(reconnect_backoff_ms);
            reconnect_backoff_ms = (reconnect_backoff_ms * 2).min(max_reconnect_backoff_ms);
            tokio::select! {
                _ = tokio::signal::ctrl_c() => {
                    println!("\nShutting down cleanly...");
                    break;
                }
                () = tokio::time::sleep(wait) => {}
            }
        }
    }

    ipc_guard.shutdown();
    node.close("user exit");
    if let Some(d) = discovery {
        d.shutdown();
    }
    Ok(())
}

async fn connect_to_peer(
    node: &QuicNode,
    id: &str,
    args: &[String],
) -> Result<PeerSession, String> {
    let target_arg = parse_flag(args, "--target").unwrap_or_else(|| "auto".to_owned());
    let addrs = if target_arg == "auto" {
        discover_first(id).await?
    } else {
        vec![
            target_arg
                .parse::<SocketAddr>()
                .map_err(|e| format!("invalid target `{target_arg}`: {e}"))?,
        ]
    };
    if addrs.len() > 1 {
        println!(
            "Connecting to peer via Happy Eyeballs ({} candidates, primary={})...",
            addrs.len(),
            addrs[0]
        );
    } else {
        println!("Connecting to peer at {}...", addrs[0]);
    }
    timeout(Duration::from_secs(5), node.connect_best(&addrs))
        .await
        .map_err(|_| "connect timed out after 5s".to_owned())?
        .map_err(|e| e.to_string())
}

fn print_banner(
    local_device: &DeviceInfo,
    fp: unbezel_transport::PeerFingerprint,
    side: Edge,
    inbox: &std::path::Path,
    ctl_port: u16,
    allow_agent: bool,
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
    println!(
        "  Control IPC  : 127.0.0.1:{ctl_port} | Remote Agent: {}",
        if allow_agent { "ENABLED (--allow-agent)" } else { "disabled" }
    );
    println!("  Emergency Esc: Ctrl+Alt+Shift+Backspace or double-tap Esc");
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
        RuntimeNotification::MobileTable(_) => {}
        RuntimeNotification::Warning(w) => eprintln!("[warn] {w}"),
        RuntimeNotification::Disconnected(reason) => println!("[disconnected] {reason}"),
    }
}

async fn discover_first(local_id: &str) -> Result<Vec<SocketAddr>, String> {
    let service = DiscoveryService::new().map_err(|e| e.to_string())?;
    let mut rx = service
        .browse(DeviceId::new(local_id))
        .map_err(|e| e.to_string())?;
    let found = timeout(Duration::from_secs(5), async {
        while let Some(ev) = rx.recv().await {
            if let DiscoveryEvent::PeerFound(peer) = ev {
                let mut ipv4s: Vec<SocketAddr> = Vec::new();
                for addr in peer.addrs {
                    if addr.is_ipv4() && !ipv4s.contains(&addr) {
                        ipv4s.push(addr);
                    }
                }
                if !ipv4s.is_empty() {
                    return Some(ipv4s);
                }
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

fn has_flag(args: &[String], flag: &str) -> bool {
    args.iter().any(|a| a == flag)
}

fn parse_edge(raw: &str) -> Edge {
    match raw.to_ascii_lowercase().as_str() {
        "left" => Edge::Left,
        "top" => Edge::Top,
        "bottom" => Edge::Bottom,
        _ => Edge::Right,
    }
}

fn default_cli_inbox_dir() -> PathBuf {
    if let Some(home) = std::env::var_os("HOME").or_else(|| std::env::var_os("USERPROFILE")) {
        return PathBuf::from(home).join("Downloads").join("Unbezel");
    }
    std::env::temp_dir().join("unbezel-shelf-inbox")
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
