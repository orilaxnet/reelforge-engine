//! Generic text: font loading (TTF/OTF/TTC/WOFF/WOFF2, variable axes, named instances,
//! per-codepoint fallback chains), shaping (rustybuzz, OpenType features per run), bidi
//! (UAX #9), line breaking (UAX #14), layout (size fitting, alignment incl. justify,
//! max lines with ellipsis, rich runs) and antialiased painting (solid/gradient fill,
//! stroke, blurred shadows, background box) into a premultiplied plate.
//!
//! Not yet: colour glyphs (COLR/CBDT/sbix render as their outline or not at all),
//! synthetic bold, kashida justification (justify stretches spaces only), vertical text,
//! language-tailored line breaking.

#![deny(unsafe_code)]
#![warn(missing_docs)]

mod font;
mod layout;
mod paint;
mod state;

pub use font::{Axis, FontDb, LineMetrics, NamedInstance};

use reelforge_raster::{PaintSample, RectF, RgbaPremul};
use reelforge_spec::builtin::{Direction, LineJoin, FontStyle, TextAlign, TextParams, VerticalAlign};
use reelforge_spec::{Color, Error, Result};

/// A text layer with every animated property sampled: the unit of caching.
/// Equal states give identical plates; `key()` hashes all fields (floats by bits).
#[derive(Clone, Debug, PartialEq)]
pub struct TextState {
    /// Rich runs, in logical order.
    pub runs: Vec<RunState>,
    /// Font size rule (block size; runs multiply it by `size_scale`).
    pub size: SizeRule,
    /// Multiple of the size.
    pub line_height: f32,
    /// em.
    pub tracking: f32,
    /// Horizontal alignment; start/end follow each paragraph's direction.
    pub align: TextAlign,
    /// Vertical alignment inside the layout box.
    pub vertical_align: VerticalAlign,
    /// Base direction (auto: per paragraph, from the first strong character).
    pub direction: Direction,
    /// BCP 47 language for shaping.
    pub language: Option<String>,
    /// Wrap width in pixels.
    pub wrap_width: Option<f32>,
    /// Fixed layout box (w, h); its width wraps when `wrap_width` is unset.
    pub box_size: Option<(f32, f32)>,
    /// Minimum layout box height.
    pub min_height: Option<f32>,
    /// Maximum number of lines; the rest is dropped.
    pub max_lines: Option<u32>,
    /// Appended to the last line when `max_lines` truncates.
    pub ellipsis: Option<String>,
    /// (width in pixels, paint, corner join), centred on the outline, painted over the fill.
    pub stroke: Option<(f32, PaintSample, LineJoin)>,
    /// (offset x, offset y, blur radius, colour), bottom first.
    pub shadows: Vec<(f32, f32, f32, Color)>,
    /// (colour, padding [t, r, b, l], radius).
    pub background: Option<(Color, [f32; 4], f32)>,
}

/// One run of a [`TextState`], everything sampled.
#[derive(Clone, Debug, PartialEq)]
pub struct RunState {
    /// The run's text.
    pub text: String,
    /// A family declared in the spec's fonts.
    pub family: String,
    /// CSS weight; drives the `wght` axis or face selection.
    pub weight: f32,
    /// Style; an italic request without an italic face is slanted synthetically.
    pub style: FontStyle,
    /// Variation axes by 4-byte tag.
    pub axes: Vec<([u8; 4], f32)>,
    /// OpenType features by 4-byte tag.
    pub features: Vec<([u8; 4], u32)>,
    /// Multiplies the block size.
    pub size_scale: f32,
    /// Fill paint; gradient coordinates are content pixels.
    pub fill: PaintSample,
    /// 0..1.
    pub opacity: f32,
}

/// How the block font size is chosen.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum SizeRule {
    /// Fixed size in pixels.
    Px(f32),
    /// Largest size in [min, max] whose widest line fits `max_w`.
    FitWidth {
        /// Width limit in pixels.
        max_w: f32,
        /// Smallest size.
        min: f32,
        /// Largest size.
        max: f32,
    },
    /// Largest size in [min, max] whose block, wrapped at `w`, fits `w` x `h`.
    FitBox {
        /// Box width in pixels (also the wrap width).
        w: f32,
        /// Box height in pixels.
        h: f32,
        /// Smallest size.
        min: f32,
        /// Largest size.
        max: f32,
    },
}

impl TextState {
    /// Sample `params` at layer-local time `t`.
    pub fn from_params(params: &TextParams, t: f64) -> TextState {
        state::from_params(params, t)
    }

    /// Cache key: equal states give equal keys; deterministic across runs and machines
    /// of one build.
    pub fn key(&self) -> u64 {
        state::key(self)
    }
}

/// A rendered text block.
#[derive(Clone, Debug)]
pub struct TextPlate {
    /// Premultiplied pixels at `device_scale`.
    pub image: RgbaPremul,
    /// Where the plate's top-left pixel sits, in layer content pixels (negative when
    /// shadows or overhangs reach outside the layout box).
    pub origin: (f32, f32),
    /// The layout box in content pixels: the layer's content box, used for anchoring.
    pub layout_box: RectF,
    /// Tight bounds of painted pixels, content pixels.
    pub ink_box: RectF,
    /// Resolved font size (after fitting).
    pub size_px: f32,
    /// Number of lines laid out.
    pub lines: u32,
}

fn check_scale(device_scale: f32) -> Result<()> {
    if device_scale.is_finite() && device_scale > 0.0 {
        Ok(())
    } else {
        Err(Error::spec("text", format!("device scale must be positive, got {device_scale}")))
    }
}

/// Shape, lay out and paint `state`. `device_scale` is content-to-device pixels: the
/// plate is rasterised at that resolution so it is drawn 1:1 (or near it).
pub fn render(db: &FontDb, state: &TextState, device_scale: f32) -> Result<TextPlate> {
    check_scale(device_scale)?;
    let mut ctx = layout::Ctx::new(db);
    let lay = layout::layout(&mut ctx, state, true)?;
    paint::paint(&mut ctx, &lay, state, device_scale)
}

/// Measure without painting: the layout box and resolved size.
pub fn measure(db: &FontDb, state: &TextState) -> Result<(RectF, f32)> {
    let mut ctx = layout::Ctx::new(db);
    let lay = layout::layout(&mut ctx, state, false)?;
    Ok((lay.layout_box, lay.size))
}

#[cfg(test)]
mod tests;
