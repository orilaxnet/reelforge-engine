//! Image decoding: JPEG (zune-jpeg), PNG, WebP through the `image` crate, EXIF
//! orientation, ICC -> sRGB through moxcms, then premultiplication.
//!
//! AVIF and HEIC are detected and refused with `Error::Unsupported`: no permissively
//! licensed pure-Rust AV1 still-image decoder is wired in yet (dav1d is C).

use crate::RgbaPremul;
use image::{DynamicImage, ImageDecoder, ImageReader, Limits};
use moxcms::{ColorProfile, DataColorSpace, Layout, TransformOptions};
use reelforge_spec::{Error, Result};
use std::io::Cursor;
use std::path::Path;

/// Largest accepted side, and the decoder's allocation cap.
const MAX_SIDE: u32 = 32_768;
const MAX_ALLOC: u64 = 2 << 30;

pub(crate) fn decode_image(path: &Path, opts: &crate::DecodeOptions) -> Result<RgbaPremul> {
    let bytes = std::fs::read(path).map_err(|source| Error::Io { path: path.to_path_buf(), source })?;
    decode_bytes(&bytes, opts, &path.display().to_string())
}

/// `what` names the source in errors.
pub(crate) fn decode_bytes(bytes: &[u8], opts: &crate::DecodeOptions, what: &str) -> Result<RgbaPremul> {
    let err = |msg: String| Error::Decode { what: what.to_string(), msg };
    if let Some(brand) = heif_brand(bytes) {
        return Err(Error::Unsupported(format!("{what}: {brand} images (no permissive pure-Rust decoder built in)")));
    }
    let mut reader = ImageReader::new(Cursor::new(bytes)).with_guessed_format().map_err(|e| err(e.to_string()))?;
    let mut limits = Limits::default();
    limits.max_image_width = Some(MAX_SIDE);
    limits.max_image_height = Some(MAX_SIDE);
    limits.max_alloc = Some(MAX_ALLOC);
    reader.limits(limits);
    if reader.format().is_none() {
        return Err(err("unknown image format".into()));
    }
    let mut dec = reader.into_decoder().map_err(|e| err(e.to_string()))?;
    // Metadata problems never fail a decode: browsers show the pixels regardless.
    let orientation = if opts.exif { dec.orientation().ok() } else { None };
    let icc = if opts.to_srgb { dec.icc_profile().ok().flatten() } else { None };
    let mut img = DynamicImage::from_decoder(dec).map_err(|e| err(e.to_string()))?;
    if let Some(o) = orientation {
        img.apply_orientation(o);
    }
    let mut out = to_rgba_premul_with_icc(&img, icc.as_deref());
    out.data.shrink_to_fit();
    Ok(out)
}

/// `ftyp` brand of an ISO-BMFF still image (AVIF/HEIF), if the file is one.
fn heif_brand(b: &[u8]) -> Option<&'static str> {
    if b.len() < 12 || &b[4..8] != b"ftyp" {
        return None;
    }
    match &b[8..12] {
        b"avif" | b"avis" => Some("AVIF"),
        b"heic" | b"heix" | b"heim" | b"heis" | b"mif1" | b"msf1" => Some("HEIF"),
        _ => None,
    }
}

/// Straight RGBA8 in the source space -> sRGB (when a usable profile is given) ->
/// premultiplied, strided.
fn to_rgba_premul_with_icc(img: &DynamicImage, icc: Option<&[u8]>) -> RgbaPremul {
    let (w, h) = (img.width(), img.height());
    let mut rgba = img.to_rgba8().into_raw();
    if let Some(profile) = icc.and_then(|b| ColorProfile::new_from_slice(b).ok()) {
        convert_to_srgb(img, &profile, &mut rgba);
    }
    let mut out = RgbaPremul::new(w, h);
    let n = w as usize * 4;
    for y in 0..h {
        let s = &rgba[y as usize * n..(y as usize + 1) * n];
        premultiply_into(out.row_mut(y), s);
    }
    out
}

/// In-place ICC conversion; leaves the pixels alone when the profile cannot be used.
fn convert_to_srgb(img: &DynamicImage, profile: &ColorProfile, rgba: &mut [u8]) {
    let srgb = ColorProfile::new_srgb();
    let opts = TransformOptions::default();
    match profile.color_space {
        DataColorSpace::Rgb => {
            if let Ok(t) = profile.create_transform_8bit(Layout::Rgba, &srgb, Layout::Rgba, opts) {
                let src = rgba.to_vec();
                let _ = t.transform(&src, rgba);
            }
        }
        DataColorSpace::Gray => {
            if let Ok(t) = profile.create_transform_8bit(Layout::GrayAlpha, &srgb, Layout::Rgba, opts) {
                let la = img.to_luma_alpha8().into_raw();
                let _ = t.transform(&la, rgba);
            }
        }
        _ => {}
    }
}

/// Straight RGBA row -> premultiplied, `round(c * a / 255)`.
pub(crate) fn premultiply_into(dst: &mut [u8], src: &[u8]) {
    for (d, s) in dst.as_chunks_mut::<4>().0.iter_mut().zip(src.as_chunks::<4>().0.iter()) {
        let a = s[3] as u32;
        if a == 255 {
            d.copy_from_slice(s);
        } else {
            for k in 0..3 {
                let x = s[k] as u32 * a + 128;
                d[k] = ((x + (x >> 8)) >> 8) as u8;
            }
            d[3] = s[3];
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::DecodeOptions;

    #[test]
    fn garbage_truncated_and_avif_inputs_are_errors_not_panics() {
        let o = DecodeOptions::default();
        assert!(decode_bytes(b"", &o, "x").is_err());
        assert!(decode_bytes(b"not an image at all", &o, "x").is_err());
        let png = include_bytes!("../tests/fixtures/orient-1.png");
        for cut in [8, 33, 60, png.len() - 5] {
            assert!(decode_bytes(&png[..cut], &o, "x").is_err(), "cut {cut}");
        }
        let avif = b"\0\0\0\x1cftypavif\0\0\0\0avifmif1miaf";
        assert!(matches!(decode_bytes(avif, &o, "x"), Err(Error::Unsupported(_))));
        let missing = decode_image(Path::new("/nonexistent/x.png"), &o);
        assert!(matches!(missing, Err(Error::Io { .. })));
    }

    #[test]
    fn premultiply_rounds() {
        let mut d = [0u8; 8];
        premultiply_into(&mut d, &[255, 128, 0, 128, 9, 9, 9, 0]);
        assert_eq!(d, [128, 64, 0, 128, 0, 0, 0, 0]);
    }
}
