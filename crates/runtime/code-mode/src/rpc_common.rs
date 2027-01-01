use nanocode_platform::Instant;
use nanocode_sync::{Atom, Map, oneshot};
use serde::{Serialize, de::DeserializeOwned};
use std::sync::{
    Arc,
    atomic::{AtomicU64, Ordering},
};
pub struct KeepaliveState {
    origin: Instant,
    last_seen_us: AtomicU64,
    probe_sent_us: AtomicU64,
}
impl KeepaliveState {
    #[must_use]
    pub fn new() -> Self {
        Self {
            origin: nanocode_platform::now(),
            last_seen_us: AtomicU64::new(0),
            probe_sent_us: AtomicU64::new(0),
        }
    }
    #[must_use]
    pub fn elapsed_us(&self) -> u64 {
        u64::try_from(self.origin.elapsed().as_micros()).unwrap_or(u64::MAX)
    }
    pub fn mark_seen(&self) {
        self.last_seen_us
            .store(self.elapsed_us(), Ordering::Relaxed);
    }
    pub fn mark_probe_sent(&self, at_us: u64) {
        if self.probe_sent_us.load(Ordering::Relaxed) <= self.last_seen_us.load(Ordering::Relaxed) {
            self.probe_sent_us.store(at_us, Ordering::Relaxed);
        }
    }
    #[must_use]
    pub fn is_probe_overdue(&self, timeout_us: u64) -> bool {
        let probe = self.probe_sent_us.load(Ordering::Relaxed);
        let last = self.last_seen_us.load(Ordering::Relaxed);
        probe > last && self.elapsed_us().saturating_sub(probe) >= timeout_us
    }
    #[must_use]
    pub fn is_idle(&self, timeout_us: u64) -> bool {
        let last = self.last_seen_us.load(Ordering::Relaxed);
        self.elapsed_us().saturating_sub(last) >= timeout_us
    }
}
impl Default for KeepaliveState {
    fn default() -> Self {
        Self::new()
    }
}
type Pending<T, E> = Map<u64, Arc<oneshot::Sender<Result<T, E>>>>;
pub struct RequestMux<T, E> {
    next_id: AtomicU64,
    pending: Atom<Pending<T, E>>,
}
impl<T, E> RequestMux<T, E> {
    #[must_use]
    pub fn new() -> Self {
        Self {
            next_id: AtomicU64::new(1),
            pending: Atom::default(),
        }
    }
    pub fn register(&self) -> (u64, oneshot::Receiver<Result<T, E>>) {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let (tx, rx) = oneshot::channel();
        let mut slot = Some(Arc::new(tx));
        self.pending.update(|p| {
            if let Some(tx) = slot.take() {
                p.insert(id, tx);
            }
        });
        (id, rx)
    }
    pub fn register_id(&self, id: u64) -> Result<oneshot::Receiver<Result<T, E>>, ()> {
        let (tx, rx) = oneshot::channel();
        let mut slot = Some(Arc::new(tx));
        self.pending.modify(|p| {
            if p.contains_key(&id) {
                Err(())
            } else if let Some(tx) = slot.take() {
                p.insert(id, tx);
                Ok(())
            } else {
                Err(())
            }
        })?;
        Ok(rx)
    }
    pub fn resolve(&self, id: u64, result: Result<T, E>) -> bool {
        let sender = self.pending.update(|p| p.remove(&id));
        if let Some(tx) = sender.and_then(Arc::into_inner) {
            let _ = tx.send(result);
            true
        } else {
            false
        }
    }
    pub fn remove(&self, id: u64) -> Option<oneshot::Sender<Result<T, E>>> {
        self.pending
            .update(|p| p.remove(&id))
            .and_then(Arc::into_inner)
    }
    pub fn fail_all(&self, make_err: impl Fn() -> E) {
        let old = self.pending.set(Map::new());
        for (_, tx) in Arc::try_unwrap(old).unwrap_or_else(|a| (*a).clone()) {
            if let Some(tx) = Arc::into_inner(tx) {
                let _ = tx.send(Err(make_err()));
            }
        }
    }
    #[must_use]
    pub fn len(&self) -> usize {
        self.pending.read(|p| p.len())
    }
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.pending.read(|p| p.is_empty())
    }
}
impl<T, E> Default for RequestMux<T, E> {
    fn default() -> Self {
        Self::new()
    }
}
pub fn bounded_encode_json<T: Serialize>(value: &T, max_bytes: usize) -> Result<String, String> {
    let encoded = serde_json::to_string(value).map_err(|e| e.to_string())?;
    if encoded.len() > max_bytes {
        return Err(format!(
            "encoded JSON exceeds limit: {} > {max_bytes}",
            encoded.len()
        ));
    }
    Ok(encoded)
}
pub fn bounded_decode_json<T: DeserializeOwned>(raw: &str, max_bytes: usize) -> Result<T, String> {
    if raw.len() > max_bytes {
        return Err(format!(
            "input JSON exceeds limit: {} > {max_bytes}",
            raw.len()
        ));
    }
    serde_json::from_str(raw).map_err(|e| e.to_string())
}
