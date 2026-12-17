//! Every compiled-in backend on a short synthetic clip. H.264 output is also decoded
//! by ffmpeg (Annex B) when ffmpeg is installed.

use reelforge_encode::*;
use reelforge_spec::{ColorTags, Rational};
use std::collections::BTreeMap;
use std::path::PathBuf;

const W: u32 = 320;
const H: u32 = 240;

fn frame(i: u64) -> Frame {
    let mut im = PlaneI420::new(W, H);
    for y in 0..H {
        for (x, p) in im.y.row_mut(y).iter_mut().enumerate() {
            *p = (16 + ((x as u64 + y as u64 * 2 + i * 7) % 200)) as u8;
        }
    }
    Frame { index: i, image: im, color: ColorTags::default() }
}

fn config(out: Option<PathBuf>, params: &[(&str, &str)]) -> EncoderConfig {
    EncoderConfig {
        width: W,
        height: H,
        fps: Rational { num: 30, den: 1 },
        bitrate: Some(1_000_000),
        quality: None,
        keyint: 60,
        threads: 2,
        color: ColorTags::default(),
        params: params.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect::<BTreeMap<_, _>>(),
        out,
    }
}

fn run(name: &str, frames: std::ops::Range<u64>, cfg: &EncoderConfig) -> (Vec<Packet>, EncodedStream) {
    let mut enc = EncoderRegistry::builtin().create(name).unwrap();
    enc.init(cfg).unwrap();
    let mut packets = Vec::new();
    for i in frames {
        enc.push(&frame(i), &mut packets).unwrap();
    }
    let stream = enc.finish(&mut packets).unwrap();
    (packets, stream)
}

fn scratch(name: &str) -> PathBuf {
    let dir = PathBuf::from(env!("CARGO_TARGET_TMPDIR"));
    dir.join(name)
}

fn have_ffmpeg() -> bool {
    std::process::Command::new("ffmpeg").arg("-version").output().is_ok()
}

/// avcC + length-prefixed packets -> Annex B, for ffmpeg to decode.
fn annex_b(extradata: &[u8], packets: &[Packet]) -> Vec<u8> {
    let mut out = Vec::new();
    let sps_len = u16::from_be_bytes([extradata[6], extradata[7]]) as usize;
    let sps = &extradata[8..8 + sps_len];
    let p = 8 + sps_len + 1;
    let pps_len = u16::from_be_bytes([extradata[p], extradata[p + 1]]) as usize;
    let pps = &extradata[p + 2..p + 2 + pps_len];
    for nal in [sps, pps] {
        out.extend_from_slice(&[0, 0, 0, 1]);
        out.extend_from_slice(nal);
    }
    for pk in packets {
        let mut d = &pk.data[..];
        while d.len() >= 4 {
            let n = u32::from_be_bytes([d[0], d[1], d[2], d[3]]) as usize;
            out.extend_from_slice(&[0, 0, 0, 1]);
            out.extend_from_slice(&d[4..4 + n]);
            d = &d[4 + n..];
        }
    }
    out
}

fn decoded_frames(path: &std::path::Path, format: &[&str]) -> usize {
    let o = std::process::Command::new("ffprobe")
        .args(["-v", "error", "-count_frames", "-select_streams", "v:0"])
        .args(["-show_entries", "stream=nb_read_frames", "-of", "csv=p=0"])
        .args(format)
        .arg(path)
        .output()
        .unwrap();
    String::from_utf8_lossy(&o.stdout).trim().parse().unwrap_or(0)
}

#[test]
fn registry_names_and_unknown() {
    let r = EncoderRegistry::builtin();
    let names: Vec<_> = r.names().collect();
    assert!(names.contains(&"null"));
    assert!(matches!(r.create("nope"), Err(reelforge_spec::Error::Unsupported(_))));
}

#[cfg(feature = "openh264")]
#[test]
fn openh264_packets_decode_and_segments_concatenate() {
    let cfg = config(None, &[]);
    let (a, sa) = run("openh264", 0..10, &cfg);
    let (b, sb) = run("openh264", 10..20, &cfg);
    let (EncodedStream::Packets(ca), EncodedStream::Packets(cb)) = (sa, sb) else { panic!("expected packets") };
    assert_eq!(ca.extradata, cb.extradata, "segments must share one avcC");
    assert_eq!(ca.extradata[0], 1);
    assert!(a[0].key && b[0].key, "each segment starts with an IDR");
    assert_eq!(a.len(), 10);
    assert_eq!(b.iter().map(|p| p.pts).collect::<Vec<_>>(), (10..20).collect::<Vec<i64>>());
    if have_ffmpeg() {
        let all: Vec<Packet> = a.into_iter().chain(b).collect();
        let p = scratch("seg.h264");
        std::fs::write(&p, annex_b(&ca.extradata, &all)).unwrap();
        assert_eq!(decoded_frames(&p, &["-f", "h264"]), 20);
    }
}

#[cfg(feature = "openh264")]
#[test]
fn openh264_rejects_quality_without_bitrate_and_unknown_params() {
    let mut cfg = config(None, &[]);
    cfg.bitrate = None;
    cfg.quality = Some(20.0);
    let mut enc = EncoderRegistry::builtin().create("openh264").unwrap();
    assert!(enc.init(&cfg).is_err());
    let mut enc = EncoderRegistry::builtin().create("openh264").unwrap();
    assert!(enc.init(&config(None, &[("preset", "fast")])).is_err());
}

#[cfg(feature = "rav1e")]
#[test]
fn rav1e_packets_have_av1c_and_keyframe() {
    let cfg = config(None, &[("speed", "10")]);
    let (p, s) = run("rav1e", 5..9, &cfg);
    let EncodedStream::Packets(c) = s else { panic!("expected packets") };
    assert_eq!(c.codec, Codec::Av1);
    assert_eq!(c.extradata[0], 0x81, "av1C marker + version 1");
    assert_eq!(p.len(), 4);
    assert!(p[0].key);
    assert_eq!(p.iter().map(|p| p.pts).collect::<Vec<_>>(), vec![5, 6, 7, 8]);
    assert!(p.iter().all(|p| !p.data.starts_with(&[0x12, 0x00])), "temporal delimiters stripped");
}

#[cfg(feature = "ffmpeg-pipe")]
#[test]
fn ffmpeg_pipe_writes_a_decodable_file() {
    if !have_ffmpeg() {
        eprintln!("ffmpeg not installed; skipped");
        return;
    }
    let out = scratch("pipe.mp4");
    let mut cfg = config(Some(out.clone()), &[("preset", "ultrafast")]);
    cfg.bitrate = None;
    let (p, s) = run("ffmpeg", 0..12, &cfg);
    assert!(p.is_empty());
    assert!(matches!(s, EncodedStream::SelfMuxed(ref f) if *f == out));
    assert_eq!(decoded_frames(&out, &[]), 12);
}
