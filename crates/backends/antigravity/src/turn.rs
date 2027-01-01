use crate::driver::{Inner, Progress, State, Turn, emit, response, response_with_parts};
use crate::fold::Wrap;
use crate::nanotools::{RecoveredCall, ToolCallOutput};
use crate::profile::{
    LabelsMode, Prefix, Profile, Request, SKIP_SIGNATURE, Thinking as ProfileThinking,
};
use crate::prompts;
use crate::sim::{Mutation, mutated};
use nanocode_agent_core::{
    BackendError, BackendFailure, CostStatus, GeminiTokens, NanocodeError, ReportedTurnUsage,
    Result, ServiceTier, SideAnswer, TurnResult, TurnUsage,
    events::{AgentEventKind, AgentEventPublisher, RunFailure, RunFailureKind},
    input::{Prompt, PromptMessageRole},
};
use nanocode_backend_antigravity_client::{
    Client, ClientError, Content, FunctionCall, Json, Part, Reply, StreamEvent,
};
use nanocode_backend_antigravity_tools::{
    REMINDER, local_timestamp, system_message, truncate, with_header,
};
use nanocode_durability::{BeginStep, EncodedPayload, OwnerWrite, StepRecovery, agent_error};
use nanocode_http::layer::origin::Origin;
use nanocode_tool_host::ToolContext;
use nanocode_trace::{Instrument as _, Span, field::Empty, info_span};
use nanocode_types::events::{ModelCallBilling, ModelCallCost};
use serde_json::{Value, json};
use std::sync::Arc;
use std::sync::atomic::Ordering;

const MODEL_STEP: &str = "model_call";
pub(crate) const MOVED: &str = "The session moved to another server while this call ran, so its outcome is unknown. Check what it changed before you run it again.";
const RUNNING: &str =
    "This tool call is still running in the main conversation; its result is not available yet.";
pub(crate) const INTERRUPTED: &str =
    "Tool execution interrupted; outcome unknown. Check what it changed before you run it again.";

pub(crate) fn transcript_prefix(
    mut old: impl std::io::BufRead,
    body: &[u8],
) -> std::io::Result<usize> {
    if mutated(Mutation::TranscriptRewritten) {
        return Ok(0);
    }
    let mut matched = 0;
    while matched < body.len() {
        let block = old.fill_buf()?;
        let same = block
            .iter()
            .zip(&body[matched..])
            .take_while(|(a, b)| a == b)
            .count();
        matched += same;
        if same < block.len() || same == 0 {
            break;
        }
        old.consume(same);
    }
    Ok(matched)
}

fn sync_transcript(path: &std::path::Path, body: &[u8]) -> std::io::Result<()> {
    use std::io::{BufReader, Seek as _, SeekFrom, Write as _};
    let mut file = std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(path)?;
    let previous = file.metadata()?.len();
    let offset = transcript_prefix(BufReader::new(&mut file), body)?;
    if offset < body.len() {
        file.seek(SeekFrom::Start(offset as u64))?;
        file.write_all(&body[offset..])?;
    }
    if previous > body.len() as u64 {
        file.set_len(body.len() as u64)?;
    }
    Ok(())
}

fn truncate_utf8(text: &mut String, max: usize) -> bool {
    if text.len() <= max {
        return false;
    }
    let mut cut = max;
    while !text.is_char_boundary(cut) {
        cut -= 1;
    }
    text.truncate(cut);
    true
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Output {
    Published,
    Withheld,
}

#[derive(Default)]
struct StreamTiming {
    attempt_base: u32,
    attempt_started_ns: Option<u64>,
    send_ns: Option<u64>,
    response_headers_ns: Option<u64>,
    first_event: Option<u64>,
    first_output: Option<u64>,
}

struct ModelStream<'a> {
    call: u64,
    model: &'a str,
    output: Output,
    events: &'a AgentEventPublisher,
    started: nanocode_platform::Instant,
    t: StreamTiming,
}

fn elapsed_ns(started: nanocode_platform::Instant) -> u64 {
    u64::try_from(nanocode_platform::elapsed(started).as_nanos()).unwrap_or(u64::MAX)
}

impl ModelStream<'_> {
    fn observe(&mut self, event: StreamEvent<'_>) {
        match event {
            StreamEvent::AttemptStarted { .. } => {
                self.t = StreamTiming {
                    attempt_base: self.t.attempt_base,
                    attempt_started_ns: Some(elapsed_ns(self.started)),
                    ..StreamTiming::default()
                };
            }
            StreamEvent::ResponseHeaders { send_ns, .. } => {
                self.t.send_ns = Some(send_ns);
                self.t.response_headers_ns = Some(elapsed_ns(self.started));
            }
            StreamEvent::Part(part) => {
                self.t
                    .first_event
                    .get_or_insert_with(|| elapsed_ns(self.started));
                let Some(text) = part.text.as_deref().filter(|text| !text.is_empty()) else {
                    return;
                };
                self.t
                    .first_output
                    .get_or_insert_with(|| elapsed_ns(self.started));
                if self.output == Output::Withheld {
                    return;
                }
                let (kind, payload) = if part.is_thought() {
                    (
                        AgentEventKind::ReasoningSummaryDelta,
                        json!({"model_call_index": self.call, "text": text}),
                    )
                } else {
                    (
                        AgentEventKind::AssistantDelta,
                        json!({"model_call_index": self.call, "item_id": format!("call-{}", self.call), "text": text}),
                    )
                };
                emit(self.events, kind, payload);
            }
            StreamEvent::Retrying {
                attempt,
                next_attempt,
                max_attempts,
                delay,
                error,
                error_class,
            } => {
                self.t.first_event = None;
                self.t.first_output = None;
                if !mutated(Mutation::RetryEventMissing) {
                    let base = self.t.attempt_base;
                    emit(
                        self.events,
                        AgentEventKind::ModelAttemptRetrying,
                        json!({
                            "model_call_index": self.call,
                            "model": self.model,
                            "error_class": error_class,
                            "attempt": attempt.saturating_add(base),
                            "next_attempt": next_attempt.saturating_add(base),
                            "max_attempts": max_attempts.saturating_add(u64::from(base)),
                            "delay_ns": u64::try_from(delay.as_nanos()).unwrap_or(u64::MAX),
                            "error": error.to_string(),
                        }),
                    );
                }
            }
            _ => {}
        }
    }

    fn timing(&self, duration_ns: u64, first_event_ns: u64) -> Value {
        json!({
            "replayed": false,
            "attempt_started_ns": self.t.attempt_started_ns,
            "send_ns": self.t.send_ns,
            "response_headers_ns": self.t.response_headers_ns,
            "first_event_ns": first_event_ns,
            "first_output_ns": self.t.first_output,
            "response_completed_ns": duration_ns,
            "total_ns": duration_ns,
        })
    }
}

#[derive(Debug)]
pub(crate) struct ModelFailure {
    message: String,
    retryable: bool,
    kind: RunFailureKind,
    refused_media: bool,
}

impl std::fmt::Display for ModelFailure {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(&self.message)
    }
}

impl std::error::Error for ModelFailure {}

impl BackendFailure for ModelFailure {
    fn run_failure(&self) -> RunFailure {
        RunFailure::provider(self.kind, self.retryable, None)
    }

    fn retryable(&self) -> bool {
        self.retryable
    }

    fn as_any(&self) -> &dyn std::any::Any {
        self
    }
}

fn model_error(error: &ClientError) -> NanocodeError {
    let kind = match error {
        ClientError::Interrupted(_) => return NanocodeError::TurnStopped,
        _ if error.is_context_overflow() => RunFailureKind::ContextWindowExceeded,
        ClientError::Status { status, .. } => RunFailureKind::from_http_status(*status),
        ClientError::Transport(_) => RunFailureKind::Transport,
        ClientError::Auth(_) | ClientError::SubscriptionAuth(_) | ClientError::PlanAuth(_) => {
            RunFailureKind::Auth
        }
        ClientError::Blocked(_) | ClientError::InvalidRequest(_) => RunFailureKind::RequestRejected,
        ClientError::Decode(_) => RunFailureKind::Provider,
    };
    let retryable = error.retryable();
    assert!(!(kind == RunFailureKind::ContextWindowExceeded && retryable));
    NanocodeError::Response(BackendError(Box::new(ModelFailure {
        message: error.to_string(),
        retryable,
        kind,
        refused_media: matches!(
            error,
            ClientError::Status { status: 400, body, .. }
                if body.contains("the file or media data is empty, corrupted, or malformed")
        ),
    })))
}

fn model_failure(error: &NanocodeError) -> Option<&ModelFailure> {
    let NanocodeError::Response(backend) = error else {
        return None;
    };
    backend.0.as_any().downcast_ref::<ModelFailure>()
}

fn is_context_overflow(error: &NanocodeError) -> bool {
    model_failure(error)
        .is_some_and(|failure| failure.kind == RunFailureKind::ContextWindowExceeded)
}

pub(crate) fn normalize(parts: Vec<Part>, skip: bool) -> Vec<Part> {
    let echo_raw_thoughts = mutated(Mutation::RawThoughtsEchoed);
    let has_signed_non_call = parts.iter().any(|part| {
        !part.is_thought() && part.function_call.is_none() && part.thought_signature.is_some()
    });
    let (mut carry, mut first_non_thought, mut first_call) = (None, true, true);
    let mut out = Vec::with_capacity(parts.len());
    for mut part in parts {
        if part.is_thought() {
            let had_signature = part.thought_signature.is_some();
            if had_signature {
                carry = part.thought_signature.take();
            }
            if echo_raw_thoughts || had_signature || has_signed_non_call {
                out.push(part);
            }
            continue;
        }
        if first_non_thought {
            let carried = carry.take();
            if part.thought_signature.is_none() {
                part.thought_signature = carried;
            }
            first_non_thought = false;
        }
        if part.function_call.is_some() {
            if first_call && skip && part.thought_signature.is_none() {
                part.thought_signature = Some(SKIP_SIGNATURE.to_owned());
            }
            first_call = false;
        }
        out.push(part);
    }
    if let Some(sig) = carry {
        if let Some(last) = out.last_mut()
            && last.thought_signature.is_none()
        {
            last.thought_signature = Some(sig);
        } else {
            out.push(Part {
                thought: Some(true),
                thought_signature: Some(sig),
                ..Part::default()
            });
        }
    }
    out
}

pub(crate) fn visible(parts: &[Part]) -> String {
    parts
        .iter()
        .filter(|part| !part.is_thought())
        .filter_map(|part| part.text.as_deref())
        .collect::<Vec<_>>()
        .join("\n")
}

struct Ran {
    key: &'static str,
    body: String,
    parts: Vec<Part>,
    wrapped: Option<(String, Wrap)>,
    truncated: bool,
}

impl Ran {
    fn plain(key: &'static str, output: ToolCallOutput) -> Self {
        Self {
            key,
            body: output.text,
            parts: output.parts,
            wrapped: None,
            truncated: output.truncated,
        }
    }

    fn error(body: String) -> Self {
        Self {
            key: "error",
            body,
            parts: Vec::new(),
            wrapped: None,
            truncated: false,
        }
    }
}

enum RecoveredTool {
    Found(Ran),
    Unsent,
}

struct CallBatch<'a> {
    turn: &'a Turn,
    call_index: u64,
    instruction_revision: Option<u64>,
}

fn finish_reason_error(reason: Option<&str>, called: bool) -> Option<NanocodeError> {
    let reason = reason?;
    match reason.to_ascii_uppercase().as_str() {
        "SAFETY" | "RECITATION" | "PROHIBITED_CONTENT" | "BLOCKLIST" | "SPII" => Some(model_error(
            &ClientError::Blocked(format!("response stopped with finish_reason={reason}")),
        )),
        "MALFORMED_FUNCTION_CALL" | "UNEXPECTED_TOOL_CALL" => Some(model_error(
            &ClientError::Decode(format!("response stopped with finish_reason={reason}")),
        )),
        "MAX_TOKENS" if !called => Some(model_error(&ClientError::Decode(
            "response truncated by MAX_TOKENS without tool calls".to_owned(),
        ))),
        _ => None,
    }
}

struct StreamReply {
    reply: Reply,
    attempts: u32,
    priority: bool,
    recovery_usage: crate::driver::Usage,
}

fn has_calls(parts: &[Part]) -> bool {
    parts.iter().any(|part| part.function_call.is_some())
}

fn prepend_partial(parts: &mut Vec<Part>, mut partial: String) {
    if partial.is_empty() {
        return;
    }
    if let Some(part) = parts
        .iter_mut()
        .find(|part| !part.is_thought() && part.text.is_some())
        && part.thought_signature.is_none()
        && let Some(text) = &mut part.text
    {
        partial.push_str(text);
        *text = partial;
        return;
    }
    parts.insert(0, Part::text(partial));
}

async fn stream_reply(
    client: &Client,
    mut request: Request<'_>,
    stream: &mut ModelStream<'_>,
    recover: bool,
) -> std::result::Result<StreamReply, ClientError> {
    let mut recovery_usage = crate::driver::Usage::default();
    let mut partial = String::new();
    let mut attempts = 0u32;
    let mut remaining = if recover && !mutated(Mutation::FinishRecoverySkipped) {
        client.max_retries()
    } else {
        0
    };
    loop {
        stream.t.attempt_base = attempts;
        let (mut reply, used, served_priority) = client
            .stream_contents_with_tier(
                &request.profile.model,
                request.body(),
                &request.facts(),
                &mut |event| stream.observe(event),
            )
            .await?;
        attempts = attempts.saturating_add(used);
        let priority = ServiceTier::from_fast_mode(request.fast_mode)
            .served(served_priority.map(ServiceTier::from_fast_mode))
            != ServiceTier::Standard;
        let reason = reply.finish_reason.as_deref();
        let retry_malformed = remaining > 0
            && reason.is_some_and(|r| r.eq_ignore_ascii_case("MALFORMED_FUNCTION_CALL"));
        let continue_max = remaining > 0
            && !has_calls(&reply.parts)
            && reason.is_some_and(|r| r.eq_ignore_ascii_case("MAX_TOKENS"));
        if !retry_malformed && !continue_max {
            prepend_partial(&mut reply.parts, partial);
            return Ok(StreamReply {
                reply,
                attempts,
                priority,
                recovery_usage,
            });
        }
        remaining -= 1;
        recovery_usage.add(reply.usage, priority);
        if continue_max {
            let text = visible(&reply.parts);
            let contents = Arc::make_mut(&mut request.contents);
            if !text.is_empty() {
                partial.push_str(&text);
                contents.push(Content::model(vec![Part::text(text)]));
            }
            contents.push(Content::user(vec![Part::text(system_message(
                "The output limit cut this response short. Continue directly from where it stopped.",
            ))]));
        } else {
            let error = ClientError::Decode(
                "response stopped with finish_reason=MALFORMED_FUNCTION_CALL".to_owned(),
            );
            stream.observe(StreamEvent::Retrying {
                attempt: used,
                next_attempt: used.saturating_add(1),
                max_attempts: u64::from(used) + u64::from(remaining) + 1,
                delay: std::time::Duration::ZERO,
                error: &error,
                error_class: "malformed_function_call",
            });
        }
    }
}

pub(crate) enum RequestKind<'a> {
    Reply { turn_id: &'a str },
    Extra(&'a Content),
}

pub(crate) fn append(part: &mut Part, text: &str) {
    if let Some(response) = part.function_response.as_mut()
        && let Some(map) = response.response.as_object_mut()
        && let Some((_, Value::String(body))) = map.iter_mut().next()
    {
        body.push_str("\n\n");
        body.push_str(text);
    }
}

fn passive(call: &FunctionCall) -> bool {
    match call.name.as_str() {
        "schedule" => true,
        "manage_task" => call.args.get("Action").and_then(Value::as_str) != Some("list"),
        _ => false,
    }
}

pub(crate) fn effort(profile: &Profile) -> String {
    match profile.thinking {
        ProfileThinking::Level(level) => level.to_ascii_lowercase(),
        ProfileThinking::Budget(budget) => budget.to_string(),
    }
}

impl crate::driver::Usage {
    fn add(&mut self, usage: nanocode_backend_antigravity_client::Usage, priority: bool) {
        let output = usage.candidates_token_count + usage.thoughts_token_count;
        self.merge(Self {
            input: usage.prompt_token_count,
            cached: usage.cached_content_token_count,
            output,
            reasoning: usage.thoughts_token_count,
            total: usage.total_token_count,
            priority: priority.then_some(GeminiTokens {
                input_tokens: usage.prompt_token_count,
                cached_input_tokens: usage.cached_content_token_count,
                output_tokens: output,
            }),
        });
    }

    const fn has_tokens(self) -> bool {
        self.total != 0 || self.input != 0 || self.output != 0
    }

    fn merge(&mut self, other: Self) {
        self.input += other.input;
        self.cached += other.cached;
        self.output += other.output;
        self.reasoning += other.reasoning;
        self.total += other.total;
        if let Some(other) = other.priority {
            let tokens = self.priority.get_or_insert_default();
            tokens.input_tokens += other.input_tokens;
            tokens.cached_input_tokens += other.cached_input_tokens;
            tokens.output_tokens += other.output_tokens;
        }
    }
}

fn call_billing(model: &str, call: crate::driver::Usage) -> ModelCallBilling {
    let totals = reported(model, call);
    let cost = match totals.estimated_cost() {
        Some(estimate) => ModelCallCost::EstimatedFromUsage(estimate.amount().nano_usd()),
        None if totals.cost_status() == CostStatus::UsageNotReported => {
            ModelCallCost::UsageNotReported
        }
        None => ModelCallCost::Unpriced,
    };
    ModelCallBilling {
        service_tier: if call.priority.is_some() {
            ServiceTier::Priority
        } else {
            ServiceTier::Standard
        },
        cost,
    }
}

pub(crate) fn reported(model: &str, usage: crate::driver::Usage) -> TurnUsage {
    let has_usage = usage.has_tokens();
    let estimated_cost = (has_usage && !mutated(Mutation::CostDropped))
        .then(|| {
            GeminiTokens {
                input_tokens: usage.input,
                cached_input_tokens: usage.cached,
                output_tokens: usage.output,
            }
            .estimate_with_priority(model, usage.priority.unwrap_or_default())
        })
        .flatten();
    let cost_status = match (has_usage, estimated_cost.is_some()) {
        (false, _) => CostStatus::UsageNotReported,
        (true, true) => CostStatus::EstimatedFromUsage,
        (true, false) => CostStatus::Other,
    };
    TurnUsage::from_reported(ReportedTurnUsage {
        input_tokens: usage.input,
        cached_input_tokens: usage.cached,
        cache_write_input_tokens: 0,
        output_tokens: usage.output,
        reasoning_output_tokens: usage.reasoning,
        total_tokens: usage.total,
        estimated_cost,
        cost_status,
    })
}

enum Phase {
    Calls,
    Answered,
    Request,
}

enum Replayed {
    None,
    Reply {
        reply: Reply,
        priority: bool,
        recovery_usage: Option<Box<crate::driver::Usage>>,
    },
    Preempted,
}

pub(crate) struct CallMetadata {
    priority: bool,
    recovery_usage: Option<Box<crate::driver::Usage>>,
    pub duration_ns: u64,
    pub time_to_first_event_ns: Option<u64>,
    pub time_to_first_output_ns: Option<u64>,
}

pub(crate) enum RequestOutcome {
    Reply(Reply, CallMetadata),
    Preempted,
}

enum ReplyOutcome {
    Answered,
    Called,
    Preempted,
}

async fn steered(preempt: Option<&mut nanocode_sync::watch::Receiver<u64>>) {
    if let Some(receiver) = preempt
        && receiver.changed().await.is_ok()
    {
        return;
    }
    std::future::pending::<()>().await;
}

fn fail_model_call(
    span: &Span,
    events: &AgentEventPublisher,
    call: u64,
    model: &str,
    started: nanocode_platform::Instant,
    status: &str,
    error: impl std::fmt::Display,
) {
    let duration_ns = elapsed_ns(started);
    span.record("status", status);
    span.record("otel.status_code", "ERROR");
    span.record("duration_ns", duration_ns);
    emit(
        events,
        AgentEventKind::ModelCallFailed,
        json!({
            "call_index": call,
            "model_call_index": call,
            "model": model,
            "duration_ns": duration_ns,
            "error": error.to_string(),
        }),
    );
}

impl State {
    fn phase(&self) -> Phase {
        match self.contents.last() {
            Some(content) if content.role == "model" && content.calls().next().is_some() => {
                Phase::Calls
            }
            Some(content) if content.role == "model" => Phase::Answered,
            _ => Phase::Request,
        }
    }

    pub(crate) fn open_ids(&self, turn: &str) -> Vec<String> {
        let Some(last) = self
            .contents
            .last()
            .filter(|_| matches!(self.phase(), Phase::Calls))
        else {
            return Vec::new();
        };
        let mut ids = crate::record::call_ids(turn, self.calls.saturating_sub(1), &last.parts);
        ids.drain(..self.progress.responses.len().min(ids.len()));
        ids
    }

    pub(crate) fn close_calls(&mut self, answer: &str) {
        let Some(last) = self
            .contents
            .last()
            .filter(|_| matches!(self.phase(), Phase::Calls))
        else {
            return;
        };
        let calls: Vec<_> = last.calls().cloned().collect();
        let mut responses = std::mem::take(&mut self.progress.responses);
        for call in calls.iter().skip(responses.len()) {
            responses.push(response(call, "error", answer.to_owned()));
        }
        self.push(Content::user(responses));
    }
}

impl Inner {
    pub(crate) fn origin(&self, context: Option<Arc<str>>) -> Origin {
        if mutated(Mutation::OriginMissing) {
            return Origin::default();
        }
        Origin {
            context: self.config.host_context.clone().or(context),
            session: Some(Arc::from(self.config.session.as_str())),
        }
    }

    pub(crate) fn compaction_origin(&self, context: Option<Arc<str>>) -> Origin {
        if mutated(Mutation::CompactionOriginMissing) {
            return Origin::default();
        }
        self.origin(context)
    }

    fn rendered_contents(&self, state: &State) -> Arc<Vec<Content>> {
        if self.profile.get().gemini {
            crate::clearing::clear_contents(&state.contents, self.config.tool_result_clearing)
        } else {
            Arc::clone(&state.contents)
        }
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "shared wire call helper for reply, side question, and compaction retries"
    )]
    async fn request_contents(
        &self,
        contents: Arc<Vec<Content>>,
        state: &State,
        kind: RequestKind<'_>,
        max_output_tokens: u32,
        call: u64,
        output: Output,
        events: &AgentEventPublisher,
        preempt: Option<&mut nanocode_sync::watch::Receiver<u64>>,
    ) -> Result<RequestOutcome> {
        let config = &self.config;
        let profile = self.profile.get();
        let contents = crate::images::inline_contents(&config.images, contents).await?;
        let extra = match kind {
            RequestKind::Reply { .. } => None,
            RequestKind::Extra(content) => {
                Some(crate::images::inline_content(&config.images, content).await?)
            }
        };
        let carried_results = match kind {
            RequestKind::Reply { turn_id } => {
                intact_tool_results(&contents, turn_id, call.saturating_sub(1))
            }
            RequestKind::Extra(_) => Vec::new(),
        };
        let fast_mode = self.fast_mode();
        let request = Request {
            contents,
            extra: extra.as_ref(),
            prefix: &config.prefix,
            profile: &profile,
            ids: &config.ids,
            step: state.step,
            call,
            max_output_tokens,
            execution: state.last_execution.as_deref(),
            labels: LabelsMode::for_route(&config.client.endpoint().route),
            fast_mode,
        };
        let effort_label = effort(&profile);
        let input_item_count = request.contents.len() + usize::from(extra.is_some());
        let context_window = (!mutated(Mutation::ModelCallContextWindowMissing)).then(|| {
            nanocode_types::events::ModelCallContextWindow {
                tokens: profile.context_window,
                auto_compact_token_limit: Some(self.compaction_limit()),
            }
        });
        emit(
            events,
            AgentEventKind::ModelCallStarted,
            json!({
                "call_index": call,
                "model_call_index": call,
                "model": profile.model,
                "reasoning_mode": "standard",
                "effort": effort_label,
                "context_window": context_window,
            }),
        );
        let span = if mutated(Mutation::ModelCallSpanMissing) {
            Span::none()
        } else {
            info_span!(
                target: "nanocode",
                "model.call",
                otel.kind = "internal",
                otel.status_code = Empty,
                session.id = config.session.as_str(),
                model = profile.model.as_str(),
                reasoning.mode = "standard",
                reasoning.effort = effort_label.as_str(),
                model.call_index = call,
                model.input.item_count = input_item_count,
                model.attempts = Empty,
                model.response.status = Empty,
                model.output.item_count = Empty,
                model.tool_call_count = Empty,
                status = Empty,
                duration_ns = Empty,
                input_tokens = Empty,
                cached_input_tokens = Empty,
                cache_write_input_tokens = Empty,
                output_tokens = Empty,
                reasoning_output_tokens = Empty,
                total_tokens = Empty,
                time_to_first_event_ns = Empty,
                time_to_first_output_ns = Empty,
            )
        };
        let started = nanocode_platform::now();
        let mut stream = ModelStream {
            call,
            model: &profile.model,
            output,
            events,
            started,
            t: StreamTiming::default(),
        };
        let recover = matches!(kind, RequestKind::Reply { .. });
        let reply = nanocode_sync::select! {
            () = steered(preempt) => {
                fail_model_call(&span, events, call, &profile.model, started, "cancelled", "a steer preempted this model call");
                return Ok(RequestOutcome::Preempted);
            }
            reply = stream_reply(&config.client, request, &mut stream, recover)
                .instrument(span.clone()) => reply,
        };
        let StreamReply {
            reply,
            attempts,
            priority,
            recovery_usage,
        } = match reply {
            Ok(reply) => reply,
            Err(error) => {
                let failure = model_error(&error);
                let status = if matches!(
                    failure,
                    NanocodeError::TurnCancelled | NanocodeError::TurnStopped
                ) {
                    "cancelled"
                } else {
                    "failed"
                };
                fail_model_call(&span, events, call, &profile.model, started, status, &error);
                return Err(failure);
            }
        };
        let mut usage = recovery_usage;
        usage.add(reply.usage, priority);
        let total_tokens = usage.total.max(usage.input + usage.output);
        let duration_ns = elapsed_ns(started);
        let first_event_ns = stream.t.first_event.unwrap_or(duration_ns);
        let finish_status = reply
            .finish_reason
            .as_deref()
            .unwrap_or("unknown")
            .to_ascii_lowercase();
        let tool_calls = reply
            .parts
            .iter()
            .filter(|part| part.function_call.is_some())
            .count();
        let reported_attempt = if mutated(Mutation::RetryAttemptLost) {
            1
        } else {
            attempts
        };
        span.record("model.attempts", reported_attempt);
        span.record("model.response.status", finish_status.as_str());
        span.record("model.output.item_count", reply.parts.len());
        span.record("model.tool_call_count", tool_calls);
        span.record("input_tokens", usage.input);
        span.record("cached_input_tokens", usage.cached);
        span.record("cache_write_input_tokens", 0_u64);
        span.record("output_tokens", usage.output);
        span.record("reasoning_output_tokens", usage.reasoning);
        span.record("total_tokens", total_tokens);
        span.record("time_to_first_event_ns", first_event_ns);
        if let Some(first_output_ns) = stream.t.first_output {
            span.record("time_to_first_output_ns", first_output_ns);
        }
        span.record("status", "completed");
        span.record("otel.status_code", "OK");
        span.record("duration_ns", duration_ns);
        let mut completed = json!({
            "call_index": call,
            "model_call_index": call,
            "model": profile.model,
            "billing": call_billing(&profile.model, usage),
            "attempt": reported_attempt,
            "connection_generation": 0,
            "status": finish_status,
            "duration_ns": duration_ns,
            "time_to_first_event_ns": first_event_ns,
            "time_to_first_output_ns": stream.t.first_output,
            "tool_calls": tool_calls,
            "usage": {
                "input_tokens": usage.input,
                "input_tokens_details": {"cached_tokens": usage.cached, "cache_write_tokens": 0},
                "output_tokens": usage.output,
                "output_tokens_details": {"reasoning_tokens": usage.reasoning},
                "total_tokens": total_tokens,
            },
        });
        if matches!(kind, RequestKind::Extra(_)) {
            completed["outside_turn_usage"] = Value::Bool(true);
        }
        if fast_mode || usage.priority.is_some() {
            completed["service_tier"] = json!(if usage.priority.is_some() {
                "priority"
            } else {
                "standard"
            });
        }
        if !mutated(Mutation::TimingDropped) {
            completed["timing"] = stream.timing(duration_ns, first_event_ns);
        }
        if !carried_results.is_empty() {
            completed["tool_results"] = json!(carried_results);
        }
        emit(events, AgentEventKind::ModelCallCompleted, completed);
        self.log_usage(call, &profile.model, usage);
        Ok(RequestOutcome::Reply(
            reply,
            CallMetadata {
                priority,
                recovery_usage: recovery_usage
                    .has_tokens()
                    .then(|| Box::new(recovery_usage)),
                duration_ns,
                time_to_first_event_ns: stream.t.first_event,
                time_to_first_output_ns: stream.t.first_output,
            },
        ))
    }

    fn log_usage(&self, call: u64, model: &str, usage: crate::driver::Usage) {
        use std::io::Write as _;
        let Some(logs) = &self.config.logs else {
            return;
        };
        let line = json!({
            "call_index": call,
            "model": model,
            "prompt_tokens": usage.input,
            "cache_read_tokens": usage.cached,
            "output_tokens": usage.output.saturating_sub(usage.reasoning),
            "thoughts_tokens": usage.reasoning,
            "total_tokens": usage.total,
        });
        let _ = std::fs::create_dir_all(logs);
        if let Ok(mut file) = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(logs.join(crate::driver::USAGE_LOG))
        {
            let _ = writeln!(file, "{line}");
        }
    }

    async fn write_transcript(&self, state: &State) {
        let Some(logs) = &self.config.logs else {
            return;
        };
        let logs = logs.clone();
        let (mut full, mut compact) = (String::new(), String::new());
        for (index, content) in state.transcript.iter().flatten().enumerate() {
            full.push_str(&content.to_json().encode());
            full.push('\n');
            let mut truncated = Vec::new();
            let mut short = content.clone();
            for part in short.parts_mut() {
                if let Some(text) = part.text.as_mut()
                    && truncate_utf8(text, 2_000)
                {
                    truncated.push("text");
                }
                if let Some(response) = part.function_response.as_mut()
                    && let Some(map) = response.response.as_object_mut()
                {
                    for (key, value) in map.iter_mut() {
                        if let Value::String(body) = value
                            && truncate_utf8(body, 2_000)
                        {
                            truncated.push(if key == "error" { "error" } else { "output" });
                        }
                    }
                }
            }
            let mut value: Value =
                serde_json::from_str(&short.to_json().encode()).unwrap_or(Value::Null);
            if let Some(map) = value.as_object_mut() {
                map.insert("step".into(), json!(index));
                if !truncated.is_empty() {
                    map.insert("truncated_fields".into(), json!(truncated));
                }
            }
            compact.push_str(&value.to_string());
            compact.push('\n');
        }
        let save = move || {
            std::fs::create_dir_all(&logs)?;
            sync_transcript(&logs.join("transcript_full.jsonl"), full.as_bytes()).and(
                sync_transcript(&logs.join("transcript.jsonl"), compact.as_bytes()),
            )
        };
        #[cfg(not(target_family = "wasm"))]
        let result = nanocode_platform::spawn_blocking(save)
            .await
            .map_err(std::io::Error::other)
            .and_then(|r| r);
        #[cfg(target_family = "wasm")]
        let result = save();
        if let Err(error) = result {
            nanocode_trace::warn!(%error, "could not save the transcript");
        }
    }

    async fn compact_reply(
        &self,
        state: &State,
        extra: &Content,
        events: &AgentEventPublisher,
    ) -> Result<(Reply, u64)> {
        let output_tokens = self.profile.get().compaction_output_tokens;
        let output = if mutated(Mutation::CompactionStreamed) {
            Output::Published
        } else {
            Output::Withheld
        };
        let mut contents = self.rendered_contents(state);
        let mut call = state.calls;
        let mut cleared_all = false;
        loop {
            match self
                .request_contents(
                    Arc::clone(&contents),
                    state,
                    RequestKind::Extra(extra),
                    output_tokens,
                    call,
                    output,
                    events,
                    None,
                )
                .await
            {
                Ok(RequestOutcome::Reply(reply, _)) => return Ok((reply, call.saturating_add(1))),
                Ok(RequestOutcome::Preempted) => return Err(NanocodeError::TurnCancelled),
                Err(error)
                    if is_context_overflow(&error)
                        && !mutated(Mutation::CompactionOverflowNotRecovered) =>
                {
                    if !cleared_all {
                        cleared_all = true;
                        if let Some(cleared) = crate::clearing::clear_all_responses(&contents) {
                            contents = cleared;
                            call = call.saturating_add(1);
                            continue;
                        }
                    }
                    if let Some(shorter) = crate::clearing::shrink_for_compaction(&contents) {
                        contents = shorter;
                        call = call.saturating_add(1);
                        continue;
                    }
                    return Err(error);
                }
                Err(error) => return Err(error),
            }
        }
    }

    pub(crate) async fn compact(
        &self,
        state: &mut State,
        events: &AgentEventPublisher,
        instructions: Option<&str>,
    ) -> Result<()> {
        emit(events, AgentEventKind::ModelCompactionStarted, json!({}));
        self.write_transcript(state).await;
        self.before_compaction(state).await;
        let result = self.compact_inner(state, events, instructions).await;
        if let Err(error) = &result
            && !matches!(error, NanocodeError::TurnCancelled)
        {
            emit(
                events,
                AgentEventKind::ModelCompactionFailed,
                json!({"error": error.to_string()}),
            );
        }
        result
    }

    async fn compact_inner(
        &self,
        state: &mut State,
        events: &AgentEventPublisher,
        instructions: Option<&str>,
    ) -> Result<()> {
        let extra = Content::user(vec![Part::text(match instructions {
            Some(text) => format!("{}\n\n## Compact Instructions\n{text}", prompts::COMPACTION),
            None => prompts::COMPACTION.to_owned(),
        })]);
        let (reply, next_calls) = self.compact_reply(state, &extra, events).await?;
        if let Some(error) = finish_reason_error(reply.finish_reason.as_deref(), false) {
            return Err(error);
        }
        state.calls = next_calls;
        let summary = visible(&reply.parts);
        if has_calls(&reply.parts) || summary.trim().is_empty() {
            return Err(NanocodeError::InvalidRequest(
                "Antigravity compaction returned an empty or tool-calling reply".into(),
            ));
        }
        let keep = self.profile.get().max_user_requests;
        let requests = &state.requests[state.requests.len().saturating_sub(keep)..];
        let mut text = prompts::context_summary(
            &local_timestamp(nanocode_platform::system_time()),
            requests,
            summary.trim(),
            self.config.logs.is_some(),
        );
        if let Some(hook) = &self.config.compaction_hooks.after
            && let Some(context) = hook(self.config.session.clone()).await
            && !context.trim().is_empty()
            && !mutated(Mutation::CompactionContextDropped)
        {
            text.push_str("\n\n");
            text.push_str(&system_message(&context));
        }
        let summary = Content::user(vec![Part::text(text)]);
        if let Some(transcript) = state.transcript.as_mut() {
            transcript.push(summary.clone());
        }
        state.contents = Arc::new(vec![summary]);
        state.step += 1;
        state.prompt_tokens = 0;
        state.streak = 0;
        emit(events, AgentEventKind::ModelCompactionCompleted, json!({}));
        Ok(())
    }

    fn context<'a>(
        &'a self,
        call_id: &'a str,
        turn: &'a Turn,
        instruction_revision: Option<u64>,
    ) -> ToolContext<'a> {
        let revision = instruction_revision.filter(|_| !mutated(Mutation::RevisionMissing));
        let host_context = (!mutated(Mutation::HostContextMissing)).then_some(&*turn.host_context);
        ToolContext::new(
            self.config.model.as_str(),
            &self.config.session,
            call_id,
            &[],
            usize::MAX,
        )
        .with_root_session_id(Some(self.config.lineage.root_session_id.as_str()))
        .with_turn_id(Some(&turn.id))
        .with_instruction_revision(revision)
        .with_host_context(host_context)
    }

    async fn execute(
        &self,
        name: &str,
        args: &Value,
        context: ToolContext<'_>,
        events: &AgentEventPublisher,
        model_call_index: u64,
    ) -> Ran {
        let reconciles = self
            .config
            .facts
            .as_ref()
            .is_some_and(crate::facts::AntigravityFacts::reconciles_results);
        let created = (!reconciles
            || mutated(Mutation::FactsResultStamped)
            || mutated(Mutation::FactsResultFormatted))
        .then(nanocode_platform::system_time);
        let nano = &self.config.nano;
        if !nano.handles(name) {
            return Ran::error(format!(
                "Encountered error in tool validation: tool {name:?} not found"
            ));
        }
        let own_format = nano.own_format(name);
        let (key, output, wrap) = match nano
            .call(name, args, context, events, model_call_index)
            .await
        {
            Ok(output) if own_format => return Ran::plain("output", output),
            Err(output) if own_format => return Ran::plain("error", output),
            Ok(output) => {
                let prefix = created.map_or_else(String::new, |start| {
                    with_header(start, nanocode_platform::system_time(), "")
                });
                ("output", output, Wrap::new(prefix, true))
            }
            Err(output) => (
                "error",
                output,
                Wrap::new("Encountered error in tool execution: ".to_owned(), false),
            ),
        };
        let (rendered, cut_by_wrap) = wrap.render_checked(&output.text);
        Ran {
            key,
            body: rendered,
            parts: output.parts,
            wrapped: Some((output.text, wrap)),
            truncated: output.truncated || cut_by_wrap,
        }
    }

    pub(crate) fn formatted(
        &self,
        name: &str,
        key: &'static str,
        body: String,
    ) -> (&'static str, String, bool) {
        let nano = &self.config.nano;
        if nano.own_format(name) {
            return (key, body, false);
        }
        match key {
            "error" => (
                "error",
                format!("Encountered error in tool execution: {body}"),
                false,
            ),
            _ => (
                "output",
                truncate(&body, None),
                body.len() > nanocode_backend_antigravity_tools::TRUNCATE_LIMIT,
            ),
        }
    }

    async fn recover(&self, name: &str, context: ToolContext<'_>) -> RecoveredTool {
        let nano = &self.config.nano;
        if nano.handles(name) {
            match nano.recover(name, context).await {
                RecoveredCall::Found(Ok(output)) => {
                    return RecoveredTool::Found(Ran::plain("output", output));
                }
                RecoveredCall::Found(Err(output)) if nano.own_format(name) => {
                    return RecoveredTool::Found(Ran::plain("error", output));
                }
                RecoveredCall::Found(Err(output)) => {
                    return RecoveredTool::Found(Ran {
                        key: "error",
                        body: format!("Encountered error in tool execution: {}", output.text),
                        parts: output.parts,
                        wrapped: None,
                        truncated: false,
                    });
                }
                RecoveredCall::Unsent => return RecoveredTool::Unsent,
                RecoveredCall::Unknown => {}
            }
        }
        RecoveredTool::Found(Ran::error(MOVED.to_owned()))
    }

    fn finish_execution(&self, state: &mut State) {
        state.executions += 1;
        state.last_execution = Some(crate::harness::new_id(&format!(
            "{}-execution-{}-{:?}",
            self.config.session,
            state.executions,
            nanocode_platform::system_time()
        )));
    }

    async fn open(&self, state: &mut State, prompt: &Prompt, id: &str) -> Result<()> {
        if state.contents.is_empty() {
            for message in prompt.transcript() {
                let parts = vec![Part::text(message.content().to_owned())];
                state.push(if message.role() == PromptMessageRole::Assistant {
                    Content::model(parts)
                } else {
                    Content::user(parts)
                });
            }
        }
        let (text, attachments) =
            crate::images::store_prompt_parts(&self.config.images, &prompt.instruction).await?;
        if !state.contents.is_empty() {
            state.step += 1;
        }
        let settings = (!state.settings_sent).then(|| self.profile.get().display.clone());
        state.settings_sent = true;
        state.requests.push(text.clone());
        let mut parts = vec![Part::text(prompts::user_request(
            &text,
            &local_timestamp(nanocode_platform::system_time()),
            settings.as_deref(),
        ))];
        parts.extend(attachments);
        if let Some(notice) = self.pending_system_notice.update(Option::take)
            && prompts::should_send_template_notice(&state.contents, &notice)
        {
            parts.push(Part::text(system_message(&notice)));
        }
        state.push(Content::user(parts));
        state.progress = Progress {
            instruction_revision: prompt.instruction_revision(),
            ..Progress::default()
        };
        state.operation = self.config.durable.as_ref().map(|_| id.to_owned());
        Ok(())
    }

    pub(crate) async fn turn(
        self: &Arc<Self>,
        mut state: State,
        prompt: &Prompt,
        turn: &Turn,
        id: &str,
    ) -> Result<TurnResult> {
        if let Some(notice) = &self.config.notice
            && !self.noticed.swap(true, Ordering::SeqCst)
        {
            emit(
                &turn.events,
                AgentEventKind::RunError,
                json!({"error": notice, "source": "antigravity", "observational": true}),
            );
        }
        let mut recovering = state.operation.as_deref() == Some(id);
        if !recovering {
            self.open(&mut state, prompt, id).await?;
            self.persist(&state).await?;
        } else if mutated(Mutation::RevisionForgotten) {
            state.progress.instruction_revision = None;
        }
        if !mutated(Mutation::SteerBoundaryPerProcess) {
            turn.calls.fetch_max(state.progress.calls, Ordering::SeqCst);
        }
        self.retain_steers(&mut state, turn).await?;
        loop {
            self.rounds(&mut state, turn, recovering).await?;
            recovering = false;
            self.close_steer_admission(turn).await?;
            if turn.steers.get().is_empty() {
                break;
            }
            turn.accepting.store(true, Ordering::SeqCst);
        }
        self.finish_execution(&mut state);
        self.save(&state);
        self.write_transcript(&state).await;
        let model = self.profile.get().model.clone();
        Ok(TurnResult {
            request_id: Some(id.to_owned()),
            turn_id: Some(id.to_owned()),
            final_message: state.progress.message.clone(),
            usage: Some(reported(&model, state.progress.usage)),
            boundary: None,
        })
    }

    async fn run_compaction(&self, state: &mut State, turn: &Turn, advance: bool) -> Result<()> {
        self.compact(state, &turn.events, None).await?;
        self.fact_compacted(&turn.id, state, true).await?;
        if advance || mutated(Mutation::CompactionAdvancesOnResume) {
            self.persist(state).await
        } else {
            self.save(state);
            Ok(())
        }
    }

    async fn rounds(&self, state: &mut State, turn: &Turn, mut recovering: bool) -> Result<()> {
        let mut resumed = recovering;
        let subagent = self.config.lineage.origin == nanocode_agent_core::Origin::Subagent;
        let releases = self.config.host_reinvokes_root && !subagent;
        let holds = self.config.host_reinvokes_root && subagent;
        loop {
            let answered = recovering
                && matches!(state.phase(), Phase::Answered)
                && turn.steers.get().is_empty();
            match state.phase() {
                Phase::Calls => self.calls(state, turn, recovering).await?,
                Phase::Answered if answered && !holds => return Ok(()),
                Phase::Answered | Phase::Request => {}
            }
            recovering = false;
            let advance = !resumed;
            resumed = false;
            if !answered {
                if state.prompt_tokens >= self.compaction_limit() {
                    self.run_compaction(state, turn, advance).await?;
                }
                let outcome = match self.reply(state, turn, advance).await {
                    Ok(outcome) => outcome,
                    Err(error)
                        if model_failure(&error).is_some_and(|failure| failure.refused_media)
                            && !mutated(Mutation::RefusedPdfRecoverySkipped)
                            && crate::images::omit_refused_pdfs(&mut state.contents) =>
                    {
                        self.reply(state, turn, false).await?
                    }
                    Err(error)
                        if is_context_overflow(&error)
                            && !state.contents.is_empty()
                            && !mutated(Mutation::OverflowCompactionSkipped) =>
                    {
                        self.run_compaction(state, turn, false).await?;
                        self.reply(state, turn, false).await?
                    }
                    Err(error) => return Err(error),
                };
                if mutated(Mutation::SteerBoundaryPerProcess) {
                    turn.calls.store(state.progress.calls, Ordering::SeqCst);
                }
                if matches!(outcome, ReplyOutcome::Called | ReplyOutcome::Preempted)
                    || !turn.steers.get().is_empty()
                {
                    continue;
                }
            }
            let waits = |pending: &crate::nanotools::Notices| {
                !releases && (pending.busy || (holds && pending.unavailable))
            };
            let mut pending = self.config.nano.notices(false).await;
            if pending.notices.is_empty() && !waits(&pending) {
                return Ok(());
            }
            while pending.notices.is_empty() && waits(&pending) && turn.steers.get().is_empty() {
                pending = self.config.nano.notices(true).await;
            }
            self.finish_execution(state);
            if pending.notices.is_empty() {
                if turn.steers.get().is_empty() {
                    return Ok(());
                }
                continue;
            }
            for notice in pending.notices {
                state.step += 1;
                state.push(Content::user(vec![Part::text(notice)]));
            }
            if !self.config.nano.has_code_mode() && state.streak >= 2 {
                state.streak = 0;
                state.step += 1;
                state.push(Content::user(vec![Part::text(system_message(REMINDER))]));
            }
            self.persist(state).await?;
        }
    }

    async fn begin_model(
        &self,
        state: &State,
        step: &str,
        index: u32,
        advance: bool,
    ) -> Result<Replayed> {
        self.save(state);
        let (Some(owner), Some(operation)) = (&self.config.durable, &state.operation) else {
            return Ok(Replayed::None);
        };
        let input = EncodedPayload::encode(&json!({"call": index})).map_err(agent_error)?;
        let admit = |writes| {
            owner.admit_step(
                operation.clone(),
                writes,
                step.to_owned(),
                MODEL_STEP.to_owned(),
                input,
                StepRecovery::Rerun,
            )
        };
        let begun = if advance {
            self.write(state, |continuation| {
                admit(vec![OwnerWrite::Advance { continuation }])
            })
            .await?
        } else {
            admit(Vec::new()).await
        }
        .map_err(agent_error)?;
        let BeginStep::Replay(output) = begun else {
            return Ok(Replayed::None);
        };
        let output: Value = owner
            .load_payload(output)
            .await
            .map_err(agent_error)?
            .decode()
            .map_err(agent_error)?;
        if output.get("refused").is_some() {
            return Ok(Replayed::Preempted);
        }
        #[derive(serde::Deserialize)]
        struct ReplayedReply {
            parts: Vec<Part>,
            usage: nanocode_backend_antigravity_client::Usage,
            #[serde(default)]
            priority: bool,
            #[serde(default)]
            recovery_usage: Option<Box<crate::driver::Usage>>,
        }
        let saved: ReplayedReply = serde_json::from_value(output)
            .map_err(|error| NanocodeError::InvalidCheckpoint(error.to_string()))?;
        Ok(Replayed::Reply {
            reply: Reply {
                parts: saved.parts,
                usage: saved.usage,
                ..Reply::default()
            },
            priority: saved.priority,
            recovery_usage: saved.recovery_usage,
        })
    }

    async fn finish_model(&self, state: &State, step: &str, output: &Value) -> Result<()> {
        self.save(state);
        let (Some(owner), Some(operation)) = (&self.config.durable, &state.operation) else {
            return Ok(());
        };
        let output = EncodedPayload::encode(output).map_err(agent_error)?;
        self.write(state, |continuation| {
            owner.commit_writes(
                operation.clone(),
                vec![
                    OwnerWrite::CompleteStep {
                        step_id: step.to_owned(),
                        output,
                    },
                    OwnerWrite::Advance { continuation },
                ],
            )
        })
        .await?
        .map(drop)
        .map_err(agent_error)
    }

    async fn reply(&self, state: &mut State, turn: &Turn, advance: bool) -> Result<ReplyOutcome> {
        let events = &turn.events;
        let index = state.progress.calls + 1;
        let step = format!("model-{index}");
        let (replayed, binds) = if turn.calls.load(Ordering::SeqCst) >= index {
            let replayed = self.begin_model(state, &step, index, advance).await?;
            let only_bound = !matches!(replayed, Replayed::None);
            let binds = self.inject_steers(state, turn, index, only_bound).await?;
            if !binds.is_empty() && !only_bound && !self.facts_only() {
                self.persist(state).await?;
            }
            (replayed, binds)
        } else {
            let binds = self.inject_steers(state, turn, index, false).await?;
            if !mutated(Mutation::SteerBoundaryPerProcess) {
                turn.calls.fetch_max(index, Ordering::SeqCst);
            }
            let replayed = self
                .begin_model(state, &step, index, advance || !binds.is_empty())
                .await?;
            (replayed, binds)
        };
        self.bind_steers(turn, &binds, index).await?;
        if !mutated(Mutation::RunSteeredEarly) {
            Self::report_steers(turn, &binds);
        }
        let call_index = state.calls;
        let recorded =
            !matches!(replayed, Replayed::None) && self.recorded(&turn.id, index).await?;
        if !recorded {
            self.sync_inherited(&turn.id, state).await?;
            self.sync_facts(&turn.id, &state.contents).await?;
            if let Some(facts) = self.only_facts() {
                facts.pin().await?;
            }
        }
        let (reply, priority, recovery_usage, metadata) = match replayed {
            Replayed::Preempted => {
                state.calls += 1;
                state.progress.calls = index;
                return Ok(ReplyOutcome::Preempted);
            }
            Replayed::Reply {
                reply,
                priority,
                recovery_usage,
            } => (
                reply,
                priority,
                recovery_usage.as_deref().copied().unwrap_or_default(),
                None,
            ),
            Replayed::None => {
                let max_output_tokens = self.profile.get().max_output_tokens;
                let mut preempt = (self.config.steer_preempts_model
                    && !mutated(Mutation::ModelSteerWaits))
                .then(|| {
                    let mut receiver = turn.preempt.subscribe();
                    if !turn.steers.get().is_empty() {
                        receiver.mark_changed();
                    }
                    receiver
                });
                let contents = self.rendered_contents(state);
                match self
                    .request_contents(
                        contents,
                        state,
                        RequestKind::Reply { turn_id: &turn.id },
                        max_output_tokens,
                        call_index,
                        Output::Published,
                        events,
                        preempt.as_mut(),
                    )
                    .await?
                {
                    RequestOutcome::Reply(reply, meta) => (
                        reply,
                        meta.priority,
                        meta.recovery_usage.as_deref().copied().unwrap_or_default(),
                        Some(meta),
                    ),
                    RequestOutcome::Preempted => {
                        state.calls += 1;
                        state.progress.calls = index;
                        let output = json!({"refused": "a steer preempted this model call"});
                        self.finish_model(state, &step, &output).await?;
                        return Ok(ReplyOutcome::Preempted);
                    }
                }
            }
        };
        state.calls += 1;
        state.progress.calls = index;
        let mut call_usage = recovery_usage;
        call_usage.add(reply.usage, priority);
        let output_tokens = call_usage.output;
        state.progress.usage.merge(call_usage);
        state.prompt_tokens = reply.usage.prompt_token_count;
        state.step += 1;
        let parts = normalize(reply.parts, self.profile.get().skip_signature);
        let called = has_calls(&parts);
        if let Some(error) = finish_reason_error(reply.finish_reason.as_deref(), called) {
            return Err(error);
        }
        let message = visible(&parts);
        if !message.is_empty() {
            state.progress.message = message.clone();
            emit(
                events,
                AgentEventKind::AssistantMessage,
                json!({"model_call_index": call_index, "item_id": format!("call-{call_index}"), "text": message}),
            );
        }
        if !called && !self.config.nano.has_code_mode() {
            state.streak += 1;
        }
        if !recorded {
            let ids = crate::record::call_ids(&turn.id, call_index, &parts);
            let call_cost = (self.fast_mode() || call_usage.priority.is_some())
                .then(|| {
                    reported(self.config.model.as_str(), call_usage)
                        .estimated_cost()
                        .map(|cost| cost.amount())
                })
                .flatten();
            self.fact_model(
                &turn.id,
                index,
                &parts,
                &ids,
                (state.counters(call_cost), output_tokens),
                metadata.as_ref().map(|t| t.duration_ns),
                metadata.as_ref().and_then(|t| t.time_to_first_event_ns),
                metadata.as_ref().and_then(|t| t.time_to_first_output_ns),
            )
            .await?;
        }
        let mut output = json!({"parts": parts, "usage": reply.usage});
        if recovery_usage.has_tokens() {
            output["recovery_usage"] = json!(recovery_usage);
        }
        if priority {
            output["priority"] = Value::Bool(true);
        }
        if !parts.is_empty() && (called || !message.trim().is_empty()) {
            state.push(Content::model(parts));
        }
        self.finish_model(state, &step, &output).await?;
        Ok(if called {
            ReplyOutcome::Called
        } else {
            ReplyOutcome::Answered
        })
    }

    async fn resolve_call(
        &self,
        batch: &CallBatch<'_>,
        call: &FunctionCall,
        call_id: &str,
        recover: bool,
        preempt: &mut nanocode_sync::watch::Receiver<u64>,
    ) -> Result<Ran> {
        if recover && let Some(settled) = self.settled_result(call_id).await? {
            let (key, body, truncated) = if settled.raw && self.facts_only() {
                self.formatted(&call.name, settled.key, settled.body)
            } else {
                (settled.key, settled.body, false)
            };
            return Ok(Ran {
                key,
                body,
                parts: settled.parts,
                wrapped: None,
                truncated,
            });
        }
        let replayed = self.config.nano.is_code_mode(&call.name)
            && nanocode_gates::cells::replayed(&call.name);
        let unstarted = recover && self.undispatched(call_id, replayed).await?;
        let context = self.context(call_id, batch.turn, batch.instruction_revision);
        let mut allow_intended = false;
        if recover && !unstarted {
            match self.recover(&call.name, context).await {
                RecoveredTool::Found(ran) => return Ok(ran),
                RecoveredTool::Unsent => allow_intended = true,
            }
        }
        let turn = batch.turn;
        emit(
            &turn.events,
            AgentEventKind::ToolCall,
            json!({
                "call_id": call_id,
                "tool": call.name,
                "arguments": call.args,
                "model_call_index": batch.call_index,
            }),
        );
        self.fact_intent(&turn.id, call_id, &call.name, allow_intended)
            .await?;
        if let Some(facts) = self.only_facts() {
            facts.pin().await?;
        }
        let mut execution = std::pin::pin!(self.execute(
            &call.name,
            &call.args,
            context,
            &turn.events,
            batch.call_index,
        ));
        loop {
            nanocode_sync::select! {
                ran = &mut execution => return Ok(ran),
                changed = preempt.changed() => {
                    if changed.is_err() {
                        return Ok(execution.await);
                    }
                    if !turn.steers.get().is_empty()
                        && !mutated(Mutation::ToolSteerWaits)
                    {
                        self.config.nano.preempt_turn().await;
                    }
                }
            }
        }
    }

    async fn calls(&self, state: &mut State, turn: &Turn, recovering: bool) -> Result<()> {
        let calls: Vec<_> = state
            .contents
            .last()
            .map(|content| content.calls().cloned().collect())
            .unwrap_or_default();
        let call_index = state.calls.saturating_sub(1);
        let start = state.progress.responses.len();
        let ids = state
            .contents
            .last()
            .map(|content| crate::record::call_ids(&turn.id, call_index, &content.parts))
            .unwrap_or_default();
        assert_eq!(calls.len(), ids.len());
        let batch = CallBatch {
            turn,
            call_index,
            instruction_revision: state.progress.instruction_revision,
        };
        let mut preempt = turn.preempt.subscribe();
        preempt.mark_unchanged();
        for (index, call) in calls.iter().enumerate().skip(start) {
            state.step += 1;
            let call_id = &ids[index];
            let recover = recovering && (index == start || self.facts_only());
            let mut ran = self
                .resolve_call(&batch, call, call_id, recover, &mut preempt)
                .await?;
            crate::images::offload_parts(&self.config.images, &mut ran.parts).await?;
            self.fact_result(
                call_id,
                (ran.key, &ran.body),
                &ran.parts,
                ran.wrapped.as_ref(),
                Some(&call.name),
                None,
            )
            .await?;
            let mut event = json!({
                "call_id": call_id,
                "tool": call.name,
                "result": crate::record::event_result(&ran.body, &ran.parts),
                "status": if ran.key == "error" { "failed" } else { "completed" },
            });
            if ran.truncated
                && let Some(object) = event.as_object_mut()
            {
                object.insert("truncated".to_owned(), Value::Bool(true));
            }
            emit(&turn.events, AgentEventKind::ToolResult, event);
            state
                .progress
                .responses
                .push(response_with_parts(call, ran.key, ran.body, ran.parts));
            if index + 1 < calls.len() && !mutated(Mutation::MovedForgetsResults) {
                self.persist(state).await?;
            }
        }
        let mut responses = std::mem::take(&mut state.progress.responses);
        for notice in self.config.nano.notices(false).await.notices {
            state.step += 1;
            if let Some(last) = responses.last_mut() {
                append(last, &notice);
            }
        }
        if !self.config.nano.has_code_mode() {
            state.streak = match calls.iter().filter(|call| !passive(call)).count() {
                0 => state.streak,
                1 => state.streak + 1,
                _ => 0,
            };
            if state.streak >= 2 {
                state.streak = 0;
                state.step += 1;
                if let Some(last) = responses.last_mut() {
                    append(last, &system_message(REMINDER));
                }
            }
        }
        state.push(Content::user(responses));
        self.persist(state).await
    }

    pub(crate) async fn generate_title(
        &self,
        content: String,
        model: nanocode_agent_core::ModelSelection,
    ) -> Result<Option<String>> {
        let Some(input) = nanocode_agent_core::title::input(&content) else {
            return Ok(None);
        };
        let profile = Profile::for_model(&model.model).with_level(Some("LOW"));
        let mut generation = profile.generation(profile.max_output_tokens);
        if let Json::Object(fields) = &mut generation {
            fields.push(("responseMimeType".to_owned(), Json::str("application/json")));
        }
        let body = Json::object([
            (
                "contents",
                Json::Array(vec![Json::object([
                    ("role", Json::str("user")),
                    (
                        "parts",
                        Json::Array(vec![Json::object([("text", Json::str(input))])]),
                    ),
                ])]),
            ),
            (
                "systemInstruction",
                Prefix::new(nanocode_agent_core::title::INSTRUCTIONS, &[]).system,
            ),
            ("generationConfig", generation),
        ])
        .encode();
        let reply = self
            .origin(None)
            .scope(self.config.client.generate(&profile.model, &body))
            .await
            .map_err(|error| model_error(&error))?;
        Ok(nanocode_agent_core::title::parse(&visible(&reply.parts)))
    }

    pub(crate) async fn side_question(&self, question: String) -> Result<SideAnswer> {
        let state = self.load();
        if state.contents.is_empty() {
            return Err(NanocodeError::InvalidRequest(
                "a side question requires a completed turn".into(),
            ));
        }
        let mut parts: Vec<_> = state
            .contents
            .last()
            .filter(|content| content.role == "model")
            .map(|content| {
                content
                    .calls()
                    .map(|call| response(call, "output", RUNNING.to_owned()))
                    .collect()
            })
            .unwrap_or_default();
        parts.push(Part::text(
            nanocode_agent_core::backend::side_question_prompt(&question),
        ));
        let extra = Content::user(parts);
        let (runtime, _events) =
            nanocode_agent_core::backend::BackendRuntime::new(self.config.session.clone());
        let max_output_tokens = self.profile.get().max_output_tokens;
        let contents = self.rendered_contents(&state);
        let RequestOutcome::Reply(reply, meta) = self
            .origin(None)
            .scope(self.request_contents(
                contents,
                &state,
                RequestKind::Extra(&extra),
                max_output_tokens,
                state.calls,
                Output::Withheld,
                &runtime.events(),
                None,
            ))
            .await?
        else {
            return Err(NanocodeError::TurnCancelled);
        };
        if let Some(error) = finish_reason_error(reply.finish_reason.as_deref(), false) {
            return Err(error);
        }
        let text = visible(&reply.parts);
        if text.trim().is_empty() {
            return Err(NanocodeError::InvalidRequest(
                if has_calls(&reply.parts) {
                    "the side question response called a tool instead of answering directly"
                } else {
                    "the side question response contained no text"
                }
                .into(),
            ));
        }
        let model = self.profile.get().model.clone();
        let mut usage = crate::driver::Usage::default();
        usage.add(reply.usage, meta.priority);
        Ok(SideAnswer::new(text, Some(reported(&model, usage))))
    }
}

fn intact_tool_results(contents: &[Content], turn_id: &str, prev_call: u64) -> Vec<String> {
    let tail_start = contents
        .iter()
        .rposition(|content| content.role == "model")
        .map_or(0, |idx| idx + 1);
    let fallback = tail_start
        .checked_sub(1)
        .and_then(|idx| contents.get(idx))
        .filter(|content| content.role == "model")
        .map(|content| crate::record::call_ids(turn_id, prev_call, &content.parts))
        .unwrap_or_default();
    let mut ids = Vec::new();
    let mut pos = 0usize;
    for content in contents[tail_start..].iter().filter(|c| c.role == "user") {
        for resp in content
            .parts
            .iter()
            .filter_map(|part| part.function_response.as_ref())
        {
            let index = pos;
            pos += 1;
            if resp.response.get("error").is_some()
                || resp.response.as_str() == Some(crate::clearing::CLEARED)
                || resp.response.get("output").and_then(Value::as_str)
                    == Some(crate::clearing::CLEARED)
            {
                continue;
            }
            if let Some(id) = resp
                .id
                .as_deref()
                .or_else(|| fallback.get(index).map(String::as_str))
            {
                ids.push(id.to_owned());
            }
        }
    }
    ids
}
