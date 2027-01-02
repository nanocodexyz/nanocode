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
macro_rules! m {
    () => {
        "rcx"
    };
}

macro_rules! a {
    () => {
        "rax"
    };
}
macro_rules! b {
    () => {
        "rdx"
    };
}
macro_rules! w {
    () => {
        "r8"
    };
}
macro_rules! i {
    () => {
        "r9"
    };
}
macro_rules! j {
    () => {
        "rbx"
    };
}
macro_rules! d {
    () => {
        "rbp"
    };
}
macro_rules! h {
    () => {
        "r10"
    };
}
macro_rules! e {
    () => {
        "r11"
    };
}
macro_rules! n {
    () => {
        "r12"
    };
}

macro_rules! t {
    () => {
        "rbx"
    };
}

macro_rules! ashort {
    () => {
        "eax"
    };
}
macro_rules! jshort {
    () => {
        "ebx"
    };
}

pub(crate) fn bignum_demont(z: &mut [u64], x: &[u64], m: &[u64]) {
    debug_assert!(z.len() == x.len());
    debug_assert!(z.len() == m.len());
    // SAFETY: inline assembly. see [crate::low::inline_assembly_safety] for safety info.
    unsafe { bignum_demont_assembly(m.len(), z.as_mut_ptr(), x.as_ptr(), m.as_ptr()) };
}

#[unsafe(naked)]
unsafe extern "sysv64" fn bignum_demont_assembly(
    _: usize,
    _: *mut u64,
    _: *const u64,
    _: *const u64,
) {
    core::arch::naked_asm!(
        Cfi!(".cfi_startproc"),

        Q!("    endbr64         " ),

        Q!("    push            " "rbx"),
        Cfi!(".cfi_adjust_cfa_offset 8"),
        Cfi!(".cfi_rel_offset rbx, 0"),
        Q!("    push            " "rbp"),
        Cfi!(".cfi_adjust_cfa_offset 8"),
        Cfi!(".cfi_rel_offset rbp, 0"),
        Q!("    push            " "r12"),
        Cfi!(".cfi_adjust_cfa_offset 8"),
        Cfi!(".cfi_rel_offset r12, 0"),

        Q!("    test            " k!() ", " k!()),
        Q!("    jz              " Label!("Lbignum_demont_end", 2, After)),

        Q!("    mov             " a!() ", [" m!() "]"),

        Q!("    mov             " t!() ", " a!()),
        Q!("    mov             " w!() ", " a!()),
        Q!("    shl             " t!() ", 2"),
        Q!("    sub             " w!() ", " t!()),
        Q!("    xor             " w!() ", 2"),

        Q!("    mov             " t!() ", " w!()),
        Q!("    imul            " t!() ", " a!()),
        Q!("    mov             " ashort!() ", 2"),
        Q!("    add             " a!() ", " t!()),
        Q!("    add             " t!() ", 1"),

        Q!("    imul            " w!() ", " a!()),

        Q!("    imul            " t!() ", " t!()),
        Q!("    mov             " ashort!() ", 1"),
        Q!("    add             " a!() ", " t!()),
        Q!("    imul            " w!() ", " a!()),

        Q!("    imul            " t!() ", " t!()),
        Q!("    mov             " ashort!() ", 1"),
        Q!("    add             " a!() ", " t!()),
        Q!("    imul            " w!() ", " a!()),

        Q!("    imul            " t!() ", " t!()),
        Q!("    mov             " ashort!() ", 1"),
        Q!("    add             " a!() ", " t!()),
        Q!("    imul            " w!() ", " a!()),

        Q!("    xor             " j!() ", " j!()),
        Q!(Label!("Lbignum_demont_iloop", 3) ":"),
        Q!("    mov             " a!() ", [" x!() "+ 8 * " j!() "]"),
        Q!("    mov             " "[" z!() "+ 8 * " j!() "], " a!()),
        Q!("    inc             " j!()),
        Q!("    cmp             " j!() ", " k!()),
        Q!("    jc              " Label!("Lbignum_demont_iloop", 3, Before)),

        Q!("    xor             " i!() ", " i!()),

        Q!(Label!("Lbignum_demont_outerloop", 4) ":"),
        Q!("    mov             " e!() ", [" z!() "]"),
        Q!("    mov             " d!() ", " w!()),
        Q!("    imul            " d!() ", " e!()),
        Q!("    mov             " a!() ", [" m!() "]"),
        Q!("    mul             " d!()),
        Q!("    add             " a!() ", " e!()),
        Q!("    mov             " h!() ", rdx"),
        Q!("    mov             " jshort!() ", 1"),
        Q!("    mov             " n!() ", " k!()),
        Q!("    dec             " n!()),
        Q!("    jz              " Label!("Lbignum_demont_montend", 5, After)),

        Q!(Label!("Lbignum_demont_montloop", 6) ":"),
        Q!("    adc             " h!() ", [" z!() "+ 8 * " j!() "]"),
        Q!("    sbb             " e!() ", " e!()),
        Q!("    mov             " a!() ", [" m!() "+ 8 * " j!() "]"),
        Q!("    mul             " d!()),
        Q!("    sub             " "rdx, " e!()),
        Q!("    add             " a!() ", " h!()),
        Q!("    mov             " "[" z!() "+ 8 * " j!() "-8], " a!()),
        Q!("    mov             " h!() ", rdx"),
        Q!("    inc             " j!()),
        Q!("    dec             " n!()),
        Q!("    jnz             " Label!("Lbignum_demont_montloop", 6, Before)),

        Q!(Label!("Lbignum_demont_montend", 5) ":"),
        Q!("    adc             " h!() ", 0"),
        Q!("    mov             " "[" z!() "+ 8 * " j!() "-8], " h!()),

        Q!("    inc             " i!()),
        Q!("    cmp             " i!() ", " k!()),
        Q!("    jc              " Label!("Lbignum_demont_outerloop", 4, Before)),

        Q!("    xor             " j!() ", " j!()),
        Q!("    mov             " n!() ", " k!()),
        Q!(Label!("Lbignum_demont_cmploop", 7) ":"),
        Q!("    mov             " a!() ", [" z!() "+ 8 * " j!() "]"),
        Q!("    sbb             " a!() ", [" m!() "+ 8 * " j!() "]"),
        Q!("    inc             " j!()),
        Q!("    dec             " n!()),
        Q!("    jnz             " Label!("Lbignum_demont_cmploop", 7, Before)),
        Q!("    sbb             " d!() ", " d!()),
        Q!("    not             " d!()),

        Q!("    xor             " e!() ", " e!()),
        Q!("    xor             " j!() ", " j!()),
        Q!(Label!("Lbignum_demont_corrloop", 8) ":"),
        Q!("    mov             " a!() ", [" m!() "+ 8 * " j!() "]"),
        Q!("    and             " a!() ", " d!()),
        Q!("    neg             " e!()),
        Q!("    sbb             " "[" z!() "+ 8 * " j!() "], " a!()),
        Q!("    sbb             " e!() ", " e!()),
        Q!("    inc             " j!()),
        Q!("    cmp             " j!() ", " k!()),
        Q!("    jc              " Label!("Lbignum_demont_corrloop", 8, Before)),

        Q!(Label!("Lbignum_demont_end", 2) ":"),
        Q!("    pop             " "r12"),
        Cfi!(".cfi_adjust_cfa_offset -8"),
        Cfi!(".cfi_restore r12"),
        Q!("    pop             " "rbp"),
        Cfi!(".cfi_adjust_cfa_offset -8"),
        Cfi!(".cfi_restore rbp"),
        Q!("    pop             " "rbx"),
        Cfi!(".cfi_adjust_cfa_offset -8"),
        Cfi!(".cfi_restore rbx"),
        Q!("    ret             " ),
        Cfi!(".cfi_endproc"),
    )
}
