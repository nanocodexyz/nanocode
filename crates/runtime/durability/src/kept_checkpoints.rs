use std::{
    collections::HashSet,
    io,
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
};

use nanocode_sync::{Atom, Map};
use serde_json::Value;

use crate::{Checkpoint, EncodedPayload, Hydrated, Previous};

#[derive(Clone)]
pub(crate) struct KeptCheckpoint {
    pub(crate) key: String,
    pub(crate) checkpoint: Checkpoint,
    pub(crate) payload: EncodedPayload,
    pub(crate) records: HashSet<String>,
    pub(crate) hydrated: Option<Hydrated>,
}

impl KeptCheckpoint {
    fn held_bytes(&self) -> usize {
        self.key.len()
            + json_bytes(self.checkpoint.head())
            + self.payload.json().map_or(0, str::len)
            + self.records.iter().map(String::len).sum::<usize>()
    }

    pub(crate) fn into_previous(self) -> Previous {
        Previous {
            checkpoint: self.checkpoint,
            hydrated: self.hydrated,
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ChildPreload {
    pub kept: bool,
    pub unchanged: bool,
    pub whole: bool,
    pub reused: usize,
    pub decoded: usize,
    pub bytes: usize,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ChildReuse {
    pub exact: usize,
    pub advanced: usize,
    pub reused: usize,
    pub decoded: usize,
}

pub(crate) struct KeptCheckpoints {
    kept: Atom<Option<Map<Arc<str>, Arc<KeptCheckpoint>>>>,
    exact: AtomicUsize,
    advanced: AtomicUsize,
    reused: AtomicUsize,
    decoded: AtomicUsize,
}

impl KeptCheckpoints {
    pub(crate) fn new() -> Self {
        Self {
            kept: Atom::new(Some(Map::new())),
            exact: AtomicUsize::new(0),
            advanced: AtomicUsize::new(0),
            reused: AtomicUsize::new(0),
            decoded: AtomicUsize::new(0),
        }
    }

    pub(crate) fn forget(&self) {
        self.kept.set(None);
    }

    pub(crate) fn len(&self) -> usize {
        self.kept.read(|k| k.as_ref().map_or(0, Map::len))
    }

    pub(crate) fn held_bytes(&self) -> usize {
        self.kept.read(|k| {
            k.as_ref().map_or(0, |m| {
                m.iter().map(|(id, c)| id.len() + c.held_bytes()).sum()
            })
        })
    }

    pub(crate) fn key(&self, id: &str) -> Option<String> {
        self.kept
            .read(|k| k.as_ref()?.get(id).map(|c| c.key.clone()))
    }

    pub(crate) fn take(&self, id: &str) -> Option<KeptCheckpoint> {
        self.kept
            .update(|k| k.as_mut()?.remove(id))
            .map(Arc::unwrap_or_clone)
    }

    pub(crate) fn keep(&self, id: &str, checkpoint: KeptCheckpoint) -> bool {
        let checkpoint = Arc::new(checkpoint);
        self.kept.update(|k| {
            k.as_mut().is_some_and(|m| {
                m.insert(Arc::from(id), Arc::clone(&checkpoint));
                true
            })
        })
    }

    pub(crate) fn note_exact(&self) {
        self.exact.fetch_add(1, Ordering::Relaxed);
    }

    pub(crate) fn note_advanced(&self, reused: usize, decoded: usize) {
        self.advanced.fetch_add(1, Ordering::Relaxed);
        self.reused.fetch_add(reused, Ordering::Relaxed);
        self.decoded.fetch_add(decoded, Ordering::Relaxed);
    }

    pub(crate) fn reuse(&self) -> ChildReuse {
        ChildReuse {
            exact: self.exact.load(Ordering::Relaxed),
            advanced: self.advanced.load(Ordering::Relaxed),
            reused: self.reused.load(Ordering::Relaxed),
            decoded: self.decoded.load(Ordering::Relaxed),
        }
    }
}

pub(crate) fn checkpoint_bytes(checkpoint: &Checkpoint) -> usize {
    checkpoint.value().map_or(0, |v| value_bytes(&v))
}

pub(crate) fn value_bytes(value: &Value) -> usize {
    match value {
        Value::Null | Value::Bool(_) | Value::Number(_) => 8,
        Value::String(s) => s.len(),
        Value::Array(items) => items.iter().map(value_bytes).sum(),
        Value::Object(fields) => fields.iter().map(|(k, v)| k.len() + value_bytes(v)).sum(),
    }
}

struct Counted(usize);

impl io::Write for Counted {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.0 += bytes.len();
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

pub(crate) fn json_bytes(value: &Value) -> usize {
    let mut counted = Counted(0);
    serde_json::to_writer(&mut counted, value).expect("a JSON value serializes");
    counted.0
}
