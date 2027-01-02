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
        "rax"
    };
}
macro_rules! a {
    () => {
        "rcx"
    };
}
macro_rules! j {
    () => {
        "rdx"
    };
}

pub(crate) fn bignum_digitsize(z: &[u64]) -> usize {
    let ret: u64;
    // SAFETY: inline assembly. see [crate::low::inline_assembly_safety] for safety info.
    unsafe {
        core::arch::asm!(

        Q!("    endbr64         " ),

        Q!("    xor             " i!() ", " i!()),

        Q!("    test            " k!() ", " k!()),
        Q!("    jz              " Label!("Lbignum_digitsize_end", 2, After)),

        Q!("    xor             " j!() ", " j!()),
        Q!(Label!("Lbignum_digitsize_loop", 3) ":"),
        Q!("    mov             " a!() ", [" x!() "+ 8 * " j!() "]"),
        Q!("    inc             " j!()),
        Q!("    test            " a!() ", " a!()),
        Q!("    cmovnz          " i!() ", " j!()),
        Q!("    cmp             " j!() ", " k!()),
        Q!("    jnz             " Label!("Lbignum_digitsize_loop", 3, Before)),

        Q!(Label!("Lbignum_digitsize_end", 2) ":"),
        inout("rdi") z.len() => _,
        inout("rsi") z.as_ptr() => _,
        out("rax") ret,
        out("rcx") _,
        out("rdx") _,
            )
    };
    ret as usize
}
