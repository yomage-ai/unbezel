//! Scriptable CLI control client (`unbezel-cli ctl ...`) talking to the local `unbezel-cli run` daemon.

use std::path::PathBuf;

use base64::{Engine as _, engine::general_purpose::STANDARD as BASE64};
use unbezel_proto::{
    AgentAction, AgentKeyboardAction, AgentPointerAction, KeyCode, MouseButton, ScreenRegion,
};

use unbezel_runtime::{IpcCommand, call_daemon};

pub(crate) fn run_ctl_command(args: &[String]) {
    let sub = args.first().map_or("help", String::as_str);
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("build tokio runtime");

    let res = match sub {
        "peers" => rt.block_on(cmd_peers()),
        "status" => rt.block_on(cmd_status()),
        "discovered" => rt.block_on(cmd_discovered()),
        "listen" => rt.block_on(cmd_listen(&args[1..])),
        "connect" => rt.block_on(cmd_connect(&args[1..])),
        "disconnect" => rt.block_on(cmd_disconnect(&args[1..])),
        "layout" => rt.block_on(cmd_layout(&args[1..])),
        "state" => rt.block_on(cmd_state(&args[1..])),
        "screenshot" => rt.block_on(cmd_screenshot(&args[1..])),
        "pointer" => rt.block_on(cmd_pointer(&args[1..])),
        "keyboard" => rt.block_on(cmd_keyboard(&args[1..])),
        "clipboard" => rt.block_on(cmd_clipboard(&args[1..])),
        "focus" => rt.block_on(cmd_focus(&args[1..])),
        "escape" => rt.block_on(cmd_escape()),
        _ => {
            print_ctl_help();
            Ok(())
        }
    };

    if let Err(err) = res {
        eprintln!("ctl error: {err}");
        std::process::exit(1);
    }
}

fn print_ctl_help() {
    println!(
        "Usage: unbezel-cli ctl <subcommand>\n\
         \x20 peers                                           List local and connected peer devices (JSON)\n\
         \x20 status                                          Query full desktop app status & permissions (JSON)\n\
         \x20 discovered                                      List LAN peers discovered via mDNS + UDP beacon\n\
         \x20 listen [--port <n>]                             Start multi-peer listener in Unbezel desktop app\n\
         \x20 connect --target <ip:port>                      Connect Unbezel desktop app to another peer\n\
         \x20 disconnect --target <device_id>                 Disconnect a specific peer\n\
         \x20 layout --target <id> [--edge left|right|top|bottom] [--x-mm <f> --y-mm <f>]\n\
         \x20 state [--target local|peer|<id>]                Query live state snapshot (JSON)\n\
         \x20 screenshot [--target local|peer|<id>] [--out <file.png>] [--max-width <px>] [--region x,y,w,h]\n\
         \x20 pointer --action <move|click|double-click|right-click|middle-click|drag|scroll> [--target <t>]\n\
         \x20         [--x <px> --y <px>] [--to-x <px> --to-y <px>] [--dx <f> --dy <f>] [--steps <n>]\n\
         \x20 keyboard --action <type|press|hotkey|release-all> [--target <t>] [--text <s>] [--key <k>] [--mods Ctrl,Shift]\n\
         \x20 clipboard --action <read|write|paste> [--target <t>] [--text <s>] [--mime text/plain]\n\
         \x20 focus --target <local|peer|<id>>                Switch KVM focus explicitly\n\
         \x20 escape                                          Trigger emergency escape & release all keys"
    );
}

async fn cmd_peers() -> Result<(), String> {
    let val = call_daemon(IpcCommand::Peers, None).await?;
    println!("{}", serde_json::to_string_pretty(&val).map_err(|e| e.to_string())?);
    Ok(())
}

async fn cmd_status() -> Result<(), String> {
    let val = call_daemon(IpcCommand::Status, None).await?;
    println!("{}", serde_json::to_string_pretty(&val).map_err(|e| e.to_string())?);
    Ok(())
}

async fn cmd_discovered() -> Result<(), String> {
    let val = call_daemon(IpcCommand::Discovered, None).await?;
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

async fn cmd_connect(args: &[String]) -> Result<(), String> {
    let target = parse_flag(args, "--target")
        .or_else(|| args.first().filter(|s| !s.starts_with('-')).cloned())
        .ok_or_else(|| "missing --target <ip:port>".to_owned())?;
    let val = call_daemon(IpcCommand::Connect { target }, None).await?;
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
