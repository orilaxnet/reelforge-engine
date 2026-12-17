//! H.264 Annex B (start-code) streams to MP4 form: an `avcC` record plus 4-byte
//! length-prefixed access units. For encoders that emit Annex B (x264 through an
//! ffmpeg pipe, hardware encoders) so their output muxes as packets.

use crate::{Codec, CodecConfig, Packet};
use reelforge_spec::{Error, Result};

/// Split an Annex B byte stream into NAL units (without start codes; trailing
/// zero bytes before the next start code are dropped).
pub fn split_nals(data: &[u8]) -> Vec<&[u8]> {
    let mut nals = Vec::new();
    let mut start: Option<usize> = None;
    let mut i = 0;
    while i + 3 <= data.len() {
        if data[i] == 0 && data[i + 1] == 0 && data[i + 2] == 1 {
            if let Some(s) = start {
                let mut e = i;
                while e > s && data[e - 1] == 0 {
                    e -= 1;
                }
                if e > s {
                    nals.push(&data[s..e]);
                }
            }
            i += 3;
            start = Some(i);
        } else {
            i += 1;
        }
    }
    if let Some(s) = start
        && s < data.len()
    {
        nals.push(&data[s..]);
    }
    nals
}

/// The `avcC` body for one SPS and one PPS (no start codes).
pub fn avcc(sps: &[u8], pps: &[u8]) -> Result<Vec<u8>> {
    if sps.len() < 4 || pps.is_empty() || sps.len() > 0xFFFF || pps.len() > 0xFFFF {
        return Err(Error::Mux("bad SPS/PPS for avcC".into()));
    }
    let mut c = vec![1, sps[1], sps[2], sps[3], 0xFF, 0xE1];
    c.extend_from_slice(&(sps.len() as u16).to_be_bytes());
    c.extend_from_slice(sps);
    c.push(1);
    c.extend_from_slice(&(pps.len() as u16).to_be_bytes());
    c.extend_from_slice(pps);
    Ok(c)
}

/// Turn an Annex B stream into MP4 packets, one per access unit, numbering them
/// `first_frame..` in decode order with pts = dts (no B-frames: encode with
/// `bframes=0`). SPS/PPS go to the returned config (the first ones seen; a later,
/// different one is an error), AUDs are dropped, SEI travel with their picture.
/// Access units start at a slice with `first_mb_in_slice == 0`.
pub fn to_packets(data: &[u8], first_frame: i64) -> Result<(CodecConfig, Vec<Packet>)> {
    let (mut sps, mut pps): (Option<&[u8]>, Option<&[u8]>) = (None, None);
    let mut packets: Vec<Packet> = Vec::new();
    let mut prefix: Vec<u8> = Vec::new();
    for n in split_nals(data) {
        let ty = n[0] & 0x1F;
        let put = |v: &mut Vec<u8>| {
            v.extend_from_slice(&(n.len() as u32).to_be_bytes());
            v.extend_from_slice(n);
        };
        match ty {
            7 | 8 => {
                let slot = if ty == 7 { &mut sps } else { &mut pps };
                match slot {
                    Some(prev) if *prev != n => return Err(Error::Mux("SPS/PPS changes mid-stream".into())),
                    _ => *slot = Some(n),
                }
            }
            9 => {}
            1 | 5 => {
                // first_mb_in_slice is ue(v): 0 is the single bit '1'.
                let first_slice = n.get(1).is_some_and(|b| b & 0x80 != 0);
                if first_slice || packets.is_empty() {
                    let k = first_frame + packets.len() as i64;
                    let mut d = std::mem::take(&mut prefix);
                    put(&mut d);
                    packets.push(Packet { data: d, pts: k, dts: k, duration: 1, key: ty == 5 });
                } else if let Some(p) = packets.last_mut() {
                    put(&mut p.data);
                }
            }
            _ => put(&mut prefix),
        }
    }
    let (sps, pps) = sps.zip(pps).ok_or_else(|| Error::Mux("no SPS/PPS in the H.264 stream".into()))?;
    Ok((CodecConfig { codec: Codec::H264, extradata: avcc(sps, pps)? }, packets))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn splits_three_and_four_byte_start_codes() {
        let d = [0, 0, 0, 1, 0x67, 0x42, 0, 0, 1, 0x68, 0xCE, 0, 0, 0, 1, 0x65, 0x88, 0x80];
        let n = split_nals(&d);
        assert_eq!(n, vec![&[0x67, 0x42][..], &[0x68, 0xCE][..], &[0x65, 0x88, 0x80][..]]);
        assert!(split_nals(&[]).is_empty());
    }

    #[test]
    fn groups_slices_into_access_units() {
        let sps = [0x67, 0x64, 0x00, 0x1F];
        let d: Vec<u8> = [&[0, 0, 1][..], &sps, &[0, 0, 1, 0x68, 0xEE], &[0, 0, 1, 0x06, 0x05], &[0, 0, 1, 0x65, 0x88], &[0, 0, 1, 0x65, 0x40], &[0, 0, 1, 0x41, 0x9A]].concat();
        let (cfg, p) = to_packets(&d, 10).unwrap();
        assert_eq!(cfg.extradata[1..4], sps[1..4]);
        assert_eq!(p.len(), 2, "second IDR slice joins the first picture");
        assert_eq!((p[0].pts, p[0].key, p[1].pts, p[1].key), (10, true, 11, false));
        assert_eq!(p[0].data.len(), 3 * 4 + 6);
        assert!(to_packets(&[0, 0, 1, 0x65, 0x88], 0).is_err(), "no SPS");
    }
}
