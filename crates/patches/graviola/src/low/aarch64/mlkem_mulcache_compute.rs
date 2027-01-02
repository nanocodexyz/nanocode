#![allow(non_upper_case_globals, unused_macros, unused_imports)]
use crate::low::macros::*;

pub(crate) fn mlkem_mulcache_compute(
    x: &mut [i16; 128],
    a: &[i16; 256],
    z: &[i16; 128],
    t: &[i16; 128],
) {
    // SAFETY: inline assembly. see [crate::low::inline_assembly_safety] for safety info.
    unsafe {
        core::arch::asm!(

        Q!("    mov             " "w5, #0xd01"),
        Q!("    dup             " "v6.8h, w5"),
        Q!("    mov             " "w5, #0x4ebf"),
        Q!("    dup             " "v7.8h, w5"),
        Q!("    mov             " "x4, #0x10"),
        Q!("    ldr             " "q1, [x1, #0x10]"),
        Q!("    ldr             " "q27, [x1], #0x20"),
        Q!("    ldr             " "q23, [x2], #0x10"),
        Q!("    uzp2            " "v27.8h, v27.8h, v1.8h"),
        Q!("    ldr             " "q1, [x3], #0x10"),
        Q!("    mul             " "v2.8h, v27.8h, v23.8h"),
        Q!("    sqrdmulh        " "v27.8h, v27.8h, v1.8h"),
        Q!("    sub             " "x4, x4, #0x1"),

        Q!(Label!("mlkem_mulcache_compute_loop", 2) ":"),
        Q!("    ldr             " "q29, [x1, #0x10]"),
        Q!("    ldr             " "q21, [x2], #0x10"),
        Q!("    mls             " "v2.8h, v27.8h, v6.h[0]"),
        Q!("    ldr             " "q27, [x1], #0x20"),
        Q!("    ldr             " "q7, [x3], #0x10"),
        Q!("    uzp2            " "v28.8h, v27.8h, v29.8h"),
        Q!("    str             " "q2, [x0], #0x10"),
        Q!("    mul             " "v2.8h, v28.8h, v21.8h"),
        Q!("    sqrdmulh        " "v27.8h, v28.8h, v7.8h"),
        Q!("    sub             " "x4, x4, #0x1"),
        Q!("    cbnz            " "x4, " Label!("mlkem_mulcache_compute_loop", 2, Before)),

        Q!("    mls             " "v2.8h, v27.8h, v6.h[0]"),
        Q!("    str             " "q2, [x0], #0x10"),
        inout("x0") x.as_mut_ptr() => _,
        inout("x1") a.as_ptr() => _,
        inout("x2") z.as_ptr() => _,
        inout("x3") t.as_ptr() => _,
        out("v1") _,
        out("v2") _,
        out("v21") _,
        out("v23") _,
        out("v27") _,
        out("v28") _,
        out("v29") _,
        out("v6") _,
        out("v7") _,
        out("x4") _,
        out("x5") _,
            )
    };
}
