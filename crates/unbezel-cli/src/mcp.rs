//! Standard MCP (Model Context Protocol, JSON-RPC 2.0 over stdio) server for `unbezel`.
//!
//! Exposes cross-machine screen capture, pointer/keyboard/clipboard control, and deterministic
//! state inspection tools to AI agents (T3 Code, Claude Code, Codex, Antigravity, etc.).

use std::{
    io::{self, BufRead, Write},
    path::PathBuf,
};

use base64::{Engine as _, engine::general_purpose::STANDARD as BASE64};
use serde_json::{Value, json};
use unbezel_proto::{
    AgentAction, AgentKeyboardAction, AgentPointerAction, MouseButton, ScreenRegion,
};

use unbezel_runtime::{IpcCommand, call_daemon};

use crate::ctl::{parse_key_code, parse_mouse_button};

const MCP_PROTOCOL_VERSION: &str = "2024-11-05";

pub(crate) fn run_mcp_server() {
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("build tokio runtime");

    let stdin = io::stdin();
    let stdout = io::stdout();
    let mut out = stdout.lock();

    for line_res in stdin.lock().lines() {
        let Ok(line) = line_res else {
            break;
        };
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }

        let response = match serde_json::from_str::<Value>(trimmed) {
            Ok(msg) => rt.block_on(handle_jsonrpc_message(msg)),
            Err(e) => Some(jsonrpc_error(
                &Value::Null,
                -32700,
                &format!("parse error: {e}"),
            )),
        };

        if let Some(resp) = response
            && let Ok(encoded) = serde_json::to_string(&resp)
        {
            let _ = writeln!(out, "{encoded}");
            let _ = out.flush();
        }
    }
}

async fn handle_jsonrpc_message(msg: Value) -> Option<Value> {
    let id = msg.get("id")?.clone();
    let method = msg.get("method").and_then(Value::as_str).unwrap_or("");
    let params = msg.get("params").cloned().unwrap_or_else(|| json!({}));

    match method {
        "initialize" => Some(jsonrpc_ok(
            &id,
            &json!({
                "protocolVersion": MCP_PROTOCOL_VERSION,
                "capabilities": {
                    "tools": {}
                },
                "serverInfo": {
                    "name": "unbezel",
                    "version": env!("CARGO_PKG_VERSION"),
                }
            }),
        )),
        "ping" => Some(jsonrpc_ok(&id, &json!({}))),
        "tools/list" => Some(jsonrpc_ok(&id, &json!({ "tools": tool_definitions() }))),
        "tools/call" => {
            let name = params
                .get("name")
                .and_then(Value::as_str)
                .unwrap_or_default();
            let args = params.get("arguments").cloned().unwrap_or_else(|| json!({}));
            match call_tool(name, &args).await {
                Ok(content) => Some(jsonrpc_ok(
                    &id,
                    &json!({
                        "content": content,
                        "isError": false,
                    }),
                )),
                Err(err) => Some(jsonrpc_ok(
                    &id,
                    &json!({
                        "content": [{ "type": "text", "text": err }],
                        "isError": true,
                    }),
                )),
            }
        }
        other => Some(jsonrpc_error(
            &id,
            -32601,
            &format!("method not found: {other}"),
        )),
    }
}

async fn call_tool(name: &str, args: &Value) -> Result<Vec<Value>, String> {
    match name {
        "unbezel_peers" => {
            let val = call_daemon(IpcCommand::Peers, None).await?;
            Ok(vec![text_content(&pretty(&val))])
        }
        "unbezel_state" => {
            let target = str_arg(args, "target").unwrap_or("local").to_owned();
            let val = call_daemon(IpcCommand::State { target }, None).await?;
            Ok(vec![text_content(&pretty(&val))])
        }
        "unbezel_screenshot" => call_screenshot_tool(args).await,
        "unbezel_pointer" => call_pointer_tool(args).await,
        "unbezel_keyboard" => call_keyboard_tool(args).await,
        "unbezel_clipboard" => call_clipboard_tool(args).await,
        "unbezel_focus" => {
            let action = str_arg(args, "action").unwrap_or("focus");
            let val = if action.eq_ignore_ascii_case("escape") {
                call_daemon(IpcCommand::Escape, None).await?
            } else {
                let target = str_arg(args, "target").unwrap_or("peer").to_owned();
                call_daemon(IpcCommand::Focus { target }, None).await?
            };
            Ok(vec![text_content(&pretty(&val))])
        }
        other => Err(format!("unknown MCP tool `{other}`")),
    }
}

async fn call_screenshot_tool(args: &Value) -> Result<Vec<Value>, String> {
    let target = str_arg(args, "target").unwrap_or("peer").to_owned();
    let max_width = args
        .get("max_width")
        .and_then(Value::as_u64)
        .map(|v| v as u32)
        .or(Some(1280));
    let region = parse_region_arg(args)?;
    let save_path = str_arg(args, "save_path").map(PathBuf::from);

    let mut val = call_daemon(
        IpcCommand::Screenshot {
            target,
            region,
            max_width,
        },
        None,
    )
    .await?;

    let b64 = val
        .get("bytes_base64")
        .and_then(Value::as_str)
        .ok_or_else(|| "screenshot response missing bytes_base64".to_owned())?
        .to_owned();
    let mime = val
        .get("mime_type")
        .and_then(Value::as_str)
        .unwrap_or("image/png")
        .to_owned();

    if let Some(path) = save_path {
        let bytes = BASE64
            .decode(&b64)
            .map_err(|e| format!("decode screenshot base64 failed: {e}"))?;
        if let Some(parent) = path.parent()
            && !parent.as_os_str().is_empty()
        {
            std::fs::create_dir_all(parent)
                .map_err(|e| format!("create save_path dir failed: {e}"))?;
        }
        std::fs::write(&path, &bytes)
            .map_err(|e| format!("write screenshot `{}` failed: {e}", path.display()))?;
        if let Some(obj) = val.as_object_mut() {
            obj.insert("saved_path".to_owned(), Value::String(path.display().to_string()));
        }
    }

    if let Some(obj) = val.as_object_mut() {
        obj.remove("bytes_base64");
    }

    Ok(vec![
        text_content(&pretty(&val)),
        json!({
            "type": "image",
            "data": b64,
            "mimeType": mime,
        }),
    ])
}

async fn call_pointer_tool(args: &Value) -> Result<Vec<Value>, String> {
    let target = str_arg(args, "target").unwrap_or("peer").to_owned();
    let action = str_arg(args, "action").ok_or_else(|| "missing `action`".to_owned())?;

    let ptr_action = match action.to_ascii_lowercase().as_str() {
        "move" => AgentPointerAction::Move {
            x_px: req_num(args, "x")?,
            y_px: req_num(args, "y")?,
        },
        "click" => AgentPointerAction::Click {
            x_px: req_num(args, "x")?,
            y_px: req_num(args, "y")?,
            button: str_arg(args, "button")
                .map(parse_mouse_button)
                .transpose()?
                .unwrap_or(MouseButton::Left),
            count: args
                .get("count")
                .and_then(Value::as_u64)
                .map_or(1, |v| v.clamp(1, 3) as u8),
        },
        "double_click" => AgentPointerAction::Click {
            x_px: req_num(args, "x")?,
            y_px: req_num(args, "y")?,
            button: MouseButton::Left,
            count: 2,
        },
        "right_click" => AgentPointerAction::Click {
            x_px: req_num(args, "x")?,
            y_px: req_num(args, "y")?,
            button: MouseButton::Right,
            count: 1,
        },
        "middle_click" => AgentPointerAction::Click {
            x_px: req_num(args, "x")?,
            y_px: req_num(args, "y")?,
            button: MouseButton::Middle,
            count: 1,
        },
        "drag" => AgentPointerAction::Drag {
            from_x_px: req_num(args, "x")?,
            from_y_px: req_num(args, "y")?,
            to_x_px: req_num(args, "to_x")?,
            to_y_px: req_num(args, "to_y")?,
            button: str_arg(args, "button")
                .map(parse_mouse_button)
                .transpose()?
                .unwrap_or(MouseButton::Left),
            steps: args
                .get("steps")
                .and_then(Value::as_u64)
                .map_or(12, |v| v.clamp(2, 60) as u8),
        },
        "scroll" => AgentPointerAction::Scroll {
            x_px: opt_num(args, "x"),
            y_px: opt_num(args, "y"),
            dx: opt_num(args, "dx").unwrap_or(0.0),
            dy: opt_num(args, "dy").unwrap_or(0.0),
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
    Ok(vec![text_content(&pretty(&val))])
}

async fn call_keyboard_tool(args: &Value) -> Result<Vec<Value>, String> {
    let target = str_arg(args, "target").unwrap_or("peer").to_owned();
    let action = str_arg(args, "action").ok_or_else(|| "missing `action`".to_owned())?;

    let kb_action = match action.to_ascii_lowercase().as_str() {
        "type" | "type_text" => AgentKeyboardAction::TypeText {
            text: str_arg(args, "text")
                .ok_or_else(|| "missing `text` for type action".to_owned())?
                .to_owned(),
        },
        "press" => AgentKeyboardAction::Press {
            code: parse_key_code(
                str_arg(args, "key")
                    .ok_or_else(|| "missing `key` for press action".to_owned())?,
            )?,
        },
        "hotkey" => {
            let key = parse_key_code(
                str_arg(args, "key")
                    .ok_or_else(|| "missing `key` for hotkey action".to_owned())?,
            )?;
            let mut modifiers = Vec::new();
            if let Some(arr) = args.get("modifiers").and_then(Value::as_array) {
                for item in arr {
                    let s = item
                        .as_str()
                        .ok_or_else(|| "each modifier must be a string".to_owned())?;
                    modifiers.push(parse_key_code(s)?);
                }
            }
            AgentKeyboardAction::Hotkey { modifiers, key }
        }
        "release_all" => AgentKeyboardAction::ReleaseAll,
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
    Ok(vec![text_content(&pretty(&val))])
}

async fn call_clipboard_tool(args: &Value) -> Result<Vec<Value>, String> {
    let target = str_arg(args, "target").unwrap_or("peer").to_owned();
    let action = str_arg(args, "action").ok_or_else(|| "missing `action`".to_owned())?;
    let mime_type = str_arg(args, "mime_type")
        .unwrap_or("text/plain")
        .to_owned();

    let val = match action.to_ascii_lowercase().as_str() {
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
            let text = str_arg(args, "text")
                .ok_or_else(|| "missing `text` for clipboard write".to_owned())?
                .to_owned();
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
    Ok(vec![text_content(&pretty(&val))])
}

fn parse_region_arg(args: &Value) -> Result<Option<ScreenRegion>, String> {
    let Some(r) = args.get("region") else {
        return Ok(None);
    };
    if r.is_null() {
        return Ok(None);
    }
    let get = |k: &str| {
        r.get(k)
            .and_then(Value::as_u64)
            .map(|v| v as u32)
            .ok_or_else(|| format!("region.{k} must be a non-negative integer"))
    };
    Ok(Some(ScreenRegion {
        x: get("x")?,
        y: get("y")?,
        width: get("width")?,
        height: get("height")?,
    }))
}

#[allow(clippy::too_many_lines)]
fn tool_definitions() -> Vec<Value> {
    vec![
        json!({
            "name": "unbezel_peers",
            "description": "List the local machine and any connected remote unbezel peer (ID, OS platform, display logical/physical geometry, and whether remote --allow-agent control is enabled).",
            "inputSchema": {
                "type": "object",
                "properties": {},
                "additionalProperties": false
            }
        }),
        json!({
            "name": "unbezel_state",
            "description": "Query a deterministic runtime state snapshot (focus owner, cursor coordinates, held keys/buttons, clipboard offer, shelf count) on local or remote peer.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "target": { "type": "string", "description": "Device target: 'local', 'peer', or a specific device ID (default: 'local')." }
                }
            }
        }),
        json!({
            "name": "unbezel_screenshot",
            "description": "Capture the screen (or a logical pixel region) of the local or remote peer machine over QUIC Lane-3 Bulk and return the PNG image plus logical coordinate dimensions.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "target": { "type": "string", "description": "Device target: 'local', 'peer', or device ID (default: 'peer')." },
                    "max_width": { "type": "integer", "description": "Optional max image width in pixels for fast transfer (default: 1280)." },
                    "save_path": { "type": "string", "description": "Optional local file path to also save the PNG." },
                    "region": {
                        "type": "object",
                        "properties": {
                            "x": { "type": "integer" },
                            "y": { "type": "integer" },
                            "width": { "type": "integer" },
                            "height": { "type": "integer" }
                        },
                        "required": ["x", "y", "width", "height"]
                    }
                }
            }
        }),
        json!({
            "name": "unbezel_pointer",
            "description": "Control the mouse pointer on the local or remote peer in logical display pixel coordinates.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "target": { "type": "string", "description": "Device target: 'local', 'peer', or device ID (default: 'peer')." },
                    "action": { "type": "string", "enum": ["move", "click", "double_click", "right_click", "middle_click", "drag", "scroll"] },
                    "x": { "type": "number", "description": "Logical X coordinate in pixels." },
                    "y": { "type": "number", "description": "Logical Y coordinate in pixels." },
                    "to_x": { "type": "number", "description": "Destination X coordinate for drag." },
                    "to_y": { "type": "number", "description": "Destination Y coordinate for drag." },
                    "button": { "type": "string", "enum": ["left", "right", "middle", "back", "forward"] },
                    "count": { "type": "integer", "description": "Click count (1-3) for action='click'." },
                    "steps": { "type": "integer", "description": "Interpolation steps for action='drag' (default: 12)." },
                    "dx": { "type": "number", "description": "Horizontal scroll delta for action='scroll'." },
                    "dy": { "type": "number", "description": "Vertical scroll delta for action='scroll'." }
                },
                "required": ["action"]
            }
        }),
        json!({
            "name": "unbezel_keyboard",
            "description": "Type Unicode text, press keys, execute hotkeys, or release all synthetic keys on the local or remote peer.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "target": { "type": "string", "description": "Device target: 'local', 'peer', or device ID (default: 'peer')." },
                    "action": { "type": "string", "enum": ["type", "press", "hotkey", "release_all"] },
                    "text": { "type": "string", "description": "Unicode text to type for action='type'." },
                    "key": { "type": "string", "description": "Key name (e.g. 'Enter', 'Tab', 'Escape', 'c', 'F5', 'ArrowDown')." },
                    "modifiers": {
                        "type": "array",
                        "items": { "type": "string" },
                        "description": "Modifier keys for action='hotkey' (e.g. ['Ctrl', 'Shift'] or ['Cmd'])."
                    }
                },
                "required": ["action"]
            }
        }),
        json!({
            "name": "unbezel_clipboard",
            "description": "Read or write clipboard content on local or remote peer, or trigger lazy clipboard paste materialization.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "target": { "type": "string", "description": "Device target: 'local', 'peer', or device ID (default: 'peer')." },
                    "action": { "type": "string", "enum": ["read", "write", "paste"] },
                    "text": { "type": "string", "description": "UTF-8 text for action='write'." },
                    "mime_type": { "type": "string", "description": "MIME type (default: 'text/plain')." }
                },
                "required": ["action"]
            }
        }),
        json!({
            "name": "unbezel_focus",
            "description": "Switch Desk Space focus between local and peer, or trigger emergency escape to reclaim local control and release all keys.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "action": { "type": "string", "enum": ["focus", "escape"], "description": "Default: 'focus'." },
                    "target": { "type": "string", "description": "Target for action='focus': 'local', 'peer', or device ID." }
                }
            }
        }),
    ]
}

fn str_arg<'a>(args: &'a Value, key: &str) -> Option<&'a str> {
    args.get(key).and_then(Value::as_str)
}

fn req_num(args: &Value, key: &str) -> Result<f32, String> {
    opt_num(args, key).ok_or_else(|| format!("missing numeric argument `{key}`"))
}

fn opt_num(args: &Value, key: &str) -> Option<f32> {
    args.get(key).and_then(Value::as_f64).map(|v| v as f32)
}

fn text_content(text: &str) -> Value {
    json!({ "type": "text", "text": text })
}

fn pretty(val: &Value) -> String {
    serde_json::to_string_pretty(val).unwrap_or_else(|_| val.to_string())
}

fn jsonrpc_ok(id: &Value, result: &Value) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "result": result,
    })
}

fn jsonrpc_error(id: &Value, code: i64, message: &str) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "error": {
            "code": code,
            "message": message,
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn mcp_initialize_and_tools_list_conform_to_jsonrpc() {
        let init = handle_jsonrpc_message(json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "initialize",
            "params": {}
        }))
        .await
        .expect("init response");
        assert_eq!(init["result"]["protocolVersion"], MCP_PROTOCOL_VERSION);
        assert_eq!(init["result"]["serverInfo"]["name"], "unbezel");

        let notif = handle_jsonrpc_message(json!({
            "jsonrpc": "2.0",
            "method": "notifications/initialized"
        }))
        .await;
        assert!(notif.is_none());

        let list = handle_jsonrpc_message(json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": "tools/list",
            "params": {}
        }))
        .await
        .expect("tools list");
        let tools = list["result"]["tools"].as_array().expect("tools array");
        assert_eq!(tools.len(), 7);
    }
}
