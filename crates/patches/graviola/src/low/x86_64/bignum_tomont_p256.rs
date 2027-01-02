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

macro_rules! d {
    () => {
        "rax"
    };
}
macro_rules! u {
    () => {
        "rdx"
    };
}
macro_rules! v {
    () => {
        "rcx"
    };
}

macro_rules! dshort {
    () => {
        "eax"
    };
}
macro_rules! ushort {
    () => {
        "edx"
    };
}

macro_rules! mulpadd {
    ($high:expr, $low:expr, $m:expr) => { Q!(
        "mulx rcx, rax, " $m ";\n"
        "adcx " $low ", rax;\n"
        "adox " $high ", rcx"
    )}
}

pub(crate) fn bignum_tomont_p256(z: &mut [u64; 4], x: &[u64; 4]) {
    // SAFETY: inline assembly. see [crate::low::inline_assembly_safety] for safety info.
    unsafe { bignum_tomont_p256_assembly(z.as_mut_ptr(), x.as_ptr()) };
}

#[unsafe(naked)]
unsafe extern "sysv64" fn bignum_tomont_p256_assembly(_: *mut u64, _: *const u64) {
    core::arch::naked_asm!(
        Cfi!(".cfi_startproc"),

        Q!("    endbr64         " ),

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

        Q!("    xor             " "r13, r13"),
        Q!("    mov             " "edx, 0x0000000000000003"),
        Q!("    mulx            " "r9, r8, [" x!() "]"),
        Q!("    mulx            " "r10, rcx, [" x!() "+ 8]"),
        Q!("    adcx            " "r9, rcx"),
        Q!("    mulx            " "r11, rcx, [" x!() "+ 16]"),
        Q!("    adcx            " "r10, rcx"),
        Q!("    mulx            " "r12, rcx, [" x!() "+ 24]"),
        Q!("    adcx            " "r11, rcx"),
        Q!("    adcx            " "r12, r13"),

        Q!("    mov             " "rdx, 0xfffffffbffffffff"),
        Q!("    xor             " "r14, r14"),
        mulpadd!("r10", "r9", Q!("[" x!() "]")),
        mulpadd!("r11", "r10", Q!("[" x!() "+" "8" "]")),
        mulpadd!("r12", "r11", Q!("[" x!() "+" "16" "]")),
        mulpadd!("r13", "r12", Q!("[" x!() "+" "24" "]")),
        Q!("    adc             " "r13, r14"),

        Q!("    xor             " "r15, r15"),
        Q!("    mov             " "rdx, 0x0000000100000000"),
        mulpadd!("r10", "r9", "r8"),
        mulpadd!("r11", "r10", "r9"),
        Q!("    mov             " "rdx, 0xffffffff00000001"),
        mulpadd!("r12", "r11", "r8"),
        mulpadd!("r13", "r12", "r9"),
        Q!("    adcx            " "r13, r15"),
        Q!("    adox            " "r14, r15"),
        Q!("    adcx            " "r14, r15"),

        Q!("    mov             " "rdx, 0xfffffffffffffffe"),
        Q!("    xor             " "r8, r8"),
        mulpadd!("r11", "r10", Q!("[" x!() "]")),
        mulpadd!("r12", "r11", Q!("[" x!() "+" "8" "]")),
        mulpadd!("r13", "r12", Q!("[" x!() "+" "16" "]")),
        mulpadd!("r14", "r13", Q!("[" x!() "+" "24" "]")),
        Q!("    adcx            " "r14, r8"),
        Q!("    adox            " "r15, r8"),
        Q!("    adcx            " "r15, r8"),

        Q!("    mov             " "rdx, 0x00000004fffffffd"),
        Q!("    xor             " "r9, r9"),
        mulpadd!("r12", "r11", Q!("[" x!() "]")),
        mulpadd!("r13", "r12", Q!("[" x!() "+" "8" "]")),
        mulpadd!("r14", "r13", Q!("[" x!() "+" "16" "]")),
        mulpadd!("r15", "r14", Q!("[" x!() "+" "24" "]")),
        Q!("    adcx            " "r15, r9"),
        Q!("    adox            " "r8, r9"),
        Q!("    adcx            " "r8, r9"),

        Q!("    xor             " "r9, r9"),
        Q!("    mov             " "rdx, 0x0000000100000000"),
        mulpadd!("r12", "r11", "r10"),
        mulpadd!("r13", "r12", "r11"),
        Q!("    mov             " "rdx, 0xffffffff00000001"),
        mulpadd!("r14", "r13", "r10"),
        mulpadd!("r15", "r14", "r11"),
        Q!("    adcx            " "r15, r9"),
        Q!("    adox            " "r8, r9"),
        Q!("    adcx            " "r8, r9"),

        Q!("    mov             " ushort!() ", 0x00000000ffffffff"),
        Q!("    mov             " v!() ", 0xffffffff00000001"),

        Q!("    mov             " d!() ", -2"),
        Q!("    sub             " d!() ", r12"),
        Q!("    mov             " d!() ", " u!()),
        Q!("    sbb             " d!() ", r13"),
        Q!("    mov             " dshort!() ", 0"),
        Q!("    sbb             " d!() ", r14"),
        Q!("    mov             " d!() ", " v!()),
        Q!("    sbb             " d!() ", r15"),

        Q!("    mov             " dshort!() ", 0"),
        Q!("    sbb             " d!() ", r8"),
        Q!("    and             " u!() ", " d!()),
        Q!("    and             " v!() ", " d!()),

        Q!("    sub             " "r12, " d!()),
        Q!("    sbb             " "r13, " u!()),
        Q!("    sbb             " "r14, 0"),
        Q!("    sbb             " "r15, " v!()),

        Q!("    mov             " "[" z!() "], r12"),
        Q!("    mov             " "[" z!() "+ 8], r13"),
        Q!("    mov             " "[" z!() "+ 16], r14"),
        Q!("    mov             " "[" z!() "+ 24], r15"),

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
        Q!("    ret             " ),
        Cfi!(".cfi_endproc"),
    )
}
