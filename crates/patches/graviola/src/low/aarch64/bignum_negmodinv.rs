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
macro_rules! x {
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
macro_rules! m {
    () => {
        "x5"
    };
}
macro_rules! h {
    () => {
        "x6"
    };
}
macro_rules! l {
    () => {
        "x7"
    };
}
macro_rules! e {
    () => {
        "x8"
    };
}
macro_rules! i {
    () => {
        "x9"
    };
}

pub(crate) fn bignum_negmodinv(z: &mut [u64], x: &[u64]) {
    debug_assert!(z.len() == x.len());
    // SAFETY: inline assembly. see [crate::low::inline_assembly_safety] for safety info.
    unsafe {
        core::arch::asm!(

        Q!("    cbz             " k!() ", " Label!("Lbignum_negmodinv_end", 2, After)),

        Q!("    ldr             " a!() ", [" x!() "]"),
        Q!("    lsl             " w!() ", " a!() ", #2"),
        Q!("    sub             " w!() ", " a!() ", " w!()),
        Q!("    eor             " w!() ", " w!() ", #2"),
        Q!("    mov             " h!() ", #1"),
        Q!("    madd            " h!() ", " a!() ", " w!() ", " h!()),
        Q!("    mul             " l!() ", " h!() ", " h!()),
        Q!("    madd            " w!() ", " h!() ", " w!() ", " w!()),
        Q!("    mul             " h!() ", " l!() ", " l!()),
        Q!("    madd            " w!() ", " l!() ", " w!() ", " w!()),
        Q!("    mul             " l!() ", " h!() ", " h!()),
        Q!("    madd            " w!() ", " h!() ", " w!() ", " w!()),
        Q!("    madd            " w!() ", " l!() ", " w!() ", " w!()),

        Q!("    str             " w!() ", [" z!() "]"),
        Q!("    cmp             " k!() ", #1"),
        Q!("    beq             " Label!("Lbignum_negmodinv_end", 2, After)),

        Q!("    umulh           " h!() ", " a!() ", " w!()),
        Q!("    mov             " i!() ", #1"),
        Q!(Label!("Lbignum_negmodinv_initloop", 3) ":"),
        Q!("    ldr             " a!() ", [" x!() ", " i!() ", lsl #3]"),
        Q!("    mul             " l!() ", " a!() ", " w!()),
        Q!("    adcs            " l!() ", " l!() ", " h!()),
        Q!("    umulh           " h!() ", " a!() ", " w!()),
        Q!("    str             " l!() ", [" z!() ", " i!() ", lsl #3]"),
        Q!("    add             " i!() ", " i!() ", #1"),
        Q!("    sub             " a!() ", " k!() ", " i!()),
        Q!("    cbnz            " a!() ", " Label!("Lbignum_negmodinv_initloop", 3, Before)),

        Q!("    subs            " k!() ", " k!() ", #2"),
        Q!("    beq             " Label!("Lbignum_negmodinv_finale", 4, After)),

        Q!(Label!("Lbignum_negmodinv_outerloop", 5) ":"),
        Q!("    add             " z!() ", " z!() ", #8"),
        Q!("    ldr             " e!() ", [" z!() "]"),
        Q!("    mul             " m!() ", " e!() ", " w!()),
        Q!("    str             " m!() ", [" z!() "]"),
        Q!("    ldr             " a!() ", [" x!() "]"),
        Q!("    umulh           " h!() ", " a!() ", " m!()),
        Q!("    subs            " "xzr, " e!() ", #1"),
        Q!("    mov             " i!() ", #1"),
        Q!(Label!("Lbignum_negmodinv_innerloop", 6) ":"),
        Q!("    ldr             " a!() ", [" x!() ", " i!() ", lsl #3]"),
        Q!("    ldr             " e!() ", [" z!() ", " i!() ", lsl #3]"),
        Q!("    mul             " l!() ", " a!() ", " m!()),
        Q!("    adcs            " e!() ", " e!() ", " h!()),
        Q!("    umulh           " h!() ", " a!() ", " m!()),
        Q!("    adc             " h!() ", " h!() ", xzr"),
        Q!("    adds            " e!() ", " e!() ", " l!()),
        Q!("    str             " e!() ", [" z!() ", " i!() ", lsl #3]"),
        Q!("    sub             " a!() ", " i!() ", " k!()),
        Q!("    add             " i!() ", " i!() ", #1"),
        Q!("    cbnz            " a!() ", " Label!("Lbignum_negmodinv_innerloop", 6, Before)),

        Q!("    subs            " k!() ", " k!() ", #1"),
        Q!("    bne             " Label!("Lbignum_negmodinv_outerloop", 5, Before)),

        Q!(Label!("Lbignum_negmodinv_finale", 4) ":"),
        Q!("    ldr             " e!() ", [" z!() ", #8]"),
        Q!("    mul             " m!() ", " e!() ", " w!()),
        Q!("    str             " m!() ", [" z!() ", #8]"),

        Q!(Label!("Lbignum_negmodinv_end", 2) ":"),
        inout("x0") z.len() => _,
        inout("x1") z.as_mut_ptr() => _,
        inout("x2") x.as_ptr() => _,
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
