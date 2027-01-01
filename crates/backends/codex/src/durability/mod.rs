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

mod facts_only;
mod fold;
mod format;

pub use context::DurableSessionExt;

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
                    "a durability-attached builder can build only one agent; attach durability again to reopen the state".to_owned(),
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
    fn with_owner<'a, T, F>(
        &'a self,
        operation: impl FnOnce(&'a DurableOwner) -> F + MaybeSend + 'a,
    ) -> Fut<'a, T>
    where
        F: Future<Output = nanocode_durability::Result<T>> + MaybeSend + 'a,
    {
        Box::pin(async move {
            operation(&self.durable().await?.owner)
                .await
                .map_err(agent_error)
        })
    }

    fn finish_step<'a>(
        &'a self,
        op: String,
        step: String,
        json: String,
        deferred: bool,
    ) -> Fut<'a, ()> {
        Box::pin(async move {
            if matches!(self, Self::Facts(_)) {
                return Ok(());
            }
            let owner = &self.durable().await?.owner;
            let output = raw(json)?;
            if deferred {
                owner.complete_step_deferred(op, step, &output).await
            } else {
                owner.complete_step(op, step, &output).await
            }
            .map_err(agent_error)
        })
    }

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
        self.with_owner(move |owner| owner.unfinished_operation(id))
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
        self.with_owner(move |owner| owner.withdraw_steer(op, idx))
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
        self.finish_step(op, step, json, false)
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
        self.finish_step(op, step, json, true)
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
        self.with_owner(move |owner| owner.fail_attempt(op, err))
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

pub use extract::CodexExtract;
pub use facts::CodexFacts;

mod facts {
    use super::fold::{CodexDecision, CodexFold};
    use std::{future::Future, pin::Pin, sync::Arc};

    use nanocode_agent_core::{NanocodeError, Result};
    use nanocode_durability::{
        StoreError, agent_store_error,
        facts::{
            FactLog, FoldError, Folded, InputKind, OwnedFact, commit_fact, commit_fact_with,
            fold_facts,
        },
    };
    use nanocode_sync::{Slot, future, mpsc, oneshot};

    use crate::sim::{Mutation, mutated};

    #[cfg(not(target_family = "wasm"))]
    type Work<'a, R> = Pin<Box<dyn Future<Output = R> + Send + 'a>>;
    #[cfg(target_family = "wasm")]
    type Work<'a, R> = Pin<Box<dyn Future<Output = R> + 'a>>;

    type Job = Box<dyn for<'a> FnOnce(&'a mut Owner) -> Work<'a, ()> + Send>;

    #[doc(hidden)]
    pub struct CodexFacts {
        jobs: mpsc::UnboundedSender<Job>,
        only: bool,
        reconciles: bool,
        replay: Slot<String>,
    }

    struct Owner {
        log: Arc<dyn FactLog>,
        folded: Option<Folded<CodexFold>>,
    }

    fn stopped() -> NanocodeError {
        NanocodeError::InvalidExecutionPolicy("the Codex fact log's owning task stopped".into())
    }

    async fn serve(mut owner: Owner, mut jobs: mpsc::UnboundedReceiver<Job>) {
        while let Some(job) = jobs.recv().await {
            job(&mut owner).await;
        }
        if owner.log.remembers()
            && let Some(folded) = owner.folded.take()
            && let Ok(snap) = folded.snapshot()
        {
            owner.log.remember(snap);
        }
    }

    fn spawn(owner: Owner) -> Result<mpsc::UnboundedSender<Job>> {
        let (jobs, received) = mpsc::unbounded_channel();
        #[cfg(not(target_family = "wasm"))]
        nanocode_platform::Handle::try_current()
            .map_err(|e| NanocodeError::InvalidExecutionPolicy(e.to_string()))?
            .spawn(serve(owner, received));
        #[cfg(target_family = "wasm")]
        nanocode_platform::spawn_local(serve(owner, received));
        Ok(jobs)
    }

    impl Owner {
        async fn refold(&self) -> Result<Folded<CodexFold>> {
            fold_facts::<CodexFold>(&*self.log)
                .await
                .map_err(agent_store_error)
        }

        async fn taken(&mut self) -> Result<Folded<CodexFold>> {
            if let Some(folded) = self.folded.take() {
                return Ok(folded);
            }
            if mutated(Mutation::AbandonedCommitPoisons) {
                return Err(NanocodeError::InvalidExecutionPolicy(
                    "the Codex fact log could not be refolded after an abandoned commit".into(),
                ));
            }
            self.refold().await
        }

        async fn with_folded<R>(&mut self, f: impl FnOnce(&Folded<CodexFold>) -> R) -> Result<R> {
            let folded = self.taken().await?;
            let out = f(&folded);
            self.folded = Some(folded);
            Ok(out)
        }

        async fn commit(&mut self, fact: OwnedFact<CodexDecision>) -> Result<u64> {
            let folded = self.taken().await?;
            let at = folded.seq();
            let again = fact.clone();
            let refused = match commit_fact(&*self.log, folded, fact).await {
                Ok((folded, seq)) => {
                    self.folded = Some(folded);
                    return Ok(seq);
                }
                Err(e) => e,
            };
            if !matches!(refused, StoreError::NotCommitted(_))
                || mutated(Mutation::FactsStaleFoldKept)
            {
                return Err(agent_store_error(refused));
            }
            let folded = self.refold().await?;
            if folded.seq() == at {
                self.folded = Some(folded);
                return Err(agent_store_error(refused));
            }
            let (folded, seq) = commit_fact(&*self.log, folded, again)
                .await
                .map_err(agent_store_error)?;
            self.folded = Some(folded);
            Ok(seq)
        }

        async fn close(&mut self) -> Result<()> {
            if !self.log.persists() {
                return Ok(());
            }
            let Some(folded) = self.folded.take() else {
                return Ok(());
            };
            let folded =
                match commit_fact_with(&*self.log, folded, |_| Ok(None::<OwnedFact<_>>)).await {
                    Ok((folded, _)) => folded,
                    Err(StoreError::NotCommitted(_)) => self.refold().await?,
                    Err(e) => return Err(agent_store_error(e)),
                };
            let snap = folded
                .snapshot()
                .map_err(|e| NanocodeError::InvalidExecutionPolicy(e.to_string()))?;
            self.folded = Some(folded);
            self.log.persist(snap).await.map_err(agent_store_error)
        }
    }

    impl CodexFacts {
        #[doc(hidden)]
        pub fn open(log: Arc<dyn FactLog>) -> Result<Self> {
            let reconciles = log.reconciles();
            Ok(Self {
                jobs: spawn(Owner { log, folded: None })?,
                only: false,
                reconciles,
                replay: Slot::new(None),
            })
        }

        #[doc(hidden)]
        #[must_use]
        pub const fn keeping_only_facts(mut self, only: bool) -> Self {
            self.only = only;
            self
        }

        #[doc(hidden)]
        #[must_use]
        pub const fn keeps_only_facts(&self) -> bool {
            self.only
        }

        pub(crate) const fn reconciles(&self) -> bool {
            self.reconciles
        }

        pub(crate) fn replay_model(&self, recorded: String) {
            drop(self.replay.put(recorded));
        }

        pub(crate) fn take_replay(&self) -> Option<String> {
            self.replay.take()
        }

        pub(crate) fn replays(&self) -> bool {
            !self.replay.is_empty()
        }

        async fn run<R: Send + 'static>(
            &self,
            work: impl for<'a> FnOnce(&'a mut Owner) -> Work<'a, R> + Send + 'static,
        ) -> Result<R> {
            let (mut reply, replied) = oneshot::channel();
            let job: Job = Box::new(move |owner| {
                Box::pin(async move {
                    if !reply.is_closed() {
                        let out = match future::select(work(owner), Box::pin(reply.closed())).await
                        {
                            future::Either::Left((out, _)) => Some(out),
                            future::Either::Right(_) => None,
                        };
                        if let Some(out) = out {
                            drop(reply.send(out));
                        }
                    }
                })
            });
            self.jobs.send(job).map_err(|_| stopped())?;
            replied.await.map_err(|_| stopped())
        }

        pub(crate) async fn holds(&self, input: InputKind) -> Result<bool> {
            self.run(move |o| {
                Box::pin(async move { o.log.holds(&input).await.map_err(agent_store_error) })
            })
            .await?
        }

        #[doc(hidden)]
        pub async fn read<R: Send + 'static>(
            &self,
            read: impl FnOnce(&CodexFold) -> R + Send + 'static,
        ) -> Result<R> {
            self.run(move |o| Box::pin(o.with_folded(move |f| read(f.state()))))
                .await?
        }

        #[doc(hidden)]
        pub async fn seq(&self) -> Result<u64> {
            self.run(|o| Box::pin(o.with_folded(Folded::seq))).await?
        }

        #[doc(hidden)]
        pub async fn commit(&self, fact: OwnedFact<CodexDecision>) -> Result<u64> {
            self.run(move |o| Box::pin(o.commit(fact))).await?
        }

        pub(crate) async fn seed_fork(
            &self,
            snapshot: crate::session::SessionSnapshot,
        ) -> Result<()> {
            let seed = snapshot
                .seeded()
                .into_iter()
                .map(|d| crate::model::run::facts::decided_by(true, "", d))
                .collect::<Result<Vec<_>>>()?;
            self.run(move |o| {
                Box::pin(async move {
                    for fact in seed {
                        o.commit(fact).await?;
                    }
                    o.log.seal_initial().await.map_err(agent_store_error)
                })
            })
            .await?
        }

        pub(crate) async fn commit_with(
            &self,
            decide: impl FnOnce(
                &CodexFold,
            )
                -> std::result::Result<Option<OwnedFact<CodexDecision>>, FoldError>
            + Send
            + 'static,
        ) -> Result<Option<u64>> {
            self.run(move |o| {
                Box::pin(async move {
                    let folded = o.taken().await?;
                    let (folded, seq) = commit_fact_with(&*o.log, folded, decide)
                        .await
                        .map_err(agent_store_error)?;
                    o.folded = Some(folded);
                    Ok(seq)
                })
            })
            .await?
        }

        pub(crate) async fn refresh(&self) -> Result<()> {
            self.run(|o| {
                Box::pin(async move {
                    o.folded = Some(o.refold().await?);
                    Ok(())
                })
            })
            .await?
        }

        pub(crate) async fn close(&self) -> Result<()> {
            self.run(|o| Box::pin(o.close())).await?
        }
    }
}

mod extract {
    use nanocode_gatelog::{Block, Status};
    use nanocode_gates::{Decided, Extract, Extracted, Intended, Summarized, Used};
    use nanocode_tool_host::{
        ToolOutput,
        contract::{ToolOutputBody, ToolOutputWire},
    };
    use serde::{Deserialize, Serialize};
    use serde_json::{Map, Value, value::RawValue};

    use crate::{
        client::{
            responses::{ContentItem, MessageRole, ResponseItem},
            tower::qualified_tool_name,
        },
        sim::{Mutation, mutated},
    };

    const TOOL_SEARCH: &str = "tool_search";
    const COMPACTING: &str = "compacting";
    const ENVELOPE_AT: u8 = 0;

    pub struct CodexExtract {
        stored: bool,
        tools: Vec<String>,
    }

    impl CodexExtract {
        #[must_use]
        pub const fn new(stored: bool, tools: Vec<String>) -> Self {
            Self { stored, tools }
        }

        fn tool(&self, name: &str) -> Option<u64> {
            self.tools
                .iter()
                .position(|k| k == name)
                .and_then(|i| u64::try_from(i).ok())
        }
    }

    #[derive(Deserialize)]
    struct Read {
        id: String,
        #[serde(default)]
        model: Option<Box<RawValue>>,
        #[serde(default)]
        status: Option<Box<RawValue>>,
        output: Vec<Box<RawValue>>,
        #[serde(default)]
        usage: Option<Box<RawValue>>,
    }

    #[derive(Deserialize, Serialize)]
    struct Canonical {
        input_tokens: u64,
        input_tokens_details: Option<InputDetails>,
        output_tokens: u64,
        output_tokens_details: Option<OutputDetails>,
        total_tokens: u64,
    }

    #[derive(Deserialize, Serialize)]
    struct InputDetails {
        cached_tokens: u64,
        cache_write_tokens: u64,
    }

    #[derive(Deserialize, Serialize)]
    struct OutputDetails {
        reasoning_tokens: u64,
    }

    type Packed = (u64, Option<u64>, Option<u64>, u64, Option<u64>, u64);
    type Envelope<'a> = (
        Option<&'a RawValue>,
        Option<&'a RawValue>,
        Option<&'a RawValue>,
    );

    #[derive(Serialize)]
    struct Written<'a> {
        id: &'a str,
        #[serde(skip_serializing_if = "Option::is_none")]
        model: Option<&'a RawValue>,
        #[serde(skip_serializing_if = "Option::is_none")]
        status: Option<&'a RawValue>,
        output: Vec<&'a RawValue>,
        #[serde(skip_serializing_if = "Option::is_none")]
        usage: Option<&'a RawValue>,
    }

    fn err_str(e: impl std::fmt::Display) -> String {
        e.to_string()
    }

    fn to_raw<T: Serialize + ?Sized>(v: &T) -> Result<Box<RawValue>, String> {
        serde_json::value::to_raw_value(v).map_err(err_str)
    }

    fn raw(bytes: &[u8]) -> Result<&RawValue, String> {
        serde_json::from_str::<&RawValue>(std::str::from_utf8(bytes).map_err(err_str)?)
            .map_err(err_str)
    }

    fn output_raw(output: &[Block]) -> Result<Vec<&RawValue>, String> {
        output
            .iter()
            .map(|b| match b {
                Block::Native(bytes) | Block::ToolUse { input: bytes, .. } => raw(bytes),
                _ => Err("a Codex response holds only output items".to_owned()),
            })
            .collect()
    }

    fn item(raw: &[u8]) -> Result<ResponseItem, String> {
        serde_json::from_slice(raw).map_err(|e| format!("a Codex output item does not decode: {e}"))
    }

    fn called(item: &ResponseItem) -> Option<(&str, String)> {
        match item {
            ResponseItem::FunctionCall {
                name,
                namespace,
                call_id,
                ..
            }
            | ResponseItem::CustomToolCall {
                name,
                namespace,
                call_id,
                ..
            } => Some((call_id, qualified_tool_name(name, namespace.as_deref()))),
            ResponseItem::ToolSearchCall {
                call_id: Some(call_id),
                execution,
                ..
            } if &**execution == "client" => {
                Some((call_id, qualified_tool_name(TOOL_SEARCH, None)))
            }
            _ => None,
        }
    }

    fn wire(
        output: ToolOutputBody,
        success: bool,
        metadata: Option<Box<RawValue>>,
    ) -> Result<Box<RawValue>, String> {
        to_raw(&ToolOutputWire {
            output,
            success,
            structured_result: None,
            metadata,
            process_trace: None,
        })
    }

    const fn status(success: bool) -> Status {
        if success { Status::Ok } else { Status::Error }
    }

    impl Canonical {
        fn packed(usage: &RawValue) -> Option<Packed> {
            let c: Self = serde_json::from_str(usage.get()).ok()?;
            (serde_json::to_string(&c).ok()? == usage.get()).then(|| {
                let d = c.input_tokens_details.as_ref();
                (
                    c.input_tokens,
                    d.map(|d| d.cached_tokens),
                    d.map(|d| d.cache_write_tokens),
                    c.output_tokens,
                    c.output_tokens_details.as_ref().map(|d| d.reasoning_tokens),
                    c.total_tokens,
                )
            })
        }

        fn unpacked(p: Packed) -> Result<Box<RawValue>, String> {
            let (input_tokens, cached, written, output_tokens, reasoning, total_tokens) = p;
            let input_tokens_details = match (cached, written) {
                (Some(cached_tokens), Some(cache_write_tokens)) => Some(InputDetails {
                    cached_tokens,
                    cache_write_tokens,
                }),
                (None, None) => None,
                _ => {
                    return Err(
                        "a Codex turn envelope's input token details are half written".into(),
                    );
                }
            };
            let output_tokens_details =
                reasoning.map(|reasoning_tokens| OutputDetails { reasoning_tokens });
            to_raw(&Self {
                input_tokens,
                input_tokens_details,
                output_tokens,
                output_tokens_details,
                total_tokens,
            })
        }
    }

    fn keyed(head: &[u8], output: &[Block]) -> Result<Box<RawValue>, String> {
        let head = std::str::from_utf8(head).map_err(err_str)?;
        let fields: Map<String, Value> = serde_json::from_str(head)
            .map_err(|e| format!("a keyed Codex response head does not decode: {e}"))?;
        let output = serde_json::to_string(&output_raw(output)?).map_err(err_str)?;
        let open = head
            .strip_suffix('}')
            .ok_or("a keyed Codex response head is not an object")?;
        let joined = if fields.is_empty() {
            format!("{{\"output\":{output}}}")
        } else {
            format!("{open},\"output\":{output}}}")
        };
        RawValue::from_string(joined).map_err(err_str)
    }

    fn retrieved(read: &Read) -> Result<Vec<u8>, String> {
        let mut bytes = read.id.clone().into_bytes();
        if !nanocode_gatelog::formats::codex_turns_written()
            || mutated(Mutation::TurnEnvelopeDropped)
        {
            return Ok(bytes);
        }
        let packed = read
            .usage
            .as_deref()
            .map(|u| Canonical::packed(u).map_or_else(|| Ok(u.to_owned()), |p| to_raw(&p)))
            .transpose()?;
        let env: Envelope<'_> = (
            read.model.as_deref(),
            read.status.as_deref(),
            packed.as_deref(),
        );
        if env.0.is_none() && env.1.is_none() && env.2.is_none() {
            return Ok(bytes);
        }
        bytes.push(ENVELOPE_AT);
        serde_json::to_writer(&mut bytes, &env).map_err(err_str)?;
        Ok(bytes)
    }

    impl Extract for CodexExtract {
        fn text(&self, block: &Block) -> Option<String> {
            let bytes = match block {
                Block::Native(b) => b,
                Block::Text(t) => return Some(t.clone()),
                _ => return None,
            };
            let ResponseItem::Message {
                role: MessageRole::Assistant,
                content,
                ..
            } = item(bytes).ok()?
            else {
                return None;
            };
            let text: String = content
                .into_iter()
                .filter_map(|p| match p {
                    ContentItem::OutputText { text, .. } if !text.is_empty() => Some(text),
                    _ => None,
                })
                .collect();
            (!text.is_empty()).then_some(text)
        }

        fn blocks(&self, response: &RawValue) -> Result<Extracted, String> {
            let read: Read = serde_json::from_str(response.get())
                .map_err(|e| format!("a Codex response does not decode: {e}"))?;
            let mut cost = 0_u64;
            let mut blocks = Vec::with_capacity(read.output.len() + 1);
            blocks.push(Block::Retrieve(retrieved(&read)?));
            for out in read.output {
                let bytes = out.get().as_bytes();
                let decoded = item(bytes)?;
                cost = cost.saturating_add(crate::client::session::estimate_item_tokens(&decoded));
                blocks.push(
                    match called(&decoded).and_then(|(id, n)| Some((id, self.tool(&n)?))) {
                        Some((id, tool)) => Block::ToolUse {
                            id: id.to_owned(),
                            tool,
                            input: bytes.to_vec(),
                        },
                        None => Block::Native(bytes.to_vec()),
                    },
                );
            }
            Ok(Extracted {
                blocks,
                cost,
                retrievable: self.stored,
            })
        }

        fn response(&self, blocks: &[Block]) -> Result<Box<RawValue>, String> {
            let Some((Block::Retrieve(id), output)) = blocks.split_first() else {
                return Err("a Codex response starts with its response id".to_owned());
            };
            if id.first() == Some(&b'{') {
                return keyed(id, output);
            }
            let (id, env) = match id.iter().position(|&b| b == ENVELOPE_AT) {
                Some(at) => (&id[..at], Some(&id[at + 1..])),
                None => (&id[..], None),
            };
            let id = std::str::from_utf8(id).map_err(err_str)?;
            let (model, status, usage): Envelope<'_> = match env {
                Some(b) => serde_json::from_str(std::str::from_utf8(b).map_err(err_str)?)
                    .map_err(|e| format!("a Codex turn envelope does not decode: {e}"))?,
                None => (None, None, None),
            };
            let usage = match usage {
                Some(u) if u.get().starts_with('[') => {
                    let p = serde_json::from_str(u.get()).map_err(|e| {
                        format!("a Codex turn envelope's usage does not decode: {e}")
                    })?;
                    Some(Canonical::unpacked(p)?)
                }
                Some(u) => Some(u.to_owned()),
                None => None,
            };
            to_raw(&Written {
                id,
                model,
                status,
                output: output_raw(output)?,
                usage: usage.as_deref(),
            })
        }

        fn intended(&self, blocks: &[Block], block: usize) -> Option<Intended> {
            let Block::ToolUse { tool, .. } = blocks.get(block)? else {
                return None;
            };
            let provider = if mutated(Mutation::ExtractUnshifted) {
                block
            } else {
                block.checked_sub(1)?
            };
            Some(Intended {
                tool: self.tools.get(usize::try_from(*tool).ok()?)?.clone(),
                block: u32::try_from(provider).ok()?,
            })
        }

        fn tools(&self) -> Option<&[String]> {
            Some(&self.tools)
        }

        fn unlisted(&self, _id: &str, _tool: &str, input: &[u8]) -> Result<Block, String> {
            Ok(Block::Native(input.to_vec()))
        }

        fn arguments(&self, input: &[u8]) -> Result<Vec<u8>, String> {
            let called: Value = serde_json::from_slice(input)
                .map_err(|e| format!("a Codex function call does not decode: {e}"))?;
            called["arguments"]
                .as_str()
                .or_else(|| called["input"].as_str())
                .map(|a| a.as_bytes().to_vec())
                .ok_or_else(|| "a Codex tool call holds neither arguments nor input".to_owned())
        }

        fn native(&self, blocks: &[Block], block: usize) -> Option<Used> {
            let Block::Native(bytes) = blocks.get(block)? else {
                return None;
            };
            let decoded = item(bytes).ok()?;
            let (id, tool) = called(&decoded)?;
            Some(Used {
                id: id.to_owned(),
                tool,
                block: u32::try_from(block.checked_sub(1)?).ok()?,
            })
        }

        fn result(&self, output: &RawValue) -> Result<(Status, Vec<u8>), String> {
            let read: ToolOutputWire = serde_json::from_str(output.get()).map_err(err_str)?;
            Ok((status(read.success), output.get().as_bytes().to_vec()))
        }

        fn content(&self, output: &RawValue) -> Option<(Status, Vec<u8>)> {
            let read: ToolOutputWire = serde_json::from_str(output.get()).ok()?;
            let ToolOutputBody::Text(text) = read.output else {
                return None;
            };
            let held = status(read.success);
            (self.contained(held, text.as_bytes()).ok()?.get() == output.get())
                .then(|| (held, text.into_bytes()))
        }

        fn contained(&self, status: Status, bytes: &[u8]) -> Result<Box<RawValue>, String> {
            wire(
                ToolOutputBody::Text(std::str::from_utf8(bytes).map_err(err_str)?.to_owned()),
                status != Status::Error,
                None,
            )
        }

        fn recovered(&self, output: &ToolOutput) -> Option<Box<RawValue>> {
            wire(
                output.output.clone(),
                output.success,
                output.metadata.clone(),
            )
            .ok()
        }

        fn failed(&self, text: &str) -> Result<Box<RawValue>, String> {
            wire(ToolOutputBody::Text(text.to_owned()), false, None)
        }

        fn decided(&self, decision: &RawValue) -> Decided {
            match serde_json::from_str::<Map<String, Value>>(decision.get()) {
                Ok(m)
                    if m.len() == 1
                        && m.contains_key(COMPACTING)
                        && !mutated(Mutation::CompactionUnclassified) =>
                {
                    Decided::Compaction
                }
                _ => Decided::Template,
            }
        }

        fn compaction(&self, decision: &RawValue, response: &RawValue) -> Result<Vec<u8>, String> {
            serde_json::to_vec(&(decision, response)).map_err(err_str)
        }

        fn summary(&self, bytes: &[u8]) -> Result<Summarized, String> {
            let (decision, response) = serde_json::from_slice(bytes).map_err(err_str)?;
            Ok(Summarized { decision, response })
        }
    }
}
