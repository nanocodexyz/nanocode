#![allow(non_upper_case_globals, unused_macros, unused_imports)]
use crate::low::macros::*;

macro_rules! reduce {
    ($m4:expr, $m3:expr, $m2:expr, $m1:expr, $m0:expr) => { Q!(
        "mov rbx, " $m4 ";\n"
        "shld rbx, " $m3 ", 0x4;\n"
        "shr " $m4 ", 0x3c;\n"
        "sub rbx, " $m4 ";\n"
        "shl " $m3 ", 0x4;\n"
        "shrd " $m3 ", " $m4 ", 0x4;\n"
        "movabs rax, 0x5812631a5cf5d3ed;\n"
        "mul rbx;\n"
        "mov rbp, rax;\n"
        "mov rcx, rdx;\n"
        "movabs rax, 0x14def9dea2f79cd6;\n"
        "mul rbx;\n"
        "add rcx, rax;\n"
        "adc rdx, 0x0;\n"
        "sub " $m0 ", rbp;\n"
        "sbb " $m1 ", rcx;\n"
        "sbb " $m2 ", rdx;\n"
        "sbb " $m3 ", 0x0;\n"
        "sbb rbx, rbx;\n"
        "movabs rax, 0x5812631a5cf5d3ed;\n"
        "and rax, rbx;\n"
        "movabs rdx, 0x14def9dea2f79cd6;\n"
        "and rdx, rbx;\n"
        "movabs rbx, 0x1000000000000000;\n"
        "and rbx, rax;\n"
        "add " $m0 ", rax;\n"
        "adc " $m1 ", rdx;\n"
        "adc " $m2 ", 0x0;\n"
        "adc " $m3 ", rbx"
    )}
}

macro_rules! reduce0 {
    ($m3:expr, $m2:expr, $m1:expr, $m0:expr) => { Q!(
        "mov rbx, " $m3 ";\n"
        "shr rbx, 60;\n"
        "shl " $m3 ", 4;\n"
        "shr " $m3 ", 4;\n"
        "movabs rax, 0x5812631a5cf5d3ed;\n"
        "mul rbx;\n"
        "mov rbp, rax;\n"
        "mov rcx, rdx;\n"
        "movabs rax, 0x14def9dea2f79cd6;\n"
        "mul rbx;\n"
        "add rcx, rax;\n"
        "adc rdx, 0x0;\n"
        "sub " $m0 ", rbp;\n"
        "sbb " $m1 ", rcx;\n"
        "sbb " $m2 ", rdx;\n"
        "sbb " $m3 ", 0x0;\n"
        "sbb rbx, rbx;\n"
        "movabs rax, 0x5812631a5cf5d3ed;\n"
        "and rax, rbx;\n"
        "movabs rdx, 0x14def9dea2f79cd6;\n"
        "and rdx, rbx;\n"
        "movabs rbx, 0x1000000000000000;\n"
        "and rbx, rax;\n"
        "add " $m0 ", rax;\n"
        "adc " $m1 ", rdx;\n"
        "adc " $m2 ", 0x0;\n"
        "adc " $m3 ", rbx"
    )}
}

pub(crate) fn bignum_madd_n25519(z: &mut [u64; 4], x: &[u64; 4], y: &[u64; 4], c: &[u64; 4]) {
    // SAFETY: inline assembly. see [crate::low::inline_assembly_safety] for safety info.
    unsafe { bignum_madd_n25519_assembly(z.as_mut_ptr(), x.as_ptr(), y.as_ptr(), c.as_ptr()) };
}

#[unsafe(naked)]
unsafe extern "sysv64" fn bignum_madd_n25519_assembly(
    _: *mut u64,
    _: *const u64,
    _: *const u64,
    _: *const u64,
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

        Q!("    mov             " "r8, [rcx]"),
        Q!("    mov             " "r9, [rcx + 8]"),
        Q!("    mov             " "r10, [rcx + 16]"),
        Q!("    mov             " "r11, [rcx + 24]"),
        Q!("    mov             " "rcx, rdx"),
        Q!("    xor             " "ebp, ebp"),
        Q!("    mov             " "rdx, [rcx]"),
        Q!("    mulx            " "rbx, rax, [rsi]"),
        Q!("    adcx            " "r8, rax"),
        Q!("    adox            " "r9, rbx"),
        Q!("    mulx            " "rbx, rax, [rsi + 0x8]"),
        Q!("    adcx            " "r9, rax"),
        Q!("    adox            " "r10, rbx"),
        Q!("    mulx            " "rbx, rax, [rsi + 0x10]"),
        Q!("    adcx            " "r10, rax"),
        Q!("    adox            " "r11, rbx"),
        Q!("    mulx            " "r12, rax, [rsi + 0x18]"),
        Q!("    adcx            " "r11, rax"),
        Q!("    adox            " "r12, rbp"),
        Q!("    adcx            " "r12, rbp"),
        Q!("    xor             " "ebp, ebp"),
        Q!("    mov             " "rdx, [rcx + 0x8]"),
        Q!("    mulx            " "rbx, rax, [rsi]"),
        Q!("    adcx            " "r9, rax"),
        Q!("    adox            " "r10, rbx"),
        Q!("    mulx            " "rbx, rax, [rsi + 0x8]"),
        Q!("    adcx            " "r10, rax"),
        Q!("    adox            " "r11, rbx"),
        Q!("    mulx            " "rbx, rax, [rsi + 0x10]"),
        Q!("    adcx            " "r11, rax"),
        Q!("    adox            " "r12, rbx"),
        Q!("    mulx            " "r13, rax, [rsi + 0x18]"),
        Q!("    adcx            " "r12, rax"),
        Q!("    adox            " "r13, rbp"),
        Q!("    adcx            " "r13, rbp"),
        Q!("    xor             " "ebp, ebp"),
        Q!("    mov             " "rdx, [rcx + 0x10]"),
        Q!("    mulx            " "rbx, rax, [rsi]"),
        Q!("    adcx            " "r10, rax"),
        Q!("    adox            " "r11, rbx"),
        Q!("    mulx            " "rbx, rax, [rsi + 0x8]"),
        Q!("    adcx            " "r11, rax"),
        Q!("    adox            " "r12, rbx"),
        Q!("    mulx            " "rbx, rax, [rsi + 0x10]"),
        Q!("    adcx            " "r12, rax"),
        Q!("    adox            " "r13, rbx"),
        Q!("    mulx            " "r14, rax, [rsi + 0x18]"),
        Q!("    adcx            " "r13, rax"),
        Q!("    adox            " "r14, rbp"),
        Q!("    adcx            " "r14, rbp"),
        Q!("    xor             " "ebp, ebp"),
        Q!("    mov             " "rdx, [rcx + 0x18]"),
        Q!("    mulx            " "rbx, rax, [rsi]"),
        Q!("    adcx            " "r11, rax"),
        Q!("    adox            " "r12, rbx"),
        Q!("    mulx            " "rbx, rax, [rsi + 0x8]"),
        Q!("    adcx            " "r12, rax"),
        Q!("    adox            " "r13, rbx"),
        Q!("    mulx            " "rbx, rax, [rsi + 0x10]"),
        Q!("    adcx            " "r13, rax"),
        Q!("    adox            " "r14, rbx"),
        Q!("    mulx            " "r15, rax, [rsi + 0x18]"),
        Q!("    adcx            " "r14, rax"),
        Q!("    adox            " "r15, rbp"),
        Q!("    adcx            " "r15, rbp"),

        reduce0!("r15", "r14", "r13", "r12"),
        reduce!("r15", "r14", "r13", "r12", "r11"),
        reduce!("r14", "r13", "r12", "r11", "r10"),
        reduce!("r13", "r12", "r11", "r10", "r9"),
        reduce!("r12", "r11", "r10", "r9", "r8"),

        Q!("    mov             " "[rdi], r8"),
        Q!("    mov             " "[rdi + 8], r9"),
        Q!("    mov             " "[rdi + 16], r10"),
        Q!("    mov             " "[rdi + 24], r11"),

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
