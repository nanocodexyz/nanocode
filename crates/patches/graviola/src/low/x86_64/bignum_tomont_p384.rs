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

macro_rules! zero {
    () => {
        "rbp"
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
        "rsi"
    };
}

macro_rules! vshort {
    () => {
        "ecx"
    };
}
macro_rules! wshort {
    () => {
        "esi"
    };
}

macro_rules! mulpadd {
    ($high:expr, $low:expr, $m:expr) => { Q!(
        "mulx rcx, rax, " $m ";\n"
        "adcx " $low ", rax;\n"
        "adox " $high ", rcx"
    )}
}

macro_rules! montredc {
    ($d7:expr, $d6:expr, $d5:expr, $d4:expr, $d3:expr, $d2:expr, $d1:expr, $d0:expr) => { Q!(
        "mov rdx, " $d0 ";\n"
        "shl rdx, 32;\n"
        "add rdx, " $d0 ";\n"
        "xor ebp, ebp;\n"
        "mov rax, 0xffffffff00000001;\n"
        "mulx rax, rcx, rax;\n"
        "mov ecx, 0x00000000ffffffff;\n"
        "mulx rcx, " $d0 ", rcx;\n"
        "adc rax, " $d0 ";\n"
        "adc rcx, rdx;\n"
        "adc ebp, ebp;\n"
        "sub " $d1 ", rax;\n"
        "sbb " $d2 ", rcx;\n"
        "sbb " $d3 ", rbp;\n"
        "sbb " $d4 ", 0;\n"
        "sbb " $d5 ", 0;\n"
        "sbb rdx, 0;\n"
        "add " $d6 ", rdx;\n"
        "adc " $d7 ", 0"
    )}
}

pub(crate) fn bignum_tomont_p384(z: &mut [u64; 6], x: &[u64; 6]) {
    // SAFETY: inline assembly. see [crate::low::inline_assembly_safety] for safety info.
    unsafe { bignum_tomont_p384_assembly(z.as_mut_ptr(), x.as_ptr()) };
}

#[unsafe(naked)]
unsafe extern "sysv64" fn bignum_tomont_p384_assembly(_: *mut u64, _: *const u64) {
    core::arch::naked_asm!(
        Cfi!(".cfi_startproc"),

        Q!("    endbr64         " ),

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

        Q!("    mov             " "rdx, 0xfffffffe00000001"),
        Q!("    mulx            " "r9, r8, [" x!() "]"),
        Q!("    mulx            " "r10, rcx, [" x!() "+ 8]"),
        Q!("    add             " "r9, rcx"),
        Q!("    mulx            " "r11, rcx, [" x!() "+ 16]"),
        Q!("    adc             " "r10, rcx"),
        Q!("    mulx            " "r12, rcx, [" x!() "+ 24]"),
        Q!("    adc             " "r11, rcx"),
        Q!("    mulx            " "r13, rcx, [" x!() "+ 32]"),
        Q!("    adc             " "r12, rcx"),
        Q!("    mulx            " "r14, rcx, [" x!() "+ 40]"),
        Q!("    adc             " "r13, rcx"),
        Q!("    adc             " "r14, 0"),

        Q!("    xor             " "r15, r15"),
        montredc!("r15", "r14", "r13", "r12", "r11", "r10", "r9", "r8"),

        Q!("    xor             " zero!() ", " zero!()),
        Q!("    mov             " "rdx, 0x0000000200000000"),
        Q!("    xor             " "r8, r8"),
        mulpadd!("r10", "r9", Q!("[" x!() "]")),
        mulpadd!("r11", "r10", Q!("[" x!() "+" "8" "]")),
        mulpadd!("r12", "r11", Q!("[" x!() "+" "16" "]")),
        mulpadd!("r13", "r12", Q!("[" x!() "+" "24" "]")),
        mulpadd!("r14", "r13", Q!("[" x!() "+" "32" "]")),
        mulpadd!("r15", "r14", Q!("[" x!() "+" "40" "]")),
        Q!("    adcx            " "r15, " zero!()),
        Q!("    adox            " "r8, " zero!()),
        Q!("    adcx            " "r8, " zero!()),

        montredc!("r8", "r15", "r14", "r13", "r12", "r11", "r10", "r9"),

        Q!("    xor             " zero!() ", " zero!()),
        Q!("    mov             " "rdx, 0xfffffffe00000000"),
        Q!("    xor             " "r9, r9"),
        mulpadd!("r11", "r10", Q!("[" x!() "]")),
        mulpadd!("r12", "r11", Q!("[" x!() "+" "8" "]")),
        mulpadd!("r13", "r12", Q!("[" x!() "+" "16" "]")),
        mulpadd!("r14", "r13", Q!("[" x!() "+" "24" "]")),
        mulpadd!("r15", "r14", Q!("[" x!() "+" "32" "]")),
        mulpadd!("r8", "r15", Q!("[" x!() "+" "40" "]")),
        Q!("    adcx            " "r8, " zero!()),
        Q!("    adox            " "r9, " zero!()),
        Q!("    adcx            " "r9, " zero!()),

        montredc!("r9", "r8", "r15", "r14", "r13", "r12", "r11", "r10"),

        Q!("    xor             " zero!() ", " zero!()),
        Q!("    mov             " "rdx, 0x0000000200000000"),
        Q!("    xor             " "r10, r10"),
        mulpadd!("r12", "r11", Q!("[" x!() "]")),
        mulpadd!("r13", "r12", Q!("[" x!() "+" "8" "]")),
        mulpadd!("r14", "r13", Q!("[" x!() "+" "16" "]")),
        mulpadd!("r15", "r14", Q!("[" x!() "+" "24" "]")),
        mulpadd!("r8", "r15", Q!("[" x!() "+" "32" "]")),
        mulpadd!("r9", "r8", Q!("[" x!() "+" "40" "]")),
        Q!("    adcx            " "r9, " zero!()),
        Q!("    adox            " "r10, " zero!()),
        Q!("    adcx            " "r10, " zero!()),

        montredc!("r10", "r9", "r8", "r15", "r14", "r13", "r12", "r11"),

        Q!("    xor             " "r11, r11"),
        Q!("    add             " "r12, [" x!() "]"),
        Q!("    adc             " "r13, [" x!() "+ 8]"),
        Q!("    adc             " "r14, [" x!() "+ 16]"),
        Q!("    adc             " "r15, [" x!() "+ 24]"),
        Q!("    adc             " "r8, [" x!() "+ 32]"),
        Q!("    adc             " "r9, [" x!() "+ 40]"),
        Q!("    adc             " "r10, 0"),
        Q!("    adc             " "r11, 0"),

        montredc!("r11", "r10", "r9", "r8", "r15", "r14", "r13", "r12"),

        Q!("    xor             " "r12, r12"),

        montredc!("r12", "r11", "r10", "r9", "r8", "r15", "r14", "r13"),

        Q!("    mov             " u!() ", 0xffffffff00000001"),
        Q!("    mov             " vshort!() ", 0x00000000ffffffff"),
        Q!("    mov             " wshort!() ", 0x0000000000000001"),

        Q!("    mov             " d!() ", r14"),
        Q!("    add             " d!() ", " u!()),
        Q!("    mov             " d!() ", r15"),
        Q!("    adc             " d!() ", " v!()),
        Q!("    mov             " d!() ", r8"),
        Q!("    adc             " d!() ", " w!()),
        Q!("    mov             " d!() ", r9"),
        Q!("    adc             " d!() ", 0"),
        Q!("    mov             " d!() ", r10"),
        Q!("    adc             " d!() ", 0"),
        Q!("    mov             " d!() ", r11"),
        Q!("    adc             " d!() ", 0"),

        Q!("    adc             " "r12, 0"),

        Q!("    neg             " "r12"),

        Q!("    and             " u!() ", r12"),
        Q!("    and             " v!() ", r12"),
        Q!("    and             " w!() ", r12"),

        Q!("    add             " "r14, " u!()),
        Q!("    adc             " "r15, " v!()),
        Q!("    adc             " "r8, " w!()),
        Q!("    adc             " "r9, 0"),
        Q!("    adc             " "r10, 0"),
        Q!("    adc             " "r11, 0"),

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
        Q!("    ret             " ),
        Cfi!(".cfi_endproc"),
    )
}
