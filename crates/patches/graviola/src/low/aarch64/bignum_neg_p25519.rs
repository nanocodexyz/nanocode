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

macro_rules! d0 {
    () => {
        "x2"
    };
}
macro_rules! d1 {
    () => {
        "x3"
    };
}
macro_rules! d2 {
    () => {
        "x4"
    };
}
macro_rules! d3 {
    () => {
        "x5"
    };
}
macro_rules! c {
    () => {
        "x6"
    };
}
macro_rules! d {
    () => {
        "x7"
    };
}

pub(crate) fn bignum_neg_p25519(z: &mut [u64; 4], x: &[u64; 4]) {
    // SAFETY: inline assembly. see [crate::low::inline_assembly_safety] for safety info.
    unsafe {
        core::arch::asm!(

        Q!("    ldp             " d0!() ", " d1!() ", [" x!() "]"),
        Q!("    mov             " d!() ", #-19"),
        Q!("    orr             " c!() ", " d0!() ", " d1!()),
        Q!("    subs            " d0!() ", " d!() ", " d0!()),
        Q!("    mov             " d!() ", #-1"),
        Q!("    sbcs            " d1!() ", " d!() ", " d1!()),
        Q!("    ldp             " d2!() ", " d3!() ", [" x!() ", #16]"),
        Q!("    orr             " c!() ", " c!() ", " d2!()),
        Q!("    sbcs            " d2!() ", " d!() ", " d2!()),
        Q!("    mov             " d!() ", #0x7FFFFFFFFFFFFFFF"),
        Q!("    orr             " c!() ", " c!() ", " d3!()),
        Q!("    sbc             " d3!() ", " d!() ", " d3!()),

        Q!("    cmp             " c!() ", xzr"),
        Q!("    csel            " d0!() ", " d0!() ", xzr, ne"),
        Q!("    csel            " d1!() ", " d1!() ", xzr, ne"),
        Q!("    csel            " d2!() ", " d2!() ", xzr, ne"),
        Q!("    csel            " d3!() ", " d3!() ", xzr, ne"),

        Q!("    stp             " d0!() ", " d1!() ", [" z!() "]"),
        Q!("    stp             " d2!() ", " d3!() ", [" z!() ", #16]"),

        inout("x0") z.as_mut_ptr() => _,
        inout("x1") x.as_ptr() => _,
        out("x2") _,
        out("x3") _,
        out("x4") _,
        out("x5") _,
        out("x6") _,
        out("x7") _,
            )
    };
}
