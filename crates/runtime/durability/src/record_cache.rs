use std::sync::Arc;

use nanocode_durability_core::{
    BriefFilter, BriefState, ChildScopes, Colocation, Committed, FactLogs, KnownSummary,
    ListedState, MemoryBudgeted, OwnedCommit, OwnedState, OwnerId, OwnerToken, Settle,
    StagedWrites, StateCommit, StateStore, StateSummary, StoreError, StoreFuture, StoreHandles,
    StoreRecord, StoreUpdate, StoredState, SummaryFilter,
};
use nanocode_sync::{Atom, Budget, Evict, Map, Reservation, Vector};

type Key = (Arc<str>, Arc<str>);
type Cached = (Arc<str>, u64, Option<Arc<Reservation>>);
type Fut<'a, T> = StoreFuture<'a, Result<T, StoreError>>;

const STALE_ORDER_PER_VALUE: usize = 1;

#[derive(Clone, Default)]
struct Records {
    used: usize,
    inserted: u64,
    values: Map<Key, Cached>,
    order: Vector<(Key, u64)>,
}

fn size_of(key: &Key, value: &str) -> usize {
    key.0.len() + key.1.len() + value.len()
}

fn is_live(values: &Map<Key, Cached>, key: &Key, at: u64) -> bool {
    values.get(key).is_some_and(|(_, ins, _)| *ins == at)
}

impl Records {
    fn insert(
        &mut self,
        budget: usize,
        key: Key,
        value: Arc<str>,
        reserved: Option<Arc<Reservation>>,
    ) {
        assert!(
            !value.is_empty(),
            "a record cache never holds a blank record"
        );
        let size = size_of(&key, &value);
        if size > budget || self.values.contains_key(&key) {
            return;
        }
        while self.used + size > budget {
            let Some((oldest, at)) = self.order.pop_front() else {
                break;
            };
            if is_live(&self.values, &oldest, at)
                && let Some((evicted, _, _)) = self.values.remove(&oldest)
            {
                self.used -= size_of(&oldest, &evicted);
            }
        }
        assert!(
            self.used + size <= budget,
            "a record cache evicts until a record fits its budget"
        );
        self.inserted = self
            .inserted
            .checked_add(1)
            .expect("a record cache counts its inserts in u64");
        self.used += size;
        self.order.push_back((key.clone(), self.inserted));
        self.values.insert(key, (value, self.inserted, reserved));
        if self.order.len() > self.values.len() * (1 + STALE_ORDER_PER_VALUE) {
            let values = &self.values;
            self.order.retain(|(k, at)| is_live(values, k, *at));
        }
        assert!(
            self.order.len() >= self.values.len(),
            "a record cache orders every record it holds"
        );
        assert!(
            self.order.len() <= self.values.len() * (1 + STALE_ORDER_PER_VALUE),
            "a record cache's eviction order holds at most one forgotten record per held one"
        );
    }

    fn forget(&mut self, key: &Key) {
        if let Some((removed, _, _)) = self.values.remove(key) {
            let size = size_of(key, &removed);
            assert!(
                self.used >= size,
                "a record cache counts the bytes of every record it holds"
            );
            self.used -= size;
        }
    }
}

struct Evicting(Arc<Atom<Records>>);

impl Evict for Evicting {
    fn evict(&self) {
        self.0.set(Records::default());
    }
}

#[derive(Clone)]
pub struct RecordCache {
    records: Arc<Atom<Records>>,
    budget: usize,
    memory: Budget,
    _evicting: Option<Arc<dyn Evict>>,
}

impl RecordCache {
    pub fn new(budget_bytes: usize) -> std::io::Result<Self> {
        Ok(Self {
            records: Arc::default(),
            budget: budget_bytes,
            memory: Budget::unbounded(),
            _evicting: None,
        })
    }

    #[must_use]
    pub fn with_memory_budget(mut self, memory: Budget) -> Self {
        let evicting: Arc<dyn Evict> = Arc::new(Evicting(Arc::clone(&self.records)));
        memory.evicts(&evicting);
        self._evicting = Some(evicting);
        self.memory = memory;
        self
    }

    fn reserved(&self, key: &Key, value: &str) -> Option<Option<Arc<Reservation>>> {
        if !self.memory.is_bounded() || value.is_empty() {
            return Some(None);
        }
        let bytes = size_of(key, value) as u64;
        let r = self.memory.try_reserve(bytes)?;
        assert!(
            r.bytes() == bytes,
            "a cached record reserves exactly its bytes"
        );
        Some(Some(Arc::new(r)))
    }

    #[must_use]
    pub fn get(&self, state_id: &str, keys: &[String]) -> Vec<Option<Arc<str>>> {
        let state: Arc<str> = Arc::from(state_id);
        self.records.read(|r| {
            keys.iter()
                .map(|k| {
                    r.values
                        .get(&(Arc::clone(&state), Arc::from(k.as_str())))
                        .map(|(v, _, _)| Arc::clone(v))
                })
                .collect()
        })
    }

    pub fn put(&self, state_id: &str, records: Vec<(String, Arc<str>)>) {
        if records.is_empty() {
            return;
        }
        if self.memory.is_pressed() {
            self.records.set(Records::default());
        }
        let state: Arc<str> = Arc::from(state_id);
        let budget = self.budget;
        let records: Vec<_> = records
            .into_iter()
            .map(|(k, v)| {
                let key = (Arc::clone(&state), Arc::<str>::from(k));
                let reserved = self.reserved(&key, &v);
                (key, v, reserved)
            })
            .collect();
        self.records.update(|cached| {
            for (key, value, reserved) in &records {
                match reserved {
                    Some(res) if !value.is_empty() => {
                        cached.insert(budget, key.clone(), Arc::clone(value), res.clone());
                    }
                    _ => cached.forget(key),
                }
            }
        });
    }

    pub fn put_whole(&self, state_id: &str, records: Vec<(String, Arc<str>)>) -> bool {
        let wanted: usize = records
            .iter()
            .map(|(k, v)| state_id.len() + k.len() + v.len())
            .sum();
        if self.records.read(|r| r.used).saturating_add(wanted) > self.budget {
            self.records.set(Records::default());
            return false;
        }
        self.put(state_id, records);
        true
    }

    pub fn remember(&self, writes: &StagedWrites) {
        writes.written(|state_id, records| self.put(state_id, records));
    }

    pub fn wrap<S: StateStore + 'static>(&self, store: S) -> CachedStore<S> {
        CachedStore {
            cache: self.clone(),
            base: Box::new(store),
        }
    }

    fn wrap_dyn(&self, base: Box<dyn StateStore>) -> Box<dyn StateStore> {
        Box::new(CachedStore {
            cache: self.clone(),
            base,
        })
    }
}

fn written(records: &[StoreRecord]) -> Vec<(String, Arc<str>)> {
    records
        .iter()
        .map(|r| (r.key.clone(), r.value.clone().into_arc()))
        .collect()
}

pub struct CachedStore<S: ?Sized> {
    cache: RecordCache,
    base: Box<S>,
}

impl<S: StateStore + ?Sized + 'static> StateStore for CachedStore<S> {
    fn read_record<'a>(&'a mut self, id: &'a str, key: &'a str) -> Fut<'a, Option<String>> {
        let key = key.to_owned();
        Box::pin(async move { Ok(self.read_records(id, &[key]).await?.pop().flatten()) })
    }

    fn read_records<'a>(
        &'a mut self,
        id: &'a str,
        keys: &'a [String],
    ) -> Fut<'a, Vec<Option<String>>> {
        Box::pin(async move {
            Ok(self
                .read_shared_records(id, keys)
                .await?
                .into_iter()
                .map(|v| v.map(|v| v.to_string()))
                .collect())
        })
    }

    fn read_shared_records<'a>(
        &'a mut self,
        id: &'a str,
        keys: &'a [String],
    ) -> Fut<'a, Vec<Option<Arc<str>>>> {
        Box::pin(async move {
            let cached = self.cache.get(id, keys);
            let missing: Vec<_> = keys
                .iter()
                .zip(&cached)
                .filter_map(|(k, v)| v.is_none().then(|| k.clone()))
                .collect();
            if missing.is_empty() {
                return Ok(cached);
            }
            let read = self.base.read_shared_records(id, &missing).await?;
            if read.len() != missing.len() {
                return Err(StoreError::Backend(format!(
                    "store answered {} of {} record reads",
                    read.len(),
                    missing.len()
                )));
            }
            let found = missing
                .iter()
                .zip(&read)
                .filter_map(|(k, v)| v.as_ref().map(|v| (k.clone(), Arc::clone(v))))
                .collect();
            self.cache.put(id, found);
            let mut read = read.into_iter();
            Ok(cached
                .into_iter()
                .map(|v| v.or_else(|| read.next().flatten()))
                .collect())
        })
    }

    fn peek<'a>(&'a mut self, id: &'a str) -> Fut<'a, StoredState> {
        self.base.peek(id)
    }

    fn list_states<'a>(&'a mut self, limit: usize) -> Fut<'a, Vec<String>> {
        self.base.list_states(limit)
    }

    fn list_records<'a>(&'a mut self, id: &'a str) -> Fut<'a, Vec<String>> {
        self.base.list_records(id)
    }

    fn list_summaries<'a>(&'a mut self, limit: usize) -> Fut<'a, Option<Vec<ListedState>>> {
        self.base.list_summaries(limit)
    }

    fn newest_summaries<'a>(
        &'a mut self,
        scope: String,
        limit: usize,
        keep: SummaryFilter,
    ) -> Fut<'a, Option<Vec<ListedState>>> {
        self.base.newest_summaries(scope, limit, keep)
    }

    fn list_briefs<'a>(
        &'a mut self,
        scope: Option<String>,
        limit: usize,
        keep: BriefFilter,
    ) -> Fut<'a, Option<Vec<BriefState>>> {
        self.base.list_briefs(scope, limit, keep)
    }

    fn remember_summaries<'a>(&'a mut self, summaries: Vec<KnownSummary>) -> Fut<'a, ()> {
        self.base.remember_summaries(summaries)
    }

    fn read_summary<'a>(&'a mut self, id: &'a str) -> Fut<'a, Option<StateSummary>> {
        self.base.read_summary(id)
    }

    fn owner<'a>(&'a mut self, id: &'a str) -> Fut<'a, Option<OwnerToken>> {
        self.base.owner(id)
    }

    fn acquire<'a>(&'a mut self, id: &'a str, owner: OwnerId) -> Fut<'a, OwnedState> {
        self.base.acquire(id, owner)
    }

    fn acquire_many(
        &mut self,
        acqs: Vec<(String, OwnerId)>,
    ) -> StoreFuture<'_, Vec<Result<OwnedState, StoreError>>> {
        self.base.acquire_many(acqs)
    }

    fn acquire_with<'a>(
        &'a mut self,
        id: &'a str,
        owner: OwnerId,
        u: StoreUpdate,
    ) -> Fut<'a, OwnedState> {
        self.base.acquire_with(id, owner, u)
    }

    fn acquire_with_settle<'a>(
        &'a mut self,
        id: &'a str,
        owner: OwnerId,
        u: StoreUpdate,
        settle: Settle,
    ) -> Fut<'a, OwnedState> {
        self.base.acquire_with_settle(id, owner, u, settle)
    }

    fn colocation(&self) -> Option<Arc<dyn Colocation>> {
        self.base.colocation()
    }

    fn child_scopes(&self) -> Option<Arc<dyn ChildScopes>> {
        self.base.child_scopes()
    }

    fn facts(&self) -> Option<Arc<dyn FactLogs>> {
        self.base.facts()
    }

    fn facts_only(&self) -> bool {
        self.base.facts_only()
    }

    fn owned_by_caller(&self) -> bool {
        self.base.owned_by_caller()
    }

    fn batches_companion_acquisition(&self) -> bool {
        self.base.batches_companion_acquisition()
    }

    fn supports_events(&self) -> bool {
        self.base.supports_events()
    }

    fn supports_summaries(&self) -> bool {
        self.base.supports_summaries()
    }

    fn acquire_with_companion<'a>(
        &'a mut self,
        id: &'a str,
        owner: OwnerId,
        u: StoreUpdate,
        companion: &'a str,
        c_owner: OwnerId,
    ) -> Fut<'a, (OwnedState, OwnedState)> {
        self.base
            .acquire_with_companion(id, owner, u, companion, c_owner)
    }

    fn replace<'a>(
        &'a mut self,
        id: &'a str,
        owner: &'a OwnerToken,
        expected: u64,
        payload: &'a str,
        records: &'a [StoreRecord],
    ) -> Fut<'a, u64> {
        Box::pin(async move {
            let rev = self
                .base
                .replace(id, owner, expected, payload, records)
                .await?;
            self.cache.put(id, written(records));
            Ok(rev)
        })
    }

    fn replaces_to(&self) -> bool {
        self.base.replaces_to()
    }

    fn replace_to<'a>(
        &'a mut self,
        id: &'a str,
        owner: &'a OwnerToken,
        expected: u64,
        revision: u64,
        payload: &'a str,
        records: &'a [StoreRecord],
    ) -> Fut<'a, Option<u64>> {
        Box::pin(async move {
            let res = self
                .base
                .replace_to(id, owner, expected, revision, payload, records)
                .await?;
            if res.is_some() {
                self.cache.put(id, written(records));
            }
            Ok(res)
        })
    }

    fn put_records<'a>(&'a mut self, id: &'a str, records: &'a [StoreRecord]) -> Fut<'a, bool> {
        Box::pin(async move {
            let stored = self.base.put_records(id, records).await?;
            if stored {
                self.cache.put(id, written(records));
            }
            Ok(stored)
        })
    }

    fn commit<'a>(
        &'a mut self,
        id: &'a str,
        owner: &'a OwnerToken,
        expected: u64,
        commit: StateCommit<'a>,
    ) -> Fut<'a, Committed> {
        Box::pin(async move {
            let records = commit.records;
            let committed = self.base.commit(id, owner, expected, commit).await?;
            self.cache.put(id, written(records));
            Ok(committed)
        })
    }

    fn commit_many(
        &mut self,
        commits: Vec<OwnedCommit>,
    ) -> StoreFuture<'_, Vec<Result<Committed, StoreError>>> {
        Box::pin(async move {
            let records: Vec<_> = commits
                .iter()
                .map(|c| (c.state_id.clone(), written(&c.records)))
                .collect();
            let results = self.base.commit_many(commits).await;
            for ((id, recs), res) in records.into_iter().zip(&results) {
                if res.is_ok() {
                    self.cache.put(&id, recs);
                }
            }
            results
        })
    }

    fn flush(&mut self) -> Fut<'_, ()> {
        self.base.flush()
    }

    fn concurrent_handle(&self) -> Option<Box<dyn StateStore>> {
        self.base
            .concurrent_handle()
            .map(|b| self.cache.wrap_dyn(b))
    }

    fn group_writers(&self) -> usize {
        self.base.group_writers()
    }

    fn pipeline_handle(&self) -> Option<Box<dyn StateStore>> {
        self.base.pipeline_handle().map(|b| self.cache.wrap_dyn(b))
    }

    fn memory_budgeted(&self) -> Option<Arc<dyn MemoryBudgeted>> {
        self.base.memory_budgeted()
    }

    fn handles(&self) -> Option<Arc<dyn StoreHandles>> {
        self.base
            .handles()
            .map(|b| Arc::new(CachedHandles(self.cache.clone(), b)) as Arc<dyn StoreHandles>)
    }
}

struct CachedHandles(RecordCache, Arc<dyn StoreHandles>);

impl StoreHandles for CachedHandles {
    fn handle(&self) -> Box<dyn StateStore> {
        self.0.wrap_dyn(self.1.handle())
    }
}
