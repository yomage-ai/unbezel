#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod backend;

use tao::{
    dpi::LogicalSize,
    event::{Event, WindowEvent},
    event_loop::{ControlFlow, EventLoopBuilder},
    window::WindowBuilder,
};
use wry::WebViewBuilder;

use crate::backend::{LaunchOptions, UiCommand, UiPushEvent, spawn_backend};

const APP_HTML_TEMPLATE: &str = include_str!("../ui/index.html");
const BRAND_LOGO_SVG: &str = include_str!("../../../assets/brand/logo/horizontal.svg");

fn parse_launch_options() -> LaunchOptions {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let mut auto_listen = false;
    let mut port: u16 = 0;
    let mut idx = 0;
    while idx < args.len() {
        match args[idx].as_str() {
            "--auto-listen" => auto_listen = true,
            "--port" => {
                if let Some(p) = args.get(idx + 1).and_then(|s| s.parse::<u16>().ok()) {
                    port = p;
                    idx += 1;
                }
            }
            _ => {}
        }
        idx += 1;
    }
    LaunchOptions { auto_listen, port }
}

fn main() {
    let launch_opts = parse_launch_options();
    let event_loop = EventLoopBuilder::<UiPushEvent>::with_user_event().build();
    let proxy = event_loop.create_proxy();
    let backend_tx = spawn_backend(proxy, launch_opts);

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
