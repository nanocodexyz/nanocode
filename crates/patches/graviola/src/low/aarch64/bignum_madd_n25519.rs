#![allow(non_upper_case_globals, unused_macros, unused_imports)]
use crate::low::macros::*;

macro_rules! z {
    () => {
        "x19"
    };
}

macro_rules! q {
    () => {
        "x2"
    };
}
macro_rules! n0 {
    () => {
        "x3"
    };
}
macro_rules! n1 {
    () => {
        "x4"
    };
}
macro_rules! t0 {
    () => {
        "x5"
    };
}
macro_rules! t1 {
    () => {
        "x6"
    };
}
macro_rules! t2 {
    () => {
        "x7"
    };
}

macro_rules! movbig {
    ($nn:expr, $n3:expr, $n2:expr, $n1:expr, $n0:expr) => { Q!(
        "movz " $nn ", " $n0 ";\n"
        "movk " $nn ", " $n1 ", lsl #16;\n"
        "movk " $nn ", " $n2 ", lsl #32;\n"
        "movk " $nn ", " $n3 ", lsl #48"
    )}
}

macro_rules! reduce {
    ($m4:expr, $m3:expr, $m2:expr, $m1:expr, $m0:expr) => { Q!(
        "extr " q!() ", " $m4 ", " $m3 ", #60;\n"
        "and " $m3 ", " $m3 ", #0x0FFFFFFFFFFFFFFF;\n"
        "sub " q!() ", " q!() ", " $m4 ", lsr #60;\n"
        "and " t0!() ", " $m4 ", #0xF000000000000000;\n"
        "add " $m3 ", " $m3 ", " t0!() ";\n"
        "mul " t0!() ", " n0!() ", " q!() ";\n"
        "mul " t1!() ", " n1!() ", " q!() ";\n"
        "umulh " t2!() ", " n0!() ", " q!() ";\n"
        "adds " t1!() ", " t1!() ", " t2!() ";\n"
        "umulh " t2!() ", " n1!() ", " q!() ";\n"
        "adc " t2!() ", " t2!() ", xzr;\n"
        "subs " $m0 ", " $m0 ", " t0!() ";\n"
        "sbcs " $m1 ", " $m1 ", " t1!() ";\n"
        "sbcs " $m2 ", " $m2 ", " t2!() ";\n"
        "sbcs " $m3 ", " $m3 ", xzr;\n"
        "csel " t0!() ", " n0!() ", xzr, cc;\n"
        "csel " t1!() ", " n1!() ", xzr, cc;\n"
        "adds " $m0 ", " $m0 ", " t0!() ";\n"
        "and " t2!() ", " t0!() ", #0x1000000000000000;\n"
        "adcs " $m1 ", " $m1 ", " t1!() ";\n"
        "adcs " $m2 ", " $m2 ", xzr;\n"
        "adc " $m3 ", " $m3 ", " t2!()
    )}
}

macro_rules! reduce0 {
    ($m3:expr, $m2:expr, $m1:expr, $m0:expr) => { Q!(
        "lsr " q!() ", " $m3 ", #60;\n"
        "and " $m3 ", " $m3 ", #0x0FFFFFFFFFFFFFFF;\n"
        "mul " t0!() ", " n0!() ", " q!() ";\n"
        "mul " t1!() ", " n1!() ", " q!() ";\n"
        "umulh " t2!() ", " n0!() ", " q!() ";\n"
        "adds " t1!() ", " t1!() ", " t2!() ";\n"
        "umulh " t2!() ", " n1!() ", " q!() ";\n"
        "adc " t2!() ", " t2!() ", xzr;\n"
        "subs " $m0 ", " $m0 ", " t0!() ";\n"
        "sbcs " $m1 ", " $m1 ", " t1!() ";\n"
        "sbcs " $m2 ", " $m2 ", " t2!() ";\n"
        "sbcs " $m3 ", " $m3 ", xzr;\n"
        "csel " t0!() ", " n0!() ", xzr, cc;\n"
        "csel " t1!() ", " n1!() ", xzr, cc;\n"
        "adds " $m0 ", " $m0 ", " t0!() ";\n"
        "and " t2!() ", " t0!() ", #0x1000000000000000;\n"
        "adcs " $m1 ", " $m1 ", " t1!() ";\n"
        "adcs " $m2 ", " $m2 ", xzr;\n"
        "adc " $m3 ", " $m3 ", " t2!()
    )}
}

pub(crate) fn bignum_madd_n25519(z: &mut [u64; 4], x: &[u64; 4], y: &[u64; 4], c: &[u64; 4]) {
    // SAFETY: inline assembly. see [crate::low::inline_assembly_safety] for safety info.
    unsafe {
        core::arch::asm!(

        Q!("    stp             " "x19, x20, [sp, #-16] !"),

        Q!("    mov             " z!() ", x0"),

        Q!("    ldp             " "x13, x14, [x1]"),
        Q!("    ldp             " "x7, x0, [x2]"),
        Q!("    mul             " "x8, x13, x7"),
        Q!("    umulh           " "x9, x13, x7"),
        Q!("    mul             " "x16, x13, x0"),
        Q!("    umulh           " "x10, x13, x0"),
        Q!("    adds            " "x9, x9, x16"),
        Q!("    ldp             " "x4, x5, [x2, #16]"),
        Q!("    mul             " "x16, x13, x4"),
        Q!("    umulh           " "x11, x13, x4"),
        Q!("    adcs            " "x10, x10, x16"),
        Q!("    mul             " "x16, x13, x5"),
        Q!("    umulh           " "x12, x13, x5"),
        Q!("    adcs            " "x11, x11, x16"),
        Q!("    adc             " "x12, x12, xzr"),
        Q!("    ldp             " "x15, x6, [x3]"),
        Q!("    adds            " "x8, x8, x15"),
        Q!("    adcs            " "x9, x9, x6"),
        Q!("    ldp             " "x15, x6, [x3, #16]"),
        Q!("    adcs            " "x10, x10, x15"),
        Q!("    adcs            " "x11, x11, x6"),
        Q!("    adc             " "x12, x12, xzr"),
        Q!("    ldp             " "x15, x6, [x1, #16]"),
        Q!("    mul             " "x16, x14, x7"),
        Q!("    adds            " "x9, x9, x16"),
        Q!("    mul             " "x16, x14, x0"),
        Q!("    adcs            " "x10, x10, x16"),
        Q!("    mul             " "x16, x14, x4"),
        Q!("    adcs            " "x11, x11, x16"),
        Q!("    mul             " "x16, x14, x5"),
        Q!("    adcs            " "x12, x12, x16"),
        Q!("    umulh           " "x13, x14, x5"),
        Q!("    adc             " "x13, x13, xzr"),
        Q!("    umulh           " "x16, x14, x7"),
        Q!("    adds            " "x10, x10, x16"),
        Q!("    umulh           " "x16, x14, x0"),
        Q!("    adcs            " "x11, x11, x16"),
        Q!("    umulh           " "x16, x14, x4"),
        Q!("    adcs            " "x12, x12, x16"),
        Q!("    adc             " "x13, x13, xzr"),
        Q!("    mul             " "x16, x15, x7"),
        Q!("    adds            " "x10, x10, x16"),
        Q!("    mul             " "x16, x15, x0"),
        Q!("    adcs            " "x11, x11, x16"),
        Q!("    mul             " "x16, x15, x4"),
        Q!("    adcs            " "x12, x12, x16"),
        Q!("    mul             " "x16, x15, x5"),
        Q!("    adcs            " "x13, x13, x16"),
        Q!("    umulh           " "x14, x15, x5"),
        Q!("    adc             " "x14, x14, xzr"),
        Q!("    umulh           " "x16, x15, x7"),
        Q!("    adds            " "x11, x11, x16"),
        Q!("    umulh           " "x16, x15, x0"),
        Q!("    adcs            " "x12, x12, x16"),
        Q!("    umulh           " "x16, x15, x4"),
        Q!("    adcs            " "x13, x13, x16"),
        Q!("    adc             " "x14, x14, xzr"),
        Q!("    mul             " "x16, x6, x7"),
        Q!("    adds            " "x11, x11, x16"),
        Q!("    mul             " "x16, x6, x0"),
        Q!("    adcs            " "x12, x12, x16"),
        Q!("    mul             " "x16, x6, x4"),
        Q!("    adcs            " "x13, x13, x16"),
        Q!("    mul             " "x16, x6, x5"),
        Q!("    adcs            " "x14, x14, x16"),
        Q!("    umulh           " "x15, x6, x5"),
        Q!("    adc             " "x15, x15, xzr"),
        Q!("    umulh           " "x16, x6, x7"),
        Q!("    adds            " "x12, x12, x16"),
        Q!("    umulh           " "x16, x6, x0"),
        Q!("    adcs            " "x13, x13, x16"),
        Q!("    umulh           " "x16, x6, x4"),
        Q!("    adcs            " "x14, x14, x16"),
        Q!("    adc             " "x15, x15, xzr"),

        movbig!(n0!(), "#0x5812", "#0x631a", "#0x5cf5", "#0xd3ed"),
        movbig!(n1!(), "#0x14de", "#0xf9de", "#0xa2f7", "#0x9cd6"),

        reduce0!("x15", "x14", "x13", "x12"),
        reduce!("x15", "x14", "x13", "x12", "x11"),
        reduce!("x14", "x13", "x12", "x11", "x10"),
        reduce!("x13", "x12", "x11", "x10", "x9"),
        reduce!("x12", "x11", "x10", "x9", "x8"),

        Q!("    stp             " "x8, x9, [" z!() "]"),
        Q!("    stp             " "x10, x11, [" z!() ", #16]"),

        Q!("    ldp             " "x19, x20, [sp], #16"),
        inout("x0") z.as_mut_ptr() => _,
        inout("x1") x.as_ptr() => _,
        inout("x2") y.as_ptr() => _,
        inout("x3") c.as_ptr() => _,
        out("x10") _,
        out("x11") _,
        out("x12") _,
        out("x13") _,
        out("x14") _,
        out("x15") _,
        out("x16") _,
        out("x20") _,
        out("x4") _,
        out("x5") _,
        out("x6") _,
        out("x7") _,
        out("x8") _,
        out("x9") _,
            )
    };
}
