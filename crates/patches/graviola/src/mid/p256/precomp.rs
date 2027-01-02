#![allow(unsafe_code)]

#[repr(C, align(8))]
struct Aligned<const N: usize>([u8; N]);

#[cfg(target_endian = "little")]
pub(super) static CURVE_GENERATOR_PRECOMP_W7: super::AffineMontPointTableW7 = {
    // SAFETY: precomp.bin holds 37 * 512 little-endian u64s (151,552 bytes) with 8-byte alignment.
    unsafe {
        core::mem::transmute::<Aligned<151_552>, super::AffineMontPointTableW7>(Aligned(
            *include_bytes!("precomp.bin"),
        ))
    }
};
