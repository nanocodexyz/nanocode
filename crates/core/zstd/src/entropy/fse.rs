use crate::{
    entropy::bitstream::{BitDStream, BitDStreamStatus, highbit32},
    error::{Error, Result},
};

pub(crate) const TABLELOG_MAX: usize = 9;
pub(crate) const SYMBOLVALUE_MAX: usize = 255;
const TABLESIZE_MAX: usize = 1 << TABLELOG_MAX;

#[derive(Clone, Copy, Default)]
pub(crate) struct SequenceDecodeEntry {
    pub(crate) new_state: u16,
    pub(crate) nb_bits: u8,
    pub(crate) nb_additional_bits: u8,
    pub(crate) baseline: u32,
}

#[derive(Clone)]
#[repr(align(64))]
pub(crate) struct SequenceDTable {
    pub(crate) table_log: u16,
    pub(crate) entries: [SequenceDecodeEntry; TABLESIZE_MAX],
}

impl Default for SequenceDTable {
    fn default() -> Self {
        Self {
            table_log: 0,
            entries: [SequenceDecodeEntry::default(); TABLESIZE_MAX],
        }
    }
}

#[inline(always)]
pub(crate) const fn table_step(table_size: usize) -> usize {
    (table_size >> 1) + (table_size >> 3) + 3
}

pub(crate) fn read_ncount(
    norm: &mut [i16],
    max_symbol_value: &mut u32,
    table_log: &mut u32,
    src: &[u8],
    max_table_log: usize,
) -> Result<usize> {
    let max_idx = usize::try_from(*max_symbol_value).map_err(|_| Error::MaxSymbolValueTooLarge)?;
    if max_idx > SYMBOLVALUE_MAX || max_idx >= norm.len() {
        return Err(Error::MaxSymbolValueTooLarge);
    }
    if max_table_log > TABLELOG_MAX {
        return Err(Error::TableLogTooLarge);
    }
    if src.len() < 4 {
        let mut buf = [0u8; 4];
        buf[..src.len()].copy_from_slice(src);
        let len = read_ncount(norm, max_symbol_value, table_log, &buf, max_table_log)?;
        if len > src.len() {
            return Err(Error::Corruption("truncated FSE ncount"));
        }
        return Ok(len);
    }
    norm[..=max_idx].fill(0);
    let read_u32 = |off: usize| u32::from_le_bytes(src[off..off + 4].try_into().unwrap());
    let can_reload = |ip: usize, bits: i32| {
        ip.checked_add((bits >> 3) as usize)
            .and_then(|n| n.checked_add(4))
            .is_some_and(|e| e <= src.len())
    };
    let mut bit_stream = read_u32(0);
    let mut nb_bits = ((bit_stream & 0xF) as i32) + 5;
    if nb_bits > max_table_log as i32 {
        return Err(Error::TableLogTooLarge);
    }
    bit_stream >>= 4;
    let mut bit_count = 4i32;
    *table_log = nb_bits as u32;
    let mut remaining = (1i32 << nb_bits) + 1;
    let mut threshold = 1i32 << nb_bits;
    nb_bits += 1;
    let (mut charnum, mut ip, mut prev0) = (0usize, 0usize, false);
    while remaining > 1 && charnum <= max_idx {
        if prev0 {
            let mut n0 = charnum;
            while (bit_stream & 0xFFFF) == 0xFFFF {
                n0 += 24;
                if ip + 6 <= src.len() {
                    ip += 2;
                    bit_stream = read_u32(ip) >> bit_count;
                } else {
                    bit_stream >>= 16;
                    bit_count += 16;
                }
            }
            while (bit_stream & 3) == 3 {
                n0 += 3;
                bit_stream >>= 2;
                bit_count += 2;
            }
            n0 += (bit_stream & 3) as usize;
            bit_count += 2;
            if n0 > max_idx {
                return Err(Error::MaxSymbolValueTooSmall);
            }
            norm[charnum..n0].fill(0);
            charnum = n0;
            if can_reload(ip, bit_count) {
                ip += (bit_count >> 3) as usize;
                bit_count &= 7;
                bit_stream = read_u32(ip) >> bit_count;
            } else {
                bit_stream >>= 2;
            }
        }
        let max = (2 * threshold - 1) - remaining;
        let mut count;
        if (bit_stream & (threshold as u32 - 1)) < max as u32 {
            count = (bit_stream & (threshold as u32 - 1)) as i32;
            bit_count += nb_bits - 1;
        } else {
            count = (bit_stream & ((2 * threshold - 1) as u32)) as i32;
            if count >= threshold {
                count -= max;
            }
            bit_count += nb_bits;
        }
        count -= 1;
        remaining -= count.abs();
        norm[charnum] = count as i16;
        charnum += 1;
        prev0 = count == 0;
        while remaining < threshold {
            nb_bits -= 1;
            threshold >>= 1;
        }
        if can_reload(ip, bit_count) {
            ip += (bit_count >> 3) as usize;
            bit_count &= 7;
        } else {
            bit_count -= (8 * (src.len().saturating_sub(4).saturating_sub(ip))) as i32;
            ip = src.len() - 4;
        }
        bit_stream = read_u32(ip) >> (bit_count & 31);
    }
    if remaining != 1 || bit_count > 32 {
        return Err(Error::Corruption("invalid FSE ncount"));
    }
    *max_symbol_value = charnum as u32 - 1;
    Ok(ip + ((bit_count + 7) >> 3) as usize)
}

pub(crate) const fn build_rle_sequence_dtable(
    out: &mut SequenceDTable,
    symbol: u8,
    mapping: Option<(&[u32], &[u8])>,
) {
    let (baseline, nb_additional_bits) = sequence_symbol_fields(symbol, mapping);
    out.table_log = 0;
    out.entries[0] = SequenceDecodeEntry {
        new_state: 0,
        nb_bits: 0,
        nb_additional_bits,
        baseline,
    };
}

pub(crate) fn build_sequence_dtable(
    out: &mut SequenceDTable,
    norm: &[i16],
    max_symbol_value: u32,
    table_log: u32,
    mapping: Option<(&[u32], &[u8])>,
) -> Result<()> {
    let max_idx = usize::try_from(max_symbol_value).map_err(|_| Error::MaxSymbolValueTooLarge)?;
    if max_idx > SYMBOLVALUE_MAX || max_idx >= norm.len() {
        return Err(Error::MaxSymbolValueTooLarge);
    }
    if table_log == 0 {
        return Err(Error::Corruption("FSE table log must be non-zero"));
    }
    if table_log as usize > TABLELOG_MAX {
        return Err(Error::TableLogTooLarge);
    }
    let table_size = 1usize << table_log;
    let mask = table_size - 1;
    let mut table_symbol = [0u8; TABLESIZE_MAX];
    let mut symbol_next = [0u16; SYMBOLVALUE_MAX + 1];
    let mut high = table_size - 1;
    for sym in 0..=max_idx {
        if norm[sym] == -1 {
            table_symbol[high] = sym as u8;
            symbol_next[sym] = 1;
            high = high.saturating_sub(1);
        } else {
            symbol_next[sym] = norm[sym].max(0) as u16;
        }
    }
    let step = table_step(table_size);
    let mut pos = 0usize;
    for sym in 0..=max_idx {
        for _ in 0..norm[sym].max(0) {
            table_symbol[pos] = sym as u8;
            pos = (pos + step) & mask;
            while pos > high {
                pos = (pos + step) & mask;
            }
        }
    }
    if pos != 0 {
        return Err(Error::Generic);
    }
    out.table_log = table_log as u16;
    for idx in 0..table_size {
        let sym = table_symbol[idx];
        let next = u32::from(symbol_next[usize::from(sym)]);
        symbol_next[usize::from(sym)] = symbol_next[usize::from(sym)].wrapping_add(1);
        let nb_bits = (table_log - highbit32(next)) as u8;
        let new_state = ((next << nb_bits) - table_size as u32) as u16;
        let (baseline, nb_additional_bits) = sequence_symbol_fields(sym, mapping);
        out.entries[idx] = SequenceDecodeEntry {
            new_state,
            nb_bits,
            nb_additional_bits,
            baseline,
        };
    }
    Ok(())
}

const fn sequence_symbol_fields(symbol: u8, mapping: Option<(&[u32], &[u8])>) -> (u32, u8) {
    match mapping {
        Some((baselines, extra_bits)) => {
            let s = symbol as usize;
            (
                if s < baselines.len() { baselines[s] } else { 0 },
                if s < extra_bits.len() {
                    extra_bits[s]
                } else {
                    0
                },
            )
        }
        None => (0, symbol),
    }
}

#[inline(always)]
fn decode_symbol(state: &mut usize, bit_d: &mut BitDStream<'_>, dt: &SequenceDTable) -> u8 {
    let info = dt.entries[*state];
    *state = usize::from(info.new_state) + bit_d.read_bits(u32::from(info.nb_bits)) as usize;
    info.nb_additional_bits
}

pub(crate) fn decompress(
    dst: &mut [u8],
    src: &[u8],
    mut max_symbol_value: u32,
    max_table_log: usize,
) -> Result<usize> {
    let mut norm = [0i16; SYMBOLVALUE_MAX + 1];
    let mut table_log = 0u32;
    let ncount_len = read_ncount(
        &mut norm,
        &mut max_symbol_value,
        &mut table_log,
        src,
        max_table_log,
    )?;
    let mut dt = SequenceDTable::default();
    build_sequence_dtable(&mut dt, &norm, max_symbol_value, table_log, None)?;
    let mut bit_d = BitDStream::new(&src[ncount_len..])?;
    let s1 = bit_d.read_bits(u32::from(dt.table_log)) as usize;
    let _ = bit_d.reload();
    let s2 = bit_d.read_bits(u32::from(dt.table_log)) as usize;
    if bit_d.reload() == BitDStreamStatus::Overflow {
        return Err(Error::Corruption(
            "FSE bitstream too short for initial states",
        ));
    }
    let mut states = [s1, s2];
    let (mut op, mut cur) = (0usize, 0usize);
    loop {
        if op + 2 > dst.len() {
            return Err(Error::DstSizeTooSmall);
        }
        dst[op] = decode_symbol(&mut states[cur], &mut bit_d, &dt);
        op += 1;
        cur ^= 1;
        if bit_d.reload() == BitDStreamStatus::Overflow {
            dst[op] = decode_symbol(&mut states[cur], &mut bit_d, &dt);
            op += 1;
            break;
        }
    }
    Ok(op)
}
