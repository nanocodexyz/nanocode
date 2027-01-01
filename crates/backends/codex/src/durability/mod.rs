use std::{
    collections::HashSet,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
};

use nanocode_agent_core::{
    Agent, AgentEvents, BackendRequest, ExecutionPolicyDisposition, NanocodeError,
    Result as AgentResult, SteerReceiptStatus, backend::BackendFuture,
};
use nanocode_durability::{
    Admission, BeginStep, Branches, CheckpointFormat, DurableAgentExt, DurableBackendRegistration,
    DurableOwner, DurableSession, EncodedPayload, Error, FactLog, InitialAcquisition,
    InitialSettings, JournalClaim, JournalSeed, MemoryStore, OperationStatus, OwnerWrite,
    SessionRecord, SharedStore, StepRecovery, agent_error, agent_store_error,
    facts::{Base, Fact},
};
use nanocode_platform::MaybeSend;
use nanocode_sync::{OnceCell, Slot, Swap, SwapOption};
use serde_json::{Value, value::RawValue};

use crate::{
    CodexBuilder, OpenAi,
    client::{
        __private::ResponsesServiceFactory,
        ResponseError,
        responses::{ResponseHistory, ResponseItem},
        tower::{ResponsesAttempt, ResponsesServiceResponse, Service},
    },
    execution::{
        ExecutionAdmission, ExecutionContinuation, ExecutionFuture, ExecutionOutput,
        ExecutionPolicy, ExecutionSteer, ExecutionStepAdmission, IdentifiedExecutionSteer,
        InitialSettings as ExecInitialSettings,
    },
    session::{SessionId, SessionSnapshot},
    sim::{Mutation, mutated},
};

mod context;
mod extract;
mod facts;
mod facts_only;
mod fold;
mod format;

pub use context::DurableSessionExt;
pub use extract::CodexExtract;
pub use facts::CodexFacts;
pub(crate) use facts_only::{FactsOpened, InitialFacts, open_child};
pub(crate) use fold::SteerReceipt;
#[doc(hidden)]
pub use fold::check_rendered_and_notify_fold;
pub use fold::{CodexDecision, CodexFold, Settings};
pub use format::CodexCheckpointFormat;

const MAINTENANCE_KINDS: &[&str] = &["standalone_compaction"];

type Fut<'a, T> = ExecutionFuture<'a, AgentResult<T>>;

fn with_default_session_id<F>(mut builder: CodexBuilder<F>, state_id: &str) -> CodexBuilder<F> {
    if builder.explicit_session_id().is_none()
        && let Ok(session_id) = state_id.parse::<SessionId>()
    {
        builder = builder.session_id(session_id);
    }
    builder
}

async fn open_scratch(state_id: String) -> AgentResult<DurableSession> {
    DurableSession::open_scratch(MemoryStore::owned().map_err(agent_error)?, state_id, None)
        .await
        .map_err(agent_error)
}

async fn open_facts_log(
    state: &DurableSession,
    state_id: &str,
    snapshot: Option<&SessionSnapshot>,
    payload: Option<(&DurableOwner, &EncodedPayload)>,
) -> AgentResult<Option<CodexFacts>> {
    let Some(log) = state.facts() else {
        return Ok(None);
    };
    let logged = log.logs_facts().await.map_err(agent_store_error)?;
    let facts = CodexFacts::open(log)?.keeping_only_facts(state.facts_only());
    if !logged && facts.seq().await? == 0 {
        let imported = match (snapshot, payload) {
            (Some(s), _) => Some(s.clone()),
            (None, Some((owner, p))) => Some(
                context::load_resumed(owner.into(), p.decode().map_err(agent_error)?)
                    .await
                    .map_err(agent_error)?
                    .0,
            ),
            (None, None) => None,
        };
        if let Some(s) = imported {
            let checkpoint = serde_json::value::to_raw_value(&s)
                .map_err(|e| NanocodeError::InvalidCheckpoint(e.to_string()))?;
            facts
                .commit(Fact::Base(Base {
                    state: state_id.to_owned(),
                    revision: 0,
                    checkpoint,
                }))
                .await?;
        }
    }
    Ok(Some(facts))
}

async fn acquire_owner(
    state: &DurableSession,
    settings: Option<InitialSettings>,
    initial: Option<EncodedPayload>,
    journal: Option<&JournalClaim>,
    committed: &AtomicBool,
) -> AgentResult<(DurableOwner, Option<EncodedPayload>)> {
    let Some(payload) = initial else {
        return state.acquire_agent().await.map_err(agent_error);
    };
    let acq = match journal {
        Some(j) => {
            state
                .acquire_agent_with_initial_checkpoint_and_journal(settings, payload, j)
                .await
        }
        None => {
            state
                .acquire_agent_with_initial_checkpoint(settings, payload)
                .await
        }
    }
    .map_err(agent_error)?;
    Ok(match acq {
        (owner, InitialAcquisition::Committed) => {
            committed.store(true, Ordering::SeqCst);
            (owner, None)
        }
        (owner, InitialAcquisition::Existing(cp)) => (owner, cp),
    })
}

impl<F> DurableAgentExt for CodexBuilder<F> {
    async fn durability(self, state: DurableSession) -> AgentResult<Self> {
        if state.facts_only()
            && let Some(log) = state.facts()
        {
            return facts_only::keep_only_facts(self, &state, log).await;
        }
        let state_id = state.state_id().to_owned();
        let init = InitialSettings {
            thinking: self.config.thinking,
            service_tier: self.config.service_tier,
        };
        let (owner, checkpoint) = state
            .acquire_agent_with_initial(init)
            .await
            .map_err(agent_error)?;
        owner
            .abandon_stale_kinds(MAINTENANCE_KINDS)
            .await
            .map_err(agent_error)?;
        let record = state.record().await.map_err(agent_error)?;
        let mut builder =
            with_default_session_id(self.child_journal(state.child_journal()), &state_id);
        if let Some(r) = &record {
            builder = builder.lineage(r.lineage.clone());
        }
        let initial = record
            .as_ref()
            .and_then(|r| r.model.as_codex().zip(r.initial));
        let branches = Branches {
            store: state.shared_store(),
            record,
        };
        let (mut known, mut cont, mut based) =
            (HashSet::new(), context::ContinuationCache::default(), None);
        if let Some(cp) = checkpoint {
            let preloaded = state
                .take_checkpoint_preload_hydrated(cp.key())
                .and_then(|(p, r, h)| context::preloaded_snapshot(p, r, h, cp.key()));
            let (restored, keys, cache) = match preloaded {
                Some(p) => p,
                None => context::load_resumed((&owner).into(), cp.decode().map_err(agent_error)?)
                    .await
                    .map_err(agent_error)?,
            };
            if let Some(cfg) = builder.resume_snapshot()
                && serde_json::to_string(cfg)
                    .map_err(|e| NanocodeError::InvalidCheckpoint(e.to_string()))?
                    != serde_json::to_string(&restored)
                        .map_err(|e| NanocodeError::InvalidCheckpoint(e.to_string()))?
            {
                return Err(NanocodeError::InvalidCheckpoint(
                    "configured resume snapshot does not match the durability state".to_owned(),
                ));
            }
            known = keys;
            cont = cache;
            based = Some(restored.clone());
            builder = builder.resume_native_snapshot(restored);
        } else if let Some(snap) = builder.resume_snapshot() {
            let prepared = context::prepare_snapshot(snap.clone(), &known).map_err(agent_error)?;
            if state
                .state()
                .await
                .map_err(agent_error)?
                .pending_operations()
                .is_empty()
            {
                owner
                    .commit_checkpoint(prepared.payload)
                    .await
                    .map_err(agent_error)?;
                known = prepared.keys;
            }
        } else {
            if let Some((model, init)) = initial {
                builder = builder.initial_settings(model, init.thinking, init.service_tier);
            }
            builder = builder.default_prompt_cache_key(state_id.clone());
        }
        let facts = open_facts_log(&state, &state_id, based.as_ref(), None).await?;
        let slot = Arc::new(Slot::new(Some((
            owner, known, branches, state, cont, facts,
        ))));
        Ok(builder.execution_policy_factory(move || {
            let (owner, keys, branches, state, cont, facts) = slot.take().ok_or_else(|| {
                NanocodeError::InvalidExecutionPolicy(
                    "a durability-attached builder can build only one agent; attach durability again to reopen the state"
                        .to_owned(),
                )
            })?;
            let mut policy = DurableExecution::ready(owner, state, state_id.clone(), Some(branches));
            policy.facts = facts;
            drop(policy.continuation_cache.put(cont));
            policy.remember(keys);
            Ok(Arc::new(Policy::Ready(policy)) as Arc<dyn ExecutionPolicy>)
        }))
    }
}

impl<F> CodexBuilder<F> {
    pub(crate) async fn deferred_durability(
        self,
        state: &DurableSession,
        record: SessionRecord,
        notice: String,
    ) -> AgentResult<(Self, Arc<AtomicBool>, JournalSeed)> {
        let state_id = state.state_id().to_owned();
        let folded = if state.facts_only() && !mutated(Mutation::DeferredJournalOnStore) {
            let log = state.facts().ok_or_else(|| {
                agent_error(Error::InvalidState(
                    "a facts-only durable session keeps a fact log".to_owned(),
                ))
            })?;
            Some((log, open_scratch(state_id.clone()).await?))
        } else {
            None
        };
        let (journal, seed) = match &folded {
            Some((_, scratch)) => scratch.seeded_child_journal(),
            None => state.seeded_child_journal(),
        };
        let mut builder = with_default_session_id(self.child_journal(journal), &state_id);
        if folded.is_some() {
            builder = builder.inlined_images();
        }
        let existing = Arc::new(AtomicBool::new(false));
        let lineage = record.lineage.clone();
        let lazy = LazyExecution {
            facts_only: folded.is_some(),
            folded: Slot::new(folded),
            deferred: Some(Deferred {
                existing: Arc::clone(&existing),
                journal: seed.claim(),
                attempted: AtomicBool::new(false),
            }),
            ..LazyExecution::new(state.shared_store(), record)
        };
        let builder = builder
            .lineage(lineage)
            .default_prompt_cache_key(state_id)
            .initial_developer_messages(vec![notice])
            .execution_policy(Arc::new(Policy::Lazy(lazy)));
        Ok((builder, existing, seed))
    }
}

impl<F> DurableBackendRegistration for CodexBuilder<F>
where
    F: ResponsesServiceFactory + Send + Sync + 'static,
    F::Service:
        Service<ResponsesAttempt, Response = ResponsesServiceResponse> + MaybeSend + 'static,
    <F::Service as Service<ResponsesAttempt>>::Error: Into<ResponseError> + MaybeSend + 'static,
    <F::Service as Service<ResponsesAttempt>>::Future: MaybeSend,
{
    fn checkpoint_format(&self) -> Option<Arc<dyn CheckpointFormat>> {
        Some(Arc::new(CodexCheckpointFormat))
    }

    fn build_durable(
        &self,
        request: BackendRequest,
        state: DurableSession,
    ) -> BackendFuture<AgentResult<(Agent, AgentEvents)>> {
        let prepared = self.clone().prepare(request);
        Box::pin(async move {
            let session_id = state.state_id().parse::<SessionId>().map_err(|e| {
                NanocodeError::InvalidRequest(format!(
                    "registered durable Codex state ID must be a UUID: {e}"
                ))
            })?;
            prepared?
                .session_id(session_id)
                .durability(state)
                .await?
                .build()
        })
    }
}

impl<F> DurableBackendRegistration for OpenAi<F>
where
    F: ResponsesServiceFactory + Send + Sync + 'static,
    F::Service:
        Service<ResponsesAttempt, Response = ResponsesServiceResponse> + MaybeSend + 'static,
    <F::Service as Service<ResponsesAttempt>>::Error: Into<ResponseError> + MaybeSend + 'static,
    <F::Service as Service<ResponsesAttempt>>::Future: MaybeSend,
{
    fn checkpoint_format(&self) -> Option<Arc<dyn CheckpointFormat>> {
        Some(Arc::new(CodexCheckpointFormat))
    }

    fn build_durable(
        &self,
        request: BackendRequest,
        state: DurableSession,
    ) -> BackendFuture<AgentResult<(Agent, AgentEvents)>> {
        Agent::builder(self.clone()).build_durable(request, state)
    }
}

struct DurableExecution {
    owner: DurableOwner,
    session: DurableSession,
    state_id: String,
    branches: Option<Branches>,
    context_records: Swap<HashSet<String>>,
    continuation_cache: Slot<context::ContinuationCache>,
    facts: Option<CodexFacts>,
}

struct Deferred {
    existing: Arc<AtomicBool>,
    journal: JournalClaim,
    attempted: AtomicBool,
}

struct Acquired {
    execution: DurableExecution,
    reopened: bool,
}

struct LazyExecution {
    store: SharedStore,
    record: SessionRecord,
    ready: OnceCell<Acquired>,
    initialized: AtomicBool,
    created_with: SwapOption<ExecInitialSettings>,
    deferred: Option<Deferred>,
    facts_only: bool,
    folded: Slot<(Arc<dyn FactLog>, DurableSession)>,
}

enum Policy {
    Ready(DurableExecution),
    Lazy(LazyExecution),
    Facts(facts_only::FactsExecution),
}

fn recovery(kind: &str) -> StepRecovery {
    if kind == "model_call" {
        StepRecovery::Rerun
    } else {
        StepRecovery::AtMostOnce
    }
}

async fn step_admission(
    owner: &DurableOwner,
    kind: &str,
    step: BeginStep,
) -> AgentResult<ExecutionStepAdmission> {
    match step {
        BeginStep::Execute => Ok(ExecutionStepAdmission::Execute),
        BeginStep::Interrupted if kind == "tool_call" => Ok(ExecutionStepAdmission::Interrupted),
        BeginStep::Interrupted => Ok(ExecutionStepAdmission::Execute),
        BeginStep::Replay(output) => {
            let json = output.json().map_err(agent_error)?.to_owned();
            let json = if kind == "model_call" {
                context::restore_receipt(owner.into(), json)
                    .await
                    .map_err(agent_error)?
            } else {
                json
            };
            Ok(ExecutionStepAdmission::Replay(json))
        }
    }
}

impl DurableExecution {
    fn kept(&self) -> Option<&CodexFacts> {
        self.facts.as_ref().filter(|f| f.keeps_only_facts())
    }

    fn ready(
        owner: DurableOwner,
        session: DurableSession,
        state_id: String,
        branches: Option<Branches>,
    ) -> Self {
        Self {
            owner,
            session,
            state_id,
            branches,
            context_records: Swap::default(),
            continuation_cache: Slot::default(),
            facts: None,
        }
    }

    async fn commit_snapshot<T, F: Future<Output = nanocode_durability::Result<T>>>(
        &self,
        prepare: impl FnOnce(&mut context::ContinuationCache) -> nanocode_durability::Result<F>,
    ) -> AgentResult<T> {
        let mut cache = self.continuation_cache.take().unwrap_or_default();
        let committed = match prepare(&mut cache) {
            Ok(fut) => fut.await,
            Err(e) => Err(e),
        };
        if committed.is_ok() {
            cache.committed();
        }
        drop(self.continuation_cache.put(cache));
        committed.map_err(agent_error)
    }

    async fn commit_cp(&self, snapshot: SessionSnapshot) -> AgentResult<()> {
        self.commit_snapshot(|c| {
            Ok(self
                .owner
                .commit_checkpoint(context::prepare_cached_snapshot(snapshot, c)?))
        })
        .await
        .map(drop)
    }

    fn remember(&self, keys: HashSet<String>) {
        self.context_records.store(Arc::new(keys));
    }

    async fn prepare_history(
        &self,
        state_json: String,
        history: &ResponseHistory,
        prefix: &Arc<[ResponseItem]>,
    ) -> AgentResult<(EncodedPayload, context::ContinuationCache)> {
        let mut cache = self.continuation_cache.take().unwrap_or_default();
        let res = async {
            for payload in cache.unpooled_prefix(prefix)? {
                self.session.pool(payload).await?;
            }
            cache.prefix_pooled();
            context::prepare_cached_continuation(state_json, history, prefix, &mut cache)
        }
        .await;
        match res {
            Ok(cont) => Ok((cont, cache)),
            Err(e) => {
                drop(self.continuation_cache.put(cache));
                Err(agent_error(e))
            }
        }
    }

    async fn recover_failure_inner(&self, op: String, error: NanocodeError) -> NanocodeError {
        if matches!(
            error.execution_policy_disposition(),
            Some(ExecutionPolicyDisposition::Reopen | ExecutionPolicyDisposition::Fatal)
        ) {
            return error;
        }
        match self.owner.recover_failure(op).await {
            Ok(Some(OperationStatus::Failed { error, .. })) => {
                NanocodeError::ReplayedExecutionFailed(error)
            }
            Ok(Some(OperationStatus::Cancelled { .. })) => NanocodeError::TurnCancelled,
            Ok(Some(OperationStatus::Pending | OperationStatus::Completed { .. })) => {
                if error.execution_policy_disposition() == Some(ExecutionPolicyDisposition::Retry) {
                    error
                } else {
                    NanocodeError::execution_policy_with_disposition(
                        "durable operation recovery",
                        ExecutionPolicyDisposition::Retry,
                        error,
                    )
                }
            }
            Ok(None) => error,
            Err(e) => agent_error(e),
        }
    }

    async fn map_admission(
        &self,
        adm: Admission<context::Snapshot, Value>,
    ) -> AgentResult<ExecutionAdmission> {
        Ok(match adm {
            Admission::Accepted => ExecutionAdmission::Execute,
            Admission::Pending => ExecutionAdmission::Resume,
            Admission::Completed { checkpoint, output } => ExecutionAdmission::Completed {
                snapshot: match checkpoint {
                    Some(c) => Some(self.restore_cached(c).await?),
                    None => None,
                },
                output: context::restore_output((&self.owner).into(), output)
                    .await
                    .map_err(agent_error)?,
            },
            Admission::Failed { checkpoint, error } => ExecutionAdmission::Failed {
                snapshot: self.restore_cached(checkpoint).await?,
                error,
            },
            Admission::Cancelled => ExecutionAdmission::Cancelled,
        })
    }

    async fn restore_cached(&self, checkpoint: context::Snapshot) -> AgentResult<SessionSnapshot> {
        let mut kept = self.continuation_cache.take().unwrap_or_default();
        let restored =
            context::restore_cached_snapshot((&self.owner).into(), checkpoint, &mut kept).await;
        drop(self.continuation_cache.put(kept));
        restored.map_err(agent_error)
    }

    async fn advance_history_inner(
        &self,
        op: String,
        state_json: String,
        history: ResponseHistory,
        prefix: Arc<[ResponseItem]>,
        next_step: Option<(String, String, String)>,
    ) -> AgentResult<Option<ExecutionStepAdmission>> {
        let (continuation, mut cache) = self.prepare_history(state_json, &history, &prefix).await?;
        let writes = vec![OwnerWrite::Advance { continuation }];
        let Some((step_id, kind, input_json)) = next_step else {
            let committed = self.owner.commit_writes(op, writes).await;
            if committed.is_ok() {
                cache.committed();
            }
            drop(self.continuation_cache.put(cache));
            committed.map_err(agent_error)?;
            return Ok(None);
        };
        let input =
            match raw(input_json).and_then(|i| EncodedPayload::encode(&i).map_err(agent_error)) {
                Ok(i) => i,
                Err(e) => {
                    drop(self.continuation_cache.put(cache));
                    return Err(e);
                }
            };
        let rec = recovery(&kind);
        let admitted = self
            .owner
            .admit_step(op, writes, step_id, kind.clone(), input, rec)
            .await;
        if admitted.is_ok() && rec == StepRecovery::AtMostOnce {
            cache.committed();
        }
        drop(self.continuation_cache.put(cache));
        step_admission(&self.owner, &kind, admitted.map_err(agent_error)?)
            .await
            .map(Some)
    }
}

impl LazyExecution {
    fn new(store: SharedStore, record: SessionRecord) -> Self {
        Self {
            store,
            record,
            ready: OnceCell::new(),
            initialized: AtomicBool::new(false),
            created_with: SwapOption::empty(),
            deferred: None,
            facts_only: false,
            folded: Slot::default(),
        }
    }

    fn acquired(&self) -> Option<&DurableExecution> {
        self.ready.get().map(|a| &a.execution)
    }

    async fn get(&self) -> AgentResult<&DurableExecution> {
        self.acquire(None).await.map(|(a, _)| &a.execution)
    }

    async fn acquire(&self, initial: Option<EncodedPayload>) -> AgentResult<(&Acquired, bool)> {
        let committed = AtomicBool::new(false);
        let seeded = initial.clone();
        let policy = self
            .ready
            .get_or_try_init(|| async {
                if self.facts_only {
                    let (log, scratch) = self.folded.take().ok_or_else(|| {
                        agent_error(Error::InvalidState(
                            "a facts-only deferred session opens its scratch journal once"
                                .to_owned(),
                        ))
                    })?;
                    let deferred = self.deferred.as_ref().ok_or_else(|| {
                        agent_error(Error::InvalidState(
                            "a facts-only execution acquires only its deferred session".to_owned(),
                        ))
                    })?;
                    let facts = CodexFacts::open(log)?.keeping_only_facts(true);
                    let reopened = facts.seq().await? != 0;
                    let settings = self.created_with.load_full().map(|s| InitialSettings {
                        thinking: s.thinking,
                        service_tier: s.service_tier,
                    });
                    let (owner, _) = acquire_owner(
                        &scratch,
                        settings,
                        initial.filter(|_| !reopened),
                        Some(&deferred.journal),
                        &committed,
                    )
                    .await?;
                    let branches = Branches {
                        store: scratch.shared_store(),
                        record: None,
                    };
                    let mut execution = DurableExecution::ready(
                        owner,
                        scratch,
                        self.record.session_id.clone(),
                        Some(branches),
                    );
                    execution.facts = Some(facts);
                    return Ok(Acquired {
                        execution,
                        reopened,
                    });
                }
                let mut record = self.record.clone();
                let settings = self.created_with.load_full().map(|s| {
                    record.model = nanocode_agent_core::ModelSelection::new(
                        nanocode_agent_core::BackendId::Codex,
                        s.model.as_str(),
                    );
                    let init = InitialSettings {
                        thinking: s.thinking,
                        service_tier: s.service_tier,
                    };
                    if self.deferred.is_none() {
                        record.initial = Some(init);
                    }
                    init
                });
                let state = DurableSession::prepare_shared_described(
                    self.store.clone(),
                    record.session_id.clone(),
                    None,
                    Some(record),
                )
                .await
                .map_err(agent_error)?;
                let journal = self.deferred.as_ref().map(|d| &d.journal);
                let (owner, checkpoint) =
                    acquire_owner(&state, settings, initial, journal, &committed).await?;
                owner
                    .abandon_stale_kinds(MAINTENANCE_KINDS)
                    .await
                    .map_err(agent_error)?;
                let record = state.record().await.map_err(agent_error)?.ok_or_else(|| {
                    agent_error(Error::InvalidState(
                        "described durable session has no record".to_owned(),
                    ))
                })?;
                let reopened = checkpoint.is_some()
                    || !state
                        .state()
                        .await
                        .map_err(agent_error)?
                        .pending_operations()
                        .is_empty();
                let based =
                    checkpoint.or_else(|| seeded.filter(|_| committed.load(Ordering::SeqCst)));
                let facts = open_facts_log(
                    &state,
                    &record.session_id,
                    None,
                    based.as_ref().map(|p| (&owner, p)),
                )
                .await?;
                let branches = Branches {
                    store: self.store.clone(),
                    record: Some(record.clone()),
                };
                let mut execution =
                    DurableExecution::ready(owner, state, record.session_id, Some(branches));
                execution.facts = facts;
                Ok::<_, NanocodeError>(Acquired {
                    execution,
                    reopened,
                })
            })
            .await?;
        Ok((policy, committed.load(Ordering::SeqCst)))
    }

    async fn commit_initial(
        &self,
        snapshot: Option<SessionSnapshot>,
        settings: ExecInitialSettings,
    ) -> AgentResult<()> {
        if self.initialized.load(Ordering::SeqCst) {
            return Ok(());
        }
        if self
            .deferred
            .as_ref()
            .is_some_and(|d| d.attempted.swap(true, Ordering::SeqCst))
        {
            return Err(NanocodeError::InvalidExecutionPolicy(
                "the deferred durable acquisition already failed".to_owned(),
            ));
        }
        self.created_with.store(Some(Arc::new(settings)));
        let (snapshot, prepared) = match snapshot {
            Some(s) if self.ready.get().is_none() => (
                None,
                Some(context::prepare_snapshot(s, &HashSet::new()).map_err(agent_error)?),
            ),
            s => (s, None),
        };
        let (acquired, committed) = self
            .acquire(prepared.as_ref().map(|p| p.payload.clone()))
            .await?;
        if let Some(d) = self.deferred.as_ref().filter(|_| !committed) {
            d.existing.store(true, Ordering::SeqCst);
            return Err(NanocodeError::InvalidExecutionPolicy(
                "the prepared durable session already holds state".to_owned(),
            ));
        }
        if acquired.reopened {
            return Ok(());
        }
        let policy = &acquired.execution;
        self.initialized.store(true, Ordering::SeqCst);
        if let Some(prepared) = prepared {
            if !committed {
                policy
                    .owner
                    .commit_checkpoint(prepared.payload)
                    .await
                    .map_err(agent_error)?;
            }
            policy.remember(prepared.keys);
            return Ok(());
        }
        match snapshot {
            Some(s) => policy.commit_cp(s).await,
            None => Ok(()),
        }
    }
}

impl Policy {
    fn ready_durable(&self) -> Option<&DurableExecution> {
        match self {
            Self::Ready(d) => Some(d),
            Self::Lazy(l) => l.acquired(),
            Self::Facts(f) => Some(&f.journal),
        }
    }

    async fn durable(&self) -> AgentResult<&DurableExecution> {
        match self {
            Self::Ready(d) => Ok(d),
            Self::Lazy(l) => l.get().await,
            Self::Facts(f) => Ok(&f.journal),
        }
    }
}

impl ExecutionPolicy for Policy {
    fn durable_state_id(&self) -> Option<String> {
        Some(match self {
            Self::Ready(d) => d.state_id.clone(),
            Self::Lazy(l) => l.record.session_id.clone(),
            Self::Facts(f) => f.journal.state_id.clone(),
        })
    }

    fn facts(&self) -> Option<&CodexFacts> {
        self.ready_durable()?.facts.as_ref()
    }

    fn facts_store(&self) -> Option<SharedStore> {
        match self {
            Self::Ready(_) => None,
            Self::Lazy(l) => (l.facts_only && !mutated(Mutation::FactsDeferredChildInMemory))
                .then(|| l.store.clone()),
            Self::Facts(f) => (!mutated(Mutation::FactsChildInMemory)).then(|| f.store.clone()),
        }
    }

    fn commits_initial(&self) -> bool {
        match self {
            Self::Ready(_) => false,
            Self::Lazy(l) => l.deferred.is_some(),
            Self::Facts(_) => true,
        }
    }

    fn logical_turn(&self) -> Option<(u64, Option<String>)> {
        match self {
            Self::Facts(f) if !mutated(Mutation::FactsTurnUnseeded) => Some(f.logical_turn.clone()),
            _ => None,
        }
    }

    fn branch(
        &self,
        child: &nanocode_agent_core::SessionInfo,
    ) -> AgentResult<Option<Arc<dyn ExecutionPolicy>>> {
        let (store, record) = match self {
            Self::Ready(d) => {
                let Some(b) = d.branches.as_ref().filter(|b| b.record.is_some()) else {
                    return Ok(None);
                };
                (b.store.clone(), b.child_record(child)?)
            }
            Self::Lazy(l) if !l.facts_only => {
                let b = Branches {
                    store: l.store.clone(),
                    record: Some(l.record.clone()),
                };
                (l.store.clone(), b.child_record(child)?)
            }
            _ => return Ok(None),
        };
        Ok(Some(Arc::new(Self::Lazy(LazyExecution::new(
            store, record,
        )))))
    }

    fn recover_failure<'a>(
        &'a self,
        op: String,
        err: NanocodeError,
    ) -> ExecutionFuture<'a, NanocodeError> {
        Box::pin(async move {
            if matches!(self, Self::Facts(_)) {
                return err;
            }
            match self.durable().await {
                Ok(d) => d.recover_failure_inner(op, err).await,
                Err(_) => err,
            }
        })
    }

    fn shutdown<'a>(&'a self) -> Fut<'a, ()> {
        Box::pin(async move {
            if !matches!(self, Self::Facts(_))
                && let Some(d) = self.ready_durable()
            {
                if let Some(facts) = &d.facts {
                    facts.close().await?;
                }
                d.owner.shutdown().await.map_err(agent_error)?;
            }
            Ok(())
        })
    }

    fn commit_checkpoint<'a>(&'a self, snap: SessionSnapshot) -> Fut<'a, ()> {
        Box::pin(async move {
            if matches!(self, Self::Facts(_)) {
                return Ok(());
            }
            self.durable().await?.commit_cp(snap).await
        })
    }

    fn commit_initial_checkpoint<'a>(
        &'a self,
        snap: Option<SessionSnapshot>,
        settings: ExecInitialSettings,
    ) -> Fut<'a, ()> {
        Box::pin(async move {
            match self {
                Self::Ready(_) => Ok(()),
                Self::Lazy(l) => l.commit_initial(snap, settings).await,
                Self::Facts(f) => f.commit_initial(snap, settings).await,
            }
        })
    }

    fn discard_initial_checkpoint<'a>(&'a self) -> Fut<'a, ()> {
        Box::pin(async move {
            if let Self::Lazy(l) = self
                && let Some(d) = l.acquired()
                && l.initialized.load(Ordering::SeqCst)
            {
                return d.owner.discard_unused().await.map_err(agent_error);
            }
            Ok(())
        })
    }

    fn admit<'a>(&'a self, op: String, json: String) -> Fut<'a, ExecutionAdmission> {
        Box::pin(async move {
            if let Self::Facts(f) = self {
                return f.admit(op, json).await;
            }
            let d = self.durable().await?;
            let adm = d
                .owner
                .admit_typed::<_, context::Snapshot, Value>(op, &raw(json)?)
                .await
                .map_err(agent_error)?;
            d.map_admission(adm).await
        })
    }

    fn admit_automatic<'a>(
        &'a self,
        cand: String,
        json: String,
    ) -> Fut<'a, (String, ExecutionAdmission)> {
        Box::pin(async move {
            if let Self::Facts(f) = self {
                f.admitted(cand.clone(), json).await?;
                return Ok((cand, ExecutionAdmission::Execute));
            }
            let d = self.durable().await?;
            let (id, adm) = d
                .owner
                .admit_automatic_typed::<_, context::Snapshot, Value>(cand, &raw(json)?)
                .await
                .map_err(agent_error)?
                .into_parts();
            Ok((id, d.map_admission(adm).await?))
        })
    }

    fn release<'a>(&'a self, op: String) -> ExecutionFuture<'a, ()> {
        Box::pin(async move {
            if let Some(d) = self.ready_durable() {
                let _ = d.owner.release_claim(op).await;
            }
        })
    }

    fn cancel<'a>(&'a self, op: String, snap: Option<SessionSnapshot>) -> Fut<'a, ()> {
        Box::pin(async move {
            if let Self::Facts(f) = self {
                return f
                    .journal
                    .owner
                    .cancel(op, Some(facts_only::unset()?))
                    .await
                    .map_err(agent_error);
            }
            let d = self.durable().await?;
            d.commit_snapshot(|c| {
                Ok(d.owner.cancel(
                    op,
                    snap.map(|s| context::prepare_cached_snapshot(s, c))
                        .transpose()?,
                ))
            })
            .await
        })
    }

    fn begin_attempt<'a>(&'a self, op: String) -> Fut<'a, ()> {
        Box::pin(async move {
            self.durable()
                .await?
                .owner
                .begin_attempt(op)
                .await
                .map(drop)
                .map_err(agent_error)
        })
    }

    fn accept_steer<'a>(&'a self, op: String, after: u32, json: String) -> Fut<'a, u32> {
        Box::pin(async move {
            self.durable()
                .await?
                .owner
                .accept_steer(op, after, &raw(json)?, None)
                .await
                .map(|i| i.expect("unidentified steer is new"))
                .map_err(agent_error)
        })
    }

    fn supports_steer_receipts(&self) -> bool {
        !matches!(self, Self::Facts(_)) || !mutated(Mutation::FactsSteerReceiptsUnsupported)
    }

    fn identified_steer_accepted<'a>(&'a self, id: String, json: String) -> Fut<'a, bool> {
        Box::pin(async move {
            self.durable()
                .await?
                .owner
                .identified_steer_accepted(id, &raw(json)?)
                .await
                .map_err(agent_error)
        })
    }

    fn unfinished_operation<'a>(&'a self, id: String) -> Fut<'a, bool> {
        Box::pin(async move {
            self.durable()
                .await?
                .owner
                .unfinished_operation(id)
                .await
                .map_err(agent_error)
        })
    }

    fn steer_receipt<'a>(&'a self, id: String, json: String) -> Fut<'a, SteerReceiptStatus> {
        Box::pin(async move {
            let d = self.durable().await?;
            if let Some(facts) = d.kept() {
                return facts_only::steer_receipt(&d.owner, facts, id, json).await;
            }
            d.owner
                .steer_receipt(id, &raw(json)?)
                .await
                .map_err(agent_error)
        })
    }

    fn carry_steers<'a>(
        &'a self,
        op: String,
        steers: Vec<(String, String)>,
    ) -> Fut<'a, Vec<Option<(u32, u32)>>> {
        Box::pin(async move {
            let d = self.durable().await?;
            if let Some(facts) = d.kept() {
                return facts_only::carry_steers(&d.owner, facts, op, steers).await;
            }
            let steers = steers
                .into_iter()
                .map(|(id, j)| {
                    let input = raw(j)?;
                    Ok((id, input.clone(), input))
                })
                .collect::<AgentResult<Vec<_>>>()?;
            d.owner.carry_steers(op, &steers).await.map_err(agent_error)
        })
    }

    fn accept_identified_steer<'a>(
        &'a self,
        op: String,
        id: String,
        after: u32,
        json: String,
    ) -> Fut<'a, Option<u32>> {
        Box::pin(async move {
            let o = &self.durable().await?.owner;
            let accepted = o
                .accept_steer(op.clone(), after, &raw(json.clone())?, Some(id.clone()))
                .await
                .map_err(agent_error)?;
            if let Self::Facts(f) = self
                && accepted.is_some()
                && f.facts().reconciles()
            {
                facts_only::write_steer(f.facts(), op, id, json, after).await?;
            }
            Ok(accepted)
        })
    }

    fn retained_steers<'a>(&'a self, op: String) -> Fut<'a, Vec<ExecutionSteer>> {
        Box::pin(async move {
            Ok(self
                .retained_identified_steers(op)
                .await?
                .into_iter()
                .map(|(_, s)| s)
                .collect())
        })
    }

    fn retained_identified_steers<'a>(
        &'a self,
        op: String,
    ) -> Fut<'a, Vec<IdentifiedExecutionSteer>> {
        Box::pin(async move {
            if let Self::Facts(f) = self {
                f.pend(&op).await?;
            }
            self.durable()
                .await?
                .owner
                .retained_steers(op)
                .await
                .and_then(|steers| {
                    steers
                        .into_iter()
                        .map(|s| {
                            Ok((
                                s.state.message_id,
                                ExecutionSteer {
                                    index: s.index,
                                    accepted_after_model_call_index: s
                                        .state
                                        .accepted_after_model_call_index,
                                    model_call_index: s.state.model_call_index,
                                    input_json: s.state.input.json()?.to_owned(),
                                },
                            ))
                        })
                        .collect()
                })
                .map_err(agent_error)
        })
    }

    fn withdraw_steer<'a>(&'a self, op: String, idx: u32) -> Fut<'a, ()> {
        Box::pin(async move {
            self.durable()
                .await?
                .owner
                .withdraw_steer(op, idx)
                .await
                .map_err(agent_error)
        })
    }

    fn bind_steer<'a>(&'a self, op: String, idx: u32, call_idx: u32) -> Fut<'a, ()> {
        Box::pin(async move {
            let d = self.durable().await?;
            if let Some(facts) = d.kept() {
                return facts_only::bind_steer(&d.owner, facts, op, idx, call_idx).await;
            }
            d.owner
                .bind_steer(op, idx, call_idx)
                .await
                .map_err(agent_error)
        })
    }

    fn continuation<'a>(&'a self, op: String) -> Fut<'a, Option<ExecutionContinuation>> {
        Box::pin(async move {
            if let Self::Facts(f) = self {
                return Ok(f.continuation(&op));
            }
            let d = self.durable().await?;
            let Some(val) = d.owner.continuation(op).await.map_err(agent_error)? else {
                return Ok(None);
            };
            let (cont, keys) = context::load_continuation((&d.owner).into(), val)
                .await
                .map_err(agent_error)?;
            d.remember(keys);
            Ok(Some(cont))
        })
    }

    fn advance<'a>(&'a self, op: String, cont: ExecutionContinuation) -> Fut<'a, ()> {
        Box::pin(async move {
            if matches!(self, Self::Facts(_)) {
                return Ok(());
            }
            let d = self.durable().await?;
            let prep = context::prepare_continuation(cont, &d.context_records.load())
                .map_err(agent_error)?;
            d.owner
                .advance(op, prep.payload)
                .await
                .map_err(agent_error)?;
            d.remember(prep.keys);
            Ok(())
        })
    }

    fn advance_history<'a>(
        &'a self,
        op: String,
        state: String,
        hist: ResponseHistory,
        pfx: Arc<[ResponseItem]>,
        next: Option<(String, String, String)>,
    ) -> Fut<'a, Option<ExecutionStepAdmission>> {
        Box::pin(async move {
            if matches!(self, Self::Facts(_)) {
                return Ok(None);
            }
            self.durable()
                .await?
                .advance_history_inner(op, state, hist, pfx, next)
                .await
        })
    }

    fn begin_step<'a>(
        &'a self,
        op: String,
        step: String,
        kind: String,
        json: String,
    ) -> Fut<'a, ExecutionStepAdmission> {
        Box::pin(async move {
            if let Self::Facts(f) = self {
                return f.begin_step(op, step, kind, json).await;
            }
            let o = &self.durable().await?.owner;
            let input = EncodedPayload::encode(&raw(json)?).map_err(agent_error)?;
            let step = o
                .admit_step(op, Vec::new(), step, kind.clone(), input, recovery(&kind))
                .await
                .map_err(agent_error)?;
            step_admission(o, &kind, step).await
        })
    }

    fn complete_step<'a>(&'a self, op: String, step: String, json: String) -> Fut<'a, ()> {
        Box::pin(async move {
            if matches!(self, Self::Facts(_)) {
                return Ok(());
            }
            self.durable()
                .await?
                .owner
                .complete_step(op, step, &raw(json)?)
                .await
                .map_err(agent_error)
        })
    }

    fn complete_model_step<'a>(&'a self, op: String, step: String, json: String) -> Fut<'a, ()> {
        Box::pin(async move {
            if let Self::Facts(f) = self {
                return f
                    .journal
                    .owner
                    .complete_step(op, step, &Value::Null)
                    .await
                    .map_err(agent_error);
            }
            let out = context::prepare_receipt(&json).map_err(agent_error)?;
            self.durable()
                .await?
                .owner
                .complete_step_deferred_encoded(op, step, out)
                .await
                .map_err(agent_error)
        })
    }

    fn complete_step_deferred<'a>(&'a self, op: String, step: String, json: String) -> Fut<'a, ()> {
        Box::pin(async move {
            if matches!(self, Self::Facts(_)) {
                return Ok(());
            }
            self.durable()
                .await?
                .owner
                .complete_step_deferred(op, step, &raw(json)?)
                .await
                .map_err(agent_error)
        })
    }

    fn advance_history_deferred<'a>(
        &'a self,
        op: String,
        state: String,
        hist: ResponseHistory,
        pfx: Arc<[ResponseItem]>,
    ) -> Fut<'a, ()> {
        Box::pin(async move {
            if matches!(self, Self::Facts(_)) {
                return Ok(());
            }
            let d = self.durable().await?;
            let (cont, cache) = d.prepare_history(state, &hist, &pfx).await?;
            drop(d.continuation_cache.put(cache));
            d.owner
                .advance_deferred(op, cont)
                .await
                .map_err(agent_error)
        })
    }

    fn complete<'a>(
        &'a self,
        op: String,
        snap: SessionSnapshot,
        out: ExecutionOutput,
    ) -> Fut<'a, ()> {
        Box::pin(async move {
            if let Self::Facts(f) = self {
                return f
                    .journal
                    .owner
                    .complete(op, facts_only::unset()?, &Value::Null)
                    .await
                    .map_err(agent_error);
            }
            let d = self.durable().await?;
            d.commit_snapshot(|c| {
                let (cp, out) = context::prepare_cached_completion(snap, &out, c)?;
                Ok(async move { d.owner.complete(op, cp, &*out).await })
            })
            .await
        })
    }

    fn fail_attempt<'a>(&'a self, op: String, err: String) -> Fut<'a, ()> {
        Box::pin(async move {
            self.durable()
                .await?
                .owner
                .fail_attempt(op, err)
                .await
                .map_err(agent_error)
        })
    }

    fn fail<'a>(&'a self, op: String, snap: SessionSnapshot, err: String) -> Fut<'a, ()> {
        Box::pin(async move {
            if let Self::Facts(f) = self {
                return f
                    .journal
                    .owner
                    .fail(op, facts_only::unset()?, err)
                    .await
                    .map_err(agent_error);
            }
            let d = self.durable().await?;
            d.commit_snapshot(|c| {
                Ok(d.owner
                    .fail(op, context::prepare_cached_snapshot(snap, c)?, err))
            })
            .await
        })
    }
}

fn raw(json: String) -> AgentResult<Box<RawValue>> {
    RawValue::from_string(json).map_err(NanocodeError::ExecutionPayload)
}
