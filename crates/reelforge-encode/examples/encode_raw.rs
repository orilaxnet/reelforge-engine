//! Encoder-only timing on real frames, without the compositor:
//! `ffmpeg -i in.mp4 -frames:v N -f rawvideo -pix_fmt yuv420p in.yuv`, then
//! `cargo run --release -p reelforge-encode --example encode_raw -- in.yuv W H ENCODER [BITRATE] [THREADS] [k=v...]`.
//! Prints one JSON line: frames, encode seconds, fps, output bytes.

use reelforge_encode::{EncoderConfig, EncoderRegistry, Frame, PlaneI420};
use reelforge_spec::{ColorTags, Rational};
use std::io::Read;
use std::time::Instant;

fn main() {
    let a: Vec<String> = std::env::args().collect();
    if a.len() < 5 {
        eprintln!("usage: encode_raw IN.yuv W H ENCODER [BITRATE] [THREADS] [k=v...]");
        std::process::exit(2);
    }
    let (w, h): (u32, u32) = (a[2].parse().expect("W"), a[3].parse().expect("H"));
    let bitrate = a.get(5).map(|b| b.parse().expect("BITRATE"));
    let threads = a.get(6).map_or(1, |t| t.parse().expect("THREADS"));
    let params = a.iter().skip(7).filter_map(|kv| kv.split_once('=')).map(|(k, v)| (k.into(), v.into())).collect();
    let out = std::env::temp_dir().join("encode_raw.out");
    let cfg = EncoderConfig {
        width: w,
        height: h,
        fps: Rational { num: 30, den: 1 },
        bitrate,
        quality: None,
        keyint: 120,
        threads,
        color: ColorTags::default(),
        params,
        out: Some(out),
    };
    let mut enc = EncoderRegistry::builtin().create(&a[4]).expect("encoder");
    enc.init(&cfg).expect("init");
    let mut file = std::io::BufReader::new(std::fs::File::open(&a[1]).expect("input"));
    let (cw, ch) = (w.div_ceil(2) as usize, h.div_ceil(2) as usize);
    let mut raw = vec![0u8; (w * h) as usize + 2 * cw * ch];
    let (mut packets, mut bytes, mut n, mut busy) = (Vec::new(), 0usize, 0u64, 0f64);
    while file.read_exact(&mut raw).is_ok() {
        let mut im = PlaneI420::new(w, h);
        let (y, uv) = raw.split_at((w * h) as usize);
        let (u, v) = uv.split_at(cw * ch);
        for (plane, src, pw) in [(&mut im.y, y, w as usize), (&mut im.u, u, cw), (&mut im.v, v, cw)] {
            for (r, row) in src.chunks_exact(pw).enumerate() {
                plane.row_mut(r as u32).copy_from_slice(row);
            }
        }
        let f = Frame { index: n, image: im, color: ColorTags::default() };
        let t = Instant::now();
        enc.push(&f, &mut packets).expect("push");
        busy += t.elapsed().as_secs_f64();
        bytes += packets.drain(..).map(|p| p.data.len()).sum::<usize>();
        n += 1;
    }
    let t = Instant::now();
    enc.finish(&mut packets).expect("finish");
    busy += t.elapsed().as_secs_f64();
    bytes += packets.iter().map(|p| p.data.len()).sum::<usize>();
    println!("{{\"encoder\":\"{}\",\"frames\":{n},\"encode_s\":{busy:.3},\"fps\":{:.2},\"bytes\":{bytes}}}", a[4], n as f64 / busy);
}
