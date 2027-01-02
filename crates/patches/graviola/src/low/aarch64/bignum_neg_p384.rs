#![allow(non_upper_case_globals, unused_macros, unused_imports)]
use crate::low::macros::*;

macro_rules! z {
    () => {
        "x0"
    };
}
macro_rules! x {
    () => {
        "x1"
    };
}

macro_rules! p {
    () => {
        "x2"
    };
}
macro_rules! t {
    () => {
        "x3"
    };
}

macro_rules! d0 {
    () => {
        "x4"
    };
}
macro_rules! d1 {
    () => {
        "x5"
    };
}
macro_rules! d2 {
    () => {
        "x6"
    };
}
macro_rules! d3 {
    () => {
        "x7"
    };
}
macro_rules! d4 {
    () => {
        "x8"
    };
}
macro_rules! d5 {
    () => {
        "x9"
    };
}

pub(crate) fn bignum_neg_p384(z: &mut [u64; 6], x: &[u64; 6]) {
    // SAFETY: inline assembly. see [crate::low::inline_assembly_safety] for safety info.
    unsafe {
        core::arch::asm!(

        Q!("    ldp             " d0!() ", " d1!() ", [" x!() "]"),
        Q!("    ldp             " d2!() ", " d3!() ", [" x!() ", #16]"),
        Q!("    ldp             " d4!() ", " d5!() ", [" x!() ", #32]"),

        Q!("    orr             " p!() ", " d0!() ", " d1!()),
        Q!("    orr             " t!() ", " d2!() ", " d3!()),
        Q!("    orr             " p!() ", " p!() ", " t!()),
        Q!("    orr             " t!() ", " d4!() ", " d5!()),
        Q!("    orr             " p!() ", " p!() ", " t!()),
        Q!("    cmp             " p!() ", #0"),
        Q!("    csetm           " p!() ", ne"),

        Q!("    and             " t!() ", " p!() ", #0x00000000ffffffff"),
        Q!("    subs            " d0!() ", " t!() ", " d0!()),
        Q!("    and             " t!() ", " p!() ", #0xffffffff00000000"),
        Q!("    sbcs            " d1!() ", " t!() ", " d1!()),
        Q!("    and             " t!() ", " p!() ", #0xfffffffffffffffe"),
        Q!("    sbcs            " d2!() ", " t!() ", " d2!()),
        Q!("    sbcs            " d3!() ", " p!() ", " d3!()),
        Q!("    sbcs            " d4!() ", " p!() ", " d4!()),
        Q!("    sbc             " d5!() ", " p!() ", " d5!()),

        Q!("    stp             " d0!() ", " d1!() ", [" z!() "]"),
        Q!("    stp             " d2!() ", " d3!() ", [" z!() ", #16]"),
        Q!("    stp             " d4!() ", " d5!() ", [" z!() ", #32]"),

        inout("x0") z.as_mut_ptr() => _,
        inout("x1") x.as_ptr() => _,
        out("x2") _,
        out("x3") _,
        out("x4") _,
        out("x5") _,
        out("x6") _,
        out("x7") _,
        out("x8") _,
        out("x9") _,
            )
    };
}
