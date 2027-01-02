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

macro_rules! m {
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
        "rbx"
    };
}
macro_rules! w {
    () => {
        "rbx"
    };
}
macro_rules! j {
    () => {
        "rbp"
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
macro_rules! c {
    () => {
        "rcx"
    };
}
macro_rules! h {
    () => {
        "r11"
    };
}
macro_rules! l {
    () => {
        "r10"
    };
}
macro_rules! b {
    () => {
        "r9"
    };
}
macro_rules! n {
    () => {
        "r8"
    };
}

macro_rules! q {
    () => {
        "r8"
    };
}
macro_rules! r {
    () => {
        "r9"
    };
}

macro_rules! ashort {
    () => {
        "eax"
    };
}
macro_rules! ishort {
    () => {
        "ebx"
    };
}
macro_rules! jshort {
    () => {
        "ebp"
    };
}
macro_rules! qshort {
    () => {
        "r8d"
    };
}

pub(crate) fn bignum_montifier(z: &mut [u64], m: &[u64], t: &mut [u64]) {
    debug_assert!(z.len() == m.len());
    debug_assert!(z.len() <= t.len());
    // SAFETY: inline assembly. see [crate::low::inline_assembly_safety] for safety info.
    unsafe { bignum_montifier_assembly(m.len(), z.as_mut_ptr(), m.as_ptr(), t.as_mut_ptr()) };
}

#[unsafe(naked)]
unsafe extern "sysv64" fn bignum_montifier_assembly(
    _: usize,
    _: *mut u64,
    _: *const u64,
    _: *mut u64,
) {
    core::arch::naked_asm!(
        Cfi!(".cfi_startproc"),

        Q!("    endbr64         " ),

        Q!("    push            " "rbp"),
        Cfi!(".cfi_adjust_cfa_offset 8"),
        Cfi!(".cfi_rel_offset rbp, 0"),
        Q!("    push            " "rbx"),
        Cfi!(".cfi_adjust_cfa_offset 8"),
        Cfi!(".cfi_rel_offset rbx, 0"),
        Q!("    push            " "r12"),
        Cfi!(".cfi_adjust_cfa_offset 8"),
        Cfi!(".cfi_rel_offset r12, 0"),
        Q!("    push            " "r13"),
        Cfi!(".cfi_adjust_cfa_offset 8"),
        Cfi!(".cfi_rel_offset r13, 0"),

        Q!("    mov             " m!() ", rdx"),
        Q!("    mov             " t!() ", rcx"),

        Q!("    test            " k!() ", " k!()),
        Q!("    jz              " Label!("Lbignum_montifier_end", 2, After)),

        Q!("    xor             " i!() ", " i!()),
        Q!(Label!("Lbignum_montifier_copyinloop", 3) ":"),
        Q!("    mov             " c!() ", [" m!() "+ 8 * " i!() "]"),
        Q!("    mov             " "[" t!() "+ 8 * " i!() "], " c!()),
        Q!("    inc             " i!()),
        Q!("    cmp             " i!() ", " k!()),
        Q!("    jc              " Label!("Lbignum_montifier_copyinloop", 3, Before)),

        Q!("    mov             " i!() ", " k!()),
        Q!("    dec             " i!()),
        Q!("    jz              " Label!("Lbignum_montifier_normalized", 4, After)),
        Q!(Label!("Lbignum_montifier_normloop", 5) ":"),
        Q!("    xor             " j!() ", " j!()),
        Q!("    mov             " h!() ", " k!()),
        Q!("    neg             " c!()),
        Q!("    mov             " ashort!() ", 0"),
        Q!(Label!("Lbignum_montifier_shufloop", 6) ":"),
        Q!("    mov             " c!() ", " a!()),
        Q!("    mov             " a!() ", [" t!() "+ 8 * " j!() "]"),
        Q!("    cmovc           " c!() ", " a!()),
        Q!("    mov             " "[" t!() "+ 8 * " j!() "], " c!()),
        Q!("    inc             " j!()),
        Q!("    dec             " h!()),
        Q!("    jnz             " Label!("Lbignum_montifier_shufloop", 6, Before)),
        Q!("    dec             " i!()),
        Q!("    jnz             " Label!("Lbignum_montifier_normloop", 5, Before)),

        Q!(Label!("Lbignum_montifier_normalized", 4) ":"),

        Q!("    bsr             " c!() ", " c!()),
        Q!("    xor             " c!() ", 63"),

        Q!("    xor             " b!() ", " b!()),
        Q!("    xor             " i!() ", " i!()),
        Q!(Label!("Lbignum_montifier_bitloop", 7) ":"),
        Q!("    mov             " a!() ", [" t!() "+ 8 * " i!() "]"),
        Q!("    mov             " j!() ", " a!()),
        Q!("    shld            " a!() ", " b!() ", cl"),
        Q!("    mov             " "[" t!() "+ 8 * " i!() "], " a!()),
        Q!("    mov             " b!() ", " j!()),
        Q!("    inc             " i!()),
        Q!("    cmp             " i!() ", " k!()),
        Q!("    jc              " Label!("Lbignum_montifier_bitloop", 7, Before)),

        Q!("    mov             " h!() ", [" t!() "+ 8 * " k!() "-8]"),
        Q!("    mov             " qshort!() ", 1"),
        Q!("    mov             " r!() ", " h!()),
        Q!("    neg             " r!()),
        Q!("    mov             " ishort!() ", 62"),
        Q!(Label!("Lbignum_montifier_estloop", 8) ":"),

        Q!("    add             " q!() ", " q!()),
        Q!("    mov             " a!() ", " h!()),
        Q!("    sub             " a!() ", " r!()),
        Q!("    cmp             " r!() ", " a!()),
        Q!("    sbb             " a!() ", " a!()),
        Q!("    not             " a!()),
        Q!("    sub             " q!() ", " a!()),
        Q!("    add             " r!() ", " r!()),
        Q!("    and             " a!() ", " h!()),
        Q!("    sub             " r!() ", " a!()),
        Q!("    dec             " i!()),
        Q!("    jnz             " Label!("Lbignum_montifier_estloop", 8, Before)),

        Q!("    inc             " r!()),
        Q!("    cmp             " h!() ", " r!()),
        Q!("    adc             " q!() ", 0"),

        Q!("    xor             " c!() ", " c!()),
        Q!("    xor             " i!() ", " i!()),
        Q!(Label!("Lbignum_montifier_mulloop", 9) ":"),
        Q!("    mov             " a!() ", [" t!() "+ 8 * " i!() "]"),
        Q!("    mul             " q!()),
        Q!("    add             " a!() ", " c!()),
        Q!("    adc             " d!() ", 0"),
        Q!("    mov             " "[" z!() "+ 8 * " i!() "], " a!()),
        Q!("    mov             " c!() ", " d!()),
        Q!("    inc             " i!()),
        Q!("    cmp             " i!() ", " k!()),
        Q!("    jc              " Label!("Lbignum_montifier_mulloop", 9, Before)),

        Q!("    mov             " a!() ", 0x4000000000000000"),
        Q!("    sub             " c!() ", " a!()),
        Q!("    sbb             " q!() ", " q!()),
        Q!("    not             " q!()),

        Q!("    xor             " c!() ", " c!()),
        Q!("    xor             " i!() ", " i!()),
        Q!(Label!("Lbignum_montifier_remloop", 12) ":"),
        Q!("    mov             " a!() ", [" t!() "+ 8 * " i!() "]"),
        Q!("    and             " a!() ", " q!()),
        Q!("    neg             " c!()),
        Q!("    sbb             " a!() ", [" z!() "+ 8 * " i!() "]"),
        Q!("    sbb             " c!() ", " c!()),
        Q!("    mov             " "[" z!() "+ 8 * " i!() "], " a!()),
        Q!("    inc             " i!()),
        Q!("    cmp             " i!() ", " k!()),
        Q!("    jc              " Label!("Lbignum_montifier_remloop", 12, Before)),

        Q!("    xor             " c!() ", " c!()),
        Q!("    xor             " j!() ", " j!()),
        Q!("    xor             " b!() ", " b!()),
        Q!(Label!("Lbignum_montifier_dubloop1", 13) ":"),
        Q!("    mov             " a!() ", [" z!() "+ 8 * " j!() "]"),
        Q!("    shrd            " c!() ", " a!() ", 63"),
        Q!("    neg             " b!()),
        Q!("    sbb             " c!() ", [" t!() "+ 8 * " j!() "]"),
        Q!("    sbb             " b!() ", " b!()),
        Q!("    mov             " "[" z!() "+ 8 * " j!() "], " c!()),
        Q!("    mov             " c!() ", " a!()),
        Q!("    inc             " j!()),
        Q!("    cmp             " j!() ", " k!()),
        Q!("    jc              " Label!("Lbignum_montifier_dubloop1", 13, Before)),
        Q!("    shr             " c!() ", 63"),
        Q!("    add             " c!() ", " b!()),
        Q!("    xor             " j!() ", " j!()),
        Q!("    xor             " b!() ", " b!()),
        Q!(Label!("Lbignum_montifier_corrloop1", 14) ":"),
        Q!("    mov             " a!() ", [" t!() "+ 8 * " j!() "]"),
        Q!("    and             " a!() ", " c!()),
        Q!("    neg             " b!()),
        Q!("    adc             " a!() ", [" z!() "+ 8 * " j!() "]"),
        Q!("    sbb             " b!() ", " b!()),
        Q!("    mov             " "[" z!() "+ 8 * " j!() "], " a!()),
        Q!("    inc             " j!()),
        Q!("    cmp             " j!() ", " k!()),
        Q!("    jc              " Label!("Lbignum_montifier_corrloop1", 14, Before)),

        Q!("    xor             " c!() ", " c!()),
        Q!("    xor             " j!() ", " j!()),
        Q!("    xor             " b!() ", " b!()),
        Q!(Label!("Lbignum_montifier_dubloop2", 15) ":"),
        Q!("    mov             " a!() ", [" z!() "+ 8 * " j!() "]"),
        Q!("    shrd            " c!() ", " a!() ", 63"),
        Q!("    neg             " b!()),
        Q!("    sbb             " c!() ", [" t!() "+ 8 * " j!() "]"),
        Q!("    sbb             " b!() ", " b!()),
        Q!("    mov             " "[" z!() "+ 8 * " j!() "], " c!()),
        Q!("    mov             " c!() ", " a!()),
        Q!("    inc             " j!()),
        Q!("    cmp             " j!() ", " k!()),
        Q!("    jc              " Label!("Lbignum_montifier_dubloop2", 15, Before)),
        Q!("    shr             " c!() ", 63"),
        Q!("    add             " c!() ", " b!()),
        Q!("    xor             " j!() ", " j!()),
        Q!("    xor             " b!() ", " b!()),
        Q!(Label!("Lbignum_montifier_corrloop2", 16) ":"),
        Q!("    mov             " a!() ", [" t!() "+ 8 * " j!() "]"),
        Q!("    and             " a!() ", " c!()),
        Q!("    neg             " b!()),
        Q!("    adc             " a!() ", [" z!() "+ 8 * " j!() "]"),
        Q!("    sbb             " b!() ", " b!()),
        Q!("    mov             " "[" z!() "+ 8 * " j!() "], " a!()),
        Q!("    mov             " "[" t!() "+ 8 * " j!() "], " a!()),
        Q!("    inc             " j!()),
        Q!("    cmp             " j!() ", " k!()),
        Q!("    jc              " Label!("Lbignum_montifier_corrloop2", 16, Before)),

        Q!("    xor             " h!() ", " h!()),

        Q!("    lea             " i!() ", [" k!() "+ " k!() "]"),
        Q!(Label!("Lbignum_montifier_modloop", 17) ":"),
        Q!("    xor             " b!() ", " b!()),
        Q!("    mov             " n!() ", " k!()),
        Q!("    xor             " j!() ", " j!()),
        Q!("    xor             " c!() ", " c!()),
        Q!(Label!("Lbignum_montifier_cmaloop", 18) ":"),
        Q!("    adc             " c!() ", " b!()),
        Q!("    sbb             " l!() ", " l!()),
        Q!("    mov             " a!() ", [" z!() "+ 8 * " j!() "]"),
        Q!("    mul             " h!()),
        Q!("    sub             " d!() ", " l!()),
        Q!("    add             " a!() ", " c!()),
        Q!("    mov             " b!() ", [" t!() "+ 8 * " j!() "]"),
        Q!("    mov             " "[" t!() "+ 8 * " j!() "], " a!()),
        Q!("    mov             " c!() ", " d!()),
        Q!("    inc             " j!()),
        Q!("    dec             " n!()),
        Q!("    jnz             " Label!("Lbignum_montifier_cmaloop", 18, Before)),
        Q!("    adc             " b!() ", " c!()),
        Q!("    mov             " h!() ", " b!()),

        Q!("    sbb             " l!() ", " l!()),

        Q!("    xor             " j!() ", " j!()),
        Q!("    xor             " c!() ", " c!()),
        Q!(Label!("Lbignum_montifier_oaloop", 19) ":"),
        Q!("    mov             " a!() ", [" t!() "+ 8 * " j!() "]"),
        Q!("    mov             " b!() ", [" z!() "+ 8 * " j!() "]"),
        Q!("    and             " b!() ", " l!()),
        Q!("    neg             " c!()),
        Q!("    adc             " a!() ", " b!()),
        Q!("    sbb             " c!() ", " c!()),
        Q!("    mov             " "[" t!() "+ 8 * " j!() "], " a!()),
        Q!("    inc             " j!()),
        Q!("    cmp             " j!() ", " k!()),
        Q!("    jc              " Label!("Lbignum_montifier_oaloop", 19, Before)),
        Q!("    sub             " h!() ", " c!()),

        Q!("    dec             " i!()),
        Q!("    jnz             " Label!("Lbignum_montifier_modloop", 17, Before)),

        Q!("    mov             " a!() ", [" m!() "]"),
        Q!("    mov             " c!() ", " a!()),
        Q!("    mov             " w!() ", " a!()),
        Q!("    shl             " c!() ", 2"),
        Q!("    sub             " w!() ", " c!()),
        Q!("    xor             " w!() ", 2"),
        Q!("    mov             " c!() ", " w!()),
        Q!("    imul            " c!() ", " a!()),
        Q!("    mov             " ashort!() ", 2"),
        Q!("    add             " a!() ", " c!()),
        Q!("    add             " c!() ", 1"),
        Q!("    imul            " w!() ", " a!()),
        Q!("    imul            " c!() ", " c!()),
        Q!("    mov             " ashort!() ", 1"),
        Q!("    add             " a!() ", " c!()),
        Q!("    imul            " w!() ", " a!()),
        Q!("    imul            " c!() ", " c!()),
        Q!("    mov             " ashort!() ", 1"),
        Q!("    add             " a!() ", " c!()),
        Q!("    imul            " w!() ", " a!()),
        Q!("    imul            " c!() ", " c!()),
        Q!("    mov             " ashort!() ", 1"),
        Q!("    add             " a!() ", " c!()),
        Q!("    imul            " w!() ", " a!()),

        Q!("    mov             " c!() ", [" t!() "]"),
        Q!("    mov             " b!() ", " w!()),
        Q!("    imul            " b!() ", " c!()),

        Q!("    mov             " a!() ", [" m!() "]"),
        Q!("    mul             " b!()),
        Q!("    add             " a!() ", " c!()),
        Q!("    mov             " c!() ", " d!()),
        Q!("    mov             " jshort!() ", 1"),
        Q!("    mov             " n!() ", " k!()),
        Q!("    dec             " n!()),
        Q!("    jz              " Label!("Lbignum_montifier_amontend", 20, After)),
        Q!(Label!("Lbignum_montifier_amontloop", 21) ":"),
        Q!("    adc             " c!() ", [" t!() "+ 8 * " j!() "]"),
        Q!("    sbb             " l!() ", " l!()),
        Q!("    mov             " a!() ", [" m!() "+ 8 * " j!() "]"),
        Q!("    mul             " b!()),
        Q!("    sub             " d!() ", " l!()),
        Q!("    add             " a!() ", " c!()),
        Q!("    mov             " "[" t!() "+ 8 * " j!() "-8], " a!()),
        Q!("    mov             " c!() ", " d!()),
        Q!("    inc             " j!()),
        Q!("    dec             " n!()),
        Q!("    jnz             " Label!("Lbignum_montifier_amontloop", 21, Before)),
        Q!(Label!("Lbignum_montifier_amontend", 20) ":"),
        Q!("    adc             " h!() ", " c!()),
        Q!("    sbb             " l!() ", " l!()),
        Q!("    mov             " "[" t!() "+ 8 * " k!() "-8], " h!()),

        Q!("    xor             " j!() ", " j!()),
        Q!("    xor             " c!() ", " c!()),
        Q!(Label!("Lbignum_montifier_aosloop", 22) ":"),
        Q!("    mov             " a!() ", [" t!() "+ 8 * " j!() "]"),
        Q!("    mov             " b!() ", [" m!() "+ 8 * " j!() "]"),
        Q!("    and             " b!() ", " l!()),
        Q!("    neg             " c!()),
        Q!("    sbb             " a!() ", " b!()),
        Q!("    sbb             " c!() ", " c!()),
        Q!("    mov             " "[" z!() "+ 8 * " j!() "], " a!()),
        Q!("    inc             " j!()),
        Q!("    cmp             " j!() ", " k!()),
        Q!("    jc              " Label!("Lbignum_montifier_aosloop", 22, Before)),

        Q!("    mov             " h!() ", " k!()),

        Q!(Label!("Lbignum_montifier_montouterloop", 23) ":"),
        Q!("    mov             " c!() ", [" z!() "]"),
        Q!("    mov             " b!() ", " w!()),
        Q!("    imul            " b!() ", " c!()),
        Q!("    mov             " a!() ", [" m!() "]"),
        Q!("    mul             " b!()),
        Q!("    add             " a!() ", " c!()),
        Q!("    mov             " c!() ", " d!()),
        Q!("    mov             " jshort!() ", 1"),
        Q!("    mov             " n!() ", " k!()),
        Q!("    dec             " n!()),
        Q!("    jz              " Label!("Lbignum_montifier_montend", 24, After)),
        Q!(Label!("Lbignum_montifier_montloop", 25) ":"),
        Q!("    adc             " c!() ", [" z!() "+ 8 * " j!() "]"),
        Q!("    sbb             " l!() ", " l!()),
        Q!("    mov             " a!() ", [" m!() "+ 8 * " j!() "]"),
        Q!("    mul             " b!()),
        Q!("    sub             " d!() ", " l!()),
        Q!("    add             " a!() ", " c!()),
        Q!("    mov             " "[" z!() "+ 8 * " j!() "-8], " a!()),
        Q!("    mov             " c!() ", " d!()),
        Q!("    inc             " j!()),
        Q!("    dec             " n!()),
        Q!("    jnz             " Label!("Lbignum_montifier_montloop", 25, Before)),
        Q!(Label!("Lbignum_montifier_montend", 24) ":"),
        Q!("    adc             " c!() ", 0"),
        Q!("    mov             " "[" z!() "+ 8 * " k!() "-8], " c!()),

        Q!("    dec             " h!()),
        Q!("    jnz             " Label!("Lbignum_montifier_montouterloop", 23, Before)),

        Q!("    xor             " j!() ", " j!()),
        Q!("    mov             " n!() ", " k!()),
        Q!(Label!("Lbignum_montifier_cmploop", 26) ":"),
        Q!("    mov             " a!() ", [" z!() "+ 8 * " j!() "]"),
        Q!("    sbb             " a!() ", [" m!() "+ 8 * " j!() "]"),
        Q!("    inc             " j!()),
        Q!("    dec             " n!()),
        Q!("    jnz             " Label!("Lbignum_montifier_cmploop", 26, Before)),
        Q!("    sbb             " d!() ", " d!()),
        Q!("    not             " d!()),

        Q!("    xor             " l!() ", " l!()),
        Q!("    xor             " j!() ", " j!()),
        Q!(Label!("Lbignum_montifier_corrloop", 27) ":"),
        Q!("    mov             " a!() ", [" m!() "+ 8 * " j!() "]"),
        Q!("    and             " a!() ", " d!()),
        Q!("    neg             " l!()),
        Q!("    sbb             " "[" z!() "+ 8 * " j!() "], " a!()),
        Q!("    sbb             " l!() ", " l!()),
        Q!("    inc             " j!()),
        Q!("    cmp             " j!() ", " k!()),
        Q!("    jc              " Label!("Lbignum_montifier_corrloop", 27, Before)),

        Q!(Label!("Lbignum_montifier_end", 2) ":"),
        Q!("    pop             " "r13"),
        Cfi!(".cfi_adjust_cfa_offset -8"),
        Cfi!(".cfi_restore r13"),
        Q!("    pop             " "r12"),
        Cfi!(".cfi_adjust_cfa_offset -8"),
        Cfi!(".cfi_restore r12"),
        Q!("    pop             " "rbx"),
        Cfi!(".cfi_adjust_cfa_offset -8"),
        Cfi!(".cfi_restore rbx"),
        Q!("    pop             " "rbp"),
        Cfi!(".cfi_adjust_cfa_offset -8"),
        Cfi!(".cfi_restore rbp"),
        Q!("    ret             " ),
        Cfi!(".cfi_endproc"),
    )
}
