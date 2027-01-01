use std::{
    collections::{BTreeMap, HashMap, HashSet},
    ops::{Range, RangeInclusive},
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU8, AtomicUsize, Ordering},
    },
};

use nanocode_agent_core::backend::SteerReceiptStatus;
use nanocode_sync::{SwapOption, mpsc, oneshot};
use nanocode_trace::Instrument;
use serde::{Serialize, de::DeserializeOwned};

use crate::{
    Committed, DurableState, EncodedPayload, Error, OperationState, OperationStatus, OwnerId,
    OwnerToken, Result, SessionRecord, Settle, StateCommit, StateStore, SteerState, StepStatus,
    StoreError, StoreEvent, StoreReplacement, StoredState, SummaryUpdate, Transition,
    catalog::{described, is_listed, prompt_text, summarize},
    shared_store::SharedStore,
    state::RetainedCheckpoint,
};

const COMMAND_CAPACITY: usize = 64;
const RELEASE_BURST_LIMIT: usize = 32;
const OWNER_ACTIVE: u8 = 0;
const OWNER_RELEASING: u8 = 1;
const OWNER_RELEASED: u8 = 2;
const ROTATE_PERSISTS: u32 = 256;

#[derive(Clone, Debug)]
pub enum Admission<C = EncodedPayload, O = EncodedPayload> {
    Accepted,
    Pending,
    Completed { checkpoint: Option<C>, output: O },
    Failed { checkpoint: C, error: String },
    Cancelled,
}

impl Admission {
    fn decode<C: DeserializeOwned, O: DeserializeOwned>(self) -> Result<Admission<C, O>> {
        match self {
            Self::Accepted => Ok(Admission::Accepted),
            Self::Pending => Ok(Admission::Pending),
            Self::Completed { checkpoint, output } => Ok(Admission::Completed {
                checkpoint: checkpoint.map(|c| c.decode()).transpose()?,
                output: output.decode()?,
            }),
            Self::Failed { checkpoint, error } => Ok(Admission::Failed {
                checkpoint: checkpoint.decode()?,
                error,
            }),
            Self::Cancelled => Ok(Admission::Cancelled),
        }
    }

    const fn is_claimed(&self) -> bool {
        matches!(self, Self::Accepted | Self::Pending)
    }
}

#[derive(Clone, Debug)]
pub struct AutomaticAdmission<C = EncodedPayload, O = EncodedPayload> {
    operation_id: String,
    admission: Admission<C, O>,
}

impl<C, O> AutomaticAdmission<C, O> {
    #[must_use]
    pub fn operation_id(&self) -> &str {
        &self.operation_id
    }

    #[must_use]
    pub fn into_parts(self) -> (String, Admission<C, O>) {
        (self.operation_id, self.admission)
    }
}

#[derive(Clone, Debug)]
pub enum BeginStep<O = EncodedPayload> {
    Execute,
    Interrupted,
    Replay(O),
}

impl BeginStep {
    fn decode<O: DeserializeOwned>(self) -> Result<BeginStep<O>> {
        match self {
            Self::Execute => Ok(BeginStep::Execute),
            Self::Interrupted => Ok(BeginStep::Interrupted),
            Self::Replay(output) => Ok(BeginStep::Replay(output.decode()?)),
        }
    }
}

pub enum OwnerWrite {
    Advance {
        continuation: EncodedPayload,
    },
    BeginStep {
        step_id: String,
        kind: String,
        input: EncodedPayload,
    },
    CompleteStep {
        step_id: String,
        output: EncodedPayload,
    },
}

pub enum WriteOutcome {
    Advanced,
    Began(BeginStep),
    Completed,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StepRecovery {
    Rerun,
    AtMostOnce,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ResultTiming {
    Now,
    NextCommit,
}

impl ResultTiming {
    #[must_use]
    pub const fn of_batch(calls: usize) -> Self {
        if calls == 1 {
            Self::NextCommit
        } else {
            Self::Now
        }
    }
}

#[derive(Clone)]
pub struct StoredSteer {
    pub index: u32,
    pub state: SteerState,
}

#[derive(Clone, Eq, PartialEq)]
enum Caller {
    Direct(OwnerId),
    Agent(u64),
}

struct AgentAcquisition {
    generation: u64,
    checkpoint: Option<EncodedPayload>,
    initial_committed: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum InitialAcquisition {
    Committed,
    Existing(Option<EncodedPayload>),
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum TitleChange {
    #[default]
    Unchanged,
    Set(String),
    Clear,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct MetadataExpectation {
    pub title: Option<Option<String>>,
    pub values: BTreeMap<String, Option<serde_json::Value>>,
}

impl MetadataExpectation {
    fn matches(&self, record: &SessionRecord) -> bool {
        self.title
            .as_ref()
            .is_none_or(|title| *title == record.title)
            && self
                .values
                .iter()
                .all(|(key, value)| record.metadata.get(key) == value.as_ref())
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct MetadataWrite {
    pub expect: Option<MetadataExpectation>,
    pub title: TitleChange,
    pub values: BTreeMap<String, Option<serde_json::Value>>,
}

impl MetadataWrite {
    fn apply(&self, record: &mut SessionRecord) {
        if self
            .expect
            .as_ref()
            .is_some_and(|expect| !expect.matches(record))
        {
            return;
        }
        match &self.title {
            TitleChange::Unchanged => {}
            TitleChange::Set(title) => record.title = Some(title.clone()),
            TitleChange::Clear => record.title = None,
        }
        for (key, value) in &self.values {
            match value {
                Some(value) => {
                    record.metadata.insert(key.clone(), value.clone());
                }
                None => {
                    record.metadata.remove(key);
                }
            }
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SessionWrite {
    pub events: Vec<StoreEvent>,
    pub metadata: Option<MetadataWrite>,
}

#[derive(Clone, Debug)]
pub struct SessionReceipt {
    pub revision: u64,
    pub events: Range<u64>,
    pub record: Option<SessionRecord>,
}

enum UnitOp {
    Advance {
        operation_id: String,
        continuation: EncodedPayload,
        deferred: bool,
    },
    Release {
        operation_id: String,
    },
    BeginAttempt {
        operation_id: String,
    },
    WithdrawSteer {
        operation_id: String,
        steer_index: u32,
    },
    BindSteer {
        operation_id: String,
        steers: RangeInclusive<u32>,
        model_call_index: u32,
    },
    CompleteStep {
        operation_id: String,
        step_id: String,
        output: EncodedPayload,
        deferred: bool,
    },
    Complete {
        operation_id: String,
        checkpoint: EncodedPayload,
        output: EncodedPayload,
    },
    Fail {
        operation_id: String,
        checkpoint: EncodedPayload,
        error: String,
    },
    FailAttempt {
        operation_id: String,
    },
    Cancel {
        operation_id: String,
        checkpoint: Option<EncodedPayload>,
    },
    PruneReceipts,
    DiscardUnused,
    Abandonable {
        kinds: Vec<String>,
    },
}

enum Command {
    Unit {
        caller: Caller,
        op: UnitOp,
        result: oneshot::Sender<Result<()>>,
    },
    LoadPayloads {
        caller: Option<Caller>,
        payloads: Vec<EncodedPayload>,
        result: oneshot::Sender<Result<Vec<EncodedPayload>>>,
    },
    LoadPayload {
        caller: Option<Caller>,
        payload: EncodedPayload,
        result: oneshot::Sender<Result<EncodedPayload>>,
    },
    Continuation {
        caller: Caller,
        operation_id: String,
        peek: bool,
        result: oneshot::Sender<Result<Option<EncodedPayload>>>,
    },
    RecoverFailure {
        caller: Caller,
        operation_id: String,
        result: oneshot::Sender<Result<Option<OperationStatus>>>,
    },
    CurrentOwner {
        result: oneshot::Sender<Result<bool>>,
    },
    PendingTurn {
        result: oneshot::Sender<Result<PendingTurn>>,
    },
    State {
        result: oneshot::Sender<Result<DurableState>>,
    },
    Operation {
        operation_id: String,
        result: oneshot::Sender<Result<Option<OperationState>>>,
    },
    Record {
        result: oneshot::Sender<Result<Option<SessionRecord>>>,
    },
    LatestCheckpoint {
        result: oneshot::Sender<Result<Option<EncodedPayload>>>,
    },
    AcquireAgent {
        initial: Option<crate::InitialSettings>,
        checkpoint: Option<EncodedPayload>,
        journal: Option<crate::child_journal::Seed>,
        preloaded: Option<LoadedCheckpoint>,
        result: oneshot::Sender<Result<AgentAcquisition>>,
    },
    Admit {
        caller: Caller,
        operation_id: String,
        input: EncodedPayload,
        acknowledged: oneshot::Receiver<()>,
        release_commands: mpsc::Sender<CommandRequest>,
        result: oneshot::Sender<Result<Admission>>,
    },
    AdmitAutomatic {
        caller: Caller,
        candidate_operation_id: String,
        input: EncodedPayload,
        acknowledged: oneshot::Receiver<()>,
        release_commands: mpsc::Sender<CommandRequest>,
        result: oneshot::Sender<Result<(String, Admission)>>,
    },
    AcceptSteer {
        message_id: Option<String>,
        caller: Caller,
        operation_id: String,
        model_call_index: u32,
        at_least: bool,
        input: EncodedPayload,
        identity: Option<EncodedPayload>,
        result: oneshot::Sender<Result<Option<(u32, u32)>>>,
    },
    CarrySteers {
        caller: Caller,
        operation_id: String,
        steers: Vec<(String, EncodedPayload, EncodedPayload)>,
        result: oneshot::Sender<Result<Vec<Option<(u32, u32)>>>>,
    },
    IdentifiedSteerAccepted {
        caller: Caller,
        message_id: String,
        input: EncodedPayload,
        result: oneshot::Sender<Result<bool>>,
    },
    OperationTerminal {
        caller: Caller,
        operation_id: String,
        result: oneshot::Sender<Result<Option<bool>>>,
    },
    SteerReceipt {
        caller: Caller,
        message_id: String,
        input: EncodedPayload,
        result: oneshot::Sender<Result<SteerReceiptStatus>>,
    },
    RetainedSteers {
        caller: Caller,
        operation_id: String,
        result: oneshot::Sender<Result<Vec<StoredSteer>>>,
    },
    ModelCallsStarted {
        caller: Caller,
        operation_id: String,
        result: oneshot::Sender<Result<u32>>,
    },
    BeginStep {
        caller: Caller,
        operation_id: String,
        step_id: String,
        kind: String,
        input: EncodedPayload,
        result: oneshot::Sender<Result<BeginStep>>,
    },
    CommitWrites {
        caller: Caller,
        operation_id: String,
        writes: Vec<OwnerWrite>,
        deferred: bool,
        result: oneshot::Sender<Result<Vec<WriteOutcome>>>,
    },
    CommitCheckpoint {
        caller: Caller,
        checkpoint: EncodedPayload,
        write: SessionWrite,
        result: oneshot::Sender<Result<SessionReceipt>>,
    },
    Stage {
        write: SessionWrite,
        result: oneshot::Sender<Result<()>>,
    },
    Append {
        write: SessionWrite,
        result: oneshot::Sender<Result<SessionReceipt>>,
    },
    Describe {
        caller: Caller,
        record: SessionRecord,
        result: oneshot::Sender<Result<SessionRecord>>,
    },
}

impl Command {
    fn caller(&self) -> Option<&Caller> {
        match self {
            Self::LoadPayloads { caller, .. } | Self::LoadPayload { caller, .. } => caller.as_ref(),
            Self::Unit { caller, .. }
            | Self::Continuation { caller, .. }
            | Self::RecoverFailure { caller, .. }
            | Self::Admit { caller, .. }
            | Self::AdmitAutomatic { caller, .. }
            | Self::AcceptSteer { caller, .. }
            | Self::CarrySteers { caller, .. }
            | Self::IdentifiedSteerAccepted { caller, .. }
            | Self::OperationTerminal { caller, .. }
            | Self::SteerReceipt { caller, .. }
            | Self::RetainedSteers { caller, .. }
            | Self::ModelCallsStarted { caller, .. }
            | Self::BeginStep { caller, .. }
            | Self::CommitWrites { caller, .. }
            | Self::CommitCheckpoint { caller, .. }
            | Self::Describe { caller, .. } => Some(caller),
            Self::CurrentOwner { .. }
            | Self::PendingTurn { .. }
            | Self::State { .. }
            | Self::Operation { .. }
            | Self::Record { .. }
            | Self::LatestCheckpoint { .. }
            | Self::AcquireAgent { .. }
            | Self::Stage { .. }
            | Self::Append { .. } => None,
        }
    }

    const fn admission(&self) -> Option<&'static str> {
        match self {
            Self::Admit { .. } | Self::AdmitAutomatic { .. } => Some("admit"),
            Self::Unit {
                op: UnitOp::BeginAttempt { .. },
                ..
            } => Some("begin_attempt"),
            Self::Continuation { peek: false, .. } => Some("continuation"),
            Self::Continuation { peek: true, .. } => Some("peek_continuation"),
            _ => None,
        }
    }

    fn receipt_id(&self) -> Option<&str> {
        match self {
            Self::Unit { op, .. } => match op {
                UnitOp::Advance { operation_id, .. }
                | UnitOp::Release { operation_id }
                | UnitOp::BeginAttempt { operation_id }
                | UnitOp::WithdrawSteer { operation_id, .. }
                | UnitOp::BindSteer { operation_id, .. }
                | UnitOp::CompleteStep { operation_id, .. }
                | UnitOp::Complete { operation_id, .. }
                | UnitOp::Fail { operation_id, .. }
                | UnitOp::FailAttempt { operation_id }
                | UnitOp::Cancel { operation_id, .. } => Some(operation_id),
                UnitOp::PruneReceipts | UnitOp::DiscardUnused | UnitOp::Abandonable { .. } => None,
            },
            Self::Admit { operation_id, .. }
            | Self::AdmitAutomatic {
                candidate_operation_id: operation_id,
                ..
            }
            | Self::AcceptSteer { operation_id, .. }
            | Self::BeginStep { operation_id, .. }
            | Self::CommitWrites { operation_id, .. }
            | Self::Continuation { operation_id, .. }
            | Self::Operation { operation_id, .. }
            | Self::RecoverFailure { operation_id, .. }
            | Self::RetainedSteers { operation_id, .. }
            | Self::ModelCallsStarted { operation_id, .. }
            | Self::OperationTerminal { operation_id, .. } => Some(operation_id),
            _ => None,
        }
    }

    fn reject(self, error: Error) {
        match self {
            Self::Unit { result, .. } | Self::Stage { result, .. } => {
                drop(result.send(Err(error)));
            }
            Self::CommitCheckpoint { result, .. } | Self::Append { result, .. } => {
                drop(result.send(Err(error)));
            }
            Self::CurrentOwner { result } | Self::IdentifiedSteerAccepted { result, .. } => {
                drop(result.send(Err(error)));
            }
            Self::Continuation { result, .. } | Self::LatestCheckpoint { result } => {
                drop(result.send(Err(error)));
            }
            Self::LoadPayloads { result, .. } => drop(result.send(Err(error))),
            Self::LoadPayload { result, .. } => drop(result.send(Err(error))),
            Self::RecoverFailure { result, .. } => drop(result.send(Err(error))),
            Self::State { result } => drop(result.send(Err(error))),
            Self::Operation { result, .. } => drop(result.send(Err(error))),
            Self::Record { result } => drop(result.send(Err(error))),
            Self::PendingTurn { result } => drop(result.send(Err(error))),
            Self::AcquireAgent { result, .. } => drop(result.send(Err(error))),
            Self::Admit { result, .. } => drop(result.send(Err(error))),
            Self::AdmitAutomatic { result, .. } => drop(result.send(Err(error))),
            Self::AcceptSteer { result, .. } => drop(result.send(Err(error))),
            Self::CarrySteers { result, .. } => drop(result.send(Err(error))),
            Self::OperationTerminal { result, .. } => drop(result.send(Err(error))),
            Self::SteerReceipt { result, .. } => drop(result.send(Err(error))),
            Self::RetainedSteers { result, .. } => drop(result.send(Err(error))),
            Self::ModelCallsStarted { result, .. } => drop(result.send(Err(error))),
            Self::BeginStep { result, .. } => drop(result.send(Err(error))),
            Self::CommitWrites { result, .. } => drop(result.send(Err(error))),
            Self::Describe { result, .. } => drop(result.send(Err(error))),
        }
    }
}

pub(crate) enum PendingTurn {
    Unacquired,
    Idle,
    Turn { id: String, input: EncodedPayload },
}

#[derive(Clone)]
pub(crate) struct Live {
    state_id: Arc<str>,
    commands: mpsc::WeakSender<CommandRequest>,
}

impl Live {
    pub(crate) fn held_bytes(&self) -> usize {
        self.state_id.len()
    }
}

pub(crate) type Sessions = nanocode_sync::AtomMap<Arc<str>, Live>;

pub(crate) async fn pending_turn(store: &SharedStore, state_id: &str) -> Result<PendingTurn> {
    let Some(commands) = store
        .sessions
        .get(state_id)
        .and_then(|live| live.commands.upgrade())
    else {
        return Ok(PendingTurn::Unacquired);
    };
    let (result, receiver) = oneshot::channel();
    if commands
        .send(Command::PendingTurn { result }.into())
        .await
        .is_err()
    {
        return Ok(PendingTurn::Unacquired);
    }
    match receive(receiver).await {
        Err(Error::DriverStopped) => Ok(PendingTurn::Unacquired),
        outcome => outcome,
    }
}

struct CommandRequest(Box<(Command, nanocode_trace::Span, nanocode_platform::Instant)>);

impl From<Command> for CommandRequest {
    fn from(command: Command) -> Self {
        Self(Box::new((
            command,
            nanocode_trace::Span::current(),
            nanocode_platform::now(),
        )))
    }
}

struct Persisted {
    revision: u64,
    events: Range<u64>,
}

enum Resolution {
    Committed(Committed),
    Absent,
    Unknown,
}

#[derive(Clone, Copy)]
enum Checkpoints {
    Stored,
    Unread,
}

struct Driver {
    store: Box<dyn StateStore>,
    state_id: Arc<str>,
    state: DurableState,
    checkpoints: Checkpoints,
    terminal_receipt_limit: Option<usize>,
    logged_prompts: bool,
    deferred_start: bool,
    ownership: Ownership,
    next_agent_generation: u64,
    active_agent_generation: Option<u64>,
    claimed: HashMap<String, Caller>,
    running: HashSet<String>,
    abandonable: HashSet<String>,
    poisoned: bool,
    staged: Vec<SessionWrite>,
    preview: Option<(String, Option<String>)>,
    batch: Option<u64>,
    rerun_steps: HashSet<(String, String)>,
    unsaved_results: HashSet<(String, String)>,
    deferred_writes: bool,
    committed_records: HashSet<String>,
    committed: CommittedKeys,
    next_event: Option<u64>,
    sessions: Arc<Sessions>,
    commands: mpsc::Receiver<CommandRequest>,
    releases: mpsc::UnboundedReceiver<ReleaseSignal>,
}

enum Ownership {
    Unacquired(Seed),
    Deferred(OwnerToken),
    Owned(OwnerToken),
}

impl Ownership {
    fn require_acquired(&self) -> Result<()> {
        match self {
            Self::Unacquired(_) => Err(Error::InvalidState(
                "the session owner was not acquired before admission".to_owned(),
            )),
            Self::Deferred(_) | Self::Owned(_) => Ok(()),
        }
    }

    fn settle_initial(&mut self) -> Result<()> {
        match self {
            Self::Unacquired(_) => Err(Error::InvalidState(
                "the initial session write was settled before its owner was acquired".to_owned(),
            )),
            Self::Deferred(owner) => {
                *self = Self::Owned(owner.clone());
                Ok(())
            }
            Self::Owned(_) => Ok(()),
        }
    }
}

enum Seed {
    Existing,
    Described(SessionRecord),
    New(SessionRecord),
}

impl Seed {
    const fn record(&self) -> Option<&SessionRecord> {
        match self {
            Self::Existing => None,
            Self::Described(record) | Self::New(record) => Some(record),
        }
    }

    const fn seeded(&self) -> Seeded {
        match self {
            Self::Existing => Seeded::Existing,
            Self::Described(_) => Seeded::Described,
            Self::New(_) => Seeded::New,
        }
    }
}

#[derive(Clone, Copy)]
enum Seeded {
    Existing,
    Described,
    New,
}

impl Seeded {
    const fn label(self) -> &'static str {
        match self {
            Self::Existing => "existing",
            Self::Described => "described",
            Self::New => "new",
        }
    }
}

const fn origin_label(lineage: Option<&nanocode_agent_core::Lineage>) -> &'static str {
    match lineage {
        None => "unrecorded",
        Some(lineage) => match lineage.origin {
            nanocode_agent_core::Origin::Root => "root",
            nanocode_agent_core::Origin::Subagent => "subagent",
            nanocode_agent_core::Origin::Fork => "fork",
            nanocode_agent_core::Origin::SideConversation => "side_conversation",
            nanocode_agent_core::Origin::Branch => "branch",
            _ => "unlisted",
        },
    }
}

struct OwnerReleaseState {
    state: AtomicU8,
    completed: nanocode_sync::watch::Sender<bool>,
}

impl OwnerReleaseState {
    fn new() -> Self {
        let (completed, _) = nanocode_sync::watch::channel(false);
        Self {
            state: AtomicU8::new(OWNER_ACTIVE),
            completed,
        }
    }

    fn finish(&self) {
        self.state.store(OWNER_RELEASED, Ordering::Release);
        self.completed.send_replace(true);
    }
}

struct AgentRelease {
    generation: u64,
    state: Arc<OwnerReleaseState>,
}

enum ReleaseSignal {
    Agent(AgentRelease),
    Direct(OwnerId),
}

fn next_revision(revision: u64) -> Result<u64> {
    revision
        .checked_add(1)
        .ok_or_else(|| Error::InvalidState("state revision exceeded the u64 range".to_owned()))
}

struct AcquiredState {
    ownership: Ownership,
    state: DurableState,
    committed_records: HashSet<String>,
    initial_committed: bool,
}

#[allow(clippy::too_many_arguments)]
async fn acquire_state(
    store: &mut dyn StateStore,
    state_id: &str,
    seed: Option<&Seed>,
    terminal_receipt_limit: Option<usize>,
    deferred_start: bool,
    initial: Option<crate::InitialSettings>,
    checkpoint: Option<EncodedPayload>,
    journal: Option<crate::child_journal::Seed>,
) -> std::result::Result<AcquiredState, (Error, bool)> {
    let exists = || Error::SessionExists {
        session_id: state_id.to_owned(),
    };
    let (record, create) = match seed {
        Some(Seed::Described(record)) => (Some(record.clone()), false),
        Some(Seed::New(record)) => (Some(record.clone()), true),
        Some(Seed::Existing) | None => (None, false),
    };
    if let Some(record) = &record
        && spawned(record)
        && let Some(colocation) = store.colocation()
    {
        colocation.colocate(state_id, &record.lineage.root_session_id);
    }
    if create {
        let peeked = store.peek(state_id).await.map_err(|e| (e.into(), false))?;
        if reduce(peeked).map_err(|e| (e, false))?.session().is_some() {
            return Err((exists(), false));
        }
    }
    let deferred = deferred_start
        && create
        && record
            .as_ref()
            .is_some_and(|record| record.lineage.parent_session_id.is_none());
    let committed = Arc::new(AtomicBool::new(false));
    let staged = Arc::clone(&committed);
    let existed = Arc::new(AtomicBool::new(false));
    let found = Arc::clone(&existed);
    let update: crate::StoreUpdate = Box::new(move |stored| {
        if create && reduce(stored.clone()).is_ok_and(|state| state.session().is_some()) {
            found.store(true, Ordering::Release);
            return Err(StoreError::NotCommitted(
                "the session already exists".to_owned(),
            ));
        }
        update_session(stored, record, initial, checkpoint, &staged)
    });
    let acquired = match journal.filter(crate::child_journal::Seed::awaited) {
        Some(journal) => store
            .acquire_with_companion(
                state_id,
                OwnerId::new(),
                update,
                &journal.state_id,
                OwnerId::new(),
            )
            .await
            .map(|(acquired, companion)| {
                journal.resolve(companion);
                acquired
            }),
        None if deferred => {
            store
                .acquire_with_settle(state_id, OwnerId::new(), update, Settle::Ordered)
                .await
        }
        None => store.acquire_with(state_id, OwnerId::new(), update).await,
    };
    let acquired = match acquired {
        Ok(acquired) => acquired,
        Err(_) if existed.load(Ordering::Acquire) => return Err((exists(), false)),
        Err(error @ (StoreError::NotCommitted(_) | StoreError::Queued { .. })) => {
            return Err((error.into(), false));
        }
        Err(error) => return Err((error.into(), true)),
    };
    let mut state = reduce(acquired.state).map_err(|e| (e, true))?;
    let mut committed_records = HashSet::new();
    let receipts = !state.receipts_indexed() || terminal_receipt_limit.is_some();
    state
        .hydrate(store, state_id, &mut committed_records, receipts)
        .await
        .map_err(|e| (e, true))?;
    let ownership = if deferred {
        Ownership::Deferred(acquired.owner)
    } else {
        Ownership::Owned(acquired.owner)
    };
    Ok(AcquiredState {
        ownership,
        state,
        committed_records,
        initial_committed: committed.load(Ordering::Acquire),
    })
}

impl Driver {
    fn drain_releases(&mut self) {
        for _ in 0..RELEASE_BURST_LIMIT {
            let Ok(release) = self.releases.try_recv() else {
                break;
            };
            self.handle_release(release);
        }
    }

    async fn run(&mut self) {
        loop {
            self.drain_releases();
            let command = nanocode_sync::select! {
                command = self.commands.recv() => command,
                Some(release) = self.releases.recv() => {
                    self.handle_release(release);
                    continue;
                }
            };
            let Some(CommandRequest(request)) = command else {
                break;
            };
            let (command, span, queued) = *request;
            self.drain_releases();
            let span = match command.admission() {
                Some(kind) => {
                    let waited = nanocode_platform::now().saturating_duration_since(queued);
                    nanocode_trace::event!(
                        target: "nc_metrics",
                        nanocode_trace::Level::INFO,
                        {
                            histogram.nc.durability.admission_queue_micros =
                                u64::try_from(waited.as_micros()).unwrap_or(u64::MAX)
                        }
                    );
                    nanocode_trace::info_span!(
                        target: "nanocode",
                        parent: span.id(),
                        "durability.command",
                        command = kind,
                        queue.ms = waited.as_secs_f64() * 1_000.0,
                    )
                }
                None => span,
            };
            Box::pin(self.handle_command(command).instrument(span)).await;
            if self.poisoned {
                break;
            }
        }
        self.sessions.remove_if(&*self.state_id, |live| {
            Arc::ptr_eq(&live.state_id, &self.state_id)
        });
    }

    async fn prepare_receipts(&mut self, command: &Command) -> Result<()> {
        if !self.needs_receipts(command) {
            return Ok(());
        }
        if matches!(
            command,
            Command::IdentifiedSteerAccepted { .. } | Command::SteerReceipt { .. }
        ) {
            self.state
                .index_steers(
                    &mut *self.store,
                    &self.state_id,
                    &mut self.committed_records,
                )
                .await?;
            return Ok(());
        }
        if let Some(operation_id) = command.receipt_id() {
            let operation_id = operation_id.to_owned();
            if self
                .state
                .hydrate_claimed(
                    &mut *self.store,
                    &self.state_id,
                    &mut self.committed_records,
                    &operation_id,
                )
                .await?
            {
                return Ok(());
            }
        }
        self.state
            .hydrate(
                &mut *self.store,
                &self.state_id,
                &mut self.committed_records,
                true,
            )
            .await
    }

    async fn handle_command(&mut self, command: Command) {
        self.settle_committed();
        if matches!(self.ownership, Ownership::Unacquired(_))
            && !matches!(
                command,
                Command::AcquireAgent { .. }
                    | Command::CurrentOwner { .. }
                    | Command::PendingTurn { .. }
            )
            && let Err(error) = self.acquire(None, None, None).await
        {
            command.reject(error);
            return;
        }
        if let Err(error) = self.prepare_receipts(&command).await {
            self.poisoned = true;
            command.reject(error);
            return;
        }
        if let Some(caller) = command.caller()
            && let Err(error) = self.authorize(caller)
        {
            command.reject(error);
            return;
        }
        match command {
            Command::Unit { caller, op, result } => {
                drop(result.send(self.handle_unit(&caller, op).await));
            }
            Command::LoadPayloads {
                payloads, result, ..
            } => {
                let outcome = EncodedPayload::load_many_noting(
                    &payloads,
                    &mut *self.store,
                    &self.state_id,
                    &mut self.committed_records,
                )
                .await;
                drop(result.send(outcome));
            }
            Command::LoadPayload {
                payload, result, ..
            } => {
                let outcome = payload
                    .load_noting(
                        &mut *self.store,
                        &self.state_id,
                        &mut self.committed_records,
                    )
                    .await;
                drop(result.send(outcome));
            }
            Command::Continuation {
                caller,
                operation_id,
                peek,
                result,
            } => {
                let outcome = async {
                    if !peek {
                        self.require_claimed_running(&caller, &operation_id)?;
                    }
                    match self
                        .state
                        .operation(&operation_id)
                        .and_then(|op| op.continuation.as_ref())
                    {
                        Some(value) => {
                            Ok(Some(value.load(&mut *self.store, &self.state_id).await?))
                        }
                        None => Ok(None),
                    }
                }
                .await;
                drop(result.send(outcome));
            }
            Command::RecoverFailure {
                operation_id,
                result,
                ..
            } => {
                let outcome = (|| {
                    let operation = self.state.operation(&operation_id);
                    if operation.is_some_and(|op| !op.status.is_terminal())
                        && let Some((pending_id, _)) = self.state.first_pending_operation()
                        && pending_id != operation_id
                    {
                        return Err(Error::OperationBlocked {
                            operation_id,
                            pending_id: pending_id.to_owned(),
                        });
                    }
                    Ok(operation.map(|op| op.status.clone()))
                })();
                drop(result.send(outcome));
            }
            Command::CurrentOwner { result } => {
                let outcome = match &self.ownership {
                    Ownership::Unacquired(_) => Ok(true),
                    Ownership::Deferred(owner) | Ownership::Owned(owner) => self
                        .store
                        .owner(&self.state_id)
                        .await
                        .map(|current| current.as_ref() == Some(owner))
                        .map_err(Error::from),
                };
                drop(result.send(outcome));
            }
            Command::PendingTurn { result } => {
                let pending = self
                    .state
                    .pending_operations()
                    .into_iter()
                    .next()
                    .map(|(id, op)| (id.to_owned(), op.input.clone()));
                let outcome = match (&self.ownership, pending) {
                    (Ownership::Unacquired(_), _) => Ok(PendingTurn::Unacquired),
                    (Ownership::Deferred(_) | Ownership::Owned(_), None) => Ok(PendingTurn::Idle),
                    (Ownership::Deferred(_) | Ownership::Owned(_), Some((id, input))) => input
                        .load(&mut *self.store, &self.state_id)
                        .await
                        .map(|input| PendingTurn::Turn { id, input }),
                };
                drop(result.send(outcome));
            }
            Command::State { result } => drop(result.send(Ok(self.state.clone()))),
            Command::Operation {
                operation_id,
                result,
            } => drop(result.send(Ok(self.state.operation(&operation_id).cloned()))),
            Command::Record { result } => drop(result.send(Ok(self.state.session().cloned()))),
            Command::LatestCheckpoint { result } => {
                let outcome = match self.state.latest_checkpoint() {
                    Some(value) => value.load(&mut *self.store, &self.state_id).await.map(Some),
                    None => Ok(None),
                };
                drop(result.send(outcome));
            }
            Command::AcquireAgent {
                initial,
                checkpoint,
                journal,
                preloaded,
                result,
            } => {
                let outcome = self
                    .acquire_agent(initial, checkpoint, journal, preloaded)
                    .await;
                let generation = outcome.as_ref().ok().map(|owner| owner.generation);
                if result.send(outcome).is_err()
                    && let Some(generation) = generation
                    && self.active_agent_generation == Some(generation)
                {
                    self.active_agent_generation = None;
                    self.claimed.clear();
                    self.running.clear();
                }
            }
            Command::Admit {
                caller,
                operation_id,
                input,
                acknowledged,
                release_commands,
                result,
            } => {
                let admitted_id = operation_id.clone();
                let outcome = self.admit(&caller, operation_id, input).await;
                let claimed = outcome.as_ref().is_ok_and(Admission::is_claimed);
                if result.send(outcome).is_err() {
                    self.release_claim_if_owned(&caller, &admitted_id);
                } else if claimed {
                    spawn_claim_ack(release_commands, acknowledged, caller, admitted_id);
                }
            }
            Command::AdmitAutomatic {
                caller,
                candidate_operation_id,
                input,
                acknowledged,
                release_commands,
                result,
            } => {
                let outcome = self
                    .admit_automatic(&caller, candidate_operation_id, input)
                    .await;
                let claimed_id = match &outcome {
                    Ok((operation_id, admission)) if admission.is_claimed() => {
                        Some(operation_id.clone())
                    }
                    _ => None,
                };
                if let Err(Ok((operation_id, _))) = result.send(outcome) {
                    self.release_claim_if_owned(&caller, &operation_id);
                } else if let Some(operation_id) = claimed_id {
                    spawn_claim_ack(release_commands, acknowledged, caller, operation_id);
                }
            }
            Command::AcceptSteer {
                message_id,
                caller,
                operation_id,
                model_call_index,
                at_least,
                input,
                identity,
                result,
            } => {
                let outcome = self
                    .accept_steer(
                        &caller,
                        operation_id,
                        model_call_index,
                        at_least,
                        input,
                        message_id,
                        identity,
                    )
                    .await;
                drop(result.send(outcome));
            }
            Command::CarrySteers {
                caller,
                operation_id,
                steers,
                result,
            } => {
                let outcome = self.carry_steers(&caller, operation_id, steers).await;
                drop(result.send(outcome));
            }
            Command::IdentifiedSteerAccepted {
                message_id,
                input,
                result,
                ..
            } => {
                let outcome = (|| {
                    let mut accepted = false;
                    for operation in self.state.operations().values() {
                        if let Some(receipt) = operation.steer_receipts.get(&message_id) {
                            if !input.matches_key(&receipt.input_key) {
                                return Err(Error::SteerConflict { message_id });
                            }
                            if receipt.withdrawn {
                                return Err(Error::SteerWithdrawn { message_id });
                            }
                            accepted = true;
                        }
                    }
                    Ok(accepted)
                })();
                drop(result.send(outcome));
            }
            Command::OperationTerminal {
                operation_id,
                result,
                ..
            } => {
                let terminal = self
                    .state
                    .operation(&operation_id)
                    .map(|op| op.status.is_terminal());
                drop(result.send(Ok(terminal)));
            }
            Command::SteerReceipt {
                message_id,
                input,
                result,
                ..
            } => {
                let receipts: Vec<_> = self
                    .state
                    .operations()
                    .values()
                    .filter_map(|op| op.steer_receipts.get(&message_id))
                    .collect();
                let status = if receipts
                    .iter()
                    .any(|receipt| !input.matches_key(&receipt.input_key))
                {
                    SteerReceiptStatus::Different
                } else if receipts.iter().any(|receipt| !receipt.withdrawn) {
                    SteerReceiptStatus::Accepted
                } else if !receipts.is_empty() {
                    SteerReceiptStatus::Withdrawn
                } else if self.terminal_receipt_limit.is_none()
                    && self.state.steer_receipts_complete(&message_id)
                {
                    SteerReceiptStatus::Absent
                } else {
                    SteerReceiptStatus::Unknown
                };
                drop(result.send(Ok(status)));
            }
            Command::RetainedSteers {
                caller,
                operation_id,
                result,
            } => {
                let outcome = async {
                    let mut steers = self.retained_steers(&caller, &operation_id)?;
                    for steer in &mut steers {
                        steer.state.input = steer
                            .state
                            .input
                            .load(&mut *self.store, &self.state_id)
                            .await?;
                    }
                    Ok(steers)
                }
                .await;
                drop(result.send(outcome));
            }
            Command::ModelCallsStarted {
                caller,
                operation_id,
                result,
            } => {
                let outcome = self
                    .require_claimed_running_op(&caller, &operation_id)
                    .map(OperationState::model_calls_started);
                drop(result.send(outcome));
            }
            Command::BeginStep {
                caller,
                operation_id,
                step_id,
                kind,
                input,
                result,
            } => {
                let outcome = self
                    .begin_step(&caller, operation_id, step_id, kind, input)
                    .await;
                drop(result.send(outcome));
            }
            Command::CommitWrites {
                caller,
                operation_id,
                writes,
                deferred,
                result,
            } => {
                let outcome = self
                    .commit_writes(&caller, operation_id, writes, deferred)
                    .await;
                drop(result.send(outcome));
            }
            Command::CommitCheckpoint {
                checkpoint,
                write,
                result,
                ..
            } => {
                let outcome = self.commit_standalone(checkpoint, write).await;
                drop(result.send(outcome));
            }
            Command::Stage { write, result } => drop(result.send(self.stage(write))),
            Command::Append { write, result } => drop(result.send(self.append(write).await)),
            Command::Describe { record, result, .. } => {
                drop(result.send(self.describe(record).await));
            }
        }
    }

    async fn handle_unit(&mut self, caller: &Caller, op: UnitOp) -> Result<()> {
        match op {
            UnitOp::Advance {
                operation_id,
                continuation,
                deferred,
            } => {
                self.require_claimed_running(caller, &operation_id)?;
                let transition = Transition::ExecutionAdvanced {
                    operation_id,
                    continuation,
                };
                if deferred {
                    let revision = self.state.revision();
                    self.state.apply_within(revision, transition)?;
                    self.deferred_writes = true;
                    Ok(())
                } else {
                    self.apply(transition).await
                }
            }
            UnitOp::Release { operation_id } => {
                self.require_claimed(caller, &operation_id)?;
                if self.deferred_writes {
                    self.persist_deferred().await?;
                }
                self.release_claim(caller, &operation_id)
            }
            UnitOp::BeginAttempt { operation_id } => self.begin_attempt(caller, operation_id).await,
            UnitOp::WithdrawSteer {
                operation_id,
                steer_index,
            } => {
                self.require_claimed_running(caller, &operation_id)?;
                self.apply(Transition::SteerWithdrawn {
                    operation_id,
                    steer_index,
                })
                .await
            }
            UnitOp::BindSteer {
                operation_id,
                steers,
                model_call_index,
            } => {
                self.bind_steers(caller, operation_id, steers, model_call_index)
                    .await
            }
            UnitOp::CompleteStep {
                operation_id,
                step_id,
                output,
                deferred,
            } => {
                if deferred {
                    self.defer_step(caller, operation_id, step_id, output)
                } else {
                    self.complete_step(caller, operation_id, step_id, output)
                        .await
                }
            }
            UnitOp::Complete {
                operation_id,
                checkpoint,
                output,
            } => {
                self.finish_operation(
                    caller,
                    &operation_id,
                    Transition::OperationCompleted {
                        operation_id: operation_id.clone(),
                        checkpoint,
                        output,
                    },
                )
                .await
            }
            UnitOp::Fail {
                operation_id,
                checkpoint,
                error,
            } => {
                self.finish_operation(
                    caller,
                    &operation_id,
                    Transition::OperationFailed {
                        operation_id: operation_id.clone(),
                        checkpoint,
                        error,
                    },
                )
                .await
            }
            UnitOp::FailAttempt { operation_id } => {
                let outcome = match self.require_claimed_running(caller, &operation_id) {
                    Ok(()) if self.deferred_writes => self.persist_deferred().await,
                    outcome => outcome,
                };
                if finishing_attempt_releases_claim(&outcome) {
                    self.release_claim_if_owned(caller, &operation_id);
                }
                outcome
            }
            UnitOp::Cancel {
                operation_id,
                checkpoint,
            } => {
                self.cancel_operation(caller, operation_id, checkpoint)
                    .await
            }
            UnitOp::PruneReceipts => self.prune_retained().await,
            UnitOp::DiscardUnused => self.discard_unused().await,
            UnitOp::Abandonable { kinds } => {
                self.abandonable = kinds.into_iter().collect();
                self.abandon_stale("").await
            }
        }
    }

    async fn finish_operation(
        &mut self,
        caller: &Caller,
        operation_id: &str,
        entry: Transition,
    ) -> Result<()> {
        self.require_claimed_running(caller, operation_id)?;
        let outcome = self.apply(entry).await;
        if finishing_attempt_releases_claim(&outcome) {
            self.release_claim_if_owned(caller, operation_id);
        }
        outcome
    }

    async fn cancel_operation(
        &mut self,
        caller: &Caller,
        operation_id: String,
        checkpoint: Option<EncodedPayload>,
    ) -> Result<()> {
        let outcome = async {
            self.require_claimed(caller, &operation_id)?;
            match checkpoint.as_ref() {
                Some(_) => self.require_running(&operation_id)?,
                None if self.running.contains(&operation_id)
                    || self
                        .state
                        .operation(&operation_id)
                        .is_some_and(OperationState::cancellation_requires_checkpoint) =>
                {
                    return Err(Error::CancellationCheckpointRequired {
                        operation_id: operation_id.clone(),
                    });
                }
                None => {}
            }
            if !self
                .state
                .operation(&operation_id)
                .is_some_and(|op| !op.status.is_terminal())
            {
                return Err(Error::OperationTerminal {
                    operation_id: operation_id.clone(),
                });
            }
            self.apply(Transition::OperationCancelled {
                operation_id: operation_id.clone(),
                checkpoint,
            })
            .await
        }
        .await;
        if finishing_attempt_releases_claim(&outcome) {
            self.release_claim_if_owned(caller, &operation_id);
        }
        outcome
    }

    fn needs_receipts(&self, command: &Command) -> bool {
        if self.state.receipts_loaded() {
            return false;
        }
        if let Command::IdentifiedSteerAccepted { message_id, .. }
        | Command::SteerReceipt { message_id, .. } = command
        {
            return !self.state.receipts_exclude_steer(message_id);
        }
        match command.receipt_id() {
            Some(operation_id) => {
                self.state.operation(operation_id).is_none()
                    && !self.state.receipts_exclude(operation_id)
            }
            None => matches!(
                command,
                Command::Unit {
                    op: UnitOp::DiscardUnused | UnitOp::PruneReceipts,
                    ..
                } | Command::CarrySteers { .. }
                    | Command::State { .. }
            ),
        }
    }

    fn handle_release(&mut self, release: ReleaseSignal) {
        match release {
            ReleaseSignal::Agent(release) => {
                if self.active_agent_generation == Some(release.generation) {
                    self.active_agent_generation = None;
                    self.claimed.clear();
                    self.running.clear();
                }
                release.state.finish();
            }
            ReleaseSignal::Direct(caller_id) => {
                let target = Caller::Direct(caller_id);
                let released: Vec<_> = self
                    .claimed
                    .iter()
                    .filter(|(_, caller)| **caller == target)
                    .map(|(operation_id, _)| operation_id.clone())
                    .collect();
                self.claimed.retain(|_, caller| *caller != target);
                for operation_id in released {
                    self.running.remove(&operation_id);
                }
            }
        }
    }

    const fn authorize(&self, caller: &Caller) -> Result<()> {
        match (caller, self.active_agent_generation) {
            (Caller::Direct(_), None) => Ok(()),
            (Caller::Agent(generation), Some(active)) if *generation == active => Ok(()),
            (Caller::Direct(_), Some(_)) => Err(Error::ModelOwnerActive),
            (Caller::Agent(_), _) => Err(Error::ModelOwnerFenced),
        }
    }

    async fn acquire(
        &mut self,
        initial: Option<crate::InitialSettings>,
        checkpoint: Option<EncodedPayload>,
        journal: Option<crate::child_journal::Seed>,
    ) -> Result<bool> {
        let seed = match &self.ownership {
            Ownership::Unacquired(seed) => Some(seed),
            Ownership::Deferred(_) | Ownership::Owned(_) => None,
        };
        let acquired = match acquire_state(
            &mut *self.store,
            &self.state_id,
            seed,
            self.terminal_receipt_limit,
            self.deferred_start,
            initial,
            checkpoint,
            journal,
        )
        .await
        {
            Ok(acquired) => acquired,
            Err((error, poison)) => {
                if poison {
                    self.poisoned = true;
                }
                return Err(error);
            }
        };
        self.committed_records = acquired.committed_records;
        self.committed = CommittedKeys::default();
        self.preview = None;
        self.ownership = acquired.ownership;
        self.state = acquired.state;
        self.next_event = None;
        Ok(acquired.initial_committed)
    }

    async fn acquire_agent(
        &mut self,
        initial: Option<crate::InitialSettings>,
        checkpoint: Option<EncodedPayload>,
        journal: Option<crate::child_journal::Seed>,
        preloaded: Option<LoadedCheckpoint>,
    ) -> Result<AgentAcquisition> {
        let initial_committed = self.acquire(initial, checkpoint, journal).await?;
        let Some(generation) = self.next_agent_generation.checked_add(1) else {
            self.poisoned = true;
            return Err(Error::InvalidState(
                "model-owner generation exceeded the u64 range".to_owned(),
            ));
        };
        self.claimed.clear();
        self.running.clear();
        self.next_agent_generation = generation;
        self.active_agent_generation = Some(generation);
        let checkpoint = match self.state.latest_checkpoint() {
            Some(value) => Some(
                match preloaded.filter(|(payload, _)| payload.key() == value.key()) {
                    Some((payload, records)) => {
                        self.committed_records.extend(records.iter().cloned());
                        payload
                    }
                    None => {
                        value
                            .load_noting(
                                &mut *self.store,
                                &self.state_id,
                                &mut self.committed_records,
                            )
                            .await?
                    }
                },
            ),
            None => None,
        };
        Ok(AgentAcquisition {
            generation,
            checkpoint,
            initial_committed,
        })
    }

    async fn commit_standalone(
        &mut self,
        checkpoint: EncodedPayload,
        write: SessionWrite,
    ) -> Result<SessionReceipt> {
        self.abandon_stale("").await?;
        if let Some((pending_id, _)) = self.state.first_pending_operation() {
            return Err(Error::OperationBlocked {
                operation_id: "standalone-checkpoint".to_owned(),
                pending_id: pending_id.to_owned(),
            });
        }
        self.stage(write)?;
        let persisted = self
            .applied_settling(
                Transition::CheckpointCommitted { checkpoint },
                Settle::Durable,
            )
            .await?;
        Ok(self.receipt(persisted))
    }

    async fn abandon_stale(&mut self, except: &str) -> Result<()> {
        if self.abandonable.is_empty() {
            return Ok(());
        }
        loop {
            let Some((operation_id, operation)) = self.state.first_pending_operation() else {
                return Ok(());
            };
            if operation_id == except || self.claimed.contains_key(operation_id) {
                return Ok(());
            }
            let (operation_id, input) = (operation_id.to_owned(), operation.input.clone());
            let checkpoint = operation
                .cancellation_requires_checkpoint()
                .then(|| self.state.latest_checkpoint().cloned());
            let input = input.load(&mut *self.store, &self.state_id).await?;
            let kind = serde_json::from_str::<serde_json::Value>(input.json()?)
                .ok()
                .and_then(|input| input.get("kind")?.as_str().map(str::to_owned));
            if !kind.is_some_and(|kind| self.abandonable.contains(&kind)) {
                return Ok(());
            }
            let checkpoint = match checkpoint {
                Some(Some(checkpoint)) => Some(checkpoint),
                Some(None) => return Err(Error::CancellationCheckpointRequired { operation_id }),
                None => None,
            };
            nanocode_trace::warn!(
                operation = operation_id,
                "abandoning a maintenance operation left pending without a live attempt"
            );
            self.apply(Transition::OperationCancelled {
                operation_id,
                checkpoint,
            })
            .await?;
        }
    }

    async fn same_input(
        &mut self,
        stored: &EncodedPayload,
        input: &EncodedPayload,
    ) -> Result<bool> {
        if stored == input {
            return Ok(true);
        }
        let Ok(given) = input.json() else {
            return Ok(false);
        };
        let recorded = stored.load(&mut *self.store, &self.state_id).await?;
        let same = serde_json::from_str::<serde_json::Value>(recorded.json()?)
            .ok()
            .zip(serde_json::from_str::<serde_json::Value>(given).ok())
            .is_some_and(|(recorded, given)| recorded == given);
        if same {
            nanocode_trace::warn!(
                stored = stored.key(),
                given = input.key(),
                "a durable input encodes the stored one differently; its JSON is the same"
            );
        }
        Ok(same)
    }

    async fn admit(
        &mut self,
        caller: &Caller,
        operation_id: String,
        input: EncodedPayload,
    ) -> Result<Admission> {
        self.ownership.require_acquired()?;
        self.abandon_stale(&operation_id).await?;
        if let Some(operation) = self.state.operation(&operation_id) {
            let stored = operation.input.clone();
            if !self.same_input(&stored, &input).await? {
                return Err(Error::OperationConflict { operation_id });
            }
            if self.claimed.contains_key(&operation_id) {
                return Err(Error::OperationActive { operation_id });
            }
            let operation = self.state.operation(&operation_id).ok_or_else(|| {
                Error::InvalidState(format!("operation `{operation_id}` disappeared"))
            })?;
            return match &operation.status {
                OperationStatus::Pending => {
                    self.claimed.insert(operation_id, caller.clone());
                    Ok(Admission::Pending)
                }
                OperationStatus::Completed { checkpoint, output } => {
                    let head = self.claimed.is_empty()
                        && self.state.first_pending_operation_where(|_| true).is_none()
                        && self
                            .state
                            .latest_checkpoint()
                            .is_some_and(|latest| latest.key() == checkpoint.key());
                    let checkpoint = if head {
                        None
                    } else {
                        Some(checkpoint.load(&mut *self.store, &self.state_id).await?)
                    };
                    Ok(Admission::Completed {
                        checkpoint,
                        output: output.load(&mut *self.store, &self.state_id).await?,
                    })
                }
                OperationStatus::Failed { checkpoint, error } => Ok(Admission::Failed {
                    checkpoint: checkpoint.load(&mut *self.store, &self.state_id).await?,
                    error: error.clone(),
                }),
                OperationStatus::Cancelled { .. } => Ok(Admission::Cancelled),
            };
        }
        if let Some((pending_id, _)) = self
            .state
            .first_pending_operation_where(|pending_id| !self.claimed.contains_key(pending_id))
        {
            return Err(Error::OperationBlocked {
                operation_id,
                pending_id: pending_id.to_owned(),
            });
        }
        let revision = self.state.revision();
        let logged = self.logged_prompts
            && revision > 0
            && self.batch.is_none()
            && self.state.session().is_some_and(|record| {
                record.lineage.parent_session_id.is_none() && *record.session_id == *self.state_id
            });
        if !logged
            || self
                .state
                .apply_within(
                    revision,
                    Transition::OperationAccepted {
                        operation_id: operation_id.clone(),
                        input: input.clone(),
                    },
                )
                .is_err()
        {
            let entry = Transition::OperationAccepted {
                operation_id: operation_id.clone(),
                input,
            };
            if matches!(self.ownership, Ownership::Deferred(_)) && self.batch.is_none() {
                self.applied_settling(entry, Settle::Ordered).await?;
            } else {
                self.apply(entry).await?;
            }
        }
        self.ownership.settle_initial()?;
        self.claimed.insert(operation_id, caller.clone());
        Ok(Admission::Accepted)
    }

    async fn admit_automatic(
        &mut self,
        caller: &Caller,
        candidate_operation_id: String,
        input: EncodedPayload,
    ) -> Result<(String, Admission)> {
        self.ownership.require_acquired()?;
        self.abandon_stale(&candidate_operation_id).await?;
        if let Some((pending_id, operation)) = self
            .state
            .first_pending_operation_where(|pending_id| !self.claimed.contains_key(pending_id))
        {
            let (recovered_id, stored) = (pending_id.to_owned(), operation.input.clone());
            if !self.same_input(&stored, &input).await? {
                return Err(Error::OperationBlocked {
                    operation_id: candidate_operation_id,
                    pending_id: recovered_id,
                });
            }
            let admission = self.admit(caller, recovered_id.clone(), stored).await?;
            return Ok((recovered_id, admission));
        }
        let admission = self
            .admit(caller, candidate_operation_id.clone(), input)
            .await?;
        Ok((candidate_operation_id, admission))
    }

    async fn begin_attempt(&mut self, caller: &Caller, operation_id: String) -> Result<()> {
        self.require_claimed(caller, &operation_id)?;
        self.abandon_stale(&operation_id).await?;
        if let Some((pending_id, _)) = self.state.first_pending_operation()
            && pending_id != operation_id
        {
            return Err(Error::OperationBlocked {
                operation_id,
                pending_id: pending_id.to_owned(),
            });
        }
        let operation = self.accepted_operation(&operation_id)?;
        if operation.status.is_terminal() {
            return Err(Error::OperationTerminal { operation_id });
        }
        if self.running.contains(&operation_id) {
            return Err(Error::AttemptActive { operation_id });
        }
        self.running.insert(operation_id);
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    async fn accept_steer(
        &mut self,
        caller: &Caller,
        operation_id: String,
        model_call_index: u32,
        at_least: bool,
        input: EncodedPayload,
        message_id: Option<String>,
        identity: Option<EncodedPayload>,
    ) -> Result<Option<(u32, u32)>> {
        let operation = self.require_claimed_running_op(caller, &operation_id)?;
        let boundary = if at_least {
            model_call_index.max(operation.model_calls_started())
        } else {
            model_call_index
        };
        let identity = identity.as_ref().unwrap_or(&input);
        if let Some(id) = &message_id
            && let Some(receipt) = operation.steer_receipts.get(id)
        {
            if !identity.matches_key(&receipt.input_key) {
                return Err(Error::SteerConflict {
                    message_id: id.clone(),
                });
            }
            if receipt.withdrawn {
                return Err(Error::SteerWithdrawn {
                    message_id: id.clone(),
                });
            }
            return Ok(None);
        }
        let steer_index = u32::try_from(operation.steers.len())
            .ok()
            .and_then(|length| length.checked_add(operation.retired_steers)?.checked_add(1))
            .ok_or_else(|| {
                Error::InvalidState(format!(
                    "operation `{operation_id}` exceeded the steer counter range"
                ))
            })?;
        let input_key = (identity.key() != input.key()).then(|| identity.key().to_owned());
        self.apply(Transition::SteerAccepted {
            message_id,
            operation_id,
            steer_index,
            accepted_after_model_call_index: boundary,
            input,
            input_key,
        })
        .await?;
        Ok(Some((steer_index, boundary)))
    }

    fn carried(
        &self,
        operation_id: &str,
        message_id: &str,
        identity: &EncodedPayload,
    ) -> Result<bool> {
        let mut known = false;
        for (id, operation) in self.state.operations().iter() {
            let Some(receipt) = operation.steer_receipts.get(message_id) else {
                continue;
            };
            if !identity.matches_key(&receipt.input_key) {
                return Err(Error::SteerConflict {
                    message_id: message_id.to_owned(),
                });
            }
            if *id == operation_id {
                if receipt.withdrawn {
                    return Err(Error::SteerWithdrawn {
                        message_id: message_id.to_owned(),
                    });
                }
                return Ok(false);
            }
            if operation.steer_read(message_id)
                && !crate::sim::mutated(crate::sim::Mutation::CarryIgnoresEarlierRead)
            {
                return Ok(false);
            }
            known = true;
        }
        if !known
            && !self.state.receipts_complete()
            && !crate::sim::mutated(crate::sim::Mutation::CarryIgnoresPrunedReceipts)
        {
            return Err(Error::SteerUnknown {
                message_id: message_id.to_owned(),
            });
        }
        Ok(true)
    }

    async fn carry_steers(
        &mut self,
        caller: &Caller,
        operation_id: String,
        steers: Vec<(String, EncodedPayload, EncodedPayload)>,
    ) -> Result<Vec<Option<(u32, u32)>>> {
        let operation = self.require_claimed_running_op(caller, &operation_id)?;
        let boundary = operation.model_calls_started();
        let held = u32::try_from(operation.steers.len())
            .ok()
            .and_then(|length| length.checked_add(operation.retired_steers));
        if held
            .zip(u32::try_from(steers.len()).ok())
            .and_then(|(held, carried)| held.checked_add(carried))
            .is_none()
        {
            return Err(Error::SteerRangeExhausted { operation_id });
        }
        let mut accepted = Vec::with_capacity(steers.len());
        for (message_id, _, identity) in &steers {
            accepted.push(self.carried(&operation_id, message_id, identity)?);
        }
        if !accepted.contains(&true) {
            return Ok(vec![None; steers.len()]);
        }
        let base = self.begin_batch(next_revision(self.state.revision())?);
        let mut outcome = Ok(());
        let mut carried = Vec::with_capacity(steers.len());
        for ((message_id, input, identity), accept) in steers.into_iter().zip(accepted) {
            if !accept {
                carried.push(None);
                continue;
            }
            match self
                .accept_steer(
                    caller,
                    operation_id.clone(),
                    boundary,
                    false,
                    input,
                    Some(message_id),
                    Some(identity),
                )
                .await
            {
                Ok(entry) => carried.push(entry),
                Err(error) => {
                    outcome = Err(error);
                    break;
                }
            }
        }
        self.commit_batch(base, outcome, Settle::Durable).await?;
        Ok(carried)
    }

    fn retained_steers(&self, caller: &Caller, operation_id: &str) -> Result<Vec<StoredSteer>> {
        let operation = self.require_claimed_running_op(caller, operation_id)?;
        operation
            .steers
            .iter()
            .cloned()
            .enumerate()
            .map(|(offset, state)| {
                let index = u32::try_from(offset)
                    .ok()
                    .and_then(|offset| offset.checked_add(operation.retired_steers)?.checked_add(1))
                    .ok_or_else(|| {
                        Error::InvalidState(format!(
                            "operation `{operation_id}` exceeded the steer counter range"
                        ))
                    })?;
                Ok(StoredSteer { index, state })
            })
            .collect()
    }

    async fn bind_steers(
        &mut self,
        caller: &Caller,
        operation_id: String,
        steers: RangeInclusive<u32>,
        model_call_index: u32,
    ) -> Result<()> {
        self.require_claimed_running(caller, &operation_id)?;
        let mut unbound = Vec::new();
        for steer_index in steers {
            let retained = self
                .state
                .operation(&operation_id)
                .and_then(|operation| {
                    steer_index
                        .checked_sub(operation.retired_steers)?
                        .checked_sub(1)
                        .and_then(|index| operation.steers.get(usize::try_from(index).ok()?))
                })
                .ok_or_else(|| {
                    Error::InvalidState(format!(
                        "steer {steer_index} in operation `{operation_id}` was bound before acceptance"
                    ))
                })?;
            match retained.model_call_index {
                Some(retained) if retained == model_call_index => {}
                Some(retained) => {
                    return Err(Error::InvalidState(format!(
                        "steer {steer_index} in operation `{operation_id}` changed model boundary from {retained} to {model_call_index}"
                    )));
                }
                None => unbound.push(steer_index),
            }
        }
        if unbound.is_empty() {
            return Ok(());
        }
        let base = self.begin_batch(next_revision(self.state.revision())?);
        let mut outcome = Ok(());
        for steer_index in unbound {
            outcome = self
                .apply(Transition::SteerBound {
                    operation_id: operation_id.clone(),
                    steer_index,
                    model_call_index,
                })
                .await;
            if outcome.is_err() {
                break;
            }
        }
        self.commit_batch(base, outcome, Settle::Durable).await
    }

    async fn begin_step(
        &mut self,
        caller: &Caller,
        operation_id: String,
        step_id: String,
        kind: String,
        input: EncodedPayload,
    ) -> Result<BeginStep> {
        self.require_claimed(caller, &operation_id)?;
        if let Some((pending_id, _)) = self.state.first_pending_operation()
            && pending_id != operation_id
        {
            return Err(Error::OperationBlocked {
                operation_id,
                pending_id: pending_id.to_owned(),
            });
        }
        self.require_running(&operation_id)?;
        if let Some(step) = self
            .state
            .operation(&operation_id)
            .and_then(|op| op.steps.get(&step_id))
            .cloned()
        {
            if step.kind != kind || !self.same_input(&step.input, &input).await? {
                return Err(Error::StepChanged {
                    operation_id,
                    step_id,
                });
            }
            return match &step.status {
                StepStatus::Completed(output) => Ok(BeginStep::Replay(
                    output.load(&mut *self.store, &self.state_id).await?,
                )),
                StepStatus::EffectPending => Ok(BeginStep::Interrupted),
            };
        }
        self.apply(Transition::StepStarted {
            operation_id,
            step_id,
            kind,
            input,
        })
        .await?;
        Ok(BeginStep::Execute)
    }

    async fn complete_step(
        &mut self,
        caller: &Caller,
        operation_id: String,
        step_id: String,
        output: EncodedPayload,
    ) -> Result<()> {
        self.require_claimed(caller, &operation_id)?;
        let Some(step) = self
            .state
            .operation(&operation_id)
            .and_then(|op| op.steps.get(&step_id))
        else {
            return Err(Error::StepNotStarted {
                operation_id,
                step_id,
            });
        };
        let status = step.status.clone();
        self.require_running(&operation_id)?;
        match status {
            StepStatus::Completed(_) => Err(Error::InvalidState(format!(
                "step `{step_id}` in operation `{operation_id}` already completed"
            ))),
            StepStatus::EffectPending => {
                self.apply(Transition::StepCompleted {
                    operation_id,
                    step_id,
                    output,
                })
                .await
            }
        }
    }

    fn defer_step(
        &mut self,
        caller: &Caller,
        operation_id: String,
        step_id: String,
        output: EncodedPayload,
    ) -> Result<()> {
        self.require_claimed_running(caller, &operation_id)?;
        match self
            .state
            .operation(&operation_id)
            .and_then(|op| op.steps.get(&step_id))
            .map(|step| &step.status)
        {
            None => Err(Error::StepNotStarted {
                operation_id,
                step_id,
            }),
            Some(StepStatus::Completed(_)) => Err(Error::InvalidState(format!(
                "step `{step_id}` in operation `{operation_id}` already completed"
            ))),
            Some(StepStatus::EffectPending) => {
                let revision = self.state.revision();
                let key = (operation_id.clone(), step_id.clone());
                self.state.apply_within(
                    revision,
                    Transition::StepCompleted {
                        operation_id,
                        step_id,
                        output,
                    },
                )?;
                if !self.rerun_steps.remove(&key) {
                    self.unsaved_results.insert(key);
                }
                self.deferred_writes = true;
                Ok(())
            }
        }
    }

    fn accepted_operation(&self, operation_id: &str) -> Result<&OperationState> {
        self.state.operation(operation_id).ok_or_else(|| {
            Error::InvalidState(format!("operation `{operation_id}` was not accepted"))
        })
    }

    fn require_claimed(&self, caller: &Caller, operation_id: &str) -> Result<()> {
        if self.claimed.get(operation_id) == Some(caller) {
            Ok(())
        } else {
            Err(Error::OperationNotClaimed {
                operation_id: operation_id.to_owned(),
            })
        }
    }

    fn require_running(&self, operation_id: &str) -> Result<()> {
        let operation = self.accepted_operation(operation_id)?;
        if operation.status.is_terminal() {
            return Err(Error::OperationTerminal {
                operation_id: operation_id.to_owned(),
            });
        }
        if !self.running.contains(operation_id) {
            return Err(Error::AttemptNotStarted {
                operation_id: operation_id.to_owned(),
            });
        }
        Ok(())
    }

    fn require_claimed_running(&self, caller: &Caller, operation_id: &str) -> Result<()> {
        self.require_claimed(caller, operation_id)?;
        self.require_running(operation_id)
    }

    fn require_claimed_running_op(
        &self,
        caller: &Caller,
        operation_id: &str,
    ) -> Result<&OperationState> {
        self.require_claimed_running(caller, operation_id)?;
        self.accepted_operation(operation_id)
    }

    fn release_claim(&mut self, caller: &Caller, operation_id: &str) -> Result<()> {
        self.require_claimed(caller, operation_id)?;
        self.claimed.remove(operation_id);
        self.running.remove(operation_id);
        Ok(())
    }

    fn release_claim_if_owned(&mut self, caller: &Caller, operation_id: &str) {
        if self.claimed.get(operation_id) == Some(caller) {
            self.claimed.remove(operation_id);
            self.running.remove(operation_id);
        }
    }

    fn begin_batch(&mut self, revision: u64) -> DurableState {
        let base = self.state.clone();
        self.batch = Some(revision);
        base
    }

    async fn commit_batch(
        &mut self,
        base: DurableState,
        outcome: Result<()>,
        settle: Settle,
    ) -> Result<()> {
        self.batch = None;
        let mut next = std::mem::replace(&mut self.state, base);
        outcome?;
        if let Some(limit) = self.terminal_receipt_limit {
            let _ = next.retain_terminal_receipts(limit);
        }
        self.persist_settling(next, settle).await?;
        Ok(())
    }

    async fn apply(&mut self, entry: Transition) -> Result<()> {
        if let Some(revision) = self.batch {
            return if self.state.revision() == revision {
                self.state.apply_within(revision, entry)
            } else {
                self.state.apply_transition(revision, entry)
            };
        }
        self.applied_settling(entry, Settle::Durable).await?;
        Ok(())
    }

    async fn commit_writes(
        &mut self,
        caller: &Caller,
        operation_id: String,
        writes: Vec<OwnerWrite>,
        deferred: bool,
    ) -> Result<Vec<WriteOutcome>> {
        let settle = if deferred {
            Settle::Ordered
        } else {
            Settle::Durable
        };
        let deferred = deferred
            && self.unsaved_results.is_empty()
            && !writes.iter().any(|write| {
                matches!(write, OwnerWrite::CompleteStep { step_id, .. }
                    if !self.rerun_steps.contains(&(operation_id.clone(), step_id.clone())))
            });
        let revision = if deferred {
            self.state.revision()
        } else {
            next_revision(self.state.revision())?
        };
        let base = self.begin_batch(revision);
        let mut outcomes = Vec::with_capacity(writes.len());
        let mut failure = None;
        let mut begun = Vec::new();
        let mut completed = Vec::new();
        for write in writes {
            let outcome = match write {
                OwnerWrite::Advance { continuation } => {
                    match self.require_claimed_running(caller, &operation_id) {
                        Ok(()) => self
                            .apply(Transition::ExecutionAdvanced {
                                operation_id: operation_id.clone(),
                                continuation,
                            })
                            .await
                            .map(|()| WriteOutcome::Advanced),
                        Err(error) => Err(error),
                    }
                }
                OwnerWrite::BeginStep {
                    step_id,
                    kind,
                    input,
                } => {
                    begun.push((operation_id.clone(), step_id.clone()));
                    self.begin_step(caller, operation_id.clone(), step_id, kind, input)
                        .await
                        .map(WriteOutcome::Began)
                }
                OwnerWrite::CompleteStep { step_id, output } => {
                    completed.push((operation_id.clone(), step_id.clone()));
                    self.complete_step(caller, operation_id.clone(), step_id, output)
                        .await
                        .map(|()| WriteOutcome::Completed)
                }
            };
            match outcome {
                Ok(outcome) => outcomes.push(outcome),
                Err(error) => {
                    failure = Some(error);
                    break;
                }
            }
        }
        self.batch = None;
        let mut next = std::mem::replace(&mut self.state, base);
        if let Some(error) = failure {
            return Err(error);
        }
        for key in &completed {
            self.rerun_steps.remove(key);
        }
        if deferred {
            self.rerun_steps.extend(begun);
            self.state = next;
            self.deferred_writes = true;
            return Ok(outcomes);
        }
        if next.revision() == revision {
            if let Some(limit) = self.terminal_receipt_limit {
                let _ = next.retain_terminal_receipts(limit);
            }
            self.persist_settling(next, settle).await?;
        }
        Ok(outcomes)
    }

    fn receipt(&self, persisted: Persisted) -> SessionReceipt {
        SessionReceipt {
            revision: persisted.revision,
            events: persisted.events,
            record: self.state.session().cloned(),
        }
    }

    async fn applied_settling(&mut self, entry: Transition, settle: Settle) -> Result<Persisted> {
        let expected_revision = next_revision(self.state.revision())?;
        let mut next = self.state.clone();
        next.apply_transition(expected_revision, entry)?;
        if let Some(limit) = self.terminal_receipt_limit {
            let _ = next.retain_terminal_receipts(limit);
        }
        self.persist_settling(next, settle).await
    }

    fn stage(&mut self, write: SessionWrite) -> Result<()> {
        if !write.events.is_empty() && !self.store.supports_events() {
            return Err(StoreError::NotCommitted(
                "this store does not record state events".to_owned(),
            )
            .into());
        }
        if write.metadata.is_some() && self.state.session().is_none() {
            return Err(Error::InvalidState(
                "session metadata requires a session record".to_owned(),
            ));
        }
        if write != SessionWrite::default() {
            self.staged.push(write);
        }
        Ok(())
    }

    async fn persist_deferred(&mut self) -> Result<()> {
        let mut next = self.state.clone();
        next.advance_revision(next_revision(self.state.revision())?)?;
        if let Some(limit) = self.terminal_receipt_limit {
            let _ = next.retain_terminal_receipts(limit);
        }
        self.persist_settling(next, Settle::Durable).await?;
        assert!(
            !self.deferred_writes,
            "a commit leaves no deferred writes behind"
        );
        Ok(())
    }

    async fn append(&mut self, write: SessionWrite) -> Result<SessionReceipt> {
        self.stage(write)?;
        let mut next = self.state.clone();
        next.advance_revision(next_revision(self.state.revision())?)?;
        let persisted = self.persist_settling(next, Settle::Durable).await?;
        Ok(self.receipt(persisted))
    }

    async fn preview(&mut self, state: &DurableState) -> Result<Option<String>> {
        if !state.receipts_loaded()
            && let Some((_, preview)) = &self.preview
        {
            return Ok(preview.clone());
        }
        let Some(input) = state.first_input(&mut *self.store, &self.state_id).await? else {
            return Ok(None);
        };
        let key = input.key();
        if let Some((cached, preview)) = &self.preview
            && cached == key
        {
            return Ok(preview.clone());
        }
        let input: serde_json::Value = input
            .load(&mut *self.store, &self.state_id)
            .await?
            .decode()?;
        let preview = prompt_text(&input);
        self.preview = Some((key.to_owned(), preview.clone()));
        Ok(preview)
    }

    fn settle_committed(&mut self) {
        if crate::sim::mutated(crate::sim::Mutation::CommittedKeysOwned) {
            return;
        }
        for key in self.committed_records.drain() {
            self.committed.insert(&key);
        }
    }

    async fn persist_settling(
        &mut self,
        mut next: DurableState,
        settle: Settle,
    ) -> Result<Persisted> {
        let expected_revision = next_revision(self.state.revision())?;
        if next.revision() != expected_revision {
            return Err(Error::InvalidState(format!(
                "next current state has revision {}, expected {expected_revision}",
                next.revision()
            )));
        }
        let summaries = self.store.supports_summaries();
        let preview = if summaries && next.session().is_some() {
            self.preview(&next).await.map_err(|error| {
                StoreError::NotCommitted(format!("could not prepare session summary: {error}"))
            })?
        } else {
            None
        };
        if let Some(record) = next.session_mut() {
            for metadata in self
                .staged
                .iter()
                .filter_map(|write| write.metadata.as_ref())
            {
                metadata.apply(record);
            }
        }
        let events: Vec<StoreEvent> = self
            .staged
            .iter()
            .flat_map(|write| write.events.iter().cloned())
            .collect();
        if let Some(record) = next.session_mut() {
            record.record_events(&events);
        }
        if self.terminal_receipt_limit.is_none() {
            next.seal_receipts()?;
        }
        self.settle_committed();
        let records = if self.store.facts_only() && matches!(self.checkpoints, Checkpoints::Unread)
        {
            Vec::new()
        } else {
            let (committed, noted) = (&self.committed, &self.committed_records);
            next.stage_records_unless(&|key| committed.contains(key) || noted.contains(key))
        };
        self.committed.renew();
        if let Some(session) = next.session_mut() {
            session.touch();
        }
        let payload = match self.checkpoints {
            Checkpoints::Stored => next.checkpoint_payload()?,
            Checkpoints::Unread => String::new(),
        };
        let summary = if summaries {
            match summarize(&next, preview).map_err(|error| {
                StoreError::NotCommitted(format!("could not prepare session summary: {error}"))
            })? {
                Some(summary) => SummaryUpdate::Set(summary),
                None if is_listed(&self.state) => SummaryUpdate::Remove,
                None => SummaryUpdate::Unchanged,
            }
        } else {
            SummaryUpdate::Unchanged
        };
        let (Ownership::Deferred(owner) | Ownership::Owned(owner)) = &self.ownership else {
            return Err(Error::InvalidState(format!(
                "state {} was persisted before its owner was acquired",
                self.state_id
            )));
        };
        let owner = owner.clone();
        let mut retried = false;
        let committed = loop {
            let error = match self
                .store
                .commit(
                    &self.state_id,
                    &owner,
                    self.state.revision(),
                    StateCommit {
                        payload: &payload,
                        records: &records,
                        events: &events,
                        summary: &summary,
                        settle,
                    },
                )
                .await
            {
                Ok(committed) => break committed,
                Err(error @ (StoreError::NotCommitted(_) | StoreError::Queued { .. })) => {
                    return Err(error.into());
                }
                Err(error) => error,
            };
            match self
                .resolve_commit(expected_revision, &payload, events.len())
                .await
            {
                Resolution::Committed(committed) => {
                    nanocode_trace::warn!(
                        state_id = &*self.state_id,
                        revision = expected_revision,
                        %error,
                        "durability commit reported an error but the store holds its payload; treating it as committed"
                    );
                    break committed;
                }
                Resolution::Absent if !retried && !matches!(error, StoreError::Fenced) => {
                    nanocode_trace::warn!(
                        state_id = &*self.state_id,
                        revision = expected_revision,
                        %error,
                        "durability commit reported an error and the store still holds the previous revision; retrying the same conditional commit"
                    );
                    retried = true;
                }
                Resolution::Absent | Resolution::Unknown => {
                    self.poisoned = true;
                    return Err(error.into());
                }
            }
        };
        if committed.revision != expected_revision {
            self.poisoned = true;
            return Err(Error::InvalidState(format!(
                "store returned revision {} after replacing expected revision {expected_revision}",
                committed.revision
            )));
        }
        let assigned = match committed.first_event {
            None if events.is_empty() => Some(0..0),
            Some(first)
                if first > 0
                    && !events.is_empty()
                    && self.next_event.is_none_or(|next| first >= next) =>
            {
                u64::try_from(events.len())
                    .ok()
                    .and_then(|count| first.checked_add(count))
                    .map(|end| first..end)
            }
            Some(_) | None => None,
        };
        let Some(assigned) = assigned else {
            self.poisoned = true;
            return Err(Error::InvalidState(
                "store acknowledged an event sequence range that does not match the committed events".to_owned(),
            ));
        };
        self.committed_records
            .extend(records.into_iter().map(|record| record.key));
        self.settle_committed();
        self.committed.persisted();
        if !assigned.is_empty() {
            self.next_event = Some(assigned.end);
        }
        self.staged.clear();
        self.unsaved_results.clear();
        self.deferred_writes = false;
        self.state = next;
        Ok(Persisted {
            revision: committed.revision,
            events: assigned,
        })
    }

    async fn resolve_commit(&mut self, revision: u64, payload: &str, events: usize) -> Resolution {
        let Ok(stored) = self.store.peek(&self.state_id).await else {
            return Resolution::Unknown;
        };
        if stored.revision == self.state.revision() {
            return Resolution::Absent;
        }
        if stored.revision != revision || stored.payload.as_deref() != Some(payload) {
            return Resolution::Unknown;
        }
        match (events, self.next_event) {
            (0, _) => Resolution::Committed(Committed {
                revision,
                first_event: None,
            }),
            (_, Some(next)) => Resolution::Committed(Committed {
                revision,
                first_event: Some(next),
            }),
            (_, None) => Resolution::Unknown,
        }
    }

    async fn describe(&mut self, record: SessionRecord) -> Result<SessionRecord> {
        if record.session_id != *self.state_id {
            return Err(Error::InvalidState(format!(
                "session record {} does not describe state {}",
                record.session_id, self.state_id
            )));
        }
        let merged = match self.state.session() {
            Some(stored) => stored.merged(record),
            None => record,
        };
        if self.state.session() == Some(&merged) {
            return Ok(merged);
        }
        let mut next = self.state.clone();
        next.set_session(Some(merged.clone()));
        next.advance_revision(next_revision(self.state.revision())?)?;
        self.persist_settling(next, Settle::Durable).await?;
        Ok(self.state.session().cloned().unwrap_or(merged))
    }

    async fn discard_unused(&mut self) -> Result<()> {
        if let Some(operation_id) = self.state.operations().keys().next() {
            return Err(Error::InvalidState(format!(
                "cannot discard state {} with retained operation {operation_id}",
                self.state_id
            )));
        }
        if self.state.session().is_none() && self.state.latest_checkpoint().is_none() {
            return Ok(());
        }
        self.persist_settling(
            DurableState::retracted(next_revision(self.state.revision())?),
            Settle::Durable,
        )
        .await?;
        Ok(())
    }

    async fn prune_retained(&mut self) -> Result<()> {
        let Some(limit) = self.terminal_receipt_limit else {
            return Ok(());
        };
        let mut next = self.state.clone();
        if !next.retain_terminal_receipts(limit) {
            return Ok(());
        }
        next.advance_revision(next_revision(self.state.revision())?)?;
        self.persist_settling(next, Settle::Durable).await?;
        Ok(())
    }
}

const fn finishing_attempt_releases_claim(outcome: &Result<()>) -> bool {
    matches!(
        outcome,
        Ok(()) | Err(Error::Store(StoreError::NotCommitted(_)))
    )
}

fn store_update_error(error: Error) -> StoreError {
    StoreError::Backend(error.to_string())
}

fn update_session(
    stored: &StoredState,
    record: Option<SessionRecord>,
    initial: Option<crate::InitialSettings>,
    checkpoint: Option<EncodedPayload>,
    committed: &AtomicBool,
) -> std::result::Result<Option<StoreReplacement>, StoreError> {
    if record.is_none() && initial.is_none() && checkpoint.is_none() {
        return Ok(None);
    }
    let mut state = reduce(stored.clone()).map_err(store_update_error)?;
    let mut merged = match (state.session(), record) {
        (Some(existing), Some(record)) => Some(existing.merged(record)),
        (existing, record) => record.or_else(|| existing.cloned()),
    };
    if let (Some(merged), Some(initial)) = (&mut merged, initial)
        && merged.initial.is_none()
    {
        merged.initial = Some(initial);
    }
    let checkpoint = checkpoint.filter(|_| {
        state.session().is_none() && state.latest_checkpoint().is_none() && !state.has_operations()
    });
    let Some(checkpoint) = checkpoint else {
        if state.session() == merged.as_ref() {
            return Ok(None);
        }
        state.set_session(merged);
        let revision = next_revision(state.revision()).map_err(store_update_error)?;
        state
            .advance_revision(revision)
            .map_err(store_update_error)?;
        return staged_update(state).map(Some).map_err(store_update_error);
    };
    state.set_session(merged);
    let revision = next_revision(state.revision()).map_err(store_update_error)?;
    state
        .apply_transition(revision, Transition::CheckpointCommitted { checkpoint })
        .map_err(store_update_error)?;
    let replacement = staged_update(state).map_err(store_update_error)?;
    committed.store(true, Ordering::Release);
    Ok(Some(replacement))
}

fn staged_update(mut state: DurableState) -> Result<StoreReplacement> {
    let records = state.stage_records();
    if let Some(record) = state.session_mut() {
        record.touch();
    }
    Ok(StoreReplacement {
        payload: state.checkpoint_payload()?,
        records,
    })
}

fn reduce(stored: StoredState) -> Result<DurableState> {
    let Some(payload) = stored.payload else {
        return if stored.revision == 0 {
            Ok(DurableState::default())
        } else {
            Err(Error::InvalidState(format!(
                "store reported revision {} without a payload",
                stored.revision
            )))
        };
    };
    if stored.revision == 0 {
        return Err(Error::InvalidState(
            "store retained a payload at revision zero".to_owned(),
        ));
    }
    let RetainedCheckpoint {
        nanocode_durable_state,
        nanocode_session,
    } = serde_json::from_str(&payload).map_err(|source| Error::Decode {
        revision: stored.revision,
        source,
    })?;
    let mut state = DurableState::from_checkpoint(stored.revision, nanocode_durable_state)?;
    state.set_session(nanocode_session);
    Ok(state)
}

pub(crate) fn reduce_peeked(stored: StoredState) -> Result<DurableState> {
    reduce(stored)
}

pub(crate) fn retains_no_operation(payload: &str) -> bool {
    #[derive(serde::Deserialize)]
    struct Head<'a> {
        #[serde(borrow)]
        nanocode_durable_state: Retained<'a>,
    }
    #[derive(serde::Deserialize)]
    struct Retained<'a> {
        #[serde(borrow)]
        operations: &'a serde_json::value::RawValue,
    }
    serde_json::from_str::<Head<'_>>(payload)
        .is_ok_and(|head| head.nanocode_durable_state.operations.get() == "{}")
}

#[derive(Clone)]
pub struct WeakDurableSession {
    channels: std::sync::Weak<nanocode_sync::OnceCell<DriverChannels>>,
    slots: std::sync::Weak<SessionSlots>,
    store: SharedStore,
    state_id: Arc<str>,
    terminal_receipt_limit: Option<usize>,
    is_subagent: bool,
}

impl WeakDurableSession {
    async fn commands(&self) -> Option<mpsc::Sender<CommandRequest>> {
        let channels = self.channels.upgrade()?;
        if let Some(ch) = channels.get() {
            return Some(ch.commands.clone());
        }
        let slots = self.slots.upgrade()?;
        channels
            .get_or_try_init(|| async {
                spawn_born(
                    &slots.birth,
                    &self.store,
                    &self.state_id,
                    self.terminal_receipt_limit,
                    self.is_subagent,
                )
            })
            .await
            .ok()
            .map(|ch| ch.commands.clone())
    }

    async fn request<T>(
        &self,
        build: impl FnOnce(oneshot::Sender<Result<T>>) -> Command,
    ) -> Result<T> {
        let commands = self.commands().await.ok_or(Error::DriverStopped)?;
        send_request(&commands, build).await
    }

    pub async fn is_current_owner(&self) -> Result<bool> {
        let Some(commands) = self.commands().await else {
            return Ok(false);
        };
        match send_request(&commands, |result| Command::CurrentOwner { result }).await {
            Err(Error::DriverStopped) => Ok(false),
            outcome => outcome,
        }
    }

    pub async fn record(&self) -> Result<Option<SessionRecord>> {
        self.request(|result| Command::Record { result }).await
    }

    pub async fn append(&self, write: SessionWrite) -> Result<SessionReceipt> {
        self.request(|result| Command::Append { write, result })
            .await
    }
}

fn spawn_born(
    birth: &SwapOption<DriverBirthState>,
    store: &SharedStore,
    state_id: &Arc<str>,
    terminal_receipt_limit: Option<usize>,
    is_subagent: bool,
) -> Result<DriverChannels> {
    let birth_arc = birth.swap(None).ok_or_else(|| {
        Error::InvalidState("session birth consumed before driver spawn".to_owned())
    })?;
    let bs = Arc::try_unwrap(birth_arc).map_err(|arc| {
        birth.store(Some(arc));
        Error::InvalidState("session birth shared during driver spawn".to_owned())
    })?;
    let (commands_tx, commands_rx) = mpsc::channel(COMMAND_CAPACITY);
    let (releases_tx, releases_rx) = mpsc::unbounded_channel();
    if is_subagent {
        store.sessions.insert(
            Arc::clone(state_id),
            Live {
                state_id: Arc::clone(state_id),
                commands: commands_tx.downgrade(),
            },
        );
    }
    spawn_driver(Driver {
        store: Box::new(store.clone()),
        state_id: Arc::clone(state_id),
        state: bs.state,
        checkpoints: bs.checkpoints,
        terminal_receipt_limit,
        logged_prompts: store.logged_prompts,
        deferred_start: store.deferred_start,
        ownership: bs.ownership,
        next_agent_generation: bs.next_agent_generation,
        active_agent_generation: bs.active_agent_generation,
        claimed: HashMap::new(),
        running: HashSet::new(),
        abandonable: HashSet::new(),
        poisoned: false,
        staged: Vec::new(),
        preview: None,
        batch: None,
        rerun_steps: HashSet::new(),
        unsaved_results: HashSet::new(),
        deferred_writes: false,
        committed_records: bs.committed_records,
        committed: CommittedKeys::default(),
        next_event: None,
        sessions: Arc::clone(&store.sessions),
        commands: commands_rx,
        releases: releases_rx,
    })?;
    Ok(DriverChannels {
        commands: commands_tx,
        releases: releases_tx,
    })
}

struct DriverBirthState {
    state: DurableState,
    checkpoints: Checkpoints,
    ownership: Ownership,
    committed_records: HashSet<String>,
    next_agent_generation: u64,
    active_agent_generation: Option<u64>,
}

struct DriverChannels {
    commands: mpsc::Sender<CommandRequest>,
    releases: mpsc::UnboundedSender<ReleaseSignal>,
}

struct SessionSlots {
    preload: SwapOption<CheckpointPreload>,
    adopted: SwapOption<crate::JournalClaim>,
    birth: SwapOption<DriverBirthState>,
}

pub struct DurableSession {
    state_id: Arc<str>,
    store: SharedStore,
    terminal_receipt_limit: Option<usize>,
    channels: Arc<nanocode_sync::OnceCell<DriverChannels>>,
    caller_id: OwnerId,
    active_claims: AtomicUsize,
    seeded: Seeded,
    described: Option<SessionRecord>,
    stored: Option<SessionRecord>,
    slots: Arc<SessionSlots>,
}

pub(crate) type LoadedCheckpoint = (EncodedPayload, Arc<HashSet<String>>);

type HydratedPreload = (
    crate::Checkpoint,
    Option<Arc<HashSet<String>>>,
    Option<crate::Hydrated>,
);

struct CheckpointPreload {
    key: String,
    checkpoint: crate::Checkpoint,
    hydrated: Option<crate::Hydrated>,
    loaded: Option<LoadedCheckpoint>,
}

impl Clone for DurableSession {
    fn clone(&self) -> Self {
        Self {
            state_id: Arc::clone(&self.state_id),
            store: self.store.clone(),
            terminal_receipt_limit: self.terminal_receipt_limit,
            channels: Arc::clone(&self.channels),
            caller_id: OwnerId::new(),
            active_claims: AtomicUsize::new(0),
            seeded: self.seeded,
            described: self.described.clone(),
            stored: self.stored.clone(),
            slots: Arc::clone(&self.slots),
        }
    }
}

impl Drop for DurableSession {
    fn drop(&mut self) {
        if self.active_claims.load(Ordering::Acquire) > 0
            && let Some(ch) = self.channels.get()
        {
            let _ = ch
                .releases
                .send(ReleaseSignal::Direct(self.caller_id.clone()));
        }
    }
}

impl DurableSession {
    fn is_subagent(&self) -> bool {
        self.described.as_ref().is_some_and(spawned)
    }

    fn direct(&self) -> Caller {
        Caller::Direct(self.caller_id.clone())
    }

    async fn request<T>(
        &self,
        build: impl FnOnce(oneshot::Sender<Result<T>>) -> Command,
    ) -> Result<T> {
        let (result, receiver) = oneshot::channel();
        self.send(build(result)).await?;
        receive(receiver).await
    }

    async fn request_unit(&self, op: UnitOp) -> Result<()> {
        let caller = self.direct();
        self.request(|result| Command::Unit { caller, op, result })
            .await
    }

    async fn finish_claim(&self, op: UnitOp) -> Result<()> {
        let outcome = self.request_unit(op).await;
        if finishing_attempt_releases_claim(&outcome) {
            self.release_one_claim();
        }
        outcome
    }

    pub async fn open<S: StateStore + 'static>(
        store: S,
        state_id: impl Into<String>,
    ) -> Result<Self> {
        Self::open_shared(SharedStore::new(store)?, state_id.into(), None).await
    }

    pub async fn open_with_terminal_receipt_limit<S: StateStore + 'static>(
        store: S,
        state_id: impl Into<String>,
        limit: usize,
    ) -> Result<Self> {
        Self::open_shared(SharedStore::new(store)?, state_id.into(), Some(limit)).await
    }

    pub async fn prune_receipts(&self) -> Result<()> {
        self.request_unit(UnitOp::PruneReceipts).await
    }

    pub async fn open_shared(
        store: SharedStore,
        state_id: String,
        terminal_receipt_limit: Option<usize>,
    ) -> Result<Self> {
        Self::open_shared_described(store, state_id, terminal_receipt_limit, None).await
    }

    pub async fn open_shared_described(
        store: SharedStore,
        state_id: String,
        terminal_receipt_limit: Option<usize>,
        record: Option<SessionRecord>,
    ) -> Result<Self> {
        Self::prepare_shared_described(store, state_id, terminal_receipt_limit, record)
            .await?
            .acquired()
            .await
    }

    pub async fn open_scratch<S: StateStore + 'static>(
        store: S,
        state_id: impl Into<String>,
        terminal_receipt_limit: Option<usize>,
    ) -> Result<Self> {
        Self::prepare(
            SharedStore::new(store)?,
            state_id.into(),
            terminal_receipt_limit,
            Seed::Existing,
            Checkpoints::Unread,
        )?
        .acquired()
        .await
    }

    async fn acquired(mut self) -> Result<Self> {
        let birth_arc = self
            .slots
            .birth
            .swap(None)
            .ok_or_else(|| Error::InvalidState("session birth already consumed".to_owned()))?;
        let mut bs = Arc::try_unwrap(birth_arc)
            .map_err(|_| Error::InvalidState("session birth shared unexpectedly".to_owned()))?;
        let Ownership::Unacquired(seed) = &bs.ownership else {
            self.slots.birth.store(Some(Arc::new(bs)));
            return Ok(self);
        };
        let mut store = self.store.clone();
        let mut acquired = acquire_state(
            &mut store,
            &self.state_id,
            Some(seed),
            self.terminal_receipt_limit,
            self.store.deferred_start,
            None,
            None,
            None,
        )
        .await
        .map_err(|(e, _)| e)?;
        acquired.committed_records.shrink_to_fit();
        bs.committed_records = acquired.committed_records;
        bs.ownership = acquired.ownership;
        bs.state = acquired.state;
        if self.described.is_none() {
            self.stored = bs.state.session().cloned();
        }
        self.slots.birth.store(Some(Arc::new(bs)));
        Ok(self)
    }

    #[must_use]
    pub(crate) fn stored_as(mut self, record: Option<SessionRecord>) -> Self {
        assert!(
            record
                .as_ref()
                .is_none_or(|record| *record.session_id == *self.state_id),
            "a stored session record describes its own state"
        );
        if self.described.is_none() {
            self.stored = record;
        }
        self
    }

    pub async fn prepare_shared_described(
        store: SharedStore,
        state_id: String,
        terminal_receipt_limit: Option<usize>,
        record: Option<SessionRecord>,
    ) -> Result<Self> {
        if record.as_ref().is_some_and(spawned) {
            store.spawned(&state_id).await?;
        }
        if let Some(record) = &record {
            described_facts(&store, record).await?;
        }
        Self::prepare(
            store,
            state_id,
            terminal_receipt_limit,
            record.map_or(Seed::Existing, Seed::Described),
            Checkpoints::Stored,
        )
    }

    pub(crate) async fn prepare_new(store: SharedStore, record: SessionRecord) -> Result<Self> {
        if spawned(&record) {
            store.spawned(&record.session_id).await?;
        }
        let state_id = record.session_id.clone();
        let seed = if store.facts_only() {
            let mut probe = store.clone();
            let peeked = probe.peek(&record.session_id).await?;
            if reduce(peeked)?.session().is_some() {
                if crate::sim::mutated(crate::sim::Mutation::ExistingRefused) {
                    return Err(Error::SessionExists {
                        session_id: record.session_id,
                    });
                }
                Seed::Existing
            } else {
                described_facts(&store, &record).await?;
                Seed::Described(record)
            }
        } else {
            Seed::New(record)
        };
        Self::prepare(store, state_id, None, seed, Checkpoints::Stored)
    }

    fn prepare(
        store: SharedStore,
        state_id: String,
        terminal_receipt_limit: Option<usize>,
        seed: Seed,
        checkpoints: Checkpoints,
    ) -> Result<Self> {
        if state_id.trim().is_empty() {
            return Err(Error::InvalidState(
                "state identity must not be empty".to_owned(),
            ));
        }
        if let Some(record) = seed.record()
            && record.session_id != state_id
        {
            return Err(Error::InvalidState(
                "session record does not describe its state".into(),
            ));
        }
        let terminal_receipt_limit = terminal_receipt_limit
            .or(store.terminal_receipt_limit)
            .or_else(|| store.facts_only().then_some(32));
        let described = seed.record().cloned();
        let seeded = seed.seeded();
        if let Some(record) = described.as_ref().filter(|r| spawned(r)) {
            store.adopt(&state_id, &record.lineage.root_session_id);
        }
        let birth_state = DriverBirthState {
            state: DurableState::default(),
            checkpoints,
            ownership: Ownership::Unacquired(seed),
            committed_records: HashSet::new(),
            next_agent_generation: 0,
            active_agent_generation: None,
        };
        Ok(Self {
            state_id: Arc::from(state_id),
            store,
            terminal_receipt_limit,
            channels: Arc::new(nanocode_sync::OnceCell::new()),
            caller_id: OwnerId::new(),
            active_claims: AtomicUsize::new(0),
            seeded,
            described,
            stored: None,
            slots: Arc::new(SessionSlots {
                preload: SwapOption::empty(),
                adopted: SwapOption::empty(),
                birth: SwapOption::from_pointee(birth_state),
            }),
        })
    }

    pub(crate) fn preload_checkpoint(
        &self,
        key: String,
        checkpoint: crate::Checkpoint,
        loaded: Option<LoadedCheckpoint>,
        hydrated: Option<crate::Hydrated>,
    ) {
        let loaded = loaded.filter(|(payload, _)| payload.key() == key);
        self.slots.preload.store(Some(Arc::new(CheckpointPreload {
            key,
            checkpoint,
            hydrated,
            loaded,
        })));
    }

    pub fn take_checkpoint_preload(&self, key: &str) -> Option<serde_json::Value> {
        self.take_checkpoint_preload_with_records(key)
            .map(|(checkpoint, _)| checkpoint)
    }

    pub fn take_checkpoint_preload_with_records(
        &self,
        key: &str,
    ) -> Option<(serde_json::Value, Option<Arc<HashSet<String>>>)> {
        self.take_checkpoint_preload_hydrated(key)
            .and_then(|(checkpoint, records, _)| Some((checkpoint.into_value().ok()?, records)))
    }

    pub fn take_checkpoint_preload_hydrated(&self, key: &str) -> Option<HydratedPreload> {
        self.slots
            .preload
            .swap(None)
            .filter(|preloaded| preloaded.key == key)
            .map(|preloaded| {
                Arc::try_unwrap(preloaded).map_or_else(
                    |shared| {
                        (
                            shared.checkpoint.clone(),
                            shared
                                .loaded
                                .as_ref()
                                .map(|(_, records)| Arc::clone(records)),
                            shared.hydrated.clone(),
                        )
                    },
                    |preloaded| {
                        (
                            preloaded.checkpoint,
                            preloaded.loaded.map(|(_, records)| records),
                            preloaded.hydrated,
                        )
                    },
                )
            })
    }

    pub async fn describe(&self, record: SessionRecord) -> Result<SessionRecord> {
        let caller = self.direct();
        self.request(|result| Command::Describe {
            caller,
            record,
            result,
        })
        .await
    }

    pub async fn record(&self) -> Result<Option<SessionRecord>> {
        self.request(|result| Command::Record { result }).await
    }

    pub async fn open_sibling(&self, state_id: impl Into<String>) -> Result<Self> {
        Self::open_shared(
            self.store.clone(),
            state_id.into(),
            self.terminal_receipt_limit,
        )
        .await
    }

    pub async fn is_current_owner(&self) -> Result<bool> {
        self.request(|result| Command::CurrentOwner { result })
            .await
    }

    #[must_use]
    pub fn downgrade(&self) -> WeakDurableSession {
        WeakDurableSession {
            channels: Arc::downgrade(&self.channels),
            slots: Arc::downgrade(&self.slots),
            store: self.store.clone(),
            state_id: Arc::clone(&self.state_id),
            terminal_receipt_limit: self.terminal_receipt_limit,
            is_subagent: self.is_subagent(),
        }
    }

    #[must_use]
    pub fn shared_store(&self) -> SharedStore {
        self.store.clone()
    }

    #[must_use]
    pub fn facts_only(&self) -> bool {
        StateStore::facts_only(&self.store)
    }

    #[must_use]
    pub fn facts(&self) -> Option<Arc<dyn crate::FactLog>> {
        let logs = StateStore::facts(&self.store)?;
        let lineage = self
            .described
            .as_ref()
            .or(self.stored.as_ref())
            .map(|record| &record.lineage);
        let turns = crate::sim::mutated(crate::sim::Mutation::RestoredChildTakesTurns)
            || lineage.is_none_or(|lineage| {
                lineage.parent_session_id.is_none()
                    && lineage.origin == nanocode_agent_core::Origin::Root
            });
        nanocode_trace::event!(target: "nc_metrics", nanocode_trace::Level::INFO, {
            monotonic_counter.nc.durability.sessions_prepared = 1_u64,
            seed = self.seeded.label(),
            turns = turns,
            origin = origin_label(lineage)
        });
        Some(logs.scoped(&self.state_id, turns))
    }

    pub async fn pool(&self, mut payload: EncodedPayload) -> Result<()> {
        let mut records = Vec::new();
        payload.stage(&mut records);
        Ok(self.store.pool(&self.state_id, records).await?)
    }

    pub fn child_journal(&self) -> nanocode_agent_core::backend::ChildJournal {
        crate::child_journal::child_journal(self.store.clone(), &self.state_id)
    }

    pub fn seeded_child_journal(
        &self,
    ) -> (
        nanocode_agent_core::backend::ChildJournal,
        crate::JournalSeed,
    ) {
        crate::child_journal::seeded_child_journal(self.store.clone(), &self.state_id)
    }

    pub fn adopt_child_journal(&self, seed: &crate::JournalSeed) -> Result<()> {
        if !seed.adopt(&self.state_id, &self.store) {
            return Err(Error::InvalidState(
                "the journal seed does not belong to this session".to_owned(),
            ));
        }
        self.slots.adopted.store(Some(Arc::new(seed.claim())));
        Ok(())
    }

    fn adopted_seed(&self) -> Option<crate::child_journal::Seed> {
        self.slots.adopted.swap(None)?.take()
    }

    #[must_use]
    pub fn memory_budget(&self) -> nanocode_sync::Budget {
        self.store.memory_budget.clone()
    }

    #[must_use]
    pub fn state_id(&self) -> &str {
        &self.state_id
    }

    pub async fn state(&self) -> Result<DurableState> {
        self.request(|result| Command::State { result }).await
    }

    pub async fn operation(&self, operation_id: String) -> Result<Option<OperationState>> {
        self.request(|result| Command::Operation {
            operation_id,
            result,
        })
        .await
    }

    pub async fn resolve_many(&self, payloads: Vec<EncodedPayload>) -> Result<Vec<EncodedPayload>> {
        self.request(|result| Command::LoadPayloads {
            caller: None,
            payloads,
            result,
        })
        .await
    }

    pub async fn resolve(&self, payload: &EncodedPayload) -> Result<EncodedPayload> {
        let payload = payload.clone();
        self.request(|result| Command::LoadPayload {
            caller: None,
            payload,
            result,
        })
        .await
    }

    pub async fn latest_checkpoint(&self) -> Result<Option<EncodedPayload>> {
        self.request(|result| Command::LatestCheckpoint { result })
            .await
    }

    pub async fn acquire_agent(&self) -> Result<(DurableOwner, Option<EncodedPayload>)> {
        self.acquire_agent_inner(None, None, self.adopted_seed())
            .await
            .map(|(owner, checkpoint, _)| (owner, checkpoint))
    }

    pub async fn acquire_agent_with_initial(
        &self,
        initial: crate::InitialSettings,
    ) -> Result<(DurableOwner, Option<EncodedPayload>)> {
        self.acquire_agent_inner(Some(initial), None, self.adopted_seed())
            .await
            .map(|(owner, checkpoint, _)| (owner, checkpoint))
    }

    pub async fn acquire_agent_with_initial_checkpoint(
        &self,
        initial: Option<crate::InitialSettings>,
        checkpoint: EncodedPayload,
    ) -> Result<(DurableOwner, InitialAcquisition)> {
        self.initial_acquisition(initial, checkpoint, None).await
    }

    pub async fn acquire_agent_with_initial_checkpoint_and_journal(
        &self,
        initial: Option<crate::InitialSettings>,
        checkpoint: EncodedPayload,
        journal: &crate::JournalClaim,
    ) -> Result<(DurableOwner, InitialAcquisition)> {
        let journal = journal.take();
        if let Some(journal) = &journal
            && (journal.root_state_id != *self.state_id || !journal.store.same_store(&self.store))
        {
            return Err(Error::InvalidState(
                "the journal seed does not belong to this session".to_owned(),
            ));
        }
        self.initial_acquisition(initial, checkpoint, journal).await
    }

    async fn initial_acquisition(
        &self,
        initial: Option<crate::InitialSettings>,
        checkpoint: EncodedPayload,
        journal: Option<crate::child_journal::Seed>,
    ) -> Result<(DurableOwner, InitialAcquisition)> {
        let (owner, existing, committed) = self
            .acquire_agent_inner(initial, Some(checkpoint), journal)
            .await?;
        Ok((
            owner,
            if committed {
                InitialAcquisition::Committed
            } else {
                InitialAcquisition::Existing(existing)
            },
        ))
    }

    #[must_use]
    pub const fn described_record(&self) -> Option<&SessionRecord> {
        self.described.as_ref()
    }

    fn try_acquire_inline(&self) -> Option<Result<(DurableOwner, Option<EncodedPayload>, bool)>> {
        if self.channels.get().is_some() {
            return None;
        }
        let birth_arc = self.slots.birth.swap(None)?;
        let mut bs = match Arc::try_unwrap(birth_arc) {
            Ok(bs) => bs,
            Err(arc) => {
                self.slots.birth.store(Some(arc));
                return None;
            }
        };
        if !matches!(bs.ownership, Ownership::Owned(_) | Ownership::Deferred(_)) {
            self.slots.birth.store(Some(Arc::new(bs)));
            return None;
        }
        let Some(generation) = bs.next_agent_generation.checked_add(1) else {
            self.slots.birth.store(Some(Arc::new(bs)));
            return Some(Err(Error::InvalidState(
                "agent generation overflow".to_owned(),
            )));
        };
        let no_pending = bs.state.first_pending_operation().is_none();
        let checkpoint = bs.state.latest_checkpoint().cloned();
        bs.next_agent_generation = generation;
        bs.active_agent_generation = Some(generation);
        self.slots.birth.store(Some(Arc::new(bs)));
        let owner = DurableOwner {
            generation,
            channels: OwnerChannels::Deferred {
                channels_cell: Arc::clone(&self.channels),
                slots: Arc::clone(&self.slots),
                store: self.store.clone(),
                state_id: Arc::clone(&self.state_id),
                terminal_receipt_limit: self.terminal_receipt_limit,
                is_subagent: self.is_subagent(),
            },
            release: Arc::new(OwnerReleaseState::new()),
            no_pending,
        };
        Some(Ok((owner, checkpoint, false)))
    }

    async fn acquire_agent_inner(
        &self,
        initial: Option<crate::InitialSettings>,
        checkpoint: Option<EncodedPayload>,
        journal: Option<crate::child_journal::Seed>,
    ) -> Result<(DurableOwner, Option<EncodedPayload>, bool)> {
        if checkpoint.is_none()
            && journal.is_none()
            && let Some(result) = self.try_acquire_inline()
        {
            return result;
        }
        let preloaded = self
            .slots
            .preload
            .load()
            .as_ref()
            .and_then(|preload| preload.loaded.clone());
        let adopted = preloaded.as_ref().map(|(_, records)| Arc::clone(records));
        let acquired = self
            .request(|result| Command::AcquireAgent {
                initial,
                checkpoint,
                journal,
                preloaded,
                result,
            })
            .await?;
        if let Some(memo) = self.store.payload_memo.as_deref() {
            memo.release(
                acquired.checkpoint.iter().map(EncodedPayload::key).chain(
                    adopted
                        .iter()
                        .flat_map(|records| records.iter().map(String::as_str)),
                ),
            );
        }
        let ch = self.channels.get().expect("channels initialized by send");
        let owner = DurableOwner {
            generation: acquired.generation,
            channels: OwnerChannels::Ready {
                commands: ch.commands.clone(),
                releases: ch.releases.clone(),
            },
            release: Arc::new(OwnerReleaseState::new()),
            no_pending: false,
        };
        Ok((owner, acquired.checkpoint, acquired.initial_committed))
    }

    pub async fn admit<I: Serialize + ?Sized>(
        &self,
        operation_id: impl Into<String>,
        input: &I,
    ) -> Result<Admission> {
        self.admit_encoded(operation_id.into(), EncodedPayload::encode(input)?)
            .await
    }

    pub async fn admit_typed<I, C, O>(
        &self,
        operation_id: impl Into<String>,
        input: &I,
    ) -> Result<Admission<C, O>>
    where
        I: Serialize + ?Sized,
        C: DeserializeOwned,
        O: DeserializeOwned,
    {
        self.admit_encoded(operation_id.into(), EncodedPayload::encode(input)?)
            .await?
            .decode()
    }

    pub async fn admit_automatic<I: Serialize + ?Sized>(
        &self,
        candidate_operation_id: impl Into<String>,
        input: &I,
    ) -> Result<AutomaticAdmission> {
        let (operation_id, admission) = self
            .admit_automatic_encoded(
                candidate_operation_id.into(),
                EncodedPayload::encode(input)?,
            )
            .await?;
        Ok(AutomaticAdmission {
            operation_id,
            admission,
        })
    }

    pub async fn admit_automatic_typed<I, C, O>(
        &self,
        candidate_operation_id: impl Into<String>,
        input: &I,
    ) -> Result<AutomaticAdmission<C, O>>
    where
        I: Serialize + ?Sized,
        C: DeserializeOwned,
        O: DeserializeOwned,
    {
        let (operation_id, admission) = self
            .admit_automatic_encoded(
                candidate_operation_id.into(),
                EncodedPayload::encode(input)?,
            )
            .await?;
        Ok(AutomaticAdmission {
            operation_id,
            admission: admission.decode()?,
        })
    }

    async fn request_admit<T>(
        &self,
        is_claimed: impl FnOnce(&T) -> bool,
        build: impl FnOnce(
            Caller,
            oneshot::Receiver<()>,
            mpsc::Sender<CommandRequest>,
            oneshot::Sender<Result<T>>,
        ) -> Command,
    ) -> Result<T> {
        let ch = match self.channels.get() {
            Some(ch) => ch,
            None => self.ensure_channels().await?,
        };
        let (result, receiver) = oneshot::channel();
        let (acknowledge, acknowledged) = oneshot::channel();
        self.send(build(
            self.direct(),
            acknowledged,
            ch.commands.clone(),
            result,
        ))
        .await?;
        let admission = receive(receiver).await?;
        if is_claimed(&admission) {
            self.active_claims.fetch_add(1, Ordering::AcqRel);
        }
        let _ = acknowledge.send(());
        Ok(admission)
    }

    async fn admit_encoded(
        &self,
        operation_id: String,
        input: EncodedPayload,
    ) -> Result<Admission> {
        self.request_admit(
            Admission::is_claimed,
            |caller, acknowledged, release_commands, result| Command::Admit {
                caller,
                operation_id,
                input,
                acknowledged,
                release_commands,
                result,
            },
        )
        .await
    }

    async fn admit_automatic_encoded(
        &self,
        candidate_operation_id: String,
        input: EncodedPayload,
    ) -> Result<(String, Admission)> {
        self.request_admit(
            |(_, admission): &(String, Admission)| admission.is_claimed(),
            |caller, acknowledged, release_commands, result| Command::AdmitAutomatic {
                caller,
                candidate_operation_id,
                input,
                acknowledged,
                release_commands,
                result,
            },
        )
        .await
    }

    pub async fn release(&self, operation_id: impl Into<String>) -> Result<()> {
        let outcome = self
            .request_unit(UnitOp::Release {
                operation_id: operation_id.into(),
            })
            .await;
        if outcome.is_ok() {
            self.release_one_claim();
        }
        outcome
    }

    pub async fn begin_attempt(&self, operation_id: impl Into<String>) -> Result<()> {
        self.request_unit(UnitOp::BeginAttempt {
            operation_id: operation_id.into(),
        })
        .await
    }

    pub async fn begin_step<I: Serialize + ?Sized>(
        &self,
        operation_id: impl Into<String>,
        step_id: impl Into<String>,
        kind: impl Into<String>,
        input: &I,
    ) -> Result<BeginStep> {
        let caller = self.direct();
        let (operation_id, step_id, kind, input) = (
            operation_id.into(),
            step_id.into(),
            kind.into(),
            EncodedPayload::encode(input)?,
        );
        self.request(|result| Command::BeginStep {
            caller,
            operation_id,
            step_id,
            kind,
            input,
            result,
        })
        .await
    }

    pub async fn begin_step_typed<I, O>(
        &self,
        operation_id: impl Into<String>,
        step_id: impl Into<String>,
        kind: impl Into<String>,
        input: &I,
    ) -> Result<BeginStep<O>>
    where
        I: Serialize + ?Sized,
        O: DeserializeOwned,
    {
        self.begin_step(operation_id, step_id, kind, input)
            .await?
            .decode()
    }

    pub async fn complete_step<T: Serialize + ?Sized>(
        &self,
        operation_id: impl Into<String>,
        step_id: impl Into<String>,
        output: &T,
    ) -> Result<()> {
        self.request_unit(UnitOp::CompleteStep {
            operation_id: operation_id.into(),
            step_id: step_id.into(),
            output: EncodedPayload::encode(output)?,
            deferred: false,
        })
        .await
    }

    pub async fn complete<C: Serialize + ?Sized, O: Serialize + ?Sized>(
        &self,
        operation_id: impl Into<String>,
        checkpoint: &C,
        output: &O,
    ) -> Result<()> {
        self.finish_claim(UnitOp::Complete {
            operation_id: operation_id.into(),
            checkpoint: EncodedPayload::encode(checkpoint)?,
            output: EncodedPayload::encode(output)?,
        })
        .await
    }

    pub async fn fail<C: Serialize + ?Sized>(
        &self,
        operation_id: impl Into<String>,
        checkpoint: &C,
        error: impl Into<String>,
    ) -> Result<()> {
        self.finish_claim(UnitOp::Fail {
            operation_id: operation_id.into(),
            checkpoint: EncodedPayload::encode(checkpoint)?,
            error: error.into(),
        })
        .await
    }

    pub async fn fail_attempt(
        &self,
        operation_id: impl Into<String>,
        _error: impl Into<String>,
    ) -> Result<()> {
        self.finish_claim(UnitOp::FailAttempt {
            operation_id: operation_id.into(),
        })
        .await
    }

    pub async fn stage(&self, write: SessionWrite) -> Result<()> {
        self.request(|result| Command::Stage { write, result })
            .await
    }

    pub async fn append(&self, write: SessionWrite) -> Result<SessionReceipt> {
        self.request(|result| Command::Append { write, result })
            .await
    }

    pub async fn commit_checkpoint(
        &self,
        checkpoint: EncodedPayload,
        write: SessionWrite,
    ) -> Result<SessionReceipt> {
        let caller = self.direct();
        self.request(|result| Command::CommitCheckpoint {
            caller,
            checkpoint,
            write,
            result,
        })
        .await
    }

    pub async fn cancel(&self, operation_id: impl Into<String>) -> Result<()> {
        self.finish_claim(UnitOp::Cancel {
            operation_id: operation_id.into(),
            checkpoint: None,
        })
        .await
    }

    async fn ensure_channels(&self) -> Result<&DriverChannels> {
        let is_subagent = self.is_subagent();
        self.channels
            .get_or_try_init(|| async {
                spawn_born(
                    &self.slots.birth,
                    &self.store,
                    &self.state_id,
                    self.terminal_receipt_limit,
                    is_subagent,
                )
            })
            .await
    }

    async fn send(&self, command: Command) -> Result<()> {
        let ch = match self.channels.get() {
            Some(ch) => ch,
            None => self.ensure_channels().await?,
        };
        ch.commands
            .send(command.into())
            .await
            .map_err(|_| Error::DriverStopped)
    }

    fn release_one_claim(&self) {
        let _ = self
            .active_claims
            .try_update(Ordering::AcqRel, Ordering::Acquire, |claims| {
                claims.checked_sub(1)
            });
    }
}

pub struct DurableOwner {
    generation: u64,
    channels: OwnerChannels,
    release: Arc<OwnerReleaseState>,
    no_pending: bool,
}

enum OwnerChannels {
    Ready {
        commands: mpsc::Sender<CommandRequest>,
        releases: mpsc::UnboundedSender<ReleaseSignal>,
    },
    Deferred {
        channels_cell: Arc<nanocode_sync::OnceCell<DriverChannels>>,
        slots: Arc<SessionSlots>,
        store: SharedStore,
        state_id: Arc<str>,
        terminal_receipt_limit: Option<usize>,
        is_subagent: bool,
    },
}

impl OwnerChannels {
    fn commands(&self) -> Option<&mpsc::Sender<CommandRequest>> {
        match self {
            Self::Ready { commands, .. } => Some(commands),
            Self::Deferred { channels_cell, .. } => channels_cell.get().map(|ch| &ch.commands),
        }
    }

    fn releases(&self) -> Option<&mpsc::UnboundedSender<ReleaseSignal>> {
        match self {
            Self::Ready { releases, .. } => Some(releases),
            Self::Deferred { channels_cell, .. } => channels_cell.get().map(|ch| &ch.releases),
        }
    }
}

impl DurableOwner {
    fn caller(&self) -> Result<Caller> {
        if self.release.state.load(Ordering::Acquire) != OWNER_ACTIVE {
            Err(Error::ModelOwnerFenced)
        } else {
            Ok(Caller::Agent(self.generation))
        }
    }

    async fn ensure_spawned(&self) -> Result<&DriverChannels> {
        let OwnerChannels::Deferred {
            channels_cell,
            slots,
            store,
            state_id,
            terminal_receipt_limit,
            is_subagent,
        } = &self.channels
        else {
            return Err(Error::InvalidState("already spawned".to_owned()));
        };
        channels_cell
            .get_or_try_init(|| async {
                spawn_born(
                    &slots.birth,
                    store,
                    state_id,
                    *terminal_receipt_limit,
                    *is_subagent,
                )
            })
            .await
    }

    async fn send(&self, command: Command) -> Result<()> {
        let commands = match &self.channels {
            OwnerChannels::Ready { commands, .. } => commands,
            OwnerChannels::Deferred { .. } => &self.ensure_spawned().await?.commands,
        };
        commands
            .send(command.into())
            .await
            .map_err(|_| Error::DriverStopped)
    }

    async fn request<T>(
        &self,
        build: impl FnOnce(Caller, oneshot::Sender<Result<T>>) -> Command,
    ) -> Result<T> {
        let caller = self.caller()?;
        let (result, receiver) = oneshot::channel();
        self.send(build(caller, result)).await?;
        receive(receiver).await
    }

    async fn request_unit(&self, op: UnitOp) -> Result<()> {
        self.request(|caller, result| Command::Unit { caller, op, result })
            .await
    }

    async fn request_admit<T>(
        &self,
        build: impl FnOnce(
            Caller,
            oneshot::Receiver<()>,
            mpsc::Sender<CommandRequest>,
            oneshot::Sender<Result<T>>,
        ) -> Command,
    ) -> Result<T> {
        if let OwnerChannels::Deferred { .. } = &self.channels {
            self.ensure_spawned().await?;
        }
        let caller = self.caller()?;
        let release_commands = self
            .channels
            .commands()
            .cloned()
            .ok_or(Error::DriverStopped)?;
        let (result, receiver) = oneshot::channel();
        let (acknowledge, acknowledged) = oneshot::channel();
        self.send(build(caller, acknowledged, release_commands, result))
            .await?;
        let outcome = receive(receiver).await?;
        let _ = acknowledge.send(());
        Ok(outcome)
    }

    pub async fn load_payloads(
        &self,
        payloads: Vec<EncodedPayload>,
    ) -> Result<Vec<EncodedPayload>> {
        self.request(|caller, result| Command::LoadPayloads {
            caller: Some(caller),
            payloads,
            result,
        })
        .await
    }

    pub async fn load_payload(&self, payload: EncodedPayload) -> Result<EncodedPayload> {
        self.request(|caller, result| Command::LoadPayload {
            caller: Some(caller),
            payload,
            result,
        })
        .await
    }

    pub async fn continuation(&self, operation_id: String) -> Result<Option<EncodedPayload>> {
        self.read_continuation(operation_id, false).await
    }

    pub async fn peek_continuation(&self, operation_id: String) -> Result<Option<EncodedPayload>> {
        self.read_continuation(operation_id, true).await
    }

    async fn read_continuation(
        &self,
        operation_id: String,
        peek: bool,
    ) -> Result<Option<EncodedPayload>> {
        self.request(|caller, result| Command::Continuation {
            caller,
            operation_id,
            peek,
            result,
        })
        .await
    }

    pub async fn advance(&self, operation_id: String, continuation: EncodedPayload) -> Result<()> {
        self.request_unit(UnitOp::Advance {
            operation_id,
            continuation,
            deferred: false,
        })
        .await
    }

    pub async fn advance_deferred(
        &self,
        operation_id: String,
        continuation: EncodedPayload,
    ) -> Result<()> {
        self.request_unit(UnitOp::Advance {
            operation_id,
            continuation,
            deferred: true,
        })
        .await
    }

    pub async fn abandon_stale_kinds(&self, kinds: &[&str]) -> Result<()> {
        if kinds.is_empty() || self.no_pending {
            return Ok(());
        }
        self.request_unit(UnitOp::Abandonable {
            kinds: kinds.iter().map(|kind| (*kind).to_owned()).collect(),
        })
        .await
    }

    pub async fn recover_failure(&self, operation_id: String) -> Result<Option<OperationStatus>> {
        self.request(|caller, result| Command::RecoverFailure {
            caller,
            operation_id,
            result,
        })
        .await
    }

    pub async fn admit_typed<I, C, O>(
        &self,
        operation_id: String,
        input: &I,
    ) -> Result<Admission<C, O>>
    where
        I: Serialize + ?Sized,
        C: DeserializeOwned,
        O: DeserializeOwned,
    {
        let input = EncodedPayload::encode(input)?;
        self.request_admit(
            |caller, acknowledged, release_commands, result| Command::Admit {
                caller,
                operation_id,
                input,
                acknowledged,
                release_commands,
                result,
            },
        )
        .await?
        .decode()
    }

    pub async fn admit_automatic_typed<I, C, O>(
        &self,
        candidate_operation_id: String,
        input: &I,
    ) -> Result<AutomaticAdmission<C, O>>
    where
        I: Serialize + ?Sized,
        C: DeserializeOwned,
        O: DeserializeOwned,
    {
        let input = EncodedPayload::encode(input)?;
        let (operation_id, admission) = self
            .request_admit(|caller, acknowledged, release_commands, result| {
                Command::AdmitAutomatic {
                    caller,
                    candidate_operation_id,
                    input,
                    acknowledged,
                    release_commands,
                    result,
                }
            })
            .await?;
        Ok(AutomaticAdmission {
            operation_id,
            admission: admission.decode()?,
        })
    }

    pub async fn release_claim(&self, operation_id: String) -> Result<()> {
        self.request_unit(UnitOp::Release { operation_id }).await
    }

    pub async fn begin_attempt(&self, operation_id: String) -> Result<()> {
        self.request_unit(UnitOp::BeginAttempt { operation_id })
            .await
    }

    async fn send_accept_steer(
        &self,
        operation_id: String,
        model_call_index: u32,
        at_least: bool,
        input: EncodedPayload,
        message_id: Option<String>,
        identity: Option<EncodedPayload>,
    ) -> Result<Option<(u32, u32)>> {
        self.request(|caller, result| Command::AcceptSteer {
            message_id,
            caller,
            operation_id,
            model_call_index,
            at_least,
            input,
            identity,
            result,
        })
        .await
    }

    pub async fn accept_steer<I: Serialize + ?Sized>(
        &self,
        operation_id: String,
        accepted_after_model_call_index: u32,
        input: &I,
        message_id: Option<String>,
    ) -> Result<Option<u32>> {
        Ok(self
            .send_accept_steer(
                operation_id,
                accepted_after_model_call_index,
                false,
                EncodedPayload::encode(input)?,
                message_id,
                None,
            )
            .await?
            .map(|(index, _)| index))
    }

    pub async fn accept_identified_steer<K: Serialize + ?Sized, I: Serialize + ?Sized>(
        &self,
        operation_id: String,
        message_id: String,
        accepted_after_model_call_index: u32,
        identity: &K,
        input: &I,
    ) -> Result<Option<u32>> {
        Ok(self
            .send_accept_steer(
                operation_id,
                accepted_after_model_call_index,
                false,
                EncodedPayload::encode(input)?,
                Some(message_id),
                Some(EncodedPayload::encode(identity)?),
            )
            .await?
            .map(|(index, _)| index))
    }

    pub async fn accept_steer_at<I: Serialize + ?Sized>(
        &self,
        operation_id: String,
        minimum_after_model_call_index: u32,
        input: &I,
        message_id: Option<String>,
    ) -> Result<Option<(u32, u32)>> {
        self.send_accept_steer(
            operation_id,
            minimum_after_model_call_index,
            true,
            EncodedPayload::encode(input)?,
            message_id,
            None,
        )
        .await
    }

    pub async fn accept_identified_steer_at<K: Serialize + ?Sized, I: Serialize + ?Sized>(
        &self,
        operation_id: String,
        message_id: String,
        minimum_after_model_call_index: u32,
        identity: &K,
        input: &I,
    ) -> Result<Option<(u32, u32)>> {
        self.send_accept_steer(
            operation_id,
            minimum_after_model_call_index,
            true,
            EncodedPayload::encode(input)?,
            Some(message_id),
            Some(EncodedPayload::encode(identity)?),
        )
        .await
    }

    pub async fn carry_steers<K: Serialize, I: Serialize>(
        &self,
        operation_id: String,
        steers: &[(String, K, I)],
    ) -> Result<Vec<Option<(u32, u32)>>> {
        let steers = steers
            .iter()
            .map(|(message_id, identity, input)| {
                Ok((
                    message_id.clone(),
                    EncodedPayload::encode(input)?,
                    EncodedPayload::encode(identity)?,
                ))
            })
            .collect::<Result<Vec<_>>>()?;
        self.request(|caller, result| Command::CarrySteers {
            caller,
            operation_id,
            steers,
            result,
        })
        .await
    }

    pub async fn identified_steer_accepted<I: Serialize + ?Sized>(
        &self,
        message_id: String,
        input: &I,
    ) -> Result<bool> {
        let input = EncodedPayload::encode(input)?;
        self.request(|caller, result| Command::IdentifiedSteerAccepted {
            caller,
            message_id,
            input,
            result,
        })
        .await
    }

    pub async fn unfinished_operation(&self, operation_id: String) -> Result<bool> {
        Ok(self.operation_terminal(operation_id).await? == Some(false))
    }

    pub async fn finished_operation(&self, operation_id: String) -> Result<bool> {
        Ok(self.operation_terminal(operation_id).await? == Some(true))
    }

    async fn operation_terminal(&self, operation_id: String) -> Result<Option<bool>> {
        self.request(|caller, result| Command::OperationTerminal {
            caller,
            operation_id,
            result,
        })
        .await
    }

    pub async fn steer_receipt<I: Serialize + ?Sized>(
        &self,
        message_id: String,
        input: &I,
    ) -> Result<SteerReceiptStatus> {
        let input = EncodedPayload::encode(input)?;
        self.request(|caller, result| Command::SteerReceipt {
            caller,
            message_id,
            input,
            result,
        })
        .await
    }

    pub async fn retained_steers(&self, operation_id: String) -> Result<Vec<StoredSteer>> {
        self.request(|caller, result| Command::RetainedSteers {
            caller,
            operation_id,
            result,
        })
        .await
    }

    pub async fn model_calls_started(&self, operation_id: String) -> Result<u32> {
        self.request(|caller, result| Command::ModelCallsStarted {
            caller,
            operation_id,
            result,
        })
        .await
    }

    pub async fn withdraw_steer(&self, operation_id: String, steer_index: u32) -> Result<()> {
        self.request_unit(UnitOp::WithdrawSteer {
            operation_id,
            steer_index,
        })
        .await
    }

    pub async fn bind_steer(
        &self,
        operation_id: String,
        steer_index: u32,
        model_call_index: u32,
    ) -> Result<()> {
        self.bind_steers(operation_id, steer_index..=steer_index, model_call_index)
            .await
    }

    pub async fn bind_steers(
        &self,
        operation_id: String,
        steers: RangeInclusive<u32>,
        model_call_index: u32,
    ) -> Result<()> {
        self.request_unit(UnitOp::BindSteer {
            operation_id,
            steers,
            model_call_index,
        })
        .await
    }

    pub async fn begin_step<I: Serialize + ?Sized>(
        &self,
        operation_id: String,
        step_id: String,
        kind: String,
        input: &I,
    ) -> Result<BeginStep> {
        let input = EncodedPayload::encode(input)?;
        self.request(|caller, result| Command::BeginStep {
            caller,
            operation_id,
            step_id,
            kind,
            input,
            result,
        })
        .await
    }

    pub async fn complete_step<T: Serialize + ?Sized>(
        &self,
        operation_id: String,
        step_id: String,
        output: &T,
    ) -> Result<()> {
        self.request_unit(UnitOp::CompleteStep {
            operation_id,
            step_id,
            output: EncodedPayload::encode(output)?,
            deferred: false,
        })
        .await
    }

    pub async fn complete_step_deferred<T: Serialize + ?Sized>(
        &self,
        operation_id: String,
        step_id: String,
        output: &T,
    ) -> Result<()> {
        self.request_unit(UnitOp::CompleteStep {
            operation_id,
            step_id,
            output: EncodedPayload::encode(output)?,
            deferred: true,
        })
        .await
    }

    pub async fn complete_step_deferred_encoded(
        &self,
        operation_id: String,
        step_id: String,
        output: EncodedPayload,
    ) -> Result<()> {
        self.request_unit(UnitOp::CompleteStep {
            operation_id,
            step_id,
            output,
            deferred: true,
        })
        .await
    }

    pub async fn complete_step_at(
        &self,
        operation_id: String,
        step_id: String,
        output: EncodedPayload,
        timing: ResultTiming,
    ) -> Result<()> {
        self.request_unit(UnitOp::CompleteStep {
            operation_id,
            step_id,
            output,
            deferred: timing == ResultTiming::NextCommit,
        })
        .await
    }

    pub async fn admit_step(
        &self,
        operation_id: String,
        mut writes: Vec<OwnerWrite>,
        step_id: String,
        kind: String,
        input: EncodedPayload,
        recovery: StepRecovery,
    ) -> Result<BeginStep> {
        writes.push(OwnerWrite::BeginStep {
            step_id,
            kind,
            input,
        });
        let outcomes = self
            .send_writes(operation_id, writes, recovery == StepRecovery::Rerun)
            .await?;
        match outcomes.into_iter().last() {
            Some(WriteOutcome::Began(step)) => Ok(step),
            _ => Err(Error::InvalidState(
                "a step admission reported no begun step".to_owned(),
            )),
        }
    }

    pub async fn commit_writes(
        &self,
        operation_id: String,
        writes: Vec<OwnerWrite>,
    ) -> Result<Vec<WriteOutcome>> {
        self.send_writes(operation_id, writes, false).await
    }

    pub async fn commit_writes_deferred(
        &self,
        operation_id: String,
        writes: Vec<OwnerWrite>,
    ) -> Result<Vec<WriteOutcome>> {
        self.send_writes(operation_id, writes, true).await
    }

    async fn send_writes(
        &self,
        operation_id: String,
        writes: Vec<OwnerWrite>,
        deferred: bool,
    ) -> Result<Vec<WriteOutcome>> {
        self.request(|caller, result| Command::CommitWrites {
            caller,
            operation_id,
            writes,
            deferred,
            result,
        })
        .await
    }

    pub async fn complete<O: Serialize + ?Sized>(
        &self,
        operation_id: String,
        checkpoint: EncodedPayload,
        output: &O,
    ) -> Result<()> {
        self.request_unit(UnitOp::Complete {
            operation_id,
            checkpoint,
            output: EncodedPayload::encode(output)?,
        })
        .await
    }

    pub async fn fail(
        &self,
        operation_id: String,
        checkpoint: EncodedPayload,
        error: String,
    ) -> Result<()> {
        self.request_unit(UnitOp::Fail {
            operation_id,
            checkpoint,
            error,
        })
        .await
    }

    pub async fn fail_attempt(&self, operation_id: String, _error: String) -> Result<()> {
        self.request_unit(UnitOp::FailAttempt { operation_id })
            .await
    }

    pub async fn cancel(
        &self,
        operation_id: String,
        checkpoint: Option<EncodedPayload>,
    ) -> Result<()> {
        self.request_unit(UnitOp::Cancel {
            operation_id,
            checkpoint,
        })
        .await
    }

    pub async fn discard_unused(&self) -> Result<()> {
        self.request_unit(UnitOp::DiscardUnused).await
    }

    pub async fn commit_checkpoint(&self, checkpoint: EncodedPayload) -> Result<()> {
        self.request(|caller, result| Command::CommitCheckpoint {
            caller,
            checkpoint,
            write: SessionWrite::default(),
            result,
        })
        .await?;
        Ok(())
    }

    pub async fn shutdown(&self) -> Result<()> {
        match self.release.state.compare_exchange(
            OWNER_ACTIVE,
            OWNER_RELEASING,
            Ordering::AcqRel,
            Ordering::Acquire,
        ) {
            Ok(OWNER_ACTIVE) => {
                let releases = self.channels.releases();
                let sent = releases.is_some_and(|r| {
                    r.send(ReleaseSignal::Agent(AgentRelease {
                        generation: self.generation,
                        state: Arc::clone(&self.release),
                    }))
                    .is_ok()
                });
                if !sent {
                    self.release.finish();
                    return if releases.is_some() {
                        Err(Error::DriverStopped)
                    } else {
                        Ok(())
                    };
                }
            }
            Err(OWNER_RELEASED) => return Ok(()),
            Err(OWNER_RELEASING) => {}
            Ok(_) | Err(_) => {
                return Err(Error::InvalidState(
                    "durable owner entered an invalid release state".to_owned(),
                ));
            }
        }
        let mut completed = self.release.completed.subscribe();
        if *completed.borrow() {
            return Ok(());
        }
        match self.channels.commands() {
            Some(commands) => nanocode_sync::select! {
                changed = completed.changed() => changed.map_err(|_| Error::DriverStopped),
                () = commands.closed() => {
                    self.release.finish();
                    Err(Error::DriverStopped)
                }
            },
            None => {
                self.release.finish();
                Ok(())
            }
        }
    }
}

impl Drop for DurableOwner {
    fn drop(&mut self) {
        if self
            .release
            .state
            .compare_exchange(
                OWNER_ACTIVE,
                OWNER_RELEASING,
                Ordering::AcqRel,
                Ordering::Acquire,
            )
            .is_ok()
            && let Some(releases) = self.channels.releases()
        {
            let _ = releases.send(ReleaseSignal::Agent(AgentRelease {
                generation: self.generation,
                state: Arc::clone(&self.release),
            }));
        }
    }
}

async fn send_request<T>(
    commands: &mpsc::Sender<CommandRequest>,
    build: impl FnOnce(oneshot::Sender<Result<T>>) -> Command,
) -> Result<T> {
    let (result, receiver) = oneshot::channel();
    commands
        .send(build(result).into())
        .await
        .map_err(|_| Error::DriverStopped)?;
    receive(receiver).await
}

async fn receive<T>(receiver: oneshot::Receiver<Result<T>>) -> Result<T> {
    receiver.await.map_err(|_| Error::DriverStopped)?
}

fn spawn_claim_ack(
    commands: mpsc::Sender<CommandRequest>,
    acknowledged: oneshot::Receiver<()>,
    caller: Caller,
    operation_id: String,
) {
    let release = async move {
        if acknowledged.await.is_err() {
            let (result, _receiver) = oneshot::channel();
            drop(
                commands
                    .send(
                        Command::Unit {
                            caller,
                            op: UnitOp::Release { operation_id },
                            result,
                        }
                        .into(),
                    )
                    .await,
            );
        }
    };
    #[cfg(not(target_family = "wasm"))]
    if let Ok(runtime) = nanocode_platform::Handle::try_current() {
        runtime.spawn(release);
    }
    #[cfg(target_family = "wasm")]
    nanocode_platform::spawn_local(release);
}

#[cfg(not(target_family = "wasm"))]
fn spawn_driver(mut driver: Driver) -> Result<()> {
    let runtime =
        nanocode_platform::Handle::try_current().map_err(|_| Error::RuntimeUnavailable)?;
    runtime.spawn(async move { driver.run().await });
    Ok(())
}

#[cfg(target_family = "wasm")]
fn spawn_driver(mut driver: Driver) -> Result<()> {
    nanocode_platform::spawn_local(async move { driver.run().await });
    Ok(())
}

async fn described_facts(store: &SharedStore, record: &SessionRecord) -> Result<()> {
    if store.facts_only()
        && let Some(facts) = store.facts()
    {
        facts
            .described(record.session_id.clone(), described(record, None)?)
            .await?;
    }
    Ok(())
}

fn spawned(record: &SessionRecord) -> bool {
    record.lineage.origin == nanocode_agent_core::Origin::Subagent
}

#[derive(Default)]
struct CommittedKeys {
    current: KeyGeneration,
    previous: KeyGeneration,
    renewed: std::cell::RefCell<Vec<String>>,
    persists: u32,
}

#[derive(Default)]
struct KeyGeneration {
    hashes: Vec<(String, HashSet<u128>)>,
    others: HashSet<String>,
}

const HEX_DIGITS: [u8; 256] = {
    let mut digits = [u8::MAX; 256];
    let mut at = 0;
    while at < 16 {
        digits[b"0123456789abcdef"[at] as usize] = at as u8;
        at += 1;
    }
    digits
};

fn hex_word(digits: &[u8], invalid: &mut u8) -> u64 {
    digits.iter().fold(0, |word, &byte| {
        let digit = HEX_DIGITS[usize::from(byte)];
        *invalid |= digit;
        word << 4 | u64::from(digit)
    })
}

impl KeyGeneration {
    fn hash(key: &str) -> Option<(&str, u128)> {
        let split = key.len().checked_sub(65)?;
        let bytes = key.as_bytes();
        if bytes[split] != b':' {
            return None;
        }
        let (kept, rest) = bytes[split + 1..].split_at(32);
        let (high, low) = kept.split_at(16);
        let mut invalid = 0;
        let hash = u128::from(hex_word(high, &mut invalid)) << 64
            | u128::from(hex_word(low, &mut invalid));
        hex_word(rest, &mut invalid);
        (invalid < 16).then(|| (&key[..split], hash))
    }

    fn insert(&mut self, key: &str) {
        let Some((prefix, hash)) = Self::hash(key) else {
            self.others.insert(key.to_owned());
            return;
        };
        match self.hashes.iter_mut().find(|(kept, _)| kept == prefix) {
            Some((_, hashes)) => {
                hashes.insert(hash);
            }
            None => self.hashes.push((prefix.to_owned(), HashSet::from([hash]))),
        }
    }

    fn contains(&self, key: &str, hashed: Option<(&str, u128)>) -> bool {
        match hashed {
            Some((prefix, hash)) => self
                .hashes
                .iter()
                .any(|(kept, hashes)| kept == prefix && hashes.contains(&hash)),
            None => self.others.contains(key),
        }
    }
}

impl CommittedKeys {
    fn insert(&mut self, key: &str) {
        self.current.insert(key);
    }

    fn contains(&self, key: &str) -> bool {
        let hashed = KeyGeneration::hash(key);
        if self.current.contains(key, hashed) {
            return true;
        }
        let found = self.previous.contains(key, hashed);
        if found {
            self.renewed.borrow_mut().push(key.to_owned());
        }
        found
    }

    fn renew(&mut self) {
        for key in std::mem::take(self.renewed.get_mut()) {
            self.current.insert(&key);
        }
    }

    fn persisted(&mut self) {
        self.persists += 1;
        if self.persists >= ROTATE_PERSISTS {
            self.previous = std::mem::take(&mut self.current);
            self.persists = 0;
        }
    }
}
