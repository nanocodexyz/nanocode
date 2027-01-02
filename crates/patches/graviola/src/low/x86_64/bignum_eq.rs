#![allow(non_upper_case_globals, unused_macros, unused_imports)]
use crate::low::macros::*;

macro_rules! m {
    () => {
        "rdi"
    };
}
macro_rules! x {
    () => {
        "rsi"
    };
}
macro_rules! n {
    () => {
        "rdx"
    };
}
macro_rules! y {
    () => {
        "rcx"
    };
}
macro_rules! c {
    () => {
        "rax"
    };
}
macro_rules! d {
    () => {
        "rdx"
    };
}

pub(crate) fn bignum_eq(x: &[u64], y: &[u64]) -> bool {
    let ret: u64;
    // SAFETY: inline assembly. see [crate::low::inline_assembly_safety] for safety info.
    unsafe {
        core::arch::asm!(

        Q!("    endbr64         " ),

        Q!("    xor             " c!() ", " c!()),

        Q!("    cmp             " m!() ", " n!()),
        Q!("    jnc             " Label!("Lbignum_eq_mtest", 2, After)),

        Q!(Label!("Lbignum_eq_nloop", 3) ":"),
        Q!("    dec             " n!()),
        Q!("    or              " c!() ", [" y!() "+ 8 * " n!() "]"),
        Q!("    cmp             " m!() ", " n!()),
        Q!("    jnz             " Label!("Lbignum_eq_nloop", 3, Before)),
        Q!("    jmp             " Label!("Lbignum_eq_mmain", 4, After)),

        Q!(Label!("Lbignum_eq_mloop", 5) ":"),
        Q!("    dec             " m!()),
        Q!("    or              " c!() ", [" x!() "+ 8 * " m!() "]"),
        Q!("    cmp             " m!() ", " n!()),
        Q!(Label!("Lbignum_eq_mtest", 2) ":"),
        Q!("    jnz             " Label!("Lbignum_eq_mloop", 5, Before)),

        Q!(Label!("Lbignum_eq_mmain", 4) ":"),
        Q!("    test            " m!() ", " m!()),
        Q!("    jz              " Label!("Lbignum_eq_end", 6, After)),

        Q!(Label!("Lbignum_eq_loop", 7) ":"),
        Q!("    mov             " d!() ", [" x!() "+ 8 * " m!() "-8]"),
        Q!("    xor             " d!() ", [" y!() "+ 8 * " m!() "-8]"),
        Q!("    or              " c!() ", " d!()),
        Q!("    dec             " m!()),
        Q!("    jnz             " Label!("Lbignum_eq_loop", 7, Before)),

        Q!(Label!("Lbignum_eq_end", 6) ":"),
        Q!("    neg             " c!()),
        Q!("    sbb             " c!() ", " c!()),
        Q!("    inc             " c!()),
        inout("rdi") x.len() => _,
        inout("rsi") x.as_ptr() => _,
        inout("rdx") y.len() => _,
        inout("rcx") y.as_ptr() => _,
        out("rax") ret,
            )
    };
    ret > 0
}
