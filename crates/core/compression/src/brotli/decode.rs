use alloc::vec::Vec;

use super::dictionary::{self, WORD_LENGTH_MAX, WORD_LENGTH_MIN};
use super::prefix::{CODE_LENGTH_MAX, Entry, decode_at, read_code};
use super::{Bits, DecodeError, Decoder, Flow, Phase, low_mask};

pub(super) const CATEGORIES: usize = 3;
const LITERAL: usize = 0;
const COMMAND: usize = 1;
const DISTANCE: usize = 2;

const fn bases<const N: usize>(start: u32, extra: [u8; N]) -> [u32; N] {
    let mut out = [0u32; N];
    let mut acc = start;
    let mut i = 0;
    while i < N {
        out[i] = acc;
        acc += 1 << extra[i];
        i += 1;
    }
    out
}

const INSERT_EXTRA: [u8; 24] = [
    0, 0, 0, 0, 0, 0, 1, 1, 2, 2, 3, 3, 4, 4, 5, 5, 6, 7, 8, 9, 10, 12, 14, 24,
];
const INSERT_BASE: [u32; 24] = bases(0, INSERT_EXTRA);
const COPY_EXTRA: [u8; 24] = [
    0, 0, 0, 0, 0, 0, 0, 0, 1, 1, 2, 2, 3, 3, 4, 4, 5, 5, 6, 7, 8, 9, 10, 24,
];
const COPY_BASE: [u32; 24] = bases(2, COPY_EXTRA);
const BLOCK_LEN_EXTRA: [u8; 26] = [
    2, 2, 2, 2, 3, 3, 3, 3, 4, 4, 4, 4, 5, 5, 5, 5, 6, 6, 7, 8, 9, 10, 11, 12, 13, 24,
];
const BLOCK_LEN_BASE: [u32; 26] = bases(1, BLOCK_LEN_EXTRA);
const INSERT_CELL: [u8; 11] = [0, 0, 0, 0, 8, 8, 0, 16, 8, 16, 16];
const COPY_CELL: [u8; 11] = [0, 8, 0, 8, 0, 8, 16, 0, 16, 8, 16];

const UTF8_LAST_LOW: [u8; 128] = [
    0, 0, 0, 0, 0, 0, 0, 0, 0, 4, 4, 0, 0, 4, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0,
    8, 12, 16, 12, 12, 20, 12, 16, 24, 28, 12, 12, 32, 12, 36, 12, 44, 44, 44, 44, 44, 44, 44, 44,
    44, 44, 32, 32, 24, 40, 28, 12, 12, 48, 52, 52, 52, 48, 52, 52, 52, 48, 52, 52, 52, 52, 52, 48,
    52, 52, 52, 52, 52, 48, 52, 52, 52, 52, 52, 24, 12, 28, 12, 12, 12, 56, 60, 60, 60, 56, 60, 60,
    60, 56, 60, 60, 60, 60, 60, 56, 60, 60, 60, 60, 60, 56, 60, 60, 60, 60, 60, 24, 12, 28, 12, 0,
];

const CONTEXT_LOOKUP: [[u8; 512]; 4] = {
    let mut table = [[0u8; 512]; 4];
    let mut b = 0usize;
    while b < 256 {
        table[0][b] = (b as u8) & 0x3f;
        table[1][b] = (b as u8) >> 2;
        table[2][b] = if b < 128 {
            UTF8_LAST_LOW[b]
        } else if b < 192 {
            (b & 1) as u8
        } else {
            (2 | (b & 1)) as u8
        };
        table[2][256 + b] = match b {
            33..=47 | 58..=64 | 91..=96 | 123..=126 => 1,
            48..=57 | 65..=90 | 224..=255 => 2,
            97..=122 => 3,
            _ => 0,
        };
        let s = match b {
            0 => 0,
            1..=15 => 1,
            16..=63 => 2,
            64..=127 => 3,
            128..=191 => 4,
            192..=239 => 5,
            240..=254 => 6,
            _ => 7,
        };
        table[3][b] = s << 3;
        table[3][256 + b] = s;
        b += 1;
    }
    table
};

#[derive(Clone, Copy)]
pub(super) struct BlockState {
    types: u32,
    ring: [u32; 2],
    length: u32,
    type_table: usize,
    length_table: usize,
}

impl BlockState {
    pub(super) const fn new() -> Self {
        Self {
            types: 1,
            ring: [1, 0],
            length: 1 << 24,
            type_table: 0,
            length_table: 0,
        }
    }
}

#[derive(Clone, Copy)]
pub(super) struct PendingCopy {
    length: u32,
    implicit_distance: bool,
    distance_context: u8,
}

#[derive(Clone, Copy)]
pub(super) enum CommandStep {
    Begin,
    Literals(u32, PendingCopy),
    Distance(PendingCopy),
    Copy(u32, u32),
    Word(u8),
}

fn read_count(bits: &mut Bits<'_>) -> Option<u32> {
    bits.refill();
    let (avail, w) = (bits.count, bits.value);
    if avail < 1 {
        return None;
    }
    if w & 1 == 0 {
        bits.consume(1);
        return Some(0);
    }
    if avail < 4 {
        return None;
    }
    let width = ((w >> 1) & 7) as u32;
    if avail < 4 + width {
        return None;
    }
    bits.consume(4 + width);
    Some(if width == 0 {
        1
    } else {
        (1 << width) + ((w >> 4) & low_mask(width)) as u32
    })
}

fn block_length(word: u64, tables: &[Entry], off: usize) -> (u32, u32) {
    let (code, len) = decode_at(tables, off, word);
    let extra_bits = u32::from(BLOCK_LEN_EXTRA[usize::from(code)]);
    (
        BLOCK_LEN_BASE[usize::from(code)] + ((word >> len) & low_mask(extra_bits)) as u32,
        len + extra_bits,
    )
}

fn read_context_map(
    bits: &mut Bits<'_>,
    size: usize,
    map: &mut Vec<u8>,
) -> Result<Option<u32>, DecodeError> {
    let Some(count) = read_count(bits) else {
        return Ok(None);
    };
    let trees = count + 1;
    map.clear();
    map.resize(size, 0);
    if trees < 2 {
        return Ok(Some(trees));
    }
    let Some(use_rle) = bits.try_read(1) else {
        return Ok(None);
    };
    let rle_max = if use_rle == 0 {
        0
    } else {
        let Some(v) = bits.try_read(4) else {
            return Ok(None);
        };
        v + 1
    };
    let mut table = Vec::new();
    if read_code(bits, trees + rle_max, &mut table)?.is_none() {
        return Ok(None);
    }
    let mut idx = 0;
    while idx < map.len() {
        bits.refill();
        let w = bits.value;
        let (sym, len) = decode_at(&table, 0, w);
        let sym = u32::from(sym);
        let need = if sym == 0 || sym > rle_max {
            len
        } else {
            len + sym
        };
        if need > bits.count {
            return Ok(None);
        }
        bits.consume(need);
        if sym == 0 || sym > rle_max {
            if sym != 0 {
                map[idx] = (sym - rle_max) as u8;
            }
            idx += 1;
        } else {
            let repeat = (1 << sym) + ((w >> len) & low_mask(sym)) as usize;
            if idx + repeat > map.len() {
                return Err(DecodeError::InvalidContextMapRepeat);
            }
            idx += repeat;
        }
    }
    let Some(mtf_flag) = bits.try_read(1) else {
        return Ok(None);
    };
    if mtf_flag == 1 {
        let mut mtf: [u8; 256] = core::array::from_fn(|i| i as u8);
        for v in map.iter_mut() {
            let i = usize::from(*v);
            let sym = mtf[i];
            mtf.copy_within(..i, 1);
            mtf[0] = sym;
            *v = sym;
        }
    }
    Ok(Some(trees))
}

impl Decoder {
    pub(super) fn parse_meta_header(
        &mut self,
        bits: &mut Bits<'_>,
    ) -> Result<Option<()>, DecodeError> {
        let Some(last) = bits.try_read(1) else {
            return Ok(None);
        };
        self.is_last = last == 1;
        self.remaining = 0;
        if self.is_last {
            let Some(empty) = bits.try_read(1) else {
                return Ok(None);
            };
            if empty == 1 {
                self.phase = Phase::MetaBlockEnd;
                return Ok(Some(()));
            }
        }
        let Some(mnibbles) = bits.try_read(2) else {
            return Ok(None);
        };
        if mnibbles == 3 {
            let Some(reserved) = bits.try_read(1) else {
                return Ok(None);
            };
            if reserved != 0 {
                return Err(DecodeError::ReservedBitSet);
            }
            let Some(skip_bytes) = bits.try_read(2) else {
                return Ok(None);
            };
            let len = if skip_bytes == 0 {
                0
            } else {
                let Some(val) = bits.try_read(skip_bytes * 8) else {
                    return Ok(None);
                };
                if skip_bytes > 1 && (val >> ((skip_bytes - 1) * 8)) == 0 {
                    return Err(DecodeError::ExuberantMetadataByte);
                }
                val + 1
            };
            if bits.align() != 0 {
                return Err(DecodeError::PaddingBitsNotZero);
            }
            self.remaining = len as i32;
            self.phase = Phase::Metadata;
            return Ok(Some(()));
        }
        let nibbles = mnibbles + 4;
        let Some(val) = bits.try_read(nibbles * 4) else {
            return Ok(None);
        };
        if nibbles > 4 && (val >> ((nibbles - 1) * 4)) == 0 {
            return Err(DecodeError::ExuberantNibble);
        }
        let len = val + 1;
        let uncomp = if self.is_last {
            false
        } else {
            let Some(flag) = bits.try_read(1) else {
                return Ok(None);
            };
            flag == 1
        };
        if uncomp {
            if bits.align() != 0 {
                return Err(DecodeError::PaddingBitsNotZero);
            }
            self.ensure_window(len as usize);
            self.remaining = len as i32;
            self.phase = Phase::Uncompressed;
            return Ok(Some(()));
        }
        self.blocks = [BlockState::new(); CATEGORIES];
        self.block_tables.clear();
        for group in &mut self.trees {
            group.tables.clear();
            group.offsets.clear();
        }
        for cat in 0..CATEGORIES {
            let Some(count) = read_count(bits) else {
                return Ok(None);
            };
            self.blocks[cat].types = count + 1;
            if count == 0 {
                continue;
            }
            let Some(to) = read_code(bits, count + 3, &mut self.block_tables)? else {
                return Ok(None);
            };
            let Some(lo) = read_code(bits, 26, &mut self.block_tables)? else {
                return Ok(None);
            };
            bits.refill();
            let (blen, need) = block_length(bits.value, &self.block_tables, lo as usize);
            if need > bits.count {
                return Ok(None);
            }
            bits.consume(need);
            self.blocks[cat].type_table = to as usize;
            self.blocks[cat].length_table = lo as usize;
            self.blocks[cat].length = blen;
        }
        let Some(p) = bits.try_read(6) else {
            return Ok(None);
        };
        self.postfix_bits = p & 3;
        self.direct_codes = (p >> 2) << self.postfix_bits;
        self.context_modes.clear();
        for _ in 0..self.blocks[LITERAL].types {
            let Some(mode) = bits.try_read(2) else {
                return Ok(None);
            };
            self.context_modes.push(mode as u8);
        }
        let Some(lit_trees) = read_context_map(
            bits,
            self.blocks[LITERAL].types as usize * 64,
            &mut self.literal_map,
        )?
        else {
            return Ok(None);
        };
        let Some(dist_trees) = read_context_map(
            bits,
            self.blocks[DISTANCE].types as usize * 4,
            &mut self.distance_map,
        )?
        else {
            return Ok(None);
        };
        let specs = [
            (lit_trees, 256),
            (self.blocks[COMMAND].types, 704),
            (
                dist_trees,
                16 + self.direct_codes + (48 << self.postfix_bits),
            ),
        ];
        for (group, (count, alpha)) in specs.into_iter().enumerate() {
            for _ in 0..count {
                let Some(off) = read_code(bits, alpha, &mut self.trees[group].tables)? else {
                    return Ok(None);
                };
                self.trees[group].offsets.push(off);
            }
        }
        self.ensure_window(len as usize);
        self.remaining = len as i32;
        self.select_literal_block(0);
        self.command_tree = 0;
        self.distance_map_offset = 0;
        self.phase = Phase::Commands(CommandStep::Begin);
        Ok(Some(()))
    }

    fn ensure_window(&mut self, first_len: usize) {
        if self.window.size_max == 0 {
            self.window.size_max = self.window_size;
            self.window
                .buffer
                .resize(first_len.next_power_of_two().min(self.window_size), 0);
        }
    }

    fn select_literal_block(&mut self, block_type: u32) {
        let off = block_type as usize * 64;
        let map = &self.literal_map[off..off + 64];
        self.literal_mode = usize::from(self.context_modes[block_type as usize]);
        let offsets = &self.trees[LITERAL].offsets;
        for (slot, &tree) in self.literal_context_trees.iter_mut().zip(map) {
            *slot = offsets[usize::from(tree)];
        }
        self.literal_tree = map
            .iter()
            .all(|&t| t == map[0])
            .then_some(offsets[usize::from(map[0])] as usize);
    }

    #[inline]
    fn switch_block(&mut self, bits: &mut Bits<'_>, cat: usize) -> bool {
        let block = self.blocks[cat];
        if block.types < 2 {
            return true;
        }
        bits.refill();
        let w = bits.value;
        let (code, type_len) = decode_at(&self.block_tables, block.type_table, w);
        let (len, len_bits) = block_length(w >> type_len, &self.block_tables, block.length_table);
        if type_len + len_bits > bits.count {
            return false;
        }
        bits.consume(type_len + len_bits);
        let mut btype = match u32::from(code) {
            0 => block.ring[0],
            1 => block.ring[1] + 1,
            c => c - 2,
        };
        if btype >= block.types {
            btype -= block.types;
        }
        self.blocks[cat].ring = [block.ring[1], btype];
        self.blocks[cat].length = len;
        match cat {
            LITERAL => self.select_literal_block(btype),
            COMMAND => self.command_tree = btype as usize,
            _ => self.distance_map_offset = btype as usize * 4,
        }
        true
    }

    pub(super) fn commands(
        &mut self,
        bits: &mut Bits<'_>,
        mut step: CommandStep,
    ) -> Result<Flow, DecodeError> {
        loop {
            step = match step {
                CommandStep::Begin => {
                    if self.blocks[COMMAND].length == 0 && !self.switch_block(bits, COMMAND) {
                        self.phase = Phase::Commands(step);
                        return Ok(Flow::NeedsInput);
                    }
                    let Some((insert, copy)) = self.read_command(bits) else {
                        self.phase = Phase::Commands(step);
                        return Ok(Flow::NeedsInput);
                    };
                    if insert == 0 {
                        CommandStep::Distance(copy)
                    } else {
                        self.remaining -= insert as i32;
                        CommandStep::Literals(insert, copy)
                    }
                }
                CommandStep::Literals(count, copy) => {
                    let (left, flow) = self.literals(bits, count)?;
                    if left != 0 {
                        self.phase = Phase::Commands(CommandStep::Literals(left, copy));
                        return Ok(flow);
                    }
                    if let Some(f) = self.after_step(CommandStep::Distance(copy)) {
                        return Ok(f);
                    }
                    CommandStep::Distance(copy)
                }
                CommandStep::Distance(copy) => {
                    let Some(next) = self.distance(bits, copy)? else {
                        self.phase = Phase::Commands(step);
                        return Ok(Flow::NeedsInput);
                    };
                    next
                }
                CommandStep::Copy(distance, count) => {
                    if !self.window.reserve() {
                        self.phase = Phase::Commands(step);
                        return Ok(Flow::Continue);
                    }
                    let copied = self.window.copy(distance as usize, count as usize) as u32;
                    if copied < count {
                        self.phase = Phase::Commands(CommandStep::Copy(distance, count - copied));
                        return Ok(Flow::Continue);
                    }
                    if let Some(f) = self.after_step(CommandStep::Begin) {
                        return Ok(f);
                    }
                    CommandStep::Begin
                }
                CommandStep::Word(written) => {
                    if !self.window.reserve() {
                        self.phase = Phase::Commands(step);
                        return Ok(Flow::Continue);
                    }
                    let src = &self.word[usize::from(written)..usize::from(self.word_len)];
                    let count = src
                        .len()
                        .min(self.window.buffer.len() - self.window.position);
                    self.window.buffer[self.window.position..self.window.position + count]
                        .copy_from_slice(&src[..count]);
                    self.window.position += count;
                    let written = written + count as u8;
                    if written < self.word_len {
                        self.phase = Phase::Commands(CommandStep::Word(written));
                        return Ok(Flow::Continue);
                    }
                    if let Some(f) = self.after_step(CommandStep::Begin) {
                        return Ok(f);
                    }
                    CommandStep::Begin
                }
            };
        }
    }

    const fn after_step(&mut self, next: CommandStep) -> Option<Flow> {
        if self.remaining <= 0 {
            self.phase = Phase::MetaBlockEnd;
            return Some(Flow::Continue);
        }
        if self.window.is_full() {
            self.phase = Phase::Commands(next);
            return Some(Flow::Continue);
        }
        None
    }

    #[inline(always)]
    fn read_command(&mut self, bits: &mut Bits<'_>) -> Option<(u32, PendingCopy)> {
        bits.refill();
        let tree = self.trees[COMMAND].offsets[self.command_tree] as usize;
        let (sym, len) = decode_at(&self.trees[COMMAND].tables, tree, bits.value);
        let cell = usize::from(sym >> 6);
        let ins_code = usize::from(INSERT_CELL[cell]) + usize::from((sym >> 3) & 7);
        let copy_code = usize::from(COPY_CELL[cell]) + usize::from(sym & 7);
        let (ins_extra, copy_extra) = (
            u32::from(INSERT_EXTRA[ins_code]),
            u32::from(COPY_EXTRA[copy_code]),
        );
        if !bits.has(len + ins_extra + copy_extra) || len > bits.count {
            return None;
        }
        bits.consume(len);
        let insert = INSERT_BASE[ins_code] + bits.read(ins_extra);
        let copy = PendingCopy {
            length: COPY_BASE[copy_code] + bits.read(copy_extra),
            implicit_distance: cell < 2,
            distance_context: copy_code.min(3) as u8,
        };
        self.blocks[COMMAND].length = self.blocks[COMMAND].length.wrapping_sub(1);
        Some((insert, copy))
    }

    #[inline(always)]
    fn literals(
        &mut self,
        bits: &mut Bits<'_>,
        mut count: u32,
    ) -> Result<(u32, Flow), DecodeError> {
        while count != 0 {
            if !self.window.reserve() {
                return Ok((count, Flow::Continue));
            }
            if self.blocks[LITERAL].length == 0 {
                if self.blocks[LITERAL].types < 2 {
                    return Err(DecodeError::LiteralBlockLengthExceeded);
                }
                if !self.switch_block(bits, LITERAL) {
                    return Ok((count, Flow::NeedsInput));
                }
            }
            let space = (self.window.buffer.len() - self.window.position) as u32;
            let run = count.min(self.blocks[LITERAL].length).min(space);
            let decoded = self.literal_run(bits, run);
            count -= decoded;
            self.blocks[LITERAL].length -= decoded;
            if decoded < run {
                return Ok((count, Flow::NeedsInput));
            }
        }
        Ok((0, Flow::Continue))
    }

    #[inline(always)]
    fn literal_run(&mut self, bits: &mut Bits<'_>, run: u32) -> u32 {
        let tables = &self.trees[LITERAL].tables;
        let start = self.window.position;
        let mask = self.window.buffer.len() - 1;
        let mut last = self.window.buffer[start.wrapping_sub(1) & mask];
        let mut prev = self.window.buffer[start.wrapping_sub(2) & mask];
        let target = &mut self.window.buffer[start..start + run as usize];
        let mut decoded = target.len();
        let lookup = &CONTEXT_LOOKUP[self.literal_mode];
        for (i, slot) in target.iter_mut().enumerate() {
            if bits.count < CODE_LENGTH_MAX {
                bits.refill();
            }
            let tree = match self.literal_tree {
                Some(t) => t,
                None => {
                    let ctx = lookup[usize::from(last)] | lookup[256 + usize::from(prev)];
                    self.literal_context_trees[usize::from(ctx) & 63] as usize
                }
            };
            let (sym, len) = decode_at(tables, tree, bits.value);
            if len > bits.count {
                decoded = i;
                break;
            }
            bits.consume(len);
            prev = last;
            last = sym as u8;
            *slot = last;
        }
        self.window.position = start + decoded;
        decoded as u32
    }

    #[inline(always)]
    fn distance(
        &mut self,
        bits: &mut Bits<'_>,
        copy: PendingCopy,
    ) -> Result<Option<CommandStep>, DecodeError> {
        let (distance, push) = if copy.implicit_distance {
            (self.distances[(self.distance_index + 3) & 3], false)
        } else {
            if self.blocks[DISTANCE].length == 0 && !self.switch_block(bits, DISTANCE) {
                return Ok(None);
            }
            let Some(read) = self.read_distance(bits, copy.distance_context)? else {
                return Ok(None);
            };
            self.blocks[DISTANCE].length = self.blocks[DISTANCE].length.wrapping_sub(1);
            read
        };
        let max_dist = self.window.max_distance() as u32;
        if distance > max_dist {
            if copy.length < WORD_LENGTH_MIN || copy.length > WORD_LENGTH_MAX {
                return Err(DecodeError::InvalidDictionaryReference);
            }
            (self.word, self.word_len) = dictionary::word(copy.length, distance - max_dist - 1)?;
            self.remaining -= i32::from(self.word_len);
            return Ok(Some(CommandStep::Word(0)));
        }
        if push {
            self.distances[self.distance_index & 3] = distance;
            self.distance_index = (self.distance_index + 1) & 3;
        }
        self.remaining -= copy.length as i32;
        Ok(Some(CommandStep::Copy(distance, copy.length)))
    }

    #[inline(always)]
    fn read_distance(
        &mut self,
        bits: &mut Bits<'_>,
        context: u8,
    ) -> Result<Option<(u32, bool)>, DecodeError> {
        bits.refill();
        let w = bits.value;
        let tree = usize::from(self.distance_map[self.distance_map_offset + usize::from(context)]);
        let (sym, len) = decode_at(
            &self.trees[DISTANCE].tables,
            self.trees[DISTANCE].offsets[tree] as usize,
            w,
        );
        let sym = u32::from(sym);
        if sym < 16 + self.direct_codes {
            if len > bits.count {
                return Ok(None);
            }
            bits.consume(len);
            if sym >= 16 {
                return Ok(Some((sym - 15, true)));
            }
            let back = |n: usize| self.distances[(self.distance_index + 4 - n) & 3];
            let dist = if sym < 4 {
                back(sym as usize + 1)
            } else {
                let (base, adj) = if sym < 10 {
                    (back(1), sym - 4)
                } else {
                    (back(2), sym - 10)
                };
                let delta = adj / 2 + 1;
                if adj & 1 == 1 {
                    base + delta
                } else if base <= delta {
                    return Err(DecodeError::InvalidDistance);
                } else {
                    base - delta
                }
            };
            return Ok(Some((dist, sym != 0)));
        }
        let code = sym - 16 - self.direct_codes;
        let postfix = code & low_mask(self.postfix_bits) as u32;
        let high = code >> self.postfix_bits;
        let extra_bits = (high >> 1) + 1;
        if len + extra_bits > bits.count {
            return Ok(None);
        }
        let extra = ((w >> len) & low_mask(extra_bits)) as u32;
        bits.consume(len + extra_bits);
        let offset = ((2 + (high & 1)) << extra_bits) - 4;
        Ok(Some((
            ((offset + extra) << self.postfix_bits) + postfix + self.direct_codes + 1,
            true,
        )))
    }
}
