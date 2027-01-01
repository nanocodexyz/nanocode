use super::table::Table;

const BLOB: &[u8] = include_bytes!("mappings_jp.bin");

pub(super) const JISX0208_DECMAP: Table = Table {
    blob: BLOB,
    index: 0,
};
pub(super) const JISX0212_DECMAP: Table = Table {
    blob: BLOB,
    index: 1,
};
pub(super) const JISXCOMMON_ENCMAP: Table = Table {
    blob: BLOB,
    index: 2,
};
pub(super) const CP932EXT_DECMAP: Table = Table {
    blob: BLOB,
    index: 3,
};
pub(super) const CP932EXT_ENCMAP: Table = Table {
    blob: BLOB,
    index: 4,
};
pub(super) const JISX0213_1_BMP_DECMAP: Table = Table {
    blob: BLOB,
    index: 5,
};
pub(super) const JISX0213_2_BMP_DECMAP: Table = Table {
    blob: BLOB,
    index: 6,
};
pub(super) const JISX0213_BMP_ENCMAP: Table = Table {
    blob: BLOB,
    index: 7,
};
pub(super) const JISX0213_1_EMP_DECMAP: Table = Table {
    blob: BLOB,
    index: 8,
};
pub(super) const JISX0213_2_EMP_DECMAP: Table = Table {
    blob: BLOB,
    index: 9,
};
pub(super) const JISX0213_EMP_ENCMAP: Table = Table {
    blob: BLOB,
    index: 10,
};
