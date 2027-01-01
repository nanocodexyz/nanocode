use super::*;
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
