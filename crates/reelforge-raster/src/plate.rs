//! Plates: a source fitted into a content box (object-fit / object-position), cropped
//! to what can ever be visible and area-scaled once (fast_image_resize, box filter) to
//! the largest device scale it is drawn at.

use crate::{Affine, Plate, PlateRequest, RgbaPremul};
use fast_image_resize::images::{Image, ImageRef};
use fast_image_resize::{FilterType, PixelType, ResizeAlg, ResizeOptions, Resizer};
use reelforge_spec::builtin::Fit;
use reelforge_spec::{Error, Result};

pub(crate) fn prepare_plate(src: &RgbaPremul, req: &PlateRequest) -> Result<Plate> {
    let bad = |msg: &str| Error::Internal(format!("prepare_plate: {msg}"));
    let (cw, ch) = (req.content.0 as f64, req.content.1 as f64);
    if !(cw.is_finite() && ch.is_finite() && cw > 0.0 && ch > 0.0) {
        return Err(bad("content box must be positive"));
    }
    let mds = req.max_device_scale as f64;
    if !(mds.is_finite() && mds > 0.0) {
        return Err(bad("max_device_scale must be positive"));
    }
    if src.w == 0 || src.h == 0 {
        return Ok(empty());
    }
    let (sw, sh) = (src.w as f64, src.h as f64);
    // Source pixel -> content pixel scale.
    let (kx, ky) = match req.fit {
        Fit::Cover => {
            let k = (cw / sw).max(ch / sh);
            (k, k)
        }
        Fit::Contain => {
            let k = (cw / sw).min(ch / sh);
            (k, k)
        }
        Fit::Fill => (cw / sw, ch / sh),
        Fit::None => (1.0, 1.0),
    };
    let pos = |p: f32| if p.is_finite() { p as f64 / 100.0 } else { 0.5 };
    let ox = (cw - sw * kx) * pos(req.object_position[0]);
    let oy = (ch - sh * ky) * pos(req.object_position[1]);
    // Visible part of the content box (object-fit clips to the box).
    let (mut vx0, mut vy0, mut vx1, mut vy1) = (0.0f64, 0.0f64, cw, ch);
    if let Some(v) = req.visible {
        let (x, y, w, h) = (v.x as f64, v.y as f64, v.w as f64, v.h as f64);
        if [x, y, w, h].iter().all(|f| f.is_finite()) {
            vx0 = vx0.max(x);
            vy0 = vy0.max(y);
            vx1 = vx1.min(x + w);
            vy1 = vy1.min(y + h);
        }
    }
    // The matching source rectangle, widened to whole pixels.
    let sx0 = ((vx0 - ox) / kx).floor().clamp(0.0, sw);
    let sy0 = ((vy0 - oy) / ky).floor().clamp(0.0, sh);
    let sx1 = ((vx1 - ox) / kx).ceil().clamp(0.0, sw);
    let sy1 = ((vy1 - oy) / ky).ceil().clamp(0.0, sh);
    if sx1 <= sx0 || sy1 <= sy0 {
        return Ok(empty());
    }
    let (crop_w, crop_h) = (sx1 - sx0, sy1 - sy0);
    // Never upscale here: the warp interpolates; shrink only to the device size.
    let pw = (crop_w * (kx * mds).min(1.0)).round().clamp(1.0, crop_w) as u32;
    let ph = (crop_h * (ky * mds).min(1.0)).round().clamp(1.0, crop_h) as u32;
    let image = if pw == crop_w as u32 && ph == crop_h as u32 {
        crop(src, sx0 as u32, sy0 as u32, pw, ph)
    } else {
        resize(src, (sx0, sy0, crop_w, crop_h), pw, ph)?
    };
    let to_content = Affine::scale(crop_w * kx / pw as f64, crop_h * ky / ph as f64)
        .then(&Affine::translate(ox + sx0 * kx, oy + sy0 * ky));
    Ok(Plate { image, to_content })
}

fn empty() -> Plate {
    Plate { image: RgbaPremul::new(0, 0), to_content: Affine::IDENTITY }
}

fn crop(src: &RgbaPremul, x: u32, y: u32, w: u32, h: u32) -> RgbaPremul {
    let mut out = RgbaPremul::new(w, h);
    let (a, n) = (x as usize * 4, w as usize * 4);
    for r in 0..h {
        out.row_mut(r).copy_from_slice(&src.row(y + r)[a..a + n]);
    }
    out
}

/// Area-resample a crop of `src`. The strided buffer is read as a tight image
/// `stride / 4` pixels wide (padding is zero and outside the crop).
pub(crate) fn resize(src: &RgbaPremul, crop: (f64, f64, f64, f64), w: u32, h: u32) -> Result<RgbaPremul> {
    let err = |e: &dyn std::fmt::Display| Error::Internal(format!("resize: {e}"));
    let view = ImageRef::new((src.stride / 4) as u32, src.h, &src.data, PixelType::U8x4).map_err(|e| err(&e))?;
    let mut out = Image::new(w, h, PixelType::U8x4);
    let opts = ResizeOptions::new()
        .resize_alg(ResizeAlg::Convolution(FilterType::Box))
        .crop(crop.0, crop.1, crop.2, crop.3)
        .use_alpha(false);
    Resizer::new().resize(&view, &mut out, &opts).map_err(|e| err(&e))?;
    let mut img = RgbaPremul::new(w, h);
    let n = w as usize * 4;
    for (r, chunk) in out.buffer().chunks_exact(n).enumerate() {
        img.row_mut(r as u32).copy_from_slice(chunk);
    }
    Ok(img)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{RectF, Sampling};
    use reelforge_spec::BlendMode;

    fn flat(w: u32, h: u32, v: u8) -> RgbaPremul {
        let mut img = RgbaPremul::new(w, h);
        for y in 0..h {
            for p in img.row_mut(y).as_chunks_mut::<4>().0.iter_mut() {
                p.copy_from_slice(&[v, v, v, 255]);
            }
        }
        img
    }

    fn req(fit: Fit, content: (f32, f32), mds: f32) -> PlateRequest {
        PlateRequest { content, fit, object_position: [50.0, 50.0], max_device_scale: mds, visible: None }
    }

    #[test]
    fn cover_plate_fills_the_box_at_every_ken_burns_scale() {
        let src = flat(400, 300, 200);
        let plate = prepare_plate(&src, &req(Fit::Cover, (108.0, 192.0), 1.08)).unwrap();
        for s in [1.0, 1.04, 1.08] {
            let mut f = RgbaPremul::new(108, 192);
            let m = plate.to_content.then(&Affine::translate(-54.0, -96.0)).then(&Affine::scale(s, s)).then(&Affine::translate(54.0, 96.0));
            crate::warp::draw_image(&mut f, &plate.image, &m, 1.0, BlendMode::Normal, Sampling::Bilinear, None);
            let bad = (0..192u32).flat_map(|y| (0..108u32).map(move |x| (x, y))).find(|&(x, y)| f.row(y)[x as usize * 4..x as usize * 4 + 4] != [200, 200, 200, 255]);
            assert!(bad.is_none(), "gap at scale {s}: {bad:?} {:?} plate {}x{} {:?}", bad.map(|(x, y)| &f.row(y)[x as usize * 4..x as usize * 4 + 4]), plate.image.w, plate.image.h, plate.to_content);
        }
    }

    #[test]
    fn plate_resolution_follows_max_device_scale_and_never_upscales() {
        let src = flat(4000, 3000, 9);
        let p = prepare_plate(&src, &req(Fit::Contain, (1080.0, 1920.0), 1.08)).unwrap();
        // contain: 4000 -> 1080 wide, times 1.08.
        assert_eq!(p.image.w, 1166);
        let (x, y) = p.to_content.apply(p.image.w as f64, p.image.h as f64);
        assert!((x - 1080.0).abs() < 1e-6 && (y - (1920.0 + 810.0) / 2.0).abs() < 1e-6, "{x} {y}");
        let small = flat(10, 10, 9);
        let p = prepare_plate(&small, &req(Fit::Cover, (1080.0, 1080.0), 2.0)).unwrap();
        assert_eq!((p.image.w, p.image.h), (10, 10));
        assert!((p.to_content.0[0] - 108.0).abs() < 1e-9);
    }

    #[test]
    fn cover_crops_to_the_visible_window() {
        let src = flat(200, 100, 50);
        let mut r = req(Fit::Cover, (100.0, 100.0), 1.0);
        // Wide source in a square box: 50 source px are cut on each side.
        let p = prepare_plate(&src, &r).unwrap();
        assert_eq!((p.image.w, p.image.h), (100, 100));
        assert!((p.to_content.0[4]).abs() < 1e-9);
        r.visible = Some(RectF { x: 0.0, y: 0.0, w: 50.0, h: 100.0 });
        assert_eq!(prepare_plate(&src, &r).unwrap().image.w, 50);
        r.object_position = [0.0, 50.0];
        r.visible = None;
        let p = prepare_plate(&src, &r).unwrap();
        assert_eq!(p.to_content.apply(0.0, 0.0), (0.0, 0.0));
    }

    #[test]
    fn bad_requests_are_errors_and_empty_sources_are_empty() {
        let src = flat(4, 4, 1);
        assert!(prepare_plate(&src, &req(Fit::Cover, (0.0, 10.0), 1.0)).is_err());
        assert!(prepare_plate(&src, &req(Fit::Cover, (10.0, 10.0), f32::NAN)).is_err());
        let e = prepare_plate(&RgbaPremul::new(0, 0), &req(Fit::Cover, (10.0, 10.0), 1.0)).unwrap();
        assert_eq!(e.image.w, 0);
    }
}
