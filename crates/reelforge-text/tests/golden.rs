//! Golden plates across fonts and scripts. `RF_BLESS=1 cargo test -p reelforge-text
//! --test golden` rewrites the fixtures; review the PNGs before committing them.

use reelforge_raster::PaintSample;
use reelforge_spec::FontFace;
use reelforge_spec::builtin::{Direction, FontStyle, LineJoin, TextAlign, VerticalAlign};
use reelforge_text::{FontDb, RunState, SizeRule, TextPlate, TextState, render};
use std::path::{Path, PathBuf};

fn dir(sub: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures").join(sub)
}

fn db() -> FontDb {
    let face = |family: &str, file: &str| FontFace { family: family.into(), files: vec![file.into()], index: 0 };
    FontDb::load_dir(
        &[face("Archivo", "Archivo-wght.ttf"), face("Vazir", "Vazirmatn-NL-wght.ttf"), face("CJK", "NotoSansSC-subset.otf")],
        &["Archivo".into(), "Vazir".into(), "CJK".into()],
        &dir("fonts"),
    )
    .unwrap()
}

const WHITE: PaintSample = PaintSample::Solid([1.0, 1.0, 1.0, 1.0]);

fn run(text: &str, family: &str, weight: f32) -> RunState {
    RunState {
        text: text.into(),
        family: family.into(),
        weight,
        style: FontStyle::Normal,
        axes: vec![],
        features: vec![],
        size_scale: 1.0,
        fill: WHITE,
        opacity: 1.0,
    }
}

fn state(runs: Vec<RunState>, size: SizeRule) -> TextState {
    TextState {
        runs,
        size,
        line_height: 1.2,
        tracking: 0.0,
        align: TextAlign::Start,
        vertical_align: VerticalAlign::Top,
        direction: Direction::Auto,
        language: None,
        wrap_width: None,
        box_size: None,
        min_height: None,
        max_lines: None,
        ellipsis: None,
        stroke: None,
        shadows: vec![],
        background: None,
    }
}

fn cases() -> Vec<(&'static str, TextState)> {
    let mut v = Vec::new();

    // A caption block: heavy Latin, wrapped, centred, soft shadow.
    let mut s = state(vec![run("The chair that grew out of a tree trunk", "Archivo", 800.0)], SizeRule::Px(72.0));
    s.wrap_width = Some(900.0);
    s.align = TextAlign::Center;
    s.line_height = 1.05;
    s.shadows = vec![(0.0, 4.0, 12.0, [0.0, 0.0, 0.0, 0.6])];
    v.push(("latin_caption", s));

    // Rich runs and every paint: gradient fill, stroke, tracking, background box.
    let mut a = run("KICK ", "Archivo", 900.0);
    a.fill = PaintSample::Linear {
        from: (0.0, 0.0),
        to: (300.0, 0.0),
        stops: vec![(0.0, [1.0, 0.2, 0.2, 1.0]), (1.0, [1.0, 0.9, 0.1, 1.0])],
    };
    let mut b = run("light italic", "Archivo", 300.0);
    b.size_scale = 0.6;
    b.style = FontStyle::Italic;
    b.opacity = 0.8;
    let mut s = state(vec![a, b], SizeRule::Px(64.0));
    s.tracking = 0.04;
    s.stroke = Some((2.0, PaintSample::Solid([0.0, 0.0, 0.0, 1.0]), LineJoin::Miter));
    s.background = Some(([0.1, 0.1, 0.3, 0.85], [12.0, 24.0, 12.0, 24.0], 18.0));
    s.shadows = vec![(6.0, 6.0, 0.0, [0.0, 0.0, 0.0, 0.5]), (0.0, 0.0, 20.0, [1.0, 0.3, 0.0, 0.5])];
    v.push(("latin_paint", s));

    // Persian: joining, ZWNJ, RTL wrap, right (start) alignment.
    let mut s = state(
        vec![run("می‌خواهم این متن فارسی را با اتصال درست حروف نمایش دهم.", "Vazir", 600.0)],
        SizeRule::Px(56.0),
    );
    s.wrap_width = Some(640.0);
    s.box_size = Some((640.0, 260.0));
    s.language = Some("fa".into());
    v.push(("persian", s));

    // Mixed bidi: Persian with Latin brand and digits, Latin from the fallback chain.
    let mut s = state(vec![run("قیمت iPhone 15 Pro برابر 1250 دلار است.", "Vazir", 500.0)], SizeRule::Px(48.0));
    s.direction = Direction::Rtl;
    v.push(("mixed_bidi", s));

    // CJK with ideographic punctuation and a fitted size.
    let s = state(vec![run("你好世界，中文排版测试。日本語", "CJK", 400.0)], SizeRule::FitWidth {
        max_w: 360.0,
        min: 12.0,
        max: 96.0,
    });
    v.push(("cjk", s));

    // A close card: fit-box question, radial fill.
    let mut q = run("What would you make from a fallen tree?", "Archivo", 700.0);
    q.fill = PaintSample::Radial {
        centre: (300.0, 100.0),
        radius: 400.0,
        stops: vec![(0.0, [1.0, 1.0, 1.0, 1.0]), (1.0, [0.5, 0.7, 1.0, 1.0])],
    };
    let mut s = state(vec![q], SizeRule::FitBox { w: 600.0, h: 260.0, min: 24.0, max: 124.0 });
    s.align = TextAlign::Center;
    s.box_size = Some((600.0, 260.0));
    s.vertical_align = VerticalAlign::Middle;
    v.push(("fit_box", s));
    v
}

fn to_png(p: &TextPlate) -> Vec<u8> {
    let (w, h) = (p.image.w, p.image.h);
    let mut data = Vec::with_capacity((w * h * 4) as usize);
    for y in 0..h {
        data.extend_from_slice(p.image.row(y));
    }
    let px = tiny_skia::Pixmap::from_vec(data, tiny_skia::IntSize::from_wh(w, h).unwrap()).unwrap();
    px.encode_png().unwrap()
}

fn meta(p: &TextPlate) -> String {
    format!(
        "w {} h {} origin {:.2} {:.2} size {:.3} lines {}\n",
        p.image.w, p.image.h, p.origin.0, p.origin.1, p.size_px, p.lines
    )
}

#[test]
fn golden_plates() {
    let db = db();
    let bless = std::env::var_os("RF_BLESS").is_some();
    let out = dir("golden");
    let mut failures = Vec::new();
    for (name, s) in cases() {
        let p = render(&db, &s, 1.0).unwrap();
        let (png, txt) = (out.join(format!("{name}.png")), out.join(format!("{name}.txt")));
        if bless {
            std::fs::create_dir_all(&out).unwrap();
            std::fs::write(&png, to_png(&p)).unwrap();
            std::fs::write(&txt, meta(&p)).unwrap();
            continue;
        }
        let want_meta = std::fs::read_to_string(&txt).unwrap_or_else(|e| panic!("{name}: {e} (bless with RF_BLESS=1)"));
        if want_meta != meta(&p) {
            failures.push(format!("{name}: meta {} != {}", meta(&p).trim(), want_meta.trim()));
            continue;
        }
        let want = tiny_skia::Pixmap::load_png(&png).unwrap();
        let got = tiny_skia::Pixmap::decode_png(&to_png(&p)).unwrap();
        // Premultiply round trips through PNG: allow 2 levels, and at most 0.1% pixels off.
        let (mut off, mut max) = (0usize, 0u8);
        for (a, b) in want.data().as_chunks::<4>().0.iter().zip(got.data().as_chunks::<4>().0) {
            let d = a.iter().zip(b).map(|(x, y)| x.abs_diff(*y)).max().unwrap_or(0);
            max = max.max(d);
            if d > 2 {
                off += 1;
            }
        }
        if off * 1000 > (want.width() * want.height()) as usize {
            failures.push(format!("{name}: {off} pixels differ (max {max})"));
        }
    }
    assert!(failures.is_empty(), "{failures:#?}");
}
