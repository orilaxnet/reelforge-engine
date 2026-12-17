//! Mux a 60 s 1080x1920 reel: 1800 H.264 packets of ~42 KB (10 Mbit/s at 30 fps)
//! and 2813 AAC packets, faststart (the finish rewrite copies the media data once).

use criterion::{Criterion, criterion_group, criterion_main};
use reelforge_encode::{Codec, CodecConfig, Packet};
use reelforge_mux::{MuxOptions, Muxer, TrackInfo};
use reelforge_spec::{ColorTags, Container, Rational};

fn bench(c: &mut Criterion) {
    let video: Vec<Packet> = (0..1800i64)
        .map(|i| {
            let n = if i % 60 == 0 { 160_000 } else { 40_000 };
            Packet { data: vec![(i % 251) as u8; n], pts: i, dts: i, duration: 1, key: i % 60 == 0 }
        })
        .collect();
    let audio: Vec<Packet> = (0..2813i64).map(|i| Packet { data: vec![7; 380], pts: i * 1024 - 1024, dts: i * 1024 - 1024, duration: 1024, key: true }).collect();
    let avcc = vec![1, 0x64, 0, 0x28, 0xFF, 0xE1, 0, 4, 0x67, 0x64, 0, 0x28, 1, 0, 2, 0x68, 0xEE];
    let tracks = [
        TrackInfo::Video { config: CodecConfig { codec: Codec::H264, extradata: avcc }, width: 1080, height: 1920, fps: Rational { num: 30, den: 1 }, color: ColorTags::default() },
        TrackInfo::Audio { config: CodecConfig { codec: Codec::Aac, extradata: vec![0x11, 0x90] }, sample_rate: 48_000, channels: 2 },
    ];
    let path = std::env::temp_dir().join(format!("reelforge-mux-bench-{}.mp4", std::process::id()));
    let mut g = c.benchmark_group("mux");
    g.sample_size(10);
    g.bench_function("60s_1080x1920_10mbps_aac_faststart", |b| {
        b.iter(|| {
            let mut m = Muxer::create(&path, Container::Mp4, 2, MuxOptions { faststart: true, ..Default::default() }).unwrap();
            for p in &video {
                m.write(0, p).unwrap();
            }
            for p in &audio {
                m.write(1, p).unwrap();
            }
            m.finish(&tracks).unwrap();
        })
    });
    g.finish();
    let _ = std::fs::remove_file(&path);
}

criterion_group!(benches, bench);
criterion_main!(benches);
