const BLOCK_BYTES: usize = 64;
const CHUNK_BYTES: usize = 1024;
const CHAINING_BYTES: usize = 32;
const CHAINING_WORDS: usize = 8;
#[cfg(any(
    target_arch = "x86_64",
    all(target_arch = "aarch64", target_endian = "little"),
    all(target_arch = "wasm32", target_feature = "simd128")
))]
const IV: [u32; CHAINING_WORDS] = [
    0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a, 0x510e527f, 0x9b05688c, 0x1f83d9ab, 0x5be0cd19,
];

#[derive(Clone, Copy, Debug)]
pub struct Blake3Instructions(Kind);

#[cfg(not(any(
    target_arch = "x86_64",
    all(target_arch = "aarch64", target_endian = "little"),
    all(target_arch = "wasm32", target_feature = "simd128")
)))]
#[derive(Clone, Copy, Debug)]
enum Kind {}

#[cfg(not(any(
    target_arch = "x86_64",
    all(target_arch = "aarch64", target_endian = "little"),
    all(target_arch = "wasm32", target_feature = "simd128")
)))]
#[expect(clippy::missing_const_for_fn)]
impl Blake3Instructions {
    pub fn detect() -> Option<Self> {
        None
    }

    pub fn hash_chunks(
        self,
        _: &[[u8; CHUNK_BYTES]],
        _: &[u32; CHAINING_WORDS],
        _: u64,
        _: u32,
        _: &mut [[u8; CHAINING_BYTES]],
    ) {
        match self.0 {}
    }

    pub fn hash_parents(
        self,
        _: &[[u8; BLOCK_BYTES]],
        _: &[u32; CHAINING_WORDS],
        _: u32,
        _: &mut [[u8; CHAINING_BYTES]],
    ) {
        match self.0 {}
    }
}

#[cfg(any(
    target_arch = "x86_64",
    all(target_arch = "aarch64", target_endian = "little"),
    all(target_arch = "wasm32", target_feature = "simd128")
))]
use lanes::Kind;

#[cfg(any(
    target_arch = "x86_64",
    all(target_arch = "aarch64", target_endian = "little"),
    all(target_arch = "wasm32", target_feature = "simd128")
))]
mod lanes {
    use super::{BLOCK_BYTES, Blake3Instructions, CHAINING_BYTES, CHAINING_WORDS, CHUNK_BYTES, IV};
    use core::array;

    const CHUNK_BLOCKS: usize = CHUNK_BYTES / BLOCK_BYTES;
    const LANES_MIN: usize = 4;
    const CHUNK_START: u32 = 1 << 0;
    const CHUNK_END: u32 = 1 << 1;
    const PARENT: u32 = 1 << 2;

    const MESSAGE_SCHEDULE: [[usize; 16]; 7] = [
        [0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15],
        [2, 6, 3, 10, 7, 0, 4, 13, 1, 11, 12, 5, 9, 14, 15, 8],
        [3, 4, 10, 12, 13, 2, 7, 14, 6, 5, 9, 0, 11, 15, 8, 1],
        [10, 7, 12, 9, 14, 3, 13, 15, 4, 0, 11, 2, 5, 8, 1, 6],
        [12, 13, 9, 11, 15, 10, 14, 8, 7, 2, 5, 3, 0, 1, 6, 4],
        [9, 14, 11, 5, 8, 12, 15, 1, 13, 3, 0, 10, 2, 6, 4, 7],
        [11, 15, 5, 0, 1, 9, 8, 6, 14, 10, 2, 12, 3, 4, 7, 13],
    ];
    const DIAGONALS: [(usize, usize, usize, usize); 4] =
        [(0, 5, 10, 15), (1, 6, 11, 12), (2, 7, 8, 13), (3, 4, 9, 14)];

    #[derive(Clone, Copy, Debug)]
    pub(super) enum Kind {
        #[cfg(target_arch = "x86_64")]
        Sse41,
        #[cfg(target_arch = "x86_64")]
        Avx2,
        #[cfg(target_arch = "x86_64")]
        Avx512,
        #[cfg(target_arch = "aarch64")]
        Neon,
        #[cfg(target_arch = "wasm32")]
        Simd128,
    }

    impl Blake3Instructions {
        pub fn detect() -> Option<Self> {
            #[cfg(target_arch = "x86_64")]
            {
                if std::arch::is_x86_feature_detected!("avx512f") {
                    Some(Self(Kind::Avx512))
                } else if std::arch::is_x86_feature_detected!("avx2") {
                    Some(Self(Kind::Avx2))
                } else if std::arch::is_x86_feature_detected!("sse4.1") {
                    Some(Self(Kind::Sse41))
                } else {
                    None
                }
            }
            #[cfg(target_arch = "aarch64")]
            {
                std::arch::is_aarch64_feature_detected!("neon").then_some(Self(Kind::Neon))
            }
            #[cfg(target_arch = "wasm32")]
            {
                Some(Self(Kind::Simd128))
            }
        }

        pub fn hash_chunks(
            self,
            chunks: &[[u8; CHUNK_BYTES]],
            key: &[u32; CHAINING_WORDS],
            counter: u64,
            flags: u32,
            chaining_values: &mut [[u8; CHAINING_BYTES]],
        ) {
            assert_eq!(chunks.len(), chaining_values.len());
            assert!(
                counter
                    .checked_add(u64::try_from(chunks.len()).expect("a slice length fits in u64"))
                    .is_some()
            );
            let (blocks, rest) = chunks.as_flattened().as_chunks::<BLOCK_BYTES>();
            assert!(rest.is_empty());
            let (inputs, rest) = blocks.as_chunks::<CHUNK_BLOCKS>();
            assert!(rest.is_empty());
            let lanes = Lanes {
                key: *key,
                counter,
                counter_step: 1,
                flags,
                flags_start: CHUNK_START,
                flags_end: CHUNK_END,
            };
            hash_many(self.0, inputs, lanes, chaining_values);
        }

        pub fn hash_parents(
            self,
            parents: &[[u8; BLOCK_BYTES]],
            key: &[u32; CHAINING_WORDS],
            flags: u32,
            chaining_values: &mut [[u8; CHAINING_BYTES]],
        ) {
            assert_eq!(parents.len(), chaining_values.len());
            let (inputs, rest) = parents.as_chunks::<1>();
            assert!(rest.is_empty());
            let lanes = Lanes {
                key: *key,
                counter: 0,
                counter_step: 0,
                flags: flags | PARENT,
                flags_start: 0,
                flags_end: 0,
            };
            hash_many(self.0, inputs, lanes, chaining_values);
        }
    }

    #[derive(Clone, Copy)]
    struct Lanes {
        key: [u32; CHAINING_WORDS],
        counter: u64,
        counter_step: u64,
        flags: u32,
        flags_start: u32,
        flags_end: u32,
    }

    impl Lanes {
        const fn advanced(self, lanes: usize) -> Self {
            Self {
                counter: self.counter + (lanes as u64) * self.counter_step,
                ..self
            }
        }

        const fn block_flags(&self, block: usize, blocks: usize) -> u32 {
            let mut flags = self.flags;
            if block == 0 {
                flags |= self.flags_start;
            }
            if block + 1 == blocks {
                flags |= self.flags_end;
            }
            flags
        }

        fn counter_words<const LANES: usize>(&self) -> ([u32; LANES], [u32; LANES]) {
            let low =
                array::from_fn(|lane| (self.counter + (lane as u64) * self.counter_step) as u32);
            let high = array::from_fn(|lane| {
                ((self.counter + (lane as u64) * self.counter_step) >> u32::BITS) as u32
            });
            (low, high)
        }
    }

    #[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
    fn blocks_at<'a, const LANES: usize, const BLOCKS: usize>(
        inputs: &[&'a [[u8; BLOCK_BYTES]; BLOCKS]; LANES],
        block: usize,
    ) -> [&'a [u8; BLOCK_BYTES]; LANES] {
        array::from_fn(|lane| &inputs[lane][block])
    }

    fn hash_many<const BLOCKS: usize>(
        kind: Kind,
        inputs: &[[[u8; BLOCK_BYTES]; BLOCKS]],
        lanes: Lanes,
        outputs: &mut [[u8; CHAINING_BYTES]],
    ) {
        assert_eq!(inputs.len(), outputs.len());
        match kind {
            #[cfg(target_arch = "x86_64")]
            Kind::Sse41 => unsafe { x86::hash_many_sse41(inputs, lanes, outputs) },
            #[cfg(target_arch = "x86_64")]
            Kind::Avx2 => unsafe { x86::hash_many_avx2(inputs, lanes, outputs) },
            #[cfg(target_arch = "x86_64")]
            Kind::Avx512 => unsafe { x86::hash_many_avx512(inputs, lanes, outputs) },
            #[cfg(target_arch = "aarch64")]
            Kind::Neon => unsafe { neon::hash_many(inputs, lanes, outputs) },
            #[cfg(target_arch = "wasm32")]
            Kind::Simd128 => simd128::hash_many(inputs, lanes, outputs),
        }
    }

    macro_rules! lanes_compress {
        ($h:ident, $m:ident, $counter_low:expr, $counter_high:expr, $flags:expr, $add:expr, $xor:expr, $set1:expr, $rot16:expr, $rot12:expr, $rot8:expr, $rot7:expr) => {{
            let mut v = [
                $h[0],
                $h[1],
                $h[2],
                $h[3],
                $h[4],
                $h[5],
                $h[6],
                $h[7],
                $set1(IV[0]),
                $set1(IV[1]),
                $set1(IV[2]),
                $set1(IV[3]),
                $counter_low,
                $counter_high,
                $set1(BLOCK_BYTES as u32),
                $set1($flags),
            ];
            for schedule in &MESSAGE_SCHEDULE {
                for i in 0..4 {
                    v[i] = $add($add(v[i], $m[schedule[2 * i]]), v[i + 4]);
                    v[i + 12] = $rot16($xor(v[i + 12], v[i]));
                    v[i + 8] = $add(v[i + 8], v[i + 12]);
                    v[i + 4] = $rot12($xor(v[i + 4], v[i + 8]));
                    v[i] = $add($add(v[i], $m[schedule[2 * i + 1]]), v[i + 4]);
                    v[i + 12] = $rot8($xor(v[i + 12], v[i]));
                    v[i + 8] = $add(v[i + 8], v[i + 12]);
                    v[i + 4] = $rot7($xor(v[i + 4], v[i + 8]));
                }
                for (i, &(a, b, c, d)) in DIAGONALS.iter().enumerate() {
                    v[a] = $add($add(v[a], $m[schedule[8 + 2 * i]]), v[b]);
                    v[d] = $rot16($xor(v[d], v[a]));
                    v[c] = $add(v[c], v[d]);
                    v[b] = $rot12($xor(v[b], v[c]));
                    v[a] = $add($add(v[a], $m[schedule[9 + 2 * i]]), v[b]);
                    v[d] = $rot8($xor(v[d], v[a]));
                    v[c] = $add(v[c], v[d]);
                    v[b] = $rot7($xor(v[b], v[c]));
                }
            }
            for i in 0..CHAINING_WORDS {
                $h[i] = $xor(v[i], v[i + CHAINING_WORDS]);
            }
        }};
    }

    #[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
    macro_rules! dispatch_tail4 {
        ($inputs:expr, $lanes:expr, $outputs:expr, $hash4:path) => {{
            let (groups, inputs_rest) = $inputs.as_chunks::<LANES_MIN>();
            let (output_groups, outputs_rest) = $outputs.as_chunks_mut::<LANES_MIN>();
            for (group, output) in groups.iter().zip(output_groups) {
                $hash4(group.each_ref(), $lanes, output);
                $lanes = $lanes.advanced(LANES_MIN);
            }
            if let Some(last) = inputs_rest.len().checked_sub(1) {
                let mut padded = [[0u8; CHAINING_BYTES]; LANES_MIN];
                $hash4(
                    array::from_fn(|lane| &inputs_rest[lane.min(last)]),
                    $lanes,
                    &mut padded,
                );
                outputs_rest.copy_from_slice(&padded[..inputs_rest.len()]);
            }
        }};
    }

    #[cfg(target_arch = "x86_64")]
    pub(super) mod x86 {
        use super::{
            BLOCK_BYTES, CHAINING_BYTES, CHAINING_WORDS, DIAGONALS, IV, LANES_MIN, Lanes,
            MESSAGE_SCHEDULE, array, blocks_at,
        };
        use core::arch::x86_64::*;

        #[target_feature(enable = "sse4.1")]
        #[inline]
        pub(crate) fn sse_rot16(v: __m128i) -> __m128i {
            _mm_shuffle_epi8(
                v,
                _mm_setr_epi8(2, 3, 0, 1, 6, 7, 4, 5, 10, 11, 8, 9, 14, 15, 12, 13),
            )
        }

        #[target_feature(enable = "sse4.1")]
        #[inline]
        pub(crate) fn sse_rot12(v: __m128i) -> __m128i {
            _mm_or_si128(_mm_srli_epi32::<12>(v), _mm_slli_epi32::<20>(v))
        }

        #[target_feature(enable = "sse4.1")]
        #[inline]
        pub(crate) fn sse_rot8(v: __m128i) -> __m128i {
            _mm_shuffle_epi8(
                v,
                _mm_setr_epi8(1, 2, 3, 0, 5, 6, 7, 4, 9, 10, 11, 8, 13, 14, 15, 12),
            )
        }

        #[target_feature(enable = "sse4.1")]
        #[inline]
        pub(crate) fn sse_rot7(v: __m128i) -> __m128i {
            _mm_or_si128(_mm_srli_epi32::<7>(v), _mm_slli_epi32::<25>(v))
        }

        #[target_feature(enable = "sse4.1")]
        #[inline]
        fn sse_transpose(v: [__m128i; LANES_MIN]) -> [__m128i; LANES_MIN] {
            let ab01 = _mm_unpacklo_epi32(v[0], v[1]);
            let ab23 = _mm_unpackhi_epi32(v[0], v[1]);
            let cd01 = _mm_unpacklo_epi32(v[2], v[3]);
            let cd23 = _mm_unpackhi_epi32(v[2], v[3]);
            [
                _mm_unpacklo_epi64(ab01, cd01),
                _mm_unpackhi_epi64(ab01, cd01),
                _mm_unpacklo_epi64(ab23, cd23),
                _mm_unpackhi_epi64(ab23, cd23),
            ]
        }

        #[target_feature(enable = "sse4.1")]
        fn hash4<const BLOCKS: usize>(
            inputs: [&[[u8; BLOCK_BYTES]; BLOCKS]; LANES_MIN],
            lanes: Lanes,
            outputs: &mut [[u8; CHAINING_BYTES]; LANES_MIN],
        ) {
            let set1 = |w: u32| _mm_set1_epi32(w as i32);
            let mut h: [__m128i; CHAINING_WORDS] = array::from_fn(|i| set1(lanes.key[i]));
            let (cl, ch) = lanes.counter_words::<LANES_MIN>();
            let counter_low =
                _mm_setr_epi32(cl[0] as i32, cl[1] as i32, cl[2] as i32, cl[3] as i32);
            let counter_high =
                _mm_setr_epi32(ch[0] as i32, ch[1] as i32, ch[2] as i32, ch[3] as i32);
            for block in 0..BLOCKS {
                let blocks = blocks_at(&inputs, block);
                let mut m = [_mm_setzero_si128(); 16];
                for (lane, blk) in blocks.iter().enumerate() {
                    for (q, bytes) in blk.as_chunks::<16>().0.iter().enumerate() {
                        m[q * LANES_MIN + lane] = unsafe { _mm_loadu_si128(bytes.as_ptr().cast()) };
                    }
                }
                for sq in m.as_chunks_mut::<LANES_MIN>().0 {
                    *sq = sse_transpose(*sq);
                }
                lanes_compress!(
                    h,
                    m,
                    counter_low,
                    counter_high,
                    lanes.block_flags(block, BLOCKS),
                    _mm_add_epi32,
                    _mm_xor_si128,
                    set1,
                    sse_rot16,
                    sse_rot12,
                    sse_rot8,
                    sse_rot7
                );
            }
            let low = sse_transpose([h[0], h[1], h[2], h[3]]);
            let high = sse_transpose([h[4], h[5], h[6], h[7]]);
            for (lane, output) in outputs.iter_mut().enumerate() {
                unsafe {
                    _mm_storeu_si128(output.as_mut_ptr().cast(), low[lane]);
                    _mm_storeu_si128(output.as_mut_ptr().add(16).cast(), high[lane]);
                }
            }
        }

        #[target_feature(enable = "avx2")]
        #[inline]
        fn avx2_transpose(v: [__m256i; 8]) -> [__m256i; 8] {
            let mut p = v;
            for i in 0..4 {
                p[2 * i] = _mm256_unpacklo_epi32(v[2 * i], v[2 * i + 1]);
                p[2 * i + 1] = _mm256_unpackhi_epi32(v[2 * i], v[2 * i + 1]);
            }
            let mut q = p;
            for g in 0..2 {
                let b = 4 * g;
                q[b] = _mm256_unpacklo_epi64(p[b], p[b + 2]);
                q[b + 1] = _mm256_unpackhi_epi64(p[b], p[b + 2]);
                q[b + 2] = _mm256_unpacklo_epi64(p[b + 1], p[b + 3]);
                q[b + 3] = _mm256_unpackhi_epi64(p[b + 1], p[b + 3]);
            }
            let mut out = q;
            for i in 0..4 {
                out[i] = _mm256_permute2x128_si256::<0x20>(q[i], q[i + 4]);
                out[i + 4] = _mm256_permute2x128_si256::<0x31>(q[i], q[i + 4]);
            }
            out
        }

        #[target_feature(enable = "avx2")]
        fn hash8<const BLOCKS: usize>(
            inputs: [&[[u8; BLOCK_BYTES]; BLOCKS]; 8],
            lanes: Lanes,
            outputs: &mut [[u8; CHAINING_BYTES]; 8],
        ) {
            let set1 = |w: u32| _mm256_set1_epi32(w as i32);
            let rot16 = |v: __m256i| {
                _mm256_shuffle_epi8(
                    v,
                    _mm256_setr_epi8(
                        2, 3, 0, 1, 6, 7, 4, 5, 10, 11, 8, 9, 14, 15, 12, 13, 2, 3, 0, 1, 6, 7, 4,
                        5, 10, 11, 8, 9, 14, 15, 12, 13,
                    ),
                )
            };
            let rot12 = |v: __m256i| {
                _mm256_or_si256(_mm256_srli_epi32::<12>(v), _mm256_slli_epi32::<20>(v))
            };
            let rot8 = |v: __m256i| {
                _mm256_shuffle_epi8(
                    v,
                    _mm256_setr_epi8(
                        1, 2, 3, 0, 5, 6, 7, 4, 9, 10, 11, 8, 13, 14, 15, 12, 1, 2, 3, 0, 5, 6, 7,
                        4, 9, 10, 11, 8, 13, 14, 15, 12,
                    ),
                )
            };
            let rot7 =
                |v: __m256i| _mm256_or_si256(_mm256_srli_epi32::<7>(v), _mm256_slli_epi32::<25>(v));
            let mut h: [__m256i; CHAINING_WORDS] = array::from_fn(|i| set1(lanes.key[i]));
            let (cl, ch) = lanes.counter_words::<8>();
            let counter_low = unsafe { _mm256_loadu_si256(cl.as_ptr().cast()) };
            let counter_high = unsafe { _mm256_loadu_si256(ch.as_ptr().cast()) };
            for block in 0..BLOCKS {
                let blocks = blocks_at(&inputs, block);
                let mut m = [_mm256_setzero_si256(); 16];
                for (lane, blk) in blocks.iter().enumerate() {
                    for (half, bytes) in blk.as_chunks::<32>().0.iter().enumerate() {
                        m[half * 8 + lane] = unsafe { _mm256_loadu_si256(bytes.as_ptr().cast()) };
                    }
                }
                for sq in m.as_chunks_mut::<8>().0 {
                    *sq = avx2_transpose(*sq);
                }
                lanes_compress!(
                    h,
                    m,
                    counter_low,
                    counter_high,
                    lanes.block_flags(block, BLOCKS),
                    _mm256_add_epi32,
                    _mm256_xor_si256,
                    set1,
                    rot16,
                    rot12,
                    rot8,
                    rot7
                );
            }
            for (output, vector) in outputs.iter_mut().zip(avx2_transpose(h)) {
                unsafe { _mm256_storeu_si256(output.as_mut_ptr().cast(), vector) };
            }
        }

        #[target_feature(enable = "avx512f")]
        #[inline]
        fn avx512_transpose(v: [__m512i; 16]) -> [__m512i; 16] {
            let mut p = v;
            for i in 0..8 {
                p[2 * i] = _mm512_unpacklo_epi32(v[2 * i], v[2 * i + 1]);
                p[2 * i + 1] = _mm512_unpackhi_epi32(v[2 * i], v[2 * i + 1]);
            }
            let mut q = p;
            for g in 0..4 {
                let b = 4 * g;
                q[b] = _mm512_unpacklo_epi64(p[b], p[b + 2]);
                q[b + 1] = _mm512_unpackhi_epi64(p[b], p[b + 2]);
                q[b + 2] = _mm512_unpacklo_epi64(p[b + 1], p[b + 3]);
                q[b + 3] = _mm512_unpackhi_epi64(p[b + 1], p[b + 3]);
            }
            let mut o = q;
            for half in 0..2 {
                let b = 8 * half;
                for c in 0..4 {
                    o[b + c] = _mm512_shuffle_i32x4::<0x88>(q[b + c], q[b + 4 + c]);
                    o[b + 4 + c] = _mm512_shuffle_i32x4::<0xdd>(q[b + c], q[b + 4 + c]);
                }
            }
            let mut w = o;
            for c in 0..8 {
                w[c] = _mm512_shuffle_i32x4::<0x88>(o[c], o[8 + c]);
                w[8 + c] = _mm512_shuffle_i32x4::<0xdd>(o[c], o[8 + c]);
            }
            w
        }

        #[target_feature(enable = "avx512f")]
        fn hash16<const BLOCKS: usize>(
            inputs: [&[[u8; BLOCK_BYTES]; BLOCKS]; 16],
            lanes: Lanes,
            outputs: &mut [[u8; CHAINING_BYTES]; 16],
        ) {
            let set1 = |w: u32| _mm512_set1_epi32(w as i32);
            let mut h: [__m512i; CHAINING_WORDS] = array::from_fn(|i| set1(lanes.key[i]));
            let (cl, ch) = lanes.counter_words::<16>();
            let counter_low = unsafe { _mm512_loadu_si512(cl.as_ptr().cast()) };
            let counter_high = unsafe { _mm512_loadu_si512(ch.as_ptr().cast()) };
            for block in 0..BLOCKS {
                let blocks = blocks_at(&inputs, block);
                let m = avx512_transpose(array::from_fn(|i| unsafe {
                    _mm512_loadu_si512(blocks[i].as_ptr().cast())
                }));
                lanes_compress!(
                    h,
                    m,
                    counter_low,
                    counter_high,
                    lanes.block_flags(block, BLOCKS),
                    _mm512_add_epi32,
                    _mm512_xor_si512,
                    set1,
                    _mm512_ror_epi32::<16>,
                    _mm512_ror_epi32::<12>,
                    _mm512_ror_epi32::<8>,
                    _mm512_ror_epi32::<7>
                );
            }
            let zero = _mm512_setzero_si512();
            let words =
                avx512_transpose(array::from_fn(
                    |i| {
                        if i < CHAINING_WORDS { h[i] } else { zero }
                    },
                ));
            for (output, vector) in outputs.iter_mut().zip(words) {
                unsafe {
                    _mm256_storeu_si256(output.as_mut_ptr().cast(), _mm512_castsi512_si256(vector));
                }
            }
        }

        #[target_feature(enable = "avx512f")]
        pub(super) fn hash_many_avx512<const BLOCKS: usize>(
            inputs: &[[[u8; BLOCK_BYTES]; BLOCKS]],
            mut lanes: Lanes,
            outputs: &mut [[u8; CHAINING_BYTES]],
        ) {
            let (groups, inputs_rest) = inputs.as_chunks::<16>();
            let (output_groups, outputs_rest) = outputs.as_chunks_mut::<16>();
            for (group, output) in groups.iter().zip(output_groups) {
                hash16(group.each_ref(), lanes, output);
                lanes = lanes.advanced(16);
            }
            hash_many_avx2(inputs_rest, lanes, outputs_rest);
        }

        #[target_feature(enable = "avx2")]
        pub(super) fn hash_many_avx2<const BLOCKS: usize>(
            inputs: &[[[u8; BLOCK_BYTES]; BLOCKS]],
            mut lanes: Lanes,
            outputs: &mut [[u8; CHAINING_BYTES]],
        ) {
            let (groups, inputs_rest) = inputs.as_chunks::<8>();
            let (output_groups, outputs_rest) = outputs.as_chunks_mut::<8>();
            for (group, output) in groups.iter().zip(output_groups) {
                hash8(group.each_ref(), lanes, output);
                lanes = lanes.advanced(8);
            }
            hash_many_sse41(inputs_rest, lanes, outputs_rest);
        }

        #[target_feature(enable = "sse4.1")]
        pub(super) fn hash_many_sse41<const BLOCKS: usize>(
            inputs: &[[[u8; BLOCK_BYTES]; BLOCKS]],
            mut lanes: Lanes,
            outputs: &mut [[u8; CHAINING_BYTES]],
        ) {
            dispatch_tail4!(inputs, lanes, outputs, hash4);
        }
    }

    #[cfg(target_arch = "aarch64")]
    mod neon {
        use super::{
            BLOCK_BYTES, CHAINING_BYTES, CHAINING_WORDS, DIAGONALS, IV, LANES_MIN, Lanes,
            MESSAGE_SCHEDULE, array, blocks_at,
        };
        use core::arch::aarch64::*;

        const ROTATE_8_TABLE: [u8; 16] = [1, 2, 3, 0, 5, 6, 7, 4, 9, 10, 11, 8, 13, 14, 15, 12];

        #[target_feature(enable = "neon")]
        #[inline]
        fn transpose(v: [uint32x4_t; LANES_MIN]) -> [uint32x4_t; LANES_MIN] {
            let r01 = vtrnq_u32(v[0], v[1]);
            let r23 = vtrnq_u32(v[2], v[3]);
            [
                vcombine_u32(vget_low_u32(r01.0), vget_low_u32(r23.0)),
                vcombine_u32(vget_low_u32(r01.1), vget_low_u32(r23.1)),
                vcombine_u32(vget_high_u32(r01.0), vget_high_u32(r23.0)),
                vcombine_u32(vget_high_u32(r01.1), vget_high_u32(r23.1)),
            ]
        }

        #[target_feature(enable = "neon")]
        fn hash4<const BLOCKS: usize>(
            inputs: [&[[u8; BLOCK_BYTES]; BLOCKS]; LANES_MIN],
            lanes: Lanes,
            outputs: &mut [[u8; CHAINING_BYTES]; LANES_MIN],
        ) {
            let rot8_tbl = unsafe { vld1q_u8(ROTATE_8_TABLE.as_ptr()) };
            let rot16 =
                |v: uint32x4_t| vreinterpretq_u32_u16(vrev32q_u16(vreinterpretq_u16_u32(v)));
            let rot12 = |v: uint32x4_t| vsriq_n_u32::<12>(vshlq_n_u32::<20>(v), v);
            let rot8 =
                |v: uint32x4_t| vreinterpretq_u32_u8(vqtbl1q_u8(vreinterpretq_u8_u32(v), rot8_tbl));
            let rot7 = |v: uint32x4_t| vsriq_n_u32::<7>(vshlq_n_u32::<25>(v), v);
            let mut h: [uint32x4_t; CHAINING_WORDS] = array::from_fn(|i| vdupq_n_u32(lanes.key[i]));
            let (cl, ch) = lanes.counter_words::<LANES_MIN>();
            let counter_low = unsafe { vld1q_u32(cl.as_ptr()) };
            let counter_high = unsafe { vld1q_u32(ch.as_ptr()) };
            for block in 0..BLOCKS {
                let blocks = blocks_at(&inputs, block);
                let mut m = [vdupq_n_u32(0); 16];
                for (lane, blk) in blocks.iter().enumerate() {
                    for (q, bytes) in blk.as_chunks::<16>().0.iter().enumerate() {
                        m[q * LANES_MIN + lane] =
                            vreinterpretq_u32_u8(unsafe { vld1q_u8(bytes.as_ptr()) });
                    }
                }
                for sq in m.as_chunks_mut::<LANES_MIN>().0 {
                    *sq = transpose(*sq);
                }
                lanes_compress!(
                    h,
                    m,
                    counter_low,
                    counter_high,
                    lanes.block_flags(block, BLOCKS),
                    vaddq_u32,
                    veorq_u32,
                    vdupq_n_u32,
                    rot16,
                    rot12,
                    rot8,
                    rot7
                );
            }
            let low = transpose([h[0], h[1], h[2], h[3]]);
            let high = transpose([h[4], h[5], h[6], h[7]]);
            for (lane, output) in outputs.iter_mut().enumerate() {
                unsafe {
                    vst1q_u8(output.as_mut_ptr(), vreinterpretq_u8_u32(low[lane]));
                    vst1q_u8(
                        output.as_mut_ptr().add(16),
                        vreinterpretq_u8_u32(high[lane]),
                    );
                }
            }
        }

        #[target_feature(enable = "neon")]
        pub(super) fn hash_many<const BLOCKS: usize>(
            inputs: &[[[u8; BLOCK_BYTES]; BLOCKS]],
            mut lanes: Lanes,
            outputs: &mut [[u8; CHAINING_BYTES]],
        ) {
            dispatch_tail4!(inputs, lanes, outputs, hash4);
        }
    }

    #[cfg(target_arch = "wasm32")]
    pub(super) mod simd128 {
        use super::{
            BLOCK_BYTES, CHAINING_BYTES, CHAINING_WORDS, DIAGONALS, IV, LANES_MIN, Lanes,
            MESSAGE_SCHEDULE, array,
        };
        use core::arch::wasm32::*;

        #[inline(always)]
        pub(crate) fn rot16(v: v128) -> v128 {
            i8x16_shuffle::<2, 3, 0, 1, 6, 7, 4, 5, 10, 11, 8, 9, 14, 15, 12, 13>(v, v)
        }
        #[inline(always)]
        pub(crate) fn rot12(v: v128) -> v128 {
            v128_or(u32x4_shr(v, 12), u32x4_shl(v, 20))
        }
        #[inline(always)]
        pub(crate) fn rot8(v: v128) -> v128 {
            i8x16_shuffle::<1, 2, 3, 0, 5, 6, 7, 4, 9, 10, 11, 8, 13, 14, 15, 12>(v, v)
        }
        #[inline(always)]
        pub(crate) fn rot7(v: v128) -> v128 {
            v128_or(u32x4_shr(v, 7), u32x4_shl(v, 25))
        }

        #[inline]
        fn transpose(v: [v128; LANES_MIN]) -> [v128; LANES_MIN] {
            let ab01 = i32x4_shuffle::<0, 4, 1, 5>(v[0], v[1]);
            let ab23 = i32x4_shuffle::<2, 6, 3, 7>(v[0], v[1]);
            let cd01 = i32x4_shuffle::<0, 4, 1, 5>(v[2], v[3]);
            let cd23 = i32x4_shuffle::<2, 6, 3, 7>(v[2], v[3]);
            [
                i64x2_shuffle::<0, 2>(ab01, cd01),
                i64x2_shuffle::<1, 3>(ab01, cd01),
                i64x2_shuffle::<0, 2>(ab23, cd23),
                i64x2_shuffle::<1, 3>(ab23, cd23),
            ]
        }

        pub(super) fn hash_many<const BLOCKS: usize>(
            inputs: &[[[u8; BLOCK_BYTES]; BLOCKS]],
            mut lanes: Lanes,
            outputs: &mut [[u8; CHAINING_BYTES]],
        ) {
            let (groups, inputs_rest) = inputs.as_chunks::<LANES_MIN>();
            let (output_groups, outputs_rest) = outputs.as_chunks_mut::<LANES_MIN>();
            for (group, output) in groups.iter().zip(output_groups) {
                unsafe {
                    hash4(
                        array::from_fn(|lane| group[lane].as_ptr()),
                        BLOCKS,
                        lanes,
                        output,
                    );
                }
                lanes = lanes.advanced(LANES_MIN);
            }
            if let Some(last) = inputs_rest.len().checked_sub(1) {
                let mut padded = [[0u8; CHAINING_BYTES]; LANES_MIN];
                unsafe {
                    hash4(
                        array::from_fn(|lane| inputs_rest[lane.min(last)].as_ptr()),
                        BLOCKS,
                        lanes,
                        &mut padded,
                    );
                }
                outputs_rest.copy_from_slice(&padded[..inputs_rest.len()]);
            }
        }

        #[inline(never)]
        unsafe fn hash4(
            inputs: [*const [u8; BLOCK_BYTES]; LANES_MIN],
            blocks: usize,
            lanes: Lanes,
            outputs: &mut [[u8; CHAINING_BYTES]; LANES_MIN],
        ) {
            let mut h: [v128; CHAINING_WORDS] = array::from_fn(|i| u32x4_splat(lanes.key[i]));
            let (cl, ch) = lanes.counter_words::<LANES_MIN>();
            let counter_low = u32x4(cl[0], cl[1], cl[2], cl[3]);
            let counter_high = u32x4(ch[0], ch[1], ch[2], ch[3]);
            for block in 0..blocks {
                let mut m = [u32x4_splat(0); 16];
                for lane in 0..LANES_MIN {
                    let blk = unsafe { &*inputs[lane].add(block) };
                    for (q, bytes) in blk.as_chunks::<16>().0.iter().enumerate() {
                        m[q * LANES_MIN + lane] = unsafe { v128_load(bytes.as_ptr().cast()) };
                    }
                }
                for sq in m.as_chunks_mut::<LANES_MIN>().0 {
                    *sq = transpose(*sq);
                }
                lanes_compress!(
                    h,
                    m,
                    counter_low,
                    counter_high,
                    lanes.block_flags(block, blocks),
                    u32x4_add,
                    v128_xor,
                    u32x4_splat,
                    rot16,
                    rot12,
                    rot8,
                    rot7
                );
            }
            let low = transpose([h[0], h[1], h[2], h[3]]);
            let high = transpose([h[4], h[5], h[6], h[7]]);
            for (lane, output) in outputs.iter_mut().enumerate() {
                unsafe {
                    v128_store(output.as_mut_ptr().cast(), low[lane]);
                    v128_store(output.as_mut_ptr().add(16).cast(), high[lane]);
                }
            }
        }
    }
}

#[cfg(target_arch = "x86_64")]
pub fn compress(
    chaining_value: &[u32; CHAINING_WORDS],
    words: &[u32; 16],
    counter: u64,
    block_len: u32,
    flags: u32,
) -> Option<[u32; CHAINING_WORDS]> {
    std::arch::is_x86_feature_detected!("sse4.1")
        .then(|| unsafe { rows::compress(chaining_value, words, counter, block_len, flags) })
}

#[cfg(target_arch = "x86_64")]
pub fn compress_block(
    chaining_value: &[u32; CHAINING_WORDS],
    block: &[u8; BLOCK_BYTES],
    counter: u64,
    block_len: u32,
    flags: u32,
) -> Option<[u32; CHAINING_WORDS]> {
    std::arch::is_x86_feature_detected!("sse4.1")
        .then(|| unsafe { rows::compress_block(chaining_value, block, counter, block_len, flags) })
}

#[cfg(all(target_arch = "wasm32", target_feature = "simd128"))]
pub fn compress(
    chaining_value: &[u32; CHAINING_WORDS],
    words: &[u32; 16],
    counter: u64,
    block_len: u32,
    flags: u32,
) -> Option<[u32; CHAINING_WORDS]> {
    Some(wasm_rows::compress(
        chaining_value,
        words,
        counter,
        block_len,
        flags,
    ))
}

#[cfg(all(target_arch = "wasm32", target_feature = "simd128"))]
pub fn compress_block(
    chaining_value: &[u32; CHAINING_WORDS],
    block: &[u8; BLOCK_BYTES],
    counter: u64,
    block_len: u32,
    flags: u32,
) -> Option<[u32; CHAINING_WORDS]> {
    Some(wasm_rows::compress_block(
        chaining_value,
        block,
        counter,
        block_len,
        flags,
    ))
}

#[cfg(not(any(
    target_arch = "x86_64",
    all(target_arch = "wasm32", target_feature = "simd128")
)))]
pub const fn compress(
    _: &[u32; CHAINING_WORDS],
    _: &[u32; 16],
    _: u64,
    _: u32,
    _: u32,
) -> Option<[u32; CHAINING_WORDS]> {
    None
}

#[cfg(not(any(
    target_arch = "x86_64",
    all(target_arch = "wasm32", target_feature = "simd128")
)))]
pub const fn compress_block(
    _: &[u32; CHAINING_WORDS],
    _: &[u8; BLOCK_BYTES],
    _: u64,
    _: u32,
    _: u32,
) -> Option<[u32; CHAINING_WORDS]> {
    None
}

#[cfg(any(
    target_arch = "x86_64",
    all(target_arch = "wasm32", target_feature = "simd128")
))]
macro_rules! rows_half {
    ($rows:ident, $m0:expr, $m1:expr, $add:expr, $xor:expr, $rot16:expr, $rot12:expr, $rot8:expr, $rot7:expr) => {{
        $rows[0] = $add($add($rows[0], $m0), $rows[1]);
        $rows[3] = $rot16($xor($rows[3], $rows[0]));
        $rows[2] = $add($rows[2], $rows[3]);
        $rows[1] = $rot12($xor($rows[1], $rows[2]));
        $rows[0] = $add($add($rows[0], $m1), $rows[1]);
        $rows[3] = $rot8($xor($rows[3], $rows[0]));
        $rows[2] = $add($rows[2], $rows[3]);
        $rows[1] = $rot7($xor($rows[1], $rows[2]));
    }};
}

#[cfg(all(target_arch = "wasm32", target_feature = "simd128"))]
mod wasm_rows {
    use super::lanes::simd128::{rot7, rot8, rot12, rot16};
    use super::{BLOCK_BYTES, CHAINING_WORDS, IV};
    use core::arch::wasm32::*;

    #[inline(always)]
    fn mixed(rows: &mut [v128; 4], m: [v128; 4]) {
        rows_half!(
            rows, m[0], m[1], u32x4_add, v128_xor, rot16, rot12, rot8, rot7
        );
        rows[0] = i32x4_shuffle::<3, 0, 1, 2>(rows[0], rows[0]);
        rows[3] = i32x4_shuffle::<2, 3, 0, 1>(rows[3], rows[3]);
        rows[2] = i32x4_shuffle::<1, 2, 3, 0>(rows[2], rows[2]);
        rows_half!(
            rows, m[2], m[3], u32x4_add, v128_xor, rot16, rot12, rot8, rot7
        );
        rows[0] = i32x4_shuffle::<1, 2, 3, 0>(rows[0], rows[0]);
        rows[3] = i32x4_shuffle::<2, 3, 0, 1>(rows[3], rows[3]);
        rows[2] = i32x4_shuffle::<3, 0, 1, 2>(rows[2], rows[2]);
    }

    #[inline(always)]
    fn permuted(m: [v128; 4]) -> [v128; 4] {
        [
            i32x4_shuffle::<1, 5, 7, 2>(m[0], m[1]),
            i32x4_shuffle::<3, 4, 0, 5>(m[0], i32x4_shuffle::<2, 7, 0, 0>(m[2], m[3])),
            i32x4_shuffle::<0, 4, 5, 1>(m[3], i32x4_shuffle::<0, 7, 0, 0>(m[1], m[2])),
            i32x4_shuffle::<1, 5, 4, 0>(m[2], i32x4_shuffle::<2, 6, 0, 0>(m[1], m[3])),
        ]
    }

    #[inline(never)]
    fn compress_vecs(
        cv: &[u32; CHAINING_WORDS],
        m: [v128; 4],
        counter: u64,
        block_len: u32,
        flags: u32,
    ) -> [u32; CHAINING_WORDS] {
        let mut rows = [
            unsafe { v128_load(cv.as_ptr().cast()) },
            unsafe { v128_load(cv.as_ptr().add(4).cast()) },
            u32x4(IV[0], IV[1], IV[2], IV[3]),
            u32x4(
                counter as u32,
                (counter >> u32::BITS) as u32,
                block_len,
                flags,
            ),
        ];
        let mut msg = [
            i32x4_shuffle::<0, 2, 4, 6>(m[0], m[1]),
            i32x4_shuffle::<1, 3, 5, 7>(m[0], m[1]),
            i32x4_shuffle::<6, 0, 2, 4>(m[2], m[3]),
            i32x4_shuffle::<7, 1, 3, 5>(m[2], m[3]),
        ];
        mixed(&mut rows, msg);
        for _ in 1..7 {
            msg = permuted(msg);
            mixed(&mut rows, msg);
        }
        let mut out = [0u32; CHAINING_WORDS];
        unsafe {
            v128_store(out.as_mut_ptr().cast(), v128_xor(rows[0], rows[2]));
            v128_store(out.as_mut_ptr().add(4).cast(), v128_xor(rows[1], rows[3]));
        }
        out
    }

    #[inline]
    pub(super) fn compress(
        cv: &[u32; CHAINING_WORDS],
        words: &[u32; 16],
        counter: u64,
        block_len: u32,
        flags: u32,
    ) -> [u32; CHAINING_WORDS] {
        let m = core::array::from_fn(|i| unsafe { v128_load(words.as_ptr().add(4 * i).cast()) });
        compress_vecs(cv, m, counter, block_len, flags)
    }

    #[inline]
    pub(super) fn compress_block(
        cv: &[u32; CHAINING_WORDS],
        block: &[u8; BLOCK_BYTES],
        counter: u64,
        block_len: u32,
        flags: u32,
    ) -> [u32; CHAINING_WORDS] {
        let m = core::array::from_fn(|i| unsafe { v128_load(block.as_ptr().add(16 * i).cast()) });
        compress_vecs(cv, m, counter, block_len, flags)
    }
}

#[cfg(target_arch = "x86_64")]
mod rows {
    use super::lanes::x86::{sse_rot7, sse_rot8, sse_rot12, sse_rot16};
    use super::{BLOCK_BYTES, CHAINING_WORDS, IV};
    use core::arch::x86_64::*;

    const fn order(z: u32, y: u32, x: u32, w: u32) -> i32 {
        ((z << 6) | (y << 4) | (x << 2) | w) as i32
    }

    #[target_feature(enable = "sse4.1")]
    #[inline]
    fn pick<const ORDER: i32>(left: __m128i, right: __m128i) -> __m128i {
        _mm_castps_si128(_mm_shuffle_ps::<ORDER>(
            _mm_castsi128_ps(left),
            _mm_castsi128_ps(right),
        ))
    }

    #[target_feature(enable = "sse4.1")]
    #[inline]
    fn mixed(rows: &mut [__m128i; 4], m: [__m128i; 4]) {
        rows_half!(
            rows,
            m[0],
            m[1],
            _mm_add_epi32,
            _mm_xor_si128,
            sse_rot16,
            sse_rot12,
            sse_rot8,
            sse_rot7
        );
        rows[0] = _mm_shuffle_epi32::<{ order(2, 1, 0, 3) }>(rows[0]);
        rows[3] = _mm_shuffle_epi32::<{ order(1, 0, 3, 2) }>(rows[3]);
        rows[2] = _mm_shuffle_epi32::<{ order(0, 3, 2, 1) }>(rows[2]);
        rows_half!(
            rows,
            m[2],
            m[3],
            _mm_add_epi32,
            _mm_xor_si128,
            sse_rot16,
            sse_rot12,
            sse_rot8,
            sse_rot7
        );
        rows[0] = _mm_shuffle_epi32::<{ order(0, 3, 2, 1) }>(rows[0]);
        rows[3] = _mm_shuffle_epi32::<{ order(1, 0, 3, 2) }>(rows[3]);
        rows[2] = _mm_shuffle_epi32::<{ order(2, 1, 0, 3) }>(rows[2]);
    }

    #[target_feature(enable = "sse4.1")]
    #[inline]
    fn permuted(m: [__m128i; 4]) -> [__m128i; 4] {
        [
            _mm_shuffle_epi32::<{ order(0, 3, 2, 1) }>(pick::<{ order(3, 1, 1, 2) }>(m[0], m[1])),
            _mm_blend_epi16::<0xCC>(
                _mm_shuffle_epi32::<{ order(0, 0, 3, 3) }>(m[0]),
                pick::<{ order(3, 3, 2, 2) }>(m[2], m[3]),
            ),
            _mm_shuffle_epi32::<{ order(1, 3, 2, 0) }>(_mm_blend_epi16::<0xC0>(
                _mm_unpacklo_epi64(m[3], m[1]),
                m[2],
            )),
            _mm_shuffle_epi32::<{ order(0, 1, 3, 2) }>(_mm_unpacklo_epi32(
                m[2],
                _mm_unpackhi_epi32(m[1], m[3]),
            )),
        ]
    }

    #[target_feature(enable = "sse4.1")]
    fn compress_vecs(
        cv: &[u32; CHAINING_WORDS],
        m: [__m128i; 4],
        counter: u64,
        block_len: u32,
        flags: u32,
    ) -> [u32; CHAINING_WORDS] {
        let load = |words: &[u32]| unsafe { _mm_loadu_si128(words.as_ptr().cast()) };
        let mut rows = [
            load(&cv[..4]),
            load(&cv[4..]),
            load(&IV[..4]),
            _mm_setr_epi32(
                counter as i32,
                (counter >> u32::BITS) as i32,
                block_len as i32,
                flags as i32,
            ),
        ];
        let mut msg = [
            pick::<{ order(2, 0, 2, 0) }>(m[0], m[1]),
            pick::<{ order(3, 1, 3, 1) }>(m[0], m[1]),
            _mm_shuffle_epi32::<{ order(2, 1, 0, 3) }>(pick::<{ order(2, 0, 2, 0) }>(m[2], m[3])),
            _mm_shuffle_epi32::<{ order(2, 1, 0, 3) }>(pick::<{ order(3, 1, 3, 1) }>(m[2], m[3])),
        ];
        mixed(&mut rows, msg);
        for _ in 1..7 {
            msg = permuted(msg);
            mixed(&mut rows, msg);
        }
        let mut out = [0u32; CHAINING_WORDS];
        unsafe {
            _mm_storeu_si128(out.as_mut_ptr().cast(), _mm_xor_si128(rows[0], rows[2]));
            _mm_storeu_si128(
                out[4..].as_mut_ptr().cast(),
                _mm_xor_si128(rows[1], rows[3]),
            );
        }
        out
    }

    #[target_feature(enable = "sse4.1")]
    pub(super) fn compress(
        cv: &[u32; CHAINING_WORDS],
        words: &[u32; 16],
        counter: u64,
        block_len: u32,
        flags: u32,
    ) -> [u32; CHAINING_WORDS] {
        let m =
            core::array::from_fn(|i| unsafe { _mm_loadu_si128(words.as_ptr().add(4 * i).cast()) });
        compress_vecs(cv, m, counter, block_len, flags)
    }

    #[target_feature(enable = "sse4.1")]
    pub(super) fn compress_block(
        cv: &[u32; CHAINING_WORDS],
        block: &[u8; BLOCK_BYTES],
        counter: u64,
        block_len: u32,
        flags: u32,
    ) -> [u32; CHAINING_WORDS] {
        let m =
            core::array::from_fn(|i| unsafe { _mm_loadu_si128(block.as_ptr().add(16 * i).cast()) });
        compress_vecs(cv, m, counter, block_len, flags)
    }
}
