use super::table::{Table, section};

const BLOB: &[u8] = include_bytes!("mappings_hk.bin");

pub(super) const BIG5HKSCS_DECMAP: Table = Table {
    blob: BLOB,
    index: 0,
};
pub(super) const BIG5HKSCS_BMP_ENCMAP: Table = Table {
    blob: BLOB,
    index: 1,
};
pub(super) const BIG5HKSCS_NONBMP_ENCMAP: Table = Table {
    blob: BLOB,
    index: 2,
};

pub(super) fn phint_0() -> &'static [u8] {
    section(BLOB, 3)
}

pub(super) fn phint_12130() -> &'static [u8] {
    section(BLOB, 4)
}

pub(super) fn phint_21924() -> &'static [u8] {
    section(BLOB, 5)
}
