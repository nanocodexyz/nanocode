use std::fmt;

const PAD: u8 = b'=';
const INVALID: u8 = 0xff;
const SEXTET_MASK: u8 = 0x3f;
const STANDARD_SYMBOLS: &[u8; 64] =
    b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
const URL_SAFE_SYMBOLS: &[u8; 64] =
    b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";
const STANDARD_DECODE: [u8; 256] = decode_table(STANDARD_SYMBOLS);
const URL_SAFE_DECODE: [u8; 256] = decode_table(URL_SAFE_SYMBOLS);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Alphabet {
    Standard,
    UrlSafe,
}

impl Alphabet {
    const fn symbols(self) -> &'static [u8; 64] {
        match self {
            Self::Standard => STANDARD_SYMBOLS,
            Self::UrlSafe => URL_SAFE_SYMBOLS,
        }
    }

    const fn decode_table(self) -> &'static [u8; 256] {
        match self {
            Self::Standard => &STANDARD_DECODE,
            Self::UrlSafe => &URL_SAFE_DECODE,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DecodePadding {
    Canonical,
    Indifferent,
    Forbidden,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Engine {
    alphabet: Alphabet,
    encode_padding: bool,
    decode_padding: DecodePadding,
    decode_trailing_bits: bool,
}

pub const STANDARD: Engine = Engine::new(Alphabet::Standard, true, DecodePadding::Canonical, false);
pub const STANDARD_NO_PAD: Engine =
    Engine::new(Alphabet::Standard, false, DecodePadding::Forbidden, false);
pub const URL_SAFE: Engine = Engine::new(Alphabet::UrlSafe, true, DecodePadding::Canonical, false);
pub const URL_SAFE_NO_PAD: Engine =
    Engine::new(Alphabet::UrlSafe, false, DecodePadding::Forbidden, false);

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DecodeError {
    InvalidByte(usize, u8),
    InvalidLength(usize),
    InvalidLastSymbol(usize, u8),
    InvalidPadding,
}

impl fmt::Display for DecodeError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match *self {
            Self::InvalidByte(index, byte) => {
                write!(formatter, "Invalid symbol {byte}, offset {index}.")
            }
            Self::InvalidLength(length) => write!(formatter, "Invalid input length: {length}"),
            Self::InvalidLastSymbol(index, byte) => {
                write!(formatter, "Invalid last symbol {byte}, offset {index}.")
            }
            Self::InvalidPadding => write!(formatter, "Invalid padding"),
        }
    }
}

impl std::error::Error for DecodeError {}

pub const fn encoded_length(bytes: usize, padding: bool) -> Option<usize> {
    let remainder = bytes % 3;
    let Some(complete) = (bytes / 3).checked_mul(4) else {
        return None;
    };
    if remainder == 0 {
        Some(complete)
    } else if padding {
        complete.checked_add(4)
    } else {
        complete.checked_add(remainder + 1)
    }
}

impl Engine {
    pub const fn new(
        alphabet: Alphabet,
        encode_padding: bool,
        decode_padding: DecodePadding,
        decode_trailing_bits: bool,
    ) -> Self {
        Self {
            alphabet,
            encode_padding,
            decode_padding,
            decode_trailing_bits,
        }
    }

    pub fn encode(&self, input: impl AsRef<[u8]>) -> String {
        let mut output = String::new();
        self.encode_string(input, &mut output);
        output
    }

    pub fn encode_string(&self, input: impl AsRef<[u8]>, output: &mut String) {
        let input = input.as_ref();
        let length = encoded_length(input.len(), self.encode_padding)
            .expect("integer overflow when calculating buffer size");
        let start = output.len();
        let end = start
            .checked_add(length)
            .expect("an encoded string fits in usize");
        let bytes = unsafe { output.as_mut_vec() };
        bytes.resize(end, 0);
        let written = self.encode_into(input, &mut bytes[start..]);
        if written != length || !bytes[start..].is_ascii() {
            bytes.truncate(start);
            panic!("the encoder fills the encoded length with alphabet symbols and padding");
        }
    }

    fn encode_into(&self, input: &[u8], output: &mut [u8]) -> usize {
        let symbols = self.alphabet.symbols();
        #[cfg(target_arch = "x86_64")]
        let consumed = if std::is_x86_feature_detected!("avx2") {
            x86::encode(input, output, self.alphabet)
        } else {
            0
        };
        #[cfg(target_arch = "aarch64")]
        let consumed = arm::encode(input, output, self.alphabet);
        #[cfg(not(any(target_arch = "x86_64", target_arch = "aarch64")))]
        let consumed = 0;
        assert_eq!(consumed % 3, 0);
        let mut written = consumed / 3 * 4;
        let mut pos = consumed;
        while input.len() - pos >= 26 {
            for part in 0..4 {
                let word = u64::from_be_bytes(
                    input[pos + part * 6..pos + part * 6 + 8]
                        .try_into()
                        .unwrap(),
                );
                for i in 0..8 {
                    output[written + part * 8 + i] =
                        symbols[(word >> (58 - 6 * i)) as usize & 0x3f];
                }
            }
            pos += 24;
            written += 32;
        }
        let (groups, remainder) = input[pos..].as_chunks::<3>();
        for (group, target) in groups.iter().zip(output[written..].as_chunks_mut::<4>().0) {
            target[0] = symbols[usize::from(group[0] >> 2)];
            target[1] = symbols[usize::from((group[0] << 4 | group[1] >> 4) & SEXTET_MASK)];
            target[2] = symbols[usize::from((group[1] << 2 | group[2] >> 6) & SEXTET_MASK)];
            target[3] = symbols[usize::from(group[2] & SEXTET_MASK)];
        }
        written += groups.len() * 4;
        match *remainder {
            [a] => {
                output[written] = symbols[usize::from(a >> 2)];
                output[written + 1] = symbols[usize::from((a << 4) & SEXTET_MASK)];
                written += 2;
            }
            [a, b] => {
                output[written] = symbols[usize::from(a >> 2)];
                output[written + 1] = symbols[usize::from((a << 4 | b >> 4) & SEXTET_MASK)];
                output[written + 2] = symbols[usize::from((b << 2) & SEXTET_MASK)];
                written += 3;
            }
            _ => {}
        }
        if self.encode_padding {
            let padding = (4 - written % 4) % 4;
            output[written..written + padding].fill(PAD);
            written += padding;
        }
        written
    }

    pub fn decode(&self, input: impl AsRef<[u8]>) -> Result<Vec<u8>, DecodeError> {
        let mut output = Vec::new();
        self.decode_vec(input, &mut output)?;
        Ok(output)
    }

    pub fn decode_vec(
        &self,
        input: impl AsRef<[u8]>,
        output: &mut Vec<u8>,
    ) -> Result<(), DecodeError> {
        let input = input.as_ref();
        let table = self.alphabet.decode_table();
        let remainder = input.len() % 4;
        if remainder == 1 {
            let last = input[input.len() - 1];
            if last != PAD && table[usize::from(last)] == INVALID {
                return Err(DecodeError::InvalidByte(input.len() - 1, last));
            }
        }
        let body = input
            .len()
            .saturating_sub(remainder)
            .saturating_sub(usize::from(remainder == 0) * 4);
        let estimate = (input.len() / 4 + usize::from(remainder > 0)) * 3;
        let start = output.len();
        output.resize(
            start
                .checked_add(estimate)
                .expect("a decoded buffer fits in usize"),
            0,
        );
        let body_bytes = body / 4 * 3;
        let (body_target, suffix_target) = output[start..].split_at_mut(body_bytes);
        match decode_body(&input[..body], body_target, self.alphabet)
            .and_then(|()| self.decode_suffix(input, body, suffix_target))
        {
            Ok(suffix_bytes) => {
                output.truncate(start + body_bytes + suffix_bytes);
                Ok(())
            }
            Err(error) => {
                output.truncate(start);
                Err(error)
            }
        }
    }

    fn decode_suffix(
        &self,
        input: &[u8],
        body: usize,
        output: &mut [u8],
    ) -> Result<usize, DecodeError> {
        let table = self.alphabet.decode_table();
        let (mut morsel_count, mut padding_count, mut first_padding, mut last_symbol) =
            (0, 0, 0, 0_u8);
        let mut morsels = [0_u8; 4];
        for (offset, &byte) in input[body..].iter().enumerate() {
            if byte == PAD {
                if offset < 2 {
                    return Err(DecodeError::InvalidByte(body + offset, byte));
                }
                if padding_count == 0 {
                    first_padding = offset;
                }
                padding_count += 1;
                continue;
            }
            if padding_count > 0 {
                return Err(DecodeError::InvalidByte(body + first_padding, PAD));
            }
            last_symbol = byte;
            let morsel = table[usize::from(byte)];
            if morsel == INVALID {
                return Err(DecodeError::InvalidByte(body + offset, byte));
            }
            morsels[morsel_count] = morsel;
            morsel_count += 1;
        }
        if !input.is_empty() && morsel_count < 2 {
            return Err(DecodeError::InvalidLength(body + morsel_count));
        }
        match self.decode_padding {
            DecodePadding::Indifferent => {}
            DecodePadding::Canonical if (padding_count + morsel_count) % 4 != 0 => {
                return Err(DecodeError::InvalidPadding);
            }
            DecodePadding::Forbidden if padding_count > 0 => {
                return Err(DecodeError::InvalidPadding);
            }
            _ => {}
        }
        let bytes = morsel_count * 6 / 8;
        let word = (u32::from(morsels[0]) << 26)
            | (u32::from(morsels[1]) << 20)
            | (u32::from(morsels[2]) << 14)
            | (u32::from(morsels[3]) << 8);
        if !self.decode_trailing_bits && word & (u32::MAX >> (bytes * 8)) != 0 {
            return Err(DecodeError::InvalidLastSymbol(
                body + morsel_count - 1,
                last_symbol,
            ));
        }
        output[..bytes].copy_from_slice(&word.to_be_bytes()[..bytes]);
        Ok(bytes)
    }
}

fn decode_body(input: &[u8], output: &mut [u8], alphabet: Alphabet) -> Result<(), DecodeError> {
    assert!(input.len() % 4 == 0 && output.len() == input.len() / 4 * 3);
    #[cfg(target_arch = "x86_64")]
    let consumed = if std::is_x86_feature_detected!("avx2") {
        x86::decode(input, output, alphabet)
    } else {
        0
    };
    #[cfg(target_arch = "aarch64")]
    let consumed = arm::decode(input, output, alphabet);
    #[cfg(not(any(target_arch = "x86_64", target_arch = "aarch64")))]
    let consumed = 0;
    assert_eq!(consumed % 4, 0);
    let table = alphabet.decode_table();
    let (mut pos, mut written) = (consumed, consumed / 4 * 3);
    for chunk in input[pos..].as_chunks::<8>().0 {
        let mut word = 0_u64;
        for (offset, &byte) in chunk.iter().enumerate() {
            let m = table[usize::from(byte)];
            if m == INVALID {
                return Err(DecodeError::InvalidByte(pos + offset, byte));
            }
            word = (word << 6) | u64::from(m);
        }
        output[written..written + 6].copy_from_slice(&(word << 16).to_be_bytes()[..6]);
        pos += 8;
        written += 6;
    }
    if pos < input.len() {
        let mut word = 0_u32;
        for (offset, &byte) in input[pos..pos + 4].iter().enumerate() {
            let m = table[usize::from(byte)];
            if m == INVALID {
                return Err(DecodeError::InvalidByte(pos + offset, byte));
            }
            word = (word << 6) | u32::from(m);
        }
        output[written..written + 3].copy_from_slice(&(word << 8).to_be_bytes()[..3]);
        pos += 4;
    }
    assert_eq!(pos, input.len());
    Ok(())
}

const fn decode_table(symbols: &[u8; 64]) -> [u8; 256] {
    let mut table = [INVALID; 256];
    let mut i = 0;
    while i < 64 {
        table[symbols[i] as usize] = i as u8;
        i += 1;
    }
    table
}

#[cfg(target_arch = "x86_64")]
mod x86 {
    use super::Alphabet;
    use std::arch::x86_64::*;

    const DIGIT_OFFSET: i8 = b'0' as i8 - 52;

    pub(super) fn encode(input: &[u8], output: &mut [u8], alphabet: Alphabet) -> usize {
        let readable = if input.len() >= 28 {
            (input.len() - 28) / 24 + 1
        } else {
            0
        };
        let blocks = readable.min(output.len() / 32);
        if blocks == 0 {
            return 0;
        }
        let s = alphabet.symbols();
        unsafe { encode_avx2(input.as_ptr(), output.as_mut_ptr(), blocks, s[62], s[63]) };
        blocks * 24
    }

    #[target_feature(enable = "avx2")]
    unsafe fn encode_avx2(input: *const u8, output: *mut u8, blocks: usize, s62: u8, s63: u8) {
        let spread = _mm256_setr_epi8(
            1, 0, 2, 1, 4, 3, 5, 4, 7, 6, 8, 7, 10, 9, 11, 10, 1, 0, 2, 1, 4, 3, 5, 4, 7, 6, 8, 7,
            10, 9, 11, 10,
        );
        let (mask_hi, mul_hi) = (
            _mm256_set1_epi32(0x0fc0_fc00),
            _mm256_set1_epi32(0x0400_0040),
        );
        let (mask_lo, mul_lo) = (
            _mm256_set1_epi32(0x003f_03f0),
            _mm256_set1_epi32(0x0100_0010),
        );
        let (above25, above51) = (_mm256_set1_epi8(25), _mm256_set1_epi8(51));
        let (is62, is63) = (_mm256_set1_epi8(62), _mm256_set1_epi8(63));
        let first = _mm256_set1_epi8(b'A' as i8);
        let lower = _mm256_set1_epi8((b'a' - b'A') as i8 - 26);
        let digit = _mm256_set1_epi8(DIGIT_OFFSET - (b'a' as i8 - 26));
        let step62 = _mm256_set1_epi8((s62 as i8).wrapping_sub(62).wrapping_sub(DIGIT_OFFSET));
        let step63 = _mm256_set1_epi8((s63 as i8).wrapping_sub(63).wrapping_sub(DIGIT_OFFSET));
        for block in 0..blocks {
            let src = unsafe { input.add(block * 24) };
            let bytes = _mm256_shuffle_epi8(
                _mm256_set_m128i(unsafe { _mm_loadu_si128(src.add(12).cast()) }, unsafe {
                    _mm_loadu_si128(src.cast())
                }),
                spread,
            );
            let sextets = _mm256_or_si256(
                _mm256_mulhi_epu16(_mm256_and_si256(bytes, mask_hi), mul_hi),
                _mm256_mullo_epi16(_mm256_and_si256(bytes, mask_lo), mul_lo),
            );
            let mut off = first;
            off = _mm256_add_epi8(
                off,
                _mm256_and_si256(_mm256_cmpgt_epi8(sextets, above25), lower),
            );
            off = _mm256_add_epi8(
                off,
                _mm256_and_si256(_mm256_cmpgt_epi8(sextets, above51), digit),
            );
            off = _mm256_add_epi8(
                off,
                _mm256_and_si256(_mm256_cmpeq_epi8(sextets, is62), step62),
            );
            off = _mm256_add_epi8(
                off,
                _mm256_and_si256(_mm256_cmpeq_epi8(sextets, is63), step63),
            );
            unsafe {
                _mm256_storeu_si256(output.add(block * 32).cast(), _mm256_add_epi8(sextets, off))
            };
        }
    }

    pub(super) fn decode(input: &[u8], output: &mut [u8], alphabet: Alphabet) -> usize {
        let blocks = (input.len() / 32).min(output.len() / 24);
        if blocks == 0 {
            return 0;
        }
        let s = alphabet.symbols();
        unsafe { decode_avx2(input.as_ptr(), output.as_mut_ptr(), blocks, s[62], s[63]) * 32 }
    }

    #[target_feature(enable = "avx2")]
    fn in_range(chars: __m256i, low: u8, count: u8) -> __m256i {
        let shifted = _mm256_xor_si256(
            _mm256_sub_epi8(chars, _mm256_set1_epi8(low as i8)),
            _mm256_set1_epi8(i8::MIN),
        );
        _mm256_cmpgt_epi8(_mm256_set1_epi8(i8::MIN.wrapping_add(count as i8)), shifted)
    }

    #[target_feature(enable = "avx2")]
    unsafe fn decode_avx2(
        input: *const u8,
        output: *mut u8,
        blocks: usize,
        s62: u8,
        s63: u8,
    ) -> usize {
        let (c62, c63) = (_mm256_set1_epi8(s62 as i8), _mm256_set1_epi8(s63 as i8));
        let (u_off, l_off, d_off) = (
            _mm256_set1_epi8(-(b'A' as i8)),
            _mm256_set1_epi8(26 - b'a' as i8),
            _mm256_set1_epi8(-DIGIT_OFFSET),
        );
        let (o62, o63) = (
            _mm256_set1_epi8(62_i8.wrapping_sub(s62 as i8)),
            _mm256_set1_epi8(63_i8.wrapping_sub(s63 as i8)),
        );
        let (merge_pairs, merge_quads) = (
            _mm256_set1_epi32(0x0140_0140),
            _mm256_set1_epi32(0x0001_1000),
        );
        let pack = _mm256_setr_epi8(
            2, 1, 0, 6, 5, 4, 10, 9, 8, 14, 13, 12, -1, -1, -1, -1, 2, 1, 0, 6, 5, 4, 10, 9, 8, 14,
            13, 12, -1, -1, -1, -1,
        );
        let gather = _mm256_setr_epi32(0, 1, 2, 4, 5, 6, 3, 7);
        for block in 0..blocks {
            let chars = unsafe { _mm256_loadu_si256(input.add(block * 32).cast()) };
            let (upper, lower, digit) = (
                in_range(chars, b'A', 26),
                in_range(chars, b'a', 26),
                in_range(chars, b'0', 10),
            );
            let (is62, is63) = (_mm256_cmpeq_epi8(chars, c62), _mm256_cmpeq_epi8(chars, c63));
            let valid = _mm256_or_si256(
                _mm256_or_si256(upper, lower),
                _mm256_or_si256(digit, _mm256_or_si256(is62, is63)),
            );
            if _mm256_movemask_epi8(valid) != -1 {
                return block;
            }
            let off = _mm256_or_si256(
                _mm256_or_si256(
                    _mm256_and_si256(upper, u_off),
                    _mm256_and_si256(lower, l_off),
                ),
                _mm256_or_si256(
                    _mm256_and_si256(digit, d_off),
                    _mm256_or_si256(_mm256_and_si256(is62, o62), _mm256_and_si256(is63, o63)),
                ),
            );
            let pairs = _mm256_maddubs_epi16(_mm256_add_epi8(chars, off), merge_pairs);
            let packed = _mm256_permutevar8x32_epi32(
                _mm256_shuffle_epi8(_mm256_madd_epi16(pairs, merge_quads), pack),
                gather,
            );
            let target = unsafe { output.add(block * 24) };
            unsafe {
                _mm_storeu_si128(target.cast(), _mm256_castsi256_si128(packed));
                _mm_storel_epi64(target.add(16).cast(), _mm256_extracti128_si256::<1>(packed));
            }
        }
        blocks
    }
}

#[cfg(target_arch = "aarch64")]
mod arm {
    use super::{Alphabet, SEXTET_MASK};
    use std::arch::aarch64::*;

    pub(super) fn encode(input: &[u8], output: &mut [u8], alphabet: Alphabet) -> usize {
        let blocks = (input.len() / 48).min(output.len() / 64);
        if blocks == 0 {
            return 0;
        }
        unsafe {
            encode_neon(
                input.as_ptr(),
                output.as_mut_ptr(),
                blocks,
                alphabet.symbols(),
            )
        };
        blocks * 48
    }

    #[target_feature(enable = "neon")]
    unsafe fn encode_neon(input: *const u8, output: *mut u8, blocks: usize, symbols: &[u8; 64]) {
        let table = unsafe { vld1q_u8_x4(symbols.as_ptr()) };
        let mask = vdupq_n_u8(SEXTET_MASK);
        for block in 0..blocks {
            let b = unsafe { vld3q_u8(input.add(block * 48)) };
            let out = uint8x16x4_t(
                vqtbl4q_u8(table, vshrq_n_u8::<2>(b.0)),
                vqtbl4q_u8(
                    table,
                    vandq_u8(vorrq_u8(vshlq_n_u8::<4>(b.0), vshrq_n_u8::<4>(b.1)), mask),
                ),
                vqtbl4q_u8(
                    table,
                    vandq_u8(vorrq_u8(vshlq_n_u8::<2>(b.1), vshrq_n_u8::<6>(b.2)), mask),
                ),
                vqtbl4q_u8(table, vandq_u8(b.2, mask)),
            );
            unsafe { vst4q_u8(output.add(block * 64), out) };
        }
    }

    pub(super) fn decode(input: &[u8], output: &mut [u8], alphabet: Alphabet) -> usize {
        let blocks = (input.len() / 64).min(output.len() / 48);
        if blocks == 0 {
            return 0;
        }
        unsafe {
            decode_neon(
                input.as_ptr(),
                output.as_mut_ptr(),
                blocks,
                alphabet.decode_table(),
            ) * 64
        }
    }

    #[target_feature(enable = "neon")]
    unsafe fn decode_neon(
        input: *const u8,
        output: *mut u8,
        blocks: usize,
        table: &[u8; 256],
    ) -> usize {
        let low = unsafe { vld1q_u8_x4(table.as_ptr()) };
        let high = unsafe { vld1q_u8_x4(table.as_ptr().add(64)) };
        let offset = vdupq_n_u8(64);
        let translate = |c: uint8x16_t| {
            let v = vqtbx4q_u8(vqtbl4q_u8(low, c), high, vsubq_u8(c, offset));
            (v, vorrq_u8(v, c))
        };
        for block in 0..blocks {
            let c = unsafe { vld4q_u8(input.add(block * 64)) };
            let ((f, fc), (s, sc), (t, tc), (u, uc)) = (
                translate(c.0),
                translate(c.1),
                translate(c.2),
                translate(c.3),
            );
            if vmaxvq_u8(vorrq_u8(vorrq_u8(fc, sc), vorrq_u8(tc, uc))) >= 0x80 {
                return block;
            }
            let bytes = uint8x16x3_t(
                vorrq_u8(vshlq_n_u8::<2>(f), vshrq_n_u8::<4>(s)),
                vorrq_u8(vshlq_n_u8::<4>(s), vshrq_n_u8::<2>(t)),
                vorrq_u8(vshlq_n_u8::<6>(t), u),
            );
            unsafe { vst3q_u8(output.add(block * 48), bytes) };
        }
        blocks
    }
}
