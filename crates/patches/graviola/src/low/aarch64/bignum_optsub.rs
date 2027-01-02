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
macro_rules! p {
    () => {
        "x3"
    };
}
macro_rules! m {
    () => {
        "x3"
    };
}
macro_rules! y {
    () => {
        "x4"
    };
}
macro_rules! a {
    () => {
        "x5"
    };
}
macro_rules! b {
    () => {
        "x6"
    };
}
macro_rules! i {
    () => {
        "x7"
    };
}

pub(crate) fn bignum_optsub(z: &mut [u64], x: &[u64], y: &[u64], p: u64) {
    // SAFETY: inline assembly. see [crate::low::inline_assembly_safety] for safety info.
    unsafe {
        core::arch::asm!(

        Q!("    cbz             " k!() ", " Label!("Lbignum_optsub_end", 2, After)),

        Q!("    cmp             " p!() ", xzr"),
        Q!("    csetm           " m!() ", ne"),

        Q!("    subs            " i!() ", xzr, xzr"),

        Q!(Label!("Lbignum_optsub_loop", 3) ":"),
        Q!("    ldr             " a!() ", [" x!() ", " i!() "]"),
        Q!("    ldr             " b!() ", [" y!() ", " i!() "]"),
        Q!("    and             " b!() ", " b!() ", " m!()),
        Q!("    sbcs            " a!() ", " a!() ", " b!()),
        Q!("    str             " a!() ", [" z!() ", " i!() "]"),
        Q!("    add             " i!() ", " i!() ", #8"),
        Q!("    sub             " k!() ", " k!() ", #1"),
        Q!("    cbnz            " k!() ", " Label!("Lbignum_optsub_loop", 3, Before)),

        Q!("    cset            " "x0, cc"),

        Q!(Label!("Lbignum_optsub_end", 2) ":"),
        inout("x0") z.len() => _,
        inout("x1") z.as_mut_ptr() => _,
        inout("x2") x.as_ptr() => _,
        inout("x3") p => _,
        inout("x4") y.as_ptr() => _,
        out("x5") _,
        out("x6") _,
        out("x7") _,
            )
    };
}
