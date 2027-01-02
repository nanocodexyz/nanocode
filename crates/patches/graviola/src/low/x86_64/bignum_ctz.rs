#![allow(non_upper_case_globals, unused_macros, unused_imports)]
use crate::low::macros::*;

macro_rules! k {
    () => {
        "rdi"
    };
}
macro_rules! x {
    () => {
        "rsi"
    };
}
macro_rules! i {
    () => {
        "rdx"
    };
}
macro_rules! w {
    () => {
        "rcx"
    };
}
macro_rules! a {
    () => {
        "rax"
    };
}

macro_rules! wshort {
    () => {
        "ecx"
    };
}

pub(crate) fn bignum_ctz(x: &[u64]) -> usize {
    let ret: u64;
    // SAFETY: inline assembly. see [crate::low::inline_assembly_safety] for safety info.
    unsafe {
        core::arch::asm!(

        Q!("    endbr64         " ),

        Q!("    xor             " "rax, rax"),
        Q!("    test            " k!() ", " k!()),
        Q!("    jz              " Label!("Lbignum_ctz_end", 2, After)),

        Q!("    mov             " i!() ", " k!()),
        Q!("    inc             " i!()),
        Q!("    mov             " wshort!() ", 1"),

        Q!(Label!("Lbignum_ctz_loop", 3) ":"),
        Q!("    mov             " a!() ", [" x!() "+ 8 * " k!() "-8]"),
        Q!("    test            " a!() ", " a!()),
        Q!("    cmovne          " i!() ", " k!()),
        Q!("    cmovne          " w!() ", " a!()),
        Q!("    dec             " k!()),
        Q!("    jnz             " Label!("Lbignum_ctz_loop", 3, Before)),

        Q!("    dec             " i!()),
        Q!("    shl             " i!() ", 6"),
        Q!("    bsf             " "rax, " w!()),
        Q!("    add             " "rax, " i!()),

        Q!(Label!("Lbignum_ctz_end", 2) ":"),
        inout("rdi") x.len() => _,
        inout("rsi") x.as_ptr() => _,
        out("rax") ret,
        out("rcx") _,
        out("rdx") _,
            )
    };
    ret as usize
}
