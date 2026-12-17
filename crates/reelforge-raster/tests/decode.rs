//! Decoding fixtures: formats, EXIF orientation, alpha, ICC.

use reelforge_raster::{DecodeOptions, RgbaPremul, decode_image, decode_image_bytes};
use std::path::PathBuf;

fn fixture(name: &str) -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures").join(name)
}

fn px(img: &RgbaPremul, x: u32, y: u32) -> [u8; 4] {
    img.row(y)[x as usize * 4..x as usize * 4 + 4].try_into().unwrap()
}

fn near(a: [u8; 4], b: [u8; 4], tol: u8) -> bool {
    a.iter().zip(&b).all(|(x, y)| x.abs_diff(*y) <= tol)
}

/// orient-1: 6x4, red top-left, green top-right, blue bottom-left, grey elsewhere.
fn check_upright(img: &RgbaPremul, tol: u8) {
    assert_eq!((img.w, img.h), (6, 4));
    assert!(near(px(img, 0, 0), [255, 0, 0, 255], tol), "{:?}", px(img, 0, 0));
    assert!(near(px(img, 5, 0), [0, 255, 0, 255], tol), "{:?}", px(img, 5, 0));
    assert!(near(px(img, 0, 3), [0, 0, 255, 255], tol), "{:?}", px(img, 0, 3));
    assert!(near(px(img, 3, 2), [128, 128, 128, 255], tol));
}

#[test]
fn png_and_webp_decode() {
    let o = DecodeOptions::default();
    check_upright(&decode_image(&fixture("orient-1.png"), &o).unwrap(), 0);
    check_upright(&decode_image(&fixture("orient-1.webp"), &o).unwrap(), 0);
}

#[test]
fn jpeg_exif_orientation_is_applied_or_not() {
    let path = fixture("orient-6.jpg");
    check_upright(&decode_image(&path, &DecodeOptions::default()).unwrap(), 12);
    let raw = decode_image(&path, &DecodeOptions { exif: false, ..Default::default() }).unwrap();
    assert_eq!((raw.w, raw.h), (4, 6));
}

#[test]
fn alpha_is_premultiplied() {
    let img = decode_image(&fixture("alpha.png"), &DecodeOptions::default()).unwrap();
    assert_eq!(px(&img, 0, 0), [128, 64, 0, 128]);
    assert_eq!(px(&img, 1, 0), [0, 0, 0, 0]);
}

#[test]
fn display_p3_profile_is_converted_to_srgb() {
    let icc = moxcms::ColorProfile::new_display_p3().encode().unwrap();
    let mut png = Vec::new();
    {
        use image::ImageEncoder;
        let mut enc = image::codecs::png::PngEncoder::new(&mut png);
        enc.set_icc_profile(icc).unwrap();
        let data: Vec<u8> = [200u8, 100, 50].repeat(4);
        enc.write_image(&data, 2, 2, image::ExtendedColorType::Rgb8).unwrap();
    }
    let srgb = decode_image_bytes(&png, &DecodeOptions::default(), "p3").unwrap();
    let raw = decode_image_bytes(&png, &DecodeOptions { to_srgb: false, ..Default::default() }, "p3").unwrap();
    assert_eq!(px(&raw, 0, 0), [200, 100, 50, 255]);
    // P3 is wider: the same code values are more saturated in sRGB.
    let p = px(&srgb, 1, 1);
    assert!(p[0] > 205 && p[1] < 98 && p[2] < 48 && p[3] == 255, "{p:?}");
}
