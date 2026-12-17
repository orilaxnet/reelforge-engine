//! Row compositing of premultiplied 8-bit RGBA (W3C Compositing and Blending Level 1,
//! source-over with a separable blend function).
//!
//! Pixels are handled as little-endian `u32` (`r | g << 8 | b << 16 | a << 24`); the
//! normal and add modes use two-lane SWAR arithmetic (`0x00FF00FF` masks), the other
//! modes un-premultiply in `f32`.

use crate::{IRect, RgbaPremul};
use reelforge_spec::BlendMode;

const LO: u32 = 0x00FF_00FF;

/// Opacity `0..=1` as `0..=256` fixed point (NaN counts as 0).
#[inline]
pub(crate) fn opacity_q8(o: f32) -> u32 {
    if o.is_nan() { 0 } else { (o.clamp(0.0, 1.0) * 256.0).round() as u32 }
}

/// Two 8-bit lanes (in a `u32` with 16-bit spacing) times `n / 255`, rounded.
#[inline(always)]
fn lanes_mul255(lanes: u32, n: u32) -> u32 {
    let x = lanes * n + 0x0080_0080;
    ((x + ((x >> 8) & LO)) >> 8) & LO
}

/// A packed pixel times `q / 256`, rounded (`q <= 256`).
#[inline(always)]
pub(crate) fn scale_px(p: u32, q: u32) -> u32 {
    let rb = (((p & LO) * q + 0x0080_0080) >> 8) & LO;
    let ag = ((((p >> 8) & LO) * q + 0x0080_0080) >> 8) & LO;
    rb | (ag << 8)
}

/// Lane-wise saturating sum of two pairs of 8-bit lanes.
#[inline(always)]
fn lanes_add_sat(a: u32, b: u32) -> u32 {
    let t = a + b;
    let over = t & 0x0100_0100;
    (t | (over - (over >> 8))) & LO
}

/// Source-over of one premultiplied pixel.
#[inline(always)]
pub(crate) fn over_px(s: u32, d: u32) -> u32 {
    let sa = s >> 24;
    if sa == 255 {
        return s;
    }
    if sa == 0 {
        return d;
    }
    let inv = 255 - sa;
    let rb = lanes_add_sat(s & LO, lanes_mul255(d & LO, inv));
    let ag = lanes_add_sat((s >> 8) & LO, lanes_mul255((d >> 8) & LO, inv));
    rb | (ag << 8)
}

/// Premultiplied plus-lighter: per-channel saturating sum.
#[inline(always)]
fn add_px(s: u32, d: u32) -> u32 {
    let rb = lanes_add_sat(s & LO, d & LO);
    let ag = lanes_add_sat((s >> 8) & LO, (d >> 8) & LO);
    rb | (ag << 8)
}

#[inline(always)]
pub(crate) fn load(b: &[u8]) -> u32 {
    u32::from_le_bytes([b[0], b[1], b[2], b[3]])
}

#[inline(always)]
pub(crate) fn store(b: &mut [u8], p: u32) {
    b.copy_from_slice(&p.to_le_bytes());
}

/// Separable blend function `B(backdrop, source)` on straight 0..1 values.
#[inline]
fn blend_fn(mode: BlendMode, cb: f32, cs: f32) -> f32 {
    match mode {
        BlendMode::Normal | BlendMode::Add => cs,
        BlendMode::Multiply => cb * cs,
        BlendMode::Screen => cb + cs - cb * cs,
        BlendMode::Overlay => hard_light(cs, cb),
        BlendMode::Darken => cb.min(cs),
        BlendMode::Lighten => cb.max(cs),
        BlendMode::ColorDodge => {
            if cb <= 0.0 {
                0.0
            } else if cs >= 1.0 {
                1.0
            } else {
                (cb / (1.0 - cs)).min(1.0)
            }
        }
        BlendMode::ColorBurn => {
            if cb >= 1.0 {
                1.0
            } else if cs <= 0.0 {
                0.0
            } else {
                1.0 - ((1.0 - cb) / cs).min(1.0)
            }
        }
        BlendMode::HardLight => hard_light(cb, cs),
        BlendMode::SoftLight => {
            if cs <= 0.5 {
                cb - (1.0 - 2.0 * cs) * cb * (1.0 - cb)
            } else {
                let d = if cb <= 0.25 { ((16.0 * cb - 12.0) * cb + 4.0) * cb } else { cb.sqrt() };
                cb + (2.0 * cs - 1.0) * (d - cb)
            }
        }
        BlendMode::Difference => (cb - cs).abs(),
        BlendMode::Exclusion => cb + cs - 2.0 * cb * cs,
    }
}

#[inline]
fn hard_light(cb: f32, cs: f32) -> f32 {
    if cs <= 0.5 {
        cb * 2.0 * cs
    } else {
        let s = 2.0 * cs - 1.0;
        cb + s - cb * s
    }
}

/// One pixel through a non-normal, non-add separable mode.
fn blend_px_f32(mode: BlendMode, s: u32, d: u32) -> u32 {
    let sa8 = s >> 24;
    if sa8 == 0 {
        return d;
    }
    let da8 = d >> 24;
    if da8 == 0 {
        return s;
    }
    let (sa, da) = (sa8 as f32 / 255.0, da8 as f32 / 255.0);
    let mut out = 0u32;
    for k in 0..3 {
        let sc = ((s >> (8 * k)) & 255) as f32 / 255.0;
        let dc = ((d >> (8 * k)) & 255) as f32 / 255.0;
        let b = blend_fn(mode, (dc / da).min(1.0), (sc / sa).min(1.0));
        let co = sc * (1.0 - da) + dc * (1.0 - sa) + sa * da * b;
        out |= ((co * 255.0 + 0.5).clamp(0.0, 255.0) as u32) << (8 * k);
    }
    let ao = sa + da - sa * da;
    out | (((ao * 255.0 + 0.5).clamp(0.0, 255.0) as u32) << 24)
}

/// Composite one row: `dst = src * opacity  <mode>  dst`. `src` and `dst` hold the same
/// number of whole pixels; `opacity_q8` is `0..=256`.
pub(crate) fn blend_row(dst: &mut [u8], src: &[u8], opacity_q8: u32, mode: BlendMode) {
    if opacity_q8 == 0 {
        return;
    }
    match mode {
        BlendMode::Normal => over_row(dst, src, opacity_q8.min(256)),
        BlendMode::Add => {
            for (d, s) in dst.as_chunks_mut::<4>().0.iter_mut().zip(src.as_chunks::<4>().0.iter()) {
                let sp = scale_px(load(s), opacity_q8.min(256));
                if sp != 0 {
                    let v = add_px(sp, load(d));
                    store(d, v);
                }
            }
        }
        _ => {
            for (d, s) in dst.as_chunks_mut::<4>().0.iter_mut().zip(src.as_chunks::<4>().0.iter()) {
                let sp = scale_px(load(s), opacity_q8.min(256));
                if sp != 0 {
                    let v = blend_px_f32(mode, sp, load(d));
                    store(d, v);
                }
            }
        }
    }
}

/// Pixels per block in the vectorised kernels.
pub(crate) const BLK: usize = 8;

/// Source-over of a row, `src` scaled by `o / 256` (`o <= 256`): SSE2 for whole blocks
/// of 4 pixels, the bit-identical scalar `over_block` / `over_px` for the rest.
fn over_row(dst: &mut [u8], src: &[u8], o: u32) {
    let done = crate::x86::over_row(dst, src, o);
    let (dst, src) = (&mut dst[done * 4..], &src[done * 4..]);
    let (dc, drest) = dst.as_chunks_mut::<{ BLK * 4 }>();
    let (sc, srest) = src.as_chunks::<{ BLK * 4 }>();
    for (d, s) in dc.iter_mut().zip(sc) {
        over_block(d, s, o as u16);
    }
    for (d, s) in drest.as_chunks_mut::<4>().0.iter_mut().zip(srest.as_chunks::<4>().0) {
        let sp = scale_px(load(s), o);
        if sp != 0 {
            let v = over_px(sp, load(d));
            store(d, v);
        }
    }
}

/// Eight pixels of source-over in 16-bit lanes (vectorises to one AVX2 register).
#[inline(always)]
pub(crate) fn over_block(d: &mut [u8; BLK * 4], s: &[u8; BLK * 4], o: u16) {
    let alpha_or = (0..BLK).fold(0u8, |a, i| a | s[4 * i + 3]);
    if alpha_or == 0 {
        return;
    }
    let alpha_and = (0..BLK).fold(255u8, |a, i| a & s[4 * i + 3]);
    if alpha_and == 255 && o == 256 {
        d.copy_from_slice(s);
        return;
    }
    let mut sv = [0u16; BLK * 4];
    for i in 0..BLK * 4 {
        sv[i] = (s[i] as u16 * o + 128) >> 8;
    }
    let mut inv = [0u16; BLK * 4];
    for i in 0..BLK * 4 {
        inv[i] = 255 - sv[(i & !3) + 3];
    }
    for i in 0..BLK * 4 {
        let x = d[i] as u16 * inv[i] + 128;
        d[i] = (sv[i] + ((x + (x >> 8)) >> 8)).min(255) as u8;
    }
}

/// `a ∩ b`, `None` when empty.
pub(crate) fn intersect(a: IRect, b: IRect) -> Option<IRect> {
    let x0 = a.x.max(b.x) as i64;
    let y0 = a.y.max(b.y) as i64;
    let x1 = (a.x as i64 + a.w as i64).min(b.x as i64 + b.w as i64);
    let y1 = (a.y as i64 + a.h as i64).min(b.y as i64 + b.h as i64);
    (x1 > x0 && y1 > y0).then(|| IRect { x: x0 as i32, y: y0 as i32, w: (x1 - x0) as u32, h: (y1 - y0) as u32 })
}

/// The whole buffer as a rectangle.
pub(crate) fn bounds(img: &RgbaPremul) -> IRect {
    IRect { x: 0, y: 0, w: img.w, h: img.h }
}

pub(crate) fn composite(dst: &mut RgbaPremul, src: &RgbaPremul, x: i32, y: i32, opacity: f32, blend: BlendMode) {
    let o = opacity_q8(opacity);
    let placed = IRect { x, y, w: src.w, h: src.h };
    let Some(r) = intersect(bounds(dst), placed) else { return };
    if o == 0 {
        return;
    }
    let sx = (r.x as i64 - x as i64) as usize * 4;
    let dx = r.x as usize * 4;
    let n = r.w as usize * 4;
    for row in 0..r.h {
        let dy = r.y as u32 + row;
        let sy = (dy as i64 - y as i64) as u32;
        let s = &src.row(sy)[sx..sx + n];
        blend_row(&mut dst.row_mut(dy)[dx..dx + n], s, o, blend);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn px(r: u8, g: u8, b: u8, a: u8) -> u32 {
        u32::from_le_bytes([r, g, b, a])
    }

    #[test]
    fn over_matches_float_reference() {
        for &(s, d) in &[(px(100, 50, 0, 128), px(10, 200, 30, 255)), (px(0, 0, 0, 0), px(1, 2, 3, 4)), (px(255, 255, 255, 255), px(0, 0, 0, 255))] {
            let got = over_px(s, d).to_le_bytes();
            let (sb, db) = (s.to_le_bytes(), d.to_le_bytes());
            let sa = sb[3] as f32 / 255.0;
            for k in 0..4 {
                let want = sb[k] as f32 + db[k] as f32 * (1.0 - sa);
                assert!((got[k] as f32 - want).abs() <= 1.0, "{k}: {got:?} vs {want}");
            }
        }
    }

    #[test]
    fn non_premultiplied_input_saturates_instead_of_bleeding() {
        let out = over_px(px(250, 250, 250, 10), px(255, 255, 255, 255)).to_le_bytes();
        assert_eq!(out, [255, 255, 255, 255]);
    }

    #[test]
    fn modes_on_opaque_pixels() {
        let s = px(255, 128, 0, 255);
        let d = px(128, 128, 128, 255);
        let run = |m| {
            let mut dst = d.to_le_bytes();
            blend_row(&mut dst, &s.to_le_bytes(), 256, m);
            dst
        };
        assert_eq!(run(BlendMode::Multiply), [128, 64, 0, 255]);
        assert_eq!(run(BlendMode::Screen), [255, 192, 128, 255]);
        assert_eq!(run(BlendMode::Darken), [128, 128, 0, 255]);
        assert_eq!(run(BlendMode::Lighten), [255, 128, 128, 255]);
        assert_eq!(run(BlendMode::Difference), [127, 0, 128, 255]);
        assert_eq!(run(BlendMode::Add), [255, 255, 128, 255]);
        assert_eq!(run(BlendMode::Normal), [255, 128, 0, 255]);
    }

    #[test]
    fn simd_and_scalar_over_are_bit_identical() {
        let mut x = 99u32;
        let mut rnd = || {
            x = x.wrapping_mul(1_103_515_245).wrapping_add(12_345);
            (x >> 16) as u8
        };
        // Premultiplied random pixels, with some opaque and transparent runs.
        let mut src = vec![0u8; 4 * 67];
        for (i, p) in src.as_chunks_mut::<4>().0.iter_mut().enumerate() {
            let a = match i % 7 { 0 => 0, 1 | 2 => 255, _ => rnd() };
            *p = [rnd().min(a), rnd().min(a), rnd().min(a), a];
        }
        let dst: Vec<u8> = (0..4 * 67).map(|_| rnd()).collect();
        for o in [256, 255, 128, 1] {
            let mut simd = dst.clone();
            over_row(&mut simd, &src, o);
            let mut scalar = dst.clone();
            for (d, s) in scalar.as_chunks_mut::<32>().0.iter_mut().zip(src.as_chunks::<32>().0) {
                over_block(d, s, o as u16);
            }
            let tail = 4 * 64;
            for (d, s) in scalar[tail..].as_chunks_mut::<4>().0.iter_mut().zip(src[tail..].as_chunks::<4>().0) {
                let sp = scale_px(load(s), o);
                if sp != 0 {
                    let v = over_px(sp, load(d));
                    store(d, v);
                }
            }
            assert_eq!(simd, scalar, "opacity {o}");
        }
    }

    #[test]
    fn transparent_source_leaves_every_mode_unchanged() {
        let d = px(10, 20, 30, 40).to_le_bytes();
        for m in [BlendMode::Overlay, BlendMode::ColorBurn, BlendMode::SoftLight, BlendMode::Exclusion] {
            let mut dst = d;
            blend_row(&mut dst, &[0, 0, 0, 0], 256, m);
            assert_eq!(dst, d);
        }
    }
}
