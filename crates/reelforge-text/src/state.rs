//! Sampling `TextParams` into a `TextState`, and its cache key.

use crate::{RunState, SizeRule, TextState};
use reelforge_raster::PaintSample;
use reelforge_spec::builtin::{TextParams, TextSize};
use reelforge_spec::{Anim, Color, GradientKind, Lerp, Paint};
use std::collections::BTreeMap;
use std::hash::{Hash, Hasher};

/// A static value needs no sampling; keyed ones go through `Anim::sample`.
fn sample<T: Lerp>(a: &Anim<T>, t: f64) -> T {
    match a {
        Anim::Static(v) => v.clone(),
        Anim::Keyed(_) => a.sample(t),
    }
}

/// `"wght"` -> `*b"wght"`; shorter tags are space-padded, longer or empty ones dropped.
fn tag(s: &str) -> Option<[u8; 4]> {
    let b = s.as_bytes();
    if b.is_empty() || b.len() > 4 || !s.is_ascii() {
        return None;
    }
    let mut t = [b' '; 4];
    t[..b.len()].copy_from_slice(b);
    Some(t)
}

pub(crate) fn paint_sample(p: &Paint, t: f64) -> PaintSample {
    match p {
        Paint::Solid(c) => PaintSample::Solid(sample(c, t)),
        Paint::Gradient(g) => {
            let from = sample(&g.from, t);
            let to = sample(&g.to, t);
            let stops: Vec<(f32, Color)> = g.stops.iter().map(|s| (s.at, sample(&s.color, t))).collect();
            let (dx, dy) = (to[0] - from[0], to[1] - from[1]);
            match g.kind {
                GradientKind::Linear => PaintSample::Linear { from: (from[0], from[1]), to: (to[0], to[1]), stops },
                GradientKind::Radial => {
                    PaintSample::Radial { centre: (from[0], from[1]), radius: dx.hypot(dy), stops }
                }
                GradientKind::Conic => {
                    PaintSample::Conic { centre: (from[0], from[1]), angle_deg: dy.atan2(dx).to_degrees(), stops }
                }
            }
        }
    }
}

pub(crate) fn from_params(p: &TextParams, t: f64) -> TextState {
    let runs = p
        .runs
        .iter()
        .map(|r| {
            let font = r.font.as_ref().unwrap_or(&p.font);
            // Axes and features merge: block values, overridden by the run's.
            let mut axes: BTreeMap<[u8; 4], f32> = BTreeMap::new();
            let mut features: BTreeMap<[u8; 4], u32> = BTreeMap::new();
            for f in std::iter::once(&p.font).chain(r.font.as_ref()) {
                for (k, v) in &f.axes {
                    if let Some(tg) = tag(k) {
                        axes.insert(tg, sample(v, t));
                    }
                }
                for (k, v) in &f.features {
                    if let Some(tg) = tag(k) {
                        features.insert(tg, *v);
                    }
                }
            }
            RunState {
                text: r.text.clone(),
                family: font.family.clone(),
                weight: sample(&font.weight, t),
                style: font.style,
                axes: axes.into_iter().collect(),
                features: features.into_iter().collect(),
                size_scale: r.size_scale.unwrap_or(1.0),
                fill: paint_sample(r.fill.as_ref().unwrap_or(&p.fill), t),
                opacity: r.opacity.as_ref().map_or(1.0, |o| sample(o, t)),
            }
        })
        .collect();
    TextState {
        runs,
        size: match &p.size {
            TextSize::Px(a) => SizeRule::Px(sample(a, t)),
            TextSize::FitWidth { max_w, min, max } => SizeRule::FitWidth { max_w: *max_w, min: *min, max: *max },
            TextSize::FitBox { w, h, min, max } => SizeRule::FitBox { w: *w, h: *h, min: *min, max: *max },
        },
        line_height: p.line_height,
        tracking: sample(&p.tracking, t),
        align: p.align,
        vertical_align: p.vertical_align,
        direction: p.direction,
        language: p.language.clone(),
        wrap_width: p.wrap_width,
        box_size: p.box_size.map(|b| (b[0], b[1])),
        min_height: p.min_height,
        max_lines: p.max_lines,
        ellipsis: p.ellipsis.clone(),
        stroke: p.stroke.as_ref().map(|s| (sample(&s.width, t), paint_sample(&s.paint, t), s.join)),
        shadows: p
            .shadows
            .iter()
            .map(|s| {
                let o = sample(&s.offset, t);
                (o[0], o[1], sample(&s.blur, t), sample(&s.color, t))
            })
            .collect(),
        background: p.background.as_ref().map(|b| (sample(&b.color, t), b.padding, b.radius)),
    }
}

/// Hashes floats by their bits, so equal states (by `PartialEq` on non-NaN values) hash
/// equally and any change of any field changes the key.
struct Key(std::collections::hash_map::DefaultHasher);

impl Key {
    fn f(&mut self, v: f32) {
        // -0.0 == 0.0 under PartialEq: hash them alike.
        let v = if v == 0.0 { 0.0 } else { v };
        self.0.write_u32(v.to_bits());
    }
    fn fs(&mut self, v: &[f32]) {
        self.0.write_usize(v.len());
        v.iter().for_each(|x| self.f(*x));
    }
    fn of<T: Hash>(&mut self, v: &T) {
        v.hash(&mut self.0);
    }
    fn opt_f(&mut self, v: Option<f32>) {
        self.of(&v.is_some());
        if let Some(v) = v {
            self.f(v);
        }
    }
    fn paint(&mut self, p: &PaintSample) {
        let stops = |k: &mut Key, s: &[(f32, Color)]| {
            k.0.write_usize(s.len());
            for (at, c) in s {
                k.f(*at);
                k.fs(c);
            }
        };
        match p {
            PaintSample::Solid(c) => {
                self.0.write_u8(0);
                self.fs(c);
            }
            PaintSample::Linear { from, to, stops: s } => {
                self.0.write_u8(1);
                self.fs(&[from.0, from.1, to.0, to.1]);
                stops(self, s);
            }
            PaintSample::Radial { centre, radius, stops: s } => {
                self.0.write_u8(2);
                self.fs(&[centre.0, centre.1, *radius]);
                stops(self, s);
            }
            PaintSample::Conic { centre, angle_deg, stops: s } => {
                self.0.write_u8(3);
                self.fs(&[centre.0, centre.1, *angle_deg]);
                stops(self, s);
            }
        }
    }
}

pub(crate) fn key(s: &TextState) -> u64 {
    let mut k = Key(Default::default());
    k.0.write_usize(s.runs.len());
    for r in &s.runs {
        k.of(&r.text);
        k.of(&r.family);
        k.f(r.weight);
        k.of(&r.style);
        k.0.write_usize(r.axes.len());
        for (tg, v) in &r.axes {
            k.of(tg);
            k.f(*v);
        }
        k.of(&r.features);
        k.f(r.size_scale);
        k.paint(&r.fill);
        k.f(r.opacity);
    }
    match s.size {
        SizeRule::Px(p) => {
            k.0.write_u8(0);
            k.f(p);
        }
        SizeRule::FitWidth { max_w, min, max } => {
            k.0.write_u8(1);
            k.fs(&[max_w, min, max]);
        }
        SizeRule::FitBox { w, h, min, max } => {
            k.0.write_u8(2);
            k.fs(&[w, h, min, max]);
        }
    }
    k.f(s.line_height);
    k.f(s.tracking);
    k.of(&s.align);
    k.of(&s.vertical_align);
    k.of(&s.direction);
    k.of(&s.language);
    k.opt_f(s.wrap_width);
    k.opt_f(s.box_size.map(|b| b.0));
    k.opt_f(s.box_size.map(|b| b.1));
    k.opt_f(s.min_height);
    k.of(&s.max_lines);
    k.of(&s.ellipsis);
    k.of(&s.stroke.is_some());
    if let Some((w, p, j)) = &s.stroke {
        k.f(*w);
        k.paint(p);
        k.of(&(*j as u8));
    }
    k.0.write_usize(s.shadows.len());
    for (x, y, b, c) in &s.shadows {
        k.fs(&[*x, *y, *b]);
        k.fs(c);
    }
    k.of(&s.background.is_some());
    if let Some((c, pad, r)) = &s.background {
        k.fs(c);
        k.fs(pad);
        k.f(*r);
    }
    k.0.finish()
}
