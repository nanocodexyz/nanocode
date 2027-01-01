use super::table::Table;

const BLOB: &[u8] = include_bytes!("mappings_kr.bin");

pub(super) const KSX1001_DECMAP: Table = Table {
    blob: BLOB,
    index: 0,
};
pub(super) const CP949EXT_DECMAP: Table = Table {
    blob: BLOB,
    index: 1,
};
pub(super) const CP949_ENCMAP: Table = Table {
    blob: BLOB,
    index: 2,
};
