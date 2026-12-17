//! rav1e (AV1), built with its `asm` feature (x86_64 only; ignored elsewhere). That needs
//! NASM >= 2.15, found on PATH or through `$NASM`. The guard is the build itself: with an older or missing NASM
//! the rav1e build script panics ("NASM build failed") instead of silently dropping the
//! assembly. Measured 4-4.6x less CPU than the pure-Rust build.

use crate::{Codec, CodecConfig, EncodedStream, Encoder, EncoderCaps, EncoderConfig, Frame, Packet, err};
use rav1e::prelude::{
    ColorDescription, ColorPrimaries, Config, Context, EncoderConfig as RaConfig, EncoderStatus, FrameType,
    MatrixCoefficients, PixelRange, Rational, SpeedSettings, TransferCharacteristics,
};
use reelforge_spec::{Matrix, Primaries, Range, Result, Transfer};

const NAME: &str = "rav1e";

#[derive(Default)]
pub struct Rav1e {
    ctx: Option<Context<u8>>,
    /// Index of the first frame pushed: rav1e numbers its input from 0.
    first: Option<u64>,
}

impl Rav1e {
    fn drain(&mut self, out: &mut Vec<Packet>) -> Result<bool> {
        let first = self.first.unwrap_or(0) as i64;
        let ctx = self.ctx.as_mut().ok_or_else(|| err(NAME, "not initialised"))?;
        loop {
            match ctx.receive_packet() {
                Ok(p) => {
                    let mut data = p.data;
                    // The temporal delimiter OBU (type 2, has_size, size 0) is not stored in MP4.
                    if data.starts_with(&[0x12, 0x00]) {
                        data.drain(..2);
                    }
                    let pts = first + p.input_frameno as i64;
                    // AV1 has no container-level reordering: packets come in display order.
                    out.push(Packet { data, pts, dts: pts, duration: 1, key: p.frame_type == FrameType::KEY });
                }
                Err(EncoderStatus::Encoded) => continue,
                Err(EncoderStatus::NeedMoreData) => return Ok(false),
                Err(EncoderStatus::LimitReached) => return Ok(true),
                Err(e) => return Err(err(NAME, e)),
            }
        }
    }
}

impl Encoder for Rav1e {
    fn caps(&self) -> EncoderCaps {
        EncoderCaps { codec: Some(Codec::Av1), segmentable: true }
    }

    fn init(&mut self, cfg: &EncoderConfig) -> Result<()> {
        let mut enc = RaConfig::default();
        enc.width = cfg.width as usize;
        enc.height = cfg.height as usize;
        enc.time_base = Rational::new(cfg.fps.den as u64, cfg.fps.num as u64);
        let mut speed = 10u8;
        for (k, v) in &cfg.params {
            match k.as_str() {
                "speed" => speed = v.parse().map_err(|_| err(NAME, format!("speed {v:?} is not 0..10")))?,
                _ => return Err(err(NAME, format!("unknown parameter {k:?}"))),
            }
        }
        enc.speed_settings = SpeedSettings::from_preset(speed.min(10));
        if let Some(b) = cfg.bitrate {
            enc.bitrate = b.min(i32::MAX as u32) as i32;
        }
        if let Some(q) = cfg.quality {
            enc.quantizer = q.clamp(0.0, 255.0) as usize;
        }
        enc.max_key_frame_interval = cfg.keyint.max(1) as u64;
        enc.min_key_frame_interval = enc.min_key_frame_interval.min(enc.max_key_frame_interval);
        let c = cfg.color;
        enc.pixel_range = if c.range == Range::Full { PixelRange::Full } else { PixelRange::Limited };
        enc.color_description = Some(ColorDescription {
            color_primaries: match c.primaries {
                Primaries::Bt709 => ColorPrimaries::BT709,
                Primaries::Bt601 => ColorPrimaries::BT601,
                Primaries::Bt2020 => ColorPrimaries::BT2020,
            },
            transfer_characteristics: match c.transfer {
                Transfer::Bt709 => TransferCharacteristics::BT709,
                Transfer::Srgb => TransferCharacteristics::SRGB,
                Transfer::Pq => TransferCharacteristics::SMPTE2084,
                Transfer::Hlg => TransferCharacteristics::HLG,
            },
            matrix_coefficients: match c.matrix {
                Matrix::Bt709 => MatrixCoefficients::BT709,
                Matrix::Bt601 => MatrixCoefficients::BT601,
                Matrix::Bt2020nc => MatrixCoefficients::BT2020NCL,
            },
        });
        // Tiles are what rav1e parallelises inside a frame.
        enc.tiles = cfg.threads.max(1);
        let rc = Config::new().with_encoder_config(enc).with_threads(cfg.threads);
        self.ctx = Some(rc.new_context().map_err(|e| err(NAME, e))?);
        Ok(())
    }

    fn push(&mut self, f: &Frame, out: &mut Vec<Packet>) -> Result<()> {
        self.first.get_or_insert(f.index);
        let ctx = self.ctx.as_mut().ok_or_else(|| err(NAME, "push before init"))?;
        let im = &f.image;
        let mut frame = ctx.new_frame();
        frame.planes[0].copy_from_raw_u8(&im.y.data, im.y.stride, 1);
        frame.planes[1].copy_from_raw_u8(&im.u.data, im.u.stride, 1);
        frame.planes[2].copy_from_raw_u8(&im.v.data, im.v.stride, 1);
        ctx.send_frame(frame).map_err(|e| err(NAME, e))?;
        self.drain(out)?;
        Ok(())
    }

    fn finish(&mut self, out: &mut Vec<Packet>) -> Result<EncodedStream> {
        self.ctx.as_mut().ok_or_else(|| err(NAME, "finish before init"))?.flush();
        while !self.drain(out)? {}
        let extradata = self.ctx.as_ref().map(|c| c.container_sequence_header()).unwrap_or_default();
        Ok(EncodedStream::Packets(CodecConfig { codec: Codec::Av1, extradata }))
    }
}
