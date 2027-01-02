#![allow(non_upper_case_globals, unused_macros, unused_imports)]
use crate::low::macros::*;

macro_rules! k {
    () => {
        "x0"
    };
}
macro_rules! z {
    () => {
        "x1"
    };
}
macro_rules! m {
    () => {
        "x2"
    };
}
macro_rules! t {
    () => {
        "x3"
    };
}

macro_rules! i {
    () => {
        "x4"
    };
}
macro_rules! w {
    () => {
        "x4"
    };
}
macro_rules! j {
    () => {
        "x5"
    };
}
macro_rules! h {
    () => {
        "x6"
    };
}
macro_rules! a {
    () => {
        "x7"
    };
}
macro_rules! l {
    () => {
        "x8"
    };
}
macro_rules! c {
    () => {
        "x9"
    };
}
macro_rules! b {
    () => {
        "x10"
    };
}
macro_rules! d {
    () => {
        "x11"
    };
}

macro_rules! r {
    () => {
        "x10"
    };
}
macro_rules! q {
    () => {
        "x11"
    };
}

pub(crate) fn bignum_montifier(z: &mut [u64], m: &[u64], t: &mut [u64]) {
    debug_assert!(z.len() == m.len());
    debug_assert!(z.len() <= t.len());
    // SAFETY: inline assembly. see [crate::low::inline_assembly_safety] for safety info.
    unsafe {
        core::arch::asm!(

        Q!("    cbz             " k!() ", " Label!("Lbignum_montifier_end", 2, After)),

        Q!("    mov             " i!() ", xzr"),
        Q!(Label!("Lbignum_montifier_copyinloop", 3) ":"),
        Q!("    ldr             " c!() ", [" m!() ", " i!() ", lsl #3]"),
        Q!("    str             " c!() ", [" t!() ", " i!() ", lsl #3]"),
        Q!("    add             " i!() ", " i!() ", #1"),
        Q!("    cmp             " i!() ", " k!()),
        Q!("    bcc             " Label!("Lbignum_montifier_copyinloop", 3, Before)),

        Q!("    subs            " i!() ", " k!() ", #1"),
        Q!("    beq             " Label!("Lbignum_montifier_normalized", 4, After)),
        Q!(Label!("Lbignum_montifier_normloop", 5) ":"),
        Q!("    mov             " j!() ", xzr"),
        Q!("    cmp             " c!() ", xzr"),
        Q!("    mov             " a!() ", xzr"),
        Q!(Label!("Lbignum_montifier_shufloop", 6) ":"),
        Q!("    mov             " c!() ", " a!()),
        Q!("    ldr             " a!() ", [" t!() ", " j!() ", lsl #3]"),
        Q!("    csel            " c!() ", " c!() ", " a!() ", eq"),
        Q!("    str             " c!() ", [" t!() ", " j!() ", lsl #3]"),
        Q!("    add             " j!() ", " j!() ", #1"),
        Q!("    sub             " d!() ", " j!() ", " k!()),
        Q!("    cbnz            " d!() ", " Label!("Lbignum_montifier_shufloop", 6, Before)),
        Q!("    subs            " i!() ", " i!() ", #1"),
        Q!("    bne             " Label!("Lbignum_montifier_normloop", 5, Before)),

        Q!(Label!("Lbignum_montifier_normalized", 4) ":"),
        Q!("    clz             " c!() ", " c!()),

        Q!("    mov             " b!() ", xzr"),
        Q!("    mov             " i!() ", xzr"),
        Q!("    ands            " "xzr, " c!() ", #63"),
        Q!("    csetm           " l!() ", ne"),
        Q!("    neg             " d!() ", " c!()),
        Q!(Label!("Lbignum_montifier_bitloop", 7) ":"),
        Q!("    ldr             " j!() ", [" t!() ", " i!() ", lsl #3]"),
        Q!("    lsl             " a!() ", " j!() ", " c!()),
        Q!("    orr             " a!() ", " a!() ", " b!()),
        Q!("    lsr             " b!() ", " j!() ", " d!()),
        Q!("    and             " b!() ", " b!() ", " l!()),
        Q!("    str             " a!() ", [" t!() ", " i!() ", lsl #3]"),
        Q!("    add             " i!() ", " i!() ", #1"),
        Q!("    cmp             " i!() ", " k!()),
        Q!("    bcc             " Label!("Lbignum_montifier_bitloop", 7, Before)),

        Q!("    sub             " h!() ", " k!() ", #1"),
        Q!("    ldr             " h!() ", [" t!() ", " h!() ", lsl #3]"),
        Q!("    mov             " q!() ", #1"),
        Q!("    neg             " r!() ", " h!()),
        Q!("    mov             " i!() ", #62"),
        Q!(Label!("Lbignum_montifier_estloop", 8) ":"),
        Q!("    add             " q!() ", " q!() ", " q!()),
        Q!("    mov             " a!() ", " h!()),
        Q!("    sub             " a!() ", " a!() ", " r!()),
        Q!("    cmp             " r!() ", " a!()),
        Q!("    csetm           " a!() ", cs"),
        Q!("    sub             " q!() ", " q!() ", " a!()),
        Q!("    add             " r!() ", " r!() ", " r!()),
        Q!("    and             " a!() ", " a!() ", " h!()),
        Q!("    sub             " r!() ", " r!() ", " a!()),
        Q!("    subs            " i!() ", " i!() ", #1"),
        Q!("    bne             " Label!("Lbignum_montifier_estloop", 8, Before)),

        Q!("    cmp             " r!() ", " h!()),
        Q!("    csinc           " q!() ", " q!() ", " q!() ", ne"),

        Q!("    mov             " c!() ", xzr"),
        Q!("    adds            " i!() ", xzr, xzr"),
        Q!(Label!("Lbignum_montifier_mulloop", 9) ":"),
        Q!("    ldr             " a!() ", [" t!() ", " i!() ", lsl #3]"),
        Q!("    mul             " l!() ", " q!() ", " a!()),
        Q!("    adcs            " l!() ", " l!() ", " c!()),
        Q!("    umulh           " c!() ", " q!() ", " a!()),
        Q!("    str             " l!() ", [" z!() ", " i!() ", lsl #3]"),
        Q!("    add             " i!() ", " i!() ", #1"),
        Q!("    sub             " a!() ", " i!() ", " k!()),
        Q!("    cbnz            " a!() ", " Label!("Lbignum_montifier_mulloop", 9, Before)),

        Q!("    adc             " c!() ", " c!() ", xzr"),
        Q!("    mov             " a!() ", #0x4000000000000000"),
        Q!("    subs            " c!() ", " c!() ", " a!()),
        Q!("    csetm           " q!() ", cs"),

        Q!("    subs            " i!() ", xzr, xzr"),
        Q!(Label!("Lbignum_montifier_remloop", 12) ":"),
        Q!("    ldr             " a!() ", [" t!() ", " i!() ", lsl #3]"),
        Q!("    ldr             " b!() ", [" z!() ", " i!() ", lsl #3]"),
        Q!("    and             " a!() ", " a!() ", " q!()),
        Q!("    sbcs            " a!() ", " a!() ", " b!()),
        Q!("    str             " a!() ", [" z!() ", " i!() ", lsl #3]"),
        Q!("    add             " i!() ", " i!() ", #1"),
        Q!("    sub             " a!() ", " i!() ", " k!()),
        Q!("    cbnz            " a!() ", " Label!("Lbignum_montifier_remloop", 12, Before)),

        Q!("    mov             " c!() ", xzr"),
        Q!("    subs            " j!() ", xzr, xzr"),
        Q!(Label!("Lbignum_montifier_dubloop1", 13) ":"),
        Q!("    ldr             " a!() ", [" z!() ", " j!() ", lsl #3]"),
        Q!("    extr            " c!() ", " a!() ", " c!() ", #63"),
        Q!("    ldr             " b!() ", [" t!() ", " j!() ", lsl #3]"),
        Q!("    sbcs            " c!() ", " c!() ", " b!()),
        Q!("    str             " c!() ", [" z!() ", " j!() ", lsl #3]"),
        Q!("    mov             " c!() ", " a!()),
        Q!("    add             " j!() ", " j!() ", #1"),
        Q!("    sub             " a!() ", " j!() ", " k!()),
        Q!("    cbnz            " a!() ", " Label!("Lbignum_montifier_dubloop1", 13, Before)),
        Q!("    lsr             " c!() ", " c!() ", #63"),
        Q!("    sbc             " c!() ", " c!() ", xzr"),
        Q!("    adds            " j!() ", xzr, xzr"),
        Q!(Label!("Lbignum_montifier_corrloop1", 14) ":"),
        Q!("    ldr             " a!() ", [" z!() ", " j!() ", lsl #3]"),
        Q!("    ldr             " b!() ", [" t!() ", " j!() ", lsl #3]"),
        Q!("    and             " b!() ", " b!() ", " c!()),
        Q!("    adcs            " a!() ", " a!() ", " b!()),
        Q!("    str             " a!() ", [" z!() ", " j!() ", lsl #3]"),
        Q!("    add             " j!() ", " j!() ", #1"),
        Q!("    sub             " a!() ", " j!() ", " k!()),
        Q!("    cbnz            " a!() ", " Label!("Lbignum_montifier_corrloop1", 14, Before)),

        Q!("    mov             " c!() ", xzr"),
        Q!("    subs            " j!() ", xzr, xzr"),
        Q!(Label!("Lbignum_montifier_dubloop2", 15) ":"),
        Q!("    ldr             " a!() ", [" z!() ", " j!() ", lsl #3]"),
        Q!("    extr            " c!() ", " a!() ", " c!() ", #63"),
        Q!("    ldr             " b!() ", [" t!() ", " j!() ", lsl #3]"),
        Q!("    sbcs            " c!() ", " c!() ", " b!()),
        Q!("    str             " c!() ", [" z!() ", " j!() ", lsl #3]"),
        Q!("    mov             " c!() ", " a!()),
        Q!("    add             " j!() ", " j!() ", #1"),
        Q!("    sub             " a!() ", " j!() ", " k!()),
        Q!("    cbnz            " a!() ", " Label!("Lbignum_montifier_dubloop2", 15, Before)),
        Q!("    lsr             " c!() ", " c!() ", #63"),
        Q!("    sbc             " c!() ", " c!() ", xzr"),
        Q!("    adds            " j!() ", xzr, xzr"),
        Q!(Label!("Lbignum_montifier_corrloop2", 16) ":"),
        Q!("    ldr             " a!() ", [" z!() ", " j!() ", lsl #3]"),
        Q!("    ldr             " b!() ", [" t!() ", " j!() ", lsl #3]"),
        Q!("    and             " b!() ", " b!() ", " c!()),
        Q!("    adcs            " a!() ", " a!() ", " b!()),
        Q!("    str             " a!() ", [" z!() ", " j!() ", lsl #3]"),
        Q!("    str             " a!() ", [" t!() ", " j!() ", lsl #3]"),
        Q!("    add             " j!() ", " j!() ", #1"),
        Q!("    sub             " a!() ", " j!() ", " k!()),
        Q!("    cbnz            " a!() ", " Label!("Lbignum_montifier_corrloop2", 16, Before)),

        Q!("    mov             " h!() ", xzr"),

        Q!("    add             " i!() ", " k!() ", " k!()),
        Q!(Label!("Lbignum_montifier_modloop", 17) ":"),
        Q!("    mov             " j!() ", xzr"),
        Q!("    mov             " b!() ", xzr"),
        Q!("    adds            " c!() ", xzr, xzr"),
        Q!(Label!("Lbignum_montifier_cmaloop", 18) ":"),
        Q!("    ldr             " a!() ", [" z!() ", " j!() ", lsl #3]"),
        Q!("    mul             " l!() ", " h!() ", " a!()),
        Q!("    adcs            " b!() ", " b!() ", " c!()),
        Q!("    umulh           " c!() ", " h!() ", " a!()),
        Q!("    adc             " c!() ", " c!() ", xzr"),
        Q!("    adds            " l!() ", " b!() ", " l!()),
        Q!("    ldr             " b!() ", [" t!() ", " j!() ", lsl #3]"),
        Q!("    str             " l!() ", [" t!() ", " j!() ", lsl #3]"),
        Q!("    add             " j!() ", " j!() ", #1"),
        Q!("    sub             " a!() ", " j!() ", " k!()),
        Q!("    cbnz            " a!() ", " Label!("Lbignum_montifier_cmaloop", 18, Before)),

        Q!("    adcs            " h!() ", " b!() ", " c!()),

        Q!("    csetm           " l!() ", cs"),

        Q!("    adds            " j!() ", xzr, xzr"),
        Q!(Label!("Lbignum_montifier_oaloop", 19) ":"),
        Q!("    ldr             " a!() ", [" t!() ", " j!() ", lsl #3]"),
        Q!("    ldr             " b!() ", [" z!() ", " j!() ", lsl #3]"),
        Q!("    and             " b!() ", " b!() ", " l!()),
        Q!("    adcs            " a!() ", " a!() ", " b!()),
        Q!("    str             " a!() ", [" t!() ", " j!() ", lsl #3]"),
        Q!("    add             " j!() ", " j!() ", #1"),
        Q!("    sub             " a!() ", " j!() ", " k!()),
        Q!("    cbnz            " a!() ", " Label!("Lbignum_montifier_oaloop", 19, Before)),
        Q!("    adc             " h!() ", " h!() ", xzr"),

        Q!("    subs            " i!() ", " i!() ", #1"),
        Q!("    bne             " Label!("Lbignum_montifier_modloop", 17, Before)),

        Q!("    ldr             " a!() ", [" m!() "]"),
        Q!("    lsl             " w!() ", " a!() ", #2"),
        Q!("    sub             " w!() ", " a!() ", " w!()),
        Q!("    eor             " w!() ", " w!() ", #2"),
        Q!("    mov             " l!() ", #1"),
        Q!("    madd            " c!() ", " a!() ", " w!() ", " l!()),
        Q!("    mul             " b!() ", " c!() ", " c!()),
        Q!("    madd            " w!() ", " c!() ", " w!() ", " w!()),
        Q!("    mul             " c!() ", " b!() ", " b!()),
        Q!("    madd            " w!() ", " b!() ", " w!() ", " w!()),
        Q!("    mul             " b!() ", " c!() ", " c!()),
        Q!("    madd            " w!() ", " c!() ", " w!() ", " w!()),
        Q!("    madd            " w!() ", " b!() ", " w!() ", " w!()),

        Q!("    ldr             " b!() ", [" t!() "]"),
        Q!("    mul             " d!() ", " b!() ", " w!()),

        Q!("    mul             " l!() ", " d!() ", " a!()),
        Q!("    umulh           " c!() ", " d!() ", " a!()),
        Q!("    mov             " j!() ", #1"),
        Q!("    sub             " a!() ", " k!() ", #1"),
        Q!("    adds            " "xzr, " b!() ", " l!()),
        Q!("    cbz             " a!() ", " Label!("Lbignum_montifier_amontend", 20, After)),

        Q!(Label!("Lbignum_montifier_amontloop", 21) ":"),
        Q!("    ldr             " a!() ", [" m!() ", " j!() ", lsl #3]"),
        Q!("    ldr             " b!() ", [" t!() ", " j!() ", lsl #3]"),
        Q!("    mul             " l!() ", " d!() ", " a!()),
        Q!("    adcs            " b!() ", " b!() ", " c!()),
        Q!("    umulh           " c!() ", " d!() ", " a!()),
        Q!("    adc             " c!() ", " c!() ", xzr"),
        Q!("    adds            " b!() ", " b!() ", " l!()),
        Q!("    sub             " a!() ", " j!() ", #1"),
        Q!("    str             " b!() ", [" t!() ", " a!() ", lsl #3]"),
        Q!("    add             " j!() ", " j!() ", #1"),
        Q!("    sub             " a!() ", " j!() ", " k!()),
        Q!("    cbnz            " a!() ", " Label!("Lbignum_montifier_amontloop", 21, Before)),
        Q!(Label!("Lbignum_montifier_amontend", 20) ":"),
        Q!("    adcs            " h!() ", " h!() ", " c!()),
        Q!("    csetm           " l!() ", cs"),
        Q!("    sub             " a!() ", " k!() ", #1"),
        Q!("    str             " h!() ", [" t!() ", " a!() ", lsl #3]"),

        Q!("    subs            " j!() ", xzr, xzr"),
        Q!(Label!("Lbignum_montifier_osloop", 22) ":"),
        Q!("    ldr             " a!() ", [" t!() ", " j!() ", lsl #3]"),
        Q!("    ldr             " b!() ", [" m!() ", " j!() ", lsl #3]"),
        Q!("    and             " b!() ", " b!() ", " l!()),
        Q!("    sbcs            " a!() ", " a!() ", " b!()),
        Q!("    str             " a!() ", [" z!() ", " j!() ", lsl #3]"),
        Q!("    add             " j!() ", " j!() ", #1"),
        Q!("    sub             " a!() ", " j!() ", " k!()),
        Q!("    cbnz            " a!() ", " Label!("Lbignum_montifier_osloop", 22, Before)),

        Q!("    mov             " h!() ", " k!()),

        Q!(Label!("Lbignum_montifier_montouterloop", 23) ":"),
        Q!("    ldr             " b!() ", [" z!() "]"),
        Q!("    mul             " d!() ", " b!() ", " w!()),
        Q!("    ldr             " a!() ", [" m!() "]"),
        Q!("    mul             " l!() ", " d!() ", " a!()),
        Q!("    umulh           " c!() ", " d!() ", " a!()),
        Q!("    mov             " j!() ", #1"),
        Q!("    sub             " a!() ", " k!() ", #1"),
        Q!("    adds            " "xzr, " b!() ", " l!()),
        Q!("    cbz             " a!() ", " Label!("Lbignum_montifier_montend", 24, After)),
        Q!(Label!("Lbignum_montifier_montloop", 25) ":"),
        Q!("    ldr             " a!() ", [" m!() ", " j!() ", lsl #3]"),
        Q!("    ldr             " b!() ", [" z!() ", " j!() ", lsl #3]"),
        Q!("    mul             " l!() ", " d!() ", " a!()),
        Q!("    adcs            " b!() ", " b!() ", " c!()),
        Q!("    umulh           " c!() ", " d!() ", " a!()),
        Q!("    adc             " c!() ", " c!() ", xzr"),
        Q!("    adds            " b!() ", " b!() ", " l!()),
        Q!("    sub             " a!() ", " j!() ", #1"),
        Q!("    str             " b!() ", [" z!() ", " a!() ", lsl #3]"),
        Q!("    add             " j!() ", " j!() ", #1"),
        Q!("    sub             " a!() ", " j!() ", " k!()),
        Q!("    cbnz            " a!() ", " Label!("Lbignum_montifier_montloop", 25, Before)),
        Q!(Label!("Lbignum_montifier_montend", 24) ":"),
        Q!("    adc             " c!() ", " c!() ", xzr"),
        Q!("    sub             " a!() ", " k!() ", #1"),
        Q!("    str             " c!() ", [" z!() ", " a!() ", lsl #3]"),

        Q!("    subs            " h!() ", " h!() ", #1"),
        Q!("    bne             " Label!("Lbignum_montifier_montouterloop", 23, Before)),

        Q!("    subs            " j!() ", xzr, xzr"),
        Q!(Label!("Lbignum_montifier_cmploop", 26) ":"),
        Q!("    ldr             " a!() ", [" z!() ", " j!() ", lsl #3]"),
        Q!("    ldr             " b!() ", [" m!() ", " j!() ", lsl #3]"),
        Q!("    sbcs            " "xzr, " a!() ", " b!()),
        Q!("    add             " j!() ", " j!() ", #1"),
        Q!("    sub             " a!() ", " j!() ", " k!()),
        Q!("    cbnz            " a!() ", " Label!("Lbignum_montifier_cmploop", 26, Before)),
        Q!("    csetm           " h!() ", cs"),

        Q!("    subs            " j!() ", xzr, xzr"),
        Q!(Label!("Lbignum_montifier_corrloop", 27) ":"),
        Q!("    ldr             " a!() ", [" z!() ", " j!() ", lsl #3]"),
        Q!("    ldr             " b!() ", [" m!() ", " j!() ", lsl #3]"),
        Q!("    and             " b!() ", " b!() ", " h!()),
        Q!("    sbcs            " a!() ", " a!() ", " b!()),
        Q!("    str             " a!() ", [" z!() ", " j!() ", lsl #3]"),
        Q!("    add             " j!() ", " j!() ", #1"),
        Q!("    sub             " a!() ", " j!() ", " k!()),
        Q!("    cbnz            " a!() ", " Label!("Lbignum_montifier_corrloop", 27, Before)),

        Q!(Label!("Lbignum_montifier_end", 2) ":"),
        inout("x0") m.len() => _,
        inout("x1") z.as_mut_ptr() => _,
        inout("x2") m.as_ptr() => _,
        inout("x3") t.as_mut_ptr() => _,
        out("x10") _,
        out("x11") _,
        out("x4") _,
        out("x5") _,
        out("x6") _,
        out("x7") _,
        out("x8") _,
        out("x9") _,
            )
    };
}
