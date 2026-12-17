//! Hand-written kernels for the per-frame hot paths: RGB -> YUV (AVX2), the warp's
//! horizontal lerp (SSSE3 `pmaddubsw`) and source-over (SSE2), where auto-vectorisation
//! measured 1.5-3x slower.
//! (AVX2 hardware gathers and lane-crossing permutes were tried for the warp and were
//! slower than scalar code on Zen 1.)
//!
//! Every kernel here has a scalar twin in its caller that computes bit-identical
//! results, so output does not depend on the CPU (determinism across machines). The
//! safe wrappers check all slice bounds before entering `unsafe`; the kernels then only
//! touch memory inside those bounds.
#![allow(unsafe_code)]

#[cfg(target_arch = "x86_64")]
use std::arch::x86_64::*;

/// True when the SSSE3 kernels can run.
#[inline]
pub(crate) fn has_ssse3() -> bool {
    #[cfg(target_arch = "x86_64")]
    {
        std::is_x86_feature_detected!("ssse3")
    }
    #[cfg(not(target_arch = "x86_64"))]
    {
        false
    }
}

/// True when the AVX2 kernels can run.
#[inline]
pub(crate) fn has_avx2() -> bool {
    #[cfg(target_arch = "x86_64")]
    {
        std::is_x86_feature_detected!("avx2")
    }
    #[cfg(not(target_arch = "x86_64"))]
    {
        false
    }
}

/// Luma for `n = dst.len()` pixels (whole blocks of 16 only; returns how many were done).
/// `k = [cr, cg, cb]` in Q15, `off` the Q15 offset incl. rounding, clamped to `lo..=hi`.
pub(crate) fn luma_row(src: &[u8], dst: &mut [u8], k: [i16; 3], off: i32, lo: u8, hi: u8) -> usize {
    let n = dst.len().min(src.len() / 4) / 16 * 16;
    if n == 0 || !has_avx2() {
        return 0;
    }
    #[cfg(target_arch = "x86_64")]
    // SAFETY: AVX2 is present; the kernel reads src[..4n] and writes dst[..n], both in bounds.
    unsafe {
        luma_avx2(src.as_ptr(), dst.as_mut_ptr(), n, k, off, lo, hi)
    };
    n
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2")]
unsafe fn luma_avx2(src: *const u8, dst: *mut u8, n: usize, k: [i16; 3], off: i32, lo: u8, hi: u8) {
    let coef = _mm256_setr_epi16(k[0], k[1], k[2], 0, k[0], k[1], k[2], 0, k[0], k[1], k[2], 0, k[0], k[1], k[2], 0);
    let offv = _mm256_set1_epi32(off);
    let (lov, hiv) = (_mm_set1_epi8(lo as i8), _mm_set1_epi8(hi as i8));
    let mut i = 0;
    while i < n {
        // 16 pixels: four groups of 4 widened to 16-bit lanes.
        let mut sums = [_mm256_setzero_si256(); 4];
        for (g, s) in sums.iter_mut().enumerate() {
            // SAFETY: i + 4g + 4 <= n pixels, inside src.
            let px = unsafe { _mm_loadu_si128(src.add((i + 4 * g) * 4) as *const __m128i) };
            let w = _mm256_cvtepu8_epi16(px);
            *s = _mm256_madd_epi16(w, coef); // per pixel: [cr R + cg G, cb B]
        }
        // hadd pairs -> one i32 per pixel; order within 128-bit lanes fixed below.
        let a = _mm256_hadd_epi32(sums[0], sums[1]); // lanes: p0 p1 p4 p5 | p2 p3 p6 p7
        let b = _mm256_hadd_epi32(sums[2], sums[3]); // p8 p9 p12 p13 | p10 p11 p14 p15
        let a = _mm256_srai_epi32(_mm256_add_epi32(a, offv), 15);
        let b = _mm256_srai_epi32(_mm256_add_epi32(b, offv), 15);
        let a = _mm256_permutevar8x32_epi32(a, _mm256_setr_epi32(0, 1, 4, 5, 2, 3, 6, 7));
        let b = _mm256_permutevar8x32_epi32(b, _mm256_setr_epi32(0, 1, 4, 5, 2, 3, 6, 7));
        let w16 = _mm256_permute4x64_epi64(_mm256_packs_epi32(a, b), 0b11_01_10_00);
        let w8 = _mm256_packus_epi16(w16, w16);
        let w8 = _mm256_castsi256_si128(_mm256_permute4x64_epi64(w8, 0b11_01_10_00));
        let y = _mm_min_epu8(_mm_max_epu8(w8, lov), hiv);
        // SAFETY: i + 16 <= n, inside dst.
        unsafe { _mm_storeu_si128(dst.add(i) as *mut __m128i, y) };
        i += 16;
    }
}

/// Chroma for whole blocks of 8 samples (16 source pixels in rows `a` and `b`); returns
/// how many samples were done. `ku`, `kv` are Q13 coefficients on the 2x2 sums, `off`
/// the Q15 offset incl. rounding.
#[allow(clippy::too_many_arguments)]
pub(crate) fn chroma_row(a: &[u8], b: &[u8], u: &mut [u8], v: &mut [u8], ku: [i16; 3], kv: [i16; 3], off: i32, lo: u8, hi: u8) -> usize {
    let n = u.len().min(v.len()).min(a.len() / 8).min(b.len() / 8) / 8 * 8;
    if n == 0 || !has_avx2() {
        return 0;
    }
    #[cfg(target_arch = "x86_64")]
    // SAFETY: AVX2 is present; reads a[..8n], b[..8n], writes u[..n], v[..n].
    unsafe {
        chroma_avx2(a.as_ptr(), b.as_ptr(), u.as_mut_ptr(), v.as_mut_ptr(), n, ku, kv, off, lo, hi)
    };
    n
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2")]
#[allow(clippy::too_many_arguments)]
unsafe fn chroma_avx2(a: *const u8, b: *const u8, u: *mut u8, v: *mut u8, n: usize, ku: [i16; 3], kv: [i16; 3], off: i32, lo: u8, hi: u8) {
    // Coefficients for [R, G, B, A] of one summed pixel: U in the low 64 bits of each
    // 128-bit lane, V in the high 64 bits.
    let coef = _mm256_setr_epi16(ku[0], ku[1], ku[2], 0, kv[0], kv[1], kv[2], 0, ku[0], ku[1], ku[2], 0, kv[0], kv[1], kv[2], 0);
    let offv = _mm256_set1_epi32(off);
    let (lov, hiv) = (_mm_set1_epi8(lo as i8), _mm_set1_epi8(hi as i8));
    let mut i = 0;
    while i < n {
        // 8 samples = 16 pixels per row, in 4 groups of 2 samples.
        let mut res = [_mm256_setzero_si256(); 4];
        for (g, r) in res.iter_mut().enumerate() {
            let at = (2 * i + 4 * g) * 4;
            // SAFETY: 2i + 4g + 4 <= 2n pixels, inside both rows.
            let (pa, pb) = unsafe { (_mm_loadu_si128(a.add(at) as *const __m128i), _mm_loadu_si128(b.add(at) as *const __m128i)) };
            // 4 pixels per row as 16-bit lanes; vertical sums.
            let s = _mm256_add_epi16(_mm256_cvtepu8_epi16(pa), _mm256_cvtepu8_epi16(pb));
            // Horizontal pair sums: lane layout [p0 p1 | p2 p3] -> [p0+p1, p0+p1 | p2+p3, p2+p3].
            let swapped = _mm256_shuffle_epi32(s, 0b01_00_11_10);
            let s = _mm256_add_epi16(s, swapped);
            // madd: low 64 bits give [U part, U part], high 64 bits [V part, V part].
            *r = _mm256_madd_epi16(s, coef);
        }
        // Each res: lanes [u0a u0b v0a v0b | u1a u1b v1a v1b]; hadd sums the parts.
        let x = _mm256_hadd_epi32(res[0], res[1]); // [u0 v0 u2 v2 | u1 v1 u3 v3]
        let y = _mm256_hadd_epi32(res[2], res[3]); // [u4 v4 u6 v6 | u5 v5 u7 v7]
        let x = _mm256_srai_epi32(_mm256_add_epi32(x, offv), 15);
        let y = _mm256_srai_epi32(_mm256_add_epi32(y, offv), 15);
        // Reorder to [u0 v0 u1 v1 u2 v2 u3 v3].
        let order = _mm256_setr_epi32(0, 1, 4, 5, 2, 3, 6, 7);
        let x = _mm256_permutevar8x32_epi32(x, order);
        let y = _mm256_permutevar8x32_epi32(y, order);
        let w16 = _mm256_permute4x64_epi64(_mm256_packs_epi32(x, y), 0b11_01_10_00); // u0 v0 .. u7 v7
        let w8 = _mm256_packus_epi16(w16, w16);
        let w8 = _mm256_castsi256_si128(_mm256_permute4x64_epi64(w8, 0b11_01_10_00));
        let w8 = _mm_min_epu8(_mm_max_epu8(w8, lov), hiv);
        // Deinterleave u/v.
        let uv = _mm_shuffle_epi8(w8, _mm_setr_epi8(0, 2, 4, 6, 8, 10, 12, 14, 1, 3, 5, 7, 9, 11, 13, 15));
        // SAFETY: i + 8 <= n, inside u and v.
        unsafe {
            _mm_storel_epi64(u.add(i) as *mut __m128i, uv);
            _mm_storel_epi64(v.add(i) as *mut __m128i, _mm_srli_si128(uv, 8));
        }
        i += 8;
    }
}

/// `out[x] = (a (64 - w) + b w + 32) >> 6` per channel (Q6 weights: `pmaddubsw` takes
/// signed 8-bit weights), `a`/`b` the pixels at `tmp[offs[x]]` and `tmp[offs[x] + 4]`,
/// `wpair[x]` = `[64 - w, w]` x4. Whole blocks of
/// 4 pixels; returns how many were done. Every offset must be `<= max_off` with
/// `max_off + 8 <= tmp.len()` (both checked here).
pub(crate) fn hlerp(out: &mut [u8], tmp: &[u8], offs: &[u32], wpair: &[u64], max_off: u32) -> usize {
    let n = (out.len() / 4).min(offs.len()).min(wpair.len()) / 4 * 4;
    if n == 0 || !has_ssse3() || max_off as usize + 8 > tmp.len() || offs[..n].iter().any(|&o| o > max_off) {
        return 0;
    }
    #[cfg(target_arch = "x86_64")]
    // SAFETY: SSSE3 is present; every 8-byte read at an offset is inside tmp (checked
    // above); writes out[..4n], reads offs[..n] and wpair[..n].
    unsafe {
        hlerp_ssse3(out.as_mut_ptr(), tmp.as_ptr(), offs.as_ptr(), wpair.as_ptr(), n)
    };
    n
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "ssse3")]
unsafe fn hlerp_ssse3(out: *mut u8, tmp: *const u8, offs: *const u32, wpair: *const u64, n: usize) {
    // [a_r b_r a_g b_g a_b b_b a_a b_a] per 8-byte half.
    let inter = _mm_setr_epi8(0, 4, 1, 5, 2, 6, 3, 7, 8, 12, 9, 13, 10, 14, 11, 15);
    let round = _mm_set1_epi16(32);
    let mut i = 0;
    while i < n {
        // SAFETY: bounds per the wrapper.
        unsafe {
            let two = |j: usize| {
                let q0 = _mm_loadl_epi64(tmp.add(*offs.add(j) as usize) as *const __m128i);
                let q1 = _mm_loadl_epi64(tmp.add(*offs.add(j + 1) as usize) as *const __m128i);
                let q = _mm_shuffle_epi8(_mm_unpacklo_epi64(q0, q1), inter);
                let w = _mm_loadu_si128(wpair.add(j) as *const __m128i);
                _mm_srli_epi16(_mm_add_epi16(_mm_maddubs_epi16(q, w), round), 6)
            };
            let r = _mm_packus_epi16(two(i), two(i + 2));
            _mm_storeu_si128(out.add(4 * i) as *mut __m128i, r);
        }
        i += 4;
    }
}

/// Source-over of a row (`src` scaled by `o / 256`, `o <= 256`) in whole blocks of 4
/// pixels; returns how many were done. Bit-identical to `blend::over_block`.
pub(crate) fn over_row(dst: &mut [u8], src: &[u8], o: u32) -> usize {
    let n = (dst.len().min(src.len()) / 16) * 4;
    if n == 0 || o > 256 {
        return 0;
    }
    #[cfg(target_arch = "x86_64")]
    // SAFETY: SSE2 is part of the x86_64 baseline; reads src[..4n] and dst[..4n],
    // writes dst[..4n].
    unsafe {
        over_sse2(dst.as_mut_ptr(), src.as_ptr(), n, o as i16)
    };
    #[cfg(not(target_arch = "x86_64"))]
    return 0;
    n
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "sse2")]
unsafe fn over_sse2(dst: *mut u8, src: *const u8, n: usize, o: i16) {
    let zero = _mm_setzero_si128();
    let ov = _mm_set1_epi16(o);
    let c128 = _mm_set1_epi16(128);
    let c255 = _mm_set1_epi16(255);
    let ones = _mm_set1_epi8(-1);
    let mut i = 0;
    while i < n {
        // SAFETY: i + 4 <= n pixels, inside both rows (wrapper).
        unsafe {
            let s = _mm_loadu_si128(src.add(4 * i) as *const __m128i);
            let alpha_bits = _mm_movemask_epi8(_mm_cmpeq_epi8(s, ones)) & 0x8888;
            if alpha_bits == 0x8888 && o == 256 {
                _mm_storeu_si128(dst.add(4 * i) as *mut __m128i, s);
            } else if _mm_movemask_epi8(_mm_cmpeq_epi8(s, zero)) != 0xFFFF {
                let d = _mm_loadu_si128(dst.add(4 * i) as *const __m128i);
                let half = |s: __m128i, d: __m128i| {
                    let sv = _mm_srli_epi16(_mm_add_epi16(_mm_mullo_epi16(s, ov), c128), 8);
                    let a = _mm_shufflehi_epi16(_mm_shufflelo_epi16(sv, 0xFF), 0xFF);
                    let x = _mm_add_epi16(_mm_mullo_epi16(d, _mm_sub_epi16(c255, a)), c128);
                    let t = _mm_srli_epi16(_mm_add_epi16(x, _mm_srli_epi16(x, 8)), 8);
                    _mm_add_epi16(sv, t)
                };
                let lo = half(_mm_unpacklo_epi8(s, zero), _mm_unpacklo_epi8(d, zero));
                let hi = half(_mm_unpackhi_epi8(s, zero), _mm_unpackhi_epi8(d, zero));
                _mm_storeu_si128(dst.add(4 * i) as *mut __m128i, _mm_packus_epi16(lo, hi));
            }
        }
        i += 4;
    }
}
