use super::table::{Table, read_u32, section};

const BLOB: &[u8] = include_bytes!("mappings_cn.bin");

pub(super) const GB2312_DECMAP: Table = Table {
    blob: BLOB,
    index: 0,
};
pub(super) const GBKEXT_DECMAP: Table = Table {
    blob: BLOB,
    index: 1,
};
pub(super) const GBCOMMON_ENCMAP: Table = Table {
    blob: BLOB,
    index: 2,
};
pub(super) const GB18030EXT_DECMAP: Table = Table {
    blob: BLOB,
    index: 3,
};
pub(super) const GB18030EXT_ENCMAP: Table = Table {
    blob: BLOB,
    index: 4,
};

pub(super) fn gb18030_encode_range(c: u32) -> Option<u32> {
    let ranges = section(BLOB, 5);
    let mut offset = 0;
    while offset < ranges.len() {
        let first = read_u32(ranges, offset);
        if first == 0 {
            break;
        }
        let last = read_u32(ranges, offset + 4);
        if first <= c && c <= last {
            let base = read_u32(ranges, offset + 8);
            return Some(c - first + base);
        }
        offset += 12;
    }
    None
}

pub(super) fn gb18030_decode_range(sequence: u32) -> u32 {
    let ranges = section(BLOB, 5);
    let mut first = read_u32(ranges, 0);
    let mut base = read_u32(ranges, 8);
    let mut offset = 12;
    while offset < ranges.len() {
        let next_base = read_u32(ranges, offset + 8);
        if sequence < next_base {
            break;
        }
        first = read_u32(ranges, offset);
        base = next_base;
        offset += 12;
    }
    first - base + sequence
}
