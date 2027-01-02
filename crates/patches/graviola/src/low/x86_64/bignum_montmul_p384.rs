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
        "rcx"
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
macro_rules! w {
    () => {
        "rbx"
    };
}

macro_rules! mulpadd {
    ($high:expr, $low:expr, $m:expr) => { Q!(
        "mulx rbx, rax, " $m ";\n"
        "adcx " $low ", rax;\n"
        "adox " $high ", rbx"
    )}
}

macro_rules! montredc {
    ($d7:expr, $d6:expr, $d5:expr, $d4:expr, $d3:expr, $d2:expr, $d1:expr, $d0:expr) => { Q!(
        "mov rdx, " $d0 ";\n"
        "shl rdx, 32;\n"
        "add rdx, " $d0 ";\n"
        "xor ebp, ebp;\n"
        "mov rax, 0xffffffff00000001;\n"
        "mulx rax, rbx, rax;\n"
        "mov ebx, 0x00000000ffffffff;\n"
        "mulx rbx, " $d0 ", rbx;\n"
        "adc rax, " $d0 ";\n"
        "adc rbx, rdx;\n"
        "adc ebp, ebp;\n"
        "sub " $d1 ", rax;\n"
        "sbb " $d2 ", rbx;\n"
        "sbb " $d3 ", rbp;\n"
        "sbb " $d4 ", 0;\n"
        "sbb " $d5 ", 0;\n"
        "sbb rdx, 0;\n"
        "add " $d6 ", rdx;\n"
        "adc " $d7 ", 0"
    )}
}

pub(crate) fn bignum_montmul_p384(z: &mut [u64; 6], x: &[u64; 6], y: &[u64; 6]) {
    // SAFETY: inline assembly. see [crate::low::inline_assembly_safety] for safety info.
    unsafe { bignum_montmul_p384_assembly(z.as_mut_ptr(), x.as_ptr(), y.as_ptr()) };
}

#[unsafe(naked)]
unsafe extern "sysv64" fn bignum_montmul_p384_assembly(_: *mut u64, _: *const u64, _: *const u64) {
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

        Q!("    mov             " y!() ", rdx"),

        Q!("    mov             " "rdx, [" y!() "]"),
        Q!("    xor             " "r15d, r15d"),
        Q!("    mulx            " "r9, r8, [" x!() "]"),
        Q!("    mulx            " "r10, rbx, [" x!() "+ 8]"),
        Q!("    add             " "r9, rbx"),
        Q!("    mulx            " "r11, rbx, [" x!() "+ 16]"),
        Q!("    adc             " "r10, rbx"),
        Q!("    mulx            " "r12, rbx, [" x!() "+ 24]"),
        Q!("    adc             " "r11, rbx"),
        Q!("    mulx            " "r13, rbx, [" x!() "+ 32]"),
        Q!("    adc             " "r12, rbx"),
        Q!("    mulx            " "r14, rbx, [" x!() "+ 40]"),
        Q!("    adc             " "r13, rbx"),
        Q!("    adc             " "r14, r15"),

        montredc!("r15", "r14", "r13", "r12", "r11", "r10", "r9", "r8"),

        Q!("    mov             " "rdx, [" y!() "+ 8]"),
        Q!("    xor             " "r8d, r8d"),
        mulpadd!("r10", "r9", Q!("[" x!() "]")),
        mulpadd!("r11", "r10", Q!("[" x!() "+" "8" "]")),
        mulpadd!("r12", "r11", Q!("[" x!() "+" "16" "]")),
        mulpadd!("r13", "r12", Q!("[" x!() "+" "24" "]")),
        mulpadd!("r14", "r13", Q!("[" x!() "+" "32" "]")),
        Q!("    adox            " "r15, r8"),
        Q!("    mulx            " "rbx, rax, [" x!() "+ 40]"),
        Q!("    adc             " "r14, rax"),
        Q!("    adc             " "r15, rbx"),
        Q!("    adc             " "r8, r8"),

        montredc!("r8", "r15", "r14", "r13", "r12", "r11", "r10", "r9"),

        Q!("    mov             " "rdx, [" y!() "+ 16]"),
        Q!("    xor             " "r9d, r9d"),
        mulpadd!("r11", "r10", Q!("[" x!() "]")),
        mulpadd!("r12", "r11", Q!("[" x!() "+" "8" "]")),
        mulpadd!("r13", "r12", Q!("[" x!() "+" "16" "]")),
        mulpadd!("r14", "r13", Q!("[" x!() "+" "24" "]")),
        mulpadd!("r15", "r14", Q!("[" x!() "+" "32" "]")),
        Q!("    adox            " "r8, r9"),
        Q!("    mulx            " "rbx, rax, [" x!() "+ 40]"),
        Q!("    adc             " "r15, rax"),
        Q!("    adc             " "r8, rbx"),
        Q!("    adc             " "r9, r9"),

        montredc!("r9", "r8", "r15", "r14", "r13", "r12", "r11", "r10"),

        Q!("    mov             " "rdx, [" y!() "+ 24]"),
        Q!("    xor             " "r10d, r10d"),
        mulpadd!("r12", "r11", Q!("[" x!() "]")),
        mulpadd!("r13", "r12", Q!("[" x!() "+" "8" "]")),
        mulpadd!("r14", "r13", Q!("[" x!() "+" "16" "]")),
        mulpadd!("r15", "r14", Q!("[" x!() "+" "24" "]")),
        mulpadd!("r8", "r15", Q!("[" x!() "+" "32" "]")),
        Q!("    adox            " "r9, r10"),
        Q!("    mulx            " "rbx, rax, [" x!() "+ 40]"),
        Q!("    adc             " "r8, rax"),
        Q!("    adc             " "r9, rbx"),
        Q!("    adc             " "r10, r10"),

        montredc!("r10", "r9", "r8", "r15", "r14", "r13", "r12", "r11"),

        Q!("    mov             " "rdx, [" y!() "+ 32]"),
        Q!("    xor             " "r11d, r11d"),
        mulpadd!("r13", "r12", Q!("[" x!() "]")),
        mulpadd!("r14", "r13", Q!("[" x!() "+" "8" "]")),
        mulpadd!("r15", "r14", Q!("[" x!() "+" "16" "]")),
        mulpadd!("r8", "r15", Q!("[" x!() "+" "24" "]")),
        mulpadd!("r9", "r8", Q!("[" x!() "+" "32" "]")),
        Q!("    adox            " "r10, r11"),
        Q!("    mulx            " "rbx, rax, [" x!() "+ 40]"),
        Q!("    adc             " "r9, rax"),
        Q!("    adc             " "r10, rbx"),
        Q!("    adc             " "r11, r11"),

        montredc!("r11", "r10", "r9", "r8", "r15", "r14", "r13", "r12"),

        Q!("    mov             " "rdx, [" y!() "+ 40]"),
        Q!("    xor             " "r12d, r12d"),
        mulpadd!("r14", "r13", Q!("[" x!() "]")),
        mulpadd!("r15", "r14", Q!("[" x!() "+" "8" "]")),
        mulpadd!("r8", "r15", Q!("[" x!() "+" "16" "]")),
        mulpadd!("r9", "r8", Q!("[" x!() "+" "24" "]")),
        mulpadd!("r10", "r9", Q!("[" x!() "+" "32" "]")),
        Q!("    adox            " "r11, r12"),
        Q!("    mulx            " "rbx, rax, [" x!() "+ 40]"),
        Q!("    adc             " "r10, rax"),
        Q!("    adc             " "r11, rbx"),
        Q!("    adc             " "r12, r12"),

        montredc!("r12", "r11", "r10", "r9", "r8", "r15", "r14", "r13"),

        Q!("    xor             " "edx, edx"),
        Q!("    xor             " "ebp, ebp"),
        Q!("    xor             " "r13d, r13d"),

        Q!("    mov             " "rax, 0xffffffff00000001"),
        Q!("    add             " "rax, r14"),
        Q!("    mov             " "ebx, 0x00000000ffffffff"),
        Q!("    adc             " "rbx, r15"),
        Q!("    mov             " "ecx, 0x0000000000000001"),
        Q!("    adc             " "rcx, r8"),
        Q!("    adc             " "rdx, r9"),
        Q!("    adc             " "rbp, r10"),
        Q!("    adc             " "r13, r11"),
        Q!("    adc             " "r12, 0"),

        Q!("    cmovnz          " "r14, rax"),
        Q!("    cmovnz          " "r15, rbx"),
        Q!("    cmovnz          " "r8, rcx"),
        Q!("    cmovnz          " "r9, rdx"),
        Q!("    cmovnz          " "r10, rbp"),
        Q!("    cmovnz          " "r11, r13"),

        Q!("    mov             " "[" z!() "], r14"),
        Q!("    mov             " "[" z!() "+ 8], r15"),
        Q!("    mov             " "[" z!() "+ 16], r8"),
        Q!("    mov             " "[" z!() "+ 24], r9"),
        Q!("    mov             " "[" z!() "+ 32], r10"),
        Q!("    mov             " "[" z!() "+ 40], r11"),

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
