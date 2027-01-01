use alloc::vec::Vec;
use core::cmp::Ordering;

const BLOB: &[u8] = include_bytes!("unicode_data.bin");

const PAIR_BYTES: usize = 6;
const GROUP_BYTES: usize = 7;
const NAMED_DIR_BYTES: usize = 4;
const NAMED_ENTRY_BYTES: usize = 9;
const RANGE_FIXED_BYTES: usize = 6;
const CASE_FOLD_ENTRY_BYTES: usize = 6;
const SCALAR_BYTES: usize = 3;

#[derive(Clone, Copy)]
pub(crate) enum NamedTable {
    GeneralCategory = 0,
    Script = 1,
    ScriptExtension = 2,
    PropertyBool = 3,
    Age = 4,
    GraphemeClusterBreak = 5,
    WordBreak = 6,
    SentenceBreak = 7,
}

#[derive(Clone, Copy)]
pub(crate) struct PairSlice {
    base: usize,
    count: usize,
}

impl PairSlice {
    pub(crate) fn get(self, normalized: &str) -> Option<&'static str> {
        binary_search_pairs(self.base, self.count, normalized)
    }
}

pub(crate) struct RangeIter {
    pos: usize,
    remaining: usize,
    prev_end: Option<u32>,
}

impl Iterator for RangeIter {
    type Item = (u32, u32);

    fn next(&mut self) -> Option<Self::Item> {
        if self.remaining == 0 {
            return None;
        }
        self.remaining -= 1;
        let gap = read_varint(&mut self.pos);
        let span = read_varint(&mut self.pos);
        let start = match self.prev_end {
            None => gap,
            Some(prev) => prev + 1 + gap,
        };
        let end = start + span;
        self.prev_end = Some(end);
        Some((start, end))
    }

    fn size_hint(&self) -> (usize, Option<usize>) {
        (self.remaining, Some(self.remaining))
    }
}

fn read_u16(offset: usize) -> usize {
    u16::from_le_bytes([BLOB[offset], BLOB[offset + 1]]) as usize
}

fn read_u24(offset: usize) -> u32 {
    u32::from_le_bytes([BLOB[offset], BLOB[offset + 1], BLOB[offset + 2], 0])
}

fn read_u32(offset: usize) -> usize {
    u32::from_le_bytes([
        BLOB[offset],
        BLOB[offset + 1],
        BLOB[offset + 2],
        BLOB[offset + 3],
    ]) as usize
}

fn header(word: usize) -> usize {
    read_u32(word * 4)
}

fn read_str(offset: usize, len: usize) -> &'static str {
    let start = header(1) + offset;
    core::str::from_utf8(&BLOB[start..start + len]).expect("valid utf-8 in unicode_data.bin")
}

fn read_varint(pos: &mut usize) -> u32 {
    let mut value = 0u32;
    let mut shift = 0u32;
    loop {
        let byte = BLOB[*pos];
        *pos += 1;
        value |= u32::from(byte & 0x7F) << shift;
        if byte & 0x80 == 0 {
            return value;
        }
        shift += 7;
    }
}

fn binary_search_pairs(base: usize, count: usize, needle: &str) -> Option<&'static str> {
    let mut lo = 0;
    let mut hi = count;
    while lo < hi {
        let mid = lo + (hi - lo) / 2;
        let entry = base + mid * PAIR_BYTES;
        let key = read_str(read_u16(entry), usize::from(BLOB[entry + 2]));
        match key.cmp(needle) {
            Ordering::Less => lo = mid + 1,
            Ordering::Greater => hi = mid,
            Ordering::Equal => {
                return Some(read_str(read_u16(entry + 3), usize::from(BLOB[entry + 5])));
            }
        }
    }
    None
}

pub(crate) fn property_name(normalized: &str) -> Option<&'static str> {
    binary_search_pairs(header(3), header(4), normalized)
}

pub(crate) fn property_values(canonical: &str) -> Option<PairSlice> {
    let base = header(5);
    let mut lo = 0;
    let mut hi = header(6);
    while lo < hi {
        let mid = lo + (hi - lo) / 2;
        let entry = base + mid * GROUP_BYTES;
        let name = read_str(read_u16(entry), usize::from(BLOB[entry + 2]));
        match name.cmp(canonical) {
            Ordering::Less => lo = mid + 1,
            Ordering::Greater => hi = mid,
            Ordering::Equal => {
                let start = read_u16(entry + 3);
                let count = read_u16(entry + 5);
                return Some(PairSlice {
                    base: header(7) + start * PAIR_BYTES,
                    count,
                });
            }
        }
    }
    None
}

fn named_dir(table: NamedTable) -> (usize, usize) {
    let offset = header(9) + (table as usize) * NAMED_DIR_BYTES;
    (read_u16(offset), read_u16(offset + 2))
}

fn range_iter(stream_offset: usize, count: usize) -> RangeIter {
    RangeIter {
        pos: header(11) + stream_offset,
        remaining: count,
        prev_end: None,
    }
}

pub(crate) fn named_ranges(table: NamedTable, canonical: &str) -> Option<RangeIter> {
    let (start_index, count) = named_dir(table);
    let entries_base = header(10) + start_index * NAMED_ENTRY_BYTES;
    let mut lo = 0;
    let mut hi = count;
    while lo < hi {
        let mid = lo + (hi - lo) / 2;
        let entry = entries_base + mid * NAMED_ENTRY_BYTES;
        let name = read_str(read_u16(entry), usize::from(BLOB[entry + 2]));
        match name.cmp(canonical) {
            Ordering::Less => lo = mid + 1,
            Ordering::Greater => hi = mid,
            Ordering::Equal => {
                let data_off = read_u32(entry + 3);
                let range_count = read_u16(entry + 7);
                return Some(range_iter(data_off, range_count));
            }
        }
    }
    None
}

pub(crate) fn age_entries() -> impl Iterator<Item = (&'static str, RangeIter)> {
    let (start_index, count) = named_dir(NamedTable::Age);
    let entries_base = header(10) + start_index * NAMED_ENTRY_BYTES;
    (0..count).map(move |index| {
        let entry = entries_base + index * NAMED_ENTRY_BYTES;
        let name = read_str(read_u16(entry), usize::from(BLOB[entry + 2]));
        let data_off = read_u32(entry + 3);
        let range_count = read_u16(entry + 7);
        (name, range_iter(data_off, range_count))
    })
}

pub(crate) fn perl_word_ranges() -> impl Iterator<Item = (u32, u32)> {
    let base = header(16);
    let count = header(17);
    (0..count).map(move |index| {
        let entry = base + index * RANGE_FIXED_BYTES;
        (read_u24(entry), read_u24(entry + SCALAR_BYTES))
    })
}

pub(crate) fn perl_decimal_ranges() -> RangeIter {
    range_iter(header(12), header(13))
}

pub(crate) fn perl_space_ranges() -> RangeIter {
    range_iter(header(14), header(15))
}

pub(crate) fn is_perl_word(value: u32) -> bool {
    let base = header(16);
    let mut lo = 0;
    let mut hi = header(17);
    while lo < hi {
        let mid = lo + (hi - lo) / 2;
        let entry = base + mid * RANGE_FIXED_BYTES;
        let start = read_u24(entry);
        let end = read_u24(entry + SCALAR_BYTES);
        if end < value {
            lo = mid + 1;
        } else if start > value {
            hi = mid;
        } else {
            return true;
        }
    }
    false
}

fn case_fold_partition_point(start: u32) -> usize {
    let base = header(18);
    let mut lo = 0;
    let mut hi = header(19);
    while lo < hi {
        let mid = lo + (hi - lo) / 2;
        let cp = read_u24(base + mid * CASE_FOLD_ENTRY_BYTES);
        if cp < start {
            lo = mid + 1;
        } else {
            hi = mid;
        }
    }
    lo
}

pub(crate) fn simple_fold_overlaps(start: u32, end: u32) -> bool {
    let count = header(19);
    let first = case_fold_partition_point(start);
    if first >= count {
        return false;
    }
    let cp = read_u24(header(18) + first * CASE_FOLD_ENTRY_BYTES);
    cp <= end
}

pub(crate) fn simple_fold_range(start: u32, end: u32, out: &mut Vec<u32>) {
    let base = header(18);
    let count = header(19);
    let vals_base = header(20);
    let first = case_fold_partition_point(start);
    for index in first..count {
        let entry = base + index * CASE_FOLD_ENTRY_BYTES;
        let cp = read_u24(entry);
        if cp > end {
            break;
        }
        let val_start = read_u16(entry + SCALAR_BYTES);
        let val_len = usize::from(BLOB[entry + SCALAR_BYTES + 2]);
        for i in 0..val_len {
            out.push(read_u24(vals_base + (val_start + i) * SCALAR_BYTES));
        }
    }
}
