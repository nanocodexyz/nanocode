use crate::error::JpegError;

const SCALE_BITS: i32 = 512 + 65536 + (128 << 17);

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum AcCoefficients {
    Zero,
    Present,
    Unknown,
}

impl AcCoefficients {
    pub(crate) const fn from_written(written: i32) -> Self {
        if written == 0 {
            Self::Zero
        } else {
            Self::Present
        }
    }
}

pub(crate) fn transform(
    coeffs: &mut [i32; 64],
    out: &mut [i16],
    pos: usize,
    stride: usize,
    ac: AcCoefficients,
) -> Result<(), JpegError> {
    let fits = stride
        .checked_mul(7)
        .and_then(|s| s.checked_add(pos))
        .and_then(|s| s.checked_add(8))
        .is_some_and(|e| e <= out.len());
    if !fits {
        return Err(JpegError::LayoutOutOfBounds);
    }
    let dc_only = match ac {
        AcCoefficients::Zero => true,
        AcCoefficients::Present => false,
        AcCoefficients::Unknown => coeffs[1..].iter().fold(0, |a, &c| a | c) == 0,
    };
    if dc_only {
        let v = (coeffs[0].wrapping_add(1028) >> 3).clamp(0, 255) as i16;
        for row in 0..8 {
            out[pos + row * stride..pos + row * stride + 8].fill(v);
        }
        return Ok(());
    }
    if nanocode_sys::jpeg::inverse_dct(coeffs, out, pos, stride) {
        return Ok(());
    }
    let mut cols = [0_i32; 64];
    for c in 0..8 {
        let r = butterfly(core::array::from_fn(|row| coeffs[row * 8 + c]), 512, 10);
        cols[c * 8..c * 8 + 8].copy_from_slice(&r);
    }
    for row in 0..8 {
        let r = butterfly(core::array::from_fn(|c| cols[c * 8 + row]), SCALE_BITS, 17);
        for (dst, val) in out[pos + row * stride..pos + row * stride + 8]
            .iter_mut()
            .zip(r)
        {
            *dst = val.clamp(0, 255) as i16;
        }
    }
    Ok(())
}

#[inline(always)]
const fn butterfly(v: [i32; 8], round: i32, shift: u32) -> [i32; 8] {
    let (p2, p3) = (v[2], v[6]);
    let p1 = p2.wrapping_add(p3).wrapping_mul(2217);
    let (t2, t3) = (
        p1.wrapping_add(p3.wrapping_mul(-7567)),
        p1.wrapping_add(p2.wrapping_mul(3135)),
    );
    let (t0, t1) = (
        v[0].wrapping_add(v[4]).wrapping_shl(12),
        v[0].wrapping_sub(v[4]).wrapping_shl(12),
    );
    let (x0, x3) = (
        t0.wrapping_add(t3).wrapping_add(round),
        t0.wrapping_sub(t3).wrapping_add(round),
    );
    let (x1, x2) = (
        t1.wrapping_add(t2).wrapping_add(round),
        t1.wrapping_sub(t2).wrapping_add(round),
    );
    let (t0, t1, t2, t3) = (v[7], v[5], v[3], v[1]);
    let (p3, p4) = (t0.wrapping_add(t2), t1.wrapping_add(t3));
    let (p1, p2) = (t0.wrapping_add(t3), t1.wrapping_add(t2));
    let p5 = p3.wrapping_add(p4).wrapping_mul(4816);
    let (p1, p2) = (
        p5.wrapping_add(p1.wrapping_mul(-3685)),
        p5.wrapping_add(p2.wrapping_mul(-10497)),
    );
    let (p3, p4) = (p3.wrapping_mul(-8034), p4.wrapping_mul(-1597));
    let t3 = t3.wrapping_mul(6149).wrapping_add(p1.wrapping_add(p4));
    let t2 = t2.wrapping_mul(12586).wrapping_add(p2.wrapping_add(p3));
    let t1 = t1.wrapping_mul(8410).wrapping_add(p2.wrapping_add(p4));
    let t0 = t0.wrapping_mul(1223).wrapping_add(p1.wrapping_add(p3));
    [
        x0.wrapping_add(t3) >> shift,
        x1.wrapping_add(t2) >> shift,
        x2.wrapping_add(t1) >> shift,
        x3.wrapping_add(t0) >> shift,
        x3.wrapping_sub(t0) >> shift,
        x2.wrapping_sub(t1) >> shift,
        x1.wrapping_sub(t2) >> shift,
        x0.wrapping_sub(t3) >> shift,
    ]
}
