const BLOCK_BYTES: usize = 64;

pub fn valid_up_to(bytes: &[u8]) -> usize {
    #[cfg(target_arch = "x86_64")]
    let checked = if std::is_x86_feature_detected!("avx2") {
        x86::valid_blocks(bytes)
    } else {
        0
    };
    #[cfg(target_arch = "aarch64")]
    let checked = arm::valid_blocks(bytes);
    #[cfg(not(any(target_arch = "x86_64", target_arch = "aarch64")))]
    let checked = 0;
    assert!(checked <= bytes.len() && checked % BLOCK_BYTES == 0);
    let start = (checked.saturating_sub(4)..checked)
        .rev()
        .find(|&i| bytes[i] & 0xc0 != 0x80)
        .unwrap_or(checked.saturating_sub(4));
    match std::str::from_utf8(&bytes[start..]) {
        Ok(_) => bytes.len(),
        Err(error) => start + error.valid_up_to(),
    }
}

#[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
mod lookup {
    const TS: u8 = 1 << 0;
    const TL: u8 = 1 << 1;
    const O3: u8 = 1 << 2;
    const BG: u8 = 1 << 3;
    const SR: u8 = 1 << 4;
    const O2: u8 = 1 << 5;
    const B1: u8 = 1 << 6;
    const O4: u8 = 1 << 6;
    const TC: u8 = 1 << 7;
    const CR: u8 = TS | TL | TC;
    const CC: u8 = CR | BG | B1;
    pub(super) const THIRD_BYTE_BIAS: u8 = 0xe0 - 0x80;
    pub(super) const FOURTH_BYTE_BIAS: u8 = 0xf0 - 0x80;
    pub(super) const HIGH_BIT: u8 = 0x80;

    pub(super) const FIRST_HIGH: [u8; 16] = [
        TL,
        TL,
        TL,
        TL,
        TL,
        TL,
        TL,
        TL,
        TC,
        TC,
        TC,
        TC,
        TS | O2,
        TS,
        TS | O3 | SR,
        TS | BG | B1 | O4,
    ];
    pub(super) const FIRST_LOW: [u8; 16] = [
        CR | O3 | O2 | O4,
        CR | O2,
        CR,
        CR,
        CR | BG,
        CC,
        CC,
        CC,
        CC,
        CC,
        CC,
        CC,
        CC,
        CC | SR,
        CC,
        CC,
    ];
    pub(super) const SECOND_HIGH: [u8; 16] = [
        TS,
        TS,
        TS,
        TS,
        TS,
        TS,
        TS,
        TS,
        TL | O2 | TC | O3 | B1 | O4,
        TL | O2 | TC | O3 | BG,
        TL | O2 | TC | SR | BG,
        TL | O2 | TC | SR | BG,
        TS,
        TS,
        TS,
        TS,
    ];
    pub(super) const INCOMPLETE_MAX: [u8; 16] = [
        0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xef, 0xdf,
        0xbf,
    ];
}

#[cfg(target_arch = "x86_64")]
mod x86 {
    use super::BLOCK_BYTES;
    use super::lookup::*;
    use std::arch::x86_64::*;

    const VECTOR_BYTES: usize = 32;

    pub(super) fn valid_blocks(bytes: &[u8]) -> usize {
        let blocks = bytes.len() / BLOCK_BYTES;
        if blocks == 0 {
            return 0;
        }
        unsafe { valid_blocks_avx2(bytes.as_ptr(), blocks) * BLOCK_BYTES }
    }

    #[target_feature(enable = "avx2")]
    fn table(values: &[u8; 16]) -> __m256i {
        let array: [u8; VECTOR_BYTES] = core::array::from_fn(|i| values[i % 16]);
        unsafe { _mm256_loadu_si256(array.as_ptr().cast()) }
    }

    #[target_feature(enable = "avx2")]
    fn prev<const SHIFT: i32>(cur: __m256i, prev: __m256i) -> __m256i {
        _mm256_alignr_epi8::<SHIFT>(cur, _mm256_permute2x128_si256::<0x21>(prev, cur))
    }

    #[target_feature(enable = "avx2")]
    fn errors(input: __m256i, previous_input: __m256i, tables: &[__m256i; 3]) -> __m256i {
        let nibble = _mm256_set1_epi8(0x0f);
        let hi = |v| _mm256_and_si256(_mm256_srli_epi16::<4>(v), nibble);
        let p1 = prev::<15>(input, previous_input);
        let special = _mm256_and_si256(
            _mm256_and_si256(
                _mm256_shuffle_epi8(tables[0], hi(p1)),
                _mm256_shuffle_epi8(tables[1], _mm256_and_si256(p1, nibble)),
            ),
            _mm256_shuffle_epi8(tables[2], hi(input)),
        );
        let third = _mm256_subs_epu8(
            prev::<14>(input, previous_input),
            _mm256_set1_epi8(THIRD_BYTE_BIAS as i8),
        );
        let fourth = _mm256_subs_epu8(
            prev::<13>(input, previous_input),
            _mm256_set1_epi8(FOURTH_BYTE_BIAS as i8),
        );
        let cont = _mm256_and_si256(
            _mm256_or_si256(third, fourth),
            _mm256_set1_epi8(HIGH_BIT as i8),
        );
        _mm256_xor_si256(cont, special)
    }

    #[target_feature(enable = "avx2")]
    unsafe fn valid_blocks_avx2(input: *const u8, blocks: usize) -> usize {
        let tables = [table(&FIRST_HIGH), table(&FIRST_LOW), table(&SECOND_HIGH)];
        let mut inc_arr = [0xff_u8; VECTOR_BYTES];
        inc_arr[16..].copy_from_slice(&INCOMPLETE_MAX);
        let incomplete_max = unsafe { _mm256_loadu_si256(inc_arr.as_ptr().cast()) };
        let (mut prev_in, mut incomplete) = (_mm256_setzero_si256(), _mm256_setzero_si256());
        for block in 0..blocks {
            let start = unsafe { input.add(block * BLOCK_BYTES) };
            let first = unsafe { _mm256_loadu_si256(start.cast()) };
            let second = unsafe { _mm256_loadu_si256(start.add(VECTOR_BYTES).cast()) };
            let error = if _mm256_movemask_epi8(_mm256_or_si256(first, second)) == 0 {
                incomplete
            } else {
                _mm256_or_si256(
                    errors(first, prev_in, &tables),
                    errors(second, first, &tables),
                )
            };
            if _mm256_testz_si256(error, error) == 0 {
                return block;
            }
            incomplete = _mm256_subs_epu8(second, incomplete_max);
            prev_in = second;
        }
        blocks
    }
}

#[cfg(target_arch = "aarch64")]
mod arm {
    use super::BLOCK_BYTES;
    use super::lookup::*;
    use std::arch::aarch64::*;

    pub(super) fn valid_blocks(bytes: &[u8]) -> usize {
        let blocks = bytes.len() / BLOCK_BYTES;
        if blocks == 0 {
            return 0;
        }
        unsafe { valid_blocks_neon(bytes.as_ptr(), blocks) * BLOCK_BYTES }
    }

    #[target_feature(enable = "neon")]
    fn errors(input: uint8x16_t, prev_in: uint8x16_t, tables: &[uint8x16_t; 3]) -> uint8x16_t {
        let p1 = vextq_u8::<15>(prev_in, input);
        let special = vandq_u8(
            vandq_u8(
                vqtbl1q_u8(tables[0], vshrq_n_u8::<4>(p1)),
                vqtbl1q_u8(tables[1], vandq_u8(p1, vdupq_n_u8(0x0f))),
            ),
            vqtbl1q_u8(tables[2], vshrq_n_u8::<4>(input)),
        );
        let third = vqsubq_u8(vextq_u8::<14>(prev_in, input), vdupq_n_u8(THIRD_BYTE_BIAS));
        let fourth = vqsubq_u8(vextq_u8::<13>(prev_in, input), vdupq_n_u8(FOURTH_BYTE_BIAS));
        veorq_u8(
            vandq_u8(vorrq_u8(third, fourth), vdupq_n_u8(HIGH_BIT)),
            special,
        )
    }

    #[target_feature(enable = "neon")]
    unsafe fn valid_blocks_neon(input: *const u8, blocks: usize) -> usize {
        let tables = unsafe {
            [
                vld1q_u8(FIRST_HIGH.as_ptr()),
                vld1q_u8(FIRST_LOW.as_ptr()),
                vld1q_u8(SECOND_HIGH.as_ptr()),
            ]
        };
        let incomplete_max = unsafe { vld1q_u8(INCOMPLETE_MAX.as_ptr()) };
        let (mut prev_in, mut incomplete) = (vdupq_n_u8(0), vdupq_n_u8(0));
        for block in 0..blocks {
            let v = unsafe { vld1q_u8_x4(input.add(block * BLOCK_BYTES)) };
            let any = vorrq_u8(vorrq_u8(v.0, v.1), vorrq_u8(v.2, v.3));
            let error = if vmaxvq_u8(any) < HIGH_BIT {
                incomplete
            } else {
                vorrq_u8(
                    vorrq_u8(errors(v.0, prev_in, &tables), errors(v.1, v.0, &tables)),
                    vorrq_u8(errors(v.2, v.1, &tables), errors(v.3, v.2, &tables)),
                )
            };
            if vmaxvq_u8(error) != 0 {
                return block;
            }
            incomplete = vqsubq_u8(v.3, incomplete_max);
            prev_in = v.3;
        }
        blocks
    }
}
