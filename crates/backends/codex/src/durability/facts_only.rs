use std::{collections::BTreeMap, sync::Arc};

use nanocode_agent_core::{
    NanocodeError, Result as AgentResult, SteerReceiptStatus, backend::ChildJournal,
};
use nanocode_durability::{
    DurableOwner, DurableSession, EncodedPayload, Error, SharedStore, StepRecovery, agent_error,
    facts::{COMPLETION_REQUEST_PREFIX, Fact, FactLog, Input, InputKind, MOVED, PENDING_AFTER},
};
use nanocode_sync::{Slot, SwapOption};
use serde_json::Value;

use crate::{
    CodexBuilder,
    client::{
        PromptCacheRetention, PromptCacheTtl,
        pricing::ServiceTier,
        responses::ResponseHistory,
        tower::{CodeCall, qualified_tool_name},
    },
    execution::{
        ExecutionAdmission, ExecutionContinuation, ExecutionPolicy, ExecutionStepAdmission,
        InitialSettings,
    },
    session::SessionSnapshot,
    sim::{Mutation, mutated},
};

use super::{
    CodexDecision, CodexFacts, CodexFold, DurableExecution, Policy, Settings,
    fold::{RoundStep, SteerReceipt},
    open_scratch, raw, with_default_session_id,
};

pub(crate) struct FactsOpened {
    pub(crate) policy: Arc<dyn ExecutionPolicy>,
    pub(crate) snapshot: Option<SessionSnapshot>,
    pub(crate) has_started: bool,
    pub(crate) settings: Option<Settings>,
    pub(crate) prompt_cache_retention: Option<PromptCacheRetention>,
    pub(crate) prompt_cache_ttl: Option<PromptCacheTtl>,
}

#[derive(Clone, Copy)]
pub(crate) enum InitialFacts {
    Template,
    InheritedHistory,
}

#[derive(Default)]
struct Resumed {
    snapshot: Option<SessionSnapshot>,
    settings: Option<Settings>,
    prompt_cache_retention: Option<PromptCacheRetention>,
    prompt_cache_ttl: Option<PromptCacheTtl>,
    open: Option<String>,
    logical_turn: (u64, Option<String>),
    round: Option<(String, BTreeMap<String, RoundStep>)>,
    steers: Vec<(String, String, u32)>,
}

pub(super) struct FactsExecution {
    pub(super) journal: DurableExecution,
    pub(super) store: SharedStore,
    pub(super) open: SwapOption<String>,
    pub(super) logical_turn: (u64, Option<String>),
    pub(super) round: SwapOption<BTreeMap<String, RoundStep>>,
    pub(super) pending: Slot<Vec<(String, String, u32)>>,
    pub(super) explicit_prompt_cache_key: Option<String>,
    pub(super) initial_facts: InitialFacts,
}

fn invalid(reason: &str) -> NanocodeError {
    NanocodeError::InvalidCheckpoint(format!("a facts-only Codex session {reason}"))
}

pub(super) fn unset() -> AgentResult<EncodedPayload> {
    EncodedPayload::encode(&Value::Null).map_err(agent_error)
}

fn steer_kind(id: String) -> InputKind {
    InputKind::Steer {
        message_id: Some(id),
    }
}

fn pick_str<'a>(
    m: Mutation,
    primary: Option<&'a str>,
    fallback: Option<&'a str>,
    default: &'a str,
) -> &'a str {
    (!mutated(m))
        .then(|| {
            primary
                .filter(|v| !v.is_empty())
                .or_else(|| fallback.filter(|v| !v.is_empty()))
        })
        .flatten()
        .unwrap_or(default)
}

fn resumed(fold: &CodexFold, state_id: &str) -> AgentResult<Resumed> {
    let history = fold.resumable_history();
    if history.is_empty() {
        return Ok(Resumed::default());
    }
    let open = fold.open_turn().map(str::to_owned);
    let (history, continuation, round) = match fold
        .open_round()
        .filter(|_| open.is_some() && !mutated(Mutation::FactsRoundUnreplayed))
    {
        Some(r) => {
            let model = serde_json::json!({
                "response": {
                    "id": r.id, "status": "completed", "end_turn": null, "output_items": r.output,
                    "usage": null, "time_to_first_event_ns": 0, "time_to_first_output_ns": null,
                },
                "attempt": 0, "connection_generation": 0, "server_reasoning_included": false, "duration_ns": 0,
            })
            .to_string();
            (
                r.history,
                r.continuation,
                Some((model, r.steps.into_iter().collect())),
            )
        }
        None => (history, fold.continuation(), None),
    };
    let template = fold.template().map(|(t, _)| t);
    let model = template
        .and_then(|t| t.get("model"))
        .and_then(Value::as_str)
        .ok_or_else(|| invalid("holds history without its request template"))?;
    let Some((workspace, context)) = fold.context() else {
        if fold.open_round().is_none() && fold.continuation().is_none() {
            return Ok(Resumed::default());
        }
        return Err(invalid("holds history without its canonical context"));
    };
    let rendered = fold.rendered_template().map(|(t, _)| t);
    let lineage_id = pick_str(
        Mutation::FactsSessionIdUnrestored,
        rendered.map(|t| t.session_id()),
        template.and_then(|t| t.get("client_metadata")?.get("session_id")?.as_str()),
        state_id,
    );
    let prompt_cache_key = pick_str(
        Mutation::FactsCacheKeyUnrestored,
        rendered.map(|t| t.prompt_cache_key()),
        template.and_then(|t| t.get("prompt_cache_key")?.as_str()),
        state_id,
    );
    let continuation_policy = (!mutated(Mutation::ResumedContinuationPolicyUnseeded))
        .then(|| {
            let t = rendered?;
            let raw_model = t.model();
            let parsed_model = crate::client::Model::known(raw_model)
                .or_else(|| {
                    raw_model
                        .rsplit_once('/')
                        .and_then(|(_, s)| crate::client::Model::known(s))
                })
                .or_else(|| raw_model.parse::<crate::client::Model>().ok())?;
            let thinking = t
                .reasoning_effort()
                .parse::<crate::client::Thinking>()
                .ok()?;
            let service_tier = match t.service_tier() {
                Some("priority") => match fold.settings().map(|s| s.service_tier) {
                    Some(tier @ (ServiceTier::Fast | ServiceTier::Priority)) => tier,
                    _ => ServiceTier::Priority,
                },
                Some("ultrafast") => ServiceTier::Ultrafast,
                Some("fast") => ServiceTier::Fast,
                _ => ServiceTier::Standard,
            };
            Some(crate::model::run::ContinuationPolicy {
                model: parsed_model,
                thinking,
                service_tier,
                reasoning_effort_updates: t.reasoning_effort_updates(),
            })
        })
        .flatten();
    let prefix = (!fold.prefix().is_empty()).then(|| Arc::from(fold.prefix().to_vec()));
    Ok(Resumed {
        snapshot: Some(
            SessionSnapshot::from_facts(
                model.to_owned(),
                lineage_id.to_owned(),
                prompt_cache_key.to_owned(),
                workspace.to_owned(),
                prefix,
                context.clone(),
                ResponseHistory::new(history),
                fold.client_authored().clone(),
                fold.settings(),
                fold.reasoning().cloned().unwrap_or_default(),
                fold.context_tokens()
                    .filter(|_| !mutated(Mutation::FactsUsageUnrestored)),
            )
            .continuing(continuation.filter(|_| !mutated(Mutation::ContinuationUnrestored)))
            .with_continuation_policy(continuation_policy)
            .with_force_compaction(
                fold.force_compaction() && !mutated(Mutation::FactsOverflowUnrestored),
            ),
        ),
        settings: fold
            .settings()
            .filter(|_| !mutated(Mutation::SettingsUnrestored)),
        prompt_cache_retention: rendered.and_then(|t| t.prompt_cache_retention()),
        prompt_cache_ttl: rendered.and_then(|t| t.prompt_cache_ttl()),
        open,
        logical_turn: fold
            .logical_turn()
            .map_or((0, None), |(t, o)| (t, o.map(str::to_owned))),
        round,
        steers: fold.pending_steers(),
    })
}

async fn opened(
    state: &DurableSession,
    log: Arc<dyn FactLog>,
    explicit_prompt_cache_key: Option<String>,
    initial_facts: InitialFacts,
) -> AgentResult<FactsOpened> {
    let state_id = state.state_id().to_owned();
    let facts = CodexFacts::open(log)?.keeping_only_facts(true);
    let (res, has_started) = facts
        .read({
            let id = state_id.clone();
            move |fold| (resumed(fold, &id), fold.has_started())
        })
        .await?;
    let r = res?;
    let steps = r.round.map(|(model, steps)| {
        facts.replay_model(model);
        steps
    });
    let scratch = open_scratch(state_id.clone()).await?;
    let (owner, _) = scratch.acquire_agent().await.map_err(agent_error)?;
    let mut journal = DurableExecution::ready(owner, scratch, state_id, None);
    journal.facts = Some(facts);
    let policy = FactsExecution {
        journal,
        store: state.shared_store(),
        open: SwapOption::from_pointee(r.open),
        logical_turn: r.logical_turn,
        round: SwapOption::from_pointee(steps),
        pending: Slot::new(Some(r.steers)),
        explicit_prompt_cache_key,
        initial_facts,
    };
    Ok(FactsOpened {
        policy: Arc::new(Policy::Facts(policy)),
        snapshot: r.snapshot,
        has_started,
        settings: r.settings,
        prompt_cache_retention: r.prompt_cache_retention,
        prompt_cache_ttl: r.prompt_cache_ttl,
    })
}

pub(crate) async fn open_child(
    store: SharedStore,
    child: String,
    record: Option<nanocode_durability::SessionRecord>,
    explicit_prompt_cache_key: Option<String>,
    initial_facts: InitialFacts,
) -> AgentResult<(FactsOpened, ChildJournal)> {
    let state = DurableSession::open_shared_described(store, child, None, record)
        .await
        .map_err(agent_error)?;
    let log = state
        .facts()
        .ok_or_else(|| invalid("spawned a child on a store that keeps no facts"))?;
    Ok((
        opened(&state, log, explicit_prompt_cache_key, initial_facts).await?,
        state.child_journal(),
    ))
}

pub(super) async fn keep_only_facts<F>(
    mut builder: CodexBuilder<F>,
    state: &DurableSession,
    log: Arc<dyn FactLog>,
) -> AgentResult<CodexBuilder<F>> {
    let state_id = state.state_id().to_owned();
    let key = builder.explicit_prompt_cache_key().map(str::to_owned);
    builder = with_default_session_id(
        builder
            .child_journal(state.child_journal())
            .inlined_images(),
        &state_id,
    )
    .default_prompt_cache_key(state_id);
    let opened = opened(state, log, key, InitialFacts::Template).await?;
    if !builder.prompt_cache_retention_explicit
        && let Some(r) = opened.prompt_cache_retention
    {
        builder.config.prompt_cache_retention = Some(r);
    }
    if !builder.prompt_cache_ttl_explicit
        && let Some(t) = opened.prompt_cache_ttl
    {
        builder.config.prompt_cache_ttl = Some(t);
    }
    if let Some(snap) = opened.snapshot {
        builder = builder.resume_native_snapshot(snap);
        if let Some(settings) = opened.settings {
            builder = builder.folded_settings(settings);
        }
    }
    Ok(builder.execution_policy(opened.policy))
}

impl FactsExecution {
    pub(super) fn facts(&self) -> &CodexFacts {
        self.journal
            .facts
            .as_ref()
            .expect("facts-only policy holds facts")
    }

    pub(super) async fn commit_initial(
        &self,
        snapshot: Option<SessionSnapshot>,
        settings: InitialSettings,
    ) -> AgentResult<()> {
        let facts = self.facts();
        if facts.read(|fold| fold.template().is_some()).await? {
            return Ok(());
        }
        if matches!(self.initial_facts, InitialFacts::InheritedHistory)
            && !mutated(Mutation::FactsForkSeedSkipped)
        {
            return facts
                .seed_fork(snapshot.ok_or_else(|| invalid("forked without a checkpoint"))?)
                .await;
        }
        let mut tpl = serde_json::Map::new();
        tpl.insert("model".into(), Value::from(settings.model.as_str()));
        tpl.insert(
            "service_tier".into(),
            Value::from(settings.service_tier.as_str()),
        );
        if let Some(key) = self.explicit_prompt_cache_key.as_deref() {
            tpl.insert("prompt_cache_key".into(), Value::from(key));
        }
        let decision = CodexDecision::Template {
            request: serde_json::value::to_raw_value(&tpl).map_err(|e| {
                invalid(&format!(
                    "holds a request template that does not encode: {e}"
                ))
            })?,
            tool_output_tokens: crate::model::run::spawned_tool_output_tokens(settings.model),
        };
        facts
            .commit(crate::model::run::facts::decided_by(
                true,
                &self.journal.state_id,
                decision,
            )?)
            .await
            .map(drop)
    }

    pub(super) async fn admitted(&self, op: String, json: String) -> AgentResult<()> {
        self.journal
            .owner
            .admit_typed::<_, Value, Value>(op, &raw(json)?)
            .await
            .map(drop)
            .map_err(agent_error)
    }

    pub(super) async fn admit(&self, op: String, json: String) -> AgentResult<ExecutionAdmission> {
        self.admitted(op.clone(), json).await?;
        Ok(if self.resumes(&op) {
            ExecutionAdmission::Resume
        } else {
            ExecutionAdmission::Execute
        })
    }

    pub(super) async fn pend(&self, op: &str) -> AgentResult<()> {
        if !self.resumes(op) {
            return Ok(());
        }
        for (id, input, after) in self.pending.take().unwrap_or_default() {
            self.journal
                .owner
                .accept_steer(op.to_owned(), after, &raw(input)?, Some(id))
                .await
                .map_err(agent_error)?;
        }
        Ok(())
    }

    fn resumes(&self, op: &str) -> bool {
        !mutated(Mutation::FactsResumeExecutes)
            && self.open.load_full().is_some_and(|open| *open == op)
    }

    pub(super) fn continuation(&self, op: &str) -> Option<ExecutionContinuation> {
        self.resumes(op).then(|| {
            self.open.store(None);
            ExecutionContinuation {
                state_json: String::new(),
                history: Vec::new(),
                prefix: Vec::new(),
            }
        })
    }

    pub(super) async fn begin_step(
        &self,
        op: String,
        step: String,
        kind: String,
        json: String,
    ) -> AgentResult<ExecutionStepAdmission> {
        match kind.as_str() {
            "model_call" => {
                let admission = match self.facts().take_replay() {
                    Some(model) => ExecutionStepAdmission::Replay(model),
                    None => {
                        self.round.store(None);
                        ExecutionStepAdmission::Execute
                    }
                };
                let o = &self.journal.owner;
                o.admit_step(
                    op.clone(),
                    Vec::new(),
                    step.clone(),
                    kind,
                    unset()?,
                    StepRecovery::Rerun,
                )
                .await
                .map_err(agent_error)?;
                if matches!(admission, ExecutionStepAdmission::Replay(_)) {
                    o.complete_step(op, step, &Value::Null)
                        .await
                        .map_err(agent_error)?;
                }
                Ok(admission)
            }
            "tool_call" => self.tool_step(&json),
            _ => Ok(ExecutionStepAdmission::Execute),
        }
    }

    fn tool_step(&self, json: &str) -> AgentResult<ExecutionStepAdmission> {
        let Some(round) = self.round.load_full() else {
            return Ok(ExecutionStepAdmission::Execute);
        };
        let call: CodeCall = serde_json::from_str(json)
            .map_err(|e| invalid(&format!("began a tool step it cannot read: {e}")))?;
        Ok(match round.get(&call.call_id) {
            Some(RoundStep::Settled { items, success }) => ExecutionStepAdmission::Replay(
                serde_json::json!({
                    "cell": null, "call_id": call.call_id,
                    "tool": qualified_tool_name(&call.name, call.namespace.as_deref()),
                    "success": success, "duration_ns": 0, "work_duration_ns": 0,
                    "metadata": null, "response_items": items,
                })
                .to_string(),
            ),
            Some(RoundStep::Intended)
                if self.facts().reconciles()
                    && !(call.namespace.is_none()
                        && nanocode_gates::cells::replayed(&call.name))
                    && !mutated(Mutation::UndispatchedUnknown) =>
            {
                ExecutionStepAdmission::Execute
            }
            Some(RoundStep::Intended) if !mutated(Mutation::FactsRedispatches) => {
                ExecutionStepAdmission::Interrupted
            }
            _ => ExecutionStepAdmission::Execute,
        })
    }
}

fn same_steer(held: &str, json: &str) -> bool {
    held == json
        || serde_json::from_str::<Value>(held)
            .ok()
            .zip(serde_json::from_str::<Value>(json).ok())
            .is_some_and(|(a, b)| a == b)
}

enum Held {
    Placed(String),
    Unplaced(String),
    Seen,
}

async fn held_steer(facts: &CodexFacts, id: &str) -> AgentResult<Option<Held>> {
    if mutated(Mutation::FactsSteerFoldIgnored) {
        return Ok(None);
    }
    let key = id.to_owned();
    let folded = facts
        .read(move |fold| {
            fold.steer(&key).map(|r| match r {
                SteerReceipt::Placed(i) => Held::Placed(i.to_owned()),
                SteerReceipt::Unplaced(i) => Held::Unplaced(i.to_owned()),
            })
        })
        .await?;
    if folded.is_some() {
        return Ok(folded);
    }
    Ok(facts
        .holds(steer_kind(id.to_owned()))
        .await?
        .then_some(Held::Seen))
}

async fn commit_steer_fact(
    facts: &CodexFacts,
    turn: String,
    id: String,
    json: String,
    after: Option<u32>,
) -> AgentResult<()> {
    let meta = match after {
        Some(a) => serde_json::json!({ PENDING_AFTER: a, MOVED: true }).to_string(),
        None => Value::Null.to_string(),
    };
    facts
        .commit(Fact::Input(Input {
            turn,
            kind: steer_kind(id),
            value: raw(json)?,
            metadata: raw(meta)?,
            hand: None,
            first: None,
            session_id: None,
            item_id: None,
        }))
        .await
        .map(drop)
}

const fn unheld(status: SteerReceiptStatus) -> bool {
    matches!(
        status,
        SteerReceiptStatus::Absent | SteerReceiptStatus::Unknown
    )
}

pub(super) async fn steer_receipt(
    owner: &DurableOwner,
    facts: &CodexFacts,
    id: String,
    json: String,
) -> AgentResult<SteerReceiptStatus> {
    let journal = owner
        .steer_receipt(id.clone(), &raw(json.clone())?)
        .await
        .map_err(agent_error)?;
    if !unheld(journal) {
        return Ok(journal);
    }
    Ok(match held_steer(facts, &id).await? {
        Some(Held::Placed(h) | Held::Unplaced(h)) if same_steer(&h, &json) => {
            SteerReceiptStatus::Accepted
        }
        Some(Held::Seen) => SteerReceiptStatus::Accepted,
        Some(_) => SteerReceiptStatus::Different,
        None => SteerReceiptStatus::Absent,
    })
}

pub(super) async fn carry_steers(
    owner: &DurableOwner,
    facts: &CodexFacts,
    op: String,
    steers: Vec<(String, String)>,
) -> AgentResult<Vec<Option<(u32, u32)>>> {
    let mut carried = Vec::with_capacity(steers.len());
    for (id, json) in steers {
        match held_steer(facts, &id).await? {
            Some(Held::Placed(h) | Held::Unplaced(h)) if !same_steer(&h, &json) => {
                return Err(agent_error(Error::SteerConflict { message_id: id }));
            }
            Some(Held::Placed(_) | Held::Seen) if !mutated(Mutation::FactsPlacedSteerCarried) => {
                carried.push(None);
                continue;
            }
            _ => {}
        }
        let input = raw(json)?;
        let journal = owner
            .steer_receipt(id.clone(), &input)
            .await
            .map_err(agent_error)?;
        let slot = if !unheld(journal) {
            owner
                .carry_steers(op.clone(), &[(id, input.clone(), input)])
                .await
                .map_err(agent_error)?
                .pop()
                .flatten()
        } else {
            owner
                .accept_steer_at(op.clone(), 0, &input, Some(id))
                .await
                .map_err(agent_error)?
        };
        carried.push(slot);
    }
    Ok(carried)
}

pub(super) async fn bind_steer(
    owner: &DurableOwner,
    facts: &CodexFacts,
    op: String,
    idx: u32,
    call_idx: u32,
) -> AgentResult<()> {
    let steer = owner
        .retained_steers(op.clone())
        .await
        .map_err(agent_error)?
        .into_iter()
        .find(|s| s.index == idx);
    owner
        .bind_steer(op.clone(), idx, call_idx)
        .await
        .map_err(agent_error)?;
    let Some((id, input)) = steer.and_then(|s| s.state.message_id.map(|id| (id, s.state.input)))
    else {
        return Ok(());
    };
    let bound = if !facts.reconciles() || id.starts_with(COMPLETION_REQUEST_PREFIX) {
        held_steer(facts, &id).await?.is_some()
    } else {
        facts.holds(steer_kind(id.clone())).await?
    };
    if mutated(Mutation::FactsSteerUnwritten) || bound {
        return Ok(());
    }
    commit_steer_fact(
        facts,
        op,
        id,
        input.json().map_err(agent_error)?.to_owned(),
        None,
    )
    .await
}

pub(super) async fn write_steer(
    facts: &CodexFacts,
    turn: String,
    id: String,
    json: String,
    after: u32,
) -> AgentResult<()> {
    if id.starts_with(COMPLETION_REQUEST_PREFIX) || held_steer(facts, &id).await?.is_some() {
        return Ok(());
    }
    commit_steer_fact(facts, turn, id, json, Some(after)).await
}
