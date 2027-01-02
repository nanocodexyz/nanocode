#![allow(non_upper_case_globals, unused_macros, unused_imports)]
use crate::low::macros::*;

macro_rules! k {
    () => {
        "x0"
    };
}
macro_rules! x {
    () => {
        "x1"
    };
}
macro_rules! i {
    () => {
        "x2"
    };
}
macro_rules! a {
    () => {
        "x3"
    };
}
macro_rules! j {
    () => {
        "x4"
    };
}

pub(crate) fn bignum_digitsize(z: &[u64]) -> usize {
    let ret: u64;
    // SAFETY: inline assembly. see [crate::low::inline_assembly_safety] for safety info.
    unsafe {
        core::arch::asm!(

        Q!("    cbz             " k!() ", " Label!("Lbignum_digitsize_end", 2, After)),

        Q!("    mov             " i!() ", xzr"),
        Q!("    mov             " j!() ", xzr"),
        Q!(Label!("Lbignum_digitsize_loop", 3) ":"),
        Q!("    ldr             " a!() ", [" x!() ", " j!() ", lsl #3]"),
        Q!("    add             " j!() ", " j!() ", #1"),
        Q!("    cmp             " a!() ", #0"),
        Q!("    csel            " i!() ", " j!() ", " i!() ", ne"),
        Q!("    cmp             " j!() ", " k!()),
        Q!("    bne             " Label!("Lbignum_digitsize_loop", 3, Before)),

        Q!("    mov             " "x0, " i!()),
        Q!(Label!("Lbignum_digitsize_end", 2) ":"),
        inout("x0") z.len() => ret,
        inout("x1") z.as_ptr() => _,
        out("x2") _,
        out("x3") _,
        out("x4") _,
            )
    };
    ret as usize
}
