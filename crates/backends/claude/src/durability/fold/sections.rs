use super::{
    ClaudeFold, ColdBlock, Kept, KeptBody, KeptSource, check_wire_message_role, has_thinking_bytes,
    inflate_zstd, le_u16, le_u32, le_u64, wire_text::WireText,
};
use crate::{
    durability::v7,
    sim::{Mutation, mutated},
};
use nanocode_durability_core::FoldError;
use nanocode_sync::SectionBytes;
use std::sync::{Arc, OnceLock};
pub(super) const KIND: u8 = v7::FOLD_COLD_KIND;
const VERSION: u8 = v7::FOLD_COLD_WIRE_VERSION;
const UNNAMED: u32 = u32::MAX;
fn malformed(seq: u64, what: &str) -> FoldError {
    FoldError::Decode {
        seq,
        reason: format!("a Claude fold's cold section has no {what}"),
    }
}
fn content_size(frame: &[u8]) -> Option<u64> {
    match nanocode_zstd::parse_frame_header(frame) {
        Ok(nanocode_zstd::FrameHeader::Zstandard(h)) => h.content_size,
        _ => None,
    }
}
pub(crate) struct FoldIndex {
    section: Arc<[u8]>,
    frames: Box<[(usize, usize, usize)]>,
    plain: usize,
    dictionary: &'static [u8],
    records: Box<[(u8, u32)]>,
    decoded: OnceLock<Option<Decoded>>,
}
struct Decoded {
    plain: Vec<u8>,
    starts: Box<[u32]>,
}
impl FoldIndex {
    fn known(&self, message: u32) -> Option<u32> {
        if message == UNNAMED {
            return None;
        }
        let (flags, len) = self.records[message as usize];
        (flags & v7::RECORD_INDEX_KNOWN != 0).then_some(len)
    }
    pub(crate) fn has_index(&self, message: u32) -> bool {
        self.known(message).is_some_and(|len| len > 0)
    }
    pub(crate) fn is_known_empty(&self, message: u32) -> bool {
        self.known(message) == Some(0)
    }
    pub(crate) fn get(&self, message: u32) -> Option<&[u8]> {
        let len = self.known(message)? as usize;
        if len == 0 {
            return Some(&[]);
        }
        let decoded = self.decoded.get_or_init(|| self.decode()).as_ref()?;
        let start = decoded.starts[message as usize] as usize;
        Some(&decoded.plain[start..start + len])
    }
    fn decode(&self) -> Option<Decoded> {
        let mut plain = Vec::with_capacity(self.plain);
        for &(at, len, size) in &self.frames {
            plain.extend_from_slice(&inflate_zstd(
                &self.section[at..at + len],
                self.dictionary,
                size,
                true,
            )?);
        }
        let mut starts = Vec::with_capacity(self.records.len());
        let mut at = 0_u64;
        for &(_, len) in &self.records {
            starts.push(u32::try_from(at).ok()?);
            at += u64::from(len);
        }
        if at != plain.len() as u64 && !mutated(Mutation::SnapshotIndexUnchecked) {
            return None;
        }
        Some(Decoded {
            plain,
            starts: starts.into_boxed_slice(),
        })
    }
}
fn index_frames(area: &[u8], version: u8) -> Option<Vec<(usize, usize)>> {
    if area.is_empty() {
        return Some(Vec::new());
    }
    if version < v7::FOLD_COLD_GROUPED {
        return Some(vec![(0, area.len())]);
    }
    let count_at = area.len().checked_sub(4)?;
    let count = le_u32(area, count_at) as usize;
    let lens_at = count_at.checked_sub(count.checked_mul(4)?)?;
    let (mut frames, mut at) = (Vec::with_capacity(count), 0_usize);
    for i in 0..count {
        let len = le_u32(area, lens_at + i * 4) as usize;
        frames.push((at, len));
        at = at.checked_add(len)?;
    }
    (at == lens_at).then_some(frames)
}
struct Entry {
    frame_at: usize,
    frame_len: usize,
    plain_len: u32,
    slots: u16,
    bash: bool,
    wire: bool,
}
struct ParsedFront {
    front: Arc<[u8]>,
    version: u8,
    dictionary: &'static [u8],
    index_at: usize,
    index_len: usize,
    frames_at: usize,
    table: Vec<Entry>,
    records: Vec<u8>,
}
impl ParsedFront {
    fn record(&self, n: usize, i: usize) -> (u8, u8, u16, usize, u32) {
        let r = &self.records;
        (
            r[i],
            r[n + i],
            le_u16(r, 2 * n + 2 * i),
            le_u32(r, 4 * n + 4 * i) as usize,
            le_u32(r, 8 * n + 4 * i),
        )
    }
    fn block_of(&self, n: usize, i: usize) -> usize {
        le_u32(&self.records, 4 * n + 4 * i) as usize
    }
}
fn parse_front(
    seq: u64,
    section: &SectionBytes,
    count: usize,
    need_index: bool,
    frames_checked: bool,
    columns_checked: bool,
) -> Result<ParsedFront, FoldError> {
    if section.len() < v7::FOLD_COLD_HEAD {
        return Err(malformed(seq, "head"));
    }
    let front: Arc<[u8]> = match section.whole() {
        Some(whole) => Arc::clone(whole),
        None => {
            let head = section
                .read(0..v7::FOLD_COLD_HEAD)
                .ok_or_else(|| malformed(seq, "head"))?;
            let index_len = if need_index {
                le_u32(&head, 16) as usize
            } else {
                0
            };
            let read_len = (le_u32(&head, 4) as usize)
                .checked_mul(v7::FOLD_COLD_BLOCK)
                .and_then(|t| t.checked_add(v7::FOLD_COLD_HEAD))
                .and_then(|a| a.checked_add(le_u32(&head, 12) as usize))
                .and_then(|a| a.checked_add(index_len))
                .filter(|&a| a <= section.len())
                .ok_or_else(|| malformed(seq, "length its head gives"))?;
            Arc::from(
                section
                    .read(0..read_len)
                    .ok_or_else(|| malformed(seq, "length its head gives"))?
                    .as_ref(),
            )
        }
    };
    let bytes: &[u8] = &front;
    let (version, flags, reserved) = (bytes[0], bytes[1], le_u16(bytes, 2));
    if version > VERSION {
        return Err(FoldError::Decode {
            seq,
            reason: format!(
                "a Claude fold's cold section is at version {version}, past the {VERSION} this reader reads"
            ),
        });
    }
    if version == 0 || flags != 0 || reserved != 0 {
        return Err(malformed(seq, "known version or flags"));
    }
    let block_count = le_u32(bytes, 4) as usize;
    let message_count = le_u32(bytes, 8) as usize;
    let records_len = le_u32(bytes, 12) as usize;
    let index_len = le_u32(bytes, 16) as usize;
    let frames_len =
        usize::try_from(le_u64(bytes, 20)).map_err(|_| malformed(seq, "frames length"))?;
    let dictionary: &'static [u8] = match le_u32(bytes, v7::FOLD_COLD_DICTIONARY_AT) {
        0 => &[],
        id => nanocode_gatelog::shipped(u64::from(id))
            .ok_or_else(|| malformed(seq, "shipped dictionary"))?
            .bytes(),
    };
    let records_at = block_count
        .checked_mul(v7::FOLD_COLD_BLOCK)
        .and_then(|t| t.checked_add(v7::FOLD_COLD_HEAD))
        .ok_or_else(|| malformed(seq, "block table"))?;
    let index_at = records_at
        .checked_add(records_len)
        .ok_or_else(|| malformed(seq, "records"))?;
    let frames_at = index_at
        .checked_add(index_len)
        .ok_or_else(|| malformed(seq, "index area"))?;
    if frames_at.checked_add(frames_len) != Some(section.len()) {
        return Err(malformed(seq, "length its head gives"));
    }
    if message_count != count {
        return Err(malformed(seq, "record for each message"));
    }
    let known = if version >= v7::FOLD_COLD_WIRE_VERSION {
        v7::BLOCK_BASH | v7::BLOCK_WIRE
    } else {
        v7::BLOCK_BASH
    };
    let (mut table, mut next) = (Vec::with_capacity(block_count), 0_usize);
    for block in 0..block_count {
        let base = v7::FOLD_COLD_HEAD + block * v7::FOLD_COLD_BLOCK;
        let frame_at =
            usize::try_from(le_u64(bytes, base)).map_err(|_| malformed(seq, "block frame"))?;
        let frame_len = le_u32(bytes, base + 8) as usize;
        let plain_len = le_u32(bytes, base + 12);
        let slots = le_u16(bytes, base + 16);
        let bflags = le_u16(bytes, base + 18);
        if bflags & !known != 0 || le_u32(bytes, base + 20) != 0 || slots == 0 {
            return Err(malformed(seq, "known block entry"));
        }
        if frames_checked && frame_at != next {
            return Err(malformed(seq, "blocks tiling the frames area"));
        }
        if frame_at
            .checked_add(frame_len)
            .is_none_or(|e| e > frames_len)
        {
            return Err(malformed(seq, "block frame inside the frames area"));
        }
        next = frame_at + frame_len;
        table.push(Entry {
            frame_at,
            frame_len,
            plain_len,
            slots,
            bash: bflags & v7::BLOCK_BASH != 0,
            wire: bflags & v7::BLOCK_WIRE != 0,
        });
    }
    if frames_checked && next != frames_len {
        return Err(malformed(seq, "blocks filling the frames area"));
    }
    let records = match records_len {
        0 if message_count == 0 => Vec::new(),
        0 => return Err(malformed(seq, "records")),
        len => inflate_zstd(
            &bytes[records_at..records_at + len],
            dictionary,
            message_count
                .checked_mul(v7::FOLD_COLD_RECORD)
                .ok_or_else(|| malformed(seq, "records frame of a full column per field"))?,
            columns_checked,
        )
        .ok_or_else(|| malformed(seq, "records frame of a full column per field"))?,
    };
    Ok(ParsedFront {
        front,
        version,
        dictionary,
        index_at,
        index_len,
        frames_at,
        table,
        records,
    })
}
pub(super) fn restore(
    seq: u64,
    section: &SectionBytes,
    count: usize,
    wire: Option<&SectionBytes>,
) -> Result<Vec<Kept>, FoldError> {
    let parsed = parse_front(
        seq,
        section,
        count,
        true,
        !mutated(Mutation::SnapshotFrameUnchecked),
        !mutated(Mutation::SnapshotColumnsUnchecked),
    )?;
    let (slots_checked, index_checked) = (
        !mutated(Mutation::SnapshotSlotsUnchecked),
        !mutated(Mutation::SnapshotIndexUnchecked),
    );
    let bytes: &[u8] = &parsed.front;
    let raw_frames = index_frames(
        &bytes[parsed.index_at..parsed.index_at + parsed.index_len],
        parsed.version,
    )
    .ok_or_else(|| malformed(seq, "index frames tiling the index area"))?;
    let (mut frames, mut index_plain) = (Vec::with_capacity(raw_frames.len()), 0_usize);
    for (at, len) in raw_frames {
        let size = content_size(&bytes[parsed.index_at + at..parsed.index_at + at + len])
            .and_then(|s| usize::try_from(s).ok())
            .ok_or_else(|| malformed(seq, "index frame size"))?;
        index_plain = index_plain
            .checked_add(size)
            .ok_or_else(|| malformed(seq, "index frame size"))?;
        frames.push((parsed.index_at + at, len, size));
    }
    let mut names: Vec<Vec<u32>> = parsed
        .table
        .iter()
        .map(|e| vec![UNNAMED; usize::from(e.slots)])
        .collect();
    let mut clearables: Vec<Vec<u64>> = parsed
        .table
        .iter()
        .map(|e| vec![0_u64; usize::from(e.slots).div_ceil(64)])
        .collect();
    let (mut kept, mut places, mut lens) = (
        Vec::with_capacity(count),
        Vec::with_capacity(count),
        Vec::with_capacity(count),
    );
    let mut indexed = 0_u64;
    for record in 0..count {
        let (kind, flags, slot, block, len) = parsed.record(count, record);
        let message = u32::try_from(record).map_err(|_| malformed(seq, "message position"))?;
        match kind {
            v7::RECORD_INDEXED if flags == 0 && slot == 0 && block == 0 && len == 0 => {
                kept.push(Kept::Indexed(None));
            }
            v7::RECORD_COLD
                if flags & !(v7::RECORD_INDEX_KNOWN | v7::RECORD_CLEARABLE) == 0
                    && (flags & v7::RECORD_INDEX_KNOWN != 0 || len == 0) =>
            {
                match names
                    .get_mut(block)
                    .and_then(|s| s.get_mut(usize::from(slot)))
                {
                    Some(n) if *n != UNNAMED && slots_checked => {
                        return Err(malformed(seq, "slot named once"));
                    }
                    Some(n) => *n = message,
                    None if slots_checked => {
                        return Err(malformed(seq, "record inside its block's slots"));
                    }
                    None => {}
                }
                if flags & v7::RECORD_CLEARABLE != 0 {
                    let s = usize::from(slot);
                    if let Some(w) = clearables.get_mut(block).and_then(|b| b.get_mut(s / 64)) {
                        *w |= 1_u64 << (s % 64);
                    }
                }
                places.push((message, block, slot));
                kept.push(Kept::Indexed(None));
            }
            _ => return Err(malformed(seq, "known record")),
        }
        indexed += u64::from(len);
        lens.push((flags, len));
    }
    if index_checked && indexed != index_plain as u64 {
        return Err(malformed(seq, "indexes filling the index area"));
    }
    let index = Arc::new(FoldIndex {
        section: Arc::clone(&parsed.front),
        frames: frames.into_boxed_slice(),
        plain: index_plain,
        dictionary: parsed.dictionary,
        records: lens.into_boxed_slice(),
        decoded: OnceLock::new(),
    });
    let wire = if parsed.table.iter().any(|e| e.wire) {
        Some(Arc::new(wire.and_then(WireText::parse).ok_or_else(
            || malformed(seq, "request body its blocks name"),
        )?))
    } else {
        None
    };
    if let Some(text) = &wire {
        for (entry, named) in parsed.table.iter().zip(&names) {
            if !entry.wire {
                continue;
            }
            let mut len = 0_u64;
            for &message in named {
                len += text
                    .len(message)
                    .ok_or_else(|| malformed(seq, "request body message for each slot"))?
                    as u64;
            }
            if len != u64::from(entry.plain_len) {
                return Err(malformed(
                    seq,
                    "request body messages as long as their block",
                ));
            }
        }
    }
    let blocks: Vec<Arc<ColdBlock>> = parsed
        .table
        .iter()
        .zip(names)
        .zip(clearables)
        .map(|((entry, named), clearable)| {
            let start = parsed.frames_at + entry.frame_at;
            Arc::new(ColdBlock::kept(
                KeptBody {
                    source: KeptSource::Section(section.clone(), start..start + entry.frame_len),
                    slots: entry.slots,
                    plain_len: entry.plain_len,
                    bash: entry.bash,
                    clearable: clearable.into_boxed_slice(),
                    wire: entry.wire.then(|| {
                        Arc::clone(wire.as_ref().expect("a wire block has its request body"))
                    }),
                    wire_check: None,
                    frame_len: None,
                },
                parsed.dictionary,
                (Arc::clone(&index), named.into_boxed_slice()),
            ))
        })
        .collect();
    for (message, block, slot) in places {
        kept[message as usize] = Kept::Cold(Arc::clone(&blocks[block]), slot);
    }
    Ok(kept)
}
pub(super) fn render_spliced_direct(
    section: &SectionBytes,
    count: usize,
    wire: Option<&SectionBytes>,
    thinking_kept: bool,
    out: &mut Vec<u8>,
) -> Option<bool> {
    if count == 0
        || mutated(Mutation::SnapshotFrameUnchecked)
        || mutated(Mutation::SnapshotSlotsUnchecked)
        || mutated(Mutation::SnapshotIndexUnchecked)
        || mutated(Mutation::SnapshotColumnsUnchecked)
    {
        return None;
    }
    let parsed = parse_front(0, section, count, false, true, true).ok()?;
    let wire_limit = match wire {
        Some(wb) => {
            let wb_head = wb.read(0..32.min(wb.len()))?;
            if wb_head.len() >= 32 && wb_head[0] == 1 {
                (le_u32(&wb_head, 8) as usize).min(count)
            } else {
                0
            }
        }
        None => 0,
    };
    for record in 0..count {
        let (kind, rec_flags, slot, block, len) = parsed.record(count, record);
        if kind != v7::RECORD_COLD
            || rec_flags & !(v7::RECORD_INDEX_KNOWN | v7::RECORD_CLEARABLE) != 0
            || (rec_flags & v7::RECORD_INDEX_KNOWN == 0 && len != 0)
        {
            return None;
        }
        let entry = parsed.table.get(block)?;
        if slot >= entry.slots || (entry.wire && record >= wire_limit) {
            return None;
        }
    }
    let (mut prev_system, mut has_system) = (false, false);
    let mut cached: Option<(usize, Vec<u8>, Vec<u32>)> = None;
    let mut record = 0usize;
    while record < count {
        let block = parsed.block_of(count, record);
        if parsed.table[block].wire {
            let run_start = record;
            while record < count && parsed.table[parsed.block_of(count, record)].wire {
                record += 1;
            }
            ClaudeFold::append_wire_body_range(
                wire?,
                run_start,
                record,
                thinking_kept,
                &mut prev_system,
                &mut has_system,
                out,
            )?;
            continue;
        }
        let slot = le_u16(&parsed.records, 2 * count + 2 * record) as usize;
        if cached.as_ref().is_none_or(|(b, _, _)| *b != block) {
            let entry = parsed.table.get(block)?;
            let start = parsed.frames_at + entry.frame_at;
            let frame_bytes = section.read(start..start + entry.frame_len)?;
            let raw: &[u8] = &frame_bytes;
            if raw.len() < 16 {
                return None;
            }
            let (entries, plain_len, comp_len) = (
                le_u32(raw, 0) as usize,
                le_u32(raw, 4),
                usize::try_from(le_u64(raw, 8)).ok()?,
            );
            let comp_end = 16usize.checked_add(comp_len)?;
            if entries != usize::from(entry.slots)
                || plain_len != entry.plain_len
                || comp_end.checked_add(entries.checked_mul(4)?)? > raw.len()
            {
                return None;
            }
            let plain = inflate_zstd(
                &raw[16..comp_end],
                parsed.dictionary,
                plain_len as usize,
                true,
            )?;
            let (mut ends, mut last_end) = (Vec::with_capacity(entries), 0u32);
            for i in 0..entries {
                let end = le_u32(raw, comp_end + i * 4);
                if end < last_end || end > plain_len {
                    return None;
                }
                ends.push(end);
                last_end = end;
            }
            if last_end != plain_len {
                return None;
            }
            cached = Some((block, plain, ends));
        }
        let (_, plain, ends) = cached.as_ref()?;
        let start = slot.checked_sub(1).map_or(0, |p| ends[p] as usize);
        let msg = plain.get(start..*ends.get(slot)? as usize)?;
        if (!thinking_kept && has_thinking_bytes(msg))
            || !check_wire_message_role(msg, &mut prev_system, &mut has_system)
        {
            return None;
        }
        if !out.is_empty() {
            out.push(b',');
        }
        out.extend_from_slice(msg);
        record += 1;
    }
    (!out.is_empty() && !prev_system).then_some(has_system)
}
