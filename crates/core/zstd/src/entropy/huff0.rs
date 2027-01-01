use crate::{
    entropy::{
        bitstream::{BitDStream, BitDStreamStatus, highbit32},
        fse,
    },
    error::{Error, Result},
};

const TABLELOG_MAX: usize = 12;
const SYMBOLVALUE_MAX: usize = 255;
const DTABLE_SIZE: usize = 1 << TABLELOG_MAX;

#[derive(Clone, Copy, Default)]
struct DElt {
    byte: u8,
    nb_bits: u8,
}

#[derive(Clone, Copy)]
pub(crate) struct HuffmanDTable {
    table_log: u8,
    entries: [DElt; DTABLE_SIZE],
}

impl Default for HuffmanDTable {
    fn default() -> Self {
        Self {
            table_log: 0,
            entries: [DElt::default(); DTABLE_SIZE],
        }
    }
}

pub(crate) fn read_dtable(src: &[u8], dtable: &mut HuffmanDTable) -> Result<usize> {
    if src.is_empty() {
        return Err(Error::SrcSizeWrong);
    }
    let mut weights = [0u8; SYMBOLVALUE_MAX + 1];
    let mut rank_val = [0u32; TABLELOG_MAX + 1];
    let mut i_size = usize::from(src[0]);
    let o_size;
    if i_size >= 128 {
        o_size = i_size - 127;
        i_size = o_size.div_ceil(2);
        if i_size + 1 > src.len() || o_size >= weights.len() {
            return Err(Error::SrcSizeWrong);
        }
        for i in (0..o_size).step_by(2) {
            let b = src[1 + i / 2];
            weights[i] = b >> 4;
            weights[i + 1] = b & 15;
        }
    } else {
        if i_size + 1 > src.len() {
            return Err(Error::SrcSizeWrong);
        }
        o_size = fse::decompress(
            &mut weights[..SYMBOLVALUE_MAX],
            &src[1..=i_size],
            TABLELOG_MAX as u32,
            6,
        )?;
    }
    let mut weight_total = 0u32;
    for &w in &weights[..o_size] {
        if usize::from(w) >= TABLELOG_MAX {
            return Err(Error::Corruption("invalid Huff0 weight"));
        }
        rank_val[usize::from(w)] += 1;
        weight_total += (1u32 << w) >> 1;
    }
    if weight_total == 0 {
        return Err(Error::Corruption("empty Huff0 weight table"));
    }
    let table_log = highbit32(weight_total) + 1;
    if table_log as usize > TABLELOG_MAX {
        return Err(Error::Corruption("Huff0 table log too large"));
    }
    let rest = (1u32 << table_log) - weight_total;
    let last_weight = highbit32(rest) + 1;
    if (1u32 << (last_weight - 1)) != rest {
        return Err(Error::Corruption("non power-of-two Huff0 weight remainder"));
    }
    weights[o_size] = last_weight as u8;
    rank_val[last_weight as usize] += 1;
    if rank_val[1] < 2 || (rank_val[1] & 1) != 0 {
        return Err(Error::Corruption("invalid Huff0 rank-1 weight count"));
    }
    dtable.table_log = table_log as u8;
    let mut next_start = 0u32;
    for w in 1..=table_log as usize {
        let cur = next_start;
        next_start += rank_val[w] << (w - 1);
        rank_val[w] = cur;
    }
    for (sym, &w) in weights[..=o_size].iter().enumerate() {
        let weight = usize::from(w);
        let len = (1usize << weight) >> 1;
        let start = rank_val[weight] as usize;
        rank_val[weight] = (start + len) as u32;
        dtable.entries[start..start + len].fill(DElt {
            byte: sym as u8,
            nb_bits: (table_log + 1 - weight as u32) as u8,
        });
    }
    Ok(i_size + 1)
}

#[inline(always)]
fn decode_symbol(bit_d: &mut BitDStream<'_>, table: &[DElt; DTABLE_SIZE], table_log: u32) -> u8 {
    let entry = table[(bit_d.look_bits_fast(table_log) as usize) & (DTABLE_SIZE - 1)];
    bit_d.skip_bits(u32::from(entry.nb_bits));
    entry.byte
}

fn decode_stream(dst: &mut [u8], src: &[u8], dtable: &HuffmanDTable) -> Result<()> {
    let mut bit_d = BitDStream::new(src)?;
    let log = u32::from(dtable.table_log);
    let mut pos = 0usize;
    while bit_d.reload() == BitDStreamStatus::Unfinished && pos + 4 <= dst.len() {
        for slot in &mut dst[pos..pos + 4] {
            *slot = decode_symbol(&mut bit_d, &dtable.entries, log);
        }
        pos += 4;
    }
    for slot in &mut dst[pos..] {
        let _ = bit_d.reload();
        *slot = decode_symbol(&mut bit_d, &dtable.entries, log);
    }
    if !bit_d.end_of_stream() {
        return Err(Error::Corruption("Huff0 stream did not terminate cleanly"));
    }
    Ok(())
}

pub(crate) fn decompress_using_dtable(
    dst: &mut [u8],
    src: &[u8],
    dtable: &HuffmanDTable,
    four_streams: bool,
) -> Result<()> {
    if !four_streams {
        return decode_stream(dst, src, dtable);
    }
    if src.len() < 10 {
        return Err(Error::Corruption("truncated Huff0 4X stream"));
    }
    if dst.len() < 6 {
        return Err(Error::Corruption("Huff0 4X output too small to split"));
    }
    let s1 = 6;
    let s2 = s1 + usize::from(u16::from_le_bytes([src[0], src[1]]));
    let s3 = s2 + usize::from(u16::from_le_bytes([src[2], src[3]]));
    let s4 = s3 + usize::from(u16::from_le_bytes([src[4], src[5]]));
    if s4 > src.len() {
        return Err(Error::Corruption("invalid Huff0 4X segment lengths"));
    }
    let seg = dst.len().div_ceil(4);
    if seg * 3 > dst.len() {
        return Err(Error::Corruption("Huff0 4X segment starts past the output"));
    }
    let (d1, rest) = dst.split_at_mut(seg);
    let (d2, rest) = rest.split_at_mut(seg);
    let (d3, d4) = rest.split_at_mut(seg);
    for (d, s) in [
        (d1, &src[s1..s2]),
        (d2, &src[s2..s3]),
        (d3, &src[s3..s4]),
        (d4, &src[s4..]),
    ] {
        decode_stream(d, s, dtable)?;
    }
    Ok(())
}
