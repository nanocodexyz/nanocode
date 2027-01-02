#![allow(non_upper_case_globals, unused_macros, unused_imports)]
use crate::low::macros::*;

macro_rules! m {
    () => {
        "x0"
    };
}
macro_rules! x {
    () => {
        "x1"
    };
}
macro_rules! n {
    () => {
        "x2"
    };
}
macro_rules! y {
    () => {
        "x3"
    };
}
macro_rules! a {
    () => {
        "x4"
    };
}
macro_rules! c {
    () => {
        "x5"
    };
}
macro_rules! d {
    () => {
        "x2"
    };
}

pub(crate) fn bignum_eq(x: &[u64], y: &[u64]) -> bool {
    let ret: u64;
    // SAFETY: inline assembly. see [crate::low::inline_assembly_safety] for safety info.
    unsafe {
        core::arch::asm!(

        Q!("    mov             " c!() ", xzr"),

        Q!("    cmp             " m!() ", " n!()),
        Q!("    bcs             " Label!("Lbignum_eq_mtest", 2, After)),

        Q!(Label!("Lbignum_eq_nloop", 3) ":"),
        Q!("    sub             " n!() ", " n!() ", #1"),
        Q!("    ldr             " a!() ", [" y!() ", " n!() ", lsl #3]"),
        Q!("    orr             " c!() ", " c!() ", " a!()),
        Q!("    cmp             " m!() ", " n!()),
        Q!("    bne             " Label!("Lbignum_eq_nloop", 3, Before)),
        Q!("    b               " Label!("Lbignum_eq_mmain", 4, After)),

        Q!(Label!("Lbignum_eq_mloop", 5) ":"),
        Q!("    sub             " m!() ", " m!() ", #1"),
        Q!("    ldr             " a!() ", [" x!() ", " m!() ", lsl #3]"),
        Q!("    orr             " c!() ", " c!() ", " a!()),
        Q!("    cmp             " m!() ", " n!()),
        Q!(Label!("Lbignum_eq_mtest", 2) ":"),
        Q!("    bne             " Label!("Lbignum_eq_mloop", 5, Before)),

        Q!(Label!("Lbignum_eq_mmain", 4) ":"),
        Q!("    cbz             " m!() ", " Label!("Lbignum_eq_end", 6, After)),

        Q!(Label!("Lbignum_eq_loop", 7) ":"),
        Q!("    sub             " m!() ", " m!() ", #1"),
        Q!("    ldr             " a!() ", [" x!() ", " m!() ", lsl #3]"),
        Q!("    ldr             " d!() ", [" y!() ", " m!() ", lsl #3]"),
        Q!("    eor             " a!() ", " a!() ", " d!()),
        Q!("    orr             " c!() ", " c!() ", " a!()),
        Q!("    cbnz            " m!() ", " Label!("Lbignum_eq_loop", 7, Before)),

        Q!(Label!("Lbignum_eq_end", 6) ":"),
        Q!("    cmp             " c!() ", xzr"),
        Q!("    cset            " "x0, eq"),
        inout("x0") x.len() => ret,
        inout("x1") x.as_ptr() => _,
        inout("x2") y.len() => _,
        inout("x3") y.as_ptr() => _,
        out("x4") _,
        out("x5") _,
            )
    };
    ret > 0
}
