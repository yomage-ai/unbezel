//! Mirror two ways of one set and the first way of another. Three tiles fill
//! the arena exactly. Use the production cache's set mapping and arena sizes.
use std::sync::OnceLock;
use unbezel_stream_hybrid::{
    history::{
        ReceiverTileHistoryCache, SenderHistoryLookup, SenderTileHistoryCache, TILE_HISTORY_SLOTS,
        compute_tile_fingerprint,
    },
    tile::{FrameView, PixelFormat, Rect},
};

const TILE: Rect = Rect::new(0, 0, 128, 64);
const BYTES: usize = 128 * 64 * 4;
const ARENA: usize = 3 * BYTES;

fn view(pixels: &[u8]) -> FrameView<'_> {
    FrameView::new(pixels, TILE.width, TILE.height, PixelFormat::Bgra8).unwrap()
}

fn image(seed: u32) -> Vec<u8> {
    let mut data = [17, 29, 43, 255].repeat(BYTES / 4);
    data[..4].copy_from_slice(&seed.to_le_bytes());
    data
}

fn way(pixels: &[u8]) -> u16 {
    let (h, _) = compute_tile_fingerprint(view(pixels), TILE);
    ((h as usize % (TILE_HISTORY_SLOTS / 2)) * 2) as u16
}

fn fixtures() -> &'static [Vec<u8>; 4] {
    static FIXTURES: OnceLock<[Vec<u8>; 4]> = OnceLock::new();
    FIXTURES.get_or_init(|| {
        // Three different images in one two-way set exercise victim selection.
        let mut sets = vec![Vec::new(); TILE_HISTORY_SLOTS / 2];
        for seed in 0..=TILE_HISTORY_SLOTS as u32 {
            let tile = image(seed);
            let base = way(&tile);
            let group = &mut sets[usize::from(base) / 2];
            group.push(seed);
            if let [a, b, c] = group[..] {
                let other = (0..=seed + 1).map(image).find(|x| way(x) != base).unwrap();
                return [image(a), image(b), image(c), other];
            }
        }
        unreachable!()
    })
}

fn stage(tx: &mut SenderTileHistoryCache, pixels: &[u8]) -> bool {
    match tx.lookup(view(pixels), TILE) {
        SenderHistoryLookup::Hit { .. } => false,
        SenderHistoryLookup::Miss { slot, h1, h2 } => {
            assert!(tx.commit_insert(slot, h1, h2, TILE.width as u16, TILE.height as u16));
            true
        }
    }
}

pub(super) fn replay([path, first, second, cold]: [u32; 4]) {
    let tiles = fixtures();
    let mut tx = SenderTileHistoryCache::new(ARENA);
    let mut rx = ReceiverTileHistoryCache::new(ARENA);
    for op in super::ops(path) {
        if op == 6 {
            tx = tx.clone();
        }
        tx.begin_frame();
        match op {
            1..=4 => {
                let pixels = &tiles[op as usize - 1];
                if stage(&mut tx, pixels) {
                    assert!(rx.insert_from_framebuffer(view(pixels), TILE));
                }
            }
            5 => {
                tx.reset();
                rx.reset();
            }
            6..=8 => {
                let before = (tx.inserts(), tx.evictions());
                if op == 7 {
                    // Expand the model's alternating writes to the real capacity.
                    for i in 0..TILE_HISTORY_SLOTS {
                        assert!(stage(&mut tx, &tiles[i % 3]));
                    }
                }
                stage(&mut tx, &tiles[3]);
                if op == 8 {
                    stage(&mut tx, &tiles[1]);
                    stage(&mut tx, &tiles[2]);
                }
                tx.rollback_frame();
                assert_eq!((tx.inserts(), tx.evictions()), before);
            }
            _ => unreachable!(),
        }
    }
    let base = way(&tiles[0]);
    let slots = [base, base + 1, way(&tiles[3])];
    let mut dst = vec![0; BYTES];
    for (idx, pixels) in tiles.iter().enumerate() {
        let expected = [first, second, cold]
            .iter()
            .position(|id| *id as usize == idx + 1);
        let actual = match tx.lookup(view(pixels), TILE) {
            SenderHistoryLookup::Hit { slot, tag16 } => {
                assert!(
                    rx.copy_to_framebuffer(slot, tag16, TILE, &mut dst, 512),
                    "receiver missed sender hit after {path}, tile {}",
                    idx + 1
                );
                assert_eq!(dst.as_slice(), pixels);
                Some(slot)
            }
            SenderHistoryLookup::Miss { .. } => None,
        };
        assert_eq!(
            actual,
            expected.map(|i| slots[i]),
            "slot after {path}, tile {}",
            idx + 1
        );
    }
}

#[test]
fn fallback_after_more_inserts_than_slots() {
    replay([7, 0, 0, 0]);
}

#[test]
fn cloned_encoder_can_roll_back_its_first_frame() {
    replay([6, 0, 0, 0]);
}

#[test]
fn ring_wrap_and_abort_keep_the_previously_committed_tiles() {
    replay([12438, 3, 2, 4]);
    replay([12435, 0, 0, 0]);
}
