#![allow(unsafe_code)]

#[repr(C, align(8))]
struct Aligned<const N: usize>([u8; N]);

#[cfg(target_endian = "little")]
pub(super) static CURVE_GENERATOR_PRECOMP_W5: super::JacobianMontPointTableW5 = {
    // SAFETY: precomp.bin holds 288 little-endian u64s (2,304 bytes) with 8-byte alignment.
    unsafe {
        core::mem::transmute::<Aligned<2_304>, super::JacobianMontPointTableW5>(Aligned(
            *include_bytes!("precomp.bin"),
        ))
    }
};
