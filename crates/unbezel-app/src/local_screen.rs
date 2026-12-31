//! Explicit, process-local extended display. No pairing or persisted startup state.
use cpui::{IconName, Sizing, Ui};
use unbezel_platform::virtual_screen::{Side, Status, VirtualScreen};

const DIALOG: &str = "local_virtual_screen";

#[derive(Default)]
pub(super) struct LocalScreen {
    pub(super) open: bool,
    side: Side,
    session: Option<VirtualScreen>,
    error: Option<String>,
}

impl LocalScreen {
    pub(super) fn button(&mut self, ui: &mut Ui<'_>) {
        if !cfg!(any(windows, target_os = "macos")) {
            return;
        }
        let label = match (&self.session, self.side) {
            (None, _) => "虚拟屏幕",
            (Some(_), Side::Left) => "虚拟屏幕 · 左侧",
            (Some(_), Side::Right) => "虚拟屏幕 · 右侧",
        };
        if ui
            .button(label)
            .icon(IconName::Monitor)
            .small()
            .outline()
            .clicked()
        {
            self.open = true;
        }
    }

    pub(super) fn stop(&mut self) {
        if let Some(session) = self.session.take()
            && let Err(error) = session.stop()
        {
            self.error = Some(error);
        }
    }

    pub(super) fn dialog(
        &mut self,
        ui: &mut Ui<'_>,
        backend: &crate::tokio_mpsc::UnboundedSender<crate::UiCommand>,
    ) {
        if std::mem::take(&mut self.open) {
            ui.open_dialog(DIALOG);
        }
        let state = self.session.as_ref().map(VirtualScreen::status);
        if let Some(Status::Failed(message)) = &state {
            self.error = Some(message.clone());
            self.stop();
            ui.toast("虚拟屏幕已停止").description(message).danger();
        }
        let theme = ui.theme();
        ui.dialog(DIALOG).title("本机虚拟屏幕").children(|ui| {
            ui.column().w_fill().gap(14).children(|ui| {
                let active = self.session.is_some();
                if active {
                    let message = match (&state, self.side) {
                        (Some(Status::Starting), _) => {
                            ui.request_repaint();
                            "正在连接虚拟屏幕，等待第一帧…"
                        }
                        (_, Side::Left) => "已开启。从最左侧屏幕向左移入，向右移回。",
                        (_, Side::Right) => "已开启。从最右侧屏幕向右移入，向左移回。",
                    };
                    ui.text(message).font_semibold();
                    ui.text("可拖动窗口跨屏。连按两次 Esc 让指针回到实体屏。")
                        .text_sm()
                        .muted()
                        .w(Sizing::FILL);
                } else {
                    ui.text("把鼠标移过屏幕外沿，在同一块实体屏上查看扩展桌面。往回移即可返回。")
                        .w(Sizing::FILL)
                        .text_sm();
                    ui.row()
                        .w_fill()
                        .items_center()
                        .justify_between()
                        .children(|ui| {
                            ui.text("扩展位置").font_semibold();
                            ui.segmented(&mut self.side)
                                .small()
                                .aria_label("扩展位置")
                                .children(|group| {
                                    group.item(Side::Left, "最左侧");
                                    group.item(Side::Right, "最右侧");
                                });
                        });
                    let note = if cfg!(windows) {
                        "需预装 Virtual Display Driver，保留一块空闲的 MttVDD 显示器。"
                    } else {
                        "需要 macOS 14 或更高版本，并允许 Unbezel 录制屏幕。"
                    };
                    ui.text(note).w(Sizing::FILL).text_sm().muted();
                    if let Some(error) = &self.error {
                        ui.text(error)
                            .w(Sizing::FILL)
                            .text_sm()
                            .text_color(theme.danger);
                    }
                }
                ui.text("仅本次运行有效。关闭虚拟屏幕或退出应用会恢复原来的显示布局。")
                    .w(Sizing::FILL)
                    .text_sm()
                    .muted();
                ui.row().w_fill().gap(8).items_center().children(|ui| {
                    ui.spacer();
                    if ui.button("完成").outline().clicked() {
                        ui.close_dialog(DIALOG);
                    }
                    if active {
                        if ui.button("关闭虚拟屏幕").primary().clicked() {
                            self.stop();
                        }
                    } else if ui.button("开启虚拟屏幕").primary().clicked() {
                        self.error = None;
                        match start_session(self.side, backend) {
                            Ok(session) => self.session = Some(session),
                            Err(error) => self.error = Some(error),
                        }
                        ui.request_repaint();
                    }
                });
            });
        });
    }
}

fn start_session(
    side: Side,
    backend: &crate::tokio_mpsc::UnboundedSender<crate::UiCommand>,
) -> Result<VirtualScreen, String> {
    #[cfg(windows)]
    {
        let tx = backend.clone();
        VirtualScreen::start_with_diagnostics(side, move |event| {
            let level = if event == "window-move-failed" {
                "warn"
            } else {
                "info"
            };
            let _ = tx.send(crate::UiCommand::RecordDiagnosticLog {
                level: level.into(),
                subsystem: "virtual-screen".into(),
                message: format!("virtual screen side={side:?} event={event}"),
            });
        })
    }
    #[cfg(not(windows))]
    {
        let _ = backend;
        VirtualScreen::start(side)
    }
}

#[cfg(all(test, any(windows, target_os = "macos")))]
mod tests {
    use crate::{UiEventSink, UnbezelApp, tokio_mpsc, unbezel_theme};
    use cpui::accesskit::Role;

    #[test]
    fn virtual_screen_dialog_is_reachable_and_opt_in() {
        for (w, h, joined) in [
            (920., 620., false),
            (920., 620., true),
            (1180., 780., false),
        ] {
            let (sink, rx) = UiEventSink::new();
            let (tx, _commands) = tokio_mpsc::unbounded_channel();
            let mut app = UnbezelApp::new(tx, rx, sink);
            app.snap.personal_joined = joined;
            let mut theme = unbezel_theme();
            theme.motion = 0.0;
            let mut ctx = cpui::Context::new(theme);
            let mut surface = cpui::Offscreen::new(w, h, 1.).unwrap();
            for _ in 0..3 {
                ctx.frame(&mut surface, &mut app);
            }
            let nodes = ctx.accessibility().nodes;
            let button = nodes
                .iter()
                .find(|(_, n)| n.role() == Role::Button && n.label() == Some("虚拟屏幕"))
                .unwrap()
                .1
                .bounds()
                .unwrap();
            assert!(button.x0 >= 0. && button.x1 <= f64::from(w));
            let point = (
                f64::midpoint(button.x0, button.x1) as f32,
                f64::midpoint(button.y0, button.y1) as f32,
            );
            for down in [true, false] {
                ctx.input.pointer = Some(point);
                ctx.input.pressed = down;
                ctx.input.released = !down;
                ctx.input.down = down;
                ctx.frame(&mut surface, &mut app);
            }
            for error in [
                None,
                Some("未找到 MttVDD。请先安装 Virtual Display Driver 并配置一块虚拟屏。".into()),
            ] {
                app.local_screen.error = error;
                for _ in 0..3 {
                    ctx.frame(&mut surface, &mut app);
                }
                let nodes = ctx.accessibility().nodes;
                let panel = nodes
                    .iter()
                    .find(|(_, n)| n.role() == Role::Dialog)
                    .unwrap()
                    .1
                    .bounds()
                    .unwrap();
                assert!(panel.y0 >= 0. && panel.y1 <= f64::from(h));
                for label in ["开启虚拟屏幕", "完成"] {
                    let b = nodes
                        .iter()
                        .find(|(_, n)| n.role() == Role::Button && n.label() == Some(label))
                        .unwrap()
                        .1
                        .bounds()
                        .unwrap();
                    assert!(
                        b.x0 >= panel.x0 + 12.
                            && b.x1 <= panel.x1 - 12.
                            && b.y0 >= panel.y0
                            && b.y1 <= panel.y1 - 12.,
                        "{label} {b:?} outside {panel:?}"
                    );
                }
                assert!(app.local_screen.session.is_none());
            }
        }
    }
}
