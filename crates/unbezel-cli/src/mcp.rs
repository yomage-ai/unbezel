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
    AgentAction, AgentKeyboardAction, AgentPointerAction, AgentUiAction, CallerIdentity,
    CallerKind, MouseButton, OverwritePolicy, ScreenRegion, UiScrollDirection,
};

use unbezel_runtime::{IpcCommand, call_daemon_as, ipc::TaskOperation};

use crate::ctl::{
    parse_global_action, parse_key_code, parse_mouse_button, parse_ui_scroll_direction,
};

const MCP_PROTOCOL_VERSION: &str = "2024-11-05";

pub(crate) fn run_mcp_server() {
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("build tokio runtime");

    let stdin = io::stdin();
    let stdout = io::stdout();
    let mut out = stdout.lock();
    let mut caller = CallerIdentity {
        caller_id: "mcp:default".to_owned(),
        kind: CallerKind::McpClient,
        label: Some("MCP Client".to_owned()),
    };

    for line_res in stdin.lock().lines() {
        let Ok(line) = line_res else {
            break;
        };
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }

        let response = match serde_json::from_str::<Value>(trimmed) {
            Ok(msg) => rt.block_on(handle_jsonrpc_message(msg, &mut caller)),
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

async fn handle_jsonrpc_message(msg: Value, caller: &mut CallerIdentity) -> Option<Value> {
    let id = msg.get("id")?.clone();
    let method = msg.get("method").and_then(Value::as_str).unwrap_or("");
    let params = msg.get("params").cloned().unwrap_or_else(|| json!({}));

    match method {
        "initialize" => {
            if let Some(client_name) = params
                .get("clientInfo")
                .and_then(|c| c.get("name"))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                let slug: String = client_name
                    .chars()
                    .map(|c| {
                        if c.is_ascii_alphanumeric() {
                            c.to_ascii_lowercase()
                        } else {
                            '-'
                        }
                    })
                    .collect();
                caller.caller_id = format!("mcp:{slug}");
                caller.label = Some(client_name.to_owned());
            }
            Some(jsonrpc_ok(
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
            ))
        }
        "ping" => Some(jsonrpc_ok(&id, &json!({}))),
        "tools/list" => Some(jsonrpc_ok(&id, &json!({ "tools": tool_definitions() }))),
        "tools/call" => {
            let name = params
                .get("name")
                .and_then(Value::as_str)
                .unwrap_or_default();
            let args = params
                .get("arguments")
                .cloned()
                .unwrap_or_else(|| json!({}));
            if matches!(
                name,
                "unbezel_exec" | "unbezel_inspect" | "unbezel_peers" | "unbezel_capabilities"
            ) || name.starts_with("unbezel_task_")
            {
                let result = call_desktop_tool(name, &args, caller).await;
                return Some(jsonrpc_ok(&id, &desktop_response(name, result)));
            }
            match call_tool(name, &args, caller).await {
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

async fn call_tool(name: &str, args: &Value, caller: &CallerIdentity) -> Result<Vec<Value>, String> {
    match name {
        "unbezel_state" => {
            let target = str_arg(args, "target").unwrap_or("local").to_owned();
            let val = call_daemon_as(IpcCommand::State { target }, caller.clone(), None).await?;
            Ok(vec![text_content(&pretty(&val))])
        }
        "unbezel_file_push" => call_file_push_tool(args, caller).await,
        "unbezel_file_pull" => call_file_pull_tool(args, caller).await,
        "unbezel_ssh_hosts" => {
            let val = call_daemon_as(IpcCommand::SshHosts, caller.clone(), None).await?;
            Ok(vec![text_content(&pretty(&val))])
        }
        "unbezel_activity" => {
            let limit = args
                .get("limit")
                .and_then(Value::as_u64)
                .map(|v| v as usize);
            let val =
                call_daemon_as(IpcCommand::ActivityLog { limit }, caller.clone(), None).await?;
            Ok(vec![text_content(&pretty(&val))])
        }
        "unbezel_logs" => {
            let target = str_arg(args, "target").map(ToOwned::to_owned);
            let limit = args
                .get("limit")
                .and_then(Value::as_u64)
                .map(|v| v as usize);
            let include_diagnostics = args
                .get("include_diagnostics")
                .and_then(Value::as_bool)
                .unwrap_or(true);
            let val = call_daemon_as(
                IpcCommand::Logs {
                    target,
                    limit,
                    include_diagnostics,
                },
                caller.clone(),
                None,
            )
            .await?;
            Ok(vec![text_content(&pretty(&val))])
        }
        "unbezel_screenshot" => call_screenshot_tool(args, caller).await,
        "unbezel_ui_tree" => call_ui_tree_tool(args, caller).await,
        "unbezel_ui_action" => call_ui_action_tool(args, caller).await,
        "unbezel_pointer" => call_pointer_tool(args, caller).await,
        "unbezel_keyboard" => call_keyboard_tool(args, caller).await,
        "unbezel_clipboard" => call_clipboard_tool(args, caller).await,
        "unbezel_focus" => {
            let action = str_arg(args, "action").unwrap_or("focus");
            let val = if action.eq_ignore_ascii_case("escape") {
                call_daemon_as(IpcCommand::Escape, caller.clone(), None).await?
            } else {
                let target = str_arg(args, "target").unwrap_or("peer").to_owned();
                call_daemon_as(IpcCommand::Focus { target }, caller.clone(), None).await?
            };
            Ok(vec![text_content(&pretty(&val))])
        }
        other => Err(format!("unknown MCP tool `{other}`")),
    }
}

fn desktop_response(name: &str, result: Result<Value, String>) -> Value {
    let (value, failed) = match result {
        Ok(val) => {
            let failed = name == "unbezel_exec" && val["ok"] == false;
            (val, failed)
        }
        Err(error) => {
            let status = if error.contains("user_denied") || error.contains("caller_revoked") {
                "denied"
            } else if error.contains("platform_unsupported") {
                "unsupported"
            } else if error.contains("device_offline")
                || error.contains("disconnected")
                || error.contains("daemon")
                || error.contains("IPC")
                || error.contains("timed out")
                || error.contains("hub closed")
            {
                "transport_error"
            } else {
                "request_failed"
            };
            (json!({"status":status,"ok":false,"error":error}), true)
        }
    };
    json!({"content":[text_content(&pretty(&value))], "structuredContent":value, "isError":failed})
}

fn desktop_request(name: &str, args: &Value) -> Result<IpcCommand, String> {
    let required = |key: &str| {
        str_arg(args, key)
            .filter(|s| !s.trim().is_empty())
            .map(str::to_owned)
            .ok_or_else(|| format!("missing `{key}`"))
    };
    let number = |key: &str| {
        args.get(key)
            .map(|v| v.as_u64().ok_or_else(|| format!("invalid `{key}`")))
            .transpose()
    };
    let flag = |key: &str, default: bool| {
        args.get(key).map_or(Ok(default), |v| {
            v.as_bool().ok_or_else(|| format!("invalid `{key}`"))
        })
    };
    if name == "unbezel_peers" {
        return Ok(if flag("full", false)? {
            IpcCommand::Peers
        } else {
            IpcCommand::PeerSummary
        });
    }
    if name == "unbezel_capabilities" {
        return Ok(IpcCommand::Capabilities {
            target: str_arg(args, "target").unwrap_or("local").to_owned(),
        });
    }
    let target = required("target")?;
    let operation = match name {
        "unbezel_exec" => {
            let command = required("command")?;
            let cwd = str_arg(args, "cwd").map(str::to_owned);
            let timeout_ms = number("timeout_ms")?;
            let use_shell = flag("use_shell", true)?;
            let background = flag("background", false)?;
            let secret_env: std::collections::BTreeMap<String, String> = args
                .get("secret_env")
                .cloned()
                .map(serde_json::from_value)
                .transpose()
                .map_err(|_| "expected secret reference map")?
                .unwrap_or_default();
            if secret_env.values().any(|key| !key.starts_with("secret://")) {
                return Err("secret_env accepts only secret:// references".into());
            }
            if !background && secret_env.is_empty() {
                return Ok(IpcCommand::ExecCommand {
                    target,
                    command,
                    args: Vec::new(),
                    cwd,
                    timeout_ms,
                    use_shell,
                });
            }
            TaskOperation::Start {
                command,
                cwd,
                timeout_ms,
                use_shell,
                background,
                secret_env,
            }
        }
        "unbezel_inspect" => TaskOperation::Inspect,
        "unbezel_task_list" => TaskOperation::List,
        "unbezel_task_status" => TaskOperation::Status {
            task_id: required("task_id")?,
        },
        "unbezel_task_cancel" => TaskOperation::Cancel {
            task_id: required("task_id")?,
        },
        "unbezel_task_output" => TaskOperation::Output {
            task_id: required("task_id")?,
            cursor: number("cursor")?.unwrap_or(0),
            limit: u32::try_from(number("limit")?.unwrap_or(16)).map_err(|_| "invalid limit")?,
        },
        _ => return Err("unknown task tool".into()),
    };
    Ok(IpcCommand::Task { target, operation })
}

async fn call_desktop_tool(
    name: &str,
    args: &Value,
    caller: &CallerIdentity,
) -> Result<Value, String> {
    let mut val = call_daemon_as(desktop_request(name, args)?, caller.clone(), None).await?;
    if name == "unbezel_capabilities" {
        let version = env!("CARGO_PKG_VERSION");
        val["mcp_version"] = json!(version);
        val["version_match"] = json!(val["daemon_version"].as_str().map(|s| s == version));
        if val.get("file_access").is_none() {
            val["scope_warning"] =
                json!("Legacy daemon. Empty allowed_file_roots never grants unrestricted access.");
        }
    }
    Ok(val)
}

async fn call_file_push_tool(args: &Value, caller: &CallerIdentity) -> Result<Vec<Value>, String> {
    let target = str_arg(args, "target")
        .ok_or_else(|| "missing `target` (device_id or 'ssh:<host>')".to_owned())?
        .to_owned();
    let local_path = str_arg(args, "local_path")
        .ok_or_else(|| "missing `local_path`".to_owned())?
        .to_owned();
    let remote_path = str_arg(args, "remote_path")
        .ok_or_else(|| "missing `remote_path`".to_owned())?
        .to_owned();
    let overwrite = if args
        .get("overwrite")
        .and_then(Value::as_bool)
        .unwrap_or(false)
    {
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
        caller.clone(),
        None,
    )
    .await?;
    Ok(vec![text_content(&pretty(&val))])
}

async fn call_file_pull_tool(args: &Value, caller: &CallerIdentity) -> Result<Vec<Value>, String> {
    let target = str_arg(args, "target")
        .ok_or_else(|| "missing `target` (device_id or 'ssh:<host>')".to_owned())?
        .to_owned();
    let remote_path = str_arg(args, "remote_path")
        .ok_or_else(|| "missing `remote_path`".to_owned())?
        .to_owned();
    let local_path = str_arg(args, "local_path")
        .ok_or_else(|| "missing `local_path`".to_owned())?
        .to_owned();
    let overwrite = if args
        .get("overwrite")
        .and_then(Value::as_bool)
        .unwrap_or(false)
    {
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
        caller.clone(),
        None,
    )
    .await?;
    Ok(vec![text_content(&pretty(&val))])
}

async fn call_screenshot_tool(
    args: &Value,
    caller: &CallerIdentity,
) -> Result<Vec<Value>, String> {
    let target = str_arg(args, "target").unwrap_or("peer").to_owned();
    let max_width = args
        .get("max_width")
        .and_then(Value::as_u64)
        .map(|v| v as u32)
        .or(Some(1280));
    let region = parse_region_arg(args)?;
    let save_path = str_arg(args, "save_path").map(PathBuf::from);

    let mut val = call_daemon_as(
        IpcCommand::Screenshot {
            target,
            region,
            max_width,
        },
        caller.clone(),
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

async fn call_ui_tree_tool(args: &Value, caller: &CallerIdentity) -> Result<Vec<Value>, String> {
    let target = str_arg(args, "target").unwrap_or("peer").to_owned();
    let max_depth = args
        .get("max_depth")
        .and_then(Value::as_u64)
        .map(|v| v.min(u64::from(u16::MAX)) as u16);
    let include_invisible = args
        .get("include_invisible")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let val = call_daemon_as(
        IpcCommand::UiTree {
            target,
            max_depth,
            include_invisible,
        },
        caller.clone(),
        None,
    )
    .await?;
    Ok(vec![text_content(&pretty(&val))])
}

async fn call_ui_action_tool(args: &Value, caller: &CallerIdentity) -> Result<Vec<Value>, String> {
    let target = str_arg(args, "target").unwrap_or("peer").to_owned();
    let action = str_arg(args, "action").ok_or_else(|| "missing `action`".to_owned())?;
    let index = args
        .get("index")
        .and_then(Value::as_u64)
        .unwrap_or(0)
        .min(u64::from(u32::MAX)) as u32;

    let ui_action = match action.to_ascii_lowercase().as_str() {
        "click_node" => AgentUiAction::ClickNode {
            view_id: str_arg(args, "view_id").map(ToOwned::to_owned),
            text: str_arg(args, "text").map(ToOwned::to_owned),
            content_desc: str_arg(args, "content_desc").map(ToOwned::to_owned),
            index,
        },
        "set_text" => AgentUiAction::SetText {
            view_id: str_arg(args, "view_id").map(ToOwned::to_owned),
            text: str_arg(args, "text").map(ToOwned::to_owned),
            content_desc: str_arg(args, "content_desc").map(ToOwned::to_owned),
            value: str_arg(args, "value")
                .ok_or_else(|| "missing `value` for action='set_text'".to_owned())?
                .to_owned(),
            index,
        },
        "scroll_node" => {
            let dir = str_arg(args, "direction")
                .map(parse_ui_scroll_direction)
                .transpose()?
                .unwrap_or(UiScrollDirection::Forward);
            AgentUiAction::ScrollNode {
                view_id: str_arg(args, "view_id").map(ToOwned::to_owned),
                text: str_arg(args, "text").map(ToOwned::to_owned),
                content_desc: str_arg(args, "content_desc").map(ToOwned::to_owned),
                direction: dir,
                index,
            }
        }
        "global_action" => {
            let g = str_arg(args, "global_action")
                .ok_or_else(|| "missing `global_action`".to_owned())?;
            AgentUiAction::GlobalAction {
                action: parse_global_action(g)?,
            }
        }
        "open_app" => AgentUiAction::OpenApp {
            package: str_arg(args, "package")
                .ok_or_else(|| "missing `package` for action='open_app'".to_owned())?
                .to_owned(),
        },
        "open_url" => AgentUiAction::OpenUrl {
            url: str_arg(args, "url")
                .ok_or_else(|| "missing `url` for action='open_url'".to_owned())?
                .to_owned(),
        },
        "pinch" => AgentUiAction::Pinch {
            center_x_px: req_num(args, "x")?,
            center_y_px: req_num(args, "y")?,
            start_distance_px: req_num(args, "start_distance")?,
            end_distance_px: req_num(args, "end_distance")?,
            duration_ms: args
                .get("duration_ms")
                .and_then(Value::as_u64)
                .map_or(300, |v| v.clamp(50, 5_000) as u32),
        },
        other => return Err(format!("unknown ui action `{other}`")),
    };

    let val = call_daemon_as(
        IpcCommand::Action {
            target,
            action: AgentAction::UiAction(ui_action),
        },
        caller.clone(),
        None,
    )
    .await?;
    Ok(vec![text_content(&pretty(&val))])
}

async fn call_pointer_tool(args: &Value, caller: &CallerIdentity) -> Result<Vec<Value>, String> {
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

    let val = call_daemon_as(
        IpcCommand::Action {
            target,
            action: AgentAction::Pointer(ptr_action),
        },
        caller.clone(),
        None,
    )
    .await?;
    Ok(vec![text_content(&pretty(&val))])
}

async fn call_keyboard_tool(args: &Value, caller: &CallerIdentity) -> Result<Vec<Value>, String> {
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

    let val = call_daemon_as(
        IpcCommand::Action {
            target,
            action: AgentAction::Keyboard(kb_action),
        },
        caller.clone(),
        None,
    )
    .await?;
    Ok(vec![text_content(&pretty(&val))])
}

async fn call_clipboard_tool(
    args: &Value,
    caller: &CallerIdentity,
) -> Result<Vec<Value>, String> {
    let target = str_arg(args, "target").unwrap_or("peer").to_owned();
    let action = str_arg(args, "action").ok_or_else(|| "missing `action`".to_owned())?;
    let mime_type = str_arg(args, "mime_type")
        .unwrap_or("text/plain")
        .to_owned();

    let val = match action.to_ascii_lowercase().as_str() {
        "read" => {
            call_daemon_as(
                IpcCommand::Action {
                    target,
                    action: AgentAction::ClipboardRead { mime_type },
                },
                caller.clone(),
                None,
            )
            .await?
        }
        "write" => {
            let text = str_arg(args, "text")
                .ok_or_else(|| "missing `text` for clipboard write".to_owned())?
                .to_owned();
            call_daemon_as(
                IpcCommand::Action {
                    target,
                    action: AgentAction::ClipboardWrite {
                        mime_type,
                        bytes: text.into_bytes(),
                    },
                },
                caller.clone(),
                None,
            )
            .await?
        }
        "paste" => call_daemon_as(IpcCommand::PasteClipboard { mime_type }, caller.clone(), None).await?,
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
            "description": "List local and connected devices compactly. Use the returned target (fp:... pins a peer) for commands. Request full details for layout, updates, offline roster and SSH.",
            "inputSchema": {
                "type": "object",
                "properties": {"full":{"type":"boolean","default":false}},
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
            "name": "unbezel_ui_tree",
            "description": "Inspect the active semantic UI accessibility hierarchy (view IDs, text, content descriptions, bounds, clickable/editable flags, and foreground package) on a supported peer such as Android (Default Accessibility Mode or built-in Enhanced Mode fallback).",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "target": { "type": "string", "description": "Device target: 'local', 'peer', or device ID (default: 'peer')." },
                    "max_depth": { "type": "integer", "description": "Optional max tree depth to traverse (default: 12)." },
                    "include_invisible": { "type": "boolean", "description": "Include nodes marked not visible to user (default: false)." }
                }
            }
        }),
        json!({
            "name": "unbezel_ui_action",
            "description": "Perform semantic UI and device actions on a supported peer (such as Android): click/type/scroll by accessibility node selector (view_id/text/content_desc), trigger global device actions (back/home/recents/notifications/quick_settings/lock_screen/power_dialog/wake_screen), launch an app or URL, or perform a two-finger pinch gesture.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "target": { "type": "string", "description": "Device target: 'local', 'peer', or device ID (default: 'peer')." },
                    "action": { "type": "string", "enum": ["click_node", "set_text", "scroll_node", "global_action", "open_app", "open_url", "pinch"] },
                    "view_id": { "type": "string", "description": "Android resource-id selector (exact or suffix match, e.g. 'com.app:id/login' or 'login')." },
                    "text": { "type": "string", "description": "Visible text selector (exact or substring match)." },
                    "content_desc": { "type": "string", "description": "Accessibility contentDescription selector." },
                    "value": { "type": "string", "description": "Text value to set for action='set_text'." },
                    "index": { "type": "integer", "description": "Zero-based match index when multiple nodes match (default: 0)." },
                    "direction": { "type": "string", "enum": ["forward", "backward"], "description": "Scroll direction for action='scroll_node'." },
                    "global_action": { "type": "string", "enum": ["back", "home", "recents", "notifications", "quick_settings", "lock_screen", "power_dialog", "wake_screen"] },
                    "package": { "type": "string", "description": "Target Android package name for action='open_app'." },
                    "url": { "type": "string", "description": "Target URL or deep link for action='open_url'." },
                    "x": { "type": "number", "description": "Pinch center X coordinate in pixels." },
                    "y": { "type": "number", "description": "Pinch center Y coordinate in pixels." },
                    "start_distance": { "type": "number", "description": "Initial two-finger separation in pixels for action='pinch'." },
                    "end_distance": { "type": "number", "description": "Final two-finger separation in pixels for action='pinch'." },
                    "duration_ms": { "type": "integer", "description": "Gesture duration in milliseconds for action='pinch' (default: 300)." }
                },
                "required": ["action"]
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
        json!({
            "name": "unbezel_capabilities",
            "description": "Check effective permissions, file_access.read/write roots and MCP/daemon versions. Empty policy roots mean inbox only on native desktop. Never assume unrestricted access. Use inspect to check target task support.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "target": { "type": "string", "description": "Device target: 'local', device ID, or 'ssh:<host>'." }
                }
            }
        }),
        json!({
            "name": "unbezel_exec",
            "description": "Execute once. Check ok/status and exit_code. Background jobs and one-use secret references require a native desktop with command permission. Query task_list after disconnect instead of retrying. Credentialed commands suppress both output streams.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "target": { "type": "string", "description": "Device ID, fp:<fingerprint>, local, or ssh:<host> (synchronous only)." },
                    "command": { "type": "string", "description": "Command line. Never interpolate credentials here." },
                    "background": {"type":"boolean","default":false,"description":"Return a task_id immediately. Default timeout 1 hour, maximum 24 hours."},
                    "secret_env":{"type":"object","maxProperties":8,"additionalProperties":{"type":"string","pattern":"^secret://[A-Za-z0-9_-]+$"},"description":"Map environment variable names to one-use references from ctl secret-put. Never pass plaintext."},
                    "cwd": { "type": "string", "description": "Optional working directory on the target." },
                    "timeout_ms": { "type": "integer", "description": "Timeout in milliseconds (sync default 30000, background default 3600000)." },
                    "use_shell": { "type": "boolean", "description": "Execute via OS shell (default true)." }
                },
                "required": ["target", "command"], "additionalProperties":false
            }
        }),
        task_tool(
            "unbezel_inspect",
            "Probe authorized desktop hostname, model, OS, architecture, CPU, RAM, free system disk, account and fingerprint.",
            false,
        ),
        task_tool(
            "unbezel_task_list",
            "List your running and recent jobs on a desktop, including after reconnect. No command bodies or output.",
            false,
        ),
        task_tool(
            "unbezel_task_status",
            "Read status, duration, exit code and available output cursor range. Poll until done.",
            true,
        ),
        task_tool(
            "unbezel_task_output",
            "Read ordered stdout/stderr chunks. Pass next_cursor on the next call. Check truncated and has_more.",
            true,
        ),
        task_tool(
            "unbezel_task_cancel",
            "Request cancellation of your task. Poll status until done.",
            true,
        ),
        json!({
            "name": "unbezel_file_push",
            "description": "Push a local file to an authorized path on a paired QUIC peer (Lane-3 BLAKE3 verified) or SSH host.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "target": { "type": "string", "description": "Target device ID or 'ssh:<host>'." },
                    "local_path": { "type": "string", "description": "Path to the local source file." },
                    "remote_path": { "type": "string", "description": "Destination path inside an authorized directory on the target." },
                    "overwrite": { "type": "boolean", "description": "Whether to overwrite an existing destination file (default false)." }
                },
                "required": ["target", "local_path", "remote_path"]
            }
        }),
        json!({
            "name": "unbezel_file_pull",
            "description": "Pull a file from an authorized path on a paired QUIC peer (Lane-3 BLAKE3 verified) or SSH host to a local destination.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "target": { "type": "string", "description": "Target device ID or 'ssh:<host>'." },
                    "remote_path": { "type": "string", "description": "Source file path inside an authorized directory on the target." },
                    "local_path": { "type": "string", "description": "Local destination path." },
                    "overwrite": { "type": "boolean", "description": "Whether to overwrite an existing local file (default false)." }
                },
                "required": ["target", "remote_path", "local_path"]
            }
        }),
        json!({
            "name": "unbezel_ssh_hosts",
            "description": "List concrete SSH host aliases discovered from the local user's ~/.ssh/config.",
            "inputSchema": {
                "type": "object",
                "properties": {}
            }
        }),
        json!({
            "name": "unbezel_activity",
            "description": "Inspect recent privacy-safe activity audit records (caller, target, operation, account, transport, outcome).",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "limit": { "type": "integer", "description": "Maximum records to return (default 100)." }
                }
            }
        }),
        json!({
            "name": "unbezel_logs",
            "description": "Fetch strictly Unbezel-only diagnostic telemetry (QUIC RTT, pointer tx/rx rates, coalescing, hook/inject p99 latency, macOS tap fallback/timeout counters, Windows UIPI & elevated helper status) and recent privacy-safe Unbezel internal logs from the local machine or a connected personal/shared QUIC peer. Never exposes arbitrary OS files, keystrokes, or clipboard content.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "target": { "type": "string", "description": "Target device: 'local', 'peer', or a connected device ID (default: 'local')." },
                    "limit": { "type": "integer", "description": "Maximum Unbezel log entries to return (0-500, default: 120)." },
                    "include_diagnostics": { "type": "boolean", "description": "Whether to include structured DiagnosticsSnapshot counters & latency stats (default: true)." }
                }
            }
        }),
    ]
}

fn task_tool(name: &str, description: &str, needs_id: bool) -> Value {
    let mut schema = json!({
        "type":"object","additionalProperties":false,
        "properties":{"target":{"type":"string","description":"local, device ID or fp:<fingerprint> from peers."}},
        "required":["target"]
    });
    if needs_id {
        schema["properties"]["task_id"] = json!({"type":"string"});
        schema["required"] = json!(["target", "task_id"]);
    }
    if name == "unbezel_task_output" {
        schema["properties"]["cursor"] = json!({"type":"integer","minimum":0,"default":0});
        schema["properties"]["limit"] =
            json!({"type":"integer","minimum":1,"maximum":16,"default":16});
    }
    json!({"name":name,"description":description,"inputSchema":schema})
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
        let mut caller = CallerIdentity {
            caller_id: "mcp:default".to_owned(),
            kind: CallerKind::McpClient,
            label: None,
        };
        let init = handle_jsonrpc_message(
            json!({
                "jsonrpc": "2.0",
                "id": 1,
                "method": "initialize",
                "params": { "clientInfo": { "name": "T3 Code" } }
            }),
            &mut caller,
        )
        .await
        .expect("init response");
        assert_eq!(init["result"]["protocolVersion"], MCP_PROTOCOL_VERSION);
        assert_eq!(init["result"]["serverInfo"]["name"], "unbezel");
        assert_eq!(caller.caller_id, "mcp:t3-code");

        let notif = handle_jsonrpc_message(
            json!({
                "jsonrpc": "2.0",
                "method": "notifications/initialized"
            }),
            &mut caller,
        )
        .await;
        assert!(notif.is_none());

        let list = handle_jsonrpc_message(
            json!({
                "jsonrpc": "2.0",
                "id": 2,
                "method": "tools/list",
                "params": {}
            }),
            &mut caller,
        )
        .await
        .expect("tools list");
        let tools = list["result"]["tools"].as_array().expect("tools array");
        assert_eq!(tools.len(), 21);
        assert!(tools.iter().any(|t| t["name"] == "unbezel_logs"));
        assert!(tools.iter().any(|t| t["name"] == "unbezel_ui_tree"));
        assert!(tools.iter().any(|t| t["name"] == "unbezel_ui_action"));
    }
}

#[cfg(test)]
mod desktop_tests {
    use super::*;
    #[test]
    fn compact_peers_and_managed_commands_are_explicit() {
        assert!(matches!(
            desktop_request("unbezel_peers", &json!({})),
            Ok(IpcCommand::PeerSummary)
        ));
        assert!(matches!(
            desktop_request("unbezel_peers", &json!({"full":true})),
            Ok(IpcCommand::Peers)
        ));
        let mut args = json!({"target":"desk","command":"echo hi"});
        assert!(matches!(
            desktop_request("unbezel_exec", &args),
            Ok(IpcCommand::ExecCommand { .. })
        ));
        args["background"] = json!(true);
        assert!(matches!(
            desktop_request("unbezel_exec", &args),
            Ok(IpcCommand::Task {
                operation: TaskOperation::Start {
                    background: true,
                    ..
                },
                ..
            })
        ));
        args["secret_env"] = json!({"EXAMPLE":"plaintext"});
        let err = desktop_request("unbezel_exec", &args).unwrap_err();
        assert!(!err.contains("plaintext"));
        assert!(desktop_request("unbezel_task_status", &json!({"target":"desk"})).is_err());
    }

    #[test]
    fn command_failure_is_a_tool_error_but_a_successful_status_query_is_not() {
        let failed =
            json!({"outcome":"completed","ok":false,"status":"command_failed","exit_code":3});
        let response = desktop_response("unbezel_exec", Ok(failed.clone()));
        assert_eq!(response["isError"], true);
        assert_eq!(response["structuredContent"]["exit_code"], 3);
        assert_eq!(
            desktop_response("unbezel_task_status", Ok(failed))["isError"],
            false
        );
        let offline = desktop_response("unbezel_exec", Err("device_offline: no peer".into()));
        assert_eq!(offline["structuredContent"]["status"], "transport_error");
    }
}
