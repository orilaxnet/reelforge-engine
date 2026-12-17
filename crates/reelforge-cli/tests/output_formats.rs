//! Output formats end to end through the `reelforge` binary: PNG/JPEG sequences, pixel
//! formats and codecs checked with ffprobe. `RF_BIN` runs another binary (used to see
//! these tests fail on the build before the feature). Skipped without ffmpeg.

use serde_json::{Value, json};
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

fn bin() -> String {
    std::env::var("RF_BIN").unwrap_or_else(|_| env!("CARGO_BIN_EXE_reelforge").to_string())
}

fn have_ffmpeg() -> bool {
    Command::new("ffprobe").arg("-version").output().is_ok_and(|o| o.status.success())
}

fn dir(name: &str) -> PathBuf {
    let d = Path::new(env!("CARGO_TARGET_TMPDIR")).join("output_formats").join(name);
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).unwrap();
    d
}

/// 64x48, 6 frames at 30 fps: a red 32x24 box centred on `background`.
fn spec(d: &Path, background: [f64; 4], output: Value) -> PathBuf {
    let s = json!({
        "schema_version": "0.1",
        "canvas": {"w": 64, "h": 48, "fps": 30, "background": background},
        "output": output,
        "root": {"duration": 0.2, "layers": [{"type": "solid", "color": [1, 0, 0, 1], "size": [32, 24]}]},
    });
    let p = d.join("spec.json");
    std::fs::write(&p, s.to_string()).unwrap();
    p
}

fn render(spec: &Path, out: &Path, extra: &[&str]) -> Output {
    Command::new(bin()).arg("render").arg(spec).arg("-o").arg(out).args(extra).output().unwrap()
}

fn ok(o: &Output) {
    assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
}

fn probe(path: &Path) -> Value {
    let o = Command::new("ffprobe")
        .args(["-v", "error", "-select_streams", "v:0", "-show_entries", "stream=codec_name,pix_fmt,width,height", "-of", "json"])
        .arg(path)
        .output()
        .unwrap();
    assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
    serde_json::from_slice::<Value>(&o.stdout).unwrap()["streams"][0].clone()
}

fn files(d: &Path) -> Vec<PathBuf> {
    let mut v: Vec<PathBuf> = std::fs::read_dir(d).unwrap().map(|e| e.unwrap().path()).collect();
    v.sort();
    v
}

#[test]
fn png_sequence_keeps_alpha_and_rerenders_byte_equal() {
    let d = dir("png");
    let sp = spec(&d, [0.0, 0.0, 0.0, 0.0], json!({"container": "png-sequence", "video": {"encoder": "image"}}));
    ok(&render(&sp, &d.join("a/f_%05d.png"), &["--threads", "2"]));
    ok(&render(&sp, &d.join("b/f_%05d.png"), &["--threads", "3"]));
    let a = files(&d.join("a"));
    assert_eq!(a.len(), 6);
    assert!(a[0].ends_with("f_00000.png") && a[5].ends_with("f_00005.png"));
    for (x, y) in a.iter().zip(files(&d.join("b"))) {
        assert_eq!(std::fs::read(x).unwrap(), std::fs::read(&y).unwrap(), "{}", x.display());
    }
    let im = image::open(&a[0]).unwrap().to_rgba8();
    assert_eq!(im.dimensions(), (64, 48));
    assert_eq!(im.get_pixel(1, 1).0[3], 0, "outside the box stays transparent");
    assert_eq!(im.get_pixel(32, 24).0, [255, 0, 0, 255]);
}

#[test]
fn png_sequence_over_an_opaque_background_is_opaque() {
    let d = dir("png_opaque");
    let sp = spec(&d, [0.0, 0.0, 1.0, 1.0], json!({"container": "png-sequence", "video": {"encoder": "image"}}));
    ok(&render(&sp, &d.join("f%d.png"), &["--range", "2..4"]));
    let names: Vec<String> = files(&d).iter().map(|p| p.file_name().unwrap().to_string_lossy().into()).collect();
    assert_eq!(names, ["f2.png", "f3.png", "spec.json"], "frames are numbered by absolute index");
    assert_eq!(image::open(d.join("f2.png")).unwrap().to_rgba8().get_pixel(1, 1).0, [0, 0, 255, 255]);
}

#[test]
fn jpeg_sequence_decodes() {
    let d = dir("jpeg");
    let sp = spec(&d, [0.0, 0.0, 0.0, 1.0], json!({"container": "jpeg-sequence", "video": {"encoder": "image", "quality": 95}}));
    ok(&render(&sp, &d.join("j_%03d.jpg"), &[]));
    let im = image::open(d.join("j_005.jpg")).unwrap().to_rgb8();
    let c = im.get_pixel(32, 24).0;
    assert!(c[0] > 240 && c[1] < 15 && c[2] < 15, "{c:?}");
}

#[test]
fn sequence_needs_a_pattern_and_the_image_encoder() {
    let d = dir("refuse_seq");
    let sp = spec(&d, [0.0, 0.0, 0.0, 1.0], json!({"container": "png-sequence", "video": {"encoder": "image"}}));
    let o = render(&sp, &d.join("one.png"), &[]);
    assert!(!o.status.success() && String::from_utf8_lossy(&o.stderr).contains("printf pattern"));
    // The default encoder cannot write a sequence: refused when the spec loads.
    let bad = spec(&d, [0.0, 0.0, 0.0, 1.0], json!({"container": "png-sequence"}));
    let o = render(&bad, &d.join("f%d.png"), &[]);
    assert!(!o.status.success() && String::from_utf8_lossy(&o.stderr).contains("/output/video/encoder"), "{}", String::from_utf8_lossy(&o.stderr));
}

#[test]
fn validate_refuses_what_render_cannot_write() {
    let d = dir("refuse");
    for (output, pointer) in [
        (json!({"container": "webm"}), "/output/video/encoder"),
        (json!({"container": "webm", "video": {"encoder": "ffmpeg"}}), "/output/video/codec"),
        (json!({"container": "mkv"}), "/output/video/encoder"),
        (json!({"video": {"pixel_format": "yuv444p"}}), "/output/video/pixel_format"),
        (json!({"video": {"encoder": "ffmpeg", "pixel_format": "yuva444p10le", "codec": "libx264"}, "container": "mov"}), "/output/video/codec"),
        (json!({"video": {"encoder": "ffmpeg", "pixel_format": "yuva444p10le", "codec": "prores_ks"}}), "/output/container"),
        (json!({"video": {"codec": "libx265"}}), "/output/video/codec"),
        (json!({"video": {"encoder": "image"}}), "/output/container"),
        (json!({"container": "png-sequence", "video": {"encoder": "image"}, "audio": {"encoder": "ffmpeg-aac"}}), "/output/audio"),
    ] {
        let sp = spec(&d, [0.0, 0.0, 0.0, 1.0], output.clone());
        let o = Command::new(bin()).arg("validate").arg(&sp).output().unwrap();
        let err = String::from_utf8_lossy(&o.stderr);
        assert!(!o.status.success() && err.contains(pointer), "{output}: {err}");
    }
}

#[test]
fn pixel_formats_and_codecs_reach_ffmpeg() {
    if !have_ffmpeg() {
        return;
    }
    let d = dir("pix");
    let cases = [
        (json!({"encoder": "ffmpeg", "pixel_format": "yuv444p", "quality": 18}), "mp4", "h264", "yuv444p"),
        (json!({"encoder": "ffmpeg", "pixel_format": "yuv420p10le", "crf": 18, "preset": "ultrafast"}), "mp4", "h264", "yuv420p10le"),
        (json!({"encoder": "ffmpeg", "pixel_format": "yuv444p10le", "codec": "prores_ks", "params": {"profile": "4444"}}), "mov", "prores", "yuv444p12le"),
        (json!({"encoder": "ffmpeg", "pixel_format": "yuva444p10le", "codec": "prores_ks", "params": {"profile": "4444"}}), "mov", "prores", "yuva444p12le"),
        (json!({"encoder": "ffmpeg"}), "mp4", "h264", "yuv420p"),
        (json!({"encoder": "ffmpeg", "codec": "libvpx-vp9", "quality": 30, "params": {"preset": "x"}}), "webm", "vp9", "yuv420p"),
    ];
    for (i, (video, container, codec, pix)) in cases.iter().enumerate() {
        let mut video = video.clone();
        if *container == "webm" {
            video.as_object_mut().unwrap().remove("preset");
            video["params"] = json!({});
        }
        let sp = spec(&d, [0.0, 0.0, 0.0, if pix.starts_with("yuva") { 0.0 } else { 1.0 }], json!({"container": container, "video": video}));
        let out = d.join(format!("c{i}.{container}"));
        ok(&render(&sp, &out, &[]));
        let s = probe(&out);
        assert_eq!((s["codec_name"].as_str().unwrap(), s["pix_fmt"].as_str().unwrap()), (*codec, *pix), "case {i}");
        assert_eq!(s["width"], 64);
    }
}

#[test]
fn prores_alpha_carries_real_alpha() {
    if !have_ffmpeg() {
        return;
    }
    let d = dir("alpha");
    let video = json!({"encoder": "ffmpeg", "pixel_format": "yuva444p10le", "codec": "prores_ks", "params": {"profile": "4444"}});
    let sp = spec(&d, [0.0, 0.0, 0.0, 0.0], json!({"container": "mov", "video": video}));
    let out = d.join("a.mov");
    ok(&render(&sp, &out, &[]));
    let o = Command::new("ffmpeg")
        .args(["-v", "error", "-i"])
        .arg(&out)
        .args(["-frames:v", "1", "-vf", "scale=in_color_matrix=bt709:in_range=tv", "-pix_fmt", "rgba", "-f", "rawvideo", "-"])
        .output()
        .unwrap();
    let px = |x: usize, y: usize| &o.stdout[(y * 64 + x) * 4..(y * 64 + x) * 4 + 4];
    assert_eq!(px(1, 1)[3], 0);
    assert_eq!(px(32, 24)[3], 255);
    assert!(px(32, 24)[0] > 240 && px(32, 24)[1] < 15, "{:?}", px(32, 24));
}
