use std::cmp::Ordering;

use super::{Encoding, Endian, Index, Variant};

const BLOB: &[u8] = include_bytes!("data.bin");

const SINGLE_BYTE_LEN: usize = 128;
const SINGLE_BYTE_BYTES: usize = SINGLE_BYTE_LEN * 2;
const LABEL_ENTRY_BYTES: usize = 4;
const INDEX_HEADER_START: usize = 44;
const INDEX_HEADER_BYTES: usize = 40;
const GB18030_RANGE_BYTES: usize = 8;

static ENCODINGS: [Encoding; 39] = [
    Encoding {
        name: "UTF-8",
        variant: Variant::Utf8,
    },
    Encoding {
        name: "IBM866",
        variant: Variant::SingleByte(0),
    },
    Encoding {
        name: "ISO-8859-2",
        variant: Variant::SingleByte(1),
    },
    Encoding {
        name: "ISO-8859-3",
        variant: Variant::SingleByte(2),
    },
    Encoding {
        name: "ISO-8859-4",
        variant: Variant::SingleByte(3),
    },
    Encoding {
        name: "ISO-8859-5",
        variant: Variant::SingleByte(4),
    },
    Encoding {
        name: "ISO-8859-6",
        variant: Variant::SingleByte(5),
    },
    Encoding {
        name: "ISO-8859-7",
        variant: Variant::SingleByte(6),
    },
    Encoding {
        name: "ISO-8859-8",
        variant: Variant::SingleByte(7),
    },
    Encoding {
        name: "ISO-8859-8-I",
        variant: Variant::SingleByte(7),
    },
    Encoding {
        name: "ISO-8859-10",
        variant: Variant::SingleByte(8),
    },
    Encoding {
        name: "ISO-8859-13",
        variant: Variant::SingleByte(9),
    },
    Encoding {
        name: "ISO-8859-14",
        variant: Variant::SingleByte(10),
    },
    Encoding {
        name: "ISO-8859-15",
        variant: Variant::SingleByte(11),
    },
    Encoding {
        name: "ISO-8859-16",
        variant: Variant::SingleByte(12),
    },
    Encoding {
        name: "KOI8-R",
        variant: Variant::SingleByte(13),
    },
    Encoding {
        name: "KOI8-U",
        variant: Variant::SingleByte(14),
    },
    Encoding {
        name: "macintosh",
        variant: Variant::SingleByte(15),
    },
    Encoding {
        name: "windows-874",
        variant: Variant::SingleByte(16),
    },
    Encoding {
        name: "windows-1250",
        variant: Variant::SingleByte(17),
    },
    Encoding {
        name: "windows-1251",
        variant: Variant::SingleByte(18),
    },
    Encoding {
        name: "windows-1252",
        variant: Variant::SingleByte(19),
    },
    Encoding {
        name: "windows-1253",
        variant: Variant::SingleByte(20),
    },
    Encoding {
        name: "windows-1254",
        variant: Variant::SingleByte(21),
    },
    Encoding {
        name: "windows-1255",
        variant: Variant::SingleByte(22),
    },
    Encoding {
        name: "windows-1256",
        variant: Variant::SingleByte(23),
    },
    Encoding {
        name: "windows-1257",
        variant: Variant::SingleByte(24),
    },
    Encoding {
        name: "windows-1258",
        variant: Variant::SingleByte(25),
    },
    Encoding {
        name: "x-mac-cyrillic",
        variant: Variant::SingleByte(26),
    },
    Encoding {
        name: "GBK",
        variant: Variant::Gb18030,
    },
    Encoding {
        name: "gb18030",
        variant: Variant::Gb18030,
    },
    Encoding {
        name: "Big5",
        variant: Variant::Big5,
    },
    Encoding {
        name: "EUC-JP",
        variant: Variant::EucJp,
    },
    Encoding {
        name: "ISO-2022-JP",
        variant: Variant::Iso2022Jp,
    },
    Encoding {
        name: "Shift_JIS",
        variant: Variant::ShiftJis,
    },
    Encoding {
        name: "EUC-KR",
        variant: Variant::EucKr,
    },
    Encoding {
        name: "UTF-16BE",
        variant: Variant::Utf16(Endian::Big),
    },
    Encoding {
        name: "UTF-16LE",
        variant: Variant::Utf16(Endian::Little),
    },
    Encoding {
        name: "x-user-defined",
        variant: Variant::UserDefined,
    },
];

pub(super) static UTF_8_ENCODING: &Encoding = &ENCODINGS[0];
pub(super) static UTF_16BE_ENCODING: &Encoding = &ENCODINGS[36];
pub(super) static UTF_16LE_ENCODING: &Encoding = &ENCODINGS[37];

fn read_u16(offset: usize) -> u16 {
    u16::from_le_bytes([BLOB[offset], BLOB[offset + 1]])
}

fn read_u32(offset: usize) -> u32 {
    u32::from_le_bytes([
        BLOB[offset],
        BLOB[offset + 1],
        BLOB[offset + 2],
        BLOB[offset + 3],
    ])
}

fn read_u64(offset: usize) -> u64 {
    u64::from_le_bytes([
        BLOB[offset],
        BLOB[offset + 1],
        BLOB[offset + 2],
        BLOB[offset + 3],
        BLOB[offset + 4],
        BLOB[offset + 5],
        BLOB[offset + 6],
        BLOB[offset + 7],
    ])
}

fn header(word: usize) -> usize {
    read_u32(word * 4) as usize
}

pub(super) fn single_byte_index(table: u8) -> [u16; SINGLE_BYTE_LEN] {
    let base = header(1) + usize::from(table) * SINGLE_BYTE_BYTES;
    std::array::from_fn(|index| read_u16(base + index * 2))
}

pub(super) fn encoding_for_label(trimmed: &[u8]) -> Option<&'static Encoding> {
    let str_base = header(7);
    let idx_base = header(9);
    let mut lo = 0;
    let mut hi = header(10);
    while lo < hi {
        let mid = lo + (hi - lo) / 2;
        let entry = idx_base + mid * LABEL_ENTRY_BYTES;
        let off = usize::from(read_u16(entry));
        let len = usize::from(BLOB[entry + 2]);
        let known = &BLOB[str_base + off..str_base + off + len];
        match known
            .iter()
            .copied()
            .cmp(trimmed.iter().map(u8::to_ascii_lowercase))
        {
            Ordering::Less => lo = mid + 1,
            Ordering::Greater => hi = mid,
            Ordering::Equal => return Some(&ENCODINGS[usize::from(BLOB[entry + 3])]),
        }
    }
    None
}

fn load_index(slot: usize) -> Index {
    let base = INDEX_HEADER_START + slot * INDEX_HEADER_BYTES;
    let field = |index: usize| read_u32(base + index * 4) as usize;
    let blocks_off = field(2);
    let blocks_len = field(3);
    let narrow_bases_off = field(4);
    let narrow_bases_len = field(5);
    let narrow_offsets_off = field(6);
    let narrow_offsets_len = field(7);
    let wide_off = field(8);
    let wide_len = field(9);
    Index {
        pointer_first: field(0),
        pointer_end: field(1),
        blocks: &BLOB[blocks_off..blocks_off + blocks_len],
        narrow_bases: &BLOB[narrow_bases_off..narrow_bases_off + narrow_bases_len],
        narrow_offsets: &BLOB[narrow_offsets_off..narrow_offsets_off + narrow_offsets_len],
        wide: &BLOB[wide_off..wide_off + wide_len],
    }
}

pub(super) fn big5_index() -> Index {
    load_index(0)
}

pub(super) fn euc_kr_index() -> Index {
    load_index(1)
}

pub(super) fn gb18030_index() -> Index {
    load_index(2)
}

pub(super) fn jis0208_index() -> Index {
    load_index(3)
}

pub(super) fn jis0212_index() -> Index {
    load_index(4)
}

pub(super) fn big5_astral_word(word_index: usize) -> u64 {
    read_u64(header(3) + word_index * 8)
}

pub(super) fn gb18030_range_code_point(pointer: usize) -> u32 {
    let base = header(5);
    let mut lo = 0;
    let mut hi = header(6);
    while lo < hi {
        let mid = lo + (hi - lo) / 2;
        let start = read_u32(base + mid * GB18030_RANGE_BYTES) as usize;
        if start <= pointer {
            lo = mid + 1;
        } else {
            hi = mid;
        }
    }
    assert!(lo > 0, "gb18030 ranges start at pointer 0");
    let entry = base + (lo - 1) * GB18030_RANGE_BYTES;
    let start = read_u32(entry) as usize;
    let code_point = read_u32(entry + 4);
    code_point + (pointer - start) as u32
}
