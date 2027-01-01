use super::table::{read_u16, read_u32};

const BLOB: &[u8] = include_bytes!("mappings_jisx0213_pair.bin");

pub(super) fn decode_pair(c1: u8, c2: u8) -> Option<u32> {
    let count = usize::from(BLOB[0]);
    let target = (u16::from(c1) << 8) | u16::from(c2);
    let mut lo = 0;
    let mut hi = count;
    while lo < hi {
        let mid = (lo + hi) / 2;
        let offset = 2 + mid * 6;
        let key = read_u16(BLOB, offset);
        if key == target {
            return Some(read_u32(BLOB, offset + 2));
        } else if key < target {
            lo = mid + 1;
        } else {
            hi = mid;
        }
    }
    None
}

pub(super) fn encode_pair(first: u32, second: u32) -> Option<u16> {
    if first > 0xffff || second > 0xffff {
        return None;
    }
    let dec_count = usize::from(BLOB[0]);
    let enc_count = usize::from(BLOB[1]);
    let base = 2 + dec_count * 6;
    let target = (first << 16) | second;
    let mut lo = 0;
    let mut hi = enc_count;
    while lo < hi {
        let mid = (lo + hi) / 2;
        let offset = base + mid * 6;
        let uniseq = read_u32(BLOB, offset);
        if uniseq == target {
            return Some(read_u16(BLOB, offset + 4));
        } else if uniseq < target {
            lo = mid + 1;
        } else {
            hi = mid;
        }
    }
    None
}
