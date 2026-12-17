//! Stroke outlines: trim, dash, then tiny-skia's stroker. All in content pixels.

use crate::StrokeSample;
use reelforge_spec::builtin::{LineCap, LineJoin};
use tiny_skia::{LineCap as SkCap, LineJoin as SkJoin, Path, PathBuilder, PathSegment, Stroke, StrokeDash};

/// Polyline-approximated length of one contour.
fn contour_len(segs: &[PathSegment]) -> f32 {
    let (mut len, mut cur, mut start) = (0.0f32, (0.0f32, 0.0f32), (0.0f32, 0.0f32));
    let d = |a: (f32, f32), b: (f32, f32)| ((a.0 - b.0).powi(2) + (a.1 - b.1).powi(2)).sqrt();
    for s in segs {
        match *s {
            PathSegment::MoveTo(p) => {
                cur = (p.x, p.y);
                start = cur;
            }
            PathSegment::LineTo(p) => {
                len += d(cur, (p.x, p.y));
                cur = (p.x, p.y);
            }
            PathSegment::QuadTo(c, p) => {
                let mut prev = cur;
                for i in 1..=24 {
                    let t = i as f32 / 24.0;
                    let u = 1.0 - t;
                    let q = (u * u * cur.0 + 2.0 * u * t * c.x + t * t * p.x, u * u * cur.1 + 2.0 * u * t * c.y + t * t * p.y);
                    len += d(prev, q);
                    prev = q;
                }
                cur = (p.x, p.y);
            }
            PathSegment::CubicTo(c1, c2, p) => {
                let mut prev = cur;
                for i in 1..=32 {
                    let t = i as f32 / 32.0;
                    let u = 1.0 - t;
                    let (a, b, c, e) = (u * u * u, 3.0 * u * u * t, 3.0 * u * t * t, t * t * t);
                    let q = (a * cur.0 + b * c1.x + c * c2.x + e * p.x, a * cur.1 + b * c1.y + c * c2.y + e * p.y);
                    len += d(prev, q);
                    prev = q;
                }
                cur = (p.x, p.y);
            }
            PathSegment::Close => {
                len += d(cur, start);
                cur = start;
            }
        }
    }
    len
}

fn contours(path: &Path) -> Vec<Vec<PathSegment>> {
    let mut out: Vec<Vec<PathSegment>> = Vec::new();
    for s in path.segments() {
        if matches!(s, PathSegment::MoveTo(_)) || out.is_empty() {
            out.push(Vec::new());
        }
        out.last_mut().unwrap().push(s);
    }
    out
}

fn build(segs: &[PathSegment]) -> Option<Path> {
    let mut pb = PathBuilder::new();
    for s in segs {
        match *s {
            PathSegment::MoveTo(p) => pb.move_to(p.x, p.y),
            PathSegment::LineTo(p) => pb.line_to(p.x, p.y),
            PathSegment::QuadTo(c, p) => pb.quad_to(c.x, c.y, p.x, p.y),
            PathSegment::CubicTo(a, b, p) => pb.cubic_to(a.x, a.y, b.x, b.y, p.x, p.y),
            PathSegment::Close => pb.close(),
        }
    }
    pb.finish()
}

/// Keep only `[from, to]` (path-length fractions over all contours together).
fn trim(path: &Path, from: f32, to: f32, res: f32) -> Option<Path> {
    let cs = contours(path);
    let lens: Vec<f32> = cs.iter().map(|c| contour_len(c)).collect();
    let total: f32 = lens.iter().sum();
    if total <= 0.0 {
        return None;
    }
    let (w0, w1) = (from * total, to * total);
    let mut pb = PathBuilder::new();
    let mut any = false;
    let mut at = 0.0f32;
    for (c, &l) in cs.iter().zip(&lens) {
        let (lo, hi) = (w0.max(at) - at, w1.min(at + l) - at);
        at += l;
        if hi <= lo || l <= 0.0 {
            continue;
        }
        let Some(p) = build(c) else { continue };
        let piece = if lo <= 0.0 && hi >= l {
            Some(p)
        } else {
            StrokeDash::new(vec![hi - lo, l + 1.0], -lo).and_then(|d| p.dash(&d, res))
        };
        if let Some(piece) = piece {
            pb.push_path(&piece);
            any = true;
        }
    }
    if any { pb.finish() } else { None }
}

/// The filled outline of stroking `path` with `s`; `None` when nothing is visible.
pub(crate) fn outline(path: &Path, s: &StrokeSample, res: f32) -> Option<Path> {
    if !(s.width.is_finite() && s.width > 0.0) {
        return None;
    }
    let mut p = path.clone();
    if let Some((a, b)) = s.trim {
        let (a, b) = (a.clamp(0.0, 1.0), b.clamp(0.0, 1.0));
        if b <= a {
            return None;
        }
        if a > 0.0 || b < 1.0 {
            p = trim(&p, a, b, res)?;
        }
    }
    if !s.dash.is_empty() {
        let mut arr = s.dash.clone();
        if arr.len() % 2 == 1 {
            arr.extend_from_within(..);
        }
        p = p.dash(&StrokeDash::new(arr, s.dash_offset)?, res)?;
    }
    let st = Stroke {
        width: s.width,
        miter_limit: s.miter_limit,
        line_cap: match s.cap {
            LineCap::Butt => SkCap::Butt,
            LineCap::Round => SkCap::Round,
            LineCap::Square => SkCap::Square,
        },
        line_join: match s.join {
            LineJoin::Miter => SkJoin::Miter,
            LineJoin::Round => SkJoin::Round,
            LineJoin::Bevel => SkJoin::Bevel,
        },
        dash: None,
    };
    p.stroke(&st, res)
}
