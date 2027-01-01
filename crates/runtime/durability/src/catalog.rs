use std::{
    borrow::Cow,
    cmp::Reverse,
    collections::{BTreeMap, BTreeSet, HashMap, HashSet},
    fmt::Display,
    future::Future,
    path::{Path, PathBuf},
    sync::Arc,
};

use nanocode_agent_core::{
    HarnessFamily, Lineage, ModelSelection, Origin, ServiceTier, SessionCheckpoint, Thinking,
    input::{Prompt, PromptInput, PromptMessage, UserInput},
    session::ToolOutcome,
};
use nanocode_durability_core::{
    FactToolOutcome, FactTranscriptItem, FactTurn, FactTurnStatus, PayloadPart,
};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use serde_json::{Value, value::RawValue};

use crate::{
    AdmittedTurn, BlobKey, BlobUrl, BriefFilter, Checkpoint, CheckpointFormat, ChildPreload,
    ChildReuse, ContinuationAhead, DurableSession, DurableState, EncodedPayload, Error, EventHits,
    EventPage, EventQuery, EventRange, Hydrated, KnownSummary, ListedState, ListedSummary,
    OperationState, OperationStatus, OwnerId, OwnerToken, PagedWriter, PayloadReader, Previous,
    Result, SeedFact, Sequence, SessionWrite, Settle, StateCommit, StateCursor, StateQuery,
    StateReader, StateStore, StateSummary, StepStatus, StoreError, StoreEvent, StoreRecord,
    StoredState, SummaryFilter, SummaryUpdate, Transition, UnfinishedSteer, UnfinishedStep,
    UnfinishedTurn,
    facts::{Fact, Input, InputKind, Marker, Outcome, TurnStatus as FactStatus},
    format::Formats,
    kept_checkpoints::{KeptCheckpoint, KeptCheckpoints, checkpoint_bytes},
    load_sequence,
    payload_memo::PayloadMemo,
    session::reduce_peeked,
    shared_store::{SharedReader, SharedStore, WeakSharedStore},
};

pub use nanocode_agent_core::session::TranscriptItem;

pub const LIST_LIMIT: usize = 1000;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionRecord {
    pub session_id: String,
    pub model: ModelSelection,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workspace: Option<PathBuf>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    pub lineage: Lineage,
    #[serde(default)]
    pub created_at_ms: u64,
    #[serde(default)]
    pub updated_at_ms: u64,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub history_pruned: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub branch: Option<BranchBoundary>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) start_checkpoint: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub initial: Option<InitialSettings>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub inherited_transcript: Vec<PromptMessage>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub metadata: BTreeMap<String, Value>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub(crate) has_events: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) event_preview: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) inherited: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) importing: Option<Importing>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Importing {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) preview: Option<String>,
    pub(crate) next: Option<BranchCursor>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct InitialSettings {
    pub thinking: Thinking,
    pub service_tier: ServiceTier,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct BranchBoundary {
    pub source_session_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub through_turn: Option<String>,
}

impl SessionRecord {
    #[must_use]
    pub fn root(
        session_id: impl Into<String>,
        model: ModelSelection,
        workspace: Option<PathBuf>,
    ) -> Self {
        let session_id = session_id.into();
        let now = nanocode_platform::unix_millis();
        Self {
            lineage: Lineage::root(session_id.clone()),
            session_id,
            model,
            provider: None,
            workspace,
            title: None,
            created_at_ms: now,
            updated_at_ms: now,
            history_pruned: false,
            branch: None,
            start_checkpoint: None,
            initial: None,
            inherited_transcript: Vec::new(),
            metadata: BTreeMap::new(),
            has_events: false,
            event_preview: None,
            inherited: None,
            importing: None,
        }
    }

    #[must_use]
    pub fn with_inherited_transcript(mut self, transcript: Vec<PromptMessage>) -> Self {
        self.inherited_transcript = transcript;
        self
    }

    #[must_use]
    pub fn family(&self) -> HarnessFamily {
        self.model.family()
    }

    #[must_use]
    pub fn with_title(mut self, title: impl Into<String>) -> Self {
        self.title = Some(title.into());
        self
    }

    #[must_use]
    pub fn with_lineage(mut self, lineage: Lineage) -> Self {
        self.lineage = lineage;
        self
    }

    #[must_use]
    pub fn derive(&self, session_id: impl Into<String>, origin: Origin) -> Self {
        let mut derived = Self::root(session_id, self.model.clone(), self.workspace.clone());
        derived.lineage = Lineage::child_of(&self.lineage, self.session_id.clone(), origin);
        derived.provider.clone_from(&self.provider);
        derived.title.clone_from(&self.title);
        derived
    }

    pub(crate) fn touch(&mut self) {
        let now = nanocode_platform::unix_millis();
        if now > self.updated_at_ms {
            self.updated_at_ms = now;
        }
    }

    pub(crate) fn merged(&self, next: Self) -> Self {
        if self.importing.is_some() {
            return next;
        }
        let lineage = if next.lineage == Lineage::root(next.session_id.clone()) {
            self.lineage.clone()
        } else {
            next.lineage
        };
        let created_at_ms = if self.created_at_ms == 0 {
            next.created_at_ms
        } else {
            self.created_at_ms
        };
        let inherited_transcript = if next.inherited_transcript.is_empty() {
            self.inherited_transcript.clone()
        } else {
            next.inherited_transcript
        };
        let metadata = if next.metadata.is_empty() {
            self.metadata.clone()
        } else {
            next.metadata
        };
        Self {
            provider: next.provider.or_else(|| self.provider.clone()),
            workspace: next.workspace.or_else(|| self.workspace.clone()),
            title: next.title.or_else(|| self.title.clone()),
            lineage,
            created_at_ms,
            updated_at_ms: self.updated_at_ms,
            history_pruned: self.history_pruned || next.history_pruned,
            branch: self.branch.clone().or(next.branch),
            start_checkpoint: next
                .start_checkpoint
                .or_else(|| self.start_checkpoint.clone()),
            initial: next.initial.or(self.initial),
            inherited_transcript,
            metadata,
            has_events: self.has_events || next.has_events,
            event_preview: self.event_preview.clone().or(next.event_preview),
            inherited: next.inherited.or_else(|| self.inherited.clone()),
            importing: None,
            ..next
        }
    }

    pub(crate) fn record_events(&mut self, events: &[StoreEvent]) {
        if !events.is_empty() {
            self.has_events = true;
            if self.event_preview.is_none() {
                self.event_preview = events
                    .iter()
                    .find_map(|e| e.text.as_deref().and_then(preview_text));
            }
        }
    }
}

pub(crate) fn preview_text(text: &str) -> Option<String> {
    nanocode_durability_core::preview_text(text)
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct SessionSummary {
    pub record: SessionRecord,
    pub preview: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct SessionBrief {
    pub preview: Option<String>,
    pub session_id: String,
    pub updated_at_ms: u64,
    pub workspace: Option<PathBuf>,
}

impl From<SessionSummary> for SessionBrief {
    fn from(s: SessionSummary) -> Self {
        Self {
            preview: s.preview,
            session_id: s.record.session_id,
            updated_at_ms: s.record.updated_at_ms,
            workspace: s.record.workspace,
        }
    }
}

#[derive(Clone, Debug, Default)]
pub struct SessionQuery {
    pub workspace: Option<PathBuf>,
    pub model: Option<ModelSelection>,
    pub family: Option<HarnessFamily>,
    pub origin: Option<Origin>,
    pub parent_session_id: Option<String>,
    pub text: Vec<String>,
    pub after: Option<StateCursor>,
    pub limit: usize,
}

#[derive(Clone, Debug)]
pub struct SessionPage {
    pub sessions: Vec<SessionSummary>,
    pub next: Option<StateCursor>,
}

#[derive(Clone)]
pub struct SessionReader {
    reader: SharedReader,
}

impl SessionReader {
    pub fn new<R: StateReader + 'static>(reader: R) -> Result<Self> {
        Ok(Self {
            reader: SharedReader::new(reader)?,
        })
    }

    pub async fn query(&self, query: &SessionQuery) -> Result<SessionPage> {
        let scope = query
            .workspace
            .as_deref()
            .map(|w| {
                w.to_str().map(str::to_owned).ok_or_else(|| {
                    invalid(format!(
                        "session query workspace {} is not UTF-8",
                        w.display()
                    ))
                })
            })
            .transpose()?;
        let attributes = [
            ("model", query.model.as_ref().map(ToString::to_string)),
            ("family", query.family.as_ref().map(ToString::to_string)),
            ("origin", query.origin.map(origin_name).transpose()?),
        ]
        .into_iter()
        .filter_map(|(k, v)| Some((k.to_owned(), v?)))
        .collect();
        let page = self
            .reader
            .clone()
            .query_states(&StateQuery {
                scope,
                parent: query.parent_session_id.clone(),
                attributes,
                text: query.text.clone(),
                after: query.after.clone(),
                limit: query.limit,
            })
            .await?;
        let sessions = page
            .states
            .into_iter()
            .map(|state| {
                let record: SessionRecord = serde_json::from_str(&state.summary.value)?;
                if record.session_id != state.state_id {
                    return Err(invalid(format!(
                        "indexed state {} summarizes session {}",
                        state.state_id, record.session_id
                    )));
                }
                Ok(SessionSummary {
                    record,
                    preview: state.summary.preview,
                })
            })
            .collect::<Result<_>>()?;
        Ok(SessionPage {
            sessions,
            next: page.next,
        })
    }

    pub async fn events(&self, session_id: &str, range: &EventRange) -> Result<EventPage> {
        Ok(self.reader.clone().read_events(session_id, range).await?)
    }

    pub async fn search_events(&self, query: &EventQuery) -> Result<EventHits> {
        Ok(self.reader.clone().query_events(query).await?)
    }

    pub async fn read_records(
        &self,
        session_id: &str,
        keys: &[String],
    ) -> Result<Vec<Option<String>>> {
        Ok(self.reader.clone().read_records(session_id, keys).await?)
    }

    pub async fn state(&self, session_id: &str) -> Result<Option<DurableState>> {
        let mut reader = self.reader.clone();
        let stored = reader.read_state(session_id).await?;
        if stored.payload.is_none() {
            return Ok(None);
        }
        let mut state = reduce_peeked(stored)?;
        state.hydrate_read(&mut reader, session_id).await?;
        Ok(Some(state))
    }

    pub async fn resolve(
        &self,
        session_id: &str,
        payload: &EncodedPayload,
    ) -> Result<EncodedPayload> {
        payload.read(&mut self.reader.clone(), session_id).await
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum TurnStatus {
    Pending,
    Completed,
    Failed,
    Cancelled,
}

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct StoredTurn {
    pub id: String,
    pub preview: Option<String>,
    pub status: TurnStatus,
    pub input: Value,
}

#[derive(Debug)]
pub enum Unfinished {
    Seeded {
        turn: String,
        settled: Vec<SeedFact>,
        facts: Vec<SeedFact>,
    },
    Unsupported,
}

#[derive(Clone, Debug)]
pub struct Resumable {
    pub record: SessionRecord,
    pub pending: Vec<StoredTurn>,
    pub checkpointed: bool,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Advance {
    pub whole: bool,
    pub kept: bool,
    pub reused: usize,
    pub decoded: usize,
}

impl Advance {
    const fn whole() -> Self {
        Self {
            whole: true,
            kept: false,
            reused: 0,
            decoded: 0,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum BranchPoint {
    Latest,
    Through(String),
    Before(String),
}

#[derive(Clone, Debug)]
pub enum CancelTo {
    Latest,
    Checkpoint(EncodedPayload),
    Fresh,
}

#[derive(Clone, Debug, Default)]
pub struct CancelledPending {
    pub cancelled: usize,
    pub checkpoint: Option<EncodedPayload>,
    pub unresolved: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct BranchExport {
    pub mode: BranchExportMode,
    pub record: SessionRecord,
    pub boundary: BranchBoundary,
    pub checkpoint: Option<String>,
    pub inherited: String,
    pub turns: u64,
    pub preview: Option<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BranchExportMode {
    AllTurns,
    Checkpoint,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct BranchCursor {
    pub entry: u64,
    pub offset: u64,
}

impl BranchCursor {
    fn at(entry: usize, offset: usize) -> Result<Self> {
        let overflow = |_| invalid("branch cursor exceeded the u64 range");
        Ok(Self {
            entry: u64::try_from(entry).map_err(overflow)?,
            offset: u64::try_from(offset).map_err(overflow)?,
        })
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct BranchPage {
    pub cursor: BranchCursor,
    pub next: Option<BranchCursor>,
    pub records: Vec<StoreRecord>,
}

pub struct BranchImport {
    sessions: SessionStore,
    session_id: String,
    stage: Stage,
}

enum Stage {
    Staged {
        owner: OwnerToken,
        state: DurableState,
    },
    Published(SessionSummary),
}

enum Existing {
    Absent,
    Staged(DurableState),
    Published(SessionRecord),
}

enum Candidate {
    Listed(StateSummary),
    Read(SessionSummary),
}

impl Candidate {
    const fn updated_at_ms(&self) -> u64 {
        match self {
            Self::Listed(s) => s.updated_at_ms,
            Self::Read(s) => s.record.updated_at_ms,
        }
    }
}

type CheckpointPayload = (EncodedPayload, Arc<HashSet<String>>);
type HydratedCheckpoint = (
    Checkpoint,
    EncodedPayload,
    HashSet<String>,
    Option<Hydrated>,
);
type UnpackedCheckpoint = (
    Option<Checkpoint>,
    Option<CheckpointPayload>,
    Option<Hydrated>,
);
type RecordAndBase = (SessionRecord, Option<String>);
type RevisedSummary = (u64, Option<SessionSummary>);

#[derive(Clone, Debug)]
enum Transcript {
    Read(Vec<TranscriptItem>),
    Checkpoint {
        family: HarnessFamily,
        steers: Vec<usize>,
    },
}

#[derive(Clone, Debug)]
struct Loaded {
    store: WeakSharedStore,
    state_id: String,
    checkpoint_key: Option<String>,
    checkpoint_payload: Option<CheckpointPayload>,
    hydrated: Option<Hydrated>,
    record_inferred: bool,
}

#[derive(Clone, Debug)]
pub struct StoredSession {
    pub summary: SessionSummary,
    transcript: Transcript,
    pub turns: Vec<StoredTurn>,
    pub in_progress: Option<String>,
    pub checkpoint: Option<Checkpoint>,
    formats: Formats,
    loaded: Loaded,
}

pub struct ResumableSession {
    pub checkpoint: Option<Checkpoint>,
    pub pending: Vec<StoredTurn>,
    pub record: SessionRecord,
    formats: Formats,
    loaded: Loaded,
}

impl ResumableSession {
    pub fn checkpoint_thinking(&self) -> Result<Option<Thinking>> {
        checkpoint_thinking(&self.formats, &self.record, self.checkpoint.as_ref())
    }
}

impl StoredSession {
    pub fn transcript(&self) -> Result<Vec<TranscriptItem>> {
        match &self.transcript {
            Transcript::Read(items) => Ok(items.clone()),
            Transcript::Checkpoint { family, steers } => self.checkpoint_transcript(family, steers),
        }
    }

    pub fn clear_transcript(&mut self) {
        self.transcript = Transcript::Read(Vec::new());
    }

    pub fn take_transcript(&mut self) -> Result<Vec<TranscriptItem>> {
        match std::mem::replace(&mut self.transcript, Transcript::Read(Vec::new())) {
            Transcript::Read(items) => Ok(items),
            Transcript::Checkpoint { family, steers } => {
                self.checkpoint_transcript(&family, &steers)
            }
        }
    }

    pub fn into_transcript(mut self) -> Result<Vec<TranscriptItem>> {
        self.take_transcript()
    }

    fn checkpoint_transcript(
        &self,
        family: &HarnessFamily,
        steers: &[usize],
    ) -> Result<Vec<TranscriptItem>> {
        let Some(cp) = &self.checkpoint else {
            return Ok(Vec::new());
        };
        let admitted: Vec<_> = self
            .turns
            .iter()
            .zip(steers.iter().copied().chain(std::iter::repeat(0)))
            .map(|(turn, steers)| AdmittedTurn {
                input: &turn.input,
                steers,
            })
            .collect();
        if let Some(hydrated) = cp.hydrated()
            && let Some(t) = self
                .formats
                .family(family.clone())?
                .transcript_typed(hydrated, &admitted)
        {
            return Ok(t);
        }
        value_transcript(&self.formats, &*cp.value()?, family.clone(), &admitted)
    }

    pub fn checkpoint_thinking(&self) -> Result<Option<Thinking>> {
        checkpoint_thinking(
            &self.formats,
            &self.summary.record,
            self.checkpoint.as_ref(),
        )
    }

    pub fn checkpoint_service_tier(&self) -> Result<Option<ServiceTier>> {
        let Some(cp) = &self.checkpoint else {
            return Ok(None);
        };
        let family = self.summary.record.family();
        match cp {
            Checkpoint::Value(v) if is_portable(v) => match v.get("service_tier") {
                None | Some(Value::Null) => Ok(None),
                Some(tier) => serde_json::from_value(tier.clone())
                    .map(Some)
                    .map_err(Error::InvalidPayload),
            },
            Checkpoint::Value(v) => self.formats.family(family)?.service_tier(v),
            Checkpoint::Typed { head, hydrated } => {
                let fmt = self.formats.family(family)?;
                match fmt.service_tier_typed(head, hydrated) {
                    Some(tier) => tier,
                    None => fmt.service_tier(&*cp.value()?),
                }
            }
        }
    }

    pub fn session_checkpoint(&self) -> Result<Option<SessionCheckpoint>> {
        let Some(cp) = &self.checkpoint else {
            return Ok(None);
        };
        session_checkpoint(&self.formats, &self.summary.record, &*cp.value()?).map(Some)
    }

    pub fn seed_facts(&self, turn: &str, prompted: &[SeedFact]) -> Result<Option<Vec<SeedFact>>> {
        let Some(cp) = &self.checkpoint else {
            return Ok(Some(Vec::new()));
        };
        let value = cp.value()?;
        self.formats
            .family(self.summary.record.family())?
            .seed_facts(turn, checkpoint_payload(&value), prompted)
    }

    pub fn listed_summary(&self) -> Result<StateSummary> {
        described(&self.summary.record, self.summary.preview.clone())
    }
}

#[derive(Clone)]
pub struct SessionStore {
    reader: Option<SessionReader>,
    store: SharedStore,
    formats: Formats,
}

pub trait IntoSessionStore {
    fn into_session_store(self) -> Result<SessionStore>;
}

impl IntoSessionStore for SessionStore {
    fn into_session_store(self) -> Result<SessionStore> {
        Ok(self)
    }
}

impl<S: StateStore + 'static> IntoSessionStore for S {
    fn into_session_store(self) -> Result<SessionStore> {
        SessionStore::new(self)
    }
}

impl SessionStore {
    #[must_use]
    pub fn same_store(&self, other: &Self) -> bool {
        self.store.same_store(&other.store)
    }

    #[must_use]
    pub fn facts_only(&self) -> bool {
        StateStore::facts_only(&self.store)
    }

    #[must_use]
    pub fn shared_store(&self) -> SharedStore {
        self.store.clone()
    }

    pub fn new<S: StateStore + 'static>(store: S) -> Result<Self> {
        Ok(Self {
            reader: None,
            store: SharedStore::new(store)?,
            formats: Formats::default(),
        })
    }

    pub fn register_format(&self, format: Arc<dyn CheckpointFormat>) -> Result<()> {
        self.formats.register(format)
    }

    #[must_use]
    pub fn held_bytes(&self) -> usize {
        self.store.held_bytes()
    }

    pub async fn flush(&self) -> Result<()> {
        self.store().flush().await?;
        Ok(())
    }

    pub async fn delete_session(&self, id: &str) -> Result<bool> {
        if !self.facts_only() {
            return Err(invalid("only gate-backed sessions can be deleted"));
        }
        Ok(self.store().delete_session(id).await?)
    }

    pub fn with_reader<R: StateReader + 'static>(mut self, reader: R) -> Result<Self> {
        self.reader = Some(SessionReader::new(reader)?);
        Ok(self)
    }

    #[must_use]
    pub const fn with_terminal_receipt_limit(mut self, limit: usize) -> Self {
        self.store.terminal_receipt_limit = Some(limit);
        self
    }

    #[must_use]
    pub fn with_memory_budget(mut self, budget: nanocode_sync::Budget) -> Self {
        if let Some(memo) = &self.store.payload_memo {
            let memo: Arc<dyn nanocode_sync::Evict> = memo.clone();
            budget.evicts(&memo);
        }
        self.store.set_memory_budget(budget);
        self
    }

    #[must_use]
    pub fn memory_budget(&self) -> nanocode_sync::Budget {
        self.store.memory_budget.clone()
    }

    #[must_use]
    pub fn with_payload_memo(mut self) -> Self {
        let memo = Arc::new(PayloadMemo::new());
        let evict: Arc<dyn nanocode_sync::Evict> = memo.clone();
        self.store.memory_budget.evicts(&evict);
        self.store.payload_memo = Some(memo);
        self
    }

    #[must_use]
    pub fn sharing_payloads(mut self, other: &Self) -> Self {
        self.store
            .payload_memo
            .clone_from(&other.store.payload_memo);
        self
    }

    #[must_use]
    pub fn sharing_children(mut self, other: &Self) -> Self {
        self.store
            .kept_checkpoints
            .clone_from(&other.store.kept_checkpoints);
        self
    }

    #[must_use]
    pub fn with_child_preload(mut self) -> Self {
        self.store.kept_checkpoints = Some(Arc::new(KeptCheckpoints::new()));
        self
    }

    #[must_use]
    pub fn peeked_journal(
        &self,
        root_session_id: &str,
    ) -> nanocode_agent_core::backend::ChildJournal {
        crate::child_journal::peeked_journal(self.store(), root_session_id)
    }

    pub fn forget_children(&self) {
        if let Some(kept) = &self.store.kept_checkpoints {
            kept.forget();
        }
    }

    #[must_use]
    pub fn kept_children(&self) -> usize {
        self.store
            .kept_checkpoints
            .as_deref()
            .map_or(0, KeptCheckpoints::len)
    }

    #[must_use]
    pub fn child_reuse(&self) -> ChildReuse {
        self.store
            .kept_checkpoints
            .as_deref()
            .map(KeptCheckpoints::reuse)
            .unwrap_or_default()
    }

    pub async fn preload_child(&self, id: &str) -> Result<ChildPreload> {
        let Some(kept) = &self.store.kept_checkpoints else {
            return Ok(ChildPreload::default());
        };
        let Some(state) = self.peek_head(id).await? else {
            return Ok(ChildPreload::default());
        };
        let Some(key) = latest_key(&state) else {
            return Ok(ChildPreload::default());
        };
        if kept.key(id).as_deref() == Some(key.as_str()) {
            return Ok(ChildPreload {
                kept: true,
                unchanged: true,
                ..ChildPreload::default()
            });
        }
        let previous = kept.take(id).map(KeptCheckpoint::into_previous);
        let Some(((checkpoint, payload, records, hydrated), adv)) = self
            .load_checkpoint_with(id, &state, false, previous)
            .await?
        else {
            return Ok(ChildPreload::default());
        };
        let bytes = checkpoint_bytes(&checkpoint);
        let kept = kept.keep(
            id,
            KeptCheckpoint {
                key,
                checkpoint,
                payload,
                records,
                hydrated,
            },
        );
        Ok(ChildPreload {
            kept,
            unchanged: false,
            whole: adv.whole,
            reused: adv.reused,
            decoded: adv.decoded,
            bytes,
        })
    }

    pub fn forget_payloads(&self) {
        if let Some(memo) = &self.store.payload_memo {
            memo.forget();
        }
    }

    #[must_use]
    pub fn kept_payloads(&self) -> usize {
        self.store
            .payload_memo
            .as_deref()
            .map_or(0, PayloadMemo::len)
    }

    #[must_use]
    pub const fn terminal_receipt_limit(&self) -> Option<usize> {
        self.store.terminal_receipt_limit
    }

    #[must_use]
    pub const fn with_logged_prompts(mut self) -> Self {
        self.store.logged_prompts = true;
        self
    }

    #[must_use]
    pub const fn logged_prompts(&self) -> bool {
        self.store.logged_prompts
    }

    #[must_use]
    pub const fn with_deferred_start(mut self) -> Self {
        self.store.deferred_start = true;
        self
    }

    #[must_use]
    pub fn reader(&self) -> Option<SessionReader> {
        self.reader.clone()
    }

    pub async fn list(&self) -> Result<Vec<SessionSummary>> {
        self.list_page(None, usize::MAX, |_| true).await
    }

    pub async fn list_page(
        &self,
        workspace: Option<&Path>,
        limit: usize,
        keep: impl Fn(&SessionRecord) -> bool,
    ) -> Result<Vec<SessionSummary>> {
        let wanted = |r: &SessionRecord| {
            workspace.is_none_or(|w| r.workspace.as_deref() == Some(w)) && keep(r)
        };
        let Some(listed) = self.store().list_summaries(usize::MAX).await? else {
            let ids = self.store().list_states(usize::MAX).await?;
            let mut sessions: Vec<_> = nanocode_sync::try_join_in_order(
                ids.iter()
                    .filter(|id| !is_auxiliary_state(id))
                    .map(|id| self.summary(id)),
            )
            .await?
            .into_iter()
            .flatten()
            .filter(|s| wanted(&s.record))
            .collect();
            sessions.sort_by_key(|s| Reverse(s.record.updated_at_ms));
            sessions.truncate(limit);
            return Ok(sessions);
        };
        self.summaries_page(listed, workspace, limit, wanted).await
    }

    pub async fn newest_page(
        &self,
        workspace: &Path,
        limit: usize,
        keep: impl Fn(&SessionRecord) -> bool + Send + Sync + 'static,
    ) -> Result<Vec<SessionSummary>> {
        let keep = Arc::new(keep);
        if let Some(scope) = workspace.to_str() {
            let filter: SummaryFilter = {
                let ws = workspace.to_path_buf();
                let keep = Arc::clone(&keep);
                Arc::new(move |state_id: &str, summary: &StateSummary| {
                    !is_auxiliary_state(state_id)
                        && serde_json::from_str::<SessionRecord>(&summary.value).map_or(true, |r| {
                            r.workspace.as_deref() == Some(ws.as_path()) && keep(&r)
                        })
                })
            };
            if let Some(listed) = self
                .store()
                .newest_summaries(scope.to_owned(), limit, filter)
                .await?
            {
                return self
                    .summaries_page(listed, Some(workspace), limit, |r| {
                        r.workspace.as_deref() == Some(workspace) && keep(r)
                    })
                    .await;
            }
        }
        self.list_page(Some(workspace), limit, |r| keep(r)).await
    }

    pub async fn brief_page(
        &self,
        workspace: Option<&Path>,
        limit: usize,
        origins: impl Fn(Origin) -> bool + Send + Sync + 'static,
    ) -> Result<Vec<SessionBrief>> {
        let scope = workspace.map(Path::to_str);
        if origins(Origin::Root) && scope.is_none_or(|s| s.is_some()) {
            let filter: BriefFilter = Arc::new(|id: &str| !is_auxiliary_state(id));
            if let Some(listed) = self
                .store()
                .list_briefs(scope.flatten().map(str::to_owned), limit, filter)
                .await?
            {
                return Ok(listed
                    .into_iter()
                    .map(|s| SessionBrief {
                        preview: s.preview,
                        session_id: s.state_id,
                        updated_at_ms: s.updated_at_ms,
                        workspace: s.scope.map(PathBuf::from),
                    })
                    .collect());
            }
        }
        let sessions = match workspace {
            Some(ws) if limit < usize::MAX => {
                self.newest_page(ws, limit, move |r| origins(r.lineage.origin))
                    .await?
            }
            _ => {
                self.list_page(workspace, limit, |r| origins(r.lineage.origin))
                    .await?
            }
        };
        Ok(sessions.into_iter().map(SessionBrief::from).collect())
    }

    async fn summaries_page(
        &self,
        listed: Vec<ListedState>,
        workspace: Option<&Path>,
        limit: usize,
        wanted: impl Fn(&SessionRecord) -> bool,
    ) -> Result<Vec<SessionSummary>> {
        let mut candidates = Vec::with_capacity(listed.len());
        let mut unknown = Vec::new();
        for state in listed
            .into_iter()
            .filter(|s| !is_auxiliary_state(&s.state_id))
        {
            match state.summary {
                ListedSummary::Listed(s)
                    if !s
                        .scope
                        .as_deref()
                        .is_some_and(|sc| workspace.is_some_and(|w| Path::new(sc) != w)) =>
                {
                    candidates.push(Candidate::Listed(s));
                }
                ListedSummary::Unknown => unknown.push(state.state_id),
                _ => {}
            }
        }
        candidates.extend(
            self.remember_revised(unknown)
                .await?
                .into_iter()
                .map(Candidate::Read),
        );
        candidates.sort_by_cached_key(|c| Reverse(c.updated_at_ms()));
        let mut sessions = Vec::new();
        for candidate in candidates {
            if sessions.len() == limit {
                break;
            }
            let session = match candidate {
                Candidate::Listed(s) => SessionSummary {
                    record: serde_json::from_str(&s.value)?,
                    preview: s.preview,
                },
                Candidate::Read(s) => s,
            };
            if wanted(&session.record) {
                sessions.push(session);
            }
        }
        Ok(sessions)
    }

    async fn remember_revised(
        &self,
        ids: impl IntoIterator<Item = String>,
    ) -> Result<Vec<SessionSummary>> {
        let mut known = Vec::new();
        let mut read = Vec::new();
        for state_id in ids {
            let Some((revision, summary)) = self.revised_summary(&state_id).await? else {
                continue;
            };
            known.push(KnownSummary {
                state_id,
                revision,
                summary: summary.as_ref().map(listed_summary).transpose()?,
            });
            read.extend(summary);
        }
        if !known.is_empty() {
            self.store().remember_summaries(known).await?;
        }
        Ok(read)
    }

    pub async fn summarize(&self, session_ids: &[String]) -> Result<()> {
        let ids = session_ids
            .iter()
            .filter(|id| !is_auxiliary_state(id))
            .cloned();
        self.remember_revised(ids).await?;
        Ok(())
    }

    async fn revised_summary(&self, id: &str) -> Result<Option<RevisedSummary>> {
        let Some(state) = self.peek_head(id).await? else {
            return Ok(None);
        };
        let revision = state.revision();
        if !is_listed(&state) {
            return Ok(Some((revision, None)));
        }
        let preview = self.first_prompt(id, &state).await?;
        let Some(record) = self.state_record(id, &state).await? else {
            return Ok(Some((revision, None)));
        };
        let preview = preview.or_else(|| record.event_preview.clone());
        Ok(Some((revision, Some(SessionSummary { record, preview }))))
    }

    pub async fn query(&self, query: &SessionQuery) -> Result<SessionPage> {
        self.require_reader()?.query(query).await
    }

    pub async fn events(&self, session_id: &str, range: &EventRange) -> Result<EventPage> {
        self.require_reader()?.events(session_id, range).await
    }

    pub async fn search_events(&self, query: &EventQuery) -> Result<EventHits> {
        self.require_reader()?.search_events(query).await
    }

    pub async fn read_records(
        &self,
        session_id: &str,
        keys: &[String],
    ) -> Result<Vec<Option<String>>> {
        self.require_reader()?.read_records(session_id, keys).await
    }

    fn require_reader(&self) -> Result<&SessionReader> {
        self.reader.as_ref().ok_or_else(|| {
            Error::Store(StoreError::Backend(
                "this store does not support non-fencing reads".to_owned(),
            ))
        })
    }

    pub async fn summary(&self, id: &str) -> Result<Option<SessionSummary>> {
        Ok(self.revised_summary(id).await?.and_then(|(_, s)| s))
    }

    pub async fn record(&self, id: &str) -> Result<Option<SessionRecord>> {
        Ok(self.record_and_base(id).await?.map(|(r, _)| r))
    }

    pub async fn record_and_base(&self, id: &str) -> Result<Option<RecordAndBase>> {
        let Some(state) = self.peek(id).await?.filter(is_listed) else {
            return Ok(None);
        };
        let base = latest_key(&state);
        Ok(self.state_record(id, &state).await?.map(|r| (r, base)))
    }

    pub async fn latest_checkpoint_key(&self, id: &str) -> Result<Option<String>> {
        Ok(self
            .peek_head(id)
            .await?
            .filter(is_listed)
            .and_then(|s| latest_key(&s)))
    }

    async fn with_loading<T>(&self, id: &str, fut: impl Future<Output = Result<T>>) -> Result<T> {
        let began = self.store.loading(id);
        let loaded = fut.await;
        drop(began);
        self.store.loaded(id).await;
        loaded
    }

    pub async fn load(&self, id: &str) -> Result<StoredSession> {
        self.with_loading(id, async {
            let state = self.require(id).await?;
            let (checkpoint, checkpoint_payload, hydrated) =
                unpack_checkpoint(self.loaded_checkpoint(id, &state, false).await?);
            let record = self.resolve_record(id, &state, checkpoint.as_ref())?;
            let turns = self.state_turns(id, &state).await?;
            let progress = self.progress(id, &state, record.family()).await?;
            let (transcript, turns) = match (&progress, &checkpoint) {
                (Some((_, view, steers)), _) => {
                    let mut transcript = {
                        let admitted = admitted_turns(&turns, &state);
                        value_transcript(&self.formats, view, record.family(), &admitted)?
                    };
                    transcript.extend(steers.iter().cloned().map(TranscriptItem::User));
                    (Transcript::Read(transcript), turns)
                }
                (None, Some(_)) => (
                    Transcript::Checkpoint {
                        family: record.family(),
                        steers: turns
                            .iter()
                            .map(|t| admitted_steers(&state, &t.id))
                            .collect(),
                    },
                    turns,
                ),
                (None, None) if turns.is_empty() => match self.facts_history(id).await? {
                    Some((items, turns)) => (Transcript::Read(items), turns),
                    None => (Transcript::Read(Vec::new()), turns),
                },
                (None, None) => (Transcript::Read(Vec::new()), turns),
            };
            let mut stored = StoredSession {
                summary: SessionSummary {
                    record,
                    preview: None,
                },
                transcript,
                turns,
                in_progress: progress.map(|(op, _, _)| op),
                checkpoint,
                formats: self.formats.clone(),
                loaded: self.make_loaded(id, &state, checkpoint_payload, hydrated),
            };
            stored.summary.preview = match stored.turns.iter().find_map(|t| t.preview.clone()) {
                Some(preview) => Some(preview),
                None => stored
                    .transcript()?
                    .into_iter()
                    .find_map(|item| match item {
                        TranscriptItem::User(text) => Some(text),
                        _ => None,
                    }),
            };
            Ok(stored)
        })
        .await
    }

    pub async fn advance(
        &self,
        id: &str,
        mut previous: StoredSession,
    ) -> Result<(StoredSession, Advance)> {
        let state = self.require(id).await?;
        let usable = previous.loaded.store.is(&self.store) && previous.loaded.state_id == id;
        let head_key = latest_key(&state);
        let ((checkpoint, checkpoint_payload, hydrated), advance) = if usable
            && head_key.is_some()
            && head_key == previous.loaded.checkpoint_key
            && previous.checkpoint.is_some()
        {
            (
                (
                    previous.checkpoint.take(),
                    previous.loaded.checkpoint_payload.take(),
                    previous.loaded.hydrated.take(),
                ),
                Advance {
                    kept: true,
                    ..Advance::default()
                },
            )
        } else {
            let earlier = previous
                .checkpoint
                .take()
                .filter(|_| usable)
                .map(|checkpoint| Previous {
                    checkpoint,
                    hydrated: previous.loaded.hydrated.take(),
                });
            match self
                .load_checkpoint_with(id, &state, false, earlier)
                .await?
            {
                Some((loaded, advance)) => (unpack_checkpoint(Some(loaded)), advance),
                None => ((None, None, None), Advance::whole()),
            }
        };
        let record = self.resolve_record(id, &state, checkpoint.as_ref())?;
        let turns = self.state_turns(id, &state).await?;
        let preview = turns
            .iter()
            .find_map(|t| t.preview.clone())
            .or(previous.summary.preview);
        Ok((
            StoredSession {
                summary: SessionSummary { record, preview },
                transcript: Transcript::Read(Vec::new()),
                turns,
                in_progress: None,
                checkpoint,
                formats: self.formats.clone(),
                loaded: self.make_loaded(id, &state, checkpoint_payload, hydrated),
            },
            advance,
        ))
    }

    pub async fn load_resumable(&self, id: &str) -> Result<ResumableSession> {
        self.with_loading(id, self.load_resumable_inner(id, false))
            .await
    }

    pub async fn load_resumable_deferred(&self, id: &str) -> Result<ResumableSession> {
        self.with_loading(id, self.load_resumable_inner(id, true))
            .await
    }

    async fn load_resumable_inner(&self, id: &str, defers: bool) -> Result<ResumableSession> {
        let state = self.require_head(id).await?;
        let defers = defers && !crate::sim::mutated(crate::sim::Mutation::ResumableReadsHistory);
        let (checkpoint, checkpoint_payload, hydrated) =
            unpack_checkpoint(self.loaded_checkpoint(id, &state, defers).await?);
        let record = self.resolve_record(id, &state, checkpoint.as_ref())?;
        let pending = self
            .stored_turns(id, state.pending_operations(), true)
            .await?;
        Ok(ResumableSession {
            checkpoint,
            pending,
            record,
            formats: self.formats.clone(),
            loaded: self.make_loaded(id, &state, checkpoint_payload, hydrated),
        })
    }

    pub async fn turns(&self, id: &str) -> Result<Vec<StoredTurn>> {
        let state = self.require(id).await?;
        self.state_turns(id, &state).await
    }

    pub async fn pending_turns(&self, id: &str) -> Result<Vec<StoredTurn>> {
        match self.require_head(id).await {
            Ok(state) => {
                self.stored_turns(id, state.pending_operations(), false)
                    .await
            }
            Err(Error::SessionNotFound { .. }) if self.store.facts_only() => Ok(self
                .facts_history(id)
                .await?
                .map_or_else(Vec::new, |(_, turns)| {
                    turns
                        .into_iter()
                        .filter(|t| t.status == TurnStatus::Pending)
                        .collect()
                })),
            Err(error) => Err(error),
        }
    }

    pub async fn resumable(&self, id: &str) -> Result<Option<Resumable>> {
        let Some(state) = self.peek_head(id).await? else {
            return Ok(None);
        };
        if let Some(record) = state.session().cloned() {
            return Ok(Some(Resumable {
                pending: self
                    .stored_turns(id, state.pending_operations(), false)
                    .await?,
                checkpointed: state.latest_checkpoint().is_some(),
                record,
            }));
        }
        match self.load(id).await {
            Ok(s) => Ok(Some(Resumable {
                record: s.summary.record,
                pending: s
                    .turns
                    .into_iter()
                    .filter(|t| t.status == TurnStatus::Pending)
                    .collect(),
                checkpointed: s.checkpoint.is_some(),
            })),
            Err(Error::SessionNotFound { .. }) => Ok(None),
            Err(error) => Err(error),
        }
    }

    pub async fn turn(&self, id: &str, request_id: &str) -> Result<Option<StoredTurn>> {
        match self.require_head(id).await {
            Ok(mut state) => {
                if state.operation(request_id).is_none() && !state.receipts_exclude(request_id) {
                    state
                        .hydrate(&mut self.store(), id, &mut HashSet::new(), true)
                        .await?;
                }
                if let Some(op) = state.operation(request_id) {
                    return Ok(self
                        .stored_turns(id, vec![(request_id, op)], false)
                        .await?
                        .pop());
                }
            }
            Err(Error::SessionNotFound { .. }) if self.store.facts_only() => {}
            Err(error) => return Err(error),
        }
        Ok(self
            .facts_history(id)
            .await?
            .and_then(|(_, turns)| turns.into_iter().find(|t| t.id == request_id)))
    }

    pub async fn unfinished(&self, stored: &StoredSession) -> Result<Option<Unfinished>> {
        let id = &stored.summary.record.session_id;
        let Some(state) = self.peek(id).await? else {
            return Ok(None);
        };
        let Some((turn, operation)) = state.first_pending_operation() else {
            return Ok(None);
        };
        let turn = turn.to_owned();
        let input: Value = self.decode_payload(id, &operation.input).await?;
        let Some(prompt) = prompt_input(&input) else {
            return Err(invalid(format!(
                "session `{id}` holds unfinished turn `{turn}` whose input is not a prompt"
            )));
        };
        let mut facts = seed_prompt_facts(&turn, prompt)?;
        let continuation = match &operation.continuation {
            Some(c) => Some(self.decode_payload(id, c).await?),
            None => None,
        };
        let mut steps = Vec::with_capacity(operation.steps.len());
        for (key, step) in &operation.steps {
            let output = match &step.status {
                StepStatus::EffectPending => None,
                StepStatus::Completed(out) => Some(self.decode_payload(id, out).await?),
            };
            steps.push(UnfinishedStep {
                key: key.clone(),
                kind: step.kind.clone(),
                input: self.decode_payload(id, &step.input).await?,
                output,
            });
        }
        let mut steers = Vec::with_capacity(operation.steers.len());
        for (index, steer) in (operation.retired_steers + 1..).zip(&operation.steers) {
            steers.push(UnfinishedSteer {
                index,
                message_id: steer.message_id.clone(),
                input: self.decode_payload(id, &steer.input).await?,
                accepted_after: steer.accepted_after_model_call_index,
                model_call: steer.model_call_index,
            });
        }
        let checkpoint = stored
            .checkpoint
            .as_ref()
            .map(Checkpoint::value)
            .transpose()?;
        let unfinished = UnfinishedTurn {
            turn: turn.clone(),
            prompt: prompt.clone(),
            first: facts.len() as u64 + 1,
            continuation,
            steps,
            steers,
            retired_model_calls: operation.retired_model_calls,
        };
        let Some(backend) = self
            .formats
            .family(stored.summary.record.family())?
            .unfinished_facts(self.payload_reader(id), checkpoint.as_deref(), &unfinished)
            .await?
        else {
            return Ok(Some(Unfinished::Unsupported));
        };
        facts.extend(backend.turn);
        Ok(Some(Unfinished::Seeded {
            turn,
            settled: backend.settled,
            facts,
        }))
    }

    pub async fn seed_turns(&self, id: &str) -> Result<Vec<SeedFact>> {
        let Some(mut state) = self.peek_head(id).await? else {
            return Ok(Vec::new());
        };
        let sealed = state.sealed(&mut self.store(), id).await?;
        let turns = self
            .sorted_prompt_turns(id, state.operations().iter().chain(sealed.iter()))
            .await?;
        let Some((turn, input, (outcome, status))) = turns.iter().rev().find_map(|turn| {
            let outcome = match turn.status {
                TurnStatus::Pending => return None,
                TurnStatus::Completed => (Outcome::Completed, "completed"),
                TurnStatus::Failed => (Outcome::Failed, "failed"),
                TurnStatus::Cancelled => (Outcome::Cancelled, "cancelled"),
            };
            prompt_input(&turn.input).map(|input| (turn, input, outcome))
        }) else {
            return Ok(Vec::new());
        };
        let result = raw_value(&serde_json::json!({
            "type": "result",
            "request_id": turn.id,
            "status": status,
        }))?;
        let mut facts = seed_prompt_facts(&turn.id, input)?;
        facts.push(Fact::Marker(Marker::Status {
            turn: turn.id.clone(),
            status: FactStatus::Finished {
                last: 2,
                cost_usd: None,
                outcome,
                result,
            },
        }));
        assert_eq!(facts.len(), 3, "a carried turn opens, prompts and closes");
        Ok(facts)
    }

    pub async fn answers_after(
        &self,
        id: &str,
        request_id: &str,
    ) -> Result<Option<Vec<(String, String)>>> {
        let Some(facts) = self.facts_log() else {
            return Ok(None);
        };
        Ok(facts
            .answers_after(id.to_owned(), request_id.to_owned())
            .await?)
    }

    pub async fn completed_after(&self, id: &str, request_id: &str) -> Result<Vec<String>> {
        let state = if crate::sim::mutated(crate::sim::Mutation::TurnRereadsSession) {
            self.peek(id).await?
        } else {
            self.peek_head(id).await?
        };
        let Some(mut state) = state else {
            return Ok(Vec::new());
        };
        let sealed = state
            .sealed_since(&mut self.store(), id, request_id)
            .await?;
        let every = || state.operations().iter().chain(sealed.iter());
        let Some(since) = every()
            .find(|(op_id, _)| op_id.as_str() == request_id)
            .map(|(_, op)| op.accepted_order())
        else {
            return Ok(Vec::new());
        };
        let mut completed: Vec<(u64, String)> = every()
            .filter(|(_, op)| {
                op.accepted_order() > since
                    && matches!(op.status, OperationStatus::Completed { .. })
            })
            .map(|(op_id, op)| (op.accepted_order(), op_id.clone()))
            .collect();
        completed.sort_unstable();
        Ok(completed.into_iter().map(|(_, id)| id).collect())
    }

    pub async fn steer_read(&self, id: &str, message_id: &str) -> Result<Option<bool>> {
        if let Some(facts) = self.facts_log()
            && let Some(read) = facts
                .steer_read(id.to_owned(), message_id.to_owned())
                .await?
        {
            return Ok(read);
        }
        let Some(state) = self.peek(id).await? else {
            return Ok(None);
        };
        let mut pending = false;
        for op in state.operations().values() {
            if op
                .steer_receipts
                .get(message_id)
                .is_none_or(|r| r.withdrawn)
            {
                continue;
            }
            if op.steer_read(message_id) {
                return Ok(Some(true));
            }
            if !op.status.is_terminal() {
                pending = true;
            }
        }
        Ok((!pending).then_some(false))
    }

    pub async fn continuation_ahead(
        &self,
        id: &str,
        request_id: Option<&str>,
    ) -> Result<Option<ContinuationAhead>> {
        fn lookup<'a>(
            state: &'a DurableState,
            request_id: Option<&'a str>,
        ) -> Option<(&'a str, &'a OperationState)> {
            match request_id {
                Some(id) => state.operation(id).map(|op| (id, op)),
                None => state.first_pending_operation(),
            }
        }
        let mut state = self.require_head(id).await?;
        if lookup(&state, request_id).is_none()
            && !request_id.is_some_and(|r| state.receipts_exclude(r))
        {
            state
                .hydrate(&mut self.store(), id, &mut HashSet::new(), true)
                .await?;
        }
        let Some((op_id, op)) = lookup(&state, request_id) else {
            return Ok(None);
        };
        let (Some(cont), Some(family)) =
            (&op.continuation, state.session().map(SessionRecord::family))
        else {
            return Ok(None);
        };
        let loaded = self.load_payload(id, cont).await?;
        let key = loaded.key().to_owned();
        let Some(cursor) = self
            .formats
            .family(family)?
            .hydrate_cursor(self.payload_reader(id), loaded.decode()?)
            .await?
        else {
            return Ok(None);
        };
        Ok(Some(ContinuationAhead::new(op_id.to_owned(), key, cursor)))
    }

    pub async fn session(&self, record: SessionRecord) -> Result<DurableSession> {
        let session = DurableSession::open_shared_described(
            self.store(),
            record.session_id.clone(),
            None,
            Some(record),
        )
        .await?;
        self.publish_opened(session).await
    }

    async fn publish_opened(&self, session: DurableSession) -> Result<DurableSession> {
        if self.reader.is_some() && self.store.supports_summaries() {
            let state = session.state().await?;
            if state.session().is_some() && is_listed(&state) {
                session.append(SessionWrite::default()).await?;
            }
        }
        Ok(session)
    }

    pub async fn prepare_session(&self, record: SessionRecord) -> Result<DurableSession> {
        DurableSession::prepare_new(self.store(), record).await
    }

    pub async fn recovery_checkpoint(
        &self,
        journal: SessionCheckpoint,
    ) -> Result<SessionCheckpoint> {
        Ok(self.recovery(journal).await?.0)
    }

    pub async fn recovery(
        &self,
        journal: SessionCheckpoint,
    ) -> Result<(SessionCheckpoint, Option<String>)> {
        journal.validate().map_err(invalid_err)?;
        let id = journal.session_id();
        let Some(state) = self.peek_head(id).await? else {
            return Ok((journal, None));
        };
        let checkpoint = self.loaded_checkpoint(id, &state, false).await?;
        let record = match (state.session(), &checkpoint) {
            (Some(r), _) => r.clone(),
            (None, Some((cp, ..))) => self.infer_record(id, cp.head())?,
            (None, None) => return Ok((journal, None)),
        };
        if record.family() != journal.family() || record.lineage != *journal.lineage() {
            return Err(invalid(
                "child journal identity differs from its durable session",
            ));
        }
        let provider = is_listed(&state).then(|| record.provider.clone()).flatten();
        let checkpoint = match checkpoint {
            Some((cp, ..)) => session_checkpoint(&self.formats, &record, &*cp.value()?)?,
            None => journal,
        };
        Ok((checkpoint, provider))
    }

    pub async fn resume(&self, id: &str) -> Result<DurableSession> {
        let (record, stored) = self.resume_record(id, None).await?;
        let session =
            DurableSession::open_shared_described(self.store(), id.to_owned(), None, record)
                .await?
                .stored_as(stored);
        self.publish_opened(session).await
    }

    pub async fn prepare_resume(&self, id: &str) -> Result<DurableSession> {
        self.prepare_resume_with(id, None).await
    }

    async fn prepare_resume_with(
        &self,
        id: &str,
        loaded: Option<(&str, &Value)>,
    ) -> Result<DurableSession> {
        let (record, stored) = self.resume_record(id, loaded).await?;
        Ok(
            DurableSession::prepare_shared_described(self.store(), id.to_owned(), None, record)
                .await?
                .stored_as(stored),
        )
    }

    pub async fn prepare_resume_loaded(&self, stored: &StoredSession) -> Result<DurableSession> {
        self.prepare_borrowed(&stored.summary.record, &stored.checkpoint, &stored.loaded)
            .await
    }

    pub async fn prepare_resume_taking(
        &self,
        stored: &mut StoredSession,
    ) -> Result<DurableSession> {
        self.prepare_taking(
            &stored.summary.record,
            &mut stored.checkpoint,
            &mut stored.loaded,
        )
        .await
    }

    pub async fn prepare_resume_resumable(
        &self,
        resumable: &ResumableSession,
    ) -> Result<DurableSession> {
        self.prepare_borrowed(&resumable.record, &resumable.checkpoint, &resumable.loaded)
            .await
    }

    pub async fn prepare_resume_resumable_taking(
        &self,
        resumable: &mut ResumableSession,
    ) -> Result<DurableSession> {
        self.prepare_taking(
            &resumable.record,
            &mut resumable.checkpoint,
            &mut resumable.loaded,
        )
        .await
    }

    async fn prepare_borrowed(
        &self,
        record: &SessionRecord,
        checkpoint: &Option<Checkpoint>,
        loaded: &Loaded,
    ) -> Result<DurableSession> {
        self.prepare_loaded(
            record,
            checkpoint.as_ref().map(Cow::Borrowed),
            loaded,
            loaded.hydrated.clone(),
        )
        .await
    }

    async fn prepare_taking(
        &self,
        record: &SessionRecord,
        checkpoint: &mut Option<Checkpoint>,
        loaded: &mut Loaded,
    ) -> Result<DurableSession> {
        let (cp, hydrated) = (checkpoint.take().map(Cow::Owned), loaded.hydrated.take());
        self.prepare_loaded(record, cp, loaded, hydrated).await
    }

    async fn prepare_loaded(
        &self,
        record: &SessionRecord,
        checkpoint: Option<Cow<'_, Checkpoint>>,
        loaded: &Loaded,
        hydrated: Option<Hydrated>,
    ) -> Result<DurableSession> {
        if !loaded.store.is(&self.store) {
            return Err(invalid(
                "the stored session was loaded from a different session store",
            ));
        }
        let id = &record.session_id;
        if *id != loaded.state_id {
            return Err(invalid("the stored session identity changed after loading"));
        }
        let state = if loaded.record_inferred {
            let inferred = match (&loaded.checkpoint_key, checkpoint.as_deref()) {
                (Some(key), Some(cp)) => Some((key.as_str(), cp.head())),
                _ => None,
            };
            self.prepare_resume_with(id, inferred).await?
        } else {
            DurableSession::prepare_shared_described(self.store(), id.clone(), None, None)
                .await?
                .stored_as(Some(record.clone()))
        };
        if let (Some(key), Some(cp)) = (&loaded.checkpoint_key, checkpoint) {
            state.preload_checkpoint(
                key.clone(),
                cp.into_owned(),
                loaded.checkpoint_payload.clone(),
                hydrated,
            );
        }
        Ok(state)
    }

    async fn resume_record(
        &self,
        id: &str,
        loaded: Option<(&str, &Value)>,
    ) -> Result<(Option<SessionRecord>, Option<SessionRecord>)> {
        let state = self.require_head(id).await?;
        if let Some(stored) = state.session() {
            return Ok((None, Some(stored.clone())));
        }
        if let (Some(payload), Some((key, cp))) = (state.latest_checkpoint(), loaded)
            && payload.key() == key
        {
            return Ok((Some(self.infer_record(id, cp)?), None));
        }
        let inferred = self
            .native_checkpoint(id, &state)
            .await?
            .map(|cp| self.infer_record(id, &cp))
            .transpose()?;
        Ok((inferred, None))
    }

    pub async fn cancel_pending(&self, id: &str, to: CancelTo) -> Result<Option<CancelledPending>> {
        let session = self.resume(id).await?;
        let pending: Vec<(String, EncodedPayload)> = session
            .state()
            .await?
            .pending_operations()
            .into_iter()
            .map(|(op, state)| (op.to_owned(), state.input.clone()))
            .collect();
        if pending.is_empty() {
            return Ok(Some(CancelledPending::default()));
        }
        let (owner, latest) = session.acquire_agent().await?;
        let mut unresolved = None;
        let checkpoint = match to {
            CancelTo::Latest => latest,
            CancelTo::Checkpoint(base) => match session.resolve(&base).await {
                Ok(_) => Some(base),
                Err(error) => {
                    unresolved = Some(error.to_string());
                    latest
                }
            },
            CancelTo::Fresh => None,
        };
        let Some(checkpoint) = checkpoint else {
            drop(owner.shutdown().await);
            return Ok(None);
        };
        let cancelled = async {
            for (op, input) in &pending {
                let input = session.resolve(input).await?;
                let input = RawValue::from_string(input.json()?.to_owned()).map_err(invalid_err)?;
                owner
                    .admit_typed::<_, Value, Value>(op.clone(), &*input)
                    .await?;
                owner.begin_attempt(op.clone()).await?;
                owner.cancel(op.clone(), Some(checkpoint.clone())).await?;
            }
            Ok(())
        }
        .await;
        drop(owner.shutdown().await);
        cancelled.map(|()| {
            Some(CancelledPending {
                cancelled: pending.len(),
                checkpoint: Some(checkpoint),
                unresolved,
            })
        })
    }

    pub async fn branch(
        &self,
        id: &str,
        at: BranchPoint,
        workspace: Option<PathBuf>,
    ) -> Result<SessionSummary> {
        self.branch_with(id, at, workspace, |selected, _| Ok(selected))
            .await
    }

    pub async fn branch_with(
        &self,
        id: &str,
        at: BranchPoint,
        workspace: Option<PathBuf>,
        transform: impl FnOnce(Option<Value>, Option<&Value>) -> Result<Option<Value>>,
    ) -> Result<SessionSummary> {
        let state = self.require(id).await?;
        if !state.pending_operations().is_empty() {
            return Err(invalid(
                "conversation rewind refuses pending operations; settle or reconcile them first",
            ));
        }
        let mut record = self.source_record(id, &state).await?;
        let (selected, boundary) = match self.inherited_point(id, &state, &at).await? {
            Some((selected, boundary)) => (selected.map(|p| (id.to_owned(), p)), boundary),
            None => (
                self.local_point(id, &state, &at)?,
                self.boundary(id, &state, &at).await?,
            ),
        };
        let branch_id = nanocode_platform::uuid_v7().to_string();
        let selected = match selected {
            Some((holder, payload)) => Some(
                self.hydrate(&holder, &payload, Some(record.family()))
                    .await?,
            ),
            None => None,
        };
        let latest = self.native_checkpoint(id, &state).await?;
        let mut native = transform(selected, latest.as_ref())?;
        if let (Some(ws), Some(Value::Object(obj))) = (&workspace, native.as_mut())
            && obj.contains_key("workspace")
        {
            obj.insert("workspace".into(), Value::String(ws.display().to_string()));
        }
        record = record.derive(branch_id, Origin::Branch);
        record.branch = Some(boundary);
        if workspace.is_some() {
            record.workspace = workspace;
        }
        let checkpoint = native
            .map(|v| self.encode_native(record.family(), v))
            .transpose()?;
        record.start_checkpoint = checkpoint.as_ref().map(|p| p.key().to_owned());
        let preview = match &at {
            BranchPoint::Before(_) => None,
            _ => self.first_prompt(id, &state).await?,
        };
        self.publish(record.clone(), checkpoint, preview.clone())
            .await?;
        Ok(SessionSummary { record, preview })
    }

    pub async fn export_branch(&self, id: &str, at: BranchPoint) -> Result<BranchExport> {
        self.export(id, at, BranchExportMode::AllTurns).await
    }

    pub async fn export_squashed_branch(&self, id: &str, at: BranchPoint) -> Result<BranchExport> {
        self.export(id, at, BranchExportMode::Checkpoint).await
    }

    async fn export(
        &self,
        id: &str,
        at: BranchPoint,
        mode: BranchExportMode,
    ) -> Result<BranchExport> {
        let state = self.require(id).await?;
        let record = self.source_record(id, &state).await?;
        let history = self.history(id, &state).await?;
        let (checkpoint, covered) = history.select(&state, &at)?;
        let index = match mode {
            BranchExportMode::AllTurns => history.index(covered)?,
            BranchExportMode::Checkpoint => {
                squashed_index(checkpoint.as_ref().ok_or_else(no_settled_checkpoint)?)?
            }
        };
        let preview = match at {
            BranchPoint::Before(_) => None,
            _ => self.first_prompt(id, &state).await?,
        };
        Ok(BranchExport {
            mode,
            record,
            boundary: history.boundary(id, covered),
            checkpoint: checkpoint.map(|cp| cp.key().to_owned()),
            inherited: index.key().to_owned(),
            turns: u64::try_from(covered).map_err(|_| history_changed())?,
            preview,
        })
    }

    pub async fn export_page(
        &self,
        id: &str,
        export: &BranchExport,
        cursor: BranchCursor,
        max_bytes: usize,
    ) -> Result<BranchPage> {
        if max_bytes == 0 {
            return Err(invalid("a branch page needs a positive byte budget"));
        }
        let (mut index, roots) = self.exported(id, export).await?;
        let mut index_records = Vec::new();
        index.stage(&mut index_records);
        index_records.sort_unstable_by(|a, b| a.key.cmp(&b.key));
        index_records.dedup_by(|a, b| a.key == b.key);
        let bad_cursor = || {
            invalid(format!(
                "branch cursor at entry {} offset {} is outside the export",
                cursor.entry, cursor.offset
            ))
        };
        let mut entry = usize::try_from(cursor.entry)
            .ok()
            .filter(|e| *e <= roots.len())
            .ok_or_else(bad_cursor)?;
        let mut offset = usize::try_from(cursor.offset).map_err(|_| bad_cursor())?;
        let mut closure = Closure::default();
        if let Some(prev) = entry.checked_sub(1).filter(|_| entry < roots.len()) {
            closure.expand(&self.store, id, &roots[prev]).await?;
        }
        let mut records = Vec::new();
        let mut bytes = 0;
        loop {
            if !records.is_empty() && bytes >= max_bytes {
                return Ok(BranchPage {
                    cursor,
                    next: Some(BranchCursor::at(entry, offset)?),
                    records,
                });
            }
            let remaining = if let Some(root) = roots.get(entry) {
                closure.expand(&self.store, id, root).await?;
                let prev = entry
                    .checked_sub(1)
                    .map_or_else(HashSet::new, |p| closure.reach(&roots[p], &HashSet::new()));
                let mut fresh: Vec<String> = closure.reach(root, &prev).into_iter().collect();
                fresh.sort_unstable();
                if offset > fresh.len() {
                    return Err(bad_cursor());
                }
                let keys = fresh.split_off(offset);
                let values = read_record_batch(&self.store, id, &keys).await?;
                keys.into_iter()
                    .zip(values)
                    .map(|(key, value)| match value {
                        Some(v) => Ok(StoreRecord {
                            key,
                            value: v.into(),
                        }),
                        None => Err(Error::missing_payload(PayloadPart::Record, key, None)),
                    })
                    .collect::<Result<Vec<_>>>()?
            } else {
                index_records.get(offset..).ok_or_else(bad_cursor)?.to_vec()
            };
            for record in remaining {
                let size = record.key.len() + record.value.len();
                if !records.is_empty() && bytes + size > max_bytes {
                    return Ok(BranchPage {
                        cursor,
                        next: Some(BranchCursor::at(entry, offset)?),
                        records,
                    });
                }
                bytes += size;
                records.push(record);
                offset += 1;
            }
            if entry == roots.len() {
                return Ok(BranchPage {
                    cursor,
                    next: None,
                    records,
                });
            }
            entry += 1;
            offset = 0;
        }
    }

    pub async fn export_blobs(&self, id: &str, export: &BranchExport) -> Result<Vec<BlobKey>> {
        let (_, roots) = self.exported(id, export).await?;
        let mut closure = Closure::default();
        for root in &roots {
            closure.expand(&self.store, id, root).await?;
        }
        Ok(closure.blobs.into_iter().collect())
    }

    async fn exported(
        &self,
        id: &str,
        export: &BranchExport,
    ) -> Result<(EncodedPayload, Vec<String>)> {
        let (index, roots) = match export.mode {
            BranchExportMode::AllTurns => {
                let state = self.require(id).await?;
                let history = self.history(id, &state).await?;
                let covered = usize::try_from(export.turns)
                    .ok()
                    .filter(|c| *c <= history.turns.len())
                    .ok_or_else(history_changed)?;
                (
                    history.index(covered)?,
                    history.roots(covered, export.checkpoint.as_deref()),
                )
            }
            BranchExportMode::Checkpoint => {
                let cp = export
                    .checkpoint
                    .as_deref()
                    .ok_or_else(no_settled_checkpoint)?;
                (
                    squashed_index(&EncodedPayload::from_key(cp))?,
                    vec![cp.to_owned()],
                )
            }
        };
        if index.key() != export.inherited {
            return Err(history_changed());
        }
        Ok((index, roots))
    }

    pub async fn import_branch(
        &self,
        session_id: &str,
        export: &BranchExport,
    ) -> Result<BranchImport> {
        let mut store = self.store();
        let published = |record| {
            Stage::Published(SessionSummary {
                record,
                preview: export.preview.clone(),
            })
        };
        let stage = match Self::existing(session_id, store.peek(session_id).await?, export)? {
            Existing::Published(record) => published(record),
            Existing::Absent | Existing::Staged(_) => {
                let owned = store.acquire(session_id, OwnerId::new()).await?;
                match Self::existing(session_id, owned.state, export)? {
                    Existing::Published(record) => published(record),
                    Existing::Staged(state) => Stage::Staged {
                        owner: owned.owner,
                        state,
                    },
                    Existing::Absent => {
                        let mut record = export.record.derive(session_id, Origin::Branch);
                        record.branch = Some(export.boundary.clone());
                        record.start_checkpoint.clone_from(&export.checkpoint);
                        record.inherited = Some(export.inherited.clone());
                        record.importing = Some(Importing {
                            preview: export.preview.clone(),
                            next: Some(BranchCursor::default()),
                        });
                        let mut state = DurableState::default();
                        state.advance_revision(1)?;
                        state.set_session(Some(record));
                        self.commit_state(session_id, &owned.owner, 0, &state, &[], None)
                            .await?;
                        Stage::Staged {
                            owner: owned.owner,
                            state,
                        }
                    }
                }
            }
        };
        Ok(BranchImport {
            sessions: self.clone(),
            session_id: session_id.to_owned(),
            stage,
        })
    }

    fn existing(session_id: &str, stored: StoredState, export: &BranchExport) -> Result<Existing> {
        if stored.payload.is_none() && stored.revision == 0 {
            return Ok(Existing::Absent);
        }
        let state = reduce_peeked(stored)?;
        match state.session() {
            Some(r) if is_branch(r, export) && r.importing.is_some() => Ok(Existing::Staged(state)),
            Some(r) if is_branch(r, export) => Ok(Existing::Published(r.clone())),
            _ => Err(invalid(format!(
                "session {session_id} already exists and is not an import of this branch export"
            ))),
        }
    }

    async fn inherited_point(
        &self,
        id: &str,
        state: &DurableState,
        at: &BranchPoint,
    ) -> Result<Option<(Option<EncodedPayload>, BranchBoundary)>> {
        let (BranchPoint::Through(turn) | BranchPoint::Before(turn)) = at else {
            return Ok(None);
        };
        if state.operation(turn).is_some()
            || state.session().and_then(|r| r.inherited.as_ref()).is_none()
        {
            return Ok(None);
        }
        let history = self.history(id, state).await?;
        if !history.turns[..history.inherited]
            .iter()
            .any(|e| e.turn == *turn)
        {
            return Ok(None);
        }
        let (cp, covered) = history.select(state, at)?;
        Ok(Some((cp, history.boundary(id, covered))))
    }

    async fn history(&self, id: &str, state: &DurableState) -> Result<History> {
        let mut ops: Vec<_> = state
            .operations()
            .iter()
            .filter(|(_, op)| op.status.is_terminal())
            .collect();
        ops.sort_by_key(|(_, op)| op.accepted_order());
        let own = ops.into_iter().map(|(turn, op)| InheritedTurn {
            turn: turn.clone(),
            checkpoint: settled_checkpoint(&op.status).map(EncodedPayload::reference),
            before: None,
        });
        let pruned = state.session().map_or_else(
            || {
                state
                    .operations()
                    .values()
                    .map(OperationState::accepted_order)
                    .min()
                    .is_some_and(|o| o != 1)
            },
            |r| r.history_pruned,
        );
        if pruned {
            return Ok(History {
                start: Start::Unavailable,
                own_start: Start::Unavailable,
                inherited: 0,
                turns: own.collect(),
            });
        }
        let own_start = match Self::start_checkpoint(id, state) {
            Ok(Some((_, cp))) => Start::Checkpoint(cp.reference()),
            Ok(None) => Start::Empty,
            Err(_) => Start::Unavailable,
        };
        let (start, mut turns) = match state.session().and_then(|r| r.inherited.as_deref()) {
            Some(key) => self.inherited(id, key).await?,
            None => (own_start.clone(), Vec::new()),
        };
        let inherited = turns.len();
        let before = match (&own_start, turns.last()) {
            (Start::Checkpoint(cp), Some(last)) if last.checkpoint.as_ref() != Some(cp) => {
                Some(cp.clone())
            }
            _ => None,
        };
        turns.extend(own);
        if let Some(first) = turns.get_mut(inherited) {
            first.before = before;
        }
        Ok(History {
            start,
            own_start,
            inherited,
            turns,
        })
    }

    async fn inherited(&self, id: &str, key: &str) -> Result<(Start, Vec<InheritedTurn>)> {
        let index: Inherited = self
            .decode_payload(id, &EncodedPayload::from_key(key))
            .await?;
        let turns =
            load_sequence(self.payload_reader(id), index.turns, &mut HashSet::new()).await?;
        Ok((index.start, turns))
    }

    async fn state_record(&self, id: &str, state: &DurableState) -> Result<Option<SessionRecord>> {
        if let Some(record) = state.session() {
            return Ok(Some(record.clone()));
        }
        self.native_checkpoint(id, state)
            .await?
            .map(|cp| self.infer_record(id, &cp))
            .transpose()
    }

    async fn source_record(&self, id: &str, state: &DurableState) -> Result<SessionRecord> {
        self.state_record(id, state)
            .await?
            .ok_or_else(|| invalid("source session has no checkpoint to branch from"))
    }

    fn resolve_record(
        &self,
        id: &str,
        state: &DurableState,
        checkpoint: Option<&Checkpoint>,
    ) -> Result<SessionRecord> {
        match (state.session(), checkpoint) {
            (Some(r), _) => Ok(r.clone()),
            (None, Some(cp)) => self.infer_record(id, cp.head()),
            (None, None) => Err(not_found(id)),
        }
    }

    fn make_loaded(
        &self,
        id: &str,
        state: &DurableState,
        checkpoint_payload: Option<CheckpointPayload>,
        hydrated: Option<Hydrated>,
    ) -> Loaded {
        Loaded {
            store: self.store.downgrade(),
            state_id: id.to_owned(),
            checkpoint_key: latest_key(state),
            checkpoint_payload,
            hydrated,
            record_inferred: state.session().is_none(),
        }
    }

    fn local_point(
        &self,
        id: &str,
        state: &DurableState,
        at: &BranchPoint,
    ) -> Result<Option<(String, EncodedPayload)>> {
        let owned = |p: &EncodedPayload| (id.to_owned(), p.clone());
        Ok(match at {
            BranchPoint::Latest => state.latest_checkpoint().map(owned),
            BranchPoint::Through(turn) => {
                let op = state.operation(turn).ok_or_else(unknown_turn)?;
                Some(owned(
                    settled_checkpoint(&op.status).ok_or_else(no_settled_checkpoint)?,
                ))
            }
            BranchPoint::Before(turn) => {
                let selected = state.operation(turn).ok_or_else(unknown_turn)?;
                let prior = state
                    .operations()
                    .values()
                    .filter(|op| op.accepted_order() < selected.accepted_order())
                    .max_by_key(|op| op.accepted_order());
                let complete = state
                    .session()
                    .map_or(selected.accepted_order() == 1, |r| !r.history_pruned);
                match prior {
                    None if complete => Self::start_checkpoint(id, state)?,
                    Some(prior) => Some(owned(settled_checkpoint(&prior.status).ok_or_else(
                        || invalid("checkpoint before the selected turn is unavailable"),
                    )?)),
                    None => {
                        return Err(invalid(
                            "retained history before the selected turn was pruned",
                        ));
                    }
                }
            }
        })
    }

    fn start_checkpoint(
        id: &str,
        state: &DurableState,
    ) -> Result<Option<(String, EncodedPayload)>> {
        let Some(record) = state.session() else {
            return Ok(None);
        };
        if matches!(record.lineage.origin, Origin::Root | Origin::Subagent) {
            return Ok(None);
        }
        match (&record.start_checkpoint, &record.branch) {
            (Some(key), _) => Ok(Some((id.to_owned(), EncodedPayload::from_key(key)))),
            (None, Some(_)) => Ok(None),
            (None, None) => Err(invalid(
                "history before this session's first turn is held by its source session, which this older session record does not pin",
            )),
        }
    }

    async fn boundary(
        &self,
        id: &str,
        state: &DurableState,
        at: &BranchPoint,
    ) -> Result<BranchBoundary> {
        let order = |turn: &str| state.operation(turn).map(OperationState::accepted_order);
        let limit = match at {
            BranchPoint::Latest => state
                .operations()
                .values()
                .filter(|op| settled_checkpoint(&op.status).is_some())
                .map(OperationState::accepted_order)
                .max()
                .unwrap_or(0),
            BranchPoint::Through(turn) => order(turn).ok_or_else(unknown_turn)?,
            BranchPoint::Before(turn) => order(turn).ok_or_else(unknown_turn)?.saturating_sub(1),
        };
        let through_turn = self
            .state_turns(id, state)
            .await?
            .into_iter()
            .rev()
            .find(|t| order(&t.id).is_some_and(|o| o <= limit))
            .map(|t| t.id);
        Ok(BranchBoundary {
            source_session_id: id.to_owned(),
            through_turn,
        })
    }

    async fn publish(
        &self,
        record: SessionRecord,
        checkpoint: Option<EncodedPayload>,
        preview: Option<String>,
    ) -> Result<()> {
        let id = record.session_id.clone();
        let target = self.store().acquire(&id, OwnerId::new()).await?;
        if target.state.revision != 0 || target.state.payload.is_some() {
            return Err(invalid("new branch identity unexpectedly exists"));
        }
        self.commit_published(
            &id,
            &target.owner,
            0,
            DurableState::default(),
            1,
            checkpoint,
            record,
            preview,
        )
        .await
    }

    #[allow(clippy::too_many_arguments)]
    async fn commit_published(
        &self,
        id: &str,
        owner: &OwnerToken,
        base_revision: u64,
        mut state: DurableState,
        next_revision: u64,
        checkpoint: Option<EncodedPayload>,
        record: SessionRecord,
        preview: Option<String>,
    ) -> Result<()> {
        match checkpoint {
            Some(checkpoint) => {
                state.apply_transition(
                    next_revision,
                    Transition::CheckpointCommitted { checkpoint },
                )?;
            }
            None => state.advance_revision(next_revision)?,
        }
        state.set_session(Some(record));
        let records = state.stage_records();
        self.commit_state(id, owner, base_revision, &state, &records, Some(preview))
            .await
    }

    async fn commit_state(
        &self,
        id: &str,
        owner: &OwnerToken,
        revision: u64,
        state: &DurableState,
        records: &[StoreRecord],
        preview: Option<Option<String>>,
    ) -> Result<()> {
        let mut store = self.store();
        let summary = match preview {
            Some(preview) if store.supports_summaries() => {
                summarize(state, preview)?.map_or(SummaryUpdate::Unchanged, SummaryUpdate::Set)
            }
            _ => SummaryUpdate::Unchanged,
        };
        store
            .commit(
                id,
                owner,
                revision,
                StateCommit {
                    payload: &state.checkpoint_payload()?,
                    records,
                    events: &[],
                    summary: &summary,
                    settle: Settle::Durable,
                },
            )
            .await?;
        Ok(())
    }

    fn store(&self) -> SharedStore {
        self.store.clone()
    }

    fn payload_reader<'a>(&'a self, id: &'a str) -> PayloadReader<'a> {
        PayloadReader::store(&self.store, id)
    }

    async fn peek(&self, id: &str) -> Result<Option<DurableState>> {
        let Some(mut state) = self.peek_head(id).await? else {
            return Ok(None);
        };
        state
            .hydrate(&mut self.store(), id, &mut HashSet::new(), true)
            .await?;
        Ok(Some(state))
    }

    async fn peek_head(&self, id: &str) -> Result<Option<DurableState>> {
        let stored = self.store().peek(id).await?;
        if stored.payload.is_none() {
            return Ok(None);
        }
        let state = reduce_peeked(stored)?;
        if state.session().is_some_and(|r| r.importing.is_some()) {
            return Ok(None);
        }
        Ok(Some(state))
    }

    async fn require(&self, id: &str) -> Result<DurableState> {
        self.peek(id).await?.ok_or_else(|| not_found(id))
    }

    async fn require_head(&self, id: &str) -> Result<DurableState> {
        self.peek_head(id).await?.ok_or_else(|| not_found(id))
    }

    async fn load_payload(&self, id: &str, payload: &EncodedPayload) -> Result<EncodedPayload> {
        payload.load(&mut self.store(), id).await
    }

    async fn decode_payload<T: DeserializeOwned>(
        &self,
        id: &str,
        payload: &EncodedPayload,
    ) -> Result<T> {
        self.load_payload(id, payload).await?.decode()
    }

    fn checkpoint_format(
        &self,
        family: Option<HarnessFamily>,
        value: &Value,
    ) -> Result<Arc<dyn CheckpointFormat>> {
        match family {
            Some(family) => self.formats.family(family),
            None => self.formats.owner(value),
        }
    }

    async fn hydrate(
        &self,
        id: &str,
        payload: &EncodedPayload,
        family: Option<HarnessFamily>,
    ) -> Result<Value> {
        let value: Value = self.decode_payload(id, payload).await?;
        if is_portable(&value) {
            return Ok(value);
        }
        self.checkpoint_format(family, &value)?
            .hydrate_noting(self.payload_reader(id), value, &mut HashSet::new())
            .await
    }

    fn encode_native(&self, family: HarnessFamily, value: Value) -> Result<EncodedPayload> {
        if is_portable(&value) {
            portable_checkpoint(&value)?
                .require_family(family)
                .map_err(invalid_err)?;
            return EncodedPayload::encode(&value);
        }
        self.formats.family(family)?.encode(value)
    }

    fn infer_record(&self, id: &str, checkpoint: &Value) -> Result<SessionRecord> {
        let (model, workspace, lineage) = if is_portable(checkpoint) {
            let cp = portable_checkpoint(checkpoint)?;
            (cp.model(), None, cp.lineage().clone())
        } else {
            let model = checkpoint
                .get("model")
                .and_then(|m| serde_json::from_value::<ModelSelection>(m.clone()).ok())
                .ok_or_else(|| invalid("stored checkpoint has no known model"))?;
            if !self.formats.family(model.family())?.owns(checkpoint) {
                return Err(invalid("stored checkpoint model belongs to another family"));
            }
            let workspace = checkpoint
                .get("workspace")
                .and_then(Value::as_str)
                .filter(|w| !w.is_empty())
                .map(PathBuf::from);
            (model, workspace, Lineage::root(id))
        };
        let mut record = SessionRecord::root(id, model, workspace).with_lineage(lineage);
        record.created_at_ms = 0;
        record.updated_at_ms = 0;
        Ok(record)
    }

    async fn progress(
        &self,
        id: &str,
        state: &DurableState,
        family: HarnessFamily,
    ) -> Result<Option<(String, Value, Vec<String>)>> {
        let Some((op_id, op)) = state.first_pending_operation() else {
            return Ok(None);
        };
        let Some(cont) = &op.continuation else {
            return Ok(None);
        };
        let cont: Value = self.decode_payload(id, cont).await?;
        let Some(view) = self
            .formats
            .family(family)?
            .hydrate_continuation(self.payload_reader(id), cont)
            .await?
        else {
            return Ok(None);
        };
        let unbound: Vec<_> = op
            .steers
            .iter()
            .filter(|s| s.model_call_index.is_none())
            .map(|s| s.input.clone())
            .collect();
        let mut steers = Vec::new();
        for input in EncodedPayload::load_many(&unbound, &mut self.store(), id).await? {
            let prompt: Prompt = input.decode()?;
            steers.extend(instruction_text(&prompt.instruction));
        }
        Ok(Some((op_id.to_owned(), view, steers)))
    }

    async fn loaded_checkpoint(
        &self,
        id: &str,
        state: &DurableState,
        defers: bool,
    ) -> Result<Option<HydratedCheckpoint>> {
        let Some(payload) = state.latest_checkpoint() else {
            return Ok(None);
        };
        let Some((kept, cp)) = self
            .store
            .kept_checkpoints
            .as_deref()
            .and_then(|kept| kept.take(id).map(|cp| (kept, cp)))
        else {
            return Ok(self
                .load_checkpoint_with(id, state, defers, None)
                .await?
                .map(|(l, _)| l));
        };
        if cp.key == payload.key() {
            kept.note_exact();
            return Ok(Some((cp.checkpoint, cp.payload, cp.records, cp.hydrated)));
        }
        Ok(self
            .load_checkpoint_with(id, state, false, Some(cp.into_previous()))
            .await?
            .map(|(cp, adv)| {
                kept.note_advanced(adv.reused, adv.decoded);
                cp
            }))
    }

    async fn load_checkpoint_with(
        &self,
        id: &str,
        state: &DurableState,
        defers: bool,
        previous: Option<Previous>,
    ) -> Result<Option<(HydratedCheckpoint, Advance)>> {
        let Some(payload) = state.latest_checkpoint() else {
            return Ok(None);
        };
        let mut records = HashSet::new();
        let loaded = payload
            .load_noting(&mut self.store(), id, &mut records)
            .await?;
        let value: Value = loaded.decode()?;
        let whole = Advance::whole();
        if is_portable(&value) {
            return Ok(Some(((value.into(), loaded, records, None), whole)));
        }
        let format = self.checkpoint_format(state.session().map(SessionRecord::family), &value)?;
        let reader = self.payload_reader(id);
        if let Some(previous) = previous {
            let adv = format
                .advance_typed(reader, value, &mut records, previous)
                .await?;
            return Ok(Some((
                (adv.checkpoint, loaded, records, adv.hydrated),
                Advance {
                    whole: adv.whole,
                    kept: false,
                    reused: adv.reused,
                    decoded: adv.decoded,
                },
            )));
        }
        if defers
            && let Some(head) = format
                .hydrate_deferred(reader, &value, &mut records)
                .await?
        {
            return Ok(Some(((head, loaded, records, None), whole)));
        }
        let (value, hydrated) = format.hydrate_typed(reader, value, &mut records).await?;
        Ok(Some(((value, loaded, records, hydrated), whole)))
    }

    async fn native_checkpoint(&self, id: &str, state: &DurableState) -> Result<Option<Value>> {
        match state.latest_checkpoint() {
            Some(payload) => self
                .hydrate(id, payload, state.session().map(SessionRecord::family))
                .await
                .map(Some),
            None => Ok(None),
        }
    }

    async fn state_turns(&self, id: &str, state: &DurableState) -> Result<Vec<StoredTurn>> {
        self.sorted_prompt_turns(id, state.operations().iter())
            .await
    }

    async fn sorted_prompt_turns<'a>(
        &self,
        id: &str,
        operations: impl Iterator<Item = (&'a String, &'a OperationState)>,
    ) -> Result<Vec<StoredTurn>> {
        let mut ops: Vec<_> = operations.map(|(t, op)| (t.as_str(), op)).collect();
        ops.sort_by_key(|(_, op)| op.accepted_order());
        self.stored_turns(id, ops, true).await
    }

    async fn stored_turns(
        &self,
        id: &str,
        operations: Vec<(&str, &OperationState)>,
        prompts_only: bool,
    ) -> Result<Vec<StoredTurn>> {
        let inputs: Vec<_> = operations.iter().map(|(_, op)| op.input.clone()).collect();
        let inputs = EncodedPayload::load_many(&inputs, &mut self.store(), id).await?;
        let mut turns = Vec::new();
        for ((turn, op), input) in operations.into_iter().zip(inputs) {
            let input: Value = input.decode()?;
            if prompts_only
                && input
                    .get("kind")
                    .and_then(Value::as_str)
                    .is_some_and(|k| k != "prompt")
            {
                continue;
            }
            turns.push(StoredTurn {
                id: turn.to_owned(),
                preview: prompt_text(&input),
                status: match op.status {
                    OperationStatus::Pending => TurnStatus::Pending,
                    OperationStatus::Completed { .. } => TurnStatus::Completed,
                    OperationStatus::Failed { .. } => TurnStatus::Failed,
                    OperationStatus::Cancelled { .. } => TurnStatus::Cancelled,
                },
                input,
            });
        }
        Ok(turns)
    }

    async fn first_prompt(&self, id: &str, state: &DurableState) -> Result<Option<String>> {
        let Some(first) = state.first_input(&mut self.store(), id).await? else {
            return Ok(None);
        };
        let input: Value = self.decode_payload(id, &first).await?;
        Ok(prompt_text(&input))
    }

    fn facts_log(&self) -> Option<Arc<dyn crate::FactLogs>> {
        self.store
            .facts_only()
            .then(|| self.store.facts())
            .flatten()
    }

    async fn facts_history(
        &self,
        id: &str,
    ) -> Result<Option<(Vec<TranscriptItem>, Vec<StoredTurn>)>> {
        let Some(facts) = self.facts_log() else {
            return Ok(None);
        };
        if let Some(history) = facts.typed_history(id.to_owned()).await? {
            let items = history.transcript.into_iter().map(map_fact_item).collect();
            let turns = history.turns.into_iter().map(map_fact_turn).collect();
            return Ok(Some((items, turns)));
        }
        let Some(mut history) = facts.history(id.to_owned()).await? else {
            return Ok(None);
        };
        let items: Vec<TranscriptItem> = serde_json::from_value(history["transcript"].take())?;
        let Value::Array(listed) = history["turns"].take() else {
            return Err(invalid("a gate log history carries no turns"));
        };
        let turns = listed
            .into_iter()
            .map(parse_fact_turn)
            .collect::<Result<_>>()?;
        Ok(Some((items, turns)))
    }
}

impl BranchImport {
    #[must_use]
    pub fn session_id(&self) -> &str {
        &self.session_id
    }

    #[must_use]
    pub fn next(&self) -> Option<BranchCursor> {
        match &self.stage {
            Stage::Staged { state, .. } => importing(state).ok().and_then(|i| i.next),
            Stage::Published(_) => None,
        }
    }

    pub async fn import(&mut self, page: &BranchPage) -> Result<()> {
        let Stage::Staged { owner, state } = &mut self.stage else {
            return Ok(());
        };
        let Some(expected) = importing(state)?.next else {
            return Ok(());
        };
        if page.cursor > expected {
            return Err(invalid(format!(
                "branch page starts at entry {} offset {} but the import expects entry {} offset {}",
                page.cursor.entry, page.cursor.offset, expected.entry, expected.offset
            )));
        }
        if page.next.is_some_and(|next| next <= expected) {
            return Ok(());
        }
        let mut verified = BTreeMap::new();
        for record in &page.records {
            EncodedPayload::verify_record(&record.key, &record.value)?;
            if verified
                .insert(record.key.as_str(), &record.value)
                .is_some_and(|v| *v != record.value)
            {
                return Err(invalid(format!(
                    "branch page holds record {} twice with different content",
                    record.key
                )));
            }
        }
        let records: Vec<StoreRecord> = verified
            .into_iter()
            .map(|(k, v)| StoreRecord {
                key: k.to_owned(),
                value: v.clone(),
            })
            .collect();
        let mut staged = state.clone();
        staged.advance_revision(successor(state)?)?;
        if let Some(imp) = staged.session_mut().and_then(|r| r.importing.as_mut()) {
            imp.next = page.next;
        }
        self.sessions
            .commit_state(
                &self.session_id,
                owner,
                state.revision(),
                &staged,
                &records,
                None,
            )
            .await?;
        *state = staged;
        Ok(())
    }

    pub async fn publish(self) -> Result<SessionSummary> {
        let (owner, state) = match self.stage {
            Stage::Published(summary) => return Ok(summary),
            Stage::Staged { owner, state } => (owner, state),
        };
        let id = self.session_id.as_str();
        let mut record = state
            .session()
            .cloned()
            .ok_or_else(|| invalid("the staged branch import lost its record"))?;
        let imp = record
            .importing
            .take()
            .ok_or_else(|| invalid("the staged branch import lost its progress"))?;
        if let Some(next) = imp.next {
            return Err(invalid(format!(
                "the branch import still expects the page at entry {} offset {}",
                next.entry, next.offset
            )));
        }
        let checkpoint = record
            .start_checkpoint
            .as_deref()
            .map(EncodedPayload::from_key);
        if let Some(cp) = &checkpoint {
            self.sessions.hydrate(id, cp, Some(record.family())).await?;
        }
        if let Some(key) = &record.inherited {
            let (start, turns) = self.sessions.inherited(id, key).await?;
            let roots: Vec<String> = checkpoints(&start, &turns)
                .map(|cp| cp.key().to_owned())
                .collect();
            let found = read_record_batch(&self.sessions.store, id, &roots).await?;
            if let Some((missing, _)) = roots.iter().zip(&found).find(|(_, v)| v.is_none()) {
                return Err(invalid(format!(
                    "the imported branch is missing checkpoint record {missing}"
                )));
            }
        }
        record.touch();
        let (base_rev, next_rev) = (state.revision(), successor(&state)?);
        self.sessions
            .commit_published(
                id,
                &owner,
                base_rev,
                state,
                next_rev,
                checkpoint,
                record.clone(),
                imp.preview.clone(),
            )
            .await?;
        Ok(SessionSummary {
            record,
            preview: imp.preview,
        })
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct InheritedTurn {
    turn: String,
    checkpoint: Option<EncodedPayload>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    before: Option<EncodedPayload>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Start {
    Empty,
    Checkpoint(EncodedPayload),
    Unavailable,
}

impl Start {
    fn checkpoint(&self) -> Result<Option<EncodedPayload>> {
        match self {
            Self::Empty => Ok(None),
            Self::Checkpoint(cp) => Ok(Some(cp.clone())),
            Self::Unavailable => Err(invalid(
                "retained history before the selected turn was pruned",
            )),
        }
    }
}

#[derive(Serialize, Deserialize)]
struct Inherited {
    start: Start,
    turns: Sequence,
}

struct History {
    start: Start,
    own_start: Start,
    inherited: usize,
    turns: Vec<InheritedTurn>,
}

impl History {
    fn select(
        &self,
        state: &DurableState,
        at: &BranchPoint,
    ) -> Result<(Option<EncodedPayload>, usize)> {
        let pos = |turn: &str| self.turns.iter().position(|e| e.turn == turn);
        match at {
            BranchPoint::Latest => {
                if !state.pending_operations().is_empty() {
                    return Err(invalid(
                        "the latest checkpoint is not settled while operations are pending; export through a settled turn instead",
                    ));
                }
                Ok((
                    state.latest_checkpoint().map(EncodedPayload::reference),
                    self.turns.len(),
                ))
            }
            BranchPoint::Through(turn) => {
                let Some(pos) = pos(turn) else {
                    return Err(if state.operation(turn).is_some() {
                        no_settled_checkpoint()
                    } else {
                        unknown_turn()
                    });
                };
                let cp = self.turns[pos]
                    .checkpoint
                    .clone()
                    .ok_or_else(no_settled_checkpoint)?;
                Ok((Some(cp), pos + 1))
            }
            BranchPoint::Before(turn) => {
                let covered = match pos(turn) {
                    Some(pos) => pos,
                    None if state
                        .first_pending_operation()
                        .is_some_and(|(p, _)| p == turn) =>
                    {
                        self.turns.len()
                    }
                    None if state.operation(turn).is_some() => {
                        return Err(invalid("the turn before the selected one has not settled"));
                    }
                    None => return Err(unknown_turn()),
                };
                let before = self.turns.get(covered).and_then(|t| t.before.clone());
                let cp = if covered == self.inherited {
                    self.own_start.checkpoint()?
                } else if before.is_some() {
                    before
                } else if covered == 0 {
                    self.start.checkpoint()?
                } else {
                    Some(self.turns[covered - 1].checkpoint.clone().ok_or_else(|| {
                        invalid("checkpoint before the selected turn is unavailable")
                    })?)
                };
                Ok((cp, covered))
            }
        }
    }

    fn boundary(&self, id: &str, covered: usize) -> BranchBoundary {
        BranchBoundary {
            source_session_id: id.to_owned(),
            through_turn: self.turns[..covered].last().map(|t| t.turn.clone()),
        }
    }

    fn index(&self, covered: usize) -> Result<EncodedPayload> {
        let known = HashSet::new();
        let mut writer = PagedWriter::new(&known);
        let turns = writer.sequence(&self.turns[..covered])?;
        Ok(writer
            .finish(&Inherited {
                start: self.start.clone(),
                turns,
            })?
            .payload)
    }

    fn roots(&self, covered: usize, selected: Option<&str>) -> Vec<String> {
        checkpoints(&self.start, &self.turns[..covered])
            .map(|cp| cp.key().to_owned())
            .chain(selected.map(str::to_owned))
            .collect()
    }
}

#[derive(Default)]
struct Closure {
    edges: HashMap<String, Vec<String>>,
    absent: HashSet<String>,
    blobs: BTreeSet<BlobKey>,
}

impl Closure {
    async fn expand(&mut self, store: &SharedStore, id: &str, root: &str) -> Result<()> {
        let mut pending = vec![root.to_owned()];
        while !pending.is_empty() {
            let mut unknown: Vec<String> = pending
                .drain(..)
                .filter(|k| !self.edges.contains_key(k) && !self.absent.contains(k))
                .collect();
            unknown.sort_unstable();
            unknown.dedup();
            if unknown.is_empty() {
                break;
            }
            let values = read_record_batch(store, id, &unknown).await?;
            for (key, value) in unknown.into_iter().zip(values) {
                let Some(value) = value else {
                    self.absent.insert(key);
                    continue;
                };
                let edges = match value.strip_prefix('=') {
                    Some(content) => references(&key, content, &mut self.blobs)?,
                    None => {
                        let mut parts = HashSet::new();
                        let payload = EncodedPayload::by_key(&key)
                            .load_noting(&mut store.clone(), id, &mut parts)
                            .await?;
                        parts.remove(&key);
                        let mut edges: Vec<String> = parts.into_iter().collect();
                        for part in &edges {
                            self.edges.entry(part.clone()).or_default();
                        }
                        edges.extend(references(&key, payload.json()?, &mut self.blobs)?);
                        edges
                    }
                };
                pending.extend(
                    edges
                        .iter()
                        .filter(|e| !self.edges.contains_key(*e))
                        .cloned(),
                );
                self.edges.insert(key, edges);
            }
        }
        if self.absent.contains(root) {
            return Err(Error::missing_payload(PayloadPart::Record, root, None));
        }
        Ok(())
    }

    fn reach(&self, root: &str, skip: &HashSet<String>) -> HashSet<String> {
        let mut seen = HashSet::new();
        let mut pending = vec![root];
        while let Some(key) = pending.pop() {
            if skip.contains(key) || self.absent.contains(key) || !seen.insert(key.to_owned()) {
                continue;
            }
            if let Some(edges) = self.edges.get(key) {
                pending.extend(edges.iter().map(String::as_str));
            }
        }
        seen
    }
}

fn map_fact_item(item: FactTranscriptItem) -> TranscriptItem {
    match item {
        FactTranscriptItem::User(text) => TranscriptItem::User(text),
        FactTranscriptItem::Reasoning(text) => TranscriptItem::Reasoning(text),
        FactTranscriptItem::Assistant(text) => TranscriptItem::Assistant(text),
        FactTranscriptItem::Tool {
            call_id,
            name,
            arguments,
            parent_call_id,
        } => TranscriptItem::Tool {
            call_id,
            name,
            arguments,
            parent_call_id,
        },
        FactTranscriptItem::ToolResult {
            call_id,
            output,
            outcome,
        } => TranscriptItem::ToolResult {
            call_id,
            output,
            outcome: match outcome {
                FactToolOutcome::Completed => ToolOutcome::Completed,
                FactToolOutcome::Failed => ToolOutcome::Failed,
                FactToolOutcome::Unknown => ToolOutcome::Unknown,
            },
        },
    }
}

fn map_fact_turn(turn: FactTurn) -> StoredTurn {
    StoredTurn {
        id: turn.id,
        preview: turn.preview,
        status: match turn.status {
            FactTurnStatus::Completed => TurnStatus::Completed,
            FactTurnStatus::Failed => TurnStatus::Failed,
            FactTurnStatus::Cancelled => TurnStatus::Cancelled,
            FactTurnStatus::Pending => TurnStatus::Pending,
        },
        input: turn.input,
    }
}

fn parse_fact_turn(mut turn: Value) -> Result<StoredTurn> {
    let status = match turn["status"].as_str() {
        Some("completed") => TurnStatus::Completed,
        Some("failed") => TurnStatus::Failed,
        Some("cancelled") => TurnStatus::Cancelled,
        Some("pending") => TurnStatus::Pending,
        other => return Err(invalid(format!("a gate log turn has status {other:?}"))),
    };
    let id = turn["id"]
        .as_str()
        .ok_or_else(|| invalid("a gate log turn has no id"))?
        .to_owned();
    Ok(StoredTurn {
        id,
        preview: turn["preview"].as_str().map(str::to_owned),
        status,
        input: turn["input"].take(),
    })
}

fn latest_key(state: &DurableState) -> Option<String> {
    state.latest_checkpoint().map(|p| p.key().to_owned())
}

fn unpack_checkpoint(loaded: Option<HydratedCheckpoint>) -> UnpackedCheckpoint {
    match loaded {
        Some((cp, payload, records, hydrated)) => {
            (Some(cp), Some((payload, Arc::new(records))), hydrated)
        }
        None => (None, None, None),
    }
}

fn checkpoint_thinking(
    formats: &Formats,
    record: &SessionRecord,
    checkpoint: Option<&Checkpoint>,
) -> Result<Option<Thinking>> {
    let Some(cp) = checkpoint else {
        return Ok(None);
    };
    match cp {
        Checkpoint::Value(v) if is_portable(v) => {
            Ok(Some(session_checkpoint(formats, record, v)?.thinking()))
        }
        Checkpoint::Value(v) => formats
            .family(record.family())?
            .thinking(record, v)
            .map(Some),
        Checkpoint::Typed { head, hydrated } => {
            let fmt = formats.family(record.family())?;
            match fmt.thinking_typed(record, head, hydrated) {
                Some(t) => t.map(Some),
                None => fmt.thinking(record, &*cp.value()?).map(Some),
            }
        }
    }
}

fn checkpoint_payload(value: &Value) -> &Value {
    if is_portable(value) {
        &value["payload"]
    } else {
        value
    }
}

fn value_transcript(
    formats: &Formats,
    checkpoint: &Value,
    family: HarnessFamily,
    turns: &[AdmittedTurn<'_>],
) -> Result<Vec<TranscriptItem>> {
    Ok(formats
        .family(family)?
        .transcript(checkpoint_payload(checkpoint), turns))
}

fn session_checkpoint(
    formats: &Formats,
    record: &SessionRecord,
    checkpoint: &Value,
) -> Result<SessionCheckpoint> {
    if is_portable(checkpoint) {
        let p = portable_checkpoint(checkpoint)?;
        p.require_family(record.family()).map_err(invalid_err)?;
        let rebound = SessionCheckpoint::native(
            record.session_id.clone(),
            p.model(),
            p.thinking(),
            record.lineage.clone(),
            p.conversation_id(),
            p.turn_id().map(str::to_owned),
            p.has_conversation(),
            p.payload().clone(),
        )
        .with_service_tier(p.service_tier());
        rebound.validate().map_err(invalid_err)?;
        return Ok(rebound);
    }
    formats
        .family(record.family())?
        .session_checkpoint(record, checkpoint.clone())
}

fn raw_value(value: &Value) -> Result<Box<RawValue>> {
    serde_json::value::to_raw_value(value).map_err(Error::InvalidPayload)
}

fn seed_prompt_facts(turn: &str, prompt: &Value) -> Result<Vec<SeedFact>> {
    Ok(vec![
        Fact::Marker(Marker::Status {
            turn: turn.to_owned(),
            status: FactStatus::Running,
        }),
        Fact::Input(Input {
            turn: turn.to_owned(),
            kind: InputKind::Prompt,
            value: raw_value(prompt)?,
            metadata: raw_value(&Value::Object(serde_json::Map::new()))?,
            hand: None,
            first: None,
            session_id: None,
            item_id: None,
        }),
    ])
}

fn prompt_input(input: &Value) -> Option<&Value> {
    let input = match input.get("prompt") {
        Some(prompt) if input.get("kind").and_then(Value::as_str) == Some("prompt") => prompt,
        _ => input,
    };
    serde_json::from_value::<Prompt>(input.clone())
        .is_ok()
        .then_some(input)
}

fn invalid(msg: impl Into<String>) -> Error {
    Error::InvalidState(msg.into())
}

fn invalid_err(error: impl Display) -> Error {
    Error::InvalidState(error.to_string())
}

fn not_found(id: &str) -> Error {
    Error::SessionNotFound {
        session_id: id.to_owned(),
    }
}

fn unknown_turn() -> Error {
    invalid("unknown or expired turn")
}

fn no_settled_checkpoint() -> Error {
    invalid("the selected turn has no settled checkpoint")
}

fn history_changed() -> Error {
    invalid("the source session's history through the exported boundary changed after the export")
}

fn squashed_index(checkpoint: &EncodedPayload) -> Result<EncodedPayload> {
    EncodedPayload::encode(&Inherited {
        start: Start::Checkpoint(checkpoint.reference()),
        turns: Sequence::default(),
    })
}

fn checkpoints<'a>(
    start: &'a Start,
    turns: &'a [InheritedTurn],
) -> impl Iterator<Item = &'a EncodedPayload> {
    let start = match start {
        Start::Checkpoint(cp) => Some(cp),
        Start::Empty | Start::Unavailable => None,
    };
    start.into_iter().chain(
        turns
            .iter()
            .flat_map(|t| t.before.iter().chain(&t.checkpoint)),
    )
}

async fn read_record_batch(
    store: &SharedStore,
    id: &str,
    keys: &[String],
) -> Result<Vec<Option<String>>> {
    let values = store.clone().read_records(id, keys).await?;
    if values.len() != keys.len() {
        return Err(invalid("record batch length mismatch"));
    }
    Ok(values)
}

fn references(key: &str, content: &str, blobs: &mut BTreeSet<BlobKey>) -> Result<Vec<String>> {
    fn visit(value: &Value, found: &mut Vec<String>, blobs: &mut BTreeSet<BlobKey>) {
        match value {
            Value::String(text) if EncodedPayload::is_key(text) => found.push(text.clone()),
            Value::String(text) => {
                if let Some(blob) = BlobUrl::parse(text) {
                    blobs.insert(blob.key().clone());
                }
            }
            Value::Array(items) => items.iter().for_each(|i| visit(i, found, blobs)),
            Value::Object(fields) => fields.values().for_each(|i| visit(i, found, blobs)),
            _ => {}
        }
    }
    let value: Value = serde_json::from_str(content)
        .map_err(|e| invalid(format!("record {key} does not hold JSON: {e}")))?;
    let mut found = Vec::new();
    visit(&value, &mut found, blobs);
    found.retain(|r| r != key);
    Ok(found)
}

fn is_branch(record: &SessionRecord, export: &BranchExport) -> bool {
    record.branch.as_ref() == Some(&export.boundary)
        && record.start_checkpoint == export.checkpoint
        && record.inherited.as_deref() == Some(export.inherited.as_str())
}

fn importing(state: &DurableState) -> Result<&Importing> {
    state
        .session()
        .and_then(|r| r.importing.as_ref())
        .ok_or_else(|| invalid("the staged branch import lost its progress"))
}

fn successor(state: &DurableState) -> Result<u64> {
    state
        .revision()
        .checked_add(1)
        .ok_or_else(|| invalid("state revision exceeded the u64 range"))
}

const fn settled_checkpoint(status: &OperationStatus) -> Option<&EncodedPayload> {
    match status {
        OperationStatus::Completed { checkpoint, .. }
        | OperationStatus::Failed { checkpoint, .. }
        | OperationStatus::Cancelled {
            checkpoint: Some(checkpoint),
        } => Some(checkpoint),
        _ => None,
    }
}

fn is_auxiliary_state(id: &str) -> bool {
    id.ends_with(":subagents")
        || id.ends_with(":process-routes")
        || id.ends_with(":cells")
        || id.ends_with(crate::pool::POOL)
}

pub(crate) fn is_listed(state: &DurableState) -> bool {
    let created_child = state.session().is_some_and(|r| {
        matches!(
            r.lineage.origin,
            Origin::Fork | Origin::SideConversation | Origin::Subagent
        )
    });
    let has_events = state.session().is_some_and(|r| r.has_events);
    state.has_operations() || state.latest_checkpoint().is_some() || created_child || has_events
}

pub(crate) fn summarize(
    state: &DurableState,
    preview: Option<String>,
) -> Result<Option<StateSummary>> {
    let Some(record) = state.session().filter(|_| is_listed(state)) else {
        return Ok(None);
    };
    described(record, preview).map(Some)
}

fn state_summary(
    record: &SessionRecord,
    preview: Option<String>,
    attributes: BTreeMap<String, String>,
) -> Result<StateSummary> {
    Ok(StateSummary {
        scope: record
            .workspace
            .as_deref()
            .and_then(Path::to_str)
            .map(str::to_owned),
        parent: record.lineage.parent_session_id.clone(),
        title: record.title.clone(),
        preview,
        attributes,
        updated_at_ms: record.updated_at_ms,
        value: serde_json::to_string(record)?,
    })
}

pub(crate) fn described(record: &SessionRecord, preview: Option<String>) -> Result<StateSummary> {
    let attributes = BTreeMap::from([
        ("model".to_owned(), record.model.to_string()),
        ("family".to_owned(), record.family().to_string()),
        ("origin".to_owned(), origin_name(record.lineage.origin)?),
    ]);
    state_summary(
        record,
        preview.or_else(|| record.event_preview.clone()),
        attributes,
    )
}

fn listed_summary(summary: &SessionSummary) -> Result<StateSummary> {
    state_summary(&summary.record, summary.preview.clone(), BTreeMap::new())
}

fn origin_name(origin: Origin) -> Result<String> {
    match serde_json::to_value(origin)? {
        Value::String(name) => Ok(name),
        other => Err(invalid(format!(
            "session origin serialized as {other} instead of a string"
        ))),
    }
}

fn is_portable(value: &Value) -> bool {
    value
        .get("format")
        .and_then(Value::as_str)
        .is_some_and(|f| f.starts_with("nanocode-session-checkpoint/"))
}

fn portable_checkpoint(value: &Value) -> Result<SessionCheckpoint> {
    let cp: SessionCheckpoint =
        serde_json::from_value(value.clone()).map_err(Error::InvalidPayload)?;
    cp.validate().map_err(invalid_err)?;
    Ok(cp)
}

pub(crate) fn prompt_text(input: &Value) -> Option<String> {
    nanocode_durability_core::prompt_preview(input)
}

fn instruction_text(instruction: &PromptInput) -> Option<String> {
    let text = match instruction {
        PromptInput::Text(text) => text.clone(),
        PromptInput::Content(items) => items
            .iter()
            .filter_map(|item| match item {
                UserInput::Text { text } => Some(text.as_str()),
                _ => None,
            })
            .collect::<Vec<_>>()
            .join("\n"),
    };
    (!text.trim().is_empty()).then_some(text)
}

fn admitted_steers(state: &DurableState, turn_id: &str) -> usize {
    state.operation(turn_id).map_or(0, |op| {
        op.retired_steers as usize
            + op.steers
                .iter()
                .filter(|s| s.model_call_index.is_some())
                .count()
    })
}

fn admitted_turns<'a>(turns: &'a [StoredTurn], state: &DurableState) -> Vec<AdmittedTurn<'a>> {
    turns
        .iter()
        .map(|turn| AdmittedTurn {
            input: &turn.input,
            steers: admitted_steers(state, &turn.id),
        })
        .collect()
}
