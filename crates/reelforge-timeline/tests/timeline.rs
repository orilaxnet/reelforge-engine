mod common;

use common::{spec, timeline};
use reelforge_raster::Affine;
use reelforge_spec::Error;
use reelforge_timeline::{DrawOp, Registry, ResourceReq, TransitionDir};

fn close(a: f64, b: f64) -> bool {
    (a - b).abs() < 1e-4
}

fn affine_close(m: &Affine, want: [f64; 6]) -> bool {
    m.0.iter().zip(want).all(|(a, b)| close(*a, b))
}

#[test]
fn ken_burns_scales_about_the_centre_and_sizes_the_plate_for_the_largest_scale() {
    let tl = timeline(&spec(
        100,
        200,
        10,
        2.0,
        r#"{"type":"image","asset":"red","transform":{"scale":{"keys":[{"t":0,"v":[1,1]},{"t":2,"v":[1.08,1.08]}]}}}"#,
    ))
    .unwrap();
    assert_eq!(tl.frame_count(), 20);
    let dl = tl.draw_list(10).unwrap();
    assert!(matches!(dl.ops[0], DrawOp::Clear(_)));
    assert!(format!("{dl:?}").contains("Image"));
    let DrawOp::Image { plate_to_device, plate, opacity, .. } = &dl.ops[1] else { panic!("image op") };
    assert_eq!(plate.0, 0);
    assert_eq!(*opacity, 1.0);
    // scale 1.04 about (50, 100)
    assert!(affine_close(plate_to_device, [1.04, 0.0, 0.0, 1.04, 50.0 - 52.0, 100.0 - 104.0]), "{plate_to_device:?}");
    let ResourceReq::Image { plate: req, .. } = &tl.resources()[0] else { panic!() };
    assert!((req.max_device_scale - 1.076).abs() < 1e-3, "{}", req.max_device_scale);
    assert_eq!(req.content, (100.0, 200.0));
}

#[test]
fn equal_requests_share_one_resource() {
    let tl = timeline(&spec(10, 10, 10, 1.0, r#"{"type":"image","asset":"red"},{"type":"image","asset":"red"},{"type":"image","asset":"blue"}"#)).unwrap();
    assert_eq!(tl.resources().len(), 2);
}

#[test]
fn crossfade_groups_the_incoming_layer_with_eased_progress() {
    let tl = timeline(&spec(
        10,
        10,
        10,
        2.0,
        r#"{"type":"image","asset":"red","out_point":1.5},
           {"type":"image","asset":"blue","start":1,"transition_in":{"type":"crossfade","duration":0.5,"ease":"in-cubic"}}"#,
    ))
    .unwrap();
    let ops = tl.draw_list(12).unwrap().ops; // t = 1.2: progress 0.4 -> 0.064
    let DrawOp::BeginGroup(g) = &ops[2] else { panic!("group") };
    let (_, p, dir) = g.transition.as_ref().unwrap();
    assert!((p - 0.064).abs() < 1e-4 && *dir == TransitionDir::In);
    assert!(matches!(ops[3], DrawOp::Image { .. }) && matches!(ops[4], DrawOp::EndGroup));
    // After the transition the layer is drawn directly; the first one has ended.
    let ops = tl.draw_list(16).unwrap().ops;
    assert_eq!(ops.len(), 2);
}

#[test]
fn opacity_folds_into_a_single_op_and_zero_opacity_is_skipped() {
    let tl = timeline(&spec(
        10,
        10,
        10,
        1.0,
        r#"{"type":"solid","color":[1,0,0,1],"opacity":0.5,"blend":"multiply"},{"type":"solid","color":[1,0,0,1],"opacity":0}"#,
    ))
    .unwrap();
    let ops = tl.draw_list(0).unwrap().ops;
    assert_eq!(ops.len(), 2);
    let DrawOp::Fill { opacity, blend, .. } = &ops[1] else { panic!() };
    assert_eq!((*opacity, *blend), (0.5, reelforge_spec::BlendMode::Multiply));
}

#[test]
fn nested_composition_with_speed_loop_and_remap() {
    let json = r#"{"schema_version":"0.1","canvas":{"w":100,"h":100,"fps":4},"assets":{},
      "compositions":{"scene":{"duration":1,"layers":[
        {"type":"solid","color":[1,1,1,1],"size":[10,10],"transform":{"anchor":[0,0],"position":{"keys":[{"t":0,"v":[0,0]},{"t":1,"v":[100,0]}]}}}]}},
      "root":{"duration":3,"layers":[
        {"type":"composition","composition":"scene","start":0.5,"speed":2,"loop":true,"in_point":0.5},
        {"type":"composition","composition":"scene","time_remap":{"keys":[{"t":0,"v":1},{"t":2,"v":0}]}}]}}"#;
    let tl = timeline(json).unwrap();
    let fill_x = |frame| {
        tl.draw_list(frame)
            .unwrap()
            .ops
            .iter()
            .filter_map(|o| if let DrawOp::Fill { content_to_device, .. } = o { Some(content_to_device.0[4]) } else { None })
            .collect::<Vec<_>>()
    };
    // t = 0.75: first layer local (0.25 * 2) = 0.5 -> x 50; second remap(0.75) = 0.625 -> x 62.5
    assert_eq!(fill_x(3), vec![50.0, 62.5]);
    // t = 1.25: first local 1.5 mod 1 = 0.5 -> 50 (looped); second remap = 0.375
    assert_eq!(fill_x(5), vec![50.0, 37.5]);
    // Not looping, a composition layer ends with its intrinsic duration.
    let tl2 = timeline(&json.replace(r#","loop":true"#, "")).unwrap();
    let n = tl2.draw_list(5).unwrap().ops.len(); // t = 1.25 > 0.5 + 1/2
    assert_eq!(n, 2);
}

#[test]
fn parenting_composes_transforms() {
    let tl = timeline(&spec(
        100,
        100,
        10,
        1.0,
        r#"{"type":"null","id":"p","transform":{"position":[10,20],"scale":[2,2],"rotation":90}},
           {"type":"solid","color":[1,1,1,1],"size":[10,10],"parent":"p","transform":{"position":[5,0]}}"#,
    ))
    .unwrap();
    let ops = tl.draw_list(0).unwrap().ops;
    let DrawOp::Fill { content_to_device: m, .. } = &ops[1] else { panic!() };
    // child centre (5,5) -> parent space (5,0) -> scale 2 -> (10,0) -> rotate 90 cw -> (0,10) -> + (10,20)
    let (x, y) = m.apply(5.0, 5.0);
    assert!(close(x, 10.0) && close(y, 30.0), "({x}, {y})");
}

#[test]
fn mattes_emit_a_matte_group_before_the_user_and_hide_the_source() {
    let tl = timeline(&spec(
        10,
        10,
        10,
        1.0,
        r#"{"type":"solid","id":"m","color":[1,1,1,1],"size":[5,10]},
           {"type":"solid","color":[1,0,0,1],"matte":{"layer":"m","mode":"alpha"}}"#,
    ))
    .unwrap();
    let ops = tl.draw_list(0).unwrap().ops;
    let kinds: Vec<&str> = ops
        .iter()
        .map(|o| match o {
            DrawOp::Clear(_) => "clear",
            DrawOp::BeginGroup(g) if g.is_matte.is_some() => "matte",
            DrawOp::BeginGroup(_) => "group",
            DrawOp::EndGroup => "end",
            DrawOp::Fill { .. } => "fill",
            _ => "other",
        })
        .collect();
    assert_eq!(kinds, ["clear", "matte", "fill", "end", "group", "fill", "end"]);
}

#[test]
fn cut_points_and_segments() {
    let json = r#"{"schema_version":"0.1","canvas":{"w":10,"h":10,"fps":10},
          "output":{"video":{"keyframe_interval":0.5}},
          "compositions":{"s":{"duration":1,"layers":[]}},
          "root":{"duration":3,"layers":[
            {"type":"solid","color":[0,0,0,1]},
            {"type":"composition","composition":"s"},
            {"type":"composition","composition":"s","start":1},
            {"type":"composition","composition":"s","start":2},
            {"type":"solid","color":[1,1,1,1],"in_point":1.5,"out_point":2.5}]}}"#.to_string();
    let tl = timeline(&json).unwrap();
    // 1.5..2.5 overlaps the cut at 2.0; only 1.0 is clean.
    assert_eq!(tl.cut_points(), vec![10]);
    assert_eq!(tl.segments(0), vec![0..10, 10..30]);
    assert_eq!(tl.segments(12), vec![0..10, 10..20, 20..30]);
    assert_eq!(tl.segments(3), vec![0..3, 3..6, 6..9, 9..10, 10..13, 13..16, 16..19, 19..22, 22..25, 25..28, 28..30]);
    let tl = timeline(&json.replace(r#",
            {"type":"solid","color":[1,1,1,1],"in_point":1.5,"out_point":2.5}"#, "")).unwrap();
    assert_eq!(tl.cut_points(), vec![10, 20]);
}

fn err_of(json: &str) -> Error {
    match timeline(json) {
        Err(e) => e,
        Ok(_) => panic!("accepted"),
    }
}

#[test]
fn errors_name_the_offending_place() {
    let e = err_of(&spec(10, 10, 10, 1.0, r#"{"type":"teapot"}"#));
    assert!(matches!(&e, Error::Unsupported(m) if m.starts_with("/root/layers/0/type")), "{e}");
    let e = err_of(&spec(10, 10, 10, 1.0, r#"{"type":"solid","color":[1,0]}"#));
    assert!(matches!(&e, Error::Spec { path, .. } if path == "/root/layers/0/color"), "{e}");
    let e = err_of(&spec(10, 10, 10, 1.0, r#"{"type":"solid","colour":[1,0,0,1]}"#));
    assert!(matches!(&e, Error::Spec { path, .. } if path.starts_with("/root/layers/0")), "{e}");
    let e = err_of(&spec(10, 10, 10, 1.0, r#"{"type":"image","asset":"nope"}"#));
    assert!(matches!(&e, Error::Spec { path, .. } if path == "/root/layers/0"), "{e}");
    let e = err_of(&spec(10, 10, 10, 1.0, r#"{"type":"solid","color":[1,0,0,1],"effects":[{"type":"blur","radius":"x"}]}"#));
    assert!(matches!(&e, Error::Spec { path, .. } if path == "/root/layers/0/effects/0/radius"), "{e}");
    let e = err_of(&spec(10, 10, 10, 1.0, r#"{"type":"solid","color":[1,0,0,1],"transition_in":{"type":"slide","duration":1,"from":"up"}}"#));
    assert!(matches!(&e, Error::Spec { path, .. } if path == "/root/layers/0/transition_in/from"), "{e}");
    let e = err_of(&spec(10, 10, 10, 1.0, r#"{"type":"composition","composition":"ghost"}"#));
    assert!(matches!(&e, Error::Spec { path, .. } if path == "/root/layers/0"), "{e}");
    let cyc = r#"{"schema_version":"0.1","canvas":{"w":8,"h":8,"fps":10},
      "compositions":{"a":{"duration":1,"layers":[{"type":"composition","composition":"b"}]},
                      "b":{"duration":1,"layers":[{"type":"composition","composition":"a"}]}},
      "root":{"duration":1,"layers":[{"type":"composition","composition":"a"}]}}"#;
    let e = err_of(cyc);
    assert!(matches!(&e, Error::Spec { msg, .. } if msg.contains("cycle")), "{e}");
}

#[test]
fn draw_list_past_the_end_is_an_error_not_a_panic() {
    let tl = timeline(&spec(10, 10, 10, 1.0, "")).unwrap();
    assert!(tl.draw_list(10).is_err());
}

#[test]
fn registry_schema_lists_every_builtin_type() {
    let s = Registry::builtin().schema();
    let text = s.to_string();
    for name in ["image", "solid", "shape", "gradient", "text", "composition", "null", "adjustment", "blur", "color-matrix", "drop-shadow", "crossfade", "dip", "wipe", "slide", "push", "zoom"] {
        assert!(text.contains(&format!(r#""const":"{name}""#)), "{name} missing");
    }
    assert!(s["$defs"]["Layer"]["allOf"].is_array());
    assert!(s["$defs"]["ImageParams"].is_null(), "params are inlined as branches");
}

#[test]
fn photo_reel_example_builds() {
    let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("examples");
    let text = std::fs::read_to_string(dir.join("photo-reel.json")).unwrap();
    let spec = reelforge_spec::Spec::from_json(&text).unwrap();
    let tl = reelforge_timeline::Timeline::build(spec, &dir, &Registry::builtin()).unwrap();
    assert_eq!(tl.frame_count(), 300);
    assert_eq!(tl.cut_points(), vec![120, 240]);
    // Two shots in scene 1; in scene 2 one photo as a cover backdrop and a contained
    // foreground (two plates of one asset); the close card has none.
    assert_eq!(tl.resources().len(), 4);
    for r in tl.resources() {
        let ResourceReq::Image { plate, .. } = r else { panic!() };
        assert!(plate.max_device_scale >= 1.0 && plate.max_device_scale <= 1.081, "{}", plate.max_device_scale);
    }
}

#[test]
fn shape_stroke_emits_fill_then_stroke_outline_with_animated_trim() {
    let layer = r#"{"type":"shape","shape":{"kind":"path","d":"M0 0 L80 0"},"fill":{"solid":[0,0,1,1]},
      "stroke":{"width":4,"paint":{"solid":[1,0,0,1]},"cap":"round","dash":[6,3],"dash_offset":2,
        "trim_end":{"keys":[{"t":0,"v":0},{"t":1,"v":1}]}}}"#;
    let tl = timeline(&spec(100, 100, 4, 2.0, layer)).unwrap();
    let ops = tl.draw_list(2).unwrap().ops; // t = 0.5
    assert_eq!(ops.len(), 3, "clear, fill, stroke");
    let DrawOp::Fill { shape: reelforge_raster::ShapeSample::Stroke { stroke, .. }, .. } = &ops[2] else { panic!("stroke op") };
    assert_eq!(stroke.trim, Some((0.0, 0.5)));
    assert_eq!((stroke.dash.clone(), stroke.dash_offset, stroke.cap), (vec![6.0, 3.0], 2.0, reelforge_spec::builtin::LineCap::Round));
}
