//! The composition tree on a timeline: validates a spec against the registries,
//! answers "what is drawn at frame i" as a flat draw list, and executes draw lists
//! (`Renderer`). Layer types, effects and transitions are traits registered by name.
//!
//! Contract: INTERFACES.md.

#![deny(unsafe_code)]
#![warn(missing_docs)]

use reelforge_raster::{Affine, IRect, PaintSample, PlateRequest, RgbaPremul, Sampling, ShapeSample};
use reelforge_spec::{BlendMode, Color, MatteMode, Params, Result, Spec};
use reelforge_text::TextState;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

pub mod kinds;
mod pixels;
mod render;
mod tree;

pub use render::{Backend, RasterBackend, Renderer, Scratch};
pub use tree::Timeline;

// ---------------------------------------------------------------- extension traits

/// A layer type, registered under `name()` (the spec's `type`).
pub trait LayerKind: Send + Sync {
    /// The spec's `type` value.
    fn name(&self) -> &'static str;
    /// JSON schema of the type-specific parameters.
    fn schema(&self) -> serde_json::Value;
    /// Parse and validate once. `path` is the layer's JSON pointer, for errors.
    fn parse(&self, params: &Params, path: &str) -> Result<Box<dyn LayerSource>>;
}

/// One parsed layer's content. Everything is in layer content pixels and
/// layer-local seconds; the timeline applies transform, opacity, effects, masks,
/// mattes, transitions and blending around what `emit` produces.
pub trait LayerSource: Send + Sync {
    /// Sources to load before frame 0 (photos, fonts, LUTs, video).
    fn resources(&self, ctx: &ResourceCtx) -> Vec<ResourceReq> {
        let _ = ctx;
        Vec::new()
    }
    /// Seconds, for sources that have one (video, nested composition).
    fn intrinsic_duration(&self) -> Option<f64> {
        None
    }
    /// Like `intrinsic_duration`, for sources that need the spec to know it (a nested
    /// composition's duration lives in `Spec::compositions`). The timeline calls this.
    fn intrinsic_duration_in(&self, ctx: &ResourceCtx) -> Option<f64> {
        let _ = ctx;
        self.intrinsic_duration()
    }
    /// Ids of `Spec::compositions` this source draws, so the timeline can check that
    /// they exist and that nesting has no cycle.
    fn compositions(&self) -> Vec<String> {
        Vec::new()
    }
    /// The content box at time `t`.
    fn content_size(&self, t: f64, ctx: &EmitCtx) -> (f32, f32);
    /// Append the drawing of this layer at time `t`; `to_device` maps content pixels
    /// to device pixels.
    fn emit(&self, t: f64, to_device: &Affine, ctx: &EmitCtx, out: &mut Vec<DrawOp>) -> Result<()>;
    /// An adjustment layer applies its effects to everything below instead of drawing.
    fn is_adjustment(&self) -> bool {
        false
    }
}

/// An effect type, registered under `name()` (the effect's `type`).
pub trait EffectKind: Send + Sync {
    /// The spec's `type` value.
    fn name(&self) -> &'static str;
    /// JSON schema of the effect's parameters.
    fn schema(&self) -> serde_json::Value;
    /// Parse and validate once. `path` is the effect's JSON pointer, for errors.
    fn parse(&self, params: &Params, path: &str) -> Result<Arc<dyn Effect>>;
}

/// A pixel effect on a layer's (premultiplied) pixels.
pub trait Effect: Send + Sync {
    /// Pixels the effect can reach outside the input (blur, shadow), at `t`.
    fn margin(&self, t: f64) -> f32 {
        let _ = t;
        0.0
    }
    /// `device_scale` converts spec pixels (e.g. a blur radius) to device pixels.
    fn apply(&self, t: f64, img: &mut RgbaPremul, device_scale: f32) -> Result<()>;
}

/// A transition type, registered under `name()` (the transition's `type`).
pub trait TransitionKind: Send + Sync {
    /// The spec's `type` value.
    fn name(&self) -> &'static str;
    /// JSON schema of the transition's parameters (besides `type`, `duration`, `ease`).
    fn schema(&self) -> serde_json::Value;
    /// Parse and validate once. `path` is the transition's JSON pointer, for errors.
    fn parse(&self, params: &Params, path: &str) -> Result<Arc<dyn Transition>>;
}

/// Which end of a layer's life a transition runs at.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TransitionDir {
    /// The layer is arriving: `progress` 0 -> 1 over `transition_in.duration`.
    In,
    /// The layer is leaving: `progress` 0 -> 1 over `transition_out.duration`.
    Out,
}

/// Composites a layer's finished pixels onto what is below it, during a transition.
pub trait Transition: Send + Sync {
    /// `progress` is eased. `under` is the stack below; write the result into it.
    fn apply(&self, progress: f32, dir: TransitionDir, layer: &RgbaPremul, under: &mut RgbaPremul) -> Result<()>;
}

/// Name -> implementation. `builtin()` registers everything the engine ships;
/// extensions call `register_*` before `Timeline::build`.
pub struct Registry {
    /// Layer types by name.
    pub layers: BTreeMap<String, Arc<dyn LayerKind>>,
    /// Effects by name.
    pub effects: BTreeMap<String, Arc<dyn EffectKind>>,
    /// Transitions by name.
    pub transitions: BTreeMap<String, Arc<dyn TransitionKind>>,
}

impl Registry {
    /// Nothing registered.
    pub fn empty() -> Self {
        Registry { layers: BTreeMap::new(), effects: BTreeMap::new(), transitions: BTreeMap::new() }
    }
    /// Layers image, solid, shape, gradient, text, composition, null, adjustment;
    /// effects blur, color-matrix, drop-shadow; transitions cut, crossfade, dip, wipe,
    /// slide, push, zoom.
    pub fn builtin() -> Self {
        kinds::builtin()
    }
    /// Add or replace a layer type.
    pub fn register_layer(&mut self, kind: Arc<dyn LayerKind>) {
        self.layers.insert(kind.name().to_string(), kind);
    }
    /// Add or replace an effect.
    pub fn register_effect(&mut self, kind: Arc<dyn EffectKind>) {
        self.effects.insert(kind.name().to_string(), kind);
    }
    /// Add or replace a transition.
    pub fn register_transition(&mut self, kind: Arc<dyn TransitionKind>) {
        self.transitions.insert(kind.name().to_string(), kind);
    }
    /// The spec schema with every registered type's parameters (oneOf by `type`).
    pub fn schema(&self) -> serde_json::Value {
        kinds::schema(self)
    }
}

// ---------------------------------------------------------------- resources

/// What a source may consult when it lists its resources.
pub struct ResourceCtx<'a> {
    /// The whole spec.
    pub spec: &'a Spec,
    /// Relative asset paths resolve against this.
    pub base_dir: &'a Path,
    /// Size of the composition the layer lives in.
    pub comp_size: (f32, f32),
    /// Largest content-to-device scale this layer is drawn at over its life (measured
    /// by the timeline over every frame; 1 before measuring or if never visible).
    pub max_device_scale: f32,
}

impl ResourceCtx<'_> {
    /// Path of an asset key, resolved against the spec's directory.
    pub fn asset_path(&self, key: &str) -> Option<PathBuf> {
        self.spec.assets.get(key).map(|p| self.base_dir.join(p))
    }
}

/// Something to load once before rendering. Equal requests are loaded once.
#[derive(Clone, Debug, PartialEq)]
pub enum ResourceReq {
    /// A still image, decoded once and turned into a plate.
    Image {
        /// Asset key.
        asset: String,
        /// How to fit and pre-scale it.
        plate: PlateRequest,
    },
    /// One frame of an image sequence: a still file decoded on first use, not before
    /// frame 0 (a sequence holds thousands; `Renderer::new` only checks it exists).
    Frame {
        /// The file.
        path: PathBuf,
        /// How to fit and pre-scale it.
        plate: PlateRequest,
    },
    /// A video clip (not in v0.1: `Renderer::new` returns `Unsupported`).
    Video {
        /// Asset key.
        asset: String,
    },
    /// A .cube LUT (not in v0.1).
    Lut {
        /// Asset key.
        asset: String,
    },
}

impl ResourceReq {
    /// The asset key every request names.
    pub fn asset(&self) -> &str {
        match self {
            ResourceReq::Image { asset, .. } | ResourceReq::Video { asset } | ResourceReq::Lut { asset } => asset,
            ResourceReq::Frame { path, .. } => path.to_str().unwrap_or(""),
        }
    }
}

/// Index into the loaded resources, handed out by the timeline.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct ResourceId(pub u32);

// ---------------------------------------------------------------- draw lists

/// One drawing step in device pixels. Groups nest: everything between `BeginGroup`
/// and `EndGroup` is drawn into an offscreen buffer, then effects, mask, matte and
/// transition are applied and the buffer is blended down.
#[derive(Clone, Debug)]
pub enum DrawOp {
    /// Replace every pixel of the current target with a straight colour.
    Clear(Color),
    /// Draw an image plate. `plate_to_device` maps the layer's *content* pixels to
    /// device pixels; the renderer prepends `Plate::to_content`, which is only known
    /// once the plate exists.
    Image {
        /// The loaded plate.
        plate: ResourceId,
        /// Content pixels -> device pixels (see above).
        plate_to_device: Affine,
        /// 0..1.
        opacity: f32,
        /// How it combines with the target.
        blend: BlendMode,
        /// Resampling filter.
        sampling: Sampling,
    },
    /// Draw a text block; the plate comes from the renderer's cache by `state.key()`.
    Text {
        /// Every text property, sampled.
        state: Arc<TextState>,
        /// Layout-box pixels -> device pixels.
        content_to_device: Affine,
        /// 0..1.
        opacity: f32,
        /// How it combines with the target.
        blend: BlendMode,
    },
    /// Fill a shape with a paint, both in content pixels.
    Fill {
        /// The area, in content pixels.
        shape: ShapeSample,
        /// What it is filled with, in content pixels.
        paint: PaintSample,
        /// Content pixels -> device pixels.
        content_to_device: Affine,
        /// 0..1.
        opacity: f32,
        /// How it combines with the target.
        blend: BlendMode,
    },
    /// Start drawing into a fresh offscreen buffer.
    BeginGroup(Group),
    /// Finish the innermost group and blend it down.
    EndGroup,
}

/// An offscreen layer: what happens to it between `BeginGroup` and blending down.
#[derive(Clone)]
pub struct Group {
    /// Device-pixel bounds of the offscreen buffer (`None` = the whole canvas).
    pub bounds: Option<IRect>,
    /// Applied when blending down, 0..1.
    pub opacity: f32,
    /// How the group combines with what is below.
    pub blend: BlendMode,
    /// Layer-local time, for effects.
    pub t: f64,
    /// Content-to-device scale of the layer (converts effect sizes).
    pub device_scale: f32,
    /// Applied in order to the finished buffer.
    pub effects: Vec<Arc<dyn Effect>>,
    /// Shapes in layer content pixels (mapped by `mask_to_device`) with feather in
    /// device pixels, invert and mode, applied in order.
    pub masks: Vec<(ShapeSample, f32, bool, reelforge_spec::MaskMode)>,
    /// Content-to-device map of the masks.
    pub mask_to_device: Affine,
    /// This group is the matte for the next group at the same level.
    pub is_matte: Option<MatteMode>,
    /// A running transition: implementation, eased progress, direction. It replaces
    /// the normal blend.
    pub transition: Option<(Arc<dyn Transition>, f32, TransitionDir)>,
    /// Adjustment group: effects apply to the backdrop, nothing is drawn.
    pub adjustment: bool,
}

/// Everything frame `frame` draws, in order.
#[derive(Debug)]
pub struct DrawList {
    /// The frame index.
    pub frame: u64,
    /// Root-composition seconds.
    pub t: f64,
    /// The drawing steps.
    pub ops: Vec<DrawOp>,
}

impl std::fmt::Debug for Group {
    /// Effects and transitions are trait objects: printed as counts / direction and progress.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Group")
            .field("bounds", &self.bounds)
            .field("opacity", &self.opacity)
            .field("blend", &self.blend)
            .field("t", &self.t)
            .field("device_scale", &self.device_scale)
            .field("effects", &self.effects.len())
            .field("masks", &self.masks)
            .field("mask_to_device", &self.mask_to_device)
            .field("is_matte", &self.is_matte)
            .field("transition", &self.transition.as_ref().map(|(_, p, d)| (d, p)))
            .field("adjustment", &self.adjustment)
            .finish()
    }
}

/// What a source may consult while emitting.
pub struct EmitCtx<'a> {
    /// The timeline (fonts, nested compositions).
    pub timeline: &'a Timeline,
    /// Size of the composition the layer lives in.
    pub comp_size: (f32, f32),
    /// The ids of this layer's `resources()`, in the order it listed them.
    pub resources: &'a [ResourceId],
    /// True while the timeline measures device scales at build time: only image
    /// ops matter then, and sources may skip expensive work.
    pub scan: bool,
}

