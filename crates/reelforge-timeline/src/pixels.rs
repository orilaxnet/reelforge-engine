//! Small scalar pixel loops the timeline needs on full-canvas group buffers
//! (transitions, mattes, clears). Everything here is premultiplied RGBA8 in buffers
//! of equal size; the heavy kernels (warps, blurs, blend modes) live in
//! reelforge-raster.

use reelforge_raster::RgbaPremul;
use reelforge_spec::{Color, MatteMode};

/// Straight 0..1 colour -> premultiplied bytes.
pub(crate) fn premul(c: Color) -> [u8; 4] {
    let a = c[3].clamp(0.0, 1.0);
    let q = |v: f32| (v.clamp(0.0, 1.0) * a * 255.0 + 0.5) as u8;
    [q(c[0]), q(c[1]), q(c[2]), (a * 255.0 + 0.5) as u8]
}

/// `x * a / 255`, rounded.
#[inline]
fn mul8(x: u32, a: u32) -> u32 {
    let t = x * a + 128;
    (t + (t >> 8)) >> 8
}

pub(crate) fn fill(img: &mut RgbaPremul, c: [u8; 4]) {
    for y in 0..img.h {
        for px in img.row_mut(y).as_chunks_mut::<4>().0 {
            px.copy_from_slice(&c);
        }
    }
}

/// `dst = src * k + dst * (1 - src.a * k)` with `src` shifted by `(dx, dy)` and an
/// optional per-pixel coverage multiplier.
pub(crate) fn over(dst: &mut RgbaPremul, src: &RgbaPremul, dx: i32, dy: i32, opacity: f32, cov: Option<&dyn Fn(u32, u32) -> f32>) {
    let k = (opacity.clamp(0.0, 1.0) * 255.0 + 0.5) as u32;
    if k == 0 {
        return;
    }
    let (w, h) = (dst.w as i32, dst.h as i32);
    let y0 = dy.max(0);
    let y1 = (src.h as i32 + dy).min(h);
    let x0 = dx.max(0);
    let x1 = (src.w as i32 + dx).min(w);
    if x0 >= x1 || y0 >= y1 {
        return;
    }
    for y in y0..y1 {
        let s = src.row((y - dy) as u32);
        let d = dst.row_mut(y as u32);
        for x in x0..x1 {
            let si = ((x - dx) * 4) as usize;
            let di = (x * 4) as usize;
            let kk = match cov {
                Some(f) => mul8(k, (f(x as u32, y as u32).clamp(0.0, 1.0) * 255.0 + 0.5) as u32),
                None => k,
            };
            if kk == 0 || s[si + 3] == 0 {
                continue;
            }
            let sa = mul8(s[si + 3] as u32, kk);
            let inv = 255 - sa;
            for c in 0..4 {
                let sc = mul8(s[si + c] as u32, kk);
                d[di + c] = (sc + mul8(d[di + c] as u32, inv)).min(255) as u8;
            }
        }
    }
}

/// `img = img * (1 - k) + c * k` for every pixel.
pub(crate) fn mix_towards(img: &mut RgbaPremul, c: [u8; 4], k: f32) {
    let k = (k.clamp(0.0, 1.0) * 255.0 + 0.5) as u32;
    for y in 0..img.h {
        for px in img.row_mut(y).as_chunks_mut::<4>().0 {
            for i in 0..4 {
                px[i] = (mul8(px[i] as u32, 255 - k) + mul8(c[i] as u32, k)) as u8;
            }
        }
    }
}

/// Multiply every channel by `k`.
pub(crate) fn scale(img: &mut RgbaPremul, k: f32) {
    let k = (k.clamp(0.0, 1.0) * 255.0 + 0.5) as u32;
    if k == 255 {
        return;
    }
    for y in 0..img.h {
        for v in img.row_mut(y) {
            *v = mul8(*v as u32, k) as u8;
        }
    }
}

/// Move the contents by `(dx, dy)`; uncovered pixels become transparent.
pub(crate) fn shift(img: &mut RgbaPremul, dx: i32, dy: i32) {
    if dx == 0 && dy == 0 {
        return;
    }
    let src = img.clone();
    fill(img, [0; 4]);
    over(img, &src, dx, dy, 1.0, None);
}

/// Multiply `img` by the matte's alpha or luma (optionally inverted).
pub(crate) fn apply_matte(img: &mut RgbaPremul, matte: &RgbaPremul, mode: MatteMode) {
    for y in 0..img.h.min(matte.h) {
        let m = matte.row(y);
        let d = img.row_mut(y);
        for (px, mp) in d.as_chunks_mut::<4>().0.iter_mut().zip(m.as_chunks::<4>().0) {
            let v = match mode {
                MatteMode::Alpha | MatteMode::AlphaInverted => mp[3] as u32,
                // Rec. 709 luma of the premultiplied matte (transparent = black).
                MatteMode::Luma | MatteMode::LumaInverted => (mp[0] as u32 * 54 + mp[1] as u32 * 183 + mp[2] as u32 * 19 + 128) >> 8,
            };
            let v = if matches!(mode, MatteMode::AlphaInverted | MatteMode::LumaInverted) { 255 - v } else { v };
            for c in px.iter_mut() {
                *c = mul8(*c as u32, v) as u8;
            }
        }
    }
}

/// Composite onto opaque black (`a = 255` everywhere): what an encoder needs.
pub(crate) fn flatten_black(img: &mut RgbaPremul) {
    for y in 0..img.h {
        for px in img.row_mut(y).as_chunks_mut::<4>().0 {
            px[3] = 255;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn solid(w: u32, h: u32, c: [u8; 4]) -> RgbaPremul {
        let mut i = RgbaPremul::new(w, h);
        fill(&mut i, c);
        i
    }

    #[test]
    fn over_blends_premultiplied_with_opacity_and_offset() {
        let mut d = solid(4, 4, [0, 0, 255, 255]);
        let s = solid(2, 2, [255, 0, 0, 255]);
        over(&mut d, &s, 1, 1, 0.5, None);
        assert_eq!(&d.row(1)[4..8], &[128, 0, 127, 255]);
        assert_eq!(&d.row(0)[4..8], &[0, 0, 255, 255]);
        assert_eq!(&d.row(3)[12..16], &[0, 0, 255, 255]);
        // Fully off-canvas does nothing.
        over(&mut d, &s, 10, 0, 1.0, None);
    }

    #[test]
    fn premul_and_matte() {
        assert_eq!(premul([1.0, 0.5, 0.0, 0.5]), [128, 64, 0, 128]);
        let mut img = solid(2, 1, [200, 100, 50, 255]);
        let mut m = RgbaPremul::new(2, 1);
        m.row_mut(0)[4..8].copy_from_slice(&[255, 255, 255, 255]);
        apply_matte(&mut img, &m, MatteMode::Alpha);
        assert_eq!(img.row(0), &[0, 0, 0, 0, 200, 100, 50, 255]);
        let mut img = solid(2, 1, [200, 100, 50, 255]);
        apply_matte(&mut img, &m, MatteMode::LumaInverted);
        assert_eq!(img.row(0), &[200, 100, 50, 255, 0, 0, 0, 0]);
    }
}
