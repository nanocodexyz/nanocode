use std::{
    convert::Infallible,
    error::Error,
    fmt,
    future::{Future, IntoFuture},
    pin::Pin,
    sync::Arc,
    task::{Context, Poll},
};

use nanocode_platform::Instant;
use nanocode_sync::{Stream, future::poll_fn, mpsc};
use nanocode_trace::{Instrument, info_span};
use nanocode_types::events::{RunFailure, RunFailureKind};

use crate::client::{
    ContentItem, CostStatus, EstimatedUsdCost, EventSink, MessageRole, Model, ResponseEvent,
    ResponseItem, ResponsesAttempt, ResponsesAttemptFactory, ResponsesError, ResponsesOutput,
    ResponsesServiceError, ResponsesServiceResponse, Usage,
    call::{BoxError, Service},
    pricing::ServiceTier,
};

use super::{
    builder::{ResponseTurn, Session},
    compaction,
    context::{assign_missing_response_item_ids, is_canonical_context_item},
    state::RejectedRequestRepair,
};

#[derive(Clone, Debug)]
pub struct ResponseInput {
    items: Vec<ResponseItem>,
}

impl ResponseInput {
    #[must_use]
    pub fn content(content: impl IntoIterator<Item = ContentItem>) -> Self {
        Self {
            items: vec![ResponseItem::message(MessageRole::User, content)],
        }
    }

    #[must_use]
    pub fn estimated_tokens(&self) -> u64 {
        self.items
            .iter()
            .map(compaction::estimate_item_tokens)
            .fold(0, u64::saturating_add)
    }

    #[must_use]
    pub fn items(items: impl IntoIterator<Item = ResponseItem>) -> Self {
        Self {
            items: items.into_iter().collect(),
        }
    }
}

impl From<String> for ResponseInput {
    fn from(text: String) -> Self {
        Self::content([ContentItem::InputText {
            text: text.into_boxed_str(),
        }])
    }
}

impl From<&str> for ResponseInput {
    fn from(text: &str) -> Self {
        Self::from(text.to_owned())
    }
}

#[derive(Clone)]
pub struct CompletedResponse {
    output: Arc<[ResponseItem]>,
    output_text: Arc<str>,
    reported_model: Option<String>,
    usage: Option<Usage>,
    estimated_cost: Option<EstimatedUsdCost>,
    cost_status: CostStatus,
    end_turn: Option<bool>,
}

impl CompletedResponse {
    #[must_use]
    pub fn output(&self) -> &[ResponseItem] {
        &self.output
    }

    #[must_use]
    pub fn output_text(&self) -> &str {
        &self.output_text
    }

    #[must_use]
    pub fn reported_model(&self) -> Option<&str> {
        self.reported_model.as_deref()
    }

    pub fn tool_calls(&self) -> impl Iterator<Item = &ResponseItem> {
        self.output.iter().filter(|item| {
            matches!(
                item,
                ResponseItem::FunctionCall { .. }
                    | ResponseItem::CustomToolCall { .. }
                    | ResponseItem::LocalShellCall { .. }
                    | ResponseItem::ToolSearchCall { .. }
            )
        })
    }

    #[must_use]
    pub const fn usage(&self) -> Option<&Usage> {
        self.usage.as_ref()
    }

    #[must_use]
    pub const fn estimated_cost(&self) -> Option<&EstimatedUsdCost> {
        self.estimated_cost.as_ref()
    }

    #[must_use]
    pub const fn cost_status(&self) -> CostStatus {
        self.cost_status
    }

    #[must_use]
    pub const fn end_turn(&self) -> Option<bool> {
        self.end_turn
    }
}

impl fmt::Debug for CompletedResponse {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("CompletedResponse")
            .field("output_items", &self.output.len())
            .field("output_text", &self.output_text)
            .field("end_turn", &self.end_turn)
            .finish_non_exhaustive()
    }
}

#[derive(Clone)]
pub struct CompletedCompaction {
    usage: Option<Usage>,
    estimated_cost: Option<EstimatedUsdCost>,
    cost_status: CostStatus,
}

impl CompletedCompaction {
    #[must_use]
    pub const fn usage(&self) -> Option<&Usage> {
        self.usage.as_ref()
    }

    #[must_use]
    pub const fn estimated_cost(&self) -> Option<&EstimatedUsdCost> {
        self.estimated_cost.as_ref()
    }

    #[must_use]
    pub const fn cost_status(&self) -> CostStatus {
        self.cost_status
    }
}

#[cfg(not(target_family = "wasm"))]
type ResponseFuture<'a> =
    Pin<Box<dyn Future<Output = Result<CompletedResponse, ResponseError>> + Send + 'a>>;
#[cfg(target_family = "wasm")]
type ResponseFuture<'a> =
    Pin<Box<dyn Future<Output = Result<CompletedResponse, ResponseError>> + 'a>>;

#[must_use = "a response does no work unless it is streamed or awaited"]
pub struct Response<'a> {
    events: mpsc::Receiver<ResponseEvent>,
    run: ResponseFuture<'a>,
    progress: Progress,
}

enum Progress {
    Running {
        completed: bool,
    },
    Succeeded {
        result: CompletedResponse,
        completed: bool,
    },
    Failed {
        error: ResponseError,
        reported: bool,
    },
}

impl<'a> Response<'a> {
    pub(super) fn new(events: mpsc::Receiver<ResponseEvent>, run: ResponseFuture<'a>) -> Self {
        Self {
            events,
            run,
            progress: Progress::Running { completed: false },
        }
    }
}

impl Stream for Response<'_> {
    type Item = Result<ResponseEvent, ResponseError>;

    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        let this = &mut *self;
        loop {
            if let Poll::Ready(Some(event)) = this.events.poll_recv(cx) {
                if matches!(event, ResponseEvent::Completed { .. })
                    && let Progress::Running { completed } | Progress::Succeeded { completed, .. } =
                        &mut this.progress
                {
                    *completed = true;
                }
                return Poll::Ready(Some(Ok(event)));
            }
            return match &mut this.progress {
                Progress::Running { completed } => match this.run.as_mut().poll(cx) {
                    Poll::Ready(Ok(result)) => {
                        this.progress = Progress::Succeeded {
                            result,
                            completed: *completed,
                        };
                        continue;
                    }
                    Poll::Ready(Err(error)) => {
                        this.progress = Progress::Failed {
                            error,
                            reported: false,
                        };
                        continue;
                    }
                    Poll::Pending => Poll::Pending,
                },
                Progress::Succeeded {
                    result,
                    completed: completed @ false,
                } => {
                    *completed = true;
                    Poll::Ready(Some(Ok(ResponseEvent::Completed {
                        usage: result.usage.clone(),
                        end_turn: result.end_turn,
                    })))
                }
                Progress::Failed {
                    error,
                    reported: reported @ false,
                } => {
                    *reported = true;
                    Poll::Ready(Some(Err(error.clone())))
                }
                _ => Poll::Ready(None),
            };
        }
    }
}

impl<'a> IntoFuture for Response<'a> {
    type Output = Result<CompletedResponse, ResponseError>;
    type IntoFuture = ResponseFuture<'a>;

    fn into_future(mut self) -> Self::IntoFuture {
        Box::pin(async move {
            while poll_fn(|cx| Pin::new(&mut self).poll_next(cx))
                .await
                .is_some()
            {}
            match self.progress {
                Progress::Succeeded { result, .. } => Ok(result),
                Progress::Failed { error, .. } => Err(error),
                Progress::Running { .. } => Err(ResponseError::protocol(
                    "response stream ended without a terminal service result",
                )),
            }
        })
    }
}

#[derive(Clone)]
pub struct ResponseError {
    inner: Arc<ResponseErrorInner>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[non_exhaustive]
pub enum ResponseErrorKind {
    ContextWindowExceeded,
    Service,
    Protocol,
}

enum ResponseErrorInner {
    Source {
        kind: ResponseErrorKind,
        error: Arc<dyn Error + Send + Sync>,
    },
    Protocol(Arc<str>),
}

impl ResponseError {
    fn from_arc(error: Arc<dyn Error + Send + Sync>) -> Self {
        let kind = if error_chain_responses_error(error.as_ref())
            .is_some_and(ResponsesError::is_context_window_exceeded)
        {
            ResponseErrorKind::ContextWindowExceeded
        } else {
            ResponseErrorKind::Service
        };
        Self {
            inner: Arc::new(ResponseErrorInner::Source { kind, error }),
        }
    }

    #[must_use]
    pub fn service(error: impl Error + Send + Sync + 'static) -> Self {
        Self::from_arc(Arc::new(error))
    }

    fn protocol(detail: impl Into<Arc<str>>) -> Self {
        Self {
            inner: Arc::new(ResponseErrorInner::Protocol(detail.into())),
        }
    }

    #[must_use]
    pub fn kind(&self) -> ResponseErrorKind {
        match self.inner.as_ref() {
            ResponseErrorInner::Source { kind, .. } => *kind,
            ResponseErrorInner::Protocol(_) => ResponseErrorKind::Protocol,
        }
    }

    #[must_use]
    pub fn responses_error(&self) -> Option<&ResponsesError> {
        self.source().and_then(error_chain_responses_error)
    }

    #[must_use]
    pub fn is_context_window_exceeded(&self) -> bool {
        matches!(self.kind(), ResponseErrorKind::ContextWindowExceeded)
    }
}

impl From<ResponsesServiceError> for ResponseError {
    fn from(error: ResponsesServiceError) -> Self {
        Self::service(error)
    }
}

impl From<ResponsesError> for ResponseError {
    fn from(error: ResponsesError) -> Self {
        Self::service(error)
    }
}

impl From<BoxError> for ResponseError {
    fn from(error: BoxError) -> Self {
        Self::from_arc(Arc::from(error))
    }
}

impl From<Infallible> for ResponseError {
    fn from(error: Infallible) -> Self {
        match error {}
    }
}

impl From<ResponseError> for nanocode_agent_types::NanocodeError {
    fn from(error: ResponseError) -> Self {
        Self::Response(nanocode_agent_types::BackendError(Box::new(error)))
    }
}

impl nanocode_agent_types::BackendFailure for ResponseError {
    fn run_failure(&self) -> RunFailure {
        let Some(src) = self.responses_error() else {
            return RunFailure::new(RunFailureKind::Provider);
        };
        let advice = src.retry_advice();
        let (kind, reset) = src.failure();
        RunFailure::provider(
            kind,
            advice.is_some(),
            advice
                .and_then(|a| a.server_delay)
                .map(|d| d.remaining_delay()),
        )
        .limit_resets_after(reset)
    }

    fn requires_image_repair(&self) -> bool {
        matches!(
            self.responses_error(),
            Some(ResponsesError::InvalidImageRequest { .. })
        )
    }

    fn retryable(&self) -> bool {
        self.responses_error()
            .is_some_and(|s| s.retry_advice().is_some())
    }

    fn rejected(&self) -> bool {
        self.responses_error().is_some_and(ResponsesError::rejected)
            && !crate::sim::mutated(crate::sim::Mutation::RejectedRetried)
    }

    fn as_any(&self) -> &dyn std::any::Any {
        self
    }
}

impl fmt::Display for ResponseError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.inner.as_ref() {
            ResponseErrorInner::Source {
                kind: ResponseErrorKind::ContextWindowExceeded,
                ..
            } => f.write_str("Responses input exceeded the model context window"),
            ResponseErrorInner::Source { error, .. } => error.fmt(f),
            ResponseErrorInner::Protocol(detail) => write!(f, "invalid Responses state: {detail}"),
        }
    }
}

impl fmt::Debug for ResponseError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ResponseError")
            .field("message", &self.to_string())
            .finish_non_exhaustive()
    }
}

impl Error for ResponseError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self.inner.as_ref() {
            ResponseErrorInner::Source { error, .. } => Some(error.as_ref()),
            ResponseErrorInner::Protocol(_) => None,
        }
    }
}

fn error_chain_responses_error<'a>(
    mut error: &'a (dyn Error + 'static),
) -> Option<&'a ResponsesError> {
    loop {
        if let Some(svc) = error.downcast_ref::<ResponsesServiceError>()
            && let Some(err) = svc.responses_error()
        {
            return Some(err);
        }
        if let Some(err) = error.downcast_ref::<ResponsesError>() {
            return Some(err);
        }
        error = error.source()?;
    }
}

struct SpanCancel {
    span: nanocode_trace::Span,
    started: Instant,
    completed: bool,
}

impl Drop for SpanCancel {
    fn drop(&mut self) {
        if self.completed {
            return;
        }
        self.span.record("error.class", "cancelled");
        self.span.record("status", "cancelled");
        self.span.record("otel.status_code", "ERROR");
        self.span.record(
            "duration_ns",
            u64::try_from(self.started.elapsed().as_nanos()).unwrap_or(u64::MAX),
        );
        nanocode_trace::warn!(
            target: "nanocode_codex",
            parent: &self.span,
            "Responses call cancelled before a provider terminal event"
        );
    }
}

fn call_span<S>(
    session: &Session<S>,
    logical_turn: u64,
    method: &'static str,
    input_items: usize,
) -> nanocode_trace::Span {
    info_span!(
        target: "nanocode_codex",
        "responses.call",
        otel.kind = "client",
        otel.status_code = nanocode_trace::field::Empty,
        session.id = %session.id,
        response.method = method,
        turn.index = logical_turn,
        model.call_index = session.next_call_index,
        model.input.item_count = input_items,
        model.output.item_count = nanocode_trace::field::Empty,
        response.end_turn = nanocode_trace::field::Empty,
        usage.input_tokens = nanocode_trace::field::Empty,
        usage.cached_input_tokens = nanocode_trace::field::Empty,
        usage.cache_write_input_tokens = nanocode_trace::field::Empty,
        usage.output_tokens = nanocode_trace::field::Empty,
        usage.reasoning_output_tokens = nanocode_trace::field::Empty,
        usage.total_tokens = nanocode_trace::field::Empty,
        cost.usd = nanocode_trace::field::Empty,
        cost.status = nanocode_trace::field::Empty,
        cost.service_tier = nanocode_trace::field::Empty,
        error.class = nanocode_trace::field::Empty,
        status = nanocode_trace::field::Empty,
        duration_ns = nanocode_trace::field::Empty,
    )
}

fn finish_span(
    span: &nanocode_trace::Span,
    started: Instant,
    meta: Option<(
        Option<usize>,
        Option<bool>,
        Option<&Usage>,
        CostStatus,
        Option<&EstimatedUsdCost>,
    )>,
    error: Option<&ResponseError>,
) {
    if let Some((output_count, end_turn, usage, cost_status, cost)) = meta {
        if let Some(n) = output_count {
            span.record("model.output.item_count", n);
        }
        if let Some(end) = end_turn {
            span.record("response.end_turn", end);
        }
        if let Some(u) = usage {
            span.record("usage.input_tokens", u.input_tokens);
            span.record(
                "usage.cached_input_tokens",
                u.input_tokens_details
                    .as_ref()
                    .map_or(0, |d| d.cached_tokens),
            );
            span.record(
                "usage.cache_write_input_tokens",
                u.input_tokens_details
                    .as_ref()
                    .map_or(0, |d| d.cache_write_tokens),
            );
            span.record("usage.output_tokens", u.output_tokens);
            span.record(
                "usage.reasoning_output_tokens",
                u.output_tokens_details
                    .as_ref()
                    .map_or(0, |d| d.reasoning_tokens),
            );
            span.record("usage.total_tokens", u.total_tokens);
        }
        span.record("cost.status", cost_status.as_str());
        if let Some(c) = cost {
            span.record("cost.usd", nanocode_trace::field::display(c.amount()));
            span.record("cost.service_tier", c.service_tier().as_str());
        }
    }
    span.record(
        "duration_ns",
        u64::try_from(started.elapsed().as_nanos()).unwrap_or(u64::MAX),
    );
    if let Some(error) = error {
        let error_class = match error.kind() {
            ResponseErrorKind::ContextWindowExceeded => "context_window_exceeded",
            ResponseErrorKind::Service => "service",
            ResponseErrorKind::Protocol => "protocol",
        };
        span.record("error.class", error_class);
        span.record("status", "failed");
        span.record("otel.status_code", "ERROR");
        nanocode_trace::error!(
            target: "nanocode_codex",
            parent: span,
            error = %error,
            error.class = error_class,
            "Responses call failed"
        );
    } else {
        span.record("status", "completed");
        span.record("otel.status_code", "OK");
    }
}

pub(super) async fn run_create<S>(
    turn: &mut ResponseTurn<'_, S>,
    mut input: ResponseInput,
    sink: EventSink,
    response_events: mpsc::Sender<ResponseEvent>,
) -> Result<CompletedResponse, ResponseError>
where
    S: Service<ResponsesAttempt, Response = ResponsesServiceResponse>,
    S::Error: Into<ResponseError>,
{
    let span = call_span(
        turn.session,
        turn.logical_turn,
        "response.create",
        input.items.len(),
    );
    let started = Instant::now();
    let mut cancel = SpanCancel {
        span: span.clone(),
        started,
        completed: false,
    };
    let res = async {
        if input.items.is_empty() {
            return Err(ResponseError::protocol(
                "response.create input must contain at least one item",
            ));
        }
        let session = &mut *turn.session;
        let call_index = session.next_call_index;
        session.next_call_index = session.next_call_index.saturating_add(1);
        assign_missing_response_item_ids(&mut input.items);
        let observed: Vec<_> = input
            .items
            .iter()
            .filter(|i| is_canonical_context_item(i))
            .cloned()
            .collect();
        let mut candidate = session.state.clone();
        if session.canonical_context_reinjection_pending && observed.is_empty() {
            candidate.append(session.canonical_context.iter().cloned());
        }
        candidate.append_client(input.items);
        let req_history = candidate.generation_request();
        let req = ResponsesAttemptFactory::new(
            session.profile.clone(),
            sink,
            Arc::clone(&session.transport_stats),
        )
        .with_response_events(response_events)
        .for_logical_turn(turn.logical_turn)
        .generation(
            call_index,
            &req_history,
            session.model,
            session.thinking,
            session.service_tier,
        );
        let success = execute(session, req).await?;
        let server_reasoning = success.server_reasoning_included();
        let ResponsesOutput::Generation(resp) = success.into_output() else {
            return Err(ResponseError::protocol(
                "response.create returned a non-generation output",
            ));
        };
        candidate
            .complete_generation(
                req_history,
                Some(resp.id),
                resp.output_items.iter().cloned(),
                resp.usage.as_ref(),
                server_reasoning,
            )
            .and_then(|()| candidate.commit())
            .map_err(|e| ResponseError::protocol(e.to_string()))?;
        session.state = candidate;
        if !observed.is_empty() {
            session.canonical_context = observed;
        }
        session.canonical_context_reinjection_pending = false;
        let output: Arc<[ResponseItem]> = resp.output_items.into();
        let output_text = resp
            .final_message
            .unwrap_or_else(|| output_text(&output))
            .into();
        let (estimated_cost, cost_status) = estimate_cost(
            resp.usage.as_ref(),
            session.model,
            session.service_tier.served(resp.service_tier),
        );
        turn.completed_generation = true;
        Ok(CompletedResponse {
            output,
            output_text,
            reported_model: resp.reported_model,
            usage: resp.usage,
            estimated_cost,
            cost_status,
            end_turn: resp.end_turn,
        })
    }
    .instrument(span.clone())
    .await;
    cancel.completed = true;
    match &res {
        Ok(r) => finish_span(
            &span,
            started,
            Some((
                Some(r.output.len()),
                r.end_turn,
                r.usage.as_ref(),
                r.cost_status,
                r.estimated_cost.as_ref(),
            )),
            None,
        ),
        Err(e) => finish_span(&span, started, None, Some(e)),
    }
    res
}

pub(super) async fn run_compact<S>(
    turn: &mut ResponseTurn<'_, S>,
) -> Result<CompletedCompaction, ResponseError>
where
    S: Service<ResponsesAttempt, Response = ResponsesServiceResponse>,
    S::Error: Into<ResponseError>,
{
    let span = call_span(
        turn.session,
        turn.logical_turn,
        "response.compact",
        turn.session.history_len(),
    );
    let started = Instant::now();
    let mut cancel = SpanCancel {
        span: span.clone(),
        started,
        completed: false,
    };
    let res = async {
        let session = &mut *turn.session;
        let call_index = session.next_call_index;
        session.next_call_index = session.next_call_index.saturating_add(1);
        let (sink, events) = EventSink::channel(session.profile.session_id().to_owned());
        drop(events);
        let mut req_history = session.state.compaction_request();
        req_history.fit_context_window(session.profile.prefix(), session.context_window_tokens);
        let req = ResponsesAttemptFactory::new(
            session.profile.clone(),
            sink,
            Arc::clone(&session.transport_stats),
        )
        .for_logical_turn(turn.logical_turn)
        .compaction(
            call_index,
            &req_history,
            compaction::trigger_for(session.model.as_str()),
            session.model,
            session.thinking,
            session.service_tier,
        );
        let success = execute(session, req).await?;
        let server_reasoning = success.server_reasoning_included();
        let ResponsesOutput::Compaction(resp) = success.into_output() else {
            return Err(ResponseError::protocol(
                "response.compact returned a non-compaction output",
            ));
        };
        let mut candidate = session.state.clone();
        candidate.observe_server_reasoning(server_reasoning);
        let mid_turn = turn.completed_generation;
        let ctx = if mid_turn {
            session.canonical_context.clone()
        } else {
            Vec::new()
        };
        candidate.install_compaction(resp.item, ctx, session.profile.prefix());
        session.state = candidate;
        session.canonical_context_reinjection_pending = !mid_turn;
        let (estimated_cost, cost_status) = estimate_cost(
            resp.usage.as_ref(),
            session.model,
            session.service_tier.served(resp.service_tier),
        );
        Ok(CompletedCompaction {
            usage: resp.usage,
            estimated_cost,
            cost_status,
        })
    }
    .instrument(span.clone())
    .await;
    cancel.completed = true;
    match &res {
        Ok(r) => finish_span(
            &span,
            started,
            Some((
                None,
                None,
                r.usage.as_ref(),
                r.cost_status,
                r.estimated_cost.as_ref(),
            )),
            None,
        ),
        Err(e) => finish_span(&span, started, None, Some(e)),
    }
    res
}

async fn execute<S>(
    session: &mut Session<S>,
    request: ResponsesAttempt,
) -> Result<ResponsesServiceResponse, ResponseError>
where
    S: Service<ResponsesAttempt, Response = ResponsesServiceResponse>,
    S::Error: Into<ResponseError>,
{
    let error: ResponseError = match session.client.execute(request).await {
        Ok(ok) => return Ok(ok),
        Err(err) => err.into(),
    };
    if let Some(src) = error.responses_error() {
        session
            .state
            .repair_rejected_request(RejectedRequestRepair::for_error(src));
    }
    Err(error)
}

pub(super) fn estimate_cost(
    usage: Option<&Usage>,
    model: Model,
    service_tier: ServiceTier,
) -> (Option<EstimatedUsdCost>, CostStatus) {
    let Some(usage) = usage else {
        return (None, CostStatus::UsageNotReported);
    };
    let Some(cost) = crate::client::pricing::try_estimate_for_model(usage, model, service_tier)
    else {
        return (None, CostStatus::Unpriced);
    };
    let status = if usage.provider_cost().is_some() {
        CostStatus::ReportedByProvider
    } else {
        CostStatus::EstimatedFromUsage
    };
    (Some(cost), status)
}

pub(super) fn output_text(items: &[ResponseItem]) -> String {
    items
        .iter()
        .filter_map(|item| match item {
            ResponseItem::Message { content, .. } => Some(content.iter().filter_map(|p| match p {
                ContentItem::OutputText { text, .. } | ContentItem::Refusal { refusal: text } => {
                    Some(text.as_ref())
                }
                _ => None,
            })),
            _ => None,
        })
        .flatten()
        .collect()
}
