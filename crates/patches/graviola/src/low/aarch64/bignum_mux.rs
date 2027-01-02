#![allow(non_upper_case_globals, unused_macros, unused_imports)]
use crate::low::macros::*;

macro_rules! b {
    () => {
        "x0"
    };
}
macro_rules! k {
    () => {
        "x1"
    };
}
macro_rules! z {
    () => {
        "x2"
    };
}
macro_rules! x {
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

pub(crate) fn bignum_mux(p: u64, z: &mut [u64], x_if_p: &[u64], y_if_not_p: &[u64]) {
    debug_assert!(z.len() == x_if_p.len());
    debug_assert!(z.len() == y_if_not_p.len());
    // SAFETY: inline assembly. see [crate::low::inline_assembly_safety] for safety info.
    unsafe {
        core::arch::asm!(

        Q!("    cbz             " k!() ", " Label!("Lbignum_mux_end", 2, After)),
        Q!("    cmp             " b!() ", #0"),

        Q!(Label!("Lbignum_mux_loop", 3) ":"),
        Q!("    sub             " k!() ", " k!() ", #1"),
        Q!("    ldr             " a!() ", [" x!() ", " k!() ", lsl #3]"),
        Q!("    ldr             " b!() ", [" y!() ", " k!() ", lsl #3]"),
        Q!("    csel            " a!() ", " a!() ", " b!() ", ne"),
        Q!("    str             " a!() ", [" z!() ", " k!() ", lsl #3]"),
        Q!("    cbnz            " k!() ", " Label!("Lbignum_mux_loop", 3, Before)),

        Q!(Label!("Lbignum_mux_end", 2) ":"),
        inout("x0") p => _,
        inout("x1") z.len() => _,
        inout("x2") z.as_mut_ptr() => _,
        inout("x3") x_if_p.as_ptr() => _,
        inout("x4") y_if_not_p.as_ptr() => _,
        out("x5") _,
            )
    };
}
