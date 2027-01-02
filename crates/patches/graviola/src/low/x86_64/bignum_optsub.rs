#![allow(non_upper_case_globals, unused_macros, unused_imports)]
use crate::low::macros::*;

macro_rules! k {
    () => {
        "rdi"
    };
}
macro_rules! z {
    () => {
        "rsi"
    };
}
macro_rules! x {
    () => {
        "rdx"
    };
}
macro_rules! p {
    () => {
        "rcx"
    };
}
macro_rules! y {
    () => {
        "r8"
    };
}

macro_rules! i {
    () => {
        "r9"
    };
}
macro_rules! b {
    () => {
        "r10"
    };
}
macro_rules! c {
    () => {
        "rax"
    };
}
macro_rules! a {
    () => {
        "r11"
    };
}

pub(crate) fn bignum_optsub(z: &mut [u64], x: &[u64], y: &[u64], p: u64) {
    // SAFETY: inline assembly. see [crate::low::inline_assembly_safety] for safety info.
    unsafe {
        core::arch::asm!(

        Q!("    endbr64         " ),

        Q!("    xor             " c!() ", " c!()),

        Q!("    test            " k!() ", " k!()),
        Q!("    jz              " Label!("Lbignum_optsub_end", 2, After)),

        Q!("    neg             " p!()),
        Q!("    sbb             " p!() ", " p!()),

        Q!("    xor             " i!() ", " i!()),
        Q!(Label!("Lbignum_optsub_loop", 3) ":"),
        Q!("    mov             " a!() ", [" x!() "+ 8 * " i!() "]"),
        Q!("    mov             " b!() ", [" y!() "+ 8 * " i!() "]"),
        Q!("    and             " b!() ", " p!()),
        Q!("    neg             " c!()),
        Q!("    sbb             " a!() ", " b!()),
        Q!("    sbb             " c!() ", " c!()),
        Q!("    mov             " "[" z!() "+ 8 * " i!() "], " a!()),
        Q!("    inc             " i!()),
        Q!("    cmp             " i!() ", " k!()),
        Q!("    jc              " Label!("Lbignum_optsub_loop", 3, Before)),

        Q!("    neg             " "rax"),

        Q!(Label!("Lbignum_optsub_end", 2) ":"),
        inout("rdi") z.len() => _,
        inout("rsi") z.as_mut_ptr() => _,
        inout("rdx") x.as_ptr() => _,
        inout("rcx") p => _,
        inout("r8") y.as_ptr() => _,
        out("r10") _,
        out("r11") _,
        out("r9") _,
        out("rax") _,
            )
    };
}
