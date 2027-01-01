use std::{
    collections::BTreeMap,
    fmt,
    future::Future,
    pin::Pin,
    sync::{
        Arc,
        atomic::{AtomicU32, Ordering},
    },
};

use nanocode_platform::MaybeSend;

#[derive(Clone, Debug, Eq, Hash, PartialEq, serde::Deserialize, serde::Serialize)]
#[serde(transparent)]
pub struct OwnerId(String);

impl OwnerId {
    pub fn new() -> Self {
        Self(nanocode_platform::uuid_v7().to_string())
    }
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl From<String> for OwnerId {
    fn from(id: String) -> Self {
        Self(id)
    }
}

impl Default for OwnerId {
    fn default() -> Self {
        Self::new()
    }
}

#[derive(Clone, Debug, Eq, PartialEq, serde::Deserialize, serde::Serialize)]
pub struct OwnerToken {
    owner_id: OwnerId,
    fence: u64,
}

impl OwnerToken {
    pub const fn new(owner_id: OwnerId, fence: u64) -> Self {
        Self { owner_id, fence }
    }
    pub const fn owner_id(&self) -> &OwnerId {
        &self.owner_id
    }
    pub const fn fence(&self) -> u64 {
        self.fence
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Lease {
    pub ttl_ms: u64,
    pub grace_ms: u64,
}

#[derive(Clone, Debug, Default, Eq, PartialEq, serde::Deserialize, serde::Serialize)]
pub struct StoredState {
    pub revision: u64,
    pub payload: Option<String>,
}

#[derive(Clone, Debug, Eq, PartialEq, serde::Deserialize, serde::Serialize)]
pub struct OwnedState {
    pub owner: OwnerToken,
    pub state: StoredState,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum StoreError {
    Fenced,
    Busy,
    Unadmitted {
        capacity: u32,
        admit_ms: u64,
    },
    Queued {
        ahead: u32,
        depth: u32,
        waited_ms: u64,
    },
    Conflict {
        expected: u64,
        actual: u64,
    },
    NotCommitted(String),
    UnsupportedFormat {
        component: &'static str,
        stored: u64,
        known: u32,
    },
    SchemaBehind {
        component: &'static str,
        stored: u64,
        known: u32,
    },
    Backend(String),
    Compacted {
        after: u64,
        floor: u64,
    },
    Unanswered {
        call: &'static str,
        scope: String,
        within_ms: u64,
    },
}

impl fmt::Display for StoreError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Fenced => f.write_str("durability state owner was fenced"),
            Self::Busy => f.write_str("durability state is held by a live owner"),
            Self::Unadmitted { capacity, admit_ms } => write!(
                f,
                "the read waited {admit_ms} ms for one of {capacity} read admissions and did not start"
            ),
            Self::Queued {
                ahead,
                depth,
                waited_ms,
            } => write!(
                f,
                "the job waited {waited_ms} ms behind {ahead} queued jobs of its log's writer and did not start ({depth} still queued)"
            ),
            Self::Conflict { expected, actual } => {
                write!(
                    f,
                    "durability state revision conflict: expected {expected}, found {actual}"
                )
            }
            Self::NotCommitted(v) => write!(f, "durability store operation was not committed: {v}"),
            Self::UnsupportedFormat {
                component,
                stored,
                known,
            } => write!(
                f,
                "{component} storage format {stored} is newer than this release supports (format {known}); upgrade before opening it"
            ),
            Self::SchemaBehind {
                component,
                stored,
                known,
            } => write!(
                f,
                "{component} storage format {stored} is older than this release's format {known}; run its migrate step before serving"
            ),
            Self::Backend(v) => write!(f, "durability store failed: {v}"),
            Self::Compacted { after, floor } => write!(
                f,
                "the read starts after {after}, but retention discarded everything through {floor}"
            ),
            Self::Unanswered {
                call,
                scope,
                within_ms,
            } => write!(
                f,
                "durability store failed: turn log host {call} of {scope} did not answer within {within_ms} ms, so its outcome is unknown"
            ),
        }
    }
}

impl std::error::Error for StoreError {}

#[cfg(not(target_family = "wasm"))]
pub type StoreFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

#[cfg(target_family = "wasm")]
pub type StoreFuture<'a, T> = Pin<Box<dyn Future<Output = T> + 'a>>;

#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
pub struct StoreRecord {
    pub key: String,
    pub value: crate::Text,
}

pub struct StoreReplacement {
    pub payload: String,
    pub records: Vec<StoreRecord>,
}

#[derive(Clone, Debug, Eq, PartialEq, serde::Deserialize, serde::Serialize)]
pub struct StoreEvent {
    pub kind: String,
    pub at_ms: u64,
    pub body: String,
    pub text: Option<String>,
}

#[derive(Clone, Debug, Eq, PartialEq, serde::Deserialize, serde::Serialize)]
pub struct StoredEvent {
    pub seq: u64,
    pub revision: u64,
    pub event: StoreEvent,
}

#[derive(Clone, Debug, Default, Eq, PartialEq, serde::Deserialize, serde::Serialize)]
pub struct StateSummary {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scope: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub preview: Option<String>,
    pub attributes: BTreeMap<String, String>,
    pub updated_at_ms: u64,
    pub value: String,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum ListedSummary {
    Listed(StateSummary),
    Unlisted,
    Unknown,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ListedState {
    pub state_id: String,
    pub revision: u64,
    pub summary: ListedSummary,
}

pub type SummaryFilter = Arc<dyn Fn(&str, &StateSummary) -> bool + Send + Sync>;

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct BriefState {
    pub preview: Option<String>,
    pub scope: Option<String>,
    pub state_id: String,
    pub updated_at_ms: u64,
}

const PREVIEW_CHARS: usize = 500;
const PREVIEW_DEPTH: usize = 8;

#[must_use]
pub fn preview_text(text: &str) -> Option<String> {
    (!text.trim().is_empty()).then(|| text.chars().take(PREVIEW_CHARS).collect())
}

#[must_use]
pub fn prompt_preview(input: &serde_json::Value) -> Option<String> {
    prompt_text(input).and_then(|t| preview_text(&t))
}

#[must_use]
pub fn prompt_text(input: &serde_json::Value) -> Option<String> {
    fn find(value: &serde_json::Value, depth: usize) -> Option<&str> {
        if depth > PREVIEW_DEPTH {
            return None;
        }
        match value {
            serde_json::Value::Object(obj) => ["instruction", "text", "prompt", "message"]
                .into_iter()
                .find_map(|k| obj.get(k)?.as_str().filter(|t| !t.trim().is_empty()))
                .or_else(|| obj.values().find_map(|v| find(v, depth + 1))),
            serde_json::Value::Array(items) => items.iter().find_map(|v| find(v, depth + 1)),
            _ => None,
        }
    }
    find(input, 0).map(str::to_owned)
}

pub type BriefFilter = Arc<dyn Fn(&str) -> bool + Send + Sync>;

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct KnownSummary {
    pub state_id: String,
    pub revision: u64,
    pub summary: Option<StateSummary>,
}

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub enum SummaryUpdate {
    #[default]
    Unchanged,
    Set(StateSummary),
    Remove,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum Settle {
    #[default]
    Durable,
    Ordered,
}

#[derive(Clone, Copy, Debug)]
pub struct StateCommit<'a> {
    pub payload: &'a str,
    pub records: &'a [StoreRecord],
    pub events: &'a [StoreEvent],
    pub summary: &'a SummaryUpdate,
    pub settle: Settle,
}

#[derive(Clone, Debug)]
pub struct OwnedCommit {
    pub state_id: String,
    pub owner: OwnerToken,
    pub expected_revision: u64,
    pub payload: String,
    pub records: Vec<StoreRecord>,
    pub events: Vec<StoreEvent>,
    pub summary: SummaryUpdate,
    pub settle: Settle,
}

impl OwnedCommit {
    pub fn commit(&self) -> StateCommit<'_> {
        StateCommit {
            payload: &self.payload,
            records: &self.records,
            events: &self.events,
            summary: &self.summary,
            settle: self.settle,
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Committed {
    pub revision: u64,
    pub first_event: Option<u64>,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum EventOrder {
    #[default]
    Ascending,
    Descending,
}

#[derive(Clone, Debug, Default)]
pub struct EventRange {
    pub after: Option<u64>,
    pub before: Option<u64>,
    pub kinds: Vec<String>,
    pub order: EventOrder,
    pub limit: usize,
}

#[derive(Clone, Debug, Default)]
pub struct EventPage {
    pub events: Vec<StoredEvent>,
    pub next: Option<u64>,
}

#[derive(Clone, Debug, Eq, Ord, PartialEq, PartialOrd, serde::Deserialize, serde::Serialize)]
pub struct StateCursor {
    pub updated_at_ms: u64,
    pub state_id: String,
}

#[derive(Clone, Debug, Default)]
pub struct StateQuery {
    pub scope: Option<String>,
    pub parent: Option<String>,
    pub attributes: BTreeMap<String, String>,
    pub text: Vec<String>,
    pub after: Option<StateCursor>,
    pub limit: usize,
}

#[derive(Clone, Debug)]
pub struct IndexedState {
    pub state_id: String,
    pub revision: u64,
    pub summary: StateSummary,
}

#[derive(Clone, Debug, Default)]
pub struct StatePage {
    pub states: Vec<IndexedState>,
    pub next: Option<StateCursor>,
}

#[derive(Clone, Debug, Eq, Ord, PartialEq, PartialOrd, serde::Deserialize, serde::Serialize)]
pub struct EventCursor {
    pub at_ms: u64,
    pub state_id: String,
    pub seq: u64,
}

#[derive(Clone, Debug, Default)]
pub struct EventQuery {
    pub scope: Option<String>,
    pub state_id: Option<String>,
    pub kinds: Vec<String>,
    pub text: Vec<String>,
    pub after: Option<EventCursor>,
    pub limit: usize,
}

#[derive(Clone, Debug)]
pub struct EventHit {
    pub state_id: String,
    pub event: StoredEvent,
}

#[derive(Clone, Debug, Default)]
pub struct EventHits {
    pub hits: Vec<EventHit>,
    pub next: Option<EventCursor>,
}

#[cfg(not(target_family = "wasm"))]
pub type StoreUpdate =
    Box<dyn FnOnce(&StoredState) -> Result<Option<StoreReplacement>, StoreError> + Send>;

#[cfg(target_family = "wasm")]
pub type StoreUpdate =
    Box<dyn FnOnce(&StoredState) -> Result<Option<StoreReplacement>, StoreError>>;

fn ready<'a, T: MaybeSend + 'a>(v: T) -> StoreFuture<'a, T> {
    Box::pin(std::future::ready(v))
}

fn read_only_err() -> StoreError {
    StoreError::Backend("this store does not support non-fencing reads".to_owned())
}

pub trait Colocation: Send + Sync {
    fn colocate(&self, state_id: &str, beside: &str);
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ChildPlace {
    Own,
    Parent,
}

pub trait ChildScopes: Send + Sync {
    fn spawn<'a>(&'a self, state_id: &'a str) -> StoreFuture<'a, Result<ChildPlace, StoreError>>;
}

pub trait StoreHandles: Send + Sync {
    fn handle(&self) -> Box<dyn StateStore>;
}

#[derive(Default)]
pub struct Loading {
    loads: Option<Arc<AtomicU32>>,
}

impl Loading {
    #[must_use]
    pub fn counted(loads: &Arc<AtomicU32>) -> Self {
        loads.fetch_add(1, Ordering::AcqRel);
        Self {
            loads: Some(Arc::clone(loads)),
        }
    }
}

impl Drop for Loading {
    fn drop(&mut self) {
        if let Some(loads) = &self.loads {
            assert!(
                loads.fetch_sub(1, Ordering::AcqRel) > 0,
                "a load ends only after it began"
            );
        }
    }
}

pub trait MemoryBudgeted: Send + Sync {
    fn set_memory_budget(&self, budget: nanocode_sync::Budget);
    fn loading(&self, _state_id: &str) -> Loading {
        Loading::default()
    }
    fn loaded<'a>(&'a self, _state_id: &'a str) -> StoreFuture<'a, ()> {
        ready(())
    }
}

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct WakeSummary {
    pub next_due: Option<u64>,
    pub topics: Vec<String>,
}

pub type Statements = Vec<(&'static str, Vec<String>)>;

pub trait WakeRider: Send + Sync {
    fn host(&self) -> usize;
    fn statements(&self, scope: &str, summary: &WakeSummary) -> Statements;
    fn prepare(&self) -> StoreFuture<'_, Result<(), StoreError>>;
    fn write<'a>(
        &'a self,
        scope: &'a str,
        summary: &'a WakeSummary,
    ) -> StoreFuture<'a, Result<(), StoreError>>;
}

pub trait StateStore: MaybeSend {
    fn delete_session<'a>(&'a mut self, _id: &'a str) -> StoreFuture<'a, Result<bool, StoreError>> {
        ready(Err(StoreError::Backend(
            "this state store cannot delete sessions".to_owned(),
        )))
    }
    fn colocation(&self) -> Option<Arc<dyn Colocation>> {
        None
    }
    fn handles(&self) -> Option<Arc<dyn StoreHandles>> {
        None
    }
    fn child_scopes(&self) -> Option<Arc<dyn ChildScopes>> {
        None
    }
    fn facts(&self) -> Option<Arc<dyn crate::FactLogs>> {
        None
    }
    fn facts_only(&self) -> bool {
        false
    }
    fn owned_by_caller(&self) -> bool {
        false
    }
    fn payload_kept(&mut self, _state_id: &str) {}
    fn memory_budgeted(&self) -> Option<Arc<dyn MemoryBudgeted>> {
        None
    }

    fn read_record<'a>(
        &'a mut self,
        state_id: &'a str,
        key: &'a str,
    ) -> StoreFuture<'a, Result<Option<String>, StoreError>>;

    fn read_records<'a>(
        &'a mut self,
        state_id: &'a str,
        keys: &'a [String],
    ) -> StoreFuture<'a, Result<Vec<Option<String>>, StoreError>> {
        Box::pin(async move {
            let mut out = Vec::with_capacity(keys.len());
            for key in keys {
                out.push(self.read_record(state_id, key).await?);
            }
            Ok(out)
        })
    }

    fn read_shared_records<'a>(
        &'a mut self,
        state_id: &'a str,
        keys: &'a [String],
    ) -> StoreFuture<'a, Result<Vec<Option<Arc<str>>>, StoreError>> {
        Box::pin(async move {
            Ok(self
                .read_records(state_id, keys)
                .await?
                .into_iter()
                .map(|r| r.map(Arc::from))
                .collect())
        })
    }

    fn peek<'a>(
        &'a mut self,
        state_id: &'a str,
    ) -> StoreFuture<'a, Result<StoredState, StoreError>>;
    fn list_states<'a>(
        &'a mut self,
        _limit: usize,
    ) -> StoreFuture<'a, Result<Vec<String>, StoreError>> {
        ready(Err(read_only_err()))
    }
    fn list_records<'a>(
        &'a mut self,
        _id: &'a str,
    ) -> StoreFuture<'a, Result<Vec<String>, StoreError>> {
        ready(Err(StoreError::Backend(
            "this store does not list a state's records".to_owned(),
        )))
    }
    fn list_summaries<'a>(
        &'a mut self,
        _limit: usize,
    ) -> StoreFuture<'a, Result<Option<Vec<ListedState>>, StoreError>> {
        ready(Ok(None))
    }
    fn newest_summaries<'a>(
        &'a mut self,
        _scope: String,
        _limit: usize,
        _keep: SummaryFilter,
    ) -> StoreFuture<'a, Result<Option<Vec<ListedState>>, StoreError>> {
        ready(Ok(None))
    }
    fn list_briefs<'a>(
        &'a mut self,
        _scope: Option<String>,
        _limit: usize,
        _keep: BriefFilter,
    ) -> StoreFuture<'a, Result<Option<Vec<BriefState>>, StoreError>> {
        ready(Ok(None))
    }
    fn remember_summaries<'a>(
        &'a mut self,
        _summaries: Vec<KnownSummary>,
    ) -> StoreFuture<'a, Result<(), StoreError>> {
        ready(Ok(()))
    }
    fn read_summary<'a>(
        &'a mut self,
        _id: &'a str,
    ) -> StoreFuture<'a, Result<Option<StateSummary>, StoreError>> {
        ready(Ok(None))
    }
    fn owner<'a>(
        &'a mut self,
        _id: &'a str,
    ) -> StoreFuture<'a, Result<Option<OwnerToken>, StoreError>> {
        ready(Err(read_only_err()))
    }

    fn acquire<'a>(
        &'a mut self,
        state_id: &'a str,
        owner_id: OwnerId,
    ) -> StoreFuture<'a, Result<OwnedState, StoreError>>;

    fn acquire_many(
        &mut self,
        acquisitions: Vec<(String, OwnerId)>,
    ) -> StoreFuture<'_, Vec<Result<OwnedState, StoreError>>> {
        Box::pin(async move {
            let mut out = Vec::with_capacity(acquisitions.len());
            for (id, owner) in acquisitions {
                out.push(self.acquire(&id, owner).await);
            }
            out
        })
    }

    fn release<'a>(
        &'a mut self,
        _id: &'a str,
        _owner: &'a OwnerToken,
    ) -> StoreFuture<'a, Result<bool, StoreError>> {
        ready(Ok(false))
    }

    fn acquire_with<'a>(
        &'a mut self,
        state_id: &'a str,
        owner_id: OwnerId,
        update: StoreUpdate,
    ) -> StoreFuture<'a, Result<OwnedState, StoreError>> {
        self.acquire_with_settle(state_id, owner_id, update, Settle::Durable)
    }

    fn acquire_with_settle<'a>(
        &'a mut self,
        state_id: &'a str,
        owner_id: OwnerId,
        update: StoreUpdate,
        settle: Settle,
    ) -> StoreFuture<'a, Result<OwnedState, StoreError>> {
        Box::pin(async move {
            let mut owned = self.acquire(state_id, owner_id).await?;
            let fail = |e| {
                StoreError::Backend(format!(
                    "state update failed after acquiring its owner: {e}"
                ))
            };
            if let Some(r) = update(&owned.state).map_err(fail)? {
                let written = match settle {
                    Settle::Durable => {
                        self.replace(
                            state_id,
                            &owned.owner,
                            owned.state.revision,
                            &r.payload,
                            &r.records,
                        )
                        .await
                    }
                    Settle::Ordered => self
                        .commit(
                            state_id,
                            &owned.owner,
                            owned.state.revision,
                            StateCommit {
                                payload: &r.payload,
                                records: &r.records,
                                events: &[],
                                summary: &SummaryUpdate::Unchanged,
                                settle,
                            },
                        )
                        .await
                        .map(|c| c.revision),
                };
                owned.state = StoredState {
                    revision: written.map_err(fail)?,
                    payload: Some(r.payload),
                };
            }
            Ok(owned)
        })
    }

    fn batches_companion_acquisition(&self) -> bool {
        false
    }
    fn supports_events(&self) -> bool {
        false
    }
    fn supports_summaries(&self) -> bool {
        false
    }

    fn acquire_with_companion<'a>(
        &'a mut self,
        state_id: &'a str,
        owner_id: OwnerId,
        update: StoreUpdate,
        companion_id: &'a str,
        companion_owner: OwnerId,
    ) -> StoreFuture<'a, Result<(OwnedState, OwnedState), StoreError>> {
        Box::pin(async move {
            if companion_id == state_id {
                return Err(StoreError::NotCommitted(
                    "a companion state must differ from its state".to_owned(),
                ));
            }
            let companion = self.acquire(companion_id, companion_owner).await?;
            let owned = self
                .acquire_with(state_id, owner_id, update)
                .await
                .map_err(|e| {
                    StoreError::Backend(format!(
                        "state acquisition failed after acquiring its companion: {e}"
                    ))
                })?;
            Ok((owned, companion))
        })
    }

    fn replace<'a>(
        &'a mut self,
        state_id: &'a str,
        owner: &'a OwnerToken,
        expected_revision: u64,
        payload: &'a str,
        records: &'a [StoreRecord],
    ) -> StoreFuture<'a, Result<u64, StoreError>>;
    fn replaces_to(&self) -> bool {
        false
    }
    fn replace_to<'a>(
        &'a mut self,
        _id: &'a str,
        _owner: &'a OwnerToken,
        _exp: u64,
        _rev: u64,
        _payload: &'a str,
        _records: &'a [StoreRecord],
    ) -> StoreFuture<'a, Result<Option<u64>, StoreError>> {
        ready(Ok(None))
    }
    fn put_records<'a>(
        &'a mut self,
        _id: &'a str,
        _records: &'a [StoreRecord],
    ) -> StoreFuture<'a, Result<bool, StoreError>> {
        ready(Ok(false))
    }
    fn collect_unreachable<'a>(
        &'a mut self,
        _id: &'a str,
    ) -> StoreFuture<'a, Result<(), StoreError>> {
        ready(Ok(()))
    }

    fn commit<'a>(
        &'a mut self,
        state_id: &'a str,
        owner: &'a OwnerToken,
        expected_revision: u64,
        commit: StateCommit<'a>,
    ) -> StoreFuture<'a, Result<Committed, StoreError>> {
        Box::pin(async move {
            if !commit.events.is_empty() {
                return Err(StoreError::NotCommitted(
                    "this store does not record state events".to_owned(),
                ));
            }
            let revision = self
                .replace(
                    state_id,
                    owner,
                    expected_revision,
                    commit.payload,
                    commit.records,
                )
                .await?;
            Ok(Committed {
                revision,
                first_event: None,
            })
        })
    }

    fn commit_many(
        &mut self,
        commits: Vec<OwnedCommit>,
    ) -> StoreFuture<'_, Vec<Result<Committed, StoreError>>> {
        Box::pin(async move {
            let mut out = Vec::with_capacity(commits.len());
            for c in &commits {
                out.push(
                    self.commit(&c.state_id, &c.owner, c.expected_revision, c.commit())
                        .await,
                );
            }
            out
        })
    }

    fn flush(&mut self) -> StoreFuture<'_, Result<(), StoreError>> {
        ready(Ok(()))
    }
    fn concurrent_handle(&self) -> Option<Box<dyn StateStore>> {
        None
    }
    fn pipeline_handle(&self) -> Option<Box<dyn StateStore>> {
        None
    }
    fn group_writers(&self) -> usize {
        1
    }
}

pub trait StateReader: MaybeSend {
    fn read_state<'a>(
        &'a mut self,
        state_id: &'a str,
    ) -> StoreFuture<'a, Result<StoredState, StoreError>>;
    fn read_records<'a>(
        &'a mut self,
        state_id: &'a str,
        keys: &'a [String],
    ) -> StoreFuture<'a, Result<Vec<Option<String>>, StoreError>>;

    fn read_shared_records<'a>(
        &'a mut self,
        state_id: &'a str,
        keys: &'a [String],
    ) -> StoreFuture<'a, Result<Vec<Option<Arc<str>>>, StoreError>> {
        Box::pin(async move {
            Ok(self
                .read_records(state_id, keys)
                .await?
                .into_iter()
                .map(|r| r.map(Arc::from))
                .collect())
        })
    }

    fn read_events<'a>(
        &'a mut self,
        state_id: &'a str,
        range: &'a EventRange,
    ) -> StoreFuture<'a, Result<EventPage, StoreError>>;
    fn query_states<'a>(
        &'a mut self,
        query: &'a StateQuery,
    ) -> StoreFuture<'a, Result<StatePage, StoreError>>;
    fn query_events<'a>(
        &'a mut self,
        query: &'a EventQuery,
    ) -> StoreFuture<'a, Result<EventHits, StoreError>>;
}
