use std::sync::OnceLock;

use crate::{
    decode_out::try_reserve,
    entropy::{
        bitstream::{BitDStream, BitDStreamStatus},
        fse,
    },
    error::{Error, Result},
};

pub(crate) const LITERAL_LENGTH_BASELINES: [u32; 36] = [
    0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16, 18, 20, 22, 24, 28, 32, 40, 48, 64,
    128, 256, 512, 1024, 2048, 4096, 8192, 16384, 32768, 65536,
];
pub(crate) const LITERAL_LENGTH_EXTRA_BITS: [u8; 36] = [
    0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1, 1, 1, 1, 2, 2, 3, 3, 4, 6, 7, 8, 9, 10, 11,
    12, 13, 14, 15, 16,
];
pub(crate) const MATCH_LENGTH_BASELINES: [u32; 53] = [
    3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16, 17, 18, 19, 20, 21, 22, 23, 24, 25, 26, 27,
    28, 29, 30, 31, 32, 33, 34, 35, 37, 39, 41, 43, 47, 51, 59, 67, 83, 99, 131, 259, 515, 1027,
    2051, 4099, 8195, 16387, 32771, 65539,
];
pub(crate) const MATCH_LENGTH_EXTRA_BITS: [u8; 53] = [
    0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0,
    1, 1, 1, 1, 2, 2, 3, 3, 4, 4, 5, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16,
];
const LL_DEFAULT_DIST: [i16; 36] = [
    4, 3, 2, 2, 2, 2, 2, 2, 2, 2, 2, 2, 2, 1, 1, 1, 2, 2, 2, 2, 2, 2, 2, 2, 2, 3, 2, 1, 1, 1, 1, 1,
    -1, -1, -1, -1,
];
const OF_DEFAULT_DIST: [i16; 29] = [
    1, 1, 1, 1, 1, 1, 2, 2, 2, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, -1, -1, -1, -1, -1,
];
const ML_DEFAULT_DIST: [i16; 53] = [
    1, 4, 3, 2, 2, 2, 2, 2, 2, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1,
    1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, -1, -1, -1, -1, -1, -1, -1,
];

pub(crate) struct PartSpec {
    pub(crate) max_symbol: u8,
    pub(crate) max_log: u32,
    pub(crate) default_dist: &'static [i16],
    pub(crate) default_log: u32,
    mapping: Option<(&'static [u32], &'static [u8])>,
}

pub(crate) const SEQ_PARTS: [PartSpec; 3] = [
    PartSpec {
        max_symbol: 35,
        max_log: 9,
        default_dist: &LL_DEFAULT_DIST,
        default_log: 6,
        mapping: Some((&LITERAL_LENGTH_BASELINES, &LITERAL_LENGTH_EXTRA_BITS)),
    },
    PartSpec {
        max_symbol: 31,
        max_log: 8,
        default_dist: &OF_DEFAULT_DIST,
        default_log: 5,
        mapping: None,
    },
    PartSpec {
        max_symbol: 52,
        max_log: 9,
        default_dist: &ML_DEFAULT_DIST,
        default_log: 6,
        mapping: Some((&MATCH_LENGTH_BASELINES, &MATCH_LENGTH_EXTRA_BITS)),
    },
];

pub(crate) type RepeatOffsets = [u32; 3];
pub(crate) const INITIAL_REPEAT_OFFSETS: RepeatOffsets = [1, 4, 8];

#[derive(Clone, Copy, PartialEq, Eq, Default)]
enum ActiveSeqTable {
    #[default]
    None,
    Predefined,
    Owned,
}

#[derive(Clone, Default)]
pub(crate) struct SequenceTablesState {
    tables: [fse::SequenceDTable; 3],
    active: [ActiveSeqTable; 3],
}

impl SequenceTablesState {
    pub(crate) const fn reset(&mut self) {
        self.active = [ActiveSeqTable::None; 3];
    }

    fn resolve(&self, index: usize) -> Result<&fse::SequenceDTable> {
        static PREDEFINED: OnceLock<[fse::SequenceDTable; 3]> = OnceLock::new();
        match self.active[index] {
            ActiveSeqTable::Predefined => Ok(&PREDEFINED.get_or_init(|| {
                core::array::from_fn(|i| {
                    let p = &SEQ_PARTS[i];
                    let mut dt = fse::SequenceDTable::default();
                    fse::build_sequence_dtable(
                        &mut dt,
                        p.default_dist,
                        (p.default_dist.len() - 1) as u32,
                        p.default_log,
                        p.mapping,
                    )
                    .unwrap();
                    dt
                })
            })[index]),
            ActiveSeqTable::Owned => Ok(&self.tables[index]),
            ActiveSeqTable::None => Err(Error::Corruption("missing sequence FSE table")),
        }
    }
}

#[derive(Debug, Clone, Copy)]
pub(crate) struct OutputLimit {
    produced_before: u64,
    max_output_size: Option<usize>,
}

impl OutputLimit {
    pub(crate) const fn after(produced_before: u64, max_output_size: Option<usize>) -> Self {
        Self {
            produced_before,
            max_output_size,
        }
    }

    pub(crate) fn check_add(&self, current: usize, add: usize) -> Result<usize> {
        let new_len = current.checked_add(add).ok_or(Error::OutputSizeOverflow)?;
        if let Some(max_output_size) = self.max_output_size {
            let output_size = self.produced_before.saturating_add(new_len as u64);
            if output_size > max_output_size as u64 {
                return Err(Error::OutputSizeTooLarge {
                    output_size,
                    max_output_size,
                });
            }
        }
        Ok(new_len)
    }

    fn remaining(&self, out_len: usize) -> Result<usize> {
        let Some(max_output_size) = self.max_output_size else {
            return Ok(usize::MAX);
        };
        let output_size = self.produced_before.saturating_add(out_len as u64);
        (max_output_size as u64)
            .checked_sub(output_size)
            .map(|r| r as usize)
            .ok_or(Error::OutputSizeTooLarge {
                output_size,
                max_output_size,
            })
    }

    fn consume(&self, out_len: usize, add: usize, rem_block: &mut usize) -> Result<()> {
        if add > *rem_block {
            return Err(Error::Corruption(
                "compressed block exceeds block size limit",
            ));
        }
        *rem_block -= add;
        self.check_add(out_len, add)?;
        Ok(())
    }
}

pub(crate) fn decode_sequences(
    src: &[u8],
    tables: &mut SequenceTablesState,
    buffer: &mut Vec<u8>,
    frame_start: usize,
    window_size: usize,
    block_size_max: usize,
    dictionary: Option<&[u8]>,
    literals: &[u8],
    repeat_offsets: &mut RepeatOffsets,
    limit: OutputLimit,
) -> Result<()> {
    let b0 = *src.first().ok_or(Error::UnexpectedEof)?;
    let (count, count_size) = if b0 < 128 {
        (usize::from(b0), 1)
    } else if b0 < 255 {
        let b1 = *src.get(1).ok_or(Error::UnexpectedEof)?;
        (((usize::from(b0) - 128) << 8) + usize::from(b1), 2)
    } else {
        let b1 = *src.get(1).ok_or(Error::UnexpectedEof)?;
        let b2 = *src.get(2).ok_or(Error::UnexpectedEof)?;
        (0x7F00 + usize::from(b1) + (usize::from(b2) << 8), 3)
    };
    let mut rem_block = block_size_max;
    let rem_out = limit.remaining(buffer.len())?;
    if count == 0 {
        if count_size != src.len() {
            return Err(Error::Corruption(
                "zero-sequence block has trailing payload",
            ));
        }
        limit.consume(buffer.len(), literals.len(), &mut rem_block)?;
        try_reserve(buffer, literals.len())?;
        buffer.extend_from_slice(literals);
        return Ok(());
    }
    let modes = *src.get(count_size).ok_or(Error::UnexpectedEof)?;
    if (modes & 0x3) != 0 {
        return Err(Error::Corruption("sequence modes reserved bits are set"));
    }
    let mut cursor = count_size + 1;
    for (i, part) in SEQ_PARTS.iter().enumerate() {
        match (modes >> (6 - 2 * i)) & 0x3 {
            0 => tables.active[i] = ActiveSeqTable::Predefined,
            1 => {
                let sym = *src.get(cursor).ok_or(Error::UnexpectedEof)?;
                if sym > part.max_symbol {
                    return Err(Error::Corruption("sequence RLE symbol exceeds code range"));
                }
                fse::build_rle_sequence_dtable(&mut tables.tables[i], sym, part.mapping);
                tables.active[i] = ActiveSeqTable::Owned;
                cursor += 1;
            }
            2 => {
                let mut norm = [0i16; fse::SYMBOLVALUE_MAX + 1];
                let (mut max_sym, mut table_log) = (u32::from(part.max_symbol), 0u32);
                cursor += fse::read_ncount(
                    &mut norm,
                    &mut max_sym,
                    &mut table_log,
                    &src[cursor..],
                    part.max_log as usize,
                )?;
                fse::build_sequence_dtable(
                    &mut tables.tables[i],
                    &norm,
                    max_sym,
                    table_log,
                    part.mapping,
                )?;
                tables.active[i] = ActiveSeqTable::Owned;
            }
            _ => {
                if tables.active[i] == ActiveSeqTable::None {
                    return Err(Error::Corruption(
                        "sequence repeat mode without prior table",
                    ));
                }
            }
        }
    }
    let bitstream = src.get(cursor..).ok_or(Error::UnexpectedEof)?;
    if bitstream.is_empty() {
        return Err(Error::UnexpectedEof);
    }
    let (seq_ll, seq_of, seq_ml) = (tables.resolve(0)?, tables.resolve(1)?, tables.resolve(2)?);
    try_reserve(buffer, rem_out.min(block_size_max))?;
    let mut reader = BitDStream::new(bitstream)?;
    let mut ll_state = reader.read_bits(u32::from(seq_ll.table_log)) as usize;
    let _ = reader.reload();
    let mut of_state = reader.read_bits(u32::from(seq_of.table_log)) as usize;
    let _ = reader.reload();
    let mut ml_state = reader.read_bits(u32::from(seq_ml.table_log)) as usize;
    let _ = reader.reload();
    let mut lit_pos = 0usize;
    for index in 0..count {
        let (lit, off, ml) = (
            seq_ll.entries[ll_state],
            seq_of.entries[of_state],
            seq_ml.entries[ml_state],
        );
        let (of_bits, ml_bits, ll_bits) = (
            u32::from(off.nb_additional_bits),
            u32::from(ml.nb_additional_bits),
            u32::from(lit.nb_additional_bits),
        );
        let offset_extra = reader.read_bits(of_bits) as u32;
        let match_extra = reader.read_bits(ml_bits) as u32;
        if of_bits + ml_bits + ll_bits >= 31 {
            let _ = reader.reload();
        }
        let lit_len = (lit.baseline + reader.read_bits(ll_bits) as u32) as usize;
        let match_len = (ml.baseline + match_extra) as usize;
        let offset_val = (1u32 << of_bits) + offset_extra;
        let lit_end = lit_pos
            .checked_add(lit_len)
            .ok_or(Error::OutputSizeOverflow)?;
        if lit_end > literals.len() {
            return Err(Error::Corruption(
                "sequence literal length exceeds literals",
            ));
        }
        limit.consume(buffer.len(), lit_len + match_len, &mut rem_block)?;
        let offset = resolve_offset(repeat_offsets, offset_val, lit_len == 0)?;
        if lit_len != 0 {
            buffer.extend_from_slice(&literals[lit_pos..lit_end]);
            lit_pos = lit_end;
        }
        let produced = buffer.len() - frame_start;
        if offset != 0 && offset <= produced && offset <= window_size {
            copy_match(buffer, buffer.len() - offset, match_len);
        } else if let Some(dict) = dictionary {
            let avail = dict
                .len()
                .checked_add(produced)
                .ok_or(Error::OutputSizeOverflow)?;
            if offset == 0 || offset > avail || produced > window_size {
                return Err(Error::Corruption("sequence offset exceeds history window"));
            }
            let src_idx = avail - offset;
            if src_idx < dict.len() {
                let take = (dict.len() - src_idx).min(match_len);
                buffer.extend_from_slice(&dict[src_idx..src_idx + take]);
                if match_len > take {
                    copy_match(buffer, frame_start, match_len - take);
                }
            } else {
                copy_match(buffer, frame_start + (src_idx - dict.len()), match_len);
            }
        } else {
            return Err(Error::Corruption("sequence offset exceeds history window"));
        }
        if index + 1 < count {
            ll_state =
                usize::from(lit.new_state) + reader.read_bits(u32::from(lit.nb_bits)) as usize;
            ml_state = usize::from(ml.new_state) + reader.read_bits(u32::from(ml.nb_bits)) as usize;
            of_state =
                usize::from(off.new_state) + reader.read_bits(u32::from(off.nb_bits)) as usize;
        }
        if reader.reload() == BitDStreamStatus::Overflow {
            return Err(Error::Corruption("sequence bitstream overflow"));
        }
    }
    if !reader.end_of_stream() {
        return Err(Error::Corruption(
            "sequence bitstream was not fully consumed",
        ));
    }
    let trailing = &literals[lit_pos..];
    limit.consume(buffer.len(), trailing.len(), &mut rem_block)?;
    try_reserve(buffer, trailing.len())?;
    buffer.extend_from_slice(trailing);
    Ok(())
}

#[inline(always)]
fn resolve_offset(repeats: &mut RepeatOffsets, offset_val: u32, no_lits: bool) -> Result<usize> {
    let [r1, r2, r3] = *repeats;
    if offset_val > 3 {
        let off = offset_val - 3;
        *repeats = [off, r1, r2];
        return Ok(off as usize);
    }
    match offset_val + u32::from(no_lits) {
        1 => Ok(r1 as usize),
        2 => {
            *repeats = [r2, r1, r3];
            Ok(r2 as usize)
        }
        3 => {
            *repeats = [r3, r1, r2];
            Ok(r3 as usize)
        }
        _ => {
            let off = r1
                .checked_sub(1)
                .filter(|&o| o != 0)
                .ok_or(Error::Corruption("repeat offset 1 minus 1 is zero"))?;
            *repeats = [off, r1, r2];
            Ok(off as usize)
        }
    }
}

#[inline(always)]
fn copy_match(buffer: &mut Vec<u8>, source: usize, length: usize) {
    let available = buffer.len() - source;
    if available >= length {
        buffer.extend_from_within(source..source + length);
    } else if available == 1 {
        let byte = buffer[source];
        buffer.resize(buffer.len() + length, byte);
    } else {
        let mut remaining = length;
        while remaining != 0 {
            let span = (buffer.len() - source).min(remaining);
            buffer.extend_from_within(source..source + span);
            remaining -= span;
        }
    }
}
