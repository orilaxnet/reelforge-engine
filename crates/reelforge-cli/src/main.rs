//! reelforge CLI.
//!
//! reelforge render SPEC -o OUT [--encoder NAME] [--threads N] [--segments N]
//!                              [--range A..B] [--bitrate BPS] [--quality Q]
//!                              [--param k=v]... [--no-audio] [--log text|json]
//! reelforge validate SPEC
//! reelforge schema
//! reelforge probe SPEC [--frame N] [--segments N]
//! reelforge measure SPEC            (stdin JSONL {text,family,weight,size} -> stdout JSONL {w,asc,desc,gap})
//! reelforge bench SPEC [--frames N] [--threads N] [--encoder NAME] [--range A..B]

use clap::{Parser, Subcommand, ValueEnum};
use reelforge_cli::report::{LogFormat, Reporter};
use reelforge_cli::{AudioJob, OutputJob, VideoJob, clip_segments, parse_range};
use reelforge_encode::{AudioEncoderConfig, EncoderConfig, EncoderRegistry, Frame, PlaneI420};
use reelforge_mux::{Chapter, MuxOptions};
use reelforge_spec::{Error, Result, Spec};
use reelforge_timeline::{DrawOp, Registry, Renderer, ResourceReq, Timeline};
use serde_json::{Value, json};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Instant;

#[derive(Parser)]
#[command(version, about = "Render a reelforge spec to video")]
struct Cli {
    /// Log format: human text on stderr, or JSON lines on stdout.
    #[arg(long, value_enum, default_value_t = Log::Text, global = true)]
    log: Log,
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Clone, Copy, ValueEnum)]
enum Log {
    Text,
    Json,
}

#[derive(Subcommand)]
enum Cmd {
    /// Render a spec. CLI options override the spec's `output`.
    Render {
        spec: PathBuf,
        #[arg(short, long)]
        out: PathBuf,
        /// Registered encoder name (openh264, rav1e, ffmpeg, null).
        #[arg(long)]
        encoder: Option<String>,
        /// Worker threads (default: all cores).
        #[arg(long)]
        threads: Option<usize>,
        /// Segment-parallel encoding into about N segments, split at cut points
        /// (default: the thread count). 1 forces frame-parallel.
        #[arg(long)]
        segments: Option<usize>,
        #[arg(long)]
        bitrate: Option<u32>,
        #[arg(long)]
        quality: Option<f32>,
        /// Backend parameter, repeatable: --param preset=veryfast
        #[arg(long = "param")]
        params: Vec<String>,
        /// Render only this frame range, e.g. 0..900 (end exclusive).
        #[arg(long, alias = "frames")]
        range: Option<String>,
        /// Leave out the audio track.
        #[arg(long)]
        no_audio: bool,
    },
    /// Parse and validate a spec; print the first error with its JSON pointer.
    Validate { spec: PathBuf },
    /// Print the JSON schema (spec plus every registered layer, effect, transition).
    Schema,
    /// Print the resolved timeline as JSON: size, rate, frames, cut points,
    /// segments, resources, and with --frame the draw list of one frame.
    Probe {
        spec: PathBuf,
        /// Also print this frame's draw list.
        #[arg(long)]
        frame: Option<u64>,
        /// Show the split into this many segments.
        #[arg(long, default_value_t = 8)]
        segments: usize,
    },
    /// Measure single-line text with the spec's fonts: reads JSON lines
    /// {"text","family","weight","size"} from stdin, writes one {"w","asc","desc","gap"}
    /// line each (px; no wrapping, no tracking; asc/desc/gap from hhea).
    Measure { spec: PathBuf },
    /// Time the stages: prepare, then draw list and render per frame on one
    /// thread, then a full parallel render with the given encoder (default null).
    Bench {
        spec: PathBuf,
        /// Frames sampled (evenly spread) for the single-thread timing.
        #[arg(long, default_value_t = 60)]
        frames: u64,
        #[arg(long)]
        threads: Option<usize>,
        #[arg(long, default_value = "null")]
        encoder: String,
        /// Frame range of the full render (default: everything).
        #[arg(long)]
        range: Option<String>,
    },
}

fn main() {
    let cli = Cli::parse();
    let rep = Reporter::new(match cli.log {
        Log::Text => LogFormat::Text,
        Log::Json => LogFormat::Json,
    });
    let result = match cli.cmd {
        Cmd::Render { spec, out, encoder, threads, segments, bitrate, quality, params, range, no_audio } => {
            let o = RenderOpts { encoder, threads, segments, bitrate, quality, params, range, no_audio };
            render(&rep, &spec, &out, o)
        }
        Cmd::Validate { spec } => validate(&rep, &spec),
        Cmd::Schema => {
            println!("{}", serde_json::to_string_pretty(&Registry::builtin().schema()).unwrap_or_default());
            Ok(())
        }
        Cmd::Probe { spec, frame, segments } => probe(&spec, frame, segments),
        Cmd::Measure { spec } => measure(&spec),
        Cmd::Bench { spec, frames, threads, encoder, range } => bench(&rep, &spec, frames, threads, &encoder, range),
    };
    if let Err(e) = result {
        rep.error(&e.to_string());
        std::process::exit(1);
    }
}

fn load(path: &Path) -> Result<(Spec, PathBuf)> {
    let text = std::fs::read_to_string(path).map_err(|e| Error::io(path, e))?;
    let spec = Spec::from_json(&text)?;
    let base = path.parent().map(Path::to_path_buf).unwrap_or_default();
    Ok((spec, base))
}

fn threads_or_all(t: Option<usize>) -> usize {
    t.filter(|&t| t > 0).unwrap_or_else(|| std::thread::available_parallelism().map_or(1, |n| n.get()))
}

/// Timeline and renderer; resources decode on a pool of `threads` workers.
fn prepare(spec: Spec, base: &Path, threads: usize) -> Result<(Arc<Timeline>, Renderer)> {
    let timeline = Arc::new(Timeline::build(spec, base, &Registry::builtin())?);
    let pool = rayon::ThreadPoolBuilder::new().num_threads(threads).build().map_err(|e| Error::Internal(e.to_string()))?;
    // Decodes in flight bound peak memory (a decoded photo is tens of MB).
    let renderer = pool.install(|| Renderer::new(timeline.clone(), threads.min(4)))?;
    Ok((timeline, renderer))
}

fn encoder_config(spec: &Spec, encoder: &str, timeline: &Timeline, threads: usize) -> EncoderConfig {
    let v = &spec.output.video;
    let (width, height) = timeline.size();
    let fps = timeline.fps();
    // Spec fields the backends read as parameters; an explicit `params` entry wins.
    let mut params = v.params.clone();
    let mut default = |k: &str, val: Option<String>| {
        if let Some(val) = val {
            params.entry(k.to_string()).or_insert(val);
        }
    };
    match encoder {
        "ffmpeg" => {
            default("codec", v.codec.clone());
            default("preset", v.preset.clone());
            default("pix_fmt", (v.pixel_format != reelforge_spec::PixelFormat::Yuv420p).then(|| v.pixel_format.ffmpeg_name().to_string()));
        }
        "image" => default("format", Some(if spec.output.container == reelforge_spec::Container::JpegSequence { "jpeg" } else { "png" }.to_string())),
        _ => {}
    }
    EncoderConfig {
        width,
        height,
        fps,
        bitrate: v.bitrate,
        quality: v.quality,
        keyint: ((v.keyframe_interval * fps.as_f64()).round() as u32).max(1),
        threads,
        color: v.color,
        params,
        out: None,
    }
}

struct RenderOpts {
    encoder: Option<String>,
    threads: Option<usize>,
    segments: Option<usize>,
    bitrate: Option<u32>,
    quality: Option<f32>,
    params: Vec<String>,
    range: Option<String>,
    no_audio: bool,
}

fn render(rep: &Reporter, spec_path: &Path, out: &Path, o: RenderOpts) -> Result<()> {
    let (mut spec, base) = load(spec_path)?;
    let v = &mut spec.output.video;
    if let Some(e) = o.encoder {
        v.encoder = e;
    }
    if o.bitrate.is_some() {
        v.bitrate = o.bitrate;
    }
    if o.quality.is_some() {
        v.quality = o.quality;
    }
    for p in &o.params {
        let (k, val) = p.split_once('=').ok_or_else(|| Error::Unsupported(format!("--param {p:?}: expected key=value")))?;
        v.params.insert(k.to_string(), val.to_string());
    }
    // The overrides above can make a combination the renderer cannot write.
    spec.validate_output()?;
    if spec.output.container.is_sequence() && !out.to_string_lossy().contains('%') {
        return Err(Error::Unsupported(format!("{}: an image sequence needs a printf pattern, e.g. frames/%05d.png", out.display())));
    }
    let threads = threads_or_all(o.threads);
    let encoder_name = spec.output.video.encoder.clone();
    EncoderRegistry::builtin().create(&encoder_name)?; // fail before the expensive prepare

    let t = Instant::now();
    let (timeline, renderer) = prepare(spec.clone(), &base, threads)?;
    let frame_count = timeline.frame_count();
    let range = match &o.range {
        Some(r) => parse_range(r, frame_count)?,
        None => 0..frame_count,
    };
    let (w, h) = timeline.size();
    rep.info("prepared", json!({"took": round2(t.elapsed().as_secs_f64()), "width": w, "height": h, "frames": frame_count, "resources": timeline.resources().len()}));

    let n_segments = o.segments.unwrap_or(threads).max(1);
    let segments = if n_segments > 1 {
        let max_len = (range.end - range.start).div_ceil(n_segments as u64).max(1);
        clip_segments(&timeline.segments(max_len), &range)
    } else {
        Vec::new()
    };
    let video = VideoJob { frames: range, segments, threads, encoder: encoder_config(&spec, &encoder_name, &timeline, threads) };

    if spec.output.audio.is_none() && !spec.audio.is_empty() {
        rep.info("warning", json!({"message": "the spec has audio tracks but no output.audio: rendering without sound"}));
    }
    let audio = match (&spec.output.audio, o.no_audio || spec.audio.is_empty()) {
        (Some(a), false) => {
            let (rate, ch) = (a.sample_rate, a.channels);
            let (spec_ref, base_ref) = (&spec, &base);
            Some(AudioJob {
                mix: Box::new(move || reelforge_audio::mix_spec(spec_ref, base_ref, rate, ch)),
                encoder: a.encoder.clone(),
                config: AudioEncoderConfig { sample_rate: rate, channels: ch, bitrate: a.bitrate, params: Default::default() },
            })
        }
        _ => None,
    };
    let job = OutputJob {
        path: out.to_path_buf(),
        container: spec.output.container,
        mux: MuxOptions { faststart: spec.output.faststart, metadata: spec.metadata.clone(), chapters: spec.output.chapters.iter().map(|c| Chapter { start: c.start, title: c.title.clone() }).collect() },
    };
    let factory = || EncoderRegistry::builtin().create(&encoder_name);
    let stats = reelforge_cli::render(&renderer, &factory, &video, audio, &job, &|e| rep.event(&e))?;
    rep.info(
        "done",
        json!({
            "frames": stats.frames,
            "seconds": round2(stats.seconds),
            "fps": round2(stats.frames as f64 / stats.seconds.max(1e-9)),
            "segments": stats.segments,
            "video_bytes": stats.video_bytes,
            "output": stats.output.map(|p| p.display().to_string()),
        }),
    );
    Ok(())
}

fn validate(rep: &Reporter, spec_path: &Path) -> Result<()> {
    let (spec, base) = load(spec_path)?;
    let tl = Timeline::build(spec, &base, &Registry::builtin())?;
    let (w, h) = tl.size();
    let fps = tl.fps();
    rep.info("valid", json!({"width": w, "height": h, "fps": format!("{}/{}", fps.num, fps.den), "frames": tl.frame_count()}));
    Ok(())
}

fn measure(spec_path: &Path) -> Result<()> {
    use std::io::{BufRead, Write};
    let (spec, base) = load(spec_path)?;
    let resolve = |f: &str| -> PathBuf { base.join(spec.assets.get(f).map_or(f, String::as_str)) };
    let db = reelforge_text::FontDb::load(&spec.fonts, &spec.font_fallback, &resolve)?;
    let mut out = std::io::BufWriter::new(std::io::stdout().lock());
    for (n, line) in std::io::stdin().lock().lines().enumerate() {
        let line = line.map_err(|e| Error::Internal(format!("stdin: {e}")))?;
        if line.trim().is_empty() {
            continue;
        }
        let bad = |m: String| Error::Unsupported(format!("measure input line {}: {m}", n + 1));
        let v: Value = serde_json::from_str(&line).map_err(|e| bad(e.to_string()))?;
        let text = v["text"].as_str().ok_or_else(|| bad("text must be a string".into()))?;
        let family = v["family"].as_str().ok_or_else(|| bad("family must be a string".into()))?;
        let weight = v["weight"].as_f64().ok_or_else(|| bad("weight must be a number".into()))? as f32;
        let size = v["size"].as_f64().filter(|s| *s > 0.0).ok_or_else(|| bad("size must be a positive number".into()))? as f32;
        let m = db.line_metrics(family, weight).ok_or_else(|| bad(format!("unknown family {family:?}")))?;
        let state = reelforge_text::TextState {
            runs: vec![reelforge_text::RunState {
                text: text.into(),
                family: family.into(),
                weight,
                style: reelforge_spec::builtin::FontStyle::Normal,
                axes: vec![],
                features: vec![],
                size_scale: 1.0,
                fill: reelforge_raster::PaintSample::Solid([0.0, 0.0, 0.0, 1.0]),
                opacity: 1.0,
            }],
            size: reelforge_text::SizeRule::Px(size),
            line_height: 1.0,
            tracking: 0.0,
            align: reelforge_spec::builtin::TextAlign::Start,
            vertical_align: reelforge_spec::builtin::VerticalAlign::Top,
            direction: reelforge_spec::builtin::Direction::Ltr,
            language: None,
            wrap_width: None,
            box_size: None,
            min_height: None,
            max_lines: None,
            ellipsis: None,
            stroke: None,
            shadows: vec![],
            background: None,
        };
        let w = if text.is_empty() { 0.0 } else { reelforge_text::measure(&db, &state)?.0.w };
        let k = size / f32::from(m.upm);
        let row = json!({"w": w, "asc": f32::from(m.asc) * k, "desc": -f32::from(m.desc) * k, "gap": f32::from(m.gap) * k});
        writeln!(out, "{row}").map_err(|e| Error::Internal(format!("stdout: {e}")))?;
    }
    out.flush().map_err(|e| Error::Internal(format!("stdout: {e}")))
}

fn probe(spec_path: &Path, frame: Option<u64>, n_segments: usize) -> Result<()> {
    let (spec, base) = load(spec_path)?;
    let tl = Timeline::build(spec, &base, &Registry::builtin())?;
    let (w, h) = tl.size();
    let fps = tl.fps();
    let n = tl.frame_count();
    let resources: Vec<Value> = tl
        .resources()
        .iter()
        .enumerate()
        .map(|(i, r)| match r {
            ResourceReq::Image { asset, .. } => json!({"id": i, "kind": "image", "asset": asset}),
            ResourceReq::Frame { path, .. } => json!({"id": i, "kind": "frame", "path": path}),
            ResourceReq::Video { asset } => json!({"id": i, "kind": "video", "asset": asset}),
            ResourceReq::Lut { asset } => json!({"id": i, "kind": "lut", "asset": asset}),
        })
        .collect();
    let max_len = n.div_ceil(n_segments.max(1) as u64).max(1);
    let segments: Vec<[u64; 2]> = tl.segments(max_len).iter().map(|r| [r.start, r.end]).collect();
    let mut out = json!({
        "width": w, "height": h,
        "fps": format!("{}/{}", fps.num, fps.den),
        "frames": n,
        "duration": fps.frame_time(n),
        "cut_points": tl.cut_points(),
        "segments": segments,
        "resources": resources,
        "audio_tracks": tl.spec().audio.len(),
    });
    if let Some(f) = frame {
        if f >= n {
            return Err(Error::Unsupported(format!("frame {f} of {n}")));
        }
        let dl = tl.draw_list(f)?;
        out["draw_list"] = json!({"frame": dl.frame, "t": dl.t, "ops": dl.ops.iter().map(op_json).collect::<Vec<_>>()});
    }
    println!("{}", serde_json::to_string_pretty(&out).unwrap_or_default());
    Ok(())
}

fn op_json(op: &DrawOp) -> Value {
    match op {
        DrawOp::Clear(c) => json!({"op": "clear", "color": c}),
        DrawOp::Image { plate, plate_to_device, opacity, blend, .. } => {
            json!({"op": "image", "plate": plate.0, "to_device": plate_to_device.0, "opacity": opacity, "blend": format!("{blend:?}")})
        }
        DrawOp::Text { state, content_to_device, opacity, blend } => {
            json!({"op": "text", "key": state.key(), "to_device": content_to_device.0, "opacity": opacity, "blend": format!("{blend:?}")})
        }
        DrawOp::Fill { content_to_device, opacity, blend, .. } => {
            json!({"op": "fill", "to_device": content_to_device.0, "opacity": opacity, "blend": format!("{blend:?}")})
        }
        DrawOp::BeginGroup(g) => json!({
            "op": "begin_group",
            "bounds": g.bounds.map(|b| format!("{b:?}")),
            "opacity": g.opacity,
            "blend": format!("{:?}", g.blend),
            "effects": g.effects.len(),
            "masks": g.masks.len(),
            "matte": g.is_matte.map(|m| format!("{m:?}")),
            "transition": g.transition.as_ref().map(|(_, p, d)| json!({"progress": p, "dir": format!("{d:?}")})),
            "adjustment": g.adjustment,
        }),
        DrawOp::EndGroup => json!({"op": "end_group"}),
    }
}

fn bench(rep: &Reporter, spec_path: &Path, sample: u64, threads: Option<usize>, encoder: &str, range: Option<String>) -> Result<()> {
    let (spec, base) = load(spec_path)?;
    let threads = threads_or_all(threads);
    let t = Instant::now();
    let (tl, renderer) = prepare(spec.clone(), &base, threads)?;
    let prepare_s = t.elapsed().as_secs_f64();
    let n = tl.frame_count();
    let (w, h) = tl.size();

    // One thread: draw list, then composite + I420, for frames spread evenly.
    let k = sample.clamp(1, n.max(1));
    let picks: Vec<u64> = (0..k).map(|i| i * n / k).collect();
    let mut scratch = renderer.scratch();
    let mut frame = Frame { index: 0, image: PlaneI420::new(w, h), color: spec.output.video.color };
    let (mut dl_ms, mut fr_ms) = (Vec::new(), Vec::new());
    for &i in &picks {
        let t = Instant::now();
        let _ = tl.draw_list(i)?;
        dl_ms.push(t.elapsed().as_secs_f64() * 1e3);
        let t = Instant::now();
        frame.index = i;
        renderer.render_frame(i, &mut scratch, &mut frame)?;
        fr_ms.push(t.elapsed().as_secs_f64() * 1e3);
    }

    // The full parallel render with the chosen encoder.
    let range = match range {
        Some(r) => parse_range(&r, n)?,
        None => 0..n,
    };
    let segments = clip_segments(&tl.segments((range.end - range.start).div_ceil(threads as u64).max(1)), &range);
    let video = VideoJob { frames: range, segments, threads, encoder: encoder_config(&spec, encoder, &tl, threads) };
    let tmp = std::env::temp_dir().join(format!("reelforge-bench-{}.mp4", std::process::id()));
    let job = OutputJob { path: tmp.clone(), container: spec.output.container, mux: MuxOptions { faststart: true, ..Default::default() } };
    let factory = || EncoderRegistry::builtin().create(encoder);
    let stats = reelforge_cli::render(&renderer, &factory, &video, None, &job, &|_| {})?;
    let _ = std::fs::remove_file(&tmp);

    rep.info(
        "bench",
        json!({
            "width": w, "height": h, "frames": n, "threads": threads, "encoder": encoder,
            "prepare_s": round2(prepare_s),
            "draw_list_ms": summary(&mut dl_ms),
            "render_frame_ms": summary(&mut fr_ms),
            "full_render": {
                "mode": format!("{:?}", stats.mode),
                "frames": stats.frames,
                "segments": stats.segments,
                "seconds": round2(stats.seconds),
                "fps": round2(stats.frames as f64 / stats.seconds.max(1e-9)),
                "video_bytes": stats.video_bytes,
            },
        }),
    );
    Ok(())
}

fn summary(ms: &mut [f64]) -> Value {
    if ms.is_empty() {
        return Value::Null;
    }
    ms.sort_by(f64::total_cmp);
    let mean = ms.iter().sum::<f64>() / ms.len() as f64;
    let q = |p: f64| ms[((ms.len() - 1) as f64 * p).round() as usize];
    json!({"mean": round3(mean), "p50": round3(q(0.5)), "p95": round3(q(0.95)), "max": round3(q(1.0))})
}

fn round2(x: f64) -> f64 {
    (x * 100.0).round() / 100.0
}

fn round3(x: f64) -> f64 {
    (x * 1000.0).round() / 1000.0
}
