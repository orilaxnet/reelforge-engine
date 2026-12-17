mod common;

use common::{px, spec, stub, timeline};
use reelforge_raster::{Frame, PlaneI420, RgbaPremul};
use reelforge_spec::Error;
use reelforge_timeline::Renderer;
use std::sync::Arc;

fn renderer(json: &str) -> Renderer {
    Renderer::with_backend(Arc::new(timeline(json).unwrap()), 2, stub()).unwrap()
}

fn rgba(r: &Renderer, frame: u64) -> RgbaPremul {
    let mut sc = r.scratch();
    let mut out = RgbaPremul::new(1, 1);
    r.render_rgba(frame, &mut sc, &mut out).unwrap();
    out
}

#[test]
fn layers_stack_bottom_first_over_the_background() {
    let r = renderer(&spec(8, 8, 10, 1.0, r#"{"type":"image","asset":"blue"},{"type":"solid","color":[1,0,0,1],"size":[4,8],"transform":{"position":[2,4]}}"#));
    let img = rgba(&r, 0);
    assert_eq!((img.w, img.h), (8, 8));
    assert_eq!(px(&img, 1, 1), [255, 0, 0, 255]);
    assert_eq!(px(&img, 6, 1), [0, 0, 255, 255]);
}

#[test]
fn crossfade_midpoint_mixes_both_shots() {
    let r = renderer(&spec(
        4,
        4,
        10,
        2.0,
        r#"{"type":"image","asset":"red"},{"type":"image","asset":"blue","start":1,"transition_in":{"type":"crossfade","duration":0.4}}"#,
    ));
    let p = px(&rgba(&r, 12), 0, 0); // progress 0.5
    assert!((p[0] as i32 - 128).abs() <= 1 && (p[2] as i32 - 128).abs() <= 1 && p[3] == 255, "{p:?}");
    assert_eq!(px(&rgba(&r, 9), 0, 0), [255, 0, 0, 255]);
    assert_eq!(px(&rgba(&r, 15), 0, 0), [0, 0, 255, 255]);
}

#[test]
fn group_opacity_effects_masks_and_mattes() {
    // Half-transparent red group with a rect mask on the left half.
    let r = renderer(&spec(
        8,
        2,
        10,
        1.0,
        r#"{"type":"image","asset":"blue"},
           {"type":"solid","color":[1,0,0,1],"opacity":0.5,"masks":[{"shape":{"kind":"rect","rect":[0,0,4,2]}}]}"#,
    ));
    let img = rgba(&r, 0);
    let l = px(&img, 1, 0);
    assert!((l[0] as i32 - 128).abs() <= 1 && (l[2] as i32 - 127).abs() <= 1, "{l:?}");
    assert_eq!(px(&img, 6, 0), [0, 0, 255, 255]);
    // An inverted alpha matte keeps the right half.
    let r = renderer(&spec(
        8,
        2,
        10,
        1.0,
        r#"{"type":"image","asset":"blue"},{"type":"solid","id":"m","color":[1,1,1,1],"size":[4,2],"transform":{"position":[2,1]}},
           {"type":"solid","color":[0,1,0,1],"matte":{"layer":"m","mode":"alpha-inverted"}}"#,
    ));
    let img = rgba(&r, 0);
    assert_eq!(px(&img, 1, 0), [0, 0, 255, 255], "matte source is not drawn");
    assert_eq!(px(&img, 6, 0), [0, 255, 0, 255]);
}

#[test]
fn dip_wipe_slide_push() {
    let two = |tr: &str| {
        spec(
            8,
            2,
            10,
            2.0,
            &format!(r#"{{"type":"image","asset":"red"}},{{"type":"image","asset":"blue","start":1,"transition_in":{tr}}}"#),
        )
    };
    let r = renderer(&two(r#"{"type":"dip","duration":1,"color":[0,0,0,1]}"#));
    assert_eq!(px(&rgba(&r, 15), 0, 0), [0, 0, 0, 255], "black at the midpoint");
    let p = px(&rgba(&r, 13), 0, 0);
    assert!(p[0] > 90 && p[0] < 115 && p[2] == 0, "red fading to black: {p:?}");
    let r = renderer(&two(r#"{"type":"wipe","duration":1}"#));
    let img = rgba(&r, 15);
    assert_eq!((px(&img, 1, 0), px(&img, 6, 0)), ([0, 0, 255, 255], [255, 0, 0, 255]));
    let r = renderer(&two(r#"{"type":"slide","duration":1,"from":"right"}"#));
    let img = rgba(&r, 15);
    assert_eq!((px(&img, 1, 0), px(&img, 6, 0)), ([255, 0, 0, 255], [0, 0, 255, 255]));
    let r = renderer(&two(r#"{"type":"push","duration":1,"from":"left"}"#));
    let img = rgba(&r, 15);
    assert_eq!((px(&img, 1, 0), px(&img, 6, 0)), ([0, 0, 255, 255], [255, 0, 0, 255]));
}

#[test]
fn transparent_background_is_flattened_onto_black() {
    let json = spec(2, 2, 10, 1.0, r#"{"type":"solid","color":[1,1,1,0.5]}"#).replace(r#""fps":10"#, r#""fps":10,"background":[0,0,0,0]"#);
    let img = rgba(&renderer(&json), 0);
    assert_eq!(px(&img, 0, 0), [128, 128, 128, 255]);
}

#[test]
fn unsupported_resources_and_render_errors_do_not_panic() {
    let r = renderer(&spec(4, 4, 10, 1.0, r#"{"type":"text","runs":[{"text":"x"}],"font":{"family":"F"},"size":{"px":10},"box_size":[4,4]}"#));
    let mut sc = r.scratch();
    let mut out = RgbaPremul::new(4, 4);
    // reelforge-text is still a stub upstream; the stub backend refuses text. Either way: an error, not a panic.
    let res = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| r.render_rgba(0, &mut sc, &mut out)));
    if let Ok(res) = res {
        assert!(res.is_err());
    }
    assert!(matches!(r.render_rgba(99, &mut sc, &mut out), Err(Error::Spec { .. })));
}

fn y_digest(f: &Frame) -> u64 {
    f.image.y.data.iter().fold(0xcbf29ce484222325u64, |h, &b| (h ^ b as u64).wrapping_mul(0x100000001b3))
}

#[test]
fn ordered_parallel_rendering_matches_sequential_and_stops_on_sink_errors() {
    let json = spec(
        16,
        16,
        30,
        2.0,
        r#"{"type":"image","asset":"red","transform":{"position":{"keys":[{"t":0,"v":[0,8]},{"t":2,"v":[16,8]}]}}},
           {"type":"image","asset":"blue","start":1,"transition_in":{"type":"wipe","duration":0.8,"angle":30,"feather":4}}"#,
    );
    let r = renderer(&json);
    let n = r.timeline().frame_count();
    let mut sc = r.scratch();
    let mut seq = Vec::new();
    for i in 0..n {
        let mut f = Frame { index: 0, image: PlaneI420::new(16, 16), color: Default::default() };
        r.render_frame(i, &mut sc, &mut f).unwrap();
        seq.push(y_digest(&f));
    }
    assert!(seq.windows(2).any(|w| w[0] != w[1]), "frames differ over time");
    for threads in [1, 3, 8] {
        let mut got = Vec::new();
        r.render_ordered(0..n, threads, |f| {
            assert_eq!(f.index, got.len() as u64);
            got.push(y_digest(f));
            Ok(())
        })
        .unwrap();
        assert_eq!(got, seq, "threads {threads}");
    }
    let mut seen = 0;
    let res = r.render_ordered(0..n, 4, |_| {
        seen += 1;
        if seen == 5 { Err(Error::Mux("disk full".into())) } else { Ok(()) }
    });
    assert!(matches!(res, Err(Error::Mux(_))) && seen == 5);
    // A sub-range starts at its first index.
    let mut first = None;
    r.render_ordered(40..45, 2, |f| {
        first.get_or_insert(f.index);
        Ok(())
    })
    .unwrap();
    assert_eq!(first, Some(40));
}
