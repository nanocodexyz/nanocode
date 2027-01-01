use std::sync::OnceLock;

const DATA: &[u8] = include_bytes!("entities.bin");

pub(super) fn lookup(name: &str) -> Option<&'static str> {
    static TABLE: OnceLock<Vec<(&'static str, &'static str)>> = OnceLock::new();
    let entries = TABLE.get_or_init(|| {
        let mut out = Vec::with_capacity(2231);
        let mut rest = DATA;
        while let Some((&[k, v], tail)) = rest.split_first_chunk::<2>() {
            let (key, tail) = tail.split_at(usize::from(k));
            let (val, tail) = tail.split_at(usize::from(v));
            out.push((
                core::str::from_utf8(key).expect("utf8"),
                core::str::from_utf8(val).expect("utf8"),
            ));
            rest = tail;
        }
        out
    });
    entries
        .binary_search_by_key(&name, |&(key, _)| key)
        .ok()
        .map(|index| entries[index].1)
}
