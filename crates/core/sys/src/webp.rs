pub const COLUMN_LANES: usize = 16;
pub const COLUMN_TAPS: usize = 8;
const HALF_LANES: usize = COLUMN_LANES / 2;

pub type Columns = [[u8; COLUMN_LANES]; COLUMN_TAPS];

#[cfg(target_arch = "x86_64")]
const fn accelerated() -> bool {
    cfg!(target_feature = "sse2")
}

#[cfg(target_arch = "aarch64")]
const fn accelerated() -> bool {
    cfg!(target_feature = "neon")
}

#[inline]
fn read_rows(plane: &[u8], stride: usize) -> [u64; HALF_LANES] {
    assert!(stride >= COLUMN_TAPS);
    core::array::from_fn(|row| {
        u64::from_le_bytes(
            plane[row * stride..][..COLUMN_TAPS]
                .try_into()
                .expect("a row has COLUMN_TAPS bytes"),
        )
    })
}

#[inline]
fn write_rows(plane: &mut [u8], stride: usize, rows: [u64; HALF_LANES]) {
    assert!(stride >= COLUMN_TAPS);
    for (row, value) in rows.into_iter().enumerate() {
        plane[row * stride..][..COLUMN_TAPS].copy_from_slice(&value.to_le_bytes());
    }
}

#[inline]
pub fn gather_columns(top: &[u8], bottom: &[u8], stride: usize) -> Option<Columns> {
    #[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
    if accelerated() {
        return Some(unsafe { kernel::gather(read_rows(top, stride), read_rows(bottom, stride)) });
    }
    let _ = (top, bottom, stride, read_rows);
    None
}

#[inline]
pub fn scatter_columns(
    top: &mut [u8],
    bottom: &mut [u8],
    stride: usize,
    columns: &Columns,
) -> bool {
    #[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
    if accelerated() {
        let (top_rows, bottom_rows) = unsafe { kernel::scatter(columns) };
        write_rows(top, stride, top_rows);
        write_rows(bottom, stride, bottom_rows);
        return true;
    }
    let _ = (top, bottom, stride, columns, write_rows);
    false
}

#[cfg(target_arch = "x86_64")]
mod kernel {
    use super::{COLUMN_LANES, COLUMN_TAPS, Columns, HALF_LANES};
    use core::arch::x86_64::*;

    #[inline]
    #[target_feature(enable = "sse2")]
    fn halves(value: __m128i) -> (u64, u64) {
        (
            _mm_cvtsi128_si64(value).cast_unsigned(),
            _mm_cvtsi128_si64(_mm_unpackhi_epi64(value, value)).cast_unsigned(),
        )
    }

    #[inline]
    #[target_feature(enable = "sse2")]
    pub(super) fn gather(top: [u64; HALF_LANES], bottom: [u64; HALF_LANES]) -> Columns {
        let rows: [__m128i; COLUMN_LANES] = core::array::from_fn(|r| {
            let v = if r < HALF_LANES {
                top[r]
            } else {
                bottom[r - HALF_LANES]
            };
            _mm_cvtsi64_si128(v.cast_signed())
        });
        let pairs: [__m128i; 8] =
            core::array::from_fn(|p| _mm_unpacklo_epi8(rows[2 * p], rows[2 * p + 1]));
        let ql: [__m128i; 4] =
            core::array::from_fn(|q| _mm_unpacklo_epi16(pairs[2 * q], pairs[2 * q + 1]));
        let qh: [__m128i; 4] =
            core::array::from_fn(|q| _mm_unpackhi_epi16(pairs[2 * q], pairs[2 * q + 1]));
        let octets: [[__m128i; 4]; 2] = core::array::from_fn(|h| {
            let (a, b) = (2 * h, 2 * h + 1);
            [
                _mm_unpacklo_epi32(ql[a], ql[b]),
                _mm_unpackhi_epi32(ql[a], ql[b]),
                _mm_unpacklo_epi32(qh[a], qh[b]),
                _mm_unpackhi_epi32(qh[a], qh[b]),
            ]
        });
        core::array::from_fn(|col| {
            let joined = if col % 2 == 0 {
                _mm_unpacklo_epi64(octets[0][col / 2], octets[1][col / 2])
            } else {
                _mm_unpackhi_epi64(octets[0][col / 2], octets[1][col / 2])
            };
            let (low, high) = halves(joined);
            let mut out = [0u8; COLUMN_LANES];
            out[..HALF_LANES].copy_from_slice(&low.to_le_bytes());
            out[HALF_LANES..].copy_from_slice(&high.to_le_bytes());
            out
        })
    }

    #[inline]
    #[target_feature(enable = "sse2")]
    pub(super) fn scatter(columns: &Columns) -> ([u64; HALF_LANES], [u64; HALF_LANES]) {
        let vecs: [__m128i; COLUMN_TAPS] = core::array::from_fn(|c| {
            let (lo, hi) = columns[c].split_at(HALF_LANES);
            _mm_set_epi64x(
                u64::from_le_bytes(hi.try_into().unwrap()).cast_signed(),
                u64::from_le_bytes(lo.try_into().unwrap()).cast_signed(),
            )
        });
        let pairs: [[__m128i; 4]; 2] = [
            core::array::from_fn(|p| _mm_unpacklo_epi8(vecs[2 * p], vecs[2 * p + 1])),
            core::array::from_fn(|p| _mm_unpackhi_epi8(vecs[2 * p], vecs[2 * p + 1])),
        ];
        let rows = |h: usize| -> [u64; HALF_LANES] {
            let p = pairs[h];
            let (fl, fh) = (
                _mm_unpacklo_epi16(p[0], p[1]),
                _mm_unpackhi_epi16(p[0], p[1]),
            );
            let (sl, sh) = (
                _mm_unpacklo_epi16(p[2], p[3]),
                _mm_unpackhi_epi16(p[2], p[3]),
            );
            let joined = [
                halves(_mm_unpacklo_epi32(fl, sl)),
                halves(_mm_unpackhi_epi32(fl, sl)),
                halves(_mm_unpacklo_epi32(fh, sh)),
                halves(_mm_unpackhi_epi32(fh, sh)),
            ];
            core::array::from_fn(|r| {
                if r % 2 == 0 {
                    joined[r / 2].0
                } else {
                    joined[r / 2].1
                }
            })
        };
        (rows(0), rows(1))
    }
}

#[cfg(target_arch = "aarch64")]
mod kernel {
    use super::{COLUMN_LANES, COLUMN_TAPS, Columns, HALF_LANES};
    use core::arch::aarch64::*;

    #[inline]
    #[target_feature(enable = "neon")]
    fn transpose(rows: [u64; HALF_LANES]) -> [u64; HALF_LANES] {
        let r: [uint8x8_t; HALF_LANES] = core::array::from_fn(|i| vcreate_u8(rows[i]));
        let b: [_; 4] = core::array::from_fn(|p| vtrn_u8(r[2 * p], r[2 * p + 1]));
        let w = |a, c| vtrn_u16(vreinterpret_u16_u8(a), vreinterpret_u16_u8(c));
        let q = [
            w(b[0].0, b[1].0),
            w(b[0].1, b[1].1),
            w(b[2].0, b[3].0),
            w(b[2].1, b[3].1),
        ];
        let d = |a, c| {
            let p = vtrn_u32(vreinterpret_u32_u16(a), vreinterpret_u32_u16(c));
            (vreinterpret_u8_u32(p.0), vreinterpret_u8_u32(p.1))
        };
        let (c0, c4) = d(q[0].0, q[2].0);
        let (c1, c5) = d(q[1].0, q[3].0);
        let (c2, c6) = d(q[0].1, q[2].1);
        let (c3, c7) = d(q[1].1, q[3].1);
        [c0, c1, c2, c3, c4, c5, c6, c7].map(|c| vget_lane_u64::<0>(vreinterpret_u64_u8(c)))
    }

    #[inline]
    #[target_feature(enable = "neon")]
    pub(super) fn gather(top: [u64; HALF_LANES], bottom: [u64; HALF_LANES]) -> Columns {
        let (top, bottom) = (transpose(top), transpose(bottom));
        core::array::from_fn(|c| {
            let mut bytes = [0; COLUMN_LANES];
            bytes[..HALF_LANES].copy_from_slice(&top[c].to_le_bytes());
            bytes[HALF_LANES..].copy_from_slice(&bottom[c].to_le_bytes());
            bytes
        })
    }

    #[inline]
    #[target_feature(enable = "neon")]
    pub(super) fn scatter(columns: &Columns) -> ([u64; HALF_LANES], [u64; HALF_LANES]) {
        let half = |offset: usize| -> [u64; COLUMN_TAPS] {
            core::array::from_fn(|c| {
                u64::from_le_bytes(columns[c][offset..offset + HALF_LANES].try_into().unwrap())
            })
        };
        (transpose(half(0)), transpose(half(HALF_LANES)))
    }
}
