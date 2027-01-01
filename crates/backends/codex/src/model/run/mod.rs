pub(crate) mod facts;
mod lifecycle;
pub(crate) mod responses;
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

use lifecycle::*;
use responses::*;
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

pub(crate) enum ResumeHistory {
    Items(Vec<ResponseItem>),
    Shared(ResponseHistory),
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
        history: ResumeHistory,
        client_authored: BTreeSet<String>,
        global_instructions: Option<Arc<str>>,
        context_baseline: Option<ContextBaseline>,
        continuation: Option<(&str, usize)>,
        continuation_policy: Option<ContinuationPolicy>,
    ) -> Result<Self> {
        let context_baseline = context_baseline.unwrap_or_else(|| match &history {
            ResumeHistory::Items(items) => ContextBaseline::reconstruct(items),
            ResumeHistory::Shared(loaded) => ContextBaseline::reconstruct_iter(loaded),
        });
        let mut conversation = ConversationState::finish_resume(
            canonical_context,
            continuation,
            continuation_policy,
            |init| match history {
                ResumeHistory::Items(items) => {
                    ManagedSessionState::resume_loaded_with_continuation(items, None, init)
                }
                ResumeHistory::Shared(loaded) => {
                    ManagedSessionState::resume_history_with_continuation(loaded, init)
                }
            },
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
        ResumeHistory::Items(resume.history),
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

use std::collections::HashSet;

use crate::client::responses::StrictJsonSchema;
use nanocode_agent_core::{SideAnswer, backend::side_question_prompt, title};

const RUNNING_TOOL_OUTPUT: &str =
    "This tool call is still running in the main conversation; its result is not available yet.";

fn running_outputs(history: &[ResponseItem]) -> Vec<ResponseItem> {
    let answered: HashSet<&str> = history
        .iter()
        .filter_map(|item| match item {
            ResponseItem::FunctionCallOutput { call_id, .. }
            | ResponseItem::CustomToolCallOutput { call_id, .. } => Some(call_id.as_ref()),
            _ => None,
        })
        .collect();
    let body = || FunctionOutputBody::Text(RUNNING_TOOL_OUTPUT.into());
    history
        .iter()
        .filter_map(|item| match item {
            ResponseItem::FunctionCall { call_id, .. }
            | ResponseItem::LocalShellCall {
                call_id: Some(call_id),
                ..
            } if !answered.contains(call_id.as_ref()) => Some(ResponseItem::function_call_output(
                call_id.to_string(),
                body(),
            )),
            ResponseItem::CustomToolCall { call_id, name, .. }
                if !answered.contains(call_id.as_ref()) =>
            {
                Some(ResponseItem::custom_tool_output(
                    call_id.to_string(),
                    Some(name.to_string()),
                    body(),
                ))
            }
            _ => None,
        })
        .collect()
}

pub(crate) async fn generate_title(
    mut config: ModelConfig,
    connect: impl FnOnce(Arc<ModelConfig>) -> ResponsesClientBox,
    provider_session_id: &str,
    model: Model,
    thinking: Thinking,
    content: &str,
) -> Result<Option<String>> {
    let Some(input) = title::input(content) else {
        return Ok(None);
    };
    let thinking = if mutated(Mutation::TitleThinkingIgnored) {
        model.default_thinking()
    } else {
        thinking
    };
    config.retarget(model);
    config.strict_json_schema = Some(StrictJsonSchema::new("session_title", title::schema()));
    let (events, _rx) = EventSink::channel(provider_session_id.to_owned());
    let profile = request_profile(
        provider_session_id,
        provider_session_id,
        Vec::new(),
        title::INSTRUCTIONS,
    )?;
    let factory =
        ResponsesAttemptFactory::new(profile, events, Arc::new(TransportStats::default()));
    let history = ManagedSessionState::new(vec![ResponseItem::message(
        MessageRole::User,
        [ContentItem::input_text(input)],
    )])
    .generation_request();
    let ResponsesOutput::Generation(resp) = connect(Arc::new(config))
        .execute(factory.generation(1, &history, model, thinking, ServiceTier::Standard))
        .await?
        .into_output()
    else {
        return Err(NanocodeError::InvalidAttemptState {
            detail: "a session title returned a non-generation response",
        });
    };
    Ok(resp.final_message.as_deref().and_then(title::parse))
}

impl ModelCheckpoint {
    #[allow(clippy::too_many_arguments)]
    pub(crate) async fn side_question(
        &self,
        config: &ModelConfig,
        images: &ImageHistory,
        mut client: ResponsesClientBox,
        model: Model,
        thinking: Thinking,
        service_tier: ServiceTier,
        thread_id: &str,
        question: &str,
    ) -> Result<SideAnswer> {
        let (events, _rx) = EventSink::channel(thread_id.to_owned());
        let profile = RequestProfile::new(
            self.provider_session_id.to_string(),
            self.prompt_cache_key.to_string(),
            Arc::clone(&self.request_prefix),
        )
        .with_thread_id(thread_id);
        let factory =
            ResponsesAttemptFactory::new(profile, events, Arc::new(TransportStats::default()));
        let mut conv = self.conversation.clone();
        conv.managed.reset_for_full_request();
        let running = running_outputs(&conv.managed.flattened_history());
        conv.managed.append_client(running);
        conv.managed
            .append_client([context_notice(&side_question_prompt(question))]);
        let history = sent_history(&conv.managed.generation_request(), model, config);
        let effort = conv.reasoning.request_effort(
            model,
            thinking,
            config.supports_reasoning_effort_updates(model),
        );
        let req = factory.generation(
            1,
            &inline_images(images, history).await?,
            model,
            effort,
            service_tier,
        );
        let ResponsesOutput::Generation(resp) = client.execute(req).await?.into_output() else {
            return Err(NanocodeError::InvalidAttemptState {
                detail: "side question returned a non-generation response",
            });
        };
        let text = resp
            .final_message
            .filter(|t| !t.trim().is_empty())
            .ok_or_else(|| {
                NanocodeError::InvalidRequest(if resp.code_calls.is_empty() {
                    "the side question response contained no text".into()
                } else {
                    "the side question response called a tool instead of answering directly".into()
                })
            })?;
        let mut stats = RunStats::default();
        if let Some(usage) = &resp.usage {
            stats
                .usage
                .add(usage, model, service_tier.served(resp.service_tier));
        }
        Ok(SideAnswer::new(text, Some(stats.turn_usage())))
    }
}

use crate::client::responses::FunctionOutputContent as F;
use nanocode_durability::{agent_store_error, base64_data_url};
use nanocode_image::ImageWindow;

enum Rewrite {
    Omit(String),
    Inline(Box<str>),
}

fn images(item: &ResponseItem) -> Vec<&str> {
    match item {
        ResponseItem::Message { content, .. } => content
            .iter()
            .filter_map(|p| match p {
                ContentItem::InputImage { image_url, .. } => Some(&**image_url),
                ContentItem::InputImageFile { file_id, .. } => Some(&**file_id),
                _ => None,
            })
            .collect(),
        ResponseItem::FunctionCallOutput {
            output: FunctionOutputBody::Content(c),
            ..
        }
        | ResponseItem::CustomToolCallOutput {
            output: FunctionOutputBody::Content(c),
            ..
        } => c
            .iter()
            .filter_map(|p| match p {
                F::InputImage { image_url, .. } => Some(&**image_url),
                F::InputImageFile { file_id, .. } => Some(&**file_id),
                _ => None,
            })
            .collect(),
        _ => Vec::new(),
    }
}

fn rewrite(item: &mut ResponseItem, mut f: impl FnMut(&str) -> Option<Rewrite>) {
    match item {
        ResponseItem::Message { content, .. } => {
            for p in content {
                let rw = match p {
                    ContentItem::InputImage { image_url, .. } => f(image_url),
                    ContentItem::InputImageFile { file_id, .. } => f(file_id),
                    _ => continue,
                };
                match (rw, p) {
                    (Some(Rewrite::Omit(t)), p) => *p = ContentItem::InputText { text: t.into() },
                    (Some(Rewrite::Inline(u)), ContentItem::InputImage { image_url, .. }) => {
                        *image_url = u
                    }
                    _ => {}
                }
            }
        }
        ResponseItem::FunctionCallOutput {
            output: FunctionOutputBody::Content(c),
            ..
        }
        | ResponseItem::CustomToolCallOutput {
            output: FunctionOutputBody::Content(c),
            ..
        } => {
            for p in c {
                let rw = match p {
                    F::InputImage { image_url, .. } => f(image_url),
                    F::InputImageFile { file_id, .. } => f(file_id),
                    _ => continue,
                };
                match (rw, p) {
                    (Some(Rewrite::Omit(t)), p) => *p = F::InputText { text: t.into() },
                    (Some(Rewrite::Inline(u)), F::InputImage { image_url, .. }) => *image_url = u,
                    _ => {}
                }
            }
        }
        _ => {}
    }
}

fn rewrite_history(
    history: &RequestHistory,
    start: usize,
    continued: bool,
    mut f: impl FnMut(&str) -> Option<Rewrite>,
) -> RequestHistory {
    let items = history
        .full()
        .iter_from(start)
        .cloned()
        .map(|mut i| {
            rewrite(&mut i, &mut f);
            i
        })
        .collect();
    let mut sent = history.clone();
    sent.replace_from(start, items, continued);
    sent
}

fn evict_images(history: &RequestHistory, model: Model) -> RequestHistory {
    let limit = match model {
        Model::Glm53 | Model::Kimi | Model::Mimo | Model::Custom(_)
            if model.as_str().starts_with("@cf/") =>
        {
            ImageWindow::WORKERS_AI_GATEWAY
        }
        Model::Glm53 | Model::Kimi | Model::Mimo | Model::Custom(_) => ImageWindow::GATEWAY,
        _ => ImageWindow::CODEX,
    };
    let full = history.full();
    let Some(start) = full.images_before(full.len()).1 else {
        return history.clone();
    };
    let (sent_before, _) = full.images_before(history.incremental_start());
    let mut bounded: Vec<_> = full
        .iter_from(start)
        .flat_map(images)
        .map(|img| {
            let rw = base64_data_url(img).and_then(|(_, data)| {
                Some(match limit.bound(data)? {
                    Ok((d, mt)) => {
                        Rewrite::Inline(format!("data:{mt};base64,{d}").into_boxed_str())
                    }
                    Err(t) => Rewrite::Omit(t.to_owned()),
                })
            });
            (img.len(), rw)
        })
        .collect();
    let sizes: Vec<usize> = bounded
        .iter()
        .map(|(sz, rw)| match rw {
            Some(Rewrite::Inline(u)) => u.len(),
            Some(Rewrite::Omit(_)) => 0,
            None => *sz,
        })
        .collect();
    let evicted = limit.evicted_sizes(&sizes);
    let (mut ordinal, mut changed) = (0, false);
    let continued = limit.evicted_sizes(&sizes[..sent_before.min(sizes.len())]) == evicted;
    let sent = rewrite_history(history, start, continued, |img| {
        ordinal += 1;
        let rw = if ordinal <= evicted {
            Some(Rewrite::Omit(limit.omitted(img)))
        } else {
            bounded[ordinal - 1].1.take()
        };
        changed |= rw.is_some();
        rw
    });
    if changed { sent } else { history.clone() }
}

fn omit_images(history: &RequestHistory) -> Option<RequestHistory> {
    let start = history.full().images_before(history.full().len()).1?;
    Some(rewrite_history(history, start, false, |_| {
        Some(Rewrite::Omit(
            "[image omitted after the provider rejected its data]".into(),
        ))
    }))
}

use crate::model::telemetry::UsageCost;

#[derive(Deserialize, Serialize)]
struct CurrentExecution {
    phase: ExecutionPhase,
    #[serde(default)]
    instruction_revision: Option<u64>,
    workspace: String,
    canonical_context: ResponseItem,
    #[serde(default)]
    client_authored: BTreeSet<String>,
    context_baseline: ContextBaseline,
    #[serde(default)]
    reasoning: crate::reasoning::ReasoningState,
    #[serde(default)]
    context_usage: Option<Usage>,
    #[serde(default)]
    server_reasoning_included: bool,
    #[serde(default)]
    context_usage_is_estimate: bool,
    prompt_cache_key: String,
    model: String,
    effort: Thinking,
    #[serde(flatten, with = "crate::service_tier_serde")]
    service_tier: ServiceTier,
    reasoning_mode: String,
    model_id_prefix: Option<String>,
    store_responses: bool,
    #[serde(with = "stored_stats")]
    stats: RunStats,
    #[serde(default)]
    operation_started_at: Option<Duration>,
    usage_reported: bool,
    usage_cost: Option<crate::client::pricing::EstimatedUsdCost>,
    warmup_reported: bool,
    warmup_cost: Option<crate::client::pricing::EstimatedUsdCost>,
    context_window_tokens: u64,
    force_compaction: bool,
    #[serde(default, skip_serializing_if = "TurnCompaction::is_default")]
    turn_compaction: TurnCompaction,
    tool_call_indices: BTreeMap<Box<str>, u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    previous_response_id: Option<String>,
    #[serde(default, skip_serializing_if = "is_zero")]
    delta_start: usize,
}

#[expect(clippy::trivially_copy_pass_by_ref)]
const fn is_zero(v: &usize) -> bool {
    *v == 0
}

mod stored_stats {
    use super::RunStats;
    use serde::{Deserialize as _, Deserializer, Serialize as _, Serializer, de, ser};
    use serde_json::Value;

    pub(super) fn serialize<S: Serializer>(stats: &RunStats, s: S) -> Result<S::Ok, S::Error> {
        let mut v = serde_json::to_value(stats).map_err(ser::Error::custom)?;
        prune(&mut v);
        v.serialize(s)
    }

    pub(super) fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<RunStats, D::Error> {
        let mut base = serde_json::to_value(RunStats::default()).map_err(de::Error::custom)?;
        merge(&mut base, Value::deserialize(d)?);
        serde_json::from_value(base).map_err(de::Error::custom)
    }

    fn prune(v: &mut Value) -> bool {
        match v {
            Value::Null => true,
            Value::Number(n) => n.as_f64() == Some(0.0),
            Value::Object(m) => {
                m.retain(|_, f| !prune(f));
                m.is_empty()
            }
            _ => false,
        }
    }

    fn merge(base: &mut Value, overlay: Value) {
        match (base, overlay) {
            (Value::Object(b), Value::Object(o)) => {
                for (k, v) in o {
                    match b.get_mut(&k) {
                        Some(field) => merge(field, v),
                        None => {
                            b.insert(k, v);
                        }
                    }
                }
            }
            (b, o) => *b = o,
        }
    }
}

#[derive(Clone, Copy, Deserialize, Serialize, PartialEq, Eq)]
pub(super) enum ExecutionPhase {
    Warmup,
    PrepareTurn,
    Generate,
    Compact,
}

impl ModelRun {
    pub(super) async fn restore_execution(
        &mut self,
        requested_workspace: Option<&str>,
        logical_turn: u64,
    ) -> Result<Option<(ModelSessionState, ExecutionPhase)>> {
        let Some(steps) = &self.execution_steps else {
            return Ok(None);
        };
        if let Some(facts) = steps.facts().filter(|f| f.keeps_only_facts()) {
            if !steps.resumes_from_facts().await? {
                return Ok(None);
            }
            let unprepared = facts.read(crate::durability::CodexFold::unprepared).await?;
            let mut session = self.session.take().ok_or_else(|| {
                NanocodeError::InvalidExecutionPolicy(
                    "a facts-only Codex turn resumed without the session its facts rebuilt".into(),
                )
            })?;
            session.validate_workspace(requested_workspace)?;
            session.factory = session.factory.for_logical_turn(logical_turn);
            session
                .conversation
                .prepare_request_policy(self.continuation_policy());
            if unprepared {
                session.context.require_full_reinjection();
                return Ok(Some((session, ExecutionPhase::PrepareTurn)));
            }
            return Ok(Some((session, ExecutionPhase::Generate)));
        }
        let Some((mut saved, mut history, mut prefix)) =
            steps.continuation::<CurrentExecution>().await?
        else {
            return Ok(None);
        };
        if saved.stats.model_calls == u32::MAX {
            return Err(NanocodeError::InvalidExecutionPolicy(
                "invalid execution continuation".into(),
            ));
        }
        saved.reasoning.validate(&history)?;
        let mut session = self.empty_session(Some(&saved.workspace))?;
        session.validate_workspace(requested_workspace)?;
        let restored_model: Model = saved
            .model
            .parse()
            .map_err(NanocodeError::InvalidExecutionPolicy)?;
        let reasoning_mode: crate::ReasoningMode = saved
            .reasoning_mode
            .parse()
            .map_err(NanocodeError::InvalidExecutionPolicy)?;
        let (mut prefix_changed, mut history_changed) = (false, false);
        if session.tools.is_code_only() {
            history_changed = clear_code_only_schemas(&mut history);
            let has_exec = prefix.iter().any(|i| {
                matches!(i, ResponseItem::AdditionalTools { tools, .. } if tools.iter().any(|t| {
                    matches!(t, ToolDefinition::Custom { name, .. } | ToolDefinition::Function { name, .. } if name.as_ref() == "exec")
                }))
            });
            if mutated(Mutation::LegacyRestoreSplicesLiveTools) || !has_exec {
                let at = prefix
                    .iter()
                    .position(|i| matches!(i, ResponseItem::AdditionalTools { .. }))
                    .unwrap_or(prefix.len());
                prefix.retain(|i| !matches!(i, ResponseItem::AdditionalTools { .. }));
                clear_code_only_schemas(&mut prefix);
                let src = if mutated(Mutation::LegacyRestoreSplicesLiveTools) {
                    session.factory.profile().shared_prefix()
                } else {
                    default_request_prefix(
                        &session.tools,
                        &self.config,
                        restored_model,
                        &self.provider_session_id,
                        &saved.prompt_cache_key,
                    )?
                };
                prefix.splice(
                    at..at,
                    src.iter()
                        .filter(|i| matches!(i, ResponseItem::AdditionalTools { .. }))
                        .cloned(),
                );
                prefix_changed = true;
            }
        }
        self.model = restored_model;
        self.thinking = saved.effort;
        self.service_tier = saved.service_tier;
        let cfg = Arc::make_mut(&mut self.config);
        cfg.reasoning_mode = reasoning_mode;
        cfg.model_id_prefix = saved.model_id_prefix.clone().map(Arc::from);
        cfg.store_responses = saved.store_responses;
        cfg.context_window_tokens = saved.context_window_tokens;
        self.x.turn_compaction = saved.turn_compaction;
        self.x.instruction_revision = saved.instruction_revision;
        session.factory = session
            .factory
            .with_request_content(
                saved.prompt_cache_key,
                prefix.into(),
                saved.model_id_prefix,
                reasoning_mode,
                saved.store_responses,
            )
            .for_logical_turn(logical_turn);
        let cont = (!prefix_changed && !history_changed && self.config.store_responses)
            .then(|| {
                saved
                    .previous_response_id
                    .as_deref()
                    .map(|id| (id, saved.delta_start))
            })
            .flatten();
        session.conversation = if history.is_empty() && saved.phase == ExecutionPhase::Compact {
            ConversationState::empty(saved.canonical_context)
        } else {
            ConversationState::finish_resume(
                saved.canonical_context,
                cont,
                Some(self.continuation_policy()),
                |init| ManagedSessionState::resume_loaded_with_continuation(history, None, init),
            )?
        };
        let m = &mut session.conversation.managed;
        m.restore_client_authored(saved.client_authored);
        m.restore_context_usage(
            saved.context_usage.as_ref(),
            saved.server_reasoning_included,
            saved.context_usage_is_estimate,
        );
        session.conversation.reasoning = saved.reasoning;
        session.conversation.force_compaction = saved.force_compaction;
        session
            .conversation
            .prepare_request_policy(self.continuation_policy());
        if cont.is_none() {
            session.conversation.managed.reset_for_full_request();
        }
        session.preserve_inherited_delta = preserve_inherited_delta(&session.conversation.managed);
        session.context = ContextState::new(
            self.context_source
                .project_instructions(&saved.workspace)
                .map(Arc::<str>::from),
            saved.context_baseline,
        );
        session
            .context
            .restore_host_instructions(&session.conversation.managed, &self.config);
        saved.stats.last_response_id = None;
        saved.stats.usage.cost = UsageCost::restored(saved.usage_reported, saved.usage_cost);
        saved.stats.warmup_usage.cost =
            UsageCost::restored(saved.warmup_reported, saved.warmup_cost);
        self.stats = saved.stats;
        if let Some(origin) = saved.operation_started_at {
            self.x.elapsed_before_attempt = self
                .x
                .operation_started_at
                .and_then(|s| s.checked_sub(origin))
                .unwrap_or_default();
            self.x.operation_started_at = Some(origin);
        }
        self.tool_call_indices = saved.tool_call_indices;
        self.active_tools
            .as_ref()
            .expect("restored tools")
            .begin_turn();
        Ok(Some((session, saved.phase)))
    }

    pub(super) fn restore_runtime(
        &mut self,
        configured: (Arc<ModelConfig>, Model),
        logical_turn: u64,
    ) -> Result<()> {
        let changed = !Arc::ptr_eq(&self.config, &configured.0);
        (self.config, self.model) = configured;
        if !changed {
            return Ok(());
        }
        if let Some(mut session) = self.session.take() {
            let cur = self.attempt_factory(&session.tools)?;
            session.factory = session
                .factory
                .with_request_content(
                    cur.profile().prompt_cache_key().to_owned(),
                    cur.profile().shared_prefix(),
                    self.config.model_id_prefix.as_deref().map(str::to_owned),
                    self.config.reasoning_mode,
                    self.config.store_responses,
                )
                .for_logical_turn(logical_turn);
            self.session = Some(session);
        }
        Ok(())
    }

    pub(super) fn record_transport(&mut self) {
        self.stats
            .apply_transport(self.transport_stats.since(self.x.transport_baseline));
        self.x.transport_baseline = self.transport_stats.snapshot();
    }

    pub(super) async fn retain_execution(
        &mut self,
        session: &mut ModelSessionState,
        phase: ExecutionPhase,
    ) -> Result<()> {
        self.retain_then_begin::<()>(session, phase, None)
            .await
            .map(drop)
    }

    pub(super) async fn retain_before_model_call(
        &mut self,
        session: &mut ModelSessionState,
        call_index: u32,
    ) -> Result<Option<ExecutionStep<RecordedModelResult>>> {
        self.retain_then_begin(
            session,
            ExecutionPhase::Generate,
            Some((model_step_id(call_index), "model_call")),
        )
        .await
    }

    async fn retain_then_begin<O: serde::de::DeserializeOwned>(
        &mut self,
        session: &mut ModelSessionState,
        phase: ExecutionPhase,
        next_step: Option<(String, &str)>,
    ) -> Result<Option<ExecutionStep<O>>> {
        session.conversation.managed.commit_tail();
        if self.execution_steps.is_none() {
            return Ok(None);
        }
        self.record_transport();
        let steps = self.execution_steps.as_ref().expect("durable execution");
        let m = &session.conversation.managed;
        let (ctx_usage, server_reasoning) = m.context_usage();
        let saved = CurrentExecution {
            phase,
            instruction_revision: self.x.instruction_revision,
            workspace: session.workspace.clone(),
            canonical_context: (*session.conversation.canonical_context).clone(),
            client_authored: m.client_authored().clone(),
            context_baseline: session.context.baseline(),
            reasoning: session.conversation.reasoning.clone(),
            context_usage: ctx_usage.cloned(),
            server_reasoning_included: server_reasoning,
            context_usage_is_estimate: m.context_usage_is_estimate(),
            prompt_cache_key: session.factory.profile().prompt_cache_key().to_owned(),
            model: self.model.as_str().to_owned(),
            effort: self.thinking,
            service_tier: self.service_tier,
            reasoning_mode: self.config.reasoning_mode.as_str().to_owned(),
            model_id_prefix: self.config.model_id_prefix.as_deref().map(str::to_owned),
            store_responses: self.config.store_responses,
            stats: self.stats.clone(),
            operation_started_at: self.x.operation_started_at,
            usage_reported: self.stats.usage.cost.reported(),
            usage_cost: self.stats.usage.cost.estimated().cloned(),
            warmup_reported: self.stats.warmup_usage.cost.reported(),
            warmup_cost: self.stats.warmup_usage.cost.estimated().cloned(),
            context_window_tokens: self.config.context_window_tokens,
            force_compaction: session.conversation.force_compaction,
            turn_compaction: self.x.turn_compaction,
            tool_call_indices: self.tool_call_indices.clone(),
            previous_response_id: m.previous_response_id().map(str::to_owned),
            delta_start: m.delta_start(),
        };
        let history = m.shared_history();
        let prefix = session.factory.profile().shared_prefix();
        if phase == ExecutionPhase::PrepareTurn && next_step.is_none() {
            steps.advance_deferred(&saved, history, prefix).await?;
            return Ok(None);
        }
        steps
            .advance(
                &saved,
                history,
                prefix,
                next_step.map(|(id, k)| (id, k, &())),
            )
            .await
    }
}

async fn inline_images(limit: &ImageHistory, history: RequestHistory) -> Result<RequestHistory> {
    let full = history.full();
    let (_, Some(first)) = full.images_before(full.len()) else {
        return Ok(history);
    };
    let (mut start, mut loaded) = (None, HashMap::new());
    for (offset, item) in full.iter_from(first).enumerate() {
        for url in images(item) {
            if !loaded.contains_key(url)
                && let Some(data) = limit.inline(url).await.map_err(agent_store_error)?
            {
                start.get_or_insert(first + offset);
                loaded.insert(url.to_owned(), data.into_boxed_str());
            }
        }
    }
    let Some(start) = start else {
        return Ok(history);
    };
    Ok(rewrite_history(&history, start, true, |url| {
        loaded.get(url).cloned().map(Rewrite::Inline)
    }))
}
