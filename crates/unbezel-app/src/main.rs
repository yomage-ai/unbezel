#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod backend;

use tao::{
    dpi::LogicalSize,
    event::{Event, WindowEvent},
    event_loop::{ControlFlow, EventLoopBuilder},
    window::WindowBuilder,
};
use wry::WebViewBuilder;

use crate::backend::{UiCommand, UiPushEvent, spawn_backend};

const APP_HTML_TEMPLATE: &str = include_str!("../ui/index.html");
const BRAND_LOGO_SVG: &str = include_str!("../../../assets/brand/logo/horizontal.svg");

fn main() {
    let event_loop = EventLoopBuilder::<UiPushEvent>::with_user_event().build();
    let proxy = event_loop.create_proxy();
    let backend_tx = spawn_backend(proxy);

    let window = WindowBuilder::new()
        .with_title("Unbezel — Desk Space")
        .with_inner_size(LogicalSize::new(1160.0_f64, 760.0_f64))
        .with_min_inner_size(LogicalSize::new(920.0_f64, 620.0_f64))
        .build(&event_loop)
        .expect("build Unbezel window");

    let html = APP_HTML_TEMPLATE.replace("<!--UNBEZEL_LOGO_SVG-->", BRAND_LOGO_SVG);

    let ipc_tx = backend_tx.clone();
    let webview = WebViewBuilder::new()
        .with_html(html)
        .with_ipc_handler(move |req| {
            let body = req.body();
            if let Ok(cmd) = serde_json::from_str::<UiCommand>(body) {
                let _ = ipc_tx.send(cmd);
            }
        })
        .build(&window)
        .expect("build Unbezel webview");

    event_loop.run(move |event, _, control_flow| {
        *control_flow = ControlFlow::Wait;

        match event {
            Event::WindowEvent {
                event: WindowEvent::CloseRequested,
                ..
            } => {
                let _ = backend_tx.send(UiCommand::StopSession);
                *control_flow = ControlFlow::Exit;
            }
            Event::UserEvent(UiPushEvent::Json(json_str)) => {
                let script = format!(
                    "window.__unbezelReceive && window.__unbezelReceive({json_str});"
                );
                let _ = webview.evaluate_script(&script);
            }
            _ => {}
        }
    });
}
