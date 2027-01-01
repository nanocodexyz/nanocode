pub(super) const UNIINV: u16 = 0xfffe;
pub(super) const NOCHAR: u16 = 0xffff;
pub(super) const MULTIC: u16 = 0xfffe;

const EMPTY_PAGE: usize = 0xff_ffff;

#[derive(Clone, Copy)]
pub(super) struct Table {
    pub(super) blob: &'static [u8],
    pub(super) index: usize,
}

impl Table {
    pub(super) fn decode(self, c1: u8, c2: u8) -> Option<u32> {
        lookup(section(self.blob, self.index), c1, c2, UNIINV).map(u32::from)
    }

    pub(super) fn encode(self, c: u32) -> Option<u16> {
        if c > 0xffff {
            return None;
        }
        lookup(
            section(self.blob, self.index),
            (c >> 8) as u8,
            c as u8,
            NOCHAR,
        )
    }
}

pub(super) fn read_u16(bytes: &[u8], offset: usize) -> u16 {
    u16::from_le_bytes([bytes[offset], bytes[offset + 1]])
}

pub(super) fn read_u32(bytes: &[u8], offset: usize) -> u32 {
    u32::from_le_bytes([
        bytes[offset],
        bytes[offset + 1],
        bytes[offset + 2],
        bytes[offset + 3],
    ])
}

pub(super) fn section(blob: &'static [u8], index: usize) -> &'static [u8] {
    let start = read_u32(blob, index * 4) as usize;
    let end = read_u32(blob, (index + 1) * 4) as usize;
    &blob[start..end]
}

fn read_u24(bytes: &[u8], offset: usize) -> usize {
    u32::from_le_bytes([bytes[offset], bytes[offset + 1], bytes[offset + 2], 0]) as usize
}

fn lookup(table: &[u8], c1: u8, c2: u8, sentinel: u16) -> Option<u16> {
    let page_offset = read_u24(table, usize::from(c1) * 3);
    if page_offset == EMPTY_PAGE {
        return None;
    }
    match table[page_offset] {
        0 => {
            let bottom = table[page_offset + 1];
            let top = table[page_offset + 2];
            if c2 < bottom || c2 > top {
                return None;
            }
            let idx = usize::from(c2 - bottom);
            let value = read_u16(table, page_offset + 3 + idx * 2);
            (value != sentinel).then_some(value)
        }
        1 => {
            let bottom = table[page_offset + 1];
            let top = table[page_offset + 2];
            if c2 < bottom || c2 > top {
                return None;
            }
            let len = usize::from(top - bottom) + 1;
            let bitmap_bytes = len.div_ceil(8);
            let idx = usize::from(c2 - bottom);
            let byte_idx = idx >> 3;
            let bit = idx & 7;
            let bitmap_start = page_offset + 3;
            let byte = table[bitmap_start + byte_idx];
            if byte & (1 << bit) == 0 {
                return None;
            }
            let mut rank = 0usize;
            for &b in &table[bitmap_start..bitmap_start + byte_idx] {
                rank += b.count_ones() as usize;
            }
            rank += (byte & ((1u8 << bit) - 1)).count_ones() as usize;
            Some(read_u16(table, bitmap_start + bitmap_bytes + rank * 2))
        }
        2 => {
            let count = usize::from(table[page_offset + 1]);
            let base = page_offset + 2;
            let mut lo = 0;
            let mut hi = count;
            while lo < hi {
                let mid = (lo + hi) / 2;
                let key = table[base + mid * 3];
                if key == c2 {
                    return Some(read_u16(table, base + mid * 3 + 1));
                } else if key < c2 {
                    lo = mid + 1;
                } else {
                    hi = mid;
                }
            }
            None
        }
        _ => None,
    }
}
