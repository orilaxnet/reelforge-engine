//! The layer types, effects and transitions that ship with the engine, and the
//! registry's JSON schema.

use crate::pixels;
use crate::tree::shape_sample;
use crate::{DrawOp, Effect, EffectKind, EmitCtx, LayerKind, LayerSource, Registry, ResourceCtx, ResourceReq, Transition, TransitionDir, TransitionKind};
use reelforge_raster::{Affine, PaintSample, PlateRequest, RectF, RgbaPremul, Sampling, ShapeSample, StrokeSample};
use reelforge_spec::builtin::{
    BlurParams, ColorMatrixParams, ColorOp, CompositionParams, DipParams, DropShadowParams, GradientParams, ImageParams,
    ImageSequenceParams,
    ShapeParams, SlideFrom, SlideParams, SolidParams, TextParams, WipeParams,
};
use reelforge_spec::{from_params, Anim, BlendMode, Error, GradientKind, Lerp, Paint, Params, Result};
use reelforge_text::TextState;
use schemars::JsonSchema;
use serde::Deserialize;
use std::sync::Arc;

pub(crate) fn builtin() -> Registry {
    let mut r = Registry::empty();
    r.register_layer(Arc::new(ImageKind));
    r.register_layer(Arc::new(ImageSequenceKind));
    r.register_layer(Arc::new(SolidKind));
    r.register_layer(Arc::new(ShapeKind));
    r.register_layer(Arc::new(GradientKind_));
    r.register_layer(Arc::new(TextKind));
    r.register_layer(Arc::new(CompositionKind));
    r.register_layer(Arc::new(NullKind));
    r.register_layer(Arc::new(AdjustmentKind));
    r.register_effect(Arc::new(BlurKind));
    r.register_effect(Arc::new(ColorMatrixKind));
    r.register_effect(Arc::new(DropShadowKind));
    for t in [Trans::Cut, Trans::Crossfade, Trans::Dip, Trans::Wipe, Trans::Slide, Trans::Push, Trans::Zoom] {
        r.register_transition(Arc::new(t));
    }
    r
}

fn schema_of<T: JsonSchema>() -> serde_json::Value {
    serde_json::to_value(schemars::schema_for!(T)).unwrap_or_default()
}

fn validate<T: Lerp>(a: &Anim<T>, path: &str) -> Result<()> {
    a.validate(path)
}

/// Spec paint sampled at `t`.
pub fn paint_sample(p: &Paint, t: f64) -> PaintSample {
    match p {
        Paint::Solid(c) => PaintSample::Solid(c.sample(t)),
        Paint::Gradient(g) => {
            let stops = g.stops.iter().map(|s| (s.at, s.color.sample(t))).collect();
            let from = g.from.sample(t);
            let to = g.to.sample(t);
            match g.kind {
                GradientKind::Linear => PaintSample::Linear { from: (from[0], from[1]), to: (to[0], to[1]), stops },
                GradientKind::Radial => PaintSample::Radial { centre: (from[0], from[1]), radius: from.distance(&to), stops },
                GradientKind::Conic => PaintSample::Conic {
                    centre: (from[0], from[1]),
                    angle_deg: (to[1] - from[1]).atan2(to[0] - from[0]).to_degrees(),
                    stops,
                },
            }
        }
    }
}

fn validate_paint(p: &Paint, path: &str) -> Result<()> {
    match p {
        Paint::Solid(c) => validate(c, &format!("{path}/solid")),
        Paint::Gradient(g) => {
            let gp = format!("{path}/gradient");
            validate(&g.from, &format!("{gp}/from"))?;
            validate(&g.to, &format!("{gp}/to"))?;
            if g.stops.is_empty() {
                return Err(Error::spec(format!("{gp}/stops"), "needs at least one stop"));
            }
            for (i, s) in g.stops.iter().enumerate() {
                if !(0.0..=1.0).contains(&s.at) {
                    return Err(Error::spec(format!("{gp}/stops/{i}/at"), "must be in 0..1"));
                }
                validate(&s.color, &format!("{gp}/stops/{i}/color"))?;
            }
            Ok(())
        }
    }
}

fn box_rect(w: f32, h: f32) -> ShapeSample {
    ShapeSample::Rect { rect: RectF { x: 0.0, y: 0.0, w, h }, radius: 0.0 }
}

fn fill_op(shape: ShapeSample, paint: PaintSample, to_device: &Affine) -> DrawOp {
    DrawOp::Fill { shape, paint, content_to_device: *to_device, opacity: 1.0, blend: BlendMode::Normal }
}

fn size_or(size: Option<[f32; 2]>, ctx_size: (f32, f32), path: &str) -> Result<()> {
    if let Some([w, h]) = size
        && !(w.is_finite() && h.is_finite() && w > 0.0 && h > 0.0)
    {
        return Err(Error::spec(format!("{path}/size"), "must be positive"));
    }
    let _ = ctx_size;
    Ok(())
}

// ---------------------------------------------------------------- image

/// `type: "image"`: a still, fitted into its content box.
pub struct ImageKind;
struct ImageSource(ImageParams);

impl LayerKind for ImageKind {
    fn name(&self) -> &'static str {
        "image"
    }
    fn schema(&self) -> serde_json::Value {
        schema_of::<ImageParams>()
    }
    fn parse(&self, params: &Params, path: &str) -> Result<Box<dyn LayerSource>> {
        let p: ImageParams = from_params(params, path)?;
        size_or(p.size, (0.0, 0.0), path)?;
        if p.crop.is_some() {
            return Err(Error::Unsupported(format!("{path}/crop: image crop is not implemented in v0.1")));
        }
        if !p.object_position.is_finite() {
            return Err(Error::spec(format!("{path}/object_position"), "must be finite"));
        }
        Ok(Box::new(ImageSource(p)))
    }
}

impl LayerSource for ImageSource {
    fn resources(&self, ctx: &ResourceCtx) -> Vec<ResourceReq> {
        let content = self.0.size.map(|[w, h]| (w, h)).unwrap_or(ctx.comp_size);
        vec![ResourceReq::Image {
            asset: self.0.asset.clone(),
            plate: PlateRequest {
                content,
                fit: self.0.fit,
                object_position: self.0.object_position,
                max_device_scale: ctx.max_device_scale,
                visible: None,
            },
        }]
    }
    fn content_size(&self, _t: f64, ctx: &EmitCtx) -> (f32, f32) {
        self.0.size.map(|[w, h]| (w, h)).unwrap_or(ctx.comp_size)
    }
    fn emit(&self, _t: f64, to_device: &Affine, ctx: &EmitCtx, out: &mut Vec<DrawOp>) -> Result<()> {
        let plate = *ctx.resources.first().ok_or_else(|| Error::Internal("image layer without a resource id".into()))?;
        out.push(DrawOp::Image { plate, plate_to_device: *to_device, opacity: 1.0, blend: BlendMode::Normal, sampling: Sampling::Bilinear });
        Ok(())
    }
}

// ---------------------------------------------------------------- image sequence

/// `type: "image-sequence"`: numbered frames played at `fps`, each a plate decoded when
/// first drawn (see `ResourceReq::Frame`).
pub struct ImageSequenceKind;
struct ImageSequenceSource(ImageSequenceParams);

/// The file of frame `n`: `{n}` or a printf-style `%0Nd` / `%d` in `pattern` replaced.
fn frame_name(pattern: &str, n: u32) -> String {
    if pattern.contains("{n}") {
        return pattern.replace("{n}", &n.to_string());
    }
    if let Some(i) = pattern.find('%') {
        let rest = &pattern[i + 1..];
        if let Some(j) = rest.find('d') {
            let spec = &rest[..j];
            let width: usize = spec.trim_start_matches('0').parse().unwrap_or(0);
            if spec.chars().all(|c| c.is_ascii_digit()) {
                return format!("{}{:0width$}{}", &pattern[..i], n, &rest[j + 1..], width = width);
            }
        }
    }
    pattern.to_string()
}

impl LayerKind for ImageSequenceKind {
    fn name(&self) -> &'static str {
        "image-sequence"
    }
    fn schema(&self) -> serde_json::Value {
        schema_of::<ImageSequenceParams>()
    }
    fn parse(&self, params: &Params, path: &str) -> Result<Box<dyn LayerSource>> {
        let p: ImageSequenceParams = from_params(params, path)?;
        size_or(p.size, (0.0, 0.0), path)?;
        if p.count == 0 {
            return Err(Error::spec(format!("{path}/count"), "must be at least 1"));
        }
        if !(p.fps.is_finite() && p.fps > 0.0) {
            return Err(Error::spec(format!("{path}/fps"), "must be positive"));
        }
        // A path must carry the frame number; an asset key's value is checked when resolved.
        let is_path = p.frames.contains('/') || p.frames.contains('.');
        if is_path && frame_name(&p.frames, 0) == frame_name(&p.frames, 1) {
            return Err(Error::spec(format!("{path}/frames"), "needs {n} or %0Nd for the frame number"));
        }
        if !p.object_position.is_finite() {
            return Err(Error::spec(format!("{path}/object_position"), "must be finite"));
        }
        Ok(Box::new(ImageSequenceSource(p)))
    }
}

impl LayerSource for ImageSequenceSource {
    fn resources(&self, ctx: &ResourceCtx) -> Vec<ResourceReq> {
        let content = self.0.size.map(|[w, h]| (w, h)).unwrap_or(ctx.comp_size);
        // An asset key names the pattern; otherwise the pattern is a path from the spec's directory.
        let pattern = ctx.asset_path(&self.0.frames).unwrap_or_else(|| ctx.base_dir.join(&self.0.frames));
        let mut pattern = pattern.to_string_lossy().into_owned();
        if self.0.count > 1 && frame_name(&pattern, 0) == frame_name(&pattern, 1) {
            // No frame number in the asset's path: name a file that cannot exist, so
            // `Renderer::new` fails before frame 0 instead of showing one still.
            pattern.push_str(".needs-{n}-or-%0Nd");
        }
        (0..self.0.count)
            .map(|i| ResourceReq::Frame {
                path: frame_name(&pattern, self.0.start + i).into(),
                plate: PlateRequest {
                    content,
                    fit: self.0.fit,
                    object_position: self.0.object_position,
                    max_device_scale: ctx.max_device_scale,
                    visible: None,
                },
            })
            .collect()
    }
    fn intrinsic_duration(&self) -> Option<f64> {
        Some(self.0.count as f64 / self.0.fps)
    }
    fn content_size(&self, _t: f64, ctx: &EmitCtx) -> (f32, f32) {
        self.0.size.map(|[w, h]| (w, h)).unwrap_or(ctx.comp_size)
    }
    fn emit(&self, t: f64, to_device: &Affine, ctx: &EmitCtx, out: &mut Vec<DrawOp>) -> Result<()> {
        if ctx.resources.is_empty() {
            return Err(Error::Internal("image-sequence layer without resources".into()));
        }
        // The frame on screen at t (a small epsilon keeps t = i / fps on frame i).
        let i = ((t.max(0.0) * self.0.fps + 1e-6).floor() as usize).min(ctx.resources.len() - 1);
        out.push(DrawOp::Image { plate: ctx.resources[i], plate_to_device: *to_device, opacity: 1.0, blend: BlendMode::Normal, sampling: Sampling::Bilinear });
        Ok(())
    }
}

#[cfg(test)]
mod sequence_tests {
    use super::frame_name;

    #[test]
    fn frame_names() {
        assert_eq!(frame_name("f/f%05d.ppm", 7), "f/f00007.ppm");
        assert_eq!(frame_name("f/{n}.png", 12), "f/12.png");
        assert_eq!(frame_name("f/%d.png", 3), "f/3.png");
        assert_eq!(frame_name("f/plain.png", 3), "f/plain.png");
    }
}

// ---------------------------------------------------------------- solid, shape, gradient

/// `type: "solid"`: a filled box.
pub struct SolidKind;
struct SolidSource(SolidParams);

impl LayerKind for SolidKind {
    fn name(&self) -> &'static str {
        "solid"
    }
    fn schema(&self) -> serde_json::Value {
        schema_of::<SolidParams>()
    }
    fn parse(&self, params: &Params, path: &str) -> Result<Box<dyn LayerSource>> {
        let p: SolidParams = from_params(params, path)?;
        size_or(p.size, (0.0, 0.0), path)?;
        validate(&p.color, &format!("{path}/color"))?;
        Ok(Box::new(SolidSource(p)))
    }
}

impl LayerSource for SolidSource {
    fn content_size(&self, _t: f64, ctx: &EmitCtx) -> (f32, f32) {
        self.0.size.map(|[w, h]| (w, h)).unwrap_or(ctx.comp_size)
    }
    fn emit(&self, t: f64, to_device: &Affine, ctx: &EmitCtx, out: &mut Vec<DrawOp>) -> Result<()> {
        let (w, h) = self.content_size(t, ctx);
        out.push(fill_op(box_rect(w, h), PaintSample::Solid(self.0.color.sample(t)), to_device));
        Ok(())
    }
}

/// `type: "shape"`: a rect, ellipse or path in composition-sized content space.
pub struct ShapeKind;
struct ShapeSource(ShapeParams);

impl LayerKind for ShapeKind {
    fn name(&self) -> &'static str {
        "shape"
    }
    fn schema(&self) -> serde_json::Value {
        schema_of::<ShapeParams>()
    }
    fn parse(&self, params: &Params, path: &str) -> Result<Box<dyn LayerSource>> {
        let p: ShapeParams = from_params(params, path)?;
        p.shape.validate(&format!("{path}/shape"))?;
        if let Some(f) = &p.fill {
            validate_paint(f, &format!("{path}/fill"))?;
        }
        if let Some(st) = &p.stroke {
            let sp = format!("{path}/stroke");
            validate(&st.width, &format!("{sp}/width"))?;
            validate_paint(&st.paint, &format!("{sp}/paint"))?;
            validate(&st.dash_offset, &format!("{sp}/dash_offset"))?;
            validate(&st.trim_start, &format!("{sp}/trim_start"))?;
            validate(&st.trim_end, &format!("{sp}/trim_end"))?;
            if st.dash.iter().any(|d| !(d.is_finite() && *d >= 0.0)) || (!st.dash.is_empty() && st.dash.iter().sum::<f32>() <= 0.0) {
                return Err(Error::spec(format!("{sp}/dash"), "lengths must be finite, not negative, and not all zero"));
            }
        }
        Ok(Box::new(ShapeSource(p)))
    }
}

impl LayerSource for ShapeSource {
    fn content_size(&self, _t: f64, ctx: &EmitCtx) -> (f32, f32) {
        ctx.comp_size
    }
    fn emit(&self, t: f64, to_device: &Affine, _ctx: &EmitCtx, out: &mut Vec<DrawOp>) -> Result<()> {
        if let Some(fill) = &self.0.fill {
            out.push(fill_op(shape_sample(&self.0.shape, t), paint_sample(fill, t), to_device));
        }
        if let Some(st) = &self.0.stroke {
            let (a, b) = (st.trim_start.sample(t), st.trim_end.sample(t));
            let trim = (a > 0.0 || b < 1.0).then_some((a, b));
            let sample = StrokeSample {
                width: st.width.sample(t),
                cap: st.cap,
                join: st.join,
                miter_limit: 4.0,
                dash: st.dash.clone(),
                dash_offset: st.dash_offset.sample(t),
                trim,
            };
            let shape = ShapeSample::Stroke { base: Box::new(shape_sample(&self.0.shape, t)), stroke: sample };
            out.push(fill_op(shape, paint_sample(&st.paint, t), to_device));
        }
        Ok(())
    }
}

/// `type: "gradient"`: a gradient-filled box.
#[allow(non_camel_case_types)]
pub struct GradientKind_;
struct GradientSource(GradientParams);

impl LayerKind for GradientKind_ {
    fn name(&self) -> &'static str {
        "gradient"
    }
    fn schema(&self) -> serde_json::Value {
        schema_of::<GradientParams>()
    }
    fn parse(&self, params: &Params, path: &str) -> Result<Box<dyn LayerSource>> {
        let p: GradientParams = from_params(params, path)?;
        size_or(p.size, (0.0, 0.0), path)?;
        validate_paint(&Paint::Gradient(p.gradient.clone()), path)?;
        Ok(Box::new(GradientSource(p)))
    }
}

impl LayerSource for GradientSource {
    fn content_size(&self, _t: f64, ctx: &EmitCtx) -> (f32, f32) {
        self.0.size.map(|[w, h]| (w, h)).unwrap_or(ctx.comp_size)
    }
    fn emit(&self, t: f64, to_device: &Affine, ctx: &EmitCtx, out: &mut Vec<DrawOp>) -> Result<()> {
        let (w, h) = self.content_size(t, ctx);
        out.push(fill_op(box_rect(w, h), paint_sample(&Paint::Gradient(self.0.gradient.clone()), t), to_device));
        Ok(())
    }
}

// ---------------------------------------------------------------- text

/// `type: "text"`: shaped and painted by reelforge-text; content box = layout box.
pub struct TextKind;
struct TextSource(TextParams);

impl LayerKind for TextKind {
    fn name(&self) -> &'static str {
        "text"
    }
    fn schema(&self) -> serde_json::Value {
        schema_of::<TextParams>()
    }
    fn parse(&self, params: &Params, path: &str) -> Result<Box<dyn LayerSource>> {
        let p: TextParams = from_params(params, path)?;
        if p.runs.is_empty() {
            return Err(Error::spec(format!("{path}/runs"), "needs at least one run"));
        }
        if let reelforge_spec::builtin::TextSize::Px(s) = &p.size {
            validate(s, &format!("{path}/size/px"))?;
        }
        validate(&p.tracking, &format!("{path}/tracking"))?;
        validate_paint(&p.fill, &format!("{path}/fill"))?;
        if let Some([w, h]) = p.box_size
            && !(w > 0.0 && h > 0.0 && w.is_finite() && h.is_finite())
        {
            return Err(Error::spec(format!("{path}/box_size"), "must be positive"));
        }
        Ok(Box::new(TextSource(p)))
    }
}

impl LayerSource for TextSource {
    fn content_size(&self, t: f64, ctx: &EmitCtx) -> (f32, f32) {
        if let Some([w, h]) = self.0.box_size {
            return (w, h);
        }
        // A font problem surfaces as an error from `emit`/the renderer; here the box
        // just collapses.
        ctx.timeline.measure_text(&TextState::from_params(&self.0, t)).unwrap_or((0.0, 0.0))
    }
    fn emit(&self, t: f64, to_device: &Affine, ctx: &EmitCtx, out: &mut Vec<DrawOp>) -> Result<()> {
        if ctx.scan {
            return Ok(());
        }
        out.push(DrawOp::Text {
            state: Arc::new(TextState::from_params(&self.0, t)),
            content_to_device: *to_device,
            opacity: 1.0,
            blend: BlendMode::Normal,
        });
        Ok(())
    }
}

// ---------------------------------------------------------------- composition, null, adjustment

/// `type: "composition"`: a nested composition, optionally time-remapped.
/// Not clipped to its size (put a mask on the layer to clip).
pub struct CompositionKind;
struct CompositionSource(CompositionParams);

impl LayerKind for CompositionKind {
    fn name(&self) -> &'static str {
        "composition"
    }
    fn schema(&self) -> serde_json::Value {
        schema_of::<CompositionParams>()
    }
    fn parse(&self, params: &Params, path: &str) -> Result<Box<dyn LayerSource>> {
        let p: CompositionParams = from_params(params, path)?;
        if let Some(r) = &p.time_remap {
            validate(r, &format!("{path}/time_remap"))?;
        }
        Ok(Box::new(CompositionSource(p)))
    }
}

impl LayerSource for CompositionSource {
    fn intrinsic_duration_in(&self, ctx: &ResourceCtx) -> Option<f64> {
        if self.0.time_remap.is_some() {
            return None;
        }
        ctx.spec.compositions.get(&self.0.composition).map(|c| c.duration)
    }
    fn compositions(&self) -> Vec<String> {
        vec![self.0.composition.clone()]
    }
    fn content_size(&self, _t: f64, ctx: &EmitCtx) -> (f32, f32) {
        ctx.timeline.composition_size(&self.0.composition).unwrap_or(ctx.comp_size)
    }
    fn emit(&self, t: f64, to_device: &Affine, ctx: &EmitCtx, out: &mut Vec<DrawOp>) -> Result<()> {
        let nested_t = self.0.time_remap.as_ref().map(|r| r.sample(t)).unwrap_or(t);
        ctx.timeline.emit_composition(&self.0.composition, nested_t, to_device, ctx, out)
    }
}

/// `type: "null"`: draws nothing; a parent for other layers.
pub struct NullKind;
struct NullSource;

impl LayerKind for NullKind {
    fn name(&self) -> &'static str {
        "null"
    }
    fn schema(&self) -> serde_json::Value {
        serde_json::json!({"type": "object"})
    }
    fn parse(&self, _params: &Params, _path: &str) -> Result<Box<dyn LayerSource>> {
        Ok(Box::new(NullSource))
    }
}

impl LayerSource for NullSource {
    fn content_size(&self, _t: f64, _ctx: &EmitCtx) -> (f32, f32) {
        (0.0, 0.0)
    }
    fn emit(&self, _t: f64, _to_device: &Affine, _ctx: &EmitCtx, _out: &mut Vec<DrawOp>) -> Result<()> {
        Ok(())
    }
}

/// `type: "adjustment"`: its effects (and masks) apply to everything below it.
pub struct AdjustmentKind;
struct AdjustmentSource;

impl LayerKind for AdjustmentKind {
    fn name(&self) -> &'static str {
        "adjustment"
    }
    fn schema(&self) -> serde_json::Value {
        serde_json::json!({"type": "object"})
    }
    fn parse(&self, _params: &Params, _path: &str) -> Result<Box<dyn LayerSource>> {
        Ok(Box::new(AdjustmentSource))
    }
}

impl LayerSource for AdjustmentSource {
    fn content_size(&self, _t: f64, ctx: &EmitCtx) -> (f32, f32) {
        ctx.comp_size
    }
    fn emit(&self, _t: f64, _to_device: &Affine, _ctx: &EmitCtx, _out: &mut Vec<DrawOp>) -> Result<()> {
        Ok(())
    }
    fn is_adjustment(&self) -> bool {
        true
    }
}

// ---------------------------------------------------------------- effects

/// `type: "blur"`: gaussian, CSS `filter: blur(L)`. Per the CSS Filter Effects spec L is
/// the standard deviation itself (sigma = L). Contrast `drop-shadow` blur, whose CSS
/// box-shadow-style radius gives sigma = radius / 2.
pub struct BlurKind;
struct Blur(BlurParams);

impl EffectKind for BlurKind {
    fn name(&self) -> &'static str {
        "blur"
    }
    fn schema(&self) -> serde_json::Value {
        schema_of::<BlurParams>()
    }
    fn parse(&self, params: &Params, path: &str) -> Result<Arc<dyn Effect>> {
        let p: BlurParams = from_params(params, path)?;
        validate(&p.radius, &format!("{path}/radius"))?;
        Ok(Arc::new(Blur(p)))
    }
}

/// Device-pixel sigma of a CSS `filter: blur(L)`: L is the standard deviation.
fn blur_sigma(l: f32, device_scale: f32) -> f32 {
    l.max(0.0) * device_scale
}

impl Effect for Blur {
    fn margin(&self, t: f64) -> f32 {
        blur_sigma(self.0.radius.sample(t), 1.0) * 3.0
    }
    fn apply(&self, t: f64, img: &mut RgbaPremul, device_scale: f32) -> Result<()> {
        let sigma = blur_sigma(self.0.radius.sample(t), device_scale);
        if sigma > 0.0 {
            reelforge_raster::gaussian_blur(img, sigma);
        }
        Ok(())
    }
}

/// `type: "color-matrix"`: CSS filter functions folded into one 4x5 matrix.
pub struct ColorMatrixKind;
struct ColorMatrix(ColorMatrixParams);

impl EffectKind for ColorMatrixKind {
    fn name(&self) -> &'static str {
        "color-matrix"
    }
    fn schema(&self) -> serde_json::Value {
        schema_of::<ColorMatrixParams>()
    }
    fn parse(&self, params: &Params, path: &str) -> Result<Arc<dyn Effect>> {
        let p: ColorMatrixParams = from_params(params, path)?;
        for (i, op) in p.ops.iter().enumerate() {
            let op_path = format!("{path}/ops/{i}");
            match op {
                ColorOp::Contrast(a)
                | ColorOp::Saturate(a)
                | ColorOp::Brightness(a)
                | ColorOp::Grayscale(a)
                | ColorOp::Sepia(a)
                | ColorOp::Invert(a)
                | ColorOp::HueRotate(a) => validate(a, &op_path)?,
                ColorOp::Matrix(m) => {
                    if !m.is_finite() {
                        return Err(Error::spec(op_path, "must be finite"));
                    }
                }
            }
        }
        Ok(Arc::new(ColorMatrix(p)))
    }
}

/// Row-major 4x5 on straight RGBA 0..1, offsets in 0..1 units.
pub fn color_op_matrix(op: &ColorOp, t: f64) -> [f32; 20] {
    let diag = |r: f32, g: f32, b: f32, off: f32| [r, 0., 0., 0., off, 0., g, 0., 0., off, 0., 0., b, 0., off, 0., 0., 0., 1., 0.];
    let rgb3 = |m: [f32; 9]| [m[0], m[1], m[2], 0., 0., m[3], m[4], m[5], 0., 0., m[6], m[7], m[8], 0., 0., 0., 0., 0., 1., 0.];
    match op {
        ColorOp::Contrast(a) => {
            let c = a.sample(t);
            diag(c, c, c, 0.5 - 0.5 * c)
        }
        ColorOp::Brightness(a) => {
            let b = a.sample(t);
            diag(b, b, b, 0.0)
        }
        ColorOp::Invert(a) => {
            let i = a.sample(t).clamp(0.0, 1.0);
            diag(1.0 - 2.0 * i, 1.0 - 2.0 * i, 1.0 - 2.0 * i, i)
        }
        ColorOp::Saturate(a) => {
            let s = a.sample(t).max(0.0);
            rgb3([
                0.213 + 0.787 * s,
                0.715 - 0.715 * s,
                0.072 - 0.072 * s,
                0.213 - 0.213 * s,
                0.715 + 0.285 * s,
                0.072 - 0.072 * s,
                0.213 - 0.213 * s,
                0.715 - 0.715 * s,
                0.072 + 0.928 * s,
            ])
        }
        ColorOp::Grayscale(a) => {
            let g = 1.0 - a.sample(t).clamp(0.0, 1.0);
            rgb3([
                0.2126 + 0.7874 * g,
                0.7152 - 0.7152 * g,
                0.0722 - 0.0722 * g,
                0.2126 - 0.2126 * g,
                0.7152 + 0.2848 * g,
                0.0722 - 0.0722 * g,
                0.2126 - 0.2126 * g,
                0.7152 - 0.7152 * g,
                0.0722 + 0.9278 * g,
            ])
        }
        ColorOp::Sepia(a) => {
            let s = 1.0 - a.sample(t).clamp(0.0, 1.0);
            rgb3([
                0.393 + 0.607 * s,
                0.769 - 0.769 * s,
                0.189 - 0.189 * s,
                0.349 - 0.349 * s,
                0.686 + 0.314 * s,
                0.168 - 0.168 * s,
                0.272 - 0.272 * s,
                0.534 - 0.534 * s,
                0.131 + 0.869 * s,
            ])
        }
        ColorOp::HueRotate(a) => {
            let (sn, cs) = a.sample(t).to_radians().sin_cos();
            rgb3([
                0.213 + cs * 0.787 - sn * 0.213,
                0.715 - cs * 0.715 - sn * 0.715,
                0.072 - cs * 0.072 + sn * 0.928,
                0.213 - cs * 0.213 + sn * 0.143,
                0.715 + cs * 0.285 + sn * 0.140,
                0.072 - cs * 0.072 - sn * 0.283,
                0.213 - cs * 0.213 - sn * 0.787,
                0.715 - cs * 0.715 + sn * 0.715,
                0.072 + cs * 0.928 + sn * 0.072,
            ])
        }
        ColorOp::Matrix(m) => *m,
    }
}

/// `first` then `then`: `then * [first; 0 0 0 0 1]`.
pub fn compose_color(first: &[f32; 20], then: &[f32; 20]) -> [f32; 20] {
    let mut out = [0f32; 20];
    for r in 0..4 {
        for c in 0..5 {
            let mut v = if c == 4 { then[r * 5 + 4] } else { 0.0 };
            for k in 0..4 {
                v += then[r * 5 + k] * first[k * 5 + c];
            }
            out[r * 5 + c] = v;
        }
    }
    out
}

impl ColorMatrix {
    fn matrix(&self, t: f64) -> [f32; 20] {
        let mut m = color_op_matrix(&ColorOp::Brightness(Anim::Static(1.0)), t);
        for op in &self.0.ops {
            m = compose_color(&m, &color_op_matrix(op, t));
        }
        m
    }
}

impl Effect for ColorMatrix {
    fn apply(&self, t: f64, img: &mut RgbaPremul, _device_scale: f32) -> Result<()> {
        reelforge_raster::color_matrix(img, &self.matrix(t));
        Ok(())
    }
}

/// `type: "drop-shadow"`: a blurred, tinted, offset copy of the alpha underneath.
pub struct DropShadowKind;
struct DropShadow(DropShadowParams);

impl EffectKind for DropShadowKind {
    fn name(&self) -> &'static str {
        "drop-shadow"
    }
    fn schema(&self) -> serde_json::Value {
        schema_of::<DropShadowParams>()
    }
    fn parse(&self, params: &Params, path: &str) -> Result<Arc<dyn Effect>> {
        let p: DropShadowParams = from_params(params, path)?;
        validate(&p.offset, &format!("{path}/offset"))?;
        validate(&p.blur, &format!("{path}/blur"))?;
        validate(&p.color, &format!("{path}/color"))?;
        Ok(Arc::new(DropShadow(p)))
    }
}

impl Effect for DropShadow {
    fn margin(&self, t: f64) -> f32 {
        let [x, y] = self.0.offset.sample(t);
        self.0.blur.sample(t).max(0.0) * 1.5 + x.abs().max(y.abs())
    }
    fn apply(&self, t: f64, img: &mut RgbaPremul, device_scale: f32) -> Result<()> {
        let c = pixels::premul(self.0.color.sample(t));
        let mut shadow = img.clone();
        for y in 0..shadow.h {
            for px in shadow.row_mut(y).as_chunks_mut::<4>().0 {
                let a = px[3] as u32;
                for i in 0..4 {
                    px[i] = ((c[i] as u32 * a + 127) / 255) as u8;
                }
            }
        }
        let sigma = self.0.blur.sample(t).max(0.0) / 2.0 * device_scale;
        if sigma > 0.0 {
            reelforge_raster::gaussian_blur(&mut shadow, sigma);
        }
        let [ox, oy] = self.0.offset.sample(t);
        let (dx, dy) = ((ox * device_scale).round() as i32, (oy * device_scale).round() as i32);
        pixels::shift(&mut shadow, dx, dy);
        pixels::over(&mut shadow, img, 0, 0, 1.0, None);
        *img = shadow;
        Ok(())
    }
}

// ---------------------------------------------------------------- transitions

/// The built-in transitions. `In` reveals the layer over what is below, `Out` hides it.
#[derive(Clone, Copy, Debug)]
pub enum Trans {
    /// Draw normally (an explicit hard cut).
    Cut,
    /// Opacity ramp.
    Crossfade,
    /// Through a colour: the first half fades to it, the second half from it.
    Dip,
    /// A moving straight edge.
    Wipe,
    /// The layer moves in from (out to) a side over what is below.
    Slide,
    /// Like slide, and what is below moves with it.
    Push,
    /// The layer scales from (to) `scale` while fading.
    Zoom,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct ZoomParams {
    /// Scale at the far end of the transition.
    #[serde(default = "zoom_default")]
    scale: f32,
}

fn zoom_default() -> f32 {
    1.2
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct NoParams {}

enum TransImp {
    Cut,
    Crossfade,
    Dip([u8; 4]),
    Wipe(WipeParams),
    Slide(SlideFrom, bool),
    Zoom(f32),
}

impl TransitionKind for Trans {
    fn name(&self) -> &'static str {
        match self {
            Trans::Cut => "cut",
            Trans::Crossfade => "crossfade",
            Trans::Dip => "dip",
            Trans::Wipe => "wipe",
            Trans::Slide => "slide",
            Trans::Push => "push",
            Trans::Zoom => "zoom",
        }
    }
    fn schema(&self) -> serde_json::Value {
        match self {
            Trans::Cut | Trans::Crossfade => schema_of::<NoParams>(),
            Trans::Dip => schema_of::<DipParams>(),
            Trans::Wipe => schema_of::<WipeParams>(),
            Trans::Slide | Trans::Push => schema_of::<SlideParams>(),
            Trans::Zoom => schema_of::<ZoomParams>(),
        }
    }
    fn parse(&self, params: &Params, path: &str) -> Result<Arc<dyn Transition>> {
        let imp = match self {
            Trans::Cut => {
                from_params::<NoParams>(params, path)?;
                TransImp::Cut
            }
            Trans::Crossfade => {
                from_params::<NoParams>(params, path)?;
                TransImp::Crossfade
            }
            Trans::Dip => {
                let p: DipParams = from_params(params, path)?;
                if !p.color.is_finite() {
                    return Err(Error::spec(format!("{path}/color"), "must be finite"));
                }
                TransImp::Dip(pixels::premul(p.color))
            }
            Trans::Wipe => {
                let p: WipeParams = from_params(params, path)?;
                if !(p.angle.is_finite() && p.feather.is_finite() && p.feather >= 0.0) {
                    return Err(Error::spec(path, "angle must be finite and feather >= 0"));
                }
                TransImp::Wipe(p)
            }
            Trans::Slide | Trans::Push => {
                let p: SlideParams = from_params(params, path)?;
                TransImp::Slide(p.from, matches!(self, Trans::Push))
            }
            Trans::Zoom => {
                let p: ZoomParams = from_params(params, path)?;
                if !(p.scale.is_finite() && p.scale > 0.0) {
                    return Err(Error::spec(format!("{path}/scale"), "must be > 0"));
                }
                TransImp::Zoom(p.scale)
            }
        };
        Ok(Arc::new(imp))
    }
}

impl Transition for TransImp {
    fn apply(&self, p: f32, dir: TransitionDir, layer: &RgbaPremul, under: &mut RgbaPremul) -> Result<()> {
        // `shown` = how much of the layer is in: 0 -> 1 for In, 1 -> 0 for Out.
        let shown = match dir {
            TransitionDir::In => p,
            TransitionDir::Out => 1.0 - p,
        };
        match self {
            TransImp::Cut => pixels::over(under, layer, 0, 0, 1.0, None),
            TransImp::Crossfade => pixels::over(under, layer, 0, 0, shown, None),
            TransImp::Dip(c) => match (dir, p < 0.5) {
                (TransitionDir::In, true) => pixels::mix_towards(under, *c, 2.0 * p),
                (TransitionDir::In, false) => {
                    pixels::fill(under, *c);
                    pixels::over(under, layer, 0, 0, 2.0 * p - 1.0, None);
                }
                (TransitionDir::Out, true) => {
                    pixels::over(under, layer, 0, 0, 1.0, None);
                    pixels::mix_towards(under, *c, 2.0 * p);
                }
                (TransitionDir::Out, false) => pixels::mix_towards(under, *c, 2.0 - 2.0 * p),
            },
            TransImp::Wipe(w) => {
                let (sn, cs) = w.angle.to_radians().sin_cos();
                let (wd, ht) = (layer.w as f32, layer.h as f32);
                let proj = |x: f32, y: f32| x * cs + y * sn;
                let corners = [proj(0.0, 0.0), proj(wd, 0.0), proj(0.0, ht), proj(wd, ht)];
                let lo = corners.iter().cloned().fold(f32::MAX, f32::min);
                let hi = corners.iter().cloned().fold(f32::MIN, f32::max);
                let span = (hi - lo).max(1.0);
                let fw = w.feather.max(0.0) / span;
                let cov = move |x: u32, y: u32| {
                    let s = (proj(x as f32 + 0.5, y as f32 + 0.5) - lo) / span;
                    let c = if fw > 0.0 { ((p * (1.0 + fw) - s) / fw).clamp(0.0, 1.0) } else if s < p { 1.0 } else { 0.0 };
                    if dir == TransitionDir::In { c } else { 1.0 - c }
                };
                pixels::over(under, layer, 0, 0, 1.0, Some(&cov));
            }
            TransImp::Slide(from, push) => {
                let (w, h) = (layer.w as f32, layer.h as f32);
                let (ux, uy) = match from {
                    SlideFrom::Left => (-1.0, 0.0),
                    SlideFrom::Right => (1.0, 0.0),
                    SlideFrom::Top => (0.0, -1.0),
                    SlideFrom::Bottom => (0.0, 1.0),
                };
                let away = 1.0 - shown;
                let (dx, dy) = ((ux * w * away).round() as i32, (uy * h * away).round() as i32);
                if *push {
                    // What is below moves the other way, one screen apart.
                    pixels::shift(under, (-ux * w * shown).round() as i32, (-uy * h * shown).round() as i32);
                }
                pixels::over(under, layer, dx, dy, 1.0, None);
            }
            TransImp::Zoom(s) => {
                let k = 1.0 + (s - 1.0) * (1.0 - shown);
                let (cx, cy) = (layer.w as f64 / 2.0, layer.h as f64 / 2.0);
                let m = Affine::translate(-cx, -cy).then(&Affine::scale(k as f64, k as f64)).then(&Affine::translate(cx, cy));
                reelforge_raster::draw_image(under, layer, &m, shown, BlendMode::Normal, Sampling::Bilinear, None);
            }
        }
        Ok(())
    }
}

// ---------------------------------------------------------------- schema

/// The spec schema, with `Layer`, `EffectSpec` and `TransitionSpec` each extended by
/// a `oneOf` over the registered types (matched by `type`).
pub(crate) fn schema(reg: &Registry) -> serde_json::Value {
    use serde_json::{json, Map, Value};
    let mut root = reelforge_spec::schema();
    let mut defs = root.get("$defs").and_then(Value::as_object).cloned().unwrap_or_default();
    let branch = |name: &str, mut s: Value, defs: &mut Map<String, Value>| -> Value {
        if let Some(d) = s.get_mut("$defs").and_then(Value::as_object_mut).map(std::mem::take) {
            for (k, v) in d {
                defs.entry(k).or_insert(v);
            }
        }
        let obj = s.as_object_mut();
        let mut props = obj.as_ref().and_then(|o| o.get("properties")).cloned().unwrap_or_else(|| json!({}));
        if let Some(p) = props.as_object_mut() {
            p.insert("type".into(), json!({ "const": name }));
        }
        let required = obj.as_ref().and_then(|o| o.get("required")).cloned().unwrap_or_else(|| json!([]));
        let mut b = json!({ "properties": props, "required": ["type"] });
        if let (Some(r), Some(extra)) = (b["required"].as_array_mut(), required.as_array()) {
            r.extend(extra.iter().cloned());
        }
        b
    };
    let layers: Vec<Value> = reg.layers.iter().map(|(n, k)| branch(n, k.schema(), &mut defs)).collect();
    let effects: Vec<Value> = reg.effects.iter().map(|(n, k)| branch(n, k.schema(), &mut defs)).collect();
    let transitions: Vec<Value> = reg.transitions.iter().map(|(n, k)| branch(n, k.schema(), &mut defs)).collect();
    for (def, list) in [("Layer", layers), ("EffectSpec", effects), ("TransitionSpec", transitions)] {
        if let Some(d) = defs.get_mut(def) {
            let base = std::mem::take(d);
            *d = json!({ "allOf": [base, { "oneOf": list }] });
        }
    }
    root["$defs"] = Value::Object(defs);
    root
}

#[cfg(test)]
mod blur_tests {
    use super::blur_sigma;

    #[test]
    fn css_filter_blur_l_is_sigma() {
        assert_eq!(blur_sigma(3.0, 1.0), 3.0);
        assert_eq!(blur_sigma(3.0, 2.0), 6.0);
        assert_eq!(blur_sigma(-1.0, 1.0), 0.0);
    }
}
