//! The render driver end to end with a synthetic frame source, a real H.264 encoder
//! (x264 through an ffmpeg pipe, test-only) and real AAC; files checked with
//! ffprobe and a clean ffmpeg decode. Skipped when ffmpeg is missing.

use reelforge_audio::Pcm;
use reelforge_cli::{AudioJob, Event, FrameSource, Mode, OutputJob, VideoJob, render};
use reelforge_encode::{
    AudioEncoderConfig, Codec, EncodedStream, Encoder, EncoderCaps, EncoderConfig, EncoderRegistry, Frame, Packet,
};
use reelforge_mux::MuxOptions;
use reelforge_spec::{ColorTags, Container, Error, Rational, Result};
use serde_json::Value;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::thread::JoinHandle;

const W: u32 = 96;
const H: u32 = 64;
const FPS: Rational = Rational { num: 30, den: 1 };

fn have_ffmpeg() -> bool {
    let ok = Command::new("ffprobe").arg("-version").output().is_ok_and(|o| o.status.success());
    if !ok {
        eprintln!("ffmpeg/ffprobe not found: skipping");
    }
    ok
}

fn tmp(name: &str) -> PathBuf {
    let d = Path::new(env!("CARGO_TARGET_TMPDIR")).join("driver");
    std::fs::create_dir_all(&d).unwrap();
    d.join(name)
}

/// A moving gradient; the colour changes every 30 frames (a "cut"). Fails at
/// `fail_at` if set.
struct Synthetic {
    fail_at: Option<u64>,
}

impl FrameSource for Synthetic {
    type Scratch = ();
    fn scratch(&self) {}
    fn render(&self, i: u64, _: &mut (), out: &mut Frame) -> Result<()> {
        if Some(i) == self.fail_at {
            return Err(Error::Decode { what: "synthetic".into(), msg: format!("frame {i}") });
        }
        let img = &mut out.image;
        for y in 0..img.h {
            for (x, p) in img.y.row_mut(y).iter_mut().enumerate() {
                *p = (16 + (x as u64 + y as u64 * 2 + i * 3) % 200) as u8;
            }
        }
        let c = 60 + (i / 30) as u8 * 50;
        img.u.data.fill(c);
        img.v.data.fill(255 - c);
        Ok(())
    }
}

/// x264 via `ffmpeg -f rawvideo ... -f h264 -`, packets from the Annex B output.
#[derive(Default)]
struct X264 {
    child: Option<Child>,
    stdin: Option<ChildStdin>,
    reader: Option<JoinHandle<Vec<u8>>>,
    first: Option<i64>,
    buf: Vec<u8>,
}

impl Encoder for X264 {
    fn caps(&self) -> EncoderCaps {
        EncoderCaps { codec: Some(Codec::H264), segmentable: true }
    }
    fn init(&mut self, c: &EncoderConfig) -> Result<()> {
        let mut child = Command::new("ffmpeg")
            .args(["-v", "error", "-f", "rawvideo", "-pix_fmt", "yuv420p", "-s", &format!("{}x{}", c.width, c.height), "-r", "30", "-i", "-"])
            .args(["-c:v", "libx264", "-threads", "1", "-bf", "0", "-g", &c.keyint.to_string(), "-sc_threshold", "0", "-x264-params", "aud=0"])
            .args(["-f", "h264", "-"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let mut out = child.stdout.take().unwrap();
        self.reader = Some(std::thread::spawn(move || {
            let mut v = Vec::new();
            out.read_to_end(&mut v).unwrap();
            v
        }));
        self.stdin = child.stdin.take();
        self.child = Some(child);
        Ok(())
    }
    fn push(&mut self, f: &Frame, _: &mut Vec<Packet>) -> Result<()> {
        self.first.get_or_insert(f.index as i64);
        self.buf.clear();
        for p in [&f.image.y, &f.image.u, &f.image.v] {
            for y in 0..p.h {
                self.buf.extend_from_slice(p.row(y));
            }
        }
        self.stdin.as_mut().unwrap().write_all(&self.buf).map_err(|e| Error::io("ffmpeg", e))
    }
    fn finish(&mut self, out: &mut Vec<Packet>) -> Result<EncodedStream> {
        drop(self.stdin.take());
        let data = self.reader.take().unwrap().join().unwrap();
        assert!(self.child.take().unwrap().wait().unwrap().success());
        let (cfg, mut p) = reelforge_mux::annexb::to_packets(&data, self.first.unwrap_or(0))?;
        out.append(&mut p);
        Ok(EncodedStream::Packets(cfg))
    }
}

fn video_job(frames: std::ops::Range<u64>, segments: Vec<std::ops::Range<u64>>, threads: usize) -> VideoJob {
    VideoJob {
        frames,
        segments,
        threads,
        encoder: EncoderConfig {
            width: W,
            height: H,
            fps: FPS,
            bitrate: None,
            quality: None,
            keyint: 60,
            threads,
            color: ColorTags::default(),
            params: Default::default(),
            out: None,
        },
    }
}

fn tone_job<'a>() -> AudioJob<'a> {
    AudioJob {
        mix: Box::new(|| {
            let n = 48_000 * 3;
            let samples = (0..n * 2).map(|i| ((i / 2) as f32 * 0.0575).sin() * 0.25).collect();
            Ok(Pcm { sample_rate: 48_000, channels: 2, samples })
        }),
        encoder: "ffmpeg-aac".into(),
        config: AudioEncoderConfig { sample_rate: 48_000, channels: 2, bitrate: Some(96_000), params: Default::default() },
    }
}

fn output(path: &Path) -> OutputJob {
    let mut mux = MuxOptions { faststart: true, ..Default::default() };
    mux.metadata.insert("title".into(), "driver".into());
    OutputJob { path: path.to_path_buf(), container: Container::Mp4, mux }
}

fn probe(path: &Path) -> Value {
    let o = Command::new("ffprobe")
        .args(["-v", "error", "-print_format", "json", "-show_format", "-show_streams", "-count_packets"])
        .arg(path)
        .output()
        .unwrap();
    assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
    serde_json::from_slice(&o.stdout).unwrap()
}

fn decode_clean(path: &Path) -> String {
    let o = Command::new("ffmpeg").args(["-v", "error", "-i"]).arg(path).args(["-map", "0:v", "-f", "framemd5", "-"]).output().unwrap();
    assert!(o.status.success() && o.stderr.is_empty(), "{}", String::from_utf8_lossy(&o.stderr));
    String::from_utf8(o.stdout).unwrap()
}

fn x264() -> Result<Box<dyn Encoder>> {
    Ok(Box::new(X264::default()))
}

#[test]
fn segment_parallel_with_audio() {
    if !have_ffmpeg() {
        return;
    }
    let path = tmp("seg.mp4");
    let events = std::sync::Mutex::new(Vec::new());
    let stats = render(
        &Synthetic { fail_at: None },
        &x264,
        &video_job(0..90, vec![0..30, 30..60, 60..90], 3),
        Some(tone_job()),
        &output(&path),
        &|e| events.lock().unwrap().push(e),
    )
    .unwrap();
    assert_eq!((stats.mode, stats.frames, stats.segments), (Mode::SegmentParallel, 90, 3));
    let ev = events.into_inner().unwrap();
    assert!(matches!(ev.first(), Some(Event::Start { mode: Mode::SegmentParallel, frames: 90, segments: 3 })));
    assert!(ev.iter().any(|e| matches!(e, Event::Progress { done: 90, total: 90 })));
    assert!(ev.iter().any(|e| matches!(e, Event::Audio { .. })));

    let j = probe(&path);
    assert_eq!(j["streams"][0]["codec_name"], "h264");
    assert_eq!(j["streams"][0]["nb_read_packets"], "90");
    assert_eq!(j["streams"][0]["duration"], "3.000000");
    assert_eq!(j["streams"][1]["codec_name"], "aac");
    assert_eq!(j["streams"][1]["start_time"], "0.000000");
    assert_eq!(j["streams"][1]["duration"], "3.000000");
    assert_eq!(j["format"]["tags"]["title"], "driver");
    decode_clean(&path);

    // Same segments, another worker count: identical bytes.
    let again = tmp("seg2.mp4");
    render(&Synthetic { fail_at: None }, &x264, &video_job(0..90, vec![0..30, 30..60, 60..90], 2), Some(tone_job()), &output(&again), &|_| {}).unwrap();
    assert_eq!(std::fs::read(&path).unwrap(), std::fs::read(&again).unwrap());
}

#[test]
fn frame_parallel_is_deterministic_across_threads() {
    if !have_ffmpeg() {
        return;
    }
    let (a, b) = (tmp("fp1.mp4"), tmp("fp4.mp4"));
    let s1 = render(&Synthetic { fail_at: None }, &x264, &video_job(0..75, vec![], 1), None, &output(&a), &|_| {}).unwrap();
    let s4 = render(&Synthetic { fail_at: None }, &x264, &video_job(0..75, vec![], 4), None, &output(&b), &|_| {}).unwrap();
    assert_eq!((s1.mode, s4.mode), (Mode::FrameParallel, Mode::FrameParallel));
    assert_eq!(std::fs::read(&a).unwrap(), std::fs::read(&b).unwrap());
    assert_eq!(probe(&a)["streams"][0]["nb_read_packets"], "75");
    decode_clean(&a);
}

#[test]
fn range_render_starts_at_zero_with_cut_audio() {
    if !have_ffmpeg() {
        return;
    }
    let path = tmp("range.mp4");
    render(&Synthetic { fail_at: None }, &x264, &video_job(30..60, vec![30..45, 45..60], 2), Some(tone_job()), &output(&path), &|_| {}).unwrap();
    let j = probe(&path);
    assert_eq!(j["streams"][0]["nb_read_packets"], "30");
    assert_eq!(j["streams"][0]["start_time"], "0.000000");
    assert_eq!(j["streams"][1]["duration"], "1.000000");
    decode_clean(&path);
}

#[test]
fn errors_propagate_without_hanging() {
    for (segments, threads) in [(vec![0..30, 30..60, 60..90], 3), (vec![], 3)] {
        let r = render(&Synthetic { fail_at: Some(45) }, &x264_or_null(), &video_job(0..90, segments, threads), None, &output(&tmp("fail.mp4")), &|_| {});
        assert!(matches!(r, Err(Error::Decode { .. })), "{:?}", r.err());
    }
    let r = render(&Synthetic { fail_at: None }, &x264_or_null(), &video_job(5..5, vec![], 1), None, &output(&tmp("empty.mp4")), &|_| {});
    assert!(r.is_err());
}

/// The registry's `null` encoder: renders everything, writes nothing.
fn x264_or_null() -> impl Fn() -> Result<Box<dyn Encoder>> + Sync {
    || EncoderRegistry::builtin().create("null")
}

#[test]
fn null_encoder_writes_nothing() {
    let path = tmp("null.mp4");
    let _ = std::fs::remove_file(&path);
    let s = render(&Synthetic { fail_at: None }, &x264_or_null(), &video_job(0..40, vec![0..20, 20..40], 2), None, &output(&path), &|_| {}).unwrap();
    assert_eq!((s.frames, s.output), (40, None));
    assert!(!path.exists());
}

// ---------------------------------------------------------------- reelforge measure

/// Directory holding Google Fonts' unicode-range split of Archivo as `archivo-0.woff2`,
/// `archivo-1.woff2`, `archivo-2.woff2`, set with `REELFORGE_ARCHIVO_WOFF2_DIR`.
fn vendor() -> Option<String> {
    std::env::var("REELFORGE_ARCHIVO_WOFF2_DIR").ok()
}

/// Runs `reelforge measure` on a spec declaring the real Archivo woff2 split files;
/// `None` (skip) when `REELFORGE_ARCHIVO_WOFF2_DIR` is not set or the files are missing.
fn measure(lines: &[&str]) -> Option<(bool, Vec<Value>)> {
    // Basic Latin lives in archivo-2 (and some also in 0 and 1): declared first so that ties
    // between faces resolve to it, as the browser's unicode-range does, keeping AV kerned.
    let vendor = vendor()?;
    let files: Vec<String> = [2, 1, 0].iter().map(|i| format!("{vendor}/archivo-{i}.woff2")).collect();
    if !files.iter().all(|f| Path::new(f).exists()) {
        eprintln!("Archivo woff2 split not found: skipping");
        return None;
    }
    let spec = serde_json::json!({
        "schema_version": "0.1",
        "canvas": {"w": 1080, "h": 1920, "fps": 30},
        "fonts": [{"family": "Archivo", "files": files}],
        "root": {"duration": 1.0, "layers": []},
    });
    let path = tmp("measure.json");
    std::fs::write(&path, spec.to_string()).unwrap();
    let mut child = Command::new(env!("CARGO_BIN_EXE_reelforge"))
        .args(["measure"])
        .arg(&path)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    child.stdin.take().unwrap().write_all(lines.join("\n").as_bytes()).unwrap();
    let out = child.wait_with_output().unwrap();
    let rows = String::from_utf8(out.stdout).unwrap().lines().map(|l| serde_json::from_str(l).unwrap()).collect();
    Some((out.status.success(), rows))
}

fn line(text: &str, weight: u32, size: f64) -> String {
    serde_json::json!({"text": text, "family": "Archivo", "weight": weight, "size": size}).to_string()
}

#[test]
fn measure_widths_and_metrics() {
    let inputs = [line("I", 800, 100.0), line("IIII", 800, 100.0), line("A", 800, 100.0), line("V", 800, 100.0), line("AV", 800, 100.0), line("", 800, 100.0), line("I", 800, 50.0)];
    let Some((ok, rows)) = measure(&inputs.iter().map(String::as_str).collect::<Vec<_>>()) else { return };
    assert!(ok && rows.len() == inputs.len(), "{rows:?}");
    let w = |i: usize| rows[i]["w"].as_f64().unwrap();
    assert!(w(0) > 1.0);
    assert!((w(1) - 4.0 * w(0)).abs() < 1e-3, "{} {}", w(1), w(0));
    assert!(w(4) < w(2) + w(3) - 0.5, "AV {} A {} V {}", w(4), w(2), w(3));
    assert_eq!(w(5), 0.0);
    assert!((w(6) - w(0) / 2.0).abs() < 1e-3, "width scales with size");
    // hhea of the vendored face (units 1000): asc 878, desc 210, gap 0, scaled by size/upm.
    let (asc, desc, gap) = (rows[0]["asc"].as_f64().unwrap(), rows[0]["desc"].as_f64().unwrap(), rows[0]["gap"].as_f64().unwrap());
    assert!((asc - 87.8).abs() < 1e-3 && (desc - 21.0).abs() < 1e-3 && gap == 0.0, "{asc} {desc} {gap}");
}

/// The built-in `ffmpeg-h264` encoder: segmentable x264 packets, one mux pass with the
/// audio, every segment opening on a keyframe, bytes independent of the worker count.
#[test]
fn ffmpeg_h264_encoder_joins_segments_cleanly() {
    if !have_ffmpeg() {
        return;
    }
    let reg = EncoderRegistry::builtin();
    let factory = || reg.create("ffmpeg-h264");
    let path = tmp("h264seg.mp4");
    let stats = render(&Synthetic { fail_at: None }, &factory, &video_job(0..90, vec![0..30, 30..60, 60..90], 3), Some(tone_job()), &output(&path), &|_| {}).unwrap();
    assert_eq!((stats.mode, stats.frames, stats.segments), (Mode::SegmentParallel, 90, 3));
    let j = probe(&path);
    assert_eq!(j["streams"][0]["codec_name"], "h264");
    assert_eq!(j["streams"][0]["nb_read_packets"], "90");
    assert_eq!(j["streams"][0]["duration"], "3.000000");
    assert_eq!(j["streams"][1]["codec_name"], "aac");
    decode_clean(&path);
    let keys = Command::new("ffprobe")
        .args(["-v", "error", "-select_streams", "v", "-show_entries", "packet=flags", "-of", "csv=p=0"])
        .arg(&path)
        .output()
        .unwrap();
    let flags: Vec<String> = String::from_utf8(keys.stdout).unwrap().lines().map(str::to_string).collect();
    assert_eq!(flags.len(), 90);
    assert!([0, 30, 60].iter().all(|&i| flags[i].starts_with('K')), "segment starts are keyframes: {flags:?}");

    let again = tmp("h264seg2.mp4");
    render(&Synthetic { fail_at: None }, &factory, &video_job(0..90, vec![0..30, 30..60, 60..90], 2), Some(tone_job()), &output(&again), &|_| {}).unwrap();
    assert_eq!(std::fs::read(&path).unwrap(), std::fs::read(&again).unwrap());
}
