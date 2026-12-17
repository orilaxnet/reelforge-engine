//! Audio hot paths over a 60 s program at 48 kHz stereo: resampling 44.1 -> 48 kHz,
//! and a mixdown of music + voice with fades, a gain and look-ahead ducking.

use criterion::{Criterion, criterion_group, criterion_main};
use reelforge_audio::{DecodeOptions, MixOptions, Pcm, mix};
use reelforge_spec::{Anim, AudioClip, AudioTrack, Duck};
use std::collections::BTreeMap;

fn tone(rate: u32, secs: f32, hz: f32) -> Pcm {
    let n = (rate as f32 * secs) as usize;
    Pcm { sample_rate: rate, channels: 2, samples: (0..n * 2).map(|i| ((i / 2) as f32 * hz * std::f32::consts::TAU / rate as f32).sin() * 0.3).collect() }
}

fn bench(c: &mut Criterion) {
    let mut g = c.benchmark_group("audio");
    g.sample_size(10);
    let src = tone(44_100, 60.0, 440.0);
    g.bench_function("resample_60s_stereo_44k1_to_48k", |b| b.iter(|| src.resample(48_000).unwrap()));

    let dir = std::env::temp_dir().join(format!("reelforge-mix-bench-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    tone(48_000, 60.0, 220.0).write_wav(&dir.join("music.wav")).unwrap();
    tone(48_000, 50.0, 330.0).write_wav(&dir.join("voice.wav")).unwrap();
    let assets: BTreeMap<String, String> = [("music", "music.wav"), ("voice", "voice.wav")].map(|(k, v)| (k.to_string(), v.to_string())).into();
    let clip = |asset: &str, start: f64| AudioClip { asset: asset.into(), start, trim_in: 0.0, trim_out: None, gain_db: Anim::Static(-3.0), fade_in: 0.5, fade_out: 1.0 };
    let tracks = vec![
        AudioTrack { id: Some("vo".into()), gain_db: Anim::Static(0.0), clips: vec![clip("voice", 5.0)], duck: None },
        AudioTrack {
            id: None,
            gain_db: Anim::Static(-2.0),
            clips: vec![clip("music", 0.0)],
            duck: Some(Duck { under: "vo".into(), amount_db: 12.0, attack: 0.08, release: 0.3 }),
        },
    ];
    let opts = MixOptions { decode: DecodeOptions { ffmpeg: false, ..Default::default() }, clamp: true };
    g.bench_function("mix_60s_music_voice_duck_48k_stereo", |b| b.iter(|| mix(&tracks, &assets, &dir, 60.0, 48_000, 2, &opts).unwrap()));
    g.finish();
    let _ = std::fs::remove_dir_all(&dir);
}

criterion_group!(benches, bench);
criterion_main!(benches);
