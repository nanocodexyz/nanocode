#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Filter {
    None = 0,
    Sub = 1,
    Up = 2,
    Average = 3,
    Paeth = 4,
}

impl Filter {
    pub(crate) const fn from_byte(byte: u8) -> Option<Self> {
        match byte {
            0 => Some(Self::None),
            1 => Some(Self::Sub),
            2 => Some(Self::Up),
            3 => Some(Self::Average),
            4 => Some(Self::Paeth),
            _ => None,
        }
    }
}

#[inline(always)]
const fn average(left: u8, up: u8) -> u8 {
    (left & up) + ((left ^ up) >> 1)
}

#[inline(always)]
fn paeth(left: u8, up: u8, up_left: u8) -> u8 {
    let (l, u, ul) = (i16::from(left), i16::from(up), i16::from(up_left));
    let threshold = ul * 3 - (l + u);
    let (low, high) = (l.min(u), l.max(u));
    let near = if high <= threshold { low } else { ul };
    (if threshold <= low { high } else { near }) as u8
}

pub(crate) fn unfilter(filter: Filter, bpp: usize, previous: &[u8], row: &mut [u8]) {
    assert_eq!(previous.len(), row.len());
    match filter {
        Filter::None => {}
        Filter::Up => {
            for (v, &a) in row.iter_mut().zip(previous) {
                *v = v.wrapping_add(a);
            }
        }
        _ => match bpp {
            1 => unfilter_n::<1>(filter, previous, row),
            2 => unfilter_n::<2>(filter, previous, row),
            3 => unfilter_n::<3>(filter, previous, row),
            4 => unfilter_n::<4>(filter, previous, row),
            6 => unfilter_n::<6>(filter, previous, row),
            8 => unfilter_n::<8>(filter, previous, row),
            other => unreachable!("PNG pixels are 1, 2, 3, 4, 6 or 8 bytes, not {other}"),
        },
    }
}

fn unfilter_n<const N: usize>(filter: Filter, previous: &[u8], row: &mut [u8]) {
    match filter {
        Filter::Sub => unfilter_with::<N>(previous, row, |l, _, _| l),
        Filter::Average => unfilter_with::<N>(previous, row, |l, a, _| average(l, a)),
        Filter::Paeth => unfilter_with::<N>(previous, row, paeth),
        Filter::None | Filter::Up => unreachable!(),
    }
}

fn unfilter_with<const N: usize>(
    previous: &[u8],
    row: &mut [u8],
    predict: impl Fn(u8, u8, u8) -> u8,
) {
    let (mut left, mut corner) = ([0u8; N], [0u8; N]);
    let (pixels, aboves) = (row.as_chunks_mut::<N>().0, previous.as_chunks::<N>().0);
    for (pixel, above) in pixels.iter_mut().zip(aboves) {
        for lane in 0..N {
            pixel[lane] = pixel[lane].wrapping_add(predict(left[lane], above[lane], corner[lane]));
        }
        left = *pixel;
        corner = *above;
    }
}

fn filter_with(
    bpp: usize,
    previous: &[u8],
    row: &[u8],
    output: &mut [u8],
    predict: impl Fn(u8, u8, u8) -> u8,
) -> u64 {
    let len = row.len();
    let (prev, out) = (&previous[..len], &mut output[..len]);
    let mut sum = 0u64;
    for i in 0..bpp {
        let filtered = row[i].wrapping_sub(predict(0, prev[i], 0));
        out[i] = filtered;
        sum += u64::from(filtered.cast_signed().unsigned_abs());
    }
    for i in bpp..len {
        let filtered = row[i].wrapping_sub(predict(row[i - bpp], prev[i], prev[i - bpp]));
        out[i] = filtered;
        sum += u64::from(filtered.cast_signed().unsigned_abs());
    }
    sum
}

pub(crate) fn adaptive(
    bpp: usize,
    previous: &[u8],
    row: &[u8],
    best_out: &mut [u8],
    scratch: &mut [u8],
) -> Filter {
    assert_eq!(previous.len(), row.len());
    assert_eq!(best_out.len(), row.len());
    assert_eq!(scratch.len(), row.len());
    assert!(bpp <= row.len());
    let mut best = (u64::MAX, Filter::None);
    for filter in [Filter::Sub, Filter::Up, Filter::Average, Filter::Paeth] {
        let sum = match filter {
            Filter::Sub => filter_with(bpp, previous, row, scratch, |l, _, _| l),
            Filter::Up => filter_with(bpp, previous, row, scratch, |_, a, _| a),
            Filter::Average => filter_with(bpp, previous, row, scratch, |l, a, _| average(l, a)),
            Filter::Paeth => filter_with(bpp, previous, row, scratch, paeth),
            Filter::None => unreachable!(),
        };
        if sum <= best.0 {
            best = (sum, filter);
            best_out.copy_from_slice(scratch);
        }
    }
    best.1
}
