use super::{inflate_zstd, le_u32, le_u64};
use nanocode_sync::{Atom, SectionBytes};
use std::{ops::Range, sync::Arc};
const VERSION: u8 = 1;
const HEAD: usize = 32;
const CHUNK: usize = 24;
struct Chunk {
    frame: Range<usize>,
    plain_len: usize,
}
pub(crate) struct WireText {
    section: SectionBytes,
    chunks: Box<[Chunk]>,
    places: Box<[(u32, u32, u32)]>,
    last: Atom<Option<(usize, Arc<[u8]>)>>,
}
impl WireText {
    pub(crate) fn parse(section: &SectionBytes) -> Option<Self> {
        let head = section.read(0..HEAD.min(section.len()))?;
        if head.len() < HEAD || head[0] != VERSION {
            return None;
        }
        let count = le_u32(&head, 4) as usize;
        let total = le_u32(&head, 8) as usize;
        let lengths_at = HEAD.checked_add(count.checked_mul(CHUNK)?)?;
        let seed_at = lengths_at.checked_add(le_u32(&head, 12) as usize)?;
        let frames_at = seed_at.checked_add(le_u32(&head, 16) as usize)?;
        let frames_len = usize::try_from(le_u64(&head, 20)).ok()?;
        if frames_at.checked_add(frames_len)? != section.len() {
            return None;
        }
        let front = section.read(0..frames_at)?;
        let bytes: &[u8] = &front;
        let lengths = inflate_zstd(
            bytes.get(lengths_at..seed_at)?,
            &[],
            total.checked_mul(4)?,
            true,
        )?;
        let (mut chunks, mut places, mut next) = (
            Vec::with_capacity(count),
            Vec::with_capacity(total),
            0_usize,
        );
        for chunk in 0..count {
            let e = HEAD + chunk * CHUNK;
            let frame_at = frames_at.checked_add(usize::try_from(le_u64(bytes, e)).ok()?)?;
            let frame_end = frame_at.checked_add(le_u32(bytes, e + 8) as usize)?;
            let plain_len = le_u32(bytes, e + 12) as usize;
            let first = le_u32(bytes, e + 16) as usize;
            let messages = le_u32(bytes, e + 20) as usize;
            if first != next || messages == 0 || frame_end > section.len() {
                return None;
            }
            next = first.checked_add(messages)?;
            let mut start = 0_usize;
            for msg in first..next {
                let len = le_u32(&lengths, msg.checked_mul(4)?) as usize;
                let end = start.checked_add(len)?;
                places.push((
                    u32::try_from(chunk).ok()?,
                    u32::try_from(start).ok()?,
                    u32::try_from(len).ok()?,
                ));
                start = end.checked_add(1)?;
            }
            if start != plain_len.checked_add(1)? {
                return None;
            }
            chunks.push(Chunk {
                frame: frame_at..frame_end,
                plain_len,
            });
        }
        (next == total).then(|| Self {
            section: section.clone(),
            chunks: chunks.into_boxed_slice(),
            places: places.into_boxed_slice(),
            last: Atom::new(None),
        })
    }
    pub(crate) fn len(&self, message: u32) -> Option<usize> {
        self.places
            .get(message as usize)
            .map(|&(_, _, len)| len as usize)
    }
    fn chunk(&self, chunk: usize) -> Option<Arc<[u8]>> {
        if let Some(cached) = self.last.read(|last| {
            last.as_ref()
                .filter(|(held, _)| *held == chunk)
                .map(|(_, p)| Arc::clone(p))
        }) {
            return Some(cached);
        }
        let entry = self.chunks.get(chunk)?;
        let plain: Arc<[u8]> = inflate_zstd(
            &self.section.read(entry.frame.clone())?,
            &[],
            entry.plain_len,
            true,
        )?
        .into();
        self.last.set(Some((chunk, Arc::clone(&plain))));
        Some(plain)
    }
    pub(crate) fn append(&self, message: u32, out: &mut Vec<u8>) -> Option<()> {
        let &(chunk, start, len) = self.places.get(message as usize)?;
        let plain = self.chunk(chunk as usize)?;
        out.extend_from_slice(plain.get(start as usize..start as usize + len as usize)?);
        Some(())
    }
}
