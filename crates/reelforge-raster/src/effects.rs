//! Effect kernels on premultiplied RGBA: colour matrix (and the CSS filter matrices),
//! per-channel tone LUTs (levels, curves), 3D LUTs (.cube), vignette, drop shadow,
//! grain, sharpen. Colour operations work on straight colour (un-premultiplied) and
//! re-premultiply; fully opaque pixels skip the division.

use crate::blend::{over_px, scale_px};
use crate::blur::{Buf, blur};
use crate::{RgbaPremul, gaussian_blur};
use reelforge_spec::{Color, Error, Result};

/// Apply `f` to every pixel's straight RGB (alpha untouched).
fn map_straight(img: &mut RgbaPremul, mut f: impl FnMut([u8; 3]) -> [u8; 3]) {
    for y in 0..img.h {
        for px in img.row_mut(y).as_chunks_mut::<4>().0.iter_mut() {
            let a = px[3];
            if a == 0 {
                continue;
            }
            if a == 255 {
                let o = f([px[0], px[1], px[2]]);
                px[..3].copy_from_slice(&o);
            } else {
                let un = |c: u8| ((c as u32 * 255 + a as u32 / 2) / a as u32).min(255) as u8;
                let o = f([un(px[0]), un(px[1]), un(px[2])]);
                for k in 0..3 {
                    let t = o[k] as u32 * a as u32 + 128;
                    px[k] = ((t + (t >> 8)) >> 8) as u8;
                }
            }
        }
    }
}

pub(crate) fn color_matrix(img: &mut RgbaPremul, m: &[f32; 20]) {
    if m.iter().any(|v| !v.is_finite()) {
        return;
    }
    let alpha_identity = m[15..20] == [0.0, 0.0, 0.0, 1.0, 0.0] && m[3] == 0.0 && m[8] == 0.0 && m[13] == 0.0;
    if alpha_identity {
        // RGB depends on RGB only: per-pixel 3x4 in fixed point on straight colour.
        let q = |v: f32| (v * 65536.0).round().clamp(-2e9, 2e9) as i64;
        let k: [i64; 12] = [q(m[0]), q(m[1]), q(m[2]), q(m[4] * 255.0), q(m[5]), q(m[6]), q(m[7]), q(m[9] * 255.0), q(m[10]), q(m[11]), q(m[12]), q(m[14] * 255.0)];
        map_straight(img, |c| {
            let (r, g, b) = (c[0] as i64, c[1] as i64, c[2] as i64);
            let ch = |i: usize| ((k[i] * r + k[i + 1] * g + k[i + 2] * b + k[i + 3] + 32768) >> 16).clamp(0, 255) as u8;
            [ch(0), ch(4), ch(8)]
        });
        return;
    }
    for y in 0..img.h {
        for px in img.row_mut(y).as_chunks_mut::<4>().0.iter_mut() {
            let a = px[3] as f32 / 255.0;
            let s = if a > 0.0 { [px[0] as f32 / 255.0 / a, px[1] as f32 / 255.0 / a, px[2] as f32 / 255.0 / a, a] } else { [0.0; 4] };
            let o: [f32; 4] = std::array::from_fn(|r| {
                let row = &m[r * 5..r * 5 + 5];
                (row[0] * s[0] + row[1] * s[1] + row[2] * s[2] + row[3] * s[3] + row[4]).clamp(0.0, 1.0)
            });
            for k in 0..3 {
                px[k] = (o[k] * o[3] * 255.0 + 0.5) as u8;
            }
            px[3] = (o[3] * 255.0 + 0.5) as u8;
        }
    }
}

/// The 4x5 identity.
pub const IDENTITY_MATRIX: [f32; 20] = [1.0, 0.0, 0.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 0.0, 0.0, 1.0, 0.0];

fn rgb3x4(r: [[f32; 4]; 3]) -> [f32; 20] {
    let mut m = IDENTITY_MATRIX;
    for i in 0..3 {
        m[i * 5..i * 5 + 3].copy_from_slice(&r[i][..3]);
        m[i * 5 + 3] = 0.0;
        m[i * 5 + 4] = r[i][3];
    }
    m
}

/// CSS `contrast(k)` (Filter Effects 1).
pub fn contrast_matrix(k: f32) -> [f32; 20] {
    let b = 0.5 - 0.5 * k;
    rgb3x4([[k, 0.0, 0.0, b], [0.0, k, 0.0, b], [0.0, 0.0, k, b]])
}

/// CSS `brightness(k)`.
pub fn brightness_matrix(k: f32) -> [f32; 20] {
    rgb3x4([[k, 0.0, 0.0, 0.0], [0.0, k, 0.0, 0.0], [0.0, 0.0, k, 0.0]])
}

/// CSS `saturate(s)` (feColorMatrix type="saturate").
pub fn saturate_matrix(s: f32) -> [f32; 20] {
    rgb3x4([
        [0.213 + 0.787 * s, 0.715 - 0.715 * s, 0.072 - 0.072 * s, 0.0],
        [0.213 - 0.213 * s, 0.715 + 0.285 * s, 0.072 - 0.072 * s, 0.0],
        [0.213 - 0.213 * s, 0.715 - 0.715 * s, 0.072 + 0.928 * s, 0.0],
    ])
}

/// CSS `grayscale(g)`, `g` clamped to 0..1.
pub fn grayscale_matrix(g: f32) -> [f32; 20] {
    let g = 1.0 - g.clamp(0.0, 1.0);
    rgb3x4([
        [0.2126 + 0.7874 * g, 0.7152 - 0.7152 * g, 0.0722 - 0.0722 * g, 0.0],
        [0.2126 - 0.2126 * g, 0.7152 + 0.2848 * g, 0.0722 - 0.0722 * g, 0.0],
        [0.2126 - 0.2126 * g, 0.7152 - 0.7152 * g, 0.0722 + 0.9278 * g, 0.0],
    ])
}

/// CSS `sepia(s)`, `s` clamped to 0..1.
pub fn sepia_matrix(s: f32) -> [f32; 20] {
    let g = 1.0 - s.clamp(0.0, 1.0);
    rgb3x4([
        [0.393 + 0.607 * g, 0.769 - 0.769 * g, 0.189 - 0.189 * g, 0.0],
        [0.349 - 0.349 * g, 0.686 + 0.314 * g, 0.168 - 0.168 * g, 0.0],
        [0.272 - 0.272 * g, 0.534 - 0.534 * g, 0.131 + 0.869 * g, 0.0],
    ])
}

/// CSS `invert(v)`, `v` clamped to 0..1.
pub fn invert_matrix(v: f32) -> [f32; 20] {
    let v = v.clamp(0.0, 1.0);
    let k = 1.0 - 2.0 * v;
    rgb3x4([[k, 0.0, 0.0, v], [0.0, k, 0.0, v], [0.0, 0.0, k, v]])
}

/// CSS `hue-rotate(deg)` (feColorMatrix type="hueRotate").
pub fn hue_rotate_matrix(deg: f32) -> [f32; 20] {
    let (s, c) = deg.to_radians().sin_cos();
    rgb3x4([
        [0.213 + c * 0.787 - s * 0.213, 0.715 - c * 0.715 - s * 0.715, 0.072 - c * 0.072 + s * 0.928, 0.0],
        [0.213 - c * 0.213 + s * 0.143, 0.715 + c * 0.285 + s * 0.140, 0.072 - c * 0.072 - s * 0.283, 0.0],
        [0.213 - c * 0.213 - s * 0.787, 0.715 - c * 0.715 + s * 0.715, 0.072 + c * 0.928 + s * 0.072, 0.0],
    ])
}

/// `first`, then `second`, as one matrix. CSS clamps between filter functions; a
/// concatenation does not, so it matches only while intermediate values stay in 0..1.
pub fn concat_matrices(first: &[f32; 20], second: &[f32; 20]) -> [f32; 20] {
    let mut out = [0f32; 20];
    for r in 0..4 {
        for c in 0..5 {
            let mut v: f32 = (0..4).map(|k| second[r * 5 + k] * first[k * 5 + c]).sum();
            if c == 4 {
                v += second[r * 5 + 4];
            }
            out[r * 5 + c] = v;
        }
    }
    out
}

/// One 256-entry table per channel (R, G, B) on straight colour.
pub fn apply_tone_luts(img: &mut RgbaPremul, luts: &[[u8; 256]; 3]) {
    map_straight(img, |c| [luts[0][c[0] as usize], luts[1][c[1] as usize], luts[2][c[2] as usize]]);
}

/// A levels table: input black/white points, gamma, output black/white, all in 0..1
/// (gamma > 0; 1 = linear).
pub fn levels_lut(in_black: f32, in_white: f32, gamma: f32, out_black: f32, out_white: f32) -> [u8; 256] {
    let span = in_white - in_black;
    let g = if gamma.is_finite() && gamma > 0.0 { 1.0 / gamma } else { 1.0 };
    std::array::from_fn(|i| {
        let v = i as f32 / 255.0;
        let x = if span.abs() < 1e-6 { if v >= in_black { 1.0 } else { 0.0 } } else { ((v - in_black) / span).clamp(0.0, 1.0) };
        let x = x.powf(g);
        let y = out_black + (out_white - out_black) * x;
        (y.clamp(0.0, 1.0) * 255.0 + 0.5) as u8
    })
}

/// A curves table through `points` (x, y in 0..1), monotone cubic (Fritsch-Carlson)
/// so the curve never overshoots between points. Fewer than two points: identity.
pub fn curve_lut(points: &[(f32, f32)]) -> [u8; 256] {
    let mut p: Vec<(f32, f32)> = points.iter().copied().filter(|(x, y)| x.is_finite() && y.is_finite()).collect();
    p.sort_by(|a, b| a.0.total_cmp(&b.0));
    p.dedup_by(|a, b| (a.0 - b.0).abs() < 1e-6);
    if p.len() < 2 {
        return std::array::from_fn(|i| i as u8);
    }
    let n = p.len();
    let d: Vec<f32> = p.windows(2).map(|w| (w[1].1 - w[0].1) / (w[1].0 - w[0].0)).collect();
    let mut m = vec![0f32; n];
    m[0] = d[0];
    m[n - 1] = d[n - 2];
    for i in 1..n - 1 {
        m[i] = if d[i - 1] * d[i] <= 0.0 { 0.0 } else { (d[i - 1] + d[i]) / 2.0 };
    }
    for i in 0..n - 1 {
        if d[i] == 0.0 {
            m[i] = 0.0;
            m[i + 1] = 0.0;
        } else {
            let (a, b) = (m[i] / d[i], m[i + 1] / d[i]);
            let s = a * a + b * b;
            if s > 9.0 {
                let t = 3.0 / s.sqrt();
                m[i] = t * a * d[i];
                m[i + 1] = t * b * d[i];
            }
        }
    }
    std::array::from_fn(|i| {
        let x = i as f32 / 255.0;
        let y = if x <= p[0].0 {
            p[0].1
        } else if x >= p[n - 1].0 {
            p[n - 1].1
        } else {
            let k = p.windows(2).position(|w| x <= w[1].0).unwrap_or(n - 2);
            let (x0, y0, x1, y1) = (p[k].0, p[k].1, p[k + 1].0, p[k + 1].1);
            let h = x1 - x0;
            let t = (x - x0) / h;
            let (t2, t3) = (t * t, t * t * t);
            (2.0 * t3 - 3.0 * t2 + 1.0) * y0 + (t3 - 2.0 * t2 + t) * h * m[k] + (-2.0 * t3 + 3.0 * t2) * y1 + (t3 - t2) * h * m[k + 1]
        };
        (y.clamp(0.0, 1.0) * 255.0 + 0.5) as u8
    })
}

/// A 3D colour lookup table (Adobe/Resolve `.cube`), red index fastest.
#[derive(Clone, Debug, PartialEq)]
pub struct Lut3d {
    /// Points per axis.
    pub size: usize,
    /// `size^3` RGB entries.
    pub data: Vec<[f32; 3]>,
    /// Input domain (`DOMAIN_MIN` / `DOMAIN_MAX`).
    pub domain: [[f32; 3]; 2],
}

impl Lut3d {
    /// Parse `.cube` text. 1D LUTs and malformed files are errors.
    pub fn parse_cube(text: &str) -> Result<Lut3d> {
        let err = |line: usize, msg: &str| Error::Decode { what: ".cube".into(), msg: format!("line {line}: {msg}") };
        let mut size = 0usize;
        let mut domain = [[0.0; 3], [1.0; 3]];
        let mut data = Vec::new();
        for (i, raw) in text.lines().enumerate() {
            let line = raw.split('#').next().unwrap_or("").trim();
            if line.is_empty() || line.starts_with("TITLE") {
                continue;
            }
            let mut parts = line.split_whitespace();
            let head = parts.next().unwrap_or("");
            let nums = |parts: std::str::SplitWhitespace| -> Result<[f32; 3]> {
                let v: Vec<f32> = parts.map(|s| s.parse::<f32>()).collect::<std::result::Result<_, _>>().map_err(|_| err(i + 1, "bad number"))?;
                if v.len() != 3 || v.iter().any(|x| !x.is_finite()) {
                    return Err(err(i + 1, "expected three numbers"));
                }
                Ok([v[0], v[1], v[2]])
            };
            match head {
                "LUT_3D_SIZE" => {
                    size = parts.next().and_then(|s| s.parse().ok()).filter(|n| (2..=256).contains(n)).ok_or_else(|| err(i + 1, "LUT_3D_SIZE must be 2..=256"))?;
                    data.reserve(size * size * size);
                }
                "LUT_1D_SIZE" => return Err(Error::Unsupported(".cube 1D LUTs".into())),
                "DOMAIN_MIN" => domain[0] = nums(parts)?,
                "DOMAIN_MAX" => domain[1] = nums(parts)?,
                "LUT_3D_INPUT_RANGE" => {
                    let v: Vec<f32> = parts.filter_map(|s| s.parse().ok()).collect();
                    if v.len() == 2 {
                        domain = [[v[0]; 3], [v[1]; 3]];
                    }
                }
                _ if head.starts_with(|c: char| c.is_ascii_digit() || c == '-' || c == '.') => {
                    let all = std::iter::once(head).chain(parts).collect::<Vec<_>>().join(" ");
                    data.push(nums(all.split_whitespace())?);
                }
                _ => {} // unknown keywords are ignored, per the spec
            }
        }
        if size == 0 {
            return Err(err(0, "missing LUT_3D_SIZE"));
        }
        if data.len() != size * size * size {
            return Err(err(0, &format!("expected {} entries, found {}", size * size * size, data.len())));
        }
        Ok(Lut3d { size, data, domain })
    }

    /// Trilinear lookup of a straight colour in 0..1.
    pub fn sample(&self, c: [f32; 3]) -> [f32; 3] {
        let n = self.size;
        let mut idx = [0usize; 3];
        let mut frac = [0f32; 3];
        for k in 0..3 {
            let (lo, hi) = (self.domain[0][k], self.domain[1][k]);
            let t = if hi > lo { ((c[k] - lo) / (hi - lo)).clamp(0.0, 1.0) } else { 0.0 } * (n - 1) as f32;
            idx[k] = (t.floor() as usize).min(n - 2);
            frac[k] = t - idx[k] as f32;
        }
        let at = |r: usize, g: usize, b: usize| self.data[(idx[2] + b) * n * n + (idx[1] + g) * n + idx[0] + r];
        let lerp = |a: [f32; 3], b: [f32; 3], t: f32| [0, 1, 2].map(|i| a[i] + (b[i] - a[i]) * t);
        let c00 = lerp(at(0, 0, 0), at(1, 0, 0), frac[0]);
        let c10 = lerp(at(0, 1, 0), at(1, 1, 0), frac[0]);
        let c01 = lerp(at(0, 0, 1), at(1, 0, 1), frac[0]);
        let c11 = lerp(at(0, 1, 1), at(1, 1, 1), frac[0]);
        lerp(lerp(c00, c10, frac[1]), lerp(c01, c11, frac[1]), frac[2])
    }
}

/// Apply a 3D LUT (trilinear), blended with the original by `mix` (0..1).
pub fn apply_lut3d(img: &mut RgbaPremul, lut: &Lut3d, mix: f32) {
    let mix = if mix.is_finite() { mix.clamp(0.0, 1.0) } else { 0.0 };
    if mix == 0.0 {
        return;
    }
    let mi = (mix * 256.0).round() as i32;
    map_straight(img, |c| {
        let o = lut.sample(c.map(|v| v as f32 / 255.0)).map(|v| (v.clamp(0.0, 1.0) * 255.0 + 0.5) as u8);
        [0, 1, 2].map(|k| (c[k] as i32 + (((o[k] as i32 - c[k] as i32) * mi + 128) >> 8)) as u8)
    });
}

/// Darken towards the edges. `amount` 0..1 is the darkening at the corners; the
/// falloff starts at `radius` (0 = centre, 1 = corner distance) and spans `softness`.
pub fn vignette(img: &mut RgbaPremul, amount: f32, radius: f32, softness: f32) {
    let amount = if amount.is_finite() { amount.clamp(0.0, 1.0) } else { 0.0 };
    if amount == 0.0 || img.w == 0 || img.h == 0 {
        return;
    }
    let (cx, cy) = (img.w as f32 / 2.0, img.h as f32 / 2.0);
    let soft = if softness.is_finite() { softness.max(1e-3) } else { 0.5 };
    let r0 = if radius.is_finite() { radius } else { 0.5 };
    let smooth = |d: f32| {
        let t = ((d - r0) / soft).clamp(0.0, 1.0);
        t * t * (3.0 - 2.0 * t)
    };
    // Squared distance per column, reused for every row.
    let dx2: Vec<f32> = (0..img.w).map(|x| ((x as f32 + 0.5 - cx) / cx).powi(2)).collect();
    for y in 0..img.h {
        let dy2 = ((y as f32 + 0.5 - cy) / cy).powi(2);
        for (px, &dx) in img.row_mut(y).as_chunks_mut::<4>().0.iter_mut().zip(&dx2) {
            let d = ((dx + dy2) / 2.0).sqrt();
            let q = ((1.0 - amount * smooth(d)) * 256.0) as u32;
            if q < 256 {
                for c in &mut px[..3] {
                    *c = ((*c as u32 * q + 128) >> 8) as u8;
                }
            }
        }
    }
}

/// Composite `img` over its own shadow: alpha offset by `(dx, dy)` pixels, blurred
/// (`sigma`), tinted `color`. The buffer keeps its size (leave a margin).
pub fn drop_shadow(img: &mut RgbaPremul, dx: f32, dy: f32, sigma: f32, color: Color) {
    let (ix, iy) = (if dx.is_finite() { dx.round() as i64 } else { 0 }, if dy.is_finite() { dy.round() as i64 } else { 0 });
    let c = color.map(|v| if v.is_finite() { v.clamp(0.0, 1.0) } else { 0.0 });
    let tint = [c[0] * c[3], c[1] * c[3], c[2] * c[3], c[3]].map(|v| (v * 256.0).round() as u32);
    let (w, h) = (img.w as i64, img.h as i64);
    let mut alpha = vec![0u8; (w * h) as usize];
    for y in 0..h {
        let sy = y - iy;
        if sy < 0 || sy >= h {
            continue;
        }
        let src = img.row(sy as u32);
        for x in 0..w {
            let sx = x - ix;
            if sx >= 0 && sx < w {
                alpha[(y * w + x) as usize] = src[sx as usize * 4 + 3];
            }
        }
    }
    blur(Buf { data: &mut alpha, w: w as usize, h: h as usize, stride: w as usize, ch: 1 }, sigma);
    for y in 0..h {
        let arow = &alpha[(y * w) as usize..((y + 1) * w) as usize];
        for (px, &a) in img.row_mut(y as u32).as_chunks_mut::<4>().0.iter_mut().zip(arow) {
            if a == 0 {
                continue;
            }
            let sh = tint.map(|t| (a as u32 * t + 128) >> 8);
            let s = sh[0] | sh[1] << 8 | sh[2] << 16 | sh[3] << 24;
            let p = u32::from_le_bytes([px[0], px[1], px[2], px[3]]);
            px.copy_from_slice(&over_px(p, s).to_le_bytes());
        }
    }
}

/// Deterministic monochrome film grain: uniform noise of +/- `amount * 255 / 2` added to
/// the colour, a function of `(x, y, seed)` only (pass the frame index in `seed` to
/// animate it).
pub fn grain(img: &mut RgbaPremul, amount: f32, seed: u64) {
    let amount = if amount.is_finite() { amount.clamp(0.0, 1.0) } else { 0.0 };
    let k = (amount * 256.0) as i32;
    if k == 0 {
        return;
    }
    for y in 0..img.h {
        for (x, px) in img.row_mut(y).as_chunks_mut::<4>().0.iter_mut().enumerate() {
            let a = px[3] as i32;
            if a == 0 {
                continue;
            }
            let n = (hash(seed, x as u64, y as u64) & 255) as i32 - 128;
            // Noise is scaled by alpha so the result stays premultiplied.
            let d = (n * k * a) >> 16;
            for c in &mut px[..3] {
                *c = (*c as i32 + d).clamp(0, a) as u8;
            }
        }
    }
}

fn hash(seed: u64, x: u64, y: u64) -> u64 {
    let mut z = seed ^ x.wrapping_mul(0x9E37_79B9_7F4A_7C15) ^ y.wrapping_mul(0xC2B2_AE3D_27D4_EB4F);
    z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    z ^ (z >> 31)
}

/// Unsharp mask: `img + amount * (img - blur(img, sigma))`, colour clamped to alpha.
pub fn sharpen(img: &mut RgbaPremul, amount: f32, sigma: f32) {
    if !(amount.is_finite() && amount > 0.0) {
        return;
    }
    let mut soft = img.clone();
    gaussian_blur(&mut soft, sigma);
    let k = (amount * 256.0).min(1e6) as i32;
    for y in 0..img.h {
        let s = soft.row(y);
        for (px, sp) in img.row_mut(y).as_chunks_mut::<4>().0.iter_mut().zip(s.as_chunks::<4>().0.iter()) {
            let a = px[3] as i32;
            for c in 0..3 {
                let v = px[c] as i32 + (((px[c] as i32 - sp[c] as i32) * k) >> 8);
                px[c] = v.clamp(0, a) as u8;
            }
        }
    }
}

/// Multiply the whole buffer by `opacity` (0..1).
pub fn apply_opacity(img: &mut RgbaPremul, opacity: f32) {
    let q = crate::blend::opacity_q8(opacity);
    if q >= 256 {
        return;
    }
    for y in 0..img.h {
        for px in img.row_mut(y).as_chunks_mut::<4>().0.iter_mut() {
            let p = scale_px(u32::from_le_bytes([px[0], px[1], px[2], px[3]]), q);
            px.copy_from_slice(&p.to_le_bytes());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn one(p: [u8; 4]) -> RgbaPremul {
        let mut img = RgbaPremul::new(1, 1);
        img.row_mut(0).copy_from_slice(&p);
        img
    }

    #[test]
    fn css_matrices_are_identity_at_their_neutral_values() {
        for m in [contrast_matrix(1.0), saturate_matrix(1.0), brightness_matrix(1.0), grayscale_matrix(0.0), sepia_matrix(0.0), invert_matrix(0.0), hue_rotate_matrix(0.0)] {
            let mut img = one([10, 128, 250, 255]);
            color_matrix(&mut img, &m);
            assert_eq!(img.row(0), &[10, 128, 250, 255]);
        }
    }

    #[test]
    fn matrix_works_on_straight_colour() {
        let mut img = one([100, 50, 0, 128]);
        color_matrix(&mut img, &grayscale_matrix(1.0));
        // straight (199, 100, 0) -> luma ~114 -> premultiplied ~57.
        let p = img.row(0);
        assert!(p[0] == p[1] && p[1] == p[2] && p[0].abs_diff(57) <= 1 && p[3] == 128, "{p:?}");
        let mut img = one([100, 50, 0, 128]);
        let mut m = IDENTITY_MATRIX;
        m[18] = 0.5;
        color_matrix(&mut img, &m);
        assert_eq!(img.row(0)[3], 64);
        assert_eq!(concat_matrices(&contrast_matrix(2.0), &IDENTITY_MATRIX), contrast_matrix(2.0));
    }

    #[test]
    fn levels_and_curves() {
        let l = levels_lut(0.2, 0.8, 1.0, 0.0, 1.0);
        assert_eq!((l[0], l[51], l[128], l[204], l[255]), (0, 0, 128, 255, 255));
        let c = curve_lut(&[(0.0, 0.0), (0.5, 0.75), (1.0, 1.0)]);
        assert_eq!((c[0], c[255]), (0, 255));
        assert!(c[128].abs_diff(191) <= 1);
        assert!(c.windows(2).all(|w| w[0] <= w[1]));
        assert_eq!(curve_lut(&[]), std::array::from_fn(|i| i as u8));
    }

    #[test]
    fn cube_identity_and_errors() {
        let mut txt = String::from("TITLE \"id\"\n# c\nLUT_3D_SIZE 2\n");
        for b in 0..2 {
            for g in 0..2 {
                for r in 0..2 {
                    txt += &format!("{r} {g} {b}\n");
                }
            }
        }
        let lut = Lut3d::parse_cube(&txt).unwrap();
        let mut img = one([10, 128, 250, 255]);
        apply_lut3d(&mut img, &lut, 1.0);
        assert_eq!(img.row(0), &[10, 128, 250, 255]);
        let s = lut.sample([0.25, 0.5, 1.0]);
        assert!((s[0] - 0.25).abs() < 1e-6 && (s[2] - 1.0).abs() < 1e-6);
        assert!(Lut3d::parse_cube("LUT_3D_SIZE 2\n0 0 0\n").is_err());
        assert!(Lut3d::parse_cube("LUT_3D_SIZE 2\n0 0 x\n").is_err());
        assert!(Lut3d::parse_cube("").is_err());
        assert!(matches!(Lut3d::parse_cube("LUT_1D_SIZE 4\n"), Err(Error::Unsupported(_))));
    }

    #[test]
    fn vignette_darkens_corners_only_and_grain_is_deterministic() {
        let mut img = RgbaPremul::new(40, 40);
        img.data.iter_mut().for_each(|b| *b = 200);
        let mut v = img.clone();
        for y in 0..40 {
            for p in v.row_mut(y).as_chunks_mut::<4>().0.iter_mut() {
                p[3] = 255;
            }
        }
        let base = v.clone();
        vignette(&mut v, 1.0, 0.5, 0.5);
        assert_eq!(&v.row(20)[80..84], &base.row(20)[80..84]);
        assert!(v.row(0)[0] < 30);
        let (mut a, mut b) = (base.clone(), base.clone());
        grain(&mut a, 0.2, 7);
        grain(&mut b, 0.2, 7);
        assert_eq!(a.data, b.data);
        grain(&mut b, 0.2, 8);
        assert_ne!(a.data, b.data);
    }

    #[test]
    fn drop_shadow_appears_under_and_beside() {
        let mut img = RgbaPremul::new(20, 20);
        for y in 5..10 {
            for x in 5..10 {
                img.row_mut(y)[x * 4..x * 4 + 4].copy_from_slice(&[255, 255, 255, 255]);
            }
        }
        drop_shadow(&mut img, 4.0, 4.0, 0.0, [0.0, 0.0, 0.0, 0.5]);
        assert_eq!(&img.row(7)[28..32], &[255, 255, 255, 255]);
        assert_eq!(&img.row(12)[48..52], &[0, 0, 0, 128]);
        assert_eq!(&img.row(2)[8..12], &[0, 0, 0, 0]);
    }
}
