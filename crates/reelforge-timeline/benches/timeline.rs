//! Draw-list generation for a 1080x1920 photo reel (no text: reelforge-text is
//! measured in its own crate), and building the timeline (which scans every frame).

use criterion::{criterion_group, criterion_main, Criterion};
use reelforge_spec::Spec;
use reelforge_timeline::{Registry, Timeline};
use std::hint::black_box;
use std::path::Path;

/// 24 scenes x 2.5 s, two Ken Burns shots each crossfading, a colour matrix, a scrim.
fn reel() -> String {
    let mut comps = Vec::new();
    let mut root = Vec::new();
    for s in 0..24 {
        comps.push(format!(
            r#""s{s}":{{"duration":2.5,"layers":[
              {{"type":"image","asset":"p{a}","out_point":1.42,
                "transform":{{"scale":{{"keys":[{{"t":0,"v":[1,1]}},{{"t":1.42,"v":[1.08,1.08]}}]}}}},
                "effects":[{{"type":"color-matrix","ops":[{{"contrast":1.06}},{{"saturate":1.1}}]}}]}},
              {{"type":"image","asset":"p{b}","start":1.08,
                "transform":{{"scale":{{"keys":[{{"t":0,"v":[1.08,1.08]}},{{"t":1.42,"v":[1,1]}}]}}}},
                "transition_in":{{"type":"crossfade","duration":0.34}}}},
              {{"type":"gradient","gradient":{{"kind":"linear","from":[0,1100],"to":[0,1920],
                "stops":[{{"at":0,"color":[0,0,0,0]}},{{"at":1,"color":[0,0,0,0.7]}}]}}}},
              {{"type":"solid","color":[0.86,0.13,0.15,1],"size":[72,8],
                "opacity":{{"keys":[{{"t":0,"v":0,"ease":"out-cubic"}},{{"t":0.35,"v":1}},{{"t":2.15,"v":1,"ease":"in-cubic"}},{{"t":2.5,"v":0}}]}}}}]}}"#,
            a = 2 * s,
            b = 2 * s + 1
        ));
        root.push(format!(r#"{{"type":"composition","composition":"s{s}","start":{}}}"#, s as f64 * 2.5));
    }
    let assets: Vec<String> = (0..48).map(|i| format!(r#""p{i}":"p{i}.jpg""#)).collect();
    format!(
        r#"{{"schema_version":"0.1","canvas":{{"w":1080,"h":1920,"fps":30}},"assets":{{{}}},
            "compositions":{{{}}},"root":{{"duration":60,"layers":[{}]}}}}"#,
        assets.join(","),
        comps.join(","),
        root.join(",")
    )
}

fn bench(c: &mut Criterion) {
    let json = reel();
    let reg = Registry::builtin();
    let build = || Timeline::build(Spec::from_json(&json).unwrap(), Path::new("."), &reg).unwrap();
    let tl = build();
    assert_eq!(tl.frame_count(), 1800);
    c.bench_function("parse + build 60 s reel (1800-frame scan)", |b| b.iter(build));
    // Frame 35 (t 1.17): inside a crossfade (a group); frame 10: one shot.
    c.bench_function("draw_list crossfade frame 1080x1920", |b| b.iter(|| tl.draw_list(black_box(35)).unwrap()));
    c.bench_function("draw_list plain frame 1080x1920", |b| b.iter(|| tl.draw_list(black_box(10)).unwrap()));
    c.bench_function("segments(120) 1800 frames", |b| b.iter(|| tl.segments(black_box(120))));
}

criterion_group!(benches, bench);
criterion_main!(benches);
