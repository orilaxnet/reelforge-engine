//! Driver overhead at 1080x1920: a trivial frame source and the `null` encoder, so
//! the time is scheduling, frame recycling and the bounded channel.

use criterion::{Criterion, Throughput, criterion_group, criterion_main};
use reelforge_cli::{FrameSource, OutputJob, VideoJob, render};
use reelforge_encode::{EncoderConfig, EncoderRegistry, Frame};
use reelforge_mux::MuxOptions;
use reelforge_spec::{ColorTags, Container, Rational, Result};

struct Flat;

impl FrameSource for Flat {
    type Scratch = ();
    fn scratch(&self) {}
    fn render(&self, i: u64, _: &mut (), out: &mut Frame) -> Result<()> {
        out.image.y.data[0] = i as u8;
        Ok(())
    }
}

fn bench(c: &mut Criterion) {
    let frames = 240u64;
    let job = |segments: Vec<std::ops::Range<u64>>| VideoJob {
        frames: 0..frames,
        segments,
        threads: 4,
        encoder: EncoderConfig {
            width: 1080,
            height: 1920,
            fps: Rational { num: 30, den: 1 },
            bitrate: None,
            quality: None,
            keyint: 60,
            threads: 4,
            color: ColorTags::default(),
            params: Default::default(),
            out: None,
        },
    };
    let out = OutputJob { path: std::env::temp_dir().join("reelforge-driver-bench.mp4"), container: Container::Mp4, mux: MuxOptions::default() };
    let null = || EncoderRegistry::builtin().create("null");
    let mut g = c.benchmark_group("driver_1080x1920_null");
    g.sample_size(10);
    g.throughput(Throughput::Elements(frames));
    g.bench_function("frame_parallel_4t", |b| b.iter(|| render(&Flat, &null, &job(vec![]), None, &out, &|_| {}).unwrap()));
    let segs: Vec<_> = (0..4).map(|i| i * 60..(i + 1) * 60).collect();
    g.bench_function("segment_parallel_4t", |b| b.iter(|| render(&Flat, &null, &job(segs.clone()), None, &out, &|_| {}).unwrap()));
    g.finish();
}

criterion_group!(benches, bench);
criterion_main!(benches);
