//! Raw I420 into an `ffmpeg` subprocess, which encodes (libx264 by default) and
//! writes its own container to `EncoderConfig::out`. Never linked.
//!
//! Params: `codec` (default libx264), `preset` (default veryfast), `tune`,
//! `x264-params`, `ffmpeg` (binary path). `quality` is the CRF (default 20) unless a
//! bitrate is set. `pix_fmt` (default yuv420p) is the output pixel format: anything else
//! is fed from RGBA (straight alpha, converted by ffmpeg with the spec's matrix and
//! range) so 4:4:4, 10-bit and alpha formats get real data; `profile` is `-profile:v`
//! (`4444` for prores_ks).

use crate::{EncodedStream, Encoder, EncoderCaps, EncoderConfig, Frame, Input, Packet, RgbaPremul, err, unpremultiply_row};
use reelforge_spec::{Matrix, Primaries, Range, Result, Transfer};
use std::io::{BufWriter, Write};
use std::path::PathBuf;
use std::process::{Child, ChildStdin, Command, Stdio};

const NAME: &str = "ffmpeg";

#[derive(Default)]
pub struct FfmpegPipe {
    child: Option<Child>,
    stdin: Option<BufWriter<ChildStdin>>,
    out: PathBuf,
    rgba: bool,
    row: Vec<u8>,
}

fn pix_fmt(cfg: &EncoderConfig) -> &str {
    cfg.params.get("pix_fmt").map_or("yuv420p", String::as_str)
}

impl Encoder for FfmpegPipe {
    fn caps(&self) -> EncoderCaps {
        EncoderCaps { codec: None, segmentable: false }
    }

    fn input(&self, cfg: &EncoderConfig) -> Input {
        match pix_fmt(cfg) {
            "yuv420p" => Input::I420,
            p => Input::Rgba { keep_alpha: p.starts_with("yuva") },
        }
    }

    fn init(&mut self, cfg: &EncoderConfig) -> Result<()> {
        let out = cfg.out.clone().ok_or_else(|| err(NAME, "needs an output path"))?;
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
                "pix_fmt" => {}
                "profile" => extra.extend(["-profile:v".into(), v.clone()]),
                _ => return Err(err(NAME, format!("unknown parameter {k:?}"))),
            }
        }
        let rate: Vec<String> = match (cfg.bitrate, cfg.quality) {
            (Some(b), _) => vec!["-b:v".into(), b.to_string()],
            (None, q) => vec!["-crf".into(), q.unwrap_or(20.0).to_string()],
        };
        let c = cfg.color;
        let pix = pix_fmt(cfg).to_string();
        self.rgba = pix != "yuv420p";
        let mut cmd = Command::new(&bin);
        cmd.args(["-hide_banner", "-loglevel", "error", "-nostdin", "-y"])
            .args(["-f", "rawvideo", "-pix_fmt", if self.rgba { "rgba" } else { "yuv420p" }])
            .args(["-s", &format!("{}x{}", cfg.width, cfg.height)])
            .args(["-r", &format!("{}/{}", cfg.fps.num, cfg.fps.den), "-i", "-"])
            .args(["-c:v", &codec, "-preset", &preset])
            .args(&rate)
            .args(["-g", &cfg.keyint.max(1).to_string(), "-threads", &cfg.threads.to_string()])
            .args(["-pix_fmt", &pix])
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
            .args(&extra);
        if self.rgba {
            let m = match c.matrix {
                Matrix::Bt709 => "bt709",
                Matrix::Bt601 => "bt601",
                Matrix::Bt2020nc => "bt2020",
            };
            cmd.args(["-vf", &format!("scale=out_color_matrix={m}:out_range={}", if c.range == Range::Full { "pc" } else { "tv" })]);
        }
        if matches!(out.extension().and_then(|e| e.to_str()), Some("mp4" | "mov" | "m4v")) {
            cmd.args(["-movflags", "+faststart"]);
        }
        cmd.arg(&out)
            .stdin(Stdio::piped())
            .stdout(Stdio::null());
        let mut child = cmd.spawn().map_err(|e| err(NAME, format!("cannot start {bin}: {e}")))?;
        self.stdin = child.stdin.take().map(|p| BufWriter::with_capacity(1 << 20, p));
        self.child = Some(child);
        self.out = out;
        Ok(())
    }

    fn push_rgba(&mut self, index: u64, im: &RgbaPremul, _: &mut Vec<Packet>) -> Result<()> {
        let w = self.stdin.as_mut().ok_or_else(|| err(NAME, "push before init or after finish"))?;
        for y in 0..im.h {
            self.row.clear();
            unpremultiply_row(im.row(y), &mut self.row);
            w.write_all(&self.row).map_err(|e| err(NAME, format!("writing frame {index}: {e}")))?;
        }
        Ok(())
    }

    fn push(&mut self, f: &Frame, _: &mut Vec<Packet>) -> Result<()> {
        let w = self.stdin.as_mut().ok_or_else(|| err(NAME, "push before init or after finish"))?;
        let im = &f.image;
        for plane in [&im.y, &im.u, &im.v] {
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

    fn finish(&mut self, _: &mut Vec<Packet>) -> Result<EncodedStream> {
        if let Some(mut w) = self.stdin.take() {
            w.flush().map_err(|e| err(NAME, e))?;
        }
        let mut child = self.child.take().ok_or_else(|| err(NAME, "finish before init"))?;
        let status = child.wait().map_err(|e| err(NAME, e))?;
        if !status.success() {
            return Err(err(NAME, format!("exited with {status}")));
        }
        Ok(EncodedStream::SelfMuxed(self.out.clone()))
    }
}
