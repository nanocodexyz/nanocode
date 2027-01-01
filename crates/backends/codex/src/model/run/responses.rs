use super::*;
use crate::client::{
    ResponseError,
    tower::{ResponsesAttempt, ResponsesServiceResponse},
};
use nanocode_trace::field::Empty;

#[derive(Deserialize)]
pub(super) struct RecordedModelResult {
    response: TurnResult,
    attempt: u32,
    connection_generation: u32,
    server_reasoning_included: bool,
    duration_ns: u64,
    #[serde(default)]
    preparation_ns: Option<u64>,
}

impl Serialize for RecordedModelResult {
    fn serialize<S: serde::Serializer>(
        &self,
        serializer: S,
    ) -> std::result::Result<S::Ok, S::Error> {
        #[derive(Serialize)]
        struct Resp<'a> {
            id: &'a str,
            #[serde(skip_serializing_if = "Option::is_none")]
            reported_model: Option<&'a str>,
            status: &'a str,
            end_turn: Option<bool>,
            output_items: &'a [ResponseItem],
            usage: Option<&'a Usage>,
            time_to_first_event_ns: u64,
            time_to_first_output_ns: Option<u64>,
        }
        #[derive(Serialize)]
        struct Rec<'a> {
            response: Resp<'a>,
            attempt: u32,
            connection_generation: u32,
            server_reasoning_included: bool,
            duration_ns: u64,
            preparation_ns: Option<u64>,
        }
        let r = &self.response;
        Rec {
            response: Resp {
                id: &r.id,
                reported_model: r.reported_model.as_deref(),
                status: &r.status,
                end_turn: r.end_turn,
                output_items: &r.output_items,
                usage: r.usage.as_ref(),
                time_to_first_event_ns: r.time_to_first_event_ns,
                time_to_first_output_ns: r.time_to_first_output_ns,
            },
            attempt: self.attempt,
            connection_generation: self.connection_generation,
            server_reasoning_included: self.server_reasoning_included,
            duration_ns: self.duration_ns,
            preparation_ns: self.preparation_ns,
        }
        .serialize(serializer)
    }
}

pub(super) struct ModelCallOutcome {
    pub(super) request: RequestHistory,
    pub(super) response: TurnResult,
    pub(super) transport_continuation_valid: bool,
    pub(super) server_reasoning_included: bool,
    pub(super) images_omitted: bool,
}

async fn send_generation(
    client: &mut ResponsesClientBox,
    images: &ImageHistory,
    history: &RequestHistory,
    trace: &Option<nanocode_trace::Span>,
    span: &nanocode_trace::Span,
    build: impl FnOnce(&RequestHistory) -> ResponsesAttempt,
) -> Result<std::result::Result<ResponsesServiceResponse, ResponseError>> {
    let request =
        build(&inline_images(images, history.clone()).await?).with_input_trace(trace.clone());
    Ok(client.execute(request).instrument(span.clone()).await)
}

impl ModelRun {
    pub(super) async fn perform_model_call(
        &mut self,
        call_index: u32,
        workspace: &str,
        conversation: &ConversationState,
        factory: &ResponsesAttemptFactory,
        admitted: Option<ExecutionStep<RecordedModelResult>>,
        refusal_nudged: &mut bool,
    ) -> Result<ModelCallOutcome> {
        let step_id = model_step_id(call_index);
        let (model, thinking, service_tier) = (self.model, self.thinking, self.service_tier);
        let reasoning_mode = self.config.reasoning_mode;
        let request_history = conversation.managed.generation_request();
        let sent = sent_history(&request_history, model, &self.config);
        let previous_response_id = sent.previous_response_id();
        let started_at = Instant::now();
        self.stats.model_calls += 1;
        self.prompt_cache.publish_request(thinking, service_tier);
        let mut started = json!({
            "call_index": call_index,
            "model": model.as_str(),
            "context_window": crate::events::ModelCallContextWindow {
                tokens: self.config.context_window_tokens,
                auto_compact_token_limit: self.auto_compact_token_limit(),
            },
            "reasoning_mode": reasoning_mode.as_str(),
            "effort": thinking.as_str(),
        });
        set_opt(&mut started, "previous_response_id", previous_response_id);
        set_opt(
            &mut started,
            "prompt_cache_key",
            self.config
                .chat_gateway
                .is_none()
                .then(|| factory.profile().prompt_cache_key()),
        );
        self.events
            .emit(AgentEventKind::ModelCallStarted, started)?;
        let effort = conversation.reasoning.request_effort(
            model,
            thinking,
            self.config.supports_reasoning_effort_updates(model),
        );
        let host_recovery = self.execution_steps.is_some();
        let build = |history: &RequestHistory| {
            factory
                .generation(call_index, history, model, effort, service_tier)
                .with_model_call_started_at(started_at)
                .with_host_recovery(host_recovery)
        };
        let span = model_call_span(
            &self.provider_session_id,
            call_index,
            model.as_str(),
            reasoning_mode.as_str(),
            thinking.as_str(),
            previous_response_id.is_some(),
            build(&sent).input_item_count(),
        );
        let trace = trace_content_enabled().then(|| span.clone());
        let execution_steps = self.execution_steps.clone();
        let facts = execution_steps.as_ref().and_then(ExecutionSteps::facts);
        if let Some(facts) = facts.filter(|f| !f.replays()) {
            super::facts::sync_model_call(
                facts,
                execution_steps
                    .as_ref()
                    .map(|s| s.operation_id().to_owned())
                    .unwrap_or_default(),
                &self.config,
                model,
                effort,
                service_tier,
                self.x.defaults,
                workspace,
                conversation,
                factory,
                &sent,
            )
            .await?;
        }
        let recovered = match (&execution_steps, admitted) {
            (Some(_), Some(step)) => resolve_non_tool_step(step)?,
            (steps, None) => {
                begin_non_tool_step::<_, RecordedModelResult>(
                    steps.as_ref(),
                    &step_id,
                    "model_call",
                    &(),
                )
                .await?
            }
            (None, Some(_)) => None,
        }
        .map(|mut output| {
            output.response.restore_derived_fields();
            output
        });
        let replayed = recovered.is_some();
        let mut images_omitted = false;
        let (recorded_result, transport_continuation_valid, carried_results) = if let Some(output) =
            recovered
        {
            let continues = self.config.store_responses
                && facts.is_some_and(crate::durability::CodexFacts::keeps_only_facts);
            (output, continues, intact_tool_results(&sent))
        } else {
            let mut current = sent.clone();
            let request = build(&inline_images(&self.x.images, current.clone()).await?)
                .with_input_trace(trace.clone());
            let preparation_ns = elapsed_ns(started_at);
            let mut outcome = self.client.execute(request).instrument(span.clone()).await;
            let mut empty_retries = 0_u32;
            let max_empty_retries = STREAM_MAX_RETRIES.min(2);
            while let Err(error) = &outcome
                && error
                    .responses_error()
                    .is_some_and(ResponsesError::is_empty_incomplete)
                && advance_empty_incomplete_retry(
                    &mut current,
                    &mut empty_retries,
                    max_empty_retries,
                    &mut images_omitted,
                )
            {
                outcome = send_generation(
                    &mut self.client,
                    &self.x.images,
                    &current,
                    &trace,
                    &span,
                    build,
                )
                .await?;
            }
            let (mut cut, mut cuts) = (Vec::new(), 0);
            while cuts < STREAM_MAX_RETRIES
                && let Err(error) = &outcome
                && let Some(items) = error.responses_error().and_then(ResponsesError::cut_output)
            {
                cuts += 1;
                append_cut_output(&mut current, &mut cut, items);
                outcome = send_generation(
                    &mut self.client,
                    &self.x.images,
                    &current,
                    &trace,
                    &span,
                    build,
                )
                .await?;
            }
            if self.config.headless_tuning()
                && !*refusal_nudged
                && outcome.as_ref().is_err_and(|e| {
                    e.responses_error()
                        .is_some_and(ResponsesError::is_content_filter)
                })
            {
                *refusal_nudged = true;
                info!(
                    target: "nanocode",
                    model_call_index = call_index,
                    "headless model call ended with content_filter in an authorized sandbox; continuing once"
                );
                current.clear_continuation();
                current.push(context_notice(
                    nanocode_tool_host::deadline::REFUSAL_RECOVERY_NUDGE,
                ));
                outcome = send_generation(
                    &mut self.client,
                    &self.x.images,
                    &current,
                    &trace,
                    &span,
                    build,
                )
                .await?;
            }
            images_omitted &= outcome.is_ok();
            let success = match outcome {
                Ok(success) => success,
                Err(error) => {
                    let duration_ns = elapsed_ns(started_at);
                    record_span_status(&span, false, duration_ns);
                    self.stats.model_duration_ns += duration_ns;
                    let error = NanocodeError::from(error);
                    self.events.emit(
                        AgentEventKind::ModelCallFailed,
                        json!({
                            "call_index": call_index,
                            "model": model.as_str(),
                            "duration_ns": duration_ns,
                            "error": error.to_string(),
                        }),
                    )?;
                    return Err(error);
                }
            };
            let (attempt, connection_generation, server_reasoning_included) = (
                success.attempt(),
                success.connection_generation(),
                success.server_reasoning_included(),
            );
            let ResponsesOutput::Generation(mut response) = success.into_output() else {
                span.record("status", "failed");
                span.record("otel.status_code", "ERROR");
                return Err(NanocodeError::InvalidAttemptState {
                    detail: "generation returned a non-generation response",
                });
            };
            if !cut.is_empty() {
                response.output_items.splice(0..0, cut);
                response.restore_derived_fields();
            }
            validate_provider_response_id(&response.id)?;
            let output = RecordedModelResult {
                response,
                attempt,
                connection_generation,
                server_reasoning_included,
                duration_ns: elapsed_ns(started_at),
                preparation_ns: Some(preparation_ns),
            };
            if let Some(steps) = &execution_steps {
                steps.complete_model(&step_id, &output).await?;
            }
            (output, true, intact_tool_results(&current))
        };
        let RecordedModelResult {
            response,
            attempt,
            connection_generation,
            server_reasoning_included,
            duration_ns,
            preparation_ns,
        } = recorded_result;
        validate_provider_response_id(&response.id)?;
        let served = if crate::sim::mutated(crate::sim::Mutation::ServedTierIgnored) {
            service_tier
        } else {
            service_tier.served(response.service_tier)
        };
        if let (Some(facts), Some(steps)) = (facts, &execution_steps) {
            super::facts::fact_model(
                facts,
                steps.operation_id(),
                model.as_str(),
                &response,
                replayed,
                duration_ns,
                attempt,
            )
            .await?;
        }
        record_model_response(&span, &response);
        record_span_status(&span, true, duration_ns);
        self.stats.model_duration_ns += duration_ns;
        let mut cost = crate::model::telemetry::UsageCost::default();
        if let Some(usage) = &response.usage {
            record_usage(&span, usage, model, served);
            cost = self.stats.usage.add(usage, model, served);
            if response.hedge.dispatched() {
                let duplicate = Usage {
                    input_tokens: usage.input_tokens,
                    input_tokens_details: usage.input_tokens_details.clone(),
                    total_tokens: usage.input_tokens,
                    ..Usage::default()
                };
                cost = cost.merge(self.stats.usage.add(&duplicate, model, served));
                self.stats.hedge_input_tokens = self
                    .stats
                    .hedge_input_tokens
                    .saturating_add(usage.input_tokens);
            }
        }
        self.stats.last_response_id = transport_continuation_valid.then(|| response.id.clone());
        let mut completed = json!({
            "call_index": call_index,
            "model": model.as_str(),
            "response_id": &response.id,
            "attempt": attempt,
            "connection_generation": connection_generation,
            "status": &response.status,
            "duration_ns": duration_ns,
            "time_to_first_event_ns": response.time_to_first_event_ns,
            "time_to_first_output_ns": response.time_to_first_output_ns,
            "tool_calls": response.code_calls.len(),
            "usage": response.usage.as_ref(),
            "speed": service_tier.as_str(),
            "timing": model_call_timing(
                replayed,
                preparation_ns,
                duration_ns,
                &response.timing,
                &response.pipeline_stats,
            ),
        });
        set_opt(
            &mut completed,
            "reported_model",
            response.reported_model.as_deref().filter(|name| {
                !name.trim().is_empty()
                    && !crate::sim::mutated(crate::sim::Mutation::ReportedModelDropped)
            }),
        );
        if !response.hedge.unneeded() {
            completed["hedge"] = json!(response.hedge);
        }
        set_opt(
            &mut completed,
            "billing",
            (!replayed || crate::sim::mutated(crate::sim::Mutation::CallBillingReplayed))
                .then(|| cost.billing(served.effective_for_model(model))),
        );
        if !carried_results.is_empty() {
            completed["tool_results"] = json!(&carried_results);
        }
        self.events
            .emit(AgentEventKind::ModelCallCompleted, completed)?;
        Ok(ModelCallOutcome {
            request: request_history,
            response,
            transport_continuation_valid,
            server_reasoning_included,
            images_omitted,
        })
    }
}

pub(super) fn model_step_id(call_index: u32) -> String {
    format!("model-{call_index}")
}

pub(super) fn validate_provider_response_id(response_id: &str) -> Result<()> {
    if response_id.trim().is_empty() {
        return Err(NanocodeError::MalformedResponse {
            detail: "completed turn did not have a response ID",
        });
    }
    Ok(())
}

pub(super) fn unsupported_tool_message(tools: &ToolRuntime, call: &CodeCall) -> Option<String> {
    let qualified = qualified_tool_name(call);
    if (call.namespace.is_none() && matches!(call.name.as_str(), "exec" | "wait"))
        || tools.contains(&qualified)
    {
        return None;
    }
    match &call.kind {
        CodeCallKind::Custom => Some(format!("unsupported custom tool call: {qualified}")),
        CodeCallKind::Function => Some(format!("unsupported call: {qualified}")),
        CodeCallKind::ToolSearch => None,
    }
}

pub(super) fn qualified_tool_name(call: &CodeCall) -> String {
    crate::client::tower::qualified_tool_name(&call.name, call.namespace.as_deref())
}

pub(super) fn trace_content_enabled() -> bool {
    nanocode_trace::enabled!(target: "nanocode", nanocode_trace::Level::INFO)
}

pub(super) fn serialize_trace_content<T: Serialize + ?Sized>(value: &T) -> Option<String> {
    trace_content_enabled()
        .then(|| serde_json::to_string(value).ok())
        .flatten()
}

pub(super) fn record_span_status(span: &nanocode_trace::Span, ok: bool, duration_ns: u64) {
    span.record("status", status(ok));
    span.record("otel.status_code", otel_status(ok));
    span.record("duration_ns", duration_ns);
}

pub(super) fn record_tool_span_terminal(
    span: &nanocode_trace::Span,
    status: &'static str,
    otel_status: &'static str,
    duration_ns: u64,
    output: &ToolOutputBody,
) {
    if let Some(content) = serialize_trace_content(output) {
        record_span_content(span, "tool.output", &content);
    }
    span.record("status", status);
    span.record("otel.status_code", otel_status);
    span.record("duration_ns", duration_ns);
}

pub(super) fn model_tool_span(
    session_id: &str,
    call: &CodeCall,
    call_index: u32,
) -> nanocode_trace::Span {
    let qualified_name = qualified_tool_name(call);
    info_span!(
        target: "nanocode",
        "tool.call",
        otel.kind = "internal",
        otel.status_code = Empty,
        session.id = session_id,
        tool.name = %qualified_name,
        tool.call_id = %call.call_id,
        tool.arguments.bytes = call.input.len(),
        model.call_index = call_index,
        status = Empty,
        duration_ns = Empty,
    )
}

pub(super) fn record_span_content(span: &nanocode_trace::Span, kind: &'static str, content: &str) {
    span.in_scope(|| {
        info!(target: "nanocode", content_kind = kind, content, "trace content");
    });
}

#[allow(clippy::too_many_arguments)]
pub(super) fn model_call_span(
    session_id: &str,
    call_index: u32,
    model: &str,
    reasoning_mode: &str,
    reasoning_effort: &str,
    previous_response: bool,
    input_item_count: usize,
) -> nanocode_trace::Span {
    info_span!(
        target: "nanocode",
        "model.call",
        otel.kind = "internal",
        otel.status_code = Empty,
        session.id = session_id,
        model,
        reasoning.mode = reasoning_mode,
        reasoning.effort = reasoning_effort,
        model.call_index = call_index,
        previous_response,
        model.input.item_count = input_item_count,
        model.input.bytes = Empty,
        model.response.id = Empty,
        model.response.status = Empty,
        model.response.end_turn = Empty,
        model.output.item_count = Empty,
        model.output.bytes = Empty,
        model.tool_call_count = Empty,
        assistant.output.bytes = Empty,
        status = Empty,
        duration_ns = Empty,
        input_tokens = Empty,
        cached_input_tokens = Empty,
        cache_write_input_tokens = Empty,
        output_tokens = Empty,
        reasoning_output_tokens = Empty,
        total_tokens = Empty,
        cost.usd = Empty,
        cost.service_tier = Empty,
        reasoning.summary_count = Empty,
        time_to_first_event_ns = Empty,
        time_to_first_output_ns = Empty,
        stream.display_delta.count = Empty,
        stream.display_delta.bytes = Empty,
        stream.inter_delta_gap.max_ns = Empty,
        stream.inter_delta_stall_100ms.count = Empty,
    )
}

pub(super) fn warmup_span(config: &ModelConfig, model: Model) -> nanocode_trace::Span {
    info_span!(
        target: "nanocode",
        "model.warmup",
        otel.kind = "internal",
        otel.status_code = Empty,
        model = model.as_str(),
        system_prompt.bytes = config.system_prompt().len(),
        warmup.source = Empty,
        status = Empty,
        duration_ns = Empty,
        input_tokens = Empty,
        cached_input_tokens = Empty,
        cache_write_input_tokens = Empty,
        output_tokens = Empty,
        reasoning_output_tokens = Empty,
        total_tokens = Empty,
        cost.usd = Empty,
        cost.service_tier = Empty,
    )
}

pub(super) fn compaction_span(
    after_model_call_index: u32,
    input_item_count: usize,
    effort: Thinking,
) -> nanocode_trace::Span {
    info_span!(
        target: "nanocode",
        "model.compaction",
        otel.kind = "internal",
        otel.status_code = Empty,
        after_model_call_index,
        reasoning.effort = effort.as_str(),
        model.input.item_count = input_item_count,
        model.input.bytes = Empty,
        model.response.id = Empty,
        status = Empty,
        duration_ns = Empty,
        input_tokens = Empty,
        cached_input_tokens = Empty,
        cache_write_input_tokens = Empty,
        output_tokens = Empty,
        reasoning_output_tokens = Empty,
        total_tokens = Empty,
        cost.usd = Empty,
        cost.service_tier = Empty,
    )
}

pub(super) fn record_usage(
    span: &nanocode_trace::Span,
    usage: &Usage,
    model: Model,
    service_tier: ServiceTier,
) {
    let (cached, write) = usage
        .input_tokens_details
        .as_ref()
        .map_or((0, 0), |d| (d.cached_tokens, d.cache_write_tokens));
    let reasoning = usage
        .output_tokens_details
        .as_ref()
        .map_or(0, |d| d.reasoning_tokens);
    span.record("input_tokens", usage.input_tokens);
    span.record("cached_input_tokens", cached);
    span.record("cache_write_input_tokens", write);
    span.record("output_tokens", usage.output_tokens);
    span.record("reasoning_output_tokens", reasoning);
    span.record("total_tokens", usage.total_tokens);
    if let Some(estimate) = try_estimate_for_model(usage, model, service_tier) {
        span.record("cost.usd", estimate.amount().decimal().as_str());
        span.record("cost.service_tier", estimate.service_tier().as_str());
    }
}

pub(super) fn record_turn_usage(span: &nanocode_trace::Span, usage: &TurnUsage) {
    span.record("usage.input_tokens", usage.input_tokens());
    span.record("usage.cached_input_tokens", usage.cached_input_tokens());
    span.record(
        "usage.cache_write_input_tokens",
        usage.cache_write_input_tokens(),
    );
    span.record("usage.output_tokens", usage.output_tokens());
    span.record(
        "usage.reasoning_output_tokens",
        usage.reasoning_output_tokens(),
    );
    span.record("usage.total_tokens", usage.total_tokens());
    span.record("cost.status", usage.cost_status().as_str());
    if let Some(cost) = usage.estimated_cost() {
        span.record("cost.usd", cost.amount().decimal().as_str());
        span.record("cost.service_tier", cost.service_tier().as_str());
    }
}

pub(super) fn record_model_response(span: &nanocode_trace::Span, response: &TurnResult) {
    span.record("model.response.id", response.id.as_str());
    span.record("model.response.status", response.status.as_str());
    if let Some(end_turn) = response.end_turn {
        span.record("model.response.end_turn", end_turn);
    }
    span.record("model.output.item_count", response.output_items.len());
    span.record("model.tool_call_count", response.code_calls.len());
    let trace_content = trace_content_enabled();
    let mut output_bytes = usize::from(trace_content).saturating_mul(2);
    let mut serialized_items = 0_usize;
    let mut summary_count = 0_usize;
    for (index, item) in response.output_items.iter().enumerate() {
        let kind = if let ResponseItem::Reasoning { summary, .. } = item {
            summary_count = summary_count.saturating_add(summary.len());
            "reasoning"
        } else {
            "model.output_item"
        };
        if trace_content && let Ok(content) = serde_json::to_string(item) {
            output_bytes = output_bytes
                .saturating_add(usize::from(serialized_items != 0))
                .saturating_add(content.len());
            serialized_items = serialized_items.saturating_add(1);
            span.in_scope(|| {
                info!(
                    target: "nanocode",
                    content_kind = kind,
                    output.index = index,
                    content = content.as_str(),
                    "trace content"
                );
            });
        }
    }
    span.record("model.output.bytes", output_bytes);
    if let Some(message) = &response.final_message {
        span.record("assistant.output.bytes", message.len());
    }
    span.record("reasoning.summary_count", summary_count);
    span.record("time_to_first_event_ns", response.time_to_first_event_ns);
    if let Some(ttfo) = response.time_to_first_output_ns {
        span.record("time_to_first_output_ns", ttfo);
    }
    let p = &response.pipeline_stats;
    span.record("stream.display_delta.count", p.display_delta_count);
    span.record("stream.display_delta.bytes", p.display_delta_bytes);
    span.record("stream.inter_delta_gap.max_ns", p.inter_delta_gap_max_ns);
    span.record(
        "stream.inter_delta_stall_100ms.count",
        p.inter_delta_stall_100ms_count,
    );
}

pub(super) fn sent_history(
    history: &RequestHistory,
    model: Model,
    config: &ModelConfig,
) -> RequestHistory {
    let sent = evict_images(history, model);
    if !(config.omit_custom_model_reasoning && matches!(model, Model::Custom(_)))
        || !sent
            .full()
            .iter_from(0)
            .any(|item| matches!(item, ResponseItem::Reasoning { .. }))
    {
        return sent;
    }
    let kept = sent
        .full()
        .iter_from(0)
        .filter(|item| !matches!(item, ResponseItem::Reasoning { .. }))
        .cloned()
        .collect();
    let mut out = sent.clone();
    out.replace_from(0, kept, false);
    out
}

pub(super) fn model_tools(
    tools: &ToolRuntime,
    config: &ModelConfig,
    model: Model,
    session_id: &str,
) -> Vec<ToolDefinition> {
    let (mut specs, _) = model_tool_contract(tools, session_id);
    append_web_search(tools, config, model, &mut specs);
    specs
}

fn append_web_search(
    tools: &ToolRuntime,
    config: &ModelConfig,
    model: Model,
    specs: &mut Vec<ToolDefinition>,
) {
    if tools.web_search_enabled()
        && !model.uses_responses_lite()
        && config.responses_gateway.is_none()
        && config.chat_gateway.is_none()
    {
        specs.push(ToolDefinition::web_search(true));
    }
}

#[doc(hidden)]
pub fn prefix_key_for_sim(
    model: Model,
    tool_specs: Vec<ToolDefinition>,
    system_prompt: &str,
    _lean_arguments: bool,
    _headless: bool,
) -> Result<(String, Vec<ResponseItem>)> {
    let cache = ModelPromptCache::new(None, Arc::from("sim-seed"), None);
    let key = cache.key(model, &tool_specs, system_prompt)?;
    let prefix = shared_request_prefix(&key, tool_specs, system_prompt)
        .map_err(NanocodeError::SerializePromptPrefix)?;
    Ok((key.to_string(), prefix.to_vec()))
}

pub(super) fn request_profile(
    session_id: &str,
    prompt_cache_key: &str,
    tool_specs: Vec<ToolDefinition>,
    system_prompt: &str,
) -> Result<RequestProfile> {
    let prefix = shared_request_prefix(prompt_cache_key, tool_specs, system_prompt)
        .map_err(NanocodeError::SerializePromptPrefix)?;
    Ok(RequestProfile::new(session_id, prompt_cache_key, prefix))
}

pub(super) fn attempt_factory(
    events: &EventSink,
    transport_stats: &Arc<TransportStats>,
    provider_session_id: &str,
    prompt_cache: &ModelPromptCache,
    model: Model,
    tools: &ToolRuntime,
    config: &ModelConfig,
) -> Result<ResponsesAttemptFactory> {
    let system_prompt = config.base_system_prompt();
    let (mut specs, _) = try_model_tool_contract(tools, events.request_id())
        .map_err(NanocodeError::InvalidRequest)?;
    append_web_search(tools, config, model, &mut specs);
    let key = prompt_cache.key(model, &specs, &system_prompt)?;
    let profile = request_profile(provider_session_id, &key, specs, &system_prompt)?
        .with_thread_id(events.request_id());
    Ok(ResponsesAttemptFactory::new(
        profile,
        events.clone(),
        Arc::clone(transport_stats),
    ))
}

pub(super) const fn status(success: bool) -> &'static str {
    if success { "completed" } else { "failed" }
}

pub(super) const fn otel_status(success: bool) -> &'static str {
    if success { "OK" } else { "ERROR" }
}

fn intact_tool_results(history: &RequestHistory) -> Vec<String> {
    let start = history.incremental_start();
    if start > 0 {
        return history
            .full()
            .iter_from(start)
            .filter_map(intact_output_call_id)
            .map(str::to_owned)
            .collect();
    }
    let items: Vec<_> = history.full().iter().collect();
    let mut ids = Vec::new();
    for item in items.into_iter().rev() {
        if matches!(
            item,
            ResponseItem::Message {
                role: MessageRole::Assistant,
                ..
            } | ResponseItem::FunctionCall { .. }
                | ResponseItem::CustomToolCall { .. }
                | ResponseItem::Compaction { .. }
        ) {
            break;
        }
        if let Some(id) = intact_output_call_id(item) {
            ids.push(id.to_owned());
        }
    }
    ids
}

fn intact_output_call_id(item: &ResponseItem) -> Option<&str> {
    let trimmed = nanocode_backend_codex_client::session::CONTEXT_WINDOW_TRUNCATED_OUTPUT_MESSAGE;
    match item {
        ResponseItem::FunctionCallOutput {
            call_id, output, ..
        }
        | ResponseItem::CustomToolCallOutput {
            call_id, output, ..
        } if !matches!(output, FunctionOutputBody::Text(text) if text.as_ref() == trimmed) => {
            Some(call_id.as_ref())
        }
        _ => None,
    }
}

fn advance_empty_incomplete_retry(
    current: &mut RequestHistory,
    empty_retries: &mut u32,
    max_empty_retries: u32,
    images_omitted: &mut bool,
) -> bool {
    if *empty_retries > 0
        && !*images_omitted
        && let Some(omitted) = omit_images(current)
    {
        *current = omitted;
        *images_omitted = true;
        return true;
    }
    if *empty_retries < max_empty_retries {
        *empty_retries += 1;
        current.clear_continuation();
        return true;
    }
    false
}

fn append_cut_output(
    current: &mut RequestHistory,
    cut: &mut Vec<ResponseItem>,
    items: Vec<ResponseItem>,
) {
    current.clear_continuation();
    let answered = items
        .iter()
        .any(|i| !matches!(i, ResponseItem::Reasoning { .. }));
    for item in items {
        if answered {
            cut.push(item.clone());
        }
        current.push(item);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn continued_request_history(user_content: Vec<ContentItem>) -> RequestHistory {
        let mut managed =
            ManagedSessionState::new(vec![ResponseItem::message(MessageRole::User, user_content)]);
        let first = managed.generation_request();
        managed
            .complete_generation(
                first,
                Some("resp_prev".to_owned()),
                vec![ResponseItem::message(
                    MessageRole::Assistant,
                    [ContentItem::output_text("ok")],
                )],
                None,
                true,
            )
            .expect("complete first");
        managed.commit().expect("commit first");
        managed.append([ResponseItem::message(
            MessageRole::User,
            [ContentItem::input_text("follow up")],
        )]);
        managed.generation_request()
    }

    #[test]
    fn text_only_empty_incomplete_clears_continuation_and_caps_at_two_retries() {
        let mut current = continued_request_history(vec![ContentItem::input_text("hello")]);
        assert_eq!(current.previous_response_id(), Some("resp_prev"));
        assert!(current.incremental_start() > 0);
        let (mut retries, mut omitted, max) = (0, false, STREAM_MAX_RETRIES.min(2));
        assert!(advance_empty_incomplete_retry(
            &mut current,
            &mut retries,
            max,
            &mut omitted
        ));
        assert_eq!(
            (
                retries,
                omitted,
                current.previous_response_id(),
                current.incremental_start()
            ),
            (1, false, None, 0)
        );
        assert!(advance_empty_incomplete_retry(
            &mut current,
            &mut retries,
            max,
            &mut omitted
        ));
        assert_eq!(retries, 2);
        assert!(!advance_empty_incomplete_retry(
            &mut current,
            &mut retries,
            max,
            &mut omitted
        ));
        assert_eq!(retries, 2);
    }

    #[test]
    fn image_prompt_empty_incomplete_retries_with_images_before_omitting() {
        let mut current = continued_request_history(vec![
            ContentItem::input_text("describe"),
            ContentItem::input_image("data:image/png;base64,AAAA"),
        ]);
        let (mut retries, mut omitted, max) = (0, false, STREAM_MAX_RETRIES.min(2));
        assert!(advance_empty_incomplete_retry(
            &mut current,
            &mut retries,
            max,
            &mut omitted
        ));
        assert_eq!(
            (
                retries,
                omitted,
                current.previous_response_id(),
                current.incremental_start()
            ),
            (1, false, None, 0)
        );
        assert!(advance_empty_incomplete_retry(
            &mut current,
            &mut retries,
            max,
            &mut omitted
        ));
        assert_eq!((retries, omitted), (1, true));
    }

    #[test]
    fn append_cut_output_clears_continuation_before_pushing_items() {
        let mut current = continued_request_history(vec![ContentItem::input_text("hello")]);
        assert_eq!(current.previous_response_id(), Some("resp_prev"));
        let partial = ResponseItem::message(
            MessageRole::Assistant,
            [ContentItem::output_text("partial")],
        );
        let initial_len = current.full().len();
        let mut cut = Vec::new();
        append_cut_output(&mut current, &mut cut, vec![partial.clone()]);
        assert_eq!(
            (
                current.previous_response_id(),
                current.incremental_start(),
                current.full().len()
            ),
            (None, 0, initial_len + 1)
        );
        assert_eq!(
            serde_json::to_value(&cut).unwrap(),
            serde_json::to_value(&[partial]).unwrap()
        );
    }

    #[test]
    fn append_cut_output_preserves_encrypted_reasoning_without_polluting_cut() {
        let mut current = continued_request_history(vec![ContentItem::input_text("solve")]);
        let before = current.full().len();
        let mut cut = Vec::new();
        let reasoning = ResponseItem::Reasoning {
            id: Some("rs_cut".into()),
            summary: Vec::new(),
            content: None,
            encrypted_content: Some("gAAAA_blob".into()),
            status: None,
            internal_chat_message_metadata_passthrough: None,
        };
        append_cut_output(&mut current, &mut cut, vec![reasoning]);
        assert_eq!(
            (
                current.previous_response_id(),
                current.incremental_start(),
                current.full().len()
            ),
            (None, 0, before + 1)
        );
        assert!(cut.is_empty());
        assert!(matches!(
            current.full().into_iter().last(),
            Some(ResponseItem::Reasoning { encrypted_content: Some(blob), .. }) if blob.as_ref() == "gAAAA_blob"
        ));
    }
}
