//! AAC through ffmpeg: PCM is piped into an `ffmpeg` subprocess running its native
//! AAC encoder (LGPL ffmpeg is fine: a separate process, never linked; fdk-aac is
//! never used), which writes ADTS to stdout; the ADTS frames come back as packets
//! that the built-in muxer writes. The video never passes through ffmpeg.

use reelforge_encode::{AudioEncoder, AudioEncoderConfig, EncodedStream, Packet};
use reelforge_mux::adts;
use reelforge_spec::{Error, Result};
use std::io::{Read, Write};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::thread::JoinHandle;

/// Encoder delay of ffmpeg's native AAC encoder, in samples.
pub const FFMPEG_AAC_PRIMING: u32 = 1024;

/// Registered audio encoder names.
pub fn audio_encoder_names() -> &'static [&'static str] {
    &["ffmpeg-aac"]
}

/// Create an audio encoder by name (`ffmpeg-aac`).
pub fn audio_encoder(name: &str) -> Result<Box<dyn AudioEncoder>> {
    match name {
        "ffmpeg-aac" | "aac" => Ok(Box::new(FfmpegAac::default())),
        _ => Err(Error::Unsupported(format!("audio encoder {name:?} (have: {})", audio_encoder_names().join(", ")))),
    }
}

/// `ffmpeg -f f32le -i - -c:a aac -f adts -`. Params: `profile` (ffmpeg's
/// `-profile:a`, e.g. `aac_low`), `ffmpeg` (executable path). Bit-exact flags are
/// set, so equal PCM gives equal packets.
#[derive(Default)]
pub struct FfmpegAac {
    child: Option<Child>,
    stdin: Option<ChildStdin>,
    stdout: Option<JoinHandle<std::io::Result<Vec<u8>>>>,
    stderr: Option<JoinHandle<String>>,
    channels: u16,
    frames_in: u64,
    bytes: Vec<u8>,
}

fn enc_err(msg: impl Into<String>) -> Error {
    Error::Encode { backend: "ffmpeg-aac".into(), msg: msg.into() }
}

impl AudioEncoder for FfmpegAac {
    fn init(&mut self, cfg: &AudioEncoderConfig) -> Result<()> {
        if cfg.sample_rate == 0 || cfg.channels == 0 || cfg.channels > 8 {
            return Err(enc_err(format!("{} Hz, {} channels", cfg.sample_rate, cfg.channels)));
        }
        let ffmpeg = cfg.params.get("ffmpeg").cloned().unwrap_or_else(reelforge_mux::ffmpeg_path);
        let mut cmd = Command::new(&ffmpeg);
        cmd.args(["-nostdin", "-v", "error", "-f", "f32le", "-ar", &cfg.sample_rate.to_string(), "-ac", &cfg.channels.to_string(), "-i", "-"]);
        cmd.args(["-c:a", "aac"]);
        if let Some(b) = cfg.bitrate {
            cmd.arg("-b:a").arg(b.to_string());
        }
        if let Some(p) = cfg.params.get("profile") {
            cmd.arg("-profile:a").arg(p);
        }
        cmd.args(["-fflags", "+bitexact", "-flags", "+bitexact", "-f", "adts", "-"]);
        let mut child = cmd
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|e| enc_err(format!("cannot run {ffmpeg}: {e}")))?;
        let mut out = child.stdout.take().ok_or_else(|| enc_err("no stdout"))?;
        let mut err = child.stderr.take().ok_or_else(|| enc_err("no stderr"))?;
        self.stdout = Some(std::thread::spawn(move || {
            let mut v = Vec::new();
            out.read_to_end(&mut v).map(|_| v)
        }));
        self.stderr = Some(std::thread::spawn(move || {
            let mut s = String::new();
            let _ = err.read_to_string(&mut s);
            s
        }));
        self.stdin = child.stdin.take();
        self.child = Some(child);
        self.channels = cfg.channels;
        Ok(())
    }

    fn push(&mut self, samples: &[f32], _out: &mut Vec<Packet>) -> Result<()> {
        let stdin = self.stdin.as_mut().ok_or_else(|| enc_err("push before init or after finish"))?;
        self.bytes.clear();
        self.bytes.extend(samples.iter().flat_map(|s| s.to_le_bytes()));
        stdin.write_all(&self.bytes).map_err(|e| enc_err(format!("writing to ffmpeg: {e}")))?;
        self.frames_in += (samples.len() / self.channels.max(1) as usize) as u64;
        Ok(())
    }

    fn finish(&mut self, out: &mut Vec<Packet>) -> Result<EncodedStream> {
        drop(self.stdin.take());
        let data = self.stdout.take().ok_or_else(|| enc_err("finish before init"))?.join().map_err(|_| enc_err("reader thread panicked"))?;
        let status = self.child.take().ok_or_else(|| enc_err("no process"))?.wait().map_err(|e| enc_err(e.to_string()))?;
        let msg = self.stderr.take().map(|h| h.join().unwrap_or_default()).unwrap_or_default();
        if !status.success() {
            return Err(enc_err(format!("ffmpeg {status}: {}", msg.trim())));
        }
        let data = data.map_err(|e| enc_err(format!("reading from ffmpeg: {e}")))?;
        if self.frames_in == 0 {
            return Err(enc_err("no samples"));
        }
        let mut s = adts::parse(&data, FFMPEG_AAC_PRIMING)?;
        // The last frames are padding: give them only the real samples' duration, so
        // the track ends exactly with the input.
        let total = self.frames_in as i64;
        for p in &mut s.packets {
            p.duration = (total - p.pts).clamp(1, adts::FRAME_SAMPLES as i64) as u32;
        }
        out.append(&mut s.packets);
        Ok(EncodedStream::Packets(s.config))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;

    #[test]
    fn encodes_aac_packets() {
        if Command::new(reelforge_mux::ffmpeg_path()).arg("-version").output().is_err() {
            eprintln!("ffmpeg not found: skipping");
            return;
        }
        let mut e = audio_encoder("ffmpeg-aac").unwrap();
        e.init(&AudioEncoderConfig { sample_rate: 48_000, channels: 2, bitrate: Some(96_000), params: BTreeMap::new() }).unwrap();
        let mut out = Vec::new();
        let tone: Vec<f32> = (0..48_000 * 2).map(|i| ((i / 2) as f32 * 0.0575).sin() * 0.3).collect();
        for c in tone.chunks(4096) {
            e.push(c, &mut out).unwrap();
        }
        let EncodedStream::Packets(cfg) = e.finish(&mut out).unwrap() else { panic!("packets") };
        assert_eq!(cfg.extradata, vec![0x11, 0x90]);
        assert_eq!(out[0].pts, -1024);
        let end = out.iter().map(|p| p.pts + p.duration as i64).max().unwrap();
        assert_eq!(end, 48_000, "ends exactly with the input");
        assert!(audio_encoder("mp3").is_err());
    }
}
