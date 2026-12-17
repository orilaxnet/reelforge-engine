//! Function multiversioning for hot loops.
//!
//! The kernels are plain, branch-light Rust written for auto-vectorisation. The default
//! x86-64 target only has SSE2 (no 32-bit lane multiply), so `multiversion!` compiles a
//! second copy of a kernel with AVX2 enabled and picks it at run time. This is the
//! crate's only `unsafe`: calling a `#[target_feature]` function, guarded by
//! `is_x86_feature_detected!`. Measured on the 1080x1920 benches (see benches/raster.rs).

/// `multiversion! { pub(crate) fn name(a: T, ...) { body } }` defines `name`, which runs
/// `body` compiled for AVX2 when the CPU has it and for the baseline target otherwise.
macro_rules! multiversion {
    ($(#[$m:meta])* $vis:vis fn $name:ident($($a:ident : $t:ty),* $(,)?) $body:block) => {
        $(#[$m])*
        $vis fn $name($($a: $t),*) {
            #[inline(always)]
            fn generic($($a: $t),*) $body
            #[cfg(target_arch = "x86_64")]
            {
                #[target_feature(enable = "avx2")]
                fn avx2($($a: $t),*) {
                    generic($($a),*)
                }
                if std::is_x86_feature_detected!("avx2") {
                    // SAFETY: the CPU supports AVX2, checked on the line above.
                    #[allow(unsafe_code)]
                    unsafe {
                        avx2($($a),*)
                    };
                    return;
                }
            }
            generic($($a),*)
        }
    };
}

pub(crate) use multiversion;
