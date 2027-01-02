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
        "r10"
    };
}
macro_rules! w {
    () => {
        "r11"
    };
}

macro_rules! zero {
    () => {
        "rbp"
    };
}
macro_rules! zeroe {
    () => {
        "ebp"
    };
}

macro_rules! mulpadd {
    ($high:expr, $low:expr, $m:expr) => { Q!(
        "mulx rbx, rax, " $m ";\n"
        "adcx " $low ", rax;\n"
        "adox " $high ", rbx"
    )}
}

macro_rules! montreds {
    ($d6:expr, $d5:expr, $d4:expr, $d3:expr, $d2:expr, $d1:expr, $d0:expr) => { Q!(
        "mov rdx, " $d0 ";\n"
        "shl rdx, 32;\n"
        "add rdx, " $d0 ";\n"
        "mov rax, 0xffffffff00000001;\n"
        "mulx rax, " $d0 ", rax;\n"
        "mov ebx, 0x00000000ffffffff;\n"
        "mulx " $d0 ", rbx, rbx;\n"
        "add rax, rbx;\n"
        "adc " $d0 ", rdx;\n"
        "mov ebx, 0;\n"
        "adc rbx, rbx;\n"
        "sub " $d1 ", rax;\n"
        "sbb " $d2 ", " $d0 ";\n"
        "sbb " $d3 ", rbx;\n"
        "sbb " $d4 ", 0;\n"
        "sbb " $d5 ", 0;\n"
        "mov " $d6 ", rdx;\n"
        "sbb " $d6 ", 0"
    )}
}

pub(crate) fn bignum_montsqr_p384(z: &mut [u64; 6], x: &[u64; 6]) {
    // SAFETY: inline assembly. see [crate::low::inline_assembly_safety] for safety info.
    unsafe { bignum_montsqr_p384_assembly(z.as_mut_ptr(), x.as_ptr()) };
}

#[unsafe(naked)]
unsafe extern "sysv64" fn bignum_montsqr_p384_assembly(_: *mut u64, _: *const u64) {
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

        Q!("    mov             " "rdx, [" x!() "]"),
        Q!("    mulx            " "r10, r9, [" x!() "+ 8]"),
        Q!("    mulx            " "r12, r11, [" x!() "+ 24]"),
        Q!("    mulx            " "r14, r13, [" x!() "+ 40]"),
        Q!("    mov             " "rdx, [" x!() "+ 24]"),
        Q!("    mulx            " "rcx, r15, [" x!() "+ 32]"),

        Q!("    xor             " zeroe!() ", " zeroe!()),

        Q!("    mov             " "rdx, [" x!() "+ 16]"),
        mulpadd!("r11", "r10", Q!("[" x!() "]")),
        mulpadd!("r12", "r11", Q!("[" x!() "+" "8" "]")),
        Q!("    mov             " "rdx, [" x!() "+ 8]"),
        mulpadd!("r13", "r12", Q!("[" x!() "+" "24" "]")),
        mulpadd!("r14", "r13", Q!("[" x!() "+" "32" "]")),
        mulpadd!("r15", "r14", Q!("[" x!() "+" "40" "]")),
        Q!("    adcx            " "r15, " zero!()),
        Q!("    adox            " "rcx, " zero!()),
        Q!("    adc             " "rcx, " zero!()),

        Q!("    xor             " zeroe!() ", " zeroe!()),

        Q!("    mov             " "rdx, [" x!() "+ 32]"),
        mulpadd!("r13", "r12", Q!("[" x!() "]")),
        Q!("    mov             " "rdx, [" x!() "+ 16]"),
        mulpadd!("r14", "r13", Q!("[" x!() "+" "24" "]")),
        mulpadd!("r15", "r14", Q!("[" x!() "+" "32" "]")),
        Q!("    mulx            " "rdx, rax, [" x!() "+ 40]"),
        Q!("    adcx            " "r15, rax"),
        Q!("    adox            " "rcx, rdx"),

        Q!("    mov             " "rdx, [" x!() "+ 40]"),
        Q!("    mulx            " "rbp, rbx, [" x!() "+ 32]"),
        Q!("    mulx            " "rdx, rax, [" x!() "+ 24]"),
        Q!("    adcx            " "rcx, rax"),
        Q!("    adox            " "rbx, rdx"),
        Q!("    mov             " "eax, 0"),
        Q!("    adcx            " "rbx, rax"),
        Q!("    adox            " "rbp, rax"),
        Q!("    adc             " "rbp, rax"),

        Q!("    xor             " "rax, rax"),

        Q!("    mov             " "rdx, [" x!() "]"),
        Q!("    mulx            " "rax, r8, [" x!() "]"),
        Q!("    adcx            " "r9, r9"),
        Q!("    adox            " "r9, rax"),
        Q!("    mov             " "rdx, [" x!() "+ 8]"),
        Q!("    mulx            " "rdx, rax, rdx"),
        Q!("    adcx            " "r10, r10"),
        Q!("    adox            " "r10, rax"),
        Q!("    adcx            " "r11, r11"),
        Q!("    adox            " "r11, rdx"),
        Q!("    mov             " "rdx, [" x!() "+ 16]"),
        Q!("    mulx            " "rdx, rax, rdx"),
        Q!("    adcx            " "r12, r12"),
        Q!("    adox            " "r12, rax"),
        Q!("    adcx            " "r13, r13"),
        Q!("    adox            " "r13, rdx"),
        Q!("    mov             " "rdx, [" x!() "+ 24]"),
        Q!("    mulx            " "rdx, rax, rdx"),
        Q!("    adcx            " "r14, r14"),
        Q!("    adox            " "r14, rax"),
        Q!("    adcx            " "r15, r15"),
        Q!("    adox            " "r15, rdx"),
        Q!("    mov             " "rdx, [" x!() "+ 32]"),
        Q!("    mulx            " "rdx, rax, rdx"),
        Q!("    adcx            " "rcx, rcx"),
        Q!("    adox            " "rcx, rax"),
        Q!("    adcx            " "rbx, rbx"),
        Q!("    adox            " "rbx, rdx"),
        Q!("    mov             " "rdx, [" x!() "+ 40]"),
        Q!("    mulx            " "rsi, rax, rdx"),
        Q!("    adcx            " "rbp, rbp"),
        Q!("    adox            " "rbp, rax"),
        Q!("    mov             " "eax, 0"),
        Q!("    adcx            " "rsi, rax"),
        Q!("    adox            " "rsi, rax"),

        Q!("    mov             " "[" z!() "], rbx"),

        montreds!("r8", "r13", "r12", "r11", "r10", "r9", "r8"),
        montreds!("r9", "r8", "r13", "r12", "r11", "r10", "r9"),
        montreds!("r10", "r9", "r8", "r13", "r12", "r11", "r10"),
        montreds!("r11", "r10", "r9", "r8", "r13", "r12", "r11"),
        montreds!("r12", "r11", "r10", "r9", "r8", "r13", "r12"),
        montreds!("r13", "r12", "r11", "r10", "r9", "r8", "r13"),

        Q!("    mov             " "rbx, [" z!() "]"),

        Q!("    add             " "r14, r8"),
        Q!("    adc             " "r15, r9"),
        Q!("    adc             " "rcx, r10"),
        Q!("    adc             " "rbx, r11"),
        Q!("    adc             " "rbp, r12"),
        Q!("    adc             " "rsi, r13"),
        Q!("    mov             " "r8d, 0"),
        Q!("    adc             " "r8, r8"),

        Q!("    xor             " "r11, r11"),
        Q!("    xor             " "r12, r12"),
        Q!("    xor             " "r13, r13"),
        Q!("    mov             " "rax, 0xffffffff00000001"),
        Q!("    add             " "rax, r14"),
        Q!("    mov             " "r9d, 0x00000000ffffffff"),
        Q!("    adc             " "r9, r15"),
        Q!("    mov             " "r10d, 0x0000000000000001"),
        Q!("    adc             " "r10, rcx"),
        Q!("    adc             " "r11, rbx"),
        Q!("    adc             " "r12, rbp"),
        Q!("    adc             " "r13, rsi"),
        Q!("    adc             " "r8, 0"),

        Q!("    cmovnz          " "r14, rax"),
        Q!("    cmovnz          " "r15, r9"),
        Q!("    cmovnz          " "rcx, r10"),
        Q!("    cmovnz          " "rbx, r11"),
        Q!("    cmovnz          " "rbp, r12"),
        Q!("    cmovnz          " "rsi, r13"),

        Q!("    mov             " "[" z!() "], r14"),
        Q!("    mov             " "[" z!() "+ 8], r15"),
        Q!("    mov             " "[" z!() "+ 16], rcx"),
        Q!("    mov             " "[" z!() "+ 24], rbx"),
        Q!("    mov             " "[" z!() "+ 32], rbp"),
        Q!("    mov             " "[" z!() "+ 40], rsi"),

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
