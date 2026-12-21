use std::{
    collections::BTreeMap,
    sync::{
        Arc, OnceLock,
        atomic::{AtomicU64, Ordering},
    },
    time::Duration,
};

use nanocode_sync::{Atom, Slot};

use nanocode_platform::Instant;

struct Buffer {
    at: Instant,
    bytes: Slot<Vec<u8>>,
}

static BUFFERS: OnceLock<Atom<BTreeMap<u64, Arc<Buffer>>>> = OnceLock::new();
const UNCLAIMED: Duration = Duration::from_secs(600);
static NEXT: AtomicU64 = AtomicU64::new(1);

fn buffers() -> &'static Atom<BTreeMap<u64, Arc<Buffer>>> {
    BUFFERS.get_or_init(Atom::default)
}

pub fn put(bytes: Vec<u8>) -> u64 {
    let id = NEXT.fetch_add(1, Ordering::Relaxed);
    let buffer = Arc::new(Buffer {
        at: nanocode_platform::now(),
        bytes: Slot::new(Some(bytes)),
    });
    buffers().update(|buffers| {
        buffers.retain(|_, buffer| nanocode_platform::elapsed(buffer.at) < UNCLAIMED);
        buffers.insert(id, Arc::clone(&buffer));
    });
    id
}

pub fn take(id: u64) -> Option<Vec<u8>> {
    buffers()
        .update(|buffers| buffers.remove(&id))?
        .bytes
        .take()
}

#[cfg(any(not(target_family = "wasm"), feature = "local-cells-builtins"))]
#[derive(Default)]
pub(crate) struct Transfers {
    allowed: std::collections::BTreeSet<u64>,
    upload: Vec<u8>,
    download: Option<std::vec::IntoIter<u8>>,
    remaining: usize,
}

#[cfg(any(not(target_family = "wasm"), feature = "local-cells-builtins"))]
impl Transfers {
    pub(crate) fn new(ids: Vec<u64>) -> Self {
        Self {
            allowed: ids.into_iter().collect(),
            remaining: super::cell_memory(),
            ..Self::default()
        }
    }

    pub(crate) fn request(&mut self, input: &str) -> Option<String> {
        let (op, data) = input.split_once(':')?;
        let codec = nanocode_sys::base64::STANDARD;
        match op {
            "begin" => {
                self.upload.clear();
                Some(String::new())
            }
            "chunk" | "put" => {
                let bytes = codec.decode(data).ok()?;
                if bytes.len() > self.remaining.checked_sub(self.upload.len())? {
                    return None;
                }
                self.upload.extend_from_slice(&bytes);
                if op == "chunk" {
                    return Some(String::new());
                }
                self.remaining = self
                    .remaining
                    .checked_sub(self.upload.len() + size_of::<Buffer>())?;
                let id = put(std::mem::take(&mut self.upload));
                self.allowed.insert(id);
                Some(id.to_string())
            }
            "take" | "discard" => {
                let id = data.parse().ok()?;
                let bytes = self.allowed.remove(&id).then(|| take(id)).flatten();
                if op == "discard" || bytes.is_none() {
                    return Some(String::new());
                }
                let bytes = bytes?;
                let len = bytes.len();
                self.download = Some(bytes.into_iter());
                Some(len.to_string())
            }
            "read" => {
                let n = data.parse::<usize>().ok()?;
                let bytes = self.download.as_mut()?;
                let part = bytes.as_slice().get(..n)?;
                let reply = codec.encode(part);
                if n == bytes.len() {
                    self.download = None;
                } else {
                    bytes.nth(n.checked_sub(1)?);
                }
                Some(reply)
            }
            _ => None,
        }
    }
}
