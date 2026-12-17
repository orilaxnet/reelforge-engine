//! Golden images: small scenes rendered and compared with PNGs in tests/fixtures/golden
//! (the premultiplied bytes stored as RGBA). A byte may differ by 1 (libm differences
//! across platforms). Regenerate after an intended change with
//! `REELFORGE_BLESS=1 cargo test -p reelforge-raster --test golden`, and look at them.

use reelforge_raster::*;
use reelforge_spec::{BlendMode, ColorTags, Matrix, Range};
use std::path::PathBuf;

fn golden_path(name: &str, ext: &str) -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/golden").join(format!("{name}.{ext}"))
}

fn bless() -> bool {
    std::env::var_os("REELFORGE_BLESS").is_some()
}

fn tight(img: &RgbaPremul) -> Vec<u8> {
    (0..img.h).flat_map(|y| img.row(y).to_vec()).collect()
}

fn compare(name: &str, got: &[u8], want: &[u8]) {
    assert_eq!(got.len(), want.len(), "{name}: size changed");
    let diffs: Vec<usize> = (0..got.len()).filter(|&i| got[i].abs_diff(want[i]) > 1).collect();
    assert!(diffs.is_empty(), "{name}: {} bytes differ by more than 1, first at byte {}", diffs.len(), diffs[0]);
}

fn check(name: &str, img: &RgbaPremul) {
    let path = golden_path(name, "png");
    let data = tight(img);
    if bless() {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        image::save_buffer(&path, &data, img.w, img.h, image::ExtendedColorType::Rgba8).unwrap();
        return;
    }
    let want = image::open(&path).unwrap_or_else(|e| panic!("{name}: {e} (bless first)")).to_rgba8();
    assert_eq!((want.width(), want.height()), (img.w, img.h), "{name}: size");
    compare(name, &data, want.as_raw());
}

fn check_raw(name: &str, data: &[u8]) {
    let path = golden_path(name, "yuv");
    if bless() {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, data).unwrap();
        return;
    }
    compare(name, data, &std::fs::read(&path).unwrap_or_else(|e| panic!("{name}: {e} (bless first)")));
}

/// 16x12 checker with coloured quadrants and a transparent hole.
fn checker() -> RgbaPremul {
    let mut img = RgbaPremul::new(16, 12);
    for y in 0..12u32 {
        for (x, p) in img.row_mut(y).as_chunks_mut::<4>().0.iter_mut().enumerate() {
            let x = x as u32;
            let on = (x / 2 + y / 2).is_multiple_of(2);
            let c = match (x < 8, y < 6) {
                (true, true) => [230, 40, 40],
                (false, true) => [40, 200, 60],
                (true, false) => [40, 80, 230],
                (false, false) => [240, 220, 40],
            };
            let px = if (6..10).contains(&x) && (4..8).contains(&y) {
                [0, 0, 0, 0]
            } else if on {
                [c[0], c[1], c[2], 255]
            } else {
                [c[0] / 3, c[1] / 3, c[2] / 3, 255]
            };
            p.copy_from_slice(&px);
        }
    }
    img
}

fn backdrop(w: u32, h: u32) -> RgbaPremul {
    let mut img = RgbaPremul::new(w, h);
    let paint = PaintSample::Linear { from: (0.0, 0.0), to: (w as f32, h as f32), stops: vec![(0.0, [0.1, 0.1, 0.2, 1.0]), (0.5, [0.9, 0.6, 0.3, 1.0]), (1.0, [0.2, 0.8, 0.9, 1.0])] };
    fill_paint(&mut img, &paint, &Affine::IDENTITY, 1.0, BlendMode::Normal);
    img
}

#[test]
fn warp_filters_rotated_and_scaled() {
    let src = checker();
    let mut out = backdrop(144, 48);
    let m = Affine::translate(-8.0, -6.0).then(&Affine::scale(2.3, 2.1)).then(&Affine::rotate(21.0)).then(&Affine::translate(24.3, 24.6));
    for (i, s) in [Sampling::Nearest, Sampling::Bilinear, Sampling::Bicubic].into_iter().enumerate() {
        draw_image(&mut out, &src, &m.then(&Affine::translate(48.0 * i as f64, 0.0)), 1.0, BlendMode::Normal, s, None);
    }
    check("warp-filters", &out);
}

#[test]
fn warp_ken_burns_steps_and_clip() {
    let src = checker();
    let mut out = backdrop(160, 40);
    for i in 0..4 {
        let s = 2.0 + 0.137 * i as f64;
        let m = Affine::scale(s, s).then(&Affine::translate(40.0 * i as f64 + 2.0 + 0.25 * i as f64, 3.6));
        let clip = IRect { x: 40 * i + 4, y: 4, w: 32, h: 30 };
        draw_image(&mut out, &src, &m, 0.85, BlendMode::Normal, Sampling::Bilinear, Some(clip));
    }
    check("warp-ken-burns", &out);
}

#[test]
fn every_blend_mode() {
    let modes = [
        BlendMode::Normal,
        BlendMode::Multiply,
        BlendMode::Screen,
        BlendMode::Overlay,
        BlendMode::Darken,
        BlendMode::Lighten,
        BlendMode::Add,
        BlendMode::ColorDodge,
        BlendMode::ColorBurn,
        BlendMode::HardLight,
        BlendMode::SoftLight,
        BlendMode::Difference,
        BlendMode::Exclusion,
    ];
    let mut out = backdrop(13 * 16, 32);
    let src = checker();
    for (i, m) in modes.into_iter().enumerate() {
        composite(&mut out, &src, 16 * i as i32, 4, 1.0, m);
        composite(&mut out, &src, 16 * i as i32, 18, 0.5, m);
    }
    check("blend-modes", &out);
}

#[test]
fn shapes_paints_masks_mattes() {
    let mut out = RgbaPremul::new(128, 64);
    let red = [0.9, 0.2, 0.1, 1.0];
    let stops = vec![(0.0, [1.0, 0.9, 0.2, 1.0]), (0.4, [0.9, 0.1, 0.5, 0.8]), (1.0, [0.1, 0.3, 1.0, 0.0])];
    let rr = ShapeSample::Rect { rect: RectF { x: 2.5, y: 3.0, w: 40.0, h: 26.0 }, radius: 9.0 };
    fill(&mut out, &rr, &PaintSample::Linear { from: (2.5, 3.0), to: (42.5, 29.0), stops: stops.clone() }, &Affine::IDENTITY, 1.0, BlendMode::Normal);
    let el = ShapeSample::Ellipse { rect: RectF { x: 0.0, y: 0.0, w: 36.0, h: 24.0 } };
    let m = Affine::rotate(-25.0).then(&Affine::translate(52.0, 18.0));
    fill(&mut out, &el, &PaintSample::Radial { centre: (18.0, 12.0), radius: 18.0, stops: stops.clone() }, &m, 1.0, BlendMode::Normal);
    let star = ShapeSample::Path("M16 0 L20 11 L32 12 L23 19 L26 31 L16 24 L6 31 L9 19 L0 12 L12 11 Z".into());
    fill(&mut out, &star, &PaintSample::Conic { centre: (16.0, 16.0), angle_deg: -90.0, stops }, &Affine::translate(92.0, 1.0), 1.0, BlendMode::Normal);
    let arc = ShapeSample::Path("M4 60 a20 14 0 0 1 40 0 z".into());
    fill(&mut out, &arc, &PaintSample::Solid(red), &Affine::IDENTITY, 0.7, BlendMode::Normal);
    // A feathered elliptical mask with a subtracted bar, then a luma matte from text-like stripes.
    let mut acc = Plane::new(128, 64, 0);
    let mask = coverage(128, 64, &ShapeSample::Ellipse { rect: RectF { x: 8.0, y: 4.0, w: 112.0, h: 56.0 } }, &Affine::IDENTITY, 6.0);
    combine_mask(&mut acc, &mask, reelforge_spec::MaskMode::Add, false);
    let bar = coverage(128, 64, &ShapeSample::Rect { rect: RectF { x: 0.0, y: 30.0, w: 128.0, h: 3.0 }, radius: 0.0 }, &Affine::IDENTITY, 0.0);
    combine_mask(&mut acc, &bar, reelforge_spec::MaskMode::Subtract, false);
    apply_mask(&mut out, &acc);
    let mut stripes = RgbaPremul::new(128, 64);
    for y in 0..64 {
        for (x, p) in stripes.row_mut(y).as_chunks_mut::<4>().0.iter_mut().enumerate() {
            let v = if (x / 6) % 4 == 3 { 40 } else { 255 };
            p.copy_from_slice(&[v, v, v, 255]);
        }
    }
    apply_mask(&mut out, &matte(&stripes, reelforge_spec::MatteMode::Luma));
    check("shapes-masks", &out);
}

#[test]
fn effects_chain() {
    let tile = |f: &dyn Fn(&mut RgbaPremul)| {
        let mut t = RgbaPremul::new(32, 32);
        let src = checker();
        draw_image(&mut t, &src, &Affine::scale(1.25, 1.25).then(&Affine::translate(6.0, 8.5)), 1.0, BlendMode::Normal, Sampling::Bilinear, None);
        f(&mut t);
        t
    };
    let curves = [effects::curve_lut(&[(0.0, 0.1), (0.3, 0.15), (0.7, 0.9), (1.0, 0.95)]), effects::levels_lut(0.1, 0.9, 1.4, 0.0, 1.0), effects::curve_lut(&[])];
    let mut lut = String::from("LUT_3D_SIZE 3\n");
    for b in 0..3 {
        for g in 0..3 {
            for r in 0..3 {
                lut += &format!("{} {} {}\n", (b as f32) / 2.0, r as f32 / 2.0, g as f32 / 2.0);
            }
        }
    }
    let lut = effects::Lut3d::parse_cube(&lut).unwrap();
    let tiles = [
        tile(&|t| gaussian_blur(t, 1.5)),
        tile(&|t| gaussian_blur(t, 6.0)),
        tile(&|t| color_matrix(t, &effects::sepia_matrix(1.0))),
        tile(&|t| color_matrix(t, &effects::hue_rotate_matrix(120.0))),
        tile(&|t| effects::apply_tone_luts(t, &curves)),
        tile(&|t| effects::apply_lut3d(t, &lut, 0.75)),
        tile(&|t| effects::vignette(t, 0.8, 0.3, 0.6)),
        tile(&|t| effects::drop_shadow(t, 3.0, 2.0, 2.0, [0.0, 0.0, 0.3, 0.8])),
        tile(&|t| effects::grain(t, 0.3, 42)),
        tile(&|t| effects::sharpen(t, 1.5, 1.0)),
    ];
    let mut out = RgbaPremul::new(32 * tiles.len() as u32, 32);
    for (i, t) in tiles.iter().enumerate() {
        composite(&mut out, t, 32 * i as i32, 0, 1.0, BlendMode::Normal);
    }
    check("effects", &out);
}

#[test]
fn yuv_conversions() {
    let img = backdrop(18, 7);
    let mut bytes = Vec::new();
    for (m, r) in [(Matrix::Bt601, Range::Limited), (Matrix::Bt709, Range::Limited), (Matrix::Bt709, Range::Full), (Matrix::Bt2020nc, Range::Limited)] {
        let tags = ColorTags { matrix: m, range: r, ..ColorTags::default() };
        let mut f = PlaneI420::new(18, 7);
        to_i420(&img, &mut f, &tags);
        for p in [&f.y, &f.u, &f.v] {
            for y in 0..p.h {
                bytes.extend_from_slice(p.row(y));
            }
        }
    }
    check_raw("i420-matrices", &bytes);
}

// ---------------------------------------------------------------- shape strokes

use reelforge_spec::builtin::{LineCap, LineJoin};

fn stroke_of(d: &str, width: f32, cap: LineCap, join: LineJoin, dash: &[f32], dash_offset: f32, trim: Option<(f32, f32)>) -> ShapeSample {
    ShapeSample::Stroke {
        base: Box::new(ShapeSample::Path(d.into())),
        stroke: StrokeSample { width, cap, join, miter_limit: 4.0, dash: dash.to_vec(), dash_offset, trim },
    }
}

fn alpha_at(img: &RgbaPremul, x: u32, y: u32) -> u8 {
    img.row(y)[x as usize * 4 + 3]
}

fn alpha_sum(img: &RgbaPremul) -> u64 {
    (0..img.h).map(|y| img.row(y).chunks_exact(4).map(|p| p[3] as u64).sum::<u64>()).sum()
}

fn paint_stroke(img: &mut RgbaPremul, s: &ShapeSample, at: (f64, f64)) {
    fill(img, s, &PaintSample::Solid([0.95, 0.75, 0.2, 1.0]), &Affine::translate(at.0, at.1), 1.0, BlendMode::Normal);
}

#[test]
fn stroke_round_cap_join_polyline() {
    let d = "M10 28 L36 6 L62 28 L100 28";
    let mut img = RgbaPremul::new(120, 72);
    paint_stroke(&mut img, &stroke_of(d, 9.0, LineCap::Round, LineJoin::Round, &[], 0.0, None), (0.0, 0.0));
    paint_stroke(&mut img, &stroke_of(d, 9.0, LineCap::Butt, LineJoin::Miter, &[], 0.0, None), (0.0, 36.0));
    // Round cap reaches 4.5 px past the end point; the butt cap stops at it.
    assert!(alpha_at(&img, 103, 28) > 200, "round cap missing");
    assert_eq!(alpha_at(&img, 103, 28 + 36), 0, "butt cap must stop at the end");
    // Round join: the outer corner at the apex is rounded, the mitre reaches higher.
    assert_eq!(alpha_at(&img, 36, 0), 0);
    assert!(alpha_at(&img, 36, 36 + 1) > 200 || alpha_at(&img, 36, 36 + 2) > 200, "mitre tip missing");
    check("stroke_round_cap_join", &img);
}

#[test]
fn stroke_dashed_arc() {
    let d = "M8 50 A40 40 0 0 1 88 50";
    let mut img = RgbaPremul::new(96, 56);
    paint_stroke(&mut img, &stroke_of(d, 5.0, LineCap::Butt, LineJoin::Miter, &[12.0, 7.0], 5.0, None), (0.0, 0.0));
    let full = {
        let mut f = RgbaPremul::new(96, 56);
        paint_stroke(&mut f, &stroke_of(d, 5.0, LineCap::Butt, LineJoin::Miter, &[], 0.0, None), (0.0, 0.0));
        alpha_sum(&f)
    };
    // 12 on / 19 period: about 63% of the solid arc is covered.
    let ratio = alpha_sum(&img) as f64 / full as f64;
    assert!((0.55..0.70).contains(&ratio), "dash coverage {ratio}");
    let mut shifted = RgbaPremul::new(96, 56);
    paint_stroke(&mut shifted, &stroke_of(d, 5.0, LineCap::Butt, LineJoin::Miter, &[12.0, 7.0], 11.0, None), (0.0, 0.0));
    assert_ne!(tight(&img), tight(&shifted), "dash_offset must move the dashes");
    check("stroke_dashed_arc", &img);
}

#[test]
fn stroke_trim_draw_on() {
    let d = "M6 40 C6 4 54 4 54 40 L54 56";
    let mut sums = Vec::new();
    let mut img = RgbaPremul::new(3 * 60, 64);
    for (i, end) in [0.25f32, 0.6, 1.0].into_iter().enumerate() {
        let before = alpha_sum(&img);
        paint_stroke(&mut img, &stroke_of(d, 6.0, LineCap::Round, LineJoin::Round, &[], 0.0, Some((0.0, end))), (i as f64 * 60.0, 0.0));
        sums.push(alpha_sum(&img) - before);
    }
    assert!(sums[0] > 0 && sums[0] < sums[1] && sums[1] < sums[2], "trim must grow monotonically: {sums:?}");
    let r = sums[1] as f64 / sums[2] as f64;
    assert!((0.5..0.7).contains(&r), "60% trim covers {r} of the whole");
    check("stroke_trim_draw_on", &img);
}
