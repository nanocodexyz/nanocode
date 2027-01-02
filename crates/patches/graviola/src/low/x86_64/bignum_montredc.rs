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
macro_rules! n {
    () => {
        "r10"
    };
}
macro_rules! x {
    () => {
        "rcx"
    };
}
macro_rules! m {
    () => {
        "r8"
    };
}
macro_rules! p {
    () => {
        "r9"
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
        "QWORD PTR [rsp]"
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
        "r11"
    };
}
macro_rules! e {
    () => {
        "r12"
    };
}
macro_rules! t {
    () => {
        "r13"
    };
}
macro_rules! i {
    () => {
        "r14"
    };
}
macro_rules! c {
    () => {
        "r15"
    };
}

macro_rules! t1 {
    () => {
        "rbx"
    };
}
macro_rules! t2 {
    () => {
        "r14"
    };
}

macro_rules! ashort {
    () => {
        "eax"
    };
}
macro_rules! cshort {
    () => {
        "r15d"
    };
}
macro_rules! jshort {
    () => {
        "ebx"
    };
}

pub(crate) fn bignum_montredc(z: &mut [u64], x: &[u64], m: &[u64], p: u64) {
    debug_assert!(z.len() == m.len());
    // SAFETY: inline assembly. see [crate::low::inline_assembly_safety] for safety info.
    unsafe {
        bignum_montredc_assembly(z.len(), z.as_mut_ptr(), x.len(), x.as_ptr(), m.as_ptr(), p)
    };
}

#[unsafe(naked)]
unsafe extern "sysv64" fn bignum_montredc_assembly(
    _: usize,
    _: *mut u64,
    _: usize,
    _: *const u64,
    _: *const u64,
    _: u64,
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
        Q!("    push            " "r13"),
        Cfi!(".cfi_adjust_cfa_offset 8"),
        Cfi!(".cfi_rel_offset r13, 0"),
        Q!("    push            " "r14"),
        Cfi!(".cfi_adjust_cfa_offset 8"),
        Cfi!(".cfi_rel_offset r14, 0"),
        Q!("    push            " "r15"),
        Cfi!(".cfi_adjust_cfa_offset 8"),
        Cfi!(".cfi_rel_offset r15, 0"),
        Q!("    sub             " "rsp, 8"),
        Cfi!(".cfi_adjust_cfa_offset " "8"),

        Q!("    test            " k!() ", " k!()),
        Q!("    jz              " Label!("Lbignum_montredc_end", 2, After)),

        Q!("    mov             " n!() ", rdx"),

        Q!("    mov             " a!() ", [" m!() "]"),

        Q!("    mov             " t2!() ", " a!()),
        Q!("    mov             " t1!() ", " a!()),
        Q!("    shl             " t2!() ", 2"),
        Q!("    sub             " t1!() ", " t2!()),
        Q!("    xor             " t1!() ", 2"),

        Q!("    mov             " t2!() ", " t1!()),
        Q!("    imul            " t2!() ", " a!()),
        Q!("    mov             " ashort!() ", 2"),
        Q!("    add             " a!() ", " t2!()),
        Q!("    add             " t2!() ", 1"),

        Q!("    imul            " t1!() ", " a!()),

        Q!("    imul            " t2!() ", " t2!()),
        Q!("    mov             " ashort!() ", 1"),
        Q!("    add             " a!() ", " t2!()),
        Q!("    imul            " t1!() ", " a!()),

        Q!("    imul            " t2!() ", " t2!()),
        Q!("    mov             " ashort!() ", 1"),
        Q!("    add             " a!() ", " t2!()),
        Q!("    imul            " t1!() ", " a!()),

        Q!("    imul            " t2!() ", " t2!()),
        Q!("    mov             " ashort!() ", 1"),
        Q!("    add             " a!() ", " t2!()),
        Q!("    imul            " t1!() ", " a!()),

        Q!("    mov             " w!() ", " t1!()),

        Q!("    mov             " j!() ", " k!()),
        Q!("    cmp             " n!() ", " k!()),
        Q!("    cmovc           " j!() ", " n!()),
        Q!("    xor             " i!() ", " i!()),
        Q!("    test            " j!() ", " j!()),
        Q!("    jz              " Label!("Lbignum_montredc_padloop", 3, After)),
        Q!(Label!("Lbignum_montredc_copyloop", 4) ":"),
        Q!("    mov             " a!() ", [" x!() "+ 8 * " i!() "]"),
        Q!("    mov             " "[" z!() "+ 8 * " i!() "], " a!()),
        Q!("    inc             " i!()),
        Q!("    cmp             " i!() ", " j!()),
        Q!("    jc              " Label!("Lbignum_montredc_copyloop", 4, Before)),

        Q!("    cmp             " i!() ", " k!()),
        Q!("    jnc             " Label!("Lbignum_montredc_initialized", 5, After)),

        Q!("    xor             " j!() ", " j!()),
        Q!(Label!("Lbignum_montredc_padloop", 3) ":"),
        Q!("    mov             " "[" z!() "+ 8 * " i!() "], " j!()),
        Q!("    inc             " i!()),
        Q!("    cmp             " i!() ", " k!()),
        Q!("    jc              " Label!("Lbignum_montredc_padloop", 3, Before)),

        Q!(Label!("Lbignum_montredc_initialized", 5) ":"),
        Q!("    xor             " c!() ", " c!()),

        Q!("    test            " p!() ", " p!()),
        Q!("    jz              " Label!("Lbignum_montredc_corrective", 6, After)),

        Q!("    xor             " i!() ", " i!()),
        Q!(Label!("Lbignum_montredc_outerloop", 7) ":"),
        Q!("    mov             " e!() ", [" z!() "]"),
        Q!("    mov             " d!() ", " w!()),
        Q!("    imul            " d!() ", " e!()),
        Q!("    mov             " a!() ", [" m!() "]"),
        Q!("    mul             " d!()),
        Q!("    add             " a!() ", " e!()),
        Q!("    mov             " h!() ", rdx"),
        Q!("    mov             " jshort!() ", 1"),
        Q!("    mov             " t!() ", " k!()),
        Q!("    dec             " t!()),
        Q!("    jz              " Label!("Lbignum_montredc_montend", 8, After)),

        Q!(Label!("Lbignum_montredc_montloop", 9) ":"),
        Q!("    adc             " h!() ", [" z!() "+ 8 * " j!() "]"),
        Q!("    sbb             " e!() ", " e!()),
        Q!("    mov             " a!() ", [" m!() "+ 8 * " j!() "]"),
        Q!("    mul             " d!()),
        Q!("    sub             " "rdx, " e!()),
        Q!("    add             " a!() ", " h!()),
        Q!("    mov             " "[" z!() "+ 8 * " j!() "-8], " a!()),
        Q!("    mov             " h!() ", rdx"),
        Q!("    inc             " j!()),
        Q!("    dec             " t!()),
        Q!("    jnz             " Label!("Lbignum_montredc_montloop", 9, Before)),

        Q!(Label!("Lbignum_montredc_montend", 8) ":"),
        Q!("    adc             " h!() ", " c!()),
        Q!("    mov             " cshort!() ", 0"),
        Q!("    adc             " c!() ", 0"),

        Q!("    add             " j!() ", " i!()),
        Q!("    cmp             " j!() ", " n!()),
        Q!("    jnc             " Label!("Lbignum_montredc_offtheend", 12, After)),
        Q!("    mov             " a!() ", [" x!() "+ 8 * " j!() "]"),
        Q!("    add             " h!() ", " a!()),
        Q!("    adc             " c!() ", 0"),
        Q!(Label!("Lbignum_montredc_offtheend", 12) ":"),
        Q!("    mov             " "[" z!() "+ 8 * " k!() "-8], " h!()),

        Q!("    inc             " i!()),
        Q!("    cmp             " i!() ", " p!()),
        Q!("    jc              " Label!("Lbignum_montredc_outerloop", 7, Before)),

        Q!(Label!("Lbignum_montredc_corrective", 6) ":"),

        Q!("    xor             " j!() ", " j!()),
        Q!("    mov             " n!() ", " k!()),
        Q!(Label!("Lbignum_montredc_cmploop", 13) ":"),
        Q!("    mov             " a!() ", [" z!() "+ 8 * " j!() "]"),
        Q!("    sbb             " a!() ", [" m!() "+ 8 * " j!() "]"),
        Q!("    inc             " j!()),
        Q!("    dec             " n!()),
        Q!("    jnz             " Label!("Lbignum_montredc_cmploop", 13, Before)),

        Q!("    sbb             " c!() ", 0"),
        Q!("    sbb             " d!() ", " d!()),
        Q!("    not             " d!()),

        Q!("    xor             " e!() ", " e!()),
        Q!("    xor             " j!() ", " j!()),
        Q!(Label!("Lbignum_montredc_corrloop", 14) ":"),
        Q!("    mov             " a!() ", [" m!() "+ 8 * " j!() "]"),
        Q!("    and             " a!() ", " d!()),
        Q!("    neg             " e!()),
        Q!("    sbb             " "[" z!() "+ 8 * " j!() "], " a!()),
        Q!("    sbb             " e!() ", " e!()),
        Q!("    inc             " j!()),
        Q!("    cmp             " j!() ", " k!()),
        Q!("    jc              " Label!("Lbignum_montredc_corrloop", 14, Before)),

        Q!(Label!("Lbignum_montredc_end", 2) ":"),
        Q!("    add             " "rsp, 8"),
        Cfi!(".cfi_adjust_cfa_offset -(" "8" ")"),
        Q!("    pop             " "r15"),
        Cfi!(".cfi_adjust_cfa_offset -8"),
        Cfi!(".cfi_restore r15"),
        Q!("    pop             " "r14"),
        Cfi!(".cfi_adjust_cfa_offset -8"),
        Cfi!(".cfi_restore r14"),
        Q!("    pop             " "r13"),
        Cfi!(".cfi_adjust_cfa_offset -8"),
        Cfi!(".cfi_restore r13"),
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
