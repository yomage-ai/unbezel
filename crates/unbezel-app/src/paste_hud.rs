//! A non-activating progress window stays visible while Finder or Explorer has focus.
use std::{
    sync::{Arc, atomic::Ordering},
    time::{Duration, Instant},
};

use cpui::{Options, Rect, Ui, Window};
use unbezel_platform::traits::FilePasteOutcome;
use unbezel_runtime::FilePasteProgress;

use crate::state::{AppSnapshot, format_bytes};

pub(crate) fn window() -> Window {
    Window::named("unbezel_file_paste")
}

const WIDTH: f32 = 340.0;
const HEIGHT: f32 = 90.0;

fn position(area: Rect) -> (f32, f32) {
    (
        area.x + (area.w - WIDTH - 16.0).max(0.0),
        area.y + (area.h - HEIGHT - 16.0).max(0.0),
    )
}

pub(crate) fn options(snap: &AppSnapshot) -> Options {
    let (x, y) = position(crate::notify_hud::logical_fallback_area(
        snap.local_device.as_ref().map(|d| d.display),
    ));
    crate::desktop_window("Unbezel 文件粘贴")
        .size(WIDTH, HEIGHT)
        .position(x, y)
        .always_on_top(true)
        .decorations(false)
        .transparent(true)
        .resizable(false)
        .focused(false)
        .skip_taskbar(true)
}

pub(crate) struct PasteHud {
    progress: Arc<FilePasteProgress>,
    placed: bool,
    finished: Option<Instant>,
}

impl PasteHud {
    pub(crate) fn new(progress: Arc<FilePasteProgress>) -> Self {
        Self {
            progress,
            placed: false,
            finished: None,
        }
    }

    fn status(&self) -> (String, Option<f64>) {
        let total = self.progress.total;
        let received = self.progress.meter.bytes.load(Ordering::Relaxed).min(total);
        match self.progress.outcome.get() {
            Some(FilePasteOutcome::ReadyToPaste) => {
                ("文件已就绪，请在目标位置再按一次 ⌘V".into(), Some(1.0))
            }
            Some(FilePasteOutcome::Delivered) => ("文件已接收".into(), Some(1.0)),
            Some(FilePasteOutcome::Replaced) => ("剪贴板已更新，已取消本次粘贴".into(), None),
            Some(FilePasteOutcome::Failed) => ("接收失败，请在来源设备重新复制".into(), None),
            None if total == 0 || received == 0 => ("正在准备粘贴文件…".into(), None),
            None if received == total => ("正在校验文件…".into(), Some(1.0)),
            None => (
                format!(
                    "正在接收文件  {} / {}",
                    format_bytes(received),
                    format_bytes(total)
                ),
                Some(received as f64 / total as f64),
            ),
        }
    }

    pub(crate) fn content(&self, ui: &mut Ui<'_>) {
        let (label, fraction) = self.status();
        ui.text(label).font_semibold().text_size(14).truncate();
        if fraction.is_some() || self.progress.outcome.get().is_none() {
            ui.progress(fraction).w_fill();
        }
    }

    pub(crate) fn render(&mut self, ui: &mut Ui<'_>) -> bool {
        if !self.placed
            && let Some(screen) = ui.monitors().first()
        {
            let (x, y) = position(screen.work_area);
            ui.set_window_position(x, y);
            self.placed = true;
        }
        let theme = ui.theme();
        ui.column().w_fill().p(8).children(|ui| {
            ui.column()
                .w_fill()
                .px(16)
                .py(12)
                .gap(8)
                .rounded(14)
                .bg(theme.surface)
                .border(1, theme.border)
                .shadow(8, 2, crate::a_card_shadow())
                .children(|ui| self.content(ui));
        });
        if let Some(result) = self.progress.outcome.get() {
            let ttl = if *result == FilePasteOutcome::Delivered {
                1
            } else {
                7
            };
            if self.finished.get_or_insert_with(Instant::now).elapsed() >= Duration::from_secs(ttl)
            {
                return true;
            }
        }
        ui.request_repaint_after(Duration::from_millis(100));
        false
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    impl cpui::App for PasteHud {
        fn ui(&mut self, ui: &mut Ui<'_>) {
            assert!(!self.render(ui));
        }
    }

    #[test]
    fn progress_tracks_bytes_until_verified_and_only_prompts_on_deferred_paste() {
        let mut ctx = cpui::Context::new(crate::unbezel_theme());
        let mut surface = cpui::Offscreen::new(WIDTH, HEIGHT, 1.0).unwrap();
        for outcome in [
            FilePasteOutcome::ReadyToPaste,
            FilePasteOutcome::Replaced,
            FilePasteOutcome::Delivered,
            FilePasteOutcome::Failed,
        ] {
            let progress = Arc::new(FilePasteProgress {
                total: 4096,
                meter: Arc::default(),
                outcome: Arc::default(),
            });
            let mut hud = PasteHud::new(progress.clone());
            assert_eq!(hud.status().1, None);
            ctx.frame(&mut surface, &mut hud);
            progress.meter.bytes.store(1024, Ordering::Relaxed);
            assert_eq!(hud.status().1, Some(0.25));
            ctx.frame(&mut surface, &mut hud);
            progress.meter.bytes.store(4096, Ordering::Relaxed);
            assert!(hud.status().0.contains("校验"));
            ctx.frame(&mut surface, &mut hud);
            progress.outcome.set(outcome).unwrap();
            ctx.frame(&mut surface, &mut hud);
            assert_eq!(
                hud.status().0.contains("⌘V"),
                outcome == FilePasteOutcome::ReadyToPaste
            );
            assert!(hud.finished.is_some());
        }
    }
}
