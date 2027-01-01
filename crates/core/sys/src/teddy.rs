pub const TEDDY_BUCKETS: usize = 8;
pub const TEDDY_PREFIX_BYTES_MAX: usize = 3;

const NIBBLES: usize = 16;
const NIBBLE_MASK: u8 = 0x0F;
const NIBBLE_BITS: u32 = 4;

type Masks = [[u8; NIBBLES]; TEDDY_PREFIX_BYTES_MAX];

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Kernel {
    #[cfg(target_arch = "x86_64")]
    Avx2,
    #[cfg(target_arch = "x86_64")]
    Ssse3,
    #[cfg(target_arch = "aarch64")]
    Neon,
}

impl Kernel {
    #[cfg_attr(
        not(any(target_arch = "x86_64", target_arch = "aarch64")),
        expect(clippy::missing_const_for_fn)
    )]
    fn detect() -> Option<Self> {
        #[cfg(target_arch = "x86_64")]
        {
            if std::is_x86_feature_detected!("avx2") {
                return Some(Self::Avx2);
            }
            if std::is_x86_feature_detected!("ssse3") {
                return Some(Self::Ssse3);
            }
        }
        #[cfg(target_arch = "aarch64")]
        if std::arch::is_aarch64_feature_detected!("neon") {
            return Some(Self::Neon);
        }
        None
    }
}

#[derive(Clone, Debug)]
#[cfg_attr(
    not(any(target_arch = "x86_64", target_arch = "aarch64")),
    expect(dead_code)
)]
pub struct Teddy {
    low: Masks,
    high: Masks,
    prefix_len: usize,
    kernel: Kernel,
}

impl Teddy {
    pub fn new(prefixes: &[(usize, &[u8])], prefix_len: usize) -> Option<Self> {
        assert!((1..=TEDDY_PREFIX_BYTES_MAX).contains(&prefix_len));
        let kernel = Kernel::detect()?;
        let (mut low, mut high) = (
            [[0; NIBBLES]; TEDDY_PREFIX_BYTES_MAX],
            [[0; NIBBLES]; TEDDY_PREFIX_BYTES_MAX],
        );
        for &(bucket, prefix) in prefixes {
            assert!(bucket < TEDDY_BUCKETS && prefix.len() == prefix_len);
            for (offset, &byte) in prefix.iter().enumerate() {
                low[offset][usize::from(byte & NIBBLE_MASK)] |= 1 << bucket;
                high[offset][usize::from(byte >> NIBBLE_BITS)] |= 1 << bucket;
            }
        }
        Some(Self {
            low,
            high,
            prefix_len,
            kernel,
        })
    }

    pub const fn prefix_len(&self) -> usize {
        self.prefix_len
    }

    #[cfg_attr(
        not(any(target_arch = "x86_64", target_arch = "aarch64")),
        expect(clippy::missing_const_for_fn)
    )]
    pub fn find(&self, haystack: &[u8], start: usize) -> Option<(usize, u8)> {
        if start + self.prefix_len > haystack.len() {
            return None;
        }
        match (self.kernel, self.prefix_len) {
            #[cfg(target_arch = "x86_64")]
            (Kernel::Avx2, 1) => unsafe { x86::find_avx2::<1>(self, haystack, start) },
            #[cfg(target_arch = "x86_64")]
            (Kernel::Avx2, 2) => unsafe { x86::find_avx2::<2>(self, haystack, start) },
            #[cfg(target_arch = "x86_64")]
            (Kernel::Avx2, _) => unsafe { x86::find_avx2::<3>(self, haystack, start) },
            #[cfg(target_arch = "x86_64")]
            (Kernel::Ssse3, 1) => unsafe { x86::find_ssse3::<1>(self, haystack, start) },
            #[cfg(target_arch = "x86_64")]
            (Kernel::Ssse3, 2) => unsafe { x86::find_ssse3::<2>(self, haystack, start) },
            #[cfg(target_arch = "x86_64")]
            (Kernel::Ssse3, _) => unsafe { x86::find_ssse3::<3>(self, haystack, start) },
            #[cfg(target_arch = "aarch64")]
            (Kernel::Neon, 1) => unsafe { arm::find_neon::<1>(self, haystack, start) },
            #[cfg(target_arch = "aarch64")]
            (Kernel::Neon, 2) => unsafe { arm::find_neon::<2>(self, haystack, start) },
            #[cfg(target_arch = "aarch64")]
            (Kernel::Neon, _) => unsafe { arm::find_neon::<3>(self, haystack, start) },
        }
    }

    #[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
    fn find_tail<const N: usize>(&self, haystack: &[u8], start: usize) -> Option<(usize, u8)> {
        (start..=haystack.len() - N).find_map(|at| {
            let mut buckets = u8::MAX;
            for offset in 0..N {
                let byte = haystack[at + offset];
                buckets &= self.low[offset][usize::from(byte & NIBBLE_MASK)]
                    & self.high[offset][usize::from(byte >> NIBBLE_BITS)];
            }
            (buckets != 0).then_some((at, buckets))
        })
    }
}

#[cfg(target_arch = "x86_64")]
mod x86 {
    use super::{NIBBLE_MASK, Teddy};
    use core::arch::x86_64::*;

    #[target_feature(enable = "ssse3")]
    pub(super) fn find_ssse3<const N: usize>(
        teddy: &Teddy,
        haystack: &[u8],
        start: usize,
    ) -> Option<(usize, u8)> {
        let low: [__m128i; N] =
            core::array::from_fn(|i| unsafe { _mm_loadu_si128(teddy.low[i].as_ptr().cast()) });
        let high: [__m128i; N] =
            core::array::from_fn(|i| unsafe { _mm_loadu_si128(teddy.high[i].as_ptr().cast()) });
        let nibble = _mm_set1_epi8(NIBBLE_MASK as i8);
        let mut at = start;
        while at + 16 + N - 1 <= haystack.len() {
            let mut hits = _mm_set1_epi8(-1);
            for offset in 0..N {
                let chunk = unsafe { _mm_loadu_si128(haystack[at + offset..].as_ptr().cast()) };
                hits = _mm_and_si128(
                    hits,
                    _mm_and_si128(
                        _mm_shuffle_epi8(low[offset], _mm_and_si128(chunk, nibble)),
                        _mm_shuffle_epi8(
                            high[offset],
                            _mm_and_si128(_mm_srli_epi16::<4>(chunk), nibble),
                        ),
                    ),
                );
            }
            let lanes =
                !(_mm_movemask_epi8(_mm_cmpeq_epi8(hits, _mm_setzero_si128())) as u32) & 0xFFFF;
            if lanes != 0 {
                let lane = lanes.trailing_zeros() as usize;
                let mut bytes = [0u8; 16];
                unsafe { _mm_storeu_si128(bytes.as_mut_ptr().cast(), hits) };
                return Some((at + lane, bytes[lane]));
            }
            at += 16;
        }
        teddy.find_tail::<N>(haystack, at)
    }

    #[target_feature(enable = "avx2")]
    pub(super) fn find_avx2<const N: usize>(
        teddy: &Teddy,
        haystack: &[u8],
        start: usize,
    ) -> Option<(usize, u8)> {
        let bcast = |m: &[u8; 16]| {
            _mm256_broadcastsi128_si256(unsafe { _mm_loadu_si128(m.as_ptr().cast()) })
        };
        let low: [__m256i; N] = core::array::from_fn(|i| bcast(&teddy.low[i]));
        let high: [__m256i; N] = core::array::from_fn(|i| bcast(&teddy.high[i]));
        let nibble = _mm256_set1_epi8(NIBBLE_MASK as i8);
        let mut at = start;
        while at + 32 + N - 1 <= haystack.len() {
            let mut hits = _mm256_set1_epi8(-1);
            for offset in 0..N {
                let chunk = unsafe { _mm256_loadu_si256(haystack[at + offset..].as_ptr().cast()) };
                hits = _mm256_and_si256(
                    hits,
                    _mm256_and_si256(
                        _mm256_shuffle_epi8(low[offset], _mm256_and_si256(chunk, nibble)),
                        _mm256_shuffle_epi8(
                            high[offset],
                            _mm256_and_si256(_mm256_srli_epi16::<4>(chunk), nibble),
                        ),
                    ),
                );
            }
            let lanes =
                !(_mm256_movemask_epi8(_mm256_cmpeq_epi8(hits, _mm256_setzero_si256())) as u32);
            if lanes != 0 {
                let lane = lanes.trailing_zeros() as usize;
                let mut bytes = [0u8; 32];
                unsafe { _mm256_storeu_si256(bytes.as_mut_ptr().cast(), hits) };
                return Some((at + lane, bytes[lane]));
            }
            at += 32;
        }
        teddy.find_tail::<N>(haystack, at)
    }
}

#[cfg(target_arch = "aarch64")]
mod arm {
    use super::{NIBBLE_MASK, Teddy};
    use core::arch::aarch64::*;

    #[target_feature(enable = "neon")]
    pub(super) fn find_neon<const N: usize>(
        teddy: &Teddy,
        haystack: &[u8],
        start: usize,
    ) -> Option<(usize, u8)> {
        let low: [uint8x16_t; N] =
            core::array::from_fn(|i| unsafe { vld1q_u8(teddy.low[i].as_ptr()) });
        let high: [uint8x16_t; N] =
            core::array::from_fn(|i| unsafe { vld1q_u8(teddy.high[i].as_ptr()) });
        let nibble = vdupq_n_u8(NIBBLE_MASK);
        let mut at = start;
        while at + 16 + N - 1 <= haystack.len() {
            let mut hits = vdupq_n_u8(u8::MAX);
            for offset in 0..N {
                let chunk = unsafe { vld1q_u8(haystack[at + offset..].as_ptr()) };
                hits = vandq_u8(
                    hits,
                    vandq_u8(
                        vqtbl1q_u8(low[offset], vandq_u8(chunk, nibble)),
                        vqtbl1q_u8(high[offset], vshrq_n_u8::<4>(chunk)),
                    ),
                );
            }
            if vmaxvq_u8(hits) != 0 {
                let packed = vshrn_n_u16::<4>(vreinterpretq_u16_u8(vtstq_u8(hits, hits)));
                let lane =
                    (vget_lane_u64::<0>(vreinterpret_u64_u8(packed)).trailing_zeros() / 4) as usize;
                let mut bytes = [0u8; 16];
                unsafe { vst1q_u8(bytes.as_mut_ptr(), hits) };
                return Some((at + lane, bytes[lane]));
            }
            at += 16;
        }
        teddy.find_tail::<N>(haystack, at)
    }
}
