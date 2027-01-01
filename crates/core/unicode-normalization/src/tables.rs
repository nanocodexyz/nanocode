const DATA: &[u8] = include_bytes!("tables.bin");

pub(crate) const CANONICAL_UNMAPPED_STARTER_BELOW: char = '\u{00C0}';
pub(crate) const COMPATIBILITY_UNMAPPED_STARTER_BELOW: char = '\u{00A0}';
pub(crate) const COMBINING_CLASS_BLOCK_BITS: u32 = 5;

const fn section(start: usize, len: usize) -> &'static [u8] {
    DATA.split_at(start).1.split_at(len).0
}

pub(crate) const COMBINING_CLASS_BLOCKS: &[u8] = section(0, 3915);
pub(crate) const COMBINING_CLASSES: &[u8] = section(3915, 4416);
const CANONICAL_DECOMPOSITIONS: &[[u8; 6]] = section(8331, 12486).as_chunks::<6>().0;
const CANONICAL_DECOMPOSITION_CHARACTERS: &[[u8; 3]] = section(20817, 10350).as_chunks::<3>().0;
const COMPATIBILITY_DECOMPOSITIONS: &[[u8; 6]] = section(31167, 23094).as_chunks::<6>().0;
const COMPATIBILITY_DECOMPOSITION_CHARACTERS: &[[u8; 3]] = section(54261, 17316).as_chunks::<3>().0;
const COMPOSITION_SECONDS: &[[u8; 6]] = section(71577, 432).as_chunks::<6>().0;
const COMPOSITION_FIRSTS: &[[u8; 6]] = section(72009, 5766).as_chunks::<6>().0;

const fn read_u24(bytes: [u8; 3]) -> u32 {
    u32::from_le_bytes([bytes[0], bytes[1], bytes[2], 0])
}

const fn read_char(bytes: [u8; 3]) -> char {
    char::from_u32(read_u24(bytes)).expect("table contains valid Unicode scalar values")
}

const fn range_key(entry: &[u8; 6]) -> u32 {
    read_u24([entry[0], entry[1], entry[2]])
}

const fn range_bounds(entry: [u8; 6]) -> (usize, usize) {
    let start = u16::from_le_bytes([entry[3], entry[4]]) as usize;
    let len = entry[5] as usize;
    (start, start + len)
}

pub(crate) struct CharSlice(&'static [[u8; 3]]);

impl Iterator for CharSlice {
    type Item = char;

    fn next(&mut self) -> Option<char> {
        let (&first, rest) = self.0.split_first()?;
        self.0 = rest;
        Some(read_char(first))
    }
}

fn lookup_decomposition(
    table: &'static [[u8; 6]],
    characters: &'static [[u8; 3]],
    character: char,
) -> Option<CharSlice> {
    let row = table
        .binary_search_by_key(&u32::from(character), range_key)
        .ok()?;
    let (start, end) = range_bounds(table[row]);
    Some(CharSlice(&characters[start..end]))
}

pub(crate) fn canonical_decomposition(character: char) -> Option<CharSlice> {
    lookup_decomposition(
        CANONICAL_DECOMPOSITIONS,
        CANONICAL_DECOMPOSITION_CHARACTERS,
        character,
    )
}

pub(crate) fn compatibility_decomposition(character: char) -> Option<CharSlice> {
    lookup_decomposition(
        COMPATIBILITY_DECOMPOSITIONS,
        COMPATIBILITY_DECOMPOSITION_CHARACTERS,
        character,
    )
}

pub(crate) fn compose_pair(first: char, second: char) -> Option<char> {
    let row = COMPOSITION_SECONDS
        .binary_search_by_key(&u32::from(second), range_key)
        .ok()?;
    let (start, end) = range_bounds(COMPOSITION_SECONDS[row]);
    let firsts = &COMPOSITION_FIRSTS[start..end];
    let column = firsts
        .binary_search_by_key(&u32::from(first), range_key)
        .ok()?;
    let entry = firsts[column];
    Some(read_char([entry[3], entry[4], entry[5]]))
}
