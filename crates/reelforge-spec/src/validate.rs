//! `schema_version` migration and the structural checks serde cannot express.
//! Type-specific parameters are checked by the registered kinds (reelforge-timeline).

use crate::{Anim, AudioTrack, Composition, Container, Error, Lerp, Mask, PixelFormat, Result, Shape, Spec, TransitionSpec, SCHEMA_VERSION};
use std::collections::{BTreeMap, BTreeSet};

/// One step `from` version -> the next. Empty while only 0.1 exists; a future 0.2
/// adds `("0.1", to_0_2)` and bumps `SCHEMA_VERSION`.
type Migration = fn(&mut serde_json::Value) -> Result<()>;
const MIGRATIONS: &[(&str, &str, Migration)] = &[];

/// Upgrade a parsed spec document in place to `SCHEMA_VERSION`.
pub fn migrate(doc: &mut serde_json::Value) -> Result<()> {
    if !doc.is_object() {
        return Err(Error::spec("", "a spec is a JSON object"));
    }
    loop {
        let version = match doc.get("schema_version") {
            None => return Err(Error::spec("/schema_version", format!("missing; this build reads \"{SCHEMA_VERSION}\""))),
            Some(serde_json::Value::String(s)) => s.clone(),
            Some(_) => return Err(Error::spec("/schema_version", "must be a string like \"0.1\"")),
        };
        if version == SCHEMA_VERSION {
            return Ok(());
        }
        let Some(&(_, to, step)) = MIGRATIONS.iter().find(|(from, _, _)| *from == version) else {
            return Err(Error::spec(
                "/schema_version",
                format!("unknown version {version:?}; this build reads \"{SCHEMA_VERSION}\""),
            ));
        };
        step(doc)?;
        doc["schema_version"] = serde_json::Value::String(to.into());
    }
}

fn err<T>(path: impl Into<String>, msg: impl Into<String>) -> Result<T> {
    Err(Error::spec(path, msg))
}

fn finite(v: f64, path: &str) -> Result<()> {
    if v.is_finite() { Ok(()) } else { err(path, "must be a finite number") }
}

fn positive(v: f64, path: &str) -> Result<()> {
    if v.is_finite() && v > 0.0 { Ok(()) } else { err(path, format!("must be > 0, got {v}")) }
}

impl<T: Lerp> Anim<T> {
    /// Keys non-empty, finite, non-decreasing in time; eases well-formed.
    pub fn validate(&self, path: &str) -> Result<()> {
        match self {
            Anim::Static(v) => {
                if !v.is_finite() {
                    return err(path, "must be finite");
                }
            }
            Anim::Keyed(k) => {
                if k.keys.is_empty() {
                    return err(format!("{path}/keys"), "needs at least one key");
                }
                let mut prev = f64::NEG_INFINITY;
                for (i, key) in k.keys.iter().enumerate() {
                    let kp = format!("{path}/keys/{i}");
                    finite(key.t, &format!("{kp}/t"))?;
                    if key.t < prev {
                        return err(format!("{kp}/t"), format!("keys must be sorted by t ({} < {prev})", key.t));
                    }
                    prev = key.t;
                    let ctrl_ok = key.out_ctrl.as_ref().is_none_or(Lerp::is_finite) && key.in_ctrl.as_ref().is_none_or(Lerp::is_finite);
                    if !key.v.is_finite() || !ctrl_ok {
                        return err(format!("{kp}/v"), "must be finite");
                    }
                    if let Some(msg) = key.ease.check() {
                        return err(format!("{kp}/ease"), msg);
                    }
                }
            }
        }
        Ok(())
    }
}

/// ffmpeg codecs that can store an alpha plane in our pixel formats.
const ALPHA_CODECS: &[&str] = &["prores_ks", "ffv1"];
/// ffmpeg codecs a `.webm` file accepts.
const WEBM_CODECS: &[&str] = &["libvpx", "libvpx-vp9", "libaom-av1", "libsvtav1", "librav1e"];

impl Spec {
    /// Container / encoder / pixel format combinations the renderer can write.
    /// Callers that change `output` after loading (CLI overrides) run it again.
    pub fn validate_output(&self) -> Result<()> {
        let o = &self.output;
        let v = &o.video;
        let enc = v.encoder.as_str();
        let codec = v.params.get("codec").or(v.codec.as_ref()).map(String::as_str);
        let pix = v.pixel_format;
        if enc == "null" {
            return Ok(());
        }
        if o.container.is_sequence() {
            if enc != "image" {
                return err("/output/video/encoder", format!("{:?} output needs encoder \"image\", got {enc:?}", o.container));
            }
            if o.audio.is_some() {
                return err("/output/audio", "image sequences carry no audio; remove output.audio (render the sound separately)");
            }
        } else if enc == "image" {
            return err("/output/container", "encoder \"image\" writes png-sequence or jpeg-sequence");
        }
        if matches!(o.container, Container::Mkv | Container::Webm) && enc != "ffmpeg" {
            return err("/output/video/encoder", format!("{:?} output needs encoder \"ffmpeg\", got {enc:?}", o.container));
        }
        if o.container == Container::Webm {
            if !codec.is_some_and(|c| WEBM_CODECS.contains(&c)) {
                return err("/output/video/codec", format!("webm needs one of {WEBM_CODECS:?}"));
            }
            if o.audio.is_some() {
                return err("/output/audio", "webm output has no AAC audio; use mkv or mp4");
            }
        }
        if enc != "ffmpeg" {
            if v.codec.is_some() || v.preset.is_some() {
                return err("/output/video/codec", "codec and preset apply to the ffmpeg encoder only");
            }
            if pix != PixelFormat::Yuv420p {
                return err("/output/video/pixel_format", format!("encoder {enc:?} writes yuv420p only; use encoder \"ffmpeg\" for {pix:?}"));
            }
        }
        if pix.has_alpha() {
            if !codec.is_some_and(|c| ALPHA_CODECS.contains(&c)) {
                return err("/output/video/codec", format!("pixel format {pix:?} needs one of {ALPHA_CODECS:?}"));
            }
            if o.container == Container::Mp4 {
                return err("/output/container", "mp4 cannot carry alpha; use mov, mkv or webm");
            }
        }
        Ok(())
    }

    /// Structural checks after deserialisation; the first problem wins.
    pub fn validate(&self) -> Result<()> {
        let c = &self.canvas;
        for (v, name) in [(c.w, "w"), (c.h, "h")] {
            if v == 0 || v > 32768 {
                return err(format!("/canvas/{name}"), format!("must be 1..=32768, got {v}"));
            }
        }
        if let Some(d) = c.duration {
            positive(d, "/canvas/duration")?;
        }
        if !c.background.is_finite() {
            return err("/canvas/background", "must be finite");
        }
        if !(self.output.video.keyframe_interval.is_finite() && self.output.video.keyframe_interval > 0.0) {
            return err("/output/video/keyframe_interval", "must be > 0");
        }
        self.validate_output()?;
        let mut prev = f64::NEG_INFINITY;
        for (i, ch) in self.output.chapters.iter().enumerate() {
            let p = format!("/output/chapters/{i}/start");
            if !(ch.start.is_finite() && ch.start >= 0.0) {
                return err(p, "must be >= 0");
            }
            if ch.start < prev {
                return err(p, "chapters must be sorted by start");
            }
            prev = ch.start;
        }
        for (i, f) in self.fonts.iter().enumerate() {
            if f.files.is_empty() {
                return err(format!("/fonts/{i}/files"), "needs at least one file");
            }
        }
        for (i, fam) in self.font_fallback.iter().enumerate() {
            if !self.fonts.iter().any(|f| &f.family == fam) {
                return err(format!("/font_fallback/{i}"), format!("family {fam:?} is not declared in fonts"));
            }
        }
        self.root.validate("/root")?;
        for (id, comp) in &self.compositions {
            comp.validate(&format!("/compositions/{}", id.replace('~', "~0").replace('/', "~1")))?;
        }
        let ids: BTreeSet<&str> = self.audio.iter().filter_map(|t| t.id.as_deref()).collect();
        for (i, t) in self.audio.iter().enumerate() {
            t.validate(&format!("/audio/{i}"), &self.assets, &ids)?;
        }
        Ok(())
    }
}

impl Composition {
    fn validate(&self, path: &str) -> Result<()> {
        positive(self.duration, &format!("{path}/duration"))?;
        if let Some([w, h]) = self.size
            && (w == 0 || h == 0 || w > 32768 || h > 32768)
        {
            return err(format!("{path}/size"), "must be 1..=32768 in each dimension");
        }
        if let Some(bg) = &self.background {
            bg.validate(&format!("{path}/background"))?;
        }
        let mut ids: BTreeMap<&str, usize> = BTreeMap::new();
        for (i, l) in self.layers.iter().enumerate() {
            if let Some(id) = &l.id
                && ids.insert(id, i).is_some()
            {
                return err(format!("{path}/layers/{i}/id"), format!("duplicate layer id {id:?}"));
            }
        }
        for (i, l) in self.layers.iter().enumerate() {
            let lp = format!("{path}/layers/{i}");
            if l.kind.is_empty() {
                return err(format!("{lp}/type"), "must not be empty");
            }
            finite(l.start, &format!("{lp}/start"))?;
            if let Some(v) = l.in_point {
                finite(v, &format!("{lp}/in_point"))?;
            }
            if let Some(v) = l.out_point {
                finite(v, &format!("{lp}/out_point"))?;
            }
            if let (Some(a), Some(b)) = (l.in_point, l.out_point)
                && b <= a
            {
                return err(format!("{lp}/out_point"), format!("must be after in_point ({b} <= {a})"));
            }
            positive(l.speed, &format!("{lp}/speed"))?;
            if let Some(p) = &l.parent {
                match ids.get(p.as_str()) {
                    None => return err(format!("{lp}/parent"), format!("no layer with id {p:?} in this composition")),
                    Some(&j) if j == i => return err(format!("{lp}/parent"), "a layer cannot be its own parent"),
                    Some(_) => {}
                }
                // Walk up: a cycle revisits a layer.
                let mut seen = BTreeSet::from([i]);
                let mut cur = self.layers[ids[p.as_str()]].parent.as_deref().map(|q| ids.get(q).copied());
                seen.insert(ids[p.as_str()]);
                while let Some(Some(j)) = cur {
                    if !seen.insert(j) {
                        return err(format!("{lp}/parent"), "parent chain forms a cycle");
                    }
                    cur = self.layers[j].parent.as_deref().map(|q| ids.get(q).copied());
                }
            }
            let t = &l.transform;
            t.anchor.validate(&format!("{lp}/transform/anchor"))?;
            if let Some(p) = &t.position {
                p.validate(&format!("{lp}/transform/position"))?;
            }
            t.scale.validate(&format!("{lp}/transform/scale"))?;
            t.rotation.validate(&format!("{lp}/transform/rotation"))?;
            t.skew.validate(&format!("{lp}/transform/skew"))?;
            t.skew_axis.validate(&format!("{lp}/transform/skew_axis"))?;
            l.opacity.validate(&format!("{lp}/opacity"))?;
            for (m, mask) in l.masks.iter().enumerate() {
                mask.validate(&format!("{lp}/masks/{m}"))?;
            }
            if let Some(m) = &l.matte {
                match ids.get(m.layer.as_str()) {
                    None => return err(format!("{lp}/matte/layer"), format!("no layer with id {:?} in this composition", m.layer)),
                    Some(&j) if j == i => return err(format!("{lp}/matte/layer"), "a layer cannot be its own matte"),
                    Some(&j) if self.layers[j].matte.is_some() => {
                        return err(format!("{lp}/matte/layer"), "a matte layer cannot itself use a matte");
                    }
                    Some(_) => {}
                }
            }
            for (name, tr) in [("transition_in", &l.transition_in), ("transition_out", &l.transition_out)] {
                if let Some(tr) = tr {
                    tr.validate(&format!("{lp}/{name}"))?;
                }
            }
        }
        Ok(())
    }
}

impl TransitionSpec {
    fn validate(&self, path: &str) -> Result<()> {
        positive(self.duration, &format!("{path}/duration"))?;
        if let Some(msg) = self.ease.check() {
            return err(format!("{path}/ease"), msg);
        }
        Ok(())
    }
}

impl Mask {
    fn validate(&self, path: &str) -> Result<()> {
        self.feather.validate(&format!("{path}/feather"))?;
        self.shape.validate(&format!("{path}/shape"))
    }
}

impl Shape {
    /// Animated values well-formed; path data non-empty.
    pub fn validate(&self, path: &str) -> Result<()> {
        match self {
            Shape::Rect { rect, radius } => {
                rect.validate(&format!("{path}/rect"))?;
                radius.validate(&format!("{path}/radius"))
            }
            Shape::Ellipse { rect } => rect.validate(&format!("{path}/rect")),
            Shape::Path { d } if d.trim().is_empty() => err(format!("{path}/d"), "empty path data"),
            Shape::Path { .. } => Ok(()),
        }
    }
}

impl AudioTrack {
    fn validate(&self, path: &str, assets: &BTreeMap<String, String>, ids: &BTreeSet<&str>) -> Result<()> {
        self.gain_db.validate(&format!("{path}/gain_db"))?;
        for (i, c) in self.clips.iter().enumerate() {
            let cp = format!("{path}/clips/{i}");
            if !assets.contains_key(&c.asset) {
                return err(format!("{cp}/asset"), format!("no asset {:?}", c.asset));
            }
            finite(c.start, &format!("{cp}/start"))?;
            if !(c.trim_in.is_finite() && c.trim_in >= 0.0) {
                return err(format!("{cp}/trim_in"), "must be >= 0");
            }
            if let Some(o) = c.trim_out
                && !(o.is_finite() && o > c.trim_in)
            {
                return err(format!("{cp}/trim_out"), "must be after trim_in");
            }
            for (v, name) in [(c.fade_in, "fade_in"), (c.fade_out, "fade_out")] {
                if !(v.is_finite() && v >= 0.0) {
                    return err(format!("{cp}/{name}"), "must be >= 0");
                }
            }
            c.gain_db.validate(&format!("{cp}/gain_db"))?;
        }
        if let Some(d) = &self.duck {
            if !ids.contains(d.under.as_str()) {
                return err(format!("{path}/duck/under"), format!("no audio track with id {:?}", d.under));
            }
            if self.id.as_deref() == Some(d.under.as_str()) {
                return err(format!("{path}/duck/under"), "a track cannot duck under itself");
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use crate::{Anim, Error, Spec};

    fn spec_err(json: &str) -> (String, String) {
        match Spec::from_json(json) {
            Err(Error::Spec { path, msg }) => (path, msg),
            Err(e) => panic!("wrong error kind {e}"),
            Ok(_) => panic!("accepted invalid spec"),
        }
    }

    fn minimal(layers: &str) -> String {
        format!(r#"{{"schema_version":"0.1","canvas":{{"w":1080,"h":1920,"fps":30}},"root":{{"duration":2,"layers":[{layers}]}}}}"#)
    }

    #[test]
    fn parses_a_minimal_spec_with_free_params_and_keyframes() {
        let s = Spec::from_json(&minimal(
            r#"{"type":"solid","color":[1,0,0,1],"opacity":{"keys":[{"t":0,"v":0,"ease":"out-cubic"},{"t":1,"v":1}]},
                "transform":{"scale":{"keys":[{"t":0,"v":[1,1],"ease":{"cubic-bezier":[0.4,0,0.2,1]}},{"t":2,"v":[1.08,1.08]}]}}}"#,
        ))
        .unwrap();
        let l = &s.root.layers[0];
        assert_eq!(l.kind, "solid");
        assert!(l.params.contains_key("color"));
        assert_eq!(l.opacity.sample(1.0), 1.0);
        assert!(matches!(&l.transform.scale, Anim::Keyed(_)));
        assert_eq!(s.frame_count(), 60);
    }

    #[test]
    fn errors_carry_json_pointers() {
        let (p, m) = spec_err(&minimal(r#"{"type":"solid","opacity":{"keys":[{"t":0,"v":"x"}]}}"#));
        assert_eq!(p, "/root/layers/0/opacity/keys/0/v", "{m}");
        let (p, _) = spec_err(&minimal(r#"{"type":"solid","transform":{"scale":[1]}}"#));
        assert_eq!(p, "/root/layers/0/transform/scale");
        let (p, _) = spec_err(&minimal(r#"{"type":"solid","transform":{"scael":[1,1]}}"#));
        assert_eq!(p, "/root/layers/0/transform/scael");
        let (p, _) = spec_err(&minimal(r#"{"type":"solid","opacity":{"keys":[{"t":1,"v":0},{"t":0,"v":1}]}}"#));
        assert_eq!(p, "/root/layers/0/opacity/keys/1/t");
        let (p, _) = spec_err(&minimal(r#"{"type":"solid","opacity":{"keys":[]}}"#));
        assert_eq!(p, "/root/layers/0/opacity/keys");
        let (p, _) = spec_err(&minimal(r#"{"type":"solid","speed":0}"#));
        assert_eq!(p, "/root/layers/0/speed");
        let (p, _) = spec_err(&minimal(r#"{"type":"a","id":"x"},{"type":"b","id":"x"}"#));
        assert_eq!(p, "/root/layers/1/id");
        let (p, _) = spec_err(&minimal(r#"{"type":"a","id":"x","parent":"y"},{"type":"b","id":"y","parent":"x"}"#));
        assert_eq!(p, "/root/layers/0/parent");
        let (p, _) = spec_err(&minimal(r#"{"type":"a","matte":{"layer":"nope","mode":"alpha"}}"#));
        assert_eq!(p, "/root/layers/0/matte/layer");
        let (p, _) = spec_err(&minimal(r#"{"type":"a","transition_in":{"type":"crossfade","duration":-1}}"#));
        assert_eq!(p, "/root/layers/0/transition_in/duration");
        let (p, _) = spec_err(&minimal(r#"{"type":"a","opacity":{"keys":[{"t":0,"v":0,"ease":{"spring":{"stiffness":1,"damping":0,"mass":1}}}]}}"#));
        assert_eq!(p, "/root/layers/0/opacity/keys/0/ease");
        let (p, _) = spec_err(r#"{"schema_version":"0.1","canvas":{"w":8,"h":8,"fps":30},"output":{"chapters":[{"start":2,"title":"b"},{"start":1,"title":"a"}]},"root":{"duration":2,"layers":[]}}"#);
        assert_eq!(p, "/output/chapters/1/start");
        let (p, _) = spec_err(r#"{"schema_version":"0.1","canvas":{"w":0,"h":1920,"fps":30},"root":{"duration":2,"layers":[]}}"#);
        assert_eq!(p, "/canvas/w");
        let (p, _) = spec_err(r#"{"schema_version":"0.1","canvas":{"w":8,"h":8,"fps":"30/0"},"root":{"duration":2,"layers":[]}}"#);
        assert_eq!(p, "/canvas/fps");
    }

    #[test]
    fn schema_version_is_required_and_checked() {
        let (p, m) = spec_err(r#"{"canvas":{"w":8,"h":8,"fps":30},"root":{"duration":1,"layers":[]}}"#);
        assert_eq!(p, "/schema_version", "{m}");
        let (p, m) = spec_err(r#"{"schema_version":"9.9","canvas":{"w":8,"h":8,"fps":30},"root":{"duration":1,"layers":[]}}"#);
        assert_eq!(p, "/schema_version");
        assert!(m.contains("9.9"));
        let (p, _) = spec_err("[1,2]");
        assert_eq!(p, "");
        let (_, m) = spec_err("{\"a\":");
        assert!(m.contains("line 1"));
    }

    #[test]
    fn fractional_fps_and_round_trip() {
        let s = Spec::from_json(
            r#"{"schema_version":"0.1","canvas":{"w":8,"h":8,"fps":"30000/1001"},"root":{"duration":1.001,"layers":[{"type":"null","extra":{"k":1}}]}}"#,
        )
        .unwrap();
        assert_eq!(s.frame_count(), 30);
        let back = Spec::from_json(&serde_json::to_string(&s).unwrap()).unwrap();
        assert_eq!(back.root.layers[0].params["extra"]["k"], 1);
        assert_eq!(back.canvas.fps, s.canvas.fps);
    }
}
