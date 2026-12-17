//! Audio for reelforge: decode, channel remix, resampling, and the spec's mixdown
//! (tracks, clips, trims, gain envelopes, fades, ducking); plus [`FfmpegAac`], an
//! [`AudioEncoder`](reelforge_encode::AudioEncoder) that runs ffmpeg's native AAC
//! encoder as a subprocess.
//!
//! Decoders are pure Rust and permissively licensed: WAV (hound), FLAC (claxon),
//! MP3/MP2 (nanomp3). Any other format (AAC/M4A, Opus, Vorbis, video files) goes
//! through an optional `ffmpeg` decode subprocess ([`DecodeOptions::ffmpeg`]).
//! symphonia is not used: it is MPL-2.0.
//!
//! Memory: each distinct asset is decoded once, whole, at the output rate (a minute
//! of 48 kHz stereo is 23 MB); the mix is one output-length buffer.

#![deny(unsafe_code)]
#![warn(missing_docs)]

mod aac;
mod mix;

pub use aac::{FfmpegAac, audio_encoder, audio_encoder_names};
pub use mix::{DUCK_THRESHOLD_DB, MixOptions, envelope, mix, mix_spec};

use reelforge_spec::{Error, Result};
use rubato::audioadapter_buffers::owned::InterleavedOwned;
use rubato::{Fft, FixedSync, Resampler};
use std::io::Read;
use std::path::Path;
use std::process::{Command, Stdio};

/// Interleaved 32-bit float PCM, nominally in -1..1.
#[derive(Clone, Debug, PartialEq)]
pub struct Pcm {
    /// Frames per second.
    pub sample_rate: u32,
    /// Samples per frame.
    pub channels: u16,
    /// `frames() * channels` samples, channel-interleaved.
    pub samples: Vec<f32>,
}

impl Pcm {
    /// Silence.
    pub fn silence(sample_rate: u32, channels: u16, frames: usize) -> Pcm {
        Pcm { sample_rate, channels, samples: vec![0.0; frames * channels as usize] }
    }

    /// Number of frames (samples per channel).
    pub fn frames(&self) -> usize {
        self.samples.len() / self.channels.max(1) as usize
    }

    /// Duration in seconds.
    pub fn duration(&self) -> f64 {
        self.frames() as f64 / self.sample_rate as f64
    }

    /// Write a 32-bit float WAV (for the ffmpeg remux route and for inspection).
    pub fn write_wav(&self, path: &Path) -> Result<()> {
        let spec = hound::WavSpec {
            channels: self.channels,
            sample_rate: self.sample_rate,
            bits_per_sample: 32,
            sample_format: hound::SampleFormat::Float,
        };
        let err = |e: hound::Error| Error::Decode { what: path.display().to_string(), msg: e.to_string() };
        let mut w = hound::WavWriter::create(path, spec).map_err(err)?;
        for &s in &self.samples {
            w.write_sample(s).map_err(err)?;
        }
        w.finalize().map_err(err)
    }

    /// Convert to `channels`: mono is copied to every output channel, any input is
    /// averaged to mono, and otherwise channel `c` takes input `c` (missing ones
    /// silent, extra ones dropped).
    pub fn remix(&self, channels: u16) -> Pcm {
        let (ci, co) = (self.channels as usize, channels as usize);
        if ci == co {
            return self.clone();
        }
        let n = self.frames();
        let mut out = vec![0.0f32; n * co];
        for f in 0..n {
            let src = &self.samples[f * ci..f * ci + ci];
            let dst = &mut out[f * co..f * co + co];
            if ci == 1 {
                dst.fill(src[0]);
            } else if co == 1 {
                dst[0] = src.iter().sum::<f32>() / ci as f32;
            } else {
                for (c, d) in dst.iter_mut().enumerate() {
                    *d = src.get(c).copied().unwrap_or(0.0);
                }
            }
        }
        Pcm { sample_rate: self.sample_rate, channels, samples: out }
    }

    /// Resample to `rate` with rubato's FFT resampler (band-limited, no added
    /// delay: the resampler's latency is trimmed). Deterministic.
    pub fn resample(&self, rate: u32) -> Result<Pcm> {
        if rate == self.sample_rate || self.samples.is_empty() {
            let frames = (self.frames() as u64 * rate as u64 / self.sample_rate as u64) as usize;
            if rate != self.sample_rate {
                return Ok(Pcm::silence(rate, self.channels, frames));
            }
            return Ok(self.clone());
        }
        let ch = self.channels as usize;
        let internal = |e: &dyn std::fmt::Display| Error::Internal(format!("resample {} -> {rate} Hz: {e}", self.sample_rate));
        let mut r = Fft::<f32>::new(self.sample_rate as usize, rate as usize, 1024, ch, FixedSync::Input).map_err(|e| internal(&e))?;
        let input = InterleavedOwned::new_from(self.samples.clone(), ch, self.frames()).map_err(|e| internal(&e))?;
        let out = r.process_all(&input, self.frames(), None).map_err(|e| internal(&e))?;
        // Exactly round(frames * rate / sample_rate) frames out.
        let want = ((self.frames() as u64 * rate as u64 + self.sample_rate as u64 / 2) / self.sample_rate as u64) as usize;
        let mut samples = out.take_data();
        samples.resize(want * ch, 0.0);
        Ok(Pcm { sample_rate: rate, channels: self.channels, samples })
    }
}

/// How [`decode_file`] treats formats without a built-in decoder.
#[derive(Clone, Debug)]
pub struct DecodeOptions {
    /// Decode other formats with an `ffmpeg` subprocess (`$REELFORGE_FFMPEG` or
    /// `ffmpeg`). When false they are `Error::Unsupported`.
    pub ffmpeg: bool,
    /// Rate and channels to ask ffmpeg for (the mix's own), so its output needs no
    /// further conversion.
    pub ffmpeg_target: (u32, u16),
}

impl Default for DecodeOptions {
    fn default() -> Self {
        DecodeOptions { ffmpeg: true, ffmpeg_target: (48_000, 2) }
    }
}

/// Decode a whole audio file at its own rate and channel count. The format is
/// sniffed from the content, not the extension.
pub fn decode_file(path: &Path, opts: &DecodeOptions) -> Result<Pcm> {
    let data = std::fs::read(path).map_err(|e| Error::io(path, e))?;
    let what = || path.display().to_string();
    let derr = |m: String| Error::Decode { what: what(), msg: m };
    let pcm = if data.len() >= 12 && &data[0..4] == b"RIFF" && &data[8..12] == b"WAVE" {
        decode_wav(&data).map_err(derr)?
    } else if data.starts_with(b"fLaC") {
        decode_flac(&data).map_err(derr)?
    } else if is_mp3(&data) {
        let d = nanomp3::decode_all::<f32>(&data);
        let channels = d.channels.map(|c| c.num() as u16).ok_or_else(|| derr("no MPEG audio frames".into()))?;
        if d.format_changed {
            return Err(derr("sample rate or channel count changes mid-stream".into()));
        }
        Pcm { sample_rate: d.sample_rate, channels, samples: d.samples }
    } else if opts.ffmpeg {
        return decode_ffmpeg(path, opts.ffmpeg_target.0, opts.ffmpeg_target.1);
    } else {
        return Err(Error::Unsupported(format!("{}: no built-in decoder (WAV, FLAC, MP3); enable the ffmpeg fallback", what())));
    };
    if pcm.channels == 0 || pcm.sample_rate == 0 {
        return Err(derr("zero channels or sample rate".into()));
    }
    Ok(pcm)
}

fn is_mp3(data: &[u8]) -> bool {
    data.starts_with(b"ID3") || (data.len() >= 2 && data[0] == 0xFF && data[1] & 0xE0 == 0xE0 && data[1] & 0x06 != 0)
}

fn decode_wav(data: &[u8]) -> std::result::Result<Pcm, String> {
    let r = hound::WavReader::new(std::io::Cursor::new(data)).map_err(|e| e.to_string())?;
    let spec = r.spec();
    let samples: Vec<f32> = match spec.sample_format {
        hound::SampleFormat::Float => r.into_samples::<f32>().collect::<std::result::Result<_, _>>().map_err(|e| e.to_string())?,
        hound::SampleFormat::Int => {
            let scale = 1.0 / (1u64 << (spec.bits_per_sample.clamp(1, 32) - 1)) as f32;
            r.into_samples::<i32>().map(|s| s.map(|v| v as f32 * scale)).collect::<std::result::Result<_, _>>().map_err(|e| e.to_string())?
        }
    };
    Ok(Pcm { sample_rate: spec.sample_rate, channels: spec.channels, samples })
}

fn decode_flac(data: &[u8]) -> std::result::Result<Pcm, String> {
    let mut r = claxon::FlacReader::new(std::io::Cursor::new(data)).map_err(|e| e.to_string())?;
    let info = r.streaminfo();
    let scale = 1.0 / (1u64 << (info.bits_per_sample.clamp(1, 32) - 1)) as f32;
    let samples = r.samples().map(|s| s.map(|v| v as f32 * scale)).collect::<std::result::Result<_, _>>().map_err(|e| e.to_string())?;
    Ok(Pcm { sample_rate: info.sample_rate, channels: info.channels as u16, samples })
}

/// Decode anything ffmpeg reads, converted by ffmpeg to `rate`/`channels`.
pub fn decode_ffmpeg(path: &Path, rate: u32, channels: u16) -> Result<Pcm> {
    let ffmpeg = reelforge_mux::ffmpeg_path();
    let mut child = Command::new(&ffmpeg)
        .args(["-nostdin", "-v", "error", "-i"])
        .arg(path)
        .args(["-vn", "-f", "f32le", "-acodec", "pcm_f32le", "-ac", &channels.to_string(), "-ar", &rate.to_string(), "-"])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| Error::Decode { what: path.display().to_string(), msg: format!("cannot run {ffmpeg}: {e}") })?;
    let mut stderr = child.stderr.take();
    let err_thread = std::thread::spawn(move || {
        let mut s = String::new();
        if let Some(e) = stderr.as_mut() {
            let _ = e.read_to_string(&mut s);
        }
        s
    });
    let mut bytes = Vec::new();
    if let Some(mut out) = child.stdout.take() {
        out.read_to_end(&mut bytes).map_err(|e| Error::io(path, e))?;
    }
    let status = child.wait().map_err(|e| Error::io(path, e))?;
    let msg = err_thread.join().unwrap_or_default();
    if !status.success() {
        return Err(Error::Decode { what: path.display().to_string(), msg: format!("ffmpeg: {}", msg.trim()) });
    }
    let samples = bytes.as_chunks::<4>().0.iter().map(|b| f32::from_le_bytes(*b)).collect();
    Ok(Pcm { sample_rate: rate, channels, samples })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sine(rate: u32, hz: f32, secs: f32) -> Pcm {
        let n = (rate as f32 * secs) as usize;
        Pcm { sample_rate: rate, channels: 1, samples: (0..n).map(|i| (i as f32 * hz * std::f32::consts::TAU / rate as f32).sin() * 0.5).collect() }
    }

    #[test]
    fn remix_mono_stereo_roundtrip() {
        let m = Pcm { sample_rate: 8, channels: 1, samples: vec![0.1, 0.2] };
        let s = m.remix(2);
        assert_eq!(s.samples, vec![0.1, 0.1, 0.2, 0.2]);
        assert_eq!(s.remix(1), m);
    }

    #[test]
    fn resample_keeps_length_and_pitch() {
        let p = sine(44_100, 1000.0, 1.0);
        let r = p.resample(48_000).unwrap();
        assert_eq!(r.frames(), 48_000);
        // Zero crossings per second ~ 2 * 1000 Hz.
        let crossings = r.samples.windows(2).filter(|w| w[0] < 0.0 && w[1] >= 0.0).count();
        assert!((995..=1001).contains(&crossings), "{crossings}");
        // Amplitude preserved away from the edges.
        let peak = r.samples[4800..43_200].iter().fold(0.0f32, |a, &b| a.max(b.abs()));
        assert!((peak - 0.5).abs() < 0.01, "{peak}");
    }

    #[test]
    fn wav_roundtrip_and_sniffing() {
        let dir = std::env::temp_dir().join(format!("rf-audio-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let p = sine(48_000, 440.0, 0.1).remix(2);
        let path = dir.join("named.mp3"); // wrong extension: content decides
        p.write_wav(&path).unwrap();
        let d = decode_file(&path, &DecodeOptions { ffmpeg: false, ..Default::default() }).unwrap();
        assert_eq!(d, p);
        std::fs::write(dir.join("junk.bin"), b"not audio at all").unwrap();
        assert!(matches!(
            decode_file(&dir.join("junk.bin"), &DecodeOptions { ffmpeg: false, ..Default::default() }),
            Err(Error::Unsupported(_))
        ));
        assert!(decode_file(&dir.join("missing.wav"), &DecodeOptions::default()).is_err());
        std::fs::write(dir.join("bad.wav"), b"RIFF\0\0\0\0WAVEjunk").unwrap();
        assert!(decode_file(&dir.join("bad.wav"), &DecodeOptions::default()).is_err());
    }
}
