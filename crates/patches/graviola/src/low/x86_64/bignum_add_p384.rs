#![allow(non_upper_case_globals, unused_macros, unused_imports)]
use crate::low::macros::*;

macro_rules! z {
    () => {
        "rdi"
    };
}
macro_rules! x {
    () => {
        "rsi"
    };
}
macro_rules! y {
    () => {
        "rdx"
    };
}

macro_rules! d0 {
    () => {
        "rax"
    };
}
macro_rules! d1 {
    () => {
        "rcx"
    };
}
macro_rules! d2 {
    () => {
        "r8"
    };
}
macro_rules! d3 {
    () => {
        "r9"
    };
}
macro_rules! d4 {
    () => {
        "r10"
    };
}
macro_rules! d5 {
    () => {
        "r11"
    };
}

macro_rules! a {
    () => {
        "rsi"
    };
}
macro_rules! c {
    () => {
        "rdx"
    };
}

macro_rules! ashort {
    () => {
        "esi"
    };
}
macro_rules! cshort {
    () => {
        "edx"
    };
}

pub(crate) fn bignum_add_p384(z: &mut [u64; 6], x: &[u64; 6], y: &[u64; 6]) {
    // SAFETY: inline assembly. see [crate::low::inline_assembly_safety] for safety info.
    unsafe {
        core::arch::asm!(

        Q!("    endbr64         " ),

        Q!("    mov             " d0!() ", [" x!() "]"),
        Q!("    add             " d0!() ", [" y!() "]"),
        Q!("    mov             " d1!() ", [" x!() "+ 8]"),
        Q!("    adc             " d1!() ", [" y!() "+ 8]"),
        Q!("    mov             " d2!() ", [" x!() "+ 16]"),
        Q!("    adc             " d2!() ", [" y!() "+ 16]"),
        Q!("    mov             " d3!() ", [" x!() "+ 24]"),
        Q!("    adc             " d3!() ", [" y!() "+ 24]"),
        Q!("    mov             " d4!() ", [" x!() "+ 32]"),
        Q!("    adc             " d4!() ", [" y!() "+ 32]"),
        Q!("    mov             " d5!() ", [" x!() "+ 40]"),
        Q!("    adc             " d5!() ", [" y!() "+ 40]"),
        Q!("    mov             " cshort!() ", 0"),
        Q!("    adc             " c!() ", " c!()),

        Q!("    mov             " a!() ", 0xffffffff00000001"),
        Q!("    add             " d0!() ", " a!()),
        Q!("    mov             " ashort!() ", 0x00000000ffffffff"),
        Q!("    adc             " d1!() ", " a!()),
        Q!("    adc             " d2!() ", 1"),
        Q!("    adc             " d3!() ", 0"),
        Q!("    adc             " d4!() ", 0"),
        Q!("    adc             " d5!() ", 0"),
        Q!("    adc             " c!() ", -1"),

        Q!("    and             " c!() ", " a!()),
        Q!("    xor             " a!() ", " a!()),
        Q!("    sub             " a!() ", " c!()),

        Q!("    sub             " d0!() ", " a!()),
        Q!("    mov             " "[" z!() "], " d0!()),
        Q!("    sbb             " d1!() ", " c!()),
        Q!("    mov             " "[" z!() "+ 8], " d1!()),

        Q!("    sbb             " d0!() ", " d0!()),
        Q!("    and             " c!() ", " a!()),
        Q!("    neg             " d0!()),

        Q!("    sbb             " d2!() ", " c!()),
        Q!("    mov             " "[" z!() "+ 16], " d2!()),
        Q!("    sbb             " d3!() ", 0"),
        Q!("    mov             " "[" z!() "+ 24], " d3!()),
        Q!("    sbb             " d4!() ", 0"),
        Q!("    mov             " "[" z!() "+ 32], " d4!()),
        Q!("    sbb             " d5!() ", 0"),
        Q!("    mov             " "[" z!() "+ 40], " d5!()),

        inout("rdi") z.as_mut_ptr() => _,
        inout("rsi") x.as_ptr() => _,
        inout("rdx") y.as_ptr() => _,
        out("r10") _,
        out("r11") _,
        out("r8") _,
        out("r9") _,
        out("rax") _,
        out("rcx") _,
            )
    };
}
