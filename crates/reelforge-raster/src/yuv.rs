//! RGB -> Y'CbCr 4:2:0 (I420 and NV12), BT.601 / BT.709 / BT.2020 non-constant
//! luminance, limited or full range. Fixed point Q16 coefficients derived from the
//! matrix constants; chroma from the 2x2 mean of the gamma-encoded RGB.

use crate::{Plane, PlaneI420, RgbaPremul};
use reelforge_spec::{ColorTags, Matrix, Range};

/// Fixed-point coefficients for one conversion: luma in Q15 on 8-bit RGB, chroma in
/// Q13 on 2x2 sums (= Q15 on the mean). Shared bit-for-bit by the scalar and AVX2 paths.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Coeffs {
    y: [i16; 3],
    y_off: i32,
    u: [i16; 3],
    v: [i16; 3],
    c_off: i32,
    y_min: u8,
    y_max: u8,
    c_min: u8,
    c_max: u8,
}

impl Coeffs {
    pub(crate) fn new(color: &ColorTags) -> Self {
        let (kr, kb) = match color.matrix {
            Matrix::Bt601 => (0.299, 0.114),
            Matrix::Bt709 => (0.2126, 0.0722),
            Matrix::Bt2020nc => (0.2627, 0.0593),
        };
        let (ys, cs, y0, lim) = match color.range {
            Range::Limited => (219.0 / 255.0, 224.0 / 255.0, 16, (16, 235, 16, 240)),
            Range::Full => (1.0, 1.0, 0, (0, 255, 0, 255)),
        };
        let q15 = |x: f64| (x * 32768.0).round() as i16;
        let q13 = |x: f64| (x * 8192.0).round() as i16;
        let (du, dv) = (2.0 * (1.0 - kb), 2.0 * (1.0 - kr));
        let mut c = Coeffs {
            y: [q15(ys * kr), 0, q15(ys * kb)],
            y_off: (y0 << 15) + (1 << 14),
            u: [q13(-cs * kr / du), 0, q13(cs * (1.0 - kb) / du)],
            v: [q13(cs * (1.0 - kr) / dv), 0, q13(-cs * kb / dv)],
            c_off: (128 << 15) + (1 << 14),
            y_min: lim.0,
            y_max: lim.1,
            c_min: lim.2,
            c_max: lim.3,
        };
        // Rows sum exactly: grey stays grey (chroma 128) and white hits the top code.
        c.y[1] = (ys * 32768.0).round() as i16 - c.y[0] - c.y[2];
        c.u[1] = -c.u[0] - c.u[2];
        c.v[1] = -c.v[0] - c.v[2];
        c
    }
}

/// Luma of one row of RGBA pixels.
fn luma_row(src: &[u8], dst: &mut [u8], k: &Coeffs) {
    let done = crate::x86::luma_row(src, dst, k.y, k.y_off, k.y_min, k.y_max);
    let [cr, cg, cb] = k.y.map(i32::from);
    for (p, o) in src[done * 4..].as_chunks::<4>().0.iter().zip(&mut dst[done..]) {
        let y = (cr * p[0] as i32 + cg * p[1] as i32 + cb * p[2] as i32 + k.y_off) >> 15;
        *o = y.clamp(k.y_min as i32, k.y_max as i32) as u8;
    }
}

/// Chroma of two RGBA rows (`a`, `b`, each `2 * n` pixels) into `n` samples.
fn chroma_row(a: &[u8], b: &[u8], u: &mut [u8], v: &mut [u8], k: &Coeffs) {
    let done = crate::x86::chroma_row(a, b, u, v, k.u, k.v, k.c_off, k.c_min, k.c_max);
    let (ku, kv) = (k.u.map(i32::from), k.v.map(i32::from));
    let (lo, hi) = (k.c_min as i32, k.c_max as i32);
    let rows = a[done * 8..].as_chunks::<8>().0.iter().zip(b[done * 8..].as_chunks::<8>().0.iter());
    for (((pa, pb), uo), vo) in rows.zip(&mut u[done..]).zip(&mut v[done..]) {
        let r = pa[0] as i32 + pa[4] as i32 + pb[0] as i32 + pb[4] as i32;
        let g = pa[1] as i32 + pa[5] as i32 + pb[1] as i32 + pb[5] as i32;
        let bl = pa[2] as i32 + pa[6] as i32 + pb[2] as i32 + pb[6] as i32;
        *uo = ((ku[0] * r + ku[1] * g + ku[2] * bl + k.c_off) >> 15).clamp(lo, hi) as u8;
        *vo = ((kv[0] * r + kv[1] * g + kv[2] * bl + k.c_off) >> 15).clamp(lo, hi) as u8;
    }
}

/// Two source rows for chroma row `j`, each widened to an even pixel count by
/// repeating the last pixel (odd widths) — borrowed when already even.
fn chroma_rows<'a>(src: &'a RgbaPremul, j: u32, pad: &'a mut [Vec<u8>; 2]) -> (&'a [u8], &'a [u8]) {
    let y0 = 2 * j;
    let y1 = (2 * j + 1).min(src.h - 1);
    if src.w.is_multiple_of(2) {
        return (src.row(y0), src.row(y1));
    }
    let n = src.w as usize * 4;
    for (buf, y) in pad.iter_mut().zip([y0, y1]) {
        buf.clear();
        buf.extend_from_slice(src.row(y));
        buf.extend_from_slice(&src.row(y)[n - 4..n]);
    }
    let [a, b] = pad;
    (a.as_slice(), b.as_slice())
}

/// Luma into `y` and chroma through `put(j, row_a, row_b, coeffs)`, which converts the two
/// even-width source rows of chroma row `j` where it wants them (shared by I420 and NV12).
fn convert(src: &RgbaPremul, y: &mut Plane, color: &ColorTags, mut put: impl FnMut(u32, &[u8], &[u8], &Coeffs)) {
    let k = Coeffs::new(color);
    let (w, h) = (src.w.min(y.w), src.h.min(y.h));
    for r in 0..h {
        luma_row(&src.row(r)[..w as usize * 4], &mut y.row_mut(r)[..w as usize], &k);
    }
    if src.w == 0 || src.h == 0 {
        return;
    }
    let mut pad = [Vec::new(), Vec::new()];
    for j in 0..src.h.div_ceil(2) {
        let (a, b) = chroma_rows(src, j, &mut pad);
        put(j, a, b, &k);
    }
}

pub(crate) fn to_i420(src: &RgbaPremul, dst: &mut PlaneI420, color: &ColorTags) {
    if (dst.w, dst.h) != (src.w, src.h) || dst.u.w != src.w.div_ceil(2) || dst.u.h != src.h.div_ceil(2) {
        *dst = PlaneI420::new(src.w, src.h);
    }
    let PlaneI420 { y, u, v, .. } = dst;
    convert(src, y, color, |j, a, b, k| chroma_row(a, b, u.row_mut(j), v.row_mut(j), k));
}

pub(crate) fn to_nv12(src: &RgbaPremul, y: &mut Plane, uv: &mut Plane, color: &ColorTags) {
    let (cw, ch) = (src.w.div_ceil(2), src.h.div_ceil(2));
    if (y.w, y.h) != (src.w, src.h) {
        *y = Plane::new(src.w, src.h, 16);
    }
    if (uv.w, uv.h) != (2 * cw, ch) {
        *uv = Plane::new(2 * cw, ch, 128);
    }
    let (mut ub, mut vb) = (vec![0u8; cw as usize], vec![0u8; cw as usize]);
    convert(src, y, color, |j, a, b, k| {
        chroma_row(a, b, &mut ub, &mut vb, k);
        let (ur, vr) = (&ub, &vb);
        for (o, (&a, &b)) in uv.row_mut(j).as_chunks_mut::<2>().0.iter_mut().zip(ur.iter().zip(vr)) {
            o[0] = a;
            o[1] = b;
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use reelforge_spec::{Primaries, Transfer};

    fn tags(matrix: Matrix, range: Range) -> ColorTags {
        ColorTags { matrix, range, primaries: Primaries::Bt709, transfer: Transfer::Bt709 }
    }

    fn solid(w: u32, h: u32, p: [u8; 4]) -> RgbaPremul {
        let mut img = RgbaPremul::new(w, h);
        for y in 0..h {
            for px in img.row_mut(y).as_chunks_mut::<4>().0.iter_mut() {
                px.copy_from_slice(&p);
            }
        }
        img
    }

    fn one(p: [u8; 4], t: ColorTags) -> (u8, u8, u8) {
        let mut f = PlaneI420::new(3, 3);
        to_i420(&solid(3, 3, p), &mut f, &t);
        (f.y.row(2)[2], f.u.row(1)[1], f.v.row(1)[1])
    }

    #[test]
    fn white_black_grey_hit_the_nominal_codes() {
        for m in [Matrix::Bt601, Matrix::Bt709, Matrix::Bt2020nc] {
            assert_eq!(one([255, 255, 255, 255], tags(m, Range::Limited)), (235, 128, 128));
            assert_eq!(one([0, 0, 0, 255], tags(m, Range::Limited)), (16, 128, 128));
            assert_eq!(one([255, 255, 255, 255], tags(m, Range::Full)), (255, 128, 128));
            assert_eq!(one([0, 0, 0, 255], tags(m, Range::Full)), (0, 128, 128));
            assert_eq!(one([128, 128, 128, 255], tags(m, Range::Full)), (128, 128, 128));
        }
    }

    #[test]
    fn primaries_match_the_float_formulas() {
        // BT.709 limited red: Y = 16 + 219 * 0.2126, Cb = 128 - 224 * 0.2126 / 1.8556,
        // Cr = 128 + 112. BT.601 limited red: (81, 90, 240) per Rec. 601 tables.
        assert_eq!(one([255, 0, 0, 255], tags(Matrix::Bt709, Range::Limited)), (63, 102, 240));
        assert_eq!(one([255, 0, 0, 255], tags(Matrix::Bt601, Range::Limited)), (81, 90, 240));
        assert_eq!(one([0, 0, 255, 255], tags(Matrix::Bt601, Range::Limited)), (41, 240, 110));
    }

    #[test]
    fn matches_the_m0_bt601_integer_path_within_one() {
        // M0 (851658a) used the classic (66, 129, 25) >> 8 BT.601 limited formula.
        let t = tags(Matrix::Bt601, Range::Limited);
        for p in [[12, 200, 77], [255, 128, 0], [3, 3, 250], [90, 91, 92]] {
            let (r, g, b) = (p[0] as i32, p[1] as i32, p[2] as i32);
            let m0 = (((66 * r + 129 * g + 25 * b + 128) >> 8) + 16) as u8;
            let (y, _, _) = one([p[0], p[1], p[2], 255], t);
            assert!(y.abs_diff(m0) <= 1, "{p:?}: {y} vs {m0}");
        }
    }

    #[test]
    fn chroma_is_the_two_by_two_mean_and_odd_edges_repeat() {
        let mut img = solid(3, 1, [0, 0, 0, 255]);
        img.row_mut(0)[8..12].copy_from_slice(&[255, 0, 0, 255]);
        let mut f = PlaneI420::new(3, 1);
        let t = tags(Matrix::Bt601, Range::Full);
        to_i420(&img, &mut f, &t);
        let red = one([255, 0, 0, 255], t);
        assert_eq!((f.u.row(0)[1], f.v.row(0)[1]), (red.1, red.2));
        assert_eq!((f.u.row(0)[0], f.v.row(0)[0]), (128, 128));
    }

    #[test]
    fn simd_and_scalar_paths_are_bit_identical() {
        let mut img = RgbaPremul::new(77, 9);
        let mut x = 12345u32;
        for b in img.data.iter_mut() {
            x = x.wrapping_mul(1_103_515_245).wrapping_add(12_345);
            *b = (x >> 16) as u8;
        }
        for t in [tags(Matrix::Bt601, Range::Limited), tags(Matrix::Bt709, Range::Full), tags(Matrix::Bt2020nc, Range::Limited)] {
            let k = Coeffs::new(&t);
            let (r0, r1) = (img.row(2), img.row(3));
            let (mut y, mut u, mut v) = (vec![0u8; 77], vec![0u8; 38], vec![0u8; 38]);
            luma_row(r0, &mut y, &k);
            chroma_row(r0, r1, &mut u, &mut v, &k);
            for i in 0..77 {
                let p = &r0[4 * i..];
                let want = ((k.y[0] as i32 * p[0] as i32 + k.y[1] as i32 * p[1] as i32 + k.y[2] as i32 * p[2] as i32 + k.y_off) >> 15).clamp(k.y_min as i32, k.y_max as i32);
                assert_eq!(y[i] as i32, want, "luma {i}");
            }
            for i in 0..38 {
                let s = |c: usize| r0[8 * i + c] as i32 + r0[8 * i + 4 + c] as i32 + r1[8 * i + c] as i32 + r1[8 * i + 4 + c] as i32;
                let f = |kk: [i16; 3]| ((kk[0] as i32 * s(0) + kk[1] as i32 * s(1) + kk[2] as i32 * s(2) + k.c_off) >> 15).clamp(k.c_min as i32, k.c_max as i32);
                assert_eq!((u[i] as i32, v[i] as i32), (f(k.u), f(k.v)), "chroma {i}");
            }
        }
    }

    #[test]
    fn nv12_interleaves_the_i420_chroma() {
        let mut img = RgbaPremul::new(6, 4);
        for (i, b) in img.data.iter_mut().enumerate() {
            *b = (i * 37 % 256) as u8;
        }
        let t = ColorTags::default();
        let mut f = PlaneI420::new(6, 4);
        to_i420(&img, &mut f, &t);
        let (mut y, mut uv) = (Plane::new(1, 1, 0), Plane::new(1, 1, 0));
        to_nv12(&img, &mut y, &mut uv, &t);
        assert_eq!(y.data, f.y.data);
        for j in 0..2 {
            for i in 0..3 {
                assert_eq!(uv.row(j)[2 * i], f.u.row(j)[i]);
                assert_eq!(uv.row(j)[2 * i + 1], f.v.row(j)[i]);
            }
        }
    }
}
