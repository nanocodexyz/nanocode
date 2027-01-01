use std::str;

const DATA: &[u8] = include_bytes!("case_fold.bin");
const COUNT: usize = 1606;
const ENTRIES_BYTES: usize = COUNT * 6;
const ENTRIES: &[[u8; 6]] = DATA.split_at(ENTRIES_BYTES).0.as_chunks::<6>().0;
const POOL: &[u8] = DATA.split_at(ENTRIES_BYTES).1;

const fn entry_key(entry: &[u8; 6]) -> u32 {
    u32::from_le_bytes([entry[0], entry[1], entry[2], 0])
}

pub(super) fn case_fold(character: char) -> Option<&'static str> {
    let index = ENTRIES
        .binary_search_by_key(&u32::from(character), entry_key)
        .ok()?;
    let entry = ENTRIES[index];
    let start = usize::from(u16::from_le_bytes([entry[3], entry[4]]));
    let end = start + usize::from(entry[5]);
    Some(str::from_utf8(&POOL[start..end]).expect("case fold table contains valid utf-8"))
}
