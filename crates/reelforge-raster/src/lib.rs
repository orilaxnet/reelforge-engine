//! Pixel buffers and raster operations: decode, plates, affine draw, blend, fill,
//! effects, RGB -> I420. Every function works on the calling thread; parallelism is
//! across frames, one level up (INTERFACES.md, threading model).
//!
//! The M0 prototype (separable bilinear warp, BT.601 I420, CSS colour filters) is in
//! git at 851658a:crates/reelforge-raster/src/lib.rs.
//!
//! Beyond the contract in INTERFACES.md this crate adds: `decode_image_bytes`,
//! `to_nv12`, `path_bounds`, `combine_mask`, `matte`, `fill_paint`, `blur_plane`, and
//! the effect kernels in [`effects`] (CSS filter matrices, levels/curves, 3D LUT,
//! vignette, drop shadow, grain, sharpen, opacity).

#![deny(unsafe_code)]
#![warn(missing_docs)]

mod blend;
mod blur;
mod decode;
pub mod effects;
mod paint;
mod plate;
mod simd;
mod stroke;
mod svgpath;
mod warp;
mod x86;
mod yuv;

use reelforge_spec::builtin::Fit;
use reelforge_spec::{BlendMode, Color, ColorTags, MaskMode, MatteMode, Result};
use std::path::Path;

/// Row strides are multiples of this many bytes.
pub const ROW_ALIGN: usize = 64;

/// Bytes per row for `row_bytes` of pixels, rounded up to `ROW_ALIGN`.
pub fn aligned_stride(row_bytes: usize) -> usize {
    row_bytes.div_ceil(ROW_ALIGN) * ROW_ALIGN
}

// ---------------------------------------------------------------- buffers

/// 8-bit premultiplied RGBA, sRGB-encoded (blending happens in sRGB space, like
/// browsers). Byte order R, G, B, A; rows top to bottom; `stride` bytes per row,
/// `stride = aligned_stride(w * 4)`; `data.len() == stride * h`. The base pointer has
/// no alignment guarantee: SIMD code uses unaligned loads. Padding bytes are zero.
#[derive(Clone, Debug)]
pub struct RgbaPremul {
    /// Width in pixels.
    pub w: u32,
    /// Height in pixels.
    pub h: u32,
    /// Bytes per row.
    pub stride: usize,
    /// `stride * h` bytes.
    pub data: Vec<u8>,
}

impl RgbaPremul {
    /// Fully transparent.
    pub fn new(w: u32, h: u32) -> Self {
        let stride = aligned_stride(w as usize * 4);
        RgbaPremul { w, h, stride, data: vec![0; stride * h as usize] }
    }
    /// The `w * 4` pixel bytes of row `y` (panics if `y >= h`).
    pub fn row(&self, y: u32) -> &[u8] {
        let s = y as usize * self.stride;
        &self.data[s..s + self.w as usize * 4]
    }
    /// Mutable pixel bytes of row `y` (panics if `y >= h`).
    pub fn row_mut(&mut self, y: u32) -> &mut [u8] {
        let s = y as usize * self.stride;
        &mut self.data[s..s + self.w as usize * 4]
    }
}

/// One 8-bit plane: `stride = aligned_stride(w)`, `data.len() == stride * h`.
#[derive(Clone, Debug)]
pub struct Plane {
    /// Width in samples.
    pub w: u32,
    /// Height in samples.
    pub h: u32,
    /// Bytes per row.
    pub stride: usize,
    /// `stride * h` bytes.
    pub data: Vec<u8>,
}

impl Plane {
    /// Every sample (and the padding) set to `fill`.
    pub fn new(w: u32, h: u32, fill: u8) -> Self {
        let stride = aligned_stride(w as usize);
        Plane { w, h, stride, data: vec![fill; stride * h as usize] }
    }
    /// The `w` samples of row `y` (panics if `y >= h`).
    pub fn row(&self, y: u32) -> &[u8] {
        let s = y as usize * self.stride;
        &self.data[s..s + self.w as usize]
    }
    /// Mutable samples of row `y` (panics if `y >= h`).
    pub fn row_mut(&mut self, y: u32) -> &mut [u8] {
        let s = y as usize * self.stride;
        &mut self.data[s..s + self.w as usize]
    }
}

/// 8-bit 4:2:0 YUV. Chroma planes are `ceil(w/2) x ceil(h/2)`, chroma sited at the
/// centre of each 2x2 block (MPEG-1/JPEG style; ffmpeg's "center").
#[derive(Clone, Debug)]
pub struct PlaneI420 {
    /// Luma width.
    pub w: u32,
    /// Luma height.
    pub h: u32,
    /// Luma, `w x h`.
    pub y: Plane,
    /// Cb, `ceil(w/2) x ceil(h/2)`.
    pub u: Plane,
    /// Cr, `ceil(w/2) x ceil(h/2)`.
    pub v: Plane,
}

impl PlaneI420 {
    /// Black in limited range (Y 16, chroma 128).
    pub fn new(w: u32, h: u32) -> Self {
        let (cw, ch) = (w.div_ceil(2), h.div_ceil(2));
        PlaneI420 { w, h, y: Plane::new(w, h, 16), u: Plane::new(cw, ch, 128), v: Plane::new(cw, ch, 128) }
    }
}

/// A picture on its way to the encoder.
#[derive(Clone, Debug)]
pub struct Frame {
    /// Frame number from the start of the output (pts in units of 1/fps).
    pub index: u64,
    /// The picture.
    pub image: PlaneI420,
    /// How `image` was produced from RGB; encoders signal it in the bitstream.
    pub color: ColorTags,
}

// ---------------------------------------------------------------- geometry

/// 2D affine map, SVG/canvas order: x' = a*x + c*y + e, y' = b*x + d*y + f.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Affine(pub [f64; 6]);

impl Affine {
    /// The identity map.
    pub const IDENTITY: Affine = Affine([1.0, 0.0, 0.0, 1.0, 0.0, 0.0]);

    /// Translation by `(x, y)`.
    pub fn translate(x: f64, y: f64) -> Self {
        Affine([1.0, 0.0, 0.0, 1.0, x, y])
    }
    /// Scale about the origin.
    pub fn scale(sx: f64, sy: f64) -> Self {
        Affine([sx, 0.0, 0.0, sy, 0.0, 0.0])
    }
    /// Degrees, clockwise in a y-down space.
    pub fn rotate(deg: f64) -> Self {
        let (s, c) = deg.to_radians().sin_cos();
        Affine([c, s, -s, c, 0.0, 0.0])
    }
    /// `self` first, then `next`.
    pub fn then(&self, next: &Affine) -> Affine {
        let [a, b, c, d, e, f] = self.0;
        let [na, nb, nc, nd, ne, nf] = next.0;
        Affine([
            na * a + nc * b,
            nb * a + nd * b,
            na * c + nc * d,
            nb * c + nd * d,
            na * e + nc * f + ne,
            nb * e + nd * f + nf,
        ])
    }
    /// The inverse map; `None` when singular.
    pub fn invert(&self) -> Option<Affine> {
        let [a, b, c, d, e, f] = self.0;
        let det = a * d - b * c;
        if det.abs() < 1e-12 {
            return None;
        }
        let (ia, ib, ic, id) = (d / det, -b / det, -c / det, a / det);
        Some(Affine([ia, ib, ic, id, -(ia * e + ic * f), -(ib * e + id * f)]))
    }
    /// Map a point.
    pub fn apply(&self, x: f64, y: f64) -> (f64, f64) {
        let [a, b, c, d, e, f] = self.0;
        (a * x + c * y + e, b * x + d * y + f)
    }
}

/// A rectangle with float coordinates (top-left, size).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct RectF {
    /// Left.
    pub x: f32,
    /// Top.
    pub y: f32,
    /// Width.
    pub w: f32,
    /// Height.
    pub h: f32,
}

/// A rectangle of whole pixels (top-left, size).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct IRect {
    /// Left.
    pub x: i32,
    /// Top.
    pub y: i32,
    /// Width.
    pub w: u32,
    /// Height.
    pub h: u32,
}

/// Reconstruction filter for `draw_image`. All are point-sampled at destination pixel
/// centres: draw plates at no less than about half their size (`prepare_plate`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum Sampling {
    /// Nearest pixel; hard edges.
    Nearest,
    /// Bilinear; antialiased edges. The separable fast path covers scale + translate.
    #[default]
    Bilinear,
    /// Catmull-Rom bicubic (sharper, slower).
    Bicubic,
}

// ---------------------------------------------------------------- decode and plates

/// How `decode_image` treats metadata.
#[derive(Clone, Debug)]
pub struct DecodeOptions {
    /// Apply EXIF orientation.
    pub exif: bool,
    /// Convert from the embedded ICC profile to sRGB.
    pub to_srgb: bool,
    /// Hint: the decoder may downscale (e.g. JPEG DCT scaling) to no less than this.
    pub min_size: Option<(u32, u32)>,
}

impl Default for DecodeOptions {
    fn default() -> Self {
        DecodeOptions { exif: true, to_srgb: true, min_size: None }
    }
}

/// Decode an image file (JPEG, PNG, WebP; AVIF/HEIF return `Error::Unsupported`).
/// EXIF orientation and the ICC profile (RGB or gray) are applied per `opts`; a broken
/// profile or EXIF block is ignored, as browsers do. `min_size` is not used yet.
pub fn decode_image(path: &Path, opts: &DecodeOptions) -> Result<RgbaPremul> {
    decode::decode_image(path, opts)
}

/// `decode_image` from memory; `what` names the source in errors.
pub fn decode_image_bytes(bytes: &[u8], opts: &DecodeOptions, what: &str) -> Result<RgbaPremul> {
    decode::decode_bytes(bytes, opts, what)
}

/// How a source becomes a plate, decided once before frame 0.
#[derive(Clone, Debug, PartialEq)]
pub struct PlateRequest {
    /// The layer's content box in content pixels.
    pub content: (f32, f32),
    /// object-fit.
    pub fit: Fit,
    /// object-position, percent.
    pub object_position: [f32; 2],
    /// Largest content-to-device scale over the layer's life (resolution to keep).
    pub max_device_scale: f32,
    /// Part of the content box that can ever be visible; `None` = all of it.
    pub visible: Option<RectF>,
}

/// A source fitted, cropped to what can be seen and pre-scaled (area filter) once.
#[derive(Clone, Debug)]
pub struct Plate {
    /// The pre-scaled pixels (0x0 when nothing is ever visible).
    pub image: RgbaPremul,
    /// Plate pixels -> layer content pixels.
    pub to_content: Affine,
}

/// Fit `src` into `req.content` (CSS object-fit / object-position), crop to the visible
/// part (whole source pixels) and area-downscale to `max_device_scale`; never upscales.
/// A non-positive content box or scale is `Error::Internal` (the timeline validates).
pub fn prepare_plate(src: &RgbaPremul, req: &PlateRequest) -> Result<Plate> {
    plate::prepare_plate(src, req)
}

// ---------------------------------------------------------------- drawing

/// Draw `src` through `src_to_dst` (source pixel -> destination pixel) onto `dst`.
/// The source is surrounded by transparency, so edges are antialiased. Singular or
/// non-finite transforms draw nothing.
pub fn draw_image(
    dst: &mut RgbaPremul,
    src: &RgbaPremul,
    src_to_dst: &Affine,
    opacity: f32,
    blend: BlendMode,
    sampling: Sampling,
    clip: Option<IRect>,
) {
    warp::draw_image(dst, src, src_to_dst, opacity, blend, sampling, clip)
}

/// Axis-aligned 1:1 composite of `src` at integer `(x, y)`.
pub fn composite(dst: &mut RgbaPremul, src: &RgbaPremul, x: i32, y: i32, opacity: f32, blend: BlendMode) {
    blend::composite(dst, src, x, y, opacity, blend)
}

/// A resolved paint (all animation sampled).
#[derive(Clone, Debug, PartialEq)]
///
/// Points are in content pixels; stops are `(offset 0..1, straight colour)`, sorted
/// by the caller (an out-of-order stop is moved up, as in CSS). Colours interpolate in
/// premultiplied space; outside the stops the end colours extend (pad).
pub enum PaintSample {
    /// One colour.
    Solid(Color),
    /// Offset 0 at `from`, 1 at `to`, constant along perpendiculars.
    Linear {
        /// Start point.
        from: (f32, f32),
        /// End point.
        to: (f32, f32),
        /// Colour stops.
        stops: Vec<(f32, Color)>,
    },
    /// Offset = distance from `centre` / `radius`.
    Radial {
        /// Centre.
        centre: (f32, f32),
        /// Radius of offset 1.
        radius: f32,
        /// Colour stops.
        stops: Vec<(f32, Color)>,
    },
    /// Offset = clockwise angle from `angle_deg` / 360.
    Conic {
        /// Centre.
        centre: (f32, f32),
        /// Direction of offset 0, degrees clockwise from +x (y down).
        angle_deg: f32,
        /// Colour stops.
        stops: Vec<(f32, Color)>,
    },
}

/// A resolved shape in content pixels.
#[derive(Clone, Debug, PartialEq)]
pub enum ShapeSample {
    /// A rectangle with corner radius (clamped to half the shorter side).
    Rect {
        /// The box.
        rect: RectF,
        /// Corner radius.
        radius: f32,
    },
    /// The ellipse inscribed in `rect`.
    Ellipse {
        /// Bounding box.
        rect: RectF,
    },
    /// SVG path data.
    Path(String),
    /// The outline of a stroke along `base`, in content pixels (width, dashes and
    /// trim are all in content pixels / path-length fractions).
    Stroke {
        /// The centre line.
        base: Box<ShapeSample>,
        /// Width, caps, joins, dashes, trim.
        stroke: StrokeSample,
    },
}

/// A stroke, sampled at one instant.
#[derive(Clone, Debug, PartialEq)]
pub struct StrokeSample {
    /// Width in content pixels.
    pub width: f32,
    /// End caps of open (sub)paths and dashes.
    pub cap: reelforge_spec::builtin::LineCap,
    /// Corner joins.
    pub join: reelforge_spec::builtin::LineJoin,
    /// Miter limit (SVG default 4).
    pub miter_limit: f32,
    /// Dash lengths on/off in content pixels; empty = solid. Odd lengths repeat, as in SVG.
    pub dash: Vec<f32>,
    /// Distance into the dash pattern at the path start.
    pub dash_offset: f32,
    /// Visible part of the path as fractions of its total length, `(start, end)`;
    /// `None` = all. Measured over all subpaths together; applied before dashing.
    pub trim: Option<(f32, f32)>,
}

/// Fill `shape` (content pixels) mapped by `to_dst`, antialiased.
/// Invalid path data draws nothing; check it at parse time with [`path_bounds`].
pub fn fill(dst: &mut RgbaPremul, shape: &ShapeSample, paint: &PaintSample, to_dst: &Affine, opacity: f32, blend: BlendMode) {
    paint::fill(dst, shape, paint, to_dst, opacity, blend)
}

/// Paint the whole of `dst` (a gradient layer with no shape); `to_dst` maps content
/// pixels, where the paint's points live, to `dst`.
pub fn fill_paint(dst: &mut RgbaPremul, paint: &PaintSample, to_dst: &Affine, opacity: f32, blend: BlendMode) {
    paint::fill_rect_paint(dst, paint, to_dst, opacity, blend)
}

/// Control-point bounds of a shape in content pixels; validates SVG path data
/// (`Error::Decode` with the byte offset). `None` for a shape with no area.
pub fn path_bounds(shape: &ShapeSample) -> Result<Option<RectF>> {
    Ok(paint::shape_path(shape, 1.0)?.map(|p| {
        let b = p.bounds();
        RectF { x: b.left(), y: b.top(), w: b.width(), h: b.height() }
    }))
}

/// 8-bit coverage of `shape` (for masks); `feather` is a blur radius in pixels.
/// The feather is a CSS-style blur radius: sigma = feather / 2.
pub fn coverage(w: u32, h: u32, shape: &ShapeSample, to_dst: &Affine, feather: f32) -> Plane {
    paint::coverage(w, h, shape, to_dst, feather)
}

/// Multiply `img` by `mask` coverage (same size).
/// Pixels outside `mask` become transparent.
pub fn apply_mask(img: &mut RgbaPremul, mask: &Plane) {
    paint::apply_mask(img, mask)
}

/// Fold one layer mask into an accumulated coverage: `Add` is a union, `Subtract`
/// removes, `Intersect` multiplies; `invert` applies to `mask`. Start `acc` at 0 when
/// the first mask adds, at 255 otherwise (After Effects semantics).
pub fn combine_mask(acc: &mut Plane, mask: &Plane, mode: MaskMode, invert: bool) {
    paint::combine_mask(acc, mask, mode, invert)
}

/// Coverage from a rendered track-matte layer: alpha or luma (BT.709 weights of the
/// matte over black), optionally inverted. Feed it to [`apply_mask`].
pub fn matte(src: &RgbaPremul, mode: MatteMode) -> Plane {
    paint::matte(src, mode)
}

/// Gaussian blur of a plane (feathering), sigma in pixels.
pub fn blur_plane(p: &mut Plane, sigma: f32) {
    paint::blur_plane(p, sigma)
}

// ---------------------------------------------------------------- effects

/// Gaussian blur, sigma in pixels; outside the buffer counts as transparent (leave a
/// margin of ~3 sigma). Exact kernel up to sigma 4, three box passes above (O(1) per
/// pixel at any sigma).
pub fn gaussian_blur(img: &mut RgbaPremul, sigma: f32) {
    let (w, h, stride) = (img.w as usize, img.h as usize, img.stride);
    blur::blur(blur::Buf { data: &mut img.data, w, h, stride, ch: 4 }, sigma)
}

/// Row-major 4x5 matrix on straight RGBA in 0..1 (un-premultiplies and re-premultiplies).
/// Builders for the CSS functions are in [`effects`]. Non-finite matrices are ignored.
pub fn color_matrix(img: &mut RgbaPremul, m: &[f32; 20]) {
    effects::color_matrix(img, m)
}

// ---------------------------------------------------------------- conversion

/// RGB -> YUV with `color.matrix` and `color.range`; chroma is the mean of each 2x2
/// block. `src` must be opaque (composite over the canvas background first).
/// Odd sizes repeat the last column/row; `dst` is reallocated if its size differs.
pub fn to_i420(src: &RgbaPremul, dst: &mut PlaneI420, color: &ColorTags) {
    yuv::to_i420(src, dst, color)
}

/// As [`to_i420`], into NV12: `y` is `w x h`, `uv` interleaves Cb, Cr
/// (`2 * ceil(w/2) x ceil(h/2)` samples). Planes are reallocated if their size differs.
pub fn to_nv12(src: &RgbaPremul, y: &mut Plane, uv: &mut Plane, color: &ColorTags) {
    yuv::to_nv12(src, y, uv, color)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn affine_then_and_invert_round_trip() {
        let m = Affine::scale(2.0, 3.0).then(&Affine::rotate(30.0)).then(&Affine::translate(5.0, -7.0));
        let (x, y) = m.apply(1.5, -2.0);
        let (bx, by) = m.invert().unwrap().apply(x, y);
        assert!((bx - 1.5).abs() < 1e-9 && (by + 2.0).abs() < 1e-9);
    }

    #[test]
    fn buffers_have_aligned_strides() {
        let f = PlaneI420::new(1081, 1919);
        assert_eq!(f.y.stride % ROW_ALIGN, 0);
        assert_eq!((f.u.w, f.u.h), (541, 960));
        assert_eq!(RgbaPremul::new(3, 2).stride, 64);
    }
}
