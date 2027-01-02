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
        "rcx"
    };
}

macro_rules! a {
    () => {
        "rax"
    };
}
macro_rules! d {
    () => {
        "rdx"
    };
}
macro_rules! i {
    () => {
        "r8"
    };
}
macro_rules! m {
    () => {
        "r9"
    };
}
macro_rules! h {
    () => {
        "r10"
    };
}
macro_rules! w {
    () => {
        "r11"
    };
}
macro_rules! t {
    () => {
        "r12"
    };
}
macro_rules! e {
    () => {
        "rbx"
    };
}

macro_rules! ashort {
    () => {
        "eax"
    };
}
macro_rules! ishort {
    () => {
        "r8d"
    };
}

pub(crate) fn bignum_negmodinv(z: &mut [u64], x: &[u64]) {
    debug_assert!(z.len() == x.len());
    // SAFETY: inline assembly. see [crate::low::inline_assembly_safety] for safety info.
    unsafe { bignum_negmodinv_assembly(z.len(), z.as_mut_ptr(), x.as_ptr()) };
}

#[unsafe(naked)]
unsafe extern "sysv64" fn bignum_negmodinv_assembly(_: usize, _: *mut u64, _: *const u64) {
    core::arch::naked_asm!(
        Cfi!(".cfi_startproc"),

        Q!("    endbr64         " ),

        Q!("    push            " "rbx"),
        Cfi!(".cfi_adjust_cfa_offset 8"),
        Cfi!(".cfi_rel_offset rbx, 0"),
        Q!("    push            " "r12"),
        Cfi!(".cfi_adjust_cfa_offset 8"),
        Cfi!(".cfi_rel_offset r12, 0"),

        Q!("    test            " k!() ", " k!()),
        Q!("    jz              " Label!("Lbignum_negmodinv_end", 2, After)),

        Q!("    mov             " x!() ", rdx"),

        Q!("    mov             " a!() ", [" x!() "]"),

        Q!("    mov             " d!() ", " a!()),
        Q!("    mov             " w!() ", " a!()),
        Q!("    shl             " d!() ", 2"),
        Q!("    sub             " w!() ", " d!()),
        Q!("    xor             " w!() ", 2"),

        Q!("    mov             " d!() ", " w!()),
        Q!("    imul            " d!() ", " a!()),
        Q!("    mov             " ashort!() ", 2"),
        Q!("    add             " a!() ", " d!()),
        Q!("    add             " d!() ", 1"),

        Q!("    imul            " w!() ", " a!()),

        Q!("    imul            " d!() ", " d!()),
        Q!("    mov             " ashort!() ", 1"),
        Q!("    add             " a!() ", " d!()),
        Q!("    imul            " w!() ", " a!()),

        Q!("    imul            " d!() ", " d!()),
        Q!("    mov             " ashort!() ", 1"),
        Q!("    add             " a!() ", " d!()),
        Q!("    imul            " w!() ", " a!()),

        Q!("    imul            " d!() ", " d!()),
        Q!("    mov             " ashort!() ", 1"),
        Q!("    add             " a!() ", " d!()),
        Q!("    imul            " w!() ", " a!()),

        Q!("    mov             " "[" z!() "], " w!()),
        Q!("    cmp             " k!() ", 1"),
        Q!("    jz              " Label!("Lbignum_negmodinv_end", 2, After)),

        Q!("    mov             " a!() ", [" x!() "]"),
        Q!("    xor             " h!() ", " h!()),
        Q!("    mul             " w!()),
        Q!("    add             " a!() ", 1"),
        Q!("    adc             " h!() ", " d!()),
        Q!("    mov             " ishort!() ", 1"),
        Q!(Label!("Lbignum_negmodinv_initloop", 3) ":"),
        Q!("    mov             " a!() ", [" x!() "+ 8 * " i!() "]"),
        Q!("    mul             " w!()),
        Q!("    add             " a!() ", " h!()),
        Q!("    adc             " d!() ", 0"),
        Q!("    mov             " "[" z!() "+ 8 * " i!() "], " a!()),
        Q!("    mov             " h!() ", " d!()),
        Q!("    inc             " i!()),
        Q!("    cmp             " i!() ", " k!()),
        Q!("    jc              " Label!("Lbignum_negmodinv_initloop", 3, Before)),

        Q!("    sub             " k!() ", 2"),
        Q!("    jz              " Label!("Lbignum_negmodinv_finale", 4, After)),

        Q!(Label!("Lbignum_negmodinv_outerloop", 5) ":"),
        Q!("    add             " z!() ", 8"),

        Q!("    mov             " h!() ", [" z!() "]"),
        Q!("    mov             " m!() ", " w!()),
        Q!("    imul            " m!() ", " h!()),
        Q!("    mov             " "[" z!() "], " m!()),
        Q!("    mov             " a!() ", [" x!() "]"),
        Q!("    mul             " m!()),
        Q!("    add             " a!() ", " h!()),
        Q!("    adc             " d!() ", 0"),
        Q!("    mov             " h!() ", " d!()),
        Q!("    mov             " ishort!() ", 1"),
        Q!("    mov             " t!() ", " k!()),
        Q!(Label!("Lbignum_negmodinv_innerloop", 6) ":"),
        Q!("    adc             " h!() ", [" z!() "+ 8 * " i!() "]"),
        Q!("    sbb             " e!() ", " e!()),
        Q!("    mov             " a!() ", [" x!() "+ 8 * " i!() "]"),
        Q!("    mul             " m!()),
        Q!("    sub             " d!() ", " e!()),
        Q!("    add             " a!() ", " h!()),
        Q!("    mov             " "[" z!() "+ 8 * " i!() "], " a!()),
        Q!("    mov             " h!() ", " d!()),
        Q!("    inc             " i!()),
        Q!("    dec             " t!()),
        Q!("    jnz             " Label!("Lbignum_negmodinv_innerloop", 6, Before)),

        Q!("    dec             " k!()),
        Q!("    jnz             " Label!("Lbignum_negmodinv_outerloop", 5, Before)),

        Q!(Label!("Lbignum_negmodinv_finale", 4) ":"),
        Q!("    mov             " a!() ", [" z!() "+ 8]"),
        Q!("    imul            " a!() ", " w!()),
        Q!("    mov             " "[" z!() "+ 8], " a!()),

        Q!(Label!("Lbignum_negmodinv_end", 2) ":"),
        Q!("    pop             " "r12"),
        Cfi!(".cfi_adjust_cfa_offset -8"),
        Cfi!(".cfi_restore r12"),
        Q!("    pop             " "rbx"),
        Cfi!(".cfi_adjust_cfa_offset -8"),
        Cfi!(".cfi_restore rbx"),
        Q!("    ret             " ),
        Cfi!(".cfi_endproc"),
    )
}
