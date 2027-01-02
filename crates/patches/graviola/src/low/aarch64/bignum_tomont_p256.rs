#![allow(non_upper_case_globals, unused_macros, unused_imports)]
use crate::low::macros::*;

macro_rules! modstep_p256 {
    ($d4:expr, $d3:expr, $d2:expr, $d1:expr, $d0:expr, $t1:expr, $t2:expr, $t3:expr) => { Q!(
        "subs xzr, xzr, xzr;\n"
        "extr " $t3 ", " $d4 ", " $d3 ", #32;\n"
        "adcs xzr, " $d3 ", " $t3 ";\n"
        "lsr " $t3 ", " $d4 ", #32;\n"
        "adcs " $t3 ", " $d4 ", " $t3 ";\n"
        "csetm " $d0 ", cs;\n"
        "orr " $t3 ", " $t3 ", " $d0 ";\n"
        "lsl " $t1 ", " $t3 ", #32;\n"
        "lsr " $t2 ", " $t3 ", #32;\n"
        "adds " $d3 ", " $d3 ", " $t1 ";\n"
        "adc " $d4 ", " $d4 ", " $t2 ";\n"
        "subs " $d0 ", xzr, " $t3 ";\n"
        "sbcs " $t1 ", " $t1 ", xzr;\n"
        "sbc " $t2 ", " $t2 ", xzr;\n"
        "subs " $d0 ", xzr, " $d0 ";\n"
        "sbcs " $d1 ", " $d1 ", " $t1 ";\n"
        "sbcs " $d2 ", " $d2 ", " $t2 ";\n"
        "sbcs " $d3 ", " $d3 ", " $t3 ";\n"
        "sbcs " $d4 ", " $d4 ", " $t3 ";\n"
        "adds " $d0 ", " $d0 ", " $d4 ";\n"
        "mov " $t1 ", #0x00000000ffffffff;\n"
        "and " $t1 ", " $t1 ", " $d4 ";\n"
        "adcs " $d1 ", " $d1 ", " $t1 ";\n"
        "adcs " $d2 ", " $d2 ", xzr;\n"
        "mov " $t1 ", #0xffffffff00000001;\n"
        "and " $t1 ", " $t1 ", " $d4 ";\n"
        "adc " $d3 ", " $d3 ", " $t1
    )}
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
macro_rules! d4 {
    () => {
        "x6"
    };
}

macro_rules! t0 {
    () => {
        "x1"
    };
}
macro_rules! t1 {
    () => {
        "x7"
    };
}
macro_rules! t2 {
    () => {
        "x8"
    };
}
macro_rules! t3 {
    () => {
        "x9"
    };
}

pub(crate) fn bignum_tomont_p256(z: &mut [u64; 4], x: &[u64; 4]) {
    // SAFETY: inline assembly. see [crate::low::inline_assembly_safety] for safety info.
    unsafe {
        core::arch::asm!(

        Q!(Label!("bignum_tomont_p256_alt", 2) ":"),

        Q!("    ldp             " d0!() ", " d1!() ", [x1]"),
        Q!("    ldp             " d2!() ", " d3!() ", [x1, #16]"),

        Q!("    mov             " t0!() ", #0xffffffffffffffff"),
        Q!("    mov             " t1!() ", #0x00000000ffffffff"),
        Q!("    mov             " t3!() ", #0xffffffff00000001"),
        Q!("    subs            " t0!() ", " d0!() ", " t0!()),
        Q!("    sbcs            " t1!() ", " d1!() ", " t1!()),
        Q!("    sbcs            " t2!() ", " d2!() ", xzr"),
        Q!("    sbcs            " t3!() ", " d3!() ", " t3!()),
        Q!("    csel            " d0!() ", " d0!() ", " t0!() ", cc"),
        Q!("    csel            " d1!() ", " d1!() ", " t1!() ", cc"),
        Q!("    csel            " d2!() ", " d2!() ", " t2!() ", cc"),
        Q!("    csel            " d3!() ", " d3!() ", " t3!() ", cc"),

        modstep_p256!(d3!(), d2!(), d1!(), d0!(), d4!(), t1!(), t2!(), t3!()),
        modstep_p256!(d2!(), d1!(), d0!(), d4!(), d3!(), t1!(), t2!(), t3!()),
        modstep_p256!(d1!(), d0!(), d4!(), d3!(), d2!(), t1!(), t2!(), t3!()),
        modstep_p256!(d0!(), d4!(), d3!(), d2!(), d1!(), t1!(), t2!(), t3!()),

        Q!("    stp             " d1!() ", " d2!() ", [x0]"),
        Q!("    stp             " d3!() ", " d4!() ", [x0, #16]"),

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
