#![allow(non_upper_case_globals, unused_macros, unused_imports)]
use crate::low::macros::*;

macro_rules! N {
    () => {
        "8"
    };
}

macro_rules! y {
    () => {
        "sp, #0"
    };
}
macro_rules! s { () => { Q!("sp, # (4 * " N!() ")") } }
macro_rules! t { () => { Q!("sp, # (8 * " N!() ")") } }
macro_rules! u { () => { Q!("sp, # (12 * " N!() ")") } }
macro_rules! v { () => { Q!("sp, # (16 * " N!() ")") } }
macro_rules! w { () => { Q!("sp, # (20 * " N!() ")") } }

macro_rules! res {
    () => {
        "x19"
    };
}
macro_rules! sgnbit {
    () => {
        "x20"
    };
}
macro_rules! badun {
    () => {
        "x21"
    };
}

macro_rules! NSPACE { () => { Q!("24 * " N!()) } }

macro_rules! movbig {
    ($nn:expr, $n3:expr, $n2:expr, $n1:expr, $n0:expr) => { Q!(
        "movz " $nn ", " $n0 ";\n"
        "movk " $nn ", " $n1 ", lsl #16;\n"
        "movk " $nn ", " $n2 ", lsl #32;\n"
        "movk " $nn ", " $n3 ", lsl #48"
    )}
}

macro_rules! mulp {
    ($dest:expr, $src1:expr, $src2:expr) => { Q!(
        "add x0, " $dest ";\n"
        "add x1, " $src1 ";\n"
        "add x2, " $src2 ";\n"
        "bl " Label!("Ledwards25519_decode_alt_mul_p25519", 3, After)
    )}
}

macro_rules! nsqr {
    ($dest:expr, $n:expr, $src:expr) => { Q!(
        "add x0, " $dest ";\n"
        "mov x1, " $n ";\n"
        "add x2, " $src ";\n"
        "bl " Label!("Ledwards25519_decode_alt_nsqr_p25519", 4, After)
    )}
}

pub(crate) fn edwards25519_decode(z: &mut [u64; 8], c: &[u8; 32]) -> bool {
    let ret: u64;
    // SAFETY: inline assembly. see [crate::low::inline_assembly_safety] for safety info.
    unsafe {
        core::arch::asm!(

        Q!("    stp             " "x19, x20, [sp, #-16] !"),
        Q!("    stp             " "x21, x30, [sp, #-16] !"),
        Q!("    sub             " "sp, sp, # (" NSPACE!() "+ 0)"),

        Q!("    mov             " res!() ", x0"),

        Q!("    ldrb            " "w0, [x1]"),
        Q!("    lsl             " "x4, x0, #56"),
        Q!("    ldrb            " "w0, [x1, #1]"),
        Q!("    extr            " "x4, x0, x4, #8"),
        Q!("    ldrb            " "w0, [x1, #2]"),
        Q!("    extr            " "x4, x0, x4, #8"),
        Q!("    ldrb            " "w0, [x1, #3]"),
        Q!("    extr            " "x4, x0, x4, #8"),
        Q!("    ldrb            " "w0, [x1, #4]"),
        Q!("    extr            " "x4, x0, x4, #8"),
        Q!("    ldrb            " "w0, [x1, #5]"),
        Q!("    extr            " "x4, x0, x4, #8"),
        Q!("    ldrb            " "w0, [x1, #6]"),
        Q!("    extr            " "x4, x0, x4, #8"),
        Q!("    ldrb            " "w0, [x1, #7]"),
        Q!("    extr            " "x4, x0, x4, #8"),

        Q!("    ldrb            " "w0, [x1, #8]"),
        Q!("    lsl             " "x5, x0, #56"),
        Q!("    ldrb            " "w0, [x1, #9]"),
        Q!("    extr            " "x5, x0, x5, #8"),
        Q!("    ldrb            " "w0, [x1, #10]"),
        Q!("    extr            " "x5, x0, x5, #8"),
        Q!("    ldrb            " "w0, [x1, #11]"),
        Q!("    extr            " "x5, x0, x5, #8"),
        Q!("    ldrb            " "w0, [x1, #12]"),
        Q!("    extr            " "x5, x0, x5, #8"),
        Q!("    ldrb            " "w0, [x1, #13]"),
        Q!("    extr            " "x5, x0, x5, #8"),
        Q!("    ldrb            " "w0, [x1, #14]"),
        Q!("    extr            " "x5, x0, x5, #8"),
        Q!("    ldrb            " "w0, [x1, #15]"),
        Q!("    extr            " "x5, x0, x5, #8"),

        Q!("    ldrb            " "w0, [x1, #16]"),
        Q!("    lsl             " "x6, x0, #56"),
        Q!("    ldrb            " "w0, [x1, #17]"),
        Q!("    extr            " "x6, x0, x6, #8"),
        Q!("    ldrb            " "w0, [x1, #18]"),
        Q!("    extr            " "x6, x0, x6, #8"),
        Q!("    ldrb            " "w0, [x1, #19]"),
        Q!("    extr            " "x6, x0, x6, #8"),
        Q!("    ldrb            " "w0, [x1, #20]"),
        Q!("    extr            " "x6, x0, x6, #8"),
        Q!("    ldrb            " "w0, [x1, #21]"),
        Q!("    extr            " "x6, x0, x6, #8"),
        Q!("    ldrb            " "w0, [x1, #22]"),
        Q!("    extr            " "x6, x0, x6, #8"),
        Q!("    ldrb            " "w0, [x1, #23]"),
        Q!("    extr            " "x6, x0, x6, #8"),

        Q!("    ldrb            " "w0, [x1, #24]"),
        Q!("    lsl             " "x7, x0, #56"),
        Q!("    ldrb            " "w0, [x1, #25]"),
        Q!("    extr            " "x7, x0, x7, #8"),
        Q!("    ldrb            " "w0, [x1, #26]"),
        Q!("    extr            " "x7, x0, x7, #8"),
        Q!("    ldrb            " "w0, [x1, #27]"),
        Q!("    extr            " "x7, x0, x7, #8"),
        Q!("    ldrb            " "w0, [x1, #28]"),
        Q!("    extr            " "x7, x0, x7, #8"),
        Q!("    ldrb            " "w0, [x1, #29]"),
        Q!("    extr            " "x7, x0, x7, #8"),
        Q!("    ldrb            " "w0, [x1, #30]"),
        Q!("    extr            " "x7, x0, x7, #8"),
        Q!("    ldrb            " "w0, [x1, #31]"),
        Q!("    extr            " "x7, x0, x7, #8"),

        Q!("    stp             " "x4, x5, [" y!() "]"),
        Q!("    lsr             " sgnbit!() ", x7, #63"),
        Q!("    and             " "x7, x7, #0x7FFFFFFFFFFFFFFF"),
        Q!("    stp             " "x6, x7, [" y!() "+ 16]"),

        Q!("    adds            " "xzr, x4, #19"),
        Q!("    adcs            " "xzr, x5, xzr"),
        Q!("    adcs            " "xzr, x6, xzr"),
        Q!("    adcs            " "xzr, x7, xzr"),
        Q!("    cset            " badun!() ", mi"),

        nsqr!(v!(), "1", y!()),
        Q!("    ldp             " "x0, x1, [" v!() "]"),
        Q!("    ldp             " "x2, x3, [" v!() "+ 16]"),
        Q!("    mov             " "x4, #0x8000000000000000"),
        Q!("    subs            " "x0, x0, #20"),
        Q!("    sbcs            " "x1, x1, xzr"),
        Q!("    sbcs            " "x2, x2, xzr"),
        Q!("    sbc             " "x3, x3, x4"),
        Q!("    stp             " "x0, x1, [" u!() "]"),
        Q!("    stp             " "x2, x3, [" u!() "+ 16]"),

        movbig!("x0", "#0x75eb", "#0x4dca", "#0x1359", "#0x78a3"),
        movbig!("x1", "#0x0070", "#0x0a4d", "#0x4141", "#0xd8ab"),
        movbig!("x2", "#0x8cc7", "#0x4079", "#0x7779", "#0xe898"),
        movbig!("x3", "#0x5203", "#0x6cee", "#0x2b6f", "#0xfe73"),
        Q!("    stp             " "x0, x1, [" w!() "]"),
        Q!("    stp             " "x2, x3, [" w!() "+ 16]"),
        mulp!(v!(), w!(), v!()),
        Q!("    ldp             " "x0, x1, [" v!() "]"),
        Q!("    ldp             " "x2, x3, [" v!() "+ 16]"),
        Q!("    adds            " "x0, x0, #1"),
        Q!("    adcs            " "x1, x1, xzr"),
        Q!("    adcs            " "x2, x2, xzr"),
        Q!("    adcs            " "x3, x3, xzr"),
        Q!("    stp             " "x0, x1, [" v!() "]"),
        Q!("    stp             " "x2, x3, [" v!() "+ 16]"),

        mulp!(w!(), u!(), v!()),

        nsqr!(t!(), "1", w!()),
        mulp!(t!(), t!(), w!()),
        nsqr!(s!(), "2", t!()),
        mulp!(t!(), s!(), t!()),
        nsqr!(s!(), "1", t!()),
        mulp!(v!(), s!(), w!()),
        nsqr!(s!(), "5", v!()),
        mulp!(t!(), s!(), v!()),
        nsqr!(s!(), "10", t!()),
        mulp!(t!(), s!(), t!()),
        nsqr!(s!(), "5", t!()),
        mulp!(v!(), s!(), v!()),
        nsqr!(s!(), "25", v!()),
        mulp!(t!(), s!(), v!()),
        nsqr!(s!(), "50", t!()),
        mulp!(t!(), s!(), t!()),
        nsqr!(s!(), "25", t!()),
        mulp!(v!(), s!(), v!()),
        nsqr!(s!(), "125", v!()),
        mulp!(v!(), s!(), v!()),
        nsqr!(s!(), "2", v!()),
        mulp!(s!(), s!(), w!()),

        nsqr!(v!(), "1", s!()),
        mulp!(v!(), v!(), w!()),

        mulp!(s!(), u!(), s!()),
        movbig!("x0", "#0xc4ee", "#0x1b27", "#0x4a0e", "#0xa0b0"),
        movbig!("x1", "#0x2f43", "#0x1806", "#0xad2f", "#0xe478"),
        movbig!("x2", "#0x2b4d", "#0x0099", "#0x3dfb", "#0xd7a7"),
        movbig!("x3", "#0x2b83", "#0x2480", "#0x4fc1", "#0xdf0b"),
        Q!("    stp             " "x0, x1, [" t!() "]"),
        Q!("    stp             " "x2, x3, [" t!() "+ 16]"),
        mulp!(t!(), s!(), t!()),

        Q!("    ldp             " "x0, x1, [" v!() "]"),
        Q!("    ldp             " "x2, x3, [" v!() "+ 16]"),
        Q!("    bic             " "x4, x0, #1"),
        Q!("    orr             " "x4, x4, x1"),
        Q!("    orr             " "x5, x2, x3"),
        Q!("    orr             " "x4, x4, x5"),

        Q!("    add             " "x0, x0, #20"),
        Q!("    add             " "x1, x1, #1"),
        Q!("    orr             " "x0, x0, x1"),
        Q!("    add             " "x2, x2, #1"),
        Q!("    eor             " "x3, x3, #0x7FFFFFFFFFFFFFFF"),
        Q!("    orr             " "x2, x2, x3"),
        Q!("    orr             " "x0, x0, x2"),

        Q!("    cmp             " "x4, xzr"),
        Q!("    ldp             " "x10, x11, [" s!() "]"),
        Q!("    ldp             " "x14, x15, [" t!() "]"),
        Q!("    csel            " "x10, x10, x14, eq"),
        Q!("    csel            " "x11, x11, x15, eq"),
        Q!("    ldp             " "x12, x13, [" s!() "+ 16]"),
        Q!("    ldp             " "x16, x17, [" t!() "+ 16]"),
        Q!("    csel            " "x12, x12, x16, eq"),
        Q!("    csel            " "x13, x13, x17, eq"),
        Q!("    stp             " "x10, x11, [" s!() "]"),
        Q!("    stp             " "x12, x13, [" s!() "+ 16]"),

        Q!("    ccmp            " "x0, xzr, 4, ne"),
        Q!("    cset            " "x0, ne"),
        Q!("    orr             " badun!() ", " badun!() ", x0"),

        Q!("    ldp             " "x0, x1, [" s!() "]"),
        Q!("    ldp             " "x2, x3, [" s!() "+ 16]"),
        Q!("    mov             " "x4, #-19"),
        Q!("    subs            " "x4, x4, x0"),
        Q!("    mov             " "x6, #-1"),
        Q!("    sbcs            " "x5, x6, x1"),
        Q!("    sbcs            " "x6, x6, x2"),
        Q!("    mov             " "x7, #0x7FFFFFFFFFFFFFFF"),
        Q!("    sbc             " "x7, x7, x3"),

        Q!("    and             " "x9, x0, #1"),
        Q!("    eor             " sgnbit!() ", x9, " sgnbit!()),
        Q!("    orr             " "x8, x0, x1"),
        Q!("    orr             " "x9, x2, x3"),
        Q!("    orr             " "x8, x8, x9"),
        Q!("    orr             " "x10, " badun!() ", " sgnbit!()),
        Q!("    cmp             " "x8, xzr"),
        Q!("    csel            " badun!() ", x10, " badun!() ", eq"),
        Q!("    ccmp            " sgnbit!() ", xzr, #4, ne"),

        Q!("    csel            " "x0, x0, x4, eq"),
        Q!("    csel            " "x1, x1, x5, eq"),
        Q!("    csel            " "x2, x2, x6, eq"),
        Q!("    csel            " "x3, x3, x7, eq"),
        Q!("    ldp             " "x8, x9, [" y!() "]"),
        Q!("    ldp             " "x10, x11, [" y!() "+ 16]"),

        Q!("    stp             " "x0, x1, [" res!() "]"),
        Q!("    stp             " "x2, x3, [" res!() ", #16]"),
        Q!("    stp             " "x8, x9, [" res!() ", #32]"),
        Q!("    stp             " "x10, x11, [" res!() ", #48]"),

        Q!("    mov             " "x0, " badun!()),

        Q!("    add             " "sp, sp, # (" NSPACE!() "+ 0)"),

        Q!("    ldp             " "x21, x30, [sp], #16"),
        Q!("    ldp             " "x19, x20, [sp], #16"),
        Q!("    b               " Label!("hoist_finish", 2, After)),

        Q!(Label!("Ledwards25519_decode_alt_mul_p25519", 3) ":"),

        Q!("    ldp             " "x3, x4, [x1]"),
        Q!("    ldp             " "x7, x8, [x2]"),
        Q!("    mul             " "x12, x3, x7"),
        Q!("    umulh           " "x13, x3, x7"),
        Q!("    mul             " "x11, x3, x8"),
        Q!("    umulh           " "x14, x3, x8"),
        Q!("    adds            " "x13, x13, x11"),
        Q!("    ldp             " "x9, x10, [x2, #16]"),
        Q!("    mul             " "x11, x3, x9"),
        Q!("    umulh           " "x15, x3, x9"),
        Q!("    adcs            " "x14, x14, x11"),
        Q!("    mul             " "x11, x3, x10"),
        Q!("    umulh           " "x16, x3, x10"),
        Q!("    adcs            " "x15, x15, x11"),
        Q!("    adc             " "x16, x16, xzr"),
        Q!("    ldp             " "x5, x6, [x1, #16]"),
        Q!("    mul             " "x11, x4, x7"),
        Q!("    adds            " "x13, x13, x11"),
        Q!("    mul             " "x11, x4, x8"),
        Q!("    adcs            " "x14, x14, x11"),
        Q!("    mul             " "x11, x4, x9"),
        Q!("    adcs            " "x15, x15, x11"),
        Q!("    mul             " "x11, x4, x10"),
        Q!("    adcs            " "x16, x16, x11"),
        Q!("    umulh           " "x3, x4, x10"),
        Q!("    adc             " "x3, x3, xzr"),
        Q!("    umulh           " "x11, x4, x7"),
        Q!("    adds            " "x14, x14, x11"),
        Q!("    umulh           " "x11, x4, x8"),
        Q!("    adcs            " "x15, x15, x11"),
        Q!("    umulh           " "x11, x4, x9"),
        Q!("    adcs            " "x16, x16, x11"),
        Q!("    adc             " "x3, x3, xzr"),
        Q!("    mul             " "x11, x5, x7"),
        Q!("    adds            " "x14, x14, x11"),
        Q!("    mul             " "x11, x5, x8"),
        Q!("    adcs            " "x15, x15, x11"),
        Q!("    mul             " "x11, x5, x9"),
        Q!("    adcs            " "x16, x16, x11"),
        Q!("    mul             " "x11, x5, x10"),
        Q!("    adcs            " "x3, x3, x11"),
        Q!("    umulh           " "x4, x5, x10"),
        Q!("    adc             " "x4, x4, xzr"),
        Q!("    umulh           " "x11, x5, x7"),
        Q!("    adds            " "x15, x15, x11"),
        Q!("    umulh           " "x11, x5, x8"),
        Q!("    adcs            " "x16, x16, x11"),
        Q!("    umulh           " "x11, x5, x9"),
        Q!("    adcs            " "x3, x3, x11"),
        Q!("    adc             " "x4, x4, xzr"),
        Q!("    mul             " "x11, x6, x7"),
        Q!("    adds            " "x15, x15, x11"),
        Q!("    mul             " "x11, x6, x8"),
        Q!("    adcs            " "x16, x16, x11"),
        Q!("    mul             " "x11, x6, x9"),
        Q!("    adcs            " "x3, x3, x11"),
        Q!("    mul             " "x11, x6, x10"),
        Q!("    adcs            " "x4, x4, x11"),
        Q!("    umulh           " "x5, x6, x10"),
        Q!("    adc             " "x5, x5, xzr"),
        Q!("    umulh           " "x11, x6, x7"),
        Q!("    adds            " "x16, x16, x11"),
        Q!("    umulh           " "x11, x6, x8"),
        Q!("    adcs            " "x3, x3, x11"),
        Q!("    umulh           " "x11, x6, x9"),
        Q!("    adcs            " "x4, x4, x11"),
        Q!("    adc             " "x5, x5, xzr"),
        Q!("    mov             " "x7, #38"),
        Q!("    mul             " "x11, x7, x16"),
        Q!("    umulh           " "x9, x7, x16"),
        Q!("    adds            " "x12, x12, x11"),
        Q!("    mul             " "x11, x7, x3"),
        Q!("    umulh           " "x3, x7, x3"),
        Q!("    adcs            " "x13, x13, x11"),
        Q!("    mul             " "x11, x7, x4"),
        Q!("    umulh           " "x4, x7, x4"),
        Q!("    adcs            " "x14, x14, x11"),
        Q!("    mul             " "x11, x7, x5"),
        Q!("    umulh           " "x5, x7, x5"),
        Q!("    adcs            " "x15, x15, x11"),
        Q!("    cset            " "x16, hs"),
        Q!("    adds            " "x15, x15, x4"),
        Q!("    adc             " "x16, x16, x5"),
        Q!("    cmn             " "x15, x15"),
        Q!("    orr             " "x15, x15, #0x8000000000000000"),
        Q!("    adc             " "x8, x16, x16"),
        Q!("    mov             " "x7, #19"),
        Q!("    madd            " "x11, x7, x8, x7"),
        Q!("    adds            " "x12, x12, x11"),
        Q!("    adcs            " "x13, x13, x9"),
        Q!("    adcs            " "x14, x14, x3"),
        Q!("    adcs            " "x15, x15, xzr"),
        Q!("    csel            " "x7, x7, xzr, lo"),
        Q!("    subs            " "x12, x12, x7"),
        Q!("    sbcs            " "x13, x13, xzr"),
        Q!("    sbcs            " "x14, x14, xzr"),
        Q!("    sbc             " "x15, x15, xzr"),
        Q!("    and             " "x15, x15, #0x7fffffffffffffff"),
        Q!("    stp             " "x12, x13, [x0]"),
        Q!("    stp             " "x14, x15, [x0, #16]"),
        Q!("    ret             " ),

        Q!(Label!("Ledwards25519_decode_alt_nsqr_p25519", 4) ":"),

        Q!("    ldp             " "x6, x3, [x2]"),
        Q!("    ldp             " "x4, x5, [x2, #16]"),
        Q!("    mov             " "x2, x6"),

        Q!(Label!("Ledwards25519_decode_alt_loop", 5) ":"),
        Q!("    mul             " "x9, x2, x3"),
        Q!("    umulh           " "x10, x2, x3"),
        Q!("    mul             " "x11, x2, x5"),
        Q!("    umulh           " "x12, x2, x5"),
        Q!("    mul             " "x7, x2, x4"),
        Q!("    umulh           " "x6, x2, x4"),
        Q!("    adds            " "x10, x10, x7"),
        Q!("    adcs            " "x11, x11, x6"),
        Q!("    mul             " "x7, x3, x4"),
        Q!("    umulh           " "x6, x3, x4"),
        Q!("    adc             " "x6, x6, xzr"),
        Q!("    adds            " "x11, x11, x7"),
        Q!("    mul             " "x13, x4, x5"),
        Q!("    umulh           " "x14, x4, x5"),
        Q!("    adcs            " "x12, x12, x6"),
        Q!("    mul             " "x7, x3, x5"),
        Q!("    umulh           " "x6, x3, x5"),
        Q!("    adc             " "x6, x6, xzr"),
        Q!("    adds            " "x12, x12, x7"),
        Q!("    adcs            " "x13, x13, x6"),
        Q!("    adc             " "x14, x14, xzr"),
        Q!("    adds            " "x9, x9, x9"),
        Q!("    adcs            " "x10, x10, x10"),
        Q!("    adcs            " "x11, x11, x11"),
        Q!("    adcs            " "x12, x12, x12"),
        Q!("    adcs            " "x13, x13, x13"),
        Q!("    adcs            " "x14, x14, x14"),
        Q!("    cset            " "x6, hs"),
        Q!("    umulh           " "x7, x2, x2"),
        Q!("    mul             " "x8, x2, x2"),
        Q!("    adds            " "x9, x9, x7"),
        Q!("    mul             " "x7, x3, x3"),
        Q!("    adcs            " "x10, x10, x7"),
        Q!("    umulh           " "x7, x3, x3"),
        Q!("    adcs            " "x11, x11, x7"),
        Q!("    mul             " "x7, x4, x4"),
        Q!("    adcs            " "x12, x12, x7"),
        Q!("    umulh           " "x7, x4, x4"),
        Q!("    adcs            " "x13, x13, x7"),
        Q!("    mul             " "x7, x5, x5"),
        Q!("    adcs            " "x14, x14, x7"),
        Q!("    umulh           " "x7, x5, x5"),
        Q!("    adc             " "x6, x6, x7"),
        Q!("    mov             " "x3, #38"),
        Q!("    mul             " "x7, x3, x12"),
        Q!("    umulh           " "x4, x3, x12"),
        Q!("    adds            " "x8, x8, x7"),
        Q!("    mul             " "x7, x3, x13"),
        Q!("    umulh           " "x13, x3, x13"),
        Q!("    adcs            " "x9, x9, x7"),
        Q!("    mul             " "x7, x3, x14"),
        Q!("    umulh           " "x14, x3, x14"),
        Q!("    adcs            " "x10, x10, x7"),
        Q!("    mul             " "x7, x3, x6"),
        Q!("    umulh           " "x6, x3, x6"),
        Q!("    adcs            " "x11, x11, x7"),
        Q!("    cset            " "x12, hs"),
        Q!("    adds            " "x11, x11, x14"),
        Q!("    adc             " "x12, x12, x6"),
        Q!("    cmn             " "x11, x11"),
        Q!("    bic             " "x11, x11, #0x8000000000000000"),
        Q!("    adc             " "x2, x12, x12"),
        Q!("    mov             " "x3, #0x13"),
        Q!("    mul             " "x7, x3, x2"),
        Q!("    adds            " "x2, x8, x7"),
        Q!("    adcs            " "x3, x9, x4"),
        Q!("    adcs            " "x4, x10, x13"),
        Q!("    adc             " "x5, x11, xzr"),

        Q!("    subs            " "x1, x1, #1"),
        Q!("    bne             " Label!("Ledwards25519_decode_alt_loop", 5, Before)),

        Q!("    adds            " "x6, x2, #19"),
        Q!("    adcs            " "x7, x3, xzr"),
        Q!("    adcs            " "x8, x4, xzr"),
        Q!("    adcs            " "x9, x5, xzr"),

        Q!("    csel            " "x2, x2, x6, pl"),
        Q!("    csel            " "x3, x3, x7, pl"),
        Q!("    csel            " "x4, x4, x8, pl"),
        Q!("    csel            " "x5, x5, x9, pl"),
        Q!("    bic             " "x5, x5, #0x8000000000000000"),

        Q!("    stp             " "x2, x3, [x0]"),
        Q!("    stp             " "x4, x5, [x0, #16]"),
        Q!("    ret             " ),
        Q!(Label!("hoist_finish", 2) ":"),
        inout("x0") z.as_mut_ptr() => ret,
        inout("x1") c.as_ptr() => _,
        out("x10") _,
        out("x11") _,
        out("x12") _,
        out("x13") _,
        out("x14") _,
        out("x15") _,
        out("x16") _,
        out("x17") _,
        out("x2") _,
        out("x20") _,
        out("x21") _,
        out("x3") _,
        out("x30") _,
        out("x4") _,
        out("x5") _,
        out("x6") _,
        out("x7") _,
        out("x8") _,
        out("x9") _,
            )
    };
    ret == 0
}
