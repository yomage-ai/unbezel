//! Reusable executor for local and remote [`AgentAction`] automation commands.

use std::{sync::Arc, time::Duration};

use unbezel_platform::{ClipboardBackend, InputInjector};
use unbezel_proto::{
    AgentAction, AgentActionResponse, AgentKeyboardAction, AgentPointerAction, ButtonState,
    KeyState,
};

/// Executes an [`AgentAction`] against the provided OS injector and clipboard backend.
pub async fn execute_agent_action(
    request_id: u64,
    action: AgentAction,
    injector: Arc<dyn InputInjector>,
    clipboard: Arc<dyn ClipboardBackend>,
) -> AgentActionResponse {
    match run_action(action, injector, clipboard).await {
        Ok(clipboard_bytes) => AgentActionResponse {
            request_id,
            ok: true,
            error: None,
            clipboard_bytes,
        },
        Err(error) => AgentActionResponse {
            request_id,
            ok: false,
            error: Some(error),
            clipboard_bytes: None,
        },
    }
}

async fn run_action(
    action: AgentAction,
    injector: Arc<dyn InputInjector>,
    clipboard: Arc<dyn ClipboardBackend>,
) -> Result<Option<Vec<u8>>, String> {
    match action {
        AgentAction::Pointer(ptr_action) => {
            exec_pointer(ptr_action, injector).await?;
            Ok(None)
        }
        AgentAction::Keyboard(kb_action) => {
            exec_keyboard(kb_action, injector).await?;
            Ok(None)
        }
        AgentAction::ClipboardRead { mime_type } => {
            let bytes = tokio::task::spawn_blocking(move || clipboard.read_local_bytes(&mime_type))
                .await
                .map_err(|e| format!("clipboard read task panicked: {e}"))?
                .map_err(|e| e.to_string())?;
            Ok(Some(bytes))
        }
        AgentAction::ClipboardWrite { mime_type, bytes } => {
            tokio::task::spawn_blocking(move || clipboard.write_local_bytes(&mime_type, &bytes))
                .await
                .map_err(|e| format!("clipboard write task panicked: {e}"))?
                .map_err(|e| e.to_string())?;
            Ok(None)
        }
        AgentAction::UiAction(ui_action) => {
            tokio::task::spawn_blocking(move || injector.perform_ui_action(&ui_action))
                .await
                .map_err(|e| format!("ui action task panicked: {e}"))?
                .map_err(|e| e.to_string())?;
            Ok(None)
        }
    }
}

async fn exec_pointer(
    action: AgentPointerAction,
    injector: Arc<dyn InputInjector>,
) -> Result<(), String> {
    match action {
        AgentPointerAction::Move { x_px, y_px } => {
            injector.warp_absolute(x_px, y_px).map_err(|e| e.to_string())
        }
        AgentPointerAction::Click {
            x_px,
            y_px,
            button,
            count,
        } => {
            injector
                .warp_absolute(x_px, y_px)
                .map_err(|e| e.to_string())?;
            tokio::time::sleep(Duration::from_millis(10)).await;
            let clicks = count.max(1);
            for i in 0..clicks {
                injector
                    .mouse_button(button, ButtonState::Down)
                    .map_err(|e| e.to_string())?;
                tokio::time::sleep(Duration::from_millis(12)).await;
                injector
                    .mouse_button(button, ButtonState::Up)
                    .map_err(|e| e.to_string())?;
                if i + 1 < clicks {
                    tokio::time::sleep(Duration::from_millis(25)).await;
                }
            }
            Ok(())
        }
        AgentPointerAction::Drag {
            from_x_px,
            from_y_px,
            to_x_px,
            to_y_px,
            button,
            steps,
        } => {
            injector
                .warp_absolute(from_x_px, from_y_px)
                .map_err(|e| e.to_string())?;
            tokio::time::sleep(Duration::from_millis(10)).await;
            injector
                .mouse_button(button, ButtonState::Down)
                .map_err(|e| e.to_string())?;
            tokio::time::sleep(Duration::from_millis(15)).await;

            let n = steps.clamp(2, 60);
            for i in 1..=n {
                let t = f32::from(i) / f32::from(n);
                let x = from_x_px + (to_x_px - from_x_px) * t;
                let y = from_y_px + (to_y_px - from_y_px) * t;
                injector.warp_absolute(x, y).map_err(|e| e.to_string())?;
                tokio::time::sleep(Duration::from_millis(6)).await;
            }
            injector
                .mouse_button(button, ButtonState::Up)
                .map_err(|e| e.to_string())?;
            Ok(())
        }
        AgentPointerAction::Scroll { x_px, y_px, dx, dy } => {
            if let (Some(x), Some(y)) = (x_px, y_px) {
                injector.warp_absolute(x, y).map_err(|e| e.to_string())?;
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            injector.scroll(dx, dy).map_err(|e| e.to_string())
        }
    }
}

async fn exec_keyboard(
    action: AgentKeyboardAction,
    injector: Arc<dyn InputInjector>,
) -> Result<(), String> {
    match action {
        AgentKeyboardAction::TypeText { text } => {
            tokio::task::spawn_blocking(move || injector.type_text(&text))
                .await
                .map_err(|e| format!("type_text task panicked: {e}"))?
                .map_err(|e| e.to_string())
        }
        AgentKeyboardAction::Press { code } => {
            injector
                .key(code, KeyState::Down)
                .map_err(|e| e.to_string())?;
            tokio::time::sleep(Duration::from_millis(12)).await;
            injector.key(code, KeyState::Up).map_err(|e| e.to_string())
        }
        AgentKeyboardAction::Hotkey { modifiers, key } => {
            for &m in &modifiers {
                injector.key(m, KeyState::Down).map_err(|e| e.to_string())?;
            }
            tokio::time::sleep(Duration::from_millis(12)).await;
            injector
                .key(key, KeyState::Down)
                .map_err(|e| e.to_string())?;
            tokio::time::sleep(Duration::from_millis(12)).await;
            injector.key(key, KeyState::Up).map_err(|e| e.to_string())?;
            for &m in modifiers.iter().rev() {
                injector.key(m, KeyState::Up).map_err(|e| e.to_string())?;
            }
            Ok(())
        }
        AgentKeyboardAction::ReleaseAll => injector.release_all().map_err(|e| e.to_string()),
    }
}
