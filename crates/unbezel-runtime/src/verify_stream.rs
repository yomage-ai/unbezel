//! Synthetic desktop for cross-machine verification. Compiled only with
//! verify-stream. No native input, clipboard or screen access.
use std::sync::atomic::{AtomicU8, AtomicU64, Ordering};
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

#[derive(Default)]
pub(crate) struct Observer {
    last: Option<(u8, usize, usize)>,
    scratch: Vec<u8>,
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
        if let Some(id) = decode(pixels, source.0 as usize, stride) {
            let (checked, wrong) = grid_errors(pixels, source, stride, id);
            if self.last == Some((id, checked, wrong)) {
                return;
            }
            let ts = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default()
                .as_micros();
            let path = storage::data_dir().join("virtual-echo.txt");
            if storage::write_atomic(
                &path,
                format!("{session} {id} {ts} {checked} {wrong}").as_bytes(),
            )
            .is_ok()
            {
                self.last = Some((id, checked, wrong));
            }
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
