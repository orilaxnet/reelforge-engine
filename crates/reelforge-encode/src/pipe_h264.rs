//! `ffmpeg-h264`: x264 through an `ffmpeg` subprocess, read back as Annex B and handed
//! to the muxer as packets ([`crate::annexb`]). Unlike `ffmpeg` (which writes its own
//! MP4) it is segmentable, so the driver encodes cut-aligned segments in parallel (one
//! single-threaded x264 process each) and writes video and audio in one mux pass.
//!
//! No B-frames (`-bf 0`: packets carry pts = dts) and every segment starts on an IDR,
//! so segments join without a seam. Params as `ffmpeg`: `codec` (libx264 or h264
//! flavours that emit Annex B), `preset` (default veryfast), `tune`, `x264-params`,
//! `ffmpeg` (binary path). `quality` is the CRF (default 20) unless a bitrate is set.

use crate::{Codec, CodecConfig, EncodedStream, Encoder, EncoderCaps, EncoderConfig, Frame, Packet, annexb, err};
use reelforge_spec::{Matrix, Primaries, Range, Result, Transfer};
use std::io::{BufWriter, Read, Write};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::thread::JoinHandle;

const NAME: &str = "ffmpeg-h264";

#[derive(Default)]
pub struct FfmpegH264 {
    child: Option<Child>,
    stdin: Option<BufWriter<ChildStdin>>,
    /// Drains ffmpeg's stdout while frames are written, so neither pipe fills.
    reader: Option<JoinHandle<std::io::Result<Vec<u8>>>>,
    first: Option<i64>,
}

impl Encoder for FfmpegH264 {
    fn caps(&self) -> EncoderCaps {
        EncoderCaps { codec: Some(Codec::H264), segmentable: true }
    }

    fn init(&mut self, cfg: &EncoderConfig) -> Result<()> {
        let mut codec = "libx264".to_string();
        let mut preset = "veryfast".to_string();
        let mut extra: Vec<String> = Vec::new();
        let mut bin = "ffmpeg".to_string();
        for (k, v) in &cfg.params {
            match k.as_str() {
                "codec" => codec = v.clone(),
                "preset" => preset = v.clone(),
                "tune" => extra.extend(["-tune".into(), v.clone()]),
                "x264-params" => extra.extend(["-x264-params".into(), v.clone()]),
                "ffmpeg" => bin = v.clone(),
                _ => return Err(err(NAME, format!("unknown parameter {k:?}"))),
            }
        }
        let rate: Vec<String> = match (cfg.bitrate, cfg.quality) {
            (Some(b), _) => vec!["-b:v".into(), b.to_string()],
            (None, q) => vec!["-crf".into(), q.unwrap_or(20.0).to_string()],
        };
        let c = cfg.color;
        let mut cmd = Command::new(&bin);
        cmd.args(["-hide_banner", "-loglevel", "error", "-nostdin", "-y"])
            .args(["-f", "rawvideo", "-pix_fmt", "yuv420p"])
            .args(["-s", &format!("{}x{}", cfg.width, cfg.height)])
            .args(["-r", &format!("{}/{}", cfg.fps.num, cfg.fps.den), "-i", "-"])
            .args(["-c:v", &codec, "-preset", &preset, "-bf", "0"])
            .args(&rate)
            .args(["-g", &cfg.keyint.max(1).to_string(), "-threads", &cfg.threads.max(1).to_string()])
            .args(["-pix_fmt", "yuv420p"])
            .args(["-colorspace", match c.matrix {
                Matrix::Bt709 => "bt709",
                Matrix::Bt601 => "smpte170m",
                Matrix::Bt2020nc => "bt2020nc",
            }])
            .args(["-color_primaries", match c.primaries {
                Primaries::Bt709 => "bt709",
                Primaries::Bt601 => "smpte170m",
                Primaries::Bt2020 => "bt2020",
            }])
            .args(["-color_trc", match c.transfer {
                Transfer::Bt709 => "bt709",
                Transfer::Srgb => "iec61966-2-1",
                Transfer::Pq => "smpte2084",
                Transfer::Hlg => "arib-std-b67",
            }])
            .args(["-color_range", if c.range == Range::Full { "pc" } else { "tv" }])
            .args(&extra)
            .args(["-f", "h264", "pipe:1"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped());
        let mut child = cmd.spawn().map_err(|e| err(NAME, format!("cannot start {bin}: {e}")))?;
        let mut stdout = child.stdout.take().ok_or_else(|| err(NAME, "no stdout"))?;
        self.reader = Some(std::thread::spawn(move || {
            let mut v = Vec::new();
            stdout.read_to_end(&mut v)?;
            Ok(v)
        }));
        self.stdin = child.stdin.take().map(|p| BufWriter::with_capacity(1 << 20, p));
        self.child = Some(child);
        Ok(())
    }

    fn push(&mut self, f: &Frame, _: &mut Vec<Packet>) -> Result<()> {
        let w = self.stdin.as_mut().ok_or_else(|| err(NAME, "push before init or after finish"))?;
        self.first.get_or_insert(f.index as i64);
        for plane in [&f.image.y, &f.image.u, &f.image.v] {
            let res = if plane.stride == plane.w as usize {
                w.write_all(&plane.data)
            } else {
                (0..plane.h).try_for_each(|y| w.write_all(plane.row(y)))
            };
            // A dead ffmpeg shows up as a broken pipe here; its own message is on stderr.
            res.map_err(|e| err(NAME, format!("writing frame {}: {e}", f.index)))?;
        }
        Ok(())
    }

    fn finish(&mut self, out: &mut Vec<Packet>) -> Result<EncodedStream> {
        if let Some(mut w) = self.stdin.take() {
            w.flush().map_err(|e| err(NAME, e))?;
        }
        let reader = self.reader.take().ok_or_else(|| err(NAME, "finish before init"))?;
        let data = reader.join().map_err(|_| err(NAME, "reader thread panicked"))?.map_err(|e| err(NAME, e))?;
        let mut child = self.child.take().ok_or_else(|| err(NAME, "finish before init"))?;
        let status = child.wait().map_err(|e| err(NAME, e))?;
        if !status.success() {
            return Err(err(NAME, format!("exited with {status}")));
        }
        let (config, mut packets): (CodecConfig, _) = annexb::to_packets(&data, self.first.unwrap_or(0))?;
        out.append(&mut packets);
        Ok(EncodedStream::Packets(config))
    }
}
