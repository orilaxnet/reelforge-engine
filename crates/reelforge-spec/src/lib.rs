//! reelforge spec v0.1: a general declarative video composition.
//!
//! A spec is a tree of compositions; each composition is a stack of layers on a
//! timeline. Layer types, effects and transitions are open sets: the spec carries
//! their `type` name plus free parameters, and the implementation registered under
//! that name (see `reelforge-timeline`) parses them. `builtin` holds the typed
//! parameters of the types that ship with the engine. Nothing here knows about any
//! one product; a Ken Burns move is keyframed `scale` and `position`.
//!
//! Conventions: times are seconds (f64); lengths are pixels of the parent
//! composition; colours are straight (not premultiplied) sRGB RGBA in 0..1; the
//! first layer in a list is the bottom of the stack.
//!
//! Contract: INTERFACES.md.

#![deny(unsafe_code)]

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::PathBuf;

pub mod builtin;
mod de;
mod ease;
mod validate;

pub use de::from_params;
pub use validate::migrate;

pub const SCHEMA_VERSION: &str = "0.1";

/// `[x, y]`.
pub type Vec2 = [f32; 2];
/// Straight sRGB `[r, g, b, a]`, each 0..1.
pub type Color = [f32; 4];
/// Free parameters of a registered type, parsed by its implementation.
pub type Params = serde_json::Map<String, serde_json::Value>;

// ---------------------------------------------------------------- errors

/// The one error type of every reelforge crate.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum Error {
    /// Invalid spec. `path` is a JSON pointer into the spec, e.g. `/root/layers/3/transform/scale`.
    #[error("spec {path}: {msg}")]
    Spec { path: String, msg: String },
    #[error("{path}: {source}")]
    Io { path: PathBuf, source: std::io::Error },
    #[error("decode {what}: {msg}")]
    Decode { what: String, msg: String },
    #[error("font {family}: {msg}")]
    Font { family: String, msg: String },
    #[error("encoder {backend}: {msg}")]
    Encode { backend: String, msg: String },
    #[error("mux: {0}")]
    Mux(String),
    /// A registered name that does not exist, or a feature not compiled in.
    #[error("unsupported: {0}")]
    Unsupported(String),
    /// A bug: an invariant inside the engine broke.
    #[error("internal: {0}")]
    Internal(String),
}

pub type Result<T, E = Error> = std::result::Result<T, E>;

impl Error {
    pub fn spec(path: impl Into<String>, msg: impl Into<String>) -> Self {
        Error::Spec { path: path.into(), msg: msg.into() }
    }
    pub fn io(path: impl Into<PathBuf>, source: std::io::Error) -> Self {
        Error::Io { path: path.into(), source }
    }
}

// ---------------------------------------------------------------- top level

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Spec {
    /// Must be "0.1".
    pub schema_version: String,
    pub canvas: Canvas,
    #[serde(default)]
    pub output: Output,
    #[serde(default)]
    pub fonts: Vec<FontFace>,
    /// Families tried in order for code points the requested family lacks.
    #[serde(default)]
    pub font_fallback: Vec<String>,
    /// Asset key -> path (relative paths resolve against the spec file's directory).
    #[serde(default)]
    pub assets: BTreeMap<String, String>,
    /// Reusable compositions, referenced by `composition` layers.
    #[serde(default)]
    pub compositions: BTreeMap<String, Composition>,
    /// The top-level composition; its size defaults to the canvas.
    pub root: Composition,
    #[serde(default)]
    pub audio: Vec<AudioTrack>,
    #[serde(default)]
    pub metadata: BTreeMap<String, String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Canvas {
    pub w: u32,
    pub h: u32,
    pub fps: Rational,
    /// Defaults to the root composition's duration.
    #[serde(default)]
    pub duration: Option<f64>,
    #[serde(default = "opaque_black")]
    pub background: Color,
}

/// A frame rate or time base: `30`, `"30000/1001"`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(try_from = "RationalRepr", into = "RationalRepr")]
#[schemars(with = "RationalRepr")]
pub struct Rational {
    pub num: u32,
    pub den: u32,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[serde(untagged)]
enum RationalRepr {
    Int(u32),
    Frac(String),
}

impl TryFrom<RationalRepr> for Rational {
    type Error = String;
    fn try_from(r: RationalRepr) -> Result<Self, String> {
        let (num, den) = match r {
            RationalRepr::Int(n) => (n, 1),
            RationalRepr::Frac(s) => {
                let (a, b) = s.split_once('/').ok_or_else(|| format!("expected \"num/den\", got {s:?}"))?;
                (a.trim().parse().map_err(|e| format!("{e}"))?, b.trim().parse().map_err(|e| format!("{e}"))?)
            }
        };
        if num == 0 || den == 0 {
            return Err("rational must be positive".into());
        }
        Ok(Rational { num, den })
    }
}

impl From<Rational> for RationalRepr {
    fn from(r: Rational) -> Self {
        if r.den == 1 { RationalRepr::Int(r.num) } else { RationalRepr::Frac(format!("{}/{}", r.num, r.den)) }
    }
}

impl Rational {
    pub fn as_f64(self) -> f64 {
        self.num as f64 / self.den as f64
    }
    /// Time of frame `i` in seconds, exact for fractional rates.
    pub fn frame_time(self, i: u64) -> f64 {
        i as f64 * self.den as f64 / self.num as f64
    }
}

// ---------------------------------------------------------------- compositions and layers

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Composition {
    /// Defaults to the canvas size.
    #[serde(default)]
    pub size: Option<[u32; 2]>,
    pub duration: f64,
    /// Transparent when absent.
    #[serde(default)]
    pub background: Option<Anim<Color>>,
    /// Bottom first.
    pub layers: Vec<Layer>,
}

/// Common properties of every layer; `params` belong to the registered `type`.
/// Deserialised by hand (`de.rs`): known keys are typed, every other key goes to `params`.
#[derive(Debug, Clone, Serialize, JsonSchema)]
pub struct Layer {
    /// Unique within its composition; needed to be a parent or a matte.
    #[serde(default)]
    pub id: Option<String>,
    /// Registered layer type: image, video, solid, shape, gradient, text, composition,
    /// adjustment, null, or any name registered by an extension.
    #[serde(rename = "type")]
    pub kind: String,
    /// Composition time at which layer-local time is 0.
    #[serde(default)]
    pub start: f64,
    /// Composition time the layer becomes visible (default `start`).
    #[serde(default)]
    pub in_point: Option<f64>,
    /// Composition time the layer stops being visible, exclusive (default: the end of
    /// its intrinsic duration, else the end of the composition).
    #[serde(default)]
    pub out_point: Option<f64>,
    /// Layer-local time = (composition time - start) * speed.
    #[serde(default = "one_f64")]
    pub speed: f64,
    /// Loop sources that have an intrinsic duration (video, nested composition).
    #[serde(default, rename = "loop")]
    pub looping: bool,
    #[serde(default = "yes")]
    pub visible: bool,
    /// Id of a layer in the same composition whose transform this one inherits.
    #[serde(default)]
    pub parent: Option<String>,
    #[serde(default)]
    pub transform: Transform,
    #[serde(default = "opaque")]
    pub opacity: Anim<f32>,
    #[serde(default)]
    pub blend: BlendMode,
    /// Applied in order to the layer's pixels, before masks and blending.
    #[serde(default)]
    pub effects: Vec<EffectSpec>,
    #[serde(default)]
    pub masks: Vec<Mask>,
    /// Use another layer of the same composition as this layer's matte; the matte
    /// layer is then not drawn on its own.
    #[serde(default)]
    pub matte: Option<Matte>,
    /// Runs over the first `duration` seconds after `in_point`.
    #[serde(default)]
    pub transition_in: Option<TransitionSpec>,
    /// Runs over the last `duration` seconds before `out_point`.
    #[serde(default)]
    pub transition_out: Option<TransitionSpec>,
    #[serde(flatten)]
    pub params: Params,
}

/// Maps layer content space to the parent composition:
/// p_parent = position + R(rotation) * K(skew) * S(scale) * (p_content - anchor * content_size).
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Transform {
    /// Fraction of the content box, `[0.5, 0.5]` = centre.
    #[serde(default = "centre")]
    pub anchor: Anim<Vec2>,
    /// Parent-composition pixels; `None` = the parent's centre.
    #[serde(default)]
    pub position: Option<Anim<Vec2>>,
    #[serde(default = "unit_scale")]
    pub scale: Anim<Vec2>,
    /// Degrees, clockwise.
    #[serde(default = "zero_f32")]
    pub rotation: Anim<f32>,
    /// Degrees.
    #[serde(default = "zero_f32")]
    pub skew: Anim<f32>,
    #[serde(default = "zero_f32")]
    pub skew_axis: Anim<f32>,
}

impl Default for Transform {
    fn default() -> Self {
        Transform {
            anchor: centre(),
            position: None,
            scale: unit_scale(),
            rotation: zero_f32(),
            skew: zero_f32(),
            skew_axis: zero_f32(),
        }
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "kebab-case")]
pub enum BlendMode {
    #[default]
    Normal,
    Multiply,
    Screen,
    Overlay,
    Darken,
    Lighten,
    Add,
    ColorDodge,
    ColorBurn,
    HardLight,
    SoftLight,
    Difference,
    Exclusion,
}

/// An effect in a layer's chain. Deserialised by hand (`de.rs`).
#[derive(Debug, Clone, Serialize, JsonSchema)]
pub struct EffectSpec {
    /// Registered effect: blur, color-matrix, levels, curves, lut3d, vignette,
    /// drop-shadow, sharpen, noise, or an extension's name.
    #[serde(rename = "type")]
    pub kind: String,
    #[serde(default = "yes")]
    pub enabled: bool,
    #[serde(flatten)]
    pub params: Params,
}

/// A layer's entry or exit transition. Deserialised by hand (`de.rs`).
#[derive(Debug, Clone, Serialize, JsonSchema)]
pub struct TransitionSpec {
    /// Registered transition: crossfade, dip, wipe, slide, push, zoom, or an extension's name.
    #[serde(rename = "type")]
    pub kind: String,
    /// Seconds.
    pub duration: f64,
    #[serde(default)]
    pub ease: Ease,
    #[serde(flatten)]
    pub params: Params,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Mask {
    pub shape: Shape,
    #[serde(default = "zero_f32")]
    pub feather: Anim<f32>,
    #[serde(default)]
    pub invert: bool,
    #[serde(default)]
    pub mode: MaskMode,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "kebab-case")]
pub enum MaskMode {
    #[default]
    Add,
    Subtract,
    Intersect,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Matte {
    /// Id of the matte layer.
    pub layer: String,
    pub mode: MatteMode,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "kebab-case")]
pub enum MatteMode {
    Alpha,
    AlphaInverted,
    Luma,
    LumaInverted,
}

/// A geometric shape in layer content pixels.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "kind", rename_all = "kebab-case")]
pub enum Shape {
    /// `[x, y, w, h]`.
    Rect {
        rect: Anim<[f32; 4]>,
        #[serde(default = "zero_f32")]
        radius: Anim<f32>,
    },
    /// Bounding box `[x, y, w, h]`.
    Ellipse { rect: Anim<[f32; 4]> },
    /// SVG path data.
    Path { d: String },
}

/// How an area is painted.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "kebab-case")]
pub enum Paint {
    Solid(Anim<Color>),
    Gradient(Gradient),
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Gradient {
    pub kind: GradientKind,
    /// Linear: start point; radial/conic: centre. Content pixels.
    pub from: Anim<Vec2>,
    /// Linear: end point; radial: a point on the end circle; conic: the 0-degree direction.
    pub to: Anim<Vec2>,
    pub stops: Vec<GradientStop>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "kebab-case")]
pub enum GradientKind {
    Linear,
    Radial,
    Conic,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct GradientStop {
    /// 0..1.
    pub at: f32,
    pub color: Anim<Color>,
}

// ---------------------------------------------------------------- animation

/// A property: a static value, or `{"keys": [...]}`. Deserialised by hand (`de.rs`)
/// so errors point inside the value instead of "no untagged variant matched".
#[derive(Debug, Clone, Serialize, JsonSchema)]
#[serde(untagged)]
pub enum Anim<T> {
    /// A constant.
    Static(T),
    /// Keyframed.
    Keyed(Keyframes<T>),
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Keyframes<T> {
    /// Sorted by `t`; the value holds before the first and after the last key.
    pub keys: Vec<Keyframe<T>>,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields, bound(deserialize = "T: Deserialize<'de>"))]
pub struct Keyframe<T> {
    /// Layer-local seconds.
    pub t: f64,
    pub v: T,
    /// Ease of the segment from this key to the next.
    #[serde(default)]
    pub ease: Ease,
    /// Motion path: absolute Bezier control point leaving this key. With it (or the
    /// next key's `in_ctrl`) the segment is a cubic Bezier travelled at constant speed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub out_ctrl: Option<T>,
    /// Motion path: absolute Bezier control point arriving at this key.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub in_ctrl: Option<T>,
}

/// Unit variants are strings (`"out-cubic"`); the rest are objects
/// (`{"cubic-bezier": [x1, y1, x2, y2]}`, `{"spring": {...}}`, `{"steps": {...}}`).
#[derive(Debug, Clone, Copy, Default, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "kebab-case")]
pub enum Ease {
    #[default]
    Linear,
    /// Keep this key's value until the next key.
    Hold,
    /// CSS `ease`.
    Ease,
    EaseIn,
    EaseOut,
    EaseInOut,
    InQuad,
    OutQuad,
    InOutQuad,
    InCubic,
    OutCubic,
    InOutCubic,
    InQuart,
    OutQuart,
    InOutQuart,
    InExpo,
    OutExpo,
    InOutExpo,
    CubicBezier([f32; 4]),
    /// Damped spring from 0 to 1 over the segment (the segment length is the settle time).
    Spring { stiffness: f32, damping: f32, mass: f32 },
    Steps {
        n: u32,
        #[serde(default)]
        jump: StepJump,
    },
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "kebab-case")]
pub enum StepJump {
    Start,
    #[default]
    End,
    None,
    Both,
}

/// Values that can be interpolated.
pub trait Lerp: Clone {
    /// `self` at `p = 0`, `other` at `p = 1`; `p` may leave 0..1 (overshoot).
    fn lerp(&self, other: &Self, p: f32) -> Self;
    /// Euclidean distance, used to move along motion paths at constant speed.
    /// `0` (the default) means "no metric": paths then follow the curve parameter.
    fn distance(&self, other: &Self) -> f32 {
        let _ = other;
        0.0
    }
    /// False for NaN or infinite components (rejected by validation).
    fn is_finite(&self) -> bool {
        true
    }
}

impl Lerp for f32 {
    fn lerp(&self, o: &Self, p: f32) -> Self {
        self + (o - self) * p
    }
    fn distance(&self, o: &Self) -> f32 {
        (o - self).abs()
    }
    fn is_finite(&self) -> bool {
        f32::is_finite(*self)
    }
}

impl Lerp for f64 {
    fn lerp(&self, o: &Self, p: f32) -> Self {
        self + (o - self) * p as f64
    }
    fn distance(&self, o: &Self) -> f32 {
        (o - self).abs() as f32
    }
    fn is_finite(&self) -> bool {
        f64::is_finite(*self)
    }
}

impl<const N: usize> Lerp for [f32; N] {
    fn lerp(&self, o: &Self, p: f32) -> Self {
        std::array::from_fn(|i| self[i] + (o[i] - self[i]) * p)
    }
    fn distance(&self, o: &Self) -> f32 {
        self.iter().zip(o).map(|(a, b)| (b - a) * (b - a)).sum::<f32>().sqrt()
    }
    fn is_finite(&self) -> bool {
        self.iter().all(|v| v.is_finite())
    }
}

impl<T> Anim<T> {
    /// True for a plain value or at most one key.
    pub fn is_static(&self) -> bool {
        match self {
            Anim::Static(_) => true,
            Anim::Keyed(k) => k.keys.len() <= 1,
        }
    }
}

// ---------------------------------------------------------------- fonts

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct FontFace {
    pub family: String,
    /// TTF/OTF/TTC/WOFF/WOFF2 files: asset keys or paths. Several files of one family
    /// (weights, styles, unicode-range splits) are merged by coverage.
    pub files: Vec<String>,
    /// Face index inside a TTC.
    #[serde(default)]
    pub index: u32,
}

// ---------------------------------------------------------------- audio

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct AudioTrack {
    #[serde(default)]
    pub id: Option<String>,
    /// Decibels, keyframable on composition time.
    #[serde(default = "zero_f32")]
    pub gain_db: Anim<f32>,
    pub clips: Vec<AudioClip>,
    /// Lower this track while another one is audible.
    #[serde(default)]
    pub duck: Option<Duck>,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct AudioClip {
    /// Asset key.
    pub asset: String,
    /// Composition time the clip starts.
    #[serde(default)]
    pub start: f64,
    /// Offset into the source, seconds.
    #[serde(default)]
    pub trim_in: f64,
    #[serde(default)]
    pub trim_out: Option<f64>,
    #[serde(default = "zero_f32")]
    pub gain_db: Anim<f32>,
    #[serde(default)]
    pub fade_in: f64,
    #[serde(default)]
    pub fade_out: f64,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Duck {
    /// Id of the track that triggers ducking.
    pub under: String,
    pub amount_db: f32,
    #[serde(default = "duck_attack")]
    pub attack: f64,
    #[serde(default = "duck_release")]
    pub release: f64,
}

// ---------------------------------------------------------------- output

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Output {
    #[serde(default)]
    pub container: Container,
    #[serde(default)]
    pub video: VideoOutput,
    /// No audio stream when absent or when the spec has no audio tracks.
    #[serde(default)]
    pub audio: Option<AudioOutput>,
    /// MP4/MOV: index before the media data.
    #[serde(default = "yes")]
    pub faststart: bool,
    /// Chapter marks (container chapters), ascending by `start`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub chapters: Vec<Chapter>,
}

/// A chapter mark in the output container.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Chapter {
    /// Output seconds the chapter starts at.
    pub start: f64,
    /// Display title.
    pub title: String,
}

impl Default for Output {
    fn default() -> Self {
        Output { container: Container::default(), video: VideoOutput::default(), audio: None, faststart: true, chapters: Vec::new() }
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "kebab-case")]
pub enum Container {
    #[default]
    Mp4,
    Mov,
    Mkv,
    Webm,
    /// `out` is a printf pattern, e.g. `frames/%05d.png`.
    PngSequence,
    JpegSequence,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct VideoOutput {
    /// Registered encoder: openh264, rav1e, ffmpeg, image (PNG/JPEG sequences), null, or an extension's name.
    #[serde(default = "default_encoder")]
    pub encoder: String,
    /// Target bits per second.
    #[serde(default)]
    pub bitrate: Option<u32>,
    /// Constant-quality value in the encoder's own scale (x264 CRF, rav1e quantizer,
    /// JPEG quality 1..=100 for `image`). `crf` is an alias.
    #[serde(default, alias = "crf")]
    pub quality: Option<f32>,
    /// ffmpeg codec (`ffmpeg` encoder only); default libx264. `params.codec` also works
    /// and wins when both are set.
    #[serde(default)]
    pub codec: Option<String>,
    /// ffmpeg preset (`ffmpeg` encoder only); default veryfast.
    #[serde(default)]
    pub preset: Option<String>,
    /// Maximum seconds between keyframes.
    #[serde(default = "two")]
    pub keyframe_interval: f64,
    #[serde(default)]
    pub pixel_format: PixelFormat,
    #[serde(default)]
    pub color: ColorTags,
    /// Backend-specific options, e.g. {"preset": "veryfast", "speed": "10"}.
    #[serde(default)]
    pub params: BTreeMap<String, String>,
}

impl Default for VideoOutput {
    fn default() -> Self {
        VideoOutput {
            encoder: default_encoder(),
            bitrate: None,
            quality: None,
            codec: None,
            preset: None,
            keyframe_interval: 2.0,
            pixel_format: PixelFormat::default(),
            color: ColorTags::default(),
            params: BTreeMap::new(),
        }
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "kebab-case")]
pub enum PixelFormat {
    /// 8-bit 4:2:0 (every encoder).
    #[default]
    Yuv420p,
    /// 8-bit 4:4:4 (`ffmpeg` encoder).
    Yuv444p,
    /// 10-bit 4:2:0, little endian (`ffmpeg` encoder; the codec must allow it).
    Yuv420p10le,
    /// 10-bit 4:4:4, little endian (`ffmpeg` encoder).
    Yuv444p10le,
    /// 10-bit 4:4:4 with alpha: ProRes 4444 with alpha, VP9 alpha (`ffmpeg` encoder).
    Yuva444p10le,
}

impl PixelFormat {
    /// ffmpeg's name for the format.
    pub fn ffmpeg_name(self) -> &'static str {
        match self {
            PixelFormat::Yuv420p => "yuv420p",
            PixelFormat::Yuv444p => "yuv444p",
            PixelFormat::Yuv420p10le => "yuv420p10le",
            PixelFormat::Yuv444p10le => "yuv444p10le",
            PixelFormat::Yuva444p10le => "yuva444p10le",
        }
    }
    /// Whether the format carries an alpha plane.
    pub fn has_alpha(self) -> bool {
        matches!(self, PixelFormat::Yuva444p10le)
    }
}

impl Container {
    /// An image sequence: `out` is a printf pattern, one file per frame.
    pub fn is_sequence(self) -> bool {
        matches!(self, Container::PngSequence | Container::JpegSequence)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct AudioOutput {
    /// Registered audio encoder, e.g. ffmpeg-aac, opus.
    pub encoder: String,
    #[serde(default)]
    pub bitrate: Option<u32>,
    #[serde(default = "rate_48k")]
    pub sample_rate: u32,
    #[serde(default = "stereo")]
    pub channels: u16,
}

/// Colour signalling and the RGB -> YUV conversion used. Default BT.709 limited.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ColorTags {
    #[serde(default)]
    pub matrix: Matrix,
    #[serde(default)]
    pub range: Range,
    #[serde(default)]
    pub primaries: Primaries,
    #[serde(default)]
    pub transfer: Transfer,
}

impl Default for ColorTags {
    fn default() -> Self {
        ColorTags { matrix: Matrix::Bt709, range: Range::Limited, primaries: Primaries::Bt709, transfer: Transfer::Bt709 }
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "kebab-case")]
pub enum Matrix {
    #[default]
    Bt709,
    Bt601,
    Bt2020nc,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "kebab-case")]
pub enum Range {
    #[default]
    Limited,
    Full,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "kebab-case")]
pub enum Primaries {
    #[default]
    Bt709,
    Bt601,
    Bt2020,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "kebab-case")]
pub enum Transfer {
    #[default]
    Bt709,
    Srgb,
    Pq,
    Hlg,
}

// ---------------------------------------------------------------- entry points

impl Spec {
    /// Parse, migrate `schema_version`, validate; errors carry a JSON pointer.
    pub fn from_json(text: &str) -> Result<Spec> {
        let mut value: serde_json::Value = serde_json::from_str(text).map_err(|e| {
            Error::spec("", format!("invalid JSON at line {} column {}: {e}", e.line(), e.column()))
        })?;
        migrate(&mut value)?;
        let spec: Spec = de::from_value(value)?;
        spec.validate()?;
        Ok(spec)
    }

    pub fn duration(&self) -> f64 {
        self.canvas.duration.unwrap_or(self.root.duration)
    }

    pub fn frame_count(&self) -> u64 {
        (self.duration() * self.canvas.fps.as_f64()).round() as u64
    }
}

/// JSON schema of the spec. Built-in layer/effect/transition parameters are added
/// by the timeline's registry (`Registry::schema`).
pub fn schema() -> serde_json::Value {
    serde_json::to_value(schemars::schema_for!(Spec)).expect("schema serialises")
}

// ---------------------------------------------------------------- serde defaults

fn opaque_black() -> Color {
    [0.0, 0.0, 0.0, 1.0]
}
fn one_f64() -> f64 {
    1.0
}
fn two() -> f64 {
    2.0
}
fn yes() -> bool {
    true
}
fn opaque() -> Anim<f32> {
    Anim::Static(1.0)
}
fn zero_f32() -> Anim<f32> {
    Anim::Static(0.0)
}
fn centre() -> Anim<Vec2> {
    Anim::Static([0.5, 0.5])
}
fn unit_scale() -> Anim<Vec2> {
    Anim::Static([1.0, 1.0])
}
fn duck_attack() -> f64 {
    0.08
}
fn duck_release() -> f64 {
    0.3
}
fn default_encoder() -> String {
    "openh264".into()
}
fn rate_48k() -> u32 {
    48_000
}
fn stereo() -> u16 {
    2
}
