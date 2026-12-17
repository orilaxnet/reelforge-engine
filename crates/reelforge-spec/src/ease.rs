//! Easing curves and keyframe sampling.

use crate::{Anim, Ease, Keyframe, Lerp, StepJump};

impl Ease {
    /// Eased progress for linear progress `p` in 0..1 (may overshoot for springs and beziers).
    /// `p` outside 0..1 is clamped.
    pub fn apply(self, p: f32) -> f32 {
        let p = if p.is_nan() { 0.0 } else { p.clamp(0.0, 1.0) };
        match self {
            Ease::Linear => p,
            Ease::Hold => {
                if p >= 1.0 {
                    1.0
                } else {
                    0.0
                }
            }
            Ease::Ease => cubic_bezier(0.25, 0.1, 0.25, 1.0, p),
            Ease::EaseIn => cubic_bezier(0.42, 0.0, 1.0, 1.0, p),
            Ease::EaseOut => cubic_bezier(0.0, 0.0, 0.58, 1.0, p),
            Ease::EaseInOut => cubic_bezier(0.42, 0.0, 0.58, 1.0, p),
            Ease::InQuad => p * p,
            Ease::OutQuad => 1.0 - (1.0 - p) * (1.0 - p),
            Ease::InOutQuad => in_out(p, |x| x * x),
            Ease::InCubic => p * p * p,
            Ease::OutCubic => 1.0 - (1.0 - p).powi(3),
            Ease::InOutCubic => in_out(p, |x| x * x * x),
            Ease::InQuart => p.powi(4),
            Ease::OutQuart => 1.0 - (1.0 - p).powi(4),
            Ease::InOutQuart => in_out(p, |x| x.powi(4)),
            Ease::InExpo => in_expo(p),
            Ease::OutExpo => 1.0 - in_expo(1.0 - p),
            Ease::InOutExpo => in_out(p, in_expo),
            Ease::CubicBezier([x1, y1, x2, y2]) => cubic_bezier(x1, y1, x2, y2, p),
            Ease::Spring { stiffness, damping, mass } => spring(stiffness, damping, mass, p),
            Ease::Steps { n, jump } => steps(n, jump, p),
        }
    }

    /// Why this ease is invalid, if it is.
    pub(crate) fn check(self) -> Option<String> {
        match self {
            Ease::CubicBezier(c) => {
                if c.iter().any(|v| !v.is_finite()) {
                    Some("cubic-bezier values must be finite".into())
                } else if !(0.0..=1.0).contains(&c[0]) || !(0.0..=1.0).contains(&c[2]) {
                    Some("cubic-bezier x1 and x2 must be in 0..1".into())
                } else {
                    None
                }
            }
            Ease::Spring { stiffness, damping, mass } => {
                if !(stiffness.is_finite() && stiffness > 0.0) {
                    Some("spring stiffness must be > 0".into())
                } else if !(mass.is_finite() && mass > 0.0) {
                    Some("spring mass must be > 0".into())
                } else if !(damping.is_finite() && damping > 0.0) {
                    Some("spring damping must be > 0 (an undamped spring never settles)".into())
                } else {
                    None
                }
            }
            Ease::Steps { n, jump } => {
                let min = if jump == StepJump::None { 2 } else { 1 };
                (n < min).then(|| format!("steps n must be >= {min} for jump {jump:?}"))
            }
            _ => None,
        }
    }
}

/// Symmetric in-out from an ease-in curve.
fn in_out(p: f32, ease_in: impl Fn(f32) -> f32) -> f32 {
    if p < 0.5 {
        ease_in(2.0 * p) / 2.0
    } else {
        1.0 - ease_in(2.0 * (1.0 - p)) / 2.0
    }
}

fn in_expo(p: f32) -> f32 {
    if p <= 0.0 { 0.0 } else { (2.0f32).powf(10.0 * p - 10.0) }
}

/// CSS `cubic-bezier(x1, y1, x2, y2)`: solve x(s) = p for s, return y(s).
fn cubic_bezier(x1: f32, y1: f32, x2: f32, y2: f32, p: f32) -> f32 {
    if p <= 0.0 {
        return 0.0;
    }
    if p >= 1.0 {
        return 1.0;
    }
    let (x1, y1, x2, y2, p) = (x1 as f64, y1 as f64, x2 as f64, y2 as f64, p as f64);
    // B(s) = 3(1-s)^2 s c1 + 3(1-s) s^2 c2 + s^3, as a polynomial a s^3 + b s^2 + c s.
    let coef = |c1: f64, c2: f64| {
        let c = 3.0 * c1;
        let b = 3.0 * (c2 - c1) - c;
        (1.0 - c - b, b, c)
    };
    let (ax, bx, cx) = coef(x1, x2);
    let (ay, by, cy) = coef(y1, y2);
    let x_at = |s: f64| ((ax * s + bx) * s + cx) * s;
    let dx_at = |s: f64| (3.0 * ax * s + 2.0 * bx) * s + cx;
    let mut s = p;
    let mut solved = false;
    for _ in 0..8 {
        let err = x_at(s) - p;
        if err.abs() < 1e-7 {
            solved = true;
            break;
        }
        let d = dx_at(s);
        if d.abs() < 1e-6 {
            break;
        }
        s -= err / d;
    }
    if !solved || !(0.0..=1.0).contains(&s) {
        // x(s) is monotonic on 0..1 because x1, x2 are in 0..1: bisect.
        let (mut lo, mut hi) = (0.0, 1.0);
        s = p;
        for _ in 0..60 {
            if x_at(s) < p {
                lo = s;
            } else {
                hi = s;
            }
            s = 0.5 * (lo + hi);
        }
    }
    (((ay * s + by) * s + cy) * s) as f32
}

/// A damped spring released at 0 towards 1. The segment spans the settle time (the
/// time after which the deviation stays below 0.1%), so `p = 1` lands at exactly 1.
fn spring(k: f32, c: f32, m: f32, p: f32) -> f32 {
    if p >= 1.0 {
        return 1.0;
    }
    let (k, c, m, p) = (k as f64, c as f64, m as f64, p as f64);
    let w0 = (k / m).sqrt();
    let zeta = c / (2.0 * (k * m).sqrt());
    let ln1000 = 1000f64.ln();
    let x = if zeta < 1.0 - 1e-6 {
        let settle = ln1000 / (zeta * w0);
        let tau = p * settle;
        let wd = w0 * (1.0 - zeta * zeta).sqrt();
        1.0 - (-zeta * w0 * tau).exp() * ((wd * tau).cos() + zeta * w0 / wd * (wd * tau).sin())
    } else if zeta <= 1.0 + 1e-6 {
        // (1 + u) e^-u = 1e-3 at u ~= 9.2335.
        let tau = p * 9.2335 / w0;
        1.0 - (-w0 * tau).exp() * (1.0 + w0 * tau)
    } else {
        let s = (zeta * zeta - 1.0).sqrt();
        let (r1, r2) = (-w0 * (zeta - s), -w0 * (zeta + s));
        let tau = p * ln1000 / -r1;
        1.0 - (r2 * (r1 * tau).exp() - r1 * (r2 * tau).exp()) / (r2 - r1)
    };
    x as f32
}

/// CSS `steps(n, jump-*)`.
fn steps(n: u32, jump: StepJump, p: f32) -> f32 {
    let n = n.max(1) as i64;
    let mut step = (p as f64 * n as f64).floor() as i64;
    if matches!(jump, StepJump::Start | StepJump::Both) {
        step += 1;
    }
    let jumps = match jump {
        StepJump::Start | StepJump::End => n,
        StepJump::None => n - 1,
        StepJump::Both => n + 1,
    };
    if jumps <= 0 {
        return if p >= 1.0 { 1.0 } else { 0.0 };
    }
    step = step.clamp(0, jumps);
    if p >= 1.0 {
        return 1.0;
    }
    step as f32 / jumps as f32
}

impl<T: Lerp> Anim<T> {
    /// Value at layer-local time `t`. Values hold before the first and after the last
    /// key; each segment uses the ease of the key that starts it. With `out_ctrl` /
    /// `in_ctrl` the segment follows a cubic Bezier path at constant speed (a motion
    /// path) and the ease drives the distance along it.
    ///
    /// A keyed property must have at least one key (`Spec::from_json` enforces it).
    pub fn sample(&self, t: f64) -> T {
        let keys = match self {
            Anim::Static(v) => return v.clone(),
            Anim::Keyed(k) => &k.keys,
        };
        let (Some(first), Some(last)) = (keys.first(), keys.last()) else {
            panic!("Anim::sample on an empty key list (validated specs never have one)");
        };
        if t >= last.t {
            return last.v.clone();
        }
        if t <= first.t || t.is_nan() {
            return first.v.clone();
        }
        let i = keys.partition_point(|k| k.t <= t).saturating_sub(1).min(keys.len() - 2);
        let (a, b) = (&keys[i], &keys[i + 1]);
        let dt = b.t - a.t;
        if dt <= 0.0 {
            return b.v.clone();
        }
        let e = a.ease.apply(((t - a.t) / dt) as f32);
        if a.out_ctrl.is_some() || b.in_ctrl.is_some() {
            return path_point(a, b, e);
        }
        a.v.lerp(&b.v, e)
    }
}

/// Point at eased distance fraction `e` along the Bezier from `a` to `b`.
fn path_point<T: Lerp>(a: &Keyframe<T>, b: &Keyframe<T>, e: f32) -> T {
    let p1 = a.out_ctrl.as_ref().unwrap_or(&a.v);
    let p2 = b.in_ctrl.as_ref().unwrap_or(&b.v);
    let at = |s: f32| -> T {
        let (q0, q1, q2) = (a.v.lerp(p1, s), p1.lerp(p2, s), p2.lerp(&b.v, s));
        let (r0, r1) = (q0.lerp(&q1, s), q1.lerp(&q2, s));
        r0.lerp(&r1, s)
    };
    // Arc-length table; types without a distance fall back to the curve parameter.
    const N: usize = 24;
    let mut len = [0f32; N + 1];
    let mut prev = a.v.clone();
    for i in 1..=N {
        let cur = at(i as f32 / N as f32);
        len[i] = len[i - 1] + prev.distance(&cur);
        prev = cur;
    }
    let total = len[N];
    if total.is_nan() || total <= 0.0 || !(0.0..=1.0).contains(&e) {
        return at(e);
    }
    let target = e * total;
    let j = len.partition_point(|&l| l < target).clamp(1, N);
    let seg = len[j] - len[j - 1];
    let f = if seg > 0.0 { (target - len[j - 1]) / seg } else { 0.0 };
    at((j as f32 - 1.0 + f) / N as f32)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Keyframes;

    fn close(a: f32, b: f32, tol: f32) -> bool {
        (a - b).abs() <= tol
    }

    #[test]
    fn named_eases_hit_endpoints_and_known_midpoints() {
        let all = [
            Ease::Linear,
            Ease::Ease,
            Ease::EaseIn,
            Ease::EaseOut,
            Ease::EaseInOut,
            Ease::InQuad,
            Ease::OutQuad,
            Ease::InOutQuad,
            Ease::InCubic,
            Ease::OutCubic,
            Ease::InOutCubic,
            Ease::InQuart,
            Ease::OutQuart,
            Ease::InOutQuart,
            Ease::InExpo,
            Ease::OutExpo,
            Ease::InOutExpo,
        ];
        for e in all {
            assert!(close(e.apply(0.0), 0.0, 1e-3), "{e:?} at 0");
            assert!(close(e.apply(1.0), 1.0, 1e-6), "{e:?} at 1");
        }
        assert!(close(Ease::InCubic.apply(0.5), 0.125, 1e-6));
        assert!(close(Ease::OutCubic.apply(0.5), 0.875, 1e-6));
        assert!(close(Ease::InOutCubic.apply(0.25), 0.0625, 1e-6));
        // Chromium's value for ease-in-out at 0.5 and CSS ease at 0.25.
        assert!(close(Ease::EaseInOut.apply(0.5), 0.5, 1e-5));
        assert!(close(Ease::Ease.apply(0.25), 0.4085, 2e-3));
    }

    #[test]
    fn bezier_matches_linear_when_control_points_are_on_the_diagonal() {
        for i in 0..=20 {
            let p = i as f32 / 20.0;
            assert!(close(Ease::CubicBezier([0.25, 0.25, 0.75, 0.75]).apply(p), p, 1e-5));
        }
        // Overshooting y is allowed.
        let back = Ease::CubicBezier([0.34, 1.56, 0.64, 1.0]);
        assert!((0..100).map(|i| back.apply(i as f32 / 100.0)).fold(0f32, f32::max) > 1.05);
    }

    #[test]
    fn spring_starts_at_zero_settles_at_one_and_overshoots_when_underdamped() {
        let s = Ease::Spring { stiffness: 170.0, damping: 8.0, mass: 1.0 };
        assert!(close(s.apply(0.0), 0.0, 1e-6));
        assert_eq!(s.apply(1.0), 1.0);
        assert!(close(s.apply(0.999), 1.0, 2e-3));
        assert!((0..100).map(|i| s.apply(i as f32 / 100.0)).fold(0f32, f32::max) > 1.1);
        let crit = Ease::Spring { stiffness: 100.0, damping: 20.0, mass: 1.0 };
        let over = Ease::Spring { stiffness: 100.0, damping: 60.0, mass: 1.0 };
        for e in [crit, over] {
            let v: Vec<f32> = (0..=50).map(|i| e.apply(i as f32 / 50.0)).collect();
            assert!(v.windows(2).all(|w| w[1] >= w[0] - 1e-6), "{e:?} monotonic");
            assert!(close(v[49], 1.0, 2e-3), "{e:?} settles: {}", v[49]);
        }
    }

    #[test]
    fn steps_follow_css() {
        let st = |n, jump, p| Ease::Steps { n, jump }.apply(p);
        assert_eq!(st(4, StepJump::End, 0.0), 0.0);
        assert_eq!(st(4, StepJump::End, 0.3), 0.25);
        assert_eq!(st(4, StepJump::Start, 0.0), 0.25);
        assert_eq!(st(4, StepJump::Start, 0.3), 0.5);
        assert_eq!(st(3, StepJump::None, 0.5), 0.5);
        assert_eq!(st(3, StepJump::Both, 0.1), 0.25);
        assert_eq!(st(3, StepJump::Both, 1.0), 1.0);
        assert!(Ease::Steps { n: 1, jump: StepJump::None }.check().is_some());
    }

    fn keyed<T>(keys: Vec<(f64, T, Ease)>) -> Anim<T> {
        Anim::Keyed(Keyframes {
            keys: keys.into_iter().map(|(t, v, ease)| Keyframe { t, v, ease, out_ctrl: None, in_ctrl: None }).collect(),
        })
    }

    #[test]
    fn sample_holds_outside_keys_and_uses_the_starting_keys_ease() {
        let a = keyed(vec![(1.0, 0.0f32, Ease::InCubic), (3.0, 8.0, Ease::Hold), (4.0, 2.0, Ease::Linear)]);
        assert_eq!(a.sample(0.0), 0.0);
        assert_eq!(a.sample(2.0), 1.0); // 8 * 0.5^3
        assert_eq!(a.sample(3.5), 8.0); // hold
        assert_eq!(a.sample(4.0), 2.0);
        assert_eq!(a.sample(9.0), 2.0);
        assert_eq!(Anim::Static([1.0f32, 2.0]).sample(5.0), [1.0, 2.0]);
        // Equal times are a jump.
        let j = keyed(vec![(1.0, 0.0f32, Ease::Linear), (1.0, 5.0, Ease::Linear)]);
        assert_eq!(j.sample(1.0), 5.0);
    }

    #[test]
    fn motion_path_moves_at_constant_speed_along_the_curve() {
        // A quarter-circle-ish path from (0,0) to (100,100) bulging through (100,0).
        let k = Anim::Keyed(Keyframes {
            keys: vec![
                Keyframe { t: 0.0, v: [0.0f32, 0.0], ease: Ease::Linear, out_ctrl: Some([55.0, 0.0]), in_ctrl: None },
                Keyframe { t: 1.0, v: [100.0, 100.0], ease: Ease::Linear, out_ctrl: None, in_ctrl: Some([100.0, 45.0]) },
            ],
        });
        let pts: Vec<[f32; 2]> = (0..=10).map(|i| k.sample(i as f64 / 10.0)).collect();
        let d: Vec<f32> = pts.windows(2).map(|w| w[0].distance(&w[1])).collect();
        let (lo, hi) = d.iter().fold((f32::MAX, 0f32), |(l, h), &x| (l.min(x), h.max(x)));
        assert!(hi / lo < 1.03, "uneven speed {d:?}");
        assert!(pts[5][0] > 60.0 && pts[5][1] < 40.0, "curve bulges: {:?}", pts[5]);
        assert_eq!(pts[10], [100.0, 100.0]);
    }
}
