//! The render driver behind the `reelforge` binary (INTERFACES.md, threading model):
//! frames from a [`FrameSource`] are encoded either segment-parallel (one encoder per
//! contiguous frame range, segments concatenated in order) or frame-parallel (batches
//! rendered in parallel, one encoder fed through a bounded channel), while the audio
//! mixdown and its encode run on their own thread. Then everything is muxed.
//!
//! Memory is bounded independently of duration: frame-parallel holds at most
//! `4 * threads + 1` frames; segment-parallel at most `threads` segments' packets.
//! Output is deterministic: the frame index alone determines pixels, and segment
//! boundaries come from the caller.

#![deny(unsafe_code)]
#![warn(missing_docs)]

use reelforge_audio::Pcm;
use reelforge_encode::{AudioEncoderConfig, EncodedStream, Encoder, EncoderConfig, Frame, Input, Packet, PlaneI420, RgbaPremul, Segment};
use reelforge_mux::{MuxOptions, Muxer, TrackInfo};
use reelforge_spec::{ColorTags, Container, Error, Rational, Result};
use std::collections::BTreeMap;
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Condvar, Mutex, mpsc};
use std::time::Instant;

pub mod report;

/// Something that renders frame `i` into an I420 frame. Implemented by the
/// timeline's `Renderer`; tests use synthetic sources.
pub trait FrameSource: Sync {
    /// Per-worker state.
    type Scratch: Send;
    /// A fresh per-worker state.
    fn scratch(&self) -> Self::Scratch;
    /// Render frame `frame` into `out` (whose `index` and `color` are already set).
    fn render(&self, frame: u64, scratch: &mut Self::Scratch, out: &mut Frame) -> Result<()>;
    /// Render frame `frame` as premultiplied RGBA, for encoders that take [`Input::Rgba`];
    /// `keep_alpha` leaves a transparent canvas transparent.
    fn render_rgba(&self, frame: u64, _scratch: &mut Self::Scratch, _out: &mut RgbaPremul, _keep_alpha: bool) -> Result<()> {
        Err(Error::Unsupported(format!("frame {frame}: this source renders I420 only")))
    }
}

impl FrameSource for reelforge_timeline::Renderer {
    type Scratch = reelforge_timeline::Scratch;
    fn scratch(&self) -> Self::Scratch {
        reelforge_timeline::Renderer::scratch(self)
    }
    fn render(&self, frame: u64, scratch: &mut Self::Scratch, out: &mut Frame) -> Result<()> {
        self.render_frame(frame, scratch, out)
    }
    fn render_rgba(&self, frame: u64, scratch: &mut Self::Scratch, out: &mut RgbaPremul, keep_alpha: bool) -> Result<()> {
        self.render_rgba_with(frame, scratch, out, keep_alpha)
    }
}

/// Makes encoder instances (one per segment, or one for frame-parallel).
pub type EncoderFactory<'a> = dyn Fn() -> Result<Box<dyn Encoder>> + Sync + 'a;

/// The video half of a render.
#[derive(Clone, Debug)]
pub struct VideoJob {
    /// Frames to render, absolute indices. The output starts at `frames.start`.
    pub frames: Range<u64>,
    /// Segment ranges for segment-parallel encoding, ascending and contiguous over
    /// `frames`. Fewer than two, or an encoder that is not segmentable, means
    /// frame-parallel.
    pub segments: Vec<Range<u64>>,
    /// Worker threads.
    pub threads: usize,
    /// Encoder settings; `threads` and `out` are set by the driver.
    pub encoder: EncoderConfig,
}

/// The audio half of a render.
pub struct AudioJob<'a> {
    /// Produces the whole program's mix (from time 0); the driver cuts it to the
    /// rendered frame range. Runs in parallel with the video.
    pub mix: Box<dyn FnOnce() -> Result<Pcm> + Send + 'a>,
    /// Registered audio encoder (`ffmpeg-aac`).
    pub encoder: String,
    /// Encoder settings; `sample_rate`/`channels` must match the mix.
    pub config: AudioEncoderConfig,
}

/// Where the result goes.
#[derive(Clone, Debug)]
pub struct OutputJob {
    /// Output file.
    pub path: PathBuf,
    /// Container for the built-in muxer.
    pub container: Container,
    /// Muxer options (faststart, metadata, chapters).
    pub mux: MuxOptions,
}

/// How frames were scheduled.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mode {
    /// One encoder per segment, `threads` segments at a time.
    SegmentParallel,
    /// Frames rendered in parallel batches, one encoder.
    FrameParallel,
}

/// What [`render`] reports as it goes. Sent from worker threads.
#[derive(Clone, Debug)]
pub enum Event {
    /// Work starts.
    Start {
        /// Scheduling chosen.
        mode: Mode,
        /// Frames to render.
        frames: u64,
        /// Segment count (1 for frame-parallel).
        segments: usize,
    },
    /// Frames encoded so far.
    Progress {
        /// Frames done.
        done: u64,
        /// Frames in total.
        total: u64,
    },
    /// The audio track is mixed and encoded.
    Audio {
        /// Seconds of audio.
        seconds: f64,
        /// Wall time it took, seconds.
        took: f64,
    },
    /// Muxing (or the ffmpeg remux) starts.
    Mux,
}

/// What a finished render did.
#[derive(Clone, Debug)]
pub struct Stats {
    /// Scheduling used.
    pub mode: Mode,
    /// Frames rendered and encoded.
    pub frames: u64,
    /// Segments encoded (1 for frame-parallel).
    pub segments: usize,
    /// Wall time, seconds.
    pub seconds: f64,
    /// The file written, if any (`null` encoders write none).
    pub output: Option<PathBuf>,
    /// Bytes of encoded video.
    pub video_bytes: u64,
}

/// Render, encode and mux. See the module docs for the threading model.
pub fn render<S: FrameSource>(
    src: &S,
    factory: &EncoderFactory,
    video: &VideoJob,
    audio: Option<AudioJob>,
    out: &OutputJob,
    on: &(dyn Fn(Event) + Sync),
) -> Result<Stats> {
    let t0 = Instant::now();
    let range = video.frames.clone();
    let range_start = range.start;
    if range.is_empty() {
        return Err(Error::Unsupported(format!("empty frame range {range:?}")));
    }
    let threads = video.threads.max(1);
    let probe = factory()?;
    let input = probe.input(&video.encoder);
    // RGBA encoders run frame-parallel (one encoder, frames in order).
    let segmentable = probe.caps().segmentable && input == Input::I420;
    drop(probe);
    let segments = checked_segments(&video.segments, &range)?;
    let mode = if segmentable && segments.len() > 1 { Mode::SegmentParallel } else { Mode::FrameParallel };
    let fps = video.encoder.fps;
    let total = range.end - range.start;
    on(Event::Start { mode, frames: total, segments: if mode == Mode::SegmentParallel { segments.len() } else { 1 } });

    let has_audio = audio.is_some();
    // A self-muxing encoder writes here; with audio, ffmpeg remuxes it into `out`.
    let self_muxed = if has_audio { sibling(&out.path, ".video.mp4") } else { out.path.clone() };
    let mut sink = VideoSink { mux: None, out, tracks: 1 + has_audio as usize, rebase: range.start as i64, bytes: 0 };

    let (video_result, audio_result) = std::thread::scope(|s| {
        let audio_thread = audio.map(|a| s.spawn(move || encode_audio(a, fps, &range, on)));
        let v = match mode {
            Mode::SegmentParallel => segment_parallel(src, factory, video, &segments, threads, &mut sink, on),
            Mode::FrameParallel => frame_parallel(src, factory, video, threads, &self_muxed, &mut sink, on),
        };
        let a = audio_thread.map(|h| h.join().unwrap_or_else(|_| Err(Error::Internal("audio thread panicked".into()))));
        (v, a)
    });
    let stream = video_result?;
    let audio = audio_result.transpose()?;

    on(Event::Mux);
    let output = match stream {
        EncodedStream::Packets(config) => {
            let (w, h) = (video.encoder.width, video.encoder.height);
            let mut tracks = vec![TrackInfo::Video { config, width: w, height: h, fps, color: video.encoder.color }];
            if let Some(a) = &audio {
                let mux = sink.muxer()?;
                for p in &a.packets {
                    mux.write(1, p)?;
                }
                tracks.push(TrackInfo::Audio { config: a.config.clone(), sample_rate: a.pcm.sample_rate, channels: a.pcm.channels });
            }
            let mux = sink.mux.take().ok_or_else(|| Error::Encode { backend: "driver".into(), msg: "encoder returned no packets".into() })?;
            mux.finish(&tracks)?;
            Some(out.path.clone())
        }
        EncodedStream::SelfMuxed(path) => {
            if let Some(a) = &audio {
                let wav = sibling(&out.path, ".audio.wav");
                a.pcm.write_wav(&wav)?;
                let r = reelforge_mux::remux_with_audio_opts(&path, &wav, &out.path, a.bitrate);
                let _ = std::fs::remove_file(&wav);
                if path != out.path {
                    let _ = std::fs::remove_file(&path);
                }
                r?;
            } else if path != out.path {
                std::fs::rename(&path, &out.path).map_err(|e| Error::io(&out.path, e))?;
            }
            sink.bytes = std::fs::metadata(&out.path).map(|m| m.len()).unwrap_or(0);
            Some(out.path.clone())
        }
        EncodedStream::Frames { pattern, .. } => {
            if audio.is_some() {
                return Err(Error::Unsupported("image sequences carry no audio".into()));
            }
            sink.bytes = sequence_bytes(&pattern, range_start, total);
            Some(pattern)
        }
        EncodedStream::Discarded => None,
    };
    let segs = if mode == Mode::SegmentParallel { segments.len() } else { 1 };
    Ok(Stats { mode, frames: total, segments: segs, seconds: t0.elapsed().as_secs_f64(), output, video_bytes: sink.bytes })
}

/// `path` with `suffix` appended to its file name.
fn sibling(path: &Path, suffix: &str) -> PathBuf {
    let mut n = path.file_name().map(|n| n.to_os_string()).unwrap_or_default();
    n.push(suffix);
    path.with_file_name(n)
}

/// Segments must tile `range` exactly, in order.
fn checked_segments(segs: &[Range<u64>], range: &Range<u64>) -> Result<Vec<Range<u64>>> {
    if segs.len() < 2 {
        return Ok(vec![range.clone()]);
    }
    let mut at = range.start;
    for s in segs {
        if s.start != at || s.end <= s.start {
            return Err(Error::Internal(format!("segments must tile {range:?} in order; got {s:?} at {at}")));
        }
        at = s.end;
    }
    if at != range.end {
        return Err(Error::Internal(format!("segments end at {at}, range at {}", range.end)));
    }
    Ok(segs.to_vec())
}

/// Clip `segments` (covering the whole program) to `range`, dropping empty ones.
pub fn clip_segments(segments: &[Range<u64>], range: &Range<u64>) -> Vec<Range<u64>> {
    segments.iter().map(|s| s.start.max(range.start)..s.end.min(range.end)).filter(|s| !s.is_empty()).collect()
}

/// Split `range` into `n` near-equal segments (for sources without cut points).
pub fn even_segments(range: &Range<u64>, n: usize) -> Vec<Range<u64>> {
    let len = range.end - range.start;
    let n = (n.max(1) as u64).min(len.max(1));
    (0..n).map(|i| range.start + len * i / n..range.start + len * (i + 1) / n).collect()
}

struct VideoSink<'a> {
    mux: Option<Muxer>,
    out: &'a OutputJob,
    tracks: usize,
    rebase: i64,
    bytes: u64,
}

impl VideoSink<'_> {
    fn muxer(&mut self) -> Result<&mut Muxer> {
        if self.mux.is_none() {
            self.mux = Some(Muxer::create(&self.out.path, self.out.container, self.tracks, self.out.mux.clone())?);
        }
        self.mux.as_mut().ok_or_else(|| Error::Internal("muxer".into()))
    }
    /// Write video packets, rebased so the range starts at pts 0.
    fn write(&mut self, packets: &mut Vec<Packet>) -> Result<()> {
        if packets.is_empty() {
            return Ok(());
        }
        let rebase = self.rebase;
        let mux = self.muxer()?;
        let mut bytes = 0;
        for mut p in packets.drain(..) {
            p.pts -= rebase;
            p.dts -= rebase;
            bytes += p.data.len() as u64;
            mux.write(0, &p)?;
        }
        self.bytes += bytes;
        Ok(())
    }
}

fn blank_frame(cfg: &EncoderConfig, index: u64, color: ColorTags) -> Frame {
    Frame { index, image: PlaneI420::new(cfg.width, cfg.height), color }
}

/// One rendered picture on its way to the encoder.
enum Item {
    Yuv(Frame),
    Rgba(u64, RgbaPremul),
}

/// Total bytes of the numbered files of a sequence written by an `image` encoder.
fn sequence_bytes(pattern: &Path, start: u64, count: u64) -> u64 {
    let p = pattern.to_string_lossy();
    (start..start + count)
        .filter_map(|i| reelforge_encode::expand_pattern(&p, i))
        .filter_map(|f| std::fs::metadata(f).ok())
        .map(|m| m.len())
        .sum()
}

/// Batches of `2 * threads` frames render in parallel on a rayon pool; frames go in
/// index order through a bounded channel to this thread, which encodes and muxes.
fn frame_parallel<S: FrameSource>(
    src: &S,
    factory: &EncoderFactory,
    video: &VideoJob,
    threads: usize,
    self_muxed: &Path,
    sink: &mut VideoSink,
    on: &(dyn Fn(Event) + Sync),
) -> Result<EncodedStream> {
    use rayon::prelude::*;
    let mut cfg = video.encoder.clone();
    cfg.threads = threads;
    cfg.out = Some(self_muxed.to_path_buf());
    let mut enc = factory()?;
    let input = enc.input(&cfg);
    enc.init(&cfg)?;
    let pool = rayon::ThreadPoolBuilder::new().num_threads(threads).build().map_err(|e| Error::Internal(e.to_string()))?;
    let batch = 2 * threads as u64;
    let (tx, rx) = mpsc::sync_channel::<Result<Item>>(2 * threads);
    let spare: Mutex<Vec<Item>> = Mutex::new(Vec::new());
    let scratches: Mutex<Vec<S::Scratch>> = Mutex::new(Vec::new());
    let range = video.frames.clone();
    let color = cfg.color;

    std::thread::scope(|s| {
        let cfg_ref = &cfg;
        let spare = &spare;
        s.spawn(move || {
            let mut i = range.start;
            while i < range.end {
                let hi = (i + batch).min(range.end);
                let frames: Vec<Result<Item>> = pool.install(|| {
                    (i..hi)
                        .into_par_iter()
                        .map(|k| {
                            let mut sc = lock(&scratches).pop().unwrap_or_else(|| src.scratch());
                            let r = match input {
                                Input::I420 => {
                                    let mut f = match lock(spare).pop() {
                                        Some(Item::Yuv(f)) => f,
                                        _ => blank_frame(cfg_ref, k, color),
                                    };
                                    f.index = k;
                                    f.color = color;
                                    src.render(k, &mut sc, &mut f).map(|_| Item::Yuv(f))
                                }
                                Input::Rgba { keep_alpha } => {
                                    let mut img = match lock(spare).pop() {
                                        Some(Item::Rgba(_, img)) => img,
                                        _ => RgbaPremul::new(cfg_ref.width, cfg_ref.height),
                                    };
                                    src.render_rgba(k, &mut sc, &mut img, keep_alpha).map(|_| Item::Rgba(k, img))
                                }
                            };
                            lock(&scratches).push(sc);
                            r
                        })
                        .collect()
                });
                for f in frames {
                    let failed = f.is_err();
                    if tx.send(f).is_err() || failed {
                        return;
                    }
                }
                i = hi;
            }
        });

        let total = video.frames.end - video.frames.start;
        let mut packets = Vec::new();
        let mut done = 0;
        for f in rx {
            let f = f?;
            match &f {
                Item::Yuv(fr) => enc.push(fr, &mut packets)?,
                Item::Rgba(i, img) => enc.push_rgba(*i, img, &mut packets)?,
            }
            sink.write(&mut packets)?;
            lock(spare).push(f);
            done += 1;
            on(Event::Progress { done, total });
        }
        if done != total {
            return Err(Error::Internal(format!("rendered {done} of {total} frames")));
        }
        let stream = enc.finish(&mut packets)?;
        sink.write(&mut packets)?;
        Ok(stream)
    })
}

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|p| p.into_inner())
}

struct Queue {
    next_take: usize,
    next_write: usize,
    done: BTreeMap<usize, Result<Segment>>,
    failed: bool,
}

/// K workers each take the next segment (at most K ahead of the writer), render
/// it in order with their own scratch and encoder (1 internal thread), and hand the
/// `Segment` back; this thread writes segments to the muxer in order.
fn segment_parallel<S: FrameSource>(
    src: &S,
    factory: &EncoderFactory,
    video: &VideoJob,
    segments: &[Range<u64>],
    threads: usize,
    sink: &mut VideoSink,
    on: &(dyn Fn(Event) + Sync),
) -> Result<EncodedStream> {
    let k = threads.min(segments.len());
    let q = Mutex::new(Queue { next_take: 0, next_write: 0, done: BTreeMap::new(), failed: false });
    let cv = Condvar::new();
    let progress = AtomicU64::new(0);
    let total = video.frames.end - video.frames.start;
    let mut cfg = video.encoder.clone();
    cfg.threads = 1;
    cfg.out = None;

    std::thread::scope(|s| {
        for _ in 0..k {
            s.spawn(|| {
                let mut scratch = src.scratch();
                let mut frame = blank_frame(&cfg, 0, cfg.color);
                loop {
                    let i = {
                        let mut g = lock(&q);
                        while !g.failed && g.next_take < segments.len() && g.next_take >= g.next_write + k {
                            g = cv.wait(g).unwrap_or_else(|p| p.into_inner());
                        }
                        if g.failed || g.next_take >= segments.len() {
                            return;
                        }
                        g.next_take += 1;
                        g.next_take - 1
                    };
                    let r = encode_segment(src, factory, &cfg, segments[i].clone(), &mut scratch, &mut frame, &progress, total, on);
                    let mut g = lock(&q);
                    if r.is_err() {
                        g.failed = true;
                    }
                    g.done.insert(i, r);
                    cv.notify_all();
                }
            });
        }

        let mut first: Option<reelforge_encode::CodecConfig> = None;
        let mut stream = None;
        for i in 0..segments.len() {
            let seg = {
                let mut g = lock(&q);
                loop {
                    if let Some(r) = g.done.remove(&i) {
                        g.next_write = i + 1;
                        if r.is_err() {
                            g.failed = true;
                        }
                        cv.notify_all();
                        break r;
                    }
                    g = cv.wait(g).unwrap_or_else(|p| p.into_inner());
                }
            };
            let fail = |e: Error| {
                lock(&q).failed = true;
                cv.notify_all();
                e
            };
            let mut seg = seg.map_err(fail)?;
            match &seg.stream {
                EncodedStream::Packets(c) => {
                    reelforge_mux::check_segment(first.as_ref(), c, &seg).map_err(fail)?;
                    first.get_or_insert_with(|| c.clone());
                    sink.write(&mut seg.packets).map_err(fail)?;
                }
                EncodedStream::Discarded => {}
                EncodedStream::Frames { pattern, .. } => {
                    return Err(fail(Error::Unsupported(format!("segment-parallel encoder wrote frames {}", pattern.display()))));
                }
                EncodedStream::SelfMuxed(p) => {
                    return Err(fail(Error::Unsupported(format!("segment-parallel encoder wrote its own file {}", p.display()))));
                }
            }
            stream = Some(seg.stream);
        }
        stream.ok_or_else(|| Error::Internal("no segments".into()))
    })
}

#[allow(clippy::too_many_arguments)]
fn encode_segment<S: FrameSource>(
    src: &S,
    factory: &EncoderFactory,
    cfg: &EncoderConfig,
    frames: Range<u64>,
    scratch: &mut S::Scratch,
    frame: &mut Frame,
    progress: &AtomicU64,
    total: u64,
    on: &(dyn Fn(Event) + Sync),
) -> Result<Segment> {
    let mut enc = factory()?;
    enc.init(cfg)?;
    let mut packets = Vec::new();
    for i in frames.clone() {
        frame.index = i;
        src.render(i, scratch, frame)?;
        enc.push(frame, &mut packets)?;
        let done = progress.fetch_add(1, Ordering::Relaxed) + 1;
        on(Event::Progress { done, total });
    }
    let stream = enc.finish(&mut packets)?;
    Ok(Segment { frames, packets, stream })
}

struct EncodedAudio {
    pcm: Pcm,
    config: reelforge_encode::CodecConfig,
    packets: Vec<Packet>,
    bitrate: Option<u32>,
}

fn encode_audio(job: AudioJob, fps: Rational, range: &Range<u64>, on: &(dyn Fn(Event) + Sync)) -> Result<EncodedAudio> {
    let t = Instant::now();
    let full = (job.mix)()?;
    let rate = full.sample_rate as f64;
    let ch = full.channels as usize;
    let a = (fps.frame_time(range.start) * rate).round() as usize;
    let b = (fps.frame_time(range.end) * rate).round() as usize;
    let mut samples = full.samples.get(a * ch..(b * ch).min(full.samples.len())).unwrap_or(&[]).to_vec();
    samples.resize((b - a) * ch, 0.0);
    let pcm = Pcm { sample_rate: full.sample_rate, channels: full.channels, samples };
    if job.config.sample_rate != pcm.sample_rate || job.config.channels != pcm.channels {
        return Err(Error::Internal("audio encoder config does not match the mix".into()));
    }
    let mut enc = reelforge_audio::audio_encoder(&job.encoder)?;
    enc.init(&job.config)?;
    let mut packets = Vec::new();
    for c in pcm.samples.chunks(1 << 16) {
        enc.push(c, &mut packets)?;
    }
    let config = match enc.finish(&mut packets)? {
        EncodedStream::Packets(c) => c,
        other => return Err(Error::Encode { backend: job.encoder, msg: format!("returned {other:?}; the driver needs packets") }),
    };
    on(Event::Audio { seconds: pcm.duration(), took: t.elapsed().as_secs_f64() });
    Ok(EncodedAudio { pcm, config, packets, bitrate: job.config.bitrate })
}

/// Parse `A..B` (frames, end exclusive; either side may be omitted) against
/// `0..frame_count`.
pub fn parse_range(s: &str, frame_count: u64) -> Result<Range<u64>> {
    let bad = || Error::Unsupported(format!("frame range {s:?}: expected A..B within 0..{frame_count}"));
    let (a, b) = s.split_once("..").ok_or_else(bad)?;
    let a: u64 = if a.trim().is_empty() { 0 } else { a.trim().parse().map_err(|_| bad())? };
    let b: u64 = if b.trim().is_empty() { frame_count } else { b.trim().parse().map_err(|_| bad())? };
    if a >= b || b > frame_count {
        return Err(bad());
    }
    Ok(a..b)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ranges() {
        assert_eq!(parse_range("10..20", 100).unwrap(), 10..20);
        assert_eq!(parse_range("..20", 100).unwrap(), 0..20);
        assert_eq!(parse_range("90..", 100).unwrap(), 90..100);
        for bad in ["20..10", "0..101", "x..2", "5", "5..5"] {
            assert!(parse_range(bad, 100).is_err(), "{bad}");
        }
    }

    #[test]
    fn segment_helpers() {
        assert_eq!(even_segments(&(0..10), 3), vec![0..3, 3..6, 6..10]);
        assert_eq!(even_segments(&(5..7), 8), vec![5..6, 6..7]);
        assert_eq!(clip_segments(&[0..10, 10..30, 30..40], &(15..35)), vec![15..30, 30..35]);
        assert!(checked_segments(&[0..5, 6..10], &(0..10)).is_err());
        assert!(checked_segments(&[0..5, 5..9], &(0..10)).is_err());
        assert_eq!(checked_segments(&[], &(3..9)).unwrap(), vec![3..9]);
    }
}
