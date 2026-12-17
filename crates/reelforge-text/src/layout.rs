//! Itemisation (runs, bidi levels, scripts, per-codepoint font fallback), shaping with
//! rustybuzz, line breaking (UAX #14), size fitting, bidi reordering (UAX #9) and glyph
//! placement.
//!
//! Shaping happens once per state, in em units: advances are linear in the font size, so
//! fitting re-runs only line breaking (prefix sums), never shaping.

use crate::font::FontDb;
use crate::{SizeRule, TextState};
use reelforge_raster::RectF;
use reelforge_spec::builtin::{Direction, FontStyle, TextAlign, VerticalAlign};
use reelforge_spec::{Error, Result};
use rustybuzz::ttf_parser::{self, Tag};
use rustybuzz::{Feature, UnicodeBuffer, Variation};
use std::collections::HashMap;
use std::hash::{Hash, Hasher};
use std::ops::Range;
use unicode_bidi::{BidiInfo, Level};
use unicode_linebreak::BreakOpportunity;
use unicode_script::{Script, UnicodeScript};

/// Synthetic oblique for italic requests a face cannot satisfy (CSS: 14 degrees).
pub(crate) const SYNTH_SKEW: f32 = 0.249_328;

/// Per-render cache of parsed faces (the database holds bytes only).
pub(crate) struct Ctx<'a> {
    pub db: &'a FontDb,
    base: Vec<Option<ttf_parser::Face<'a>>>,
    /// Variation sets in use: index = `Glyph::var`.
    pub vars: Vec<(usize, Vec<Variation>, u64)>,
    var_ids: HashMap<(usize, u64), u32>,
    shapers: HashMap<u32, rustybuzz::Face<'a>>,
}

impl<'a> Ctx<'a> {
    pub fn new(db: &'a FontDb) -> Self {
        let base = db.faces.iter().map(|f| ttf_parser::Face::parse(&f.data, f.index).ok()).collect();
        Ctx { db, base, vars: Vec::new(), var_ids: HashMap::new(), shapers: HashMap::new() }
    }

    fn covers(&self, face: usize, c: char) -> bool {
        self.base[face].as_ref().is_some_and(|f| f.glyph_index(c).is_some())
    }

    fn var_id(&mut self, face: usize, vars: Vec<Variation>) -> u32 {
        let mut h = std::collections::hash_map::DefaultHasher::new();
        for v in &vars {
            v.tag.to_bytes().hash(&mut h);
            v.value.to_bits().hash(&mut h);
        }
        let hash = h.finish();
        *self.var_ids.entry((face, hash)).or_insert_with(|| {
            self.vars.push((face, vars, hash));
            (self.vars.len() - 1) as u32
        })
    }

    /// The shaping face with the variation set `var` applied.
    pub fn face(&mut self, var: u32) -> Result<&rustybuzz::Face<'a>> {
        if !self.shapers.contains_key(&var) {
            let (fi, vars, _) = &self.vars[var as usize];
            let info = &self.db.faces[*fi];
            let mut f = rustybuzz::Face::from_slice(&info.data, info.index)
                .ok_or_else(|| Error::Font { family: info.family.clone(), msg: "unreadable font".into() })?;
            f.set_variations(vars);
            self.shapers.insert(var, f);
        }
        Ok(&self.shapers[&var])
    }

    /// Glyph-cache key for a variation set: (face, variation hash).
    pub fn var_key(&self, var: u32) -> (usize, u64) {
        let (f, _, h) = &self.vars[var as usize];
        (*f, *h)
    }
}

/// A shaped glyph. Lengths are in units of the block size (em of the block, already
/// multiplied by the run's `size_scale`).
#[derive(Clone, Copy, Debug)]
pub(crate) struct Glyph {
    pub var: u32,
    pub gid: u16,
    /// Byte offset of the cluster in the block text.
    pub cluster: u32,
    pub adv: f32,
    pub dx: f32,
    pub dy: f32,
    pub scale: f32,
    pub run: u32,
    pub skew: bool,
}

/// A maximal range with one run, face, bidi level and script, shaped as one buffer.
struct Item {
    range: Range<usize>,
    glyphs: Range<usize>,
    /// Ascent and descent in block em (positive down for descent).
    asc: f32,
    desc: f32,
    scale: f32,
}

/// A placed glyph, content pixels; `y` is the baseline.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Placed {
    pub var: u32,
    pub gid: u16,
    pub x: f32,
    pub y: f32,
    /// Font size in pixels.
    pub px: f32,
    pub run: u32,
    pub skew: bool,
    /// Byte offset in the block text (`u32::MAX` for ellipsis glyphs).
    #[allow(dead_code)]
    pub cluster: u32,
}

/// The shaped block, independent of size.
pub(crate) struct Shaped {
    text: String,
    bidi_levels: Vec<Level>,
    bidi_classes: Vec<unicode_bidi::BidiClass>,
    paras: Vec<(Range<usize>, Level)>,
    items: Vec<Item>,
    glyphs: Vec<Glyph>,
    /// Prefix sums of advances (+ tracking) by byte: width of `a..b` is `pre[b] - pre[a]`.
    pre: Vec<f32>,
    breaks: Vec<(usize, bool)>,
    /// Strut: the first run's primary face, block em.
    strut: (f32, f32),
    tracking: f32,
}

struct LineR {
    range: Range<usize>,
    /// End of the drawn text (trailing spaces and newlines removed).
    vis_end: usize,
    para: usize,
    last_in_para: bool,
    ellipsis: Option<(Vec<Glyph>, f32)>,
}

/// A laid-out block, content pixels.
pub(crate) struct Layout {
    pub glyphs: Vec<Placed>,
    pub layout_box: RectF,
    pub size: f32,
    pub lines: u32,
}

fn is_ignorable(c: char) -> bool {
    matches!(c, '\u{200B}'..='\u{200F}' | '\u{202A}'..='\u{202E}' | '\u{2060}'..='\u{2064}' | '\u{2066}'..='\u{206F}'
        | '\u{FE00}'..='\u{FE0F}' | '\u{FEFF}' | '\u{00AD}' | '\u{034F}' | '\u{E0100}'..='\u{E01EF}')
}

fn is_newline(c: char) -> bool {
    matches!(c, '\n' | '\r' | '\u{0B}' | '\u{0C}' | '\u{85}' | '\u{2028}' | '\u{2029}')
}

/// Font variations for a run on a face: weight, style axes, then explicit axes.
fn variations(db: &FontDb, face: usize, run: &crate::RunState) -> (Vec<Variation>, bool) {
    let info = &db.faces[face];
    let set = |t: &[u8; 4]| run.axes.iter().any(|(a, _)| a == t);
    let mut v = Vec::new();
    let mut push = |t: &[u8; 4], val: f32| {
        if let Some(a) = info.axis(t) {
            v.push(Variation { tag: Tag::from_bytes(t), value: val.clamp(a.min, a.max) });
        }
    };
    if !set(b"wght") {
        push(b"wght", run.weight);
    }
    let italic = run.style != FontStyle::Normal;
    let mut skew = italic && !info.italic;
    if italic && !info.italic {
        if info.axis(b"ital").is_some() && !set(b"ital") && run.style == FontStyle::Italic {
            push(b"ital", 1.0);
            skew = false;
        } else if info.axis(b"slnt").is_some() && !set(b"slnt") {
            push(b"slnt", -14.0);
            skew = false;
        }
    }
    for (t, val) in &run.axes {
        push(t, *val);
    }
    (v, skew)
}

fn to_rb_script(s: Script) -> Option<rustybuzz::Script> {
    rustybuzz::Script::from_iso15924_tag(Tag::from_bytes_lossy(s.short_name().as_bytes()))
}

fn bad(msg: impl Into<String>) -> Error {
    Error::spec("text", msg)
}

pub(crate) fn shape(ctx: &mut Ctx, st: &TextState) -> Result<Shaped> {
    let db = ctx.db;
    if st.runs.is_empty() {
        return Err(bad("text has no runs"));
    }
    if !st.tracking.is_finite() || !st.line_height.is_finite() {
        return Err(bad("tracking and line_height must be finite"));
    }
    let mut text = String::new();
    let mut run_of: Vec<u32> = Vec::new();
    // Face candidates per run: its family, then the fallback families.
    let mut cands: Vec<Vec<usize>> = Vec::with_capacity(st.runs.len());
    for (ri, r) in st.runs.iter().enumerate() {
        if !(r.size_scale.is_finite() && r.size_scale > 0.0) {
            return Err(bad(format!("run {ri}: size_scale must be positive")));
        }
        text.push_str(&r.text);
        run_of.resize(text.len(), ri as u32);
        let mut c = db
            .candidates(&r.family, r.weight, r.style)
            .ok_or_else(|| Error::Font { family: r.family.clone(), msg: "family is not declared in fonts".into() })?;
        for fb in &db.fallback {
            for f in db.candidates(fb, r.weight, r.style).unwrap_or_default() {
                if !c.contains(&f) {
                    c.push(f);
                }
            }
        }
        if c.is_empty() {
            return Err(Error::Font { family: r.family.clone(), msg: "no faces".into() });
        }
        cands.push(c);
    }

    let base_level = match st.direction {
        Direction::Auto => None,
        Direction::Ltr => Some(Level::ltr()),
        Direction::Rtl => Some(Level::rtl()),
    };
    let bidi = BidiInfo::new(&text, base_level);
    let mut levels = bidi.levels.clone();
    let paras: Vec<(Range<usize>, Level)> = bidi.paragraphs.iter().map(|p| (p.range.clone(), p.level)).collect();

    // Per char: face, level and script, with ignorables, marks and joiners attached to
    // the previous character so clusters (and ZWNJ/ZWJ) never split.
    let chars: Vec<(usize, char)> = text.char_indices().collect();
    let mut face_of: Vec<usize> = vec![0; chars.len()];
    let mut script_of: Vec<Script> = vec![Script::Common; chars.len()];
    for (k, &(i, c)) in chars.iter().enumerate() {
        let run = run_of[i] as usize;
        let prev = (k > 0 && run_of[chars[k - 1].0] as usize == run).then(|| face_of[k - 1]);
        let sc = c.script();
        let attach = is_ignorable(c) || sc == Script::Inherited || matches!(c, '\u{200C}' | '\u{200D}');
        face_of[k] = match prev {
            Some(p) if attach => p,
            Some(p) if (sc == Script::Common || is_newline(c)) && (ctx.covers(p, c) || is_newline(c)) => p,
            _ => cands[run].iter().copied().find(|&f| ctx.covers(f, c)).unwrap_or(cands[run][0]),
        };
        if attach && k > 0 {
            let pl = levels[chars[k - 1].0];
            levels[i..i + c.len_utf8()].fill(pl);
        }
        script_of[k] = sc;
    }
    // Common/Inherited/Unknown take the previous real script, else the next one.
    let mut last = None;
    for s in script_of.iter_mut() {
        if matches!(*s, Script::Common | Script::Inherited | Script::Unknown) {
            if let Some(l) = last {
                *s = l;
            }
        } else {
            last = Some(*s);
        }
    }
    let mut next = None;
    for s in script_of.iter_mut().rev() {
        if matches!(*s, Script::Common | Script::Inherited | Script::Unknown) {
            if let Some(n) = next {
                *s = n;
            }
        } else {
            next = Some(*s);
        }
    }

    let para_of = |i: usize| paras.iter().position(|(r, _)| r.contains(&i)).unwrap_or(0);
    let mut items: Vec<Item> = Vec::new();
    let mut glyphs: Vec<Glyph> = Vec::new();
    let mut k = 0;
    while k < chars.len() {
        let i0 = chars[k].0;
        let key = (run_of[i0], face_of[k], levels[i0], script_of[k], para_of(i0));
        let mut e = k + 1;
        while e < chars.len() {
            let i = chars[e].0;
            if (run_of[i], face_of[e], levels[i], script_of[e], para_of(i)) != key {
                break;
            }
            e += 1;
        }
        let end = chars.get(e).map_or(text.len(), |c| c.0);
        let run = &st.runs[key.0 as usize];
        let face = key.1;
        let (vars, skew) = variations(db, face, run);
        let var = ctx.var_id(face, vars);
        let rbf = ctx.face(var)?;
        let upem = rbf.units_per_em() as f32;
        let mut buf = UnicodeBuffer::new();
        buf.set_pre_context(&text[..i0]);
        for &(i, c) in &chars[k..e] {
            buf.add(c, i as u32);
        }
        buf.set_post_context(&text[end..]);
        buf.set_direction(if key.2.is_rtl() { rustybuzz::Direction::RightToLeft } else { rustybuzz::Direction::LeftToRight });
        if let Some(s) = to_rb_script(key.3) {
            buf.set_script(s);
        }
        if let Some(l) = st.language.as_deref().and_then(|l| l.parse().ok()) {
            buf.set_language(l);
        }
        let feats: Vec<Feature> =
            run.features.iter().map(|(t, v)| Feature::new(Tag::from_bytes(t), *v, ..)).collect();
        let out = rustybuzz::shape(rbf, &feats, buf);
        let k_em = run.size_scale / upem;
        let g0 = glyphs.len();
        for (gi, gp) in out.glyph_infos().iter().zip(out.glyph_positions()) {
            glyphs.push(Glyph {
                var,
                gid: gi.glyph_id as u16,
                cluster: gi.cluster,
                adv: gp.x_advance as f32 * k_em,
                dx: gp.x_offset as f32 * k_em,
                dy: gp.y_offset as f32 * k_em,
                scale: run.size_scale,
                run: key.0,
                skew,
            });
        }
        let (asc, desc) = (rbf.ascender() as f32 * k_em, -(rbf.descender() as f32) * k_em);
        items.push(Item { range: i0..end, glyphs: g0..glyphs.len(), asc, desc, scale: run.size_scale });
        k = e;
    }

    // Widths by byte, tracking once per cluster (CSS letter-spacing, trailing included).
    let mut pre = vec![0.0f32; text.len() + 1];
    for it in &items {
        let mut prev = u32::MAX;
        for g in &glyphs[it.glyphs.clone()] {
            let c = g.cluster as usize;
            pre[c + 1] += g.adv;
            if g.cluster != prev && !text[c..].starts_with(is_newline) {
                pre[c + 1] += st.tracking;
            }
            prev = g.cluster;
        }
    }
    for i in 0..text.len() {
        pre[i + 1] += pre[i];
    }

    let strut = {
        let f = cands[0][0];
        let (vars, _) = variations(db, f, &st.runs[0]);
        let var = ctx.var_id(f, vars);
        let rbf = ctx.face(var)?;
        let upem = rbf.units_per_em() as f32;
        (rbf.ascender() as f32 / upem, -(rbf.descender() as f32) / upem)
    };
    let breaks = unicode_linebreak::linebreaks(&text).map(|(i, o)| (i, o == BreakOpportunity::Mandatory)).collect();
    let bidi_classes = bidi.original_classes.clone();
    Ok(Shaped { text, bidi_levels: levels, bidi_classes, paras, items, glyphs, pre, breaks, strut, tracking: st.tracking })
}

impl Shaped {
    fn width(&self, a: usize, b: usize) -> f32 {
        self.pre[b] - self.pre[a]
    }

    fn trim_end(&self, a: usize, b: usize) -> usize {
        let t = self.text[a..b].trim_end_matches(|c: char| c.is_whitespace() || is_newline(c) || is_ignorable(c));
        a + t.len()
    }

    /// Greedy UAX #14 line breaking at `size`; `wrap` in pixels.
    fn break_lines(&self, size: f32, wrap: Option<f32>) -> Vec<LineR> {
        let mut lines = Vec::new();
        let limit = wrap.map(|w| w / size + 1e-4);
        for (pi, (pr, _)) in self.paras.iter().enumerate() {
            let mut start = pr.start;
            let mut last: Option<usize> = None;
            for &(pos, mandatory) in self.breaks.iter().filter(|(p, _)| *p > pr.start && *p <= pr.end) {
                if let (Some(lim), Some(lb)) = (limit, last)
                    && lb > start
                    && self.width(start, self.trim_end(start, pos)) > lim
                {
                    lines.push(self.line(start..lb, pi, false));
                    start = lb;
                }
                if mandatory || pos == pr.end {
                    lines.push(self.line(start..pos, pi, pos == pr.end));
                    start = pos;
                    last = None;
                } else {
                    last = Some(pos);
                }
            }
            if start < pr.end {
                lines.push(self.line(start..pr.end, pi, true));
            }
        }
        if let Some(l) = lines.last_mut() {
            l.last_in_para = true;
        }
        lines
    }

    fn line(&self, range: Range<usize>, para: usize, last_in_para: bool) -> LineR {
        let vis_end = self.trim_end(range.start, range.end);
        LineR { range, vis_end, para, last_in_para, ellipsis: None }
    }

    fn line_width(&self, l: &LineR) -> f32 {
        self.width(l.range.start, l.vis_end) + l.ellipsis.as_ref().map_or(0.0, |e| e.1)
    }

    /// (above, below) the baseline, block em.
    fn line_metrics(&self, l: &LineR, line_height: f32) -> (f32, f32) {
        let inline = |asc: f32, desc: f32, scale: f32| {
            let lh = line_height * scale;
            let top = asc + (lh - (asc + desc)) / 2.0;
            (top, lh - top)
        };
        let (mut above, mut below) = inline(self.strut.0, self.strut.1, 1.0);
        for it in &self.items {
            if it.range.start < l.vis_end.max(l.range.start + 1) && it.range.end > l.range.start {
                let (a, b) = inline(it.asc, it.desc, it.scale);
                above = above.max(a);
                below = below.max(b);
            }
        }
        (above, below)
    }

    fn block_height(&self, lines: &[LineR], line_height: f32) -> f32 {
        lines.iter().map(|l| {
            let (a, b) = self.line_metrics(l, line_height);
            a + b
        }).sum()
    }

    /// Truncates to `max` lines, shortening the last one to fit the ellipsis.
    fn truncate(&self, ctx: &mut Ctx, st: &TextState, lines: &mut Vec<LineR>, size: f32, wrap: Option<f32>) -> Result<()> {
        let Some(max) = st.max_lines else { return Ok(()) };
        let max = max.max(1) as usize;
        if lines.len() <= max {
            return Ok(());
        }
        lines.truncate(max);
        let Some(ell) = st.ellipsis.as_deref().filter(|e| !e.is_empty()) else { return Ok(()) };
        let Some(l) = lines.last_mut() else { return Ok(()) };
        // Shape the ellipsis with the item of the last visible character.
        let at = self.text[..l.vis_end.max(l.range.start)].char_indices().next_back().map_or(l.range.start, |c| c.0);
        let it = self.items.iter().find(|it| it.range.contains(&at)).or(self.items.first());
        let Some(it) = it else { return Ok(()) };
        let g = self.glyphs.get(it.glyphs.start).copied();
        let Some(g) = g else { return Ok(()) };
        let rbf = ctx.face(g.var)?;
        let upem = rbf.units_per_em() as f32;
        let mut buf = UnicodeBuffer::new();
        buf.push_str(ell);
        buf.guess_segment_properties();
        // Glyphs come back in visual order for the paragraph direction.
        if self.paras[l.para].1.is_rtl() {
            buf.set_direction(rustybuzz::Direction::RightToLeft);
        }
        let out = rustybuzz::shape(rbf, &[], buf);
        let k = g.scale / upem;
        let eg: Vec<Glyph> = out
            .glyph_infos()
            .iter()
            .zip(out.glyph_positions())
            .map(|(gi, gp)| Glyph {
                gid: gi.glyph_id as u16,
                cluster: u32::MAX,
                adv: gp.x_advance as f32 * k,
                dx: gp.x_offset as f32 * k,
                dy: gp.y_offset as f32 * k,
                ..g
            })
            .collect();
        let ew: f32 = eg.iter().map(|g| g.adv).sum::<f32>() + self.tracking * eg.len() as f32;
        if let Some(w) = wrap {
            let lim = w / size + 1e-4;
            let mut e = l.vis_end;
            while e > l.range.start && self.width(l.range.start, e) + ew > lim {
                e = self.text[..e].char_indices().next_back().map_or(l.range.start, |c| c.0);
            }
            l.vis_end = self.trim_end(l.range.start, e);
        }
        l.ellipsis = Some((eg, ew));
        Ok(())
    }
}

/// Lines at a size, after wrapping and truncation.
struct Fitted {
    size: f32,
    lines: Vec<LineR>,
}

fn wrap_width(st: &TextState) -> Option<f32> {
    st.wrap_width.or(st.box_size.map(|b| b.0))
}

fn fit(ctx: &mut Ctx, sh: &Shaped, st: &TextState) -> Result<Fitted> {
    let check = |v: f32, what: &str| {
        if v.is_finite() && v > 0.0 { Ok(v) } else { Err(bad(format!("{what} must be positive and finite, got {v}"))) }
    };
    let range = |min: f32, max: f32| -> Result<(f32, f32)> {
        let (min, max) = (check(min, "size min")?, check(max, "size max")?);
        if min > max { Err(bad(format!("size min {min} > max {max}"))) } else { Ok((min, max)) }
    };
    let lh = st.line_height;
    let widest = |lines: &[LineR]| lines.iter().map(|l| sh.line_width(l)).fold(0.0f32, f32::max);
    let search = |min: f32, max: f32, fits: &dyn Fn(f32) -> bool| {
        if fits(max) {
            return max;
        }
        let (mut lo, mut hi) = (min, max);
        for _ in 0..24 {
            let mid = 0.5 * (lo + hi);
            if fits(mid) { lo = mid } else { hi = mid }
        }
        lo
    };
    let (size, wrap) = match st.size {
        SizeRule::Px(p) => (check(p, "size")?, wrap_width(st)),
        SizeRule::FitWidth { max_w, min, max } => {
            let (min, max) = range(min, max)?;
            check(max_w, "fit max_w")?;
            let wrap = wrap_width(st);
            let size = match wrap {
                // Unwrapped widths are linear in the size.
                None => {
                    let w1 = widest(&sh.break_lines(1.0, None));
                    if w1 <= 0.0 { max } else { (max_w / w1).clamp(min, max) }
                }
                Some(w) => search(min, max, &|s| widest(&sh.break_lines(s, Some(w))) * s <= max_w + 1e-3),
            };
            (size, wrap)
        }
        SizeRule::FitBox { w, h, min, max } => {
            let (min, max) = range(min, max)?;
            check(w, "fit box w")?;
            check(h, "fit box h")?;
            let fits = |s: f32| {
                let lines = sh.break_lines(s, Some(w));
                st.max_lines.is_none_or(|m| lines.len() <= m.max(1) as usize)
                    && widest(&lines) * s <= w + 1e-3
                    && sh.block_height(&lines, lh) * s <= h + 1e-3
            };
            (search(min, max, &fits), Some(w))
        }
    };
    let mut lines = sh.break_lines(size, wrap);
    sh.truncate(ctx, st, &mut lines, size, wrap)?;
    Ok(Fitted { size, lines })
}

/// Lay out without placing glyphs: (layout box, size, lines, per-line geometry).
pub(crate) fn layout(ctx: &mut Ctx, st: &TextState, place: bool) -> Result<Layout> {
    let sh = shape(ctx, st)?;
    let Fitted { size, lines } = fit(ctx, &sh, st)?;
    let lh = st.line_height;
    let widths: Vec<f32> = lines.iter().map(|l| sh.line_width(l) * size).collect();
    let text_w = widths.iter().copied().fold(0.0f32, f32::max);
    let metrics: Vec<(f32, f32)> =
        lines.iter().map(|l| { let (a, b) = sh.line_metrics(l, lh); (a * size, b * size) }).collect();
    let text_h: f32 = metrics.iter().map(|m| m.0 + m.1).sum();
    let (box_w, box_h) = match st.box_size {
        Some((w, h)) => (w, h),
        None => (text_w, text_h),
    };
    let box_h = box_h.max(st.min_height.unwrap_or(0.0));
    let first_baseline = metrics.first().map_or(0.0, |m| m.0);
    let y0 = match st.vertical_align {
        VerticalAlign::Top => 0.0,
        VerticalAlign::Middle => (box_h - text_h) / 2.0,
        VerticalAlign::Bottom => box_h - text_h,
        VerticalAlign::Baseline => -first_baseline,
    };
    let box_y = if st.vertical_align == VerticalAlign::Baseline { -first_baseline } else { 0.0 };
    let layout_box = RectF { x: 0.0, y: box_y, w: box_w, h: box_h };
    let mut out = Layout { glyphs: Vec::new(), layout_box, size, lines: lines.len() as u32 };
    if !place {
        return Ok(out);
    }

    let bidi = BidiInfo { text: &sh.text, original_classes: sh.bidi_classes.clone(), levels: sh.bidi_levels.clone(), paragraphs: Vec::new() };
    let mut y = y0;
    for (li, l) in lines.iter().enumerate() {
        let (above, below) = metrics[li];
        let baseline = y + above;
        y += above + below;
        let (pr, plevel) = &sh.paras[l.para];
        let rtl = plevel.is_rtl();
        let w = widths[li];
        let justify = st.align == TextAlign::Justify && !l.last_in_para && l.ellipsis.is_none();
        let spaces = if justify {
            sh.text[l.range.start..l.vis_end].chars().filter(|c| *c == ' ' || *c == '\u{a0}' || *c == '\u{3000}').count()
        } else {
            0
        };
        let extra = if spaces > 0 { ((box_w - w) / spaces as f32).max(0.0) } else { 0.0 };
        let free = box_w - w;
        let x0 = match (st.align, rtl) {
            (TextAlign::Center, _) => free / 2.0,
            (TextAlign::Start | TextAlign::Justify, false) | (TextAlign::End, true) => 0.0,
            (TextAlign::Start | TextAlign::Justify, true) | (TextAlign::End, false) => free,
        };
        let mut pen = x0;
        let mut put = |g: &Glyph, pen: &mut f32, first_of_cluster: bool, is_space: bool| {
            out.glyphs.push(Placed {
                var: g.var,
                gid: g.gid,
                x: *pen + g.dx * size,
                y: baseline - g.dy * size,
                px: size * g.scale,
                run: g.run,
                skew: g.skew,
                cluster: g.cluster,
            });
            *pen += g.adv * size;
            if first_of_cluster {
                *pen += sh.tracking * size;
            }
            if is_space {
                *pen += extra;
            }
        };
        let ell = l.ellipsis.as_ref().map(|e| e.0.as_slice()).unwrap_or(&[]);
        if rtl {
            for g in ell {
                put(g, &mut pen, true, false);
            }
        }
        if l.vis_end > l.range.start {
            let para = unicode_bidi::ParagraphInfo { range: pr.clone(), level: *plevel };
            let (levels, runs) = bidi.visual_runs(&para, l.range.start..l.vis_end);
            for r in runs {
                let run_rtl = levels[r.start].is_rtl();
                let mut its: Vec<&Item> =
                    sh.items.iter().filter(|it| it.range.start < r.end && it.range.end > r.start).collect();
                if run_rtl {
                    its.reverse();
                }
                for it in its {
                    let gs = &sh.glyphs[it.glyphs.clone()];
                    // Glyphs of one cluster are contiguous; tracking goes once per cluster.
                    let mut prev = u32::MAX;
                    for g in gs {
                        let c = g.cluster as usize;
                        if c < r.start || c >= r.end || c >= l.vis_end {
                            continue;
                        }
                        let ch = sh.text[c..].chars().next().unwrap_or(' ');
                        let first = g.cluster != prev;
                        prev = g.cluster;
                        if is_newline(ch) {
                            continue;
                        }
                        let is_space = first && matches!(ch, ' ' | '\u{a0}' | '\u{3000}');
                        put(g, &mut pen, first, is_space);
                    }
                }
            }
        }
        if !rtl {
            for g in ell {
                put(g, &mut pen, true, false);
            }
        }
    }
    Ok(out)
}
