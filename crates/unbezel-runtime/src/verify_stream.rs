//! Synthetic desktop for cross-machine verification. Compiled only with
//! verify-stream. No native input, clipboard or screen access.
use std::collections::BTreeMap;
use std::sync::atomic::{AtomicU8, AtomicU64, Ordering};
use std::sync::mpsc;
use std::time::{SystemTime, UNIX_EPOCH};
use unbezel_platform::{InputInjector, PlatformError};
use unbezel_proto::{ButtonState, KeyCode, KeyState, MouseButton};
use unbezel_transport::storage;

static MARKER: AtomicU8 = AtomicU8::new(0);

// A verification process has exactly one disposable peer. A replacement
// rendezvous supersedes the previous circuit of the same purpose server-side.
static CONTROL: AtomicU64 = AtomicU64::new(0);
static MEDIA: AtomicU64 = AtomicU64::new(0);

pub fn lease_secs() -> Option<u32> {
    let seconds = std::env::var("UNBEZEL_TEST_LEASE_SECS")
        .ok()?
        .parse::<u32>()
        .ok()?;
    (std::env::var_os("UNBEZEL_HOME").is_some_and(|s| !s.is_empty())
        && std::env::var_os("UNBEZEL_TEST_RELAY_FILE").is_some()
        && std::env::var("UNBEZEL_VIEWER_ONLY").as_deref() == Ok("1"))
    .then_some(seconds.clamp(60, 86_400))
}

pub fn record_control(id: u64) {
    if lease_secs().is_some() {
        CONTROL.store(id, Ordering::Release);
    }
}

pub(crate) fn record_media(id: u64) {
    if lease_secs().is_some() {
        MEDIA.store(id, Ordering::Release);
    }
}

/// Only ids allocated by this test process can be revoked. The caller never
/// supplies a circuit id or a relay credential via IPC.
pub async fn release_circuits(
    endpoint: &unbezel_transport::RelayControlEndpoint,
) -> Result<usize, String> {
    let mut released = 0;
    for slot in [&MEDIA, &CONTROL] {
        let id = slot.swap(0, Ordering::AcqRel);
        if id != 0 {
            let result = tokio::time::timeout(
                std::time::Duration::from_secs(5),
                unbezel_transport::revoke_relay_circuit(endpoint, id),
            )
            .await;
            if let Ok(Ok(revoked)) = result {
                released += usize::from(revoked);
            } else {
                let _ = slot.compare_exchange(0, id, Ordering::AcqRel, Ordering::Acquire);
                return Err("test circuit release failed".into());
            }
        }
    }
    Ok(released)
}

pub fn enabled() -> bool {
    std::env::var_os("UNBEZEL_HOME").is_some_and(|s| !s.is_empty())
        && std::env::var("UNBEZEL_VIEWER_ONLY").as_deref() == Ok("1")
        && std::env::var("UNBEZEL_SYNTHETIC_CAPTURE").as_deref() == Ok("mixed")
        && std::env::var("UNBEZEL_TEST_ECHO").as_deref() == Ok("1")
}

pub(crate) fn marker() -> u8 {
    MARKER.load(Ordering::Acquire)
}

/// Test-only endpoint. Never forwards to a platform injector.
#[derive(Debug)]
pub struct VirtualInput;

impl InputInjector for VirtualInput {
    fn warp_absolute(&self, x: f32, _: f32) -> Result<(), PlatformError> {
        MARKER.store(x as u8, Ordering::Release);
        Ok(())
    }
    fn scroll(&self, _: f32, dy: f32) -> Result<(), PlatformError> {
        MARKER.store(dy as u8, Ordering::Release);
        Ok(())
    }
    fn type_text(&self, text: &str) -> Result<(), PlatformError> {
        if let Some(n) = text
            .strip_prefix("中文回显")
            .and_then(|v| v.parse::<u8>().ok())
        {
            MARKER.store(n, Ordering::Release);
        }
        Ok(())
    }
    fn move_delta(&self, _: f32, _: f32) -> Result<(), PlatformError> {
        Ok(())
    }
    fn key(&self, _: KeyCode, _: KeyState) -> Result<(), PlatformError> {
        Ok(())
    }
    fn mouse_button(&self, _: MouseButton, _: ButtonState) -> Result<(), PlatformError> {
        Ok(())
    }
    fn release_all(&self) -> Result<(), PlatformError> {
        Ok(())
    }
    fn cursor_position(&self) -> (f32, f32) {
        (0.0, 0.0)
    }
    fn held_keys(&self) -> Vec<KeyCode> {
        Vec::new()
    }
    fn held_buttons(&self) -> Vec<MouseButton> {
        Vec::new()
    }
}

/// Read only the interior of each block to tolerate codec ringing.
fn decode(data: &[u8], src: usize, width: usize) -> Option<u8> {
    let block = (src / 16).min(16);
    if block < 4 || width == 0 {
        return None;
    }
    let mut word = 0_u16;
    for i in 0..16 {
        // CPU presentation can be downscaled to a non-integral viewport size.
        let row = 8 * width / src;
        let col = (i * block + block / 2) * width / src;
        let at = (width * row + col) * 4;
        match *data.get(at + 1)? {
            0..=64 => (),
            192..=255 => word |= 1 << i,
            _ => return None,
        }
    }
    let [lo, hi] = word.to_le_bytes();
    (lo == !hi).then_some(lo)
}

// Only the synthetic grid uses these marker values. Sample well inside
// each 32-pixel square, leaving room for scaling, ringing and color conversion.
fn grid_errors(data: &[u8], (w, h): (u32, u32), stride: usize, id: u8) -> (usize, usize) {
    if !(252..=254).contains(&id) || stride == 0 || w == 0 || h == 0 {
        return (0, 0);
    }
    let rows = data.len() / 4 / stride;
    let mut checked = 0;
    let mut wrong = 0;
    for y in (48..h).step_by(32) {
        for x in (16..w).step_by(32) {
            checked += 1;
            let bright = (((x / 32) ^ (y / 32)) & 1 == u32::from(id != 252))
                || (id == 254 && x == 48 && y == 48);
            let row = y as usize * rows / h as usize;
            let col = x as usize * stride / w as usize;
            let green = data.get((row * stride + col) * 4 + 1);
            if !green.is_some_and(|&g| if bright { g >= 176 } else { g <= 80 }) {
                wrong += 1;
            }
        }
    }
    (checked, wrong)
}

/// Every colour the synthetic code pane is drawn with, in BGR order. The background is first.
const PANE: [[u8; 3]; 6] = [
    [32, 26, 24],
    [240, 210, 150],
    [160, 225, 165],
    [140, 185, 245],
    [225, 225, 225],
    [195, 235, 175],
];
/// Share of the pane, in permille, that must have its exact colour for the text to count as sharp.
/// Chroma subsampling alone moves every glyph edge off these colours.
const SHARP_PERMILLE: usize = 995;

/// How much of the code pane shows its exact colours, in permille. `None` while the scene covers
/// the pane with motion, or shows the grid. Either channel order is accepted.
fn pane_sharpness(data: &[u8], stride: usize) -> Option<usize> {
    sharpness_in(data, stride, [0, 1, 2]).or_else(|| sharpness_in(data, stride, [2, 1, 0]))
}

fn sharpness_in(data: &[u8], stride: usize, order: [usize; 3]) -> Option<usize> {
    let rows = data.len() / 4 / stride.max(1);
    if stride < 256 || rows < 128 {
        return None;
    }
    let close =
        |px: &[u8], colour: [u8; 3], by: u8| (0..3).all(|i| px[order[i]].abs_diff(colour[i]) <= by);
    let (mut total, mut background, mut exact) = (0_usize, 0_usize, 0_usize);
    for y in (rows / 4..rows - 32).step_by(3) {
        for x in 8..stride / 2 - 16 {
            let px = &data[(y * stride + x) * 4..][..4];
            total += 1;
            background += usize::from(close(px, PANE[0], 5));
            exact += usize::from(PANE.iter().any(|&colour| close(px, colour, 2)));
        }
    }
    (background * 2 > total).then(|| exact * 1000 / total)
}

/// Writes the newest report of each file on its own thread. An atomic write waits while a virus
/// scanner holds the file, and on the receive thread that wait would freeze the picture under test.
struct Reports(mpsc::Sender<(&'static str, String)>);

impl Default for Reports {
    fn default() -> Self {
        let (tx, rx) = mpsc::channel::<(&'static str, String)>();
        std::thread::spawn(move || {
            while let Ok((name, text)) = rx.recv() {
                let mut newest = BTreeMap::from([(name, text)]);
                newest.extend(rx.try_iter());
                for (name, text) in newest {
                    let _ = storage::write_atomic(&storage::data_dir().join(name), text.as_bytes());
                }
            }
        });
        Self(tx)
    }
}

/// How long still text was not shown sharply.
#[derive(Default)]
struct Clarity {
    frames: u64,
    sharp: u64,
    worst: Option<usize>,
    blurred_us: u128,
    longest_us: u128,
    seen_us: u128,
    last: Option<(u128, bool)>,
    streak_us: u128,
    written_us: u128,
    /// Start, length and worst value of each soft spell, to line up with the sender's log.
    spells: Vec<(u128, u128, usize)>,
}

impl Clarity {
    /// Returns a report from time to time.
    fn frame(&mut self, now: u128, permille: Option<usize>) -> Option<String> {
        if let Some((at, sharp)) = self.last.take() {
            let shown = now.saturating_sub(at);
            self.seen_us += shown;
            if !sharp {
                self.blurred_us += shown;
                self.streak_us += shown;
                self.longest_us = self.longest_us.max(self.streak_us);
                if let Some(spell) = self.spells.last_mut() {
                    spell.1 = self.streak_us;
                }
            }
        }
        let Some(permille) = permille else {
            self.streak_us = 0;
            return None;
        };
        let sharp = permille >= SHARP_PERMILLE;
        if sharp {
            self.streak_us = 0;
        } else if self.streak_us == 0 && self.spells.len() < 64 {
            self.spells.push((now, 0, permille));
        } else if let Some(spell) = self.spells.last_mut() {
            spell.2 = spell.2.min(permille);
        }
        self.frames += 1;
        self.sharp += u64::from(sharp);
        self.worst = Some(self.worst.map_or(permille, |worst| worst.min(permille)));
        self.last = Some((now, sharp));
        (now.saturating_sub(self.written_us) >= 250_000).then(|| {
            self.written_us = now;
            let spells: Vec<_> = self
                .spells
                .iter()
                .map(|&(at, us, worst)| (at / 1000, us / 1000, worst))
                .collect();
            serde_json::json!({
                "frames": self.frames,
                "sharp": self.sharp,
                "worst_permille": self.worst,
                "shown_ms": self.seen_us / 1000,
                "blurred_ms": self.blurred_us / 1000,
                "longest_blur_ms": self.longest_us / 1000,
                "spells_ms": spells,
            })
            .to_string()
        })
    }
}

#[derive(Default)]
pub(crate) struct Observer {
    last: Option<(u8, usize, usize)>,
    scratch: Vec<u8>,
    clarity: Clarity,
    reports: Reports,
}

impl Observer {
    pub(crate) fn frame(
        &mut self,
        session: u64,
        source: (u32, u32),
        presented: u32,
        rgba: &[u8],
        gpu: Option<&dyn unbezel_stream_hw::FrameSurface>,
    ) {
        let (pixels, stride) = if rgba.is_empty() {
            let Some(surface) = gpu else { return };
            let Ok(size) =
                unbezel_stream_hw::PixelFormat::bgra_byte_len(surface.width(), surface.height())
            else {
                return;
            };
            self.scratch.resize(size, 0);
            if surface.read_bgra_into(&mut self.scratch).is_err() {
                return;
            }
            (self.scratch.as_slice(), surface.width() as usize)
        } else {
            (rgba, presented as usize)
        };
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_micros();
        // Scaling for display blends colours, which says nothing about the stream.
        let sharpness = (stride == source.0 as usize)
            .then(|| pane_sharpness(pixels, stride))
            .flatten();
        if let Some(report) = self.clarity.frame(now, sharpness) {
            let _ = self.reports.0.send(("virtual-clarity.json", report));
        }
        if let Some(id) = decode(pixels, source.0 as usize, stride) {
            let (checked, wrong) = grid_errors(pixels, source, stride, id);
            if self.last == Some((id, checked, wrong)) {
                return;
            }
            let report = format!("{session} {id} {now} {checked} {wrong}");
            let _ = self.reports.0.send(("virtual-echo.txt", report));
            self.last = Some((id, checked, wrong));
        }
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn detects_stale_scroll_and_sparse_edits() {
        use unbezel_stream_hw::{SyntheticCaptureSource, VideoCaptureSource};
        let mut src = SyntheticCaptureSource::with_resolution(320, 180, 60).unwrap();
        assert!(src.is_demand_driven());
        src.start().unwrap();
        let mut pixels = vec![0; 320 * 180 * 4];
        for (id, read) in [
            (252u8, (|| 252) as fn() -> u8),
            (253, || 253),
            (254, || 254),
        ] {
            src.set_input_marker(read);
            let frame = src.next_frame(std::time::Duration::ZERO).unwrap();
            assert_eq!(frame.move_rects.len(), usize::from(id == 253));
            frame.surface.read_bgra_into(&mut pixels).unwrap();
            assert_eq!(super::decode(&pixels, 320, 320), Some(id));
            assert_eq!(super::grid_errors(&pixels, (320, 180), 320, id), (50, 0));
            assert!(src.next_frame(std::time::Duration::ZERO).unwrap().is_idle);
            if id == 253 {
                assert_eq!(super::grid_errors(&pixels, (320, 180), 320, 252), (50, 50));
                assert_eq!(super::grid_errors(&pixels, (320, 180), 320, 254), (50, 1));
            }
        }
    }

    #[test]
    fn tells_sharp_text_from_softened_text() {
        use unbezel_stream_hw::{SyntheticCaptureSource, VideoCaptureSource};
        let (w, h) = (640_u32, 360_u32);
        let mut src = SyntheticCaptureSource::with_resolution(w, h, 60).unwrap();
        src.exercise_transitions();
        src.start().unwrap();
        let mut pixels = vec![0; (w * h * 4) as usize];
        // Seconds 0 to 4 keep the code pane on screen, the last two beside a moving region.
        for _ in 0..240 {
            let frame = src.next_frame(std::time::Duration::ZERO).unwrap();
            frame.surface.read_bgra_into(&mut pixels).unwrap();
            assert_eq!(super::pane_sharpness(&pixels, w as usize), Some(1000));
        }
        let soft: Vec<u8> = (0..pixels.len())
            .map(|i| pixels[i].midpoint(*pixels.get(i + 4).unwrap_or(&0)))
            .collect();
        assert!(super::pane_sharpness(&soft, w as usize).unwrap() < super::SHARP_PERMILLE);
        let swapped: Vec<u8> = pixels
            .as_chunks::<4>()
            .0
            .iter()
            .flat_map(|&[b, g, r, a]| [r, g, b, a])
            .collect();
        assert_eq!(super::pane_sharpness(&swapped, w as usize), Some(1000));
        // Motion covers everything from here on.
        for _ in 0..60 {
            let frame = src.next_frame(std::time::Duration::ZERO).unwrap();
            frame.surface.read_bgra_into(&mut pixels).unwrap();
            assert_eq!(super::pane_sharpness(&pixels, w as usize), None);
        }
    }

    #[test]
    fn counts_how_long_text_was_soft() {
        let mut clarity = super::Clarity::default();
        for (at, permille) in [
            (0, Some(1000)),
            (100, Some(900)),
            (200, Some(950)),
            (300, Some(1000)),
            (400, Some(900)),
            (450, None),
            (500, Some(1000)),
        ] {
            clarity.frame(at, permille);
        }
        assert_eq!(
            (clarity.blurred_us, clarity.longest_us, clarity.seen_us),
            (250, 200, 450)
        );
        assert_eq!(
            (clarity.frames, clarity.sharp, clarity.worst),
            (6, 3, Some(900))
        );
    }

    #[test]
    fn reads_downscaled_marker() {
        let mut buf = vec![0u8; 1255 * 12 * 4];
        for i in 0..16 {
            buf[(1255 * 6 + (i * 16 + 8) * 1255 / 1600) * 4 + 1] =
                if (0xaa55 & (1 << i)) != 0 { 255 } else { 0 };
        }
        assert_eq!(super::decode(&buf, 1600, 1255), Some(0x55));
    }

    #[test]
    fn rejects_torn_marker() {
        let mut buf = vec![0u8; 256 * 16 * 4];
        for i in 0..16 {
            buf[(256 * 8 + i * 16 + 8) * 4 + 1] = if (0xa55a & (1 << i)) != 0 { 240 } else { 10 };
        }
        assert_eq!(super::decode(&buf, 256, 256), Some(0x5a));
        buf[(256 * 8 + 8) * 4 + 1] = 255;
        assert_eq!(super::decode(&buf, 256, 256), None);
        assert_eq!(super::decode(&[], 256, 256), None);
    }
}
