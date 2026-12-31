//! Scriptable CLI control client (`unbezel-cli ctl ...`) talking to the running desktop app.

use std::path::PathBuf;

use base64::{Engine as _, engine::general_purpose::STANDARD as BASE64};
use unbezel_proto::{
    AgentAction, AgentKeyboardAction, AgentPointerAction, AgentUiAction, CallerIdentity,
    CallerKind, DeviceGlobalAction, DeviceNotification, KeyCode, MouseButton, NotificationKind,
    OverwritePolicy, PermissionPolicy, ScreenRegion, UiScrollDirection,
};

use unbezel_runtime::{IpcCommand, call_daemon, call_daemon_as, ipc::TaskOperation};

fn cli_caller(args: &[String]) -> CallerIdentity {
    let id = parse_flag(args, "--caller-id").unwrap_or_else(|| "cli".to_owned());
    CallerIdentity {
        caller_id: id,
        kind: CallerKind::Cli,
        label: Some("unbezel-cli".to_owned()),
    }
}

pub(crate) fn run_ctl_command(args: &[String]) {
    let sub = args.first().map_or("help", String::as_str);
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("build tokio runtime");

    let res = match sub {
        "peers" => rt.block_on(cmd_peers(&args[1..])),
        "status" => rt.block_on(cmd_status(&args[1..])),
        "diagnostics" => rt.block_on(cmd_diagnostics(&args[1..])),
        "logs" => rt.block_on(cmd_logs(&args[1..])),
        "export-diag" => rt.block_on(cmd_export_diag(&args[1..])),
        "trace" => rt.block_on(cmd_trace(&args[1..])),
        "discovered" => rt.block_on(cmd_discovered(&args[1..])),
        "listen" => rt.block_on(cmd_listen(&args[1..])),
        "disconnect" => rt.block_on(cmd_disconnect(&args[1..])),
        "layout" => rt.block_on(cmd_layout(&args[1..])),
        "capabilities" => rt.block_on(cmd_capabilities(&args[1..])),
        "policy" => rt.block_on(cmd_policy(&args[1..])),
        "callers" => rt.block_on(cmd_callers(&args[1..])),
        "revoke-caller" => rt.block_on(cmd_revoke_caller(&args[1..])),
        "restore-caller" => rt.block_on(cmd_restore_caller(&args[1..])),
        "activity" => rt.block_on(cmd_activity(&args[1..])),
        "ssh-hosts" => rt.block_on(cmd_ssh_hosts(&args[1..])),
        "exec" => rt.block_on(cmd_exec(&args[1..])),
        "inspect" | "secret-put" | "task-list" | "task-status" | "task-output" | "task-cancel" => {
            rt.block_on(cmd_task(sub, &args[1..]))
        }
        "push-file" => rt.block_on(cmd_push_file(&args[1..])),
        "pull-file" => rt.block_on(cmd_pull_file(&args[1..])),
        "state" => rt.block_on(cmd_state(&args[1..])),
        "screenshot" => rt.block_on(cmd_screenshot(&args[1..])),
        "ui-tree" => rt.block_on(cmd_ui_tree(&args[1..])),
        "ui-action" => rt.block_on(cmd_ui_action(&args[1..])),
        "pointer" => rt.block_on(cmd_pointer(&args[1..])),
        "keyboard" => rt.block_on(cmd_keyboard(&args[1..])),
        "clipboard" => rt.block_on(cmd_clipboard(&args[1..])),
        "focus" => rt.block_on(cmd_focus(&args[1..])),
        "escape" => rt.block_on(cmd_escape()),
        "workspace-mode" => rt.block_on(cmd_workspace_mode(&args[1..])),
        "wake" => rt.block_on(cmd_wake(&args[1..])),
        "notify" => rt.block_on(cmd_notify(&args[1..])),
        "stream" => rt.block_on(cmd_stream(&args[1..])),
        _ => {
            print_ctl_help();
            Ok(())
        }
    };

    if let Err(err) = res {
        eprintln!("ctl error: {err}");
        std::process::exit(match err.as_str() {
            "stream_timeout" => 3,
            "stream_denied" => 4,
            "stream_interrupted" => 5,
            _ => 1,
        });
    }
}

fn print_ctl_help() {
    println!(
        "Usage: unbezel-cli ctl <subcommand>\n\
         \x20 peers [--compact]                               List devices (compact omits layout, updates & SSH)\n\
         \x20 status                                          Query full desktop app status & permissions (JSON)\n\
         \x20 diagnostics [--target local|peer|<id>]          Inspect Unbezel flight recorder counters, RTT & input perf telemetry (JSON)\n\
         \x20 logs [--target local|peer|<id>] [--limit <n>] [--no-diagnostics]\n\
         \x20                                                 Fetch strictly Unbezel-only diagnostic logs & perf telemetry (JSON)\n\
         \x20 export-diag [--target <id>] [--out <file.zip>] [--trace-secs <1..60>] [--limit <n>]\n\
         \x20                                                 Export dual-side network, USP latency & log diagnostic bundle (.zip)\n\
         \x20 trace [--start|--stop|--status|--mark] [--secs <1..60>] [--reason <text>]\n\
         \x20                                                 Inspect always-on black-box trace, mark a stutter snapshot, or run high-density trace\n\
         \x20 discovered                                      List LAN peers discovered via mDNS + UDP beacon\n\
         \x20 capabilities [--target local|<id>|ssh:<host>]   Inspect granular capabilities & denial reasons\n\
         \x20 policy [--screenshot true|false] [--input ...] [--clipboard ...] [--file-read ...] [--file-write ...]\n\
         \x20        [--command-exec true|false] [--allow-root <dir>]\n\
         \x20 callers                                         List known CLI/MCP callers and revocation state\n\
         \x20 revoke-caller --id <caller_id>                  Revoke a specific CLI/MCP caller without affecting others\n\
         \x20 restore-caller --id <caller_id>                 Restore a previously revoked caller\n\
         \x20 activity [--limit <n>]                          Inspect privacy-safe activity audit records\n\
         \x20 ssh-hosts                                       List hosts discovered from ~/.ssh/config\n\
         \x20 inspect --target <local|id|fp:fingerprint>      Probe an authorized desktop\n\
         \x20 secret-put --target <target> [--for-caller <id>] Read one credential from piped stdin, return a one-use reference\n\
         \x20 exec --target <target> --cmd <shell_cmd> [--cwd <dir>] [--timeout-ms <ms>]\n\
         \x20      [--background] [--secret-env NAME=secret://ref]...\n\
         \x20 task-list --target <target>\n\
         \x20 task-status|task-output|task-cancel --target <target> --task-id <id> [--cursor <n>] [--limit <1..16>]\n\
         \x20 push-file --target <id|ssh:host> --local <src> --remote <dst> [--overwrite]\n\
         \x20 pull-file --target <id|ssh:host> --remote <src> --local <dst> [--overwrite]\n\
         \x20 listen [--port <n>]                             Start multi-peer listener in Unbezel desktop app\n\
         \x20 disconnect --target <device_id>                 Disconnect a specific peer\n\
         \x20 layout --target <id> [--edge left|right|top|bottom] [--x-mm <f> --y-mm <f>]\n\
         \x20 state [--target local|peer|<id>]                Query live state snapshot (JSON)\n\
         \x20 screenshot [--target local|peer|<id>] [--out <file.png>] [--max-width <px>] [--region x,y,w,h]\n\
         \x20 ui-tree [--target local|peer|<id>] [--max-depth <n>] [--include-invisible]\n\
         \x20 ui-action --action <click-node|set-text|scroll-node|global|open-app|open-url|pinch> [--target <t>]\n\
         \x20           [--view-id <id>] [--text <s>] [--desc <s>] [--value <s>] [--index <n>]\n\
         \x20           [--direction forward|backward] [--global back|home|recents|notifications|quick_settings|lock_screen|power_dialog|wake_screen]\n\
         \x20           [--package <pkg>] [--url <url>] [--x <px> --y <px> --start-dist <px> --end-dist <px> --duration-ms <ms>]\n\
         \x20 pointer --action <move|click|double-click|right-click|middle-click|drag|scroll> [--target <t>]\n\
         \x20         [--x <px> --y <px>] [--to-x <px> --to-y <px>] [--dx <f> --dy <f>] [--steps <n>]\n\
         \x20 keyboard --action <type|press|hotkey|release-all> [--target <t>] [--text <s>] [--key <k>] [--mods Ctrl,Shift]\n\
         \x20 clipboard --action <read|write|paste> [--target <t>] [--text <s>] [--mime text/plain]\n\
         \x20 focus --target <local|peer|<id>>                Switch KVM focus explicitly\n\
         \x20 workspace-mode --mode <desk|portable>           Switch host workspace mode (Desk vs Portable)\n\
         \x20 wake --target <id|fp:fingerprint> [--slide-in]  Wake a sleeping remote display\n\
         \x20 notify --app <name> [--app-id <id>] [--summary <text>] [--count <n>] [--target <device>]\n\
         \x20        [--id <notification_id>] [--kind app_alert|app_badge|task_event]\n\
         \x20                                                 Send a lightweight metadata-only notification to Personal peers\n\
         \x20 stream start --target <id> [--mode hybrid|video|sharp] [--max-width <px>] [--display <idx>]\n\
         \x20              [--audio true|false] [--wait-secs <1..30>]\n\
         \x20 stream stop [--target <id>]                     Stop active USP stream and close viewer\n\
         \x20 stream stats [--target <id>] [--watch-secs <1..120>]\n\
         \x20                                                 Inspect live USP stream telemetry & GPU/CPU switches\n\
         \x20 escape                                          Trigger emergency escape & release all keys"
    );
}

async fn cmd_peers(args: &[String]) -> Result<(), String> {
    let command = if args.iter().any(|a| a == "--compact") {
        IpcCommand::PeerSummary
    } else {
        IpcCommand::Peers
    };
    let val = call_daemon_as(command, cli_caller(args), None).await?;
    println!("{}", serde_json::to_string_pretty(&val).map_err(|e| e.to_string())?);
    Ok(())
}

async fn cmd_status(args: &[String]) -> Result<(), String> {
    let val = call_daemon_as(IpcCommand::Status, cli_caller(args), None).await?;
    println!("{}", serde_json::to_string_pretty(&val).map_err(|e| e.to_string())?);
    Ok(())
}

async fn cmd_diagnostics(args: &[String]) -> Result<(), String> {
    let target = parse_flag(args, "--target");
    let cmd = if let Some(t) = target
        && !t.eq_ignore_ascii_case("local")
    {
        IpcCommand::Logs {
            target: Some(t),
            limit: Some(0),
            include_diagnostics: true,
        }
    } else {
        IpcCommand::Diagnostics
    };
    let val = call_daemon_as(cmd, cli_caller(args), None).await?;
    println!("{}", serde_json::to_string_pretty(&val).map_err(|e| e.to_string())?);
    Ok(())
}

async fn cmd_logs(args: &[String]) -> Result<(), String> {
    let target = parse_flag(args, "--target");
    let limit = parse_flag(args, "--limit")
        .map(|s| s.parse::<usize>().map_err(|e| format!("invalid --limit: {e}")))
        .transpose()?;
    let include_diagnostics = !args.iter().any(|a| a == "--no-diagnostics");
    let val = call_daemon_as(
        IpcCommand::Logs {
            target,
            limit,
            include_diagnostics,
        },
        cli_caller(args),
        None,
    )
    .await?;
    println!("{}", serde_json::to_string_pretty(&val).map_err(|e| e.to_string())?);
    Ok(())
}

async fn cmd_trace(args: &[String]) -> Result<(), String> {
    let caller = cli_caller(args);
    let mark = args.iter().any(|a| a == "--mark");
    let stop = args.iter().any(|a| a == "--stop");
    let status_only = args.iter().any(|a| a == "--status");
    let reason = parse_flag(args, "--reason");
    let secs = parse_flag(args, "--secs")
        .map(|s| s.parse::<u64>().map_err(|e| format!("invalid --secs: {e}")))
        .transpose()?;
    let cmd = if mark {
        IpcCommand::TraceMark { reason }
    } else if stop {
        IpcCommand::TraceStop
    } else if status_only {
        IpcCommand::TraceSnapshot
    } else {
        IpcCommand::TraceStart {
            duration_secs: Some(secs.unwrap_or(15).clamp(1, 60)),
        }
    };
    let val = call_daemon_as(cmd, caller, None).await?;
    println!(
        "{}",
        serde_json::to_string_pretty(&val).map_err(|e| e.to_string())?
    );
    Ok(())
}

async fn cmd_export_diag(args: &[String]) -> Result<(), String> {
    let caller = cli_caller(args);
    let target = parse_flag(args, "--target");
    let out_path = parse_flag(args, "--out");
    let limit = parse_flag(args, "--limit")
        .map(|s| s.parse::<usize>().map_err(|e| format!("invalid --limit: {e}")))
        .transpose()?;
    if let Some(secs_str) = parse_flag(args, "--trace-secs") {
        let secs = secs_str
            .parse::<u64>()
            .map_err(|e| format!("invalid --trace-secs: {e}"))?
            .clamp(1, 60);
        let _ = call_daemon_as(
            IpcCommand::TraceStart {
                duration_secs: Some(secs),
            },
            caller.clone(),
            None,
        )
        .await?;
        eprintln!("Recording latency trace for {secs}s...");
        tokio::time::sleep(std::time::Duration::from_secs(secs)).await;
        let _ = call_daemon_as(IpcCommand::TraceStop, caller.clone(), None).await;
    }
    let val = call_daemon_as(
        IpcCommand::ExportDiagnostics {
            target,
            out_path,
            log_limit: limit,
        },
        caller,
        None,
    )
    .await?;
    println!(
        "{}",
        serde_json::to_string_pretty(&val).map_err(|e| e.to_string())?
    );
    Ok(())
}

async fn cmd_discovered(args: &[String]) -> Result<(), String> {
    let val = call_daemon_as(IpcCommand::Discovered, cli_caller(args), None).await?;
    println!("{}", serde_json::to_string_pretty(&val).map_err(|e| e.to_string())?);
    Ok(())
}

async fn cmd_listen(args: &[String]) -> Result<(), String> {
    let port = parse_flag(args, "--port")
        .map(|s| s.parse::<u16>().map_err(|e| format!("invalid --port: {e}")))
        .transpose()?;
    let val = call_daemon(IpcCommand::StartListen { port }, None).await?;
    println!("{}", serde_json::to_string_pretty(&val).map_err(|e| e.to_string())?);
    Ok(())
}

async fn cmd_disconnect(args: &[String]) -> Result<(), String> {
    let device_id = parse_flag(args, "--target")
        .or_else(|| args.first().filter(|s| !s.starts_with('-')).cloned())
        .ok_or_else(|| "missing --target <device_id>".to_owned())?;
    let val = call_daemon(IpcCommand::Disconnect { device_id }, None).await?;
    println!("{}", serde_json::to_string_pretty(&val).map_err(|e| e.to_string())?);
    Ok(())
}

async fn cmd_layout(args: &[String]) -> Result<(), String> {
    let device_id = parse_flag(args, "--target")
        .or_else(|| args.first().filter(|s| !s.starts_with('-')).cloned())
        .ok_or_else(|| "missing --target <device_id>".to_owned())?;
    let edge = parse_flag(args, "--edge");
    let origin_x_mm = opt_f32(args, "--x-mm")?;
    let origin_y_mm = opt_f32(args, "--y-mm")?;
    let val = call_daemon(
        IpcCommand::SetLayout {
            device_id,
            edge,
            origin_x_mm,
            origin_y_mm,
        },
        None,
    )
    .await?;
    println!("{}", serde_json::to_string_pretty(&val).map_err(|e| e.to_string())?);
    Ok(())
}

async fn cmd_state(args: &[String]) -> Result<(), String> {
    let target = parse_flag(args, "--target").unwrap_or_else(|| "local".to_owned());
    let val = call_daemon(IpcCommand::State { target }, None).await?;
    println!("{}", serde_json::to_string_pretty(&val).map_err(|e| e.to_string())?);
    Ok(())
}

async fn cmd_screenshot(args: &[String]) -> Result<(), String> {
    let target = parse_flag(args, "--target").unwrap_or_else(|| "peer".to_owned());
    let out_path = parse_flag(args, "--out").map(PathBuf::from);
    let max_width = parse_flag(args, "--max-width")
        .map(|s| s.parse::<u32>().map_err(|e| format!("invalid --max-width: {e}")))
        .transpose()?;
    let region = parse_flag(args, "--region")
        .map(|s| parse_region(&s))
        .transpose()?;

    let mut val = call_daemon(
        IpcCommand::Screenshot {
            target,
            region,
            max_width,
        },
        None,
    )
    .await?;

    if let Some(path) = out_path {
        let b64 = val
            .get("bytes_base64")
            .and_then(serde_json::Value::as_str)
            .ok_or_else(|| "missing bytes_base64 in screenshot response".to_owned())?;
        let bytes = BASE64
            .decode(b64)
            .map_err(|e| format!("decode screenshot base64 failed: {e}"))?;
        if let Some(parent) = path.parent()
            && !parent.as_os_str().is_empty()
        {
            std::fs::create_dir_all(parent)
                .map_err(|e| format!("create output dir failed: {e}"))?;
        }
        std::fs::write(&path, &bytes)
            .map_err(|e| format!("write `{}` failed: {e}", path.display()))?;
        if let Some(obj) = val.as_object_mut() {
            obj.remove("bytes_base64");
            obj.insert(
                "saved_path".to_owned(),
                serde_json::Value::String(path.display().to_string()),
            );
        }
    }

    println!("{}", serde_json::to_string_pretty(&val).map_err(|e| e.to_string())?);
    Ok(())
}

async fn cmd_ui_tree(args: &[String]) -> Result<(), String> {
    let target = parse_flag(args, "--target").unwrap_or_else(|| "peer".to_owned());
    let max_depth = parse_flag(args, "--max-depth")
        .map(|s| s.parse::<u16>().map_err(|e| format!("invalid --max-depth: {e}")))
        .transpose()?;
    let include_invisible = args.iter().any(|a| a == "--include-invisible");
    let val = call_daemon_as(
        IpcCommand::UiTree {
            target,
            max_depth,
            include_invisible,
        },
        cli_caller(args),
        None,
    )
    .await?;
    println!("{}", serde_json::to_string_pretty(&val).map_err(|e| e.to_string())?);
    Ok(())
}

async fn cmd_ui_action(args: &[String]) -> Result<(), String> {
    let target = parse_flag(args, "--target").unwrap_or_else(|| "peer".to_owned());
    let action_name =
        parse_flag(args, "--action").ok_or_else(|| "missing --action for ui-action".to_owned())?;
    let index = parse_flag(args, "--index")
        .map(|s| s.parse::<u32>().map_err(|e| format!("invalid --index: {e}")))
        .transpose()?
        .unwrap_or(0);

    let ui_action = match action_name.to_ascii_lowercase().as_str() {
        "click-node" | "click_node" => AgentUiAction::ClickNode {
            view_id: parse_flag(args, "--view-id"),
            text: parse_flag(args, "--text"),
            content_desc: parse_flag(args, "--desc"),
            index,
        },
        "set-text" | "set_text" => AgentUiAction::SetText {
            view_id: parse_flag(args, "--view-id"),
            text: parse_flag(args, "--text"),
            content_desc: parse_flag(args, "--desc"),
            value: parse_flag(args, "--value")
                .ok_or_else(|| "missing --value for set-text".to_owned())?,
            index,
        },
        "scroll-node" | "scroll_node" => {
            let dir = parse_flag(args, "--direction")
                .map(|d| parse_ui_scroll_direction(&d))
                .transpose()?
                .unwrap_or(UiScrollDirection::Forward);
            AgentUiAction::ScrollNode {
                view_id: parse_flag(args, "--view-id"),
                text: parse_flag(args, "--text"),
                content_desc: parse_flag(args, "--desc"),
                direction: dir,
                index,
            }
        }
        "global" | "global-action" | "global_action" => {
            let raw = parse_flag(args, "--global")
                .ok_or_else(|| "missing --global for global action".to_owned())?;
            AgentUiAction::GlobalAction {
                action: parse_global_action(&raw)?,
            }
        }
        "open-app" | "open_app" => AgentUiAction::OpenApp {
            package: parse_flag(args, "--package")
                .ok_or_else(|| "missing --package for open-app".to_owned())?,
        },
        "open-url" | "open_url" => AgentUiAction::OpenUrl {
            url: parse_flag(args, "--url")
                .ok_or_else(|| "missing --url for open-url".to_owned())?,
        },
        "pinch" => AgentUiAction::Pinch {
            center_x_px: req_f32(args, "--x")?,
            center_y_px: req_f32(args, "--y")?,
            start_distance_px: req_f32(args, "--start-dist")?,
            end_distance_px: req_f32(args, "--end-dist")?,
            duration_ms: parse_flag(args, "--duration-ms")
                .map(|s| {
                    s.parse::<u32>()
                        .map_err(|e| format!("invalid --duration-ms: {e}"))
                })
                .transpose()?
                .unwrap_or(300),
        },
        other => return Err(format!("unknown ui-action `{other}`")),
    };

    let val = call_daemon_as(
        IpcCommand::Action {
            target,
            action: AgentAction::UiAction(ui_action),
        },
        cli_caller(args),
        None,
    )
    .await?;
    println!("{}", serde_json::to_string_pretty(&val).map_err(|e| e.to_string())?);
    Ok(())
}

async fn cmd_pointer(args: &[String]) -> Result<(), String> {
    let target = parse_flag(args, "--target").unwrap_or_else(|| "peer".to_owned());
    let action_name =
        parse_flag(args, "--action").ok_or_else(|| "missing --action for pointer".to_owned())?;

    let ptr_action = match action_name.to_ascii_lowercase().as_str() {
        "move" => AgentPointerAction::Move {
            x_px: req_f32(args, "--x")?,
            y_px: req_f32(args, "--y")?,
        },
        "click" => AgentPointerAction::Click {
            x_px: req_f32(args, "--x")?,
            y_px: req_f32(args, "--y")?,
            button: parse_flag(args, "--button")
                .map(|b| parse_mouse_button(&b))
                .transpose()?
                .unwrap_or(MouseButton::Left),
            count: parse_flag(args, "--count")
                .and_then(|s| s.parse().ok())
                .unwrap_or(1),
        },
        "double-click" | "double_click" => AgentPointerAction::Click {
            x_px: req_f32(args, "--x")?,
            y_px: req_f32(args, "--y")?,
            button: MouseButton::Left,
            count: 2,
        },
        "right-click" | "right_click" => AgentPointerAction::Click {
            x_px: req_f32(args, "--x")?,
            y_px: req_f32(args, "--y")?,
            button: MouseButton::Right,
            count: 1,
        },
        "middle-click" | "middle_click" => AgentPointerAction::Click {
            x_px: req_f32(args, "--x")?,
            y_px: req_f32(args, "--y")?,
            button: MouseButton::Middle,
            count: 1,
        },
        "drag" => AgentPointerAction::Drag {
            from_x_px: req_f32(args, "--x")?,
            from_y_px: req_f32(args, "--y")?,
            to_x_px: req_f32(args, "--to-x")?,
            to_y_px: req_f32(args, "--to-y")?,
            button: parse_flag(args, "--button")
                .map(|b| parse_mouse_button(&b))
                .transpose()?
                .unwrap_or(MouseButton::Left),
            steps: parse_flag(args, "--steps")
                .and_then(|s| s.parse().ok())
                .unwrap_or(12),
        },
        "scroll" => AgentPointerAction::Scroll {
            x_px: opt_f32(args, "--x")?,
            y_px: opt_f32(args, "--y")?,
            dx: opt_f32(args, "--dx")?.unwrap_or(0.0),
            dy: opt_f32(args, "--dy")?.unwrap_or(0.0),
        },
        other => return Err(format!("unknown pointer action `{other}`")),
    };

    let val = call_daemon(
        IpcCommand::Action {
            target,
            action: AgentAction::Pointer(ptr_action),
        },
        None,
    )
    .await?;
    println!("{}", serde_json::to_string_pretty(&val).map_err(|e| e.to_string())?);
    Ok(())
}

async fn cmd_keyboard(args: &[String]) -> Result<(), String> {
    let target = parse_flag(args, "--target").unwrap_or_else(|| "peer".to_owned());
    let action_name =
        parse_flag(args, "--action").ok_or_else(|| "missing --action for keyboard".to_owned())?;

    let kb_action = match action_name.to_ascii_lowercase().as_str() {
        "type" | "type_text" => {
            let text =
                parse_flag(args, "--text").ok_or_else(|| "missing --text for type".to_owned())?;
            AgentKeyboardAction::TypeText { text }
        }
        "press" => {
            let key_s =
                parse_flag(args, "--key").ok_or_else(|| "missing --key for press".to_owned())?;
            AgentKeyboardAction::Press {
                code: parse_key_code(&key_s)?,
            }
        }
        "hotkey" => {
            let key_s =
                parse_flag(args, "--key").ok_or_else(|| "missing --key for hotkey".to_owned())?;
            let mods_s = parse_flag(args, "--mods").unwrap_or_default();
            let mut modifiers = Vec::new();
            for part in mods_s.split(',').filter(|s| !s.trim().is_empty()) {
                modifiers.push(parse_key_code(part.trim())?);
            }
            AgentKeyboardAction::Hotkey {
                modifiers,
                key: parse_key_code(&key_s)?,
            }
        }
        "release-all" | "release_all" => AgentKeyboardAction::ReleaseAll,
        other => return Err(format!("unknown keyboard action `{other}`")),
    };

    let val = call_daemon(
        IpcCommand::Action {
            target,
            action: AgentAction::Keyboard(kb_action),
        },
        None,
    )
    .await?;
    println!("{}", serde_json::to_string_pretty(&val).map_err(|e| e.to_string())?);
    Ok(())
}

async fn cmd_clipboard(args: &[String]) -> Result<(), String> {
    let target = parse_flag(args, "--target").unwrap_or_else(|| "peer".to_owned());
    let action_name =
        parse_flag(args, "--action").ok_or_else(|| "missing --action for clipboard".to_owned())?;
    let mime_type = parse_flag(args, "--mime").unwrap_or_else(|| "text/plain".to_owned());

    let val = match action_name.to_ascii_lowercase().as_str() {
        "read" => {
            call_daemon(
                IpcCommand::Action {
                    target,
                    action: AgentAction::ClipboardRead { mime_type },
                },
                None,
            )
            .await?
        }
        "write" => {
            let text =
                parse_flag(args, "--text").ok_or_else(|| "missing --text for write".to_owned())?;
            call_daemon(
                IpcCommand::Action {
                    target,
                    action: AgentAction::ClipboardWrite {
                        mime_type,
                        bytes: text.into_bytes(),
                    },
                },
                None,
            )
            .await?
        }
        "paste" => call_daemon(IpcCommand::PasteClipboard { mime_type }, None).await?,
        other => return Err(format!("unknown clipboard action `{other}`")),
    };

    println!("{}", serde_json::to_string_pretty(&val).map_err(|e| e.to_string())?);
    Ok(())
}

async fn cmd_focus(args: &[String]) -> Result<(), String> {
    let target = parse_flag(args, "--target").unwrap_or_else(|| "peer".to_owned());
    let val = call_daemon(IpcCommand::Focus { target }, None).await?;
    println!("{}", serde_json::to_string_pretty(&val).map_err(|e| e.to_string())?);
    Ok(())
}

async fn cmd_escape() -> Result<(), String> {
    let val = call_daemon(IpcCommand::Escape, None).await?;
    println!("{}", serde_json::to_string_pretty(&val).map_err(|e| e.to_string())?);
    Ok(())
}

async fn cmd_capabilities(args: &[String]) -> Result<(), String> {
    let target = parse_flag(args, "--target").unwrap_or_else(|| "local".to_owned());
    let val = call_daemon_as(IpcCommand::Capabilities { target }, cli_caller(args), None).await?;
    println!("{}", serde_json::to_string_pretty(&val).map_err(|e| e.to_string())?);
    Ok(())
}

async fn cmd_policy(args: &[String]) -> Result<(), String> {
    let caller = cli_caller(args);
    let current = call_daemon_as(
        IpcCommand::Capabilities {
            target: "local".to_owned(),
        },
        caller.clone(),
        None,
    )
    .await?;
    let mut policy: PermissionPolicy = current
        .get("policy")
        .cloned()
        .and_then(|v| serde_json::from_value(v).ok())
        .unwrap_or_default();

    if let Some(v) = parse_bool_flag(args, "--screenshot")? {
        policy.screenshot = v;
    }
    if let Some(v) = parse_bool_flag(args, "--input")? {
        policy.input = v;
    }
    if let Some(v) = parse_bool_flag(args, "--clipboard")? {
        policy.clipboard = v;
    }
    if let Some(v) = parse_bool_flag(args, "--file-read")? {
        policy.file_read = v;
    }
    if let Some(v) = parse_bool_flag(args, "--file-write")? {
        policy.file_write = v;
    }
    if let Some(v) = parse_bool_flag(args, "--command-exec")? {
        policy.command_exec = v;
    }
    let mut roots = Vec::new();
    for i in 0..args.len() {
        if args[i] == "--allow-root"
            && let Some(val) = args.get(i + 1)
        {
            roots.push(val.clone());
        }
    }
    if !roots.is_empty() {
        policy.allowed_file_roots = roots;
    }

    let val = call_daemon_as(IpcCommand::SetPolicy { policy }, caller, None).await?;
    println!("{}", serde_json::to_string_pretty(&val).map_err(|e| e.to_string())?);
    Ok(())
}

async fn cmd_callers(args: &[String]) -> Result<(), String> {
    let val = call_daemon_as(IpcCommand::ListCallers, cli_caller(args), None).await?;
    println!("{}", serde_json::to_string_pretty(&val).map_err(|e| e.to_string())?);
    Ok(())
}

async fn cmd_revoke_caller(args: &[String]) -> Result<(), String> {
    let caller_id = parse_flag(args, "--id")
        .or_else(|| args.first().filter(|s| !s.starts_with('-')).cloned())
        .ok_or_else(|| "missing --id <caller_id>".to_owned())?;
    let val = call_daemon_as(IpcCommand::RevokeCaller { caller_id }, cli_caller(args), None).await?;
    println!("{}", serde_json::to_string_pretty(&val).map_err(|e| e.to_string())?);
    Ok(())
}

async fn cmd_restore_caller(args: &[String]) -> Result<(), String> {
    let caller_id = parse_flag(args, "--id")
        .or_else(|| args.first().filter(|s| !s.starts_with('-')).cloned())
        .ok_or_else(|| "missing --id <caller_id>".to_owned())?;
    let val =
        call_daemon_as(IpcCommand::RestoreCaller { caller_id }, cli_caller(args), None).await?;
    println!("{}", serde_json::to_string_pretty(&val).map_err(|e| e.to_string())?);
    Ok(())
}

async fn cmd_activity(args: &[String]) -> Result<(), String> {
    let limit = parse_flag(args, "--limit")
        .map(|s| s.parse::<usize>().map_err(|e| format!("invalid --limit: {e}")))
        .transpose()?;
    let val = call_daemon_as(IpcCommand::ActivityLog { limit }, cli_caller(args), None).await?;
    println!("{}", serde_json::to_string_pretty(&val).map_err(|e| e.to_string())?);
    Ok(())
}

async fn cmd_ssh_hosts(args: &[String]) -> Result<(), String> {
    let val = call_daemon_as(IpcCommand::SshHosts, cli_caller(args), None).await?;
    println!("{}", serde_json::to_string_pretty(&val).map_err(|e| e.to_string())?);
    Ok(())
}

async fn cmd_exec(args: &[String]) -> Result<(), String> {
    let target = parse_flag(args, "--target")
        .ok_or_else(|| "missing --target <device_id|ssh:host|local>".to_owned())?;
    let command = parse_flag(args, "--cmd")
        .or_else(|| parse_flag(args, "--command"))
        .ok_or_else(|| "missing --cmd <command>".to_owned())?;
    let cwd = parse_flag(args, "--cwd");
    let timeout_ms = parse_flag(args, "--timeout-ms")
        .map(|s| s.parse::<u64>().map_err(|e| format!("invalid --timeout-ms: {e}")))
        .transpose()?;
    let background = args.iter().any(|a| a == "--background");
    let mut secret_env = std::collections::BTreeMap::new();
    for (i, arg) in args.iter().enumerate() {
        if arg == "--secret-env" {
            let (name, key) = args
                .get(i + 1)
                .and_then(|v| v.split_once('='))
                .ok_or("expected --secret-env NAME=secret://reference")?;
            if !key.starts_with("secret://")
                || secret_env.insert(name.to_owned(), key.to_owned()).is_some()
            {
                return Err("invalid or duplicate secret reference".into());
            }
        }
    }
    let cmd = if background || !secret_env.is_empty() {
        IpcCommand::Task {
            target,
            operation: TaskOperation::Start {
                command,
                cwd,
                timeout_ms,
                use_shell: true,
                background,
                secret_env,
            },
        }
    } else {
        IpcCommand::ExecCommand {
            target,
            command,
            args: Vec::new(),
            cwd,
            timeout_ms,
            use_shell: true,
        }
    };
    let val = call_daemon_as(cmd, cli_caller(args), None).await?;
    println!(
        "{}",
        serde_json::to_string_pretty(&val).map_err(|e| e.to_string())?
    );
    Ok(())
}

async fn cmd_task(sub: &str, args: &[String]) -> Result<(), String> {
    use std::io::{IsTerminal, Read};
    let target = parse_flag(args, "--target").ok_or("missing --target")?;
    let task_id = || parse_flag(args, "--task-id").ok_or("missing --task-id");
    let caller = cli_caller(args);
    let operation = match sub {
        "inspect" => TaskOperation::Inspect,
        "secret-put" => {
            if std::io::stdin().is_terminal() {
                return Err("pipe a credential from a trusted provider into stdin".into());
            }
            let mut value = unbezel_proto::ops::SecretValue(String::new());
            std::io::stdin()
                .take(16_387)
                .read_to_string(&mut value.0)
                .map_err(|_| "cannot read UTF-8 secret from stdin")?;
            if value.0.ends_with('\n') {
                value.0.pop();
                if value.0.ends_with('\r') {
                    value.0.pop();
                }
            }
            let for_caller =
                parse_flag(args, "--for-caller").unwrap_or_else(|| caller.caller_id.clone());
            TaskOperation::PutSecret { for_caller, value }
        }
        "task-list" => TaskOperation::List,
        "task-status" => TaskOperation::Status {
            task_id: task_id()?,
        },
        "task-cancel" => TaskOperation::Cancel {
            task_id: task_id()?,
        },
        "task-output" => TaskOperation::Output {
            task_id: task_id()?,
            cursor: parse_flag(args, "--cursor")
                .map(|s| s.parse())
                .transpose()
                .map_err(|_| "invalid --cursor")?
                .unwrap_or(0),
            limit: parse_flag(args, "--limit")
                .map(|s| s.parse())
                .transpose()
                .map_err(|_| "invalid --limit")?
                .unwrap_or(16),
        },
        _ => return Err("unknown task operation".into()),
    };
    let val = call_daemon_as(IpcCommand::Task {target,operation},caller,None).await?;
    println!("{}", serde_json::to_string_pretty(&val).map_err(|e| e.to_string())?);
    Ok(())
}

async fn cmd_push_file(args: &[String]) -> Result<(), String> {
    let target = parse_flag(args, "--target")
        .ok_or_else(|| "missing --target <device_id|ssh:host>".to_owned())?;
    let local_path = parse_flag(args, "--local")
        .ok_or_else(|| "missing --local <local_file>".to_owned())?;
    let remote_path = parse_flag(args, "--remote")
        .ok_or_else(|| "missing --remote <remote_path>".to_owned())?;
    let overwrite = if args.iter().any(|a| a == "--overwrite") {
        OverwritePolicy::Overwrite
    } else {
        OverwritePolicy::FailIfExists
    };
    let val = call_daemon_as(
        IpcCommand::FilePush {
            target,
            local_path,
            remote_path,
            overwrite,
        },
        cli_caller(args),
        None,
    )
    .await?;
    println!("{}", serde_json::to_string_pretty(&val).map_err(|e| e.to_string())?);
    Ok(())
}

async fn cmd_pull_file(args: &[String]) -> Result<(), String> {
    let target = parse_flag(args, "--target")
        .ok_or_else(|| "missing --target <device_id|ssh:host>".to_owned())?;
    let remote_path = parse_flag(args, "--remote")
        .ok_or_else(|| "missing --remote <remote_path>".to_owned())?;
    let local_path = parse_flag(args, "--local")
        .ok_or_else(|| "missing --local <local_dest>".to_owned())?;
    let overwrite = if args.iter().any(|a| a == "--overwrite") {
        OverwritePolicy::Overwrite
    } else {
        OverwritePolicy::FailIfExists
    };
    let val = call_daemon_as(
        IpcCommand::FilePull {
            target,
            remote_path,
            local_path,
            overwrite,
        },
        cli_caller(args),
        None,
    )
    .await?;
    println!("{}", serde_json::to_string_pretty(&val).map_err(|e| e.to_string())?);
    Ok(())
}

async fn cmd_workspace_mode(args: &[String]) -> Result<(), String> {
    let mode = parse_flag(args, "--mode")
        .or_else(|| args.first().filter(|a| !a.starts_with("--")).cloned())
        .ok_or_else(|| "missing required --mode <desk|portable>".to_owned())?;
    let val = call_daemon_as(
        IpcCommand::SetWorkspaceMode { mode },
        cli_caller(args),
        None,
    )
    .await?;
    println!(
        "{}",
        serde_json::to_string_pretty(&val).map_err(|e| e.to_string())?
    );
    Ok(())
}

async fn cmd_wake(args: &[String]) -> Result<(), String> {
    let target = parse_flag(args, "--target")
        .or_else(|| args.first().filter(|a| !a.starts_with("--")).cloned())
        .ok_or_else(|| "missing required --target <id|fp:fingerprint>".to_owned())?;
    let slide_in = args.iter().any(|a| a == "--slide-in");
    let val = call_daemon_as(
        IpcCommand::WakeDisplay { target, slide_in },
        cli_caller(args),
        None,
    )
    .await?;
    println!(
        "{}",
        serde_json::to_string_pretty(&val).map_err(|e| e.to_string())?
    );
    Ok(())
}

fn parse_notify_args(args: &[String]) -> Result<IpcCommand, String> {
    let mut seen = std::collections::HashSet::new();
    let mut app_name: Option<String> = None;
    let mut app_id: Option<String> = None;
    let mut notification_id: Option<String> = None;
    let mut summary: Option<String> = None;
    let mut unread_count: Option<u32> = None;
    let mut kind: Option<NotificationKind> = None;
    let mut target: Option<String> = None;

    let mut iter = args.iter();
    while let Some(flag) = iter.next() {
        let canonical = match flag.as_str() {
            "--app" | "--app-id" | "--summary" | "--count" | "--target" | "--id" | "--kind"
            | "--caller-id" => flag.as_str(),
            _ => return Err(format!("unknown notify option: {flag}")),
        };
        if !seen.insert(canonical) {
            return Err(format!("duplicate option: {canonical}"));
        }
        let Some(value) = iter.next().filter(|v| !v.starts_with("--")) else {
            return Err(format!("missing value for {canonical}"));
        };
        match canonical {
            "--app" => app_name = Some(value.clone()),
            "--app-id" => app_id = Some(value.clone()),
            "--summary" => summary = Some(value.clone()),
            "--count" => {
                let parsed = value
                    .parse::<u32>()
                    .map_err(|e| format!("invalid --count `{value}`: {e}"))?;
                unread_count = Some(parsed);
            }
            "--target" => {
                if value.trim().is_empty() {
                    return Err("missing value for --target".to_owned());
                }
                target = Some(value.clone());
            }
            "--id" => notification_id = Some(value.clone()),
            "--kind" => {
                let parsed = NotificationKind::parse(value).ok_or_else(|| {
                    format!(
                        "invalid --kind `{value}` (expected `app_alert`, `app_badge`, or `task_event`)"
                    )
                })?;
                kind = Some(parsed);
            }
            "--caller-id" => {}
            _ => unreachable!(),
        }
    }

    let app_name = app_name.ok_or_else(|| "missing required --app <name>".to_owned())?;
    // Pre-validate locally before contacting the daemon so oversized or control-char inputs fail fast.
    let probe = DeviceNotification {
        notification_id: notification_id
            .clone()
            .unwrap_or_else(|| "cli-probe".to_owned()),
        app_id: app_id.clone().unwrap_or_else(|| "cli.task".to_owned()),
        app_name: app_name.clone(),
        unread_count,
        summary: summary.clone(),
        kind: kind.unwrap_or(NotificationKind::TaskEvent),
        timestamp_ms: 1,
    };
    probe
        .validate()
        .map_err(|e| format!("invalid notification: {e}"))?;

    Ok(IpcCommand::Notify {
        app_name,
        app_id,
        notification_id,
        summary,
        unread_count,
        kind,
        target,
    })
}

async fn cmd_notify(args: &[String]) -> Result<(), String> {
    let cmd = parse_notify_args(args)?;
    let val = call_daemon_as(cmd, cli_caller(args), None).await?;
    println!(
        "{}",
        serde_json::to_string_pretty(&val).map_err(|e| e.to_string())?
    );
    Ok(())
}

fn validate_stream_args(sub: &str, args: &[String]) -> Result<(), String> {
    let mut seen = std::collections::HashSet::new();
    let mut iter = args.iter().peekable();
    if iter.peek().is_some_and(|v| !v.starts_with('-')) {
        iter.next();
        seen.insert("--target");
    }
    while let Some(flag) = iter.next() {
        let flag = match (sub, flag.as_str()) {
            (_, name @ ("--caller-id" | "--target"))
            | (
                "start",
                name @ ("--mode" | "--max-width" | "--display" | "--audio" | "--wait-secs"),
            ) => name,
            ("stats", "--watch-secs") => "--watch-secs",
            _ => return Err(format!("unknown stream {sub} option: {flag}")),
        };
        if !seen.insert(flag) {
            return Err(format!("duplicate option: {flag}"));
        }
        let Some(value) = iter
            .next()
            .filter(|v| !v.starts_with("--") && !v.trim().is_empty())
        else {
            return Err(format!("missing value for {flag}"));
        };
        let valid = match flag {
            "--mode" => matches!(
                value.to_ascii_lowercase().as_str(),
                "hybrid"
                    | "hybrid_adaptive"
                    | "video"
                    | "ultra_low_latency_video"
                    | "sharp"
                    | "sharp_desktop"
            ),
            "--display" => value.parse().is_ok_and(|n: u32| n <= 15),
            "--wait-secs" => value.parse().is_ok_and(|n: u64| (1..=30).contains(&n)),
            "--watch-secs" => value.parse().is_ok_and(|n: u64| (1..=120).contains(&n)),
            "--max-width" => value.parse().is_ok_and(|n: u32| (64..=3840).contains(&n)),
            _ => true,
        };
        if !valid {
            return Err(format!("out of range: {flag} {value}"));
        }
    }
    Ok(())
}

fn stream_ready(stats: &serde_json::Value) -> Option<Result<(), &'static str>> {
    let stream = &stats["stream"];
    match stream["state"].as_str()? {
        "active" if stream["frames_received"].as_u64()? > 0 => Some(Ok(())),
        "error" | "stopped" if stream["failure_code"] == "permission_denied" => {
            Some(Err("stream_denied"))
        }
        "error" | "stopped" => Some(Err("stream_interrupted")),
        _ => None,
    }
}

#[allow(clippy::too_many_lines)]
async fn cmd_stream(args: &[String]) -> Result<(), String> {
    let sub = args.first().map_or("help", String::as_str);
    let rest = if args.is_empty() { &[][..] } else { &args[1..] };
    validate_stream_args(sub, rest)?;
    let caller = cli_caller(rest);
    match sub {
        "start" => {
            let target = parse_flag(rest, "--target")
                .or_else(|| rest.first().filter(|a| !a.starts_with("--")).cloned())
                .ok_or_else(|| "missing --target <device_id|peer|local>".to_owned())?;
            let mode = parse_flag(rest, "--mode");
            let max_width = parse_flag(rest, "--max-width")
                .map(|s| {
                    s.parse::<u32>()
                        .map_err(|e| format!("invalid --max-width: {e}"))
                })
                .transpose()?;
            let display_index = parse_flag(rest, "--display")
                .map(|s| {
                    s.parse::<u32>()
                        .map_err(|e| format!("invalid --display: {e}"))
                })
                .transpose()?;
            let audio = parse_bool_flag(rest, "--audio")?;
            let wait_secs = parse_flag(rest, "--wait-secs")
                .map(|s| {
                    s.parse::<u64>()
                        .map_err(|e| format!("invalid --wait-secs: {e}"))
                        .map(|n| n.clamp(1, 30))
                })
                .transpose()?;

            let started = call_daemon_as(
                IpcCommand::StreamStart {
                    target: target.clone(),
                    mode,
                    max_width,
                    display_index,
                    audio,
                },
                caller.clone(),
                None,
            )
            .await?;

            if let Some(secs) = wait_secs {
                let resolved = started
                    .get("target")
                    .and_then(serde_json::Value::as_str)
                    .unwrap_or(&target)
                    .to_owned();
                let mut latest = started;
                let outcome = tokio::time::timeout(std::time::Duration::from_secs(secs), async {
                    loop {
                        latest = call_daemon_as(
                            IpcCommand::StreamStats {
                                target: Some(resolved.clone()),
                            },
                            caller.clone(),
                            None,
                        )
                        .await?;
                        if let Some(result) = stream_ready(&latest) {
                            return result.map_err(str::to_owned);
                        }
                        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
                    }
                })
                .await
                .unwrap_or_else(|_| Err("stream_timeout".to_owned()));
                latest["ok"] = outcome.is_ok().into();
                if let Err(err) = &outcome {
                    latest["error"] = err.as_str().into();
                }
                println!("{latest:#}");
                outcome?;
            } else {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&started).map_err(|e| e.to_string())?
                );
            }
            Ok(())
        }
        "stop" => {
            let target = parse_flag(rest, "--target")
                .or_else(|| rest.first().filter(|a| !a.starts_with("--")).cloned());
            let val = call_daemon_as(IpcCommand::StreamStop { target }, caller, None).await?;
            println!(
                "{}",
                serde_json::to_string_pretty(&val).map_err(|e| e.to_string())?
            );
            Ok(())
        }
        "stats" => {
            let target = parse_flag(rest, "--target")
                .or_else(|| rest.first().filter(|a| !a.starts_with("--")).cloned());
            let watch_secs = parse_flag(rest, "--watch-secs")
                .map(|s| {
                    s.parse::<u64>()
                        .map_err(|e| format!("invalid --watch-secs: {e}"))
                        .map(|n| n.clamp(1, 120))
                })
                .transpose()?;
            if let Some(secs) = watch_secs {
                let mut samples = Vec::with_capacity(secs as usize);
                let mut last = serde_json::Value::Null;
                for i in 0..secs {
                    if i > 0 {
                        tokio::time::sleep(std::time::Duration::from_secs(1)).await;
                    }
                    let val = call_daemon_as(
                        IpcCommand::StreamStats {
                            target: target.clone(),
                        },
                        caller.clone(),
                        None,
                    )
                    .await?;
                    last = val.clone();
                    samples.push(val);
                }
                let out = serde_json::json!({
                    "watch_secs": secs,
                    "samples": samples,
                    "final": last,
                });
                println!(
                    "{}",
                    serde_json::to_string_pretty(&out).map_err(|e| e.to_string())?
                );
            } else {
                let val = call_daemon_as(IpcCommand::StreamStats { target }, caller, None).await?;
                println!(
                    "{}",
                    serde_json::to_string_pretty(&val).map_err(|e| e.to_string())?
                );
            }
            Ok(())
        }
        _ => Err("usage: unbezel-cli ctl stream <start|stop|stats> [--target <id>] ...".to_owned()),
    }
}

fn parse_bool_flag(args: &[String], flag: &str) -> Result<Option<bool>, String> {
    match parse_flag(args, flag) {
        None => Ok(None),
        Some(v) => match v.trim().to_ascii_lowercase().as_str() {
            "true" | "1" | "yes" | "on" => Ok(Some(true)),
            "false" | "0" | "no" | "off" => Ok(Some(false)),
            other => Err(format!("invalid boolean `{other}` for {flag}")),
        },
    }
}

pub(crate) fn parse_mouse_button(raw: &str) -> Result<MouseButton, String> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "left" => Ok(MouseButton::Left),
        "right" => Ok(MouseButton::Right),
        "middle" => Ok(MouseButton::Middle),
        "back" => Ok(MouseButton::Back),
        "forward" => Ok(MouseButton::Forward),
        other => Err(format!("unknown mouse button `{other}`")),
    }
}

pub(crate) fn parse_ui_scroll_direction(raw: &str) -> Result<UiScrollDirection, String> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "forward" | "down" | "next" => Ok(UiScrollDirection::Forward),
        "backward" | "up" | "prev" | "previous" => Ok(UiScrollDirection::Backward),
        other => Err(format!("unknown scroll direction `{other}`")),
    }
}

pub(crate) fn parse_global_action(raw: &str) -> Result<DeviceGlobalAction, String> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "back" => Ok(DeviceGlobalAction::Back),
        "home" => Ok(DeviceGlobalAction::Home),
        "recents" | "overview" => Ok(DeviceGlobalAction::Recents),
        "notifications" | "notification" => Ok(DeviceGlobalAction::Notifications),
        "quick_settings" | "quick-settings" | "quicksettings" => {
            Ok(DeviceGlobalAction::QuickSettings)
        }
        "lock_screen" | "lock-screen" | "lock" => Ok(DeviceGlobalAction::LockScreen),
        "power_dialog" | "power-dialog" | "power" => Ok(DeviceGlobalAction::PowerDialog),
        "wake_screen" | "wake-screen" | "wake" | "wakeup" => Ok(DeviceGlobalAction::WakeScreen),
        other => Err(format!("unknown global action `{other}`")),
    }
}

pub(crate) fn parse_key_code(raw: &str) -> Result<KeyCode, String> {
    let norm = raw.trim().to_ascii_lowercase();
    let key = match norm.as_str() {
        "ctrl" | "control" | "controlleft" | "lctrl" => KeyCode::ControlLeft,
        "controlright" | "rctrl" => KeyCode::ControlRight,
        "cmd" | "command" | "meta" | "metaleft" | "super" | "win" | "lmeta" => KeyCode::MetaLeft,
        "metaright" | "rmeta" => KeyCode::MetaRight,
        "alt" | "option" | "altleft" | "lalt" => KeyCode::AltLeft,
        "altright" | "ralt" => KeyCode::AltRight,
        "shift" | "shiftleft" | "lshift" => KeyCode::ShiftLeft,
        "shiftright" | "rshift" => KeyCode::ShiftRight,

        "a" | "keya" => KeyCode::KeyA,
        "b" | "keyb" => KeyCode::KeyB,
        "c" | "keyc" => KeyCode::KeyC,
        "d" | "keyd" => KeyCode::KeyD,
        "e" | "keye" => KeyCode::KeyE,
        "f" | "keyf" => KeyCode::KeyF,
        "g" | "keyg" => KeyCode::KeyG,
        "h" | "keyh" => KeyCode::KeyH,
        "i" | "keyi" => KeyCode::KeyI,
        "j" | "keyj" => KeyCode::KeyJ,
        "k" | "keyk" => KeyCode::KeyK,
        "l" | "keyl" => KeyCode::KeyL,
        "m" | "keym" => KeyCode::KeyM,
        "n" | "keyn" => KeyCode::KeyN,
        "o" | "keyo" => KeyCode::KeyO,
        "p" | "keyp" => KeyCode::KeyP,
        "q" | "keyq" => KeyCode::KeyQ,
        "r" | "keyr" => KeyCode::KeyR,
        "s" | "keys" => KeyCode::KeyS,
        "t" | "keyt" => KeyCode::KeyT,
        "u" | "keyu" => KeyCode::KeyU,
        "v" | "keyv" => KeyCode::KeyV,
        "w" | "keyw" => KeyCode::KeyW,
        "x" | "keyx" => KeyCode::KeyX,
        "y" | "keyy" => KeyCode::KeyY,
        "z" | "keyz" => KeyCode::KeyZ,

        "0" | "digit0" => KeyCode::Digit0,
        "1" | "digit1" => KeyCode::Digit1,
        "2" | "digit2" => KeyCode::Digit2,
        "3" | "digit3" => KeyCode::Digit3,
        "4" | "digit4" => KeyCode::Digit4,
        "5" | "digit5" => KeyCode::Digit5,
        "6" | "digit6" => KeyCode::Digit6,
        "7" | "digit7" => KeyCode::Digit7,
        "8" | "digit8" => KeyCode::Digit8,
        "9" | "digit9" => KeyCode::Digit9,

        "esc" | "escape" => KeyCode::Escape,
        "enter" | "return" => KeyCode::Enter,
        "tab" => KeyCode::Tab,
        "backspace" | "bs" => KeyCode::Backspace,
        "space" | " " => KeyCode::Space,
        "delete" | "del" => KeyCode::Delete,
        "insert" | "ins" => KeyCode::Insert,
        "home" => KeyCode::Home,
        "end" => KeyCode::End,
        "pageup" | "pgup" => KeyCode::PageUp,
        "pagedown" | "pgdn" => KeyCode::PageDown,
        "up" | "arrowup" => KeyCode::ArrowUp,
        "down" | "arrowdown" => KeyCode::ArrowDown,
        "left" | "arrowleft" => KeyCode::ArrowLeft,
        "right" | "arrowright" => KeyCode::ArrowRight,
        "capslock" => KeyCode::CapsLock,
        "scrolllock" => KeyCode::ScrollLock,

        "f1" => KeyCode::F1,
        "f2" => KeyCode::F2,
        "f3" => KeyCode::F3,
        "f4" => KeyCode::F4,
        "f5" => KeyCode::F5,
        "f6" => KeyCode::F6,
        "f7" => KeyCode::F7,
        "f8" => KeyCode::F8,
        "f9" => KeyCode::F9,
        "f10" => KeyCode::F10,
        "f11" => KeyCode::F11,
        "f12" => KeyCode::F12,

        other => return Err(format!("unknown key code `{other}`")),
    };
    Ok(key)
}

fn parse_region(raw: &str) -> Result<ScreenRegion, String> {
    let parts: Vec<&str> = raw.split(',').collect();
    if parts.len() != 4 {
        return Err(format!(
            "invalid --region `{raw}`: expected `x,y,width,height`"
        ));
    }
    let parse_u32 = |s: &str| {
        s.trim()
            .parse::<u32>()
            .map_err(|e| format!("invalid region number `{s}`: {e}"))
    };
    Ok(ScreenRegion {
        x: parse_u32(parts[0])?,
        y: parse_u32(parts[1])?,
        width: parse_u32(parts[2])?,
        height: parse_u32(parts[3])?,
    })
}

fn parse_flag(args: &[String], flag: &str) -> Option<String> {
    args.windows(2)
        .find(|w| w[0] == flag)
        .map(|w| w[1].clone())
}

fn req_f32(args: &[String], flag: &str) -> Result<f32, String> {
    let raw = parse_flag(args, flag).ok_or_else(|| format!("missing required flag {flag}"))?;
    raw.parse::<f32>()
        .map_err(|e| format!("invalid float for {flag} (`{raw}`): {e}"))
}

fn opt_f32(args: &[String], flag: &str) -> Result<Option<f32>, String> {
    parse_flag(args, flag)
        .map(|raw| {
            raw.parse::<f32>()
                .map_err(|e| format!("invalid float for {flag} (`{raw}`): {e}"))
        })
        .transpose()
}

#[cfg(test)]
mod stream_tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn stream_flags_cannot_be_silently_ignored() {
        for args in [
            ["--display-index", "0"],
            ["--display", "16"],
            ["--mode", "not-a-mode"],
            ["--audio", "--mode"],
            ["--wait-secs", "0"],
            ["--target", ""],
        ] {
            assert!(validate_stream_args("start", &args.map(str::to_owned)).is_err());
        }
        assert!(validate_stream_args("stop", &["--typo".into()]).is_err());
        assert!(validate_stream_args("start", &["--display".into(), "1".into()]).is_ok());
    }

    #[test]
    fn only_active_with_first_frame_is_ready() {
        for (state, frames, want) in [
            ("active", 0, None),
            ("starting", 1, None),
            ("reconnecting", 4, None),
            ("active", 1, Some(Ok(()))),
            ("stopped", 2, Some(Err("stream_interrupted"))),
            ("error", 0, Some(Err("stream_interrupted"))),
        ] {
            assert_eq!(
                stream_ready(&json!({"stream":{"state":state,"frames_received":frames}})),
                want
            );
        }
        assert_eq!(
            stream_ready(&json!({"stream":{"state":"error","failure_code":"permission_denied"}})),
            Some(Err("stream_denied"))
        );
    }

    #[test]
    fn notify_flags_parse_valid_and_reject_invalid_inputs() {
        let ok = parse_notify_args(
            &[
                "--app",
                "Cargo Build",
                "--app-id",
                "cli.cargo",
                "--summary",
                "构建完成",
                "--count",
                "3",
                "--target",
                "mac-mini",
                "--id",
                "build-42",
                "--kind",
                "task_event",
                "--caller-id",
                "ci-bot",
            ]
            .map(str::to_owned),
        )
        .expect("valid notify args");
        match ok {
            IpcCommand::Notify {
                app_name,
                app_id,
                notification_id,
                summary,
                unread_count,
                kind,
                target,
            } => {
                assert_eq!(app_name, "Cargo Build");
                assert_eq!(app_id.as_deref(), Some("cli.cargo"));
                assert_eq!(notification_id.as_deref(), Some("build-42"));
                assert_eq!(summary.as_deref(), Some("构建完成"));
                assert_eq!(unread_count, Some(3));
                assert_eq!(kind, Some(NotificationKind::TaskEvent));
                assert_eq!(target.as_deref(), Some("mac-mini"));
            }
            other => panic!("expected IpcCommand::Notify, got {other:?}"),
        }

        // Minimal required flag: --app only
        assert!(parse_notify_args(&["--app".into(), "WeChat".into()]).is_ok());

        // Missing required --app, unknown/duplicate flags, bad count/kind, control chars, oversized
        let bad_cases: &[&[&str]] = &[
            &[],
            &["--summary", "missing app"],
            &["--app", "Build", "--unknown", "1"],
            &["--app", "Build", "--app", "Dup"],
            &["--app", "Build", "--count", "not-a-number"],
            &["--app", "Build", "--kind", "bogus"],
            &["--app", "Build", "--target", ""],
            &["--app", "Build", "--summary", "line1\nline2"],
            &["--app", "Build\x1b[31m"],
        ];
        for case in bad_cases {
            let owned: Vec<String> = case.iter().map(|s| (*s).to_owned()).collect();
            assert!(
                parse_notify_args(&owned).is_err(),
                "expected error for {case:?}"
            );
        }

        let oversized = vec![
            "--app".to_owned(),
            "Build".to_owned(),
            "--summary".to_owned(),
            "x".repeat(200),
        ];
        assert!(parse_notify_args(&oversized).is_err());
    }
}
