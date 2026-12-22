//! CPUI only translates and scales subtrees. Composite each print once, then turn the
//! complete print (including its caption and shadow) around its centre. Live controls
//! remain native canvas content and don't invalidate the print during a download.
use super::{
    Bitmap, BoxShadow, Color, ColorStop, FillRule, Font, GradientShape, HashMap, Painter, Path,
    Rect, SharedTableItemInfo, Sizing, Style, TileVisualKind, Ui, brand_ink, classify_item_visual,
    file_label, item_display_title, item_storage_key, item_title_stem, paint_compact_book_card,
    paint_compact_cassette_card, paint_compact_note, paint_file_label, paint_full_book_card,
    paint_full_cassette_card, paint_full_sticky_note, paint_stack_count, photo_image_rect,
    tile_visual_size_for, truncate_to_width,
};
use cpui::{FontSet, FontSpec};
use tiny_skia::{FilterQuality, Pixmap, PixmapPaint, Transform};

const MARGIN: f32 = 32.0;

pub(super) fn tilt(item: &SharedTableItemInfo) -> f32 {
    // Slots survive a reorder of the incoming snapshot and changes in z-order.
    let n = item.slot.map_or(item.id, u64::from);
    [-5.5, 4.0, 6.0, 4.5, -5.0, 2.5][(n % 6) as usize]
}

pub(super) fn contains(x: f32, y: f32, r: Rect, angle: f32) -> bool {
    let (sin, cos) = angle.to_radians().sin_cos();
    let dx = x - (r.x + r.w / 2.);
    let dy = y - (r.y + r.h / 2.);
    (dx * cos + dy * sin).abs() <= r.w / 2. && (dy * cos - dx * sin).abs() <= r.h / 2.
}

#[derive(Debug)]
pub(super) struct Print {
    key: u64,
    // Retain the allocation while using its address as the preview generation.
    _preview: Option<Bitmap>,
    upright: Bitmap,
    tilted: Bitmap,
}

struct Face {
    item: SharedTableItemInfo,
    hero: Option<Bitmap>,
    r: Rect,
}

fn paper(r: Rect, full: bool) -> Rect {
    let pad = if full { 10. } else { 5. };
    let caption = if full { 33. } else { 20. };
    Rect::new(r.x + pad, r.y + pad, r.w - 2. * pad, r.h - pad - caption)
}

pub(super) fn photo_bounds(r: Rect, hero: &Bitmap, full: bool) -> Rect {
    photo_image_rect(paper(r, full), hero)
}

fn paint_tape(p: &mut Painter<'_>, r: Rect, full: bool) {
    let width = (r.w * 0.40).min(112.);
    let height = if full { 26. } else { 14. };
    let x = r.x + (r.w - width) * 0.5;
    let y = r.y - height * 0.54;
    let mut path = Path::new();
    path.move_to(x, y).line_to(x + width, y);
    for i in 1..=14 {
        path.line_to(
            x + width - 1.7 * (i % 2) as f32,
            y + height * i as f32 / 14.,
        );
    }
    path.line_to(x, y + height);
    for i in 1..=14 {
        path.line_to(
            x + 1.7 * (i % 2) as f32,
            y + height - height * i as f32 / 14.,
        );
    }
    path.close();
    p.fill_path(&path, FillRule::NonZero, Color::hex(0xD9CAA2).alpha(0.73));
    p.line(
        (x + 2., y + 1.),
        (x + width - 2., y + 1.),
        1.,
        Color::hex(0xFFFFFF).alpha(0.44),
    );
}

fn byline(item: &SharedTableItemInfo) -> &str {
    if item.is_local {
        "我"
    } else {
        item.owner_label
            .split(['·', '('])
            .next()
            .unwrap_or_default()
            .trim()
    }
}

fn caption(p: &mut Painter<'_>, item: &SharedTableItemInfo, r: Rect, full: bool) {
    let pad = if full { 10. } else { 5. };
    let font = Font::ui(if full { 17. } else { 11. }).bold();
    let name = item_title_stem(item);
    let meta = Font::mono(10.);
    let by = byline(item);
    let label = if full && r.w > 211. && !by.is_empty() {
        let ext = classify_item_visual(item).1;
        truncate_to_width(p, meta, &format!("{by} · {ext}"), r.w * 0.37)
    } else {
        String::new()
    };
    let w = p.measure(meta, &label);
    let y = r.bottom() - if full { 27. } else { 17. };
    let name = truncate_to_width(p, font, &name, r.w - 2. * pad - w - 6.);
    p.text(font, (r.x + pad, y), name, Color::hex(0x2D2B26));
    p.text(
        meta,
        (r.right() - pad - w, y + 6.),
        label,
        Color::hex(0x665E52),
    );
}

pub(super) fn draw_face(
    ui: &mut Ui<'_>,
    item: &SharedTableItemInfo,
    hero: Option<&Bitmap>,
    r: Rect,
    height: f32,
    full: bool,
) {
    let (kind, badge) = classify_item_visual(item);
    let radius = if hero.is_some() {
        1.
    } else if kind == TileVisualKind::Audio {
        10.
    } else {
        4.
    };
    if hero.is_some() && item.files.len() > 1 {
        ui.canvas(Sizing::FILL, height).paint(|p| {
            p.rounded(
                Rect::new(r.x + 6., r.y - 4., r.w, r.h),
                2.,
                Color::hex(0xE4DCCD),
            );
            p.rounded(
                Rect::new(r.x - 4., r.y + 4., r.w, r.h),
                2.,
                Color::hex(0xEFEADD),
            );
        });
    }
    ui.container(
        Style::column()
            .absolute()
            .left(r.x)
            .top(r.y)
            .w(r.w)
            .h(r.h)
            .rounded(radius)
            .bg(if hero.is_some() {
                Color::hex(0xFFFDF8)
            } else {
                Color::hex(0x000000).alpha(0.)
            })
            .box_shadow(
                BoxShadow::new(
                    if full { 15. } else { 7. },
                    Color::hex(0x382512).alpha(0.21),
                )
                .offset(1., if full { 7. } else { 3. }),
            ),
    )
    .children(|_| {});
    if let Some(bmp) = hero {
        let img = photo_bounds(r, bmp, full);
        ui.container(
            Style::column()
                .absolute()
                .left(img.x)
                .top(img.y)
                .w(img.w)
                .h(img.h),
        )
        .children(|ui| {
            ui.image(bmp).size(img.w, img.h);
        });
        ui.canvas(Sizing::FILL, height).paint(|p| {
            caption(p, item, r, full);
            if item.files.len() <= 1 && item.slot.unwrap_or(item.id as u32).is_multiple_of(2) {
                paint_tape(p, r, full);
            }
            if item.files.len() > 1 {
                paint_stack_count(p, r, item.files.len());
            }
        });
    } else {
        ui.canvas(Sizing::FILL, height).paint(|p| match kind {
            TileVisualKind::Note if full => {
                paint_full_sticky_note(p, item, r);
                let font = Font::ui(15.);
                let name = truncate_to_width(p, font, byline(item), r.w * 0.52);
                p.text(
                    font,
                    (r.right() - p.measure(font, &name) - 15., r.bottom() - 28.),
                    name,
                    Color::hex(0x786028),
                );
            }
            TileVisualKind::Note => paint_compact_note(p, item, r),
            TileVisualKind::Pdf | TileVisualKind::Document if full => {
                paint_full_book_card(p, item, &badge, r);
            }
            TileVisualKind::Pdf | TileVisualKind::Document => {
                paint_compact_book_card(p, item, &badge, r, 4.);
            }
            TileVisualKind::Audio if full => paint_full_cassette_card(p, item, r),
            TileVisualKind::Audio => paint_compact_cassette_card(p, item, r, 8.),
            TileVisualKind::Video => paint_film(p, item, r, full),
            _ => paint_slip(p, item, kind, r, full),
        });
    }
}

fn paint_film(p: &mut Painter<'_>, item: &SharedTableItemInfo, r: Rect, full: bool) {
    let white = Color::hex(0xFFFAEC);
    p.rounded(r, 5., Color::hex(0x232327));
    let strip = if full { 14. } else { 10. };
    let frame = r.inset(5., strip);
    p.fill_gradient(
        frame,
        2.,
        GradientShape::Linear(150.),
        &[
            ColorStop::new(Color::hex(0x243563), 0.),
            ColorStop::new(Color::hex(0x62547B), 0.55),
            ColorStop::new(Color::hex(0xDC8061), 1.),
        ],
    );
    let n = (r.w / 14.).floor().max(1.) as usize;
    for i in 0..n {
        let x = r.x + r.w * (i as f32 + 0.5) / n as f32;
        for y in [r.y + strip / 2., r.bottom() - strip / 2.] {
            p.rounded(Rect::new(x - 3.5, y - 2.3, 7., 4.6), 1., white.alpha(0.88));
        }
    }
    let cx = r.x + r.w * 0.5;
    let cy = r.y + r.h * 0.42;
    p.rounded(
        Rect::new(cx - 16., cy - 16., 32., 32.),
        16.,
        white.alpha(0.22),
    );
    let mut path = Path::new();
    path.move_to(cx - 4., cy - 7.)
        .line_to(cx + 7., cy)
        .line_to(cx - 4., cy + 7.)
        .close();
    p.fill_path(&path, FillRule::NonZero, white);
    let font = Font::ui(if full { 14. } else { 11. }).bold();
    let title = file_label(p, font, &item_display_title(item), frame.w - 12.);
    p.text(
        font,
        (cx - p.measure(font, &title) * 0.5, frame.bottom() - 24.),
        title,
        white,
    );
}

fn paint_slip(
    p: &mut Painter<'_>,
    item: &SharedTableItemInfo,
    kind: TileVisualKind,
    r: Rect,
    full: bool,
) {
    let link = kind == TileVisualKind::Link;
    p.fill_gradient(
        r,
        3.,
        GradientShape::Linear(150.),
        &[
            ColorStop::new(Color::hex(0xFFFEFB), 0.),
            ColorStop::new(Color::hex(0xF5EFE2), 1.),
        ],
    );
    if link {
        let x = r.x + 13.;
        let mut tab = Path::new();
        tab.move_to(x, r.y)
            .line_to(x + 15., r.y)
            .line_to(x + 15., r.y + 27.)
            .line_to(x + 7.5, r.y + 21.)
            .line_to(x, r.y + 27.)
            .close();
        p.fill_path(&tab, FillRule::NonZero, brand_ink(p.theme()));
    } else {
        let mut fold = Path::new();
        fold.move_to(r.right() - 23., r.y)
            .line_to(r.right(), r.y + 23.)
            .line_to(r.right() - 23., r.y + 23.)
            .close();
        p.fill_path(&fold, FillRule::NonZero, Color::hex(0xE3DAC7));
    }
    paint_file_label(p, item, kind, r, full);
}

impl cpui::App for Face {
    fn ui(&mut self, ui: &mut Ui<'_>) {
        let height = self.r.h + 2. * MARGIN;
        ui.stack()
            .w_fill()
            .h(height)
            .children(|ui| draw_face(ui, &self.item, self.hero.as_ref(), self.r, height, true));
    }
}

fn rgba(mut bytes: Vec<u8>, w: u32, h: u32) -> Option<Bitmap> {
    for pixel in bytes.as_chunks_mut::<4>().0 {
        let a = u16::from(pixel[3]);
        if a != 0 && a != 255 {
            for c in &mut pixel[..3] {
                *c = ((u16::from(*c) * 255 + a / 2) / a).min(255) as u8;
            }
        }
    }
    Bitmap::from_rgba(w, h, bytes)
}

impl Print {
    fn make(
        key: u64,
        item: &SharedTableItemInfo,
        hero: Option<&Bitmap>,
        r: Rect,
        scale: f32,
    ) -> Option<Self> {
        let fonts = if hero.is_some()
            || item.is_text
            || classify_item_visual(item).0 == TileVisualKind::Audio
        {
            let mut fonts = FontSet::default();
            fonts.ui = ["Noteworthy", "Segoe Print", "Kaiti SC", "KaiTi"]
                .into_iter()
                .map(|s| FontSpec::Name(s.into()))
                .collect();
            fonts
        } else {
            FontSet::default()
        };
        let mut surface =
            cpui::Offscreen::with_fonts(r.w + MARGIN * 2., r.h + MARGIN * 2., scale, &fonts)
                .ok()?
                .transparent(true)
                .with_threads(1);
        let mut ctx = cpui::Context::new(crate::unbezel_theme());
        let mut face = Face {
            item: item.clone(),
            hero: hero.cloned(),
            r: Rect::new(MARGIN, MARGIN, r.w, r.h),
        };
        ctx.frame(&mut surface, &mut face);
        let snap = surface.snapshot();
        let (w, h) = (snap.width, snap.height);
        let mut src = Pixmap::new(w, h)?;
        for (pixel, rgba) in snap
            .pixels
            .iter()
            .zip(src.data_mut().as_chunks_mut::<4>().0)
        {
            let [alpha, red, green, blue] = pixel.to_be_bytes();
            *rgba = [red, green, blue, alpha];
        }
        let mut dest = Pixmap::new(w, h)?;
        let paint = PixmapPaint {
            quality: FilterQuality::Bilinear,
            ..Default::default()
        };
        let transform = Transform::from_rotate_at(tilt(item), w as f32 * 0.5, h as f32 * 0.5);
        dest.draw_pixmap(0, 0, src.as_ref(), &paint, transform, None);
        Some(Self {
            key,
            _preview: hero.cloned(),
            upright: rgba(src.take(), w, h)?,
            tilted: rgba(dest.take(), w, h)?,
        })
    }
}

pub(super) fn show(
    ui: &mut Ui<'_>,
    cache: &mut HashMap<String, Print>,
    item: &SharedTableItemInfo,
    hero: Option<&Bitmap>,
    r: Rect,
    active: bool,
) -> bool {
    use std::hash::{DefaultHasher, Hash, Hasher};
    let (w, h) = tile_visual_size_for(item, hero, true);
    let scale = ui.scale_factor().clamp(1.5, 2.);
    let mut hash = DefaultHasher::new();
    (
        item.slot,
        &item.files,
        &item.text,
        &item.preview,
        &item.owner_label,
        item.is_local,
        hero.map(|b| b.rgba().as_ptr()),
        w.to_bits(),
        h.to_bits(),
        scale.to_bits(),
    )
        .hash(&mut hash);
    let key = hash.finish();
    let id = item_storage_key(item);
    if cache.get(&id).is_none_or(|entry| entry.key != key) {
        let Some(print) = Print::make(key, item, hero, Rect::new(0., 0., w, h), scale) else {
            return false;
        };
        cache.insert(id.clone(), print);
    }
    let print = &cache[&id];
    let bmp = if active {
        &print.upright
    } else {
        &print.tilted
    };
    let card = if active { raised(r) } else { r };
    let bounds = card.inset(-MARGIN * card.w / w, -MARGIN * card.h / h);
    ui.container(
        Style::column()
            .absolute()
            .left(bounds.x)
            .top(bounds.y)
            .w(bounds.w)
            .h(bounds.h),
    )
    .children(|ui| {
        ui.image(bmp).size(bounds.w, bounds.h);
    });
    true
}

pub(super) fn raised(r: Rect) -> Rect {
    r.inset(-r.w * 0.015, -r.h * 0.015)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn rotated_corners_follow_the_print_and_do_not_block_empty_space() {
        let r = Rect::new(20., 30., 200., 100.);
        assert!(contains(210., 87., r, 5.));
        assert!(contains(210., 134., r, 5.));
        assert!(!contains(219., 30., r, 5.));
        assert!(contains(219., 30., raised(r), 0.));
    }
}
