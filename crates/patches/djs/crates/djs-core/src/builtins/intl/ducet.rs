pub(super) const IMPLICIT: u32 = 0xFFFF_FFFF;
pub(super) const VARIABLE_TOP: u32 = 739;
pub(super) const TRAILING: u32 = 36437;
pub(super) const COMMON_S: u16 = 1;
pub(super) const COMMON_T: u8 = 2;
pub(super) const DIGIT_ZERO: u32 = 8173;

pub(super) const UNIFIED: &[(u32, u32)] = &[
    (0x4E00, 0x9FFF),
    (0xFA0E, 0xFA0F),
    (0xFA11, 0xFA11),
    (0xFA13, 0xFA14),
    (0xFA1F, 0xFA1F),
    (0xFA21, 0xFA21),
    (0xFA23, 0xFA24),
    (0xFA27, 0xFA29),
    (0x3400, 0x4DBF),
    (0x20000, 0x2A6DF),
    (0x2A700, 0x2B81D),
    (0x2B820, 0x2CEAD),
    (0x2CEB0, 0x2EBE0),
    (0x2EBF0, 0x2EE5D),
    (0x30000, 0x3134A),
    (0x31350, 0x33479),
];

pub(super) const PREFIX: &[(u32, u32, u32)] = &[
    (0xB7, 0x4C, 0x8608),
    (0xB7, 0x6C, 0x8608),
    (0x387, 0x4C, 0x8608),
    (0x387, 0x6C, 0x8608),
];

pub(super) const DIGIT_ZEROS: &[u32] = &[
    0x30, 0x660, 0x6F0, 0x7C0, 0x966, 0x9E6, 0xA66, 0xAE6, 0xB66, 0xBE6, 0xC66, 0xCE6, 0xD66,
    0xDE6, 0xE50, 0xED0, 0xF20, 0x1040, 0x1090, 0x17E0, 0x1810, 0x1946, 0x19D0, 0x1A80, 0x1A90,
    0x1B50, 0x1BB0, 0x1C40, 0x1C50, 0xA620, 0xA8D0, 0xA900, 0xA9D0, 0xA9F0, 0xAA50, 0xABF0, 0xFF10,
    0x104A0, 0x10D30, 0x11066, 0x110F0, 0x11136, 0x111D0, 0x112F0, 0x11450, 0x114D0, 0x11650,
    0x116C0, 0x11730, 0x118E0, 0x11950, 0x11C50, 0x11D50, 0x11DA0, 0x11F50, 0x16A60, 0x16AC0,
    0x16B50, 0x1D7CE, 0x1D7D8, 0x1D7E2, 0x1D7EC, 0x1D7F6, 0x1E140, 0x1E2F0, 0x1E4F0, 0x1E950,
    0x1FBF0,
];

static DATA: &[u8] = include_bytes!("ducet.bin");

fn u16_at(off: usize) -> u16 {
    u16::from_le_bytes([DATA[off], DATA[off + 1]])
}

fn u24_at(off: usize) -> u32 {
    u32::from(DATA[off]) | (u32::from(DATA[off + 1]) << 8) | (u32::from(DATA[off + 2]) << 16)
}

fn u32_at(off: usize) -> u32 {
    u32::from_le_bytes([DATA[off], DATA[off + 1], DATA[off + 2], DATA[off + 3]])
}

fn read_varint(pos: &mut usize) -> u32 {
    let mut val = 0u32;
    let mut shift = 0u32;
    loop {
        let b = DATA[*pos];
        *pos += 1;
        val |= u32::from(b & 0x7F) << shift;
        if b & 0x80 == 0 {
            return val;
        }
        shift += 7;
    }
}

pub(super) fn map_lookup(cp: u32) -> Option<(u32, u32)> {
    let count = u32_at(0) as usize;
    let blocks_off = u32_at(4) as usize;
    let data_off = u32_at(8) as usize;
    let data_end = u32_at(12) as usize;
    let (mut lo, mut hi) = (0usize, count);
    while lo < hi {
        let mid = usize::midpoint(lo, hi);
        if u24_at(blocks_off + mid * 6) <= cp {
            lo = mid + 1;
        } else {
            hi = mid;
        }
    }
    let blk = lo.checked_sub(1)?;
    let hdr = blocks_off + blk * 6;
    let mut start = u24_at(hdr);
    let mut pos = data_off + u24_at(hdr + 3) as usize;
    let end = if blk + 1 < count {
        data_off + u24_at(hdr + 9) as usize
    } else {
        data_end
    };
    let mut best = None;
    while pos < end {
        let tag = read_varint(&mut pos);
        let ds = tag >> 4;
        let kind = (tag >> 2) & 3;
        let has_len = (tag >> 1) & 1;
        let common_low = tag & 1;
        let len_m1 = if has_len != 0 {
            read_varint(&mut pos)
        } else {
            0
        };
        let b = if common_low != 0 {
            (read_varint(&mut pos) << 16) | 0x0088
        } else {
            read_varint(&mut pos)
        };
        start += ds;
        if start > cp {
            break;
        }
        let head = (start << 11) | (kind << 9) | len_m1;
        best = Some((head, b));
    }
    best
}

pub(super) fn contr_len() -> usize {
    u32_at(20) as usize
}

pub(super) fn contr(i: usize) -> (u32, u32) {
    let off = u32_at(16) as usize + i * 5;
    (u32::from(u16_at(off)), u24_at(off + 2))
}

pub(super) fn seq(i: usize) -> u32 {
    u24_at(u32_at(24) as usize + i * 3)
}

pub(super) fn pool_word(i: usize) -> u32 {
    let idx = usize::from(u16_at(u32_at(32) as usize + i * 2));
    u32_at(u32_at(28) as usize + idx * 4)
}
