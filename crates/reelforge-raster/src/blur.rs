//! Separable gaussian blur on 8-bit interleaved buffers (RGBA premultiplied or one
//! plane). Pixels outside the buffer are transparent (zero), like CSS `blur()`; callers
//! leave a margin of about `3 * sigma`.
//!
//! Up to sigma 3: an exact sampled gaussian (Q14 weights), both passes as
//! multiply-accumulates of whole shifted rows (vectorised). Larger sigma: box-downsample
//! by `k ~ sigma / 2`, the exact blur at the small size with the variance left over,
//! and a bilinear upsample — O(1) per pixel at any sigma, the classic large-blur trick
//! (Skia does the same); the result is smooth enough that the resampling is invisible.

use crate::simd::multiversion;

/// Above this sigma the downsampled path is used.
const EXACT_MAX_SIGMA: f32 = 3.0;

/// A strided 8-bit image with `ch` interleaved channels.
pub(crate) struct Buf<'a> {
    pub data: &'a mut [u8],
    pub w: usize,
    pub h: usize,
    pub stride: usize,
    pub ch: usize,
}

pub(crate) fn blur(buf: Buf, sigma: f32) {
    if !(sigma.is_finite() && sigma >= 0.1) || buf.w == 0 || buf.h == 0 {
        return;
    }
    let sigma = sigma.min(4096.0);
    if sigma <= EXACT_MAX_SIGMA {
        exact(buf, sigma);
        return;
    }
    let k = ((sigma / 2.0).floor() as usize).max(2);
    let kf = k as f64;
    // Variance added by the box downsample ((k^2 - 1) / 12) and the bilinear upsample
    // (a triangle of half-width k: k^2 / 6), in full-resolution pixels squared.
    let rest = (sigma as f64).powi(2) - (kf * kf - 1.0) / 12.0 - kf * kf / 6.0;
    let small_sigma = (rest.max(0.25).sqrt() / kf) as f32;
    let (sw, sh, ch) = (buf.w.div_ceil(k), buf.h.div_ceil(k), buf.ch);
    let mut small = downsample(&buf, k);
    exact(Buf { data: &mut small, w: sw, h: sh, stride: sw * ch, ch }, small_sigma);
    if ch == 4 {
        upsample_rgba(&small, sw, sh, k, buf);
    } else {
        upsample(&small, sw, sh, k, buf);
    }
}

/// RGBA upsample through the warp's separable bilinear path (same sample positions as
/// `upsample`, vectorised).
fn upsample_rgba(small: &[u8], sw: usize, sh: usize, k: usize, buf: Buf) {
    let mut src = crate::RgbaPremul::new(sw as u32, sh as u32);
    for (y, row) in small.chunks_exact(sw * 4).enumerate() {
        src.row_mut(y as u32).copy_from_slice(row);
    }
    let mut out = crate::RgbaPremul::new(buf.w as u32, buf.h as u32);
    let m = crate::Affine::scale(k as f64, k as f64);
    crate::warp::draw_image(&mut out, &src, &m, 1.0, reelforge_spec::BlendMode::Normal, crate::Sampling::Bilinear, None);
    for y in 0..buf.h {
        buf.data[y * buf.stride..y * buf.stride + buf.w * 4].copy_from_slice(out.row(y as u32));
    }
}

/// Exact separable gaussian.
fn exact(buf: Buf, sigma: f32) {
    let k = kernel(sigma);
    let r = k.len() / 2;
    let (n, ch) = (buf.w * buf.ch, buf.ch);
    let mut tmp = vec![0u8; n * buf.h];
    // Horizontal: each output row is a weighted sum of shifted copies of the padded row.
    let mut pad = vec![0u8; n + 2 * r * ch];
    let mut acc = vec![0u32; n];
    for (y, out) in tmp.chunks_exact_mut(n).enumerate() {
        pad[r * ch..r * ch + n].copy_from_slice(&buf.data[y * buf.stride..y * buf.stride + n]);
        acc.fill(1 << 13);
        for (t, &wt) in k.iter().enumerate() {
            mac_row(&mut acc, &pad[t * ch..t * ch + n], wt);
        }
        narrow_row(out, &acc);
    }
    vertical_gauss(&tmp, n, buf, &k);
}

/// Q14 weights of a sampled gaussian, radius `ceil(3 sigma)`, summing to 16384.
fn kernel(sigma: f32) -> Vec<u32> {
    let r = (3.0 * sigma).ceil() as i32;
    let f: Vec<f64> = (-r..=r).map(|i| (-(i * i) as f64 / (2.0 * (sigma as f64).powi(2))).exp()).collect();
    let total: f64 = f.iter().sum();
    let mut k: Vec<u32> = f.iter().map(|v| (v / total * 16384.0).round() as u32).collect();
    let sum: u32 = k.iter().sum();
    let mid = r as usize;
    k[mid] = (k[mid] + 16384).saturating_sub(sum);
    k
}

multiversion! {
    fn mac_row(acc: &mut [u32], row: &[u8], wgt: u32) {
        for (a, &v) in acc.iter_mut().zip(row) {
            *a += wgt * v as u32;
        }
    }
}

multiversion! {
    fn narrow_row(out: &mut [u8], acc: &[u32]) {
        for (o, &a) in out.iter_mut().zip(acc) {
            *o = (a >> 14).min(255) as u8;
        }
    }
}

fn vertical_gauss(tmp: &[u8], n: usize, buf: Buf, k: &[u32]) {
    let r = (k.len() / 2) as isize;
    let h = buf.h as isize;
    let mut acc = vec![0u32; n];
    for y in 0..h {
        acc.fill(1 << 13);
        for i in (-r).max(-y)..=r.min(h - 1 - y) {
            let row = &tmp[(y + i) as usize * n..(y + i + 1) as usize * n];
            mac_row(&mut acc, row, k[(i + r) as usize]);
        }
        narrow_row(&mut buf.data[y as usize * buf.stride..y as usize * buf.stride + n], &acc);
    }
}

multiversion! {
    fn add_row(sum: &mut [u32], row: &[u8]) {
        for (s, &v) in sum.iter_mut().zip(row) {
            *s += v as u32;
        }
    }
}

/// Mean of each `k x k` block (zero outside the image), tight `ceil(w/k) x ceil(h/k)`.
fn downsample(buf: &Buf, k: usize) -> Vec<u8> {
    let (sw, sh, ch) = (buf.w.div_ceil(k), buf.h.div_ceil(k), buf.ch);
    let n = buf.w * ch;
    let mut out = vec![0u8; sw * sh * ch];
    let mut sum = vec![0u32; n];
    let div = (k * k) as u64;
    for sy in 0..sh {
        sum.fill(0);
        for y in sy * k..((sy + 1) * k).min(buf.h) {
            add_row(&mut sum, &buf.data[y * buf.stride..y * buf.stride + n]);
        }
        for sx in 0..sw {
            for c in 0..ch {
                let total: u64 = (sx * k..((sx + 1) * k).min(buf.w)).map(|x| sum[x * ch + c] as u64).sum();
                out[(sy * sw + sx) * ch + c] = ((total + div / 2) / div) as u8;
            }
        }
    }
    out
}

multiversion! {
    fn lerp_rows(t: &mut [u8], a: &[u8], b: &[u8], f: u32) {
        let (f, g) = (f as u16, (256 - f) as u16);
        for ((t, &a), &b) in t.iter_mut().zip(a).zip(b) {
            *t = ((a as u16 * g + b as u16 * f + 128) >> 8) as u8;
        }
    }
}

/// Bilinear upsample of the small image (sample centres aligned) into `buf`.
fn upsample(small: &[u8], sw: usize, sh: usize, k: usize, buf: Buf) {
    let ch = buf.ch;
    let tap = |p: usize, n: usize| {
        let s = ((p as f64 + 0.5) / k as f64 - 0.5).max(0.0);
        let i = (s.floor() as usize).min(n - 1);
        let f = if i + 1 < n { ((s - i as f64) * 256.0).round() as u32 } else { 0 };
        (i, f.min(255), (i + 1).min(n - 1))
    };
    let xt: Vec<(usize, u32, usize)> = (0..buf.w).map(|x| tap(x, sw)).collect();
    let mut row = vec![0u8; sw * ch];
    for y in 0..buf.h {
        let (iy, fy, iy1) = tap(y, sh);
        let (r0, r1) = (&small[iy * sw * ch..(iy + 1) * sw * ch], &small[iy1 * sw * ch..(iy1 + 1) * sw * ch]);
        lerp_rows(&mut row, r0, r1, fy);
        let out = &mut buf.data[y * buf.stride..y * buf.stride + buf.w * ch];
        for (o, &(i, f, i1)) in out.chunks_exact_mut(ch).zip(&xt) {
            for c in 0..ch {
                let (a, b) = (row[i * ch + c] as u32, row[i1 * ch + c] as u32);
                o[c] = ((a * (256 - f) + b * f + 128) >> 8) as u8;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn impulse(w: usize, h: usize) -> Vec<u8> {
        let mut d = vec![0u8; w * h];
        d[(h / 2) * w + w / 2] = 255;
        d
    }

    fn variance(d: &[u8], w: usize, h: usize) -> (f64, f64) {
        let (mut m0, mut m2) = (0.0, 0.0);
        for (i, &v) in d.iter().enumerate() {
            let x = (i % w) as f64 - (w / 2) as f64;
            let _ = h;
            m0 += v as f64;
            m2 += v as f64 * x * x;
        }
        (m0, m2 / m0)
    }

    #[test]
    fn exact_and_box_paths_have_the_requested_variance() {
        for sigma in [1.5f32, 3.0, 8.0, 20.0] {
            let (w, h) = (161, 161);
            let mut d = impulse(w, h);
            // Scale the impulse up so rounding does not swallow the tails.
            for v in d.iter_mut() {
                *v = if *v > 0 { 255 } else { 0 };
            }
            let mut big = vec![0u8; w * h];
            for y in 0..h {
                for x in 0..w {
                    if (x as isize - 80).abs() <= 0 {
                        big[y * w + x] = 255;
                    }
                }
            }
            // A vertical line blurred: horizontal profile variance = sigma^2.
            blur(Buf { data: &mut big, w, h, stride: w, ch: 1 }, sigma);
            let (_, var) = variance(&big[80 * w..81 * w], w, 1);
            let want = (sigma * sigma) as f64;
            assert!((var - want).abs() / want < 0.12, "sigma {sigma}: variance {var} vs {want}");
        }
    }

    #[test]
    fn constant_interior_is_preserved_and_edges_fade() {
        let (w, h) = (64, 64);
        let mut d = vec![200u8; w * 4 * h];
        blur(Buf { data: &mut d, w, h, stride: w * 4, ch: 4 }, 6.0);
        assert!(d[(32 * w + 32) * 4].abs_diff(200) <= 1);
        assert!(d[0] < 100);
    }

    #[test]
    fn tiny_and_invalid_sigmas_are_no_ops() {
        let mut d = impulse(9, 9);
        let before = d.clone();
        for s in [0.0, 0.05, f32::NAN, -3.0] {
            blur(Buf { data: &mut d, w: 9, h: 9, stride: 9, ch: 1 }, s);
        }
        assert_eq!(d, before);
        blur(Buf { data: &mut d, w: 9, h: 9, stride: 9, ch: 1 }, 1e30);
    }
}
