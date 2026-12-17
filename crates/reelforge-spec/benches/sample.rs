//! Keyframe sampling: the per-property cost every layer pays every frame.

use criterion::{criterion_group, criterion_main, Criterion};
use reelforge_spec::{Anim, Ease, Keyframe, Keyframes};
use std::hint::black_box;

fn keys<T: Clone>(vals: &[T], ease: Ease, ctrl: Option<T>) -> Anim<T> {
    Anim::Keyed(Keyframes {
        keys: vals
            .iter()
            .enumerate()
            .map(|(i, v)| Keyframe { t: i as f64, v: v.clone(), ease, out_ctrl: ctrl.clone(), in_ctrl: None })
            .collect(),
    })
}

fn bench(c: &mut Criterion) {
    let lin = keys(&[[1.0f32, 1.0], [1.08, 1.08], [1.0, 1.0], [1.08, 1.08]], Ease::Linear, None);
    let bez = keys(&[0.0f32, 1.0, 0.0, 1.0], Ease::CubicBezier([0.4, 0.0, 0.2, 1.0]), None);
    let spring = keys(&[0.0f32, 1.0], Ease::Spring { stiffness: 170.0, damping: 12.0, mass: 1.0 }, None);
    let path = keys(&[[0.0f32, 0.0], [500.0, 900.0]], Ease::OutCubic, Some([400.0, 0.0]));
    c.bench_function("sample vec2 linear", |b| b.iter(|| lin.sample(black_box(1.37))));
    c.bench_function("sample f32 cubic-bezier", |b| b.iter(|| bez.sample(black_box(1.37))));
    c.bench_function("sample f32 spring", |b| b.iter(|| spring.sample(black_box(0.37))));
    c.bench_function("sample vec2 motion path", |b| b.iter(|| path.sample(black_box(0.37))));
}

criterion_group!(benches, bench);
criterion_main!(benches);
