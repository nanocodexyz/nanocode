use alloc::boxed::Box;
use alloc::vec::Vec;

use super::{
    ALPHABET_SIZE_MAX, BLOCK_BYTES_PER_LEVEL, BLOCK_MAGIC, BYTE_VALUES, Bzip2Error,
    CODE_LENGTH_SLOTS, CRC_INITIAL, DecompressStatus, END_MAGIC, GROUP_SYMBOLS, GROUPS_MAX, RUN_A,
    RUN_B, SELECTORS_MAX, STREAM_MAGIC, crc_combine, crc_update,
};

const CODE_LENGTH_DECODE_MAX: u8 = 20;

static RANDOM_RUN_LENGTHS: [u16; 512] = [
    619, 720, 127, 481, 931, 816, 813, 233, 566, 247, 985, 724, 205, 454, 863, 491, 741, 242, 949,
    214, 733, 859, 335, 708, 621, 574, 73, 654, 730, 472, 419, 436, 278, 496, 867, 210, 399, 680,
    480, 51, 878, 465, 811, 169, 869, 675, 611, 697, 867, 561, 862, 687, 507, 283, 482, 129, 807,
    591, 733, 623, 150, 238, 59, 379, 684, 877, 625, 169, 643, 105, 170, 607, 520, 932, 727, 476,
    693, 425, 174, 647, 73, 122, 335, 530, 442, 853, 695, 249, 445, 515, 909, 545, 703, 919, 874,
    474, 882, 500, 594, 612, 641, 801, 220, 162, 819, 984, 589, 513, 495, 799, 161, 604, 958, 533,
    221, 400, 386, 867, 600, 782, 382, 596, 414, 171, 516, 375, 682, 485, 911, 276, 98, 553, 163,
    354, 666, 933, 424, 341, 533, 870, 227, 730, 475, 186, 263, 647, 537, 686, 600, 224, 469, 68,
    770, 919, 190, 373, 294, 822, 808, 206, 184, 943, 795, 384, 383, 461, 404, 758, 839, 887, 715,
    67, 618, 276, 204, 918, 873, 777, 604, 560, 951, 160, 578, 722, 79, 804, 96, 409, 713, 940,
    652, 934, 970, 447, 318, 353, 859, 672, 112, 785, 645, 863, 803, 350, 139, 93, 354, 99, 820,
    908, 609, 772, 154, 274, 580, 184, 79, 626, 630, 742, 653, 282, 762, 623, 680, 81, 927, 626,
    789, 125, 411, 521, 938, 300, 821, 78, 343, 175, 128, 250, 170, 774, 972, 275, 999, 639, 495,
    78, 352, 126, 857, 956, 358, 619, 580, 124, 737, 594, 701, 612, 669, 112, 134, 694, 363, 992,
    809, 743, 168, 974, 944, 375, 748, 52, 600, 747, 642, 182, 862, 81, 344, 805, 988, 739, 511,
    655, 814, 334, 249, 515, 897, 955, 664, 981, 649, 113, 974, 459, 893, 228, 433, 837, 553, 268,
    926, 240, 102, 654, 459, 51, 686, 754, 806, 760, 493, 403, 415, 394, 687, 700, 946, 670, 656,
    610, 738, 392, 760, 799, 887, 653, 978, 321, 576, 617, 626, 502, 894, 679, 243, 440, 680, 879,
    194, 572, 640, 724, 926, 56, 204, 700, 707, 151, 457, 449, 797, 195, 791, 558, 945, 679, 297,
    59, 87, 824, 713, 663, 412, 693, 342, 606, 134, 108, 571, 364, 631, 212, 174, 643, 304, 329,
    343, 97, 430, 751, 497, 314, 983, 374, 822, 928, 140, 206, 73, 263, 980, 736, 876, 478, 430,
    305, 170, 514, 364, 692, 829, 82, 855, 953, 676, 246, 369, 970, 294, 750, 807, 827, 150, 790,
    288, 923, 804, 378, 215, 828, 592, 281, 565, 555, 710, 82, 896, 831, 547, 261, 524, 462, 293,
    465, 502, 56, 661, 821, 976, 991, 658, 869, 905, 758, 745, 193, 768, 550, 608, 933, 378, 286,
    215, 979, 792, 961, 61, 688, 793, 644, 986, 403, 106, 366, 905, 644, 372, 567, 466, 434, 645,
    210, 389, 550, 919, 135, 780, 773, 635, 389, 707, 100, 626, 958, 165, 504, 920, 176, 193, 713,
    857, 265, 203, 50, 668, 108, 645, 990, 626, 197, 510, 357, 358, 850, 858, 364, 936, 638,
];

struct DecodeTable {
    limit: [i32; CODE_LENGTH_SLOTS],
    base: [i32; CODE_LENGTH_SLOTS],
    perm: [u16; ALPHABET_SIZE_MAX],
    min_len: u8,
}

impl DecodeTable {
    const fn new() -> Self {
        Self {
            limit: [0; CODE_LENGTH_SLOTS],
            base: [0; CODE_LENGTH_SLOTS],
            perm: [0; ALPHABET_SIZE_MAX],
            min_len: 0,
        }
    }

    fn build(&mut self, lengths: &[u8]) {
        let min_len = lengths.iter().copied().min().unwrap();
        let max_len = lengths.iter().copied().max().unwrap();
        self.min_len = min_len;
        let mut next = 0;
        for len in min_len..=max_len {
            for (sym, &l) in lengths.iter().enumerate() {
                if l == len {
                    self.perm[next] = sym as u16;
                    next += 1;
                }
            }
        }
        self.base.fill(0);
        for &l in lengths {
            self.base[usize::from(l) + 1] += 1;
        }
        for i in 1..CODE_LENGTH_SLOTS {
            self.base[i] += self.base[i - 1];
        }
        self.limit.fill(0);
        let mut code = 0;
        let (lo, hi) = (usize::from(min_len), usize::from(max_len));
        for len in lo..=hi {
            code += self.base[len + 1] - self.base[len];
            self.limit[len] = code - 1;
            code <<= 1;
        }
        for len in lo..hi {
            self.base[len + 1] = 2 * (self.limit[len] + 1) - self.base[len + 1];
        }
    }
}

#[derive(Clone, Copy, Default)]
struct BitReader {
    buf: u64,
    live: u32,
}

impl BitReader {
    fn bits(&mut self, input: &[u8], pos: &mut usize, count: u32) -> Option<u64> {
        while self.live < count {
            let &byte = input.get(*pos)?;
            *pos += 1;
            self.buf = (self.buf << 8) | u64::from(byte);
            self.live += 8;
        }
        self.live -= count;
        Some((self.buf >> self.live) & ((1u64 << count) - 1))
    }

    fn refill_to(&mut self, input: &[u8], pos: &mut usize, target: u32) {
        while self.live < target {
            let Some(&byte) = input.get(*pos) else {
                break;
            };
            *pos += 1;
            self.buf = (self.buf << 8) | u64::from(byte);
            self.live += 8;
        }
    }
}

#[derive(Clone, Copy)]
pub(super) enum Phase {
    StreamHeader(usize),
    BlockMagic,
    BlockHeader,
    Symbols,
    Output,
    CombinedCrc,
    Finished,
    Failed(Bzip2Error),
}

struct Tables {
    seq_to_byte: [u8; BYTE_VALUES],
    symbols_in_use: usize,
    selector_count: usize,
    selectors: [u8; SELECTORS_MAX],
    decode: [DecodeTable; GROUPS_MAX],
    mtf: [u8; BYTE_VALUES],
    counts: [u32; BYTE_VALUES],
}

impl Default for Tables {
    fn default() -> Self {
        Self {
            seq_to_byte: [0; BYTE_VALUES],
            symbols_in_use: 0,
            selector_count: 0,
            selectors: [0; SELECTORS_MAX],
            decode: core::array::from_fn(|_| DecodeTable::new()),
            mtf: [0; BYTE_VALUES],
            counts: [0; BYTE_VALUES],
        }
    }
}

pub(super) struct Decoder {
    pub(super) phase: Phase,
    reader: BitReader,
    hdr_buf: Vec<u8>,
    block_size: usize,
    links: Vec<u32>,
    stored_block_crc: u32,
    calculated_combined_crc: u32,
    randomised: bool,
    origin: u32,
    tables: Box<Tables>,
    next_group: usize,
    group_remaining: usize,
    group_table: usize,
    block_bytes: usize,
    run_acc: u32,
    run_log: u8,
    out_pos: u32,
    out_used: usize,
    out_last: u8,
    out_same: u8,
    out_repeat: u16,
    out_crc: u32,
    rand_to_go: u16,
    rand_idx: usize,
}

impl Decoder {
    pub(super) fn new() -> Self {
        Self {
            phase: Phase::StreamHeader(0),
            reader: BitReader::default(),
            hdr_buf: Vec::new(),
            block_size: 0,
            links: Vec::new(),
            stored_block_crc: 0,
            calculated_combined_crc: 0,
            randomised: false,
            origin: 0,
            tables: Box::default(),
            next_group: 0,
            group_remaining: 0,
            group_table: 0,
            block_bytes: 0,
            run_acc: 0,
            run_log: 0,
            out_pos: 0,
            out_used: 0,
            out_last: 0,
            out_same: 0,
            out_repeat: 0,
            out_crc: 0,
            rand_to_go: 0,
            rand_idx: 0,
        }
    }

    pub(super) fn run(
        &mut self,
        input: &[u8],
        pos: &mut usize,
        output: &mut [u8],
        written: &mut usize,
    ) -> Result<DecompressStatus, Bzip2Error> {
        loop {
            match self.phase {
                Phase::Finished => return Err(Bzip2Error::Sequence),
                Phase::Failed(err) => return Err(err),
                Phase::Output => {
                    self.write_output(output, written)?;
                    if self.out_used != self.block_bytes || self.out_repeat != 0 {
                        return Ok(DecompressStatus::InProgress);
                    }
                    let crc = !self.out_crc;
                    if crc != self.stored_block_crc {
                        return Err(Bzip2Error::Data);
                    }
                    self.calculated_combined_crc = crc_combine(self.calculated_combined_crc, crc);
                    self.phase = Phase::BlockMagic;
                }
                Phase::StreamHeader(i) => {
                    let Some(b) = self.reader.bits(input, pos, 8) else {
                        return Ok(DecompressStatus::InProgress);
                    };
                    let b = b as u8;
                    if i < 3 {
                        if b != STREAM_MAGIC[i] {
                            return Err(Bzip2Error::DataMagic);
                        }
                        self.phase = Phase::StreamHeader(i + 1);
                    } else {
                        let digit = b.wrapping_sub(b'0');
                        if !(1..=9).contains(&digit) {
                            return Err(Bzip2Error::DataMagic);
                        }
                        self.block_size = usize::from(digit);
                        self.links
                            .resize(self.block_size * BLOCK_BYTES_PER_LEVEL, 0);
                        self.phase = Phase::BlockMagic;
                    }
                }
                Phase::BlockMagic => {
                    let Some(magic) = self.reader.bits(input, pos, 48) else {
                        return Ok(DecompressStatus::InProgress);
                    };
                    self.phase = match magic {
                        BLOCK_MAGIC => Phase::BlockHeader,
                        END_MAGIC => Phase::CombinedCrc,
                        _ => return Err(Bzip2Error::Data),
                    };
                }
                Phase::CombinedCrc => {
                    let Some(crc) = self.reader.bits(input, pos, 32) else {
                        return Ok(DecompressStatus::InProgress);
                    };
                    self.phase = Phase::Finished;
                    if self.calculated_combined_crc != crc as u32 {
                        return Err(Bzip2Error::Data);
                    }
                    return Ok(DecompressStatus::StreamEnd);
                }
                Phase::BlockHeader => {
                    if !self.read_block_header(input, pos)? {
                        return Ok(DecompressStatus::InProgress);
                    }
                    self.phase = Phase::Symbols;
                }
                Phase::Symbols => {
                    if !self.decode_symbols(input, pos)? {
                        return Ok(DecompressStatus::InProgress);
                    }
                }
            }
        }
    }

    fn read_block_header(&mut self, input: &[u8], pos: &mut usize) -> Result<bool, Bzip2Error> {
        if self.hdr_buf.is_empty() {
            let (saved_reader, saved_pos) = (self.reader, *pos);
            if self.parse_block_header(input, pos)? {
                return Ok(true);
            }
            self.reader = saved_reader;
            self.hdr_buf.extend_from_slice(&input[saved_pos..]);
            *pos = input.len();
            return Ok(false);
        }
        let mut buf = core::mem::take(&mut self.hdr_buf);
        loop {
            let add = (input.len() - *pos).min(65536);
            buf.extend_from_slice(&input[*pos..*pos + add]);
            *pos += add;
            let saved = self.reader;
            let mut hpos = 0;
            match self.parse_block_header(&buf, &mut hpos) {
                Ok(true) => {
                    *pos -= buf.len() - hpos;
                    return Ok(true);
                }
                Ok(false) if *pos < input.len() => {
                    self.reader = saved;
                }
                Ok(false) => {
                    self.reader = saved;
                    self.hdr_buf = buf;
                    return Ok(false);
                }
                Err(err) => return Err(err),
            }
        }
    }

    fn parse_block_header(&mut self, input: &[u8], pos: &mut usize) -> Result<bool, Bzip2Error> {
        let Some(crc) = self.reader.bits(input, pos, 32) else {
            return Ok(false);
        };
        let Some(orig) = self.reader.bits(input, pos, 25) else {
            return Ok(false);
        };
        let origin = (orig & 0xFF_FFFF) as u32;
        if origin > 10 + (self.block_size * BLOCK_BYTES_PER_LEVEL) as u32 {
            return Err(Bzip2Error::Data);
        }
        let Some(group_mask) = self.reader.bits(input, pos, 16) else {
            return Ok(false);
        };
        let mut symbols_in_use = 0usize;
        for g in 0..16 {
            if (group_mask as u16) & (0x8000 >> g) != 0 {
                let Some(mask) = self.reader.bits(input, pos, 16) else {
                    return Ok(false);
                };
                for i in 0..16 {
                    if (mask as u16) & (0x8000 >> i) != 0 {
                        self.tables.seq_to_byte[symbols_in_use] = (g * 16 + i) as u8;
                        symbols_in_use += 1;
                    }
                }
            }
        }
        if symbols_in_use == 0 {
            return Err(Bzip2Error::Data);
        }
        let alphabet_size = symbols_in_use + 2;
        let Some(hdr) = self.reader.bits(input, pos, 18) else {
            return Ok(false);
        };
        let (groups, selectors) = ((hdr >> 15) as usize, (hdr & 0x7FFF) as usize);
        if !(2..=GROUPS_MAX).contains(&groups) || selectors < 1 {
            return Err(Bzip2Error::Data);
        }
        for idx in 0..selectors {
            let mut val = 0u8;
            loop {
                let Some(bit) = self.reader.bits(input, pos, 1) else {
                    return Ok(false);
                };
                if bit == 0 {
                    break;
                }
                val += 1;
                if usize::from(val) >= groups {
                    return Err(Bzip2Error::Data);
                }
            }
            if idx < SELECTORS_MAX {
                self.tables.selectors[idx] = val;
            }
        }
        let selector_count = selectors.min(SELECTORS_MAX);
        let mut recent: [u8; GROUPS_MAX] = core::array::from_fn(|i| i as u8);
        for s in &mut self.tables.selectors[..selector_count] {
            let m = usize::from(*s);
            recent[..=m].rotate_right(1);
            *s = recent[0];
        }
        let mut lengths = [0u8; ALPHABET_SIZE_MAX];
        for g in 0..groups {
            let Some(start) = self.reader.bits(input, pos, 5) else {
                return Ok(false);
            };
            let mut cur = start as u8;
            for slot in &mut lengths[..alphabet_size] {
                loop {
                    if !(1..=CODE_LENGTH_DECODE_MAX).contains(&cur) {
                        return Err(Bzip2Error::Data);
                    }
                    let Some(bit) = self.reader.bits(input, pos, 1) else {
                        return Ok(false);
                    };
                    if bit == 0 {
                        break;
                    }
                    let Some(dir) = self.reader.bits(input, pos, 1) else {
                        return Ok(false);
                    };
                    cur = if dir == 0 { cur + 1 } else { cur - 1 };
                }
                *slot = cur;
            }
            self.tables.decode[g].build(&lengths[..alphabet_size]);
        }
        self.stored_block_crc = crc as u32;
        self.randomised = (orig >> 24) != 0;
        self.origin = origin;
        self.tables.symbols_in_use = symbols_in_use;
        self.tables.selector_count = selector_count;
        self.tables.counts.fill(0);
        self.tables.mtf = core::array::from_fn(|i| i as u8);
        self.block_bytes = 0;
        self.next_group = 0;
        self.group_remaining = 0;
        self.run_acc = 0;
        self.run_log = 0;
        self.next_group_pos()?;
        Ok(true)
    }

    fn next_group_pos(&mut self) -> Result<(), Bzip2Error> {
        if self.group_remaining == 0 {
            let &table = self.tables.selectors[..self.tables.selector_count]
                .get(self.next_group)
                .ok_or(Bzip2Error::Data)?;
            self.next_group += 1;
            self.group_table = usize::from(table);
            self.group_remaining = GROUP_SYMBOLS;
        }
        self.group_remaining -= 1;
        Ok(())
    }

    fn decode_symbols(&mut self, input: &[u8], pos: &mut usize) -> Result<bool, Bzip2Error> {
        loop {
            self.reader
                .refill_to(input, pos, u32::from(CODE_LENGTH_DECODE_MAX));
            let table = &self.tables.decode[self.group_table];
            let mut len = table.min_len;
            let sym = loop {
                if len > CODE_LENGTH_DECODE_MAX {
                    return Err(Bzip2Error::Data);
                }
                if u32::from(len) > self.reader.live {
                    return Ok(false);
                }
                let code = ((self.reader.buf >> (self.reader.live - u32::from(len)))
                    & ((1u64 << len) - 1)) as i32;
                let slot = usize::from(len);
                if code <= table.limit[slot] {
                    let idx =
                        usize::try_from(code - table.base[slot]).map_err(|_| Bzip2Error::Data)?;
                    let &sym = table.perm.get(idx).ok_or(Bzip2Error::Data)?;
                    self.reader.live -= u32::from(len);
                    break sym;
                }
                len += 1;
            };
            if sym == RUN_A || sym == RUN_B {
                if self.run_log >= 21 {
                    return Err(Bzip2Error::Data);
                }
                self.run_acc += (u32::from(sym) + 1) << self.run_log;
                self.run_log += 1;
                self.next_group_pos()?;
                continue;
            }
            if self.run_log > 0 {
                let byte = self.tables.seq_to_byte[usize::from(self.tables.mtf[0])];
                let end = self.block_bytes + self.run_acc as usize;
                self.links
                    .get_mut(self.block_bytes..end)
                    .ok_or(Bzip2Error::Data)?
                    .fill(u32::from(byte));
                self.tables.counts[usize::from(byte)] += self.run_acc;
                self.block_bytes = end;
                self.run_acc = 0;
                self.run_log = 0;
            }
            if usize::from(sym) == self.tables.symbols_in_use + 1 {
                self.finish_block()?;
                return Ok(true);
            }
            let idx = usize::from(sym - 1);
            if self.block_bytes >= self.block_size * BLOCK_BYTES_PER_LEVEL
                || idx >= self.tables.symbols_in_use
            {
                return Err(Bzip2Error::Data);
            }
            let front = self.tables.mtf[idx];
            self.tables.mtf[..=idx].rotate_right(1);
            let byte = self.tables.seq_to_byte[usize::from(front)];
            self.tables.counts[usize::from(byte)] += 1;
            self.links[self.block_bytes] = u32::from(byte);
            self.block_bytes += 1;
            self.next_group_pos()?;
        }
    }

    fn finish_block(&mut self) -> Result<(), Bzip2Error> {
        let (n, origin) = (self.block_bytes, self.origin as usize);
        if origin >= n {
            return Err(Bzip2Error::Data);
        }
        let mut starts = [0u32; BYTE_VALUES + 1];
        for (b, &c) in self.tables.counts.iter().enumerate() {
            if c > n as u32 {
                return Err(Bzip2Error::Data);
            }
            starts[b + 1] = starts[b] + c;
        }
        if starts[BYTE_VALUES] != n as u32 {
            return Err(Bzip2Error::Data);
        }
        let links = &mut self.links[..n];
        for i in 0..n {
            let slot = &mut starts[usize::from(links[i] as u8)];
            links[*slot as usize] |= (i as u32) << 8;
            *slot += 1;
        }
        self.out_pos = links[origin] >> 8;
        self.out_used = 0;
        self.out_last = 0;
        self.out_same = 0;
        self.out_repeat = 0;
        self.out_crc = CRC_INITIAL;
        self.rand_to_go = 0;
        self.rand_idx = 0;
        self.phase = Phase::Output;
        Ok(())
    }

    fn write_output(&mut self, output: &mut [u8], written: &mut usize) -> Result<(), Bzip2Error> {
        while *written < output.len() {
            if self.out_repeat > 0 {
                let n = (output.len() - *written).min(usize::from(self.out_repeat));
                output[*written..*written + n].fill(self.out_last);
                for _ in 0..n {
                    self.out_crc = crc_update(self.out_crc, self.out_last);
                }
                *written += n;
                self.out_repeat -= n as u16;
                continue;
            }
            if self.out_used >= self.block_bytes {
                if self.out_same == 4 {
                    return Err(Bzip2Error::Data);
                }
                break;
            }
            let &link = self
                .links
                .get(self.out_pos as usize)
                .ok_or(Bzip2Error::Data)?;
            self.out_pos = link >> 8;
            let mut byte = link as u8;
            if self.randomised {
                if self.rand_to_go == 0 {
                    self.rand_to_go = RANDOM_RUN_LENGTHS[self.rand_idx];
                    self.rand_idx = (self.rand_idx + 1) & 511;
                }
                self.rand_to_go -= 1;
                if self.rand_to_go == 1 {
                    byte ^= 1;
                }
            }
            self.out_used += 1;
            if self.out_same == 4 {
                self.out_repeat = u16::from(byte);
                self.out_same = 0;
            } else {
                if self.out_same > 0 && byte == self.out_last {
                    self.out_same += 1;
                } else {
                    self.out_last = byte;
                    self.out_same = 1;
                }
                output[*written] = byte;
                self.out_crc = crc_update(self.out_crc, byte);
                *written += 1;
            }
        }
        Ok(())
    }
}
