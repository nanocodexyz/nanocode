pub(crate) fn mlkem_frombytes(r: &mut [i16; 256], a: &[u8; 384]) {
    for (r, a) in r.chunks_exact_mut(2).zip(a.chunks_exact(3)) {
        r[0] = (a[0] as i16) | (((a[1] & 0x0f) as i16) << 8);
        r[1] = ((a[1] >> 4) as i16) | ((a[2] as i16) << 4);
    }
}

pub(crate) fn mlkem_unpack(_a: &mut [i16; 256]) {}

