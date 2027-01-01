use super::table::Table;

const BLOB: &[u8] = include_bytes!("mappings_tw.bin");

pub(super) const BIG5_DECMAP: Table = Table {
    blob: BLOB,
    index: 0,
};
pub(super) const BIG5_ENCMAP: Table = Table {
    blob: BLOB,
    index: 1,
};
pub(super) const CP950EXT_DECMAP: Table = Table {
    blob: BLOB,
    index: 2,
};
pub(super) const CP950EXT_ENCMAP: Table = Table {
    blob: BLOB,
    index: 3,
};
