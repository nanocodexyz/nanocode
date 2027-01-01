use crate::error::{JpegError, ensure};

pub(crate) const LOOKAHEAD_BITS: u8 = 9;
pub(crate) const LOOKAHEAD_ENTRIES: usize = 1 << LOOKAHEAD_BITS;
const TOO_LONG_CODE: i32 = (LOOKAHEAD_BITS as i32 + 1) << LOOKAHEAD_BITS;

pub(crate) const fn canonical_codes(counts: &[u8; 16]) -> ([u8; 257], [u32; 257], usize) {
    let (mut sizes, mut codes) = ([0_u8; 257], [0_u32; 257]);
    let (mut pos, mut len) = (0, 0);
    while len < 16 {
        let mut n = 0;
        while n < counts[len] {
            sizes[pos] = len as u8 + 1;
            pos += 1;
            n += 1;
        }
        len += 1;
    }
    let total = pos;
    let (mut code, mut size) = (0_u32, sizes[0]);
    pos = 0;
    while sizes[pos] != 0 {
        codes[pos] = code;
        code += 1;
        pos += 1;
        if sizes[pos] != size {
            let diff = sizes[pos].wrapping_sub(size);
            code = if diff < 16 { code << diff } else { 0 };
            size = size.wrapping_add(diff);
        }
    }
    (sizes, codes, total)
}

#[derive(Clone)]
pub(crate) struct HuffmanTable {
    pub(crate) maximum_code: [i32; 18],
    pub(crate) offset: [i32; 18],
    pub(crate) lookup: [i32; LOOKAHEAD_ENTRIES],
    pub(crate) fast_ac: [i16; LOOKAHEAD_ENTRIES],
    pub(crate) values: [u8; 256],
}

impl HuffmanTable {
    pub(crate) fn new(
        counts: &[u8; 16],
        values: [u8; 256],
        is_dc: bool,
    ) -> Result<Self, JpegError> {
        let mut t = Self {
            maximum_code: [-1; 18],
            offset: [0; 18],
            lookup: [TOO_LONG_CODE; LOOKAHEAD_ENTRIES],
            fast_ac: [0; LOOKAHEAD_ENTRIES],
            values,
        };
        let (sizes, codes, total) = canonical_codes(counts);
        let mut pos = 0;
        for (i, &count) in counts.iter().enumerate() {
            if count == 0 {
                continue;
            }
            let end = codes[pos] + u32::from(count);
            ensure(end < (1 << (i + 1)), JpegError::HuffmanTable)?;
            t.maximum_code[i + 1] = (end << (15 - i)) as i32;
            t.offset[i + 1] = pos as i32 - codes[pos] as i32;
            pos += usize::from(count);
        }
        t.maximum_code[17] = 0x000F_FFFF;
        let la = i16::from(LOOKAHEAD_BITS);
        for sym in 0..total {
            let len = sizes[sym];
            if len > LOOKAHEAD_BITS {
                continue;
            }
            let first = (codes[sym] as usize) << (LOOKAHEAD_BITS - len);
            let count = 1_usize << (LOOKAHEAD_BITS - len);
            let rs = t.values[sym];
            t.lookup[first..first + count].fill((i32::from(len) << LOOKAHEAD_BITS) | i32::from(rs));
            let (run, mag, l) = (i16::from(rs >> 4), i16::from(rs & 15), i16::from(len));
            if is_dc || mag == 0 || l + mag > la {
                continue;
            }
            for idx in first..first + count {
                let mut v = ((idx as i16).wrapping_shl(l as u32) & 511) >> (la - mag);
                if v < (1 << (mag - 1)) {
                    v += (!0_i16 << mag) + 1;
                }
                if (-128..=127).contains(&v) {
                    t.fast_ac[idx] = (v << 8) + (run << 4) + (l + mag);
                }
            }
        }
        ensure(
            !is_dc || t.values[..total].iter().all(|&s| s <= 15),
            JpegError::HuffmanTable,
        )?;
        Ok(t)
    }

    pub(crate) fn from_symbols(
        counts: &[u8; 16],
        syms: &[u8],
        is_dc: bool,
    ) -> Result<Self, JpegError> {
        let mut values = [0; 256];
        values[..syms.len()].copy_from_slice(syms);
        Self::new(counts, values, is_dc)
    }
}
