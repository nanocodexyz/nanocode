use std::{
    collections::{HashMap, VecDeque},
    future::Future,
    io,
    sync::{
        Arc, Weak,
        atomic::{AtomicBool, Ordering},
    },
};

use nanocode_agent_core::backend::{
    BackendFuture, ChildJournal, ChildJournalStore, DeferredJournal, JournalCommit, JournalFill,
};
use nanocode_sync::{Atom, Map, Slot, SwapOption, mpsc, oneshot};

use crate::{
    EncodedPayload, OperationStatus, OwnedState, OwnerId, OwnerToken, StateStore, StoreError,
    StoreRecord,
    session::PendingTurn,
    shared_store::{LatestWrite, SharedStore, latest_write},
};

type IoFut<T> = BackendFuture<io::Result<T>>;
type Records = Vec<(Arc<str>, Arc<str>)>;
type Pending = Arc<Atom<Map<String, Arc<str>>>>;
type DeferredKeys = Arc<Slot<Vec<String>>>;
type Committed = Arc<Slot<oneshot::Sender<io::Result<()>>>>;

fn err(e: impl Into<Box<dyn std::error::Error + Send + Sync>>) -> io::Error {
    io::Error::other(e)
}

fn store_stopped() -> StoreError {
    StoreError::Backend("the durability store stopped".to_owned())
}

fn writer_stopped() -> io::Error {
    io::Error::other("subagent journal writer stopped")
}

pub(crate) struct Seed {
    pub(crate) store: SharedStore,
    pub(crate) state_id: String,
    pub(crate) root_state_id: String,
    awaited: Arc<AtomicBool>,
    sender: oneshot::Sender<OwnedState>,
}

impl Seed {
    pub(crate) fn awaited(&self) -> bool {
        self.awaited.load(Ordering::Acquire) && !self.sender.is_closed()
    }

    pub(crate) fn resolve(self, owned: OwnedState) {
        drop(self.sender.send(owned));
    }
}

pub struct JournalSeed(Option<Arc<SwapOption<Seed>>>);

impl JournalSeed {
    #[must_use]
    pub fn claim(&self) -> JournalClaim {
        JournalClaim(self.0.as_ref().map_or_else(Weak::new, Arc::downgrade))
    }

    pub(crate) fn adopt(&self, root_state_id: &str, store: &SharedStore) -> bool {
        let Some(guard) = self.0.as_ref().map(|s| s.load()) else {
            return false;
        };
        guard
            .as_ref()
            .filter(|s| s.root_state_id == root_state_id && s.store.same_store(store))
            .is_some_and(|s| {
                s.awaited.store(true, Ordering::Release);
                true
            })
    }
}

#[derive(Clone)]
pub struct JournalClaim(Weak<SwapOption<Seed>>);

impl JournalClaim {
    pub(crate) fn take(&self) -> Option<Seed> {
        Arc::try_unwrap(self.0.upgrade()?.swap(None)?).ok()
    }
}

enum Kind {
    Latest(Arc<LatestWrite>),
    Deferred(DeferredKeys, Committed),
}

struct InFlight {
    expected: u64,
    kind: Kind,
    done: oneshot::Receiver<Result<u64, StoreError>>,
    pending: Vec<String>,
    payload: Arc<Slot<Arc<str>>>,
}

struct Unresolved {
    expected: u64,
    error: StoreError,
    pending: Vec<String>,
    payload: Option<Arc<str>>,
    committed: Option<Committed>,
}

struct Fenced {
    state_id: Arc<str>,
    store: SharedStore,
    owner: Option<(OwnerToken, u64)>,
    seed: Option<(oneshot::Receiver<OwnedState>, Arc<AtomicBool>)>,
    next: u64,
    stale: bool,
    inflight: VecDeque<InFlight>,
    unresolved: Vec<Unresolved>,
    failure: Option<io::Error>,
    retry: Vec<String>,
    pending: Pending,
}

fn tell(committed: Option<&Committed>, outcome: io::Result<()>) {
    if let Some(sender) = committed.and_then(|s| s.take()) {
        let _ = sender.send(outcome);
    }
}

fn stage_pending(
    pending: &Pending,
    records: Records,
    retry: Records,
) -> (Vec<StoreRecord>, Vec<String>) {
    let mut staged = Vec::new();
    let mut known = Vec::with_capacity(records.len() + retry.len());
    for (key, json) in records.into_iter().chain(retry) {
        known.push((key.to_string(), Arc::clone(&json)));
        EncodedPayload::keyed(key, json).stage(&mut staged);
    }
    staged.sort_unstable_by(|a, b| a.key.cmp(&b.key));
    staged.dedup_by(|a, b| a.key == b.key);
    if !known.is_empty() {
        pending.update(|overlay| {
            for (k, v) in &known {
                overlay.insert(k.clone(), Arc::clone(v));
            }
        });
    }
    (staged, known.into_iter().map(|(k, _)| k).collect())
}

impl Fenced {
    async fn acquire(&mut self) -> io::Result<Option<String>> {
        let seeded = match self.seed.take() {
            Some((seed, awaited)) => {
                awaited.store(true, Ordering::Release);
                seed.await.ok()
            }
            None => None,
        };
        let owned = match seeded {
            Some(owned) => owned,
            None => self
                .store
                .acquire(&self.state_id, OwnerId::new())
                .await
                .map_err(err)?,
        };
        self.store
            .collect_unreachable(&self.state_id)
            .await
            .map_err(err)?;
        self.next = owned.state.revision;
        self.owner = Some((owned.owner, owned.state.revision));
        self.stale = false;
        Ok(owned.state.payload)
    }

    async fn prepare(&mut self) -> io::Result<OwnerToken> {
        if self.failure.is_some() {
            self.drain().await;
            if let Some((_, rev)) = &self.owner {
                self.next = *rev;
            }
            if let Some(error) = self.failure.take() {
                return Err(error);
            }
        }
        if self.owner.is_none() {
            self.acquire().await?;
        } else if self.stale && self.inflight.is_empty() && self.unresolved.is_empty() {
            let stored = self.store.peek(&self.state_id).await.map_err(err)?;
            if let Some((_, rev)) = &mut self.owner {
                *rev = stored.revision;
            }
            self.next = stored.revision;
            self.stale = false;
        }
        self.owner
            .as_ref()
            .map(|(o, _)| o.clone())
            .ok_or_else(|| err("journal owner was not acquired"))
    }

    fn take_retry(&mut self) -> Records {
        std::mem::take(&mut self.retry)
            .into_iter()
            .filter_map(|key| {
                let json = self.pending.read(|p| p.get(&key).cloned())?;
                Some((Arc::<str>::from(key), json))
            })
            .collect()
    }

    fn reserve_rev(&self) -> io::Result<(u64, u64)> {
        let next = self
            .next
            .checked_add(1)
            .ok_or_else(|| err("subagent journal revision overflow"))?;
        Ok((self.next, next))
    }

    fn enqueue(&mut self, next: u64, entry: InFlight) {
        if let Some(last) = self.inflight.back() {
            assert_eq!(
                last.expected.checked_add(1),
                Some(entry.expected),
                "pipelined journal writes name consecutive revisions"
            );
        }
        self.next = next;
        self.inflight.push_back(entry);
    }

    async fn save(&mut self, payload: String, records: Records) -> io::Result<()> {
        let owner = self.prepare().await?;
        let retry = self.take_retry();
        let (staged, pending) = stage_pending(&self.pending, records, retry);
        let payload = Arc::<str>::from(payload);
        if let Some(last) = self.inflight.back_mut()
            && let Kind::Latest(write) = &last.kind
            && write.update(&payload, &staged)
        {
            last.payload.put(payload);
            last.pending.extend(pending);
            return Ok(());
        }
        let write = Arc::new(latest_write(payload.to_string(), staged));
        let (expected, next) = self.reserve_rev()?;
        let done = self
            .store
            .replace_latest(&self.state_id, &owner, expected, Arc::clone(&write))
            .map_err(err)?;
        self.enqueue(
            next,
            InFlight {
                expected,
                kind: Kind::Latest(write),
                done,
                pending,
                payload: Arc::new(Slot::new(Some(payload))),
            },
        );
        Ok(())
    }

    async fn save_deferred(&mut self) -> io::Result<DeferredJournal> {
        let owner = self.prepare().await?;
        let retry = self.take_retry();
        let (deliver, fill) = oneshot::channel::<(JournalFill, JournalCommit)>();
        let (committed, commit) = oneshot::channel::<io::Result<()>>();
        let (keys, tip) = (Arc::new(Slot::default()), Arc::new(Slot::default()));
        let (filled, put, pending) = (
            Arc::clone(&keys),
            Arc::clone(&tip),
            Arc::clone(&self.pending),
        );
        let content: crate::shared_store::DeferredContent = Box::pin(async move {
            let stopped =
                || StoreError::NotCommitted("the subagent journal writer stopped".to_owned());
            let (send, receive) = oneshot::channel();
            deliver.send((send, commit)).map_err(|_| stopped())?;
            let (payload, records) = receive.await.map_err(|_| stopped())?;
            let (staged, known) = stage_pending(&pending, records, retry);
            filled.put(known);
            put.put(Arc::<str>::from(payload.as_str()));
            Ok((payload, staged))
        });
        let (expected, next) = self.reserve_rev()?;
        let replaced = self
            .store
            .replace_deferred(&self.state_id, &owner, expected, content)
            .map_err(err)?;
        let (settle, done) = oneshot::channel();
        let committed: Committed = Arc::new(Slot::new(Some(committed)));
        let told = Arc::clone(&committed);
        crate::shared_store::spawn_operation(async move {
            let result = replaced.await.unwrap_or_else(|_| Err(store_stopped()));
            match &result {
                Ok(_) => tell(Some(&told), Ok(())),
                Err(e @ StoreError::NotCommitted(_)) => tell(Some(&told), Err(err(e.to_string()))),
                Err(_) => {}
            }
            let _ = settle.send(result);
        });
        self.enqueue(
            next,
            InFlight {
                expected,
                kind: Kind::Deferred(keys, committed),
                done,
                pending: Vec::new(),
                payload: tip,
            },
        );
        Ok(fill)
    }

    async fn drain(&mut self) {
        while !self.inflight.is_empty() {
            let result = settled(&mut self.inflight).await;
            self.settled(result);
        }
        self.resolve().await;
    }

    async fn resolve(&mut self) {
        let Some(last) = self.unresolved.last() else {
            return;
        };
        let revision = last.expected.checked_add(1);
        let landed = matches!(
            self.store.peek(&self.state_id).await,
            Ok(stored)
                if Some(stored.revision) == revision
                    && last.payload.is_some()
                    && stored.payload.as_deref() == last.payload.as_deref()
        );
        match revision {
            Some(rev) if landed => self.committed(rev),
            _ if self.inflight.is_empty() => self.fail_unresolved(),
            _ => {}
        }
    }

    fn committed(&mut self, revision: u64) {
        if let Some((_, rev)) = &mut self.owner {
            *rev = revision;
        }
        self.stale = false;
        for w in std::mem::take(&mut self.unresolved) {
            self.forget(&w.pending);
            tell(w.committed.as_ref(), Ok(()));
        }
    }

    fn fail_write(
        &mut self,
        committed: Option<&Committed>,
        pending: Vec<String>,
        error: StoreError,
    ) {
        tell(committed, Err(err(error.to_string())));
        self.retry.extend(pending);
        self.failure.get_or_insert(err(error));
    }

    fn fail_unresolved(&mut self) {
        for w in std::mem::take(&mut self.unresolved) {
            self.fail_write(w.committed.as_ref(), w.pending, w.error);
        }
    }

    fn forget(&self, keys: &[String]) {
        if !keys.is_empty() {
            self.pending.update(|known| {
                for key in keys {
                    known.remove(key);
                }
            });
        }
    }

    fn settled(&mut self, result: Result<u64, StoreError>) {
        let Some(mut entry) = self.inflight.pop_front() else {
            return;
        };
        let committed = match entry.kind {
            Kind::Latest(_) => None,
            Kind::Deferred(keys, committed) => {
                if let Some(pending) = keys.take() {
                    entry.pending.extend(pending);
                }
                Some(committed)
            }
        };
        let result = result.and_then(|rev| {
            if Some(rev) == entry.expected.checked_add(1) {
                Ok(rev)
            } else {
                Err(StoreError::Backend(format!(
                    "the store committed journal revision {rev} over revision {}",
                    entry.expected
                )))
            }
        });
        let payload = entry.payload.take();
        match result {
            Ok(rev) => {
                self.committed(rev);
                self.forget(&entry.pending);
                tell(committed.as_ref(), Ok(()));
            }
            Err(error)
                if !matches!(error, StoreError::NotCommitted(_))
                    && !crate::sim::mutated(crate::sim::Mutation::SubagentJournalKeepsRevision) =>
            {
                self.stale = true;
                self.unresolved.push(Unresolved {
                    expected: entry.expected,
                    error,
                    pending: entry.pending,
                    payload,
                    committed,
                });
            }
            Err(error) => {
                self.fail_unresolved();
                self.fail_write(committed.as_ref(), entry.pending, error);
            }
        }
    }
}

async fn settled(inflight: &mut VecDeque<InFlight>) -> Result<u64, StoreError> {
    match inflight.front_mut() {
        Some(entry) => (&mut entry.done)
            .await
            .unwrap_or_else(|_| Err(store_stopped())),
        None => std::future::pending().await,
    }
}

enum Write {
    Load(oneshot::Sender<io::Result<Option<String>>>),
    Save {
        payload: String,
        records: Records,
        result: oneshot::Sender<io::Result<()>>,
    },
    Defer(oneshot::Sender<io::Result<DeferredJournal>>),
}

async fn write_journal(mut fenced: Fenced, mut writes: mpsc::UnboundedReceiver<Write>) {
    loop {
        nanocode_sync::select! {
            result = settled(&mut fenced.inflight), if !fenced.inflight.is_empty() => {
                fenced.settled(result);
                fenced.resolve().await;
            }
            write = writes.recv() => match write {
                Some(Write::Load(reply)) => {
                    fenced.drain().await;
                    drop(reply.send(fenced.acquire().await));
                }
                Some(Write::Save { payload, records, result }) => {
                    drop(result.send(fenced.save(payload, records).await));
                }
                Some(Write::Defer(reply)) => {
                    drop(reply.send(fenced.save_deferred().await));
                }
                None => break,
            },
        }
    }
    fenced.drain().await;
}

#[derive(Clone)]
struct SharedJournal {
    state_id: Arc<str>,
    store: SharedStore,
    writes: Option<mpsc::UnboundedSender<Write>>,
    manifests: Arc<SwapOption<HashMap<String, String>>>,
    pending: Pending,
}

impl SharedJournal {
    async fn write<T>(
        &self,
        write: impl FnOnce(oneshot::Sender<io::Result<T>>) -> Write,
    ) -> io::Result<T> {
        let sender = self.writes.as_ref().ok_or_else(writer_stopped)?;
        let (result, receiver) = oneshot::channel();
        sender.send(write(result)).map_err(|_| writer_stopped())?;
        receiver.await.map_err(|_| writer_stopped())?
    }
}

impl ChildJournalStore for SharedJournal {
    fn flush(&self) -> IoFut<()> {
        if self.writes.is_none() {
            return Box::pin(async { Ok(()) });
        }
        let mut store = self.store.clone();
        Box::pin(async move { store.flush().await.map_err(err) })
    }

    fn pending_turn(&self, session_id: String) -> IoFut<Option<(String, serde_json::Value)>> {
        if self.writes.is_none() {
            return Box::pin(async { Ok(None) });
        }
        let mut store = self.store.clone();
        Box::pin(async move {
            match crate::session::pending_turn(&store, &session_id)
                .await
                .map_err(err)?
            {
                PendingTurn::Unacquired => {}
                PendingTurn::Idle => return Ok(None),
                PendingTurn::Turn { id, input } => {
                    return Ok(Some((id, input.decode().map_err(err)?)));
                }
            }
            let stored = store.peek(&session_id).await.map_err(err)?;
            if stored
                .payload
                .as_deref()
                .is_some_and(crate::session::retains_no_operation)
            {
                return Ok(None);
            }
            let state = crate::session::reduce_peeked(stored).map_err(err)?;
            let Some((id, op)) = state.pending_operations().into_iter().next() else {
                return Ok(None);
            };
            let input = op.input.load(&mut store, &session_id).await.map_err(err)?;
            Ok(Some((id.to_owned(), input.decode().map_err(err)?)))
        })
    }

    fn cancelled_turns(
        &self,
        session_id: String,
        operation_ids: Vec<String>,
    ) -> IoFut<Vec<String>> {
        if self.writes.is_none() {
            return Box::pin(async { Ok(Vec::new()) });
        }
        let mut store = self.store.clone();
        Box::pin(async move {
            let stored = store.peek(&session_id).await.map_err(err)?;
            let state = crate::session::reduce_peeked(stored).map_err(err)?;
            Ok(operation_ids
                .into_iter()
                .filter(|id| {
                    state
                        .operation(id)
                        .is_some_and(|op| matches!(op.status, OperationStatus::Cancelled { .. }))
                })
                .collect())
        })
    }

    fn load(&self) -> IoFut<Option<String>> {
        let journal = self.clone();
        Box::pin(async move {
            if journal.writes.is_some() {
                journal.write(Write::Load).await
            } else {
                let mut store = journal.store;
                Ok(store.peek(&journal.state_id).await.map_err(err)?.payload)
            }
        })
    }

    fn save(&self, payload: String, records: Records) -> IoFut<()> {
        let journal = self.clone();
        Box::pin(async move {
            journal
                .write(|result| Write::Save {
                    payload,
                    records,
                    result,
                })
                .await
        })
    }

    fn records_children(&self) -> bool {
        false
    }

    fn verifies_records(&self) -> bool {
        true
    }

    fn save_deferred(&self) -> IoFut<Option<DeferredJournal>> {
        let journal = self.clone();
        Box::pin(async move { journal.write(Write::Defer).await.map(Some) })
    }

    fn load_records(&self, keys: Vec<String>) -> IoFut<Vec<String>> {
        let journal = self.clone();
        Box::pin(async move {
            if !journal
                .pending
                .read(|p| keys.iter().any(|k| p.contains_key(k)))
            {
                let mut store = journal.store.clone();
                let wanted: Vec<_> = keys.iter().map(|k| EncodedPayload::by_key(k)).collect();
                if let Ok(loaded) =
                    EncodedPayload::load_many(&wanted, &mut store, &journal.state_id).await
                    && let Ok(records) = loaded
                        .iter()
                        .map(|p| p.json().map(str::to_owned))
                        .collect::<Result<Vec<_>, _>>()
                {
                    return Ok(records);
                }
            }
            let mut records = Vec::with_capacity(keys.len());
            for key in keys {
                records.push(journal.load_record(key).await?);
            }
            Ok(records)
        })
    }

    fn load_record(&self, key: String) -> IoFut<String> {
        if let Some(json) = self.pending.read(|p| p.get(&key).cloned()) {
            return Box::pin(async move { Ok(json.to_string()) });
        }
        let mut store = self.store.clone();
        let state_id = Arc::clone(&self.state_id);
        let manifests = Arc::clone(&self.manifests);
        Box::pin(async move {
            let loaded = match EncodedPayload::by_key(&key)
                .load(&mut store, &state_id)
                .await
            {
                Ok(loaded) => loaded,
                Err(error) => {
                    if store
                        .read_record(&state_id, &key)
                        .await
                        .map_err(err)?
                        .is_some()
                    {
                        return Err(err(error));
                    }
                    let known = match manifests.load_full() {
                        Some(known) => known,
                        None => {
                            let scanned = Arc::new(
                                EncodedPayload::manifests_by_content(&mut store, &state_id)
                                    .await
                                    .map_err(err)?,
                            );
                            manifests.store(Some(Arc::clone(&scanned)));
                            scanned
                        }
                    };
                    let Some(filed) = known.get(&key) else {
                        return Err(err(error));
                    };
                    EncodedPayload::by_key(filed)
                        .load(&mut store, &state_id)
                        .await
                        .map_err(err)?
                }
            };
            Ok(loaded.json().map_err(err)?.to_owned())
        })
    }
}

fn journal(
    store: SharedStore,
    state_id: String,
    seed: Option<(oneshot::Receiver<OwnedState>, Arc<AtomicBool>)>,
) -> ChildJournal {
    let state_id = Arc::<str>::from(state_id);
    let (writes, received) = mpsc::unbounded_channel();
    let pending = Pending::default();
    spawn_writer(write_journal(
        Fenced {
            state_id: Arc::clone(&state_id),
            store: store.clone(),
            owner: None,
            seed,
            next: 0,
            stale: false,
            inflight: VecDeque::new(),
            unresolved: Vec::new(),
            failure: None,
            retry: Vec::new(),
            pending: Arc::clone(&pending),
        },
        received,
    ));
    ChildJournal::new(Arc::new(SharedJournal {
        state_id,
        store,
        writes: Some(writes),
        manifests: Arc::default(),
        pending,
    }))
}

struct FactsJournal;

fn err_facts<T: Send + 'static>() -> IoFut<T> {
    Box::pin(async {
        Err(err(
            "a minimum write set session keeps only facts; its subagent journal is never written",
        ))
    })
}

impl ChildJournalStore for FactsJournal {
    fn load(&self) -> IoFut<Option<String>> {
        Box::pin(async { Ok(None) })
    }

    fn save(&self, _: String, _: Records) -> IoFut<()> {
        err_facts()
    }

    fn save_deferred(&self) -> IoFut<Option<DeferredJournal>> {
        err_facts()
    }

    fn load_record(&self, _: String) -> IoFut<String> {
        err_facts()
    }

    fn records_children(&self) -> bool {
        false
    }

    fn keeps_only_facts(&self) -> bool {
        true
    }
}

pub(crate) fn peeked_journal(store: SharedStore, root_state_id: &str) -> ChildJournal {
    if store.facts_only() {
        return ChildJournal::new(Arc::new(FactsJournal));
    }
    ChildJournal::new(Arc::new(SharedJournal {
        state_id: Arc::from(format!("{root_state_id}:subagents")),
        store,
        writes: None,
        manifests: Arc::default(),
        pending: Pending::default(),
    }))
}

pub(crate) fn child_journal(store: SharedStore, root_state_id: &str) -> ChildJournal {
    if store.facts_only() {
        return ChildJournal::new(Arc::new(FactsJournal));
    }
    journal(store, format!("{root_state_id}:subagents"), None)
}

pub(crate) fn seeded_child_journal(
    store: SharedStore,
    root_state_id: &str,
) -> (ChildJournal, JournalSeed) {
    if store.facts_only() || !store.batches_companion_acquisition() {
        return (child_journal(store, root_state_id), JournalSeed(None));
    }
    let state_id = format!("{root_state_id}:subagents");
    let (sender, receiver) = oneshot::channel();
    let awaited = Arc::new(AtomicBool::new(false));
    (
        journal(
            store.clone(),
            state_id.clone(),
            Some((receiver, Arc::clone(&awaited))),
        ),
        JournalSeed(Some(Arc::new(SwapOption::from_pointee(Seed {
            store,
            state_id,
            root_state_id: root_state_id.to_owned(),
            awaited,
            sender,
        })))),
    )
}

#[cfg(not(target_family = "wasm"))]
fn spawn_writer(writer: impl Future<Output = ()> + Send + 'static) {
    if let Ok(runtime) = nanocode_platform::Handle::try_current() {
        runtime.spawn(writer);
    }
}

#[cfg(target_family = "wasm")]
fn spawn_writer(writer: impl Future<Output = ()> + 'static) {
    nanocode_platform::spawn_local(writer);
}
