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

macro_rules! mulpadd {
    ($high:expr, $low:expr, $m:expr) => { Q!(
        "mulx rcx, rax, " $m ";\n"
        "adcx " $low ", rax;\n"
        "adox " $high ", rcx"
    )}
}

pub(crate) fn bignum_demont_p256(z: &mut [u64; 4], x: &[u64; 4]) {
    // SAFETY: inline assembly. see [crate::low::inline_assembly_safety] for safety info.
    unsafe { bignum_demont_p256_assembly(z.as_mut_ptr(), x.as_ptr()) };
}

#[unsafe(naked)]
unsafe extern "sysv64" fn bignum_demont_p256_assembly(_: *mut u64, _: *const u64) {
    core::arch::naked_asm!(
        Cfi!(".cfi_startproc"),

        Q!("    endbr64         " ),

        Q!("    push            " "rbx"),
        Cfi!(".cfi_adjust_cfa_offset 8"),
        Cfi!(".cfi_rel_offset rbx, 0"),

        Q!("    mov             " "r8, [" x!() "]"),
        Q!("    mov             " "r9, [" x!() "+ 8]"),
        Q!("    mov             " "r10, [" x!() "+ 16]"),
        Q!("    mov             " "r11, [" x!() "+ 24]"),

        Q!("    xor             " "rbx, rbx"),
        Q!("    xor             " "rsi, rsi"),

        Q!("    mov             " "rdx, 0x0000000100000000"),
        mulpadd!("r10", "r9", "r8"),
        mulpadd!("r11", "r10", "r9"),
        Q!("    mov             " "rdx, 0xffffffff00000001"),
        mulpadd!("rbx", "r11", "r8"),
        mulpadd!("rsi", "rbx", "r9"),
        Q!("    mov             " "r8d, 0"),
        Q!("    adcx            " "rsi, r8"),

        Q!("    xor             " "r9, r9"),

        Q!("    mov             " "rdx, 0x0000000100000000"),
        mulpadd!("rbx", "r11", "r10"),
        mulpadd!("rsi", "rbx", "r11"),
        Q!("    mov             " "rdx, 0xffffffff00000001"),
        mulpadd!("r8", "rsi", "r10"),
        mulpadd!("r9", "r8", "r11"),
        Q!("    mov             " "r10d, 0"),
        Q!("    adcx            " "r9, r10"),

        Q!("    mov             " "[" z!() "], rbx"),
        Q!("    mov             " "[" z!() "+ 8], rsi"),
        Q!("    mov             " "[" z!() "+ 16], r8"),
        Q!("    mov             " "[" z!() "+ 24], r9"),

        Q!("    pop             " "rbx"),
        Cfi!(".cfi_adjust_cfa_offset -8"),
        Cfi!(".cfi_restore rbx"),
        Q!("    ret             " ),
        Cfi!(".cfi_endproc"),
    )
}
