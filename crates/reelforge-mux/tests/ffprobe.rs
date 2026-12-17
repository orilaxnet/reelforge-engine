//! Mux real H.264 (x264) and AAC (ffmpeg) streams from fixtures and check the files
//! with ffprobe/ffmpeg. Skipped (with a message) when ffprobe is not installed.

use reelforge_encode::{Codec, CodecConfig, EncodedStream, Packet, Segment};
use reelforge_mux::{Chapter, MuxOptions, Muxer, TrackInfo, adts, write_segments};
use reelforge_spec::{ColorTags, Container, Matrix, Primaries, Range, Rational};
use serde_json::Value;
use std::path::{Path, PathBuf};
use std::process::Command;

fn fixture(name: &str) -> Vec<u8> {
    std::fs::read(Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures").join(name)).unwrap()
}

fn tmp(name: &str) -> PathBuf {
    let d = Path::new(env!("CARGO_TARGET_TMPDIR")).join("mux");
    std::fs::create_dir_all(&d).unwrap();
    d.join(name)
}

fn have_ffprobe() -> bool {
    let ok = Command::new("ffprobe").arg("-version").output().is_ok_and(|o| o.status.success());
    if !ok {
        eprintln!("ffprobe not found: skipping");
    }
    ok
}

fn h264(annexb: &[u8]) -> (CodecConfig, Vec<Packet>) {
    reelforge_mux::annexb::to_packets(annexb, 0).unwrap()
}

fn video_info(config: CodecConfig) -> TrackInfo {
    let color = ColorTags { matrix: Matrix::Bt601, range: Range::Limited, primaries: Primaries::Bt601, ..ColorTags::default() };
    TrackInfo::Video { config, width: 96, height: 64, fps: Rational { num: 30, den: 1 }, color }
}

fn probe(path: &Path) -> Value {
    let o = Command::new("ffprobe")
        .args(["-v", "error", "-print_format", "json", "-show_format", "-show_streams", "-show_chapters", "-count_packets"])
        .arg(path)
        .output()
        .unwrap();
    assert!(o.status.success(), "ffprobe: {}", String::from_utf8_lossy(&o.stderr));
    serde_json::from_slice(&o.stdout).unwrap()
}

/// Decode every frame; any decoder complaint fails the test.
fn decode_clean(path: &Path) -> String {
    let o = Command::new("ffmpeg").args(["-v", "error", "-i"]).arg(path).args(["-f", "framemd5", "-"]).output().unwrap();
    assert!(o.status.success() && o.stderr.is_empty(), "ffmpeg decode: {}", String::from_utf8_lossy(&o.stderr));
    String::from_utf8(o.stdout).unwrap()
}

fn top_level_boxes(path: &Path) -> Vec<String> {
    let b = std::fs::read(path).unwrap();
    let mut at = 0;
    let mut out = Vec::new();
    while at + 8 <= b.len() {
        let mut size = u32::from_be_bytes(b[at..at + 4].try_into().unwrap()) as usize;
        if size == 1 {
            size = u64::from_be_bytes(b[at + 8..at + 16].try_into().unwrap()) as usize;
        }
        out.push(String::from_utf8_lossy(&b[at + 4..at + 8]).into_owned());
        at += size;
    }
    assert_eq!(at, b.len(), "box sizes must tile the file");
    out
}

fn write_av(path: &Path, faststart: bool, video_first: bool) {
    let (vcfg, vpk) = h264(&fixture("v96x64_60f_g30.h264"));
    let aac = adts::parse(&fixture("a48k_2s.aac"), 1024).unwrap();
    let mut opts = MuxOptions { faststart, ..Default::default() };
    opts.metadata.insert("title".into(), "Test reel".into());
    opts.metadata.insert("reelforge_spec".into(), "abc123".into());
    opts.chapters = vec![Chapter { start: 0.0, title: "Intro".into() }, Chapter { start: 1.0, title: "دوم".into() }];
    let mut m = Muxer::create(path, Container::Mp4, 2, opts).unwrap();
    if video_first {
        vpk.iter().for_each(|p| m.write(0, p).unwrap());
        aac.packets.iter().for_each(|p| m.write(1, p).unwrap());
    } else {
        aac.packets.iter().for_each(|p| m.write(1, p).unwrap());
        vpk.iter().for_each(|p| m.write(0, p).unwrap());
    }
    let audio = TrackInfo::Audio { config: aac.config.clone(), sample_rate: aac.sample_rate, channels: aac.channels };
    m.finish(&[video_info(vcfg), audio]).unwrap();
}

#[test]
fn h264_aac_faststart_metadata_chapters() {
    if !have_ffprobe() {
        return;
    }
    let path = tmp("av.mp4");
    write_av(&path, true, true);
    assert_eq!(top_level_boxes(&path), ["ftyp", "moov", "mdat"]);
    let j = probe(&path);
    let s = &j["streams"];
    assert_eq!(s[0]["codec_name"], "h264");
    assert_eq!(s[0]["width"], 96);
    assert_eq!(s[0]["nb_read_packets"], "60");
    assert_eq!(s[0]["r_frame_rate"], "30/1");
    assert_eq!(s[0]["time_base"], "1/15360");
    assert_eq!(s[0]["start_time"], "0.000000");
    assert_eq!(s[0]["duration"], "2.000000");
    assert_eq!(s[0]["color_space"], "smpte170m");
    assert_eq!(s[0]["color_range"], "tv");
    assert_eq!(s[1]["codec_name"], "aac");
    assert_eq!(s[1]["sample_rate"], "48000");
    assert_eq!(s[1]["channels"], 2);
    // Priming hidden by the edit list: audio starts at 0, like ffmpeg's own files.
    assert_eq!(s[1]["start_time"], "0.000000");
    assert_eq!(j["format"]["tags"]["title"], "Test reel");
    assert_eq!(j["format"]["tags"]["reelforge_spec"], "abc123");
    let ch = j["chapters"].as_array().unwrap();
    assert_eq!(ch.len(), 2);
    assert_eq!(ch[1]["tags"]["title"], "دوم");
    assert_eq!(ch[1]["start_time"], "1.000000");
    decode_clean(&path);
}

#[test]
fn arrival_order_and_runs_do_not_change_bytes() {
    if !have_ffprobe() {
        return;
    }
    let (a, b, c) = (tmp("order_a.mp4"), tmp("order_b.mp4"), tmp("order_c.mp4"));
    write_av(&a, true, true);
    write_av(&b, true, false);
    write_av(&c, false, true);
    assert_eq!(std::fs::read(&a).unwrap(), std::fs::read(&b).unwrap(), "interleaving must not depend on arrival order");
    assert_eq!(top_level_boxes(&c), ["ftyp", "mdat", "moov"]);
    assert_eq!(decode_clean(&a), decode_clean(&c));
    assert!(!tmp("order_a.mp4.rfmux-tmp").exists(), "temporary file removed");
}

#[test]
fn segments_concatenate_without_reencode() {
    if !have_ffprobe() {
        return;
    }
    let (cfg, pk) = h264(&fixture("v96x64_60f_g30.h264"));
    assert!(pk[30].key);
    let seg = |r: std::ops::Range<usize>| Segment {
        frames: r.start as u64..r.end as u64,
        packets: pk[r].to_vec(),
        stream: EncodedStream::Packets(cfg.clone()),
    };
    let segs = [seg(0..30), seg(30..60)];
    let path = tmp("segments.mp4");
    let mut m = Muxer::create(&path, Container::Mp4, 1, MuxOptions { faststart: true, ..Default::default() }).unwrap();
    let got = write_segments(&mut m, 0, &segs).unwrap();
    m.finish(&[video_info(got)]).unwrap();

    let whole = tmp("whole.mp4");
    let mut m = Muxer::create(&whole, Container::Mp4, 1, MuxOptions { faststart: true, ..Default::default() }).unwrap();
    pk.iter().for_each(|p| m.write(0, p).unwrap());
    m.finish(&[video_info(cfg.clone())]).unwrap();
    assert_eq!(decode_clean(&path), decode_clean(&whole));

    // A segment that does not start with a keyframe, or with another config, is refused.
    let mut m = Muxer::create(&tmp("bad.mp4"), Container::Mp4, 1, MuxOptions::default()).unwrap();
    assert!(write_segments(&mut m, 0, &[seg(0..30), seg(31..60)]).is_err());
    let mut other = seg(30..60);
    other.stream = EncodedStream::Packets(CodecConfig { codec: Codec::H264, extradata: vec![1, 2, 3, 4, 0xFF, 0xE1, 0] });
    let mut m = Muxer::create(&tmp("bad2.mp4"), Container::Mp4, 1, MuxOptions::default()).unwrap();
    assert!(write_segments(&mut m, 0, &[seg(0..30), other]).is_err());
}

#[test]
fn range_render_starts_late_with_empty_edit() {
    if !have_ffprobe() {
        return;
    }
    // Video whose first pts is 30 (a --range render not rebased): delayed by 1 s.
    let (cfg, pk) = h264(&fixture("v96x64_60f_g30.h264"));
    let path = tmp("late.mp4");
    let mut m = Muxer::create(&path, Container::Mp4, 1, MuxOptions { faststart: true, ..Default::default() }).unwrap();
    for p in &pk[30..] {
        m.write(0, p).unwrap();
    }
    m.finish(&[video_info(cfg)]).unwrap();
    let j = probe(&path);
    assert_eq!(j["format"]["duration"], "2.000000");
    assert_eq!(j["streams"][0]["nb_read_packets"], "30");
}

#[test]
fn bad_input_is_an_error_not_a_panic() {
    let (cfg, pk) = h264(&fixture("v96x64_60f_g30.h264"));
    let path = tmp("errors.mp4");
    let mut m = Muxer::create(&path, Container::Mp4, 1, MuxOptions::default()).unwrap();
    assert!(m.write(1, &pk[0]).is_err(), "track out of range");
    m.write(0, &pk[0]).unwrap();
    assert!(m.write(0, &pk[0]).is_err(), "dts must increase");
    assert!(m.finish(&[]).is_err(), "track count mismatch");

    let mut m = Muxer::create(&path, Container::Mp4, 1, MuxOptions::default()).unwrap();
    m.write(0, &pk[0]).unwrap();
    let audio = TrackInfo::Audio { config: cfg.clone(), sample_rate: 48000, channels: 2 };
    assert!(m.finish(&[audio]).is_err(), "video codec in an audio track");

    let m = Muxer::create(&path, Container::Mp4, 1, MuxOptions::default()).unwrap();
    assert!(m.finish(&[video_info(cfg)]).is_err(), "empty track");
    assert!(Muxer::create(&path, Container::Webm, 1, MuxOptions::default()).is_err());
}

#[test]
fn remux_adds_aac_with_ffmpeg() {
    if !have_ffprobe() {
        return;
    }
    let video = tmp("remux_v.mp4");
    let (cfg, pk) = h264(&fixture("v96x64_60f_g30.h264"));
    let mut m = Muxer::create(&video, Container::Mp4, 1, MuxOptions { faststart: true, ..Default::default() }).unwrap();
    pk.iter().for_each(|p| m.write(0, p).unwrap());
    m.finish(&[video_info(cfg)]).unwrap();
    // The video is 60 frames at 30 fps = 2.0 s. Audio exactly that long (what the CLI writes)
    // must survive whole; longer audio is cut to it. ffmpeg 4.2's `-shortest` dropped ~65 ms.
    for secs in ["2", "3"] {
        let wav = tmp(&format!("remux_a{secs}.wav"));
        let ok = Command::new("ffmpeg")
            .args(["-v", "error", "-y", "-f", "lavfi", "-i", &format!("sine=frequency=330:sample_rate=48000:duration={secs}")])
            .arg(&wav)
            .status()
            .unwrap();
        assert!(ok.success());
        let out = tmp("remux_out.mp4");
        reelforge_mux::remux_with_audio(&video, &wav, &out).unwrap();
        let j = probe(&out);
        assert_eq!(j["streams"][0]["codec_name"], "h264");
        assert_eq!(j["streams"][1]["codec_name"], "aac");
        let d: f64 = j["format"]["duration"].as_str().unwrap().parse().unwrap();
        assert!((d - 2.0).abs() < 0.05, "cut to the video: {d}");
        let a: f64 = j["streams"][1]["duration"].as_str().unwrap().parse().unwrap();
        assert!((a - 2.0).abs() < 0.002, "{secs} s audio: track lasts {a}, want the video's 2.0");
    }
    let out = tmp("remux_out.mp4");
    assert!(reelforge_mux::remux_with_audio(&video, Path::new("/nonexistent.wav"), &out).is_err());
}

/// hound writes float WAVs as WAVE_FORMAT_EXTENSIBLE; for one channel the mask is FL, which
/// ffmpeg 4.2's AAC encoder rejects ("1 channels (FL)") unless the input is relabelled mono.
#[test]
fn remux_encodes_mono_float_wav() {
    if !have_ffprobe() {
        return;
    }
    let video = tmp("remux_mono_v.mp4");
    let (cfg, pk) = h264(&fixture("v96x64_60f_g30.h264"));
    let mut m = Muxer::create(&video, Container::Mp4, 1, MuxOptions { faststart: true, ..Default::default() }).unwrap();
    pk.iter().for_each(|p| m.write(0, p).unwrap());
    m.finish(&[video_info(cfg)]).unwrap();
    for channels in [1u16, 2] {
        let frames = 96_000usize;
        let data: Vec<u8> = (0..frames * channels as usize)
            .flat_map(|i| (0.3 * ((i / channels as usize) as f32 * 330.0 * std::f32::consts::TAU / 48000.0).sin()).to_le_bytes())
            .collect();
        let mask: u32 = if channels == 1 { 1 } else { 3 };
        let mut w = Vec::new();
        w.extend(b"RIFF");
        w.extend((60 + data.len() as u32).to_le_bytes());
        w.extend(b"WAVEfmt ");
        w.extend(40u32.to_le_bytes());
        w.extend(0xFFFEu16.to_le_bytes());
        w.extend(channels.to_le_bytes());
        w.extend(48000u32.to_le_bytes());
        w.extend((48000 * 4 * channels as u32).to_le_bytes());
        w.extend((4 * channels).to_le_bytes());
        w.extend(32u16.to_le_bytes());
        w.extend(22u16.to_le_bytes());
        w.extend(32u16.to_le_bytes());
        w.extend(mask.to_le_bytes());
        w.extend([3, 0, 0, 0, 0, 0, 0x10, 0, 0x80, 0, 0, 0xaa, 0, 0x38, 0x9b, 0x71]);
        w.extend(b"data");
        w.extend((data.len() as u32).to_le_bytes());
        w.extend(&data);
        let wav = tmp(&format!("remux_f32_{channels}ch.wav"));
        std::fs::write(&wav, w).unwrap();
        let out = tmp(&format!("remux_f32_{channels}ch.mp4"));
        reelforge_mux::remux_with_audio(&video, &wav, &out).unwrap_or_else(|e| panic!("{channels} ch: {e}"));
        let j = probe(&out);
        assert_eq!(j["streams"][1]["codec_name"], "aac");
        assert_eq!(j["streams"][1]["channels"], channels as u64);
    }
}
