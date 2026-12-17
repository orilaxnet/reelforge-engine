//! A scalar stand-in for reelforge-raster: nearest-neighbour warps, rect fills,
//! normal blending only. Enough to check what the renderer does, not how well.
#![allow(dead_code)]

use reelforge_raster::{Affine, DecodeOptions, IRect, PaintSample, Plane, PlaneI420, Plate, PlateRequest, RgbaPremul, Sampling, ShapeSample};
use reelforge_spec::{BlendMode, ColorTags, Error, Result, Spec};
use reelforge_text::{TextPlate, TextState};
use reelforge_timeline::{Backend, Registry, Timeline};
use std::path::Path;
use std::sync::Arc;

pub struct Stub;

/// The colour a stub "decodes" from a file name: red.png, green.png, blue.png, white.png.
fn colour_of(path: &Path) -> [u8; 4] {
    match path.file_stem().and_then(|s| s.to_str()) {
        Some("red") => [255, 0, 0, 255],
        Some("green") => [0, 255, 0, 255],
        Some("blue") => [0, 0, 255, 255],
        _ => [255, 255, 255, 255],
    }
}

fn over_px(d: &mut [u8], s: [u8; 4], k: f32) {
    let sa = s[3] as f32 / 255.0 * k;
    for i in 0..4 {
        d[i] = (s[i] as f32 * k + d[i] as f32 * (1.0 - sa)).round().clamp(0.0, 255.0) as u8;
    }
}

fn inside(shape: &ShapeSample, x: f64, y: f64) -> bool {
    match shape {
        ShapeSample::Rect { rect: r, .. } | ShapeSample::Ellipse { rect: r } => {
            x >= r.x as f64 && y >= r.y as f64 && x < (r.x + r.w) as f64 && y < (r.y + r.h) as f64
        }
        ShapeSample::Path(_) | ShapeSample::Stroke { .. } => false,
    }
}

pub fn colour_bytes(c: [f32; 4]) -> [u8; 4] {
    let a = c[3];
    [(c[0] * a * 255.0).round() as u8, (c[1] * a * 255.0).round() as u8, (c[2] * a * 255.0).round() as u8, (a * 255.0).round() as u8]
}

impl Backend for Stub {
    fn decode_image(&self, path: &Path, _opts: &DecodeOptions) -> Result<RgbaPremul> {
        let mut img = RgbaPremul::new(4, 4);
        let c = colour_of(path);
        for y in 0..4 {
            for px in img.row_mut(y).as_chunks_mut::<4>().0 {
                px.copy_from_slice(&c);
            }
        }
        Ok(img)
    }
    fn prepare_plate(&self, src: &RgbaPremul, req: &PlateRequest) -> Result<Plate> {
        let (w, h) = req.content;
        Ok(Plate { image: src.clone(), to_content: Affine::scale(w as f64 / src.w as f64, h as f64 / src.h as f64) })
    }
    fn draw_image(&self, dst: &mut RgbaPremul, src: &RgbaPremul, m: &Affine, opacity: f32, _b: BlendMode, _s: Sampling, _c: Option<IRect>) {
        let Some(inv) = m.invert() else { return };
        for y in 0..dst.h {
            for x in 0..dst.w {
                let (sx, sy) = inv.apply(x as f64 + 0.5, y as f64 + 0.5);
                if sx < 0.0 || sy < 0.0 || sx >= src.w as f64 || sy >= src.h as f64 {
                    continue;
                }
                let s = &src.row(sy as u32)[sx as usize * 4..sx as usize * 4 + 4];
                let s = [s[0], s[1], s[2], s[3]];
                over_px(&mut dst.row_mut(y)[x as usize * 4..x as usize * 4 + 4], s, opacity);
            }
        }
    }
    fn composite(&self, dst: &mut RgbaPremul, src: &RgbaPremul, x: i32, y: i32, opacity: f32, b: BlendMode) {
        self.draw_image(dst, src, &Affine::translate(x as f64, y as f64), opacity, b, Sampling::Nearest, None)
    }
    fn fill(&self, dst: &mut RgbaPremul, shape: &ShapeSample, paint: &PaintSample, m: &Affine, opacity: f32, _b: BlendMode) {
        let PaintSample::Solid(c) = paint else { return };
        let Some(inv) = m.invert() else { return };
        let c = colour_bytes(*c);
        for y in 0..dst.h {
            for x in 0..dst.w {
                let (cx, cy) = inv.apply(x as f64 + 0.5, y as f64 + 0.5);
                if inside(shape, cx, cy) {
                    over_px(&mut dst.row_mut(y)[x as usize * 4..x as usize * 4 + 4], c, opacity);
                }
            }
        }
    }
    fn coverage(&self, w: u32, h: u32, shape: &ShapeSample, m: &Affine, _feather: f32) -> Plane {
        let mut p = Plane::new(w, h, 0);
        let Some(inv) = m.invert() else { return p };
        for y in 0..h {
            for x in 0..w {
                let (cx, cy) = inv.apply(x as f64 + 0.5, y as f64 + 0.5);
                if inside(shape, cx, cy) {
                    p.row_mut(y)[x as usize] = 255;
                }
            }
        }
        p
    }
    fn apply_mask(&self, img: &mut RgbaPremul, mask: &Plane) {
        for y in 0..img.h {
            let m: Vec<u8> = mask.row(y).to_vec();
            for (px, &k) in img.row_mut(y).as_chunks_mut::<4>().0.iter_mut().zip(&m) {
                for v in px.iter_mut() {
                    *v = (*v as u32 * k as u32 / 255) as u8;
                }
            }
        }
    }
    fn to_i420(&self, src: &RgbaPremul, dst: &mut PlaneI420, _color: &ColorTags) {
        for y in 0..src.h {
            let s = src.row(y).to_vec();
            for (x, px) in s.as_chunks::<4>().0.iter().enumerate() {
                dst.y.row_mut(y)[x] = ((px[0] as u32 + px[1] as u32 + px[2] as u32) / 3) as u8;
            }
        }
    }
    fn render_text(&self, _tl: &Timeline, _state: &TextState, _scale: f32) -> Result<TextPlate> {
        Err(Error::Unsupported("stub backend has no text".into()))
    }
}

pub fn timeline(json: &str) -> Result<Timeline> {
    let spec = Spec::from_json(json)?;
    Timeline::build(spec, Path::new("/nonexistent"), &Registry::builtin())
}

pub fn stub() -> Arc<dyn Backend> {
    Arc::new(Stub)
}

/// A spec with a `w` x `h` canvas at `fps`, the given duration, assets
/// red/green/blue/white and these root layers.
pub fn spec(w: u32, h: u32, fps: u32, duration: f64, layers: &str) -> String {
    format!(
        r#"{{"schema_version":"0.1","canvas":{{"w":{w},"h":{h},"fps":{fps}}},
            "assets":{{"red":"red.png","green":"green.png","blue":"blue.png","white":"white.png"}},
            "root":{{"duration":{duration},"layers":[{layers}]}}}}"#
    )
}

pub fn px(img: &RgbaPremul, x: u32, y: u32) -> [u8; 4] {
    let r = &img.row(y)[x as usize * 4..x as usize * 4 + 4];
    [r[0], r[1], r[2], r[3]]
}
