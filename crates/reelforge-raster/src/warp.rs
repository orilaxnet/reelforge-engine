//! Affine drawing of premultiplied plates: nearest, bilinear and bicubic, sub-pixel.
//!
//! Colour is sampled clamp-to-edge at each destination pixel centre mapped back
//! through the inverse transform; the source rectangle's own edges are antialiased
//! analytically (coverage from the signed distance to each edge in destination pixels),
//! so edges stay one pixel soft at any magnification, rotation or sub-pixel offset.
//! Filters are point-sampled (no minification filtering: plates are pre-scaled to their
//! largest device size).
//!
//! Axis-aligned bilinear (scale + translate, the Ken Burns case) is separable: column
//! taps and coverage are computed once per call, each destination row interpolates two
//! source rows (a byte loop the compiler vectorises), then one horizontal lerp per
//! pixel.

use crate::blend::{blend_row, bounds, intersect, load, opacity_q8, scale_px};
use crate::simd::multiversion;
use std::cell::Cell;
use crate::{Affine, IRect, RgbaPremul, Sampling};
use reelforge_spec::BlendMode;

/// Fractional precision of the bilinear weights.
const FRAC: i64 = 256;

pub(crate) fn draw_image(
    dst: &mut RgbaPremul,
    src: &RgbaPremul,
    m: &Affine,
    opacity: f32,
    blend: BlendMode,
    sampling: Sampling,
    clip: Option<IRect>,
) {
    let o = opacity_q8(opacity);
    if o == 0 || src.w == 0 || src.h == 0 || m.0.iter().any(|v| !v.is_finite()) {
        return;
    }
    let Some(inv) = m.invert() else { return };
    if inv.0.iter().any(|v| !v.is_finite()) {
        return;
    }
    let Some(area) = dest_area(dst, src, m, clip) else { return };
    let [_, ib, ic, _, _, _] = inv.0;
    let axis_aligned = ib == 0.0 && ic == 0.0;
    // Buffers come from this thread's scratch (rayon workers each keep their own), so a
    // call allocates only while the buffers are still growing to their largest size.
    let mut sc = SCRATCH.with(Cell::take);
    let mut row = std::mem::take(&mut sc.row);
    row.clear();
    row.resize(area.w as usize * 4, 0);
    let mut sampler = match (sampling, axis_aligned) {
        (Sampling::Bilinear, true) => Sampler::Separable(Separable::new_in(&mut sc, src, m, &inv, area)),
        _ => Sampler::General(General::new(src, &inv, sampling)),
    };
    let x0 = area.x as usize * 4;
    for y in area.y..area.y + area.h as i32 {
        let drew = match &mut sampler {
            Sampler::Separable(s) => {
                let cy = s.vertical(src, y);
                if cy == 256 && o == 256 && blend == BlendMode::Normal && s.tmp_opaque() {
                    // Opaque source over anything is the source: write straight into dst.
                    s.horizontal_direct(&mut dst.row_mut(y as u32)[x0..x0 + row.len()]);
                    continue;
                }
                if cy > 0 {
                    s.horizontal(&mut row, cy);
                }
                cy > 0
            }
            Sampler::General(g) => g.row(src, area.x, y, &mut row),
        };
        if drew {
            let d = &mut dst.row_mut(y as u32)[x0..x0 + row.len()];
            blend_row(d, &row, o, blend);
        }
    }
    sc.row = row;
    if let Sampler::Separable(s) = sampler {
        s.recycle(&mut sc);
    }
    SCRATCH.with(|c| c.set(sc));
}

/// The buffers of one `draw_image` call, kept per thread between calls.
#[derive(Default)]
struct Scratch {
    row: Vec<u8>,
    offs: Vec<u32>,
    wts: Vec<u16>,
    wpair: Vec<u64>,
    edges: Vec<(usize, u32)>,
    tmp: Vec<u8>,
}

thread_local! {
    static SCRATCH: Cell<Scratch> = Cell::new(Scratch::default());
}

/// Destination pixels the source rectangle touches, clipped.
fn dest_area(dst: &RgbaPremul, src: &RgbaPremul, m: &Affine, clip: Option<IRect>) -> Option<IRect> {
    let (w, h) = (src.w as f64, src.h as f64);
    let pts = [(0.0, 0.0), (w, 0.0), (0.0, h), (w, h)].map(|(x, y)| m.apply(x, y));
    let lim = 1e9;
    let fold = |f: fn(&(f64, f64)) -> f64, init: f64, pick: fn(f64, f64) -> f64| pts.iter().map(f).fold(init, pick).clamp(-lim, lim);
    let x0 = (fold(|p| p.0, f64::INFINITY, f64::min).floor() as i64).max(0);
    let y0 = (fold(|p| p.1, f64::INFINITY, f64::min).floor() as i64).max(0);
    let x1 = (fold(|p| p.0, f64::NEG_INFINITY, f64::max).ceil() as i64).min(dst.w as i64);
    let y1 = (fold(|p| p.1, f64::NEG_INFINITY, f64::max).ceil() as i64).min(dst.h as i64);
    if x1 <= x0 || y1 <= y0 {
        return None;
    }
    let r = IRect { x: x0 as i32, y: y0 as i32, w: (x1 - x0) as u32, h: (y1 - y0) as u32 };
    let r = intersect(r, bounds(dst))?;
    match clip {
        Some(c) => intersect(r, c),
        None => Some(r),
    }
}

enum Sampler {
    Separable(Separable),
    General(General),
}

/// Floor and 8-bit fraction of a sample coordinate in pixel-index space.
#[inline]
fn split(s: f64) -> (i64, u32) {
    let q = (s * FRAC as f64).round().clamp(-1e15, 1e15) as i64;
    (q.div_euclid(FRAC), q.rem_euclid(FRAC) as u32)
}

/// Clamp-to-edge tap: left index and right weight, for `n` source pixels.
#[inline]
fn tap(s: f64, n: i64) -> (usize, u32) {
    let (fl, fr) = split(s);
    if fl < 0 {
        (0, 0)
    } else if fl >= n - 1 {
        ((n - 1) as usize, 0)
    } else {
        (fl as usize, fr)
    }
}

/// Coverage (0..=256) of the unit interval `[p, p + 1]` by `[lo, hi]`.
#[inline]
fn span_cov(p: f64, lo: f64, hi: f64) -> u32 {
    let c = ((p + 1.0).min(hi) - p.max(lo)).clamp(0.0, 1.0);
    (c * 256.0).round() as u32
}

struct Separable {
    /// Per destination column: byte offset of the left source pixel.
    offs: Vec<u32>,
    /// Per destination byte: the weight of the right source pixel, Q6 (0..=64).
    wts: Vec<u16>,
    /// Per destination pixel: `[64 - w, w]` four times, for `x86::hlerp`.
    wpair: Vec<u64>,
    /// Largest entry of `offs`.
    max_off: u32,
    /// Destination columns only partly covered, with their coverage (0..256).
    edges: Vec<(usize, u32)>,
    /// Vertically interpolated source row, 4 bytes per pixel (+1 pixel of slack).
    tmp: Vec<u8>,
    /// Byte range of the source row the taps read.
    lo: usize,
    hi: usize,
    /// `v = vy * (y + 0.5) + vf - 0.5`.
    vy: f64,
    vf: f64,
    /// Destination rows covered by the source: `[y0, y1]`.
    y0: f64,
    y1: f64,
}

impl Separable {
    #[cfg(test)]
    fn new(src: &RgbaPremul, m: &Affine, inv: &Affine, area: IRect) -> Self {
        Self::new_in(&mut Scratch::default(), src, m, inv, area)
    }

    /// Move the buffers back into `sc` for the next call.
    fn recycle(self, sc: &mut Scratch) {
        (sc.offs, sc.wts, sc.wpair, sc.edges, sc.tmp) = (self.offs, self.wts, self.wpair, self.edges, self.tmp);
    }

    fn new_in(sc: &mut Scratch, src: &RgbaPremul, m: &Affine, inv: &Affine, area: IRect) -> Self {
        let [a, _, _, d, e, f] = inv.0;
        let w = src.w as i64;
        let (xa, xb) = (m.0[4], m.0[0] * src.w as f64 + m.0[4]);
        let (ya, yb) = (m.0[5], m.0[3] * src.h as f64 + m.0[5]);
        let (x0, x1) = (xa.min(xb), xa.max(xb));
        let n = area.w as usize;
        let (mut offs, mut wts, mut wpair, mut edges) = (std::mem::take(&mut sc.offs), std::mem::take(&mut sc.wts), std::mem::take(&mut sc.wpair), std::mem::take(&mut sc.edges));
        (offs.clear(), wts.clear(), wpair.clear(), edges.clear());
        for i in 0..n {
            let x = (area.x as i64 + i as i64) as f64;
            let (t, fr) = tap(a * (x + 0.5) + e - 0.5, w);
            let f7 = (fr as u16 + 2) >> 2;
            offs.push(t as u32 * 4);
            wts.extend_from_slice(&[f7; 4]);
            let g = 64 - f7 as u8;
            wpair.push(u64::from_le_bytes([g, f7 as u8, g, f7 as u8, g, f7 as u8, g, f7 as u8]));
            let c = span_cov(x, x0, x1);
            if c < 256 {
                edges.push((i, c));
            }
        }
        let lo = offs.iter().copied().min().unwrap_or(0) as usize;
        let hi = (offs.iter().copied().max().unwrap_or(0) as usize + 8).min(src.w as usize * 4);
        let max_off = offs.iter().copied().max().unwrap_or(0);
        let mut tmp = std::mem::take(&mut sc.tmp);
        tmp.clear();
        tmp.resize(src.w as usize * 4 + 4, 0);
        Separable { offs, wts, wpair, max_off, edges, tmp, lo, hi, vy: d, vf: f, y0: ya.min(yb), y1: ya.max(yb) }
    }

    /// Interpolate the two source rows for destination row `y` into `tmp`; returns the
    /// row's coverage (0 = outside the source).
    fn vertical(&mut self, src: &RgbaPremul, y: i32) -> u32 {
        let cy = span_cov(y as f64, self.y0, self.y1);
        if cy == 0 {
            return 0;
        }
        let (iy, fv) = tap(self.vy * (y as f64 + 0.5) + self.vf - 0.5, src.h as i64);
        let (lo, hi) = (self.lo, self.hi);
        let r0 = &src.row(iy as u32)[lo..hi];
        let t = &mut self.tmp[lo..hi];
        if fv == 0 {
            t.copy_from_slice(r0);
        } else {
            lerp_bytes(t, r0, &src.row(iy as u32 + 1)[lo..hi], fv);
        }
        cy
    }

    /// Whether the interpolated row in `tmp` is fully opaque.
    fn tmp_opaque(&self) -> bool {
        all_opaque(&self.tmp[self.lo..self.hi])
    }

    /// The horizontal pass written straight into `dst` (opaque `tmp`, full row
    /// coverage); partly covered edge columns are blended over what was there.
    fn horizontal_direct(&self, dst: &mut [u8]) {
        let under: Vec<[u8; 4]> = self.edges.iter().map(|&(i, _)| dst[i * 4..i * 4 + 4].try_into().unwrap_or([0; 4])).collect();
        self.horizontal(dst, 256);
        for (&(i, _), u) in self.edges.iter().zip(under) {
            let d = &mut dst[i * 4..i * 4 + 4];
            let p = load(d);
            d.copy_from_slice(&u);
            blend_row(d, &p.to_le_bytes(), 256, BlendMode::Normal);
        }
    }

    /// The horizontal pass from `tmp` into `out`, with edge and row coverage.
    fn horizontal(&self, out: &mut [u8], cy: u32) {
        let done = crate::x86::hlerp(out, &self.tmp, &self.offs, &self.wpair, self.max_off);
        gather_lerp(&mut out[done * 4..], &self.tmp, &self.offs[done..], &self.wts[done * 4..]);
        for &(i, cx) in &self.edges {
            let o = &mut out[i * 4..i * 4 + 4];
            o.copy_from_slice(&scale_px(load(o), cx).to_le_bytes());
        }
        if cy < 256 {
            for o in out.as_chunks_mut::<4>().0.iter_mut() {
                let v = scale_px(load(o), cy);
                o.copy_from_slice(&v.to_le_bytes());
            }
        }
    }
}

multiversion! {
    /// `out[x] = lerp6(tmp[offs[x]], tmp[offs[x] + 4], wts[4x])`, eight pixels at a time
    /// (the scalar twin of `x86::hlerp`).
    fn gather_lerp(out: &mut [u8], tmp: &[u8], offs: &[u32], wts: &[u16]) {
        const B: usize = 8;
        let (oc, orest) = out.as_chunks_mut::<{ 4 * B }>();
        let (fc, frest) = offs.as_chunks::<B>();
        let (wc, wrest) = wts.as_chunks::<{ 4 * B }>();
        for ((o, f), w) in oc.iter_mut().zip(fc).zip(wc) {
            let mut a = [0u8; 4 * B];
            let mut b = [0u8; 4 * B];
            for j in 0..B {
                let k = f[j] as usize;
                a[4 * j..4 * j + 4].copy_from_slice(&tmp[k..k + 4]);
                b[4 * j..4 * j + 4].copy_from_slice(&tmp[k + 4..k + 8]);
            }
            for i in 0..4 * B {
                o[i] = ((a[i] as u16 * (64 - w[i]) + b[i] as u16 * w[i] + 32) >> 6) as u8;
            }
        }
        let rest = orest.as_chunks_mut::<4>().0.iter_mut().zip(frest).zip(wrest.as_chunks::<4>().0);
        for ((o, &k), w) in rest {
            let k = k as usize;
            for c in 0..4 {
                o[c] = ((tmp[k + c] as u16 * (64 - w[0]) + tmp[k + 4 + c] as u16 * w[0] + 32) >> 6) as u8;
            }
        }
    }
}

/// Whether every pixel of an RGBA byte run has alpha 255 (AND-reduction over u64
/// words, which vectorises; a byte-strided fold measured ~1 ns per pixel).
fn all_opaque(px: &[u8]) -> bool {
    let (words, rest) = px.as_chunks::<8>();
    let acc = words.iter().fold(!0u64, |a, w| a & u64::from_le_bytes(*w));
    let rest = rest.as_chunks::<4>().0.iter().all(|p| p[3] == 255);
    rest && acc | 0x00FF_FFFF_00FF_FFFF == !0
}

multiversion! {
    /// `t = a + (b - a) * f / 256` per byte.
    fn lerp_bytes(t: &mut [u8], a: &[u8], b: &[u8], f: u32) {
        let (f, g) = (f as u16, (256 - f) as u16);
        for ((t, &a), &b) in t.iter_mut().zip(a).zip(b) {
            *t = ((a as u16 * g + b as u16 * f + 128) >> 8) as u8;
        }
    }
}

/// Lerp two packed pixels by `f / 256`.
#[inline(always)]
fn lerp_px(p0: u32, p1: u32, f: u32) -> u32 {
    const LO: u32 = 0x00FF_00FF;
    let g = 256 - f;
    let rb = (((p0 & LO) * g + (p1 & LO) * f + 0x0080_0080) >> 8) & LO;
    let ag = ((((p0 >> 8) & LO) * g + ((p1 >> 8) & LO) * f + 0x0080_0080) >> 8) & LO;
    rb | (ag << 8)
}

/// Clamp-to-edge fetch.
#[inline(always)]
fn texel(src: &RgbaPremul, x: i64, y: i64) -> u32 {
    let x = x.clamp(0, src.w as i64 - 1) as usize;
    let y = y.clamp(0, src.h as i64 - 1) as usize;
    load(&src.data[y * src.stride + x * 4..])
}

/// Any transform and filter, one destination row at a time. Pixels whose whole filter
/// footprint is inside the source take a fixed-point fast path (no clamping, no edge
/// coverage); the rest use the exact per-pixel path.
struct General {
    inv: [f64; 6],
    sampling: Sampling,
    /// Destination pixels per source pixel across the u and v edges.
    su: f64,
    sv: f64,
    w: f64,
    h: f64,
    /// Catmull-Rom weights for fractions `i / 256` (bicubic only).
    cubic: Vec<[i32; 4]>,
}

/// `k` range (`[start, end)` within `0..n`) where `lo <= u0 + a k <= hi`, shrunk by one
/// on each side for rounding.
fn k_range(u0: f64, a: f64, lo: f64, hi: f64, n: usize) -> (usize, usize) {
    if hi < lo {
        return (0, 0);
    }
    let (k0, k1) = if a.abs() < 1e-12 {
        if (lo..=hi).contains(&u0) { (0.0, n as f64) } else { (0.0, 0.0) }
    } else {
        let (p, q) = ((lo - u0) / a, (hi - u0) / a);
        (p.min(q).ceil() + 1.0, p.max(q).floor())
    };
    let k0 = k0.clamp(0.0, n as f64) as usize;
    let k1 = k1.clamp(0.0, n as f64) as usize;
    (k0, k1.max(k0))
}

impl General {
    fn new(src: &RgbaPremul, inv: &Affine, sampling: Sampling) -> Self {
        let [a, b, c, d, _, _] = inv.0;
        let su = 1.0 / a.hypot(c).max(1e-300);
        let sv = 1.0 / b.hypot(d).max(1e-300);
        let cubic = if sampling == Sampling::Bicubic { (0..256).map(|i| cubic_weights(i as f64 / 256.0)).collect() } else { Vec::new() };
        General { inv: inv.0, sampling, su, sv, w: src.w as f64, h: src.h as f64, cubic }
    }

    /// Returns false when nothing was covered.
    fn row(&self, src: &RgbaPremul, x0: i32, y: i32, out: &mut [u8]) -> bool {
        let [a, b, c, d, e, f] = self.inv;
        let yc = y as f64 + 0.5;
        let n = out.len() / 4;
        // Source position of pixel k's centre: (u0 + a k, v0 + b k).
        let xc = x0 as f64 + 0.5;
        let (u0, v0) = (a * xc + c * yc + e, b * xc + d * yc + f);
        let pad = match self.sampling {
            Sampling::Nearest => 0.0,
            Sampling::Bilinear => 0.5,
            Sampling::Bicubic => 1.5,
        };
        let (mu, mv) = ((0.5 / self.su).max(pad), (0.5 / self.sv).max(pad));
        let ru = k_range(u0, a, mu, self.w - mu - 1e-6, n);
        let rv = k_range(v0, b, mv, self.h - mv - 1e-6, n);
        let (mut fs, mut fe) = (ru.0.max(rv.0), ru.1.min(rv.1).max(ru.0.max(rv.0)));
        if src.w < 4 || src.h < 4 {
            (fs, fe) = (0, 0); // tiny sources: the clamps in `fast` need room
        }
        let mut any = self.slow(src, u0, v0, a, b, 0..fs, out);
        any |= self.slow(src, u0, v0, a, b, fe..n, out);
        if fe > fs {
            self.fast(src, u0 + a * fs as f64, v0 + b * fs as f64, a, b, &mut out[fs * 4..fe * 4]);
            any = true;
        }
        any
    }

    /// Exact per-pixel path for pixels `ks`.
    #[allow(clippy::too_many_arguments)]
    fn slow(&self, src: &RgbaPremul, u0: f64, v0: f64, a: f64, b: f64, ks: std::ops::Range<usize>, out: &mut [u8]) -> bool {
        let edge = |dist: f64| (dist + 0.5).clamp(0.0, 1.0);
        let mut any = false;
        for k in ks {
            let (u, v) = (u0 + a * k as f64, v0 + b * k as f64);
            let cov = edge(u * self.su) * edge((self.w - u) * self.su) * edge(v * self.sv) * edge((self.h - v) * self.sv);
            let q = (cov * 256.0).round() as u32;
            let p = if q == 0 {
                0
            } else {
                any = true;
                let p = match self.sampling {
                    Sampling::Nearest => texel(src, u.floor().clamp(-1.0, 1e9) as i64, v.floor().clamp(-1.0, 1e9) as i64),
                    Sampling::Bilinear => bilinear(src, u - 0.5, v - 0.5),
                    Sampling::Bicubic => bicubic(src, u - 0.5, v - 0.5),
                };
                if q < 256 { scale_px(p, q) } else { p }
            };
            out[k * 4..k * 4 + 4].copy_from_slice(&p.to_le_bytes());
        }
        any
    }

    /// Fixed-point (16.16) path; indices are still clamped, so rounding can never read
    /// outside the source.
    fn fast(&self, src: &RgbaPremul, u: f64, v: f64, a: f64, b: f64, out: &mut [u8]) {
        let q = |x: f64| (x * 65536.0).round() as i64;
        let (mut uq, mut vq, du, dv) = (q(u), q(v), q(a), q(b));
        let (w, h, stride) = (src.w as i64, src.h as i64, src.stride);
        let data = &src.data;
        let px = |x: i64, y: i64| load(&data[y as usize * stride + x as usize * 4..]);
        for o in out.as_chunks_mut::<4>().0.iter_mut() {
            let p = match self.sampling {
                Sampling::Nearest => px((uq >> 16).clamp(0, w - 1), (vq >> 16).clamp(0, h - 1)),
                Sampling::Bilinear => {
                    let (su, sv) = (uq - 32768, vq - 32768);
                    let (ix, iy) = ((su >> 16).clamp(0, w - 2), (sv >> 16).clamp(0, h - 2));
                    let (fx, fy) = (((su >> 8) & 255) as u32, ((sv >> 8) & 255) as u32);
                    let top = lerp_px(px(ix, iy), px(ix + 1, iy), fx);
                    let bot = lerp_px(px(ix, iy + 1), px(ix + 1, iy + 1), fx);
                    lerp_px(top, bot, fy)
                }
                Sampling::Bicubic => {
                    let (su, sv) = (uq - 32768, vq - 32768);
                    let (ix, iy) = ((su >> 16).clamp(1, w - 3), (sv >> 16).clamp(1, h - 3));
                    let wx = self.cubic[((su >> 8) & 255) as usize];
                    let wy = self.cubic[((sv >> 8) & 255) as usize];
                    let mut acc = [0i64; 4];
                    for (j, &wyj) in wy.iter().enumerate() {
                        let mut row = [0i32; 4];
                        for (i, &wxi) in wx.iter().enumerate() {
                            let p = px(ix - 1 + i as i64, iy - 1 + j as i64);
                            for (k, r) in row.iter_mut().enumerate() {
                                *r += ((p >> (8 * k)) & 255) as i32 * wxi;
                            }
                        }
                        for k in 0..4 {
                            acc[k] += row[k] as i64 * wyj as i64;
                        }
                    }
                    pack_cubic(acc)
                }
            };
            o.copy_from_slice(&p.to_le_bytes());
            uq += du;
            vq += dv;
        }
    }
}

/// Q24 channel sums -> a premultiplied pixel (colour clamped to alpha: cubic overshoot).
fn pack_cubic(acc: [i64; 4]) -> u32 {
    let ch = |x: i64, hi: i64| ((x + (1 << 23)) >> 24).clamp(0, hi) as u32;
    let a = ch(acc[3], 255);
    let (r, g, b) = (ch(acc[0], a as i64), ch(acc[1], a as i64), ch(acc[2], a as i64));
    r | (g << 8) | (b << 16) | (a << 24)
}

#[inline]
fn bilinear(src: &RgbaPremul, u: f64, v: f64) -> u32 {
    let (iu, fu) = split(u.clamp(-1.0, 1e9));
    let (iv, fv) = split(v.clamp(-1.0, 1e9));
    let top = lerp_px(texel(src, iu, iv), texel(src, iu + 1, iv), fu);
    let bot = lerp_px(texel(src, iu, iv + 1), texel(src, iu + 1, iv + 1), fu);
    lerp_px(top, bot, fv)
}

/// Catmull-Rom weights (B = 0, C = 0.5) in 1/4096, summing to 4096.
fn cubic_weights(t: f64) -> [i32; 4] {
    let t2 = t * t;
    let t3 = t2 * t;
    let mut w = [
        (-0.5 * t3 + t2 - 0.5 * t),
        (1.5 * t3 - 2.5 * t2 + 1.0),
        (-1.5 * t3 + 2.0 * t2 + 0.5 * t),
        (0.5 * t3 - 0.5 * t2),
    ]
    .map(|x| (x * 4096.0).round() as i32);
    w[1] += 4096 - w.iter().sum::<i32>();
    w
}

fn bicubic(src: &RgbaPremul, u: f64, v: f64) -> u32 {
    let (u, v) = (u.clamp(-2.0, 1e9), v.clamp(-2.0, 1e9));
    let (iu, iv) = (u.floor(), v.floor());
    let wx = cubic_weights(u - iu);
    let wy = cubic_weights(v - iv);
    let (iu, iv) = (iu as i64, iv as i64);
    let mut acc = [0i64; 4];
    for (j, &wyj) in wy.iter().enumerate() {
        let mut row = [0i64; 4];
        for (i, &wxi) in wx.iter().enumerate() {
            let p = texel(src, iu - 1 + i as i64, iv - 1 + j as i64);
            for (k, r) in row.iter_mut().enumerate() {
                *r += ((p >> (8 * k)) & 255) as i64 * wxi as i64;
            }
        }
        for k in 0..4 {
            acc[k] += row[k] * wyj as i64;
        }
    }
    pack_cubic(acc)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn solid(w: u32, h: u32, p: [u8; 4]) -> RgbaPremul {
        let mut img = RgbaPremul::new(w, h);
        for y in 0..h {
            for px in img.row_mut(y).as_chunks_mut::<4>().0.iter_mut() {
                px.copy_from_slice(&p);
            }
        }
        img
    }

    fn draw(dst: &mut RgbaPremul, src: &RgbaPremul, m: Affine, s: Sampling) {
        draw_image(dst, src, &m, 1.0, BlendMode::Normal, s, None);
    }

    #[test]
    fn integer_translation_is_an_exact_copy_for_every_filter() {
        let mut src = RgbaPremul::new(5, 4);
        for y in 0..4 {
            for (x, px) in src.row_mut(y).as_chunks_mut::<4>().0.iter_mut().enumerate() {
                let v = (x as u8 * 40 + y as u8 * 7) | 1;
                px.copy_from_slice(&[v, v / 2, 255 - v, 255]);
            }
        }
        for s in [Sampling::Nearest, Sampling::Bilinear, Sampling::Bicubic] {
            let mut dst = RgbaPremul::new(9, 9);
            draw(&mut dst, &src, Affine::translate(2.0, 3.0), s);
            for y in 0..4 {
                assert_eq!(&dst.row(y + 3)[8..28], src.row(y), "{s:?} row {y}");
            }
            assert!(dst.row(2).iter().all(|&b| b == 0) && dst.row(7).iter().all(|&b| b == 0));
        }
    }

    #[test]
    fn separable_and_general_bilinear_agree() {
        let mut src = RgbaPremul::new(37, 23);
        for y in 0..23 {
            for (x, px) in src.row_mut(y).as_chunks_mut::<4>().0.iter_mut().enumerate() {
                let a = ((x * 7 + y as usize * 13) % 256) as u8;
                px.copy_from_slice(&[a / 2, a / 3, a, a]);
            }
        }
        let m = Affine::scale(1.37, 0.81).then(&Affine::translate(3.3, 5.71));
        let mut sep = RgbaPremul::new(64, 40);
        draw(&mut sep, &src, m, Sampling::Bilinear);
        // A rotation by 1e-9 degrees forces the general path with the same samples.
        let mut general = RgbaPremul::new(64, 40);
        draw(&mut general, &src, Affine::rotate(1e-7).then(&m), Sampling::Bilinear);
        let worst = sep.data.iter().zip(&general.data).map(|(a, b)| a.abs_diff(*b)).max().unwrap();
        // The separable path uses Q6 horizontal weights, the general one Q8.
        assert!(worst <= 3, "max diff {worst}");
        assert!(sep.data.iter().any(|&b| b != 0));
    }

    #[test]
    fn simd_and_scalar_horizontal_lerp_are_bit_identical() {
        let mut tmp = vec![0u8; 4 * 300 + 4];
        let mut x = 7u32;
        for b in tmp.iter_mut() {
            x = x.wrapping_mul(1_103_515_245).wrapping_add(12_345);
            *b = (x >> 16) as u8;
        }
        let n = 203;
        let offs: Vec<u32> = (0..n).map(|i| (i as u32 * 37 % 299) * 4).collect();
        let w6: Vec<u16> = (0..n).map(|i| (i as u16 * 13) % 65).collect();
        let wts: Vec<u16> = w6.iter().flat_map(|&w| [w; 4]).collect();
        let wpair: Vec<u64> = w6.iter().map(|&w| u64::from_le_bytes([64 - w as u8, w as u8].repeat(4).try_into().unwrap())).collect();
        let mut simd = vec![0u8; 4 * n];
        let done = crate::x86::hlerp(&mut simd, &tmp, &offs, &wpair, *offs.iter().max().unwrap());
        gather_lerp(&mut simd[done * 4..], &tmp, &offs[done..], &wts[done * 4..]);
        let mut scalar = vec![0u8; 4 * n];
        gather_lerp(&mut scalar, &tmp, &offs, &wts);
        assert_eq!(simd, scalar);
    }

    /// Time the separable path's stages at 1080x1920:
    /// `cargo test --release -p reelforge-raster --lib profile_stages -- --ignored --nocapture`.
    #[test]
    #[ignore]
    fn profile_stages() {
        let src = solid(1166, 2074, [9, 99, 199, 255]);
        let m = Affine::scale(1.04 / 1.08, 1.04 / 1.08).then(&Affine::translate(-21.0, -37.0));
        let area = IRect { x: 0, y: 0, w: 1080, h: 1920 };
        let mut s = Separable::new(&src, &m, &m.invert().unwrap(), area);
        let mut out = vec![0u8; 1080 * 4];
        let mut dst = RgbaPremul::new(1080, 1920);
        let best = |f: &mut dyn FnMut()| (0..20).map(|_| { let t = std::time::Instant::now(); f(); t.elapsed().as_secs_f64() * 1e3 }).fold(f64::INFINITY, f64::min);
        let v = best(&mut || for y in 0..1920 { s.vertical(&src, y); });
        let h = best(&mut || for _ in 0..1920 { s.horizontal(&mut out, 256); });
        let b = best(&mut || for y in 0..1920 { blend_row(dst.row_mut(y), &out, 256, BlendMode::Normal); });
        let all = best(&mut || draw_image(&mut dst, &src, &m, 1.0, BlendMode::Normal, Sampling::Bilinear, None));
        println!("vertical {v:.3} ms, horizontal {h:.3} ms, blend {b:.3} ms, draw_image {all:.3} ms");
    }

    #[test]
    fn half_pixel_offset_gives_soft_edges() {
        let src = solid(4, 4, [255, 255, 255, 255]);
        let mut dst = RgbaPremul::new(8, 8);
        draw(&mut dst, &src, Affine::translate(2.5, 2.0), Sampling::Bilinear);
        let r = dst.row(3);
        assert_eq!(&r[8..12], &[128, 128, 128, 128]);
        assert_eq!(&r[12..16], &[255, 255, 255, 255]);
        assert_eq!(&r[24..28], &[128, 128, 128, 128]);
    }

    #[test]
    fn degenerate_and_huge_transforms_draw_nothing_without_panicking() {
        let src = solid(4, 4, [255, 0, 0, 255]);
        let mut dst = RgbaPremul::new(8, 8);
        for m in [Affine::scale(0.0, 1.0), Affine([f64::NAN, 0.0, 0.0, 1.0, 0.0, 0.0]), Affine::translate(1e300, 0.0), Affine::scale(1e-300, 1e-300)] {
            draw(&mut dst, &src, m, Sampling::Bicubic);
            draw(&mut dst, &src, m, Sampling::Bilinear);
        }
        assert!(dst.data.iter().all(|&b| b == 0));
        draw(&mut dst, &src, Affine::scale(1e9, 1e9), Sampling::Bilinear);
        assert_eq!(&dst.row(0)[..4], &[255, 0, 0, 255]);
    }

    #[test]
    fn bicubic_keeps_premultiplication() {
        let mut src = RgbaPremul::new(4, 1);
        src.row_mut(0).copy_from_slice(&[0, 0, 0, 0, 255, 255, 255, 255, 0, 0, 0, 0, 255, 255, 255, 255]);
        let mut dst = RgbaPremul::new(16, 4);
        draw(&mut dst, &src, Affine::scale(3.7, 3.0), Sampling::Bicubic);
        for p in dst.data.as_chunks::<4>().0.iter() {
            assert!(p[0] <= p[3] && p[1] <= p[3] && p[2] <= p[3], "{p:?}");
        }
    }
}
