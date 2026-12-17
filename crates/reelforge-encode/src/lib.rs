//! Video (and later audio) encoders behind one trait, registered by name.
//!
//! - `openh264`: Cisco OpenH264 (BSD-2), built from source and linked. H.264.
//! - `rav1e`: AV1, pure Rust (BSD-2).
//! - `ffmpeg`: raw I420 into an `ffmpeg` subprocess (libx264 by default). Never
//!   linked; the process writes its own container.
//! - `image`: PNG (RGBA) or JPEG image sequence, one file per frame.
//! - `ffmpeg-h264`: the same x264 read back as Annex B packets; segment-parallel,
//!   muxed with the audio in one pass.
//! - `null`: discards frames, for timing the compositor alone.
//!
//! Contract: INTERFACES.md.

use reelforge_spec::{ColorTags, Error, Rational, Result};
use std::collections::BTreeMap;
use std::ops::Range;
use std::path::PathBuf;

pub use reelforge_raster::{Frame, PlaneI420, RgbaPremul};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Codec {
    H264,
    Av1,
    Hevc,
    Vp9,
    Aac,
    Opus,
}

/// What a container needs to describe a stream.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CodecConfig {
    pub codec: Codec,
    /// The body of the codec configuration record: `avcC` for H.264, `av1C` for AV1,
    /// AudioSpecificConfig for AAC, `dOps` for Opus.
    pub extradata: Vec<u8>,
}

/// One coded access unit in container form: H.264 as 4-byte length-prefixed NAL
/// units (no SPS/PPS, they are in `extradata`); AV1 as a temporal unit without its
/// temporal delimiter.
#[derive(Clone, Debug)]
pub struct Packet {
    pub data: Vec<u8>,
    /// Presentation and decode time in units of 1/fps (video) or 1/sample_rate (audio).
    pub pts: i64,
    pub dts: i64,
    pub duration: u32,
    pub key: bool,
}

#[derive(Clone, Debug)]
pub struct EncoderConfig {
    pub width: u32,
    pub height: u32,
    pub fps: Rational,
    pub bitrate: Option<u32>,
    pub quality: Option<f32>,
    /// Maximum frames between keyframes.
    pub keyint: u32,
    /// Threads the encoder may use internally.
    pub threads: usize,
    pub color: ColorTags,
    /// Backend-specific options (`VideoOutput::params`).
    pub params: BTreeMap<String, String>,
    /// Output path, for backends that write their own container.
    pub out: Option<PathBuf>,
}

/// What `finish` leaves behind.
#[derive(Clone, Debug)]
pub enum EncodedStream {
    /// Packets were returned through `push`/`finish`; mux them with this config.
    Packets(CodecConfig),
    /// The backend wrote a complete file itself.
    SelfMuxed(PathBuf),
    /// One image file per frame was written (`image`); `pattern` is the printf path.
    Frames { pattern: PathBuf, count: u64 },
    /// Nothing was kept (`null`).
    Discarded,
}

/// What an encoder wants to be fed, decided from its configuration.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Input {
    /// I420 [`Frame`]s through [`Encoder::push`] (the default).
    I420,
    /// Premultiplied RGBA through [`Encoder::push_rgba`]; `keep_alpha` leaves the
    /// canvas transparent where the spec's background is, instead of flattening
    /// onto black.
    Rgba {
        /// Keep the alpha channel of the composite.
        keep_alpha: bool,
    },
}

#[derive(Clone, Copy, Debug)]
pub struct EncoderCaps {
    pub codec: Option<Codec>,
    /// Independent encoders over consecutive frame ranges produce segments whose
    /// packets concatenate into one valid stream (same `CodecConfig`, each segment
    /// starts with a keyframe).
    pub segmentable: bool,
}

/// One instance encodes one contiguous run of frames. `Send`, not `Sync`.
pub trait Encoder: Send {
    fn caps(&self) -> EncoderCaps;
    /// The picture form this encoder takes under `cfg`; a pure function of `cfg`,
    /// callable before `init`.
    fn input(&self, _cfg: &EncoderConfig) -> Input {
        Input::I420
    }
    fn init(&mut self, cfg: &EncoderConfig) -> Result<()>;
    /// Frame `index` as premultiplied RGBA (only when `input` says `Rgba`).
    fn push_rgba(&mut self, index: u64, _image: &RgbaPremul, _out: &mut Vec<Packet>) -> Result<()> {
        Err(err("encoder", format!("frame {index}: this encoder takes I420 frames")))
    }
    /// Frames arrive in index order. Encoded packets (if any yet) are appended to `out`.
    fn push(&mut self, frame: &Frame, out: &mut Vec<Packet>) -> Result<()>;
    /// Flush delayed packets into `out`.
    fn finish(&mut self, out: &mut Vec<Packet>) -> Result<EncodedStream>;
}

/// The output of one encoder instance over `frames`; pts are absolute frame indices.
pub struct Segment {
    pub frames: Range<u64>,
    pub packets: Vec<Packet>,
    pub stream: EncodedStream,
}

pub type EncoderFactory = fn() -> Box<dyn Encoder>;

/// Name -> factory.
pub struct EncoderRegistry {
    factories: BTreeMap<String, EncoderFactory>,
}

impl EncoderRegistry {
    /// Everything compiled in: null always; openh264, rav1e, ffmpeg by feature.
    pub fn builtin() -> Self {
        let mut r = EncoderRegistry { factories: BTreeMap::new() };
        r.register("null", || Box::new(Null));
        #[cfg(feature = "openh264")]
        r.register("openh264", || Box::new(h264::OpenH264::default()));
        #[cfg(feature = "rav1e")]
        r.register("rav1e", || Box::new(av1::Rav1e::default()));
        #[cfg(feature = "ffmpeg-pipe")]
        r.register("ffmpeg", || Box::new(pipe::FfmpegPipe::default()));
        r.register("image", || Box::new(image_seq::ImageSeq::default()));
        #[cfg(feature = "ffmpeg-pipe")]
        r.register("ffmpeg-h264", || Box::new(pipe_h264::FfmpegH264::default()));
        r
    }
    pub fn register(&mut self, name: &str, factory: EncoderFactory) {
        self.factories.insert(name.to_string(), factory);
    }
    pub fn names(&self) -> impl Iterator<Item = &str> {
        self.factories.keys().map(String::as_str)
    }
    pub fn create(&self, name: &str) -> Result<Box<dyn Encoder>> {
        self.factories
            .get(name)
            .map(|f| f())
            .ok_or_else(|| Error::Unsupported(format!("encoder {name:?} (have: {})", self.names().collect::<Vec<_>>().join(", "))))
    }
}

/// Discards frames.
pub struct Null;

impl Encoder for Null {
    fn caps(&self) -> EncoderCaps {
        EncoderCaps { codec: None, segmentable: true }
    }
    fn init(&mut self, _: &EncoderConfig) -> Result<()> {
        Ok(())
    }
    fn push(&mut self, _: &Frame, _: &mut Vec<Packet>) -> Result<()> {
        Ok(())
    }
    fn finish(&mut self, _: &mut Vec<Packet>) -> Result<EncodedStream> {
        Ok(EncodedStream::Discarded)
    }
}

#[cfg(feature = "openh264")]
mod h264;
#[cfg(feature = "rav1e")]
mod av1;
#[cfg(feature = "ffmpeg-pipe")]
mod pipe;
mod image_seq;
pub use image_seq::expand_pattern;

/// Premultiplied -> straight alpha for one row of RGBA, appended to `dst`.
pub(crate) fn unpremultiply_row(row: &[u8], dst: &mut Vec<u8>) {
    for px in row.chunks_exact(4) {
        let a = px[3] as u32;
        if a == 255 || a == 0 {
            dst.extend_from_slice(if a == 0 { &[0, 0, 0, 0] } else { px });
        } else {
            let un = |c: u8| ((c as u32 * 255 + a / 2) / a).min(255) as u8;
            dst.extend_from_slice(&[un(px[0]), un(px[1]), un(px[2]), px[3]]);
        }
    }
}
#[cfg(feature = "ffmpeg-pipe")]
mod pipe_h264;
pub mod annexb;

fn err(backend: &str, msg: impl std::fmt::Display) -> Error {
    Error::Encode { backend: backend.to_string(), msg: msg.to_string() }
}

/// The `avcC` body for one SPS and one PPS (raw NAL units, no start codes).
pub fn avcc(sps: &[u8], pps: &[u8]) -> Vec<u8> {
    let mut c = vec![1, sps[1], sps[2], sps[3], 0xFF, 0xE1];
    c.extend_from_slice(&(sps.len() as u16).to_be_bytes());
    c.extend_from_slice(sps);
    c.push(1);
    c.extend_from_slice(&(pps.len() as u16).to_be_bytes());
    c.extend_from_slice(pps);
    c
}

// ---------------------------------------------------------------- audio

#[derive(Clone, Debug)]
pub struct AudioEncoderConfig {
    pub sample_rate: u32,
    pub channels: u16,
    pub bitrate: Option<u32>,
    pub params: BTreeMap<String, String>,
}

pub trait AudioEncoder: Send {
    fn init(&mut self, cfg: &AudioEncoderConfig) -> Result<()>;
    /// Interleaved f32 samples, any count.
    fn push(&mut self, samples: &[f32], out: &mut Vec<Packet>) -> Result<()>;
    fn finish(&mut self, out: &mut Vec<Packet>) -> Result<EncodedStream>;
}
