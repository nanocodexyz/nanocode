#![allow(non_upper_case_globals, unused_macros, unused_imports)]
use crate::low::macros::*;

macro_rules! CHUNKSIZE {
    () => {
        "58"
    };
}

macro_rules! m {
    () => {
        "r8"
    };
}
macro_rules! n {
    () => {
        "r15"
    };
}
macro_rules! k {
    () => {
        "r14"
    };
}
macro_rules! l {
    () => {
        "r13"
    };
}

macro_rules! mat_mm {
    () => {
        "QWORD PTR [rsp]"
    };
}
macro_rules! mat_mn {
    () => {
        "QWORD PTR [rsp + 8]"
    };
}
macro_rules! mat_nm {
    () => {
        "QWORD PTR [rsp + 16]"
    };
}
macro_rules! mat_nn {
    () => {
        "QWORD PTR [rsp + 24]"
    };
}
macro_rules! t {
    () => {
        "QWORD PTR [rsp + 32]"
    };
}
macro_rules! evenor {
    () => {
        "QWORD PTR [rsp + 40]"
    };
}

macro_rules! STACKVARSIZE {
    () => {
        "48"
    };
}

macro_rules! a {
    () => {
        "rax"
    };
}
macro_rules! b {
    () => {
        "rbx"
    };
}
macro_rules! c {
    () => {
        "rcx"
    };
}
macro_rules! d {
    () => {
        "rdx"
    };
}
macro_rules! i {
    () => {
        "r9"
    };
}

macro_rules! c1 {
    () => {
        "r10"
    };
}
macro_rules! c2 {
    () => {
        "r11"
    };
}
macro_rules! h1 {
    () => {
        "r12"
    };
}
macro_rules! h2 {
    () => {
        "rbp"
    };
}
macro_rules! l1 {
    () => {
        "rdi"
    };
}
macro_rules! l2 {
    () => {
        "rsi"
    };
}

macro_rules! m_hi {
    () => {
        "r12"
    };
}
macro_rules! n_hi {
    () => {
        "rbp"
    };
}
macro_rules! m_lo {
    () => {
        "rdi"
    };
}
macro_rules! n_lo {
    () => {
        "rsi"
    };
}

macro_rules! m_m {
    () => {
        "r10"
    };
}
macro_rules! m_n {
    () => {
        "r11"
    };
}
macro_rules! n_m {
    () => {
        "rcx"
    };
}
macro_rules! n_n {
    () => {
        "rdx"
    };
}

macro_rules! ishort {
    () => {
        "r9d"
    };
}
macro_rules! m_mshort {
    () => {
        "r10d"
    };
}
macro_rules! m_nshort {
    () => {
        "r11d"
    };
}
macro_rules! n_mshort {
    () => {
        "ecx"
    };
}
macro_rules! n_nshort {
    () => {
        "edx"
    };
}

macro_rules! arg1 {
    () => {
        "rdi"
    };
}
macro_rules! arg2 {
    () => {
        "rsi"
    };
}
macro_rules! arg3 {
    () => {
        "rdx"
    };
}
macro_rules! arg4 {
    () => {
        "rcx"
    };
}

pub(crate) fn bignum_coprime(x: &[u64], y: &[u64], t: &mut [u64]) -> bool {
    debug_assert!(t.len() >= 2 * core::cmp::max(x.len(), y.len()));
    // SAFETY: inline assembly. see [crate::low::inline_assembly_safety] for safety info.
    let ret = unsafe {
        bignum_coprime_assembly(x.len(), x.as_ptr(), y.len(), y.as_ptr(), t.as_mut_ptr())
    };
    ret > 0
}

#[unsafe(naked)]
unsafe extern "sysv64" fn bignum_coprime_assembly(
    _: usize,
    _: *const u64,
    _: usize,
    _: *const u64,
    _: *mut u64,
) -> u64 {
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
        Q!("    push            " "r14"),
        Cfi!(".cfi_adjust_cfa_offset 8"),
        Cfi!(".cfi_rel_offset r14, 0"),
        Q!("    push            " "r15"),
        Cfi!(".cfi_adjust_cfa_offset 8"),
        Cfi!(".cfi_rel_offset r15, 0"),
        Q!("    sub             " "rsp, " STACKVARSIZE!()),
        Cfi!(".cfi_adjust_cfa_offset " STACKVARSIZE!()),

        Q!("    mov             " "rax, " arg1!()),
        Q!("    cmp             " "rax, " arg3!()),
        Q!("    cmovc           " "rax, " arg3!()),
        Q!("    mov             " k!() ", rax"),

        Q!("    test            " "rax, rax"),
        Q!("    jz              " Label!("Lbignum_coprime_end", 2, After)),

        Q!("    lea             " n!() ", [" m!() "+ 8 * " k!() "]"),

        Q!("    xor             " i!() ", " i!()),
        Q!("    test            " arg1!() ", " arg1!()),
        Q!("    jz              " Label!("Lbignum_coprime_xpadloop", 3, After)),
        Q!(Label!("Lbignum_coprime_xloop", 4) ":"),
        Q!("    mov             " a!() ", [" arg2!() "+ 8 * " i!() "]"),
        Q!("    mov             " "[" m!() "+ 8 * " i!() "], " a!()),
        Q!("    inc             " i!()),
        Q!("    cmp             " i!() ", " arg1!()),
        Q!("    jc              " Label!("Lbignum_coprime_xloop", 4, Before)),
        Q!("    cmp             " i!() ", " k!()),
        Q!("    jnc             " Label!("Lbignum_coprime_xskip", 5, After)),
        Q!(Label!("Lbignum_coprime_xpadloop", 3) ":"),
        Q!("    mov             " "QWORD PTR [" m!() "+ 8 * " i!() "], 0"),
        Q!("    inc             " i!()),
        Q!("    cmp             " i!() ", " k!()),
        Q!("    jc              " Label!("Lbignum_coprime_xpadloop", 3, Before)),
        Q!(Label!("Lbignum_coprime_xskip", 5) ":"),

        Q!("    xor             " i!() ", " i!()),
        Q!("    test            " arg3!() ", " arg3!()),
        Q!("    jz              " Label!("Lbignum_coprime_ypadloop", 6, After)),
        Q!(Label!("Lbignum_coprime_yloop", 7) ":"),
        Q!("    mov             " a!() ", [" arg4!() "+ 8 * " i!() "]"),
        Q!("    mov             " "[" n!() "+ 8 * " i!() "], " a!()),
        Q!("    inc             " i!()),
        Q!("    cmp             " i!() ", " arg3!()),
        Q!("    jc              " Label!("Lbignum_coprime_yloop", 7, Before)),
        Q!("    cmp             " i!() ", " k!()),
        Q!("    jnc             " Label!("Lbignum_coprime_yskip", 8, After)),
        Q!(Label!("Lbignum_coprime_ypadloop", 6) ":"),
        Q!("    mov             " "QWORD PTR [" n!() "+ 8 * " i!() "], 0"),
        Q!("    inc             " i!()),
        Q!("    cmp             " i!() ", " k!()),
        Q!("    jc              " Label!("Lbignum_coprime_ypadloop", 6, Before)),
        Q!(Label!("Lbignum_coprime_yskip", 8) ":"),

        Q!("    lea             " a!() ", [" arg1!() "+ " arg3!() "]"),
        Q!("    shl             " a!() ", 6"),
        Q!("    mov             " t!() ", " a!()),

        Q!("    mov             " a!() ", [" m!() "]"),
        Q!("    mov             " b!() ", [" n!() "]"),
        Q!("    or              " a!() ", " b!()),
        Q!("    mov             " evenor!() ", " a!()),

        Q!("    and             " b!() ", 1"),
        Q!("    sub             " b!() ", 1"),

        Q!("    xor             " i!() ", " i!()),
        Q!(Label!("Lbignum_coprime_swaploop", 9) ":"),
        Q!("    mov             " a!() ", [" m!() "+ 8 * " i!() "]"),
        Q!("    mov             " c!() ", [" n!() "+ 8 * " i!() "]"),
        Q!("    mov             " d!() ", " a!()),
        Q!("    xor             " d!() ", " c!()),
        Q!("    and             " d!() ", " b!()),
        Q!("    xor             " a!() ", " d!()),
        Q!("    xor             " c!() ", " d!()),
        Q!("    mov             " "[" m!() "+ 8 * " i!() "], " a!()),
        Q!("    mov             " "[" n!() "+ 8 * " i!() "], " c!()),
        Q!("    inc             " i!()),
        Q!("    cmp             " i!() ", " k!()),
        Q!("    jnz             " Label!("Lbignum_coprime_swaploop", 9, Before)),

        Q!(Label!("Lbignum_coprime_outerloop", 12) ":"),

        Q!("    mov             " l!() ", " t!()),
        Q!("    add             " l!() ", 63"),
        Q!("    shr             " l!() ", 6"),
        Q!("    cmp             " l!() ", " k!()),
        Q!("    cmovnc          " l!() ", " k!()),

        Q!("    xor             " h1!() ", " h1!()),
        Q!("    xor             " l1!() ", " l1!()),
        Q!("    xor             " h2!() ", " h2!()),
        Q!("    xor             " l2!() ", " l2!()),
        Q!("    xor             " c2!() ", " c2!()),

        Q!("    xor             " i!() ", " i!()),
        Q!(Label!("Lbignum_coprime_toploop", 13) ":"),
        Q!("    mov             " b!() ", [" m!() "+ 8 * " i!() "]"),
        Q!("    mov             " c!() ", [" n!() "+ 8 * " i!() "]"),
        Q!("    mov             " c1!() ", " c2!()),
        Q!("    and             " c1!() ", " h1!()),
        Q!("    and             " c2!() ", " h2!()),
        Q!("    mov             " a!() ", " b!()),
        Q!("    or              " a!() ", " c!()),
        Q!("    neg             " a!()),
        Q!("    cmovc           " l1!() ", " c1!()),
        Q!("    cmovc           " l2!() ", " c2!()),
        Q!("    cmovc           " h1!() ", " b!()),
        Q!("    cmovc           " h2!() ", " c!()),
        Q!("    sbb             " c2!() ", " c2!()),
        Q!("    inc             " i!()),
        Q!("    cmp             " i!() ", " l!()),
        Q!("    jc              " Label!("Lbignum_coprime_toploop", 13, Before)),

        Q!("    mov             " a!() ", " h1!()),
        Q!("    or              " a!() ", " h2!()),
        Q!("    bsr             " c!() ", " a!()),
        Q!("    xor             " c!() ", 63"),
        Q!("    shld            " h1!() ", " l1!() ", cl"),
        Q!("    shld            " h2!() ", " l2!() ", cl"),

        Q!("    mov             " "rax, [" m!() "]"),
        Q!("    mov             " m_lo!() ", rax"),

        Q!("    mov             " "rax, [" n!() "]"),
        Q!("    mov             " n_lo!() ", rax"),

        Q!("    mov             " m_mshort!() ", 1"),
        Q!("    mov             " m_nshort!() ", 0"),
        Q!("    mov             " n_mshort!() ", 0"),
        Q!("    mov             " n_nshort!() ", 1"),
        Q!("    mov             " ishort!() ", " CHUNKSIZE!()),

        Q!("    mov             " mat_mn!() ", " k!()),
        Q!("    mov             " mat_nm!() ", " l!()),
        Q!("    mov             " mat_mm!() ", " m!()),
        Q!("    mov             " mat_nn!() ", " n!()),

        Q!(Label!("Lbignum_coprime_innerloop", 14) ":"),

        Q!("    xor             " "eax, eax"),
        Q!("    xor             " "ebx, ebx"),
        Q!("    xor             " m!() ", " m!()),
        Q!("    xor             " n!() ", " n!()),
        Q!("    bt              " m_lo!() ", 0"),

        Q!("    cmovc           " "rax, " n_hi!()),
        Q!("    cmovc           " "rbx, " n_lo!()),
        Q!("    cmovc           " m!() ", " n_m!()),
        Q!("    cmovc           " n!() ", " n_n!()),

        Q!("    mov             " l!() ", " m_lo!()),
        Q!("    sub             " m_lo!() ", rbx"),
        Q!("    sub             " "rbx, " l!()),
        Q!("    mov             " k!() ", " m_hi!()),
        Q!("    sub             " k!() ", rax"),
        Q!("    cmovc           " n_hi!() ", " m_hi!()),
        Q!("    lea             " m_hi!() ", [" k!() "-1]"),
        Q!("    cmovc           " m_lo!() ", rbx"),
        Q!("    cmovc           " n_lo!() ", " l!()),
        Q!("    not             " m_hi!()),
        Q!("    cmovc           " n_m!() ", " m_m!()),
        Q!("    cmovc           " n_n!() ", " m_n!()),
        Q!("    cmovnc          " m_hi!() ", " k!()),

        Q!("    shr             " m_lo!() ", 1"),
        Q!("    add             " m_m!() ", " m!()),
        Q!("    add             " m_n!() ", " n!()),
        Q!("    shr             " m_hi!() ", 1"),
        Q!("    add             " n_m!() ", " n_m!()),
        Q!("    add             " n_n!() ", " n_n!()),

        Q!("    dec             " i!()),
        Q!("    jnz             " Label!("Lbignum_coprime_innerloop", 14, Before)),

        Q!("    mov             " k!() ", " mat_mn!()),
        Q!("    mov             " l!() ", " mat_nm!()),
        Q!("    mov             " m!() ", " mat_mm!()),
        Q!("    mov             " n!() ", " mat_nn!()),

        Q!("    mov             " mat_mm!() ", " m_m!()),
        Q!("    mov             " mat_mn!() ", " m_n!()),
        Q!("    mov             " mat_nm!() ", " n_m!()),
        Q!("    mov             " mat_nn!() ", " n_n!()),

        Q!("    xor             " i!() ", " i!()),
        Q!("    xor             " h1!() ", " h1!()),
        Q!("    xor             " l1!() ", " l1!()),
        Q!("    xor             " h2!() ", " h2!()),
        Q!("    xor             " l2!() ", " l2!()),
        Q!(Label!("Lbignum_coprime_crossloop", 15) ":"),

        Q!("    mov             " c!() ", [" m!() "+ 8 * " i!() "]"),
        Q!("    mov             " a!() ", " mat_mm!()),
        Q!("    mul             " c!()),
        Q!("    add             " l1!() ", " a!()),
        Q!("    adc             " d!() ", 0"),
        Q!("    mov             " c1!() ", " d!()),

        Q!("    mov             " a!() ", " mat_nm!()),
        Q!("    mul             " c!()),
        Q!("    add             " l2!() ", " a!()),
        Q!("    adc             " d!() ", 0"),
        Q!("    mov             " c2!() ", " d!()),

        Q!("    mov             " c!() ", [" n!() "+ 8 * " i!() "]"),
        Q!("    mov             " a!() ", " mat_mn!()),
        Q!("    mul             " c!()),
        Q!("    sub             " d!() ", " h1!()),

        Q!("    sub             " l1!() ", " a!()),
        Q!("    sbb             " c1!() ", " d!()),
        Q!("    sbb             " h1!() ", " h1!()),
        Q!("    mov             " "[" m!() "+ 8 * " i!() "], " l1!()),
        Q!("    mov             " l1!() ", " c1!()),

        Q!("    mov             " a!() ", " mat_nn!()),
        Q!("    mul             " c!()),
        Q!("    sub             " d!() ", " h2!()),

        Q!("    sub             " l2!() ", " a!()),
        Q!("    sbb             " c2!() ", " d!()),
        Q!("    sbb             " h2!() ", " h2!()),
        Q!("    mov             " "[" n!() "+ 8 * " i!() "], " l2!()),
        Q!("    mov             " l2!() ", " c2!()),

        Q!("    inc             " i!()),
        Q!("    cmp             " i!() ", " l!()),
        Q!("    jc              " Label!("Lbignum_coprime_crossloop", 15, Before)),

        Q!("    xor             " i!() ", " i!()),
        Q!("    mov             " c1!() ", " h1!()),
        Q!("    mov             " c2!() ", " h2!()),
        Q!("    xor             " l1!() ", " h1!()),
        Q!("    xor             " l2!() ", " h2!()),
        Q!(Label!("Lbignum_coprime_optnegloop", 16) ":"),
        Q!("    mov             " a!() ", [" m!() "+ 8 * " i!() "]"),
        Q!("    xor             " a!() ", " h1!()),
        Q!("    neg             " c1!()),
        Q!("    adc             " a!() ", 0"),
        Q!("    sbb             " c1!() ", " c1!()),
        Q!("    mov             " "[" m!() "+ 8 * " i!() "], " a!()),
        Q!("    mov             " a!() ", [" n!() "+ 8 * " i!() "]"),
        Q!("    xor             " a!() ", " h2!()),
        Q!("    neg             " c2!()),
        Q!("    adc             " a!() ", 0"),
        Q!("    sbb             " c2!() ", " c2!()),
        Q!("    mov             " "[" n!() "+ 8 * " i!() "], " a!()),
        Q!("    inc             " i!()),
        Q!("    cmp             " i!() ", " l!()),
        Q!("    jc              " Label!("Lbignum_coprime_optnegloop", 16, Before)),
        Q!("    sub             " l1!() ", " c1!()),
        Q!("    sub             " l2!() ", " c2!()),

        Q!("    mov             " i!() ", " l!()),
        Q!(Label!("Lbignum_coprime_shiftloop", 17) ":"),
        Q!("    mov             " a!() ", [" m!() "+ 8 * " i!() "-8]"),
        Q!("    mov             " h1!() ", " a!()),
        Q!("    shrd            " a!() ", " l1!() ", " CHUNKSIZE!()),
        Q!("    mov             " "[" m!() "+ 8 * " i!() "-8], " a!()),
        Q!("    mov             " l1!() ", " h1!()),
        Q!("    mov             " a!() ", [" n!() "+ 8 * " i!() "-8]"),
        Q!("    mov             " h2!() ", " a!()),
        Q!("    shrd            " a!() ", " l2!() ", " CHUNKSIZE!()),
        Q!("    mov             " "[" n!() "+ 8 * " i!() "-8], " a!()),
        Q!("    mov             " l2!() ", " h2!()),
        Q!("    dec             " i!()),
        Q!("    jnz             " Label!("Lbignum_coprime_shiftloop", 17, Before)),

        Q!("    sub             " t!() ", " CHUNKSIZE!()),
        Q!("    jnbe            " Label!("Lbignum_coprime_outerloop", 12, Before)),

        Q!("    mov             " a!() ", [" n!() "]"),
        Q!("    xor             " a!() ", 1"),
        Q!("    cmp             " k!() ", 1"),
        Q!("    jz              " Label!("Lbignum_coprime_finalcomb", 18, After)),
        Q!("    mov             " ishort!() ", 1"),
        Q!(Label!("Lbignum_coprime_compareloop", 19) ":"),
        Q!("    or              " a!() ", [" n!() "+ 8 * " i!() "]"),
        Q!("    inc             " i!()),
        Q!("    cmp             " i!() ", " k!()),
        Q!("    jc              " Label!("Lbignum_coprime_compareloop", 19, Before)),

        Q!(Label!("Lbignum_coprime_finalcomb", 18) ":"),
        Q!("    neg             " a!()),
        Q!("    sbb             " a!() ", " a!()),
        Q!("    inc             " a!()),
        Q!("    and             " a!() ", " evenor!()),

        Q!(Label!("Lbignum_coprime_end", 2) ":"),
        Q!("    add             " "rsp, " STACKVARSIZE!()),
        Cfi!(".cfi_adjust_cfa_offset -(" STACKVARSIZE!() ")"),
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
