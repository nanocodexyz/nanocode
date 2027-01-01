#[derive(Clone, Copy, Debug)]
pub struct Crc32Instructions(Kind);

#[derive(Clone, Copy, Debug)]
enum Kind {
    #[cfg(target_arch = "x86_64")]
    Pclmulqdq,
    #[cfg(target_arch = "x86_64")]
    Avx2Vpclmulqdq,
    #[cfg(target_arch = "x86_64")]
    Avx512Vpclmulqdq,
    #[cfg(target_arch = "aarch64")]
    Crc,
    #[cfg(target_arch = "aarch64")]
    CrcPmull,
}

#[cfg_attr(
    not(any(target_arch = "x86_64", target_arch = "aarch64")),
    expect(clippy::missing_const_for_fn)
)]
impl Crc32Instructions {
    #[inline]
    pub fn detect() -> Option<Self> {
        #[cfg(target_arch = "x86_64")]
        {
            if !(std::is_x86_feature_detected!("pclmulqdq")
                && std::is_x86_feature_detected!("sse4.1")
                && std::is_x86_feature_detected!("ssse3"))
            {
                return None;
            }
            if !(std::is_x86_feature_detected!("avx2")
                && std::is_x86_feature_detected!("vpclmulqdq"))
            {
                return Some(Self(Kind::Pclmulqdq));
            }
            Some(Self(if std::is_x86_feature_detected!("avx512f") {
                Kind::Avx512Vpclmulqdq
            } else {
                Kind::Avx2Vpclmulqdq
            }))
        }
        #[cfg(target_arch = "aarch64")]
        {
            if !std::arch::is_aarch64_feature_detected!("crc") {
                return None;
            }
            Some(Self(if std::arch::is_aarch64_feature_detected!("aes") {
                Kind::CrcPmull
            } else {
                Kind::Crc
            }))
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
            (Kind::Pclmulqdq, start, data) => unsafe { x86_64::update(start, data) },
            #[cfg(target_arch = "x86_64")]
            (Kind::Avx2Vpclmulqdq, start, data) => unsafe { x86_64::update_avx2(start, data) },
            #[cfg(target_arch = "x86_64")]
            (Kind::Avx512Vpclmulqdq, start, data) => unsafe { x86_64::update_avx512(start, data) },
            #[cfg(target_arch = "aarch64")]
            (Kind::Crc, start, data) => unsafe { aarch64::update(start, data) },
            #[cfg(target_arch = "aarch64")]
            (Kind::CrcPmull, start, data) => unsafe { aarch64::update_folded(start, data) },
        }
    }
}

#[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
mod folding {
    pub(super) const POLYNOMIAL: u32 = 0x04C1_1DB7;
    const POLY_REF: u32 = POLYNOMIAL.reverse_bits();
    #[cfg(target_arch = "aarch64")]
    pub(super) const BLOCK_BYTES: usize = 16;
    pub(super) const FOLD_128: [u64; 2] = fold_keys(128);
    pub(super) const FOLD_256: [u64; 2] = fold_keys(256);
    pub(super) const FOLD_512: [u64; 2] = fold_keys(512);
    pub(super) const FOLD_1024: [u64; 2] = fold_keys(1024);
    pub(super) const FOLD_2048: [u64; 2] = fold_keys(2048);

    pub(super) const fn power_key(exponent: u64) -> u64 {
        let mut value = 1u32 << 31;
        let mut step = 0;
        while step < exponent {
            value = if value & 1 == 1 {
                (value >> 1) ^ POLY_REF
            } else {
                value >> 1
            };
            step += 1;
        }
        (value as u64) << 1
    }

    const fn fold_keys(bits: u64) -> [u64; 2] {
        [power_key(bits + 32), power_key(bits - 32)]
    }
}

#[cfg(target_arch = "x86_64")]
mod x86_64 {
    use super::folding::*;
    use std::arch::x86_64::*;

    const REDUCE_KEY_64: u64 = power_key(64);
    const BARRETT_KEYS: [u64; 2] = [
        (((1u64 << 32) | POLYNOMIAL as u64).reverse_bits()) >> 31,
        barrett_quotient_reflected(),
    ];

    const fn barrett_quotient_reflected() -> u64 {
        let divisor = (1u128 << 32) | POLYNOMIAL as u128;
        let (mut rem, mut q, mut deg) = (1u128 << 64, 0u64, 64u32);
        while deg >= 32 {
            if (rem >> deg) & 1 == 1 {
                q |= 1 << (deg - 32);
                rem ^= divisor << (deg - 32);
            }
            deg -= 1;
        }
        q.reverse_bits() >> 31
    }

    #[inline(always)]
    fn load(block: &[u8; 16]) -> __m128i {
        unsafe { _mm_loadu_si128(block.as_ptr().cast()) }
    }

    #[target_feature(enable = "sse2")]
    #[inline]
    fn keys(k: [u64; 2]) -> __m128i {
        _mm_set_epi64x(k[1] as i64, k[0] as i64)
    }

    #[target_feature(enable = "pclmulqdq")]
    #[inline]
    fn fold(acc: __m128i, next: __m128i, k: __m128i) -> __m128i {
        _mm_xor_si128(
            _mm_xor_si128(next, _mm_clmulepi64_si128::<0x00>(acc, k)),
            _mm_clmulepi64_si128::<0x11>(acc, k),
        )
    }

    #[target_feature(enable = "avx2,vpclmulqdq")]
    #[inline]
    fn fold256(acc: __m256i, next: __m256i, k: __m256i) -> __m256i {
        _mm256_xor_si256(
            _mm256_xor_si256(next, _mm256_clmulepi64_epi128::<0x00>(acc, k)),
            _mm256_clmulepi64_epi128::<0x11>(acc, k),
        )
    }

    #[target_feature(enable = "avx512f,vpclmulqdq")]
    #[inline]
    fn fold512(acc: __m512i, next: __m512i, k: __m512i) -> __m512i {
        _mm512_xor_si512(
            _mm512_xor_si512(next, _mm512_clmulepi64_epi128::<0x00>(acc, k)),
            _mm512_clmulepi64_epi128::<0x11>(acc, k),
        )
    }

    #[target_feature(enable = "pclmulqdq,sse4.1")]
    fn barrett(value: __m128i) -> u32 {
        let low = _mm_set_epi32(0, 0, 0, -1);
        let b = keys(BARRETT_KEYS);
        let q = _mm_clmulepi64_si128::<0x10>(_mm_and_si128(value, low), b);
        let p = _mm_clmulepi64_si128::<0x00>(_mm_and_si128(q, low), b);
        _mm_extract_epi32::<1>(_mm_xor_si128(value, p)) as u32
    }

    #[target_feature(enable = "pclmulqdq,sse4.1")]
    fn reduce(acc: __m128i) -> u32 {
        let low = _mm_set_epi32(0, 0, 0, -1);
        let f = _mm_xor_si128(
            _mm_clmulepi64_si128::<0x10>(acc, keys(FOLD_128)),
            _mm_srli_si128::<8>(acc),
        );
        let f = _mm_xor_si128(
            _mm_clmulepi64_si128::<0x00>(
                _mm_and_si128(f, low),
                _mm_set_epi64x(0, REDUCE_KEY_64 as i64),
            ),
            _mm_srli_si128::<4>(f),
        );
        barrett(f)
    }

    fn partial_words(data: &[u8]) -> (u64, u64) {
        let n = data.len();
        let value = if n >= 8 {
            let lo = u64::from_le_bytes(*data.first_chunk::<8>().unwrap());
            let hi = u64::from_le_bytes(*data.last_chunk::<8>().unwrap());
            u128::from(lo) | (u128::from(hi) << (8 * (n - 8)))
        } else if n >= 4 {
            let lo = u32::from_le_bytes(*data.first_chunk::<4>().unwrap());
            let hi = u32::from_le_bytes(*data.last_chunk::<4>().unwrap());
            u128::from(lo) | (u128::from(hi) << (8 * (n - 4)))
        } else {
            u128::from(data[0])
                | (u128::from(data[n / 2]) << (8 * (n / 2)))
                | (u128::from(data[n - 1]) << (8 * (n - 1)))
        };
        (value as u64, (value >> 64) as u64)
    }

    #[target_feature(enable = "ssse3")]
    fn shift_up(length: usize) -> __m128i {
        _mm_add_epi8(
            _mm_setr_epi8(0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15),
            _mm_set1_epi8(length as i8 - 16),
        )
    }

    #[target_feature(enable = "pclmulqdq,sse4.1,ssse3")]
    fn finish(mut acc: __m128i, data: &[u8]) -> u32 {
        let k = keys(FOLD_128);
        let (blocks, tail) = data.as_chunks::<16>();
        for block in blocks {
            acc = fold(acc, load(block), k);
        }
        if !tail.is_empty() {
            let up = shift_up(tail.len());
            let down = _mm_xor_si128(up, _mm_set1_epi8(i8::MIN));
            let (lo, hi) = partial_words(tail);
            let part = _mm_shuffle_epi8(_mm_set_epi64x(hi as i64, lo as i64), up);
            acc = fold(
                _mm_shuffle_epi8(acc, up),
                _mm_xor_si128(_mm_shuffle_epi8(acc, down), part),
                k,
            );
        }
        reduce(acc)
    }

    #[target_feature(enable = "pclmulqdq,sse4.1,ssse3")]
    pub(super) fn update(start: u32, data: &[u8]) -> u32 {
        let state = !start;
        if data.is_empty() {
            return start;
        }
        if data.len() < 4 {
            let n = data.len();
            let bits = 8 * n as u32;
            let word = u32::from(data[0])
                | (u32::from(data[n / 2]) << (8 * (n / 2)))
                | (u32::from(data[n - 1]) << (8 * (n - 1)));
            let shifted = ((state ^ word) & ((1 << bits) - 1)) << (32 - bits);
            return !((state >> bits) ^ barrett(_mm_cvtsi32_si128(shifted as i32)));
        }
        if data.len() < 16 {
            let (lo, hi) = partial_words(data);
            let part = _mm_xor_si128(
                _mm_set_epi64x(hi as i64, lo as i64),
                _mm_cvtsi32_si128(state as i32),
            );
            return !reduce(_mm_shuffle_epi8(part, shift_up(data.len())));
        }
        if data.len() < 128 {
            let (first, rest) = data.split_first_chunk::<16>().unwrap();
            return !finish(
                _mm_xor_si128(load(first), _mm_cvtsi32_si128(state as i32)),
                rest,
            );
        }
        let (groups, rest) = data.as_chunks::<64>();
        let first = groups[0].as_chunks::<16>().0;
        let mut lanes: [__m128i; 4] = core::array::from_fn(|i| load(&first[i]));
        lanes[0] = _mm_xor_si128(lanes[0], _mm_cvtsi32_si128(state as i32));
        let lane_keys = keys(FOLD_512);
        for group in &groups[1..] {
            for (lane, block) in lanes.iter_mut().zip(group.as_chunks::<16>().0) {
                *lane = fold(*lane, load(block), lane_keys);
            }
        }
        let k = keys(FOLD_128);
        let acc = lanes[1..].iter().fold(lanes[0], |a, &b| fold(a, b, k));
        !finish(acc, rest)
    }

    #[target_feature(enable = "pclmulqdq,sse4.1,ssse3,avx2,vpclmulqdq")]
    pub(super) fn update_avx2(start: u32, data: &[u8]) -> u32 {
        if data.len() < 256 {
            return update(start, data);
        }
        let ld = |b: &[u8; 32]| unsafe { _mm256_loadu_si256(b.as_ptr().cast()) };
        let k256 =
            |[lo, hi]: [u64; 2]| _mm256_set_epi64x(hi as i64, lo as i64, hi as i64, lo as i64);
        let (groups, rest) = data.as_chunks::<128>();
        let first = groups[0].as_chunks::<32>().0;
        let mut lanes: [__m256i; 4] = core::array::from_fn(|i| ld(&first[i]));
        lanes[0] = _mm256_xor_si256(
            lanes[0],
            _mm256_zextsi128_si256(_mm_cvtsi32_si128((!start) as i32)),
        );
        let lane_keys = k256(FOLD_1024);
        for group in &groups[1..] {
            for (lane, block) in lanes.iter_mut().zip(group.as_chunks::<32>().0) {
                *lane = fold256(*lane, ld(block), lane_keys);
            }
        }
        let pk = k256(FOLD_256);
        let mut med = lanes[1..].iter().fold(lanes[0], |a, &b| fold256(a, b, pk));
        let (pairs, rest) = rest.as_chunks::<32>();
        for pair in pairs {
            med = fold256(med, ld(pair), pk);
        }
        !finish(
            fold(
                _mm256_castsi256_si128(med),
                _mm256_extracti128_si256::<1>(med),
                keys(FOLD_128),
            ),
            rest,
        )
    }

    #[target_feature(enable = "pclmulqdq,sse4.1,ssse3,avx2,avx512f,vpclmulqdq")]
    pub(super) fn update_avx512(start: u32, data: &[u8]) -> u32 {
        if data.len() < 256 {
            return update(start, data);
        }
        let ld = |b: &[u8; 64]| unsafe { _mm512_loadu_si512(b.as_ptr().cast()) };
        let k512 = |[lo, hi]: [u64; 2]| {
            let (l, h) = (lo as i64, hi as i64);
            _mm512_set_epi64(h, l, h, l, h, l, h, l)
        };
        let (groups, rest) = data.as_chunks::<256>();
        let first = groups[0].as_chunks::<64>().0;
        let mut lanes: [__m512i; 4] = core::array::from_fn(|i| ld(&first[i]));
        lanes[0] = _mm512_xor_si512(
            lanes[0],
            _mm512_zextsi128_si512(_mm_cvtsi32_si128((!start) as i32)),
        );
        let lane_keys = k512(FOLD_2048);
        for group in &groups[1..] {
            for (lane, block) in lanes.iter_mut().zip(group.as_chunks::<64>().0) {
                *lane = fold512(*lane, ld(block), lane_keys);
            }
        }
        let gk = k512(FOLD_512);
        let mut wide = lanes[1..].iter().fold(lanes[0], |a, &b| fold512(a, b, gk));
        let (wide_blocks, rest) = rest.as_chunks::<64>();
        for block in wide_blocks {
            wide = fold512(wide, ld(block), gk);
        }
        let k = keys(FOLD_128);
        let mut acc = _mm512_castsi512_si128(wide);
        acc = fold(acc, _mm512_extracti32x4_epi32::<1>(wide), k);
        acc = fold(acc, _mm512_extracti32x4_epi32::<2>(wide), k);
        acc = fold(acc, _mm512_extracti32x4_epi32::<3>(wide), k);
        !finish(acc, rest)
    }
}

#[cfg(target_arch = "aarch64")]
mod aarch64 {
    use super::folding::*;
    use std::arch::aarch64::*;

    #[target_feature(enable = "neon")]
    #[inline]
    fn load(block: &[u8; BLOCK_BYTES]) -> uint64x2_t {
        unsafe { vreinterpretq_u64_u8(vld1q_u8(block.as_ptr())) }
    }

    #[target_feature(enable = "aes")]
    #[inline]
    fn fold(acc: uint64x2_t, next: uint64x2_t, k: uint64x2_t) -> uint64x2_t {
        let low = vmull_p64(vgetq_lane_u64::<0>(acc), vgetq_lane_u64::<0>(k));
        let high = vmull_high_p64(vreinterpretq_p64_u64(acc), vreinterpretq_p64_u64(k));
        veorq_u64(
            next,
            veorq_u64(vreinterpretq_u64_p128(low), vreinterpretq_u64_p128(high)),
        )
    }

    #[target_feature(enable = "crc")]
    #[inline]
    fn tail(mut state: u32, mut rest: &[u8]) -> u32 {
        if let Some((w, a)) = rest.split_first_chunk::<8>() {
            state = __crc32d(state, u64::from_le_bytes(*w));
            rest = a;
        }
        if let Some((w, a)) = rest.split_first_chunk::<4>() {
            state = __crc32w(state, u32::from_le_bytes(*w));
            rest = a;
        }
        if let Some((w, a)) = rest.split_first_chunk::<2>() {
            state = __crc32h(state, u16::from_le_bytes(*w));
            rest = a;
        }
        if let Some(&b) = rest.first() {
            state = __crc32b(state, b);
        }
        state
    }

    #[target_feature(enable = "crc")]
    fn words(mut state: u32, data: &[u8]) -> u32 {
        let (blocks, rest) = data.as_chunks::<16>();
        for block in blocks {
            state = __crc32d(state, u64::from_le_bytes(block[..8].try_into().unwrap()));
            state = __crc32d(state, u64::from_le_bytes(block[8..].try_into().unwrap()));
        }
        tail(state, rest)
    }

    #[target_feature(enable = "crc")]
    pub(super) fn update(start: u32, data: &[u8]) -> u32 {
        !words(!start, data)
    }

    #[target_feature(enable = "crc,aes")]
    #[inline]
    fn fold_streams<const STREAMS: usize>(state: u32, data: &[u8], stream_keys: [u64; 2]) -> u32 {
        let (blocks, rest) = data.as_chunks::<16>();
        let (first, after) = blocks.split_at(STREAMS);
        let mut streams: [uint64x2_t; STREAMS] = core::array::from_fn(|i| load(&first[i]));
        streams[0] = veorq_u64(
            streams[0],
            vsetq_lane_u64::<0>(u64::from(state), vdupq_n_u64(0)),
        );
        let (groups, mut remaining) = after.as_chunks::<STREAMS>();
        let mk = |k: [u64; 2]| vcombine_u64(vcreate_u64(k[0]), vcreate_u64(k[1]));
        let keys = mk(stream_keys);
        for group in groups {
            for (s, b) in streams.iter_mut().zip(group) {
                *s = fold(*s, load(b), keys);
            }
        }
        for (half, hk) in [(8, FOLD_1024), (4, FOLD_512), (2, FOLD_256), (1, FOLD_128)] {
            if STREAMS < 2 * half {
                continue;
            }
            let k = mk(hk);
            for i in 0..half {
                streams[i] = fold(streams[i], streams[i + half], k);
            }
            if remaining.len() >= half {
                let (bs, after) = remaining.split_at(half);
                for (s, b) in streams.iter_mut().zip(bs) {
                    *s = fold(*s, load(b), k);
                }
                remaining = after;
            }
        }
        let folded = __crc32d(
            __crc32d(0, vgetq_lane_u64::<0>(streams[0])),
            vgetq_lane_u64::<1>(streams[0]),
        );
        tail(folded, rest)
    }

    #[target_feature(enable = "crc,aes")]
    pub(super) fn update_folded(start: u32, data: &[u8]) -> u32 {
        let state = !start;
        !if data.len() < 64 {
            words(state, data)
        } else if data.len() < 256 {
            fold_streams::<4>(state, data, FOLD_512)
        } else if data.len() < 4096 {
            fold_streams::<8>(state, data, FOLD_1024)
        } else {
            fold_streams::<16>(state, data, FOLD_2048)
        }
    }
}
