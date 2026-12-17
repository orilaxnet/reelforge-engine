//! Font loading (TTF/OTF/TTC/WOFF/WOFF2), face metadata, face matching and the glyph
//! outline cache.

use reelforge_spec::builtin::FontStyle;
use reelforge_spec::{Error, FontFace, Result};
use rustybuzz::ttf_parser::{self, GlyphId, OutlineBuilder, Tag};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, RwLock};
use tiny_skia::{PathBuilder, Path as SkPath};

/// Glyph outlines kept before the cache is emptied (bounded memory under animated axes).
const GLYPH_CACHE_MAX: usize = 32 * 1024;
/// Coverage bytes kept before the bitmap cache is emptied (animated sizes never hit it).
const BITMAP_CACHE_BYTES: usize = 64 << 20;

/// A variation axis of a face.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Axis {
    /// 4-byte tag, e.g. `*b"wght"`.
    pub tag: [u8; 4],
    /// Minimum user-space value.
    pub min: f32,
    /// Default user-space value.
    pub default: f32,
    /// Maximum user-space value.
    pub max: f32,
}

/// `hhea` vertical metrics of a face, in font units.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LineMetrics {
    /// Units per em.
    pub upm: u16,
    /// Ascender (above the baseline).
    pub asc: i16,
    /// Descender (negative: below the baseline).
    pub desc: i16,
    /// Line gap.
    pub gap: i16,
}

/// A named instance of a variable font (`fvar`), e.g. "Bold" or "Condensed Light".
#[derive(Clone, Debug, PartialEq)]
pub struct NamedInstance {
    /// The subfamily name from the `name` table ("" when it has none).
    pub name: String,
    /// User-space coordinates by axis tag.
    pub coords: Vec<([u8; 4], f32)>,
}

/// One loaded face.
pub(crate) struct FaceInfo {
    pub data: Arc<[u8]>,
    pub index: u32,
    pub family: String,
    /// Supported weight range: a single value for static faces, the `wght` axis range
    /// for variable ones.
    pub weight: (f32, f32),
    pub italic: bool,
    pub axes: Vec<Axis>,
    pub instances: Vec<NamedInstance>,
}

impl FaceInfo {
    pub fn axis(&self, tag: &[u8; 4]) -> Option<&Axis> {
        self.axes.iter().find(|a| &a.tag == tag)
    }
}

pub(crate) type GlyphKey = (u32, u64, u16);

/// (glyph, device px size bits, quarter-pixel x and y phase, synthetic skew).
pub(crate) type BitmapKey = (GlyphKey, u32, u8, u8, bool);

/// 8-bit coverage of one glyph; `left`/`top` relative to the pen position floored to
/// whole pixels.
pub(crate) struct GlyphBitmap {
    pub left: i32,
    pub top: i32,
    pub w: usize,
    pub h: usize,
    pub data: Vec<u8>,
}

type BitmapCache = (HashMap<BitmapKey, Option<Arc<GlyphBitmap>>>, usize);

/// Every font of a spec, loaded once and shared read-only across threads.
///
/// Faces of one family (weights, styles, unicode-range splits) are merged by coverage:
/// each codepoint takes the best-matching face of the family that has a glyph for it,
/// then the fallback families in order.
pub struct FontDb {
    pub(crate) faces: Vec<FaceInfo>,
    families: HashMap<String, Vec<usize>>,
    pub(crate) fallback: Vec<String>,
    glyphs: RwLock<HashMap<GlyphKey, Option<Arc<SkPath>>>>,
    bitmaps: RwLock<BitmapCache>,
}

impl FontDb {
    /// `resolve` maps a `FontFace::files` entry (asset key or path) to a file path.
    /// Errors: unreadable files (`Error::Io`), unparseable fonts, a TTC index out of
    /// range, or a fallback family that is not declared (`Error::Font`).
    pub fn load(faces: &[FontFace], fallback: &[String], resolve: &dyn Fn(&str) -> PathBuf) -> Result<FontDb> {
        let mut files: HashMap<PathBuf, Arc<[u8]>> = HashMap::new();
        let mut db = FontDb {
            faces: Vec::new(),
            families: HashMap::new(),
            fallback: fallback.to_vec(),
            glyphs: RwLock::new(HashMap::new()),
            bitmaps: RwLock::new((HashMap::new(), 0)),
        };
        for ff in faces {
            let ferr = |msg: String| Error::Font { family: ff.family.clone(), msg };
            if ff.files.is_empty() {
                return Err(ferr("no files".into()));
            }
            for f in &ff.files {
                let path = resolve(f);
                let data = match files.get(&path) {
                    Some(d) => d.clone(),
                    None => {
                        let raw = std::fs::read(&path).map_err(|e| Error::io(&path, e))?;
                        let sfnt: Arc<[u8]> = to_sfnt(&raw).map_err(|m| ferr(format!("{f}: {m}")))?.into();
                        files.insert(path.clone(), sfnt.clone());
                        sfnt
                    }
                };
                let info = face_info(data, ff.index, &ff.family).map_err(|m| ferr(format!("{f}: {m}")))?;
                db.families.entry(ff.family.clone()).or_default().push(db.faces.len());
                db.faces.push(info);
            }
        }
        for fb in fallback {
            if !db.families.contains_key(fb) {
                return Err(Error::Font { family: fb.clone(), msg: "fallback family is not declared in fonts".into() });
            }
        }
        Ok(db)
    }

    /// [`FontDb::load`] with files relative to `base`.
    pub fn load_dir(faces: &[FontFace], fallback: &[String], base: &Path) -> Result<FontDb> {
        Self::load(faces, fallback, &|f| base.join(f))
    }

    /// Declared family names, sorted.
    pub fn families(&self) -> Vec<&str> {
        let mut v: Vec<&str> = self.families.keys().map(String::as_str).collect();
        v.sort_unstable();
        v
    }

    /// Variation axes of a family's faces (union, first face wins per tag).
    pub fn axes(&self, family: &str) -> Vec<Axis> {
        let mut out: Vec<Axis> = Vec::new();
        for &i in self.families.get(family).into_iter().flatten() {
            for a in &self.faces[i].axes {
                if !out.iter().any(|o| o.tag == a.tag) {
                    out.push(*a);
                }
            }
        }
        out
    }

    /// Named instances of a family's variable faces, in font order. A caller selects one
    /// by putting its `coords` into a run's axes.
    pub fn named_instances(&self, family: &str) -> Vec<NamedInstance> {
        let mut out: Vec<NamedInstance> = Vec::new();
        for &i in self.families.get(family).into_iter().flatten() {
            for n in &self.faces[i].instances {
                if !out.contains(n) {
                    out.push(n.clone());
                }
            }
        }
        out
    }

    /// Vertical metrics of the face `family` resolves to at `weight` (upright first), as
    /// stored in `hhea`: font units, `desc` negative below the baseline. `None` for an
    /// unknown family.
    pub fn line_metrics(&self, family: &str, weight: f32) -> Option<LineMetrics> {
        let f = &self.faces[*self.candidates(family, weight, FontStyle::Normal)?.first()?];
        let face = ttf_parser::Face::parse(&f.data, f.index).ok()?;
        Some(LineMetrics { upm: face.units_per_em(), asc: face.ascender(), desc: face.descender(), gap: face.line_gap() })
    }

    /// Faces of `family` in match order for `weight` and `style` (CSS-like: style first,
    /// then weight distance; declaration order breaks ties).
    pub(crate) fn candidates(&self, family: &str, weight: f32, style: FontStyle) -> Option<Vec<usize>> {
        let list = self.families.get(family)?;
        let want_italic = style != FontStyle::Normal;
        let score = |i: &usize| {
            let f = &self.faces[*i];
            let style_miss = if f.italic == want_italic { 0.0 } else { 10_000.0 };
            let (lo, hi) = f.weight;
            let dist = if weight < lo { lo - weight } else if weight > hi { weight - hi } else { 0.0 };
            style_miss + dist
        };
        let mut v = list.clone();
        v.sort_by(|a, b| score(a).total_cmp(&score(b)));
        Some(v)
    }

    /// The outline of a glyph in font units, y down, from the shared cache.
    pub(crate) fn outline(&self, key: GlyphKey, face: &ttf_parser::Face) -> Option<Arc<SkPath>> {
        if let Some(p) = self.glyphs.read().unwrap_or_else(|e| e.into_inner()).get(&key) {
            return p.clone();
        }
        let mut b = Outline(PathBuilder::new());
        let path = face.outline_glyph(GlyphId(key.2), &mut b).and_then(|_| b.0.finish()).map(Arc::new);
        let mut cache = self.glyphs.write().unwrap_or_else(|e| e.into_inner());
        if cache.len() >= GLYPH_CACHE_MAX {
            cache.clear();
        }
        cache.insert(key, path.clone());
        path
    }

    /// A glyph's coverage from the shared cache, rasterised by `make` on a miss.
    pub(crate) fn bitmap(
        &self,
        key: BitmapKey,
        make: impl FnOnce() -> Option<GlyphBitmap>,
    ) -> Option<Arc<GlyphBitmap>> {
        if let Some(b) = self.bitmaps.read().unwrap_or_else(|e| e.into_inner()).0.get(&key) {
            return b.clone();
        }
        let b = make().map(Arc::new);
        let mut cache = self.bitmaps.write().unwrap_or_else(|e| e.into_inner());
        let bytes = b.as_ref().map_or(0, |b| b.data.len()) + 64;
        if cache.1 + bytes > BITMAP_CACHE_BYTES {
            *cache = (HashMap::new(), 0);
        }
        cache.1 += bytes;
        cache.0.insert(key, b.clone());
        b
    }
}

struct Outline(PathBuilder);

impl OutlineBuilder for Outline {
    fn move_to(&mut self, x: f32, y: f32) {
        self.0.move_to(x, -y);
    }
    fn line_to(&mut self, x: f32, y: f32) {
        self.0.line_to(x, -y);
    }
    fn quad_to(&mut self, x1: f32, y1: f32, x: f32, y: f32) {
        self.0.quad_to(x1, -y1, x, -y);
    }
    fn curve_to(&mut self, x1: f32, y1: f32, x2: f32, y2: f32, x: f32, y: f32) {
        self.0.cubic_to(x1, -y1, x2, -y2, x, -y);
    }
    fn close(&mut self) {
        self.0.close();
    }
}

/// Raw file bytes to an sfnt (TTF/OTF/TTC), unwrapping WOFF and WOFF2.
fn to_sfnt(raw: &[u8]) -> std::result::Result<Vec<u8>, String> {
    match raw.get(..4) {
        Some(b"wOFF") => wuff::decompress_woff1(raw).map_err(|e| format!("WOFF: {e:?}")),
        Some(b"wOF2") => wuff::decompress_woff2(raw).map_err(|e| format!("WOFF2: {e:?}")),
        Some([0, 1, 0, 0] | b"OTTO" | b"true" | b"ttcf") => Ok(raw.to_vec()),
        _ => Err("not a TTF/OTF/TTC/WOFF/WOFF2 file".into()),
    }
}

fn face_info(data: Arc<[u8]>, index: u32, family: &str) -> std::result::Result<FaceInfo, String> {
    let n = ttf_parser::fonts_in_collection(&data).unwrap_or(1);
    if index >= n {
        return Err(format!("face index {index} out of range (file has {n})"));
    }
    let face = ttf_parser::Face::parse(&data, index).map_err(|e| format!("unreadable font: {e}"))?;
    let axes: Vec<Axis> = face
        .variation_axes()
        .into_iter()
        .map(|a| Axis { tag: a.tag.to_bytes(), min: a.min_value, default: a.def_value, max: a.max_value })
        .collect();
    let weight = match axes.iter().find(|a| &a.tag == b"wght") {
        Some(a) => (a.min, a.max),
        None => {
            let w = face.weight().to_number() as f32;
            (w, w)
        }
    };
    let italic = face.style() != ttf_parser::Style::Normal;
    let instances = named_instances(&face);
    Ok(FaceInfo { data, index, family: family.to_string(), weight, italic, axes, instances })
}

/// `fvar` instance records (ttf-parser exposes the axes only).
fn named_instances(face: &ttf_parser::Face) -> Vec<NamedInstance> {
    let Some(d) = face.raw_face().table(Tag::from_bytes(b"fvar")) else { return Vec::new() };
    let u16_at = |o: usize| d.get(o..o + 2).map(|b| u16::from_be_bytes([b[0], b[1]]) as usize);
    let (Some(axes_off), Some(n_axes), Some(axis_size), Some(n_inst), Some(inst_size)) =
        (u16_at(4), u16_at(8), u16_at(10), u16_at(12), u16_at(14))
    else {
        return Vec::new();
    };
    let tags: Option<Vec<[u8; 4]>> = (0..n_axes)
        .map(|i| d.get(axes_off + i * axis_size..axes_off + i * axis_size + 4).map(|t| [t[0], t[1], t[2], t[3]]))
        .collect();
    let Some(tags) = tags else { return Vec::new() };
    let mut out = Vec::with_capacity(n_inst);
    let mut o = axes_off + n_axes * axis_size;
    for _ in 0..n_inst {
        let Some(name_id) = u16_at(o) else { break };
        let mut coords = Vec::with_capacity(n_axes);
        for (k, tag) in tags.iter().enumerate() {
            let p = o + 4 + 4 * k;
            let Some(b) = d.get(p..p + 4) else { return out };
            coords.push((*tag, i32::from_be_bytes([b[0], b[1], b[2], b[3]]) as f32 / 65536.0));
        }
        let name = face
            .names()
            .into_iter()
            .filter(|n| n.name_id as usize == name_id)
            .find_map(|n| n.to_string())
            .unwrap_or_default();
        out.push(NamedInstance { name, coords });
        o += inst_size;
    }
    out
}
