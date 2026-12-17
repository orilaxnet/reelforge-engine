//! Shapes (tiny-skia coverage), paints (solid, linear/radial/conic gradients
//! interpolated in premultiplied space like CSS), masks and track mattes.

use crate::blend::{blend_row, load, opacity_q8, scale_px};
use crate::blur::{Buf, blur};
use crate::{Affine, PaintSample, Plane, RgbaPremul, ShapeSample, svgpath};
use reelforge_spec::{BlendMode, Color, MaskMode, MatteMode, Result};
use tiny_skia::{FillRule, Mask, Path, PathBuilder, Rect, Transform};

/// Circle-to-cubic control distance.
const KAPPA: f32 = 0.552_284_8;

/// The shape as a path in content pixels; `Ok(None)` when it has no area.
pub(crate) fn shape_path(shape: &ShapeSample, res_scale: f32) -> Result<Option<Path>> {
    Ok(match shape {
        ShapeSample::Rect { rect, radius } => rounded_rect(rect.x, rect.y, rect.w, rect.h, *radius),
        ShapeSample::Ellipse { rect } => {
            Rect::from_xywh(rect.x, rect.y, rect.w, rect.h).and_then(PathBuilder::from_oval)
        }
        ShapeSample::Path(d) => Some(svgpath::parse(d)?),
        ShapeSample::Stroke { base, stroke } => match shape_path(base, res_scale)? {
            Some(p) => crate::stroke::outline(&p, stroke, res_scale),
            None => None,
        },
    })
}

fn rounded_rect(x: f32, y: f32, w: f32, h: f32, r: f32) -> Option<Path> {
    let rect = Rect::from_xywh(x, y, w, h)?;
    let r = if r.is_finite() { r.max(0.0).min(w / 2.0).min(h / 2.0) } else { 0.0 };
    if r <= 0.0 {
        return Some(PathBuilder::from_rect(rect));
    }
    let (x1, y1, k) = (x + w, y + h, r * (1.0 - KAPPA));
    let mut pb = PathBuilder::new();
    pb.move_to(x + r, y);
    pb.line_to(x1 - r, y);
    pb.cubic_to(x1 - k, y, x1, y + k, x1, y + r);
    pb.line_to(x1, y1 - r);
    pb.cubic_to(x1, y1 - k, x1 - k, y1, x1 - r, y1);
    pb.line_to(x + r, y1);
    pb.cubic_to(x + k, y1, x, y1 - k, x, y1 - r);
    pb.line_to(x, y + r);
    pb.cubic_to(x, y + k, x + k, y, x + r, y);
    pb.close();
    pb.finish()
}

/// Geometric mean scale of `m`, for curve flattening in content space.
fn res_of(m: &Affine) -> f32 {
    let s = (m.0[0] * m.0[3] - m.0[1] * m.0[2]).abs().sqrt() as f32;
    if s.is_finite() && s > 0.0 { s } else { 1.0 }
}

fn ts(m: &Affine) -> Option<Transform> {
    let v = m.0.map(|x| x as f32);
    v.iter().all(|x| x.is_finite()).then(|| Transform::from_row(v[0], v[1], v[2], v[3], v[4], v[5]))
}

/// Coverage of `path` mapped by `m`, over the device rectangle `(x, y, w, h)`.
fn mask_of(path: &Path, m: &Affine, x: i32, y: i32, w: u32, h: u32) -> Option<Mask> {
    let dev = path.clone().transform(ts(m)?)?;
    let mut mask = Mask::new(w, h)?;
    mask.fill_path(&dev, FillRule::Winding, true, Transform::from_translate(-x as f32, -y as f32));
    Some(mask)
}

pub(crate) fn coverage(w: u32, h: u32, shape: &ShapeSample, to_dst: &Affine, feather: f32) -> Plane {
    let mut plane = Plane::new(w, h, 0);
    let Ok(Some(path)) = shape_path(shape, res_of(to_dst)) else { return plane };
    let Some(mask) = mask_of(&path, to_dst, 0, 0, w, h) else { return plane };
    for (y, src) in mask.data().chunks_exact(w as usize).enumerate() {
        plane.row_mut(y as u32).copy_from_slice(src);
    }
    if feather > 0.0 {
        blur_plane(&mut plane, feather / 2.0);
    }
    plane
}

/// Gaussian blur of a plane, sigma in pixels.
pub(crate) fn blur_plane(p: &mut Plane, sigma: f32) {
    let (w, h, stride) = (p.w as usize, p.h as usize, p.stride);
    blur(Buf { data: &mut p.data, w, h, stride, ch: 1 }, sigma);
}

pub(crate) fn fill(dst: &mut RgbaPremul, shape: &ShapeSample, paint: &PaintSample, to_dst: &Affine, opacity: f32, blend: BlendMode) {
    let o = opacity_q8(opacity);
    if o == 0 || dst.w == 0 || dst.h == 0 {
        return;
    }
    let Ok(Some(path)) = shape_path(shape, res_of(to_dst)) else { return };
    let Some(tf) = ts(to_dst) else { return };
    let Some(dev) = path.clone().transform(tf) else { return };
    let b = dev.bounds();
    let x0 = (b.left().floor().max(0.0) as i64).min(dst.w as i64) as i32;
    let y0 = (b.top().floor().max(0.0) as i64).min(dst.h as i64) as i32;
    let x1 = (b.right().ceil().max(0.0) as i64).min(dst.w as i64) as i32;
    let y1 = (b.bottom().ceil().max(0.0) as i64).min(dst.h as i64) as i32;
    if x1 <= x0 || y1 <= y0 {
        return;
    }
    let (bw, bh) = ((x1 - x0) as u32, (y1 - y0) as u32);
    let Some(mask) = mask_of(&path, to_dst, x0, y0, bw, bh) else { return };
    let Some(shader) = Shader::new(paint, to_dst) else { return };
    let mut row = vec![0u8; bw as usize * 4];
    for (j, cov) in mask.data().chunks_exact(bw as usize).enumerate() {
        let y = y0 + j as i32;
        if cov.iter().all(|&c| c == 0) {
            continue;
        }
        shader.row(x0, y, cov, &mut row);
        let d = &mut dst.row_mut(y as u32)[x0 as usize * 4..x1 as usize * 4];
        blend_row(d, &row, o, blend);
    }
}

/// Fill the whole of `dst` with `paint` (gradient layers without a shape).
pub(crate) fn fill_rect_paint(dst: &mut RgbaPremul, paint: &PaintSample, to_dst: &Affine, opacity: f32, blend: BlendMode) {
    let o = opacity_q8(opacity);
    let Some(shader) = Shader::new(paint, to_dst) else { return };
    let full = vec![255u8; dst.w as usize];
    let mut row = vec![0u8; dst.w as usize * 4];
    for y in 0..dst.h {
        shader.row(0, y as i32, &full, &mut row);
        blend_row(dst.row_mut(y), &row, o, blend);
    }
}

fn premul(c: &Color) -> [f32; 4] {
    let c = c.map(|v| if v.is_finite() { v.clamp(0.0, 1.0) } else { 0.0 });
    [c[0] * c[3], c[1] * c[3], c[2] * c[3], c[3]]
}

fn pack(c: [f32; 4]) -> u32 {
    let b = c.map(|v| (v * 255.0 + 0.5).clamp(0.0, 255.0) as u32);
    b[0].min(b[3]) | (b[1].min(b[3]) << 8) | (b[2].min(b[3]) << 16) | (b[3] << 24)
}

/// 256-entry premultiplied colour ramp over `t` in 0..1 (pad spread).
fn ramp(stops: &[(f32, Color)]) -> Option<Box<[u32; 256]>> {
    if stops.is_empty() {
        return None;
    }
    let mut s: Vec<(f32, [f32; 4])> = stops.iter().map(|(t, c)| (if t.is_finite() { t.clamp(0.0, 1.0) } else { 0.0 }, premul(c))).collect();
    // CSS: a stop never sits before an earlier one.
    for i in 1..s.len() {
        s[i].0 = s[i].0.max(s[i - 1].0);
    }
    let mut lut = Box::new([0u32; 256]);
    for (i, out) in lut.iter_mut().enumerate() {
        let t = i as f32 / 255.0;
        let c = match s.iter().position(|st| st.0 >= t) {
            None => s[s.len() - 1].1,
            Some(0) => s[0].1,
            Some(k) => {
                let (a, b) = (s[k - 1], s[k]);
                // At a hard stop (equal offsets) the later colour wins from t onwards.
                let f = if b.0 > a.0 { (t - a.0) / (b.0 - a.0) } else { 1.0 };
                [0, 1, 2, 3].map(|j| a.1[j] + (b.1[j] - a.1[j]) * f)
            }
        };
        *out = pack(c);
    }
    Some(lut)
}

enum Kind {
    Solid(u32),
    Linear { p0: (f64, f64), d: (f64, f64), inv_len2: f64 },
    Radial { c: (f64, f64), inv_r: f64 },
    Conic { c: (f64, f64), start: f64 },
}

/// A paint evaluated at device pixel centres (through the inverse of `to_dst`).
struct Shader {
    kind: Kind,
    lut: Option<Box<[u32; 256]>>,
    inv: Affine,
}

impl Shader {
    fn new(paint: &PaintSample, to_dst: &Affine) -> Option<Shader> {
        let inv = to_dst.invert()?;
        let p = |v: (f32, f32)| (v.0 as f64, v.1 as f64);
        let (kind, lut) = match paint {
            PaintSample::Solid(c) => (Kind::Solid(pack(premul(c))), None),
            PaintSample::Linear { from, to, stops } => {
                let (a, b) = (p(*from), p(*to));
                let d = (b.0 - a.0, b.1 - a.1);
                let l2 = d.0 * d.0 + d.1 * d.1;
                let inv_len2 = if l2 > 1e-12 && l2.is_finite() { 1.0 / l2 } else { 0.0 };
                (Kind::Linear { p0: a, d, inv_len2 }, ramp(stops))
            }
            PaintSample::Radial { centre, radius, stops } => {
                let r = *radius as f64;
                let inv_r = if r > 1e-9 && r.is_finite() { 1.0 / r } else { f64::INFINITY };
                (Kind::Radial { c: p(*centre), inv_r }, ramp(stops))
            }
            PaintSample::Conic { centre, angle_deg, stops } => {
                let a = if angle_deg.is_finite() { *angle_deg as f64 } else { 0.0 };
                (Kind::Conic { c: p(*centre), start: a }, ramp(stops))
            }
        };
        if !matches!(kind, Kind::Solid(_)) && lut.is_none() {
            return None;
        }
        Some(Shader { kind, lut, inv })
    }

    /// Gradient parameter at content point `(x, y)`, in 0..1.
    fn t(&self, x: f64, y: f64) -> f64 {
        match self.kind {
            Kind::Solid(_) => 0.0,
            Kind::Linear { p0, d, inv_len2 } => {
                if inv_len2 == 0.0 { 1.0 } else { ((x - p0.0) * d.0 + (y - p0.1) * d.1) * inv_len2 }
            }
            Kind::Radial { c, inv_r } => ((x - c.0).hypot(y - c.1) * inv_r).min(1.0),
            Kind::Conic { c, start } => {
                // Degrees clockwise (y down) from +x, measured from `start`.
                let a = (y - c.1).atan2(x - c.0).to_degrees();
                (a - start).rem_euclid(360.0) / 360.0
            }
        }
    }

    fn row(&self, x0: i32, y: i32, cov: &[u8], out: &mut [u8]) {
        let [a, b, c, d, e, f] = self.inv.0;
        let yc = y as f64 + 0.5;
        let content = |k: usize| {
            let xc = (x0 as i64 + k as i64) as f64 + 0.5;
            (a * xc + c * yc + e, b * xc + d * yc + f)
        };
        let lut = |t: f64| self.lut.as_ref().map_or(0, |l| l[((t.clamp(0.0, 1.0) * 255.0 + 0.5) as usize).min(255)]);
        let n = out.len() / 4;
        match self.kind {
            Kind::Solid(p) => out.as_chunks_mut::<4>().0.iter_mut().for_each(|o| o.copy_from_slice(&p.to_le_bytes())),
            Kind::Linear { .. } => {
                // t is affine in the column: step it in 16.16 fixed point.
                let (p0, p1) = (content(0), content(1));
                let t0 = self.t(p0.0, p0.1);
                let dt = self.t(p1.0, p1.1) - t0;
                let q = |x: f64| (x * 255.0 * 65536.0).clamp(-1e15, 1e15) as i64;
                let (mut tq, dq) = (q(t0) + 32768, q(dt));
                let l = self.lut.as_deref();
                for o in out.as_chunks_mut::<4>().0.iter_mut() {
                    let i = (tq >> 16).clamp(0, 255) as usize;
                    o.copy_from_slice(&l.map_or(0, |l| l[i]).to_le_bytes());
                    tq += dq;
                }
            }
            _ => {
                for (k, o) in out.as_chunks_mut::<4>().0.iter_mut().enumerate().take(n) {
                    if cov[k] != 0 {
                        let (x, y) = content(k);
                        o.copy_from_slice(&lut(self.t(x, y)).to_le_bytes());
                    }
                }
            }
        }
        for (o, &cv) in out.as_chunks_mut::<4>().0.iter_mut().zip(cov) {
            if cv != 255 {
                let p = if cv == 0 { 0 } else { scale_px(load(o), cv as u32 + (cv as u32 >> 7)) };
                o.copy_from_slice(&p.to_le_bytes());
            }
        }
    }
}

/// Multiply every channel by the mask coverage.
pub(crate) fn apply_mask(img: &mut RgbaPremul, mask: &Plane) {
    let (w, h) = (img.w.min(mask.w), img.h.min(mask.h));
    for y in 0..img.h {
        let row = img.row_mut(y);
        if y >= h {
            row.fill(0);
            continue;
        }
        let m = mask.row(y);
        for (x, px) in row.as_chunks_mut::<4>().0.iter_mut().enumerate() {
            let c = if (x as u32) < w { m[x] } else { 0 };
            match c {
                255 => {}
                0 => px.fill(0),
                c => {
                    let q = c as u32 + (c as u32 >> 7);
                    let p = scale_px(u32::from_le_bytes([px[0], px[1], px[2], px[3]]), q);
                    px.copy_from_slice(&p.to_le_bytes());
                }
            }
        }
    }
}

/// `x * y / 255`, rounded.
#[inline]
fn mul255(x: u8, y: u8) -> u8 {
    let t = x as u32 * y as u32 + 128;
    ((t + (t >> 8)) >> 8) as u8
}

/// Combine one mask into an accumulated one. `add` is a union (`a + m - a m`),
/// `subtract` removes (`a (1 - m)`), `intersect` multiplies. `invert` applies to `m`.
/// Start the accumulator at 0 when the first mask adds, at 255 when it subtracts or
/// intersects (After Effects semantics).
pub(crate) fn combine_mask(acc: &mut Plane, m: &Plane, mode: MaskMode, invert: bool) {
    for y in 0..acc.h {
        let mrow = (y < m.h).then(|| m.row(y));
        for (x, a) in acc.row_mut(y).iter_mut().enumerate() {
            let mut v = mrow.and_then(|r| r.get(x).copied()).unwrap_or(0);
            if invert {
                v = 255 - v;
            }
            *a = match mode {
                MaskMode::Add => a.saturating_add(v - mul255(*a, v)),
                MaskMode::Subtract => mul255(*a, 255 - v),
                MaskMode::Intersect => mul255(*a, v),
            };
        }
    }
}

/// The coverage a track matte layer gives: its alpha, or its luma (Rec. 709 weights on
/// the premultiplied colour, i.e. the matte composited over black), optionally inverted.
pub(crate) fn matte(src: &RgbaPremul, mode: MatteMode) -> Plane {
    let mut p = Plane::new(src.w, src.h, 0);
    for y in 0..src.h {
        for (o, px) in p.row_mut(y).iter_mut().zip(src.row(y).as_chunks::<4>().0.iter()) {
            let v = match mode {
                MatteMode::Alpha | MatteMode::AlphaInverted => px[3],
                MatteMode::Luma | MatteMode::LumaInverted => {
                    ((13933 * px[0] as u32 + 46871 * px[1] as u32 + 4732 * px[2] as u32 + 32768) >> 16) as u8
                }
            };
            *o = match mode {
                MatteMode::AlphaInverted | MatteMode::LumaInverted => 255 - v,
                _ => v,
            };
        }
    }
    p
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::RectF;

    fn rect(x: f32, y: f32, w: f32, h: f32) -> ShapeSample {
        ShapeSample::Rect { rect: RectF { x, y, w, h }, radius: 0.0 }
    }

    #[test]
    fn pixel_aligned_rect_is_exact_and_half_pixel_is_half() {
        let mut img = RgbaPremul::new(8, 8);
        fill(&mut img, &rect(2.0, 2.0, 3.0, 3.0), &PaintSample::Solid([1.0, 0.0, 0.0, 1.0]), &Affine::IDENTITY, 1.0, BlendMode::Normal);
        assert_eq!(&img.row(2)[8..20], &[255, 0, 0, 255, 255, 0, 0, 255, 255, 0, 0, 255]);
        assert_eq!(&img.row(1)[8..12], &[0, 0, 0, 0]);
        let c = coverage(8, 8, &rect(2.5, 0.0, 2.0, 8.0), &Affine::IDENTITY, 0.0);
        assert!(c.row(3)[2].abs_diff(128) <= 2 && c.row(3)[3] == 255, "{:?}", c.row(3));
    }

    #[test]
    fn linear_gradient_interpolates_premultiplied() {
        let mut img = RgbaPremul::new(256, 1);
        let paint = PaintSample::Linear { from: (0.0, 0.0), to: (256.0, 0.0), stops: vec![(0.0, [1.0, 0.0, 0.0, 1.0]), (1.0, [0.0, 0.0, 1.0, 0.0])] };
        fill(&mut img, &rect(0.0, 0.0, 256.0, 1.0), &paint, &Affine::IDENTITY, 1.0, BlendMode::Normal);
        let mid = &img.row(0)[128 * 4..128 * 4 + 4];
        // Premultiplied: red fades with alpha; no blue appears (CSS behaviour).
        assert!(mid[0].abs_diff(127) <= 2 && mid[2] == 0 && mid[3].abs_diff(127) <= 2, "{mid:?}");
    }

    #[test]
    fn radial_and_conic_parameters() {
        let s = Shader::new(&PaintSample::Radial { centre: (10.0, 10.0), radius: 5.0, stops: vec![(0.0, [0.0; 4])] }, &Affine::IDENTITY).unwrap();
        assert!((s.t(13.0, 14.0) - 1.0).abs() < 1e-9 && (s.t(10.0, 12.5) - 0.5).abs() < 1e-9);
        let s = Shader::new(&PaintSample::Conic { centre: (0.0, 0.0), angle_deg: -90.0, stops: vec![(0.0, [0.0; 4])] }, &Affine::IDENTITY).unwrap();
        // Starts pointing up (-90 degrees), sweeps clockwise: right is a quarter turn.
        assert!((s.t(1.0, 0.0) - 0.25).abs() < 1e-9 && (s.t(0.0, 1.0) - 0.5).abs() < 1e-9);
    }

    #[test]
    fn rounded_rect_ellipse_and_path_cover_the_expected_area() {
        let area = |s: &ShapeSample| coverage(64, 64, s, &Affine::IDENTITY, 0.0).data.iter().map(|&v| v as f64 / 255.0).sum::<f64>();
        let rr = area(&ShapeSample::Rect { rect: RectF { x: 4.0, y: 4.0, w: 40.0, h: 30.0 }, radius: 8.0 });
        let want = 40.0 * 30.0 - (4.0 - std::f64::consts::PI) * 64.0;
        assert!((rr - want).abs() < 3.0, "{rr} vs {want}");
        let el = area(&ShapeSample::Ellipse { rect: RectF { x: 2.0, y: 2.0, w: 60.0, h: 40.0 } });
        assert!((el - std::f64::consts::PI * 30.0 * 20.0).abs() < 15.0, "{el}");
        let tri = area(&ShapeSample::Path("M0 0 L40 0 L0 40 Z".into()));
        assert!((tri - 800.0).abs() < 8.0, "{tri}");
        assert_eq!(area(&ShapeSample::Path("M0 0 Lnope".into())), 0.0);
    }

    #[test]
    fn masks_combine_and_mattes_invert() {
        let mut acc = Plane::new(2, 1, 0);
        let mut m = Plane::new(2, 1, 0);
        m.row_mut(0).copy_from_slice(&[255, 128]);
        combine_mask(&mut acc, &m, MaskMode::Add, false);
        assert_eq!(acc.row(0), &[255, 128]);
        combine_mask(&mut acc, &m, MaskMode::Subtract, false);
        assert_eq!(acc.row(0), &[0, 64]);
        combine_mask(&mut acc, &m, MaskMode::Intersect, true);
        assert_eq!(acc.row(0), &[0, 32]);
        let mut img = RgbaPremul::new(1, 1);
        img.row_mut(0).copy_from_slice(&[255, 255, 255, 255]);
        assert_eq!(matte(&img, MatteMode::Luma).row(0), &[255]);
        assert_eq!(matte(&img, MatteMode::AlphaInverted).row(0), &[0]);
        let mut half = Plane::new(1, 1, 128);
        apply_mask(&mut img, &half);
        assert_eq!(img.row(0), &[128, 128, 128, 128]);
        half.row_mut(0)[0] = 0;
        apply_mask(&mut img, &half);
        assert_eq!(img.row(0), &[0, 0, 0, 0]);
    }
}
