const DATA: &[u8] = include_bytes!("unicode.bin");

const WORD_OFFSET: usize = 0;
const WORD_BYTES: usize = 795 * 6;
const LETTER_OFFSET: usize = WORD_OFFSET + WORD_BYTES;
const LETTER_BYTES: usize = 1426;
const UPPERCASE_LETTER_OFFSET: usize = LETTER_OFFSET + LETTER_BYTES;
const UPPERCASE_LETTER_BYTES: usize = 1325;
const LOWERCASE_LETTER_OFFSET: usize = UPPERCASE_LETTER_OFFSET + UPPERCASE_LETTER_BYTES;
const LOWERCASE_LETTER_BYTES: usize = 1348;
const TITLECASE_LETTER_OFFSET: usize = LOWERCASE_LETTER_OFFSET + LOWERCASE_LETTER_BYTES;
const TITLECASE_LETTER_BYTES: usize = 22;
const OTHER_LETTER_OFFSET: usize = TITLECASE_LETTER_OFFSET + TITLECASE_LETTER_BYTES;
const OTHER_LETTER_BYTES: usize = 1130;
const MARK_OFFSET: usize = OTHER_LETTER_OFFSET + OTHER_LETTER_BYTES;
const MARK_BYTES: usize = 694;
const NUMBER_OFFSET: usize = MARK_OFFSET + MARK_BYTES;
const NUMBER_BYTES: usize = 356;
const DECIMAL_NUMBER_OFFSET: usize = NUMBER_OFFSET + NUMBER_BYTES;
const DECIMAL_NUMBER_BYTES: usize = 186;
const LETTER_NUMBER_OFFSET: usize = DECIMAL_NUMBER_OFFSET + DECIMAL_NUMBER_BYTES;
const LETTER_NUMBER_BYTES: usize = 34;
const SYMBOL_OFFSET: usize = LETTER_NUMBER_OFFSET + LETTER_NUMBER_BYTES;
const SYMBOL_BYTES: usize = 545;
const MATH_SYMBOL_OFFSET: usize = SYMBOL_OFFSET + SYMBOL_BYTES;
const MATH_SYMBOL_BYTES: usize = 149;
const OTHER_SYMBOL_OFFSET: usize = MATH_SYMBOL_OFFSET + MATH_SYMBOL_BYTES;
const OTHER_SYMBOL_BYTES: usize = 438;
const WHITE_SPACE_OFFSET: usize = OTHER_SYMBOL_OFFSET + OTHER_SYMBOL_BYTES;
const WHITE_SPACE_BYTES: usize = 23;
const CASE_FOLD_OFFSET: usize = WHITE_SPACE_OFFSET + WHITE_SPACE_BYTES;
const CASE_FOLD_BYTES: usize = 1557 * 6;
const CASE_FOLD_EXTRA_OFFSET: usize = CASE_FOLD_OFFSET + CASE_FOLD_BYTES;
const CASE_FOLD_EXTRA_BYTES: usize = 224 * 3;
const TOTAL_BYTES: usize = CASE_FOLD_EXTRA_OFFSET + CASE_FOLD_EXTRA_BYTES;

const _: () = assert!(DATA.len() == TOTAL_BYTES);

const FOLD_TWO_TAG: u8 = 2;
const FOLD_THREE_TAG: u8 = 3;

const fn section(start: usize, len: usize) -> &'static [u8] {
    DATA.split_at(start).1.split_at(len).0
}

const WORD_RANGES: &[[u8; 6]] = section(WORD_OFFSET, WORD_BYTES).as_chunks::<6>().0;
const CASE_FOLD_ENTRIES: &[[u8; 6]] = section(CASE_FOLD_OFFSET, CASE_FOLD_BYTES)
    .as_chunks::<6>()
    .0;
const CASE_FOLD_EXTRA: &[[u8; 3]] = section(CASE_FOLD_EXTRA_OFFSET, CASE_FOLD_EXTRA_BYTES)
    .as_chunks::<3>()
    .0;

#[derive(Clone, Copy)]
pub(super) enum RangeTable {
    Fixed(&'static [[u8; 6]]),
    Varint { bytes: &'static [u8], len: usize },
}

const fn varint_table(offset: usize, bytes: usize, len: usize) -> RangeTable {
    RangeTable::Varint {
        bytes: section(offset, bytes),
        len,
    }
}

pub(super) const WORD: RangeTable = RangeTable::Fixed(WORD_RANGES);
pub(super) const LETTER: RangeTable = varint_table(LETTER_OFFSET, LETTER_BYTES, 677);
pub(super) const UPPERCASE_LETTER: RangeTable =
    varint_table(UPPERCASE_LETTER_OFFSET, UPPERCASE_LETTER_BYTES, 651);
pub(super) const LOWERCASE_LETTER: RangeTable =
    varint_table(LOWERCASE_LETTER_OFFSET, LOWERCASE_LETTER_BYTES, 662);
pub(super) const TITLECASE_LETTER: RangeTable =
    varint_table(TITLECASE_LETTER_OFFSET, TITLECASE_LETTER_BYTES, 10);
pub(super) const OTHER_LETTER: RangeTable =
    varint_table(OTHER_LETTER_OFFSET, OTHER_LETTER_BYTES, 528);
pub(super) const MARK: RangeTable = varint_table(MARK_OFFSET, MARK_BYTES, 321);
pub(super) const NUMBER: RangeTable = varint_table(NUMBER_OFFSET, NUMBER_BYTES, 144);
pub(super) const DECIMAL_NUMBER: RangeTable =
    varint_table(DECIMAL_NUMBER_OFFSET, DECIMAL_NUMBER_BYTES, 71);
pub(super) const LETTER_NUMBER: RangeTable =
    varint_table(LETTER_NUMBER_OFFSET, LETTER_NUMBER_BYTES, 12);
pub(super) const SYMBOL: RangeTable = varint_table(SYMBOL_OFFSET, SYMBOL_BYTES, 236);
pub(super) const MATH_SYMBOL: RangeTable = varint_table(MATH_SYMBOL_OFFSET, MATH_SYMBOL_BYTES, 65);
pub(super) const OTHER_SYMBOL: RangeTable =
    varint_table(OTHER_SYMBOL_OFFSET, OTHER_SYMBOL_BYTES, 187);
pub(super) const WHITE_SPACE: RangeTable = varint_table(WHITE_SPACE_OFFSET, WHITE_SPACE_BYTES, 10);

pub(super) const TURKIC_UNFOLDS: &[u32] = &[0x0049, 0x0130];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Fold {
    One([u32; 1]),
    Two([u32; 2]),
    Three([u32; 3]),
}

impl Fold {
    pub(super) const fn as_slice(&self) -> &[u32] {
        match self {
            Self::One(codes) => codes,
            Self::Two(codes) => codes,
            Self::Three(codes) => codes,
        }
    }
}

pub(super) enum RangeIter {
    Fixed(std::slice::Iter<'static, [u8; 6]>),
    Varint {
        bytes: &'static [u8],
        remaining: usize,
        prev_end: Option<u32>,
    },
}

impl IntoIterator for RangeTable {
    type Item = (u32, u32);
    type IntoIter = RangeIter;

    fn into_iter(self) -> Self::IntoIter {
        match self {
            Self::Fixed(entries) => RangeIter::Fixed(entries.iter()),
            Self::Varint { bytes, len } => RangeIter::Varint {
                bytes,
                remaining: len,
                prev_end: None,
            },
        }
    }
}

impl Iterator for RangeIter {
    type Item = (u32, u32);

    fn next(&mut self) -> Option<Self::Item> {
        match self {
            Self::Fixed(iter) => iter.next().copied().map(range_entry),
            Self::Varint {
                bytes,
                remaining,
                prev_end,
            } => {
                if *remaining == 0 {
                    return None;
                }
                *remaining -= 1;
                let gap = read_varint(bytes);
                let span = read_varint(bytes);
                let start = match *prev_end {
                    None => gap,
                    Some(previous) => previous + 1 + gap,
                };
                let end = start + span;
                *prev_end = Some(end);
                Some((start, end))
            }
        }
    }

    fn size_hint(&self) -> (usize, Option<usize>) {
        let len = match self {
            Self::Fixed(iter) => iter.len(),
            Self::Varint { remaining, .. } => *remaining,
        };
        (len, Some(len))
    }
}

impl ExactSizeIterator for RangeIter {}

const fn read_u24(bytes: [u8; 3]) -> u32 {
    u32::from_le_bytes([bytes[0], bytes[1], bytes[2], 0])
}

const fn range_entry(entry: [u8; 6]) -> (u32, u32) {
    (
        read_u24([entry[0], entry[1], entry[2]]),
        read_u24([entry[3], entry[4], entry[5]]),
    )
}

fn read_varint(bytes: &mut &'static [u8]) -> u32 {
    let mut value = 0_u32;
    let mut shift = 0_u32;
    while let Some((&byte, rest)) = bytes.split_first() {
        *bytes = rest;
        value |= u32::from(byte & 0x7F) << shift;
        if byte & 0x80 == 0 {
            return value;
        }
        shift += 7;
    }
    unreachable!("truncated varint in unicode.bin")
}

pub(super) fn contains_word(code: u32) -> bool {
    let index = WORD_RANGES.partition_point(|&entry| range_entry(entry).1 < code);
    WORD_RANGES
        .get(index)
        .is_some_and(|&entry| range_entry(entry).0 <= code)
}

const fn fold_key(entry: &[u8; 6]) -> u32 {
    read_u24([entry[0], entry[1], entry[2]])
}

const fn decode_fold(entry: [u8; 6]) -> Fold {
    let tag = entry[5] >> 6;
    if tag == 0 {
        return Fold::One([read_u24([entry[3], entry[4], entry[5]])]);
    }
    let start = u16::from_le_bytes([entry[3], entry[4]]) as usize;
    match tag {
        FOLD_TWO_TAG => Fold::Two([
            read_u24(CASE_FOLD_EXTRA[start]),
            read_u24(CASE_FOLD_EXTRA[start + 1]),
        ]),
        FOLD_THREE_TAG => Fold::Three([
            read_u24(CASE_FOLD_EXTRA[start]),
            read_u24(CASE_FOLD_EXTRA[start + 1]),
            read_u24(CASE_FOLD_EXTRA[start + 2]),
        ]),
        _ => panic!("invalid case folding entry tag"),
    }
}

pub(super) fn case_fold(code: u32) -> Option<Fold> {
    let index = CASE_FOLD_ENTRIES
        .binary_search_by_key(&code, fold_key)
        .ok()?;
    Some(decode_fold(CASE_FOLD_ENTRIES[index]))
}

pub(super) fn case_foldings() -> impl Iterator<Item = (u32, Fold)> {
    CASE_FOLD_ENTRIES
        .iter()
        .map(|&entry| (fold_key(&entry), decode_fold(entry)))
}
