mod ctl;
mod mcp;
mod net;
mod relay;

use std::io::{self, BufRead, Write};

use unbezel_core::{
    Alignment, DeskEngine, EngineConfig, EngineEffect, EngineInput, PlacedDevice, SpaceLayout,
};
use unbezel_proto::{
    ButtonState, ControlMessage, DeviceCapabilities, DeviceId, DeviceInfo, DeviceRole, DisplaySpec,
    Edge, FileEntry, KeyCode, KeyState, MouseButton, PayloadId, Platform, StreamKind, StreamRoute,
    encode_frame,
};

fn main() {
    unbezel_runtime::install_panic_hook("unbezel-cli");
    let args: Vec<String> = std::env::args().skip(1).collect();
    match args.first().map(String::as_str) {
        None | Some("help" | "-h" | "--help") => print_root_help(),
        Some("--version" | "-V") => println!("unbezel-cli {}", env!("CARGO_PKG_VERSION")),
        Some("demo") => run_demo(),
        Some("repl") => run_repl(),
        Some("net") => net::run_net_command(&args[1..]),
        Some("ctl") => ctl::run_ctl_command(&args[1..]),
        Some("mcp") => mcp::run_mcp_server(),
        Some("relay") => relay::run_relay_command(&args[1..]),
        Some(other) => {
            eprintln!("Unknown subcommand: {other}\n");
            print_root_help();
            std::process::exit(2);
        }
    }
}

fn print_root_help() {
    println!(
        "Unbezel CLI — 从一台设备，操作你的所有设备\n\n\
         Usage:\n\
         \x20 unbezel-cli <command> [options]\n\n\
         \x20 unbezel-cli --version\n\n\
         Commands:\n\
         \x20 ctl        控制本机正在运行的桌面端（设备列表/状态/截屏/键鼠/命令/文件）\n\
         \x20 mcp        以 stdio 启动标准 MCP Server（供 T3 Code / Claude / Cursor 等 AI 客户端调用）\n\
         \x20 net        局域网连通性诊断与传输测试（doctor / listen / discover / connect）\n\
         \x20 relay      运行零信任端到端加密 UDP Relay 与可选 RFC 5389 STUN 中继节点\n\
         \x20 demo       运行离线桌面空间状态机演示\n\
         \x20 repl       启动离线交互式状态机沙盒\n\n\
         Examples:\n\
         \x20 unbezel-cli net doctor\n\
         \x20 unbezel-cli ctl peers\n\
         \x20 unbezel-cli ctl exec --target win --cmd \"hostname\""
    );
}

fn default_win_mac_engine() -> DeskEngine {
    let win = DeviceInfo::new(
        DeviceId::new("win"),
        "Win Workstation (27\" 4K)",
        Platform::Windows,
        DeviceRole::Control,
        DisplaySpec::from_diagonal_inches(3840, 2160, 27.0, 1.5),
        DeviceCapabilities::desktop_full(),
    );
    let mac = DeviceInfo::new(
        DeviceId::new("mac"),
        "MacBook Pro (14.2\" Retina)",
        Platform::MacOs,
        DeviceRole::Control,
        DisplaySpec::from_diagonal_inches(3024, 1964, 14.2, 2.0),
        DeviceCapabilities::desktop_full(),
    );
    let phone = DeviceInfo::new(
        DeviceId::new("phone"),
        "Android (Pocket)",
        Platform::Android,
        DeviceRole::Pocket,
        DisplaySpec::from_diagonal_inches(1080, 2400, 6.4, 3.0),
        DeviceCapabilities::mobile_pocket(),
    );

    let mut layout = SpaceLayout::new();
    layout
        .add_device(PlacedDevice::new(win, 0.0, 0.0))
        .expect("add win");
    layout
        .place_relative(mac, &DeviceId::new("win"), Edge::Right, Alignment::End)
        .expect("place mac");
    layout
        .place_relative(
            phone,
            &DeviceId::new("win"),
            Edge::Bottom,
            Alignment::Center,
        )
        .expect("place phone");

    let mut engine = DeskEngine::new(DeviceId::new("win"), layout, EngineConfig::default())
        .expect("init engine");
    engine.handle(EngineInput::PeerConnected {
        device: DeviceId::new("mac"),
        now_ms: 0,
    });
    engine.handle(EngineInput::PeerConnected {
        device: DeviceId::new("phone"),
        now_ms: 0,
    });
    engine
}

fn run_demo() {
    let mut engine = default_win_mac_engine();
    println!("=== unbezel M0 Desk Space State Machine Demo ===");
    print_layout(&engine);
    demo_crossing(&mut engine);
    demo_keymap_and_disconnect(&mut engine);
    demo_payloads_and_streams(&mut engine);
}

fn demo_crossing(engine: &mut DeskEngine) {
    println!("\n[1] 物理尺寸拼接与边缘防误触（120ms 阻力 + 顶部错位拦截）");
    let e = engine.handle(EngineInput::LocalPointerMove {
        x_px: 3839.0,
        y_px: 120.0,
        dx_px: 200.0,
        dy_px: 0.0,
        now_ms: 100,
    });
    println!(
        "  Win 右上角 (y=120px, 高于 14\" Mac 屏幕顶边) 推边 -> focus={} (effects={})",
        engine.focus().active_device,
        e.len()
    );

    let e = engine.handle(EngineInput::LocalPointerMove {
        x_px: 3839.0,
        y_px: 1800.0,
        dx_px: 6.0,
        dy_px: 0.0,
        now_ms: 120,
    });
    println!(
        "  Win 右下物理重合区轻触边缘 (t=120ms) -> focus={} (阻力拦住 Aero Snap, effects={})",
        engine.focus().active_device,
        e.len()
    );

    let e = engine.handle(EngineInput::LocalPointerMove {
        x_px: 3839.0,
        y_px: 1800.0,
        dx_px: 6.0,
        dy_px: 0.0,
        now_ms: 250,
    });
    println!(
        "  持续顶边达到 120ms (t=250ms) -> focus={} cursor=({:.1}, {:.1})px",
        engine.focus().active_device,
        engine.cursor_px().0,
        engine.cursor_px().1
    );
    print_effects(&e);
}

fn demo_keymap_and_disconnect(engine: &mut DeskEngine) {
    println!("\n[2] Win <-> Mac 智能键位翻译（Finder 映射 Cmd，Ghostty 终端保留原生 Ctrl）");
    engine.handle(EngineInput::SetForegroundApp {
        device: DeviceId::new("mac"),
        app_name: Some("Finder".to_owned()),
    });
    let e = engine.handle(EngineInput::LocalKey {
        code: KeyCode::ControlLeft,
        state: KeyState::Down,
        now_ms: 260,
    });
    print_effects(&e);
    engine.handle(EngineInput::LocalKey {
        code: KeyCode::ControlLeft,
        state: KeyState::Up,
        now_ms: 270,
    });

    engine.handle(EngineInput::SetForegroundApp {
        device: DeviceId::new("mac"),
        app_name: Some("Ghostty".to_owned()),
    });
    let e = engine.handle(EngineInput::LocalKey {
        code: KeyCode::ControlLeft,
        state: KeyState::Down,
        now_ms: 280,
    });
    print_effects(&e);

    println!("\n[3] 断连 / 心跳超时防卡键兜底（按住键和鼠标时模拟网线拔掉）");
    engine.handle(EngineInput::LocalKey {
        code: KeyCode::KeyC,
        state: KeyState::Down,
        now_ms: 290,
    });
    engine.handle(EngineInput::LocalMouseButton {
        button: MouseButton::Left,
        state: ButtonState::Down,
    });
    let e = engine.handle(EngineInput::Tick { now_ms: 650 });
    println!(
        "  t=650ms 心跳超时 -> focus={} held_keys={} held_buttons={}",
        engine.focus().active_device,
        engine.remote_held_keys().len(),
        engine.remote_held_buttons().len()
    );
    print_effects(&e);
}

fn demo_payloads_and_streams(engine: &mut DeskEngine) {
    println!("\n[4] 惰性剪贴板 + 边缘空间中转架 + QUIC 信道分级");
    let copy = engine.handle(EngineInput::LocalClipboardChanged {
        mime_types: vec!["image/png".to_owned()],
        total_bytes: 18 * 1024 * 1024,
    });
    print_effects(&copy);
    let paste = engine.handle(EngineInput::RequestClipboardPaste {
        requester: DeviceId::new("mac"),
        mime_type: "image/png".to_owned(),
    });
    print_effects(&paste);

    let drop = engine.handle(EngineInput::EdgeShelfDrop {
        edge: Edge::Right,
        entries: vec![FileEntry {
            relative_path: "demo_export.mp4".to_owned(),
            size_bytes: 1_500_000_000,
            is_dir: false,
        }],
        now_ms: 700,
    });
    print_effects(&drop);

    let route = StreamRoute {
        id: 1,
        kind: StreamKind::Audio,
        source: DeviceId::new("mac"),
        target: DeviceId::new("win"),
        active: true,
    };
    let wire_bytes = encode_frame(&ControlMessage::StreamRouteUpdate(route.clone()))
        .expect("encode stream route");
    println!(
        "  音频汇流路由 mac -> win: channel={:?}, postcard frame={} bytes",
        route.kind.channel_class(),
        wire_bytes.len()
    );
}

fn run_repl() {
    let mut engine = default_win_mac_engine();
    let mut now_ms: u64 = 100;

    println!("unbezel M0 interactive sandbox (type `help` for commands, `quit` to exit)");
    print_status(&engine, now_ms);

    let stdin = io::stdin();
    let mut stdout = io::stdout();

    loop {
        print!("\nunbezel[{now_ms}ms]> ");
        let _ = stdout.flush();

        let mut line = String::new();
        if stdin.lock().read_line(&mut line).unwrap_or(0) == 0 {
            break;
        }
        let parts: Vec<&str> = line.split_whitespace().collect();
        if parts.is_empty() {
            continue;
        }
        if matches!(parts[0], "quit" | "exit") {
            break;
        }
        if let Some(effects) = exec_repl_command(&mut engine, &mut now_ms, &parts) {
            print_effects(&effects);
            print_status(&engine, now_ms);
        }
    }
}

fn exec_repl_command(
    engine: &mut DeskEngine,
    now_ms: &mut u64,
    parts: &[&str],
) -> Option<Vec<EngineEffect>> {
    match parts[0] {
        "help" => {
            print_repl_help();
            None
        }
        "status" => {
            print_status(engine, *now_ms);
            None
        }
        _ => parse_repl_input(now_ms, parts).map(|input| engine.handle(input)),
    }
}

fn parse_repl_input(now_ms: &mut u64, parts: &[&str]) -> Option<EngineInput> {
    let input = match parts[0] {
        "move" if parts.len() >= 5 => {
            *now_ms += parts.get(5).and_then(|s| s.parse().ok()).unwrap_or(20);
            EngineInput::LocalPointerMove {
                x_px: parse_f32(parts[1]),
                y_px: parse_f32(parts[2]),
                dx_px: parse_f32(parts[3]),
                dy_px: parse_f32(parts[4]),
                now_ms: *now_ms,
            }
        }
        "delta" if parts.len() >= 3 => {
            *now_ms += parts.get(3).and_then(|s| s.parse().ok()).unwrap_or(20);
            EngineInput::RemotePointerDelta {
                dx_px: parse_f32(parts[1]),
                dy_px: parse_f32(parts[2]),
                now_ms: *now_ms,
            }
        }
        "key" if parts.len() >= 3 => {
            let Some(code) = parse_key(parts[1]) else {
                println!("unknown key: {}", parts[1]);
                return None;
            };
            let state = if parts[2].eq_ignore_ascii_case("up") {
                KeyState::Up
            } else {
                KeyState::Down
            };
            *now_ms += 10;
            EngineInput::LocalKey {
                code,
                state,
                now_ms: *now_ms,
            }
        }
        "app" if parts.len() >= 3 => EngineInput::SetForegroundApp {
            device: DeviceId::new(parts[1]),
            app_name: Some(parts[2].to_owned()),
        },
        "fullscreen" if parts.len() >= 3 => EngineInput::SetFullscreen {
            device: DeviceId::new(parts[1]),
            fullscreen: parts[2].eq_ignore_ascii_case("on"),
        },
        "focus" if parts.len() >= 2 => {
            *now_ms += 10;
            EngineInput::FocusDevice {
                target: DeviceId::new(parts[1]),
                now_ms: *now_ms,
            }
        }
        "escape" => {
            *now_ms += 10;
            EngineInput::EmergencyEscape { now_ms: *now_ms }
        }
        "tick" if parts.len() >= 2 => {
            *now_ms += parts[1].parse::<u64>().unwrap_or(100);
            EngineInput::Tick { now_ms: *now_ms }
        }
        "hb" if parts.len() >= 2 => EngineInput::HeartbeatReceived {
            device: DeviceId::new(parts[1]),
            now_ms: *now_ms,
        },
        "disconnect" if parts.len() >= 2 => EngineInput::PeerDisconnected {
            device: DeviceId::new(parts[1]),
            now_ms: *now_ms,
        },
        "copy" if parts.len() >= 3 => EngineInput::LocalClipboardChanged {
            mime_types: vec![parts[1].to_owned()],
            total_bytes: parts[2].parse().unwrap_or(1024),
        },
        "paste" if parts.len() >= 3 => EngineInput::RequestClipboardPaste {
            requester: DeviceId::new(parts[1]),
            mime_type: parts[2].to_owned(),
        },
        "drop" if parts.len() >= 3 => EngineInput::EdgeShelfDrop {
            edge: Edge::Right,
            entries: vec![FileEntry {
                relative_path: parts[1].to_owned(),
                size_bytes: parts[2].parse().unwrap_or(4096),
                is_dir: false,
            }],
            now_ms: *now_ms,
        },
        "take" if parts.len() >= 3 => EngineInput::ShelfTake {
            payload_id: PayloadId(parts[1].parse().unwrap_or(0)),
            target: DeviceId::new(parts[2]),
        },
        _ => {
            println!("Invalid command. Type `help`.");
            return None;
        }
    };
    Some(input)
}

fn print_repl_help() {
    println!(
        "Commands:\n\
         \x20 status                         Show layout, focus, cursor, held keys\n\
         \x20 move <x> <y> <dx> <dy> [dt]    Move local pointer (advances clock by dt ms, default 20)\n\
         \x20 delta <dx> <dy> [dt]           Move remote pointer delta\n\
         \x20 key <ctrl|alt|shift|esc|a|c> <down|up>\n\
         \x20 app <win|mac> <name>           Set foreground app name\n\
         \x20 fullscreen <win|mac> <on|off>  Toggle fullscreen edge lock\n\
         \x20 focus <win|mac>                Explicit focus switch\n\
         \x20 escape                         Trigger emergency local recovery\n\
         \x20 tick <dt_ms>                   Advance clock and check heartbeat timeout\n\
         \x20 hb <mac>                       Receive heartbeat from peer\n\
         \x20 disconnect <mac>               Simulate peer disconnect\n\
         \x20 copy <mime> <bytes>            Publish lazy local clipboard offer\n\
         \x20 paste <mac|win> <mime>         Request lazy clipboard fetch\n\
         \x20 drop <filename> <bytes>        Park file on right-edge Spatial Shelf\n\
         \x20 take <payload_id> <mac|win>    Take item from Spatial Shelf"
    );
}

fn print_layout(engine: &DeskEngine) {
    println!("Desk Layout (physical millimeters):");
    for dev in engine.layout().devices() {
        println!(
            "  - {:<5} [{:?}/{:?}] {}x{}px | ({:.1}, {:.1})..({:.1}, {:.1}) mm",
            dev.info.id,
            dev.info.platform,
            dev.info.role,
            dev.info.display.pixel_width,
            dev.info.display.pixel_height,
            dev.left_mm(),
            dev.top_mm(),
            dev.right_mm(),
            dev.bottom_mm()
        );
    }
}

fn print_status(engine: &DeskEngine, now_ms: u64) {
    let focus = engine.focus();
    let (cx, cy) = engine.cursor_px();
    println!(
        "State @ {now_ms}ms | focus={} (gen={}, reason={:?}, app={:?}) | cursor=({cx:.1}, {cy:.1})px | held_keys={:?} | shelf={}",
        focus.active_device,
        focus.generation,
        focus.reason,
        focus.foreground_app,
        engine.remote_held_keys(),
        engine.shelf().items().len()
    );
}

fn print_effects(effects: &[EngineEffect]) {
    if effects.is_empty() {
        println!("  -> (no effects)");
        return;
    }
    for effect in effects {
        println!("  -> {effect:?}");
    }
}

fn parse_f32(s: &str) -> f32 {
    s.parse().unwrap_or(0.0)
}

fn parse_key(s: &str) -> Option<KeyCode> {
    match s.to_ascii_lowercase().as_str() {
        "ctrl" => Some(KeyCode::ControlLeft),
        "meta" | "cmd" | "win" => Some(KeyCode::MetaLeft),
        "alt" => Some(KeyCode::AltLeft),
        "shift" => Some(KeyCode::ShiftLeft),
        "esc" | "escape" => Some(KeyCode::Escape),
        "bs" | "backspace" => Some(KeyCode::Backspace),
        "a" => Some(KeyCode::KeyA),
        "c" => Some(KeyCode::KeyC),
        "v" => Some(KeyCode::KeyV),
        _ => None,
    }
}
