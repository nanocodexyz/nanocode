#![allow(non_upper_case_globals, unused_macros, unused_imports)]
use crate::low::macros::*;

macro_rules! p {
    () => {
        "rdi"
    };
}
macro_rules! z {
    () => {
        "rsi"
    };
}
macro_rules! n {
    () => {
        "rdx"
    };
}

macro_rules! c {
    () => {
        "rcx"
    };
}
macro_rules! x {
    () => {
        "r9"
    };
}

macro_rules! b {
    () => {
        "rax"
    };
}
macro_rules! t {
    () => {
        "r8"
    };
}
macro_rules! a {
    () => {
        "r10"
    };
}

macro_rules! ashort {
    () => {
        "r10d"
    };
}

pub(crate) fn bignum_shr_small(z: &mut [u64], x: &[u64], c: u8) {
    // SAFETY: inline assembly. see [crate::low::inline_assembly_safety] for safety info.
    unsafe {
        core::arch::asm!(

        Q!("    endbr64         " ),

        Q!("    mov             " x!() ", rcx"),
        Q!("    mov             " c!() ", r8"),

        Q!("    xor             " b!() ", " b!()),

        Q!("    cmp             " n!() ", " p!()),
        Q!("    jnc             " Label!("Lbignum_shr_small_nopad", 2, After)),
        Q!(Label!("Lbignum_shr_small_padloop", 3) ":"),
        Q!("    dec             " p!()),
        Q!("    mov             " "[" z!() "+ 8 * " p!() "], " b!()),
        Q!("    cmp             " n!() ", " p!()),
        Q!("    jc              " Label!("Lbignum_shr_small_padloop", 3, Before)),
        Q!(Label!("Lbignum_shr_small_nopad", 2) ":"),

        Q!("    jz              " Label!("Lbignum_shr_small_shiftstart", 4, After)),
        Q!("    mov             " b!() ", [" x!() "+ 8 * " p!() "]"),
        Q!(Label!("Lbignum_shr_small_shiftstart", 4) ":"),
        Q!("    test            " p!() ", " p!()),
        Q!("    jz              " Label!("Lbignum_shr_small_trivial", 5, After)),

        Q!(Label!("Lbignum_shr_small_loop", 6) ":"),
        Q!("    mov             " a!() ", [" x!() "+ 8 * " p!() "-8]"),
        Q!("    mov             " t!() ", " a!()),
        Q!("    shrd            " a!() ", " b!() ", cl"),
        Q!("    mov             " "[" z!() "+ 8 * " p!() "-8], " a!()),
        Q!("    mov             " b!() ", " t!()),
        Q!("    dec             " p!()),
        Q!("    jnz             " Label!("Lbignum_shr_small_loop", 6, Before)),

        Q!(Label!("Lbignum_shr_small_trivial", 5) ":"),
        Q!("    mov             " ashort!() ", 1"),
        Q!("    shl             " a!() ", cl"),
        Q!("    dec             " a!()),
        Q!("    and             " b!() ", " a!()),

        Q!(Label!("Lbignum_shr_small_end", 7) ":"),
        inout("rdi") z.len() => _,
        inout("rsi") z.as_ptr() => _,
        inout("rdx") x.len() => _,
        inout("rcx") x.as_ptr() => _,
        inout("r8") (c as u64) => _,
        out("r10") _,
        out("r9") _,
        out("rax") _,
            )
    };
}
