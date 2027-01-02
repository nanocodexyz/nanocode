#![allow(non_upper_case_globals, unused_macros, unused_imports)]
use crate::low::macros::*;

macro_rules! p {
    () => {
        "x0"
    };
}
macro_rules! z {
    () => {
        "x1"
    };
}
macro_rules! n {
    () => {
        "x2"
    };
}
macro_rules! x {
    () => {
        "x3"
    };
}
macro_rules! c {
    () => {
        "x4"
    };
}

macro_rules! d {
    () => {
        "x5"
    };
}
macro_rules! a {
    () => {
        "x6"
    };
}
macro_rules! b {
    () => {
        "x7"
    };
}
macro_rules! m {
    () => {
        "x8"
    };
}
macro_rules! t {
    () => {
        "x9"
    };
}

pub(crate) fn bignum_shr_small(z: &mut [u64], x: &[u64], c: u8) {
    // SAFETY: inline assembly. see [crate::low::inline_assembly_safety] for safety info.
    unsafe {
        core::arch::asm!(

        Q!("    mov             " b!() ", xzr"),

        Q!("    cmp             " n!() ", " p!()),
        Q!("    bcs             " Label!("Lbignum_shr_small_nopad", 2, After)),
        Q!(Label!("Lbignum_shr_small_padloop", 3) ":"),
        Q!("    sub             " p!() ", " p!() ", #1"),
        Q!("    str             " "xzr, [" z!() ", " p!() ", lsl #3]"),
        Q!("    cmp             " n!() ", " p!()),
        Q!("    bcc             " Label!("Lbignum_shr_small_padloop", 3, Before)),

        Q!(Label!("Lbignum_shr_small_nopad", 2) ":"),
        Q!("    beq             " Label!("Lbignum_shr_small_shiftstart", 4, After)),
        Q!("    ldr             " b!() ", [" x!() ", " p!() ", lsl #3]"),
        Q!(Label!("Lbignum_shr_small_shiftstart", 4) ":"),

        Q!("    neg             " d!() ", " c!()),
        Q!("    lsl             " b!() ", " b!() ", " d!()),
        Q!("    ands            " "xzr, " c!() ", #63"),
        Q!("    csetm           " m!() ", ne"),
        Q!("    and             " b!() ", " b!() ", " m!()),

        Q!("    cbz             " p!() ", " Label!("Lbignum_shr_small_end", 5, After)),
        Q!(Label!("Lbignum_shr_small_loop", 6) ":"),
        Q!("    sub             " p!() ", " p!() ", #1"),
        Q!("    ldr             " t!() ", [" x!() ", " p!() ", lsl #3]"),
        Q!("    lsr             " a!() ", " t!() ", " c!()),
        Q!("    orr             " a!() ", " a!() ", " b!()),
        Q!("    lsl             " b!() ", " t!() ", " d!()),
        Q!("    and             " b!() ", " b!() ", " m!()),
        Q!("    str             " a!() ", [" z!() ", " p!() ", lsl #3]"),
        Q!("    cbnz            " p!() ", " Label!("Lbignum_shr_small_loop", 6, Before)),

        Q!(Label!("Lbignum_shr_small_end", 5) ":"),
        Q!("    lsr             " "x0, " b!() ", " d!()),
        inout("x0") z.len() => _,
        inout("x1") z.as_ptr() => _,
        inout("x2") x.len() => _,
        inout("x3") x.as_ptr() => _,
        inout("x4") (c as u64) => _,
        out("x5") _,
        out("x6") _,
        out("x7") _,
        out("x8") _,
        out("x9") _,
            )
    };
}
