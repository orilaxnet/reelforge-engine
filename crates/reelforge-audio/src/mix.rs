//! The spec's audio mixdown: tracks of clips, trims, gain envelopes, fades, ducking.
//!
//! Semantics (all times in seconds, sample positions rounded to the nearest frame):
//! - A clip plays source time `[trim_in, trim_out)` (default: to the end of the
//!   source) starting at composition time `start`; what falls outside
//!   `[0, duration)` is cut.
//! - Clip `gain_db` is sampled on clip-local time (0 at the clip's start), track
//!   `gain_db` on composition time. Envelopes are evaluated every [`STEP`] frames and
//!   interpolated linearly in dB between.
//! - `fade_in`/`fade_out` are linear amplitude ramps at the clip's ends; if they
//!   overlap they are scaled down to fit the clip.
//! - Ducking: a track with `duck { under, amount_db, attack, release }` is lowered
//!   by `|amount_db|` while track `under` is audible (10 ms RMS above
//!   [`DUCK_THRESHOLD_DB`]). The duck starts `attack` seconds *before* the trigger
//!   (look-ahead, so it is fully down when the voice starts) and recovers over
//!   `release` seconds; ramps are linear in dB.
//! - Tracks are summed; the sum is clamped to -1..1 ([`MixOptions::clamp`]).

use crate::{DecodeOptions, Pcm, decode_file};
use rayon::prelude::*;
use reelforge_spec::{Anim, AudioTrack, Error, Result, Spec};
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

/// A trigger track is "audible" when its 10 ms RMS exceeds this (dBFS).
pub const DUCK_THRESHOLD_DB: f32 = -45.0;
/// Frames between envelope evaluations.
pub const STEP: usize = 64;

/// Mixdown options.
#[derive(Clone, Debug)]
pub struct MixOptions {
    /// How sources are decoded.
    pub decode: DecodeOptions,
    /// Clamp the final mix to -1..1.
    pub clamp: bool,
}

impl Default for MixOptions {
    fn default() -> Self {
        MixOptions { decode: DecodeOptions::default(), clamp: true }
    }
}

/// Mix the spec's audio tracks over its whole duration.
pub fn mix_spec(spec: &Spec, base_dir: &Path, sample_rate: u32, channels: u16) -> Result<Pcm> {
    let mut opts = MixOptions::default();
    opts.decode.ffmpeg_target = (sample_rate, channels);
    mix(&spec.audio, &spec.assets, base_dir, spec.duration(), sample_rate, channels, &opts)
}

/// Mix `tracks` to `sample_rate`/`channels`, exactly `duration` long (rounded to
/// whole frames). `assets` maps clip asset keys to paths (relative ones resolve
/// against `base_dir`). Errors name the offending spec path (`/audio/1/clips/0/...`).
pub fn mix(
    tracks: &[AudioTrack],
    assets: &BTreeMap<String, String>,
    base_dir: &Path,
    duration: f64,
    sample_rate: u32,
    channels: u16,
    opts: &MixOptions,
) -> Result<Pcm> {
    if sample_rate == 0 || channels == 0 {
        return Err(Error::spec("/output/audio", format!("{sample_rate} Hz, {channels} channels")));
    }
    if !duration.is_finite() || duration < 0.0 {
        return Err(Error::spec("/canvas/duration", format!("audio needs a finite duration, got {duration}")));
    }
    let frames = (duration * sample_rate as f64).round() as usize;
    let order = validate(tracks, assets)?;

    // Decode every distinct source once, in parallel, at the output format.
    let keys: BTreeSet<&str> = tracks.iter().flat_map(|t| t.clips.iter().map(|c| c.asset.as_str())).collect();
    let decoded: Vec<(&str, Pcm)> = keys
        .into_par_iter()
        .map(|k| {
            let path = base_dir.join(&assets[k]);
            let pcm = decode_file(&path, &opts.decode)?.remix(channels).resample(sample_rate)?;
            Ok((k, pcm))
        })
        .collect::<Result<_>>()?;
    let sources: BTreeMap<&str, Pcm> = decoded.into_iter().collect();

    let mut pcm = mix_chunked(tracks, &sources, &order, frames, sample_rate, channels, CHUNK_SECONDS)?;
    if opts.clamp {
        pcm.samples.iter_mut().for_each(|v| *v = v.clamp(-1.0, 1.0));
    }
    Ok(pcm)
}

/// Output frames mixed at a time: tracks are never held whole, only one chunk each.
const CHUNK_SECONDS: usize = 10;

/// One clip placed on the output: source range `[s0, s0 + len)` lands at `d0`.
struct Placed<'a> {
    src: &'a Pcm,
    s0: usize,
    len: usize,
    d0: i64,
    gain: &'a Anim<f32>,
    fi: f64,
    fo: f64,
}

struct TrackPlan<'a> {
    clips: Vec<Placed<'a>>,
    gain: &'a Anim<f32>,
    /// The duck envelope (dB per 10 ms block boundary), once computed.
    duck_level: Option<Vec<f32>>,
}

/// Per-frame gain over `[k0, k1)` of `a` on a `frames`-long span: constant, or the
/// envelope evaluated for that range only (`k0` a multiple of [`STEP`]).
enum GainRange {
    Const(f32),
    Curve(Vec<f32>),
}

impl GainRange {
    fn new(a: &Anim<f32>, k0: usize, k1: usize, frames: usize, rate: u32) -> GainRange {
        match a {
            Anim::Static(v) => GainRange::Const(db_to_amp(*v)),
            a => GainRange::Curve(envelope_range(|t| a.sample(t), k0, k1, frames, rate, 0.0).into_iter().map(db_to_amp).collect()),
        }
    }
    /// Gain at absolute index `k` (`k0 <= k < k1` of `new`).
    fn at(&self, k: usize, k0: usize) -> f32 {
        match self {
            GainRange::Const(g) => *g,
            GainRange::Curve(c) => c[k - k0],
        }
    }
}

fn gcd(a: usize, b: usize) -> usize {
    if b == 0 { a } else { gcd(b, a % b) }
}

/// Mix chunk by chunk (`chunk_seconds` of output, rounded up to a whole number of duck
/// blocks and envelope steps so every chunk edge is also one of theirs): the same
/// float operations in the same order as mixing whole tracks, in bounded memory.
fn mix_chunked(tracks: &[AudioTrack], sources: &BTreeMap<&str, Pcm>, order: &[usize], frames: usize, sample_rate: u32, channels: u16, chunk_seconds: usize) -> Result<Pcm> {
    let ch = channels as usize;
    let block = (sample_rate as usize / 100).max(1);
    let unit = block / gcd(block, STEP) * STEP;
    let chunk = (chunk_seconds * sample_rate as usize).div_ceil(unit).max(1) * unit;

    let mut plans: Vec<TrackPlan> = tracks
        .iter()
        .map(|t| {
            let clips = t
                .clips
                .iter()
                .filter_map(|c| {
                    let src = &sources[c.asset.as_str()];
                    let s0 = (c.trim_in * sample_rate as f64).round() as usize;
                    let s1 = c.trim_out.map_or(src.frames(), |e| ((e * sample_rate as f64).round() as usize).min(src.frames()));
                    if s1 <= s0 {
                        return None;
                    }
                    let len = s1 - s0;
                    let d0 = (c.start * sample_rate as f64).round() as i64;
                    let (mut fi, mut fo) = (c.fade_in * sample_rate as f64, c.fade_out * sample_rate as f64);
                    if fi + fo > len as f64 {
                        let k = len as f64 / (fi + fo);
                        fi *= k;
                        fo *= k;
                    }
                    Some(Placed { src, s0, len, d0, gain: &c.gain_db, fi, fo })
                })
                .collect();
            TrackPlan { clips, gain: &t.gain_db, duck_level: None }
        })
        .collect();

    // Duck envelopes first, trigger before ducked: the trigger is mixed (with its own
    // duck) chunk by chunk and only its per-block audibility is kept.
    for &i in order {
        let Some(d) = &tracks[i].duck else { continue };
        let j = tracks.iter().position(|o| o.id.as_deref() == Some(d.under.as_str())).ok_or_else(|| Error::Internal("duck trigger".into()))?;
        let thresh = db_to_amp(DUCK_THRESHOLD_DB).powi(2);
        let mut active = Vec::with_capacity(frames.div_ceil(block));
        let mut buf = Vec::new();
        for f0 in (0..frames).step_by(chunk) {
            let f1 = (f0 + chunk).min(frames);
            mix_track_chunk(&plans[j], f0, f1, frames, sample_rate, ch, block, &mut buf);
            active.extend(buf.chunks(block * ch).map(|s| s.iter().map(|v| v * v).sum::<f32>() / s.len().max(1) as f32 > thresh));
        }
        plans[i].duck_level = Some(duck_levels(&active, d.amount_db, d.attack, d.release));
    }

    let mut out = vec![0.0f32; frames * ch];
    let mut buf = Vec::new();
    for f0 in (0..frames).step_by(chunk) {
        let f1 = (f0 + chunk).min(frames);
        // Sum in track order, as whole-track mixing does.
        for plan in &plans {
            mix_track_chunk(plan, f0, f1, frames, sample_rate, ch, block, &mut buf);
            out[f0 * ch..f1 * ch].iter_mut().zip(&buf).for_each(|(o, b)| *o += b);
        }
    }
    Ok(Pcm { sample_rate, channels, samples: out })
}

/// Frames `[f0, f1)` of one track into `buf`: clips, track gain, duck.
#[allow(clippy::too_many_arguments)]
fn mix_track_chunk(plan: &TrackPlan, f0: usize, f1: usize, frames: usize, rate: u32, ch: usize, block: usize, buf: &mut Vec<f32>) {
    buf.clear();
    buf.resize((f1 - f0) * ch, 0.0);
    for c in &plan.clips {
        // Clip-local range that lands inside this chunk (and inside the output).
        let k_lo = (f0 as i64 - c.d0).max(0) as usize;
        let k_hi = c.len.min((f1 as i64 - c.d0).max(0) as usize);
        if k_lo >= k_hi {
            continue;
        }
        let g0 = k_lo / STEP * STEP;
        let gain = GainRange::new(c.gain, g0, k_hi, c.len, rate);
        for k in k_lo..k_hi {
            let mut g = gain.at(k, g0);
            if c.fi > 0.0 && (k as f64) < c.fi {
                g *= (k as f64 / c.fi) as f32;
            }
            let left = (c.len - k) as f64;
            if c.fo > 0.0 && left < c.fo {
                g *= (left / c.fo) as f32;
            }
            let d = ((c.d0 + k as i64) as usize - f0) * ch;
            let s = (c.s0 + k) * ch;
            for j in 0..ch {
                buf[d + j] += c.src.samples[s + j] * g;
            }
        }
    }
    let unity = matches!(plan.gain, Anim::Static(v) if db_to_amp(*v) == 1.0);
    if !unity {
        let gain = GainRange::new(plan.gain, f0, f1, frames, rate);
        for (f, x) in buf.chunks_exact_mut(ch).enumerate() {
            let g = gain.at(f0 + f, f0);
            x.iter_mut().for_each(|v| *v *= g);
        }
    }
    if let Some(level) = &plan.duck_level {
        for (f, x) in buf.chunks_exact_mut(ch).enumerate() {
            let g = duck_amp(level, block, f0 + f);
            x.iter_mut().for_each(|v| *v *= g);
        }
    }
}

/// Check references and numbers; return the track order that renders every duck
/// trigger before the track it ducks.
fn validate(tracks: &[AudioTrack], assets: &BTreeMap<String, String>) -> Result<Vec<usize>> {
    let mut ids = BTreeMap::new();
    for (i, t) in tracks.iter().enumerate() {
        if let Some(id) = &t.id
            && ids.insert(id.as_str(), i).is_some()
        {
            return Err(Error::spec(format!("/audio/{i}/id"), format!("duplicate track id {id:?}")));
        }
        for (j, c) in t.clips.iter().enumerate() {
            let p = |f: &str| format!("/audio/{i}/clips/{j}/{f}");
            if !assets.contains_key(&c.asset) {
                return Err(Error::spec(p("asset"), format!("no asset {:?}", c.asset)));
            }
            if !c.start.is_finite() {
                return Err(Error::spec(p("start"), "must be finite"));
            }
            if !(c.trim_in.is_finite() && c.trim_in >= 0.0) {
                return Err(Error::spec(p("trim_in"), "must be >= 0"));
            }
            if let Some(e) = c.trim_out
                && !(e.is_finite() && e > c.trim_in)
            {
                return Err(Error::spec(p("trim_out"), "must be after trim_in"));
            }
            for (f, v) in [("fade_in", c.fade_in), ("fade_out", c.fade_out)] {
                if !(v.is_finite() && v >= 0.0) {
                    return Err(Error::spec(p(f), "must be >= 0"));
                }
            }
        }
    }
    for (i, t) in tracks.iter().enumerate() {
        if let Some(d) = &t.duck {
            let p = |f: &str| format!("/audio/{i}/duck/{f}");
            match ids.get(d.under.as_str()) {
                None => return Err(Error::spec(p("under"), format!("no track with id {:?}", d.under))),
                Some(&j) if j == i => return Err(Error::spec(p("under"), "a track cannot duck under itself")),
                _ => {}
            }
            for (f, v) in [("attack", d.attack), ("release", d.release)] {
                if !(v.is_finite() && v >= 0.0) {
                    return Err(Error::spec(p(f), "must be >= 0"));
                }
            }
            if !d.amount_db.is_finite() {
                return Err(Error::spec(p("amount_db"), "must be finite"));
            }
        }
    }
    // Depth-first order over duck edges; a cycle is an error.
    let mut order = Vec::with_capacity(tracks.len());
    let mut state = vec![0u8; tracks.len()]; // 0 new, 1 visiting, 2 done
    fn visit(i: usize, tracks: &[AudioTrack], ids: &BTreeMap<&str, usize>, state: &mut [u8], order: &mut Vec<usize>) -> Result<()> {
        match state[i] {
            2 => return Ok(()),
            1 => return Err(Error::spec(format!("/audio/{i}/duck/under"), "ducking forms a cycle")),
            _ => {}
        }
        state[i] = 1;
        if let Some(d) = &tracks[i].duck {
            visit(ids[d.under.as_str()], tracks, ids, state, order)?;
        }
        state[i] = 2;
        order.push(i);
        Ok(())
    }
    for i in 0..tracks.len() {
        visit(i, tracks, &ids, &mut state, &mut order)?;
    }
    Ok(order)
}

fn db_to_amp(db: f32) -> f32 {
    10f32.powf(db / 20.0)
}

/// Sample `f` (time in seconds, from `t0` at frame 0) every [`STEP`] frames and
/// interpolate linearly between: one value per frame.
pub fn envelope(f: impl Fn(f64) -> f32, frames: usize, rate: u32, t0: f64) -> Vec<f32> {
    envelope_range(f, 0, frames, frames, rate, t0)
}

/// `envelope(.., frames, ..)[k0..k1]` without the rest; `k0` must be a multiple of [`STEP`].
fn envelope_range(f: impl Fn(f64) -> f32, k0: usize, k1: usize, frames: usize, rate: u32, t0: f64) -> Vec<f32> {
    debug_assert!(k0 % STEP == 0 && k1 <= frames);
    let mut out = Vec::with_capacity(k1 - k0);
    let at = |k: usize| f(t0 + k as f64 / rate as f64);
    let mut k = k0;
    let mut a = at(k0);
    while k < k1 {
        let next = (k + STEP).min(frames);
        let b = at(next);
        let n = next - k;
        for i in 0..n {
            out.push(a + (b - a) * (i as f32 / n as f32));
        }
        a = b;
        k = next;
    }
    out.truncate(k1 - k0);
    out
}

/// Duck depth in dB at each 10 ms block boundary (`active.len() + 1` values), from
/// which blocks of the trigger are audible.
fn duck_levels(active: &[bool], amount_db: f32, attack: f64, release: f64) -> Vec<f32> {
    let blocks = active.len();
    let per_s = 100.0;
    let lookahead = (attack * per_s).ceil() as usize;
    let depth = -amount_db.abs();
    let down = if attack > 0.0 { depth.abs() / (attack * per_s) as f32 } else { f32::INFINITY };
    let up = if release > 0.0 { depth.abs() / (release * per_s) as f32 } else { f32::INFINITY };
    // Running "any active in [b, b + lookahead]" from the back.
    let mut next_active = usize::MAX;
    let mut soon = vec![false; blocks];
    for b in (0..blocks).rev() {
        if active[b] {
            next_active = b;
        }
        soon[b] = next_active != usize::MAX && next_active - b <= lookahead;
    }
    let mut level = Vec::with_capacity(blocks + 1);
    let mut cur = 0.0f32;
    level.push(cur);
    for &on in &soon {
        let target = if on { depth } else { 0.0 };
        cur = if target < cur { (cur - down).max(target) } else { (cur + up).min(target) };
        level.push(cur);
    }
    level
}

/// Linear gain of a ducked track at frame `f`.
fn duck_amp(level: &[f32], block: usize, f: usize) -> f32 {
    let (b, r) = (f / block, (f % block) as f32 / block as f32);
    db_to_amp(level[b] + (level[b + 1] - level[b]) * r)
}

#[cfg(test)]
mod tests {
    use super::*;
    use reelforge_spec::{AudioClip, Duck};

    fn clip(asset: &str, start: f64) -> AudioClip {
        AudioClip { asset: asset.into(), start, trim_in: 0.0, trim_out: None, gain_db: Anim::Static(0.0), fade_in: 0.0, fade_out: 0.0 }
    }
    fn track(id: Option<&str>, clips: Vec<AudioClip>) -> AudioTrack {
        AudioTrack { id: id.map(Into::into), gain_db: Anim::Static(0.0), clips, duck: None }
    }

    /// Writes constant-value mono WAVs; returns (dir, assets).
    fn fixtures(name: &str, files: &[(&str, f32, f32)]) -> (std::path::PathBuf, BTreeMap<String, String>) {
        let dir = std::env::temp_dir().join(format!("rf-mix-{name}-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let mut assets = BTreeMap::new();
        for &(key, value, secs) in files {
            let pcm = Pcm { sample_rate: 1000, channels: 1, samples: vec![value; (secs * 1000.0) as usize] };
            pcm.write_wav(&dir.join(format!("{key}.wav"))).unwrap();
            assets.insert(key.to_string(), format!("{key}.wav"));
        }
        (dir, assets)
    }

    fn opts() -> MixOptions {
        MixOptions { decode: DecodeOptions { ffmpeg: false, ..Default::default() }, clamp: true }
    }

    #[test]
    fn trims_offsets_gain_and_length() {
        let (dir, assets) = fixtures("trim", &[("a", 0.5, 1.0)]);
        let mut c = clip("a", 0.25);
        c.trim_in = 0.5;
        c.gain_db = Anim::Static(-6.0206); // x0.5
        let p = mix(&[track(None, vec![c])], &assets, &dir, 1.0, 1000, 2, &opts()).unwrap();
        assert_eq!(p.frames(), 1000);
        let at = |f: usize| p.samples[f * 2];
        assert_eq!(at(249), 0.0);
        assert!((at(250) - 0.25).abs() < 1e-4);
        assert!((at(749) - 0.25).abs() < 1e-4);
        assert_eq!(at(750), 0.0, "0.5 s of source after trim_in");
        assert_eq!(p.samples[500], p.samples[501], "mono to both channels");
    }

    #[test]
    fn fades_are_linear_and_fit_the_clip() {
        let (dir, assets) = fixtures("fade", &[("a", 1.0, 1.0)]);
        let mut c = clip("a", 0.0);
        c.fade_in = 0.1;
        c.fade_out = 0.2;
        let p = mix(&[track(None, vec![c.clone()])], &assets, &dir, 1.0, 1000, 1, &opts()).unwrap();
        assert_eq!(p.samples[0], 0.0);
        assert!((p.samples[50] - 0.5).abs() < 1e-6);
        assert_eq!(p.samples[500], 1.0);
        assert!((p.samples[900] - 0.5).abs() < 1e-6);
        // Overlapping fades scale to the clip: 0.8 + 0.8 on a 1 s clip -> 0.5 + 0.5.
        c.fade_in = 0.8;
        c.fade_out = 0.8;
        let p = mix(&[track(None, vec![c])], &assets, &dir, 1.0, 1000, 1, &opts()).unwrap();
        assert!((p.samples[500] - 1.0).abs() < 1e-2);
        assert!((p.samples[250] - 0.5).abs() < 1e-2);
    }

    #[test]
    fn sum_clamps_and_cuts_outside_duration() {
        let (dir, assets) = fixtures("sum", &[("a", 0.7, 2.0)]);
        let p = mix(&[track(None, vec![clip("a", -0.5)]), track(None, vec![clip("a", 0.0)])], &assets, &dir, 1.0, 1000, 1, &opts()).unwrap();
        assert_eq!(p.frames(), 1000);
        assert_eq!(p.samples[10], 1.0);
    }

    #[test]
    fn ducking_lowers_bed_under_voice_with_lookahead() {
        let (dir, assets) = fixtures("duck", &[("bed", 0.5, 3.0), ("voice", 0.5, 1.0)]);
        let voice = track(Some("vo"), vec![clip("voice", 1.0)]);
        let mut bed = track(None, vec![clip("bed", 0.0)]);
        bed.duck = Some(Duck { under: "vo".into(), amount_db: 12.0, attack: 0.1, release: 0.3 });
        // The bed is listed first: ordering must render the trigger first anyway.
        let p = mix(&[bed.clone(), voice.clone()], &assets, &dir, 3.0, 1000, 1, &MixOptions { clamp: false, ..opts() }).unwrap();
        let bed_at = |f: usize| p.samples[f] - if (1000..2000).contains(&f) { 0.5 } else { 0.0 };
        assert!((bed_at(500) - 0.5).abs() < 1e-5, "untouched before the look-ahead");
        assert!((bed_at(1000) - 0.5 * db_to_amp(-12.0)).abs() < 1e-3, "fully down when the voice starts");
        assert!((bed_at(1500) - 0.5 * db_to_amp(-12.0)).abs() < 1e-3);
        assert!(bed_at(2150) > bed_at(2050), "recovering");
        assert!((bed_at(2500) - 0.5).abs() < 1e-5, "recovered after release");

        bed.duck.as_mut().unwrap().under = "nobody".into();
        assert!(matches!(mix(&[bed.clone(), voice.clone()], &assets, &dir, 3.0, 1000, 1, &opts()), Err(Error::Spec { path, .. }) if path == "/audio/0/duck/under"));
        let mut a = track(Some("a"), vec![]);
        let mut b = track(Some("b"), vec![]);
        a.duck = Some(Duck { under: "b".into(), amount_db: 6.0, attack: 0.1, release: 0.1 });
        b.duck = Some(Duck { under: "a".into(), amount_db: 6.0, attack: 0.1, release: 0.1 });
        assert!(mix(&[a, b], &assets, &dir, 1.0, 1000, 1, &opts()).is_err(), "cycle");
    }

    #[test]
    fn spec_errors_carry_paths() {
        let (dir, assets) = fixtures("err", &[("a", 0.5, 1.0)]);
        let e = mix(&[track(None, vec![clip("zzz", 0.0)])], &assets, &dir, 1.0, 1000, 1, &opts()).unwrap_err();
        assert!(matches!(e, Error::Spec { ref path, .. } if path == "/audio/0/clips/0/asset"), "{e}");
        let mut c = clip("a", 0.0);
        c.trim_out = Some(-1.0);
        assert!(mix(&[track(None, vec![c])], &assets, &dir, 1.0, 1000, 1, &opts()).is_err());
        assert!(mix(&[], &assets, &dir, f64::NAN, 1000, 1, &opts()).is_err());
        assert_eq!(mix(&[], &assets, &dir, 0.5, 1000, 2, &opts()).unwrap().frames(), 500);
    }

    #[test]
    fn envelope_interpolates_between_steps() {
        let e = envelope(|t| t as f32 * 1000.0, 200, 1000, 0.0);
        assert_eq!(e.len(), 200);
        for (k, v) in e.iter().enumerate() {
            assert!((v - k as f32).abs() < 1e-3);
        }
    }

    /// A mix with a gain curve, fades, a track gain curve, a negative start and a duck
    /// chain (c under b under a), pinned bit for bit. The pin was measured on the
    /// whole-track mixer this chunked one replaced; it must hold for every chunk size.
    #[test]
    fn chunked_mix_matches_whole_track_mix_bit_for_bit() {
        let rate = 1000u32;
        let dir = std::env::temp_dir().join(format!("rf-mix-bits-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let wave = |f: f32| -> Vec<f32> { (0..9000).map(|i| (i as f32 * f).sin() * 0.6).collect() };
        let mut assets = BTreeMap::new();
        for (k, f) in [("a", 0.07f32), ("b", 0.31), ("c", 0.11)] {
            Pcm { sample_rate: rate, channels: 1, samples: wave(f) }.write_wav(&dir.join(format!("{k}.wav"))).unwrap();
            assets.insert(k.to_string(), format!("{k}.wav"));
        }
        let ramp = |a: (f64, f32), b: (f64, f32)| {
            let key = |(t, v): (f64, f32)| reelforge_spec::Keyframe { t, v, ease: Default::default(), out_ctrl: None, in_ctrl: None };
            Anim::Keyed(reelforge_spec::Keyframes { keys: vec![key(a), key(b)] })
        };
        let place = |asset: &str, start: f64, trim_in: f64, trim_out: Option<f64>, fade_in: f64, fade_out: f64, gain_db: Anim<f32>| AudioClip { asset: asset.into(), start, trim_in, trim_out, gain_db, fade_in, fade_out };
        let mut c = track(Some("c"), vec![place("c", -0.7, 0.0, None, 0.5, 1.5, ramp((0.0, 0.0), (3.0, -6.0)))]);
        c.gain_db = ramp((0.0, -3.0), (6.0, 2.0));
        c.duck = Some(Duck { under: "b".into(), amount_db: 9.0, attack: 0.2, release: 0.4 });
        let a = track(Some("a"), vec![place("a", 1.3, 0.25, Some(3.0), 0.0, 0.0, Anim::Static(0.0)), place("a", 6.1, 0.0, None, 0.0, 0.5, Anim::Static(0.0))]);
        let mut b = track(Some("b"), vec![place("b", 0.2, 0.5, None, 0.0, 0.0, Anim::Static(0.0))]);
        b.duck = Some(Duck { under: "a".into(), amount_db: 12.0, attack: 0.1, release: 0.3 });
        let tracks = vec![c, a, b];
        let mut hashes = Vec::new();
        for chunk_seconds in [1, 2, 3, 7, 1000] {
            let frames = 8000;
            let sources: BTreeMap<&str, Pcm> = assets.keys().map(|k| (k.as_str(), decode_file(&dir.join(&assets[k]), &opts().decode).unwrap())).collect();
            let order = validate(&tracks, &assets).unwrap();
            let p = mix_chunked(&tracks, &sources, &order, frames, rate, 1, chunk_seconds).unwrap();
            let h = p.samples.iter().fold(0xcbf29ce484222325u64, |h, v| (h ^ v.to_bits() as u64).wrapping_mul(0x100000001b3));
            hashes.push(h);
        }
        assert!(hashes.iter().all(|&h| h == hashes[0]), "chunk size changes the mix: {hashes:x?}");
        let p = mix(&tracks, &assets, &dir, 8.0, rate, 1, &MixOptions { clamp: false, ..opts() }).unwrap();
        let h = p.samples.iter().fold(0xcbf29ce484222325u64, |h, v| (h ^ v.to_bits() as u64).wrapping_mul(0x100000001b3));
        assert_eq!(h, hashes[0]);
        assert_eq!(h, 0x3ced94ff54afc63e, "pin");
    }
}
