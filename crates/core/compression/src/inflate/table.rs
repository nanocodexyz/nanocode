use std::sync::LazyLock;

pub(super) const CODE_BITS_MAX: usize = 15;
pub(super) const OP_LITERAL: u8 = 0;
pub(super) const OP_END_OF_BLOCK: u8 = 32;
pub(super) const OP_INVALID: u8 = 64;
pub(super) const OP_EXTRA_BITS_MASK: u8 = 15;
pub(super) const CODE_LENGTH_CODES: usize = 19;
pub(super) const CODE_LENGTH_ROOT_BITS: usize = 7;
pub(super) const CODE_LENGTH_TABLE_ENTRIES: usize = 1 << CODE_LENGTH_ROOT_BITS;
pub(super) const LENGTH_ROOT_BITS: usize = 10;
pub(super) const LENGTH_TABLE_ENTRIES: usize = 1332;
pub(super) const DISTANCE_ROOT_BITS: usize = 9;
pub(super) const DISTANCE_TABLE_ENTRIES: usize = 592;
pub(super) const FIXED_LENGTH_ROOT_BITS: usize = 9;
pub(super) const FIXED_DISTANCE_ROOT_BITS: usize = 5;
pub(super) const END_OF_BLOCK: usize = 256;
pub(super) const CODE_LENGTHS_CAPACITY: usize = 320;
pub(super) const WORK_ENTRIES: usize = 288;

const LENGTH_BASE: [u16; 31] = [
    3, 4, 5, 6, 7, 8, 9, 10, 11, 13, 15, 17, 19, 23, 27, 31, 35, 43, 51, 59, 67, 83, 99, 115, 131,
    163, 195, 227, 258, 0, 0,
];
const LENGTH_OPS: [u8; 31] = [
    16, 16, 16, 16, 16, 16, 16, 16, 17, 17, 17, 17, 18, 18, 18, 18, 19, 19, 19, 19, 20, 20, 20, 20,
    21, 21, 21, 21, 16, 77, 202,
];
const DISTANCE_BASE: [u16; 32] = [
    1, 2, 3, 4, 5, 7, 9, 13, 17, 25, 33, 49, 65, 97, 129, 193, 257, 385, 513, 769, 1025, 1537,
    2049, 3073, 4097, 6145, 8193, 12289, 16385, 24577, 0, 0,
];
const DISTANCE_OPS: [u8; 32] = [
    16, 16, 16, 16, 17, 17, 18, 18, 19, 19, 20, 20, 21, 21, 22, 22, 23, 23, 24, 24, 25, 25, 26, 26,
    27, 27, 28, 28, 29, 29, 64, 64,
];

pub(super) static FIXED_LENGTHS: LazyLock<[Code; 1 << FIXED_LENGTH_ROOT_BITS]> =
    LazyLock::new(fixed_lengths);
pub(super) static FIXED_DISTANCES: LazyLock<[Code; 1 << FIXED_DISTANCE_ROOT_BITS]> =
    LazyLock::new(fixed_distances);

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(super) struct Code {
    pub(super) op: u8,
    pub(super) bits: u8,
    pub(super) value: u16,
}

impl Code {
    pub(super) const EMPTY: Self = Self {
        op: 0,
        bits: 0,
        value: 0,
    };

    #[inline(always)]
    pub(super) const fn is_subtable(self) -> bool {
        self.op != OP_LITERAL && self.op & 0xF0 == 0
    }
}

#[derive(Clone, Copy)]
pub(super) enum CodeKind {
    CodeLengths,
    Lengths,
    Distances,
}

impl CodeKind {
    const fn entry(self, symbol: u16, bits: u8) -> Code {
        let first_base = match self {
            Self::CodeLengths => CODE_LENGTH_CODES as u16 + 1,
            Self::Lengths => END_OF_BLOCK as u16 + 1,
            Self::Distances => 0,
        };
        if symbol >= first_base {
            let idx = (symbol - first_base) as usize;
            let (op, value) = match self {
                Self::CodeLengths => panic!("code length symbols are all literals"),
                Self::Lengths => (LENGTH_OPS[idx], LENGTH_BASE[idx]),
                Self::Distances => (DISTANCE_OPS[idx], DISTANCE_BASE[idx]),
            };
            Code { op, bits, value }
        } else if symbol + 1 < first_base {
            Code {
                op: OP_LITERAL,
                bits,
                value: symbol,
            }
        } else {
            Code {
                op: OP_INVALID | OP_END_OF_BLOCK,
                bits,
                value: 0,
            }
        }
    }
}

pub(super) const fn build(
    kind: CodeKind,
    lengths: &[u16],
    table: &mut [Code],
    root_bits: usize,
    work: &mut [u16],
) -> Option<usize> {
    let mut count = [0u16; CODE_BITS_MAX + 1];
    let mut min = CODE_BITS_MAX;
    let mut max = 0;
    let mut sym = 0;
    while sym < lengths.len() {
        let len = lengths[sym] as usize;
        if len > 0 {
            count[len] += 1;
            if len > max {
                max = len;
            }
            if len < min {
                min = len;
            }
        }
        sym += 1;
    }
    if max == 0 {
        let empty = Code {
            op: OP_INVALID,
            bits: 1,
            value: 0,
        };
        table[0] = empty;
        table[1] = empty;
        return Some(1);
    }
    let root = if root_bits < min {
        min
    } else if root_bits > max {
        max
    } else {
        root_bits
    };
    let mut left: u32 = 1;
    let mut len = 1;
    while len <= CODE_BITS_MAX {
        left <<= 1;
        if left < count[len] as u32 {
            return None;
        }
        left -= count[len] as u32;
        len += 1;
    }
    if left > 0 && (matches!(kind, CodeKind::CodeLengths) || max != 1) {
        return None;
    }
    let mut offsets = [0u16; CODE_BITS_MAX + 1];
    let mut len = 1;
    while len < CODE_BITS_MAX {
        offsets[len + 1] = offsets[len] + count[len];
        len += 1;
    }
    let mut sym = 0;
    while sym < lengths.len() {
        let len = lengths[sym] as usize;
        if len != 0 {
            work[offsets[len] as usize] = sym as u16;
            offsets[len] += 1;
        }
        sym += 1;
    }
    let mut used = 1usize << root;
    if used > table.len() {
        return None;
    }
    let mask = used - 1;
    let mut huff = 0usize;
    let mut rev: u32 = 0;
    let mut idx = 0;
    let mut len = min;
    let mut next = 0;
    let mut curr = root;
    let mut drop = 0;
    let mut low = usize::MAX;
    loop {
        let here = kind.entry(work[idx], (len - drop) as u8);
        let inc = 1usize << (len - drop);
        let entries = 1usize << curr;
        let mut pos = entries;
        while pos > 0 {
            pos -= inc;
            table[next + (huff >> drop) + pos] = here;
        }
        rev = rev.wrapping_add((1u32 << 31) >> (len - 1));
        huff = rev.reverse_bits() as usize;
        idx += 1;
        count[len] -= 1;
        if count[len] == 0 {
            if len == max {
                break;
            }
            len = lengths[work[idx] as usize] as usize;
        }
        if len > root && (huff & mask) != low {
            if drop == 0 {
                drop = root;
            }
            next += entries;
            curr = len - drop;
            let mut rem: i32 = 1 << curr;
            while curr + drop < max {
                rem -= count[curr + drop] as i32;
                if rem <= 0 {
                    break;
                }
                curr += 1;
                rem <<= 1;
            }
            used += 1 << curr;
            if used > table.len() {
                return None;
            }
            low = huff & mask;
            table[low] = Code {
                op: curr as u8,
                bits: root as u8,
                value: next as u16,
            };
        }
    }
    if huff != 0 {
        table[next + huff] = Code {
            op: OP_INVALID,
            bits: (len - drop) as u8,
            value: 0,
        };
    }
    Some(root)
}

const fn fixed_lengths() -> [Code; 1 << FIXED_LENGTH_ROOT_BITS] {
    let mut lengths = [0u16; 288];
    let mut i = 0;
    while i < 288 {
        lengths[i] = if i < 144 {
            8
        } else if i < 256 {
            9
        } else if i < 280 {
            7
        } else {
            8
        };
        i += 1;
    }
    let mut table = [Code::EMPTY; 1 << FIXED_LENGTH_ROOT_BITS];
    let mut work = [0u16; WORK_ENTRIES];
    assert!(matches!(
        build(
            CodeKind::Lengths,
            &lengths,
            &mut table,
            FIXED_LENGTH_ROOT_BITS,
            &mut work
        ),
        Some(FIXED_LENGTH_ROOT_BITS)
    ));
    table
}

const fn fixed_distances() -> [Code; 1 << FIXED_DISTANCE_ROOT_BITS] {
    let lengths = [5u16; 32];
    let mut table = [Code::EMPTY; 1 << FIXED_DISTANCE_ROOT_BITS];
    let mut work = [0u16; WORK_ENTRIES];
    assert!(matches!(
        build(
            CodeKind::Distances,
            &lengths,
            &mut table,
            FIXED_DISTANCE_ROOT_BITS,
            &mut work
        ),
        Some(FIXED_DISTANCE_ROOT_BITS)
    ));
    table
}
