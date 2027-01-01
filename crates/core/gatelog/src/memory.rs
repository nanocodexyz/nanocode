use std::collections::BTreeMap;
use std::future::ready;
use std::sync::atomic::{AtomicU8, AtomicU64, Ordering};
use std::sync::{Arc, OnceLock};

use nanocode_durability_core::{StoreError, StoreFuture};
use nanocode_sync::{Atom, OrdMap};

use crate::store::{
    ChunkKey, ChunkSink, GateError, GateStore, Head, LiveSink, Session, SnapshotRows, SnapshotSink,
    Tip, check,
};
use crate::wire::{Encoded, FRAME_HASH, GateChunks, Hash};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum Fault {
    None,
    Before,
    After,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Meter {
    pub appends: u64,
    pub gate_bytes: u64,
    pub chunk_rows: u64,
    pub chunk_bytes: u64,
    pub templates: u64,
    pub template_bytes: u64,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Reads {
    pub gates: u64,
    pub gate_bytes: u64,
    pub chunks: u64,
    pub chunk_bytes: u64,
    pub tips: u64,
}

#[derive(Clone)]
struct Stored {
    hash: Hash,
    body: Arc<[u8]>,
}

#[derive(Clone, Default)]
struct Memory {
    heads: OrdMap<u64, Tip>,
    names: OrdMap<u64, String>,
    gates: OrdMap<(u64, u64), Arc<[u8]>>,
    chunks: OrdMap<(u64, u64, u32), Stored>,
    templates: OrdMap<Hash, Arc<[u8]>>,
    records: OrdMap<String, Arc<[u8]>>,
    snapshots: OrdMap<String, Arc<[u8]>>,
    snapshot_rows: OrdMap<(String, Vec<u8>), Arc<[u8]>>,
    cells: OrdMap<String, Arc<[u8]>>,
    meter: Meter,
}

impl Memory {
    fn put_template_inner(&mut self, digest: &Hash, body: &[u8]) {
        if !self.templates.contains_key(digest) {
            self.templates.insert(*digest, Arc::from(body));
            self.meter.templates += 1;
            self.meter.template_bytes += body.len() as u64;
        }
    }

    fn session_rows(&self, id: &str) -> impl Iterator<Item = (&(String, Vec<u8>), &Arc<[u8]>)> {
        self.snapshot_rows
            .range((id.to_owned(), Vec::new())..)
            .take_while(move |((owner, _), _)| owner == id)
    }
}

#[derive(Default)]
pub struct MemoryGates {
    memory: Arc<Atom<Memory>>,
    rows: OnceLock<Arc<nanocode_sync::Rows>>,
    fault: AtomicU8,
    read_gates: AtomicU64,
    read_gate_bytes: AtomicU64,
    read_chunks: AtomicU64,
    read_chunk_bytes: AtomicU64,
    unkept: bool,
    read_tips: AtomicU64,
}

impl MemoryGates {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    #[must_use]
    pub fn without_snapshots() -> Self {
        Self {
            unkept: true,
            ..Self::default()
        }
    }

    pub fn fault_next(&self, fault: Fault) {
        self.fault.store(fault as u8, Ordering::SeqCst);
    }

    #[must_use]
    pub fn meter(&self) -> Meter {
        self.memory.read(|m| m.meter)
    }

    #[must_use]
    pub fn reads(&self) -> Reads {
        Reads {
            gates: self.read_gates.load(Ordering::Relaxed),
            gate_bytes: self.read_gate_bytes.load(Ordering::Relaxed),
            chunks: self.read_chunks.load(Ordering::Relaxed),
            chunk_bytes: self.read_chunk_bytes.load(Ordering::Relaxed),
            tips: self.read_tips.load(Ordering::Relaxed),
        }
    }

    #[must_use]
    pub fn copied(&self) -> Self {
        Self {
            memory: Arc::new(Atom::new(self.memory.read(Clone::clone))),
            unkept: self.unkept,
            ..Self::default()
        }
    }

    fn rows(&self) -> &Arc<nanocode_sync::Rows> {
        self.rows.get_or_init(|| {
            nanocode_sync::Rows::new(Arc::new(MemoryRows(Arc::clone(&self.memory))))
        })
    }

    fn rows_lost(&self, id: &str) {
        let prefix = row_prefix(id);
        let lost = self.memory.read(|m| {
            self.rows().unretired().iter().any(|k| {
                k.starts_with(&prefix)
                    && !m
                        .snapshot_rows
                        .contains_key(&(id.to_owned(), k[prefix.len()..].to_vec()))
            })
        });
        if lost {
            crate::sim::row_lost();
        }
    }

    fn take_fault(&self) -> Fault {
        match self.fault.swap(Fault::None as u8, Ordering::SeqCst) {
            b if b == Fault::Before as u8 => Fault::Before,
            b if b == Fault::After as u8 => Fault::After,
            _ => Fault::None,
        }
    }

    fn append_now(
        &self,
        session: &Session,
        head: Head,
        gate: &Encoded,
        claimed: Option<Head>,
    ) -> Result<Head, GateError> {
        let fault = self.take_fault();
        if fault == Fault::Before {
            return Err(GateError::Uncertain);
        }
        let (seq, key, next) = (
            gate.header.seq,
            session.key(),
            head.after(gate.header.kind, gate.header.seq),
        );
        let committed = self.memory.modify(|m| {
            let tip = match (m.heads.get(&key).copied(), claimed) {
                (Some(tip), _) => tip,
                (None, Some(_)) => Tip {
                    head: Head::default(),
                    check: None,
                },
                (None, None) => {
                    return Err(GateError::Backend(StoreError::NotCommitted(
                        "the session was never claimed".to_owned(),
                    )));
                }
            };
            let epoch = claimed.map_or(head.epoch, |r| r.epoch);
            if claimed.is_some_and(|r| tip.head.root != r.root)
                || tip.head.epoch != epoch
                || tip.head.last != head.last
                || seq != head.next()
                || gate.header.epoch != head.epoch
            {
                return Err(GateError::Fenced { head: tip.head });
            }
            if claimed.is_some() {
                m.names.insert(key, session.id().to_owned());
            }
            m.gates.insert((key, seq), Arc::from(gate.bytes.as_slice()));
            for (ord, row) in gate.chunks.iter().enumerate() {
                let ord = u32::try_from(ord).map_err(|_| {
                    GateError::Backend(StoreError::Backend("too many chunk rows".to_owned()))
                })?;
                m.chunks.insert(
                    (key, seq, ord),
                    Stored {
                        hash: row.hash,
                        body: Arc::from(row.body.as_slice()),
                    },
                );
                m.meter.chunk_rows += 1;
                m.meter.chunk_bytes += row.body.len() as u64;
            }
            m.heads.insert(
                key,
                Tip {
                    head: next,
                    check: check(&gate.bytes),
                },
            );
            m.meter.appends += 1;
            m.meter.gate_bytes += gate.bytes.len() as u64;
            Ok(next)
        })?;
        if fault == Fault::After {
            return Err(GateError::Uncertain);
        }
        Ok(committed)
    }

    fn live_now(
        &self,
        session: &Session,
        after: u64,
        until: u64,
        include_history: bool,
        sink: &mut dyn LiveSink,
    ) -> Result<Head, StoreError> {
        let (key, m) = (session.key(), self.memory.get());
        let tip =
            m.heads.get(&key).copied().ok_or_else(|| {
                StoreError::NotCommitted("the session was never claimed".to_owned())
            })?;
        sink.head(tip.head)?;
        let mut first = after.saturating_add(1);
        if !include_history {
            first = first.max(tip.head.first());
        }
        let last = tip.head.last.min(until);
        if first <= last {
            for ((_, seq), record) in m.gates.range((key, first)..=(key, last)) {
                self.read_gates.fetch_add(1, Ordering::Relaxed);
                self.read_gate_bytes
                    .fetch_add(record.len() as u64, Ordering::Relaxed);
                sink.gate(*seq, record)?;
            }
        }
        Ok(tip.head)
    }
}

impl GateStore for MemoryGates {
    fn keeps_records(&self) -> bool {
        true
    }

    fn put_record<'a>(
        &'a self,
        s: &'a Session,
        b: &'a [u8],
    ) -> StoreFuture<'a, Result<(), StoreError>> {
        self.memory.update(|m| {
            m.records.insert(s.id().to_owned(), Arc::from(b));
        });
        Box::pin(ready(Ok(())))
    }

    fn put_record_fenced<'a>(
        &'a self,
        s: &'a Session,
        epoch: u64,
        b: &'a [u8],
    ) -> StoreFuture<'a, Result<(), StoreError>> {
        let cur = self
            .memory
            .read(|m| m.heads.get(&s.key()).map_or(0, |h| h.head.epoch));
        if cur != 0 && cur != epoch {
            return Box::pin(ready(Err(StoreError::NotCommitted(format!(
                "record write fenced: epoch {epoch} != current {cur}"
            )))));
        }
        self.put_record(s, b)
    }

    fn records(&self) -> StoreFuture<'_, Result<Vec<(String, Vec<u8>)>, StoreError>> {
        Box::pin(ready(Ok(self.memory.read(|m| {
            m.records
                .iter()
                .map(|(k, v)| (k.clone(), v.to_vec()))
                .collect()
        }))))
    }

    fn keeps_snapshots(&self) -> bool {
        !self.unkept
    }

    fn put_snapshot<'a>(
        &'a self,
        s: &'a Session,
        b: &'a [u8],
    ) -> StoreFuture<'a, Result<(), StoreError>> {
        self.memory.update(|m| {
            m.snapshots.insert(s.id().to_owned(), Arc::from(b));
        });
        Box::pin(ready(Ok(())))
    }

    fn snapshot<'a>(
        &'a self,
        s: &'a Session,
    ) -> StoreFuture<'a, Result<Option<Vec<u8>>, StoreError>> {
        Box::pin(ready(Ok(self
            .memory
            .read(|m| m.snapshots.get(s.id()).map(|b| b.to_vec())))))
    }

    fn put_snapshot_rows<'a>(
        &'a self,
        s: &'a Session,
        w: SnapshotRows<'a>,
    ) -> StoreFuture<'a, Result<bool, StoreError>> {
        if self.unkept {
            return Box::pin(ready(Ok(false)));
        }
        let id = s.id().to_owned();
        if crate::sim::retires_rows() {
            let (rows, prefix) = (self.rows(), row_prefix(&id));
            if w.cleared {
                rows.retire_prefix(&prefix);
            }
            for suffix in w.dropped.iter().chain(w.rows.iter().map(|(k, _)| k)) {
                rows.retire(&[prefix.as_slice(), suffix].concat());
            }
        }
        self.memory.update(|m| {
            if w.cleared {
                let held: Vec<_> = m.session_rows(&id).map(|(k, _)| k.clone()).collect();
                for k in held {
                    m.snapshot_rows.remove(&k);
                }
            }
            for suffix in w.dropped {
                m.snapshot_rows.remove(&(id.clone(), suffix.clone()));
            }
            m.snapshots.insert(id.clone(), Arc::from(w.head));
            for (suffix, body) in w.rows {
                m.snapshot_rows.insert(
                    (id.clone(), suffix.clone()),
                    Arc::from(body.read().as_ref()),
                );
            }
        });
        self.rows_lost(&id);
        Box::pin(ready(Ok(true)))
    }

    fn snapshot_rows<'a>(
        &'a self,
        s: &'a Session,
        sink: &'a mut dyn SnapshotSink,
    ) -> StoreFuture<'a, Result<(), StoreError>> {
        let id = s.id().to_owned();
        let (head, rows) = self.memory.read(|m| {
            let rows: Vec<_> = m
                .session_rows(&id)
                .map(|((_, suffix), body)| (suffix.clone(), Arc::clone(body)))
                .collect();
            (m.snapshots.get(&id).cloned(), rows)
        });
        let res = (|| {
            if let Some(head) = head {
                sink.row(&[], &head)?;
            }
            sink.rows(self.rows(), &row_prefix(&id));
            for (suffix, body) in rows {
                sink.row(&suffix, &body)?;
            }
            Ok(())
        })();
        Box::pin(ready(res))
    }

    fn keeps_cells(&self) -> bool {
        true
    }

    fn put_cells<'a>(
        &'a self,
        s: &'a Session,
        b: &'a [u8],
    ) -> StoreFuture<'a, Result<(), StoreError>> {
        self.memory.update(|m| {
            m.cells.insert(s.id().to_owned(), Arc::from(b));
        });
        Box::pin(ready(Ok(())))
    }

    fn put_cells_many<'a>(
        &'a self,
        entries: &'a [(&'a Session, &'a [u8])],
    ) -> StoreFuture<'a, Result<(), StoreError>> {
        if !entries.is_empty() {
            self.memory.update(|m| {
                for (s, b) in entries {
                    m.cells.insert(s.id().to_owned(), Arc::from(*b));
                }
            });
        }
        Box::pin(ready(Ok(())))
    }

    fn cells<'a>(&'a self, s: &'a Session) -> StoreFuture<'a, Result<Option<Vec<u8>>, StoreError>> {
        Box::pin(ready(Ok(self
            .memory
            .read(|m| m.cells.get(s.id()).map(|b| b.to_vec())))))
    }

    fn cells_many<'a>(
        &'a self,
        sessions: &'a [Session],
    ) -> StoreFuture<'a, Result<Vec<Option<Vec<u8>>>, StoreError>> {
        Box::pin(ready(Ok(self.memory.read(|m| {
            sessions
                .iter()
                .map(|s| m.cells.get(s.id()).map(|b| b.to_vec()))
                .collect()
        }))))
    }

    fn claim<'a>(&'a self, s: &'a Session) -> StoreFuture<'a, Result<Head, StoreError>> {
        let head = self.memory.update(|m| {
            let tip = m.heads.get(&s.key()).copied().unwrap_or(Tip {
                head: Head::default(),
                check: None,
            });
            let head = Head {
                epoch: tip.head.epoch + 1,
                ..tip.head
            };
            m.names.insert(s.key(), s.id().to_owned());
            m.heads.insert(
                s.key(),
                Tip {
                    head,
                    check: tip.check,
                },
            );
            head
        });
        Box::pin(ready(Ok(head)))
    }

    fn tip<'a>(&'a self, s: &'a Session) -> StoreFuture<'a, Result<Option<Tip>, StoreError>> {
        self.read_tips.fetch_add(1, Ordering::Relaxed);
        Box::pin(ready(Ok(self
            .memory
            .read(|m| m.heads.get(&s.key()).copied()))))
    }

    fn append<'a>(
        &'a self,
        s: &'a Session,
        h: Head,
        g: &'a Encoded,
    ) -> StoreFuture<'a, Result<Head, GateError>> {
        Box::pin(ready(self.append_now(s, h, g, None)))
    }

    fn next_epoch(&self, current: u64) -> Option<u64> {
        current.checked_add(1)
    }

    fn claim_and_append<'a>(
        &'a self,
        s: &'a Session,
        expected: Head,
        g: &'a Encoded,
        _templates: &'a [Hash],
        uploads: &'a [(Hash, &'a [u8])],
    ) -> StoreFuture<'a, Result<Head, GateError>> {
        let res = (|| {
            let epoch = expected.epoch.checked_add(1).ok_or_else(|| {
                GateError::Backend(StoreError::Backend("session epoch overflowed".to_owned()))
            })?;
            if !uploads.is_empty() {
                self.memory.update(|m| {
                    for (digest, body) in uploads {
                        m.put_template_inner(digest, body);
                    }
                });
            }
            self.append_now(s, Head { epoch, ..expected }, g, Some(expected))
        })();
        Box::pin(ready(res))
    }

    fn live<'a>(
        &'a self,
        s: &'a Session,
        sink: &'a mut dyn LiveSink,
    ) -> StoreFuture<'a, Result<Head, StoreError>> {
        Box::pin(ready(self.live_now(s, 0, u64::MAX, false, sink)))
    }

    fn live_range<'a>(
        &'a self,
        s: &'a Session,
        a: u64,
        u: u64,
        sink: &'a mut dyn LiveSink,
    ) -> StoreFuture<'a, Result<Head, StoreError>> {
        Box::pin(ready(self.live_now(s, a, u, false, sink)))
    }

    fn gates_after<'a>(
        &'a self,
        s: &'a Session,
        a: u64,
        l: u64,
        sink: &'a mut dyn LiveSink,
    ) -> StoreFuture<'a, Result<Head, StoreError>> {
        Box::pin(ready(self.live_now(s, a, a.saturating_add(l), true, sink)))
    }

    fn session_tips(&self) -> StoreFuture<'_, Result<Option<Vec<(String, u64)>>, StoreError>> {
        Box::pin(ready(Ok(Some(self.memory.read(|m| {
            m.heads
                .iter()
                .filter_map(|(k, t)| m.names.get(k).map(|id| (id.clone(), t.head.last)))
                .collect()
        })))))
    }

    fn chunks<'a>(
        &'a self,
        s: &'a Session,
        keys: &'a [ChunkKey],
        sink: &'a mut dyn ChunkSink,
    ) -> StoreFuture<'a, Result<(), StoreError>> {
        let res = (|| {
            let m = self.memory.get();
            let missing = || StoreError::NotCommitted("a chunk row is missing".to_owned());
            let mut framed: BTreeMap<u64, GateChunks<'_>> = BTreeMap::new();
            for chunk in keys {
                let first = m.chunks.get(&(s.key(), chunk.seq, 0)).ok_or_else(missing)?;
                let (hash, body) = if first.hash == FRAME_HASH {
                    if !framed.contains_key(&chunk.seq) {
                        self.read_chunks.fetch_add(1, Ordering::Relaxed);
                        self.read_chunk_bytes
                            .fetch_add(first.body.len() as u64, Ordering::Relaxed);
                        let gate = GateChunks::framed(&first.body)
                            .map_err(|e| StoreError::Backend(e.to_string()))?;
                        framed.insert(chunk.seq, gate);
                    }
                    framed
                        .get(&chunk.seq)
                        .and_then(|g| g.get(usize::try_from(chunk.ord).ok()?))
                        .ok_or_else(missing)?
                } else {
                    let stored = m
                        .chunks
                        .get(&(s.key(), chunk.seq, chunk.ord))
                        .ok_or_else(missing)?;
                    self.read_chunks.fetch_add(1, Ordering::Relaxed);
                    self.read_chunk_bytes
                        .fetch_add(stored.body.len() as u64, Ordering::Relaxed);
                    (stored.hash, &stored.body[..])
                };
                if hash != chunk.hash {
                    return Err(StoreError::Backend(
                        "a chunk row holds another hash".to_owned(),
                    ));
                }
                sink.chunk(*chunk, body)?;
            }
            Ok(())
        })();
        Box::pin(ready(res))
    }

    fn template<'a>(&'a self, d: &'a Hash) -> StoreFuture<'a, Result<Option<Vec<u8>>, StoreError>> {
        Box::pin(ready(Ok(self
            .memory
            .read(|m| m.templates.get(d).map(|b| b.to_vec())))))
    }

    fn put_template<'a>(
        &'a self,
        d: &'a Hash,
        b: &'a [u8],
    ) -> StoreFuture<'a, Result<(), StoreError>> {
        self.memory.update(|m| m.put_template_inner(d, b));
        Box::pin(ready(Ok(())))
    }
}

fn row_prefix(id: &str) -> Vec<u8> {
    [id.as_bytes(), &[0xff]].concat()
}

struct MemoryRows(Arc<Atom<Memory>>);

impl nanocode_sync::RowSource for MemoryRows {
    fn read(&self, key: &[u8], out: &mut [u8]) -> bool {
        let Some(split) = key.iter().position(|&b| b == 0xff) else {
            return false;
        };
        let Ok(id) = std::str::from_utf8(&key[..split]) else {
            return false;
        };
        let suffix = key[split + 1..].to_vec();
        self.0.read(|m| {
            m.snapshot_rows
                .get(&(id.to_owned(), suffix))
                .is_some_and(|body| {
                    body.len() == out.len() && {
                        out.copy_from_slice(body);
                        true
                    }
                })
        })
    }
}
