//! Hand-written deserialisers that keep error paths precise: `Anim` (an untagged
//! enum would only say "did not match any variant") and the structs with free
//! `params` (`#[serde(flatten)]` buffers its input and loses the path).

use crate::{Anim, EffectSpec, Error, Keyframes, Layer, Params, Result, TransitionSpec};
use serde::de::value::{MapAccessDeserializer, SeqAccessDeserializer};
use serde::de::{self, DeserializeOwned, IntoDeserializer, MapAccess, SeqAccess, Visitor};
use serde::{Deserialize, Deserializer};
use std::fmt;
use std::marker::PhantomData;

/// Deserialise with the failing location reported as a JSON pointer.
pub(crate) fn from_value<T: DeserializeOwned>(value: serde_json::Value) -> Result<T> {
    serde_path_to_error::deserialize(value).map_err(|e| {
        let path = pointer(e.path());
        Error::spec(path, e.into_inner().to_string())
    })
}

/// Deserialise one value (e.g. a layer's `params`) whose pointer is `base`.
pub fn from_params<T: DeserializeOwned>(params: &Params, base: &str) -> Result<T> {
    serde_path_to_error::deserialize(serde_json::Value::Object(params.clone())).map_err(|e| {
        let path = format!("{base}{}", pointer(e.path()));
        Error::spec(path, e.into_inner().to_string())
    })
}

fn pointer(path: &serde_path_to_error::Path) -> String {
    use serde_path_to_error::Segment;
    let mut out = String::new();
    for seg in path.iter() {
        out.push('/');
        match seg {
            Segment::Seq { index } => out.push_str(&index.to_string()),
            Segment::Map { key } => out.push_str(&key.replace('~', "~0").replace('/', "~1")),
            Segment::Enum { variant } => out.push_str(variant),
            Segment::Unknown => out.push('?'),
        }
    }
    out
}

// ---------------------------------------------------------------- Anim

impl<'de, T: Deserialize<'de>> Deserialize<'de> for Anim<T> {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        d.deserialize_any(AnimVisitor(PhantomData))
    }
}

struct AnimVisitor<T>(PhantomData<T>);

impl<'de, T: Deserialize<'de>> Visitor<'de> for AnimVisitor<T> {
    type Value = Anim<T>;

    fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result {
        f.write_str("a value or {\"keys\": [{\"t\", \"v\", \"ease\"}, ...]}")
    }
    fn visit_map<A: MapAccess<'de>>(self, map: A) -> Result<Self::Value, A::Error> {
        Keyframes::deserialize(MapAccessDeserializer::new(map)).map(Anim::Keyed)
    }
    fn visit_seq<A: SeqAccess<'de>>(self, seq: A) -> Result<Self::Value, A::Error> {
        T::deserialize(SeqAccessDeserializer::new(seq)).map(Anim::Static)
    }
    fn visit_f64<E: de::Error>(self, v: f64) -> Result<Self::Value, E> {
        T::deserialize(v.into_deserializer()).map(Anim::Static)
    }
    fn visit_i64<E: de::Error>(self, v: i64) -> Result<Self::Value, E> {
        T::deserialize(v.into_deserializer()).map(Anim::Static)
    }
    fn visit_u64<E: de::Error>(self, v: u64) -> Result<Self::Value, E> {
        T::deserialize(v.into_deserializer()).map(Anim::Static)
    }
    fn visit_bool<E: de::Error>(self, v: bool) -> Result<Self::Value, E> {
        T::deserialize(v.into_deserializer()).map(Anim::Static)
    }
    fn visit_str<E: de::Error>(self, v: &str) -> Result<Self::Value, E> {
        T::deserialize(v.into_deserializer()).map(Anim::Static)
    }
}

// ---------------------------------------------------------------- structs with free params

/// Read `map.next_value()` into `slot`, rejecting duplicates.
fn set<'de, A: MapAccess<'de>, T: Deserialize<'de>>(map: &mut A, slot: &mut Option<T>, key: &'static str) -> Result<(), A::Error> {
    if slot.is_some() {
        return Err(de::Error::duplicate_field(key));
    }
    *slot = Some(map.next_value()?);
    Ok(())
}

fn extra<'de, A: MapAccess<'de>>(map: &mut A, params: &mut Params, key: String) -> Result<(), A::Error> {
    if params.contains_key(&key) {
        return Err(de::Error::custom(format!("duplicate field `{key}`")));
    }
    let v: serde_json::Value = map.next_value()?;
    params.insert(key, v);
    Ok(())
}

impl<'de> Deserialize<'de> for Layer {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        struct V;
        impl<'de> Visitor<'de> for V {
            type Value = Layer;
            fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result {
                f.write_str("a layer object with a \"type\"")
            }
            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Layer, A::Error> {
                let (mut id, mut kind, mut start, mut in_point, mut out_point, mut speed) = (None, None, None, None, None, None);
                let (mut looping, mut visible, mut parent, mut transform, mut opacity, mut blend) =
                    (None, None, None, None, None, None);
                let (mut effects, mut masks, mut matte, mut transition_in, mut transition_out) = (None, None, None, None, None);
                let mut params = Params::new();
                while let Some(key) = map.next_key::<String>()? {
                    match key.as_str() {
                        "id" => set(&mut map, &mut id, "id")?,
                        "type" => set(&mut map, &mut kind, "type")?,
                        "start" => set(&mut map, &mut start, "start")?,
                        "in_point" => set(&mut map, &mut in_point, "in_point")?,
                        "out_point" => set(&mut map, &mut out_point, "out_point")?,
                        "speed" => set(&mut map, &mut speed, "speed")?,
                        "loop" => set(&mut map, &mut looping, "loop")?,
                        "visible" => set(&mut map, &mut visible, "visible")?,
                        "parent" => set(&mut map, &mut parent, "parent")?,
                        "transform" => set(&mut map, &mut transform, "transform")?,
                        "opacity" => set(&mut map, &mut opacity, "opacity")?,
                        "blend" => set(&mut map, &mut blend, "blend")?,
                        "effects" => set(&mut map, &mut effects, "effects")?,
                        "masks" => set(&mut map, &mut masks, "masks")?,
                        "matte" => set(&mut map, &mut matte, "matte")?,
                        "transition_in" => set(&mut map, &mut transition_in, "transition_in")?,
                        "transition_out" => set(&mut map, &mut transition_out, "transition_out")?,
                        _ => extra(&mut map, &mut params, key)?,
                    }
                }
                Ok(Layer {
                    id: id.flatten(),
                    kind: kind.ok_or_else(|| de::Error::missing_field("type"))?,
                    start: start.unwrap_or(0.0),
                    in_point: in_point.flatten(),
                    out_point: out_point.flatten(),
                    speed: speed.unwrap_or(1.0),
                    looping: looping.unwrap_or(false),
                    visible: visible.unwrap_or(true),
                    parent: parent.flatten(),
                    transform: transform.unwrap_or_default(),
                    opacity: opacity.unwrap_or(Anim::Static(1.0)),
                    blend: blend.unwrap_or_default(),
                    effects: effects.unwrap_or_default(),
                    masks: masks.unwrap_or_default(),
                    matte: matte.flatten(),
                    transition_in: transition_in.flatten(),
                    transition_out: transition_out.flatten(),
                    params,
                })
            }
        }
        d.deserialize_map(V)
    }
}

impl<'de> Deserialize<'de> for EffectSpec {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        struct V;
        impl<'de> Visitor<'de> for V {
            type Value = EffectSpec;
            fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result {
                f.write_str("an effect object with a \"type\"")
            }
            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<EffectSpec, A::Error> {
                let (mut kind, mut enabled, mut params) = (None, None, Params::new());
                while let Some(key) = map.next_key::<String>()? {
                    match key.as_str() {
                        "type" => set(&mut map, &mut kind, "type")?,
                        "enabled" => set(&mut map, &mut enabled, "enabled")?,
                        _ => extra(&mut map, &mut params, key)?,
                    }
                }
                Ok(EffectSpec {
                    kind: kind.ok_or_else(|| de::Error::missing_field("type"))?,
                    enabled: enabled.unwrap_or(true),
                    params,
                })
            }
        }
        d.deserialize_map(V)
    }
}

impl<'de> Deserialize<'de> for TransitionSpec {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        struct V;
        impl<'de> Visitor<'de> for V {
            type Value = TransitionSpec;
            fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result {
                f.write_str("a transition object with \"type\" and \"duration\"")
            }
            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<TransitionSpec, A::Error> {
                let (mut kind, mut duration, mut ease, mut params) = (None, None, None, Params::new());
                while let Some(key) = map.next_key::<String>()? {
                    match key.as_str() {
                        "type" => set(&mut map, &mut kind, "type")?,
                        "duration" => set(&mut map, &mut duration, "duration")?,
                        "ease" => set(&mut map, &mut ease, "ease")?,
                        _ => extra(&mut map, &mut params, key)?,
                    }
                }
                Ok(TransitionSpec {
                    kind: kind.ok_or_else(|| de::Error::missing_field("type"))?,
                    duration: duration.ok_or_else(|| de::Error::missing_field("duration"))?,
                    ease: ease.unwrap_or_default(),
                    params,
                })
            }
        }
        d.deserialize_map(V)
    }
}
