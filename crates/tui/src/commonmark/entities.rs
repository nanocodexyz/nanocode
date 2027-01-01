use std::cmp::Ordering;
use std::str;

const DATA: &[u8] = include_bytes!("entities.bin");
const COUNT: usize = 2125;
const OFFSETS_BYTES: usize = (COUNT + 1) * 2;
const OFFSETS: &[[u8; 2]] = DATA.split_at(OFFSETS_BYTES).0.as_chunks::<2>().0;
const POOL: &[u8] = DATA.split_at(OFFSETS_BYTES).1;

const fn offset(index: usize) -> usize {
    u16::from_le_bytes(OFFSETS[index]) as usize
}

pub(super) fn entity(name: &[u8]) -> Option<&'static str> {
    let mut low = 0;
    let mut high = COUNT;
    while low < high {
        let mid = low + (high - low) / 2;
        let record = &POOL[offset(mid)..offset(mid + 1)];
        let key_len = usize::from(record[0]);
        let key = &record[1..1 + key_len];
        match key.cmp(name) {
            Ordering::Less => low = mid + 1,
            Ordering::Greater => high = mid,
            Ordering::Equal => {
                return Some(
                    str::from_utf8(&record[1 + key_len..])
                        .expect("entity table contains valid utf-8"),
                );
            }
        }
    }
    None
}
