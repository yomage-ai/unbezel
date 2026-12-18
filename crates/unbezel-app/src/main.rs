#![recursion_limit = "256"]
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod backend;
mod config;

use std::sync::Arc;

use serde_json::json;
use tao::{
    dpi::LogicalSize,
    event::{Event, StartCause, WindowEvent},
    event_loop::{ControlFlow, EventLoopBuilder},
    window::WindowBuilder,
};
use tray_icon::{
    Icon, TrayIcon, TrayIconBuilder, TrayIconEvent,
    menu::{Menu, MenuEvent, MenuItem, PredefinedMenuItem},
};
use wry::{DragDropEvent, WebViewBuilder};

use crate::backend::{LaunchOptions, TraySnapshot, UiCommand, UiPushEvent, spawn_backend};

const APP_HTML_TEMPLATE: &str = include_str!("../ui/index.html");
const BRAND_LOGO_LIGHT_SVG: &str = include_str!("../../../assets/brand/logo/horizontal.svg");
const BRAND_LOGO_DARK_SVG: &str = include_str!("../../../assets/brand/logo/horizontal-white.svg");

#[cfg(target_os = "macos")]
const TRAY_ICON_PNG: &[u8] = include_bytes!("../../../assets/brand/tray/UnbezelTemplate@2x.png");
#[cfg(not(target_os = "macos"))]
const TRAY_ICON_PNG: &[u8] = include_bytes!("../../../assets/brand/tray/black-32.png");

const MENU_ID_SHOW: &str = "tray_show";
const MENU_ID_TOGGLE_LISTEN: &str = "tray_toggle_listen";
const MENU_ID_ESCAPE: &str = "tray_escape";
const MENU_ID_STOP_ALL: &str = "tray_stop_all";
const MENU_ID_QUIT: &str = "tray_quit";

struct NativeTray {
    icon: TrayIcon,
    item_status: MenuItem,
    item_toggle_listen: MenuItem,
    item_stop_all: MenuItem,
    listening: bool,
}

impl NativeTray {
    fn build() -> Option<Self> {
        let icon = decode_tray_icon(TRAY_ICON_PNG)?;
        let menu = Menu::new();

        let item_status = MenuItem::with_id("tray_status", "Unbezel · 正在初始化", false, None);
        let item_show = MenuItem::with_id(MENU_ID_SHOW, "打开桌面空间", true, None);
        let item_toggle_listen =
            MenuItem::with_id(MENU_ID_TOGGLE_LISTEN, "启动多机监听", true, None);
        let item_escape =
            MenuItem::with_id(MENU_ID_ESCAPE, "紧急收回焦点（双击 Esc）", true, None);
        let item_stop_all = MenuItem::with_id(MENU_ID_STOP_ALL, "断开全部连接", false, None);
        let item_quit = MenuItem::with_id(MENU_ID_QUIT, "退出 Unbezel", true, None);

        let _ = menu.append(&item_status);
        let _ = menu.append(&PredefinedMenuItem::separator());
        let _ = menu.append(&item_show);
        let _ = menu.append(&item_toggle_listen);
        let _ = menu.append(&item_escape);
        let _ = menu.append(&item_stop_all);
        let _ = menu.append(&PredefinedMenuItem::separator());
        let _ = menu.append(&item_quit);

        let builder = TrayIconBuilder::new()
            .with_menu(Box::new(menu))
            .with_tooltip("Unbezel — 多设备桌面空间");

        #[cfg(target_os = "macos")]
        let builder = builder.with_icon_templated(icon);
        #[cfg(not(target_os = "macos"))]
        let builder = builder.with_icon(icon);

        let tray = builder.build().ok()?;
        Some(Self {
            icon: tray,
            item_status,
            item_toggle_listen,
            item_stop_all,
            listening: false,
        })
    }

    fn sync(&mut self, snap: &TraySnapshot) {
        self.listening = snap.listening;
        self.item_status.set_text(&snap.status_text);
        self.item_toggle_listen.set_text(if snap.listening {
            "停止监听"
        } else {
            "启动多机监听"
        });
        self.item_stop_all
            .set_enabled(snap.listening || snap.connected_count > 0);
        let _ = self.icon.set_tooltip(Some(&snap.tooltip));
    }
}

fn decode_tray_icon(bytes: &[u8]) -> Option<Icon> {
    let mut decoder = png::Decoder::new(bytes);
    decoder.set_transformations(png::Transformations::EXPAND | png::Transformations::ALPHA);
    let mut reader = decoder.read_info().ok()?;
    let mut buf = vec![0u8; reader.output_buffer_size()];
    let info = reader.next_frame(&mut buf).ok()?;
    let frame = &buf[..info.buffer_size()];
    let rgba = match info.color_type {
        png::ColorType::Rgba => frame.to_vec(),
        png::ColorType::Rgb => {
            let mut out = Vec::with_capacity((info.width * info.height * 4) as usize);
            for chunk in frame.as_chunks::<3>().0 {
                out.extend_from_slice(&[chunk[0], chunk[1], chunk[2], 255]);
            }
            out
        }
        png::ColorType::GrayscaleAlpha => {
            let mut out = Vec::with_capacity((info.width * info.height * 4) as usize);
            for chunk in frame.as_chunks::<2>().0 {
                out.extend_from_slice(&[chunk[0], chunk[0], chunk[0], chunk[1]]);
            }
            out
        }
        png::ColorType::Grayscale => {
            let mut out = Vec::with_capacity((info.width * info.height * 4) as usize);
            for &g in frame {
                out.extend_from_slice(&[g, g, g, 255]);
            }
            out
        }
        png::ColorType::Indexed => return None,
    };
    Icon::from_rgba(rgba, info.width, info.height).ok()
}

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

#[allow(clippy::too_many_lines)]
fn main() {
    let launch_opts = parse_launch_options();
    let event_loop = EventLoopBuilder::<UiPushEvent>::with_user_event().build();
    let proxy = event_loop.create_proxy();

    let menu_proxy = proxy.clone();
    MenuEvent::set_event_handler(Some(Arc::new(move |ev: MenuEvent| {
        let _ = menu_proxy.send_event(UiPushEvent::TrayMenu(ev.id().0.clone()));
    })));

    let tray_proxy = proxy.clone();
    TrayIconEvent::set_event_handler(Some(move |ev: TrayIconEvent| {
        if matches!(ev, TrayIconEvent::DoubleClick { .. }) {
            let _ = tray_proxy.send_event(UiPushEvent::TrayIconActivate);
        }
    }));

    let backend_tx = spawn_backend(proxy.clone(), launch_opts);

    let window = WindowBuilder::new()
        .with_title("Unbezel")
        .with_inner_size(LogicalSize::new(1180.0_f64, 780.0_f64))
        .with_min_inner_size(LogicalSize::new(920.0_f64, 620.0_f64))
        .build(&event_loop)
        .expect("build Unbezel window");

    let html = APP_HTML_TEMPLATE
        .replace("<!--UNBEZEL_LOGO_LIGHT_SVG-->", BRAND_LOGO_LIGHT_SVG)
        .replace("<!--UNBEZEL_LOGO_DARK_SVG-->", BRAND_LOGO_DARK_SVG);

    let ipc_tx = backend_tx.clone();
    let dnd_tx = backend_tx.clone();
    let dnd_proxy = proxy;

    let webview = WebViewBuilder::new()
        .with_html(html)
        .with_ipc_handler(move |req| {
            let body = req.body();
            if let Ok(cmd) = serde_json::from_str::<UiCommand>(body) {
                let _ = ipc_tx.send(cmd);
            }
        })
        .with_drag_drop_handler(move |ev| {
            match ev {
                DragDropEvent::Enter { paths, .. } => {
                    let _ = dnd_tx.send(UiCommand::BeginFileDrag {
                        count: paths.len(),
                    });
                }
                DragDropEvent::Leave => {
                    let msg = json!({ "state": "leave", "count": 0 }).to_string();
                    let _ = dnd_proxy.send_event(UiPushEvent::DragDropJson(msg));
                    let _ = dnd_tx.send(UiCommand::CancelFileDrag);
                }
                DragDropEvent::Drop { paths, .. } => {
                    let msg = json!({ "state": "drop", "count": paths.len() }).to_string();
                    let _ = dnd_proxy.send_event(UiPushEvent::DragDropJson(msg));
                    let path_strings: Vec<String> = paths
                        .into_iter()
                        .map(|p| p.display().to_string())
                        .collect();
                    if path_strings.is_empty() {
                        let _ = dnd_tx.send(UiCommand::CancelFileDrag);
                    } else {
                        let _ = dnd_tx.send(UiCommand::DropPinnedFiles {
                            paths: path_strings,
                        });
                    }
                }
                _ => {}
            }
            true
        })
        .build(&window)
        .expect("build Unbezel webview");

    let mut tray: Option<NativeTray> = None;
    let mut pending_tray_sync: Option<TraySnapshot> = None;
    let mut minimize_to_tray = true;

    event_loop.run(move |event, _, control_flow| {
        *control_flow = ControlFlow::Wait;

        match event {
            Event::NewEvents(StartCause::Init) => {
                tray = NativeTray::build();
                if let (Some(t), Some(snap)) = (tray.as_mut(), pending_tray_sync.take()) {
                    t.sync(&snap);
                }
            }
            Event::Reopen { .. }
            | Event::UserEvent(
                UiPushEvent::TrayIconActivate | UiPushEvent::AttentionPendingInbound,
            ) => {
                window.set_visible(true);
                window.set_focus();
            }
            Event::WindowEvent {
                event: WindowEvent::CloseRequested,
                ..
            } => {
                if minimize_to_tray && tray.is_some() {
                    window.set_visible(false);
                    let _ = backend_tx.send(UiCommand::NotifyMinimizedToTray);
                } else {
                    let _ = backend_tx.send(UiCommand::StopSession);
                    *control_flow = ControlFlow::Exit;
                }
            }
            Event::UserEvent(UiPushEvent::Json(json_str)) => {
                let script =
                    format!("window.__unbezelReceive && window.__unbezelReceive({json_str});");
                let _ = webview.evaluate_script(&script);
            }
            Event::UserEvent(UiPushEvent::DragDropJson(json_str)) => {
                let script =
                    format!("window.__unbezelDragDrop && window.__unbezelDragDrop({json_str});");
                let _ = webview.evaluate_script(&script);
            }
            Event::UserEvent(UiPushEvent::TraySync(snap)) => {
                minimize_to_tray = snap.minimize_to_tray;
                if let Some(ref mut t) = tray {
                    t.sync(&snap);
                } else {
                    pending_tray_sync = Some(snap);
                }
            }
            Event::UserEvent(UiPushEvent::TrayMenu(id)) => match id.as_str() {
                MENU_ID_SHOW => {
                    window.set_visible(true);
                    window.set_focus();
                }
                MENU_ID_TOGGLE_LISTEN => {
                    let is_listening = tray.as_ref().is_some_and(|t| t.listening);
                    if is_listening {
                        let _ = backend_tx.send(UiCommand::StopListen);
                    } else {
                        let _ = backend_tx.send(UiCommand::StartListen { port: Some(0) });
                    }
                }
                MENU_ID_ESCAPE => {
                    let _ = backend_tx.send(UiCommand::EmergencyEscape);
                }
                MENU_ID_STOP_ALL => {
                    let _ = backend_tx.send(UiCommand::StopSession);
                }
                MENU_ID_QUIT => {
                    let _ = backend_tx.send(UiCommand::StopSession);
                    tray = None;
                    *control_flow = ControlFlow::Exit;
                }
                _ => {}
            },
            _ => {}
        }
    });
}
