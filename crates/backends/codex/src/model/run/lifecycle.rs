use super::*;
use crate::ErrorExt as _;
use crate::execution::{AfterCompactionRequest, BeforeCompactionRequest, CompactionReceipt};

#[derive(Deserialize, Serialize)]
pub(super) struct WarmupExecution {
    pub(super) response_id: String,
    pub(super) attempt: u32,
    pub(super) connection_generation: u32,
    pub(super) usage: Option<Usage>,
    pub(super) server_reasoning_included: bool,
    #[serde(skip)]
    transport_continuation_valid: bool,
}

pub(super) struct WarmupOutcome {
    pub(super) baseline_established: bool,
    pub(super) response_id: Option<String>,
    pub(super) server_reasoning_included: bool,
}

struct CompactionLifecycle<'a> {
    events: &'a EventSink,
    stats: &'a mut RunStats,
    span: nanocode_trace::Span,
    after_model_call_index: u32,
    started_at: Instant,
    finished: bool,
}

impl CompactionLifecycle<'_> {
    fn fail(&mut self, error: &str) -> Result<()> {
        self.finished = true;
        let duration_ns = elapsed_ns(self.started_at);
        record_span_status(&self.span, false, duration_ns);
        self.stats.model_duration_ns += duration_ns;
        self.stats.compaction_duration_ns += duration_ns;
        self.events.emit(
            AgentEventKind::ModelCompactionFailed,
            json!({
                "after_model_call_index": self.after_model_call_index,
                "duration_ns": duration_ns,
                "error": error,
            }),
        )?;
        Ok(())
    }
}

impl Drop for CompactionLifecycle<'_> {
    fn drop(&mut self) {
        if !self.finished {
            let _ = self.fail("compaction cancelled");
        }
    }
}

#[derive(Deserialize, Serialize)]
#[serde(untagged)]
enum RecordedCompactionOutcome {
    Success(RecordedCompactionResult),
    Failure {
        compaction_error: String,
        #[serde(default)]
        requires_session_stop: bool,
        #[serde(default)]
        recovery: crate::error::CompactionRecovery,
    },
}

#[derive(Deserialize, Serialize)]
struct RecordedCompactionResult {
    response_id: String,
    status: String,
    item: ResponseItem,
    usage: Option<Usage>,
    attempt: u32,
    connection_generation: u32,
    server_reasoning_included: bool,
    duration_ns: u64,
    time_to_first_event_ns: u64,
    time_to_first_output_ns: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    service_tier: Option<ServiceTier>,
}

pub(super) enum ModelTaskOutcome {
    Completed(String),
    Cancelled(super::CancelKind),
}

#[derive(Clone, Copy)]
pub(super) enum CompactionPhase {
    PreTurn,
    MidTurn,
}

#[derive(Clone, Copy)]
pub(super) struct CompactionEffort {
    pub(super) request: Thinking,
    pub(super) effort: Thinking,
    pub(super) update: bool,
}

pub(super) struct CompactionOutcome {
    pub(super) item: ResponseItem,
    pub(super) context: Option<ResponseItem>,
    pub(super) status: String,
    pub(super) usage: Option<Usage>,
    pub(super) server_reasoning_included: bool,
    pub(super) after_model_call_index: u32,
    pub(super) response_id: String,
    pub(super) attempt: u32,
    pub(super) connection_generation: u32,
    pub(super) duration_ns: u64,
    pub(super) time_to_first_event_ns: u64,
    pub(super) time_to_first_output_ns: Option<u64>,
}

fn post_compaction_item(context: Option<String>) -> Option<ResponseItem> {
    (!crate::sim::mutated(crate::sim::Mutation::PostCompactionContextDropped))
        .then(|| {
            context
                .as_deref()
                .filter(|t| !t.is_empty())
                .map(context_notice)
        })
        .flatten()
}

impl ModelRun {
    fn compaction_boundary(&self, factory: &ResponsesAttemptFactory, step_id: &str) -> String {
        let op = self.execution_steps.as_ref().map_or_else(
            || factory.profile().turn_id(),
            |s| s.operation_id().to_owned(),
        );
        format!("{}:{op}:{step_id}", self.events.request_id())
    }

    pub(super) fn auto_compact_token_limit(&self) -> Option<u64> {
        let window = self.config.context_window_tokens;
        Some(self.config.auto_compact_token_limit.map_or_else(
            || compaction::default_auto_compact_token_limit(self.model.as_str(), window),
            |limit| limit.min(window),
        ))
    }

    pub(super) fn compaction_effort(
        &self,
        reasoning: &crate::reasoning::ReasoningState,
    ) -> CompactionEffort {
        let supported = self.config.supports_reasoning_effort_updates(self.model);
        let request = reasoning.request_effort(self.model, self.thinking, supported);
        let current = reasoning.effective_effort(self.model, self.thinking, supported);
        let effort = self
            .x
            .compaction_thinking
            .filter(|e| supported && self.model.supports_thinking(*e))
            .unwrap_or(current);
        CompactionEffort {
            request,
            effort,
            update: effort != current,
        }
    }

    pub(super) async fn maybe_compact(
        &mut self,
        after_model_call_index: u32,
        session: &mut ModelSessionState,
        fork_snapshots: &watch::Sender<Option<ModelCheckpoint>>,
        phase: CompactionPhase,
    ) -> Result<bool> {
        if let Some(policy) = self.config.working_state {
            session.conversation.managed.apply_working_state(policy);
        }
        let Some(limit) = self.auto_compact_token_limit() else {
            return Ok(false);
        };
        let active_tokens = session.conversation.managed.active_context_tokens();
        if !session.conversation.force_compaction {
            if active_tokens < limit {
                return Ok(false);
            }
            if self.x.turn_compaction == TurnCompaction::AwaitingRelief
                && !crate::sim::mutated(crate::sim::Mutation::CompactionUnbounded)
            {
                return Err(crate::error::CompactionStalled.into_error());
            }
        }
        if self.x.before_compaction.is_some()
            && !crate::sim::mutated(crate::sim::Mutation::PreCompactionSnapshotStale)
        {
            Self::publish_fork_snapshot(session, fork_snapshots, self.global_instructions.as_ref());
        }
        let outcome = self
            .perform_compaction(
                after_model_call_index,
                session.conversation.managed.compaction_request(),
                active_tokens,
                limit,
                &session.factory,
                self.compaction_effort(&session.conversation.reasoning),
                None,
            )
            .await?;
        self.apply_compaction(
            session,
            phase,
            matches!(phase, CompactionPhase::PreTurn),
            outcome,
        )
        .await?;
        self.x.turn_compaction = TurnCompaction::AwaitingRelief;
        Ok(true)
    }

    pub(super) async fn apply_compaction(
        &mut self,
        session: &mut ModelSessionState,
        phase: CompactionPhase,
        pre_turn_fact: bool,
        outcome: CompactionOutcome,
    ) -> Result<()> {
        let prefix = session.factory.profile().prefix();
        session
            .conversation
            .managed
            .observe_server_reasoning(outcome.server_reasoning_included);
        match phase {
            CompactionPhase::PreTurn => {
                session
                    .conversation
                    .install_pre_turn_compaction(outcome.item, prefix);
            }
            CompactionPhase::MidTurn => {
                let snapshot =
                    session
                        .context
                        .snapshot()
                        .ok_or(NanocodeError::InvalidAttemptState {
                            detail: "mid-turn compaction is missing its context snapshot",
                        })?;
                let budget = self.turn_budget(&session.conversation, BudgetPhase::Compact)?;
                session.conversation.install_mid_turn_compaction(
                    outcome.item,
                    developer_context(
                        &self.config,
                        self.thinking,
                        session.tools.contains("spawn_agent"),
                    ),
                    snapshot.full_item(),
                    prefix,
                );
                if let Some(item) = budget {
                    session.conversation.managed.append([item]);
                }
            }
        }
        session.conversation.managed.append(outcome.context);
        super::facts::fact_compaction(
            self.execution_steps.as_ref(),
            session.factory.profile().logical_turn(),
            self.x.defaults,
            &sent_history(
                &session.conversation.managed.generation_request(),
                self.model,
                &self.config,
            ),
            pre_turn_fact,
            self.model.as_str(),
            &outcome.status,
            outcome.usage.as_ref(),
        )
        .await?;
        self.events.emit(
            AgentEventKind::ModelCompactionCompleted,
            json!({
                "after_model_call_index": outcome.after_model_call_index,
                "response_id": outcome.response_id,
                "attempt": outcome.attempt,
                "connection_generation": outcome.connection_generation,
                "status": outcome.status,
                "duration_ns": outcome.duration_ns,
                "time_to_first_event_ns": outcome.time_to_first_event_ns,
                "time_to_first_output_ns": outcome.time_to_first_output_ns,
                "usage": outcome.usage,
            }),
        )?;
        session.conversation.force_compaction = false;
        Ok(())
    }

    pub(super) fn sends_warmup(&self) -> bool {
        !matches!(self.config.responses_transport, ResponsesTransport::Https)
            && self.config.websocket_warmup
    }

    pub(super) async fn perform_warmup(
        &mut self,
        factory: &ResponsesAttemptFactory,
        request_effort: Thinking,
    ) -> Result<WarmupOutcome> {
        if !self.sends_warmup() {
            return Ok(WarmupOutcome {
                baseline_established: false,
                response_id: None,
                server_reasoning_included: false,
            });
        }
        let started_at = Instant::now();
        self.events.emit(
            AgentEventKind::ModelWarmupStarted,
            json!({
                "model": self.model.as_str(),
                "prompt_cache_key": factory.profile().prompt_cache_key(),
            }),
        )?;
        let span = warmup_span(&self.config, self.model);
        if let Some(content) = serialize_trace_content(factory.profile().prefix()) {
            record_span_content(&span, "model.input", &content);
        }
        let shared = self
            .execution_steps
            .is_none()
            .then(|| self.prompt_cache.shared().cloned())
            .flatten();
        let mut shared_prefix_warmed = false;
        let outcome = if let Some(cache) = shared {
            match cache.entry(self.model, factory.profile()).await {
                Ok(entry) => {
                    let mut execution = None;
                    entry
                        .get_or_try_init(|| async {
                            execution =
                                Some(self.execute_warmup(factory, &span, request_effort).await?);
                            Ok(())
                        })
                        .await
                        .map(|()| {
                            shared_prefix_warmed = execution.is_none();
                            execution.flatten()
                        })
                }
                Err(error) => Err(error),
            }
        } else {
            self.execute_warmup(factory, &span, request_effort).await
        };
        let execution = match outcome {
            Ok(outcome) => outcome,
            Err(error) => {
                let duration_ns = elapsed_ns(started_at);
                record_span_status(&span, false, duration_ns);
                self.stats.warmup_duration_ns += duration_ns;
                self.events.emit(
                    AgentEventKind::ModelWarmupFailed,
                    json!({ "duration_ns": duration_ns, "error": error.to_string() }),
                )?;
                return Err(error);
            }
        };
        let duration_ns = elapsed_ns(started_at);
        if execution.is_none() && !shared_prefix_warmed {
            record_span_status(&span, false, duration_ns);
            self.stats.warmup_duration_ns += duration_ns;
            self.events.emit(
                AgentEventKind::ModelWarmupFailed,
                json!({ "duration_ns": duration_ns, "error": "replayed a failed warmup" }),
            )?;
            return Ok(WarmupOutcome {
                baseline_established: false,
                response_id: None,
                server_reasoning_included: false,
            });
        }
        let (response_id, source, attempt, connection_generation, usage, server_reasoning_included) =
            if let Some(exec) = execution {
                if let Some(usage) = &exec.usage {
                    self.stats
                        .warmup_usage
                        .add(usage, self.model, self.service_tier);
                }
                (
                    exec.transport_continuation_valid
                        .then_some(exec.response_id),
                    "response",
                    Some(exec.attempt),
                    Some(exec.connection_generation),
                    exec.usage,
                    exec.server_reasoning_included,
                )
            } else {
                (None, "shared_prefix", None, None, None, false)
            };
        span.record("warmup.source", source);
        if let Some(usage) = &usage {
            record_usage(&span, usage, self.model, self.service_tier);
        }
        record_span_status(&span, true, duration_ns);
        self.stats.warmup_duration_ns += duration_ns;
        self.stats.last_response_id.clone_from(&response_id);
        let mut payload = json!({
            "source": source,
            "duration_ns": duration_ns,
            "usage": usage.as_ref(),
        });
        set_opt(&mut payload, "response_id", response_id.as_deref());
        set_opt(&mut payload, "attempt", attempt);
        set_opt(&mut payload, "connection_generation", connection_generation);
        self.events
            .emit(AgentEventKind::ModelWarmupCompleted, payload)?;
        Ok(WarmupOutcome {
            baseline_established: true,
            response_id,
            server_reasoning_included,
        })
    }

    async fn execute_warmup(
        &mut self,
        factory: &ResponsesAttemptFactory,
        span: &nanocode_trace::Span,
        request_effort: Thinking,
    ) -> Result<Option<WarmupExecution>> {
        if let Some(steps) = &self.execution_steps
            && let ExecutionStep::Replay(output) = steps
                .begin::<_, Option<WarmupExecution>>("warmup", "warmup", &())
                .await?
        {
            return Ok(output);
        }
        let success = match self
            .client
            .execute(factory.warmup(self.model, request_effort, self.service_tier))
            .instrument(span.clone())
            .await
        {
            Ok(success) => success,
            Err(error) => {
                let error = NanocodeError::from(error);
                if !error
                    .responses_error()
                    .is_some_and(ResponsesError::is_misalignment_policy_violation)
                    && let Some(steps) = &self.execution_steps
                {
                    steps.complete("warmup", &None::<WarmupExecution>).await?;
                }
                return Err(error);
            }
        };
        let (attempt, connection_generation, server_reasoning_included) = (
            success.attempt(),
            success.connection_generation(),
            success.server_reasoning_included(),
        );
        let ResponsesOutput::Warmup(response) = success.into_output() else {
            span.record("status", "failed");
            span.record("otel.status_code", "ERROR");
            return Err(NanocodeError::InvalidAttemptState {
                detail: "warmup returned a non-warmup response",
            });
        };
        let output = WarmupExecution {
            response_id: response.id,
            attempt,
            connection_generation,
            usage: response.usage,
            server_reasoning_included,
            transport_continuation_valid: true,
        };
        if let Some(steps) = &self.execution_steps {
            steps.complete("warmup", &Some(&output)).await?;
        }
        Ok(Some(output))
    }

    #[expect(clippy::too_many_arguments)]
    pub(super) async fn perform_compaction(
        &mut self,
        after_model_call_index: u32,
        mut history: RequestHistory,
        active_context_tokens: u64,
        auto_compact_token_limit: u64,
        factory: &ResponsesAttemptFactory,
        effort: CompactionEffort,
        instructions: Option<&str>,
    ) -> Result<CompactionOutcome> {
        let step_id = format!("compaction-{after_model_call_index}");
        let (model, service_tier) = (self.model, self.service_tier);

        if let Some(hook) = &self.x.before_compaction {
            let pre_step = format!("before-{step_id}");
            let request = BeforeCompactionRequest::from_history(
                self.compaction_boundary(factory, &pre_step),
                self.events.request_id().to_owned(),
                self.provider_session_id.to_string(),
                history.full(),
            );
            if let Some(receipt) = begin_non_tool_step::<_, CompactionReceipt>(
                self.execution_steps.as_ref(),
                &pre_step,
                "before_compaction",
                &request,
            )
            .await?
            {
                receipt.validate()?;
            } else {
                let receipt = hook.preserve(request).await?;
                receipt.validate()?;
                if let Some(steps) = &self.execution_steps {
                    steps.complete(&pre_step, &receipt).await?;
                }
            }
        }
        history.fit_context_window(
            factory.profile().prefix(),
            self.config.context_window_tokens,
        );
        if effort.update {
            history.push(ResponseItem::configuration_update(
                model.wire_thinking(effort.effort),
            ));
        }
        let history = sent_history(&history, model, &self.config);
        let started_at = Instant::now();
        self.stats.compactions += 1;
        self.events.emit(
            AgentEventKind::ModelCompactionStarted,
            json!({
                "after_model_call_index": after_model_call_index,
                "active_context_tokens": active_context_tokens,
                "auto_compact_token_limit": auto_compact_token_limit,
                "previous_response_id": history.previous_response_id(),
            }),
        )?;
        let after_step = format!("after-{step_id}");
        let after_req = self
            .x
            .after_compaction
            .as_ref()
            .map(|_| AfterCompactionRequest {
                boundary_id: self.compaction_boundary(factory, &after_step),
                session_id: self.events.request_id().to_owned(),
                root_session_id: self.provider_session_id.to_string(),
            });
        let mut local = instructions.is_some() || !compaction::remote_compaction(model.as_str());
        let build = |h: &RequestHistory, use_local: bool| {
            let trigger = if use_local {
                instructions.map_or_else(compaction::local_trigger, |text| {
                    ResponseItem::message(
                        MessageRole::User,
                        [
                            ContentItem::input_text(compaction::SUMMARIZATION_PROMPT),
                            ContentItem::input_text(format!("## Compact Instructions\n{text}")),
                        ],
                    )
                })
            } else {
                compaction::trigger()
            };
            factory.compaction(
                after_model_call_index,
                h,
                trigger,
                model,
                effort.request,
                service_tier,
            )
        };
        let span = compaction_span(
            after_model_call_index,
            build(&history, local).input_item_count(),
            effort.effort,
        );
        let trace = trace_content_enabled().then(|| span.clone());
        let images = self.x.images.clone();
        let execution_steps = self.execution_steps.clone();
        let after_hook = self.x.after_compaction.clone();
        let mut lifecycle = CompactionLifecycle {
            events: &self.events,
            stats: &mut self.stats,
            span: span.clone(),
            after_model_call_index,
            started_at,
            finished: false,
        };
        let result = async {
            let recorded = match begin_non_tool_step::<_, RecordedCompactionOutcome>(
                execution_steps.as_ref(),
                &step_id,
                "compaction",
                &(),
            )
            .await?
            {
                Some(output) => output,
                None => {
                    let mut history = history;
                    let success = loop {
                        let request = build(&inline_images(&images, history.clone()).await?, local)
                            .with_input_trace(trace.clone());
                        match self.client.execute(request).instrument(span.clone()).await {
                            Ok(success) => break success,
                            Err(error) => {
                                let error = NanocodeError::from(error);
                                let Some(source) = error.responses_error() else {
                                    return Err(error);
                                };
                                if source.is_context_window_exceeded() && history.remove_first_item() {
                                    continue;
                                }
                                if source.retry_advice().is_some() {
                                    return Err(error);
                                }
                                if !local
                                    && !source.is_misalignment_policy_violation()
                                    && !error.requires_image_repair()
                                    && matches!(
                                        source,
                                        ResponsesError::HttpRejected {
                                            status: 400 | 404 | 405 | 422 | 501,
                                            ..
                                        } | ResponsesError::GatewayUnsupported { .. }
                                    )
                                {
                                    nanocode_trace::warn!(
                                        target: "nanocode",
                                        after_model_call_index,
                                        error = %source,
                                        "remote compaction endpoint rejected request; falling back to local compaction"
                                    );
                                    local = true;
                                    continue;
                                }
                                let requires_session_stop = source.is_misalignment_policy_violation();
                                let recovery = if error.requires_image_repair() {
                                    crate::error::CompactionRecovery::ReplaceRejectedImages
                                } else {
                                    crate::error::CompactionRecovery::None
                                };
                                let detail = error.to_string();
                                if let Some(steps) = &execution_steps {
                                    steps
                                        .complete(
                                            &step_id,
                                            &RecordedCompactionOutcome::Failure {
                                                compaction_error: detail.clone(),
                                                requires_session_stop,
                                                recovery,
                                            },
                                        )
                                        .await?;
                                }
                                return Err(NanocodeError::CompactionFailed {
                                    detail,
                                    requires_session_stop,
                                    recovery,
                                });
                            }
                        }
                    };
                    let (attempt, connection_generation, server_reasoning_included) = (
                        success.attempt(),
                        success.connection_generation(),
                        success.server_reasoning_included(),
                    );
                    let ResponsesOutput::Compaction(response) = success.into_output() else {
                        return Err(NanocodeError::InvalidAttemptState {
                            detail: "compaction returned a non-compaction response",
                        });
                    };
                    validate_provider_response_id(&response.id)?;
                    let output = RecordedCompactionOutcome::Success(RecordedCompactionResult {
                        response_id: response.id,
                        status: response.status,
                        item: response.item,
                        usage: response.usage,
                        attempt,
                        connection_generation,
                        server_reasoning_included,
                        duration_ns: elapsed_ns(started_at),
                        time_to_first_event_ns: response.time_to_first_event_ns,
                        time_to_first_output_ns: response.time_to_first_output_ns,
                        service_tier: response.service_tier,
                    });
                    if let Some(steps) = &execution_steps {
                        steps.complete(&step_id, &output).await?;
                    }
                    output
                }
            };
            let RecordedCompactionResult {
                response_id,
                status,
                item,
                usage,
                attempt,
                connection_generation,
                server_reasoning_included,
                duration_ns,
                time_to_first_event_ns,
                time_to_first_output_ns,
                service_tier: served_tier,
            } = match recorded {
                RecordedCompactionOutcome::Success(output) => output,
                RecordedCompactionOutcome::Failure {
                    compaction_error,
                    requires_session_stop,
                    recovery,
                } => {
                    return Err(NanocodeError::CompactionFailed {
                        detail: compaction_error,
                        requires_session_stop,
                        recovery,
                    });
                }
            };
            let service_tier = service_tier.served(served_tier);
            validate_provider_response_id(&response_id)?;
            if let Some(usage) = &usage {
                record_usage(&span, usage, model, service_tier);
                lifecycle.stats.usage.add(usage, model, service_tier);
            }
            lifecycle.stats.last_response_id = Some(response_id.clone());
            let context = match (after_hook, after_req) {
                (Some(hook), Some(req)) => {
                    if let Some(replayed) = begin_non_tool_step::<_, Option<String>>(
                        execution_steps.as_ref(),
                        &after_step,
                        "after_compaction",
                        &req,
                    )
                    .await?
                    {
                        post_compaction_item(replayed)
                    } else {
                        let ctx = hook.additional_context(req).await?;
                        if let Some(steps) = &execution_steps {
                            steps.complete(&after_step, &ctx).await?;
                        }
                        post_compaction_item(ctx)
                    }
                }
                _ => None,
            };
            span.record("model.response.id", response_id.as_str());
            if let Some(content) = serialize_trace_content(&item) {
                record_span_content(&span, "model.output_item", &content);
            }
            record_span_status(&span, true, duration_ns);
            lifecycle.finished = true;
            lifecycle.stats.model_duration_ns += duration_ns;
            lifecycle.stats.compaction_duration_ns += duration_ns;
            Ok(CompactionOutcome {
                item,
                context,
                status,
                usage,
                server_reasoning_included,
                after_model_call_index,
                response_id,
                attempt,
                connection_generation,
                duration_ns,
                time_to_first_event_ns,
                time_to_first_output_ns,
            })
        }
        .await;
        if let Err(error) = &result {
            lifecycle.fail(&error.to_string())?;
        }
        result
    }
}
