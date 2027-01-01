const BLOCK_SIDE: usize = 8;
const BLOCK_COEFFICIENTS: usize = BLOCK_SIDE * BLOCK_SIDE;
const CONVERSION_PIXELS: usize = 16;
const RGB_BYTES: usize = 3;
const ENCODE_ROW_BYTES: usize = BLOCK_SIDE * RGB_BYTES;
const PLANES: usize = 3;
const UPSAMPLE_CENTERS: usize = 16;
#[cfg(target_arch = "x86_64")]
const UPSAMPLE_OUTPUTS: usize = 2 * UPSAMPLE_CENTERS;
#[cfg(target_arch = "x86_64")]
const UPSAMPLE_WINDOW: usize = UPSAMPLE_CENTERS + 2;

#[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
mod factors {
    pub(super) const FIRST_PASS_ROUNDING: i32 = 512;
    pub(super) const SECOND_PASS_ROUNDING: i32 = 512 + 65536 + (128 << 17);
    pub(super) const FIRST_PASS_SHIFT: i32 = 10;
    pub(super) const SECOND_PASS_SHIFT: i32 = 17;
    pub(super) const EVEN_SHIFT: i32 = 12;
    pub(super) const SAMPLE_MAX: i32 = 255;
    pub(super) const FIX_0_298631336: i32 = 1223;
    pub(super) const FIX_0_390180644: i32 = 1597;
    pub(super) const FIX_0_541196100: i32 = 2217;
    pub(super) const FIX_0_765366865: i32 = 3135;
    pub(super) const FIX_0_899976223: i32 = 3685;
    pub(super) const FIX_1_175875602: i32 = 4816;
    pub(super) const FIX_1_501321110: i32 = 6149;
    pub(super) const FIX_1_847759065: i32 = 7567;
    pub(super) const FIX_1_961570560: i32 = 8034;
    pub(super) const FIX_2_053119869: i32 = 8410;
    pub(super) const FIX_2_562915447: i32 = 10497;
    pub(super) const FIX_3_072711026: i32 = 12586;
    pub(super) const Y_FACTOR: i16 = 16384;
    pub(super) const CR_FACTOR: i16 = 22970;
    pub(super) const CB_FACTOR: i16 = 29032;
    pub(super) const GREEN_CR_FACTOR: i16 = -11700;
    pub(super) const GREEN_CB_FACTOR: i16 = -5638;
    pub(super) const COLOR_PRECISION_BITS: i32 = 14;
    pub(super) const COLOR_ROUNDING: i16 = (1 << (COLOR_PRECISION_BITS - 1)) - 1;
    pub(super) const CHROMA_BIAS: i16 = 128;
    pub(super) const FORWARD_FIX_0_298631336: i32 = 2446;
    pub(super) const FORWARD_FIX_0_390180644: i32 = 3196;
    pub(super) const FORWARD_FIX_0_541196100: i32 = 4433;
    pub(super) const FORWARD_FIX_0_765366865: i32 = 6270;
    pub(super) const FORWARD_FIX_0_899976223: i32 = 7373;
    pub(super) const FORWARD_FIX_1_175875602: i32 = 9633;
    pub(super) const FORWARD_FIX_1_501321110: i32 = 12_299;
    pub(super) const FORWARD_FIX_1_847759065: i32 = 15_137;
    pub(super) const FORWARD_FIX_1_961570560: i32 = 16_069;
    pub(super) const FORWARD_FIX_2_053119869: i32 = 16_819;
    pub(super) const FORWARD_FIX_2_562915447: i32 = 20_995;
    pub(super) const FORWARD_FIX_3_072711026: i32 = 25_172;
    pub(super) const FORWARD_CONSTANT_BITS: i32 = 13;
    pub(super) const FORWARD_PASS_BITS: i32 = 2;
    pub(super) const FORWARD_DC_BIAS: i32 = 8 * 128;
    pub(super) const FORWARD_FIRST_SHIFT: i32 = FORWARD_CONSTANT_BITS - FORWARD_PASS_BITS;
    pub(super) const FORWARD_SECOND_SHIFT: i32 = FORWARD_CONSTANT_BITS + FORWARD_PASS_BITS;
    pub(super) const FORWARD_ODD_ROUNDING: i32 = 1 << (FORWARD_FIRST_SHIFT - 1);
    pub(super) const FORWARD_SECOND_ROUNDING: i32 = 1 << (FORWARD_SECOND_SHIFT - 1);
    pub(super) const FORWARD_SECOND_DC_ROUNDING: i32 = 1 << (FORWARD_PASS_BITS - 1);
    pub(super) const QUANTIZE_SHIFT: i32 = 3;
    pub(super) const QUANTIZE_HALF: f32 = 0.5;
    pub(super) const SIGN_TO_DIVISOR_SHIFT: i32 = 32 - QUANTIZE_SHIFT;
    pub(super) const LUMA_RED: i32 = 19595;
    pub(super) const LUMA_GREEN: i32 = 38469;
    pub(super) const LUMA_BLUE: i32 = 7471;
    pub(super) const LUMA_ROUNDING: i32 = (1 << 15) - 1;
    pub(super) const BLUE_RED: i32 = 11059;
    pub(super) const BLUE_GREEN: i32 = 21709;
    pub(super) const CHROMA_HALF: i32 = 32768;
    pub(super) const CHROMA_ROUNDING: i32 = (128 * (1 << 16)) + ((1 << 15) - 1);
    pub(super) const RED_GREEN: i32 = 27439;
    pub(super) const RED_BLUE: i32 = 5329;
    pub(super) const ENCODE_PRECISION_BITS: i32 = 16;
}

#[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
use factors::*;

#[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
type Rows<'a> = [&'a mut [i16; BLOCK_SIDE]; BLOCK_SIDE];
#[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
type Pixels = [[u8; CONVERSION_PIXELS * RGB_BYTES]];
#[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
type Samples = [[i16; CONVERSION_PIXELS]];

#[cfg_attr(
    not(any(target_arch = "x86_64", target_arch = "aarch64")),
    allow(clippy::missing_const_for_fn)
)]
fn vector_unit() -> bool {
    #[cfg(target_arch = "x86_64")]
    {
        std::is_x86_feature_detected!("avx2")
    }
    #[cfg(target_arch = "aarch64")]
    {
        std::arch::is_aarch64_feature_detected!("neon")
    }
    #[cfg(not(any(target_arch = "x86_64", target_arch = "aarch64")))]
    {
        false
    }
}

pub fn inverse_dct(
    coefficients: &[i32; BLOCK_COEFFICIENTS],
    output: &mut [i16],
    position: usize,
    stride: usize,
) -> bool {
    if stride < BLOCK_SIDE || !vector_unit() {
        return false;
    }
    let end = stride
        .checked_mul(BLOCK_SIDE - 1)
        .and_then(|span| span.checked_add(position))
        .and_then(|start| start.checked_add(BLOCK_SIDE));
    assert!(
        end.is_some_and(|end| end <= output.len()),
        "the block fits the output"
    );
    #[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
    {
        let mut rest = &mut output[position..];
        let rows: Rows<'_> = core::array::from_fn(|row| {
            let (head, tail) = core::mem::take(&mut rest).split_at_mut(BLOCK_SIDE);
            if row + 1 < BLOCK_SIDE {
                rest = &mut tail[stride - BLOCK_SIDE..];
            }
            head.try_into().expect("a row holds eight samples")
        });
        #[cfg(target_arch = "x86_64")]
        unsafe {
            x86::inverse_dct(coefficients, rows);
        }
        #[cfg(target_arch = "aarch64")]
        unsafe {
            arm::inverse_dct(coefficients, rows);
        }
    }
    let _ = coefficients;
    true
}

pub fn ycbcr_to_rgb(luma: &[i16], blue: &[i16], red: &[i16], target: &mut [u8]) -> usize {
    if !vector_unit() {
        return 0;
    }
    assert_eq!(blue.len(), luma.len(), "every plane holds the row");
    assert_eq!(red.len(), luma.len(), "every plane holds the row");
    assert!(
        luma.len()
            .checked_mul(RGB_BYTES)
            .is_some_and(|bytes| bytes <= target.len()),
        "the target holds the row"
    );
    let pixels = luma.len() / CONVERSION_PIXELS * CONVERSION_PIXELS;
    #[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
    {
        let l = luma[..pixels].as_chunks::<CONVERSION_PIXELS>().0;
        let b = blue[..pixels].as_chunks::<CONVERSION_PIXELS>().0;
        let r = red[..pixels].as_chunks::<CONVERSION_PIXELS>().0;
        let t = target[..pixels * RGB_BYTES]
            .as_chunks_mut::<{ CONVERSION_PIXELS * RGB_BYTES }>()
            .0;
        #[cfg(target_arch = "x86_64")]
        unsafe {
            x86::ycbcr_to_rgb(l, b, r, t);
        }
        #[cfg(target_arch = "aarch64")]
        unsafe {
            arm::ycbcr_to_rgb(l, b, r, t);
        }
    }
    pixels
}

pub fn upsample_horizontal(input: &[i16], output: &mut [i16]) -> usize {
    if !cfg!(target_arch = "x86_64") || !vector_unit() {
        return 0;
    }
    assert_eq!(
        Some(output.len()),
        input.len().checked_mul(2),
        "the output holds two samples per input sample"
    );
    let centers = input.len().saturating_sub(2) / UPSAMPLE_CENTERS * UPSAMPLE_CENTERS;
    if centers == 0 {
        return 0;
    }
    #[cfg(target_arch = "x86_64")]
    unsafe {
        x86::upsample_horizontal(&input[..centers + 2], &mut output[2..2 + 2 * centers]);
    }
    centers
}

pub fn upsample_vertical(input: &[i16], near: &[i16], far: &[i16], output: &mut [i16]) -> usize {
    if !cfg!(target_arch = "x86_64") || !vector_unit() {
        return 0;
    }
    assert_eq!(
        near.len(),
        input.len(),
        "the near row matches the input row"
    );
    assert_eq!(far.len(), input.len(), "the far row matches the input row");
    assert_eq!(
        Some(output.len()),
        input.len().checked_mul(2),
        "the output holds two rows"
    );
    let samples = input.len() / UPSAMPLE_CENTERS * UPSAMPLE_CENTERS;
    if samples == 0 {
        return 0;
    }
    #[cfg(target_arch = "x86_64")]
    {
        let (top, bottom) = output.split_at_mut(input.len());
        let i = input[..samples].as_chunks::<UPSAMPLE_CENTERS>().0;
        unsafe {
            x86::upsample_vertical(
                i,
                near[..samples].as_chunks::<UPSAMPLE_CENTERS>().0,
                top[..samples].as_chunks_mut::<UPSAMPLE_CENTERS>().0,
            );
            x86::upsample_vertical(
                i,
                far[..samples].as_chunks::<UPSAMPLE_CENTERS>().0,
                bottom[..samples].as_chunks_mut::<UPSAMPLE_CENTERS>().0,
            );
        }
    }
    samples
}

pub fn forward_dct_quantize(
    samples: &[u8; BLOCK_COEFFICIENTS],
    table: &[u8; BLOCK_COEFFICIENTS],
    output: &mut [i32; BLOCK_COEFFICIENTS],
) -> bool {
    if !vector_unit() {
        return false;
    }
    assert!(
        table.iter().all(|&factor| factor > 0),
        "quantization factors are at least one"
    );
    #[cfg(target_arch = "x86_64")]
    unsafe {
        x86::forward_dct_quantize(samples, table, output);
    }
    #[cfg(target_arch = "aarch64")]
    unsafe {
        arm::forward_dct_quantize(samples, table, output);
    }
    let _ = (samples, output);
    true
}

pub fn rgb_to_ycbcr(
    rows: &[[u8; ENCODE_ROW_BYTES]; BLOCK_SIDE],
    planes: &mut [[u8; BLOCK_COEFFICIENTS]; PLANES],
) -> bool {
    if !vector_unit() {
        return false;
    }
    #[cfg(target_arch = "x86_64")]
    unsafe {
        x86::rgb_to_ycbcr(rows, planes);
    }
    #[cfg(target_arch = "aarch64")]
    unsafe {
        arm::rgb_to_ycbcr(rows, planes);
    }
    let _ = (rows, planes);
    true
}

#[cfg(target_arch = "x86_64")]
mod x86 {
    use super::*;
    use core::arch::x86_64::*;

    #[target_feature(enable = "avx2")]
    pub(super) fn upsample_vertical(
        input: &[[i16; UPSAMPLE_CENTERS]],
        neighbour: &[[i16; UPSAMPLE_CENTERS]],
        output: &mut [[i16; UPSAMPLE_CENTERS]],
    ) {
        let three = _mm256_set1_epi16(3);
        let two = _mm256_set1_epi16(2);
        for ((input, neighbour), output) in input.iter().zip(neighbour).zip(output) {
            let sample = unsafe { _mm256_loadu_si256(input.as_ptr().cast()) };
            let other = unsafe { _mm256_loadu_si256(neighbour.as_ptr().cast()) };
            let sum = _mm256_add_epi16(
                _mm256_add_epi16(_mm256_mullo_epi16(sample, three), two),
                other,
            );
            unsafe { _mm256_storeu_si256(output.as_mut_ptr().cast(), _mm256_srai_epi16::<2>(sum)) };
        }
    }

    #[target_feature(enable = "avx2")]
    pub(super) fn upsample_horizontal(input: &[i16], output: &mut [i16]) {
        let three = _mm256_set1_epi16(3);
        let two = _mm256_set1_epi16(2);
        for (index, target) in output
            .as_chunks_mut::<UPSAMPLE_OUTPUTS>()
            .0
            .iter_mut()
            .enumerate()
        {
            let window: &[i16; UPSAMPLE_WINDOW] = input
                [index * UPSAMPLE_CENTERS..index * UPSAMPLE_CENTERS + UPSAMPLE_WINDOW]
                .try_into()
                .expect("the window holds the centers and both neighbours");
            let load = |at: usize| unsafe { _mm256_loadu_si256(window[at..].as_ptr().cast()) };
            let base = _mm256_add_epi16(_mm256_mullo_epi16(load(1), three), two);
            let even = _mm256_srai_epi16::<2>(_mm256_add_epi16(base, load(0)));
            let odd = _mm256_srai_epi16::<2>(_mm256_add_epi16(base, load(2)));
            let low = _mm256_unpacklo_epi16(even, odd);
            let high = _mm256_unpackhi_epi16(even, odd);
            let out = target.as_chunks_mut::<UPSAMPLE_CENTERS>().0;
            unsafe {
                _mm256_storeu_si256(
                    out[0].as_mut_ptr().cast(),
                    _mm256_permute2x128_si256::<0x20>(low, high),
                );
                _mm256_storeu_si256(
                    out[1].as_mut_ptr().cast(),
                    _mm256_permute2x128_si256::<0x31>(low, high),
                );
            }
        }
    }

    #[target_feature(enable = "avx2")]
    fn times(value: __m256i, factor: i32) -> __m256i {
        _mm256_mullo_epi32(value, _mm256_set1_epi32(factor))
    }

    #[target_feature(enable = "avx2")]
    fn butterfly<const SHIFT: i32>(input: [__m256i; 8], rounding: __m256i) -> [__m256i; 8] {
        let add = |a, b| _mm256_add_epi32(a, b);
        let sub = |a, b| _mm256_sub_epi32(a, b);
        let p1 = times(add(input[2], input[6]), FIX_0_541196100);
        let t2 = add(p1, times(input[6], -FIX_1_847759065));
        let t3 = add(p1, times(input[2], FIX_0_765366865));
        let t0 = _mm256_slli_epi32::<EVEN_SHIFT>(add(input[0], input[4]));
        let t1 = _mm256_slli_epi32::<EVEN_SHIFT>(sub(input[0], input[4]));
        let (x0, x3) = (add(add(t0, t3), rounding), add(sub(t0, t3), rounding));
        let (x1, x2) = (add(add(t1, t2), rounding), add(sub(t1, t2), rounding));
        let (p3, p4) = (add(input[7], input[3]), add(input[5], input[1]));
        let p5 = times(add(p3, p4), FIX_1_175875602);
        let p1 = add(p5, times(add(input[7], input[1]), -FIX_0_899976223));
        let p2 = add(p5, times(add(input[5], input[3]), -FIX_2_562915447));
        let (p3, p4) = (times(p3, -FIX_1_961570560), times(p4, -FIX_0_390180644));
        let t0 = add(times(input[7], FIX_0_298631336), add(p1, p3));
        let t1 = add(times(input[5], FIX_2_053119869), add(p2, p4));
        let t2 = add(times(input[3], FIX_3_072711026), add(p2, p3));
        let t3 = add(times(input[1], FIX_1_501321110), add(p1, p4));
        [
            add(x0, t3),
            add(x1, t2),
            add(x2, t1),
            add(x3, t0),
            sub(x3, t0),
            sub(x2, t1),
            sub(x1, t2),
            sub(x0, t3),
        ]
        .map(|v| _mm256_srai_epi32::<SHIFT>(v))
    }

    #[target_feature(enable = "avx2")]
    fn transpose(r: [__m256i; 8]) -> [__m256i; 8] {
        let mut t = r;
        for i in 0..4 {
            t[2 * i] = _mm256_unpacklo_epi32(r[2 * i], r[2 * i + 1]);
            t[2 * i + 1] = _mm256_unpackhi_epi32(r[2 * i], r[2 * i + 1]);
        }
        let mut u = t;
        for g in 0..2 {
            let b = 4 * g;
            u[b] = _mm256_unpacklo_epi64(t[b], t[b + 2]);
            u[b + 1] = _mm256_unpackhi_epi64(t[b], t[b + 2]);
            u[b + 2] = _mm256_unpacklo_epi64(t[b + 1], t[b + 3]);
            u[b + 3] = _mm256_unpackhi_epi64(t[b + 1], t[b + 3]);
        }
        let mut out = u;
        for i in 0..4 {
            out[i] = _mm256_permute2x128_si256::<0x20>(u[i], u[i + 4]);
            out[i + 4] = _mm256_permute2x128_si256::<0x31>(u[i], u[i + 4]);
        }
        out
    }

    #[target_feature(enable = "avx2")]
    pub(super) fn inverse_dct(coefficients: &[i32; BLOCK_COEFFICIENTS], rows: Rows<'_>) {
        let lines = coefficients.as_chunks::<BLOCK_SIDE>().0;
        let input: [__m256i; BLOCK_SIDE] =
            core::array::from_fn(|i| unsafe { _mm256_loadu_si256(lines[i].as_ptr().cast()) });
        let lower = _mm256_or_si256(
            _mm256_or_si256(input[4], input[5]),
            _mm256_or_si256(input[6], input[7]),
        );
        let upper = _mm256_or_si256(
            _mm256_or_si256(input[0], input[1]),
            _mm256_or_si256(input[2], input[3]),
        );
        let lower_zero = _mm256_testz_si256(lower, lower) == 1;
        let right_zero = _mm256_testz_si256(
            _mm256_or_si256(upper, lower),
            _mm256_setr_epi32(0, 0, 0, 0, -1, -1, -1, -1),
        ) == 1;
        match (lower_zero, right_zero) {
            (false, false) => transform::<false, false>(input, rows),
            (true, false) => transform::<true, false>(input, rows),
            (false, true) => transform::<false, true>(input, rows),
            (true, true) => transform::<true, true>(input, rows),
        }
    }

    #[target_feature(enable = "avx2")]
    fn transform<const LOWER_ZERO: bool, const RIGHT_ZERO: bool>(
        mut input: [__m256i; BLOCK_SIDE],
        rows: Rows<'_>,
    ) {
        let zero = _mm256_setzero_si256();
        if LOWER_ZERO {
            input[4..].fill(zero);
        }
        let mut columns = transpose(butterfly::<FIRST_PASS_SHIFT>(
            input,
            _mm256_set1_epi32(FIRST_PASS_ROUNDING),
        ));
        if RIGHT_ZERO {
            columns[4..].fill(zero);
        }
        let samples = transpose(butterfly::<SECOND_PASS_SHIFT>(
            columns,
            _mm256_set1_epi32(SECOND_PASS_ROUNDING),
        ));
        let maximum = _mm256_set1_epi16(SAMPLE_MAX as i16);
        let [r0, r1, r2, r3, r4, r5, r6, r7] = rows;
        for (pair, (top, bottom)) in [(r0, r1), (r2, r3), (r4, r5), (r6, r7)]
            .into_iter()
            .enumerate()
        {
            let packed = _mm256_permute4x64_epi64::<0xD8>(_mm256_packs_epi32(
                samples[2 * pair],
                samples[2 * pair + 1],
            ));
            let clamped = _mm256_max_epi16(_mm256_min_epi16(packed, maximum), zero);
            unsafe {
                _mm_storeu_si128(top.as_mut_ptr().cast(), _mm256_castsi256_si128(clamped));
                _mm_storeu_si128(
                    bottom.as_mut_ptr().cast(),
                    _mm256_extracti128_si256::<1>(clamped),
                );
            }
        }
    }

    const SHUFFLE_ZERO: u8 = 0x80;

    const fn interleave_mask(chunk: usize, channel: usize) -> [i64; 2] {
        let mut halves = [0_i64; 2];
        let mut index = 0;
        while index < CONVERSION_PIXELS {
            let pos = chunk * CONVERSION_PIXELS + index;
            let byte = if pos % RGB_BYTES == channel {
                (pos / RGB_BYTES) as u8
            } else {
                SHUFFLE_ZERO
            };
            halves[index / 8] |= (byte as i64) << (8 * (index % 8));
            index += 1;
        }
        halves
    }

    const INTERLEAVE_MASKS: [[[i64; 2]; RGB_BYTES]; RGB_BYTES] = [
        [
            interleave_mask(0, 0),
            interleave_mask(0, 1),
            interleave_mask(0, 2),
        ],
        [
            interleave_mask(1, 0),
            interleave_mask(1, 1),
            interleave_mask(1, 2),
        ],
        [
            interleave_mask(2, 0),
            interleave_mask(2, 1),
            interleave_mask(2, 2),
        ],
    ];

    #[target_feature(enable = "avx2")]
    fn pair(low: i16, high: i16) -> __m256i {
        _mm256_set1_epi32(i32::from(low as u16) | (i32::from(high) << 16))
    }

    #[target_feature(enable = "avx2")]
    fn channel(base: [__m256i; 2], chroma: [__m256i; 2], weights: __m256i) -> __m128i {
        let low = _mm256_srai_epi32::<COLOR_PRECISION_BITS>(_mm256_add_epi32(
            base[0],
            _mm256_madd_epi16(chroma[0], weights),
        ));
        let high = _mm256_srai_epi32::<COLOR_PRECISION_BITS>(_mm256_add_epi32(
            base[1],
            _mm256_madd_epi16(chroma[1], weights),
        ));
        let words = _mm256_packs_epi32(low, high);
        _mm_packus_epi16(
            _mm256_castsi256_si128(words),
            _mm256_extracti128_si256::<1>(words),
        )
    }

    #[target_feature(enable = "avx2")]
    pub(super) fn ycbcr_to_rgb(luma: &Samples, blue: &Samples, red: &Samples, target: &mut Pixels) {
        let bias = _mm256_set1_epi16(CHROMA_BIAS);
        let ones = _mm256_set1_epi16(1);
        let base_weights = pair(Y_FACTOR, COLOR_ROUNDING);
        for (((luma, blue), red), target) in luma.iter().zip(blue).zip(red).zip(target) {
            let y = unsafe { _mm256_loadu_si256(luma.as_ptr().cast()) };
            let cb = _mm256_sub_epi16(unsafe { _mm256_loadu_si256(blue.as_ptr().cast()) }, bias);
            let cr = _mm256_sub_epi16(unsafe { _mm256_loadu_si256(red.as_ptr().cast()) }, bias);
            let base = [
                _mm256_madd_epi16(_mm256_unpacklo_epi16(y, ones), base_weights),
                _mm256_madd_epi16(_mm256_unpackhi_epi16(y, ones), base_weights),
            ];
            let chroma = [_mm256_unpacklo_epi16(cr, cb), _mm256_unpackhi_epi16(cr, cb)];
            let channels = [
                channel(base, chroma, pair(CR_FACTOR, 0)),
                channel(base, chroma, pair(GREEN_CR_FACTOR, GREEN_CB_FACTOR)),
                channel(base, chroma, pair(0, CB_FACTOR)),
            ];
            for (output, masks) in target
                .as_chunks_mut::<CONVERSION_PIXELS>()
                .0
                .iter_mut()
                .zip(INTERLEAVE_MASKS)
            {
                let mut bytes = _mm_setzero_si128();
                for (ch, mask) in channels.iter().zip(masks) {
                    bytes = _mm_or_si128(
                        bytes,
                        _mm_shuffle_epi8(*ch, _mm_set_epi64x(mask[1], mask[0])),
                    );
                }
                unsafe { _mm_storeu_si128(output.as_mut_ptr().cast(), bytes) };
            }
        }
    }

    #[target_feature(enable = "avx2")]
    fn forward_pass<const FIRST: bool, const SHIFT: i32>(input: [__m256i; 8]) -> [__m256i; 8] {
        let add = |a, b| _mm256_add_epi32(a, b);
        let sub = |a, b| _mm256_sub_epi32(a, b);
        let (t0, t1, t2, t3) = (
            add(input[0], input[7]),
            add(input[1], input[6]),
            add(input[2], input[5]),
            add(input[3], input[4]),
        );
        let (t10, t12, t11, t13) = (add(t0, t3), sub(t0, t3), add(t1, t2), sub(t1, t2));
        let (d0, d1, d2, d3) = (
            sub(input[0], input[7]),
            sub(input[1], input[6]),
            sub(input[2], input[5]),
            sub(input[3], input[4]),
        );
        let (od12, od13) = (add(d0, d2), add(d1, d3));
        let z1 = add(
            times(add(od12, od13), FORWARD_FIX_1_175875602),
            _mm256_set1_epi32(FORWARD_ODD_ROUNDING),
        );
        let (od12, od13) = (
            add(times(od12, -FORWARD_FIX_0_390180644), z1),
            add(times(od13, -FORWARD_FIX_1_961570560), z1),
        );
        let z03 = times(add(d0, d3), -FORWARD_FIX_0_899976223);
        let z12 = times(add(d1, d2), -FORWARD_FIX_2_562915447);
        let odd = [
            add(add(times(d0, FORWARD_FIX_1_501321110), z03), od12),
            add(add(times(d1, FORWARD_FIX_3_072711026), z12), od13),
            add(add(times(d2, FORWARD_FIX_2_053119869), z12), od12),
            add(add(times(d3, FORWARD_FIX_0_298631336), z03), od13),
        ];
        let even_round = if FIRST {
            FORWARD_ODD_ROUNDING
        } else {
            FORWARD_SECOND_ROUNDING
        };
        let z1 = add(
            times(add(t12, t13), FORWARD_FIX_0_541196100),
            _mm256_set1_epi32(even_round),
        );
        let (out0, out4) = if FIRST {
            (
                _mm256_slli_epi32::<FORWARD_PASS_BITS>(sub(
                    add(t10, t11),
                    _mm256_set1_epi32(FORWARD_DC_BIAS),
                )),
                _mm256_slli_epi32::<FORWARD_PASS_BITS>(sub(t10, t11)),
            )
        } else {
            let t10 = add(t10, _mm256_set1_epi32(FORWARD_SECOND_DC_ROUNDING));
            (
                _mm256_srai_epi32::<FORWARD_PASS_BITS>(add(t10, t11)),
                _mm256_srai_epi32::<FORWARD_PASS_BITS>(sub(t10, t11)),
            )
        };
        [
            out0,
            _mm256_srai_epi32::<SHIFT>(odd[0]),
            _mm256_srai_epi32::<SHIFT>(add(z1, times(t12, FORWARD_FIX_0_765366865))),
            _mm256_srai_epi32::<SHIFT>(odd[1]),
            out4,
            _mm256_srai_epi32::<SHIFT>(odd[2]),
            _mm256_srai_epi32::<SHIFT>(sub(z1, times(t13, FORWARD_FIX_1_847759065))),
            _mm256_srai_epi32::<SHIFT>(odd[3]),
        ]
    }

    #[target_feature(enable = "avx2")]
    fn widen(bytes: &[u8; BLOCK_SIDE]) -> __m256i {
        _mm256_cvtepu8_epi32(_mm_set_epi64x(0, i64::from_le_bytes(*bytes)))
    }

    #[target_feature(enable = "avx2")]
    pub(super) fn forward_dct_quantize(
        samples: &[u8; BLOCK_COEFFICIENTS],
        table: &[u8; BLOCK_COEFFICIENTS],
        output: &mut [i32; BLOCK_COEFFICIENTS],
    ) {
        let lines = samples.as_chunks::<BLOCK_SIDE>().0;
        let rows: [__m256i; BLOCK_SIDE] = core::array::from_fn(|i| widen(&lines[i]));
        let first = forward_pass::<true, FORWARD_FIRST_SHIFT>(transpose(rows));
        let second = forward_pass::<false, FORWARD_SECOND_SHIFT>(transpose(first));
        let half = _mm256_set1_ps(QUANTIZE_HALF);
        let neg_half = _mm256_set1_ps(-QUANTIZE_HALF);
        for ((coefficients, factors), target) in second
            .into_iter()
            .zip(table.as_chunks::<BLOCK_SIDE>().0)
            .zip(output.as_chunks_mut::<BLOCK_SIDE>().0)
        {
            let sign =
                _mm256_srli_epi32::<SIGN_TO_DIVISOR_SHIFT>(_mm256_srai_epi32::<31>(coefficients));
            let divided = _mm256_srai_epi32::<QUANTIZE_SHIFT>(_mm256_add_epi32(coefficients, sign));
            let value = _mm256_div_ps(
                _mm256_cvtepi32_ps(divided),
                _mm256_cvtepi32_ps(widen(factors)),
            );
            let whole = _mm256_cvttps_epi32(value);
            let fraction = _mm256_sub_ps(value, _mm256_cvtepi32_ps(whole));
            let up = _mm256_castps_si256(_mm256_cmp_ps::<_CMP_GE_OQ>(fraction, half));
            let down = _mm256_castps_si256(_mm256_cmp_ps::<_CMP_LE_OQ>(fraction, neg_half));
            unsafe {
                _mm256_storeu_si256(
                    target.as_mut_ptr().cast(),
                    _mm256_add_epi32(_mm256_sub_epi32(whole, up), down),
                )
            };
        }
    }

    const fn deinterleave_mask(channel: usize, from_high: bool) -> i64 {
        let mut mask = 0_i64;
        let mut index = 0;
        while index < BLOCK_SIDE {
            let pos = index * RGB_BYTES + channel;
            let byte = if from_high && pos >= CONVERSION_PIXELS {
                (pos - CONVERSION_PIXELS) as u8
            } else if !from_high && pos < CONVERSION_PIXELS {
                pos as u8
            } else {
                SHUFFLE_ZERO
            };
            mask |= (byte as i64) << (8 * index);
            index += 1;
        }
        mask
    }

    const DEINTERLEAVE_MASKS: [[i64; 2]; RGB_BYTES] = [
        [deinterleave_mask(0, false), deinterleave_mask(0, true)],
        [deinterleave_mask(1, false), deinterleave_mask(1, true)],
        [deinterleave_mask(2, false), deinterleave_mask(2, true)],
    ];

    #[target_feature(enable = "avx2")]
    fn weighted(
        channels: [__m256i; RGB_BYTES],
        weights: [i32; RGB_BYTES],
        rounding: i32,
    ) -> __m256i {
        let sum = _mm256_add_epi32(
            _mm256_add_epi32(
                times(channels[0], weights[0]),
                times(channels[1], weights[1]),
            ),
            _mm256_add_epi32(times(channels[2], weights[2]), _mm256_set1_epi32(rounding)),
        );
        _mm256_srai_epi32::<ENCODE_PRECISION_BITS>(sum)
    }

    #[target_feature(enable = "avx2")]
    pub(super) fn rgb_to_ycbcr(
        rows: &[[u8; ENCODE_ROW_BYTES]; BLOCK_SIDE],
        planes: &mut [[u8; BLOCK_COEFFICIENTS]; PLANES],
    ) {
        let order = _mm256_setr_epi32(0, 4, 1, 5, 2, 6, 3, 7);
        for (row, pixels) in rows.iter().enumerate() {
            let (head, tail) = pixels.split_at(CONVERSION_PIXELS);
            let low = unsafe { _mm_loadu_si128(head.as_ptr().cast()) };
            let high = _mm_set_epi64x(0, i64::from_le_bytes(tail.try_into().expect("eight bytes")));
            let channels = DEINTERLEAVE_MASKS.map(|masks| {
                let bytes = _mm_or_si128(
                    _mm_shuffle_epi8(low, _mm_set_epi64x(0, masks[0])),
                    _mm_shuffle_epi8(high, _mm_set_epi64x(0, masks[1])),
                );
                _mm256_cvtepu8_epi32(bytes)
            });
            let luma = weighted(channels, [LUMA_RED, LUMA_GREEN, LUMA_BLUE], LUMA_ROUNDING);
            let blue = weighted(
                channels,
                [-BLUE_RED, -BLUE_GREEN, CHROMA_HALF],
                CHROMA_ROUNDING,
            );
            let red = weighted(
                channels,
                [CHROMA_HALF, -RED_GREEN, -RED_BLUE],
                CHROMA_ROUNDING,
            );
            let words = _mm256_packus_epi16(
                _mm256_packus_epi32(luma, blue),
                _mm256_packus_epi32(red, _mm256_setzero_si256()),
            );
            let bytes = _mm256_permutevar8x32_epi32(words, order);
            let lanes = [
                _mm256_extract_epi64::<0>(bytes),
                _mm256_extract_epi64::<1>(bytes),
                _mm256_extract_epi64::<2>(bytes),
            ];
            for (plane, lane) in planes.iter_mut().zip(lanes) {
                plane[row * BLOCK_SIDE..(row + 1) * BLOCK_SIDE]
                    .copy_from_slice(&lane.to_le_bytes());
            }
        }
    }
}

#[cfg(target_arch = "aarch64")]
mod arm {
    use super::*;
    use core::arch::aarch64::*;

    #[target_feature(enable = "neon")]
    fn butterfly<const SHIFT: i32>(input: [int32x4_t; 8], rounding: int32x4_t) -> [int32x4_t; 8] {
        let p1 = vmulq_n_s32(vaddq_s32(input[2], input[6]), FIX_0_541196100);
        let t2 = vaddq_s32(p1, vmulq_n_s32(input[6], -FIX_1_847759065));
        let t3 = vaddq_s32(p1, vmulq_n_s32(input[2], FIX_0_765366865));
        let t0 = vshlq_n_s32::<EVEN_SHIFT>(vaddq_s32(input[0], input[4]));
        let t1 = vshlq_n_s32::<EVEN_SHIFT>(vsubq_s32(input[0], input[4]));
        let (x0, x3) = (
            vaddq_s32(vaddq_s32(t0, t3), rounding),
            vaddq_s32(vsubq_s32(t0, t3), rounding),
        );
        let (x1, x2) = (
            vaddq_s32(vaddq_s32(t1, t2), rounding),
            vaddq_s32(vsubq_s32(t1, t2), rounding),
        );
        let (p3, p4) = (vaddq_s32(input[7], input[3]), vaddq_s32(input[5], input[1]));
        let p5 = vmulq_n_s32(vaddq_s32(p3, p4), FIX_1_175875602);
        let p1 = vaddq_s32(
            p5,
            vmulq_n_s32(vaddq_s32(input[7], input[1]), -FIX_0_899976223),
        );
        let p2 = vaddq_s32(
            p5,
            vmulq_n_s32(vaddq_s32(input[5], input[3]), -FIX_2_562915447),
        );
        let (p3, p4) = (
            vmulq_n_s32(p3, -FIX_1_961570560),
            vmulq_n_s32(p4, -FIX_0_390180644),
        );
        let t0 = vaddq_s32(vmulq_n_s32(input[7], FIX_0_298631336), vaddq_s32(p1, p3));
        let t1 = vaddq_s32(vmulq_n_s32(input[5], FIX_2_053119869), vaddq_s32(p2, p4));
        let t2 = vaddq_s32(vmulq_n_s32(input[3], FIX_3_072711026), vaddq_s32(p2, p3));
        let t3 = vaddq_s32(vmulq_n_s32(input[1], FIX_1_501321110), vaddq_s32(p1, p4));
        [
            vaddq_s32(x0, t3),
            vaddq_s32(x1, t2),
            vaddq_s32(x2, t1),
            vaddq_s32(x3, t0),
            vsubq_s32(x3, t0),
            vsubq_s32(x2, t1),
            vsubq_s32(x1, t2),
            vsubq_s32(x0, t3),
        ]
        .map(|v| vshrq_n_s32::<SHIFT>(v))
    }

    #[target_feature(enable = "neon")]
    fn transpose_quarter(rows: [int32x4_t; 4]) -> [int32x4_t; 4] {
        let et = vreinterpretq_s64_s32(vtrn1q_s32(rows[0], rows[1]));
        let eb = vreinterpretq_s64_s32(vtrn1q_s32(rows[2], rows[3]));
        let ot = vreinterpretq_s64_s32(vtrn2q_s32(rows[0], rows[1]));
        let ob = vreinterpretq_s64_s32(vtrn2q_s32(rows[2], rows[3]));
        [
            vreinterpretq_s32_s64(vzip1q_s64(et, eb)),
            vreinterpretq_s32_s64(vzip1q_s64(ot, ob)),
            vreinterpretq_s32_s64(vzip2q_s64(et, eb)),
            vreinterpretq_s32_s64(vzip2q_s64(ot, ob)),
        ]
    }

    #[target_feature(enable = "neon")]
    fn transpose(low: [int32x4_t; 8], high: [int32x4_t; 8]) -> ([int32x4_t; 8], [int32x4_t; 8]) {
        let tl = transpose_quarter([low[0], low[1], low[2], low[3]]);
        let bl = transpose_quarter([low[4], low[5], low[6], low[7]]);
        let tr = transpose_quarter([high[0], high[1], high[2], high[3]]);
        let br = transpose_quarter([high[4], high[5], high[6], high[7]]);
        (
            [tl[0], tl[1], tl[2], tl[3], tr[0], tr[1], tr[2], tr[3]],
            [bl[0], bl[1], bl[2], bl[3], br[0], br[1], br[2], br[3]],
        )
    }

    #[target_feature(enable = "neon")]
    fn is_zero(values: &[int32x4_t]) -> bool {
        let combined = values
            .iter()
            .copied()
            .fold(vdupq_n_s32(0), |a, b| vorrq_s32(a, b));
        vmaxvq_u32(vreinterpretq_u32_s32(combined)) == 0
    }

    #[target_feature(enable = "neon")]
    pub(super) fn inverse_dct(coefficients: &[i32; BLOCK_COEFFICIENTS], rows: Rows<'_>) {
        let lines = coefficients.as_chunks::<4>().0;
        let low: [int32x4_t; BLOCK_SIDE] =
            core::array::from_fn(|r| unsafe { vld1q_s32(lines[2 * r].as_ptr()) });
        let high: [int32x4_t; BLOCK_SIDE] =
            core::array::from_fn(|r| unsafe { vld1q_s32(lines[2 * r + 1].as_ptr()) });
        match (is_zero(&low[4..]) && is_zero(&high[4..]), is_zero(&high)) {
            (false, false) => transform::<false, false>(low, high, rows),
            (true, false) => transform::<true, false>(low, high, rows),
            (false, true) => transform::<false, true>(low, high, rows),
            (true, true) => transform::<true, true>(low, high, rows),
        }
    }

    #[target_feature(enable = "neon")]
    fn transform<const LOWER_ZERO: bool, const RIGHT_ZERO: bool>(
        mut low: [int32x4_t; BLOCK_SIDE],
        mut high: [int32x4_t; BLOCK_SIDE],
        rows: Rows<'_>,
    ) {
        let zero = vdupq_n_s32(0);
        if LOWER_ZERO {
            low[4..].fill(zero);
            high[4..].fill(zero);
        }
        let first = vdupq_n_s32(FIRST_PASS_ROUNDING);
        let low = butterfly::<FIRST_PASS_SHIFT>(low, first);
        let high = if RIGHT_ZERO {
            [zero; BLOCK_SIDE]
        } else {
            butterfly::<FIRST_PASS_SHIFT>(high, first)
        };
        let (low, high) = transpose(low, high);
        let second = vdupq_n_s32(SECOND_PASS_ROUNDING);
        let (low, high) = transpose(
            butterfly::<SECOND_PASS_SHIFT>(low, second),
            butterfly::<SECOND_PASS_SHIFT>(high, second),
        );
        let maximum = vdupq_n_u16(SAMPLE_MAX as u16);
        for (row, target) in rows.into_iter().enumerate() {
            let samples = vminq_u16(
                vcombine_u16(vqmovun_s32(low[row]), vqmovun_s32(high[row])),
                maximum,
            );
            unsafe { vst1q_s16(target.as_mut_ptr(), vreinterpretq_s16_u16(samples)) };
        }
    }

    #[target_feature(enable = "neon")]
    fn narrow(low: int32x4_t, high: int32x4_t) -> uint8x8_t {
        vqmovun_s16(vcombine_s16(
            vqshrn_n_s32::<COLOR_PRECISION_BITS>(low),
            vqshrn_n_s32::<COLOR_PRECISION_BITS>(high),
        ))
    }

    #[target_feature(enable = "neon")]
    fn convert(luma: &[i16; 8], blue: &[i16; 8], red: &[i16; 8]) -> [uint8x8_t; RGB_BYTES] {
        let bias = vdupq_n_s16(CHROMA_BIAS);
        let rounding = vdupq_n_s32(i32::from(COLOR_ROUNDING));
        let y = unsafe { vld1q_s16(luma.as_ptr()) };
        let cb: int16x8_t = vsubq_s16(unsafe { vld1q_s16(blue.as_ptr()) }, bias);
        let cr: int16x8_t = vsubq_s16(unsafe { vld1q_s16(red.as_ptr()) }, bias);
        let bl = vmlal_n_s16(rounding, vget_low_s16(y), Y_FACTOR);
        let bh = vmlal_high_n_s16(rounding, y, Y_FACTOR);
        [
            narrow(
                vmlal_n_s16(bl, vget_low_s16(cr), CR_FACTOR),
                vmlal_high_n_s16(bh, cr, CR_FACTOR),
            ),
            narrow(
                vmlal_n_s16(
                    vmlal_n_s16(bl, vget_low_s16(cr), GREEN_CR_FACTOR),
                    vget_low_s16(cb),
                    GREEN_CB_FACTOR,
                ),
                vmlal_high_n_s16(
                    vmlal_high_n_s16(bh, cr, GREEN_CR_FACTOR),
                    cb,
                    GREEN_CB_FACTOR,
                ),
            ),
            narrow(
                vmlal_n_s16(bl, vget_low_s16(cb), CB_FACTOR),
                vmlal_high_n_s16(bh, cb, CB_FACTOR),
            ),
        ]
    }

    #[target_feature(enable = "neon")]
    pub(super) fn ycbcr_to_rgb(luma: &Samples, blue: &Samples, red: &Samples, target: &mut Pixels) {
        for (((luma, blue), red), target) in luma.iter().zip(blue).zip(red).zip(target) {
            let ([ll, lh], []) = luma.as_chunks::<8>() else {
                unreachable!()
            };
            let ([bl, bh], []) = blue.as_chunks::<8>() else {
                unreachable!()
            };
            let ([rl, rh], []) = red.as_chunks::<8>() else {
                unreachable!()
            };
            let low = convert(ll, bl, rl);
            let high = convert(lh, bh, rh);
            let pixels = uint8x16x3_t(
                vcombine_u8(low[0], high[0]),
                vcombine_u8(low[1], high[1]),
                vcombine_u8(low[2], high[2]),
            );
            unsafe { vst3q_u8(target.as_mut_ptr(), pixels) };
        }
    }

    #[target_feature(enable = "neon")]
    fn forward_pass<const FIRST: bool, const SHIFT: i32>(input: [int32x4_t; 8]) -> [int32x4_t; 8] {
        let (t0, t1, t2, t3) = (
            vaddq_s32(input[0], input[7]),
            vaddq_s32(input[1], input[6]),
            vaddq_s32(input[2], input[5]),
            vaddq_s32(input[3], input[4]),
        );
        let (t10, t12, t11, t13) = (
            vaddq_s32(t0, t3),
            vsubq_s32(t0, t3),
            vaddq_s32(t1, t2),
            vsubq_s32(t1, t2),
        );
        let (d0, d1, d2, d3) = (
            vsubq_s32(input[0], input[7]),
            vsubq_s32(input[1], input[6]),
            vsubq_s32(input[2], input[5]),
            vsubq_s32(input[3], input[4]),
        );
        let (od12, od13) = (vaddq_s32(d0, d2), vaddq_s32(d1, d3));
        let z1 = vmlaq_n_s32(
            vdupq_n_s32(FORWARD_ODD_ROUNDING),
            vaddq_s32(od12, od13),
            FORWARD_FIX_1_175875602,
        );
        let (od12, od13) = (
            vmlaq_n_s32(z1, od12, -FORWARD_FIX_0_390180644),
            vmlaq_n_s32(z1, od13, -FORWARD_FIX_1_961570560),
        );
        let z03 = vmulq_n_s32(vaddq_s32(d0, d3), -FORWARD_FIX_0_899976223);
        let z12 = vmulq_n_s32(vaddq_s32(d1, d2), -FORWARD_FIX_2_562915447);
        let odd = [
            vaddq_s32(vmlaq_n_s32(z03, d0, FORWARD_FIX_1_501321110), od12),
            vaddq_s32(vmlaq_n_s32(z12, d1, FORWARD_FIX_3_072711026), od13),
            vaddq_s32(vmlaq_n_s32(z12, d2, FORWARD_FIX_2_053119869), od12),
            vaddq_s32(vmlaq_n_s32(z03, d3, FORWARD_FIX_0_298631336), od13),
        ];
        let even_round = if FIRST {
            FORWARD_ODD_ROUNDING
        } else {
            FORWARD_SECOND_ROUNDING
        };
        let z1 = vmlaq_n_s32(
            vdupq_n_s32(even_round),
            vaddq_s32(t12, t13),
            FORWARD_FIX_0_541196100,
        );
        let (out0, out4) = if FIRST {
            (
                vshlq_n_s32::<FORWARD_PASS_BITS>(vsubq_s32(
                    vaddq_s32(t10, t11),
                    vdupq_n_s32(FORWARD_DC_BIAS),
                )),
                vshlq_n_s32::<FORWARD_PASS_BITS>(vsubq_s32(t10, t11)),
            )
        } else {
            let t10 = vaddq_s32(t10, vdupq_n_s32(FORWARD_SECOND_DC_ROUNDING));
            (
                vshrq_n_s32::<FORWARD_PASS_BITS>(vaddq_s32(t10, t11)),
                vshrq_n_s32::<FORWARD_PASS_BITS>(vsubq_s32(t10, t11)),
            )
        };
        [
            out0,
            vshrq_n_s32::<SHIFT>(odd[0]),
            vshrq_n_s32::<SHIFT>(vmlaq_n_s32(z1, t12, FORWARD_FIX_0_765366865)),
            vshrq_n_s32::<SHIFT>(odd[1]),
            out4,
            vshrq_n_s32::<SHIFT>(odd[2]),
            vshrq_n_s32::<SHIFT>(vmlsq_n_s32(z1, t13, FORWARD_FIX_1_847759065)),
            vshrq_n_s32::<SHIFT>(odd[3]),
        ]
    }

    #[target_feature(enable = "neon")]
    fn widen(bytes: &[u8; BLOCK_SIDE]) -> (int32x4_t, int32x4_t) {
        let words = vreinterpretq_s16_u16(vmovl_u8(vcreate_u8(u64::from_le_bytes(*bytes))));
        (vmovl_s16(vget_low_s16(words)), vmovl_high_s16(words))
    }

    #[target_feature(enable = "neon")]
    fn quantize(coefficients: int32x4_t, factors: int32x4_t) -> int32x4_t {
        let sign = vreinterpretq_s32_u32(vshrq_n_u32::<SIGN_TO_DIVISOR_SHIFT>(
            vreinterpretq_u32_s32(vshrq_n_s32::<31>(coefficients)),
        ));
        let divided = vshrq_n_s32::<QUANTIZE_SHIFT>(vaddq_s32(coefficients, sign));
        let value = vdivq_f32(vcvtq_f32_s32(divided), vcvtq_f32_s32(factors));
        let whole = vcvtq_s32_f32(value);
        let fraction = vsubq_f32(value, vcvtq_f32_s32(whole));
        let up = vreinterpretq_s32_u32(vcgeq_f32(fraction, vdupq_n_f32(QUANTIZE_HALF)));
        let down = vreinterpretq_s32_u32(vcleq_f32(fraction, vdupq_n_f32(-QUANTIZE_HALF)));
        vaddq_s32(vsubq_s32(whole, up), down)
    }

    #[target_feature(enable = "neon")]
    pub(super) fn forward_dct_quantize(
        samples: &[u8; BLOCK_COEFFICIENTS],
        table: &[u8; BLOCK_COEFFICIENTS],
        output: &mut [i32; BLOCK_COEFFICIENTS],
    ) {
        let mut low = [vdupq_n_s32(0); BLOCK_SIDE];
        let mut high = [vdupq_n_s32(0); BLOCK_SIDE];
        for ((l, h), line) in low
            .iter_mut()
            .zip(&mut high)
            .zip(samples.as_chunks::<BLOCK_SIDE>().0)
        {
            (*l, *h) = widen(line);
        }
        let (low, high) = transpose(low, high);
        let (low, high) = transpose(
            forward_pass::<true, FORWARD_FIRST_SHIFT>(low),
            forward_pass::<true, FORWARD_FIRST_SHIFT>(high),
        );
        let low = forward_pass::<false, FORWARD_SECOND_SHIFT>(low);
        let high = forward_pass::<false, FORWARD_SECOND_SHIFT>(high);
        for (row, (factors, target)) in table
            .as_chunks::<BLOCK_SIDE>()
            .0
            .iter()
            .zip(output.as_chunks_mut::<BLOCK_SIDE>().0)
            .enumerate()
        {
            let ([left, right], []) = target.as_chunks_mut::<4>() else {
                unreachable!()
            };
            let (fl, fh) = widen(factors);
            unsafe {
                vst1q_s32(left.as_mut_ptr(), quantize(low[row], fl));
                vst1q_s32(right.as_mut_ptr(), quantize(high[row], fh));
            }
        }
    }

    #[target_feature(enable = "neon")]
    fn weighted(
        channels: [int32x4_t; RGB_BYTES],
        weights: [i32; RGB_BYTES],
        rounding: i32,
    ) -> int32x4_t {
        let sum = vmlaq_n_s32(
            vmlaq_n_s32(
                vmlaq_n_s32(vdupq_n_s32(rounding), channels[0], weights[0]),
                channels[1],
                weights[1],
            ),
            channels[2],
            weights[2],
        );
        vshrq_n_s32::<ENCODE_PRECISION_BITS>(sum)
    }

    #[target_feature(enable = "neon")]
    fn narrow_plane(low: int32x4_t, high: int32x4_t) -> [u8; BLOCK_SIDE] {
        let bytes = vqmovun_s16(vcombine_s16(vmovn_s32(low), vmovn_s32(high)));
        vget_lane_u64::<0>(vreinterpret_u64_u8(bytes)).to_le_bytes()
    }

    #[target_feature(enable = "neon")]
    pub(super) fn rgb_to_ycbcr(
        rows: &[[u8; ENCODE_ROW_BYTES]; BLOCK_SIDE],
        planes: &mut [[u8; BLOCK_COEFFICIENTS]; PLANES],
    ) {
        for (row, pixels) in rows.iter().enumerate() {
            let channels = unsafe { vld3_u8(pixels.as_ptr()) };
            let mut low = [vdupq_n_s32(0); RGB_BYTES];
            let mut high = [vdupq_n_s32(0); RGB_BYTES];
            for (index, ch) in [channels.0, channels.1, channels.2].into_iter().enumerate() {
                let words = vreinterpretq_s16_u16(vmovl_u8(ch));
                low[index] = vmovl_s16(vget_low_s16(words));
                high[index] = vmovl_high_s16(words);
            }
            let weights = [
                ([LUMA_RED, LUMA_GREEN, LUMA_BLUE], LUMA_ROUNDING),
                ([-BLUE_RED, -BLUE_GREEN, CHROMA_HALF], CHROMA_ROUNDING),
                ([CHROMA_HALF, -RED_GREEN, -RED_BLUE], CHROMA_ROUNDING),
            ];
            for (plane, (w, r)) in planes.iter_mut().zip(weights) {
                let value = narrow_plane(weighted(low, w, r), weighted(high, w, r));
                plane[row * BLOCK_SIDE..(row + 1) * BLOCK_SIDE].copy_from_slice(&value);
            }
        }
    }
}
