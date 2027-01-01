use alloc::vec::Vec;

use super::{Bits, DecodeError, low_mask};

const ROOT_BITS: u32 = 8;
const ROOT_ENTRIES: usize = 1 << ROOT_BITS;
pub(super) const CODE_LENGTH_MAX: u32 = 15;
const LENGTH_HIST: usize = CODE_LENGTH_MAX as usize + 1;
const ALPHABET_MAX: usize = 704;
const CODE_LEN_ORDER: [u8; 18] = [1, 2, 3, 4, 0, 5, 17, 6, 16, 7, 8, 9, 10, 11, 12, 13, 14, 15];
const CODE_LEN_PREFIX_LEN: [u8; 16] = [2, 2, 2, 3, 2, 2, 2, 4, 2, 2, 2, 3, 2, 2, 2, 4];
const CODE_LEN_PREFIX_VAL: [u8; 16] = [0, 4, 3, 2, 0, 4, 3, 1, 0, 4, 3, 2, 0, 4, 3, 5];

#[derive(Clone, Copy, Default)]
pub(super) struct Entry {
    pub(super) length: u8,
    pub(super) value: u16,
}

#[inline(always)]
pub(super) fn decode_at(tables: &[Entry], tree: usize, word: u64) -> (u16, u32) {
    let root = tables[tree + (word as usize & (ROOT_ENTRIES - 1))];
    let len = u32::from(root.length);
    if len <= ROOT_BITS {
        return (root.value, len);
    }
    let idx =
        tree + usize::from(root.value) + ((word >> ROOT_BITS) & low_mask(len - ROOT_BITS)) as usize;
    let entry = tables[idx];
    (entry.value, ROOT_BITS + u32::from(entry.length))
}

const fn reverse(code: u32, len: u32) -> u32 {
    code.reverse_bits() >> (u32::BITS - len)
}

fn fill_entries(slice: &mut [Entry], rev_code: usize, bits: u32, entry: Entry) {
    let mut idx = rev_code;
    while idx < slice.len() {
        slice[idx] = entry;
        idx += 1 << bits;
    }
}

fn build_single(tables: &mut Vec<Entry>, symbol: u16) -> u32 {
    let start = tables.len();
    tables.resize(
        start + ROOT_ENTRIES,
        Entry {
            length: 0,
            value: symbol,
        },
    );
    start as u32
}

fn build(tables: &mut Vec<Entry>, hist: &[u16; LENGTH_HIST], sorted: &[u16]) -> u32 {
    let start = tables.len();
    tables.resize(start + ROOT_ENTRIES, Entry::default());
    let (mut code, mut next) = (0u32, 0usize);
    for len in 1..=ROOT_BITS {
        for _ in 0..hist[len as usize] {
            let entry = Entry {
                length: len as u8,
                value: sorted[next],
            };
            next += 1;
            fill_entries(
                &mut tables[start..start + ROOT_ENTRIES],
                reverse(code, len) as usize,
                len,
                entry,
            );
            code += 1;
        }
        code <<= 1;
    }
    let mut remaining = *hist;
    let (mut cur_prefix, mut sub_start, mut sub_entries) = (u32::MAX, 0usize, 0usize);
    for len in ROOT_BITS + 1..=CODE_LENGTH_MAX {
        let low = len - ROOT_BITS;
        for _ in 0..hist[len as usize] {
            let prefix = code >> low;
            if prefix != cur_prefix {
                cur_prefix = prefix;
                let (mut l, mut left) = (len, 1i32 << low);
                while l < CODE_LENGTH_MAX {
                    left -= i32::from(remaining[l as usize]);
                    if left <= 0 {
                        break;
                    }
                    l += 1;
                    left <<= 1;
                }
                let sub_bits = l - ROOT_BITS;
                sub_start = tables.len() - start;
                sub_entries = 1 << sub_bits;
                tables.resize(tables.len() + sub_entries, Entry::default());
                tables[start + reverse(prefix, ROOT_BITS) as usize] = Entry {
                    length: (ROOT_BITS + sub_bits) as u8,
                    value: sub_start as u16,
                };
            }
            let entry = Entry {
                length: low as u8,
                value: sorted[next],
            };
            next += 1;
            fill_entries(
                &mut tables[start + sub_start..start + sub_start + sub_entries],
                reverse(code & low_mask(low) as u32, low) as usize,
                low,
                entry,
            );
            remaining[len as usize] -= 1;
            code += 1;
        }
        code <<= 1;
    }
    start as u32
}

fn build_from_lengths(tables: &mut Vec<Entry>, lengths: &[u8]) -> u32 {
    let mut hist = [0u16; LENGTH_HIST];
    for &l in lengths {
        hist[usize::from(l)] += 1;
    }
    hist[0] = 0;
    let mut offsets = [0usize; LENGTH_HIST];
    for l in 1..LENGTH_HIST - 1 {
        offsets[l + 1] = offsets[l] + usize::from(hist[l]);
    }
    let mut sorted = [0u16; ALPHABET_MAX];
    for (sym, &l) in lengths.iter().enumerate() {
        if l != 0 {
            let slot = &mut offsets[usize::from(l)];
            sorted[*slot] = sym as u16;
            *slot += 1;
        }
    }
    build(tables, &hist, &sorted[..offsets[LENGTH_HIST - 1]])
}

pub(super) fn read_code(
    bits: &mut Bits<'_>,
    alpha: u32,
    tables: &mut Vec<Entry>,
) -> Result<Option<u32>, DecodeError> {
    let Some(kind) = bits.try_read(2) else {
        return Ok(None);
    };
    if kind == 1 {
        let Some(count_bits) = bits.try_read(2) else {
            return Ok(None);
        };
        let count = count_bits as usize + 1;
        let width = u32::BITS - (alpha - 1).leading_zeros();
        let mut syms = [0u16; 4];
        for slot in &mut syms[..count] {
            let Some(sym) = bits.try_read(width) else {
                return Ok(None);
            };
            if sym >= alpha {
                return Err(DecodeError::SimpleCodeSymbolTooLarge);
            }
            *slot = sym as u16;
        }
        for i in 0..count {
            if syms[i + 1..count].contains(&syms[i]) {
                return Err(DecodeError::SimpleCodeDuplicateSymbol);
            }
        }
        let select = if count == 4 {
            let Some(s) = bits.try_read(1) else {
                return Ok(None);
            };
            s == 1
        } else {
            false
        };
        let lens: &[u8] = match (count, select) {
            (1, _) => return Ok(Some(build_single(tables, syms[0]))),
            (2, _) => &[1, 1],
            (3, _) => &[1, 2, 2],
            (_, false) => &[2, 2, 2, 2],
            (_, true) => &[1, 2, 3, 3],
        };
        let mut pairs = [(0u8, 0u16); 4];
        let mut hist = [0u16; LENGTH_HIST];
        for i in 0..count {
            pairs[i] = (lens[i], syms[i]);
            hist[usize::from(lens[i])] += 1;
        }
        pairs[..count].sort_unstable();
        let sorted = [pairs[0].1, pairs[1].1, pairs[2].1, pairs[3].1];
        return Ok(Some(build(tables, &hist, &sorted[..count])));
    }
    let mut cl_lens = [0u8; 18];
    let (mut space, mut codes) = (32u32, 0u32);
    for &sym in &CODE_LEN_ORDER[kind as usize..] {
        bits.refill();
        let peek = bits.peek(4) as usize;
        let len = u32::from(CODE_LEN_PREFIX_LEN[peek]);
        if len > bits.count {
            return Ok(None);
        }
        bits.consume(len);
        let val = CODE_LEN_PREFIX_VAL[peek];
        cl_lens[usize::from(sym)] = val;
        if val != 0 {
            space = space.wrapping_sub(32 >> val);
            codes += 1;
            if space.wrapping_sub(1) >= 32 {
                break;
            }
        }
    }
    if codes != 1 && space != 0 {
        return Err(DecodeError::InvalidCodeLengthCode);
    }
    let mut cl_table = Vec::new();
    if codes == 1 {
        let sym = cl_lens.iter().position(|&l| l != 0).unwrap() as u16;
        build_single(&mut cl_table, sym);
    } else {
        build_from_lengths(&mut cl_table, &cl_lens);
    }
    let mut lengths = [0u8; ALPHABET_MAX];
    let (mut sym, mut space, mut prev, mut repeat, mut rep_len) =
        (0u32, 1u32 << CODE_LENGTH_MAX, 8u8, 0u32, 0u8);
    while sym < alpha && space != 0 {
        bits.refill();
        let w = bits.value;
        let entry = cl_table[(w as usize) & (ROOT_ENTRIES - 1)];
        let (len, code) = (u32::from(entry.length), entry.value as u8);
        if code < 16 {
            if len > bits.count {
                return Ok(None);
            }
            bits.consume(len);
            repeat = 0;
            if code != 0 {
                lengths[sym as usize] = code;
                prev = code;
                space = space.wrapping_sub((1 << CODE_LENGTH_MAX) >> code);
            }
            sym += 1;
            continue;
        }
        let extra = if code == 16 { 2 } else { 3 };
        if len + extra > bits.count {
            return Ok(None);
        }
        let delta = ((w >> len) & low_mask(extra)) as u32;
        bits.consume(len + extra);
        let rlen = if code == 16 { prev } else { 0 };
        if rep_len != rlen {
            repeat = 0;
            rep_len = rlen;
        }
        let old = repeat;
        if repeat > 0 {
            repeat = (repeat - 2) << extra;
        }
        repeat += delta + 3;
        let count = repeat - old;
        if sym + count > alpha {
            return Err(DecodeError::InvalidPrefixCode);
        }
        if rlen != 0 {
            lengths[sym as usize..(sym + count) as usize].fill(rlen);
            space = space.wrapping_sub(count << (CODE_LENGTH_MAX - u32::from(rlen)));
        }
        sym += count;
    }
    if space != 0 {
        return Err(DecodeError::InvalidPrefixCode);
    }
    Ok(Some(build_from_lengths(tables, &lengths[..alpha as usize])))
}
