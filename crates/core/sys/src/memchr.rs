use core::array;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Probe {
    pub offset: usize,
    pub byte: u8,
}

#[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
const VECTOR_MIN: usize = 16;
#[cfg(not(any(target_arch = "x86_64", target_arch = "aarch64")))]
const VECTOR_MIN: usize = swar::LANES;

#[inline]
pub fn find<const N: usize>(bytes: [u8; N], haystack: &[u8]) -> Option<usize> {
    search_entry::<N, false>(bytes, haystack)
}

#[inline]
pub fn rfind<const N: usize>(bytes: [u8; N], haystack: &[u8]) -> Option<usize> {
    search_entry::<N, true>(bytes, haystack)
}

#[inline]
fn search_entry<const N: usize, const REV: bool>(bytes: [u8; N], haystack: &[u8]) -> Option<usize> {
    const {
        assert!(
            N >= 1 && N <= 3,
            "a byte search looks for one to three bytes"
        )
    };
    if haystack.len() < VECTOR_MIN {
        return swar::short::<N, REV>(bytes, haystack);
    }
    #[cfg(target_arch = "x86_64")]
    if haystack.len() < x86::AVX_LANES {
        return unsafe { x86::search_sse2::<N, REV>(bytes, haystack) };
    }
    vector_search::<N, REV>(bytes, haystack)
}

#[inline(never)]
fn vector_search<const N: usize, const REV: bool>(
    bytes: [u8; N],
    haystack: &[u8],
) -> Option<usize> {
    #[cfg(target_arch = "x86_64")]
    {
        if haystack.len() >= x86::AVX_LANES && x86::avx2() {
            return unsafe { x86::search_avx2::<N, REV>(bytes, haystack) };
        }
        unsafe { x86::search_sse2::<N, REV>(bytes, haystack) }
    }
    #[cfg(target_arch = "aarch64")]
    {
        unsafe { arm::search_neon::<N, REV>(bytes, haystack) }
    }
    #[cfg(not(any(target_arch = "x86_64", target_arch = "aarch64")))]
    {
        unsafe { search::<u64, N, REV>(bytes, haystack) }
    }
}

#[inline]
pub fn count(byte: u8, haystack: &[u8]) -> usize {
    if haystack.len() < VECTOR_MIN {
        return haystack.iter().filter(|&&b| b == byte).count();
    }
    vector_count(byte, haystack)
}

#[inline(never)]
fn vector_count(byte: u8, haystack: &[u8]) -> usize {
    #[cfg(target_arch = "x86_64")]
    {
        if haystack.len() >= x86::AVX_LANES && x86::avx2_popcnt() {
            return unsafe { x86::count_avx2(byte, haystack) };
        }
        unsafe { x86::count_sse2(byte, haystack) }
    }
    #[cfg(target_arch = "aarch64")]
    {
        unsafe { arm::count_neon(byte, haystack) }
    }
    #[cfg(not(any(target_arch = "x86_64", target_arch = "aarch64")))]
    {
        unsafe { tally::<u64>(byte, haystack) }
    }
}

pub fn find_pair(
    haystack: &[u8],
    start: usize,
    first: Probe,
    second: Probe,
    mut stop: impl FnMut(usize) -> bool,
) -> Option<usize> {
    let reach = first.offset.max(second.offset);
    if reach >= haystack.len() || start >= haystack.len() - reach {
        return None;
    }
    let kernel = PairKernel::detect();
    let (lanes, end) = (kernel.lanes, haystack.len() - reach);
    let mut at = start;
    while at + lanes <= end {
        let (chunk, mask) = unsafe { (kernel.forward)(haystack, at, end, first, second) };
        if mask == 0 {
            at = chunk;
            break;
        }
        if let Some(pos) = kernel.check_mask::<false>(chunk, mask, &mut stop) {
            return Some(pos);
        }
        at = chunk + lanes;
    }
    if at >= end {
        return None;
    }
    if end >= lanes && end - lanes >= start {
        let last = end - lanes;
        let seen = (at - last) as u32 * kernel.lane_bits;
        let (_, mask) = unsafe { (kernel.forward)(haystack, last, end, first, second) };
        return kernel.check_mask::<false>(last, mask & (u64::MAX << seen), &mut stop);
    }
    (at..end).find(|&pos| probes_match(haystack, pos, first, second) && stop(pos))
}

pub fn rfind_pair(
    haystack: &[u8],
    end: usize,
    first: Probe,
    second: Probe,
    mut stop: impl FnMut(usize) -> bool,
) -> Option<usize> {
    assert!(
        end <= haystack.len(),
        "a reverse pair search ends inside the haystack"
    );
    let reach = first.offset.max(second.offset);
    if end <= reach {
        return None;
    }
    let kernel = PairKernel::detect();
    let (lanes, limit) = (kernel.lanes, end - reach);
    let mut at = limit;
    while at >= lanes {
        let (chunk, mask) = unsafe { (kernel.backward)(haystack, at, first, second) };
        if mask == 0 {
            at = chunk;
            break;
        }
        if let Some(pos) = kernel.check_mask::<true>(chunk, mask, &mut stop) {
            return Some(pos);
        }
        at = chunk;
    }
    if at == 0 {
        return None;
    }
    if limit >= lanes {
        let unseen = (1 << (at as u32 * kernel.lane_bits)) - 1;
        let (_, mask) = unsafe { (kernel.backward)(haystack, lanes, first, second) };
        return kernel.check_mask::<true>(0, mask & unseen, &mut stop);
    }
    (0..at)
        .rev()
        .find(|&pos| probes_match(haystack, pos, first, second) && stop(pos))
}

type Scan = unsafe fn(&[u8], usize, usize, Probe, Probe) -> (usize, u64);
type ScanBack = unsafe fn(&[u8], usize, Probe, Probe) -> (usize, u64);

#[derive(Clone, Copy)]
struct PairKernel {
    lanes: usize,
    lane_bits: u32,
    forward: Scan,
    backward: ScanBack,
}

impl PairKernel {
    #[inline(always)]
    fn detect() -> Self {
        #[cfg(target_arch = "x86_64")]
        {
            if x86::avx2() {
                return Self::of::<core::arch::x86_64::__m256i>(
                    x86::scan_avx2,
                    x86::scan_back_avx2,
                );
            }
            Self::of::<core::arch::x86_64::__m128i>(x86::scan_sse2, x86::scan_back_sse2)
        }
        #[cfg(target_arch = "aarch64")]
        {
            Self::of::<core::arch::aarch64::uint8x16_t>(arm::scan_neon, arm::scan_back_neon)
        }
        #[cfg(not(any(target_arch = "x86_64", target_arch = "aarch64")))]
        {
            Self::of::<u64>(scan::<u64>, scan_back::<u64>)
        }
    }

    #[inline(always)]
    const fn of<V: Vector>(forward: Scan, backward: ScanBack) -> Self {
        Self {
            lanes: V::LANES,
            lane_bits: V::LANE_BITS,
            forward,
            backward,
        }
    }

    #[inline(always)]
    fn check_mask<const REV: bool>(
        self,
        at: usize,
        mut mask: u64,
        stop: &mut impl FnMut(usize) -> bool,
    ) -> Option<usize> {
        let ones = u64::MAX >> (u64::BITS - self.lane_bits);
        while mask != 0 {
            let bit = if REV {
                u64::BITS - 1 - mask.leading_zeros()
            } else {
                mask.trailing_zeros()
            };
            let lane = bit / self.lane_bits;
            if stop(at + lane as usize) {
                return Some(at + lane as usize);
            }
            mask &= !(ones << (lane * self.lane_bits));
        }
        None
    }
}

trait Vector: Copy {
    const LANES: usize;
    const LANE_BITS: u32;
    const SET_BITS: u32;
    unsafe fn splat(byte: u8) -> Self;
    unsafe fn load(haystack: &[u8], at: usize) -> Self;
    unsafe fn equal(self, other: Self) -> Self;
    unsafe fn or(self, other: Self) -> Self;
    unsafe fn and(self, other: Self) -> Self;
    unsafe fn mask(self) -> u64;
}

const fn unrolled(needles: usize) -> usize {
    if needles == 1 { 4 } else { 2 }
}

#[inline(always)]
const fn lane_of<V: Vector, const REV: bool>(mask: u64) -> usize {
    let bit = if REV {
        u64::BITS - 1 - mask.leading_zeros()
    } else {
        mask.trailing_zeros()
    };
    (bit / V::LANE_BITS) as usize
}

#[inline(always)]
unsafe fn hits<V: Vector, const N: usize>(needles: &[V; N], haystack: &[u8], at: usize) -> V {
    debug_assert!(at + V::LANES <= haystack.len());
    let chunk = unsafe { V::load(haystack, at) };
    let mut hit = unsafe { chunk.equal(needles[0]) };
    for needle in &needles[1..] {
        hit = unsafe { hit.or(chunk.equal(*needle)) };
    }
    hit
}

#[inline(always)]
unsafe fn search_groups<V: Vector, const N: usize, const G: usize, const REV: bool>(
    needles: &[V; N],
    haystack: &[u8],
    at: &mut usize,
) -> Option<usize> {
    let step = V::LANES * G;
    while if REV {
        *at >= step
    } else {
        *at + step <= haystack.len()
    } {
        if REV {
            *at -= step;
        }
        let group: [V; G] =
            array::from_fn(|i| unsafe { hits(needles, haystack, *at + i * V::LANES) });
        let mut all = group[0];
        for hit in &group[1..] {
            all = unsafe { all.or(*hit) };
        }
        if unsafe { all.mask() } != 0 {
            for step_i in 0..G {
                let idx = if REV { G - 1 - step_i } else { step_i };
                let mask = unsafe { group[idx].mask() };
                if mask != 0 {
                    return Some(*at + idx * V::LANES + lane_of::<V, REV>(mask));
                }
            }
            unreachable!();
        }
        if !REV {
            *at += step;
        }
    }
    None
}

#[inline(always)]
unsafe fn search<V: Vector, const N: usize, const REV: bool>(
    bytes: [u8; N],
    haystack: &[u8],
) -> Option<usize> {
    let (lanes, len) = (V::LANES, haystack.len());
    assert!(len >= lanes, "a vector search reads at least one vector");
    let needles: [V; N] = array::from_fn(|i| unsafe { V::splat(bytes[i]) });
    let edge = if REV { len - lanes } else { 0 };
    let mask = unsafe { hits(&needles, haystack, edge).mask() };
    if mask != 0 {
        return Some(edge + lane_of::<V, REV>(mask));
    }
    let mut at = if REV {
        len - ((haystack.as_ptr() as usize + len) & (lanes - 1))
    } else {
        lanes - (haystack.as_ptr() as usize & (lanes - 1))
    };
    let found = if N == 1 {
        unsafe { search_groups::<V, N, { unrolled(1) }, REV>(&needles, haystack, &mut at) }
    } else {
        unsafe { search_groups::<V, N, { unrolled(2) }, REV>(&needles, haystack, &mut at) }
    };
    if found.is_some() {
        return found;
    }
    while if REV { at >= lanes } else { at + lanes <= len } {
        if REV {
            at -= lanes;
        }
        let mask = unsafe { hits(&needles, haystack, at).mask() };
        if mask != 0 {
            return Some(at + lane_of::<V, REV>(mask));
        }
        if !REV {
            at += lanes;
        }
    }
    if if REV { at > 0 } else { at < len } {
        let tail = if REV { 0 } else { len - lanes };
        let mask = unsafe { hits(&needles, haystack, tail).mask() };
        if mask != 0 {
            return Some(tail + lane_of::<V, REV>(mask));
        }
    }
    None
}

#[inline(always)]
unsafe fn tally<V: Vector>(byte: u8, haystack: &[u8]) -> usize {
    let lanes = V::LANES;
    let needle = [unsafe { V::splat(byte) }];
    let lanes_set = |hit: V| (unsafe { hit.mask() }.count_ones() / V::SET_BITS) as usize;
    let (mut total, mut at) = (0, 0);
    let step = lanes * unrolled(1);
    while at + step <= haystack.len() {
        for i in 0..unrolled(1) {
            total += lanes_set(unsafe { hits(&needle, haystack, at + i * lanes) });
        }
        at += step;
    }
    while at + lanes <= haystack.len() {
        total += lanes_set(unsafe { hits(&needle, haystack, at) });
        at += lanes;
    }
    total + haystack[at..].iter().filter(|&&b| b == byte).count()
}

#[inline(always)]
unsafe fn candidates<V: Vector>(haystack: &[u8], at: usize, first: Probe, second: Probe) -> u64 {
    unsafe {
        V::load(haystack, at + first.offset)
            .equal(V::splat(first.byte))
            .and(V::load(haystack, at + second.offset).equal(V::splat(second.byte)))
            .mask()
    }
}

const fn probes_match(haystack: &[u8], pos: usize, first: Probe, second: Probe) -> bool {
    haystack[pos + first.offset] == first.byte && haystack[pos + second.offset] == second.byte
}

#[inline(always)]
unsafe fn scan<V: Vector>(
    haystack: &[u8],
    mut at: usize,
    end: usize,
    first: Probe,
    second: Probe,
) -> (usize, u64) {
    while at + V::LANES <= end {
        let mask = unsafe { candidates::<V>(haystack, at, first, second) };
        if mask != 0 {
            return (at, mask);
        }
        at += V::LANES;
    }
    (at, 0)
}

#[inline(always)]
unsafe fn scan_back<V: Vector>(
    haystack: &[u8],
    mut at: usize,
    first: Probe,
    second: Probe,
) -> (usize, u64) {
    while at >= V::LANES {
        at -= V::LANES;
        let mask = unsafe { candidates::<V>(haystack, at, first, second) };
        if mask != 0 {
            return (at, mask);
        }
    }
    (at, 0)
}

#[cfg(target_arch = "x86_64")]
mod x86 {
    use core::arch::x86_64::*;

    use super::{Probe, Vector, scan, scan_back, search, tally};

    pub(super) const AVX_LANES: usize = 32;

    #[inline(always)]
    pub(super) fn avx2() -> bool {
        std::is_x86_feature_detected!("avx2")
    }

    #[inline(always)]
    pub(super) fn avx2_popcnt() -> bool {
        std::is_x86_feature_detected!("avx2") && std::is_x86_feature_detected!("popcnt")
    }

    macro_rules! impl_x86_vector {
        ($ty:ty, $lanes:expr, $set1:ident, $loadu:ident, $cmpeq:ident, $or:ident, $and:ident, $mask:ident) => {
            impl Vector for $ty {
                const LANES: usize = $lanes;
                const LANE_BITS: u32 = 1;
                const SET_BITS: u32 = 1;
                #[inline(always)]
                unsafe fn splat(byte: u8) -> Self {
                    unsafe { $set1(byte as i8) }
                }
                #[inline(always)]
                unsafe fn load(haystack: &[u8], at: usize) -> Self {
                    unsafe { $loadu(haystack.as_ptr().add(at).cast()) }
                }
                #[inline(always)]
                unsafe fn equal(self, other: Self) -> Self {
                    unsafe { $cmpeq(self, other) }
                }
                #[inline(always)]
                unsafe fn or(self, other: Self) -> Self {
                    unsafe { $or(self, other) }
                }
                #[inline(always)]
                unsafe fn and(self, other: Self) -> Self {
                    unsafe { $and(self, other) }
                }
                #[inline(always)]
                unsafe fn mask(self) -> u64 {
                    u64::from(unsafe { $mask(self) } as u32)
                }
            }
        };
    }

    impl_x86_vector!(
        __m128i,
        16,
        _mm_set1_epi8,
        _mm_loadu_si128,
        _mm_cmpeq_epi8,
        _mm_or_si128,
        _mm_and_si128,
        _mm_movemask_epi8
    );
    impl_x86_vector!(
        __m256i,
        AVX_LANES,
        _mm256_set1_epi8,
        _mm256_loadu_si256,
        _mm256_cmpeq_epi8,
        _mm256_or_si256,
        _mm256_and_si256,
        _mm256_movemask_epi8
    );

    #[target_feature(enable = "sse2")]
    #[inline(never)]
    pub(super) unsafe fn search_sse2<const N: usize, const REV: bool>(
        bytes: [u8; N],
        haystack: &[u8],
    ) -> Option<usize> {
        unsafe { search::<__m128i, N, REV>(bytes, haystack) }
    }

    #[target_feature(enable = "avx2")]
    pub(super) unsafe fn search_avx2<const N: usize, const REV: bool>(
        bytes: [u8; N],
        haystack: &[u8],
    ) -> Option<usize> {
        unsafe { search::<__m256i, N, REV>(bytes, haystack) }
    }

    #[target_feature(enable = "sse2")]
    pub(super) unsafe fn count_sse2(byte: u8, haystack: &[u8]) -> usize {
        unsafe { tally::<__m128i>(byte, haystack) }
    }

    #[target_feature(enable = "avx2,popcnt")]
    pub(super) unsafe fn count_avx2(byte: u8, haystack: &[u8]) -> usize {
        unsafe { tally::<__m256i>(byte, haystack) }
    }

    #[target_feature(enable = "sse2")]
    #[inline(never)]
    pub(super) unsafe fn scan_sse2(
        haystack: &[u8],
        at: usize,
        end: usize,
        first: Probe,
        second: Probe,
    ) -> (usize, u64) {
        unsafe { scan::<__m128i>(haystack, at, end, first, second) }
    }

    #[target_feature(enable = "sse2")]
    #[inline(never)]
    pub(super) unsafe fn scan_back_sse2(
        haystack: &[u8],
        at: usize,
        first: Probe,
        second: Probe,
    ) -> (usize, u64) {
        unsafe { scan_back::<__m128i>(haystack, at, first, second) }
    }

    #[target_feature(enable = "avx2")]
    #[inline(never)]
    pub(super) unsafe fn scan_avx2(
        haystack: &[u8],
        at: usize,
        end: usize,
        first: Probe,
        second: Probe,
    ) -> (usize, u64) {
        unsafe { scan::<__m256i>(haystack, at, end, first, second) }
    }

    #[target_feature(enable = "avx2")]
    #[inline(never)]
    pub(super) unsafe fn scan_back_avx2(
        haystack: &[u8],
        at: usize,
        first: Probe,
        second: Probe,
    ) -> (usize, u64) {
        unsafe { scan_back::<__m256i>(haystack, at, first, second) }
    }
}

#[cfg(target_arch = "aarch64")]
mod arm {
    use core::arch::aarch64::*;

    use super::{Probe, Vector, scan, scan_back, search, tally};

    impl Vector for uint8x16_t {
        const LANES: usize = 16;
        const LANE_BITS: u32 = 4;
        const SET_BITS: u32 = 4;
        #[inline(always)]
        unsafe fn splat(byte: u8) -> Self {
            unsafe { vdupq_n_u8(byte) }
        }
        #[inline(always)]
        unsafe fn load(haystack: &[u8], at: usize) -> Self {
            unsafe { vld1q_u8(haystack.as_ptr().add(at)) }
        }
        #[inline(always)]
        unsafe fn equal(self, other: Self) -> Self {
            unsafe { vceqq_u8(self, other) }
        }
        #[inline(always)]
        unsafe fn or(self, other: Self) -> Self {
            unsafe { vorrq_u8(self, other) }
        }
        #[inline(always)]
        unsafe fn and(self, other: Self) -> Self {
            unsafe { vandq_u8(self, other) }
        }
        #[inline(always)]
        unsafe fn mask(self) -> u64 {
            unsafe {
                vget_lane_u64::<0>(vreinterpret_u64_u8(vshrn_n_u16::<4>(vreinterpretq_u16_u8(
                    self,
                ))))
            }
        }
    }

    #[target_feature(enable = "neon")]
    pub(super) unsafe fn search_neon<const N: usize, const REV: bool>(
        bytes: [u8; N],
        haystack: &[u8],
    ) -> Option<usize> {
        unsafe { search::<uint8x16_t, N, REV>(bytes, haystack) }
    }

    #[target_feature(enable = "neon")]
    pub(super) unsafe fn count_neon(byte: u8, haystack: &[u8]) -> usize {
        unsafe { tally::<uint8x16_t>(byte, haystack) }
    }

    #[target_feature(enable = "neon")]
    #[inline(never)]
    pub(super) unsafe fn scan_neon(
        haystack: &[u8],
        at: usize,
        end: usize,
        first: Probe,
        second: Probe,
    ) -> (usize, u64) {
        unsafe { scan::<uint8x16_t>(haystack, at, end, first, second) }
    }

    #[target_feature(enable = "neon")]
    #[inline(never)]
    pub(super) unsafe fn scan_back_neon(
        haystack: &[u8],
        at: usize,
        first: Probe,
        second: Probe,
    ) -> (usize, u64) {
        unsafe { scan_back::<uint8x16_t>(haystack, at, first, second) }
    }
}

mod swar {
    pub(super) const LANES: usize = size_of::<u64>();
    const ONES: u64 = u64::MAX / 0xff;
    const LOW_SEVEN: u64 = ONES * 0x7f;

    #[inline(always)]
    const fn zero_bytes(word: u64) -> u64 {
        !(((word & LOW_SEVEN) + LOW_SEVEN) | word | LOW_SEVEN)
    }

    #[inline(always)]
    fn word_hits<const N: usize>(bytes: [u8; N], haystack: &[u8], at: usize) -> u64 {
        let word = u64::from_le_bytes(haystack[at..at + LANES].try_into().unwrap());
        bytes.iter().fold(0, |hits, &b| {
            hits | zero_bytes(word ^ (ONES * u64::from(b)))
        })
    }

    #[inline(always)]
    pub(super) fn short<const N: usize, const REV: bool>(
        bytes: [u8; N],
        haystack: &[u8],
    ) -> Option<usize> {
        let len = haystack.len();
        if len < LANES {
            return if REV {
                haystack.iter().rposition(|b| bytes.contains(b))
            } else {
                haystack.iter().position(|b| bytes.contains(b))
            };
        }
        let lane = |hits: u64| {
            let bit = if REV {
                u64::BITS - 1 - hits.leading_zeros()
            } else {
                hits.trailing_zeros()
            };
            (bit / u8::BITS) as usize
        };
        let (first, second) = if REV {
            (len - LANES, 0)
        } else {
            (0, len - LANES)
        };
        for start in [first, second] {
            let hits = word_hits(bytes, haystack, start);
            if hits != 0 {
                return Some(start + lane(hits));
            }
        }
        None
    }

    #[cfg(not(any(target_arch = "x86_64", target_arch = "aarch64")))]
    impl super::Vector for u64 {
        const LANES: usize = LANES;
        const LANE_BITS: u32 = u8::BITS;
        const SET_BITS: u32 = 1;
        #[inline(always)]
        unsafe fn splat(byte: u8) -> Self {
            ONES * Self::from(byte)
        }
        #[inline(always)]
        unsafe fn load(haystack: &[u8], at: usize) -> Self {
            Self::from_le_bytes(unsafe {
                haystack
                    .as_ptr()
                    .add(at)
                    .cast::<[u8; LANES]>()
                    .read_unaligned()
            })
        }
        #[inline(always)]
        unsafe fn equal(self, other: Self) -> Self {
            zero_bytes(self ^ other)
        }
        #[inline(always)]
        unsafe fn or(self, other: Self) -> Self {
            self | other
        }
        #[inline(always)]
        unsafe fn and(self, other: Self) -> Self {
            self & other
        }
        #[inline(always)]
        unsafe fn mask(self) -> u64 {
            self
        }
    }
}
