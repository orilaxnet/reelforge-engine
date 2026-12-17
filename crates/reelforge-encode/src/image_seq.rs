//! PNG / JPEG image sequences. `EncoderConfig::out` is a printf pattern such as
//! `frames/%05d.png`; frame `i` (absolute index) goes to the pattern with `i`.
//!
//! Params: `format` = png (RGBA, straight alpha) or jpeg (RGB, `quality` 1..=100,
//! default 90). Default png.

use crate::{EncodedStream, Encoder, EncoderCaps, EncoderConfig, Input, Packet, RgbaPremul, err, unpremultiply_row};
use image::ExtendedColorType;
use image::codecs::jpeg::JpegEncoder;
use image::codecs::png::PngEncoder;
use image::ImageEncoder;
use reelforge_spec::Result;
use std::path::PathBuf;

const NAME: &str = "image";

#[derive(Default)]
pub struct ImageSeq {
    pattern: PathBuf,
    jpeg: bool,
    quality: u8,
    count: u64,
    buf: Vec<u8>,
}

/// `pattern` with its first `%d` / `%0Nd` replaced by `n`.
pub fn expand_pattern(pattern: &str, n: u64) -> Option<String> {
    let at = pattern.find('%')?;
    let rest = &pattern[at + 1..];
    let digits: String = rest.chars().take_while(char::is_ascii_digit).collect();
    if !rest[digits.len()..].starts_with('d') {
        return None;
    }
    let width: usize = if digits.is_empty() { 0 } else { digits.parse().ok()? };
    let zero = digits.starts_with('0');
    let num = if zero { format!("{n:0width$}") } else { format!("{n:width$}") };
    Some(format!("{}{}{}", &pattern[..at], num, &rest[digits.len() + 1..]))
}

fn wants_jpeg(cfg: &EncoderConfig) -> Result<bool> {
    match cfg.params.get("format").map(String::as_str) {
        None | Some("png") => Ok(false),
        Some("jpeg" | "jpg") => Ok(true),
        Some(o) => Err(err(NAME, format!("format {o:?}: png or jpeg"))),
    }
}

impl Encoder for ImageSeq {
    fn caps(&self) -> EncoderCaps {
        EncoderCaps { codec: None, segmentable: false }
    }
    fn input(&self, cfg: &EncoderConfig) -> Input {
        Input::Rgba { keep_alpha: !wants_jpeg(cfg).unwrap_or(false) }
    }
    fn init(&mut self, cfg: &EncoderConfig) -> Result<()> {
        self.jpeg = wants_jpeg(cfg)?;
        if let Some(k) = cfg.params.keys().find(|k| *k != "format") {
            return Err(err(NAME, format!("unknown parameter {k:?}")));
        }
        let out = cfg.out.clone().ok_or_else(|| err(NAME, "needs an output pattern"))?;
        if expand_pattern(&out.to_string_lossy(), 0).is_none() {
            return Err(err(NAME, format!("{} is not a printf pattern: use e.g. frames/%05d.png", out.display())));
        }
        if let Some(dir) = out.parent().filter(|d| !d.as_os_str().is_empty()) {
            std::fs::create_dir_all(dir).map_err(|e| err(NAME, format!("{}: {e}", dir.display())))?;
        }
        self.quality = cfg.quality.map_or(90, |q| q.clamp(1.0, 100.0) as u8);
        self.pattern = out;
        Ok(())
    }
    fn push(&mut self, f: &crate::Frame, _: &mut Vec<Packet>) -> Result<()> {
        Err(err(NAME, format!("frame {}: takes RGBA, not I420", f.index)))
    }
    fn push_rgba(&mut self, index: u64, im: &RgbaPremul, _: &mut Vec<Packet>) -> Result<()> {
        let path = expand_pattern(&self.pattern.to_string_lossy(), index).ok_or_else(|| err(NAME, "bad pattern"))?;
        self.buf.clear();
        let mut file = Vec::new();
        if self.jpeg {
            // The composite is opaque (alpha 255), so premultiplied RGB is the colour.
            for y in 0..im.h {
                for px in im.row(y).chunks_exact(4) {
                    self.buf.extend_from_slice(&px[..3]);
                }
            }
            JpegEncoder::new_with_quality(&mut file, self.quality)
                .write_image(&self.buf, im.w, im.h, ExtendedColorType::Rgb8)
                .map_err(|e| err(NAME, e))?;
        } else {
            for y in 0..im.h {
                unpremultiply_row(im.row(y), &mut self.buf);
            }
            PngEncoder::new(&mut file).write_image(&self.buf, im.w, im.h, ExtendedColorType::Rgba8).map_err(|e| err(NAME, e))?;
        }
        std::fs::write(&path, &file).map_err(|e| err(NAME, format!("{path}: {e}")))?;
        self.count += 1;
        Ok(())
    }
    fn finish(&mut self, _: &mut Vec<Packet>) -> Result<EncodedStream> {
        Ok(EncodedStream::Frames { pattern: self.pattern.clone(), count: self.count })
    }
}

#[cfg(test)]
mod tests {
    use super::expand_pattern;
    #[test]
    fn printf_patterns() {
        assert_eq!(expand_pattern("a/%05d.png", 42).as_deref(), Some("a/00042.png"));
        assert_eq!(expand_pattern("%d.png", 7).as_deref(), Some("7.png"));
        assert_eq!(expand_pattern("a.png", 7), None);
        assert_eq!(expand_pattern("a%s.png", 7), None);
    }
}
