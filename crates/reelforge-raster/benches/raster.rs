//! Hot paths at 1080x1920 (one core). `cargo bench -p reelforge-raster`.

use criterion::{Criterion, criterion_group, criterion_main};
use reelforge_raster::*;
use reelforge_spec::builtin::Fit;
use reelforge_spec::{BlendMode, ColorTags};
use std::hint::black_box;

const W: u32 = 1080;
const H: u32 = 1920;

/// A deterministic opaque "photo" with detail everywhere.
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

fn ken_burns_plate(src: &RgbaPremul) -> Plate {
    let req = PlateRequest { content: (W as f32, H as f32), fit: Fit::Cover, object_position: [50.0, 50.0], max_device_scale: 1.08, visible: None };
    prepare_plate(src, &req).unwrap()
}

fn bench(c: &mut Criterion) {
    let big = photo(3024, 4032);
    let plate = ken_burns_plate(&big);
    let mut frame = RgbaPremul::new(W, H);
    // Mid Ken Burns: scale 1.04 about the centre.
    let (cx, cy) = (W as f64 / 2.0, H as f64 / 2.0);
    let about = |m: Affine| Affine::translate(-cx, -cy).then(&m).then(&Affine::translate(cx, cy));
    let kb = plate.to_content.then(&about(Affine::scale(1.04, 1.04)));
    c.bench_function("draw_image bilinear ken-burns", |b| {
        b.iter(|| draw_image(&mut frame, black_box(&plate.image), &kb, 1.0, BlendMode::Normal, Sampling::Bilinear, None))
    });
    c.bench_function("draw_image bilinear crossfade 0.5", |b| {
        b.iter(|| draw_image(&mut frame, black_box(&plate.image), &kb, 0.5, BlendMode::Normal, Sampling::Bilinear, None))
    });
    let rot = kb.then(&about(Affine::rotate(3.0)));
    c.bench_function("draw_image bilinear rotated", |b| {
        b.iter(|| draw_image(&mut frame, black_box(&plate.image), &rot, 1.0, BlendMode::Normal, Sampling::Bilinear, None))
    });
    c.bench_function("draw_image bicubic ken-burns", |b| {
        b.iter(|| draw_image(&mut frame, black_box(&plate.image), &kb, 1.0, BlendMode::Normal, Sampling::Bicubic, None))
    });

    let layer = photo(W, H);
    c.bench_function("composite normal opaque", |b| b.iter(|| composite(&mut frame, black_box(&layer), 0, 0, 1.0, BlendMode::Normal)));
    c.bench_function("composite normal 0.5", |b| b.iter(|| composite(&mut frame, black_box(&layer), 0, 0, 0.5, BlendMode::Normal)));
    c.bench_function("composite multiply", |b| b.iter(|| composite(&mut frame, black_box(&layer), 0, 0, 1.0, BlendMode::Multiply)));

    let mut i420 = PlaneI420::new(W, H);
    let tags = ColorTags::default();
    c.bench_function("to_i420 bt709 limited", |b| b.iter(|| to_i420(black_box(&frame), &mut i420, &tags)));

    let scrim = PaintSample::Linear { from: (0.0, 1200.0), to: (0.0, 1920.0), stops: vec![(0.0, [0.0, 0.0, 0.0, 0.0]), (1.0, [0.0, 0.0, 0.0, 0.8])] };
    let full = ShapeSample::Rect { rect: RectF { x: 0.0, y: 0.0, w: W as f32, h: H as f32 }, radius: 0.0 };
    c.bench_function("fill linear gradient full frame", |b| {
        b.iter(|| fill(&mut frame, &full, &scrim, &Affine::IDENTITY, 1.0, BlendMode::Normal))
    });

    let mut g = c.benchmark_group("slow");
    g.sample_size(10);
    for sigma in [1.5f32, 28.0] {
        g.bench_function(format!("gaussian_blur sigma {sigma}"), |b| {
            b.iter_batched_ref(|| layer.clone(), |img| gaussian_blur(img, sigma), criterion::BatchSize::LargeInput)
        });
    }
    let m = effects::concat_matrices(&effects::contrast_matrix(1.1), &effects::saturate_matrix(1.2));
    g.bench_function("color_matrix", |b| b.iter_batched_ref(|| layer.clone(), |img| color_matrix(img, &m), criterion::BatchSize::LargeInput));
    g.bench_function("prepare_plate 12MP to 1080x1920x1.08", |b| b.iter(|| ken_burns_plate(black_box(&big))));
    g.finish();
}

criterion_group!(benches, bench);
criterion_main!(benches);
