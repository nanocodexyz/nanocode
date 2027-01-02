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
macro_rules! i {
    () => {
        "r8"
    };
}
macro_rules! a {
    () => {
        "rax"
    };
}

macro_rules! ashort {
    () => {
        "eax"
    };
}

pub(crate) fn bignum_cmp_lt(x: &[u64], y: &[u64]) -> u64 {
    let ret: u64;
    // SAFETY: inline assembly. see [crate::low::inline_assembly_safety] for safety info.
    unsafe {
        core::arch::asm!(

        Q!("    endbr64         " ),

        Q!("    xor             " i!() ", " i!()),

        Q!("    sub             " m!() ", " n!()),
        Q!("    jc              " Label!("Lbignum_lt_ylonger", 2, After)),

        Q!("    inc             " m!()),
        Q!("    test            " n!() ", " n!()),
        Q!("    jz              " Label!("Lbignum_lt_xtest", 3, After)),
        Q!(Label!("Lbignum_lt_xmainloop", 4) ":"),
        Q!("    mov             " a!() ", [" x!() "+ 8 * " i!() "]"),
        Q!("    sbb             " a!() ", [" y!() "+ 8 * " i!() "]"),
        Q!("    inc             " i!()),
        Q!("    dec             " n!()),
        Q!("    jnz             " Label!("Lbignum_lt_xmainloop", 4, Before)),
        Q!("    jmp             " Label!("Lbignum_lt_xtest", 3, After)),
        Q!(Label!("Lbignum_lt_xtoploop", 5) ":"),
        Q!("    mov             " a!() ", [" x!() "+ 8 * " i!() "]"),
        Q!("    sbb             " a!() ", 0"),
        Q!("    inc             " i!()),
        Q!(Label!("Lbignum_lt_xtest", 3) ":"),
        Q!("    dec             " m!()),
        Q!("    jnz             " Label!("Lbignum_lt_xtoploop", 5, Before)),
        Q!("    sbb             " a!() ", " a!()),
        Q!("    neg             " a!()),
        Q!("    jmp             " Label!("hoist_finish", 6, After)),

        Q!(Label!("Lbignum_lt_ylonger", 2) ":"),
        Q!("    add             " m!() ", " n!()),
        Q!("    sub             " n!() ", " m!()),
        Q!("    test            " m!() ", " m!()),
        Q!("    jz              " Label!("Lbignum_lt_ytoploop", 7, After)),
        Q!(Label!("Lbignum_lt_ymainloop", 8) ":"),
        Q!("    mov             " a!() ", [" x!() "+ 8 * " i!() "]"),
        Q!("    sbb             " a!() ", [" y!() "+ 8 * " i!() "]"),
        Q!("    inc             " i!()),
        Q!("    dec             " m!()),
        Q!("    jnz             " Label!("Lbignum_lt_ymainloop", 8, Before)),
        Q!(Label!("Lbignum_lt_ytoploop", 7) ":"),
        Q!("    mov             " ashort!() ", 0"),
        Q!("    sbb             " a!() ", [" y!() "+ 8 * " i!() "]"),
        Q!("    inc             " i!()),
        Q!("    dec             " n!()),
        Q!("    jnz             " Label!("Lbignum_lt_ytoploop", 7, Before)),

        Q!("    sbb             " a!() ", " a!()),
        Q!("    neg             " a!()),
        Q!(Label!("hoist_finish", 6) ":"),
        inout("rdi") x.len() => _,
        inout("rsi") x.as_ptr() => _,
        inout("rdx") y.len() => _,
        inout("rcx") y.as_ptr() => _,
        out("rax") ret,
        out("r8") _,
            )
    };
    ret
}
