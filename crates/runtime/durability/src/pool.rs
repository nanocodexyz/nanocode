use std::{borrow::Cow, collections::BTreeSet, pin::pin, sync::Arc};

use nanocode_durability_core::{
    OwnedState, OwnerId, Settle, StateCommit, StateStore, StoreError, StoreRecord, StoredState,
    SummaryUpdate,
};
use nanocode_sync::{Atom, AtomMap, OnceCell, future, mpsc, oneshot};
use serde::{Deserialize, Serialize};

use crate::SharedStore;

pub(crate) const POOL: &str = ":pool";

type Keys = Arc<BTreeSet<String>>;
type CachedKeys = Atom<Option<Keys>>;
type WriterState = Option<(OwnedState, BTreeSet<String>)>;

fn writer_stopped() -> StoreError {
    StoreError::Backend("the record pool's writer stopped".to_owned())
}

#[derive(Default)]
pub(crate) struct Pools {
    roots: AtomMap<String, Arc<str>>,
    pools: AtomMap<Arc<str>, Arc<Pool>>,
}

pub(crate) struct Pool {
    state: String,
    held: Atom<nanocode_sync::Map<String, Arc<str>>>,
    listed: Arc<CachedKeys>,
    writer: OnceCell<mpsc::UnboundedSender<Ensure>>,
}

struct Ensure {
    store: SharedStore,
    fresh: Vec<StoreRecord>,
    reply: oneshot::Sender<Result<Vec<StoreRecord>, StoreError>>,
}

#[derive(Deserialize)]
struct Head {
    pool: BTreeSet<String>,
}

#[derive(Serialize)]
struct HeadRef<'a> {
    pool: &'a BTreeSet<String>,
}

#[derive(Deserialize)]
struct Described<'a> {
    #[serde(borrow, default)]
    nanocode_session: Option<Session<'a>>,
}

#[derive(Deserialize)]
struct Session<'a> {
    #[serde(borrow, default)]
    lineage: Option<Lineage<'a>>,
}

#[derive(Deserialize)]
struct Lineage<'a> {
    #[serde(borrow)]
    root_session_id: Cow<'a, str>,
    #[serde(borrow)]
    origin: Cow<'a, str>,
}

pub fn pool_state(root: &str) -> String {
    format!("{root}{POOL}")
}

fn listed(payload: Option<&str>) -> Result<BTreeSet<String>, StoreError> {
    match payload {
        None => Ok(BTreeSet::new()),
        Some(payload) => serde_json::from_str::<Head>(payload)
            .map(|h| h.pool)
            .map_err(|e| StoreError::Backend(format!("invalid record pool: {e}"))),
    }
}

impl Pools {
    pub(crate) fn adopt(&self, state_id: &str, root: &str) {
        if state_id != root && !self.roots.contains_key(state_id) {
            self.roots.insert(state_id.to_owned(), Arc::from(root));
        }
    }

    pub(crate) fn observe(&self, state_id: &str, payload: Option<&str>) {
        if let Some(payload) = payload
            && !state_id.contains(':')
            && !self.roots.contains_key(state_id)
            && let Ok(Described {
                nanocode_session: Some(Session { lineage: Some(l) }),
            }) = serde_json::from_str::<Described<'_>>(payload)
            && l.origin == "subagent"
        {
            self.adopt(state_id, &l.root_session_id);
        }
    }

    pub(crate) fn of(&self, state_id: &str) -> Option<Arc<Pool>> {
        if state_id.ends_with(POOL) {
            return None;
        }
        let session = state_id.split_once(':').map_or(state_id, |(s, _)| s);
        let root = self
            .roots
            .get(session)
            .unwrap_or_else(|| Arc::from(session));
        Some(self.pools.get(&root).unwrap_or_else(|| {
            self.pools.update(|pools| {
                Arc::clone(pools.entry(Arc::clone(&root)).or_insert_with(|| {
                    Arc::new(Pool {
                        state: pool_state(&root),
                        held: Atom::default(),
                        listed: Arc::default(),
                        writer: OnceCell::new(),
                    })
                }))
            })
        }))
    }
}

impl Pool {
    pub(crate) fn held(&self, keys: &[String]) -> Vec<Option<Arc<str>>> {
        self.held
            .read(|h| keys.iter().map(|k| h.get(k).cloned()).collect())
    }

    fn hold(&self, records: impl IntoIterator<Item = (String, Arc<str>)>) {
        let records: Vec<_> = records.into_iter().collect();
        if !records.is_empty() {
            self.held.update(|h| {
                for (k, v) in &records {
                    h.insert(k.clone(), Arc::clone(v));
                }
            });
        }
    }

    async fn listing(&self, store: &SharedStore, wanted: &[&String]) -> Result<Keys, StoreError> {
        if let Some(listed) = Option::clone(&self.listed.get())
            && wanted.iter().all(|k| listed.contains(*k))
        {
            return Ok(listed);
        }
        let stored = store.clone().peek(&self.state).await?;
        let keys = Arc::new(listed(stored.payload.as_deref())?);
        self.listed.set(Some(Arc::clone(&keys)));
        Ok(keys)
    }

    pub(crate) async fn fill(
        &self,
        store: &SharedStore,
        keys: &[String],
        values: &mut [Option<Arc<str>>],
    ) -> Result<(), StoreError> {
        let missing: Vec<&String> = keys
            .iter()
            .zip(values.iter())
            .filter_map(|(k, v)| v.is_none().then_some(k))
            .collect();
        if missing.is_empty() {
            return Ok(());
        }
        let listed = self.listing(store, &missing).await?;
        let pooled: Vec<String> = missing
            .into_iter()
            .filter(|k| listed.contains(*k))
            .cloned()
            .collect();
        if pooled.is_empty() {
            return Ok(());
        }
        let read = store
            .clone()
            .read_shared_records(&self.state, &pooled)
            .await?;
        let found: Vec<_> = pooled
            .into_iter()
            .zip(read)
            .filter_map(|(k, v)| Some((k, v?)))
            .collect();
        for (k, slot) in keys
            .iter()
            .zip(values.iter_mut())
            .filter(|(_, v)| v.is_none())
        {
            if let Some((_, val)) = found.iter().find(|(p, _)| p == k) {
                *slot = Some(Arc::clone(val));
            }
        }
        self.hold(found);
        Ok(())
    }

    pub(crate) async fn ensure(
        &self,
        store: &SharedStore,
        records: Vec<StoreRecord>,
    ) -> Result<(), StoreError> {
        let fresh: Vec<_> = self.held.read(|h| {
            records
                .into_iter()
                .filter(|r| !h.contains_key(&r.key))
                .collect()
        });
        if fresh.is_empty() {
            return Ok(());
        }
        let writer = self
            .writer
            .get_or_try_init(|| async {
                let (jobs, rx) = mpsc::unbounded_channel();
                crate::shared_store::spawn_driver(write(
                    self.state.clone(),
                    Arc::clone(&self.listed),
                    rx,
                ))
                .map_err(|e| StoreError::Backend(e.to_string()))?;
                Ok::<_, StoreError>(jobs)
            })
            .await?;
        let (reply, written) = oneshot::channel();
        writer
            .send(Ensure {
                store: store.clone(),
                fresh,
                reply,
            })
            .map_err(|_| writer_stopped())?;
        let fresh = written.await.map_err(|_| writer_stopped())??;
        self.hold(fresh.into_iter().map(|r| (r.key, r.value.into_arc())));
        Ok(())
    }
}

async fn write(state: String, cached: Arc<CachedKeys>, mut jobs: mpsc::UnboundedReceiver<Ensure>) {
    let mut writer: WriterState = None;
    while let Some(Ensure {
        mut store,
        fresh,
        mut reply,
    }) = jobs.recv().await
    {
        if reply.is_closed() {
            continue;
        }
        let written = match future::select(
            pin!(commit(&state, &cached, &mut writer, &mut store, &fresh)),
            pin!(reply.closed()),
        )
        .await
        {
            future::Either::Left((written, _)) => Some(written),
            future::Either::Right(_) => None,
        };
        if let Some(written) = written {
            drop(reply.send(written.map(|()| fresh)));
        }
    }
}

async fn commit(
    state: &str,
    cached: &CachedKeys,
    writer: &mut WriterState,
    store: &mut SharedStore,
    fresh: &[StoreRecord],
) -> Result<(), StoreError> {
    let mut fenced = false;
    loop {
        let (owned, keys) = match writer {
            Some(existing) => existing,
            None => {
                let owned = store.acquire(state, OwnerId::new()).await?;
                let keys = listed(owned.state.payload.as_deref())?;
                writer.insert((owned, keys))
            }
        };
        let added: Vec<_> = fresh
            .iter()
            .filter(|r| !keys.contains(&r.key))
            .cloned()
            .collect();
        if added.is_empty() {
            break;
        }
        let mut all = keys.clone();
        all.extend(added.iter().map(|r| r.key.clone()));
        let payload = serde_json::to_string(&HeadRef { pool: &all })
            .map_err(|e| StoreError::Backend(e.to_string()))?;
        let req = StateCommit {
            payload: &payload,
            records: &added,
            events: &[],
            summary: &SummaryUpdate::Unchanged,
            settle: Settle::Ordered,
        };
        match store
            .commit(state, &owned.owner, owned.state.revision, req)
            .await
        {
            Ok(committed) => {
                owned.state = StoredState {
                    revision: committed.revision,
                    payload: Some(payload),
                };
                *keys = all;
                break;
            }
            Err(StoreError::Fenced | StoreError::Conflict { .. }) if !fenced => {
                fenced = true;
                *writer = None;
            }
            Err(error) => return Err(error),
        }
    }
    if let Some((_, keys)) = writer {
        cached.set(Some(Arc::new(keys.clone())));
    }
    Ok(())
}
