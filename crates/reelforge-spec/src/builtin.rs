//! Typed parameters of the layer types, effects and transitions that ship with the
//! engine. A registered implementation deserialises `Layer::params` (etc.) into one
//! of these; extensions define their own.

use crate::{Anim, Color, Gradient, Paint, Shape, Vec2};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

// ---------------------------------------------------------------- layers

/// `type: "image"`. Content box = `size` (default: the parent composition's size).
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ImageParams {
    pub asset: String,
    #[serde(default)]
    pub size: Option<Vec2>,
    #[serde(default)]
    pub fit: Fit,
    /// object-position, percent of the free space.
    #[serde(default = "half")]
    pub object_position: Vec2,
    /// Source crop `[x, y, w, h]` in source pixels, applied before fitting.
    #[serde(default)]
    pub crop: Option<Anim<[f32; 4]>>,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "kebab-case")]
pub enum Fit {
    /// Fill the box, cropping.
    #[default]
    Cover,
    /// Whole source inside the box.
    Contain,
    /// Stretch to the box.
    Fill,
    /// Source pixels 1:1.
    None,
}

/// `type: "video"`.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct VideoParams {
    pub asset: String,
    #[serde(default)]
    pub size: Option<Vec2>,
    #[serde(default)]
    pub fit: Fit,
    #[serde(default = "half")]
    pub object_position: Vec2,
    #[serde(default)]
    pub trim_in: f64,
    #[serde(default)]
    pub trim_out: Option<f64>,
}

/// `type: "image-sequence"`: numbered still frames played at `fps` (frames rendered by
/// another program, e.g. a ray tracer). `frames` is an asset key or a path whose `{n}`
/// (or a printf-style `%0Nd`) is the frame number, from `start` to `start + count - 1`.
/// Frame `i` shows over `[i / fps, (i + 1) / fps)` of the layer's local time; the last
/// one holds. Frames are decoded when first drawn (not all before frame 0) and kept in
/// the bounded plate cache.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ImageSequenceParams {
    pub frames: String,
    pub count: u32,
    pub fps: f64,
    #[serde(default)]
    pub start: u32,
    #[serde(default)]
    pub size: Option<Vec2>,
    #[serde(default)]
    pub fit: Fit,
    #[serde(default = "half")]
    pub object_position: Vec2,
}

/// `type: "solid"`: fills its box (default: the parent composition).
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SolidParams {
    pub color: Anim<Color>,
    #[serde(default)]
    pub size: Option<Vec2>,
}

/// `type: "shape"`.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ShapeParams {
    pub shape: Shape,
    #[serde(default)]
    pub fill: Option<Paint>,
    #[serde(default)]
    pub stroke: Option<Stroke>,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Stroke {
    pub width: Anim<f32>,
    pub paint: Paint,
    #[serde(default)]
    pub join: LineJoin,
    /// Ends of open paths and dashes (shapes only; text ignores it).
    #[serde(default)]
    pub cap: LineCap,
    /// Dash lengths on/off in pixels (shapes only); odd counts repeat, as in SVG.
    #[serde(default)]
    pub dash: Vec<f32>,
    /// Shift of the dash pattern along the path, animatable (shapes only).
    #[serde(default = "zero")]
    pub dash_offset: Anim<f32>,
    /// Draw-on: first visible point as a fraction of the path length (shapes only).
    #[serde(default = "zero")]
    pub trim_start: Anim<f32>,
    /// Draw-on: last visible point as a fraction of the path length (shapes only).
    #[serde(default = "one")]
    pub trim_end: Anim<f32>,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "kebab-case")]
pub enum LineCap {
    #[default]
    Butt,
    Round,
    Square,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "kebab-case")]
pub enum LineJoin {
    #[default]
    Miter,
    Round,
    Bevel,
}

/// `type: "gradient"`: a gradient-filled box (default: the parent composition).
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct GradientParams {
    pub gradient: Gradient,
    #[serde(default)]
    pub size: Option<Vec2>,
}

/// `type: "composition"`: a nested composition.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct CompositionParams {
    /// Key in `Spec::compositions`.
    pub composition: String,
    /// Maps layer-local time to the nested composition's time (default identity).
    #[serde(default)]
    pub time_remap: Option<Anim<f64>>,
}

/// `type: "text"`. Content box = the layout box (`box_size`, else the measured text).
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct TextParams {
    /// Rich runs; each may override the block's font and paint.
    pub runs: Vec<TextRun>,
    pub font: FontSel,
    pub size: TextSize,
    /// Multiple of the size.
    #[serde(default = "line_height")]
    pub line_height: f32,
    /// Letter spacing in em.
    #[serde(default = "zero")]
    pub tracking: Anim<f32>,
    #[serde(default)]
    pub align: TextAlign,
    #[serde(default)]
    pub vertical_align: VerticalAlign,
    #[serde(default)]
    pub direction: Direction,
    /// BCP 47, e.g. "fa", "en-US"; affects shaping and line breaking.
    #[serde(default)]
    pub language: Option<String>,
    /// Wrap width in pixels; no wrapping when absent (unless `box_size` is set).
    #[serde(default)]
    pub wrap_width: Option<f32>,
    /// Fixed layout box `[w, h]`; text is aligned inside it.
    #[serde(default)]
    pub box_size: Option<Vec2>,
    #[serde(default)]
    pub min_height: Option<f32>,
    #[serde(default)]
    pub max_lines: Option<u32>,
    /// Appended when `max_lines` truncates, e.g. "…".
    #[serde(default)]
    pub ellipsis: Option<String>,
    #[serde(default = "white_paint")]
    pub fill: Paint,
    #[serde(default)]
    pub stroke: Option<Stroke>,
    /// Painted bottom first.
    #[serde(default)]
    pub shadows: Vec<ShadowParams>,
    #[serde(default)]
    pub background: Option<TextBackground>,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct TextRun {
    pub text: String,
    /// Overrides the block's font fields that are set.
    #[serde(default)]
    pub font: Option<FontSel>,
    /// Multiplies the block size.
    #[serde(default)]
    pub size_scale: Option<f32>,
    #[serde(default)]
    pub fill: Option<Paint>,
    #[serde(default)]
    pub opacity: Option<Anim<f32>>,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct FontSel {
    /// A family declared in `Spec::fonts`; fallbacks come from `Spec::font_fallback`.
    pub family: String,
    #[serde(default = "regular")]
    pub weight: Anim<f32>,
    #[serde(default)]
    pub style: FontStyle,
    /// Variation axes by tag, e.g. {"wdth": 87.5, "opsz": 24}.
    #[serde(default)]
    pub axes: BTreeMap<String, Anim<f32>>,
    /// OpenType features by tag: {"liga": 0, "tnum": 1, "ss01": 1}.
    #[serde(default)]
    pub features: BTreeMap<String, u32>,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "kebab-case")]
pub enum FontStyle {
    #[default]
    Normal,
    Italic,
    Oblique,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "kebab-case")]
pub enum TextSize {
    /// Pixels.
    Px(Anim<f32>),
    /// Largest size in [min, max] whose widest line fits `max_w`.
    FitWidth { max_w: f32, min: f32, max: f32 },
    /// Largest size in [min, max] whose wrapped block fits `[w, h]`.
    FitBox { w: f32, h: f32, min: f32, max: f32 },
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "kebab-case")]
pub enum TextAlign {
    #[default]
    Start,
    End,
    Center,
    Justify,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "kebab-case")]
pub enum VerticalAlign {
    #[default]
    Top,
    Middle,
    Bottom,
    /// The first baseline sits at the content-box origin.
    Baseline,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "kebab-case")]
pub enum Direction {
    /// From the first strong character (UAX #9).
    #[default]
    Auto,
    Ltr,
    Rtl,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ShadowParams {
    #[serde(default = "zero2")]
    pub offset: Anim<Vec2>,
    /// Box-shadow / text-shadow style blur radius: sigma = radius / 2 (unlike
    /// `type: "blur"`, where the value is sigma itself).
    #[serde(default = "zero")]
    pub blur: Anim<f32>,
    pub color: Anim<Color>,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct TextBackground {
    pub color: Anim<Color>,
    /// `[top, right, bottom, left]`.
    #[serde(default)]
    pub padding: [f32; 4],
    #[serde(default)]
    pub radius: f32,
}

// ---------------------------------------------------------------- effects

/// `type: "blur"`: gaussian, CSS `filter: blur(L)`. Per the CSS Filter Effects spec `L`
/// is the standard deviation itself: sigma = radius (not radius / 2). Only feather and
/// box-shadow style blurs (`feather`, shadow `blur`) use sigma = radius / 2.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct BlurParams {
    pub radius: Anim<f32>,
}

/// `type: "color-matrix"`: CSS filter functions, applied in the listed order.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ColorMatrixParams {
    pub ops: Vec<ColorOp>,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "kebab-case")]
pub enum ColorOp {
    Contrast(Anim<f32>),
    Saturate(Anim<f32>),
    Brightness(Anim<f32>),
    Grayscale(Anim<f32>),
    Sepia(Anim<f32>),
    Invert(Anim<f32>),
    /// Degrees.
    HueRotate(Anim<f32>),
    /// Row-major 4x5 matrix on straight RGBA in 0..1.
    Matrix([f32; 20]),
}

/// `type: "drop-shadow"`.
pub type DropShadowParams = ShadowParams;

/// `type: "lut3d"`: a .cube file.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Lut3dParams {
    pub asset: String,
    #[serde(default = "one")]
    pub mix: Anim<f32>,
}

/// `type: "vignette"`.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct VignetteParams {
    pub amount: Anim<f32>,
    #[serde(default = "half1")]
    pub radius: Anim<f32>,
    #[serde(default = "half1")]
    pub softness: Anim<f32>,
}

// ---------------------------------------------------------------- transitions

/// `type: "dip"`: through a colour.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct DipParams {
    pub color: Color,
}

/// `type: "wipe"`.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct WipeParams {
    /// Degrees; 0 wipes left to right.
    #[serde(default)]
    pub angle: f32,
    #[serde(default)]
    pub feather: f32,
}

/// `type: "slide"` / `"push"`.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SlideParams {
    pub from: SlideFrom,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "kebab-case")]
pub enum SlideFrom {
    Left,
    Right,
    Top,
    Bottom,
}

fn half() -> Vec2 {
    [50.0, 50.0]
}
fn half1() -> Anim<f32> {
    Anim::Static(0.5)
}
fn zero() -> Anim<f32> {
    Anim::Static(0.0)
}
fn zero2() -> Anim<Vec2> {
    Anim::Static([0.0, 0.0])
}
fn one() -> Anim<f32> {
    Anim::Static(1.0)
}
fn regular() -> Anim<f32> {
    Anim::Static(400.0)
}
fn line_height() -> f32 {
    1.2
}
fn white_paint() -> Paint {
    Paint::Solid(Anim::Static([1.0, 1.0, 1.0, 1.0]))
}
