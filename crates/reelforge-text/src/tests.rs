use super::*;
use crate::layout::{Ctx, layout};
use reelforge_spec::FontFace;
use reelforge_spec::builtin::LineJoin;
use rustybuzz::ttf_parser;
use std::path::{Path, PathBuf};

fn fx(name: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/fonts").join(name)
}

fn face(family: &str, files: &[&str], index: u32) -> FontFace {
    FontFace { family: family.into(), files: files.iter().map(|f| f.to_string()).collect(), index }
}

fn db() -> FontDb {
    FontDb::load_dir(
        &[
            face("Archivo", &["Archivo-wght.ttf"], 0),
            face("Vazir", &["Vazirmatn-NL-wght.ttf"], 0),
            face("CJK", &["NotoSansSC-subset.otf"], 0),
        ],
        &["Vazir".into(), "CJK".into()],
        &fx(""),
    )
    .unwrap()
}

fn run(text: &str, family: &str) -> RunState {
    RunState {
        text: text.into(),
        family: family.into(),
        weight: 400.0,
        style: FontStyle::Normal,
        axes: vec![],
        features: vec![],
        size_scale: 1.0,
        fill: PaintSample::Solid([1.0, 1.0, 1.0, 1.0]),
        opacity: 1.0,
    }
}

fn st(text: &str, family: &str, size: f32) -> TextState {
    TextState {
        runs: vec![run(text, family)],
        size: SizeRule::Px(size),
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

fn ink(p: &TextPlate) -> u64 {
    (0..p.image.h).map(|y| p.image.row(y).as_chunks::<4>().0.iter().map(|px| px[3] as u64).sum::<u64>()).sum()
}

/// Placed glyphs plus the face index of each.
fn placed(db: &FontDb, s: &TextState) -> (Vec<layout::Placed>, Vec<usize>, layout::Layout) {
    let mut ctx = Ctx::new(db);
    let lay = layout(&mut ctx, s, true).unwrap();
    let faces = lay.glyphs.iter().map(|g| ctx.var_key(g.var).0).collect();
    (lay.glyphs.clone(), faces, lay)
}

fn gid(file: &str, c: char) -> u16 {
    let data = std::fs::read(fx(file)).unwrap();
    ttf_parser::Face::parse(&data, 0).unwrap().glyph_index(c).unwrap().0
}

#[test]
fn loads_every_format_and_same_font_renders_identically() {
    let one = |files: &[&str], index: u32, text: &str| {
        let db = FontDb::load_dir(&[face("F", files, index)], &[], &fx("")).unwrap();
        render(&db, &st(text, "F", 48.0), 1.0).unwrap()
    };
    let ttf = one(&["Archivo-wght.ttf"], 0, "Hamburg");
    let woff = one(&["Archivo-wght.woff"], 0, "Hamburg");
    let ttc = one(&["pair.ttc"], 1, "Hamburg");
    assert!(ink(&ttf) > 10_000);
    assert_eq!(ttf.image.data, woff.image.data);
    assert_eq!(ttf.image.data, ttc.image.data);
    // WOFF2 (Archivo's Vietnamese unicode-range split) and CFF OpenType.
    assert!(ink(&one(&["archivo-0.woff2"], 0, "Ạỹ")) > 1000);
    assert!(ink(&one(&["NotoSansSC-subset.otf"], 0, "你好")) > 1000);
    assert!(ink(&one(&["pair.ttc"], 0, "سلام")) > 1000);
}

#[test]
fn unicode_range_splits_merge_by_coverage() {
    // Vietnamese split first: Latin letters it lacks come from the second file.
    let db = FontDb::load_dir(&[face("A", &["archivo-0.woff2", "Archivo-wght.woff"], 0)], &[], &fx("")).unwrap();
    let (_, faces, _) = placed(&db, &st("Hạ", "A", 40.0));
    assert_eq!(faces.len(), 2);
    assert_ne!(faces[0], faces[1], "H and ạ come from different files");
}

#[test]
fn errors_not_panics() {
    let e = FontDb::load_dir(&[face("X", &["missing.ttf"], 0)], &[], &fx("")).err().unwrap();
    assert!(matches!(e, Error::Io { .. }), "{e}");
    let e = FontDb::load_dir(&[face("X", &["Archivo-OFL.txt"], 0)], &[], &fx("")).err().unwrap();
    assert!(matches!(e, Error::Font { .. }), "{e}");
    let e = FontDb::load_dir(&[face("X", &["pair.ttc"], 5)], &[], &fx("")).err().unwrap();
    assert!(matches!(e, Error::Font { .. }), "{e}");
    let e = FontDb::load_dir(&[face("X", &["Archivo-wght.ttf"], 0)], &["Nope".into()], &fx("")).err().unwrap();
    assert!(matches!(e, Error::Font { .. }), "{e}");
    let db = db();
    assert!(matches!(render(&db, &st("a", "Nope", 20.0), 1.0), Err(Error::Font { .. })));
    for size in [f32::NAN, 0.0, -3.0, f32::INFINITY] {
        assert!(render(&db, &st("a", "Archivo", size), 1.0).is_err());
    }
    assert!(render(&db, &st("a", "Archivo", 20.0), 0.0).is_err());
    assert!(matches!(render(&db, &st("WWW", "Archivo", 1e7), 1.0), Err(Error::Unsupported(_))));
    let mut s = st("a", "Archivo", 20.0);
    s.size = SizeRule::FitWidth { max_w: 100.0, min: 50.0, max: 10.0 };
    assert!(render(&db, &s, 1.0).is_err());
    s.runs.clear();
    assert!(render(&db, &s, 1.0).is_err());
    // Empty text renders an empty plate.
    let p = render(&db, &st("", "Archivo", 20.0), 1.0).unwrap();
    assert_eq!((p.lines, ink(&p)), (0, 0));
}

#[test]
fn fallback_per_codepoint() {
    let db = db();
    let (_, faces, _) = placed(&db, &st("Hi سلام 你好", "Archivo", 40.0));
    let mut f = faces.clone();
    f.sort();
    f.dedup();
    assert_eq!(f, vec![0, 1, 2]);
}

#[test]
fn mixed_bidi_visual_order() {
    let db = db();
    let text = "سلام abc دنیا";
    let (g, _, _) = placed(&db, &st(text, "Vazir", 40.0));
    let a = text.find("abc").unwrap() as u32;
    let x_of = |r: std::ops::Range<u32>| g.iter().filter(|p| r.contains(&p.cluster)).map(|p| p.x).collect::<Vec<_>>();
    let latin = x_of(a..a + 3);
    assert_eq!(latin.len(), 3);
    assert!(latin.windows(2).all(|w| w[0] < w[1]), "LTR inside RTL: {latin:?}");
    let first = x_of(0..a - 1);
    let last = x_of(a + 4..text.len() as u32);
    let max = |v: &[f32]| v.iter().copied().fold(f32::MIN, f32::max);
    let min = |v: &[f32]| v.iter().copied().fold(f32::MAX, f32::min);
    assert!(min(&first) > max(&latin), "first RTL word is right of the Latin");
    assert!(max(&last) < min(&latin), "last RTL word is left of the Latin");
}

#[test]
fn zwnj_breaks_joining_but_not_the_word() {
    let db = db();
    let with = "می\u{200C}خواهم";
    let without = "میخواهم";
    let (gw, _, _) = placed(&db, &st(with, "Vazir", 40.0));
    let (go, _, _) = placed(&db, &st(without, "Vazir", 40.0));
    let ye = |g: &[layout::Placed]| g.iter().find(|p| p.cluster == 2).map(|p| p.gid);
    assert_ne!(ye(&gw), ye(&go), "ی before ZWNJ takes its final form");
    let mut s = st(with, "Vazir", 40.0);
    s.wrap_width = Some(1.0);
    assert_eq!(render(&db, &s, 1.0).unwrap().lines, 1, "no break at ZWNJ");
    let mut s = st("a\u{200D}b c", "Archivo", 40.0);
    s.wrap_width = Some(1.0);
    assert_eq!(render(&db, &s, 1.0).unwrap().lines, 2, "no break at ZWJ");
}

#[test]
fn wrapping_and_mandatory_breaks() {
    let db = db();
    let mut s = st("aaa bbb ccc", "Archivo", 40.0);
    let (one, _) = measure(&db, &s).unwrap();
    s.wrap_width = Some(one.w * 0.75);
    let p = render(&db, &s, 1.0).unwrap();
    assert_eq!(p.lines, 2);
    assert!(p.layout_box.w <= one.w * 0.75);
    let p = render(&db, &st("aaa\nbbb\n\nccc", "Archivo", 40.0), 1.0).unwrap();
    assert_eq!(p.lines, 4);
    // CJK breaks between ideographs.
    let mut s = st("你好世界你好世界", "CJK", 40.0);
    s.wrap_width = Some(170.0);
    assert_eq!(render(&db, &s, 1.0).unwrap().lines, 2);
}

#[test]
fn justify_fills_non_last_lines() {
    let db = db();
    let mut s = st("one two three four five six seven", "Archivo", 40.0);
    s.box_size = Some((400.0, 300.0));
    let right = |s: &TextState| {
        let (g, _, _) = placed(&db, s);
        let y0 = g[0].y;
        g.iter().filter(|p| p.y == y0).map(|p| p.x).fold(f32::MIN, f32::max)
    };
    let start = right(&s);
    s.align = TextAlign::Justify;
    let just = right(&s);
    assert!(just > start + 5.0 && just > 400.0 - 40.0, "{start} {just}");
}

#[test]
fn max_lines_with_ellipsis() {
    let db = db();
    let mut s = st("a long sentence that keeps going and going", "Archivo", 40.0);
    s.wrap_width = Some(300.0);
    s.max_lines = Some(1);
    s.ellipsis = Some("…".into());
    let (g, _, lay) = placed(&db, &s);
    assert_eq!(lay.lines, 1);
    assert!(lay.layout_box.w <= 300.0);
    assert_eq!(g.last().unwrap().gid, gid("Archivo-wght.ttf", '…'));
    // RTL: the ellipsis is at the left end.
    let mut s = st("این یک جملهٔ بلند است که ادامه دارد و ادامه دارد", "Vazir", 40.0);
    s.wrap_width = Some(300.0);
    s.max_lines = Some(1);
    s.ellipsis = Some("…".into());
    let (g, _, lay) = placed(&db, &s);
    assert!(lay.layout_box.w <= 300.0);
    let e = g.iter().find(|p| p.cluster == u32::MAX).unwrap();
    assert!(g.iter().all(|p| p.x >= e.x));
}

#[test]
fn fitting() {
    let db = db();
    let mut s = st("Hello world", "Archivo", 1.0);
    s.size = SizeRule::FitWidth { max_w: 500.0, min: 10.0, max: 400.0 };
    let (b, size) = measure(&db, &s).unwrap();
    assert!((b.w - 500.0).abs() < 0.5, "{b:?}");
    assert!(size > 10.0 && size < 400.0);
    s.size = SizeRule::FitWidth { max_w: 1e5, min: 10.0, max: 120.0 };
    assert_eq!(measure(&db, &s).unwrap().1, 120.0);
    // Wrapped fit-width: binary search.
    s.wrap_width = Some(300.0);
    s.size = SizeRule::FitWidth { max_w: 250.0, min: 10.0, max: 400.0 };
    let (b, _) = measure(&db, &s).unwrap();
    assert!(b.w <= 250.01 && b.w > 200.0, "{b:?}");

    let mut s = st("The quick brown fox jumps over the lazy dog", "Archivo", 1.0);
    s.size = SizeRule::FitBox { w: 400.0, h: 200.0, min: 8.0, max: 300.0 };
    let (b, size) = measure(&db, &s).unwrap();
    assert!(b.w <= 400.01 && b.h <= 200.01, "{b:?}");
    s.size = SizeRule::Px(size * 1.03);
    s.wrap_width = Some(400.0);
    let (b2, _) = measure(&db, &s).unwrap();
    assert!(b2.w > 400.0 || b2.h > 200.0, "fit is the largest: {b2:?}");
}

#[test]
fn variable_weight_axes_and_instances() {
    let db = db();
    let mut s = st("Hamburg", "Archivo", 60.0);
    s.runs[0].weight = 100.0;
    let thin = ink(&render(&db, &s, 1.0).unwrap());
    s.runs[0].weight = 900.0;
    let black = ink(&render(&db, &s, 1.0).unwrap());
    assert!(black as f64 > thin as f64 * 1.8, "{thin} {black}");
    // An explicit wght axis wins over the weight.
    s.runs[0].axes = vec![(*b"wght", 100.0)];
    assert_eq!(ink(&render(&db, &s, 1.0).unwrap()), thin);
    assert_eq!(db.axes("Vazir")[0].tag, *b"wght");
    let inst = db.named_instances("Archivo");
    let bold = inst.iter().find(|i| i.name == "Bold").unwrap();
    assert_eq!(bold.coords, vec![(*b"wght", 700.0)]);
    // Vazirmatn-NL has instances without names.
    assert_eq!(db.named_instances("Vazir").len(), 9);
}

#[test]
fn opentype_features_per_run() {
    let db = db();
    let w = |feat: Vec<([u8; 4], u32)>| {
        let mut s = st("AVAVAV To Ty", "Archivo", 60.0);
        s.runs[0].features = feat;
        measure(&db, &s).unwrap().0.w
    };
    assert!(w(vec![(*b"kern", 0)]) > w(vec![]) + 1.0);
}

#[test]
fn synthetic_italic_and_rich_runs() {
    let db = db();
    let mut s = st("Hamburg", "Archivo", 60.0);
    let upright = render(&db, &s, 1.0).unwrap();
    s.runs[0].style = FontStyle::Italic;
    let (g, _, _) = placed(&db, &s);
    assert!(g.iter().all(|p| p.skew));
    let italic = render(&db, &s, 1.0).unwrap();
    assert_ne!(upright.image.data, italic.image.data);

    let mut s = st("Big", "Archivo", 60.0);
    s.runs.push(RunState { size_scale: 0.5, ..run(" small", "Archivo") });
    let (g, _, _) = placed(&db, &s);
    assert_eq!(g[0].px, 60.0);
    assert_eq!(g.last().unwrap().px, 30.0);
}

#[test]
fn line_metrics_match_hhea() {
    // Expected values read from each file's hhea/head tables with python struct.
    let db = db();
    let m = |f, w| db.line_metrics(f, w).unwrap();
    assert_eq!(m("Archivo", 800.0), LineMetrics { upm: 1000, asc: 878, desc: -210, gap: 0 });
    assert_eq!(m("Vazir", 400.0), LineMetrics { upm: 2048, asc: 2100, desc: -1100, gap: 0 });
    assert_eq!(db.line_metrics("Nope", 400.0), None);
}

#[test]
fn stroke_join_changes_plate() {
    let db = db();
    let mut s = st("W", "Archivo", 80.0);
    let mut plate = |j| {
        s.stroke = Some((14.0, PaintSample::Solid([1.0, 0.0, 0.0, 1.0]), j));
        render(&db, &s, 1.0).unwrap()
    };
    let (miter, round, bevel) = (plate(LineJoin::Miter), plate(LineJoin::Round), plate(LineJoin::Bevel));
    // Miter spikes reach further than round, round further than bevel.
    assert!(miter.ink_box.w > round.ink_box.w + 1.0, "{} {}", miter.ink_box.w, round.ink_box.w);
    assert!(ink(&round) != ink(&bevel) && ink(&miter) > ink(&round) && ink(&round) > ink(&bevel));
}

#[test]
fn paint_extents() {
    let db = db();
    let mut s = st("Hi", "Archivo", 60.0);
    let plain = render(&db, &s, 1.0).unwrap();
    s.shadows = vec![(-20.0, 30.0, 10.0, [0.0, 0.0, 0.0, 0.8])];
    let sh = render(&db, &s, 1.0).unwrap();
    assert!(sh.origin.0 < plain.origin.0 - 20.0);
    assert!(sh.origin.1 + sh.image.h as f32 > plain.origin.1 + plain.image.h as f32 + 30.0);
    assert!(sh.ink_box.w > plain.ink_box.w + 20.0);
    s.shadows.clear();
    s.background = Some(([0.0, 0.0, 1.0, 1.0], [10.0, 20.0, 10.0, 20.0], 8.0));
    let bg = render(&db, &s, 1.0).unwrap();
    let lb = bg.layout_box;
    assert!((bg.ink_box.x - (lb.x - 20.0)).abs() <= 1.0 && (bg.ink_box.w - (lb.w + 40.0)).abs() <= 2.0, "{bg:?}");
    s.background = None;
    s.stroke = Some((6.0, PaintSample::Solid([1.0, 0.0, 0.0, 1.0]), LineJoin::Miter));
    let st_ = render(&db, &s, 1.0).unwrap();
    assert!(st_.ink_box.w > plain.ink_box.w + 4.0);
    // Device scale 2 doubles the plate.
    let p2 = render(&db, &st("Hi", "Archivo", 60.0), 2.0).unwrap();
    assert!((p2.image.w as i64 - 2 * plain.image.w as i64).abs() <= 2);
    assert!((p2.ink_box.w - plain.ink_box.w).abs() <= 1.0);
}

#[test]
fn vertical_alignment() {
    let db = db();
    let mut s = st("Hi", "Archivo", 50.0);
    s.box_size = Some((300.0, 500.0));
    let y = |s: &TextState| placed(&db, s).0[0].y;
    let top = y(&s);
    s.vertical_align = VerticalAlign::Bottom;
    let bottom = y(&s);
    s.vertical_align = VerticalAlign::Middle;
    let mid = y(&s);
    assert!((bottom - top - (500.0 - 60.0)).abs() < 0.01, "{top} {bottom}");
    assert!((mid - (top + bottom) / 2.0).abs() < 0.01);
    s.vertical_align = VerticalAlign::Baseline;
    let (g, _, lay) = placed(&db, &s);
    assert_eq!(g[0].y, 0.0);
    assert!(lay.layout_box.y < 0.0);
}

#[test]
fn state_key() {
    let a = st("Hi", "Archivo", 50.0);
    let mut b = a.clone();
    assert_eq!(a.key(), b.key());
    b.tracking = -0.0;
    assert_eq!(a.key(), b.key());
    b.runs[0].weight = 401.0;
    assert_ne!(a.key(), b.key());
    let mut c = a.clone();
    c.shadows.push((0.0, 0.0, 0.0, [0.0; 4]));
    assert_ne!(a.key(), c.key());
}

#[test]
fn from_params_samples_and_merges() {
    let p: TextParams = serde_json::from_value(serde_json::json!({
        "runs": [{"text": "a"}, {"text": "b", "font": {"family": "Vazir", "weight": 700, "axes": {"wdth": 90}, "features": {"liga": 0}}, "size_scale": 0.5, "opacity": 0.25}],
        "font": {"family": "Archivo", "axes": {"wght": 300, "opsz": 12}, "features": {"tnum": 1}},
        "size": {"px": 48},
        "fill": {"gradient": {"kind": "conic", "from": [10, 10], "to": [10, 20], "stops": [{"at": 0, "color": [1, 0, 0, 1]}]}},
        "shadows": [{"offset": [1, 2], "blur": 3, "color": [0, 0, 0, 1]}],
        "background": {"color": [0, 0, 0, 0.5], "padding": [1, 2, 3, 4], "radius": 5}
    }))
    .unwrap();
    let s = TextState::from_params(&p, 0.0);
    assert_eq!(s.size, SizeRule::Px(48.0));
    assert_eq!(s.runs[0].family, "Archivo");
    assert_eq!(s.runs[1].family, "Vazir");
    assert_eq!(s.runs[1].weight, 700.0);
    assert_eq!(s.runs[1].axes, vec![(*b"opsz", 12.0), (*b"wdth", 90.0), (*b"wght", 300.0)]);
    assert_eq!(s.runs[1].features, vec![(*b"liga", 0), (*b"tnum", 1)]);
    assert_eq!((s.runs[1].size_scale, s.runs[1].opacity), (0.5, 0.25));
    assert!(matches!(s.runs[0].fill, PaintSample::Conic { angle_deg, .. } if (angle_deg - 90.0).abs() < 1e-4));
    assert_eq!(s.shadows, vec![(1.0, 2.0, 3.0, [0.0, 0.0, 0.0, 1.0])]);
    assert_eq!(s.background, Some(([0.0, 0.0, 0.0, 0.5], [1.0, 2.0, 3.0, 4.0], 5.0)));
}

#[test]
fn shared_across_threads_and_deterministic() {
    fn sync<T: Sync + Send>() {}
    sync::<FontDb>();
    let db = db();
    let s = st("Hello سلام 你好", "Archivo", 40.0);
    let a = render(&db, &s, 1.0).unwrap();
    let b = std::thread::scope(|sc| sc.spawn(|| render(&db, &s, 1.0).unwrap()).join().unwrap());
    assert_eq!(a.image.data, b.image.data);
    assert_eq!(a.origin, b.origin);
}
