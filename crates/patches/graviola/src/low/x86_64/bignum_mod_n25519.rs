#![allow(non_upper_case_globals, unused_macros, unused_imports)]
use crate::low::macros::*;

macro_rules! z {
    () => {
        "rdi"
    };
}
macro_rules! k {
    () => {
        "rsi"
    };
}
macro_rules! x {
    () => {
        "rcx"
    };
}

macro_rules! m0 {
    () => {
        "r8"
    };
}
macro_rules! m1 {
    () => {
        "r9"
    };
}
macro_rules! m2 {
    () => {
        "r10"
    };
}
macro_rules! m3 {
    () => {
        "r11"
    };
}
macro_rules! d {
    () => {
        "r12"
    };
}

macro_rules! q {
    () => {
        "rbx"
    };
}

pub(crate) fn bignum_mod_n25519(z: &mut [u64; 4], x: &[u64]) {
    // SAFETY: inline assembly. see [crate::low::inline_assembly_safety] for safety info.
    unsafe { bignum_mod_n25519_assembly(z.as_mut_ptr(), x.len(), x.as_ptr()) };
}

#[unsafe(naked)]
unsafe extern "sysv64" fn bignum_mod_n25519_assembly(_: *mut u64, _: usize, _: *const u64) {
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

        Q!("    cmp             " k!() ", 4"),
        Q!("    jc              " Label!("Lbignum_mod_n25519_shortinput", 2, After)),

        Q!("    sub             " k!() ", 4"),
        Q!("    mov             " m3!() ", [rdx + 8 * " k!() "+ 24]"),
        Q!("    mov             " m2!() ", [rdx + 8 * " k!() "+ 16]"),
        Q!("    mov             " m1!() ", [rdx + 8 * " k!() "+ 8]"),
        Q!("    mov             " m0!() ", [rdx + 8 * " k!() "]"),

        Q!("    mov             " x!() ", rdx"),

        Q!("    mov             " q!() ", " m3!()),
        Q!("    shr             " q!() ", 60"),

        Q!("    shl             " m3!() ", 4"),
        Q!("    shr             " m3!() ", 4"),

        Q!("    mov             " "rax, 0x5812631a5cf5d3ed"),
        Q!("    mul             " q!()),
        Q!("    mov             " "rbp, rax"),
        Q!("    mov             " d!() ", rdx"),

        Q!("    mov             " "rax, 0x14def9dea2f79cd6"),
        Q!("    mul             " q!()),
        Q!("    add             " d!() ", rax"),
        Q!("    adc             " "rdx, 0"),

        Q!("    sub             " m0!() ", rbp"),
        Q!("    sbb             " m1!() ", " d!()),
        Q!("    sbb             " m2!() ", rdx"),
        Q!("    sbb             " m3!() ", 0"),

        Q!("    sbb             " "rbx, rbx"),

        Q!("    mov             " "rax, 0x5812631a5cf5d3ed"),
        Q!("    and             " "rax, rbx"),
        Q!("    mov             " "rdx, 0x14def9dea2f79cd6"),
        Q!("    and             " "rdx, rbx"),
        Q!("    mov             " "rbx, 0x1000000000000000"),
        Q!("    and             " "rbx, rax"),

        Q!("    add             " m0!() ", rax"),
        Q!("    adc             " m1!() ", rdx"),
        Q!("    adc             " m2!() ", 0"),
        Q!("    adc             " m3!() ", rbx"),

        Q!("    test            " k!() ", " k!()),
        Q!("    jz              " Label!("Lbignum_mod_n25519_writeback", 3, After)),

        Q!(Label!("Lbignum_mod_n25519_loop", 4) ":"),

        Q!("    mov             " q!() ", " m3!()),
        Q!("    shld            " q!() ", " m2!() ", 4"),
        Q!("    shr             " m3!() ", 60"),
        Q!("    sub             " q!() ", " m3!()),
        Q!("    shl             " m2!() ", 4"),
        Q!("    shrd            " m2!() ", " m3!() ", 4"),

        Q!("    mov             " "rax, 0x5812631a5cf5d3ed"),
        Q!("    mul             " q!()),
        Q!("    mov             " "rbp, rax"),
        Q!("    mov             " m3!() ", rdx"),

        Q!("    mov             " "rax, 0x14def9dea2f79cd6"),
        Q!("    mul             " q!()),
        Q!("    add             " m3!() ", rax"),
        Q!("    adc             " "rdx, 0"),

        Q!("    mov             " d!() ", [" x!() "+ 8 * " k!() "-8]"),

        Q!("    sub             " d!() ", rbp"),
        Q!("    sbb             " m0!() ", " m3!()),
        Q!("    sbb             " m1!() ", rdx"),
        Q!("    sbb             " m2!() ", 0"),

        Q!("    sbb             " "rbx, rbx"),

        Q!("    mov             " "rax, 0x5812631a5cf5d3ed"),
        Q!("    and             " "rax, rbx"),
        Q!("    mov             " "rdx, 0x14def9dea2f79cd6"),
        Q!("    and             " "rdx, rbx"),
        Q!("    mov             " "rbx, 0x1000000000000000"),
        Q!("    and             " "rbx, rax"),

        Q!("    add             " d!() ", rax"),
        Q!("    adc             " m0!() ", rdx"),
        Q!("    adc             " m1!() ", 0"),
        Q!("    adc             " m2!() ", rbx"),

        Q!("    mov             " m3!() ", " m2!()),
        Q!("    mov             " m2!() ", " m1!()),
        Q!("    mov             " m1!() ", " m0!()),
        Q!("    mov             " m0!() ", " d!()),

        Q!("    dec             " k!()),
        Q!("    jnz             " Label!("Lbignum_mod_n25519_loop", 4, Before)),
        Q!("    jmp             " Label!("Lbignum_mod_n25519_writeback", 3, After)),

        Q!(Label!("Lbignum_mod_n25519_shortinput", 2) ":"),

        Q!("    xor             " m0!() ", " m0!()),
        Q!("    xor             " m1!() ", " m1!()),
        Q!("    xor             " m2!() ", " m2!()),
        Q!("    xor             " m3!() ", " m3!()),

        Q!("    test            " k!() ", " k!()),
        Q!("    jz              " Label!("Lbignum_mod_n25519_writeback", 3, After)),
        Q!("    mov             " m0!() ", [rdx]"),
        Q!("    dec             " k!()),
        Q!("    jz              " Label!("Lbignum_mod_n25519_writeback", 3, After)),
        Q!("    mov             " m1!() ", [rdx + 8]"),
        Q!("    dec             " k!()),
        Q!("    jz              " Label!("Lbignum_mod_n25519_writeback", 3, After)),
        Q!("    mov             " m2!() ", [rdx + 16]"),

        Q!(Label!("Lbignum_mod_n25519_writeback", 3) ":"),

        Q!("    mov             " "[" z!() "], " m0!()),
        Q!("    mov             " "[" z!() "+ 8], " m1!()),
        Q!("    mov             " "[" z!() "+ 16], " m2!()),
        Q!("    mov             " "[" z!() "+ 24], " m3!()),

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
