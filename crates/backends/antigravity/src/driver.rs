use crate::facts::AntigravityFacts;
use crate::fold::{Counters, PinnedTemplate, Resumed};
use crate::nanotools::NanoTools;
use crate::pages::Pages;
use crate::profile::{Ids, Prefix, Profile};
use crate::sim::{Mutation, mutated};
use nanocode_agent_core::{
    Agent, AgentHandle, AgentSessionContext, Capabilities, ForkRequest, HarnessFamily, Lineage,
    ModelSelection, ModelTransport, Mutability, NanocodeError, Persistence, ReasoningMode, Result,
    ServiceTier, SessionCheckpoint, SideAnswer, SpawnOptions, SteerReceiptStatus, Thinking,
    UsdAmount,
    backend::{
        BackendFuture, BackendPrompt, BackendPromptRoute, BackendTurn, BackendTurnKey,
        LifecycleBackend, TurnBoundary,
    },
    events::{AgentEventKind, AgentEventPublisher, AgentEvents},
    input::{Prompt, PromptInput, PromptMessage},
};
use nanocode_backend_antigravity_client::{Client, Content, FunctionCall, Part, Route};
use nanocode_durability::{DurableOwner, DurableSession, EncodedPayload, agent_error};
use nanocode_sync::{Atom, Signal, Slot, mpsc, watch};
use nanocode_tool_host::image::ImageHistory;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json, value::RawValue};
use std::collections::BTreeMap;
use std::future::Future;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU32, Ordering};

pub const USAGE_LOG: &str = "usage.jsonl";
pub(crate) const OPEN: u8 = 0;
pub(crate) const CLOSING: u8 = 1;
pub(crate) const STOPPED: u8 = 2;

pub(crate) type Job = Box<dyn FnOnce() -> BackendFuture<()> + Send>;

pub struct Config {
    pub client: Client,
    pub profile: Profile,
    pub prefix: Prefix,
    pub ids: Ids,
    pub nano: NanoTools,
    pub model: ModelSelection,
    pub thinking: Thinking,
    pub session: String,
    pub host_context: Option<Arc<str>>,
    pub logs: Option<PathBuf>,
    pub notice: Option<String>,
    pub durable: Option<DurableOwner>,
    pub lineage: Lineage,
    pub workspace: String,
    pub events: AgentEventPublisher,
    pub keep: Option<DurableSession>,
    pub handle: AgentHandle,
    pub committed: bool,
    pub facts: Option<AntigravityFacts>,
    pub host_reinvokes_root: bool,
    pub steer_preempts_model: bool,
    pub tool_result_clearing: Option<(u32, u64)>,
    pub images: ImageHistory,
    pub pinned_template: PinnedTemplate,
    pub pending_system_notice: Option<String>,
    pub(crate) compaction_hooks: crate::harness::CompactionHooks,
}

#[derive(Clone, Copy, Debug, Default, Serialize, Deserialize)]
pub(crate) struct Usage {
    pub(crate) input: u64,
    pub(crate) cached: u64,
    pub(crate) output: u64,
    pub(crate) reasoning: u64,
    pub(crate) total: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) priority: Option<nanocode_agent_core::GeminiTokens>,
}

#[derive(Clone, Default, Serialize, Deserialize)]
pub(crate) struct Progress {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) instruction_revision: Option<u64>,
    #[serde(default)]
    pub(crate) usage: Usage,
    #[serde(default)]
    pub(crate) calls: u32,
    #[serde(default)]
    pub(crate) steers: Vec<(u32, u32)>,
    #[serde(default)]
    pub(crate) responses: Vec<Part>,
    #[serde(default)]
    pub(crate) message: String,
}

#[derive(Clone, Default)]
pub struct State {
    pub(crate) contents: Arc<Vec<Content>>,
    pub(crate) step: u64,
    pub(crate) calls: u64,
    pub(crate) streak: u32,
    pub(crate) requests: Vec<String>,
    pub(crate) settings_sent: bool,
    pub(crate) prompt_tokens: u64,
    pub(crate) last_execution: Option<String>,
    pub(crate) executions: u64,
    pub(crate) operation: Option<String>,
    pub(crate) progress: Progress,
    pub(crate) transcript: Option<Vec<Content>>,
}

#[derive(Clone)]
pub(crate) struct Steer {
    pub(crate) index: Option<u32>,
    pub(crate) after: Option<u32>,
    pub(crate) bound: Option<u32>,
    pub(crate) id: Option<String>,
    pub(crate) prompt: Prompt,
}

pub(crate) struct Turn {
    pub(crate) key: u64,
    pub(crate) id: String,
    pub(crate) host_context: Arc<str>,
    pub(crate) pending: bool,
    pub(crate) automatic: bool,
    pub(crate) cancel: Signal,
    pub(crate) stop: Signal,
    pub(crate) started: AtomicBool,
    pub(crate) accepting: AtomicBool,
    pub(crate) calls: AtomicU32,
    pub(crate) steered: AtomicU32,
    pub(crate) steers: Atom<Vec<Steer>>,
    pub(crate) preempt: watch::Sender<u64>,
    pub(crate) carried: Vec<(String, Prompt)>,
    pub(crate) settled: Signal,
    pub(crate) events: AgentEventPublisher,
}

pub(crate) struct Inner {
    pub(crate) config: Config,
    pub(crate) state: Atom<State>,
    pub(crate) settled: Atom<State>,
    pre_compaction: Atom<Option<State>>,
    pub(crate) profile: Atom<Profile>,
    pub(crate) thinking: Atom<Thinking>,
    fast_mode: AtomicBool,
    pub(crate) turns: Atom<BTreeMap<u64, Arc<Turn>>>,
    pub(crate) jobs: mpsc::UnboundedSender<Job>,
    pub(crate) steer_jobs: mpsc::UnboundedSender<Job>,
    pub(crate) life: AtomicU8,
    pub(crate) noticed: AtomicBool,
    pub(crate) notices: Atom<Vec<String>>,
    pub(crate) pending_system_notice: Atom<Option<String>>,
    pub(crate) initialized: AtomicBool,
    pub(crate) pages: Slot<Pages>,
    pub(crate) auto_compact: Atom<Option<u64>>,
    pub(crate) unplaced: Slot<Vec<(String, String)>>,
}

struct PreCompaction<'a>(&'a Atom<Option<State>>);

impl Drop for PreCompaction<'_> {
    fn drop(&mut self) {
        drop(self.0.set(None));
    }
}

pub struct Driver {
    pub(crate) inner: Arc<Inner>,
}

pub(crate) fn emit(events: &AgentEventPublisher, kind: AgentEventKind, mut value: Value) {
    if let Some(map) = value.as_object_mut()
        && !map.contains_key("turn_id")
    {
        map.insert(
            "turn_id".to_owned(),
            Value::String(events.turn_id().unwrap_or(events.request_id()).to_owned()),
        );
    }
    if let Ok(raw) = RawValue::from_string(value.to_string()) {
        drop(events.publish_next(kind, raw.into()));
    }
}

pub(crate) fn prompt_text(input: &PromptInput) -> String {
    crate::images::prompt_text(input)
}

pub(crate) fn response(call: &FunctionCall, key: &str, body: String) -> Part {
    response_with_parts(call, key, body, Vec::new())
}

pub(crate) fn response_with_parts(
    call: &FunctionCall,
    key: &str,
    body: String,
    parts: Vec<Part>,
) -> Part {
    let mut part = Part::response_with_parts(call.name.clone(), key, body, parts);
    if let Some(response) = part.function_response.as_mut() {
        response.id.clone_from(&call.id);
    }
    part
}

#[derive(Deserialize)]
struct Restored {
    #[serde(default)]
    contents: Vec<Content>,
    #[serde(default)]
    requests: Vec<String>,
    #[serde(default)]
    progress: Option<Progress>,
}

impl State {
    pub(crate) fn push(&mut self, content: Content) {
        if let Some(transcript) = self.transcript.as_mut() {
            transcript.push(content.clone());
        }
        let contents = Arc::make_mut(&mut self.contents);
        if mutated(Mutation::ContentsCopied) {
            for content in contents.iter_mut() {
                content.parts = Arc::new((*content.parts).clone());
            }
        }
        contents.push(content);
    }

    pub(crate) fn counters(&self, call_cost: Option<UsdAmount>) -> Counters {
        Counters {
            call_cost,
            step: self.step,
            calls: self.calls,
            executions: self.executions,
            streak: self.streak,
            prompt_tokens: self.prompt_tokens,
            settings_sent: self.settings_sent,
            usage: self.progress.usage,
            instruction_revision: self.progress.instruction_revision,
        }
    }

    fn forkable(&self) -> Self {
        Self {
            contents: Arc::clone(&self.contents),
            step: self.step,
            calls: self.calls,
            streak: self.streak,
            requests: self.requests.clone(),
            settings_sent: self.settings_sent,
            prompt_tokens: self.prompt_tokens,
            last_execution: self.last_execution.clone(),
            executions: self.executions,
            ..Self::default()
        }
    }

    pub(crate) fn settle(&mut self) {
        self.operation = None;
        self.progress = Progress::default();
    }

    pub(crate) fn restored(payload: &Value) -> Result<Self> {
        if crate::pages::paged(payload) {
            return Err(NanocodeError::InvalidCheckpoint(
                "an antigravity checkpoint was restored before its pages were loaded".into(),
            ));
        }
        let parsed: Restored = serde_json::from_value(payload.clone())
            .map_err(|error| NanocodeError::InvalidCheckpoint(error.to_string()))?;
        let num = |field: &str| payload.get(field).and_then(Value::as_u64).unwrap_or(0);
        let text = |field: &str| {
            payload
                .get(field)
                .and_then(Value::as_str)
                .map(str::to_owned)
        };
        let streak = u32::try_from(num("streak")).map_err(|_| {
            NanocodeError::InvalidCheckpoint("antigravity streak exceeds u32".into())
        })?;
        let settings_sent = payload
            .get("settings_sent")
            .and_then(Value::as_bool)
            .unwrap_or(!parsed.contents.is_empty());
        Ok(Self {
            settings_sent,
            transcript: None,
            contents: Arc::new(parsed.contents),
            step: num("step"),
            calls: num("calls"),
            streak,
            requests: parsed.requests,
            prompt_tokens: num("prompt_tokens"),
            last_execution: text("last_execution"),
            executions: num("executions"),
            operation: text("operation"),
            progress: parsed.progress.unwrap_or_default(),
        })
    }
}

pub(crate) fn payload_model(payload: &Value) -> Option<ModelSelection> {
    match payload.get("model")? {
        Value::String(model) if !model.trim().is_empty() => {
            Some(crate::harness::AntigravityHarness::selection(model.clone()))
        }
        model @ Value::Object(_) => serde_json::from_value(model.clone()).ok(),
        _ => None,
    }
}

impl Inner {
    pub(crate) fn load(&self) -> State {
        State::clone(&self.state.get())
    }

    pub(crate) fn save(&self, state: &State) {
        self.state.set(state.clone());
    }

    pub(crate) fn commit_settled(&self, state: State) {
        self.save(&state);
        self.settled.set(state);
    }

    pub(crate) fn life(&self) -> u8 {
        self.life.load(Ordering::SeqCst)
    }

    pub(crate) fn check_open(&self) -> Result<()> {
        (self.life() == OPEN)
            .then_some(())
            .ok_or(NanocodeError::AgentStopped)
    }

    pub(crate) fn stop(&self) {
        self.life.store(STOPPED, Ordering::SeqCst);
    }

    pub(crate) fn compaction_limit(&self) -> u64 {
        let limit = self.profile.get().compaction_limit;
        self.auto_compact.get().map_or(limit, |set| set.min(limit))
    }

    pub(crate) fn thinking(&self) -> Thinking {
        *self.thinking.get()
    }

    pub(crate) fn fast_mode(&self) -> bool {
        self.fast_mode.load(Ordering::Acquire)
    }

    const fn priority_route(&self) -> bool {
        matches!(
            self.config.client.endpoint().route,
            Route::GeminiApi | Route::Gateway
        )
    }

    pub(crate) fn set_fast_mode(&self, enabled: bool) -> Result<()> {
        self.config
            .model
            .capabilities(ModelTransport::Native)
            .check_fast_mode(enabled)?;
        if enabled && !self.priority_route() {
            return Err(NanocodeError::InvalidRequest(
                "Gemini priority requires the Gemini API or a compatible gateway".into(),
            ));
        }
        self.fast_mode.store(enabled, Ordering::Release);
        Ok(())
    }

    pub(crate) fn set_thinking(&self, thinking: Thinking) {
        self.thinking.set(thinking);
        self.profile.set(
            Profile::clone(&self.profile.get())
                .with_level(crate::harness::level(&self.config.model, thinking)),
        );
    }

    pub(crate) fn payload(&self, state: &State) -> Value {
        let mut payload = self.head(state);
        payload.insert(
            "contents".to_owned(),
            serde_json::to_value(&state.contents).expect("antigravity contents encode as JSON"),
        );
        Value::Object(payload)
    }

    pub(crate) fn head(&self, state: &State) -> Map<String, Value> {
        let Value::Object(mut head) = json!({
            "format": crate::durability::FORMAT,
            "provider": crate::harness::FAMILY,
            "model": self.config.model,
            "thinking": self.thinking(),
            "workspace": self.config.workspace,
            "step": state.step,
            "settings_sent": state.settings_sent,
            "calls": state.calls,
            "streak": state.streak,
            "requests": state.requests,
            "prompt_tokens": state.prompt_tokens,
            "executions": state.executions,
            "last_execution": state.last_execution,
            "operation": state.operation,
            "progress": state.operation.as_ref().map(|_| &state.progress),
        }) else {
            unreachable!();
        };
        if self.fast_mode() {
            head.insert("fast_mode".to_owned(), Value::Bool(true));
        }
        head
    }

    pub(crate) fn only_facts(&self) -> Option<&AntigravityFacts> {
        self.config
            .facts
            .as_ref()
            .filter(|facts| facts.keeps_only_facts())
    }

    pub(crate) fn facts_only(&self) -> bool {
        self.only_facts().is_some()
    }

    pub(crate) async fn write<T, F, Fut>(
        &self,
        state: &State,
        write: F,
    ) -> Result<nanocode_durability::Result<T>>
    where
        F: FnOnce(EncodedPayload) -> Fut,
        Fut: Future<Output = nanocode_durability::Result<T>>,
    {
        if self.facts_only() {
            return Ok(write(EncodedPayload::encode(&Value::Null).map_err(agent_error)?).await);
        }
        let (mut pages, held) = self
            .pages
            .take()
            .map_or_else(|| (Pages::default(), false), |pages| (pages, true));
        let payload = match pages.encode(self.head(state), &state.contents) {
            Ok(payload) => payload,
            Err(error) => {
                if held {
                    drop(self.pages.put(Pages::default()));
                }
                return Err(agent_error(error));
            }
        };
        let written = write(payload).await;
        if held {
            if written.is_ok() {
                pages.committed();
            }
            drop(self.pages.put(pages));
        }
        Ok(written)
    }

    pub(crate) async fn persist(&self, state: &State) -> Result<()> {
        self.save(state);
        let (Some(durable), Some(operation)) = (&self.config.durable, &state.operation) else {
            return Ok(());
        };
        self.write(state, |payload| durable.advance(operation.clone(), payload))
            .await?
            .map_err(agent_error)
    }

    pub(crate) fn checkpoint_of(&self, state: &State) -> SessionCheckpoint {
        SessionCheckpoint::native(
            self.config.session.clone(),
            self.config.model.clone(),
            self.thinking(),
            self.config.lineage.clone(),
            self.config.session.clone(),
            None,
            true,
            self.payload(state),
        )
        .with_service_tier(Some(ServiceTier::from_fast_mode(self.fast_mode())))
    }

    pub(crate) async fn before_compaction(&self, state: &State) {
        let Some(hook) = &self.config.compaction_hooks.before else {
            return;
        };
        let _scope = (!mutated(Mutation::CompactionSnapshotMissing)).then(|| {
            assert!(self.pre_compaction.set(Some(state.forkable())).is_none());
            PreCompaction(&self.pre_compaction)
        });
        hook(self.config.session.clone()).await;
    }

    pub(crate) fn at_latest_boundary<T>(&self, read: impl FnOnce(&State) -> T) -> T {
        match self.pre_compaction.get().as_ref() {
            Some(state) => read(state),
            None => read(&self.settled.get()),
        }
    }

    pub(crate) fn boundary(&self) -> TurnBoundary {
        TurnBoundary::portable(self.checkpoint_of(&self.settled.get()))
    }
}

fn spawn_queue() -> mpsc::UnboundedSender<Job> {
    let (tx, mut rx) = mpsc::unbounded_channel::<Job>();
    nanocode_platform::spawn(async move {
        while let Some(job) = rx.recv().await {
            job().await;
        }
    });
    tx
}

async fn store_backend_prompt(images: &ImageHistory, prompt: &mut BackendPrompt) -> Result<()> {
    crate::images::store_prompt_images(images, &mut prompt.prompt).await?;
    for (_, carried) in &mut prompt.carried_steers {
        crate::images::store_prompt_images(images, carried).await?;
    }
    Ok(())
}

fn ready<T: Send + 'static>(value: Result<T>) -> BackendFuture<Result<T>> {
    Box::pin(async move { value })
}

impl Driver {
    pub fn new(config: Config) -> Self {
        let (profile, thinking, pending_system_notice) = (
            config.profile.clone(),
            config.thinking,
            config.pending_system_notice.clone(),
        );
        let fresh = State {
            transcript: config.logs.is_some().then(Vec::new),
            ..State::default()
        };
        Self {
            inner: Arc::new(Inner {
                config,
                state: Atom::new(fresh.clone()),
                settled: Atom::new(fresh),
                pre_compaction: Atom::default(),
                profile: Atom::new(profile),
                thinking: Atom::new(thinking),
                fast_mode: AtomicBool::new(false),
                turns: Atom::default(),
                jobs: spawn_queue(),
                steer_jobs: spawn_queue(),
                life: AtomicU8::new(OPEN),
                pending_system_notice: Atom::new(pending_system_notice),
                noticed: AtomicBool::new(false),
                notices: Atom::default(),
                initialized: AtomicBool::new(false),
                pages: Slot::new(Some(Pages::default())),
                auto_compact: Atom::default(),
                unplaced: Slot::default(),
            }),
        }
    }

    #[cfg(not(target_family = "wasm"))]
    fn on<T: Send + 'static, F: Future<Output = Result<T>> + Send + 'static>(
        &self,
        f: impl FnOnce(Arc<Inner>) -> F,
    ) -> BackendFuture<Result<T>> {
        Box::pin(f(Arc::clone(&self.inner)))
    }

    #[cfg(target_family = "wasm")]
    fn on<T: 'static, F: Future<Output = Result<T>> + 'static>(
        &self,
        f: impl FnOnce(Arc<Inner>) -> F,
    ) -> BackendFuture<Result<T>> {
        Box::pin(f(Arc::clone(&self.inner)))
    }

    pub fn restore_payload(self, payload: &Value) -> Result<Self> {
        let mut state = State::restored(payload)?;
        state.settle();
        state.transcript = self
            .inner
            .config
            .logs
            .is_some()
            .then(|| state.contents.to_vec());
        if let Some(thinking) = payload
            .get("thinking")
            .filter(|thinking| !thinking.is_null())
            .cloned()
            .map(serde_json::from_value::<Thinking>)
            .transpose()
            .map_err(|error| NanocodeError::InvalidCheckpoint(error.to_string()))?
        {
            self.inner.set_thinking(thinking);
        }
        self.inner.commit_settled(state);
        Ok(self)
    }

    pub(crate) fn restore_facts(self, mut resumed: Resumed) -> Self {
        self.inner.unplaced.put(std::mem::take(&mut resumed.steers));
        let state = self.inner.folded(resumed, None);
        self.inner.commit_settled(state);
        self
    }

    pub fn seed_notice(&self, text: &str) {
        let mut state = self.inner.settled_state();
        state.step += 1;
        state.push(Content::user(vec![Part::text(
            nanocode_backend_antigravity_tools::system_message(text),
        )]));
        self.inner.commit_settled(state);
    }

    pub async fn import(&self) -> Result<()> {
        let (Some(owner), Some(session)) = (&self.inner.config.durable, &self.inner.config.keep)
        else {
            return Ok(());
        };
        if !session
            .state()
            .await
            .map_err(agent_error)?
            .pending_operations()
            .is_empty()
        {
            return Ok(());
        }
        let settled = self.inner.settled.get();
        self.inner
            .write(&settled, |payload| owner.commit_checkpoint(payload))
            .await?
            .map_err(agent_error)
    }

    fn steer_call(
        &self,
        key: BackendTurnKey,
        id: Option<String>,
        mut prompt: Prompt,
    ) -> BackendFuture<Result<()>> {
        self.on(move |inner| async move {
            crate::images::store_prompt_images(&inner.config.images, &mut prompt).await?;
            inner.steer(key.0, id, prompt).await
        })
    }
}

impl LifecycleBackend for Driver {
    fn harness_family(&self) -> HarnessFamily {
        HarnessFamily::new(crate::harness::FAMILY)
    }

    fn capabilities(&self) -> Capabilities {
        let mut caps = Capabilities::NONE;
        caps.checkpoint = true;
        caps.compaction = true;
        caps.resume = self.inner.config.durable.is_some();
        caps.steering = true;
        caps.identified_steering = true;
        caps.side_question = true;
        caps.fork = true;
        caps.fork_at = true;
        caps.side_conversation = true;
        caps.spawn = true;
        caps.developer_messages = true;
        caps.thinking = Mutability::BetweenTurns;
        if self.inner.config.model.supports_fast_mode() && self.inner.priority_route() {
            caps.service_tier = Mutability::BetweenTurns;
        }
        caps
    }

    fn persistence(&self) -> Option<Persistence> {
        self.inner
            .config
            .durable
            .as_ref()
            .map(|_| Persistence::durable(self.inner.config.session.clone()))
    }

    fn submit(&self, mut prompt: BackendPrompt) -> BackendFuture<Result<BackendTurn>> {
        self.on(move |inner| async move {
            store_backend_prompt(&inner.config.images, &mut prompt).await?;
            inner.admit(prompt).await
        })
    }

    fn route(&self, mut prompt: BackendPrompt) -> BackendFuture<Result<BackendPromptRoute>> {
        self.on(move |inner| async move {
            store_backend_prompt(&inner.config.images, &mut prompt).await?;
            inner.route(prompt).await
        })
    }

    fn steer(&self, key: BackendTurnKey, prompt: Prompt) -> BackendFuture<Result<()>> {
        self.steer_call(key, None, prompt)
    }

    fn steer_with_id(
        &self,
        key: BackendTurnKey,
        id: String,
        prompt: Prompt,
    ) -> BackendFuture<Result<()>> {
        self.steer_call(key, Some(id), prompt)
    }

    fn withdraw_steer(&self, key: BackendTurnKey, id: String) -> BackendFuture<Result<bool>> {
        self.on(move |inner| async move { inner.withdraw_steer(key.0, &id).await })
    }

    fn steer_receipt(
        &self,
        id: String,
        mut prompt: Prompt,
    ) -> BackendFuture<Result<SteerReceiptStatus>> {
        self.on(move |inner| async move {
            crate::images::store_prompt_images(&inner.config.images, &mut prompt).await?;
            match (&inner.config.durable, inner.only_facts()) {
                (Some(owner), Some(facts)) => {
                    crate::control::steer_receipt(owner, facts, id, &prompt).await
                }
                (Some(owner), None) => owner.steer_receipt(id, &prompt).await.map_err(agent_error),
                (None, _) => Ok(SteerReceiptStatus::Unknown),
            }
        })
    }

    fn unfinished_request(&self, id: String) -> BackendFuture<Result<bool>> {
        self.on(move |inner| async move {
            match &inner.config.durable {
                Some(owner) => owner.unfinished_operation(id).await.map_err(agent_error),
                None => Ok(false),
            }
        })
    }

    fn finished_request(&self, id: String) -> BackendFuture<Result<bool>> {
        self.on(move |inner| async move {
            match &inner.config.durable {
                Some(owner) => owner.finished_operation(id).await.map_err(agent_error),
                None => Ok(false),
            }
        })
    }

    fn cancel(&self, key: BackendTurnKey) -> BackendFuture<Result<()>> {
        self.on(move |inner| async move { inner.cancel(key.0).await })
    }

    fn cancel_active(&self) -> BackendFuture<Result<()>> {
        self.on(|inner| async move { inner.cancel_active().await })
    }

    fn persist_initial(&self) -> BackendFuture<Result<()>> {
        self.on(|inner| async move { inner.persist_initial().await })
    }

    fn discard_initial(&self) -> BackendFuture<Result<()>> {
        self.on(|inner| async move { inner.discard_initial().await })
    }

    fn set_harness_model(&self, model: ModelSelection) -> BackendFuture<Result<()>> {
        ready(if model == self.inner.config.model {
            Ok(())
        } else {
            Err(NanocodeError::InvalidRequest(
                "the model is fixed for this thread; start a new thread to use another model"
                    .into(),
            ))
        })
    }

    fn set_thinking(&self, thinking: Thinking) -> BackendFuture<Result<()>> {
        ready(
            self.inner
                .config
                .model
                .capabilities(ModelTransport::Native)
                .check_thinking(thinking)
                .map(|()| self.inner.set_thinking(thinking)),
        )
    }

    fn set_auto_compact_token_limit(&self, limit: Option<u64>) -> BackendFuture<Result<()>> {
        ready(self.inner.check_open().map(|()| {
            self.inner.auto_compact.set(limit);
        }))
    }

    fn settings(&self) -> BackendFuture<Result<(ModelSelection, Thinking, ReasoningMode)>> {
        ready(self.inner.check_open().map(|()| {
            (
                self.inner.config.model.clone(),
                self.inner.thinking(),
                ReasoningMode::Standard,
            )
        }))
    }

    fn set_fast_mode(&self, enabled: bool) -> BackendFuture<Result<()>> {
        ready(
            self.inner
                .check_open()
                .and_then(|()| self.inner.set_fast_mode(enabled)),
        )
    }

    fn compact(&self) -> BackendFuture<Result<()>> {
        self.on(|inner| async move { inner.queue_compaction(None).await })
    }

    fn compact_with(&self, instructions: String) -> BackendFuture<Result<()>> {
        self.on(move |inner| async move { inner.queue_compaction(Some(instructions)).await })
    }

    fn side_question(&self, question: String) -> BackendFuture<Result<SideAnswer>> {
        self.on(move |inner| async move { inner.side_question(question).await })
    }

    fn generate_title_with_model(
        &self,
        content: String,
        model: ModelSelection,
    ) -> BackendFuture<Result<Option<String>>> {
        self.on(move |inner| async move { inner.generate_title(content, model).await })
    }

    fn transcript(&self) -> BackendFuture<Result<Vec<PromptMessage>>> {
        let settled = self.inner.settled.get();
        ready(Ok(crate::durability::prompt_messages(&settled.contents)))
    }

    fn append_developer_message(&self, text: String) -> BackendFuture<Result<AgentSessionContext>> {
        self.on(move |inner| async move {
            inner.append_notice(text, None).await?;
            Ok(AgentSessionContext::from_backend(
                inner.config.workspace.clone(),
                Vec::new(),
            ))
        })
    }

    fn append_developer_notice(
        &self,
        text: String,
        prefix: Option<String>,
    ) -> BackendFuture<Result<bool>> {
        self.on(move |inner| async move { inner.append_notice(text, prefix).await })
    }

    fn context(&self) -> BackendFuture<Result<AgentSessionContext>> {
        ready(Err(NanocodeError::UnsupportedCapability {
            capability: "context",
        }))
    }

    fn checkpoint(&self) -> BackendFuture<Result<SessionCheckpoint>> {
        ready(Ok(self
            .inner
            .at_latest_boundary(|state| self.inner.checkpoint_of(state))))
    }

    fn spawn(&self, options: SpawnOptions) -> BackendFuture<Result<(Agent, AgentEvents)>> {
        let handle = self.inner.config.handle.clone();
        Box::pin(async move { handle.spawn_with(options).await })
    }

    fn fork(&self, request: ForkRequest) -> BackendFuture<Result<(Agent, AgentEvents)>> {
        let handle = self.inner.config.handle.clone();
        Box::pin(async move { handle.fork(request).await })
    }

    fn flush(&self) -> BackendFuture<Result<()>> {
        ready(Ok(()))
    }

    fn shutdown(&self) -> BackendFuture<Result<()>> {
        self.on(|inner| async move { inner.shutdown().await })
    }

    fn is_stopped(&self) -> bool {
        self.inner.life() != OPEN
    }
}
