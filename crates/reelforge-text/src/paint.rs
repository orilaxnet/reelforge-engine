//! Painting a layout into a premultiplied plate: background box, blurred shadows, fill
//! (solid or gradient) and stroke, antialiased with tiny-skia.

use crate::font::{GlyphBitmap, GlyphKey};
use crate::layout::{Ctx, Layout, SYNTH_SKEW};
use ab_glyph_rasterizer::{Rasterizer, point};
use crate::{TextPlate, TextState};
use reelforge_raster::{PaintSample, RectF, RgbaPremul};
use reelforge_spec::{Color, Error, Result};
use std::sync::Arc;
use reelforge_spec::builtin::LineJoin;
use tiny_skia::{FillRule, Mask, Paint, Path, PathBuilder, PathSegment, Pixmap, Rect, Stroke, Transform};

/// Plates larger than this (either side, pixels) are refused rather than allocated.
const MAX_SIDE: f32 = 16384.0;
const MAX_AREA: f32 = 64.0 * 1024.0 * 1024.0;

/// Device-pixel bounds accumulator.
#[derive(Clone, Copy)]
struct Bounds {
    x0: f32,
    y0: f32,
    x1: f32,
    y1: f32,
}

impl Bounds {
    const EMPTY: Bounds = Bounds { x0: f32::INFINITY, y0: f32::INFINITY, x1: f32::NEG_INFINITY, y1: f32::NEG_INFINITY };
    fn add(&mut self, b: Bounds) {
        self.x0 = self.x0.min(b.x0);
        self.y0 = self.y0.min(b.y0);
        self.x1 = self.x1.max(b.x1);
        self.y1 = self.y1.max(b.y1);
    }
    fn of(r: Rect) -> Bounds {
        Bounds { x0: r.left(), y0: r.top(), x1: r.right(), y1: r.bottom() }
    }
    fn grow(self, d: f32) -> Bounds {
        Bounds { x0: self.x0 - d, y0: self.y0 - d, x1: self.x1 + d, y1: self.y1 + d }
    }
    fn shift(self, dx: f32, dy: f32) -> Bounds {
        Bounds { x0: self.x0 + dx, y0: self.y0 + dy, x1: self.x1 + dx, y1: self.y1 + dy }
    }
    fn is_empty(&self) -> bool {
        !(self.x1 > self.x0 && self.y1 > self.y0)
    }
}

fn u8c(v: f32) -> u8 {
    (v.clamp(0.0, 1.0) * 255.0 + 0.5) as u8
}

fn premul(c: Color, opacity: f32) -> [f32; 4] {
    let a = c[3].clamp(0.0, 1.0) * opacity.clamp(0.0, 1.0);
    [c[0].clamp(0.0, 1.0) * a, c[1].clamp(0.0, 1.0) * a, c[2].clamp(0.0, 1.0) * a, a]
}

/// Premultiplied colour of a gradient at parameter `t`, stops interpolated premultiplied.
fn stop_color(stops: &[(f32, Color)], t: f32, opacity: f32) -> [f32; 4] {
    let Some(first) = stops.first() else { return [0.0; 4] };
    if t <= first.0 {
        return premul(first.1, opacity);
    }
    for w in stops.windows(2) {
        let ((a, ca), (b, cb)) = (w[0], w[1]);
        if t <= b {
            let p = if b > a { (t - a) / (b - a) } else { 1.0 };
            let (pa, pb) = (premul(ca, opacity), premul(cb, opacity));
            return std::array::from_fn(|i| pa[i] + (pb[i] - pa[i]) * p);
        }
    }
    premul(stops[stops.len() - 1].1, opacity)
}

/// Premultiplied colour of `paint` at content point (x, y).
fn shade(paint: &PaintSample, stops: &[(f32, Color)], x: f32, y: f32, opacity: f32) -> [f32; 4] {
    let t = match paint {
        PaintSample::Solid(c) => return premul(*c, opacity),
        PaintSample::Linear { from, to, .. } => {
            let (dx, dy) = (to.0 - from.0, to.1 - from.1);
            let len2 = dx * dx + dy * dy;
            if len2 > 0.0 { ((x - from.0) * dx + (y - from.1) * dy) / len2 } else { 0.0 }
        }
        PaintSample::Radial { centre, radius, .. } => {
            if *radius > 0.0 { (x - centre.0).hypot(y - centre.1) / radius } else { 1.0 }
        }
        PaintSample::Conic { centre, angle_deg, .. } => {
            let a = (y - centre.1).atan2(x - centre.0).to_degrees() - angle_deg;
            a.rem_euclid(360.0) / 360.0
        }
    };
    stop_color(stops, t, opacity)
}

fn sorted_stops(paint: &PaintSample) -> Vec<(f32, Color)> {
    let mut s = match paint {
        PaintSample::Solid(_) => Vec::new(),
        PaintSample::Linear { stops, .. } | PaintSample::Radial { stops, .. } | PaintSample::Conic { stops, .. } => {
            stops.clone()
        }
    };
    s.sort_by(|a, b| a.0.total_cmp(&b.0));
    s
}

/// Src-over `paint` through `path` (device coordinates, before the plate offset).
fn fill_path(px: &mut Pixmap, path: &Path, paint: &PaintSample, opacity: f32, s: f32, off: (f32, f32)) {
    let to_plate = Transform::from_translate(-off.0, -off.1);
    if let PaintSample::Solid(c) = paint {
        let p = premul(*c, opacity);
        if p[3] <= 0.0 {
            return;
        }
        let mut sk = Paint::default();
        sk.set_color_rgba8(u8c(c[0]), u8c(c[1]), u8c(c[2]), u8c(c[3] * opacity.clamp(0.0, 1.0)));
        sk.anti_alias = true;
        px.fill_path(path, &sk, FillRule::Winding, to_plate, None);
        return;
    }
    let (w, h) = (px.width(), px.height());
    let Some(mut mask) = Mask::new(w, h) else { return };
    mask.fill_path(path, FillRule::Winding, true, to_plate);
    shade_mask(px, mask.data(), (0, 0, w as usize, h as usize), paint, opacity, s, off);
}

/// Src-over `paint` through 8-bit coverage `m` (plate-sized) inside `bb` = (x0, y0, x1, y1).
fn shade_mask(
    px: &mut Pixmap,
    m: &[u8],
    bb: (usize, usize, usize, usize),
    paint: &PaintSample,
    opacity: f32,
    s: f32,
    off: (f32, f32),
) {
    let w = px.width() as usize;
    let stops = sorted_stops(paint);
    let solid = match paint {
        PaintSample::Solid(c) => Some(premul(*c, opacity)),
        _ => None,
    };
    let data = px.data_mut();
    for y in bb.1..bb.3 {
        for x in bb.0..bb.2 {
            let cov = m[y * w + x];
            if cov == 0 {
                continue;
            }
            let c = solid.unwrap_or_else(|| {
                shade(paint, &stops, (x as f32 + 0.5 + off.0) / s, (y as f32 + 0.5 + off.1) / s, opacity)
            });
            let k = cov as f32 / 255.0;
            let d = &mut data[(y * w + x) * 4..][..4];
            let sa = c[3] * k;
            for i in 0..4 {
                d[i] = (c[i] * k * 255.0 + d[i] as f32 * (1.0 - sa) + 0.5) as u8;
            }
        }
    }
}

/// Bounds of `r` under x' = k x + kx y + x0, y' = k y + y0.
fn mapped_bounds(r: Rect, k: f32, kx: f32, x0: f32, y0: f32) -> Bounds {
    let mut b = Bounds::EMPTY;
    for (x, y) in [(r.left(), r.top()), (r.right(), r.top()), (r.left(), r.bottom()), (r.right(), r.bottom())] {
        let (px, py) = (k * x + kx * y + x0, k * y + y0);
        b.add(Bounds { x0: px, y0: py, x1: px, y1: py });
    }
    b
}

/// Rasterise a glyph outline (font units, y down) at scale `k`, skew `kx` and sub-pixel
/// phase (fx, fy); analytic area coverage, non-zero.
fn rasterize(path: &Path, k: f32, kx: f32, fx: f32, fy: f32) -> Option<GlyphBitmap> {
    let b = mapped_bounds(path.bounds(), k, kx, fx, fy);
    if b.is_empty() {
        return None;
    }
    let (left, top) = (b.x0.floor(), b.y0.floor());
    let (w, h) = ((b.x1.ceil() - left) as usize, (b.y1.ceil() - top) as usize);
    if w == 0 || h == 0 || w > MAX_SIDE as usize || h > MAX_SIDE as usize {
        return None;
    }
    let mut r = Rasterizer::new(w, h);
    let tp = |p: tiny_skia::Point| point(k * p.x + kx * p.y + fx - left, k * p.y + fy - top);
    let (mut start, mut cur) = (point(0.0, 0.0), point(0.0, 0.0));
    let close = |r: &mut Rasterizer, cur: ab_glyph_rasterizer::Point, start: ab_glyph_rasterizer::Point| {
        if cur.x != start.x || cur.y != start.y {
            r.draw_line(cur, start);
        }
    };
    for seg in path.segments() {
        match seg {
            PathSegment::MoveTo(p) => {
                close(&mut r, cur, start);
                start = tp(p);
                cur = start;
            }
            PathSegment::LineTo(p) => {
                let n = tp(p);
                r.draw_line(cur, n);
                cur = n;
            }
            PathSegment::QuadTo(p1, p) => {
                let n = tp(p);
                r.draw_quad(cur, tp(p1), n);
                cur = n;
            }
            PathSegment::CubicTo(p1, p2, p) => {
                let n = tp(p);
                r.draw_cubic(cur, tp(p1), tp(p2), n);
                cur = n;
            }
            PathSegment::Close => {
                close(&mut r, cur, start);
                cur = start;
            }
        }
    }
    close(&mut r, cur, start);
    let mut data = vec![0u8; w * h];
    r.for_each_pixel(|i, a| data[i] = (a * 255.0 + 0.5) as u8);
    Some(GlyphBitmap { left: left as i32, top: top as i32, w, h, data })
}

/// Box sizes approximating a gaussian with three passes (W. Jarosz / I. Kuckir).
fn box_radii(sigma: f32) -> [usize; 3] {
    let n = 3.0f32;
    let w_ideal = (12.0 * sigma * sigma / n + 1.0).sqrt();
    let mut wl = w_ideal.floor() as i64;
    if wl % 2 == 0 {
        wl -= 1;
    }
    let wl = wl.max(1);
    let wu = wl + 2;
    let wlf = wl as f32;
    let m = ((12.0 * sigma * sigma - n * wlf * wlf - 4.0 * n * wlf - 3.0 * n) / (-4.0 * wlf - 4.0)).round() as i64;
    std::array::from_fn(|i| (((if (i as i64) < m { wl } else { wu }) - 1) / 2) as usize)
}

/// One box pass along rows, zero outside.
fn box_h(src: &[f32], dst: &mut [f32], w: usize, r: usize) {
    let inv = 1.0 / (2 * r + 1) as f32;
    for (s, d) in src.chunks_exact(w).zip(dst.chunks_exact_mut(w)) {
        let mut sum: f32 = s[..r.min(w)].iter().sum();
        for i in 0..w {
            if i + r < w {
                sum += s[i + r];
            }
            d[i] = sum * inv;
            if i >= r {
                sum -= s[i - r];
            }
        }
    }
}

/// One box pass along columns with a running row of sums (sequential memory), zero outside.
fn box_v(src: &[f32], dst: &mut [f32], w: usize, h: usize, r: usize) {
    let inv = 1.0 / (2 * r + 1) as f32;
    let mut sum = vec![0.0f32; w];
    let row = |y: usize| &src[y * w..(y + 1) * w];
    for y in 0..r.min(h) {
        sum.iter_mut().zip(row(y)).for_each(|(a, b)| *a += b);
    }
    for y in 0..h {
        if y + r < h {
            sum.iter_mut().zip(row(y + r)).for_each(|(a, b)| *a += b);
        }
        dst[y * w..(y + 1) * w].iter_mut().zip(&sum).for_each(|(d, s)| *d = s * inv);
        if y >= r {
            sum.iter_mut().zip(row(y - r)).for_each(|(a, b)| *a -= b);
        }
    }
}

/// Gaussian blur of a coverage plane, sigma in pixels.
fn blur(a: &mut [f32], w: usize, h: usize, sigma: f32) {
    if sigma < 0.2 {
        return;
    }
    let mut tmp = vec![0.0; a.len()];
    for r in box_radii(sigma) {
        if r == 0 {
            continue;
        }
        box_h(a, &mut tmp, w, r);
        box_v(&tmp, a, w, h, r);
    }
}

/// The text coverage shifted by (sx, sy) and blurred with `sigma`, at 1/f resolution.
/// Large sigmas blur a box-downsampled copy (f = 2..8, keeping sigma >= 2 there) that
/// [`tint_shadow`] upsamples bilinearly: the result is smooth, so the loss is invisible
/// and the blur cost drops by f squared.
fn shadow_coverage(alpha: &[f32], w: usize, h: usize, sx: i64, sy: i64, sigma: f32) -> (Vec<f32>, usize) {
    let mut f = 1usize;
    while f < 8 && sigma / (2 * f) as f32 >= 2.0 {
        f *= 2;
    }
    let lw = w.div_ceil(f);
    let mut low = vec![0.0f32; lw * h.div_ceil(f)];
    let inv = 1.0 / (f * f) as f32;
    let x0 = (-sx).max(0) as usize;
    let x1 = (w as i64 - sx).clamp(0, w as i64) as usize;
    for y in 0..h {
        let ty = y as i64 + sy;
        if ty < 0 || ty >= h as i64 {
            continue;
        }
        let lrow = &mut low[(ty as usize / f) * lw..][..lw];
        for (x, &v) in alpha[y * w..(y + 1) * w].iter().enumerate().take(x1).skip(x0) {
            lrow[(x as i64 + sx) as usize / f] += v * inv;
        }
    }
    blur(&mut low, lw, h.div_ceil(f), sigma / f as f32);
    (low, f)
}

/// Src-over premultiplied `col` weighted by `k` (0..1).
#[inline]
fn over(d: &mut [u8; 4], col: [f32; 4], k: f32) {
    let inv = 1.0 - col[3] * k;
    for i in 0..4 {
        d[i] = (col[i] * k * 255.0 + d[i] as f32 * inv + 0.5) as u8;
    }
}

/// Composite a shadow plane (from [`shadow_coverage`]) tinted `col` into `plate`.
fn tint_shadow(plate: &mut [u8], w: usize, h: usize, low: &[f32], f: usize, col: [f32; 4]) {
    let px = plate.as_chunks_mut::<4>().0;
    if f == 1 {
        for (d, &k) in px.iter_mut().zip(low) {
            if k > 0.0 {
                over(d, col, k.min(1.0));
            }
        }
        return;
    }
    let (lw, lh) = (w.div_ceil(f), h.div_ceil(f));
    let fi = 1.0 / f as f32;
    // Horizontal sample positions are the same on every row.
    let xs: Vec<(usize, usize, f32)> = (0..w)
        .map(|x| {
            let fx = ((x as f32 + 0.5) * fi - 0.5).max(0.0);
            let x0 = (fx as usize).min(lw - 1);
            (x0, (x0 + 1).min(lw - 1), fx - x0 as f32)
        })
        .collect();
    for (y, row) in px.chunks_exact_mut(w).enumerate() {
        let fy = ((y as f32 + 0.5) * fi - 0.5).max(0.0);
        let y0 = (fy as usize).min(lh - 1);
        let ty = fy - y0 as f32;
        let (r0, r1) = (&low[y0 * lw..][..lw], &low[(y0 + 1).min(lh - 1) * lw..][..lw]);
        for (d, &(x0, x1, tx)) in row.iter_mut().zip(&xs) {
            let top = r0[x0] + (r0[x1] - r0[x0]) * tx;
            let bot = r1[x0] + (r1[x1] - r1[x0]) * tx;
            let k = top + (bot - top) * ty;
            if k > 1.0 / 512.0 {
                over(d, col, k.min(1.0));
            }
        }
    }
}

/// `ceil(sigma * 3)`: where a gaussian's tail drops below 1/255.
fn blur_extent(sigma: f32) -> f32 {
    (sigma * 3.0).ceil() + 1.0
}

fn rounded_rect(x: f32, y: f32, w: f32, h: f32, r: f32) -> Option<Path> {
    let r = r.max(0.0).min(w / 2.0).min(h / 2.0);
    if r <= 0.0 {
        return Some(PathBuilder::from_rect(Rect::from_xywh(x, y, w, h)?));
    }
    let k = r * 0.552_284_8;
    let (x1, y1) = (x + w, y + h);
    let mut pb = PathBuilder::new();
    pb.move_to(x + r, y);
    pb.line_to(x1 - r, y);
    pb.cubic_to(x1 - r + k, y, x1, y + r - k, x1, y + r);
    pb.line_to(x1, y1 - r);
    pb.cubic_to(x1, y1 - r + k, x1 - r + k, y1, x1 - r, y1);
    pb.line_to(x + r, y1);
    pb.cubic_to(x + r - k, y1, x, y1 - r + k, x, y1 - r);
    pb.line_to(x, y + r);
    pb.cubic_to(x, y + r - k, x + r - k, y, x + r, y);
    pb.close();
    pb.finish()
}

pub(crate) fn paint(ctx: &mut Ctx, lay: &Layout, st: &TextState, s: f32) -> Result<TextPlate> {
    struct G {
        outline: Arc<Path>,
        key: GlyphKey,
        k: f32,
        kx: f32,
        x: f32,
        y: f32,
        run: usize,
        skew: bool,
    }
    // Glyphs in device pixels (content * s), before the plate offset.
    let db = ctx.db;
    let mut gs: Vec<G> = Vec::with_capacity(lay.glyphs.len());
    let mut ink = Bounds::EMPTY;
    for g in &lay.glyphs {
        let (fi, vh) = ctx.var_key(g.var);
        let face = ctx.face(g.var)?;
        let upem = face.units_per_em() as f32;
        let key = (fi as u32, vh, g.gid);
        let Some(outline) = db.outline(key, face) else { continue };
        let k = g.px / upem * s;
        let kx = if g.skew { -SYNTH_SKEW * k } else { 0.0 };
        let (x, y) = (g.x * s, g.y * s);
        ink.add(mapped_bounds(outline.bounds(), k, kx, x, y));
        gs.push(G { outline, key, k, kx, x, y, run: g.run as usize, skew: g.skew });
    }
    // Strokes need whole paths per run.
    let strokes: Vec<Option<Path>> = match &st.stroke {
        Some((w, _, join)) if *w > 0.0 && w.is_finite() => {
            let mut runs: Vec<PathBuilder> = (0..st.runs.len()).map(|_| PathBuilder::new()).collect();
            for g in &gs {
                if let Some(p) = (*g.outline).clone().transform(Transform::from_row(g.k, 0.0, g.kx, g.k, g.x, g.y)) {
                    runs[g.run].push_path(&p);
                }
            }
            let sk = Stroke { width: w * s, line_join: tiny_join(*join), ..Stroke::default() };
            runs.into_iter().map(|b| b.finish().and_then(|p| p.stroke(&sk, 1.0))).collect()
        }
        _ => vec![None; st.runs.len()],
    };
    for p in strokes.iter().flatten() {
        ink.add(Bounds::of(p.bounds()));
    }
    let mut all = ink;
    if !ink.is_empty() {
        for (dx, dy, b, c) in &st.shadows {
            if c[3] > 0.0 {
                let sigma = b.max(0.0) / 2.0 * s;
                all.add(ink.shift(dx * s, dy * s).grow(blur_extent(sigma)));
            }
        }
    }
    let lb = lay.layout_box;
    let bg_rect = st.background.as_ref().map(|(_, p, _)| {
        (lb.x - p[3], lb.y - p[0], lb.w + p[1] + p[3], lb.h + p[0] + p[2])
    });
    if let Some((x, y, w, h)) = bg_rect {
        all.add(Bounds { x0: x * s, y0: y * s, x1: (x + w) * s, y1: (y + h) * s });
    }
    if all.is_empty() {
        all = Bounds { x0: lb.x * s, y0: lb.y * s, x1: lb.x * s + 1.0, y1: lb.y * s + 1.0 };
    }
    let all = all.grow(1.0);
    let (ox, oy) = (all.x0.floor(), all.y0.floor());
    let (wf, hf) = ((all.x1.ceil() - ox).max(1.0), (all.y1.ceil() - oy).max(1.0));
    if !(wf <= MAX_SIDE && hf <= MAX_SIDE && wf * hf <= MAX_AREA) {
        return Err(Error::Unsupported(format!("text plate {wf}x{hf} px exceeds the {MAX_SIDE} px limit")));
    }
    let (w, h) = (wf as u32, hf as u32);
    let alloc = || Pixmap::new(w, h).ok_or_else(|| Error::Internal(format!("pixmap {w}x{h}")));
    let off = (ox, oy);

    // The text layer: fill then stroke, per run in order.
    let mut text = alloc()?;
    let (wu, hu) = (w as usize, h as usize);
    let mut cov = vec![0u8; wu * hu];
    for (ri, r) in st.runs.iter().enumerate() {
        // Union of the run's glyph coverage (a + b - ab), then one shading pass, so
        // overlapping glyphs under opacity do not double up.
        let mut bb = (usize::MAX, usize::MAX, 0usize, 0usize);
        for g in gs.iter().filter(|g| g.run == ri) {
            let (dx, dy) = (g.x - ox, g.y - oy);
            let (mut px, mut py) = (dx.floor(), dy.floor());
            let (mut qx, mut qy) = (((dx - px) * 4.0).round() as u8, ((dy - py) * 4.0).round() as u8);
            if qx == 4 {
                (px, qx) = (px + 1.0, 0);
            }
            if qy == 4 {
                (py, qy) = (py + 1.0, 0);
            }
            let bkey = (g.key, g.k.to_bits(), qx, qy, g.skew);
            let make = || rasterize(&g.outline, g.k, g.kx, qx as f32 / 4.0, qy as f32 / 4.0);
            let Some(bm) = db.bitmap(bkey, make) else { continue };
            let (gx, gy) = (px as i64 + bm.left as i64, py as i64 + bm.top as i64);
            let x0 = gx.max(0) as usize;
            let x1 = (gx + bm.w as i64).clamp(0, wu as i64) as usize;
            let y0 = gy.max(0) as usize;
            let y1 = (gy + bm.h as i64).clamp(0, hu as i64) as usize;
            if x0 >= x1 || y0 >= y1 {
                continue;
            }
            bb = (bb.0.min(x0), bb.1.min(y0), bb.2.max(x1), bb.3.max(y1));
            for y in y0..y1 {
                let src = &bm.data[(y as i64 - gy) as usize * bm.w..][(x0 as i64 - gx) as usize..][..x1 - x0];
                for (d, &a) in cov[y * wu + x0..y * wu + x1].iter_mut().zip(src) {
                    *d = (*d as u32 + a as u32 - (*d as u32 * a as u32 + 127) / 255) as u8;
                }
            }
        }
        if bb.0 < bb.2 {
            shade_mask(&mut text, &cov, bb, &r.fill, r.opacity, s, off);
            for y in bb.1..bb.3 {
                cov[y * wu + bb.0..y * wu + bb.2].fill(0);
            }
        }
        if let (Some(p), Some((_, sp, _))) = (&strokes[ri], &st.stroke) {
            fill_path(&mut text, p, sp, r.opacity, s, off);
        }
    }

    let mut plate = if st.background.is_none() && st.shadows.is_empty() {
        text
    } else {
        let mut plate = alloc()?;
        if let (Some((c, _, radius)), Some((x, y, bw, bh))) = (&st.background, bg_rect)
            && let Some(p) = rounded_rect(x * s - ox, y * s - oy, bw * s, bh * s, radius * s)
        {
            fill_path(&mut plate, &p, &PaintSample::Solid(*c), 1.0, s, (0.0, 0.0));
        }
        let alpha: Vec<f32> = text.data().as_chunks::<4>().0.iter().map(|p| p[3] as f32 / 255.0).collect();
        for (dx, dy, b, c) in &st.shadows {
            if c[3] <= 0.0 {
                continue;
            }
            let sx = (dx * s).round() as i64;
            let sy = (dy * s).round() as i64;
            let (low, f) = shadow_coverage(&alpha, wu, hu, sx, sy, b.max(0.0) / 2.0 * s);
            tint_shadow(plate.data_mut(), wu, hu, &low, f, premul(*c, 1.0));
        }
        // Text over the shadows and background.
        for (d, t) in plate.data_mut().as_chunks_mut::<4>().0.iter_mut().zip(text.data().as_chunks::<4>().0) {
            match t[3] {
                0 => {}
                255 => *d = *t,
                a => {
                    let inv = 255 - a as u32;
                    for i in 0..4 {
                        d[i] = (t[i] as u32 + (d[i] as u32 * inv + 127) / 255) as u8;
                    }
                }
            }
        }
        plate
    };

    // Plate into the engine buffer (aligned stride) and tight ink bounds.
    let mut image = RgbaPremul::new(w, h);
    let (mut ix0, mut iy0, mut ix1, mut iy1) = (u32::MAX, u32::MAX, 0u32, 0u32);
    let src = plate.data_mut();
    for y in 0..h {
        let row = &src[(y * w * 4) as usize..((y + 1) * w * 4) as usize];
        image.row_mut(y).copy_from_slice(row);
        let px = row.as_chunks::<4>().0;
        if let Some(a) = px.iter().position(|p| p[3] != 0) {
            let b = px.iter().rposition(|p| p[3] != 0).unwrap_or(a);
            ix0 = ix0.min(a as u32);
            ix1 = ix1.max(b as u32 + 1);
            iy0 = iy0.min(y);
            iy1 = iy1.max(y + 1);
        }
    }
    let ink_box = if ix1 > ix0 {
        RectF {
            x: (ox + ix0 as f32) / s,
            y: (oy + iy0 as f32) / s,
            w: (ix1 - ix0) as f32 / s,
            h: (iy1 - iy0) as f32 / s,
        }
    } else {
        RectF { x: lb.x, y: lb.y, w: 0.0, h: 0.0 }
    };
    Ok(TextPlate { image, origin: (ox / s, oy / s), layout_box: lb, ink_box, size_px: lay.size, lines: lay.lines })
}

fn tiny_join(j: LineJoin) -> tiny_skia::LineJoin {
    match j {
        LineJoin::Miter => tiny_skia::LineJoin::Miter,
        LineJoin::Round => tiny_skia::LineJoin::Round,
        LineJoin::Bevel => tiny_skia::LineJoin::Bevel,
    }
}
