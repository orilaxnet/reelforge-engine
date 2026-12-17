//! SVG path data (`d` attribute, SVG 1.1 grammar) -> tiny-skia path. Arcs become cubics.

use reelforge_spec::{Error, Result};
use tiny_skia::{Path, PathBuilder};

fn err(msg: impl Into<String>) -> Error {
    Error::Decode { what: "svg path".into(), msg: msg.into() }
}

struct Lexer<'a> {
    s: &'a [u8],
    i: usize,
}

impl Lexer<'_> {
    fn skip_sep(&mut self) {
        while self.i < self.s.len() && (self.s[self.i].is_ascii_whitespace() || self.s[self.i] == b',') {
            self.i += 1;
        }
    }

    fn peek_cmd(&mut self) -> Option<u8> {
        self.skip_sep();
        self.s.get(self.i).copied().filter(|c| c.is_ascii_alphabetic() && *c != b'e' && *c != b'E')
    }

    fn at_number(&mut self) -> bool {
        self.skip_sep();
        matches!(self.s.get(self.i), Some(c) if c.is_ascii_digit() || matches!(c, b'-' | b'+' | b'.'))
    }

    fn number(&mut self) -> Result<f32> {
        self.skip_sep();
        let start = self.i;
        let s = self.s;
        let mut j = self.i;
        if j < s.len() && matches!(s[j], b'-' | b'+') {
            j += 1;
        }
        let mut digits = false;
        while j < s.len() && s[j].is_ascii_digit() {
            j += 1;
            digits = true;
        }
        if j < s.len() && s[j] == b'.' {
            j += 1;
            while j < s.len() && s[j].is_ascii_digit() {
                j += 1;
                digits = true;
            }
        }
        if !digits {
            return Err(err(format!("expected a number at byte {start}")));
        }
        if j < s.len() && matches!(s[j], b'e' | b'E') {
            let mut k = j + 1;
            if k < s.len() && matches!(s[k], b'-' | b'+') {
                k += 1;
            }
            if k < s.len() && s[k].is_ascii_digit() {
                while k < s.len() && s[k].is_ascii_digit() {
                    k += 1;
                }
                j = k;
            }
        }
        self.i = j;
        let txt = std::str::from_utf8(&s[start..j]).map_err(|_| err("bad number"))?;
        let v: f32 = txt.parse().map_err(|_| err(format!("bad number {txt:?}")))?;
        if !v.is_finite() {
            return Err(err(format!("number out of range {txt:?}")));
        }
        Ok(v)
    }

    /// Arc flags may be written without separators ("a1 1 0 01 5 5").
    fn flag(&mut self) -> Result<bool> {
        self.skip_sep();
        match self.s.get(self.i) {
            Some(b'0') => {
                self.i += 1;
                Ok(false)
            }
            Some(b'1') => {
                self.i += 1;
                Ok(true)
            }
            _ => Err(err(format!("expected an arc flag at byte {}", self.i))),
        }
    }
}

/// Parse SVG path data. Empty or invalid data is an error.
pub(crate) fn parse(d: &str) -> Result<Path> {
    let mut lx = Lexer { s: d.as_bytes(), i: 0 };
    let mut pb = PathBuilder::new();
    let (mut cx, mut cy) = (0f32, 0f32);
    let (mut sx, mut sy) = (0f32, 0f32);
    // Last control point for S/T reflection, and which command set it.
    let mut last_ctrl: Option<(u8, f32, f32)> = None;
    let mut cmd = match lx.peek_cmd() {
        Some(c @ (b'M' | b'm')) => c,
        _ => return Err(err("path data must start with M or m")),
    };
    lx.i += 1;
    let mut first_in_cmd = true;
    loop {
        let rel = cmd.is_ascii_lowercase();
        let (ox, oy) = if rel { (cx, cy) } else { (0.0, 0.0) };
        let mut ctrl = None;
        match cmd.to_ascii_uppercase() {
            b'M' => {
                let (x, y) = (lx.number()? + ox, lx.number()? + oy);
                if first_in_cmd {
                    pb.move_to(x, y);
                    (sx, sy) = (x, y);
                } else {
                    pb.line_to(x, y);
                }
                (cx, cy) = (x, y);
            }
            b'L' => {
                let (x, y) = (lx.number()? + ox, lx.number()? + oy);
                pb.line_to(x, y);
                (cx, cy) = (x, y);
            }
            b'H' => {
                cx = lx.number()? + ox;
                pb.line_to(cx, cy);
            }
            b'V' => {
                cy = lx.number()? + oy;
                pb.line_to(cx, cy);
            }
            b'C' | b'S' => {
                let (x1, y1) = if cmd.eq_ignore_ascii_case(&b'C') {
                    (lx.number()? + ox, lx.number()? + oy)
                } else {
                    match last_ctrl {
                        Some((b'C', px, py)) => (2.0 * cx - px, 2.0 * cy - py),
                        _ => (cx, cy),
                    }
                };
                let (x2, y2) = (lx.number()? + ox, lx.number()? + oy);
                let (x, y) = (lx.number()? + ox, lx.number()? + oy);
                pb.cubic_to(x1, y1, x2, y2, x, y);
                ctrl = Some((b'C', x2, y2));
                (cx, cy) = (x, y);
            }
            b'Q' | b'T' => {
                let (x1, y1) = if cmd.eq_ignore_ascii_case(&b'Q') {
                    (lx.number()? + ox, lx.number()? + oy)
                } else {
                    match last_ctrl {
                        Some((b'Q', px, py)) => (2.0 * cx - px, 2.0 * cy - py),
                        _ => (cx, cy),
                    }
                };
                let (x, y) = (lx.number()? + ox, lx.number()? + oy);
                pb.quad_to(x1, y1, x, y);
                ctrl = Some((b'Q', x1, y1));
                (cx, cy) = (x, y);
            }
            b'A' => {
                let (rx, ry, rot) = (lx.number()?, lx.number()?, lx.number()?);
                let (large, sweep) = (lx.flag()?, lx.flag()?);
                let (x, y) = (lx.number()? + ox, lx.number()? + oy);
                arc_to(&mut pb, (cx, cy), rx, ry, rot, large, sweep, (x, y));
                (cx, cy) = (x, y);
            }
            b'Z' => {
                pb.close();
                (cx, cy) = (sx, sy);
            }
            _ => return Err(err(format!("unknown command {:?}", cmd as char))),
        }
        last_ctrl = ctrl;
        first_in_cmd = false;
        // Implicit repetition of the same command (Z takes no arguments).
        if !cmd.eq_ignore_ascii_case(&b'Z') && lx.at_number() {
            continue;
        }
        match lx.peek_cmd() {
            Some(c) => {
                lx.i += 1;
                cmd = c;
                first_in_cmd = true;
            }
            None => {
                lx.skip_sep();
                if lx.i < lx.s.len() {
                    return Err(err(format!("unexpected byte at {}", lx.i)));
                }
                break;
            }
        }
    }
    pb.finish().ok_or_else(|| err("path is empty"))
}

/// SVG endpoint arc (F.6.5) as cubic segments of at most 90 degrees.
#[allow(clippy::too_many_arguments)]
fn arc_to(pb: &mut PathBuilder, p0: (f32, f32), rx: f32, ry: f32, rot_deg: f32, large: bool, sweep: bool, p1: (f32, f32)) {
    let (x0, y0, x1, y1) = (p0.0 as f64, p0.1 as f64, p1.0 as f64, p1.1 as f64);
    let (mut rx, mut ry) = ((rx as f64).abs(), (ry as f64).abs());
    if (x0 == x1 && y0 == y1) || rx == 0.0 || ry == 0.0 {
        pb.line_to(p1.0, p1.1);
        return;
    }
    let (s, c) = (rot_deg as f64).to_radians().sin_cos();
    let (dx, dy) = ((x0 - x1) / 2.0, (y0 - y1) / 2.0);
    let (x1p, y1p) = (c * dx + s * dy, -s * dx + c * dy);
    let lambda = (x1p * x1p) / (rx * rx) + (y1p * y1p) / (ry * ry);
    if lambda > 1.0 {
        let k = lambda.sqrt();
        rx *= k;
        ry *= k;
    }
    let num = rx * rx * ry * ry - rx * rx * y1p * y1p - ry * ry * x1p * x1p;
    let den = rx * rx * y1p * y1p + ry * ry * x1p * x1p;
    let mut co = (num / den).max(0.0).sqrt();
    if large == sweep {
        co = -co;
    }
    let (cxp, cyp) = (co * rx * y1p / ry, -co * ry * x1p / rx);
    let (cx, cy) = (c * cxp - s * cyp + (x0 + x1) / 2.0, s * cxp + c * cyp + (y0 + y1) / 2.0);
    let ang = |ux: f64, uy: f64, vx: f64, vy: f64| (ux * vy - uy * vx).atan2(ux * vx + uy * vy);
    let (ux, uy) = ((x1p - cxp) / rx, (y1p - cyp) / ry);
    let (vx, vy) = ((-x1p - cxp) / rx, (-y1p - cyp) / ry);
    let theta1 = ang(1.0, 0.0, ux, uy);
    let mut dtheta = ang(ux, uy, vx, vy);
    if !sweep && dtheta > 0.0 {
        dtheta -= std::f64::consts::TAU;
    } else if sweep && dtheta < 0.0 {
        dtheta += std::f64::consts::TAU;
    }
    let n = (dtheta.abs() / std::f64::consts::FRAC_PI_2).ceil().max(1.0) as usize;
    let step = dtheta / n as f64;
    let t = 4.0 / 3.0 * (step / 4.0).tan();
    let pt = |a: f64| {
        let (sa, ca) = a.sin_cos();
        (rx * ca, ry * sa)
    };
    let map = |x: f64, y: f64| ((c * x - s * y + cx) as f32, (s * x + c * y + cy) as f32);
    for i in 0..n {
        let a0 = theta1 + step * i as f64;
        let a1 = a0 + step;
        let (e0x, e0y) = pt(a0);
        let (e1x, e1y) = pt(a1);
        let (d0x, d0y) = (-rx * a0.sin(), ry * a0.cos());
        let (d1x, d1y) = (-rx * a1.sin(), ry * a1.cos());
        let c1 = map(e0x + t * d0x, e0y + t * d0y);
        let c2 = map(e1x - t * d1x, e1y - t * d1y);
        let end = if i + 1 == n { p1 } else { map(e1x, e1y) };
        pb.cubic_to(c1.0, c1.1, c2.0, c2.1, end.0, end.1);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn bounds(d: &str) -> (f32, f32, f32, f32) {
        let b = parse(d).unwrap().bounds();
        (b.left(), b.top(), b.right(), b.bottom())
    }

    #[test]
    fn absolute_relative_and_implicit_commands() {
        assert_eq!(bounds("M10 10 L20 10 L20 30 Z"), (10.0, 10.0, 20.0, 30.0));
        assert_eq!(bounds("m10,10 h10 v20 z"), (10.0, 10.0, 20.0, 30.0));
        assert_eq!(bounds("M0 0 10 0 10 10"), (0.0, 0.0, 10.0, 10.0));
        assert_eq!(bounds("M-1.5.5L2e1-3"), (-1.5, -3.0, 20.0, 0.5));
        assert_eq!(bounds("M0 0 C 0 10 10 10 10 0 S 20 -10 20 0"), (0.0, -10.0, 20.0, 10.0));
        assert_eq!(bounds("M0 0 Q5 10 10 0 T20 0"), (0.0, -10.0, 20.0, 10.0));
    }

    #[test]
    fn arcs_reach_their_extremes() {
        // Half circle of radius 10 from (0,0) to (20,0), sweeping through y = +10.
        let (l, t, r, b) = bounds("M0 0 A10 10 0 0 0 20 0");
        assert!((l, r) == (0.0, 20.0) && t.abs() < 1e-3 && (b - 10.0).abs() < 0.01, "{t} {b}");
        // Compact flags; a radius too small is scaled up.
        let (_, t, _, _) = bounds("M0 0a1 1 0 0120 0");
        assert!((t + 10.0).abs() < 0.01, "{t}");
    }

    #[test]
    fn invalid_data_is_an_error() {
        for d in ["", "L1 2", "M1", "M1 2 X3", "M1 2 L3", "M1 2 A1 1 0 2 0 3 3", "M1e999 0 L1 1"] {
            assert!(parse(d).is_err(), "{d:?}");
        }
    }
}
