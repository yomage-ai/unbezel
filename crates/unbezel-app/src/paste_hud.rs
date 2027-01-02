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

const WIDTH: f32 = 392.0;
const HEIGHT: f32 = 116.0;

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

fn transfer_detail(received: u64, total: u64, elapsed: Duration) -> Option<String> {
    if elapsed < Duration::from_millis(300) || received == 0 || received >= total {
        return None;
    }
    let rate = received as f64 / elapsed.as_secs_f64();
    let seconds = ((total - received) as f64 / rate).ceil() as u64;
    let eta = if seconds >= 3600 {
        format!("约 {} 小时 {} 分钟", seconds / 3600, (seconds % 3600) / 60)
    } else if seconds >= 60 {
        format!("约 {} 分钟 {} 秒", seconds / 60, seconds % 60)
    } else {
        format!("约 {seconds} 秒")
    };
    Some(format!(
        "{}/s · 剩余{eta}",
        format_bytes(rate.round() as u64)
    ))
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
            Some(FilePasteOutcome::Saved) => ("已粘贴到原来的访达文件夹".into(), Some(1.0)),
            Some(FilePasteOutcome::Partial) => ("部分文件未保存，请检查目标文件夹".into(), None),
            Some(FilePasteOutcome::Cancelled) => ("已取消粘贴".into(), None),
            Some(FilePasteOutcome::Delivered) => ("文件已接收".into(), Some(1.0)),
            Some(FilePasteOutcome::Replaced) => ("剪贴板已更新，已取消本次粘贴".into(), None),
            Some(FilePasteOutcome::Failed) => ("接收失败，请在来源设备重新复制".into(), None),
            None if total == 0 || received == 0 => ("正在准备粘贴文件…".into(), None),
            None if received == total => ("正在校验和保存文件…".into(), Some(1.0)),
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
        ui.row().w_fill().gap(6).items_center().children(|ui| {
            ui.column().w_fill().children(|ui| {
                ui.text(label).font_semibold().text_size(14).truncate();
            });
            if self.progress.outcome.can_cancel() && ui.button("取消").small().outline().clicked()
            {
                self.progress.outcome.cancel();
            }
        });
        if fraction.is_some() || self.progress.outcome.get().is_none() {
            ui.progress(fraction).w_fill();
            if self.progress.outcome.get().is_none() {
                let bytes = self.progress.meter.bytes.load(Ordering::Relaxed);
                if let Some(start) = self.progress.meter.started.get()
                    && let Some(detail) =
                        transfer_detail(bytes, self.progress.total, start.elapsed())
                {
                    ui.text(detail).text_sm().muted();
                }
                ui.request_repaint_after(Duration::from_millis(100));
            }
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
    fn cancel_button_stops_the_active_paste() {
        let mut theme = crate::unbezel_theme();
        theme.motion = 0.0;
        let mut ctx = cpui::Context::new(theme);
        let mut surface = cpui::Offscreen::new(WIDTH, HEIGHT, 1.0).unwrap();
        let progress = Arc::new(FilePasteProgress {
            total: 4096,
            meter: Arc::default(),
            outcome: Arc::default(),
        });
        progress.meter.bytes.store(1024, Ordering::Relaxed);
        progress
            .meter
            .started
            .set(Instant::now().checked_sub(Duration::from_secs(1)).unwrap())
            .unwrap();
        let mut hud = PasteHud::new(progress.clone());
        for down in [false, false, true, false, false] {
            ctx.input.pointer = Some((WIDTH - 48.0, 34.0));
            ctx.input.pressed = down && !ctx.input.down;
            ctx.input.released = !down && ctx.input.down;
            ctx.input.down = down;
            ctx.frame(&mut surface, &mut hud);
        }
        assert!(progress.outcome.cancelled());
        assert!(!progress.outcome.can_cancel());
        assert!(progress.outcome.set(FilePasteOutcome::Saved).is_err());
    }

    #[test]
    fn speed_and_eta_require_an_active_sample() {
        assert_eq!(transfer_detail(0, 4096, Duration::from_secs(2)), None);
        assert_eq!(transfer_detail(4096, 4096, Duration::from_secs(2)), None);
        assert_eq!(
            transfer_detail(2048, 4096, Duration::from_secs(2)).as_deref(),
            Some("1.0 KiB/s · 剩余约 2 秒")
        );
    }

    #[test]
    fn progress_tracks_bytes_until_verified_and_only_prompts_on_deferred_paste() {
        let mut ctx = cpui::Context::new(crate::unbezel_theme());
        let mut surface = cpui::Offscreen::new(WIDTH, HEIGHT, 1.0).unwrap();
        for outcome in [
            FilePasteOutcome::ReadyToPaste,
            FilePasteOutcome::Replaced,
            FilePasteOutcome::Saved,
            FilePasteOutcome::Partial,
            FilePasteOutcome::Cancelled,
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
