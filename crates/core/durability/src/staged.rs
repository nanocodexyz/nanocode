use std::{
    collections::{BTreeMap, HashSet},
    sync::Arc,
};

use nanocode_sync::{Atom, OrdMap, OrdSet, Vector};

use crate::{
    EncodedPayload, OwnedState, OwnerId, OwnerToken, StateCommit, StateStore, StoreError,
    StoreFuture, StoreRecord, StoredState, SummaryUpdate,
};

#[derive(Clone, Debug)]
struct Staged {
    base_fence: u64,
    base_revision: u64,
    owner: OwnerToken,
    revision: u64,
    payload: Option<Arc<str>>,
    payloads: Vector<Arc<str>>,
    replaced: u64,
    records: OrdMap<String, Arc<str>>,
    stored: OrdSet<String>,
    reached: Option<(u64, Arc<HashSet<String>>)>,
}

impl Staged {
    fn check(&self) {
        assert!(self.revision >= self.base_revision);
        assert_eq!(
            u64::try_from(self.payloads.len())
                .ok()
                .and_then(|k| k.checked_add(self.replaced)),
            Some(self.revision - self.base_revision),
        );
        assert!(self.owner.fence() >= self.base_fence);
        assert_eq!(
            self.payloads.last().map(Arc::as_ptr),
            self.payload
                .as_ref()
                .filter(|_| !self.payloads.is_empty())
                .map(Arc::as_ptr),
        );
    }

    fn unstored(&self, reached: Option<&HashSet<String>>) -> Vec<StoreRecord> {
        self.records
            .iter()
            .filter(|(k, _)| !self.stored.contains(*k) && reached.is_none_or(|r| r.contains(*k)))
            .map(|(k, v)| StoreRecord {
                key: k.clone(),
                value: Arc::clone(v).into(),
            })
            .collect()
    }
}

type States = BTreeMap<String, Arc<Staged>>;

fn check_base(fence: u64, rev: u64, want_fence: u64, want_rev: u64) -> Result<(), StoreError> {
    if fence != want_fence {
        return Err(StoreError::Fenced);
    }
    if rev != want_rev {
        return Err(StoreError::Conflict {
            expected: want_rev,
            actual: rev,
        });
    }
    Ok(())
}

#[derive(Clone, Debug, Default)]
pub struct StagedWrites(Arc<Atom<States>>);

impl StagedWrites {
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.0
            .read(|states| states.values().all(|s| s.revision == s.base_revision))
    }

    pub fn discard(&self) {
        self.0.set(BTreeMap::new());
    }

    pub fn written(&self, mut each: impl FnMut(&str, Vec<(String, Arc<str>)>)) {
        for (id, s) in self
            .0
            .get()
            .iter()
            .filter(|(_, s)| s.revision != s.base_revision)
        {
            let reached = s.reached.as_ref().filter(|(rev, _)| *rev == s.revision);
            let recs = s
                .records
                .iter()
                .filter(|(k, _)| {
                    s.stored.contains(*k) || reached.is_some_and(|(_, r)| r.contains(*k))
                })
                .map(|(k, v)| (k.clone(), Arc::clone(v)))
                .collect();
            each(id, recs);
        }
    }

    pub fn retain(&self, mut keep: impl FnMut(&str) -> bool) {
        self.0.update(|states| states.retain(|id, _| keep(id)));
    }

    pub async fn stage_records<T: StateStore + ?Sized>(
        &self,
        store: &mut T,
    ) -> Result<(), StoreError> {
        for (id, s) in self
            .0
            .get()
            .iter()
            .filter(|(_, s)| s.revision != s.base_revision)
        {
            let reached = self.reached(id, s, store).await?;
            let records = s.unstored(reached.as_deref());
            if !records.is_empty() && !store.put_records(id, &records).await? {
                return Ok(());
            }
            self.0.update(|states| {
                if let Some(s) = states.get_mut(id) {
                    Arc::make_mut(s)
                        .stored
                        .extend(records.iter().map(|r| r.key.clone()));
                }
            });
        }
        Ok(())
    }

    pub async fn commit_to<T: StateStore + ?Sized>(&self, store: &mut T) -> Result<(), StoreError> {
        let states = self.0.get();
        let mut committed = Vec::new();
        for (id, s) in states.iter().filter(|(_, s)| s.revision != s.base_revision) {
            let mut landed = false;
            if let Err(err) = self.commit_state(id, s, store, &mut landed).await {
                if landed {
                    committed.push(id.as_str());
                }
                return Err(if committed.is_empty() {
                    err
                } else {
                    StoreError::Backend(format!(
                        "staged writes committed state {} and then failed: {err}",
                        committed.join(", ")
                    ))
                });
            }
            committed.push(id.as_str());
        }
        Ok(())
    }

    async fn commit_state<T: StateStore + ?Sized>(
        &self,
        id: &str,
        s: &Staged,
        store: &mut T,
        landed: &mut bool,
    ) -> Result<(), StoreError> {
        let fence = store.owner(id).await?.map_or(0, |o| o.fence());
        let rev = store.peek(id).await?.revision;
        check_base(fence, rev, s.base_fence, s.base_revision)?;
        let acq = store.acquire(id, s.owner.owner_id().clone()).await?;
        let Some(next_fence) = s.base_fence.checked_add(1) else {
            return Err(StoreError::Fenced);
        };
        check_base(
            acq.owner.fence(),
            acq.state.revision,
            next_fence,
            s.base_revision,
        )?;
        let reached = self.reached(id, s, store).await?;
        if let Some(payload) = s.payloads.last()
            && store
                .replace_to(
                    id,
                    &acq.owner,
                    s.base_revision,
                    s.revision,
                    payload,
                    &s.unstored(reached.as_deref()),
                )
                .await?
                .is_some()
        {
            *landed = true;
            return Ok(());
        }
        if s.replaced > 0 {
            return Err(StoreError::NotCommitted(format!(
                "state {id} staged only its head revision, which this store cannot replace to"
            )));
        }
        let mut records = s.unstored(None);
        let mut revision = s.base_revision;
        for payload in &s.payloads {
            let expected = revision;
            revision = store
                .commit(
                    id,
                    &acq.owner,
                    revision,
                    StateCommit {
                        payload,
                        records: &records,
                        events: &[],
                        summary: &SummaryUpdate::Unchanged,
                        settle: crate::Settle::Durable,
                    },
                )
                .await?
                .revision;
            *landed = true;
            if Some(revision) != expected.checked_add(1) {
                return Err(StoreError::Backend(format!(
                    "the store committed revision {revision} of state {id} over revision {expected}"
                )));
            }
            records.clear();
        }
        Ok(())
    }

    async fn reached<T: StateStore + ?Sized>(
        &self,
        id: &str,
        s: &Staged,
        store: &mut T,
    ) -> Result<Option<Arc<HashSet<String>>>, StoreError> {
        let reached = if let Some((rev, r)) = &s.reached
            && *rev == s.revision
        {
            Some(Arc::clone(r))
        } else if let Some(head) = &s.payload
            && s.records.keys().all(|k| EncodedPayload::is_layout_key(k))
        {
            match EncodedPayload::reachable(head, &s.records, store, id).await {
                Ok(r) => Some(Arc::new(r)),
                Err(crate::Error::Store(e)) => return Err(e),
                Err(e) => {
                    return Err(StoreError::NotCommitted(format!(
                        "records staged for state {id}: {e}"
                    )));
                }
            }
        } else {
            None
        };
        self.0.update(|states| {
            if let Some(entry) = states.get_mut(id) {
                Arc::make_mut(entry).reached = reached.clone().map(|r| (s.revision, r));
            }
        });
        Ok(reached)
    }

    fn get(&self, id: &str) -> Option<Arc<Staged>> {
        self.0.read(|states| states.get(id).cloned())
    }
}

pub struct StagedStore<S> {
    base: S,
    writes: StagedWrites,
    head_only: bool,
}

impl<S: StateStore> StagedStore<S> {
    pub fn new(base: S) -> Self {
        let head_only = base.replaces_to();
        Self {
            base,
            writes: StagedWrites::default(),
            head_only,
        }
    }

    #[must_use]
    pub fn writes(&self) -> StagedWrites {
        self.writes.clone()
    }

    async fn read_merged(
        &mut self,
        id: &str,
        keys: &[String],
        shared: bool,
    ) -> Result<Vec<Option<Arc<str>>>, StoreError> {
        let staged = self.writes.get(id);
        let missing: Vec<_> = keys
            .iter()
            .filter(|k| !staged.as_ref().is_some_and(|s| s.records.contains_key(*k)))
            .cloned()
            .collect();
        let read = if missing.is_empty() {
            Vec::new()
        } else if shared {
            self.base.read_shared_records(id, &missing).await?
        } else {
            self.base
                .read_records(id, &missing)
                .await?
                .into_iter()
                .map(|r| r.map(Arc::from))
                .collect()
        };
        if read.len() != missing.len() {
            return Err(StoreError::Backend(format!(
                "store answered {} of {} record reads",
                read.len(),
                missing.len()
            )));
        }
        let mut read = read.into_iter();
        Ok(keys
            .iter()
            .map(
                |k| match staged.as_ref().and_then(|s| s.records.get(k.as_str())) {
                    Some(v) => (!v.is_empty()).then(|| Arc::clone(v)),
                    None => read.next().flatten(),
                },
            )
            .collect())
    }

    async fn acquire_staged(
        &mut self,
        id: &str,
        owner_id: OwnerId,
    ) -> Result<OwnedState, StoreError> {
        let staged = match self.writes.get(id) {
            Some(s) => Staged::clone(&s),
            None => {
                let fence = self.base.owner(id).await?.map_or(0, |o| o.fence());
                let state = self.base.peek(id).await?;
                Staged {
                    base_fence: fence,
                    base_revision: state.revision,
                    owner: OwnerToken::new(owner_id.clone(), fence),
                    revision: state.revision,
                    payload: state.payload.map(Arc::from),
                    payloads: Vector::new(),
                    replaced: 0,
                    records: OrdMap::new(),
                    stored: OrdSet::new(),
                    reached: None,
                }
            }
        };
        let fence =
            staged.owner.fence().checked_add(1).ok_or_else(|| {
                StoreError::NotCommitted("staged owner fence overflow".to_owned())
            })?;
        let owner = OwnerToken::new(owner_id, fence);
        let (revision, payload) = self.writes.0.update(|states| {
            let entry = Arc::make_mut(
                states
                    .entry(id.to_owned())
                    .or_insert_with(|| Arc::new(staged.clone())),
            );
            assert!(entry.owner.fence() < fence);
            entry.owner = owner.clone();
            entry.check();
            (entry.revision, entry.payload.clone())
        });
        Ok(OwnedState {
            owner,
            state: StoredState {
                revision,
                payload: payload.as_deref().map(str::to_owned),
            },
        })
    }
}

impl<S: StateStore> StateStore for StagedStore<S> {
    fn memory_budgeted(&self) -> Option<Arc<dyn crate::MemoryBudgeted>> {
        self.base.memory_budgeted()
    }

    fn read_record<'a>(
        &'a mut self,
        id: &'a str,
        key: &'a str,
    ) -> StoreFuture<'a, Result<Option<String>, StoreError>> {
        Box::pin(async move {
            Ok(self
                .read_merged(id, std::slice::from_ref(&key.to_owned()), false)
                .await?
                .pop()
                .flatten()
                .map(|r| r.to_string()))
        })
    }

    fn read_records<'a>(
        &'a mut self,
        id: &'a str,
        keys: &'a [String],
    ) -> StoreFuture<'a, Result<Vec<Option<String>>, StoreError>> {
        Box::pin(async move {
            Ok(self
                .read_merged(id, keys, false)
                .await?
                .into_iter()
                .map(|r| r.map(|r| r.to_string()))
                .collect())
        })
    }

    fn read_shared_records<'a>(
        &'a mut self,
        id: &'a str,
        keys: &'a [String],
    ) -> StoreFuture<'a, Result<Vec<Option<Arc<str>>>, StoreError>> {
        Box::pin(self.read_merged(id, keys, true))
    }

    fn peek<'a>(&'a mut self, id: &'a str) -> StoreFuture<'a, Result<StoredState, StoreError>> {
        Box::pin(async move {
            match self.writes.get(id) {
                Some(s) => Ok(StoredState {
                    revision: s.revision,
                    payload: s.payload.as_deref().map(str::to_owned),
                }),
                None => self.base.peek(id).await,
            }
        })
    }

    fn list_states<'a>(
        &'a mut self,
        limit: usize,
    ) -> StoreFuture<'a, Result<Vec<String>, StoreError>> {
        Box::pin(async move {
            let mut states = self.base.list_states(limit).await?;
            let staged: Vec<_> = self.writes.0.read(|map| {
                map.iter()
                    .filter(|(id, s)| s.payload.is_some() && !states.contains(*id))
                    .map(|(id, _)| id.clone())
                    .collect()
            });
            states.splice(0..0, staged);
            states.truncate(limit);
            Ok(states)
        })
    }

    fn list_records<'a>(
        &'a mut self,
        id: &'a str,
    ) -> StoreFuture<'a, Result<Vec<String>, StoreError>> {
        Box::pin(async move {
            let mut keys = self.base.list_records(id).await?;
            if let Some(s) = self.writes.get(id) {
                let extra: Vec<_> = s
                    .records
                    .keys()
                    .filter(|k| !keys.contains(k))
                    .cloned()
                    .collect();
                keys.extend(extra);
            }
            Ok(keys)
        })
    }

    fn owner<'a>(
        &'a mut self,
        id: &'a str,
    ) -> StoreFuture<'a, Result<Option<OwnerToken>, StoreError>> {
        Box::pin(async move {
            match self.writes.get(id) {
                Some(s) => Ok(Some(s.owner.clone())),
                None => self.base.owner(id).await,
            }
        })
    }

    fn acquire<'a>(
        &'a mut self,
        id: &'a str,
        owner_id: OwnerId,
    ) -> StoreFuture<'a, Result<OwnedState, StoreError>> {
        Box::pin(self.acquire_staged(id, owner_id))
    }

    fn replace<'a>(
        &'a mut self,
        id: &'a str,
        owner: &'a OwnerToken,
        expected_revision: u64,
        payload: &'a str,
        records: &'a [StoreRecord],
    ) -> StoreFuture<'a, Result<u64, StoreError>> {
        let head_only = self.head_only;
        Box::pin(std::future::ready(self.writes.0.modify(|states| {
            let s = Arc::make_mut(states.get_mut(id).ok_or(StoreError::Fenced)?);
            if s.owner != *owner {
                return Err(StoreError::Fenced);
            }
            if s.revision != expected_revision {
                return Err(StoreError::Conflict {
                    expected: expected_revision,
                    actual: s.revision,
                });
            }
            let written: BTreeMap<_, _> =
                records.iter().map(|r| (r.key.as_str(), &r.value)).collect();
            if written.iter().any(|(k, v)| {
                s.records
                    .get(*k)
                    .is_some_and(|kept| !kept.is_empty() && **kept != ***v)
            }) {
                return Err(StoreError::NotCommitted(
                    "a staged record already has different content".to_owned(),
                ));
            }
            let revision = s.revision.checked_add(1).ok_or_else(|| {
                StoreError::NotCommitted("staged durability revision overflow".to_owned())
            })?;
            for (k, v) in written {
                match s.records.get(k) {
                    None => {
                        s.records.insert(k.to_owned(), v.clone().into_arc());
                    }
                    Some(kept) if kept.is_empty() && !v.is_empty() => {
                        s.records.insert(k.to_owned(), v.clone().into_arc());
                        s.stored.remove(k);
                    }
                    Some(_) => {}
                }
            }
            if head_only && s.payloads.pop_back().is_some() {
                s.replaced += 1;
            }
            let payload = Arc::<str>::from(payload);
            s.revision = revision;
            s.payload = Some(Arc::clone(&payload));
            s.payloads.push_back(payload);
            s.check();
            Ok(revision)
        })))
    }
}
