//! OpenH264 (Constrained Baseline). Built from source; its assembly needs `nasm` on the
//! build host and is silently skipped without it. Single-threaded 1080x1920: ~25 ms per
//! frame with assembly, ~52 ms without (bench/README.md, identical output bytes).

use crate::{
    Codec, CodecConfig, EncodedStream, Encoder, EncoderCaps, EncoderConfig, Frame, Packet, avcc, err,
};
use openh264::OpenH264API;
use openh264::encoder::{
    BitRate, ColorPrimaries, Encoder as Oh, EncoderConfig as OhConfig, FrameRate, FrameType, IntraFramePeriod,
    MatrixCoefficients, RateControlMode, TransferCharacteristics, UsageType, VuiConfig,
};
use openh264::formats::YUVSlices;
use reelforge_spec::{Matrix, Primaries, Range, Result, Transfer};

const NAME: &str = "openh264";
/// The M0 benchmark's pick for 1080x1920 at 30 fps: SSIM 0.972 vs lossless on a photo
/// reel (actual ~4.7 Mb/s). Other sizes and rates scale with width x height x fps.
const REFERENCE_BITRATE: f64 = 8_000_000.0;
const REFERENCE_PIXELS_PER_SECOND: f64 = 1080.0 * 1920.0 * 30.0;

/// Default bits per second: `REFERENCE_BITRATE` scaled by pixels per second.
pub(crate) fn default_bitrate(width: u32, height: u32, fps: f64) -> u32 {
    let pps = width as f64 * height as f64 * fps;
    (REFERENCE_BITRATE * pps / REFERENCE_PIXELS_PER_SECOND).round().clamp(100_000.0, u32::MAX as f64) as u32
}

#[derive(Default)]
pub struct OpenH264 {
    enc: Option<Oh>,
    sps: Option<Vec<u8>>,
    pps: Option<Vec<u8>>,
}

impl Encoder for OpenH264 {
    fn caps(&self) -> EncoderCaps {
        // Constant SPS/PPS ids and an IDR first frame: segments concatenate.
        EncoderCaps { codec: Some(Codec::H264), segmentable: true }
    }

    fn init(&mut self, cfg: &EncoderConfig) -> Result<()> {
        if cfg.quality.is_some() && cfg.bitrate.is_none() {
            return Err(err(NAME, "constant-quality mode is not supported; set a bitrate"));
        }
        if let Some(k) = cfg.params.keys().next() {
            return Err(err(NAME, format!("unknown parameter {k:?}")));
        }
        let c = cfg.color;
        let vui = VuiConfig::new()
            .color_primaries(match c.primaries {
                Primaries::Bt709 => ColorPrimaries::Bt709,
                Primaries::Bt601 => ColorPrimaries::Smpte170M,
                Primaries::Bt2020 => ColorPrimaries::Bt2020,
            })
            .transfer_characteristics(match c.transfer {
                Transfer::Bt709 => TransferCharacteristics::Bt709,
                Transfer::Srgb => TransferCharacteristics::Srgb,
                Transfer::Pq => TransferCharacteristics::Smpte2084,
                Transfer::Hlg => TransferCharacteristics::Hlg,
            })
            .matrix_coefficients(match c.matrix {
                Matrix::Bt709 => MatrixCoefficients::Bt709,
                Matrix::Bt601 => MatrixCoefficients::Smpte170M,
                Matrix::Bt2020nc => MatrixCoefficients::Bt2020Ncl,
            })
            .full_range(c.range == Range::Full);
        let oc = OhConfig::new()
            .bitrate(BitRate::from_bps(cfg.bitrate.unwrap_or_else(|| default_bitrate(cfg.width, cfg.height, cfg.fps.as_f64()))))
            .max_frame_rate(FrameRate::from_hz(cfg.fps.as_f64() as f32))
            .rate_control_mode(RateControlMode::Bitrate)
            // CameraVideoNonRealTime is rejected by ParamValidationExt (measured, M0).
            .usage_type(UsageType::CameraVideoRealTime)
            // Skipping frames would desynchronise pts from frame indices.
            .skip_frames(false)
            .intra_frame_period(IntraFramePeriod::from_num_frames(cfg.keyint))
            .num_threads(cfg.threads.min(u16::MAX as usize) as u16)
            .vui(vui)
            .debug(std::env::var_os("REELFORGE_DEBUG").is_some());
        self.enc = Some(Oh::with_api_config(OpenH264API::from_source(), oc).map_err(|e| err(NAME, e))?);
        Ok(())
    }

    fn push(&mut self, f: &Frame, out: &mut Vec<Packet>) -> Result<()> {
        let enc = self.enc.as_mut().ok_or_else(|| err(NAME, "push before init"))?;
        let im = &f.image;
        let src = YUVSlices::new(
            (&im.y.data, &im.u.data, &im.v.data),
            (im.w as usize, im.h as usize),
            (im.y.stride, im.u.stride, im.v.stride),
        );
        let bs = enc.encode(&src).map_err(|e| err(NAME, e))?;
        let mut data = Vec::new();
        let mut key = matches!(bs.frame_type(), FrameType::IDR);
        for l in 0..bs.num_layers() {
            let Some(layer) = bs.layer(l) else { continue };
            for n in 0..layer.nal_count() {
                let Some(nal) = layer.nal_unit(n) else { continue };
                let nal = strip_start_code(nal);
                match nal.first().map(|b| b & 0x1F) {
                    Some(7) => self.sps = Some(nal.to_vec()),
                    Some(8) => self.pps = Some(nal.to_vec()),
                    Some(t) => {
                        key |= t == 5;
                        data.extend_from_slice(&(nal.len() as u32).to_be_bytes());
                        data.extend_from_slice(nal);
                    }
                    None => {}
                }
            }
        }
        let pts = f.index as i64;
        out.push(Packet { data, pts, dts: pts, duration: 1, key });
        Ok(())
    }

    fn finish(&mut self, _: &mut Vec<Packet>) -> Result<EncodedStream> {
        match (&self.sps, &self.pps) {
            (Some(sps), Some(pps)) if sps.len() >= 4 => {
                Ok(EncodedStream::Packets(CodecConfig { codec: Codec::H264, extradata: avcc(sps, pps) }))
            }
            _ => Err(err(NAME, "no SPS/PPS produced (no frames pushed?)")),
        }
    }
}

fn strip_start_code(nal: &[u8]) -> &[u8] {
    let zeros = nal.iter().take_while(|&&b| b == 0).count();
    if zeros >= 2 && nal.get(zeros) == Some(&1) { &nal[zeros + 1..] } else { nal }
}

#[cfg(test)]
mod tests {
    use super::default_bitrate;
    #[test]
    fn default_bitrate_scales_with_pixels_per_second() {
        assert_eq!(default_bitrate(1080, 1920, 30.0), 8_000_000);
        assert_eq!(default_bitrate(540, 960, 30.0), 2_000_000);
        assert_eq!(default_bitrate(1080, 1920, 60.0), 16_000_000);
        assert_eq!(default_bitrate(16, 16, 30.0), 100_000);
    }
}
