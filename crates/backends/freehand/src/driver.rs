use crate::durability::{FAMILY, FORMAT, FreehandCheckpoint, prompt_messages};
use crate::fold::{FreehandDecision, FreehandFold, StepOut, Synced, Template, ToolOut};
use crate::harness::FreehandHarness;
use crate::machine::{Machine, Ran, adopt, parse_data_url, transcript_path};
use crate::prompts::{
    BASH, BASH_TIMEOUT_SECS, BASH_TIMEOUT_SECS_MAX, EMPTY_REPLIES_MAX, TURNS_MAX, bash_spec,
    system_prompt,
};
use crate::sim::{Mutation, mutated};
use crate::wire::{StepRequest, Wire};
use nanocode_agent_config::configuration::run_failure;
use nanocode_agent_core::{
    Agent, AgentHandle, AgentSessionContext, Capabilities, ClaudeModel, ClaudeTokens, CostStatus,
    EstimatedUsdCost, ExecutionPolicyDisposition, ForkRequest, GeminiTokens, HarnessFamily,
    Lineage, Model, ModelSelection, Mutability, NanocodeError, Persistence, ReportedTurnUsage,
    Result, ServiceTier, SessionCheckpoint, SideAnswer, SpawnOptions, Thinking, TurnResult,
    TurnUsage, UsdAmount,
    backend::{
        BackendFuture, BackendPrompt, BackendPromptRoute, BackendTurn, BackendTurnKey,
        LifecycleBackend,
    },
    estimate_gemini_cost,
    events::{AgentEventKind, AgentEventPublisher, AgentEvents, RunFailure, RunFailureKind},
    input::{Prompt, PromptInput, PromptMessage, UserInput},
};
use nanocode_durability::{
    DurableOwner, EncodedPayload, StoreError, agent_error,
    facts::{
        BlockRef, Decision, DurableFold, EffectResult, Fact, FactLog, Folded, Input, InputKind,
        Intent, IntentTarget, Marker, ModelOut, Outcome, OwnedFact, TurnStatus, commit_fact,
        fold_facts,
    },
};
use nanocode_model_wire::types::{
    CacheRetention, PiContent, PiModelResponse, PiToolCall, PiUsage, ProviderKind,
    UNPARSED_TOOL_ARGUMENTS_KEY, answered_status,
};
use nanocode_sync::future::{Either, select};
use nanocode_sync::{Atom, Signal, Slot};
use nanocode_tool_contracts::ToolContext;
use nanocode_tool_host::deadline::{Deadline, Reminders};
use nanocode_tool_host::runtime::ToolRuntime;
use nanocode_types::events::EventPayload;
use nanocode_types::pricing::try_estimate_for_model;
use nanocode_types::responses::{InputTokenDetails, Usage};
use serde_json::{
    Value, json,
    value::{RawValue, to_raw_value},
};
use std::path::PathBuf;
use std::sync::{
    Arc,
    atomic::{AtomicBool, AtomicU8, AtomicU32, Ordering},
};

const OPEN: u8 = 0;
const CLOSING: u8 = 1;
const STOPPED: u8 = 2;
const START_ATTEMPTS: u32 = 3;
const EVENT_RESULT_BYTES: usize = 64 * 1024;
const NANO_USD_PER_CENT: u64 = 10_000_000;
const MS_PER_TENTH_MINUTE: u64 = 6_000;

pub trait Spend: Send + Sync {
    fn spent(&self) -> Option<UsdAmount>;
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SpendCapReached {
    Exceeded {
        cap: UsdAmount,
        spent: UsdAmount,
        next_step: UsdAmount,
    },
    Unpriced {
        cap: UsdAmount,
        model: String,
    },
}

impl std::fmt::Display for SpendCapReached {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Exceeded {
                cap,
                spent,
                next_step,
            } => write!(
                f,
                "spend cap reached: ${} of ${} is spent and the next step is estimated at ${}",
                spent.decimal(),
                cap.decimal(),
                next_step.decimal()
            ),
            Self::Unpriced { cap, model } => write!(
                f,
                "the ${} spend cap cannot be enforced: {model} has no list price and no payment \
                 events report its cost",
                cap.decimal()
            ),
        }
    }
}

impl std::error::Error for SpendCapReached {}

impl From<SpendCapReached> for NanocodeError {
    fn from(reached: SpendCapReached) -> Self {
        Self::ExecutionPolicy {
            layer: "spend cap",
            disposition: ExecutionPolicyDisposition::Fatal,
            source: Arc::new(reached),
        }
    }
}

pub(crate) const fn input_tokens(u: &PiUsage) -> u64 {
    u.input_tokens
        .saturating_add(u.cached_input_tokens)
        .saturating_add(u.cache_write_input_tokens)
}

#[must_use]
pub fn list_price(model: &str, u: &PiUsage, retention: CacheRetention) -> Option<UsdAmount> {
    let name = model.rsplit('/').next().unwrap_or(model);
    if let Ok(claude) = name.replace('.', "-").parse::<ClaudeModel>() {
        let (short, long) = match retention {
            CacheRetention::Long => (0, u.cache_write_input_tokens),
            CacheRetention::None | CacheRetention::Short => (u.cache_write_input_tokens, 0),
        };
        let tokens = ClaudeTokens {
            input_tokens: u.input_tokens,
            cache_read_input_tokens: u.cached_input_tokens,
            cache_write_5m_input_tokens: short,
            cache_write_1h_input_tokens: long,
            output_tokens: u.output_tokens,
        };
        return claude.estimate_cost(tokens, false).map(|c| c.amount());
    }
    let total_in = input_tokens(u);
    let gemini = GeminiTokens {
        input_tokens: total_in,
        cached_input_tokens: u.cached_input_tokens,
        output_tokens: u.output_tokens,
    };
    if let Some(c) = estimate_gemini_cost(name, gemini) {
        return Some(c.amount());
    }
    let reported = Usage {
        input_tokens: total_in,
        input_tokens_details: Some(InputTokenDetails {
            cached_tokens: u.cached_input_tokens,
            cache_write_tokens: u.cache_write_input_tokens,
        }),
        output_tokens: u.output_tokens,
        ..Usage::default()
    };
    try_estimate_for_model(&reported, Model::known(name)?, ServiceTier::Standard)
        .map(|c| c.amount())
}

fn grouped(value: u64) -> String {
    let s = value.to_string();
    let mut out = String::with_capacity(s.len() + s.len() / 3);
    for (i, d) in s.chars().enumerate() {
        if i > 0 && (s.len() - i).is_multiple_of(3) {
            out.push(',');
        }
        out.push(d);
    }
    out
}

fn status_line(fold: &FreehandFold, window: Option<u64>, now_ms: u64) -> String {
    let win = window.map_or_else(String::new, |w| format!(" / {}", grouped(w)));
    let cost = if fold.unpriced {
        String::new()
    } else {
        let cents = fold.spent_nano_usd.saturating_add(NANO_USD_PER_CENT / 2) / NANO_USD_PER_CENT;
        format!(" | ${}.{:02}", cents / 100, cents % 100)
    };
    let tenths = now_ms
        .saturating_sub(fold.started_unix_ms.unwrap_or(now_ms))
        .saturating_add(MS_PER_TENTH_MINUTE / 2)
        / MS_PER_TENTH_MINUTE;
    format!(
        "[harness] turn {} | context {}{win} tokens | total in {} (cached {}) out {}{cost} | {}.{} min elapsed",
        fold.turn,
        grouped(fold.context_tokens),
        grouped(input_tokens(&fold.usage)),
        grouped(fold.usage.cached_input_tokens),
        grouped(fold.usage.output_tokens),
        tenths / 10,
        tenths % 10,
    )
}

#[derive(Clone)]
struct ActiveTurn {
    key: u64,
    cancel: Arc<Signal>,
}

#[derive(Clone)]
enum Queued {
    Steer { id: Option<String>, prompt: Prompt },
    Note(String),
    Thinking(Thinking),
}

struct Session {
    folded: Folded<FreehandFold>,
    log: Option<Arc<dyn FactLog>>,
}

struct Inner {
    h: FreehandHarness,
    session_id: String,
    lineage: Lineage,
    workspace: PathBuf,
    directory: String,
    model: ModelSelection,
    wire: Wire,
    runtime: ToolRuntime,
    handle: AgentHandle,
    durable: Option<Arc<DurableOwner>>,
    life: AtomicU8,
    busy: AtomicBool,
    thinking: Atom<Thinking>,
    active: Atom<Option<ActiveTurn>>,
    queue: Atom<Vec<Queued>>,
    published: Atom<Arc<FreehandFold>>,
    session: Slot<Session>,
    model_calls: AtomicU32,
    deadline: Option<Reminders>,
}

#[derive(Clone)]
pub(crate) struct Driver(Arc<Inner>);

impl Driver {
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn new(
        h: FreehandHarness,
        session_id: String,
        lineage: Lineage,
        workspace: PathBuf,
        directory: String,
        model: ModelSelection,
        wire: Wire,
        runtime: ToolRuntime,
        handle: AgentHandle,
        durable: Option<Arc<DurableOwner>>,
        thinking: Thinking,
        deadline: Option<Deadline>,
        log: Option<Arc<dyn FactLog>>,
        folded: Folded<FreehandFold>,
    ) -> Self {
        Self(Arc::new(Inner {
            h,
            session_id,
            lineage,
            workspace,
            directory,
            model,
            wire,
            runtime,
            handle,
            durable,
            life: AtomicU8::new(OPEN),
            busy: AtomicBool::new(false),
            thinking: Atom::new(thinking),
            active: Atom::new(None),
            queue: Atom::new(Vec::new()),
            published: Atom::new(Arc::new(folded.state().clone())),
            session: Slot::new(Some(Session { folded, log })),
            model_calls: AtomicU32::new(0),
            deadline: deadline.map(Reminders::new),
        }))
    }

    fn steerable(&self, key: Option<&BackendTurnKey>) -> bool {
        self.0.active.read(|a| {
            a.as_ref()
                .is_some_and(|a| !a.cancel.is_fired() && key.is_none_or(|k| a.key == k.0))
        })
    }

    fn queue(&self, item: Queued) {
        self.0.queue.update(|q| q.push(item.clone()));
    }

    fn steer_inner(
        &self,
        key: BackendTurnKey,
        id: Option<String>,
        prompt: Prompt,
    ) -> BackendFuture<Result<()>> {
        let d = self.clone();
        Box::pin(async move {
            if !d.steerable(Some(&key)) {
                return Err(NanocodeError::TurnNotSteerable);
            }
            d.queue(Queued::Steer { id, prompt });
            Ok(())
        })
    }

    fn cancel_key(&self, key: Option<u64>) {
        self.0.active.read(|a| {
            if let Some(a) = a.as_ref().filter(|a| key.is_none_or(|k| a.key == k)) {
                a.cancel.fire();
            }
        });
    }

    fn ctx(&self) -> AgentSessionContext {
        AgentSessionContext::from_backend(
            self.0.workspace.to_string_lossy().into_owned(),
            Vec::new(),
        )
    }
}

fn ready<T: Send + 'static>(result: Result<T>) -> BackendFuture<Result<T>> {
    Box::pin(async move { result })
}

pub(crate) fn unsupported<T: Send + 'static>(capability: &'static str) -> BackendFuture<Result<T>> {
    ready(Err(NanocodeError::UnsupportedCapability { capability }))
}

impl LifecycleBackend for Driver {
    fn harness_family(&self) -> HarnessFamily {
        HarnessFamily::new(FAMILY)
    }

    fn capabilities(&self) -> Capabilities {
        let mut caps = Capabilities::NONE;
        caps.checkpoint = true;
        caps.resume = self.0.durable.is_some();
        caps.steering = true;
        caps.identified_steering = true;
        caps.developer_messages = true;
        caps.thinking = Mutability::BetweenTurns;
        caps
    }

    fn persistence(&self) -> Option<Persistence> {
        self.0
            .durable
            .as_ref()
            .map(|_| Persistence::durable(self.0.session_id.clone()))
    }

    fn submit(&self, prompt: BackendPrompt) -> BackendFuture<Result<BackendTurn>> {
        let inner = Arc::clone(&self.0);
        Box::pin(async move { inner.start(prompt) })
    }

    fn route(&self, prompt: BackendPrompt) -> BackendFuture<Result<BackendPromptRoute>> {
        let d = self.clone();
        Box::pin(async move {
            if d.0.life() != OPEN {
                return Err(NanocodeError::AgentStopped);
            }
            if d.steerable(None) {
                d.queue(Queued::Steer {
                    id: prompt.request_id,
                    prompt: prompt.prompt,
                });
                return Ok(BackendPromptRoute::Steered);
            }
            let begun = prompt.begun.clone();
            let turn = d.0.start(prompt)?;
            if let Some(begun) = begun {
                begun().await?;
            }
            Ok(BackendPromptRoute::Started(turn))
        })
    }

    fn steer(&self, key: BackendTurnKey, prompt: Prompt) -> BackendFuture<Result<()>> {
        self.steer_inner(key, None, prompt)
    }

    fn steer_with_id(
        &self,
        key: BackendTurnKey,
        id: String,
        prompt: Prompt,
    ) -> BackendFuture<Result<()>> {
        self.steer_inner(key, Some(id), prompt)
    }

    fn withdraw_steer(&self, _key: BackendTurnKey, id: String) -> BackendFuture<Result<bool>> {
        let ok = self.0.queue.update(|q| {
            let n = q.len();
            q.retain(|item| !matches!(item, Queued::Steer { id: Some(k), .. } if *k == id));
            q.len() != n
        });
        ready(Ok(ok))
    }

    fn cancel(&self, key: BackendTurnKey) -> BackendFuture<Result<()>> {
        self.cancel_key(Some(key.0));
        ready(Ok(()))
    }

    fn cancel_active(&self) -> BackendFuture<Result<()>> {
        self.cancel_key(None);
        ready(Ok(()))
    }

    fn set_harness_model(&self, model: ModelSelection) -> BackendFuture<Result<()>> {
        ready(if model == self.0.model {
            Ok(())
        } else {
            Err(NanocodeError::InvalidRequest(
                "the model is fixed for this freehand session; start a new session to change models".into(),
            ))
        })
    }

    fn set_thinking(&self, thinking: Thinking) -> BackendFuture<Result<()>> {
        let d = self.clone();
        Box::pin(async move {
            d.0.thinking.set(thinking);
            if !d
                .0
                .decide_idle(FreehandDecision::Settings { thinking })
                .await?
            {
                d.queue(Queued::Thinking(thinking));
            }
            Ok(())
        })
    }

    fn set_fast_mode(&self, _enabled: bool) -> BackendFuture<Result<()>> {
        ready(Ok(()))
    }

    fn set_auto_compact_token_limit(&self, _limit: Option<u64>) -> BackendFuture<Result<()>> {
        unsupported("compaction")
    }

    fn compact(&self) -> BackendFuture<Result<()>> {
        unsupported("compaction")
    }

    fn compact_with(&self, _instructions: String) -> BackendFuture<Result<()>> {
        unsupported("compaction")
    }

    fn generate_title_with_model(
        &self,
        content: String,
        model: ModelSelection,
    ) -> BackendFuture<Result<Option<String>>> {
        let inner = Arc::clone(&self.0);
        Box::pin(async move { inner.title(&content, &model, CacheRetention::None).await })
    }

    fn side_question(&self, _question: String) -> BackendFuture<Result<SideAnswer>> {
        unsupported("side_question")
    }

    fn transcript(&self) -> BackendFuture<Result<Vec<PromptMessage>>> {
        ready(Ok(self.0.published.read(|s| prompt_messages(s))))
    }

    fn append_developer_message(&self, text: String) -> BackendFuture<Result<AgentSessionContext>> {
        let d = self.clone();
        Box::pin(async move {
            let items = vec![d.0.wire.note(&text)];
            if !d
                .0
                .decide_idle(FreehandDecision::Appended { items })
                .await?
            {
                d.queue(Queued::Note(text));
            }
            Ok(d.ctx())
        })
    }

    fn context(&self) -> BackendFuture<Result<AgentSessionContext>> {
        ready(Ok(self.ctx()))
    }

    fn checkpoint(&self) -> BackendFuture<Result<SessionCheckpoint>> {
        ready(Ok(self.0.checkpoint()))
    }

    fn spawn(&self, options: SpawnOptions) -> BackendFuture<Result<(Agent, AgentEvents)>> {
        let h = self.0.handle.clone();
        Box::pin(async move { h.spawn_with(options).await })
    }

    fn fork(&self, request: ForkRequest) -> BackendFuture<Result<(Agent, AgentEvents)>> {
        let h = self.0.handle.clone();
        Box::pin(async move { h.fork(request).await })
    }

    fn flush(&self) -> BackendFuture<Result<()>> {
        let inner = Arc::clone(&self.0);
        Box::pin(async move { inner.persist().await })
    }

    fn shutdown(&self) -> BackendFuture<Result<()>> {
        let d = self.clone();
        Box::pin(async move {
            d.0.life.store(CLOSING, Ordering::Release);
            d.cancel_key(None);
            let res = d.0.persist().await;
            d.0.life.store(STOPPED, Ordering::Release);
            res
        })
    }

    fn is_stopped(&self) -> bool {
        self.0.life() == STOPPED
    }
}

struct Turn<'a> {
    prompt: &'a BackendPrompt,
    request_id: String,
    turn_id: String,
    cancel: &'a Signal,
    steers: u64,
    usage: PiUsage,
    cost_nano_usd: Option<u64>,
    notes: Vec<String>,
    begun: bool,
}

enum Stepped {
    Tools(PiModelResponse, u64),
    Reply(String),
    Cut,
    Empty,
}

struct Edit(
    std::result::Result<Vec<Value>, String>,
    String,
    usize,
    usize,
);

struct Done {
    text: String,
    is_error: bool,
    synced: Option<Synced>,
    edit: Option<Edit>,
}

impl Done {
    const fn failed(text: String) -> Self {
        Self {
            text,
            is_error: true,
            synced: None,
            edit: None,
        }
    }
}

fn raw(value: &impl serde::Serialize) -> Result<Box<RawValue>> {
    to_raw_value(value).map_err(NanocodeError::ExecutionPayload)
}

fn store_err(e: StoreError) -> NanocodeError {
    agent_error(e.into())
}

impl Session {
    const fn state(&self) -> &FreehandFold {
        self.folded.state()
    }

    async fn record(&mut self, fact: OwnedFact<FreehandDecision>) -> Result<u64> {
        let Some(log) = self.log.clone() else {
            let seq = self.state().turn;
            self.folded
                .state_mut()
                .apply(seq, fact.seen())
                .map_err(|e| store_err(e.into()))?;
            return Ok(seq);
        };
        let reload = || async {
            fold_facts::<FreehandFold>(log.as_ref())
                .await
                .map_err(store_err)
        };
        let folded = std::mem::take(&mut self.folded);
        let res = match commit_fact(log.as_ref(), folded, fact.clone()).await {
            Err(StoreError::NotCommitted(_)) => {
                commit_fact(log.as_ref(), reload().await?, fact).await
            }
            other => other,
        };
        match res {
            Ok((folded, seq)) => {
                self.folded = folded;
                Ok(seq)
            }
            Err(err) => {
                self.folded = reload().await?;
                Err(store_err(err))
            }
        }
    }

    async fn decide(&mut self, d: FreehandDecision) -> Result<u64> {
        self.record(Fact::Decision(Decision::Backend(d))).await
    }

    async fn append(&mut self, items: Vec<Value>) -> Result<()> {
        self.decide(FreehandDecision::Appended { items })
            .await
            .map(drop)
    }

    async fn settle_calls(&mut self, text: &str) -> Result<usize> {
        let open = self.state().open_calls.clone();
        for call in &open {
            self.answer(call, text.to_owned(), true, None, 0, 0).await?;
        }
        Ok(open.len())
    }

    async fn answer(
        &mut self,
        call: &PiToolCall,
        text: String,
        is_error: bool,
        synced: Option<Synced>,
        spent_nano_usd: u64,
        duration_ns: u64,
    ) -> Result<()> {
        let output = raw(&ToolOut {
            tool_name: call.name.clone(),
            content: vec![PiContent::Text { text }],
            is_error,
            success: !is_error,
            synced,
            spent_nano_usd,
        })?;
        self.record(Fact::EffectResult(EffectResult {
            call_id: call.id.clone(),
            output,
            duration_ns: Some(duration_ns),
            status: Some(if is_error { "failed" } else { "completed" }.into()),
            tool: Some(call.name.clone()),
            structured_result: None,
        }))
        .await
        .map(drop)
    }
}

fn emit(events: &AgentEventPublisher, kind: AgentEventKind, payload: &Value) {
    if let Ok(encoded) = EventPayload::encode(payload) {
        drop(events.publish_next(kind, encoded));
    }
}

fn elapsed_ns(started: nanocode_platform::Instant) -> u64 {
    u64::try_from(nanocode_platform::elapsed(started).as_nanos()).unwrap_or(u64::MAX)
}

fn prompt_content(prompt: &Prompt) -> Vec<PiContent> {
    match &prompt.instruction {
        PromptInput::Text(t) => vec![PiContent::Text { text: t.clone() }],
        PromptInput::Content(items) => items
            .iter()
            .filter_map(|item| match item {
                UserInput::Text { text } => Some(PiContent::Text { text: text.clone() }),
                UserInput::Image { image_url, .. } => {
                    let (m, d) = parse_data_url(image_url)?;
                    Some(PiContent::Image {
                        mime_type: m.to_owned(),
                        data: d.to_owned(),
                    })
                }
                UserInput::File {
                    file_data,
                    filename,
                } => Some(PiContent::from_file_data(file_data, filename.as_deref())),
                _ => None,
            })
            .collect(),
    }
}

fn bash_call(call: &PiToolCall) -> std::result::Result<(String, u64), String> {
    if call.name != BASH {
        return Err(format!("unknown tool {}", call.name));
    }
    if let Some(u) = call.arguments.get(UNPARSED_TOOL_ARGUMENTS_KEY) {
        let reason = u
            .get("error")
            .and_then(Value::as_str)
            .unwrap_or("not an object");
        return Err(format!("bash: arguments are not valid JSON ({reason})"));
    }
    let Some(cmd) = call.arguments.get("command").and_then(Value::as_str) else {
        let got: String = call.arguments.to_string().chars().take(500).collect();
        return Err(format!(
            "bash: missing or invalid argument(s) command; nothing was run. Received: {got}"
        ));
    };
    let timeout = match call.arguments.get("timeout_s").filter(|v| !v.is_null()) {
        None => BASH_TIMEOUT_SECS,
        Some(t) => {
            let secs = t
                .as_f64()
                .or_else(|| t.as_str()?.trim().parse::<u64>().ok().map(|s| s as f64))
                .ok_or("bash: timeout_s must be a number of seconds; nothing was run")?;
            if !(1.0..=BASH_TIMEOUT_SECS_MAX as f64).contains(&secs) {
                return Err(format!(
                    "bash: timeout_s must be between 1 and {BASH_TIMEOUT_SECS_MAX} seconds, got {t}; the command was not run"
                ));
            }
            secs as u64
        }
    };
    Ok((cmd.to_owned(), timeout))
}

async fn unless_cancelled<T>(cancel: &Signal, work: impl Future<Output = T>) -> Result<T> {
    match select(Box::pin(work), Box::pin(cancel.wait())).await {
        Either::Left((done, _)) => Ok(done),
        Either::Right(((), _)) => Err(NanocodeError::TurnCancelled),
    }
}

fn cut_off(res: &PiModelResponse) -> bool {
    res.stop_reason
        .as_deref()
        .is_some_and(|r| ["max_tokens", "MAX_TOKENS", "incomplete"].contains(&r))
}

impl Turn<'_> {
    fn spent(&mut self, cost: Option<u64>) {
        self.cost_nano_usd = self
            .cost_nano_usd
            .zip(cost)
            .map(|(t, c)| t.saturating_add(c));
    }

    fn usage(&self, reported: bool) -> TurnUsage {
        let z = UsdAmount::default();
        let estimated_cost = self.cost_nano_usd.map(|n| {
            EstimatedUsdCost::new(UsdAmount::from_nano_usd(n), z, z, z, ServiceTier::Standard)
        });
        let cost_status = match (&estimated_cost, reported) {
            (None, _) => CostStatus::Unpriced,
            (Some(_), true) => CostStatus::ReportedByProvider,
            (Some(_), false) => CostStatus::EstimatedFromUsage,
        };
        TurnUsage::from_reported(ReportedTurnUsage {
            input_tokens: self.usage.input_tokens,
            cached_input_tokens: self.usage.cached_input_tokens,
            cache_write_input_tokens: self.usage.cache_write_input_tokens,
            output_tokens: self.usage.output_tokens,
            reasoning_output_tokens: self.usage.reasoning_output_tokens,
            total_tokens: self.usage.context_tokens(),
            estimated_cost,
            cost_status,
        })
    }
}

impl Inner {
    fn life(&self) -> u8 {
        self.life.load(Ordering::Acquire)
    }

    fn stopping(&self, cancel: &Signal) -> bool {
        cancel.is_fired() || self.life() != OPEN
    }

    fn spent_now(&self) -> Option<u64> {
        self.h
            .spend
            .as_ref()
            .and_then(|s| s.spent())
            .map(UsdAmount::nano_usd)
    }

    fn checkpoint(&self) -> SessionCheckpoint {
        SessionCheckpoint::native(
            self.session_id.clone(),
            self.model.clone(),
            *self.thinking.get(),
            self.lineage.clone(),
            self.session_id.clone(),
            None,
            true,
            self.checkpoint_value(),
        )
    }

    fn checkpoint_value(&self) -> Value {
        serde_json::to_value(FreehandCheckpoint {
            format: FORMAT.into(),
            model: self.model.as_str().to_owned(),
            thinking: *self.thinking.get(),
            state: self.published.read(|s| (**s).clone()),
        })
        .unwrap_or_else(|e| unreachable!("a freehand checkpoint encodes: {e}"))
    }

    async fn persist(&self) -> Result<()> {
        let Some(durable) = &self.durable else {
            return Ok(());
        };
        let encoded = EncodedPayload::encode(&self.checkpoint_value()).map_err(agent_error)?;
        durable
            .commit_checkpoint(encoded)
            .await
            .map_err(agent_error)
    }

    async fn publish(&self, session: &Session) -> Result<()> {
        self.published.set(Arc::new(session.state().clone()));
        self.persist().await
    }

    async fn decide_idle(&self, decision: FreehandDecision) -> Result<bool> {
        if self.busy.swap(true, Ordering::AcqRel) {
            return Ok(false);
        }
        let Some(mut session) = self.session.take() else {
            self.busy.store(false, Ordering::Release);
            return Ok(false);
        };
        let decided = if session.log.is_none() {
            session.decide(decision).await.map(drop)
        } else {
            async {
                let turn = format!("idle-{}", nanocode_platform::uuid_v7());
                session
                    .record(Fact::Input(Input {
                        turn: turn.clone(),
                        kind: InputKind::Harness,
                        value: raw(&Value::Null)?,
                        metadata: raw(&Value::Null)?,
                        hand: None,
                        first: None,
                        session_id: None,
                        item_id: None,
                    }))
                    .await?;
                let last = session.decide(decision).await?;
                session
                    .record(Fact::Marker(Marker::Status {
                        turn,
                        status: TurnStatus::Finished {
                            last,
                            outcome: Outcome::Completed,
                            result: raw(&Value::Null)?,
                            cost_usd: None,
                        },
                    }))
                    .await
                    .map(drop)
            }
            .await
        };
        let published = self.publish(&session).await;
        self.session.put(session);
        self.busy.store(false, Ordering::Release);
        decided.and(published).map(|()| true)
    }

    fn accepted(&self, turn: &Turn<'_>, item: &str, kind: &str, id: Option<&str>, prompt: &Prompt) {
        emit(
            &turn.prompt.events,
            AgentEventKind::InputAccepted,
            &json!({
                "session_id": self.session_id,
                "turn_id": turn.turn_id,
                "item_id": format!("{}:{item}", turn.turn_id),
                "kind": kind,
                "request_id": id,
                "input": prompt.instruction,
            }),
        );
    }

    fn steered(&self, turn: &mut Turn<'_>, id: Option<&str>, prompt: &Prompt) {
        let index = turn.steers;
        turn.steers += 1;
        let item = id.map_or_else(|| index.to_string(), str::to_owned);
        self.accepted(turn, &format!("steer:{item}"), "steer", id, prompt);
        emit(
            &turn.prompt.events,
            AgentEventKind::RunSteered,
            &json!({ "steer_index": index, "message_id": id }),
        );
    }

    fn payload(&self, extra: Value) -> Value {
        let mut p = json!({
            "model": self.model.as_str(),
            "transport": self.wire.protocol.transport_label(),
            "orchestration": FAMILY,
        });
        if let (Some(p), Value::Object(extra)) = (p.as_object_mut(), extra) {
            p.extend(extra);
        }
        p
    }

    async fn run(
        self: Arc<Self>,
        prompt: BackendPrompt,
        cancel: Arc<Signal>,
    ) -> Result<TurnResult> {
        let started = nanocode_platform::now();
        let events = prompt.events.clone();
        let turn_id = events.turn_id().unwrap_or(events.request_id()).to_owned();
        self.model_calls.store(0, Ordering::Release);
        let mut turn = Turn {
            prompt: &prompt,
            request_id: prompt.request_id.clone().unwrap_or_default(),
            turn_id,
            cancel: &cancel,
            steers: 0,
            usage: PiUsage::default(),
            cost_nano_usd: Some(0),
            notes: Vec::new(),
            begun: false,
        };
        let outcome = match self.session.take() {
            Some(mut session) => {
                let outcome = self.turn(&mut session, &mut turn).await;
                let closed = async {
                    let interrupted = turn.begun
                        && self.life() == OPEN
                        && matches!(outcome, Err(NanocodeError::TurnCancelled));
                    if interrupted {
                        session
                            .settle_calls("[interrupted by the user before this finished]")
                            .await?;
                        session
                            .append(vec![
                                self.wire
                                    .note("[harness] the user interrupted your previous turn."),
                            ])
                            .await?;
                    }
                    if interrupted || outcome.is_ok() {
                        session
                            .decide(FreehandDecision::TurnFinished {
                                request_id: turn.request_id.clone(),
                            })
                            .await?;
                    }
                    self.publish(&session).await
                }
                .await;
                self.session.put(session);
                outcome.and_then(|res| closed.map(|()| res))
            }
            None => Err(NanocodeError::AgentStopped),
        };
        self.active.set(None);
        self.busy.store(false, Ordering::Release);
        let duration_ns = elapsed_ns(started);
        let usage = turn.usage(self.spent_now().is_some());
        match &outcome {
            Ok(res) => emit(
                &events,
                AgentEventKind::RunCompleted,
                &self.payload(json!({
                    "status": "completed",
                    "duration_ns": duration_ns,
                    "final_message": res.final_message,
                    "estimated_cost": usage.estimated_cost(),
                })),
            ),
            Err(err) => {
                let status = if matches!(
                    err,
                    NanocodeError::TurnCancelled | NanocodeError::TurnStopped
                ) {
                    "cancelled"
                } else {
                    "failed"
                };
                let failure = answered_status(err).map_or_else(
                    || run_failure(err),
                    |s| RunFailure::new(RunFailureKind::from_http_status(s)),
                );
                let cap = match err {
                    NanocodeError::ExecutionPolicy { source, .. } => {
                        source.downcast_ref::<SpendCapReached>().map(|r| match r {
                            SpendCapReached::Exceeded {
                                cap,
                                spent,
                                next_step,
                            } => json!({
                                "reached": "exceeded", "cap_usd": cap.as_f64(),
                                "spent_usd": spent.as_f64(), "next_step_usd": next_step.as_f64(),
                            }),
                            SpendCapReached::Unpriced { cap, model } => json!({
                                "reached": "unpriced", "cap_usd": cap.as_f64(), "model": model,
                            }),
                        })
                    }
                    _ => None,
                };
                emit(
                    &events,
                    AgentEventKind::RunError,
                    &json!({ "message": err.to_string() }),
                );
                emit(
                    &events,
                    AgentEventKind::RunFailed,
                    &self.payload(json!({
                        "status": status,
                        "failure": failure,
                        "duration_ns": duration_ns,
                        "estimated_cost": usage.estimated_cost(),
                        "spend_cap": cap,
                    })),
                );
            }
        }
        outcome
    }

    async fn begin(&self, session: &mut Session, turn: &mut Turn<'_>) -> Result<Option<String>> {
        if session.state().template.is_none() {
            let wire = self.wire.clone();
            let sp = system_prompt(
                &transcript_path(&self.directory),
                wire.image_part(),
                self.h.instructions.as_deref(),
            );
            session
                .decide(FreehandDecision::Template(Template {
                    system_prompt: sp,
                    wire,
                }))
                .await?;
        }
        let resuming = turn.prompt.request_id.is_some()
            && session.state().active_turn.as_deref() == Some(turn.request_id.as_str());
        if self.stopping(turn.cancel) {
            return Err(NanocodeError::TurnCancelled);
        }
        let items = (!resuming).then(|| {
            let p = turn.prompt;
            self.accepted(turn, "prompt", "prompt", p.request_id.as_deref(), &p.prompt);
            let mut items = self.wire.user(prompt_content(&p.prompt));
            for (id, steer) in &p.carried_steers {
                self.steered(turn, Some(id), steer);
                items.extend(self.wire.user(prompt_content(steer)));
            }
            items
        });
        let thinking = *self.thinking.get();
        emit(
            &turn.prompt.events,
            AgentEventKind::RunStarted,
            &self.payload(json!({
                "effort": thinking.as_str(),
                "reasoning_mode": if thinking == Thinking::None { "disabled" } else { "standard" },
            })),
        );
        let unanswered = if mutated(Mutation::OpenCallUnsettled) {
            0
        } else {
            session.settle_calls("[harness] this tool call has no result: the agent process stopped before it returned").await?
        };
        if unanswered > 0 {
            turn.notes.push(format!(
                "[harness] {unanswered} tool call(s) had no result because the agent process stopped before \
                 they returned; each got an error result. Re-run them if still needed."
            ));
        }
        if session.state().metered_turn < session.state().turn {
            self.meter(session, turn).await?;
        }
        turn.begun = true;
        let Some(items) = items else {
            return Ok(session.state().reply.clone());
        };
        session
            .decide(FreehandDecision::TurnStarted {
                request_id: turn.request_id.clone(),
                items,
                at_unix_ms: nanocode_platform::unix_millis(),
            })
            .await?;
        Ok(None)
    }

    async fn turn(&self, session: &mut Session, turn: &mut Turn<'_>) -> Result<TurnResult> {
        let replied = |t: &Turn<'_>, msg| TurnResult {
            request_id: t.prompt.request_id.clone(),
            turn_id: Some(t.turn_id.clone()),
            final_message: msg,
            usage: Some(t.usage(self.spent_now().is_some())),
            boundary: None,
        };
        if let Some(reply) = self.begin(session, turn).await? {
            return Ok(replied(turn, reply));
        }
        let mut empty_replies = 0;
        for _ in 0..TURNS_MAX {
            if self.stopping(turn.cancel) {
                return Err(NanocodeError::TurnCancelled);
            }
            self.drain(session, turn).await?;
            if let Some(cap) = self.h.spend_cap {
                let s = session.state();
                if s.unpriced {
                    return Err(SpendCapReached::Unpriced {
                        cap,
                        model: self.model.as_str().to_owned(),
                    }
                    .into());
                }
                let spent = UsdAmount::from_nano_usd(s.spent_nano_usd);
                let next_step = UsdAmount::from_nano_usd(s.last_step_nano_usd);
                if (spent >= cap || spent.saturating_add(next_step) > cap)
                    && !mutated(Mutation::SpendCapIgnored)
                {
                    return Err(SpendCapReached::Exceeded {
                        cap,
                        spent,
                        next_step,
                    }
                    .into());
                }
            }
            let (before, started) = (self.spent_now(), nanocode_platform::now());
            let response = match self.step(session, turn).await {
                Err(err) if session.state().before_edit.is_some() => {
                    self.reject_edit(session, turn, err).await?;
                    continue;
                }
                res => res?,
            };
            let reply = match self
                .stepped(session, turn, response, before, elapsed_ns(started))
                .await?
            {
                Stepped::Empty => {
                    empty_replies += 1;
                    if empty_replies >= EMPTY_REPLIES_MAX {
                        return Err(NanocodeError::MalformedResponse {
                            detail: "the model returned no assistant text or tool calls in 3 consecutive responses",
                        });
                    }
                    continue;
                }
                Stepped::Tools(res, seq) => {
                    self.tools(session, turn, &res, seq).await?;
                    None
                }
                Stepped::Cut => None,
                Stepped::Reply(r) => Some(r),
            };
            empty_replies = 0;
            self.meter(session, turn).await?;
            if let Some(reply) = reply
                && self.queue.read(Vec::is_empty)
            {
                return Ok(replied(turn, reply));
            }
        }
        Err(NanocodeError::InvalidRequest(format!(
            "max_turns={TURNS_MAX} reached"
        )))
    }

    async fn drain(&self, session: &mut Session, turn: &mut Turn<'_>) -> Result<()> {
        let mut items = Vec::new();
        for queued in self.queue.update(std::mem::take) {
            match queued {
                Queued::Steer { id, prompt } => {
                    self.steered(turn, id.as_deref(), &prompt);
                    items.extend(self.wire.user(prompt_content(&prompt)));
                }
                Queued::Note(text) => items.push(self.wire.note(&text)),
                Queued::Thinking(thinking) => {
                    session
                        .decide(FreehandDecision::Settings { thinking })
                        .await?;
                }
            }
        }
        if let Some(notice) = self.deadline.as_ref().and_then(Reminders::notice) {
            items.push(self.noticed(turn, &format!("[harness] {notice}")));
        }
        if !items.is_empty() {
            session.append(items).await?;
        }
        Ok(())
    }

    fn noticed(&self, turn: &Turn<'_>, text: &str) -> Value {
        emit(
            &turn.prompt.events,
            AgentEventKind::ContextNotice,
            &json!({ "role": "user", "text": text }),
        );
        self.wire.note(text)
    }

    async fn step(&self, session: &Session, turn: &Turn<'_>) -> Result<PiModelResponse> {
        let specs = self
            .runtime
            .try_model_specs(&self.session_id)
            .map_err(NanocodeError::InvalidRequest)?;
        if !specs.iter().any(|t| t.name() == BASH) {
            let names: Vec<_> = specs.iter().map(|t| t.name()).collect();
            return Err(NanocodeError::InvalidRequest(format!(
                "the freehand harness runs commands through a hand's bash tool, and this session's tools are: {}",
                names.join(", ")
            )));
        }
        let state = session.state();
        let tools = [bash_spec()];
        let req = StepRequest {
            session_id: &self.session_id,
            system_prompt: state
                .template
                .as_ref()
                .map_or("", |t| t.system_prompt.as_str()),
            items: &state.items,
            tools: &tools,
            thinking: *self.thinking.get(),
            max_output_tokens: self.h.max_output_tokens,
            cache_retention: self.h.cache_retention.unwrap_or_default(),
            headless: self.h.headless,
            model_call_index: self.model_calls.fetch_add(1, Ordering::AcqRel),
        };
        unless_cancelled(
            turn.cancel,
            self.wire.call(&self.h.endpoints, &req, &turn.prompt.events),
        )
        .await?
    }

    async fn reject_edit(
        &self,
        session: &mut Session,
        turn: &Turn<'_>,
        err: NanocodeError,
    ) -> Result<()> {
        let status = answered_status(&err);
        let rejects = status.map_or_else(
            || err.to_string().contains("invalid_request_error"),
            |s| matches!(s, 400 | 422),
        );
        if !rejects || mutated(Mutation::RejectedEditKept) {
            return Err(err);
        }
        session.decide(FreehandDecision::EditRejected).await?;
        let reason = status.map_or_else(|| "stream validation".into(), |s| format!("HTTP {s}"));
        let detail: String = err.to_string().chars().take(1_500).collect();
        let note = self.noticed(
            turn,
            &format!("[harness] the API rejected your edited transcript ({reason}); the last accepted transcript was restored. Error: {detail}"),
        );
        session.append(vec![note]).await
    }

    async fn stepped(
        &self,
        session: &mut Session,
        turn: &mut Turn<'_>,
        mut res: PiModelResponse,
        before: Option<u64>,
        duration_ns: u64,
    ) -> Result<Stepped> {
        let cost = match self.spent_now() {
            Some(now) => Some(now.saturating_sub(before.unwrap_or_default())),
            None => list_price(
                self.model.as_str(),
                &res.usage,
                self.h.cache_retention.unwrap_or_default(),
            )
            .map(UsdAmount::nano_usd),
        };
        turn.usage.accumulate(&res.usage);
        turn.spent(cost);
        res.reported_model
            .get_or_insert_with(|| self.model.as_str().to_owned());
        res.provider.get_or_insert(self.wire.protocol);
        let refused = res.stop_reason.as_deref() == Some("refusal");
        if refused {
            res.content.clear();
        }
        let seq = session
            .record(Fact::ModelOut(ModelOut {
                turn: turn.request_id.clone(),
                response: raw(&StepOut {
                    response: res.clone(),
                    cost_nano_usd: cost,
                })?,
                content: None,
                duration_ns: Some(duration_ns),
                attempt: None,
                time_to_first_event_ns: None,
                time_to_first_output_ns: None,
                replayed: false,
            }))
            .await?;
        if refused {
            return Err(NanocodeError::InvalidRequest(
                "the model's safety classifier declined this turn; nothing from that response was kept or run".into(),
            ));
        }
        let cut = cut_off(&res);
        if cut {
            turn.notes.push(format!(
                "[harness] the model response was cut off: {}",
                json!({ "reason": res.stop_reason })
            ));
        }
        if !res.tool_calls().is_empty() {
            return Ok(Stepped::Tools(res, seq));
        }
        if cut || res.stop_reason.as_deref() == Some("pause_turn") {
            return Ok(Stepped::Cut);
        }
        Ok(session
            .state()
            .reply
            .clone()
            .map_or(Stepped::Empty, Stepped::Reply))
    }

    async fn tools(
        &self,
        session: &mut Session,
        turn: &mut Turn<'_>,
        res: &PiModelResponse,
        model_out: u64,
    ) -> Result<()> {
        let cut = self.wire.protocol == ProviderKind::Anthropic && cut_off(res);
        for (i, call) in res.tool_calls().iter().enumerate() {
            if self.stopping(turn.cancel) {
                return Err(NanocodeError::TurnCancelled);
            }
            let started = nanocode_platform::now();
            let parsed = if cut {
                Err("the response was cut off before this call was complete; it was not run".into())
            } else {
                bash_call(call)
            };
            if call.name == BASH {
                session
                    .record(Fact::Intent(Intent {
                        turn: turn.prompt.request_id.clone(),
                        call_id: call.id.clone(),
                        tool: call.name.clone(),
                        target: IntentTarget::ToolUse(BlockRef {
                            model_out,
                            block: u32::try_from(i).unwrap_or(u32::MAX),
                        }),
                        cell: false,
                    }))
                    .await?;
            }
            emit(
                &turn.prompt.events,
                AgentEventKind::ToolCall,
                &json!({ "call_id": call.id, "tool": call.name, "arguments": call.arguments }),
            );
            let before = self.spent_now().unwrap_or_default();
            let done = match parsed {
                Err(reason) => Done::failed(reason),
                Ok((script, timeout)) => {
                    let out = format!("t{:03}_c{}.txt", session.state().turn, i + 1);
                    self.bash(session, turn, call, &script, timeout, &out)
                        .await?
                }
            };
            let spent = self.spent_now().unwrap_or_default().saturating_sub(before);
            let duration_ns = elapsed_ns(started);
            turn.spent(Some(spent));
            let shown = done.text.floor_char_boundary(EVENT_RESULT_BYTES);
            emit(
                &turn.prompt.events,
                AgentEventKind::ToolResult,
                &json!({
                    "call_id": call.id,
                    "tool": call.name,
                    "status": if done.is_error { "failed" } else { "completed" },
                    "duration_ns": duration_ns,
                    "result": &done.text[..shown],
                }),
            );
            session
                .answer(
                    call,
                    done.text,
                    done.is_error,
                    done.synced,
                    spent,
                    duration_ns,
                )
                .await?;
            if let Some(edit) = done.edit {
                self.adopt(session, turn, edit).await?;
            }
        }
        Ok(())
    }

    async fn bash(
        &self,
        session: &mut Session,
        turn: &mut Turn<'_>,
        call: &PiToolCall,
        script: &str,
        timeout: u64,
        out: &str,
    ) -> Result<Done> {
        let tid = turn.turn_id.clone();
        let ctx = ToolContext::new(self.model.as_str(), &self.session_id, &call.id, &[], 0)
            .with_turn_id(Some(&tid))
            .with_root_session_id(Some(&self.lineage.root_session_id));
        let m = Machine {
            runtime: &self.runtime,
            context: ctx,
            directory: &self.directory,
        };
        let proto = self.wire.protocol;
        let mut synced = session.state().synced.clone();
        for _ in 0..START_ATTEMPTS {
            let state = session.state();
            let ran = match unless_cancelled(
                turn.cancel,
                m.run(script, timeout, out, proto, &state.items, synced.as_ref()),
            )
            .await?
            {
                Ok(r) => r,
                Err(e) => return Ok(Done::failed(format!("bash: the tool call failed ({e})"))),
            };
            if let Ran::Finished {
                shown,
                before,
                after,
            } = ran
            {
                let (on_disk, tail_start) = (state.items.len(), state.step_start);
                let edit = if before == after {
                    None
                } else {
                    let fetched =
                        unless_cancelled(turn.cancel, m.fetch_edit(proto, &state.items)).await?;
                    Some(match fetched {
                        Ok((items, sum)) => Edit(items, sum, on_disk, tail_start),
                        Err(e) => Edit(Err(e), after.clone(), on_disk, tail_start),
                    })
                };
                let sum = edit.as_ref().map_or(after, |e| e.1.clone());
                let synced = Some(Synced {
                    sum,
                    items: on_disk,
                    tail_start,
                    canonical: edit.is_none(),
                });
                return Ok(Done {
                    text: shown,
                    is_error: false,
                    synced,
                    edit,
                });
            }
            let (on_disk, tail_start) = state
                .synced
                .as_ref()
                .map_or((0, 0), |s| (s.items, s.tail_start));
            let Ok((items, sum)) =
                unless_cancelled(turn.cancel, m.fetch_edit(proto, &state.items)).await?
            else {
                synced = None;
                continue;
            };
            synced = Some(Synced {
                sum: sum.clone(),
                items: on_disk,
                tail_start,
                canonical: false,
            });
            if !items.as_ref().is_ok_and(|it| state.items.starts_with(it)) {
                self.adopt(session, turn, Edit(items, sum, on_disk, tail_start))
                    .await?;
            }
        }
        Ok(Done::failed(
            "bash: the transcript kept changing while the command waited to start; it was not run"
                .into(),
        ))
    }

    async fn adopt(
        &self,
        session: &mut Session,
        turn: &mut Turn<'_>,
        Edit(items, sum, on_disk, tail): Edit,
    ) -> Result<()> {
        let edited = match items {
            Ok(it) => it,
            Err(err) => {
                turn.notes.push(format!(
                    "[harness] transcript.json was edited but could not be loaded ({err}); the previous transcript is used."
                ));
                return Ok(());
            }
        };
        if mutated(Mutation::TranscriptEditDropped) {
            return Ok(());
        }
        let state = session.state();
        let after = edited.len();
        let (items, kept_n) = adopt(
            self.wire.protocol,
            &state.items,
            state.step_start.min(tail),
            on_disk,
            edited,
        );
        let kept = if kept_n > 0 {
            format!("; the {kept_n} items of the current turn were appended after them")
        } else {
            String::new()
        };
        turn.notes.push(format!(
            "[harness] loaded your edited transcript.json ({on_disk} -> {after} items{kept})."
        ));
        let decision = FreehandDecision::Edited {
            items,
            kept: kept_n,
            synced: Synced {
                sum,
                items: after,
                tail_start: after,
                canonical: false,
            },
        };
        if mutated(Mutation::TranscriptEditUnrecorded) {
            return session
                .folded
                .state_mut()
                .apply(0, Fact::Decision(Decision::Backend(&decision)))
                .map_err(|e| store_err(e.into()));
        }
        session.decide(decision).await.map(drop)
    }

    async fn meter(&self, session: &mut Session, turn: &mut Turn<'_>) -> Result<()> {
        let mut items = Vec::new();
        if !turn.notes.is_empty() {
            let notes = std::mem::take(&mut turn.notes).join("\n");
            items.push(self.noticed(turn, &notes));
        }
        if !mutated(Mutation::StatusLineOmitted) {
            let win = self
                .h
                .auto_compact_window_tokens
                .or(self.h.context_window_tokens);
            let line = status_line(session.state(), win, nanocode_platform::unix_millis());
            items.push(self.noticed(turn, &line));
        }
        session.decide(FreehandDecision::Metered { items }).await?;
        self.publish(session).await
    }

    async fn title(
        &self,
        content: &str,
        model: &ModelSelection,
        cache_retention: CacheRetention,
    ) -> Result<Option<String>> {
        let Some(input) = nanocode_agent_core::title::input(content) else {
            return Ok(None);
        };
        let wire = Wire::choose(model.as_str(), &self.h.endpoints)?;
        let items = wire.user(vec![PiContent::Text { text: input }]);
        let (rt, _ev) = nanocode_agent_core::backend::BackendRuntime::new(self.session_id.clone());
        let req = StepRequest {
            session_id: "",
            system_prompt: nanocode_agent_core::title::INSTRUCTIONS,
            items: &items,
            tools: &[],
            thinking: Thinking::Low,
            max_output_tokens: None,
            cache_retention,
            headless: self.h.headless,
            model_call_index: 0,
        };
        let res = wire.call(&self.h.endpoints, &req, &rt.events()).await?;
        Ok(nanocode_agent_core::title::parse(&res.text()))
    }

    fn start(self: &Arc<Self>, prompt: BackendPrompt) -> Result<BackendTurn> {
        if self.life() != OPEN {
            return Err(NanocodeError::AgentStopped);
        }
        if self.busy.swap(true, Ordering::AcqRel) {
            if !prompt.cancel_on_admission {
                return Err(NanocodeError::InvalidRequest(
                    "another freehand turn is already running".into(),
                ));
            }
            let (inner, events) = (Arc::clone(self), prompt.events);
            return Ok(BackendTurn {
                request_id: prompt.request_id,
                result: Box::pin(async move {
                    let err = NanocodeError::TurnCancelled;
                    emit(
                        &events,
                        AgentEventKind::RunError,
                        &json!({ "message": err.to_string() }),
                    );
                    let failed = inner.payload(json!({ "status": "cancelled", "failure": run_failure(&err), "duration_ns": 0_u64 }));
                    emit(&events, AgentEventKind::RunFailed, &failed);
                    Err(err)
                }),
            });
        }
        let cancel = Arc::new(Signal::new());
        if prompt.cancel_on_admission {
            cancel.fire();
        }
        self.active.set(Some(ActiveTurn {
            key: prompt.key.0,
            cancel: Arc::clone(&cancel),
        }));
        let request_id = prompt.request_id.clone();
        let (tx, rx) = nanocode_sync::oneshot::channel();
        let run = Arc::clone(self).run(prompt, cancel);
        nanocode_platform::spawn(async move {
            drop(tx.send(run.await));
        });
        Ok(BackendTurn {
            request_id,
            result: Box::pin(async move { rx.await.unwrap_or(Err(NanocodeError::AgentStopped)) }),
        })
    }
}
