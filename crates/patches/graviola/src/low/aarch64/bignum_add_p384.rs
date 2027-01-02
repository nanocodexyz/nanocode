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
macro_rules! y {
    () => {
        "x2"
    };
}
macro_rules! c {
    () => {
        "x3"
    };
}
macro_rules! l {
    () => {
        "x4"
    };
}
macro_rules! d0 {
    () => {
        "x5"
    };
}
macro_rules! d1 {
    () => {
        "x6"
    };
}
macro_rules! d2 {
    () => {
        "x7"
    };
}
macro_rules! d3 {
    () => {
        "x8"
    };
}
macro_rules! d4 {
    () => {
        "x9"
    };
}
macro_rules! d5 {
    () => {
        "x10"
    };
}

pub(crate) fn bignum_add_p384(z: &mut [u64; 6], x: &[u64; 6], y: &[u64; 6]) {
    // SAFETY: inline assembly. see [crate::low::inline_assembly_safety] for safety info.
    unsafe {
        core::arch::asm!(

        Q!("    ldp             " d0!() ", " d1!() ", [" x!() "]"),
        Q!("    ldp             " l!() ", " c!() ", [" y!() "]"),
        Q!("    adds            " d0!() ", " d0!() ", " l!()),
        Q!("    adcs            " d1!() ", " d1!() ", " c!()),
        Q!("    ldp             " d2!() ", " d3!() ", [" x!() ", #16]"),
        Q!("    ldp             " l!() ", " c!() ", [" y!() ", #16]"),
        Q!("    adcs            " d2!() ", " d2!() ", " l!()),
        Q!("    adcs            " d3!() ", " d3!() ", " c!()),
        Q!("    ldp             " d4!() ", " d5!() ", [" x!() ", #32]"),
        Q!("    ldp             " l!() ", " c!() ", [" y!() ", #32]"),
        Q!("    adcs            " d4!() ", " d4!() ", " l!()),
        Q!("    adcs            " d5!() ", " d5!() ", " c!()),
        Q!("    adc             " c!() ", xzr, xzr"),

        Q!("    mov             " l!() ", #0x00000000ffffffff"),
        Q!("    subs            " "xzr, " d0!() ", " l!()),
        Q!("    mov             " l!() ", #0xffffffff00000000"),
        Q!("    sbcs            " "xzr, " d1!() ", " l!()),
        Q!("    mov             " l!() ", #0xfffffffffffffffe"),
        Q!("    sbcs            " "xzr, " d2!() ", " l!()),
        Q!("    adcs            " "xzr, " d3!() ", xzr"),
        Q!("    adcs            " "xzr, " d4!() ", xzr"),
        Q!("    adcs            " "xzr, " d5!() ", xzr"),

        Q!("    adcs            " c!() ", " c!() ", xzr"),
        Q!("    csetm           " c!() ", ne"),

        Q!("    mov             " l!() ", #0x00000000ffffffff"),
        Q!("    and             " l!() ", " l!() ", " c!()),
        Q!("    subs            " d0!() ", " d0!() ", " l!()),
        Q!("    eor             " l!() ", " l!() ", " c!()),
        Q!("    sbcs            " d1!() ", " d1!() ", " l!()),
        Q!("    mov             " l!() ", #0xfffffffffffffffe"),
        Q!("    and             " l!() ", " l!() ", " c!()),
        Q!("    sbcs            " d2!() ", " d2!() ", " l!()),
        Q!("    sbcs            " d3!() ", " d3!() ", " c!()),
        Q!("    sbcs            " d4!() ", " d4!() ", " c!()),
        Q!("    sbc             " d5!() ", " d5!() ", " c!()),

        Q!("    stp             " d0!() ", " d1!() ", [" z!() "]"),
        Q!("    stp             " d2!() ", " d3!() ", [" z!() ", #16]"),
        Q!("    stp             " d4!() ", " d5!() ", [" z!() ", #32]"),

        inout("x0") z.as_mut_ptr() => _,
        inout("x1") x.as_ptr() => _,
        inout("x2") y.as_ptr() => _,
        out("x10") _,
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
