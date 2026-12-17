//! Quick timing of the hot paths at 1080x1920: best of N runs (robust on a busy
//! machine). `cargo run --release -p reelforge-raster --example hot [filter]`.

use reelforge_raster::*;
use reelforge_spec::builtin::Fit;
use reelforge_spec::{BlendMode, ColorTags};
use std::hint::black_box;
use std::time::Instant;

const W: u32 = 1080;
const H: u32 = 1920;

fn photo(w: u32, h: u32) -> RgbaPremul {
    let mut img = RgbaPremul::new(w, h);
    for y in 0..h {
        for (x, p) in img.row_mut(y).as_chunks_mut::<4>().0.iter_mut().enumerate() {
            let x = x as u32;
            p.copy_from_slice(&[(x * 7 + y) as u8, (x ^ y) as u8, (y * 3) as u8, 255]);
        }
    }
    img
}

/// The M0 prototype's warp (git 851658a), RGB, for a same-machine comparison.
mod m0 {
    pub struct Plate { pub w: usize, pub h: usize, pub data: Vec<u8>, pub x0: f32, pub y0: f32, pub kx: f32, pub ky: f32 }
    pub fn warp(dst: &mut [u8], dw: usize, dh: usize, plate: &Plate, s: f32, origin: (f32, f32)) {
        let (pw, ph) = (plate.w as f32, plate.h as f32);
        let ax = plate.kx / s;
        let bx = (origin.0 - origin.0 / s + 0.5 / s - plate.x0) * plate.kx - 0.5;
        let xs = ((-0.5 - bx) / ax).ceil().max(0.0) as usize;
        let xe = (((pw - 0.5 - bx) / ax).floor() + 1.0).clamp(0.0, dw as f32) as usize;
        let taps: Vec<(u32, u32)> = (xs..xe)
            .map(|x| {
                let u = (bx + ax * x as f32).clamp(0.0, pw - 1.0);
                let i = (u as usize).min(plate.w - 2.min(plate.w));
                let f = ((u - i as f32) * 256.0).round() as u32;
                ((i * 3) as u32, f.min(256))
            })
            .collect();
        let lo = taps[0].0 as usize;
        let hi = (taps[taps.len() - 1].0 as usize + 6).min(plate.w * 3);
        let stride = plate.w * 3;
        let mut tmp = vec![0u16; hi - lo + 3];
        for y in 0..dh {
            let v = ((origin.1 + (y as f32 + 0.5 - origin.1) / s) - plate.y0) * plate.ky - 0.5;
            if v < -0.5 || v > ph - 0.5 {
                continue;
            }
            let v = v.clamp(0.0, ph - 1.0);
            let iy = v as usize;
            let iy1 = (iy + 1).min(plate.h - 1);
            let fy = ((v - iy as f32) * 256.0).round() as u16;
            let r0 = &plate.data[iy * stride + lo..iy * stride + hi];
            let r1 = &plate.data[iy1 * stride + lo..iy1 * stride + hi];
            for ((t, &p), &q) in tmp.iter_mut().zip(r0).zip(r1) {
                *t = (p as u16) * (256 - fy) + (q as u16) * fy;
            }
            let row = &mut dst[(y * dw + xs) * 3..(y * dw + xe) * 3];
            for (d, &(i, f)) in row.as_chunks_mut::<3>().0.iter_mut().zip(&taps) {
                let i = i as usize - lo;
                let s3 = &tmp[i..i + 6];
                for c in 0..3 {
                    d[c] = ((s3[c] as u32 * (256 - f) + s3[c + 3] as u32 * f + 32768) >> 16) as u8;
                }
            }
        }
    }
}

fn time(filter: &str, name: &str, n: usize, mut f: impl FnMut()) {
    if !name.contains(filter) {
        return;
    }
    let mut best = f64::INFINITY;
    for _ in 0..n {
        let t = Instant::now();
        f();
        best = best.min(t.elapsed().as_secs_f64() * 1e3);
    }
    println!("{name:<40} {best:8.3} ms");
}

fn main() {
    let filter = std::env::args().nth(1).unwrap_or_default();
    let big = photo(3024, 4032);
    let req = PlateRequest { content: (W as f32, H as f32), fit: Fit::Cover, object_position: [50.0, 50.0], max_device_scale: 1.08, visible: None };
    let plate = prepare_plate(&big, &req).unwrap();
    let (cx, cy) = (W as f64 / 2.0, H as f64 / 2.0);
    let about = |m: Affine| Affine::translate(-cx, -cy).then(&m).then(&Affine::translate(cx, cy));
    let kb = plate.to_content.then(&about(Affine::scale(1.04, 1.04)));
    let rot = kb.then(&about(Affine::rotate(3.0)));
    let mut frame = photo(W, H);
    let layer = photo(W, H);
    let f = &filter;
    let m0_plate = m0::Plate { w: plate.image.w as usize, h: plate.image.h as usize, data: vec![99; plate.image.w as usize * plate.image.h as usize * 3], x0: -43.0, y0: 0.0, kx: plate.image.w as f32 / 1166.0 * 1.08, ky: 1.08 };
    let mut m0_frame = vec![0u8; (W * H * 3) as usize];
    time(f, "M0 warp ken-burns (RGB, 851658a)", 30, || m0::warp(&mut m0_frame, W as usize, H as usize, black_box(&m0_plate), 1.04, (540.0, 960.0)));
    time(f, "baseline add-1 over 8 MB", 30, || frame.data.iter_mut().for_each(|b| *b = b.wrapping_add(1)));
    time(f, "baseline u32 swar over 2M px", 30, || {
        for p in frame.data.as_chunks_mut::<4>().0.iter_mut() {
            let v = u32::from_le_bytes([p[0], p[1], p[2], p[3]]);
            let v = ((((v & 0x00FF00FF) * 3) >> 2) & 0x00FF00FF) | ((((((v >> 8) & 0x00FF00FF) * 3) >> 2) & 0x00FF00FF) << 8);
            p.copy_from_slice(&v.to_le_bytes());
        }
    });
    time(f, "draw bilinear ken-burns", 30, || draw_image(&mut frame, black_box(&plate.image), &kb, 1.0, BlendMode::Normal, Sampling::Bilinear, None));
    time(f, "draw bilinear ken-burns opacity 0.5", 30, || draw_image(&mut frame, black_box(&plate.image), &kb, 0.5, BlendMode::Normal, Sampling::Bilinear, None));
    time(f, "draw bilinear rotated", 10, || draw_image(&mut frame, black_box(&plate.image), &rot, 1.0, BlendMode::Normal, Sampling::Bilinear, None));
    time(f, "draw bicubic ken-burns", 5, || draw_image(&mut frame, black_box(&plate.image), &kb, 1.0, BlendMode::Normal, Sampling::Bicubic, None));
    time(f, "composite normal opaque", 30, || composite(&mut frame, black_box(&layer), 0, 0, 1.0, BlendMode::Normal));
    time(f, "composite normal 0.5", 30, || composite(&mut frame, black_box(&layer), 0, 0, 0.5, BlendMode::Normal));
    time(f, "composite multiply", 5, || composite(&mut frame, black_box(&layer), 0, 0, 1.0, BlendMode::Multiply));
    let mut i420 = PlaneI420::new(W, H);
    let tags = ColorTags::default();
    time(f, "to_i420", 30, || to_i420(black_box(&frame), &mut i420, &tags));
    let scrim = PaintSample::Linear { from: (0.0, 1200.0), to: (0.0, 1920.0), stops: vec![(0.0, [0.0, 0.0, 0.0, 0.0]), (1.0, [0.0, 0.0, 0.0, 0.8])] };
    let full = ShapeSample::Rect { rect: RectF { x: 0.0, y: 0.0, w: W as f32, h: H as f32 }, radius: 0.0 };
    time(f, "fill linear gradient", 10, || fill(&mut frame, &full, &scrim, &Affine::IDENTITY, 1.0, BlendMode::Normal));
    for sigma in [1.5f32, 4.0, 28.0] {
        time(f, &format!("gaussian_blur {sigma}"), 3, || gaussian_blur(&mut frame, sigma));
    }
    let m = effects::concat_matrices(&effects::contrast_matrix(1.1), &effects::saturate_matrix(1.2));
    time(f, "color_matrix", 5, || color_matrix(&mut frame, &m));
    time(f, "prepare_plate 12MP", 3, || drop(prepare_plate(black_box(&big), &req).unwrap()));
}
