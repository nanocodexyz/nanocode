use std::sync::{Arc, OnceLock};

use nanocode_durability_core::{FoldError, LazyBytes, SectionSource};
use nanocode_gatelog::ChunkRead;
use nanocode_gatelog::sections::{Hole, HoleRow, chunk_holds};
use nanocode_sync::Atom;

pub(crate) struct LazyHole {
    reader: Arc<dyn ChunkRead>,
    session_key: u64,
    rows: Vec<HoleRow>,
    len: u64,
    last: Atom<Option<(usize, Arc<[u8]>)>>,
    whole: OnceLock<Arc<[u8]>>,
}

impl LazyHole {
    pub(crate) fn of(reader: &Arc<dyn ChunkRead>, session_key: u64, hole: Hole) -> Self {
        Self {
            reader: Arc::clone(reader),
            session_key,
            len: hole.len as u64,
            rows: hole.rows,
            last: Atom::new(None),
            whole: OnceLock::new(),
        }
    }

    pub(crate) fn keys(&self) -> Vec<Vec<u8>> {
        self.rows.iter().map(|row| row.key.clone()).collect()
    }

    pub(crate) fn lengths_hold(&self) -> bool {
        if crate::sim::mutated(crate::sim::Mutation::SnapshotLazyUnchecked) {
            return true;
        }
        self.reader.lengths(&self.keys()).is_ok_and(|lengths| {
            lengths
                .iter()
                .zip(&self.rows)
                .all(|(len, row)| *len == Some(row.len as u64))
        })
    }

    fn row(&self, index: usize) -> Option<Arc<[u8]>> {
        if let Some((held, bytes)) = self.last.get().as_ref()
            && *held == index
        {
            return Some(Arc::clone(bytes));
        }
        let row = &self.rows[index];
        let body = self
            .reader
            .read(std::slice::from_ref(&row.key))
            .ok()?
            .pop()
            .flatten()?;
        crate::sim::read_lazy_rows(1);
        if body.len() != row.len || !chunk_holds(self.session_key, &body, row.check) {
            return None;
        }
        let body: Arc<[u8]> = body.into();
        self.last.set(Some((index, Arc::clone(&body))));
        Some(body)
    }
}

impl LazyBytes for LazyHole {
    fn len(&self) -> u64 {
        self.len
    }

    fn read(&self, at: u64, len: u64) -> Option<Vec<u8>> {
        let start = usize::try_from(at).ok()?;
        let end = start.checked_add(usize::try_from(len).ok()?)?;
        if end as u64 > self.len {
            return None;
        }
        if self.materialize()
            && let Some(whole) = self.whole.get()
        {
            return Some(whole[start..end].to_vec());
        }
        let mut out = Vec::with_capacity(end - start);
        let first = self.rows.partition_point(|row| row.at + row.len <= start);
        for (index, row) in self.rows.iter().enumerate().skip(first) {
            if row.at >= end {
                break;
            }
            let body = self.row(index)?;
            let from = start.max(row.at) - row.at;
            let to = end.min(row.at + row.len) - row.at;
            out.extend_from_slice(&body[from..to]);
        }
        (out.len() == end - start).then_some(out)
    }

    fn materialize(&self) -> bool {
        if self.whole.get().is_some() {
            return true;
        }
        let Ok(bodies) = self.reader.read(&self.keys()) else {
            return false;
        };
        crate::sim::read_lazy_rows(self.rows.len() as u64);
        let mut whole = Vec::with_capacity(usize::try_from(self.len).unwrap_or(0));
        for (body, row) in bodies.into_iter().zip(&self.rows) {
            let Some(body) = body else {
                return false;
            };
            if body.len() != row.len || !chunk_holds(self.session_key, &body, row.check) {
                return false;
            }
            whole.extend_from_slice(&body);
        }
        let _ = self.whole.set(whole.into());
        true
    }
}

pub(crate) struct LazySection {
    pub(crate) bytes: Arc<[u8]>,
    pub(crate) at: usize,
    pub(crate) hole: Arc<LazyHole>,
}

impl SectionSource for LazySection {
    fn section_len(&self) -> u64 {
        self.bytes.len() as u64 + self.hole.len
    }

    fn hold(&self) -> Result<(), FoldError> {
        match self.hole.materialize() {
            true => Ok(()),
            false => Err(FoldError::Encode(
                "a lazily read snapshot section lost a chunk row".to_owned(),
            )),
        }
    }

    fn write_section(
        &self,
        write: &mut dyn FnMut(&[u8]) -> Result<(), FoldError>,
    ) -> Result<(), FoldError> {
        if !self.hole.materialize() {
            return Err(FoldError::Encode(
                "a lazily read snapshot section lost a chunk row".to_owned(),
            ));
        }
        let hole = self
            .hole
            .read(0, self.hole.len)
            .ok_or_else(|| FoldError::Encode("a lazily read hole reads back".to_owned()))?;
        write(&self.bytes[..self.at])?;
        write(&hole)?;
        write(&self.bytes[self.at..])
    }
}
