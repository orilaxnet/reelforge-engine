//! AAC passthrough: split an ADTS stream into MP4 packets plus its
//! AudioSpecificConfig, without decoding.

use reelforge_encode::{Codec, CodecConfig, Packet};
use reelforge_spec::{Error, Result};

/// Samples per AAC-LC frame.
pub const FRAME_SAMPLES: u32 = 1024;

const RATES: [u32; 13] = [96000, 88200, 64000, 48000, 44100, 32000, 24000, 22050, 16000, 12000, 11025, 8000, 7350];

/// An AAC elementary stream, ready to mux.
#[derive(Clone, Debug)]
pub struct AacStream {
    /// `Codec::Aac` with the 2-byte AudioSpecificConfig.
    pub config: CodecConfig,
    /// Samples per second.
    pub sample_rate: u32,
    /// Channel count (from the ADTS channel configuration).
    pub channels: u16,
    /// One packet per raw AAC frame; pts/dts in samples, all keyframes.
    pub packets: Vec<Packet>,
}

/// Parse an ADTS byte stream. `priming` is the encoder delay in samples (1024 for
/// ffmpeg's native AAC encoder): the first packet gets pts `-priming`, so the muxer's
/// edit list hides the delay and audio starts in sync. Frames with more than one raw
/// data block, or whose header changes mid-stream, are rejected.
pub fn parse(data: &[u8], priming: u32) -> Result<AacStream> {
    let mut at = 0usize;
    let mut head: Option<(u8, u8, u8)> = None;
    let mut packets = Vec::new();
    let mut t = -(priming as i64);
    while at < data.len() {
        let h = data.get(at..at + 7).ok_or_else(|| err(at, "truncated header"))?;
        if h[0] != 0xFF || h[1] & 0xF6 != 0xF0 {
            return Err(err(at, "no ADTS sync word"));
        }
        let protection_absent = h[1] & 1 == 1;
        let profile = h[2] >> 6;
        let sf = (h[2] >> 2) & 0x0F;
        let ch = ((h[2] & 1) << 2) | (h[3] >> 6);
        let len = (((h[3] & 3) as usize) << 11) | ((h[4] as usize) << 3) | ((h[5] as usize) >> 5);
        let blocks = h[6] & 3;
        let header = if protection_absent { 7 } else { 9 };
        if blocks != 0 {
            return Err(err(at, "several raw data blocks per ADTS frame"));
        }
        if sf as usize >= RATES.len() || ch == 0 {
            return Err(err(at, "unsupported sample rate index or channel configuration"));
        }
        if len < header || at + len > data.len() {
            return Err(err(at, "bad frame length"));
        }
        match head {
            None => head = Some((profile, sf, ch)),
            Some(prev) if prev != (profile, sf, ch) => return Err(err(at, "stream parameters change")),
            _ => {}
        }
        packets.push(Packet { data: data[at + header..at + len].to_vec(), pts: t, dts: t, duration: FRAME_SAMPLES, key: true });
        t += FRAME_SAMPLES as i64;
        at += len;
    }
    let (profile, sf, ch) = head.ok_or_else(|| Error::Decode { what: "ADTS".into(), msg: "empty stream".into() })?;
    let object_type = profile + 1;
    let asc = vec![(object_type << 3) | (sf >> 1), ((sf & 1) << 7) | (ch << 3)];
    Ok(AacStream {
        config: CodecConfig { codec: Codec::Aac, extradata: asc },
        sample_rate: RATES[sf as usize],
        channels: if ch == 7 { 8 } else { ch as u16 },
        packets,
    })
}

fn err(at: usize, msg: &str) -> Error {
    Error::Decode { what: "ADTS".into(), msg: format!("byte {at}: {msg}") }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn frame(payload: &[u8]) -> Vec<u8> {
        // AAC-LC (profile 1), 48 kHz (index 3), stereo, no CRC.
        let len = 7 + payload.len();
        let mut v = vec![0xFF, 0xF1, (1 << 6) | (3 << 2), (2 << 6) | ((len >> 11) as u8 & 3), (len >> 3) as u8, ((len & 7) << 5) as u8 | 0x1F, 0xFC];
        v.extend_from_slice(payload);
        v
    }

    #[test]
    fn parses_frames_and_builds_asc() {
        let data = [frame(&[1, 2, 3]), frame(&[4, 5])].concat();
        let s = parse(&data, 1024).unwrap();
        assert_eq!(s.config.extradata, vec![0x11, 0x90]); // AAC-LC, 48 kHz, stereo
        assert_eq!((s.sample_rate, s.channels), (48000, 2));
        assert_eq!(s.packets.len(), 2);
        assert_eq!(s.packets[0].data, vec![1, 2, 3]);
        assert_eq!((s.packets[0].pts, s.packets[1].pts), (-1024, 0));
    }

    #[test]
    fn rejects_garbage_without_panicking() {
        assert!(parse(&[0xFF, 0xF1, 0x4C], 0).is_err());
        assert!(parse(&[0u8; 32], 0).is_err());
        assert!(parse(&[], 0).is_err());
        let mut f = frame(&[1, 2, 3]);
        f[4] = 0xFF; // length past the end
        assert!(parse(&f, 0).is_err());
    }
}
