#[derive(Clone, Copy, Debug)]
pub struct Adler32Instructions(Kind);

#[derive(Clone, Copy, Debug)]
enum Kind {
    #[cfg(target_arch = "x86_64")]
    Avx2,
    #[cfg(target_arch = "x86_64")]
    Avx512,
    #[cfg(target_arch = "aarch64")]
    Neon,
}

#[cfg_attr(
    not(any(target_arch = "x86_64", target_arch = "aarch64")),
    expect(clippy::missing_const_for_fn)
)]
impl Adler32Instructions {
    #[inline]
    pub fn detect() -> Option<Self> {
        #[cfg(target_arch = "x86_64")]
        {
            if !std::is_x86_feature_detected!("avx2") {
                return None;
            }
            if std::is_x86_feature_detected!("avx512f") && std::is_x86_feature_detected!("avx512bw")
            {
                return Some(Self(Kind::Avx512));
            }
            Some(Self(Kind::Avx2))
        }
        #[cfg(target_arch = "aarch64")]
        {
            std::arch::is_aarch64_feature_detected!("neon").then_some(Self(Kind::Neon))
        }
        #[cfg(not(any(target_arch = "x86_64", target_arch = "aarch64")))]
        {
            None
        }
    }

    #[inline]
    pub fn update(self, start: u32, data: &[u8]) -> u32 {
        match (self.0, start, data) {
            #[cfg(target_arch = "x86_64")]
            (Kind::Avx2, start, data) => unsafe { x86_64::update_avx2(start, data) },
            #[cfg(target_arch = "x86_64")]
            (Kind::Avx512, start, data) => unsafe { x86_64::update_avx512(start, data) },
            #[cfg(target_arch = "aarch64")]
            (Kind::Neon, start, data) => unsafe { aarch64::update(start, data) },
        }
    }
}

#[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
mod sums {
    const MODULUS: u32 = 65_521;
    pub(super) const REDUCE_BYTES: usize = 5_552;
    pub(super) const HALF_BITS: u32 = 16;
    pub(super) const HALF_MASK: u32 = 0xFFFF;

    pub(super) fn combine(
        low: u32,
        high: u32,
        bytes: usize,
        chunk_bytes: usize,
        total: u64,
        prefixes: u64,
        weighted: u64,
    ) -> (u32, u32) {
        assert!(bytes <= REDUCE_BYTES && bytes.is_multiple_of(chunk_bytes));
        let modulus = u64::from(MODULUS);
        let high = (u64::from(high)
            + u64::from(low) * bytes as u64
            + chunk_bytes as u64 * prefixes
            + weighted)
            % modulus;
        let low = (u64::from(low) + total) % modulus;
        (low as u32, high as u32)
    }

    pub(super) fn finish(mut low: u32, mut high: u32, rest: &[u8], chunk_bytes: usize) -> u32 {
        assert!(rest.len() < chunk_bytes);
        for &byte in rest {
            low += u32::from(byte);
            high += low;
        }
        ((high % MODULUS) << HALF_BITS) | (low % MODULUS)
    }
}

#[cfg(target_arch = "x86_64")]
mod x86_64 {
    use super::sums::{HALF_BITS, HALF_MASK, REDUCE_BYTES, combine, finish};
    use std::arch::x86_64::*;

    const CHUNK_AVX2: usize = 32;
    const CHUNK_AVX512: usize = 64;

    const fn weight_word(first: usize) -> i64 {
        let mut word = 0u64;
        let mut i = 0;
        while i < 8 {
            word |= ((first - i) as u64) << (8 * i);
            i += 1;
        }
        word as i64
    }

    #[target_feature(enable = "avx2")]
    #[inline]
    fn sum_avx2(lanes: __m256i) -> u64 {
        let wide = _mm256_add_epi64(
            _mm256_cvtepu32_epi64(_mm256_castsi256_si128(lanes)),
            _mm256_cvtepu32_epi64(_mm256_extracti128_si256::<1>(lanes)),
        );
        let pair = _mm_add_epi64(
            _mm256_castsi256_si128(wide),
            _mm256_extracti128_si256::<1>(wide),
        );
        _mm_cvtsi128_si64(pair) as u64 + _mm_extract_epi64::<1>(pair) as u64
    }

    #[target_feature(enable = "avx512f")]
    #[inline]
    fn sum_avx512(lanes: __m512i) -> u64 {
        let wide = _mm512_add_epi64(
            _mm512_cvtepu32_epi64(_mm512_castsi512_si256(lanes)),
            _mm512_cvtepu32_epi64(_mm512_extracti64x4_epi64::<1>(lanes)),
        );
        _mm512_reduce_add_epi64(wide) as u64
    }

    #[target_feature(enable = "avx2")]
    pub(super) fn update_avx2(start: u32, data: &[u8]) -> u32 {
        let (mut low, mut high) = (start & HALF_MASK, start >> HALF_BITS);
        let (chunks, rest) = data.as_chunks::<CHUNK_AVX2>();
        let zero = _mm256_setzero_si256();
        let weights = _mm256_set_epi64x(
            weight_word(8),
            weight_word(16),
            weight_word(24),
            weight_word(32),
        );
        let ones = _mm256_set1_epi16(1);
        for block in chunks.chunks(REDUCE_BYTES / CHUNK_AVX2) {
            let (mut total, mut prefixes, mut weighted) = (zero, zero, zero);
            for chunk in block {
                let bytes = unsafe { _mm256_loadu_si256(chunk.as_ptr().cast()) };
                prefixes = _mm256_add_epi32(prefixes, total);
                total = _mm256_add_epi32(total, _mm256_sad_epu8(bytes, zero));
                weighted = _mm256_add_epi32(
                    weighted,
                    _mm256_madd_epi16(_mm256_maddubs_epi16(bytes, weights), ones),
                );
            }
            (low, high) = combine(
                low,
                high,
                block.len() * CHUNK_AVX2,
                CHUNK_AVX2,
                sum_avx2(total),
                sum_avx2(prefixes),
                sum_avx2(weighted),
            );
        }
        finish(low, high, rest, CHUNK_AVX2)
    }

    #[target_feature(enable = "avx2,avx512f,avx512bw")]
    pub(super) fn update_avx512(start: u32, data: &[u8]) -> u32 {
        let (mut low, mut high) = (start & HALF_MASK, start >> HALF_BITS);
        let (chunks, rest) = data.as_chunks::<CHUNK_AVX512>();
        let zero = _mm512_setzero_si512();
        let weights = _mm512_set_epi64(
            weight_word(8),
            weight_word(16),
            weight_word(24),
            weight_word(32),
            weight_word(40),
            weight_word(48),
            weight_word(56),
            weight_word(64),
        );
        let ones = _mm512_set1_epi16(1);
        for block in chunks.chunks(REDUCE_BYTES / CHUNK_AVX512) {
            let (mut total, mut prefixes, mut weighted) = (zero, zero, zero);
            for chunk in block {
                let bytes = unsafe { _mm512_loadu_si512(chunk.as_ptr().cast()) };
                prefixes = _mm512_add_epi32(prefixes, total);
                total = _mm512_add_epi32(total, _mm512_sad_epu8(bytes, zero));
                weighted = _mm512_add_epi32(
                    weighted,
                    _mm512_madd_epi16(_mm512_maddubs_epi16(bytes, weights), ones),
                );
            }
            (low, high) = combine(
                low,
                high,
                block.len() * CHUNK_AVX512,
                CHUNK_AVX512,
                sum_avx512(total),
                sum_avx512(prefixes),
                sum_avx512(weighted),
            );
        }
        if rest.len() >= CHUNK_AVX2 {
            return update_avx2(finish(low, high, &[], CHUNK_AVX512), rest);
        }
        finish(low, high, rest, CHUNK_AVX512)
    }
}

#[cfg(target_arch = "aarch64")]
mod aarch64 {
    use super::sums::{HALF_BITS, HALF_MASK, REDUCE_BYTES, combine, finish};
    use std::arch::aarch64::*;

    const CHUNK_BYTES: usize = 64;

    const fn half_weights(first: usize) -> u64 {
        let mut word = 0u64;
        let mut i = 0;
        while i < 4 {
            word |= ((first - i) as u64) << (16 * i);
            i += 1;
        }
        word
    }

    #[target_feature(enable = "neon")]
    pub(super) fn update(start: u32, data: &[u8]) -> u32 {
        let (mut low, mut high) = (start & HALF_MASK, start >> HALF_BITS);
        let (chunks, rest) = data.as_chunks::<CHUNK_BYTES>();
        for block in chunks.chunks(REDUCE_BYTES / CHUNK_BYTES) {
            let (mut total, mut prefixes) = (vdupq_n_u32(0), vdupq_n_u32(0));
            let mut columns = [vdupq_n_u16(0); 8];
            for chunk in block {
                let bytes = unsafe { vld1q_u8_x4(chunk.as_ptr()) };
                prefixes = vaddq_u32(prefixes, total);
                let pairs = vpadalq_u8(
                    vpadalq_u8(vpadalq_u8(vpaddlq_u8(bytes.0), bytes.1), bytes.2),
                    bytes.3,
                );
                total = vpadalq_u16(total, pairs);
                for (i, v) in [bytes.0, bytes.1, bytes.2, bytes.3].into_iter().enumerate() {
                    columns[2 * i] = vaddw_u8(columns[2 * i], vget_low_u8(v));
                    columns[2 * i + 1] = vaddw_high_u8(columns[2 * i + 1], v);
                }
            }
            let mut weighted = vdupq_n_u32(0);
            for (index, &column) in columns.iter().enumerate() {
                let first = CHUNK_BYTES - 8 * index;
                let w = vcombine_u16(
                    vcreate_u16(half_weights(first)),
                    vcreate_u16(half_weights(first - 4)),
                );
                weighted = vmlal_u16(weighted, vget_low_u16(column), vget_low_u16(w));
                weighted = vmlal_high_u16(weighted, column, w);
            }
            (low, high) = combine(
                low,
                high,
                block.len() * CHUNK_BYTES,
                CHUNK_BYTES,
                vaddlvq_u32(total),
                vaddlvq_u32(prefixes),
                vaddlvq_u32(weighted),
            );
        }
        finish(low, high, rest, CHUNK_BYTES)
    }
}
