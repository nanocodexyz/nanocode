mod continuation;
pub(crate) mod facts;
mod images;
mod lifecycle;
pub(crate) mod responses;
mod side;
mod tool_calls;
mod turn;

use std::{
    any::Any,
    collections::{BTreeMap, BTreeSet, HashMap, VecDeque},
    panic::AssertUnwindSafe,
    sync::Arc,
};

use crate::__private::{
    model_contract as model_tool_contract, try_model_contract as try_model_tool_contract,
};
use crate::builtin_tools::tool_runtime;
use crate::client::{
    __private::{
        EventSink, ManagedSessionState, ModelConfig, RequestHistory, ResponsesAttemptFactory,
        TransportFallback, assign_missing_response_item_id, compaction, shared_request_prefix,
    },
    Model, Prompt, Thinking,
    events::AgentEventKind,
    pricing::{ServiceTier, try_estimate_for_model},
    responses::{
        ContentItem, FunctionOutputBody, MessageRole, RenderTemplate, RequestProfile,
        ResponseHistory, ResponseItem, ToolDefinition, Usage,
    },
    tower::{
        CodeCall, CodeCallKind, GenerationOutput as TurnResult, ResponsesOutput, STREAM_MAX_RETRIES,
    },
    transport::{ResponsesError, ResponsesTransport, TransportStats, TransportStatsSnapshot},
};
use crate::sim::{Mutation, mutated};
use crate::{
    NanocodeError, Result,
    agent::{
        ContextSource, ExecutionStep, ExecutionSteps, ResponsesClientBox, execution::QueuedSteer,
    },
    prompt_cache::ModelPromptCache,
    usage::TurnUsage,
};
use nanocode_code_mode::contract::{HistorySource, SharedHistory};
use nanocode_platform::{Duration, Instant, UNIX_EPOCH};
use nanocode_sync::{FutureExt, StreamExt, stream::FuturesOrdered, watch};
use nanocode_tool_host::{
    ToolContext, Tools,
    code_mode::{CodeModeExecution, CodeModeObserver, CodeModeUpdate},
    contract::{DEFAULT_TOOL_OUTPUT_TOKENS, ToolInput, ToolOutput, ToolOutputBody},
    deadline,
    image::{ImageHistory, prepare_output_images},
    runtime::{OwnedToolContext, ToolRuntime, ToolRuntimeControl},
};
use nanocode_trace::{Instrument, info, info_span};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json, value::RawValue};

use super::context::{ContextBaseline, ContextState, dev_input_text};
use super::input::{
    BudgetPhase, context_notice, custom_tool_notification, custom_tool_output, developer_context,
    empty_response, function_tool_output, host_context, persistent_budget_update,
    persistent_mode_instructions, persistent_mode_update, prompt_messages, task_input,
    tool_search_output, turn_aborted,
};
use super::telemetry::{
    RunStats, ToolCallArguments, ToolCallEvent, ToolResultEvent, display_endpoint, elapsed_ns,
    model_call_timing, set_opt, terminal_payload,
};

use continuation::ExecutionPhase;
use images::*;
use lifecycle::*;
use responses::*;
pub(crate) use side::generate_title;
use tool_calls::*;

#[derive(Clone, Copy, Default, Deserialize, Eq, PartialEq, Serialize)]
enum TurnCompaction {
    #[default]
    Ready,
    AwaitingRelief,
}

impl TurnCompaction {
    fn is_default(&self) -> bool {
        *self == Self::default()
    }
}

struct PreparedSession {
    workspace: String,
    config: Arc<ModelConfig>,
    model: Model,
    request_id: String,
    catalog: Vec<u64>,
    tools: ToolRuntime,
    factory: ResponsesAttemptFactory,
}

struct ModelSessionState {
    workspace: String,
    tools: ToolRuntime,
    factory: ResponsesAttemptFactory,
    conversation: ConversationState,
    context: ContextState,
    preserve_inherited_delta: bool,
}

struct ExecHistory(ResponseHistory);

impl HistorySource for ExecHistory {
    fn items(&self) -> Vec<ResponseItem> {
        self.0.iter().cloned().collect()
    }
}

impl ModelSessionState {
    fn exec_history(&mut self) -> Arc<SharedHistory> {
        self.conversation.managed.commit_tail();
        Arc::new(SharedHistory::from_source(ExecHistory(
            self.conversation.managed.shared_history(),
        )))
    }

    fn validate_workspace(&self, requested: Option<&str>) -> Result<()> {
        if let Some(requested) = requested
            && requested != self.workspace
        {
            return Err(NanocodeError::WorkspaceChanged {
                current: self.workspace.clone(),
                requested: requested.to_owned(),
            });
        }
        Ok(())
    }

    fn checkpoint(
        &self,
        preserve_inherited_delta: bool,
        global_instructions: Option<Arc<str>>,
    ) -> ModelCheckpoint {
        let p = self.factory.profile();
        ModelCheckpoint {
            workspace: self.workspace.clone(),
            provider_session_id: Arc::from(p.session_id()),
            conversation: self.conversation.clone(),
            request_prefix: p.shared_prefix(),
            prompt_cache_key: Arc::from(p.prompt_cache_key()),
            preserve_inherited_delta,
            global_instructions,
            context_baseline: self.context.baseline(),
        }
    }
}

#[derive(Clone, Copy, Eq, PartialEq)]
pub(crate) struct ContinuationPolicy {
    pub(crate) model: Model,
    pub(crate) thinking: Thinking,
    pub(crate) service_tier: ServiceTier,
    pub(crate) reasoning_effort_updates: bool,
}

#[derive(Clone)]
struct ConversationState {
    canonical_context: Arc<ResponseItem>,
    managed: ManagedSessionState,
    continuation_policy: Option<ContinuationPolicy>,
    reasoning: crate::reasoning::ReasoningState,
    force_compaction: bool,
}

impl ConversationState {
    fn from_managed(
        canonical_context: ResponseItem,
        managed: ManagedSessionState,
        continuation_policy: Option<ContinuationPolicy>,
    ) -> Self {
        Self {
            canonical_context: Arc::new(canonical_context),
            managed,
            continuation_policy,
            reasoning: Default::default(),
            force_compaction: false,
        }
    }

    fn empty(canonical_context: ResponseItem) -> Self {
        Self::from_managed(
            canonical_context,
            ManagedSessionState::new(Vec::new()),
            None,
        )
    }

    fn new(history: Vec<ResponseItem>) -> Result<Self> {
        let ctx = history
            .iter()
            .find(|i| i.is_user_message())
            .cloned()
            .ok_or(NanocodeError::MalformedResponse {
                detail: "task input did not include initial context",
            })?;
        Ok(Self::from_managed(
            ctx,
            ManagedSessionState::new(history),
            None,
        ))
    }

    fn finish_resume<E: std::fmt::Display>(
        mut canonical_context: ResponseItem,
        continuation: Option<(&str, usize)>,
        policy: Option<ContinuationPolicy>,
        build: impl FnOnce(Option<(&str, usize)>) -> std::result::Result<ManagedSessionState, E>,
    ) -> Result<Self> {
        if !canonical_context.is_user_message() {
            return Err(NanocodeError::InvalidCheckpoint(
                "canonical context must be a user message".to_owned(),
            ));
        }
        assign_missing_response_item_id(&mut canonical_context);
        let after = mutated(Mutation::ContinuationRestoredAfterImageRewrite);
        let managed = build((!after).then_some(continuation).flatten())
            .map_err(|e| NanocodeError::InvalidCheckpoint(e.to_string()))?;
        let mut state = Self::from_managed(canonical_context, managed, policy);
        state.prepare_replay_images();
        if after && let Some((prev_id, delta_start)) = continuation {
            state
                .managed
                .resume_continuation(prev_id, delta_start)
                .map_err(|e| NanocodeError::InvalidCheckpoint(e.to_string()))?;
        }
        Ok(state)
    }

    fn prepare_replay_images(&mut self) -> bool {
        let mut history = nanocode_code_mode::image::history_has_images(self.managed.history())
            .then(|| self.managed.flattened_history());
        let h_changed = history
            .as_mut()
            .is_some_and(|h| nanocode_code_mode::image::prepare_history_images(h));
        let c_changed = nanocode_code_mode::image::prepare_history_images(std::slice::from_mut(
            Arc::make_mut(&mut self.canonical_context),
        ));
        if h_changed || c_changed {
            let h = history.unwrap_or_else(|| self.managed.flattened_history());
            self.managed.replace_prepared_history(h);
            return true;
        }
        false
    }

    fn install_pre_turn_compaction(&mut self, item: ResponseItem, prefix: &[ResponseItem]) {
        self.managed.install_compaction(item, [], prefix);
        self.reasoning.compacted();
    }

    fn install_mid_turn_compaction(
        &mut self,
        item: ResponseItem,
        dev_ctx: ResponseItem,
        ctx: ResponseItem,
        prefix: &[ResponseItem],
    ) {
        self.canonical_context = Arc::new(ctx.clone());
        self.managed
            .install_compaction(item, [dev_ctx, ctx], prefix);
        self.reasoning.compacted();
    }

    fn append_canonical_context(&mut self, dev_ctx: ResponseItem, ctx: ResponseItem) {
        self.canonical_context = Arc::new(ctx.clone());
        self.managed.append([dev_ctx, ctx]);
    }

    fn prepare_request_policy(&mut self, policy: ContinuationPolicy) {
        if self.continuation_policy.is_some_and(|prev| {
            prev.model != policy.model
                || prev.service_tier != policy.service_tier
                || prev.reasoning_effort_updates != policy.reasoning_effort_updates
                || (prev.thinking != policy.thinking && !policy.reasoning_effort_updates)
        }) {
            self.managed.reset_for_full_request();
        }
        self.continuation_policy = Some(policy);
    }

    fn commit(&mut self) -> Result<()> {
        self.managed
            .commit()
            .map_err(|_| NanocodeError::MalformedResponse {
                detail: "completed turn did not have a response ID",
            })
    }
}

#[derive(Default)]
struct RunExtras {
    transport_fallback: TransportFallback,
    operation_started_at: Option<Duration>,
    elapsed_before_attempt: Duration,
    transport_baseline: TransportStatsSnapshot,
    prepared: Option<PreparedSession>,
    terminated_cell_output: Vec<(String, String)>,
    active_tool_batch_started_at: Option<Instant>,
    instruction_revision: Option<u64>,
    turn_compaction: TurnCompaction,
    pending_developer_messages: Vec<ResponseItem>,
    before_compaction: Option<Arc<dyn crate::execution::BeforeCompaction>>,
    after_compaction: Option<Arc<dyn crate::execution::AfterCompaction>>,
    before_tool_call: Option<Arc<dyn crate::execution::BeforeToolCall>>,
    deadline: Option<deadline::Reminders>,
    persistence_nudge: deadline::PersistenceNudge,
    finish_check: bool,
    root: bool,
    images: ImageHistory,
    compaction_thinking: Option<Thinking>,
    defaults: Option<crate::durability::Settings>,
}

pub(crate) struct ModelRun {
    events: EventSink,
    provider_session_id: Arc<str>,
    config: Arc<ModelConfig>,
    model: Model,
    thinking: Thinking,
    service_tier: ServiceTier,
    client: ResponsesClientBox,
    transport_stats: Arc<TransportStats>,
    started_at: Instant,
    stats: RunStats,
    session: Option<ModelSessionState>,
    active_tools: Option<ToolRuntimeControl>,
    active_tool_calls: Vec<ActiveToolCall>,
    tool_call_indices: BTreeMap<Box<str>, u32>,
    tools: Tools,
    prompt_cache: ModelPromptCache,
    context_source: ContextSource,
    host_context: Option<Arc<str>>,
    global_instructions: Option<Arc<str>>,
    execution_steps: Option<ExecutionSteps>,
    x: RunExtras,
}

pub(crate) struct TurnSteering {
    pub(crate) preempt: watch::Receiver<u64>,
    pub(crate) instant_tool_steering: bool,
    pub(crate) receiver: crate::agent::execution::SteerQueue,
    pub(crate) retained: Vec<QueuedSteer>,
    pub(crate) model_call_index: Arc<std::sync::atomic::AtomicU32>,
    pub(crate) ending: TurnEnding,
}

pub(crate) struct TurnEnding {
    pub(crate) requested: Arc<nanocode_sync::Atom<Option<u64>>>,
    pub(crate) key: u64,
}

impl TurnEnding {
    fn requested(&self) -> bool {
        self.requested.read(|key| *key == Some(self.key))
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum CancelKind {
    User,
    Stop,
}

pub(crate) enum ModelTurnOutcome {
    Completed(CompletedModelTurn),
    Cancelled(ModelCheckpoint),
    Failed {
        error: NanocodeError,
        checkpoint: ModelCheckpoint,
    },
}

pub(crate) enum ModelCompactOutcome {
    Completed(ModelCheckpoint),
    Cancelled(ModelCheckpoint),
    Failed {
        error: NanocodeError,
        checkpoint: ModelCheckpoint,
    },
}

pub(crate) struct CompletedModelTurn {
    pub(crate) final_message: String,
    pub(crate) usage: TurnUsage,
    pub(crate) checkpoint: ModelCheckpoint,
}

#[derive(Clone)]
pub(crate) struct ModelCheckpoint {
    workspace: String,
    provider_session_id: Arc<str>,
    conversation: ConversationState,
    request_prefix: Arc<[ResponseItem]>,
    prompt_cache_key: Arc<str>,
    preserve_inherited_delta: bool,
    global_instructions: Option<Arc<str>>,
    context_baseline: ContextBaseline,
}

pub(crate) struct PreparedCheckpoint {
    pub(crate) checkpoint: ModelCheckpoint,
    pub(crate) runtime: ToolRuntime,
    pub(crate) context_source: ContextSource,
    selected_agents_md: Option<Arc<str>>,
}

pub(crate) struct HistoryCheckpoint {
    pub(crate) workspace: String,
    pub(crate) provider_session_id: Arc<str>,
    pub(crate) canonical_context: ResponseItem,
    pub(crate) history: Vec<ResponseItem>,
    pub(crate) client_authored: BTreeSet<String>,
    pub(crate) prompt_cache_key: Arc<str>,
    pub(crate) context_baseline: Option<ContextBaseline>,
    pub(crate) reasoning: crate::reasoning::ReasoningState,
    pub(crate) force_compaction: bool,
}

impl ModelCheckpoint {
    pub(crate) fn adopt_provider_session(&mut self, id: Arc<str>) {
        self.provider_session_id = id;
    }
    pub(crate) fn workspace(&self) -> &str {
        &self.workspace
    }
    pub(crate) fn history(&self) -> ResponseHistory {
        self.conversation.managed.shared_history()
    }
    pub(crate) const fn shared_request_prefix(&self) -> &Arc<[ResponseItem]> {
        &self.request_prefix
    }
    pub(crate) fn prompt_cache_key(&self) -> &str {
        &self.prompt_cache_key
    }
    pub(crate) fn canonical_context(&self) -> &ResponseItem {
        &self.conversation.canonical_context
    }
    pub(crate) const fn client_authored(&self) -> &BTreeSet<String> {
        self.conversation.managed.client_authored()
    }
    pub(crate) const fn reasoning(&self) -> &crate::reasoning::ReasoningState {
        &self.conversation.reasoning
    }
    pub(crate) fn restore_reasoning(&mut self, reasoning: crate::reasoning::ReasoningState) {
        self.conversation.reasoning = reasoning;
    }
    pub(crate) fn context_usage(&self) -> crate::session::ContextUsage {
        let (usage, server_reasoning_included) = self.conversation.managed.context_usage();
        crate::session::ContextUsage {
            usage: usage.cloned(),
            server_reasoning_included,
            is_estimate: self.conversation.managed.context_usage_is_estimate(),
        }
    }
    pub(crate) fn restore_context_usage(&mut self, u: &crate::session::ContextUsage) {
        self.conversation.managed.restore_context_usage(
            u.usage.as_ref(),
            u.server_reasoning_included,
            u.is_estimate,
        );
    }
    pub(crate) const fn force_compaction(&self) -> bool {
        self.conversation.force_compaction
    }
    pub(crate) const fn restore_force_compaction(&mut self, force: bool) {
        self.conversation.force_compaction = force;
    }
    pub(crate) fn snapshot_history(&self) -> Vec<ResponseItem> {
        self.conversation.managed.flattened_history()
    }
    pub(crate) const fn context_baseline(&self) -> &ContextBaseline {
        &self.context_baseline
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn resume(
        workspace: String,
        provider_session_id: Arc<str>,
        request_prefix: Arc<[ResponseItem]>,
        prompt_cache_key: Arc<str>,
        canonical_context: ResponseItem,
        history: Vec<ResponseItem>,
        loaded: Option<ResponseHistory>,
        client_authored: BTreeSet<String>,
        global_instructions: Option<Arc<str>>,
        context_baseline: Option<ContextBaseline>,
        continuation: Option<(&str, usize)>,
        continuation_policy: Option<ContinuationPolicy>,
    ) -> Result<Self> {
        let context_baseline =
            context_baseline.unwrap_or_else(|| ContextBaseline::reconstruct(&history));
        let mut conversation = ConversationState::finish_resume(
            canonical_context,
            continuation,
            continuation_policy,
            |init| ManagedSessionState::resume_loaded_with_continuation(history, loaded, init),
        )?;
        conversation
            .managed
            .restore_client_authored(client_authored);
        Ok(Self {
            workspace,
            provider_session_id,
            conversation,
            request_prefix,
            prompt_cache_key,
            preserve_inherited_delta: false,
            global_instructions,
            context_baseline,
        })
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn resume_history(
        workspace: String,
        provider_session_id: Arc<str>,
        request_prefix: Arc<[ResponseItem]>,
        prompt_cache_key: Arc<str>,
        canonical_context: ResponseItem,
        loaded: ResponseHistory,
        client_authored: BTreeSet<String>,
        global_instructions: Option<Arc<str>>,
        context_baseline: Option<ContextBaseline>,
        continuation: Option<(&str, usize)>,
        continuation_policy: Option<ContinuationPolicy>,
    ) -> Result<Self> {
        let context_baseline =
            context_baseline.unwrap_or_else(|| ContextBaseline::reconstruct_iter(&loaded));
        let mut conversation = ConversationState::finish_resume(
            canonical_context,
            continuation,
            continuation_policy,
            |init| ManagedSessionState::resume_history_with_continuation(loaded, init),
        )?;
        conversation
            .managed
            .restore_client_authored(client_authored);
        Ok(Self {
            workspace,
            provider_session_id,
            conversation,
            request_prefix,
            prompt_cache_key,
            preserve_inherited_delta: false,
            global_instructions,
            context_baseline,
        })
    }
}

impl ModelRun {
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn new(
        events: EventSink,
        provider_session_id: Arc<str>,
        config: Arc<ModelConfig>,
        client: ResponsesClientBox,
        transport_stats: Arc<TransportStats>,
        tools: Tools,
        prompt_cache: ModelPromptCache,
        context_source: ContextSource,
        host_context: Option<Arc<str>>,
    ) -> Self {
        let (model, thinking, service_tier) = (config.model, config.thinking, config.service_tier);
        let global_instructions = context_source.global_instructions();
        Self {
            events,
            provider_session_id,
            config,
            model,
            thinking,
            service_tier,
            client,
            transport_stats,
            started_at: Instant::now(),
            stats: RunStats::default(),
            session: None,
            active_tools: None,
            active_tool_calls: Vec::new(),
            tool_call_indices: BTreeMap::new(),
            tools,
            prompt_cache,
            context_source,
            host_context,
            global_instructions,
            execution_steps: None,
            x: RunExtras::default(),
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn from_checkpoint(
        events: EventSink,
        config: Arc<ModelConfig>,
        client: ResponsesClientBox,
        transport_stats: Arc<TransportStats>,
        tools: Tools,
        prompt_cache: ModelPromptCache,
        prepared: PreparedCheckpoint,
        host_context: Option<Arc<str>>,
    ) -> Self {
        let PreparedCheckpoint {
            checkpoint,
            runtime,
            context_source,
            selected_agents_md,
        } = prepared;
        let source = context_source.with_fallback_global(checkpoint.global_instructions.clone());
        let mut context = ContextState::new(selected_agents_md, checkpoint.context_baseline);
        context.restore_host_instructions(&checkpoint.conversation.managed, &config);
        let mut run = Self::new(
            events.clone(),
            Arc::clone(&checkpoint.provider_session_id),
            config,
            client,
            Arc::clone(&transport_stats),
            tools,
            prompt_cache,
            source,
            host_context,
        );
        let profile = RequestProfile::new(
            checkpoint.provider_session_id.to_string(),
            checkpoint.prompt_cache_key.to_string(),
            Arc::clone(&checkpoint.request_prefix),
        )
        .with_thread_id(events.request_id());
        let factory = ResponsesAttemptFactory::new(profile, events, transport_stats)
            .with_transport_fallback(&run.x.transport_fallback);
        run.active_tools = Some(runtime.control());
        run.session = Some(ModelSessionState {
            workspace: checkpoint.workspace,
            tools: runtime,
            factory,
            conversation: checkpoint.conversation,
            context,
            preserve_inherited_delta: checkpoint.preserve_inherited_delta,
        });
        run
    }

    pub(crate) fn set_before_tool_call(
        &mut self,
        hook: Option<Arc<dyn crate::execution::BeforeToolCall>>,
    ) {
        self.x.before_tool_call = hook;
    }
    pub(crate) fn set_deadline(&mut self, d: Option<crate::Deadline>, root: bool) {
        self.x.finish_check = root && d.is_some();
        self.x.root = root;
        self.x.deadline = d.map(deadline::Reminders::new);
    }
    pub(crate) fn set_before_compaction(
        &mut self,
        hook: Option<Arc<dyn crate::execution::BeforeCompaction>>,
    ) {
        self.x.before_compaction = hook;
    }
    pub(crate) fn set_after_compaction(
        &mut self,
        hook: Option<Arc<dyn crate::execution::AfterCompaction>>,
    ) {
        self.x.after_compaction = hook;
    }
    pub(crate) fn set_persistence_nudge(&mut self, policy: deadline::PersistenceNudge) {
        self.x.persistence_nudge = policy;
    }
    pub(crate) fn set_images(&mut self, images: ImageHistory) {
        self.x.images = images;
    }
    pub(crate) const fn set_compaction_thinking(&mut self, thinking: Option<Thinking>) {
        self.x.compaction_thinking = thinking;
    }
    pub(crate) const fn set_defaults(&mut self, defaults: crate::durability::Settings) {
        self.x.defaults = Some(defaults);
    }
    pub(crate) fn set_host_context(&mut self, host_context: Option<Arc<str>>) {
        self.host_context = host_context;
    }
    pub(crate) fn set_events(&mut self, events: EventSink) {
        if let Some(session) = &mut self.session {
            session.factory.set_events(events.clone());
        }
        self.events = events;
    }
    pub(crate) fn replace_client(&mut self, client: ResponsesClientBox) {
        self.client = client;
    }

    pub(crate) fn preconnect(
        &mut self,
    ) -> Option<crate::agent::execution::ExecutionFuture<'static, ()>> {
        self.prepare_session();
        let profile = RequestProfile::new(
            self.provider_session_id.to_string(),
            String::new(),
            Arc::from([]),
        )
        .with_thread_id(self.events.request_id());
        let factory = ResponsesAttemptFactory::new(
            profile,
            self.events.clone(),
            Arc::clone(&self.transport_stats),
        )
        .with_transport_fallback(&self.x.transport_fallback);
        self.client
            .preconnect(factory.connect(self.model, self.thinking, self.service_tier))
    }

    pub(crate) async fn shutdown(&mut self) {
        if let Some(tools) = &self.active_tools {
            tools.cancel().await;
        }
    }

    pub(crate) fn developer_notice_current(&self, prefix: &str, text: &str) -> bool {
        self.session
            .as_ref()
            .and_then(|s| {
                s.conversation
                    .managed
                    .history()
                    .filter_map(dev_input_text)
                    .filter(|t| t.starts_with(prefix))
                    .last()
            })
            .is_some_and(|latest| latest.ends_with(text))
    }

    pub(crate) fn append_developer_message(
        &mut self,
        text: String,
        supersede: Option<&str>,
        requested_workspace: Option<&str>,
    ) -> Result<ModelCheckpoint> {
        let item = ResponseItem::message(MessageRole::Developer, [ContentItem::input_text(text)]);
        if self.session.is_none() {
            self.session = Some(self.empty_session(requested_workspace)?);
        }
        let session = self.session.as_mut().ok_or_else(|| {
            NanocodeError::InvalidCheckpoint(
                "developer context did not establish a model session".into(),
            )
        })?;
        let m = &mut session.conversation.managed;
        if !self.x.pending_developer_messages.is_empty() {
            m.append_client(self.x.pending_developer_messages.drain(..));
        }
        if let Some(prefix) = supersede {
            m.supersede_client_authored(|i| {
                dev_input_text(i).is_some_and(|t| t.starts_with(prefix))
            });
        }
        m.append_client([item]);
        m.commit_tail();
        session.preserve_inherited_delta = true;
        Ok(session.checkpoint(true, self.global_instructions.clone()))
    }

    fn build_tools(&self, workspace: &str) -> ToolRuntime {
        tool_runtime(
            self.context_source.working_directory().unwrap_or(workspace),
            &self.config,
            &self.tools,
        )
    }

    fn prepared_matches(&self, p: &PreparedSession, workspace: &str) -> bool {
        p.workspace == workspace
            && Arc::ptr_eq(&p.config, &self.config)
            && p.model == self.model
            && p.request_id == self.events.request_id()
            && self.tools.catalog_revision().as_ref() == Some(&p.catalog)
    }

    fn prepare_session(&mut self) {
        if self.session.is_some() {
            self.x.prepared = None;
            return;
        }
        let Ok(workspace) = self.context_source.resolve_workspace(None) else {
            return;
        };
        if self
            .x
            .prepared
            .as_ref()
            .is_some_and(|p| self.prepared_matches(p, &workspace))
        {
            return;
        }
        self.x.prepared = None;
        let catalog = self.tools.catalog_revision();
        let tools = self.build_tools(&workspace);
        let Ok(factory) = self.attempt_factory(&tools) else {
            return;
        };
        if let Some(catalog) = catalog.filter(|c| self.tools.catalog_revision().as_ref() == Some(c))
        {
            self.x.prepared = Some(PreparedSession {
                workspace,
                config: Arc::clone(&self.config),
                model: self.model,
                request_id: self.events.request_id().to_owned(),
                catalog,
                tools,
                factory,
            });
        }
    }

    fn session_tools(&mut self, workspace: &str) -> Result<(ToolRuntime, ResponsesAttemptFactory)> {
        if let Some(PreparedSession {
            tools, mut factory, ..
        }) = self
            .x
            .prepared
            .take()
            .filter(|p| self.prepared_matches(p, workspace))
        {
            factory.set_events(self.events.clone());
            return Ok((tools, factory));
        }
        let tools = self.build_tools(workspace);
        let factory = self.attempt_factory(&tools)?;
        Ok((tools, factory))
    }

    fn empty_session(&mut self, requested_workspace: Option<&str>) -> Result<ModelSessionState> {
        let session = self.fresh_session(requested_workspace)?;
        self.active_tools = Some(session.tools.control());
        Ok(session)
    }

    pub(crate) fn side_checkpoint(
        &self,
        requested_workspace: Option<&str>,
    ) -> Result<ModelCheckpoint> {
        let fresh;
        let session = match &self.session {
            Some(s) => s,
            None => {
                fresh = self.fresh_session(requested_workspace)?;
                &fresh
            }
        };
        Ok(session.checkpoint(true, self.global_instructions.clone()))
    }

    fn fresh_session(&self, requested_workspace: Option<&str>) -> Result<ModelSessionState> {
        let workspace = requested_workspace.map_or_else(
            || self.context_source.resolve_workspace(None),
            |w| Ok(w.to_owned()),
        )?;
        let agents_md = self
            .context_source
            .project_instructions(&workspace)
            .map(Arc::<str>::from);
        let tools = self.build_tools(&workspace);
        let factory = self.attempt_factory(&tools)?;
        let context = ContextState::new(agents_md, ContextBaseline::Missing);
        let canonical = context
            .capture(
                &tools.context_directory(),
                &tools.context_shell(),
                self.context_source.execution_environment(),
            )
            .full_item();
        Ok(ModelSessionState {
            workspace,
            tools,
            factory,
            conversation: ConversationState::empty(canonical),
            context,
            preserve_inherited_delta: false,
        })
    }

    fn attempt_factory(&self, tools: &ToolRuntime) -> Result<ResponsesAttemptFactory> {
        attempt_factory(
            &self.events,
            &self.transport_stats,
            &self.provider_session_id,
            &self.prompt_cache,
            self.model,
            tools,
            &self.config,
        )
        .map(|f| f.with_transport_fallback(&self.x.transport_fallback))
    }

    fn responses_endpoint(&self) -> &str {
        match self.config.responses_transport {
            ResponsesTransport::WebSocket => &self.config.websocket_url,
            ResponsesTransport::Https => &self.config.api_base_url,
        }
    }
}

pub(crate) const fn spawned_tool_output_tokens(model: Model) -> usize {
    history_tool_output_tokens(model, tool_output_tokens(model, None))
}

fn resolve_non_tool_step<O>(step: ExecutionStep<O>) -> Result<Option<O>> {
    match step {
        ExecutionStep::Replay(output) => Ok(Some(output)),
        ExecutionStep::Execute => Ok(None),
        ExecutionStep::Interrupted => Err(NanocodeError::InvalidExecutionPolicy(
            "non-tool step was admitted with an interrupted tool outcome".into(),
        )),
    }
}

async fn begin_non_tool_step<I: Serialize, O: serde::de::DeserializeOwned>(
    steps: Option<&ExecutionSteps>,
    step_id: &str,
    kind: &str,
    input: &I,
) -> Result<Option<O>> {
    match steps {
        Some(steps) => resolve_non_tool_step(steps.begin(step_id, kind, input).await?),
        None => Ok(None),
    }
}

fn preserve_inherited_delta(managed: &ManagedSessionState) -> bool {
    !mutated(Mutation::ResumedDeltaCleared)
        && managed.previous_response_id().is_some()
        && managed.delta_start() < managed.history().len()
}

fn default_request_prefix(
    runtime: &ToolRuntime,
    config: &ModelConfig,
    model: Model,
    session_id: &str,
    prompt_cache_key: &str,
) -> Result<Arc<[ResponseItem]>> {
    let specs = model_tools(runtime, config, model, session_id);
    Ok(request_profile(
        session_id,
        prompt_cache_key,
        specs,
        &config.base_system_prompt(),
    )?
    .shared_prefix())
}

fn clear_code_only_schemas(history: &mut [ResponseItem]) -> bool {
    let mut changed = false;
    for item in history {
        match item {
            ResponseItem::ToolSearchOutput { tools, .. } if !tools.is_empty() => {
                tools.clear();
                changed = true;
            }
            ResponseItem::AdditionalTools { tools, .. } if !tools.is_empty() => {
                tools.clear();
                changed = true;
            }
            _ => {}
        }
    }
    changed
}

fn finish_prepared(
    mut checkpoint: ModelCheckpoint,
    runtime: ToolRuntime,
    context_source: ContextSource,
) -> PreparedCheckpoint {
    if runtime.is_code_only()
        && checkpoint.conversation.managed.history().any(|item| {
            matches!(item, ResponseItem::ToolSearchOutput { tools, .. } if !tools.is_empty())
                || matches!(item, ResponseItem::AdditionalTools { tools, .. } if !tools.is_empty())
        })
    {
        let mut history = checkpoint.conversation.managed.flattened_history();
        clear_code_only_schemas(&mut history);
        checkpoint
            .conversation
            .managed
            .replace_prepared_history(history);
        checkpoint.preserve_inherited_delta = false;
    }
    let selected_agents_md = context_source
        .project_instructions(checkpoint.workspace())
        .map(Arc::from);
    PreparedCheckpoint {
        checkpoint,
        runtime,
        context_source,
        selected_agents_md,
    }
}

pub(crate) fn prepare_checkpoint(
    checkpoint: ModelCheckpoint,
    config: &ModelConfig,
    tools: &Tools,
    context_source: ContextSource,
) -> PreparedCheckpoint {
    let runtime = tool_runtime(
        context_source
            .working_directory()
            .unwrap_or_else(|| checkpoint.workspace()),
        config,
        tools,
    );
    finish_prepared(checkpoint, runtime, context_source)
}

pub(crate) fn prepare_resumed_checkpoint(
    mut checkpoint: ModelCheckpoint,
    config: &ModelConfig,
    tools: &Tools,
    session_id: &str,
    context_source: ContextSource,
) -> Result<PreparedCheckpoint> {
    if checkpoint.conversation.prepare_replay_images() {
        checkpoint.preserve_inherited_delta = false;
    }
    if !config.store_responses {
        checkpoint.conversation.managed.reset_for_full_request();
        checkpoint.preserve_inherited_delta = false;
    }
    checkpoint.preserve_inherited_delta =
        preserve_inherited_delta(&checkpoint.conversation.managed);
    checkpoint.global_instructions = context_source
        .global_instructions()
        .or(checkpoint.global_instructions);
    let runtime = tool_runtime(
        context_source
            .working_directory()
            .unwrap_or_else(|| checkpoint.workspace()),
        config,
        tools,
    );
    if checkpoint.request_prefix.is_empty() {
        checkpoint.request_prefix = default_request_prefix(
            &runtime,
            config,
            config.model,
            session_id,
            checkpoint.prompt_cache_key(),
        )?;
    }
    Ok(finish_prepared(checkpoint, runtime, context_source))
}

pub(crate) fn prepare_history_checkpoint(
    resume: HistoryCheckpoint,
    config: &ModelConfig,
    tools: &Tools,
    session_id: &str,
    context_source: ContextSource,
) -> Result<PreparedCheckpoint> {
    let runtime = tool_runtime(
        context_source
            .working_directory()
            .unwrap_or(&resume.workspace),
        config,
        tools,
    );
    let prefix = default_request_prefix(
        &runtime,
        config,
        config.model,
        session_id,
        resume.prompt_cache_key.as_ref(),
    )?;
    let mut checkpoint = ModelCheckpoint::resume(
        resume.workspace,
        resume.provider_session_id,
        prefix,
        resume.prompt_cache_key,
        resume.canonical_context,
        resume.history,
        None,
        resume.client_authored,
        context_source.global_instructions(),
        resume.context_baseline,
        None,
        None,
    )?;
    checkpoint.restore_reasoning(resume.reasoning);
    checkpoint.restore_force_compaction(resume.force_compaction);
    Ok(finish_prepared(checkpoint, runtime, context_source))
}
