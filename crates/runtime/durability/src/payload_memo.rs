use std::{collections::HashSet, sync::Arc};

use nanocode_sync::{Atom, Budget, Evict, Map, Reservation};

use crate::{EncodedPayload, Error, Result, shared_store::SharedStore};

#[derive(Clone)]
struct Held {
    payload: EncodedPayload,
    reserved: Option<Arc<Reservation>>,
}

fn held(budget: &Budget, payload: &EncodedPayload) -> Option<Held> {
    let reserved = if budget.is_bounded() {
        let bytes = payload.json().map_or(0, str::len) as u64;
        let r = budget.try_reserve(bytes)?;
        assert!(
            r.bytes() == bytes,
            "a kept payload reserves exactly its bytes"
        );
        Some(Arc::new(r))
    } else {
        None
    };
    Some(Held {
        payload: payload.clone(),
        reserved,
    })
}

pub(crate) struct PayloadMemo(Atom<Option<Map<Arc<str>, Held>>>);

impl Evict for PayloadMemo {
    fn evict(&self) {
        self.0.update(|k| {
            if let Some(m) = k {
                m.retain(|_, h| h.reserved.is_none());
            }
        });
    }
}

impl PayloadMemo {
    pub(crate) fn new() -> Self {
        Self(Atom::new(Some(Map::new())))
    }

    pub(crate) fn forget(&self) {
        self.0.set(None);
    }

    pub(crate) fn release<'a>(&self, keys: impl IntoIterator<Item = &'a str>) {
        let keys: Vec<_> = keys.into_iter().collect();
        if !keys.is_empty() {
            self.0.update(|k| {
                if let Some(m) = k {
                    for key in &keys {
                        m.remove(*key);
                    }
                }
            });
        }
    }

    pub(crate) fn len(&self) -> usize {
        self.0.read(|k| k.as_ref().map_or(0, Map::len))
    }

    pub(crate) fn held_bytes(&self) -> usize {
        self.0.read(|k| {
            k.as_ref().map_or(0, |m| {
                m.iter()
                    .map(|(k, h)| k.len() + h.payload.json().map_or(0, str::len))
                    .sum()
            })
        })
    }

    fn keep(&self, budget: &Budget, requested: &[EncodedPayload], loaded: &[EncodedPayload]) {
        let req: HashSet<&str> = requested.iter().map(EncodedPayload::key).collect();
        let pressed = budget.is_pressed();
        let kept: Vec<_> = if pressed {
            Vec::new()
        } else {
            loaded.iter().filter_map(|p| held(budget, p)).collect()
        };
        assert!(
            kept.len() <= loaded.len(),
            "a memo keeps at most the payloads it loaded"
        );
        self.0.update(|k| {
            if let Some(m) = k {
                m.retain(|key, h| {
                    !pressed && (req.contains(&**key) || h.payload.content_held_beyond(1))
                });
                for entry in &kept {
                    m.insert(Arc::from(entry.payload.key()), entry.clone());
                }
            }
        });
    }

    async fn fetch(
        &self,
        payloads: &[EncodedPayload],
        store: &SharedStore,
        id: &str,
        keep: bool,
    ) -> Result<Vec<EncodedPayload>> {
        let mut slots: Vec<Option<EncodedPayload>> = if keep {
            self.0.read(|k| {
                payloads
                    .iter()
                    .map(|p| k.as_ref()?.get(p.key()).map(|h| h.payload.clone()))
                    .collect()
            })
        } else {
            self.0.update(|k| {
                payloads
                    .iter()
                    .map(|p| k.as_mut()?.remove(p.key()).map(|h| h.payload))
                    .collect()
            })
        };
        let missing: Vec<_> = payloads
            .iter()
            .zip(&slots)
            .filter_map(|(p, kept)| kept.is_none().then(|| p.clone()))
            .collect();
        let loaded = if missing.is_empty() {
            Vec::new()
        } else {
            EncodedPayload::load_many(&missing, &mut store.clone(), id).await?
        };
        if keep {
            self.keep(&store.memory_budget, payloads, &loaded);
        }
        let mut loaded = loaded.into_iter();
        for slot in slots.iter_mut().filter(|s| s.is_none()) {
            *slot = loaded.next();
        }
        slots
            .into_iter()
            .map(|s| s.ok_or_else(|| Error::InvalidState("payload load lost a payload".into())))
            .collect()
    }

    pub(crate) async fn take_many(
        &self,
        payloads: &[EncodedPayload],
        store: &SharedStore,
        state_id: &str,
    ) -> Result<Vec<EncodedPayload>> {
        self.fetch(payloads, store, state_id, false).await
    }

    pub(crate) async fn load_many(
        &self,
        payloads: &[EncodedPayload],
        store: &SharedStore,
        state_id: &str,
    ) -> Result<Vec<EncodedPayload>> {
        self.fetch(payloads, store, state_id, true).await
    }
}
