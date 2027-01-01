use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

use nanocode_platform::Instant;
use nanocode_sync::{mpsc, oneshot};
use nanocode_trace::field::Empty;
use nanocode_trace::{Instrument, Span, info_span};

use crate::{
    BriefFilter, BriefState, Committed, EventHits, EventPage, EventQuery, EventRange, KnownSummary,
    ListedState, OwnedCommit, OwnedState, OwnerId, OwnerToken, Settle, StateCommit, StatePage,
    StateQuery, StateReader, StateStore, StateSummary, StoreError, StoreFuture, StoreRecord,
    StoredState, SummaryFilter, SummaryUpdate,
};
#[cfg(not(target_family = "wasm"))]
use crate::{Error, StoreUpdate};

const COMMAND_CAPACITY: usize = 64;

type StoreResult<T> = Result<T, StoreError>;
type Res<'a, T> = StoreFuture<'a, StoreResult<T>>;
type ReplyTx<T> = oneshot::Sender<StoreResult<T>>;
type Grouped = (Work, Span, Instant);

pub(crate) type DeferredContent =
    Pin<Box<dyn Future<Output = StoreResult<(String, Vec<StoreRecord>)>> + Send>>;

enum Command {
    Work(Work),
    DeleteSession(String, ReplyTx<bool>),
    ReadRecords(String, Vec<String>, ReplyTx<Vec<Option<Arc<str>>>>),
    #[cfg(not(target_family = "wasm"))]
    AcquireWithCompanion(
        String,
        OwnerId,
        StoreUpdate,
        String,
        OwnerId,
        ReplyTx<(OwnedState, OwnedState)>,
    ),
    Peek(String, ReplyTx<StoredState>),
    Owner(String, ReplyTx<Option<OwnerToken>>),
    CollectUnreachable(String, ReplyTx<()>),
    PutRecords(String, Vec<StoreRecord>, ReplyTx<bool>),
    ListStates(usize, ReplyTx<Vec<String>>),
    ListRecords(String, ReplyTx<Vec<String>>),
    ListSummaries(usize, ReplyTx<Option<Vec<ListedState>>>),
    NewestSummaries(
        String,
        usize,
        SummaryFilter,
        ReplyTx<Option<Vec<ListedState>>>,
    ),
    ListBriefs(
        Option<String>,
        usize,
        BriefFilter,
        ReplyTx<Option<Vec<BriefState>>>,
    ),
    RememberSummaries(Vec<KnownSummary>, ReplyTx<()>),
    ReadSummary(String, ReplyTx<Option<StateSummary>>),
    Flush(ReplyTx<()>),
}

#[derive(Clone)]
enum Latest {
    Open {
        payload: Arc<str>,
        records: nanocode_sync::Vector<StoreRecord>,
        keys: nanocode_sync::Set<String>,
    },
    Taken,
}

pub(crate) struct LatestWrite(nanocode_sync::Atom<Latest>);

impl LatestWrite {
    pub(crate) fn update(&self, payload: &str, records: &[StoreRecord]) -> bool {
        let payload: Arc<str> = Arc::from(payload);
        self.0
            .modify(|latest| match latest {
                Latest::Open {
                    payload: current,
                    records: staged,
                    keys,
                } => {
                    *current = Arc::clone(&payload);
                    for record in records {
                        if keys.insert(record.key.clone()) {
                            staged.push_back(record.clone());
                        }
                    }
                    assert_eq!(
                        staged.len(),
                        keys.len(),
                        "a latest write stages each record key once"
                    );
                    Ok(())
                }
                Latest::Taken => Err(()),
            })
            .is_ok()
    }

    fn take(&self) -> (String, Vec<StoreRecord>) {
        match self
            .0
            .update(|latest| std::mem::replace(latest, Latest::Taken))
        {
            Latest::Open {
                payload, records, ..
            } => (payload.to_string(), records.into_iter().collect()),
            Latest::Taken => (String::new(), Vec::new()),
        }
    }
}

pub(crate) fn latest_write(payload: String, records: Vec<StoreRecord>) -> LatestWrite {
    LatestWrite(nanocode_sync::Atom::new(Latest::Open {
        payload: Arc::from(payload),
        keys: records.iter().map(|record| record.key.clone()).collect(),
        records: records.into_iter().collect(),
    }))
}

struct StoreRequest {
    command: Command,
    span: Span,
    queued: Instant,
}

#[derive(Clone)]
pub struct SharedStore {
    commands: mpsc::UnboundedSender<StoreRequest>,
    colocation: Option<Arc<dyn crate::Colocation>>,
    children: Option<Arc<dyn crate::ChildScopes>>,
    facts: Option<Arc<dyn crate::FactLogs>>,
    facts_only: bool,
    owned_by_caller: bool,
    batches_companion_acquisition: bool,
    supports_events: bool,
    supports_summaries: bool,
    pub(crate) terminal_receipt_limit: Option<usize>,
    pub(crate) logged_prompts: bool,
    pub(crate) deferred_start: bool,
    pub(crate) payload_memo: Option<Arc<crate::payload_memo::PayloadMemo>>,
    pub(crate) kept_checkpoints: Option<Arc<crate::kept_checkpoints::KeptCheckpoints>>,
    pools: Arc<crate::pool::Pools>,
    pub(crate) sessions: Arc<crate::session::Sessions>,
    readers: Option<Arc<dyn crate::StoreHandles>>,
    budgeted: Option<Arc<dyn crate::MemoryBudgeted>>,
    pub(crate) memory_budget: nanocode_sync::Budget,
}

#[derive(Clone, Debug)]
pub(crate) struct WeakSharedStore(mpsc::WeakUnboundedSender<StoreRequest>);

impl WeakSharedStore {
    pub(crate) fn is(&self, store: &SharedStore) -> bool {
        self.0
            .upgrade()
            .is_some_and(|commands| commands.same_channel(&store.commands))
    }
}

impl SharedStore {
    pub(crate) fn same_store(&self, other: &Self) -> bool {
        self.commands.same_channel(&other.commands)
    }

    pub(crate) fn downgrade(&self) -> WeakSharedStore {
        WeakSharedStore(self.commands.downgrade())
    }

    pub fn new<S>(store: S) -> crate::Result<Self>
    where
        S: StateStore + 'static,
    {
        #[cfg(not(target_family = "wasm"))]
        let batches_companion_acquisition = store.batches_companion_acquisition();
        #[cfg(target_family = "wasm")]
        let batches_companion_acquisition = false;
        let (commands, receiver) = mpsc::unbounded_channel();
        let shared = Self {
            commands,
            colocation: store.colocation(),
            children: store.child_scopes(),
            facts: store.facts(),
            facts_only: store.facts_only(),
            owned_by_caller: store.owned_by_caller(),
            batches_companion_acquisition,
            supports_events: store.supports_events(),
            supports_summaries: store.supports_summaries(),
            terminal_receipt_limit: None,
            logged_prompts: false,
            deferred_start: false,
            payload_memo: None,
            kept_checkpoints: None,
            pools: Arc::default(),
            sessions: Arc::default(),
            readers: store.handles(),
            budgeted: store.memory_budgeted(),
            memory_budget: nanocode_sync::Budget::unbounded(),
        };
        if shared.facts_only {
            let payloads = crate::MemoryStore::new_bounded(64, 128)?;
            let facts = FactsOnly {
                facts: store,
                payloads,
                checked: HashSet::new(),
            };
            spawn_driver(drive_grouped(facts, receiver))?;
        } else if store.concurrent_handle().is_some() {
            spawn_driver(drive_concurrently(store, receiver))?;
        } else if shared.owned_by_caller {
            spawn_owned(drive_grouped(store, receiver))?;
        } else {
            spawn_driver(drive_grouped(store, receiver))?;
        }
        Ok(shared)
    }

    fn enqueue<T>(
        &self,
        span: Span,
        cmd: impl FnOnce(ReplyTx<T>) -> Command,
    ) -> StoreResult<oneshot::Receiver<StoreResult<T>>> {
        let (tx, rx) = oneshot::channel();
        let req = StoreRequest {
            command: cmd(tx),
            span,
            queued: nanocode_platform::now(),
        };
        self.commands.send(req).map_err(|_| stopped())?;
        Ok(rx)
    }

    async fn request<T>(
        &self,
        span: Span,
        cmd: impl FnOnce(ReplyTx<T>) -> Command,
    ) -> StoreResult<T> {
        self.enqueue(span, cmd)?.await.map_err(|_| stopped())?
    }

    fn call<'a, T: Send + 'a>(
        &'a self,
        span: Span,
        cmd: impl FnOnce(ReplyTx<T>) -> Command + Send + 'a,
    ) -> Res<'a, T> {
        Box::pin(self.request(span, cmd))
    }

    async fn acquire_op(
        &self,
        span: Span,
        id: &str,
        owner_id: OwnerId,
        #[cfg(not(target_family = "wasm"))] update: Option<(StoreUpdate, Settle)>,
    ) -> StoreResult<OwnedState> {
        let acquired = self
            .request(span, |result| {
                Command::Work(Work::Acquire(AcquireOp {
                    state_id: id.to_owned(),
                    owner_id,
                    #[cfg(not(target_family = "wasm"))]
                    update,
                    result,
                }))
            })
            .await?;
        self.pools.observe(id, acquired.state.payload.as_deref());
        Ok(acquired)
    }

    fn enqueue_replace(
        &self,
        op: &'static str,
        id: &str,
        owner: &OwnerToken,
        rev: u64,
        body: PendingBody,
    ) -> StoreResult<oneshot::Receiver<StoreResult<u64>>> {
        self.enqueue(state_span(op, id), |tx| {
            replace_op(id, owner, rev, String::new(), Vec::new(), body, tx)
        })
    }

    pub(crate) fn replace_latest(
        &self,
        state_id: &str,
        owner: &OwnerToken,
        expected_revision: u64,
        write: Arc<LatestWrite>,
    ) -> Result<oneshot::Receiver<Result<u64, StoreError>>, StoreError> {
        let body = PendingBody::Latest(write);
        self.enqueue_replace("replace_latest", state_id, owner, expected_revision, body)
    }

    pub(crate) fn replace_deferred(
        &self,
        state_id: &str,
        owner: &OwnerToken,
        expected_revision: u64,
        content: DeferredContent,
    ) -> Result<oneshot::Receiver<Result<u64, StoreError>>, StoreError> {
        let body = PendingBody::Deferred(content);
        self.enqueue_replace("replace_deferred", state_id, owner, expected_revision, body)
    }

    pub(crate) fn loading(&self, state_id: &str) -> crate::Loading {
        self.budgeted
            .as_ref()
            .map_or_else(crate::Loading::default, |b| b.loading(state_id))
    }

    pub(crate) async fn loaded(&self, state_id: &str) {
        if let Some(budgeted) = &self.budgeted {
            budgeted.loaded(state_id).await;
        }
    }

    pub(crate) fn set_memory_budget(&mut self, budget: nanocode_sync::Budget) {
        if let Some(budgeted) = &self.budgeted {
            budgeted.set_memory_budget(budget.clone());
        }
        self.memory_budget = budget;
    }

    pub(crate) async fn spawned(&self, state_id: &str) -> Result<(), StoreError> {
        let Some(children) = &self.children else {
            return Ok(());
        };
        let place = children.spawn(state_id).await?;
        nanocode_trace::event!(target: "nc_metrics", nanocode_trace::Level::INFO, {
            monotonic_counter.nc.durability.children_spawned = 1_u64,
            own = place == crate::ChildPlace::Own
        });
        Ok(())
    }

    #[must_use]
    pub fn held_bytes(&self) -> usize {
        let sessions = self.sessions.update(|sessions| {
            sessions
                .iter()
                .map(|(state_id, live)| state_id.len() + live.held_bytes())
                .sum::<usize>()
        });
        let memo = self
            .payload_memo
            .as_deref()
            .map_or(0, crate::payload_memo::PayloadMemo::held_bytes);
        let kept = self
            .kept_checkpoints
            .as_deref()
            .map_or(0, crate::kept_checkpoints::KeptCheckpoints::held_bytes);
        sessions + memo + kept
    }

    pub fn adopt(&self, state_id: &str, root: &str) {
        self.pools.adopt(state_id, root);
    }

    pub async fn pool(&self, state_id: &str, records: Vec<StoreRecord>) -> Result<(), StoreError> {
        match self.pools.of(state_id) {
            Some(pool) => pool.ensure(self, records).await,
            None => Err(StoreError::NotCommitted(format!(
                "state {state_id} is a record pool and has none of its own"
            ))),
        }
    }

    async fn stored_records(
        &self,
        id: &str,
        keys: &[String],
    ) -> StoreResult<Vec<Option<Arc<str>>>> {
        let span = info_span!(
            "durability.store",
            operation = "read_records",
            state.id = id,
            record.count = keys.len(),
            queue.duration_ms = Empty
        );
        if let Some(readers) = &self.readers {
            return readers
                .handle()
                .read_shared_records(id, keys)
                .instrument(span)
                .await;
        }
        self.request(span, |tx| {
            Command::ReadRecords(id.to_owned(), keys.to_vec(), tx)
        })
        .await
    }

    async fn pooled_records(
        &self,
        id: &str,
        keys: &[String],
    ) -> StoreResult<Vec<Option<Arc<str>>>> {
        let Some(pool) = self.pools.of(id) else {
            return self.stored_records(id, keys).await;
        };
        let mut values = pool.held(keys);
        let wanted: Vec<_> = keys
            .iter()
            .zip(&values)
            .filter_map(|(key, value)| value.is_none().then(|| key.clone()))
            .collect();
        if wanted.is_empty() {
            return Ok(values);
        }
        let mut stored = self.stored_records(id, &wanted).await?.into_iter();
        for value in values.iter_mut().filter(|value| value.is_none()) {
            *value = stored.next().flatten();
        }
        pool.fill(self, keys, &mut values).await?;
        Ok(values)
    }
}

fn op_span(operation: &'static str) -> Span {
    info_span!(
        "durability.store",
        operation = operation,
        queue.duration_ms = Empty
    )
}

fn state_span(operation: &'static str, id: &str) -> Span {
    info_span!(
        "durability.store",
        operation = operation,
        state.id = id,
        queue.duration_ms = Empty
    )
}

fn limit_span(operation: &'static str, limit: usize) -> Span {
    info_span!(
        "durability.store",
        operation = operation,
        state.limit = limit,
        queue.duration_ms = Empty
    )
}

fn record_queue_delay(span: &Span, queued: Instant) {
    let ms = nanocode_platform::now()
        .saturating_duration_since(queued)
        .as_secs_f64()
        * 1_000.0;
    span.record("queue.duration_ms", ms);
}

fn owned_records(values: Vec<Option<Arc<str>>>) -> Vec<Option<String>> {
    values
        .into_iter()
        .map(|v| v.map(|v| v.to_string()))
        .collect()
}

fn short_group(kind: &str, got: usize, expected: usize) -> StoreError {
    StoreError::Backend(format!(
        "durability store answered {got} of {expected} grouped {kind}"
    ))
}

fn spawn_run(
    mut handle: Box<dyn StateStore>,
    request: StoreRequest,
    finished: &mpsc::UnboundedSender<Vec<String>>,
    states: Vec<String>,
) {
    let completion = Completion(finished.clone(), states);
    spawn_operation(async move {
        run(&mut *handle, request).await;
        drop(completion);
    });
}

async fn drive_grouped<S: StateStore>(
    mut store: S,
    mut receiver: mpsc::UnboundedReceiver<StoreRequest>,
) {
    let (finished, mut completions) = mpsc::unbounded_channel();
    let (mut operations, mut groups, mut barriers, mut scanned) =
        (0_usize, 0_usize, 0_usize, 0_usize);
    let (mut queued, mut forming, mut open) = (VecDeque::<StoreRequest>::new(), Vec::new(), true);
    let (mut states, mut in_flight, mut skipped) = (HashSet::new(), HashSet::new(), HashSet::new());
    let mut held = HashMap::<String, Grouped>::new();
    let writers = store.group_writers().max(1);
    loop {
        while let Some(request) = queued.get(scanned) {
            let Some(state) = command_state(&request.command) else {
                break;
            };
            if states.contains(state) || held.contains_key(state) || skipped.contains(state) {
                skipped.insert(state.to_owned());
                scanned += 1;
                continue;
            }
            let Some(request) = queued.remove(scanned) else {
                break;
            };
            let Command::Work(mut work) = request.command else {
                unreachable!();
            };
            work.materialize_latest();
            if groups > 0 {
                work.prefetch();
            }
            let state = work.state_id().to_owned();
            let grouped = (work, request.span, request.queued);
            if in_flight.contains(&state) {
                held.insert(state, grouped);
            } else {
                states.insert(state);
                forming.push(grouped);
            }
        }
        if groups < writers && !forming.is_empty() {
            let take = forming.len().div_ceil(writers);
            let group: Vec<Grouped> = forming.drain(..take).collect();
            let group_states: Vec<String> = group
                .iter()
                .map(|(w, _, _)| w.state_id().to_owned())
                .collect();
            for state in &group_states {
                states.remove(state);
            }
            if let Some(mut handle) = store.pipeline_handle() {
                groups += 1;
                assert!(
                    groups <= writers,
                    "grouped writers never exceed the store's"
                );
                for state in &group_states {
                    assert!(
                        in_flight.insert(state.clone()),
                        "two in-flight groups never write one state"
                    );
                }
                let completion = Completion(finished.clone(), group_states);
                spawn_operation(async move {
                    run_grouped(&mut *handle, group).await;
                    drop(completion);
                });
            } else {
                run_grouped(&mut store, group).await;
                scanned = 0;
                skipped.clear();
            }
            continue;
        }
        if groups == 0
            && forming.is_empty()
            && operations == 0
            && queued
                .front()
                .is_some_and(|r| command_state(&r.command).is_none())
            && let Some(request) = queued.pop_front()
        {
            assert!(barriers > 0, "a queued read is counted as a barrier");
            barriers -= 1;
            scanned = 0;
            skipped.clear();
            run(&mut store, request).await;
            continue;
        }
        if !open
            && operations == 0
            && groups == 0
            && queued.is_empty()
            && forming.is_empty()
            && held.is_empty()
        {
            break;
        }
        if queued.is_empty() {
            queued.shrink_to_fit();
        }
        if forming.is_empty() {
            forming.shrink_to_fit();
        }
        nanocode_sync::select! {
            Some(completed) = completions.recv(), if operations + groups > 0 => {
                if completed.is_empty() {
                    assert!(operations > 0, "a finished operation was counted as running");
                    operations -= 1;
                } else {
                    assert!(groups > 0, "a finished group was counted as running");
                    groups -= 1;
                    for state in completed {
                        assert!(in_flight.remove(&state), "a finished group's states were in flight");
                        if let Some(grouped) = held.remove(&state) {
                            states.insert(state);
                            forming.push(grouped);
                        }
                    }
                    scanned = 0;
                    skipped.clear();
                }
            }
            request = receiver.recv(), if open => match request {
                Some(mut request) => loop {
                    let write = command_state(&request.command).is_some();
                    let pipelined = !write
                        && barriers == 0
                        && !matches!(request.command, Command::Flush(_));
                    if let Some(handle) = pipelined.then(|| store.pipeline_handle()).flatten() {
                        operations += 1;
                        spawn_run(handle, request, &finished, Vec::new());
                    } else {
                        barriers += usize::from(!write);
                        queued.push_back(request);
                    }
                    let Ok(next) = receiver.try_recv() else {
                        break;
                    };
                    request = next;
                },
                None => open = false,
            },
        }
    }
}

fn command_state(command: &Command) -> Option<&str> {
    match command {
        Command::Work(work) => Some(work.state_id()),
        _ => None,
    }
}

#[inline(never)]
fn run_grouped<'a>(
    store: &'a mut dyn StateStore,
    mut group: Vec<Grouped>,
) -> crate::format::FormatFuture<'a, ()> {
    Box::pin(async move {
        if group.len() == 1 {
            if let Some((work, span, queued)) = group.pop() {
                let req = StoreRequest {
                    command: Command::Work(work),
                    span,
                    queued,
                };
                run(store, req).await;
            }
        } else if !group.is_empty() {
            run_group(store, group).await;
        }
    })
}

struct Completion(mpsc::UnboundedSender<Vec<String>>, Vec<String>);

impl Drop for Completion {
    fn drop(&mut self) {
        let _ = self.0.send(std::mem::take(&mut self.1));
    }
}

async fn drive_concurrently<S: StateStore>(
    store: S,
    mut receiver: mpsc::UnboundedReceiver<StoreRequest>,
) {
    let (finished, mut completions) = mpsc::unbounded_channel();
    let mut driver = Concurrent {
        store,
        finished,
        in_flight: 0,
        held: BTreeMap::new(),
    };
    loop {
        let request = nanocode_sync::select! {
            Some(completed) = completions.recv(), if driver.in_flight > 0 => {
                driver.completed(completed);
                continue;
            }
            request = receiver.recv() => match request {
                Some(request) => request,
                None => break,
            },
        };
        let handle = (!matches!(request.command, Command::Flush(_)))
            .then(|| driver.store.concurrent_handle())
            .flatten();
        let Some(handle) = handle else {
            while driver.in_flight > 0
                && let Some(done) = completions.recv().await
            {
                driver.completed(done);
            }
            run(&mut driver.store, request).await;
            continue;
        };
        if let Some(state_id) = command_state(&request.command) {
            if let Some(waiting) = driver.held.get_mut(state_id) {
                waiting.push_back(request);
                continue;
            }
            driver.held.insert(state_id.to_owned(), VecDeque::new());
        }
        driver.start(handle, request);
    }
}

struct Concurrent<S> {
    store: S,
    finished: mpsc::UnboundedSender<Vec<String>>,
    in_flight: usize,
    held: BTreeMap<String, VecDeque<StoreRequest>>,
}

impl<S: StateStore> Concurrent<S> {
    fn start(&mut self, handle: Box<dyn StateStore>, request: StoreRequest) {
        let states = command_state(&request.command)
            .map(str::to_owned)
            .into_iter()
            .collect();
        self.in_flight += 1;
        spawn_run(handle, request, &self.finished, states);
    }

    fn completed(&mut self, states: Vec<String>) {
        assert!(
            self.in_flight > 0,
            "a completion follows a started operation"
        );
        self.in_flight -= 1;
        for state_id in states {
            let waiting = self
                .held
                .get_mut(&state_id)
                .expect("a state's write in flight keeps its queue until it completes");
            let Some(request) = waiting.pop_front() else {
                self.held.remove(&state_id);
                continue;
            };
            let handle = self
                .store
                .concurrent_handle()
                .expect("a store that gave a concurrent handle gives one for every operation");
            self.start(handle, request);
        }
    }
}

enum Reply {
    Replace(ReplyTx<u64>),
    Commit(ReplyTx<Committed>),
    #[cfg(not(target_family = "wasm"))]
    Acquired {
        result: ReplyTx<OwnedState>,
        owned: OwnedState,
        payload: String,
    },
}

impl Reply {
    fn send(self, result: StoreResult<Committed>) {
        match self {
            Self::Replace(tx) => _ = tx.send(result.map(|c| c.revision)),
            Self::Commit(tx) => _ = tx.send(result),
            #[cfg(not(target_family = "wasm"))]
            Self::Acquired {
                result: tx,
                mut owned,
                payload,
            } => {
                _ = tx.send(match result {
                    Ok(committed) => {
                        owned.state = StoredState {
                            revision: committed.revision,
                            payload: Some(payload),
                        };
                        Ok(owned)
                    }
                    Err(error) => Err(updated_after_acquiring(error)),
                });
            }
        }
    }
}

#[cfg(not(target_family = "wasm"))]
fn updated_after_acquiring(error: StoreError) -> StoreError {
    StoreError::Backend(format!(
        "state update failed after acquiring its owner: {error}"
    ))
}

enum PendingBody {
    Ready,
    Latest(Arc<LatestWrite>),
    Deferred(DeferredContent),
}

struct WriteOp {
    commit: OwnedCommit,
    body: PendingBody,
    reply: Reply,
}

impl WriteOp {
    fn take_deferred(&mut self) -> Option<DeferredContent> {
        match std::mem::replace(&mut self.body, PendingBody::Ready) {
            PendingBody::Deferred(content) => Some(content),
            PendingBody::Latest(write) => {
                (self.commit.payload, self.commit.records) = write.take();
                None
            }
            PendingBody::Ready => None,
        }
    }
}

fn plain_commit(
    state_id: String,
    owner: OwnerToken,
    expected_revision: u64,
    payload: String,
    records: Vec<StoreRecord>,
    settle: Settle,
) -> OwnedCommit {
    OwnedCommit {
        state_id,
        owner,
        expected_revision,
        payload,
        records,
        events: Vec::new(),
        summary: SummaryUpdate::Unchanged,
        settle,
    }
}

fn replace_op(
    id: &str,
    owner: &OwnerToken,
    rev: u64,
    payload: String,
    records: Vec<StoreRecord>,
    body: PendingBody,
    tx: ReplyTx<u64>,
) -> Command {
    let commit = plain_commit(
        id.to_owned(),
        owner.clone(),
        rev,
        payload,
        records,
        Settle::Durable,
    );
    Command::Work(Work::Write(WriteOp {
        commit,
        body,
        reply: Reply::Replace(tx),
    }))
}

struct AcquireOp {
    state_id: String,
    owner_id: OwnerId,
    #[cfg(not(target_family = "wasm"))]
    update: Option<(StoreUpdate, Settle)>,
    result: ReplyTx<OwnedState>,
}

enum Work {
    Write(WriteOp),
    Acquire(AcquireOp),
}

impl Work {
    fn state_id(&self) -> &str {
        match self {
            Self::Write(op) => &op.commit.state_id,
            Self::Acquire(op) => &op.state_id,
        }
    }

    fn materialize_latest(&mut self) {
        if let Self::Write(op) = self
            && let PendingBody::Latest(write) = &op.body
        {
            (op.commit.payload, op.commit.records) = write.take();
            op.body = PendingBody::Ready;
        }
    }

    fn prefetch(&mut self) {
        if let Self::Write(op) = self
            && matches!(op.body, PendingBody::Deferred(_))
            && let Some(deferred) = op.take_deferred()
        {
            let (tx, rx) = oneshot::channel();
            spawn_operation(async move { _ = tx.send(deferred.await) });
            op.body =
                PendingBody::Deferred(Box::pin(async move { rx.await.map_err(|_| stopped())? }));
        }
    }
}

async fn resolve_deferred(
    content: Option<DeferredContent>,
) -> Option<Result<(String, Vec<StoreRecord>), StoreError>> {
    match content {
        Some(content) => Some(content.await),
        None => None,
    }
}

#[inline(never)]
fn run_group<'a>(
    store: &'a mut dyn StateStore,
    group: Vec<Grouped>,
) -> crate::format::FormatFuture<'a, ()> {
    Box::pin(async move {
        let mut writes = Vec::with_capacity(group.len());
        let (mut acquisitions, mut owners) = (Vec::new(), Vec::new());
        for (work, span, queued) in group {
            record_queue_delay(&span, queued);
            match work {
                Work::Write(op) => writes.push(op),
                Work::Acquire(op) => {
                    owners.push((op.state_id.clone(), op.owner_id.clone()));
                    acquisitions.push(op);
                }
            }
        }
        let deferred: Vec<_> = writes.iter_mut().map(WriteOp::take_deferred).collect();
        let mut futs = Vec::with_capacity(deferred.len());
        for content in deferred {
            futs.push(resolve_deferred(content));
        }
        let contents = nanocode_sync::join_in_order(futs);
        let count = owners.len();
        let acquired = async {
            if owners.is_empty() {
                return Vec::new();
            }
            let span = info_span!("durability.store.acquire_group", acquire.count = count);
            store.acquire_many(owners).instrument(span).await
        };
        let (contents, mut acquired) = nanocode_sync::future::join(contents, acquired).await;
        if acquired.len() != count {
            let err = short_group("acquisitions", acquired.len(), count);
            acquired = (0..count).map(|_| Err(err.clone())).collect();
        }
        let (mut commits, mut replies) = (
            Vec::with_capacity(writes.len()),
            Vec::with_capacity(writes.len()),
        );
        for (mut op, content) in writes.into_iter().zip(contents) {
            match content {
                Some(Ok((payload, records))) => {
                    (op.commit.payload, op.commit.records) = (payload, records);
                }
                Some(Err(err)) => {
                    op.reply.send(Err(err));
                    continue;
                }
                None => {}
            }
            commits.push(op.commit);
            replies.push(op.reply);
        }
        for (acq, owned) in acquisitions.into_iter().zip(acquired) {
            let owned = match owned {
                Ok(owned) => owned,
                Err(err) => {
                    _ = acq.result.send(Err(err));
                    continue;
                }
            };
            #[cfg(not(target_family = "wasm"))]
            if let Some((update, settle)) = acq.update {
                match update(&owned.state) {
                    Ok(Some(rep)) => {
                        commits.push(plain_commit(
                            acq.state_id,
                            owned.owner.clone(),
                            owned.state.revision,
                            rep.payload.clone(),
                            rep.records,
                            settle,
                        ));
                        replies.push(Reply::Acquired {
                            result: acq.result,
                            owned,
                            payload: rep.payload,
                        });
                    }
                    Ok(None) => _ = acq.result.send(Ok(owned)),
                    Err(err) => _ = acq.result.send(Err(updated_after_acquiring(err))),
                }
                continue;
            }
            _ = acq.result.send(Ok(owned));
        }
        let count = commits.len();
        assert_eq!(
            replies.len(),
            count,
            "every grouped commit has one answer waiting"
        );
        if count == 0 {
            return;
        }
        let span = info_span!("durability.store.group", commit.count = count);
        let results = store.commit_many(commits).instrument(span).await;
        if results.len() != count {
            let err = short_group("commits", results.len(), count);
            replies.into_iter().for_each(|r| r.send(Err(err.clone())));
            return;
        }
        for (reply, result) in replies.into_iter().zip(results) {
            reply.send(result);
        }
    })
}

#[inline(never)]
fn run<'a>(
    store: &'a mut dyn StateStore,
    request: StoreRequest,
) -> crate::format::FormatFuture<'a, ()> {
    Box::pin(async move {
        let StoreRequest {
            command,
            span,
            queued,
        } = request;
        record_queue_delay(&span, queued);
        async {
            match command {
                Command::Work(Work::Write(mut op)) => {
                    match op.body {
                        PendingBody::Ready => {}
                        PendingBody::Latest(w) => (op.commit.payload, op.commit.records) = w.take(),
                        PendingBody::Deferred(content) => match content.await {
                            Ok((p, r)) => (op.commit.payload, op.commit.records) = (p, r),
                            Err(err) => return op.reply.send(Err(err)),
                        },
                    }
                    let c = &op.commit;
                    match op.reply {
                        Reply::Replace(tx) => {
                            let r = store
                                .replace(
                                    &c.state_id,
                                    &c.owner,
                                    c.expected_revision,
                                    &c.payload,
                                    &c.records,
                                )
                                .await;
                            _ = tx.send(r);
                        }
                        Reply::Commit(tx) => {
                            let r = store
                                .commit(&c.state_id, &c.owner, c.expected_revision, c.commit())
                                .await;
                            _ = tx.send(r);
                        }
                        #[cfg(not(target_family = "wasm"))]
                        Reply::Acquired { .. } => unreachable!(),
                    }
                }
                Command::Work(Work::Acquire(op)) => {
                    #[cfg(not(target_family = "wasm"))]
                    let acquired = match op.update {
                        Some((u, s)) => {
                            store
                                .acquire_with_settle(&op.state_id, op.owner_id, u, s)
                                .await
                        }
                        None => store.acquire(&op.state_id, op.owner_id).await,
                    };
                    #[cfg(target_family = "wasm")]
                    let acquired = store.acquire(&op.state_id, op.owner_id).await;
                    _ = op.result.send(acquired);
                }
                Command::ReadRecords(id, k, tx) => {
                    _ = tx.send(store.read_shared_records(&id, &k).await)
                }
                #[cfg(not(target_family = "wasm"))]
                Command::AcquireWithCompanion(id, o, u, cid, co, tx) => {
                    _ = tx.send(store.acquire_with_companion(&id, o, u, &cid, co).await);
                }
                Command::Peek(id, tx) => _ = tx.send(store.peek(&id).await),
                Command::Owner(id, tx) => _ = tx.send(store.owner(&id).await),
                Command::CollectUnreachable(id, tx) => {
                    _ = tx.send(store.collect_unreachable(&id).await)
                }
                Command::PutRecords(id, r, tx) => _ = tx.send(store.put_records(&id, &r).await),
                Command::ListStates(n, tx) => _ = tx.send(store.list_states(n).await),
                Command::ListRecords(id, tx) => _ = tx.send(store.list_records(&id).await),
                Command::ListSummaries(n, tx) => _ = tx.send(store.list_summaries(n).await),
                Command::NewestSummaries(s, n, k, tx) => {
                    _ = tx.send(store.newest_summaries(s, n, k).await)
                }
                Command::ListBriefs(s, n, k, tx) => _ = tx.send(store.list_briefs(s, n, k).await),
                Command::RememberSummaries(s, tx) => _ = tx.send(store.remember_summaries(s).await),
                Command::DeleteSession(id, tx) => _ = tx.send(store.delete_session(&id).await),
                Command::ReadSummary(id, tx) => _ = tx.send(store.read_summary(&id).await),
                Command::Flush(tx) => _ = tx.send(store.flush().await),
            }
        }
        .instrument(span)
        .await;
    })
}

impl StateStore for SharedStore {
    fn delete_session<'a>(&'a mut self, id: &'a str) -> Res<'a, bool> {
        let span = op_span("delete_session");
        Box::pin(async move {
            let deleted = self
                .request(span, |tx| Command::DeleteSession(id.to_owned(), tx))
                .await?;
            self.sessions.remove_if(id, |_| true);
            if let Some(kept) = &self.kept_checkpoints {
                let _ = kept.take(id);
            }
            Ok(deleted)
        })
    }

    fn flush(&mut self) -> Res<'_, ()> {
        self.call(op_span("flush"), Command::Flush)
    }

    fn colocation(&self) -> Option<Arc<dyn crate::Colocation>> {
        self.colocation.clone()
    }

    fn child_scopes(&self) -> Option<Arc<dyn crate::ChildScopes>> {
        self.children.clone()
    }

    fn facts(&self) -> Option<Arc<dyn crate::FactLogs>> {
        self.facts.clone()
    }

    fn facts_only(&self) -> bool {
        self.facts_only && !crate::sim::mutated(crate::sim::Mutation::FactsOnlyHidden)
    }

    fn owned_by_caller(&self) -> bool {
        self.owned_by_caller
    }

    fn batches_companion_acquisition(&self) -> bool {
        self.batches_companion_acquisition
    }

    fn supports_events(&self) -> bool {
        self.supports_events
    }

    fn supports_summaries(&self) -> bool {
        self.supports_summaries
    }

    fn commit<'a>(
        &'a mut self,
        id: &'a str,
        owner: &'a OwnerToken,
        rev: u64,
        commit: StateCommit<'a>,
    ) -> Res<'a, Committed> {
        let span = info_span!(
            "durability.store",
            operation = "commit",
            state.id = id,
            payload.bytes = commit.payload.len(),
            record.count = commit.records.len(),
            event.count = commit.events.len(),
            queue.duration_ms = Empty
        );
        self.call(span, move |tx| {
            Command::Work(Work::Write(WriteOp {
                commit: OwnedCommit {
                    state_id: id.to_owned(),
                    owner: owner.clone(),
                    expected_revision: rev,
                    payload: commit.payload.to_owned(),
                    records: commit.records.to_vec(),
                    events: commit.events.to_vec(),
                    summary: commit.summary.clone(),
                    settle: commit.settle,
                },
                body: PendingBody::Ready,
                reply: Reply::Commit(tx),
            }))
        })
    }

    #[cfg(not(target_family = "wasm"))]
    fn acquire_with<'a>(
        &'a mut self,
        id: &'a str,
        o: OwnerId,
        u: StoreUpdate,
    ) -> Res<'a, OwnedState> {
        self.acquire_with_settle(id, o, u, Settle::Durable)
    }

    #[cfg(not(target_family = "wasm"))]
    fn acquire_with_settle<'a>(
        &'a mut self,
        id: &'a str,
        owner_id: OwnerId,
        update: StoreUpdate,
        settle: Settle,
    ) -> Res<'a, OwnedState> {
        let span = state_span("acquire_with", id);
        Box::pin(self.acquire_op(span, id, owner_id, Some((update, settle))))
    }

    #[cfg(not(target_family = "wasm"))]
    fn acquire_with_companion<'a>(
        &'a mut self,
        id: &'a str,
        owner_id: OwnerId,
        update: StoreUpdate,
        cid: &'a str,
        cowner: OwnerId,
    ) -> Res<'a, (OwnedState, OwnedState)> {
        let span = info_span!(
            "durability.store",
            operation = "acquire_with_companion",
            state.id = id,
            companion.id = cid,
            queue.duration_ms = Empty
        );
        Box::pin(async move {
            let (acquired, companion) = self
                .request(span, |tx| {
                    Command::AcquireWithCompanion(
                        id.to_owned(),
                        owner_id,
                        update,
                        cid.to_owned(),
                        cowner,
                        tx,
                    )
                })
                .await?;
            self.pools.observe(id, acquired.state.payload.as_deref());
            Ok((acquired, companion))
        })
    }

    fn read_records<'a>(
        &'a mut self,
        id: &'a str,
        keys: &'a [String],
    ) -> Res<'a, Vec<Option<String>>> {
        Box::pin(async move { Ok(owned_records(self.pooled_records(id, keys).await?)) })
    }

    fn read_shared_records<'a>(
        &'a mut self,
        id: &'a str,
        keys: &'a [String],
    ) -> Res<'a, Vec<Option<Arc<str>>>> {
        Box::pin(self.pooled_records(id, keys))
    }

    fn read_record<'a>(&'a mut self, id: &'a str, key: &'a str) -> Res<'a, Option<String>> {
        Box::pin(async move {
            Ok(self
                .pooled_records(id, &[key.to_owned()])
                .await?
                .pop()
                .flatten()
                .map(|v| v.to_string()))
        })
    }

    fn acquire<'a>(&'a mut self, id: &'a str, owner_id: OwnerId) -> Res<'a, OwnedState> {
        let span = state_span("acquire", id);
        #[cfg(not(target_family = "wasm"))]
        return Box::pin(self.acquire_op(span, id, owner_id, None));
        #[cfg(target_family = "wasm")]
        Box::pin(self.acquire_op(span, id, owner_id))
    }

    fn replace<'a>(
        &'a mut self,
        id: &'a str,
        owner: &'a OwnerToken,
        rev: u64,
        payload: &'a str,
        records: &'a [StoreRecord],
    ) -> Res<'a, u64> {
        let span = info_span!(
            "durability.store",
            operation = "replace",
            state.id = id,
            payload.bytes = payload.len(),
            record.count = records.len(),
            queue.duration_ms = Empty
        );
        self.call(span, move |tx| {
            let (p, r) = (payload.to_owned(), records.to_vec());
            replace_op(id, owner, rev, p, r, PendingBody::Ready, tx)
        })
    }

    fn peek<'a>(&'a mut self, id: &'a str) -> Res<'a, StoredState> {
        let span = state_span("peek", id);
        Box::pin(async move {
            let stored = match &self.readers {
                Some(readers) => readers.handle().peek(id).instrument(span).await?,
                None => {
                    self.request(span, |tx| Command::Peek(id.to_owned(), tx))
                        .await?
                }
            };
            self.pools.observe(id, stored.payload.as_deref());
            Ok(stored)
        })
    }

    fn put_records<'a>(&'a mut self, id: &'a str, records: &'a [StoreRecord]) -> Res<'a, bool> {
        self.call(state_span("put_records", id), move |tx| {
            Command::PutRecords(id.to_owned(), records.to_vec(), tx)
        })
    }

    fn collect_unreachable<'a>(&'a mut self, id: &'a str) -> Res<'a, ()> {
        self.call(state_span("collect_unreachable", id), move |tx| {
            Command::CollectUnreachable(id.to_owned(), tx)
        })
    }

    fn owner<'a>(&'a mut self, id: &'a str) -> Res<'a, Option<OwnerToken>> {
        self.call(state_span("owner", id), move |tx| {
            Command::Owner(id.to_owned(), tx)
        })
    }

    fn list_states<'a>(&'a mut self, limit: usize) -> Res<'a, Vec<String>> {
        self.call(limit_span("list_states", limit), move |tx| {
            Command::ListStates(limit, tx)
        })
    }

    fn list_records<'a>(&'a mut self, id: &'a str) -> Res<'a, Vec<String>> {
        self.call(state_span("list_records", id), move |tx| {
            Command::ListRecords(id.to_owned(), tx)
        })
    }

    fn list_summaries<'a>(&'a mut self, limit: usize) -> Res<'a, Option<Vec<ListedState>>> {
        self.call(limit_span("list_summaries", limit), move |tx| {
            Command::ListSummaries(limit, tx)
        })
    }

    fn newest_summaries<'a>(
        &'a mut self,
        scope: String,
        limit: usize,
        keep: SummaryFilter,
    ) -> Res<'a, Option<Vec<ListedState>>> {
        self.call(limit_span("newest_summaries", limit), move |tx| {
            Command::NewestSummaries(scope, limit, keep, tx)
        })
    }

    fn list_briefs<'a>(
        &'a mut self,
        scope: Option<String>,
        limit: usize,
        keep: BriefFilter,
    ) -> Res<'a, Option<Vec<BriefState>>> {
        self.call(limit_span("list_briefs", limit), move |tx| {
            Command::ListBriefs(scope, limit, keep, tx)
        })
    }

    fn remember_summaries<'a>(&'a mut self, summaries: Vec<KnownSummary>) -> Res<'a, ()> {
        let span = info_span!(
            "durability.store",
            operation = "remember_summaries",
            state.count = summaries.len(),
            queue.duration_ms = Empty
        );
        self.call(span, move |tx| Command::RememberSummaries(summaries, tx))
    }

    fn read_summary<'a>(&'a mut self, id: &'a str) -> Res<'a, Option<StateSummary>> {
        self.call(op_span("read_summary"), move |tx| {
            Command::ReadSummary(id.to_owned(), tx)
        })
    }
}

enum ReadCommand {
    State(String, ReplyTx<StoredState>),
    Records(String, Vec<String>, ReplyTx<Vec<Option<Arc<str>>>>),
    Events(String, EventRange, ReplyTx<EventPage>),
    States(StateQuery, ReplyTx<StatePage>),
    Hits(EventQuery, ReplyTx<EventHits>),
}

#[derive(Clone)]
pub(crate) struct SharedReader {
    commands: mpsc::Sender<ReadCommand>,
}

impl SharedReader {
    pub(crate) fn new<R>(mut reader: R) -> crate::Result<Self>
    where
        R: StateReader + 'static,
    {
        let (commands, mut receiver) = mpsc::channel(COMMAND_CAPACITY);
        spawn_driver(async move {
            while let Some(command) = receiver.recv().await {
                match command {
                    ReadCommand::State(id, tx) => _ = tx.send(reader.read_state(&id).await),
                    ReadCommand::Records(id, k, tx) => {
                        _ = tx.send(reader.read_shared_records(&id, &k).await);
                    }
                    ReadCommand::Events(id, r, tx) => {
                        _ = tx.send(reader.read_events(&id, &r).await)
                    }
                    ReadCommand::States(q, tx) => _ = tx.send(reader.query_states(&q).await),
                    ReadCommand::Hits(q, tx) => _ = tx.send(reader.query_events(&q).await),
                }
            }
        })?;
        Ok(Self { commands })
    }

    fn call<'a, T: Send + 'a>(
        &'a self,
        cmd: impl FnOnce(ReplyTx<T>) -> ReadCommand + Send + 'a,
    ) -> Res<'a, T> {
        Box::pin(async move {
            let (tx, rx) = oneshot::channel();
            self.commands.send(cmd(tx)).await.map_err(|_| stopped())?;
            rx.await.map_err(|_| stopped())?
        })
    }
}

impl StateReader for SharedReader {
    fn read_state<'a>(&'a mut self, id: &'a str) -> Res<'a, StoredState> {
        self.call(move |tx| ReadCommand::State(id.to_owned(), tx))
    }

    fn read_records<'a>(
        &'a mut self,
        id: &'a str,
        keys: &'a [String],
    ) -> Res<'a, Vec<Option<String>>> {
        Box::pin(async move { Ok(owned_records(self.read_shared_records(id, keys).await?)) })
    }

    fn read_shared_records<'a>(
        &'a mut self,
        id: &'a str,
        keys: &'a [String],
    ) -> Res<'a, Vec<Option<Arc<str>>>> {
        self.call(move |tx| ReadCommand::Records(id.to_owned(), keys.to_vec(), tx))
    }

    fn read_events<'a>(&'a mut self, id: &'a str, range: &'a EventRange) -> Res<'a, EventPage> {
        self.call(move |tx| ReadCommand::Events(id.to_owned(), range.clone(), tx))
    }

    fn query_states<'a>(&'a mut self, query: &'a StateQuery) -> Res<'a, StatePage> {
        self.call(move |tx| ReadCommand::States(query.clone(), tx))
    }

    fn query_events<'a>(&'a mut self, query: &'a EventQuery) -> Res<'a, EventHits> {
        self.call(move |tx| ReadCommand::Hits(query.clone(), tx))
    }
}

fn stopped() -> StoreError {
    StoreError::Backend("shared durability store stopped".to_owned())
}

#[cfg(not(target_family = "wasm"))]
static RUNTIME: std::sync::OnceLock<Option<nanocode_executor::Handle>> = std::sync::OnceLock::new();

#[cfg(not(target_family = "wasm"))]
pub fn drive_on(runtime: nanocode_executor::Handle) -> Result<(), nanocode_executor::Handle> {
    RUNTIME
        .set(Some(runtime))
        .map_err(|runtime| runtime.expect("drive_on sets a runtime"))
}

#[cfg(not(target_family = "wasm"))]
pub(crate) fn spawn_driver(driver: impl Future<Output = ()> + Send + 'static) -> crate::Result<()> {
    if let Some(host) = nanocode_platform::host() {
        host.spawn(Box::pin(driver));
        return Ok(());
    }
    if let Some(Some(runtime)) = RUNTIME.get() {
        drop(nanocode_platform::spawn_on(runtime, driver));
        return Ok(());
    }
    if let Ok(current) = nanocode_executor::Handle::try_current() {
        drop(nanocode_platform::spawn_on(&current, driver));
        return Ok(());
    }
    let runtime = RUNTIME
        .get_or_init(|| {
            let runtime = nanocode_executor::Builder::new_current_thread()
                .enable_all()
                .drive_reactor(false)
                .build()
                .ok()?;
            let handle = runtime.handle().clone();
            drop(
                std::thread::Builder::new()
                    .name("nanocode-durability-store".into())
                    .spawn(move || runtime.block_on(std::future::pending::<()>())),
            );
            Some(handle)
        })
        .as_ref()
        .ok_or(Error::RuntimeUnavailable)?;
    drop(nanocode_platform::spawn_on(runtime, driver));
    Ok(())
}

#[cfg(not(target_family = "wasm"))]
pub(crate) fn spawn_owned(driver: impl Future<Output = ()> + Send + 'static) -> crate::Result<()> {
    match nanocode_platform::Handle::try_current() {
        Ok(runtime) => {
            runtime.spawn(driver);
            Ok(())
        }
        Err(_) => spawn_driver(driver),
    }
}

#[cfg(target_family = "wasm")]
pub(crate) fn spawn_owned(driver: impl Future<Output = ()> + 'static) -> crate::Result<()> {
    spawn_driver(driver)
}

#[cfg(target_family = "wasm")]
pub(crate) fn spawn_driver(driver: impl Future<Output = ()> + 'static) -> crate::Result<()> {
    nanocode_platform::spawn_local(driver);
    Ok(())
}

#[cfg(not(target_family = "wasm"))]
pub(crate) fn spawn_operation(operation: impl Future<Output = ()> + Send + 'static) {
    nanocode_platform::spawn(operation);
}

#[cfg(target_family = "wasm")]
pub(crate) fn spawn_operation(operation: impl Future<Output = ()> + 'static) {
    nanocode_platform::spawn_local(operation);
}

struct FactsOnly<S> {
    facts: S,
    payloads: crate::MemoryStore,
    checked: HashSet<String>,
}

fn restore_error(error: crate::Error) -> StoreError {
    match error {
        crate::Error::Store(error) => error,
        other => StoreError::Backend(format!("restore a session head: {other}")),
    }
}

impl<S: StateStore> FactsOnly<S> {
    async fn restored(&mut self, id: &str) -> StoreResult<()> {
        if self.checked.contains(id) {
            return Ok(());
        }
        if self.payloads.peek(id).await?.payload.is_some() {
            self.checked.insert(id.to_owned());
            return Ok(());
        }
        let Some(summary) = self.facts.read_summary(id).await? else {
            return Ok(());
        };
        let record: crate::SessionRecord = serde_json::from_str(&summary.value)
            .map_err(|err| StoreError::Backend(format!("a session record is invalid: {err}")))?;
        let mut state = crate::DurableState::default();
        state.advance_revision(1).map_err(restore_error)?;
        state.set_session(Some(record));
        let payload = state.checkpoint_payload().map_err(restore_error)?;
        let records = state.stage_records();
        let owned = self.payloads.acquire(id, OwnerId::new()).await?;
        let commit = StateCommit {
            payload: &payload,
            records: &records,
            events: &[],
            summary: &SummaryUpdate::Set(summary),
            settle: Settle::Durable,
        };
        self.payloads.commit(id, &owned.owner, 0, commit).await?;
        self.payloads.release(id, &owned.owner).await?;
        self.checked.insert(id.to_owned());
        Ok(())
    }

    async fn prepare_acquire(&mut self, id: &str) -> StoreResult<()> {
        self.facts.flush().await?;
        self.restored(id).await
    }

    async fn remembered(&mut self, id: &str, summary: &SummaryUpdate) -> StoreResult<()> {
        let summary = match summary {
            SummaryUpdate::Unchanged => return Ok(()),
            SummaryUpdate::Set(summary) => Some(summary.clone()),
            SummaryUpdate::Remove => None,
        };
        let known = KnownSummary {
            state_id: id.to_owned(),
            revision: 0,
            summary,
        };
        self.facts.remember_summaries(vec![known]).await
    }
}

impl<S: StateStore> StateStore for FactsOnly<S> {
    fn delete_session<'a>(&'a mut self, id: &'a str) -> Res<'a, bool> {
        Box::pin(async move {
            let deleted = self.facts.delete_session(id).await?;
            self.checked.remove(id);
            self.payloads.forget_session(id).await?;
            Ok(deleted)
        })
    }

    fn list_summaries<'a>(&'a mut self, limit: usize) -> Res<'a, Option<Vec<ListedState>>> {
        self.facts.list_summaries(limit)
    }

    fn newest_summaries<'a>(
        &'a mut self,
        scope: String,
        limit: usize,
        keep: SummaryFilter,
    ) -> Res<'a, Option<Vec<ListedState>>> {
        self.facts.newest_summaries(scope, limit, keep)
    }

    fn list_briefs<'a>(
        &'a mut self,
        scope: Option<String>,
        limit: usize,
        keep: BriefFilter,
    ) -> Res<'a, Option<Vec<BriefState>>> {
        self.facts.list_briefs(scope, limit, keep)
    }

    fn remember_summaries<'a>(&'a mut self, summaries: Vec<KnownSummary>) -> Res<'a, ()> {
        self.facts.remember_summaries(summaries)
    }

    fn read_summary<'a>(&'a mut self, id: &'a str) -> Res<'a, Option<StateSummary>> {
        self.facts.read_summary(id)
    }

    fn read_record<'a>(&'a mut self, id: &'a str, key: &'a str) -> Res<'a, Option<String>> {
        Box::pin(async move {
            self.restored(id).await?;
            self.payloads.read_record(id, key).await
        })
    }

    fn peek<'a>(&'a mut self, id: &'a str) -> Res<'a, StoredState> {
        Box::pin(async move {
            self.restored(id).await?;
            self.payloads.peek(id).await
        })
    }

    fn owner<'a>(&'a mut self, id: &'a str) -> Res<'a, Option<OwnerToken>> {
        Box::pin(async move {
            self.restored(id).await?;
            self.payloads.owner(id).await
        })
    }

    fn acquire<'a>(&'a mut self, id: &'a str, owner_id: OwnerId) -> Res<'a, OwnedState> {
        Box::pin(async move {
            self.prepare_acquire(id).await?;
            self.payloads.acquire(id, owner_id).await
        })
    }

    fn flush(&mut self) -> Res<'_, ()> {
        self.facts.flush()
    }

    #[cfg(not(target_family = "wasm"))]
    fn acquire_with_settle<'a>(
        &'a mut self,
        id: &'a str,
        owner_id: OwnerId,
        update: StoreUpdate,
        settle: Settle,
    ) -> Res<'a, OwnedState> {
        Box::pin(async move {
            self.prepare_acquire(id).await?;
            self.payloads
                .acquire_with_settle(id, owner_id, update, settle)
                .await
        })
    }

    #[cfg(not(target_family = "wasm"))]
    fn acquire_with_companion<'a>(
        &'a mut self,
        id: &'a str,
        owner_id: OwnerId,
        update: StoreUpdate,
        cid: &'a str,
        cowner: OwnerId,
    ) -> Res<'a, (OwnedState, OwnedState)> {
        Box::pin(async move {
            self.prepare_acquire(id).await?;
            self.restored(cid).await?;
            self.payloads
                .acquire_with_companion(id, owner_id, update, cid, cowner)
                .await
        })
    }

    fn replace<'a>(
        &'a mut self,
        id: &'a str,
        owner: &'a OwnerToken,
        rev: u64,
        payload: &'a str,
        records: &'a [StoreRecord],
    ) -> Res<'a, u64> {
        self.facts.payload_kept(id);
        self.payloads.replace(id, owner, rev, payload, records)
    }

    fn put_records<'a>(&'a mut self, id: &'a str, records: &'a [StoreRecord]) -> Res<'a, bool> {
        self.facts.payload_kept(id);
        self.payloads.put_records(id, records)
    }

    fn commit<'a>(
        &'a mut self,
        id: &'a str,
        owner: &'a OwnerToken,
        rev: u64,
        commit: StateCommit<'a>,
    ) -> Res<'a, Committed> {
        self.facts.payload_kept(id);
        Box::pin(async move {
            self.remembered(id, commit.summary).await?;
            self.payloads.commit(id, owner, rev, commit).await
        })
    }

    fn commit_many(
        &mut self,
        commits: Vec<OwnedCommit>,
    ) -> StoreFuture<'_, Vec<StoreResult<Committed>>> {
        for commit in &commits {
            self.facts.payload_kept(&commit.state_id);
        }
        Box::pin(async move {
            let mut failed = Vec::with_capacity(commits.len());
            let mut kept = Vec::with_capacity(commits.len());
            for commit in commits {
                match self.remembered(&commit.state_id, &commit.summary).await {
                    Ok(()) => {
                        failed.push(None);
                        kept.push(commit);
                    }
                    Err(error) => failed.push(Some(error)),
                }
            }
            let mut done = self.payloads.commit_many(kept).await.into_iter();
            let missing = || {
                Err(StoreError::Backend(
                    "the payload store answered fewer commits than it was sent".to_owned(),
                ))
            };
            failed
                .into_iter()
                .map(|err| err.map_or_else(|| done.next().unwrap_or_else(missing), Err))
                .collect()
        })
    }
}
