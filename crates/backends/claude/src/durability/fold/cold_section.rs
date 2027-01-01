use super::{
    ColdBlock, ColdIndexes, FOLD_COLD_BYTES, FoldError, FoldMessages, Kept, Packing, Raw, Results,
    combined_check, le_u64, put_u16, put_u32, put_u64,
};
use crate::durability::v7;
use crate::sim::{Mutation, loose_blocks_small, mutated, record_wired};
use nanocode_durability_core::SectionSource;
use std::{collections::HashMap, sync::Arc};
const SMALL_LOOSE_BYTES: usize = 256;
pub(crate) struct FoldCold {
    head: [u8; v7::FOLD_COLD_HEAD],
    table: Vec<u8>,
    records: Vec<u8>,
    index: Vec<u8>,
    index_cut: usize,
    blocks: Vec<Arc<ColdBlock>>,
    wired: Vec<bool>,
    frames_len: u64,
    settled: Option<(u64, u64)>,
}
#[derive(Default)]
struct Records {
    bytes: Vec<u8>,
    count: usize,
    at: usize,
}
impl Records {
    fn with_count(count: usize) -> Self {
        Self {
            bytes: vec![0; count * v7::FOLD_COLD_RECORD],
            count,
            at: 0,
        }
    }
    fn push(&mut self, kind: u8, flags: u8, slot: u16, block: u32, len: u32) {
        let (n, i) = (self.count, self.at);
        assert!(i < n, "a fold cold section writes one record per message");
        let b = &mut self.bytes;
        b[i] = kind;
        b[n + i] = flags;
        b[2 * n + 2 * i..2 * n + 2 * i + 2].copy_from_slice(&slot.to_le_bytes());
        b[4 * n + 4 * i..4 * n + 4 * i + 4].copy_from_slice(&block.to_le_bytes());
        b[8 * n + 4 * i..8 * n + 4 * i + 4].copy_from_slice(&len.to_le_bytes());
        self.at += 1;
    }
    fn finish(self) -> Vec<u8> {
        assert_eq!(
            self.at, self.count,
            "a fold cold section writes one record per message"
        );
        self.bytes
    }
}
#[derive(Default)]
struct Writing {
    blocks: Vec<Option<Arc<ColdBlock>>>,
    ordinals: HashMap<*const ColdBlock, u32>,
    last: Option<(*const ColdBlock, u32)>,
    records: Records,
    index: Vec<u8>,
    index_area: Vec<u8>,
    index_lens: Vec<u8>,
    index_cut: usize,
    loose: Vec<Raw>,
    loose_bytes: usize,
    loose_block: Option<u32>,
    loose_from: Option<usize>,
    places: Vec<(u32, u16)>,
}
impl Writing {
    fn record(
        &mut self,
        kind: u8,
        flags: u8,
        slot: u16,
        block: u32,
        entry: &[u8],
    ) -> Result<(), FoldError> {
        self.records
            .push(kind, flags, slot, block, len32(entry.len())?);
        if kind == v7::RECORD_COLD {
            self.places.push((block, slot));
        }
        self.index.extend_from_slice(entry);
        if self.records.at % v7::FOLD_COLD_INDEX_GROUP == 0 {
            self.flush_index_group()?;
        }
        Ok(())
    }
    fn flush_index_group(&mut self) -> Result<(), FoldError> {
        let compressed = frame(&self.index)?;
        self.index_cut = self.index_area.len();
        put_u32(&mut self.index_lens, len32(compressed.len())?);
        self.index_area.extend_from_slice(&compressed);
        self.index.clear();
        Ok(())
    }
    fn finish_index(&mut self) -> Result<(Vec<u8>, usize), FoldError> {
        if self.index.is_empty() && self.index_lens.is_empty() {
            return Ok((Vec::new(), 0));
        }
        if !self.index.is_empty() {
            self.flush_index_group()?;
        }
        self.index.shrink_to_fit();
        let count = self.index_lens.len() / 4;
        let mut area = std::mem::take(&mut self.index_area);
        area.extend_from_slice(&self.index_lens);
        put_u32(&mut area, len32(count)?);
        self.index_lens.clear();
        self.index_lens.shrink_to_fit();
        Ok((area, self.index_cut))
    }
    fn cold(&mut self, block: &Arc<ColdBlock>, slot: u16, entry: &[u8]) -> Result<(), FoldError> {
        let at = Arc::as_ptr(block);
        let fresh = len32(self.blocks.len())?;
        let ordinal = match self.last {
            Some((last, ord)) if last == at => ord,
            _ => *self.ordinals.entry(at).or_insert(fresh),
        };
        self.last = Some((at, ordinal));
        if ordinal == fresh {
            self.blocks.push(Some(Arc::clone(block)));
        }
        self.record(
            v7::RECORD_COLD,
            flags(block.slot_clearable(slot)),
            slot,
            ordinal,
            entry,
        )
    }
    fn loose(&mut self, mut raw: Raw, entry: &[u8]) -> Result<(), FoldError> {
        let entry: Arc<[u8]> = match &raw.index {
            Some(held) if **held == *entry => Arc::clone(held),
            _ => Arc::from(entry),
        };
        raw.index = Some(Arc::clone(&entry));
        let block = match self.loose_block {
            Some(b) => b,
            None => {
                let b = len32(self.blocks.len())?;
                self.loose_from.get_or_insert(self.blocks.len());
                self.blocks.push(None);
                self.loose_block = Some(b);
                b
            }
        };
        let slot = u16::try_from(self.loose.len()).expect("a writer block's slots fit u16");
        self.record(
            v7::RECORD_COLD,
            flags(!matches!(raw.results, Results::None)),
            slot,
            block,
            &entry,
        )?;
        self.loose_bytes += raw.json.len();
        self.loose.push(raw);
        let full = if loose_blocks_small() {
            SMALL_LOOSE_BYTES
        } else {
            FOLD_COLD_BYTES
        };
        if self.loose_bytes >= full || self.loose.len() >= usize::from(u16::MAX) {
            self.flush();
        }
        Ok(())
    }
    fn flush(&mut self) {
        if let Some(block) = self.loose_block.take() {
            self.blocks[block as usize] = Some(ColdBlock::seal(std::mem::take(&mut self.loose)));
            self.loose_bytes = 0;
        }
    }
}
impl SectionSource for FoldCold {
    fn section_len(&self) -> u64 {
        self.len()
    }
    fn regions(&self) -> Vec<(u64, Option<u64>)> {
        let [front, records, index, _] = self.parts();
        let (table_at, index_at) = (self.head.len() as u64, front + records);
        let frames_at = index_at + index;
        let (table_cut, frames_cut) = self.settled.map_or((None, None), |(t, f)| {
            (Some(table_at + t), Some(frames_at + f))
        });
        vec![
            (table_at, table_cut),
            (front, None),
            (index_at, Some(index_at + self.index_cut as u64)),
            (frames_at, frames_cut),
        ]
    }
    fn write_section(
        &self,
        write: &mut dyn FnMut(&[u8]) -> Result<(), FoldError>,
    ) -> Result<(), FoldError> {
        self.write_into(write)
    }
}
impl FoldCold {
    pub(super) fn of(
        messages: &FoldMessages,
        packing: &Packing,
        wire: Option<&[u64]>,
    ) -> Result<Self, FoldError> {
        assert_eq!(
            packing.ends.len(),
            messages.len(),
            "a fold cold section reads its fold's own measure"
        );
        let mut writing = Writing {
            records: Records::with_count(messages.len()),
            index: Vec::with_capacity(packing.indexes.len()),
            ..Writing::default()
        };
        let mut start = 0;
        let mut cached_indexes: Option<(*const ColdBlock, ColdIndexes)> = None;
        for ((kept, &end), &borrowed) in messages.iter().zip(&packing.ends).zip(&packing.borrowed) {
            let prev = start;
            start = end;
            match &kept {
                Kept::Indexed(_) => writing.record(v7::RECORD_INDEXED, 0, 0, 0, &[])?,
                Kept::Cold(block, slot) => {
                    let entry = if borrowed {
                        let ptr = Arc::as_ptr(block);
                        if cached_indexes.as_ref().map(|(p, _)| *p) != Some(ptr) {
                            cached_indexes =
                                block.read_cold_indexes_transient().map(|idx| (ptr, idx));
                        }
                        let transient = cached_indexes
                            .as_ref()
                            .filter(|(p, _)| *p == ptr)
                            .map(|(_, i)| i);
                        block
                            .known_index_with(*slot, transient)
                            .expect("a borrowed index stays on its message")
                    } else {
                        &packing.indexes[prev..end]
                    };
                    writing.cold(block, *slot, entry)?;
                }
                Kept::Raw(_) | Kept::Message(_) => {
                    let entry = if borrowed {
                        kept.own_index()
                            .expect("a borrowed index stays on its message")
                    } else {
                        &packing.indexes[prev..end]
                    };
                    let raw = match &kept {
                        Kept::Raw(raw) => (**raw).clone(),
                        Kept::Message(boxed) => Raw::of(&boxed.0),
                        _ => unreachable!(),
                    };
                    writing.loose(raw, entry)?;
                }
            }
        }
        writing.flush();
        let (index, index_cut) = writing.finish_index()?;
        let blocks: Vec<_> = writing
            .blocks
            .into_iter()
            .map(|b| b.expect("every writer block is sealed"))
            .collect();
        let wired = match wire {
            Some(checks) => wired(&blocks, &writing.places, &writing.records, checks),
            None => vec![false; blocks.len()],
        };
        let records = frame(&writing.records.finish())?;
        let mut table = Vec::with_capacity(blocks.len() * v7::FOLD_COLD_BLOCK);
        let mut frames_len = 0_u64;
        for (block, &is_wired) in blocks.iter().zip(&wired) {
            let body_len = if is_wired {
                block.wire_body_len()
            } else {
                block.body_len()
            };
            put_u64(&mut table, frames_len);
            put_u32(
                &mut table,
                u32::try_from(body_len).map_err(|_| encode("a cold block body fits u32"))?,
            );
            put_u32(&mut table, block.plain_len_bytes());
            put_u16(
                &mut table,
                u16::try_from(block.slots()).expect("a cold block's slots fit u16"),
            );
            let bflags = (if block.may_hold_bash() {
                v7::BLOCK_BASH
            } else {
                0
            }) | if is_wired { v7::BLOCK_WIRE } else { 0 };
            put_u16(&mut table, bflags);
            put_u32(&mut table, 0);
            frames_len += body_len;
        }
        let any_wired = wired.iter().any(|&w| w);
        let settled = any_wired.then(|| {
            let trailing = wired.iter().rev().take_while(|&&w| !w).count();
            let settled = (blocks.len() - trailing).min(writing.loose_from.unwrap_or(usize::MAX));
            let off = settled * v7::FOLD_COLD_BLOCK;
            let frames = if off + 8 <= table.len() {
                le_u64(&table, off)
            } else {
                frames_len
            };
            (off as u64, frames)
        });
        let mut head = [0_u8; v7::FOLD_COLD_HEAD];
        head[0] = if any_wired {
            v7::FOLD_COLD_WIRE_VERSION
        } else {
            v7::FOLD_COLD_VERSION
        };
        head[4..8].copy_from_slice(&len32(blocks.len())?.to_le_bytes());
        head[8..12].copy_from_slice(&len32(messages.len())?.to_le_bytes());
        head[12..16].copy_from_slice(&len32(records.len())?.to_le_bytes());
        head[16..20].copy_from_slice(&len32(index.len())?.to_le_bytes());
        head[20..28].copy_from_slice(&frames_len.to_le_bytes());
        Ok(Self {
            head,
            table,
            records,
            index,
            index_cut,
            blocks,
            wired,
            frames_len,
            settled,
        })
    }
    pub(crate) fn len(&self) -> u64 {
        (self.head.len() + self.table.len() + self.records.len() + self.index.len()) as u64
            + self.frames_len
    }
    pub(crate) fn parts(&self) -> [u64; 4] {
        [
            (self.head.len() + self.table.len()) as u64,
            self.records.len() as u64,
            self.index.len() as u64,
            self.frames_len,
        ]
    }
    pub(crate) fn write_into(
        &self,
        write: &mut dyn FnMut(&[u8]) -> Result<(), FoldError>,
    ) -> Result<(), FoldError> {
        write(&self.head)?;
        write(&self.table)?;
        write(&self.records)?;
        write(&self.index)?;
        for (block, &wire) in self.blocks.iter().zip(&self.wired) {
            write(&if wire {
                block.wire_body()
            } else {
                block.body()
            })?;
        }
        Ok(())
    }
}
fn wired(
    blocks: &[Arc<ColdBlock>],
    places: &[(u32, u16)],
    records: &Records,
    checks: &[u64],
) -> Vec<bool> {
    let mut named: Vec<Vec<u32>> = blocks.iter().map(|b| vec![u32::MAX; b.slots()]).collect();
    let mut place = places.iter();
    for at in 0..records.count {
        if records.bytes[at] == v7::RECORD_COLD
            && let Some(&(block, slot)) = place.next()
            && let Some(name) = named
                .get_mut(block as usize)
                .and_then(|s| s.get_mut(usize::from(slot)))
        {
            *name = at as u32;
        }
    }
    let unchecked = mutated(Mutation::SnapshotWireUnchecked);
    let wired: Vec<bool> = blocks
        .iter()
        .zip(named)
        .map(|(block, named)| {
            if unchecked {
                return true;
            }
            if named.contains(&u32::MAX) {
                return false;
            }
            named
                .iter()
                .map(|&m| checks.get(m as usize).copied())
                .collect::<Option<Vec<_>>>()
                .is_some_and(|w| combined_check(&w) == block.wire_check())
        })
        .collect();
    record_wired(wired.iter().filter(|&&w| w).count());
    wired
}
const fn flags(clearable: bool) -> u8 {
    v7::RECORD_INDEX_KNOWN | if clearable { v7::RECORD_CLEARABLE } else { 0 }
}
fn frame(bytes: &[u8]) -> Result<Vec<u8>, FoldError> {
    nanocode_zstd::compress(bytes, v7::FOLD_COLD_FRAME_LEVEL)
        .map_err(|e| FoldError::Encode(e.to_string()))
}
fn len32(len: usize) -> Result<u32, FoldError> {
    u32::try_from(len).map_err(|_| encode("a fold cold section's counts fit u32"))
}
fn encode(what: &str) -> FoldError {
    FoldError::Encode(what.to_owned())
}
