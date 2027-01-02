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
macro_rules! w {
    () => {
        "x3"
    };
}
macro_rules! a {
    () => {
        "x4"
    };
}

pub(crate) fn bignum_ctz(x: &[u64]) -> usize {
    let ret: u64;
    // SAFETY: inline assembly. see [crate::low::inline_assembly_safety] for safety info.
    unsafe {
        core::arch::asm!(

        Q!("    cbz             " k!() ", " Label!("Lbignum_ctz_end", 2, After)),

        Q!("    mov             " i!() ", " k!()),
        Q!("    mov             " w!() ", #1"),

        Q!(Label!("Lbignum_ctz_loop", 3) ":"),
        Q!("    sub             " k!() ", " k!() ", #1"),
        Q!("    ldr             " a!() ", [" x!() ", " k!() ", lsl #3]"),
        Q!("    cmp             " a!() ", #0"),
        Q!("    csel            " i!() ", " k!() ", " i!() ", ne"),
        Q!("    csel            " w!() ", " a!() ", " w!() ", ne"),
        Q!("    cbnz            " k!() ", " Label!("Lbignum_ctz_loop", 3, Before)),

        Q!("    mvn             " a!() ", " w!()),
        Q!("    sub             " w!() ", " w!() ", #1"),
        Q!("    add             " i!() ", " i!() ", #1"),
        Q!("    and             " w!() ", " w!() ", " a!()),
        Q!("    lsl             " i!() ", " i!() ", #6"),
        Q!("    clz             " a!() ", " w!()),
        Q!("    sub             " "x0, " i!() ", " a!()),

        Q!(Label!("Lbignum_ctz_end", 2) ":"),
        inout("x0") x.len() => ret,
        inout("x1") x.as_ptr() => _,
        out("x2") _,
        out("x3") _,
        out("x4") _,
            )
    };
    ret as usize
}
