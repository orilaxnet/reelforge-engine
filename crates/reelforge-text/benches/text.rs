//! Text hot paths at 1080x1920 canvas scale: a 1080-wide caption, a Persian paragraph,
//! a fit-box close card, and measure-only layout.

use criterion::{Criterion, criterion_group, criterion_main};
use reelforge_raster::PaintSample;
use reelforge_spec::FontFace;
use reelforge_spec::builtin::{Direction, FontStyle, TextAlign, VerticalAlign};
use reelforge_text::{FontDb, RunState, SizeRule, TextState, measure, render};
use std::hint::black_box;
use std::path::Path;

fn db() -> FontDb {
    let face = |family: &str, file: &str| FontFace { family: family.into(), files: vec![file.into()], index: 0 };
    FontDb::load_dir(
        &[face("Archivo", "Archivo-wght.ttf"), face("Vazir", "Vazirmatn-NL-wght.ttf")],
        &["Archivo".into(), "Vazir".into()],
        &Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/fonts"),
    )
    .unwrap()
}

fn state(text: &str, family: &str, weight: f32, size: SizeRule) -> TextState {
    TextState {
        runs: vec![RunState {
            text: text.into(),
            family: family.into(),
            weight,
            style: FontStyle::Normal,
            axes: vec![],
            features: vec![],
            size_scale: 1.0,
            fill: PaintSample::Solid([1.0, 1.0, 1.0, 1.0]),
            opacity: 1.0,
        }],
        size,
        line_height: 1.1,
        tracking: 0.0,
        align: TextAlign::Center,
        vertical_align: VerticalAlign::Top,
        direction: Direction::Auto,
        language: None,
        wrap_width: Some(960.0),
        box_size: None,
        min_height: None,
        max_lines: None,
        ellipsis: None,
        stroke: None,
        shadows: vec![],
        background: None,
    }
}

fn benches(c: &mut Criterion) {
    let db = db();
    let caption = state("The chair that grew out of a tree trunk, carved by hand", "Archivo", 800.0, SizeRule::Px(84.0));
    let mut shadowed = caption.clone();
    shadowed.shadows = vec![(0.0, 4.0, 24.0, [0.0, 0.0, 0.0, 0.6])];
    let persian = state(
        "می‌خواهم این متن فارسی را با اتصال درست حروف و قیمت 1250 دلار برای iPhone نمایش دهم.",
        "Vazir",
        600.0,
        SizeRule::Px(64.0),
    );
    let mut card = state("What would you make from a fallen tree?", "Archivo", 700.0, SizeRule::FitBox {
        w: 960.0,
        h: 600.0,
        min: 56.0,
        max: 124.0,
    });
    card.wrap_width = None;

    c.bench_function("caption_84px_wrap960", |b| b.iter(|| render(&db, black_box(&caption), 1.0).unwrap()));
    c.bench_function("caption_84px_shadow24", |b| b.iter(|| render(&db, black_box(&shadowed), 1.0).unwrap()));
    c.bench_function("persian_mixed_64px", |b| b.iter(|| render(&db, black_box(&persian), 1.0).unwrap()));
    c.bench_function("fit_box_card", |b| b.iter(|| render(&db, black_box(&card), 1.0).unwrap()));
    c.bench_function("measure_caption", |b| b.iter(|| measure(&db, black_box(&caption)).unwrap()));
}

criterion_group!(text, benches);
criterion_main!(text);
