use std::{
    borrow::Cow,
    num::NonZeroU32,
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering},
    },
    time::Duration,
};

use nanocode_http::layer::retry;
use nanocode_platform::Instant;
use nanocode_sync::mpsc;
use serde::Serialize;

use crate::client::{
    AgentEventKind, EventError, EventSink, Model, ModelConfig, ReasoningMode, ResponseEvent,
    ResponseItem, ResponsesTransport, Thinking,
    pricing::ServiceTier,
    responses::{Continuation, RequestProfile, ResponseHistory, ResponsesInput, WarmupResponse},
    session::state::RequestHistory,
    stream::{CompactionOutput, GenerationOutput},
    transport::freeform::FreeformCalls,
};
use crate::sim::{Mutation, mutated};

const RESPONSE_MAX_ATTEMPTS: NonZeroU32 = NonZeroU32::new(5).unwrap();
const COMPACTION_MAX_ATTEMPTS: u32 = 3;

#[derive(Debug, Default)]
struct SessionTransport(AtomicBool);

impl SessionTransport {
    fn effective(&self, preferred: ResponsesTransport) -> ResponsesTransport {
        if matches!(preferred, ResponsesTransport::WebSocket) && self.0.load(Ordering::Acquire) {
            ResponsesTransport::Https
        } else {
            preferred
        }
    }

    fn activate_https_fallback(&self) -> bool {
        self.0
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_ok()
    }
}

#[derive(Clone, Copy, Debug, Serialize)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum ResponsesAttemptKind {
    Warmup,
    Generation,
    Compaction,
    Connect,
}

impl ResponsesAttemptKind {
    pub(crate) const fn phase(self) -> &'static str {
        match self {
            Self::Warmup => "warmup",
            Self::Generation => "generation",
            Self::Compaction => "compaction",
            Self::Connect => "connect",
        }
    }
}

#[derive(Clone)]
pub(crate) struct ResponsesObserver {
    pub(crate) events: EventSink,
    pub(crate) raw_api_events: bool,
    pub(crate) tool_input_deltas: bool,
    pub(crate) stats: Arc<TransportStats>,
    response_events: Option<mpsc::Sender<ResponseEvent>>,
}

impl ResponsesObserver {
    pub(crate) fn emit<P: Serialize>(
        &self,
        kind: AgentEventKind,
        payload: P,
    ) -> Result<(), EventError> {
        self.events.emit(kind, payload)
    }

    pub(crate) const fn wants_responses(&self) -> bool {
        self.response_events.is_some()
    }

    pub(crate) async fn emit_response(&self, event: ResponseEvent) {
        if let Some(events) = &self.response_events {
            drop(events.send(event).await);
        }
    }
}

#[derive(Default)]
pub struct TransportStats {
    pub(crate) connection_attempts: AtomicU32,
    pub(crate) websocket_reconnects: AtomicU32,
    pub(crate) response_attempts: AtomicU32,
    pub(crate) response_retries: AtomicU32,
    pub(crate) connection_duration_ns: AtomicU64,
    pub(crate) retry_backoff_duration_ns: AtomicU64,
}

#[derive(Clone, Copy, Default)]
pub struct TransportStatsSnapshot {
    connection_attempts: u32,
    websocket_reconnects: u32,
    response_attempts: u32,
    response_retries: u32,
    connection_duration_ns: u64,
    retry_backoff_duration_ns: u64,
}

#[derive(Clone, Copy, Default)]
pub struct TransportStatsDelta {
    pub connection_attempts: u32,
    pub websocket_reconnects: u32,
    pub response_attempts: u32,
    pub response_retries: u32,
    pub connection_duration_ns: u64,
    pub retry_backoff_duration_ns: u64,
}

impl TransportStats {
    #[must_use]
    pub fn snapshot(&self) -> TransportStatsSnapshot {
        let u = |v: &AtomicU32| v.load(Ordering::Relaxed);
        let d = |v: &AtomicU64| v.load(Ordering::Relaxed);
        TransportStatsSnapshot {
            connection_attempts: u(&self.connection_attempts),
            websocket_reconnects: u(&self.websocket_reconnects),
            response_attempts: u(&self.response_attempts),
            response_retries: u(&self.response_retries),
            connection_duration_ns: d(&self.connection_duration_ns),
            retry_backoff_duration_ns: d(&self.retry_backoff_duration_ns),
        }
    }

    #[must_use]
    pub fn since(&self, b: TransportStatsSnapshot) -> TransportStatsDelta {
        let a = self.snapshot();
        TransportStatsDelta {
            connection_attempts: a.connection_attempts.saturating_sub(b.connection_attempts),
            websocket_reconnects: a
                .websocket_reconnects
                .saturating_sub(b.websocket_reconnects),
            response_attempts: a.response_attempts.saturating_sub(b.response_attempts),
            response_retries: a.response_retries.saturating_sub(b.response_retries),
            connection_duration_ns: a
                .connection_duration_ns
                .saturating_sub(b.connection_duration_ns),
            retry_backoff_duration_ns: a
                .retry_backoff_duration_ns
                .saturating_sub(b.retry_backoff_duration_ns),
        }
    }
}

#[derive(Clone)]
pub struct ResponsesAttempt {
    pub(crate) kind: ResponsesAttemptKind,
    pub(crate) call_index: Option<u32>,
    full_history: ResponseHistory,
    incremental_start: usize,
    tail: Option<ResponseItem>,
    replay: Replay,
    model: Model,
    thinking: Thinking,
    service_tier: ServiceTier,
    pub(crate) profile: Arc<RequestProfile>,
    pub(crate) observer: ResponsesObserver,
    pub(crate) attempt: u32,
    pub(crate) max_attempts: u32,
    pub(crate) reconnects: u32,
    pub(crate) stalled: bool,
    pub(crate) logical_turn: u64,
    session_transport: Arc<SessionTransport>,
    pub(crate) host_recovery: bool,
    pub(crate) model_call_started_at: Option<Instant>,
    first_attempt_at: Instant,
    input_trace: Option<InputTrace>,
    pub(crate) origin: nanocode_http::layer::origin::Origin,
}

#[derive(Clone)]
enum Replay {
    Incremental(Option<String>),
    Full,
}

#[derive(Clone)]
struct InputTrace {
    span: nanocode_trace::Span,
    full_replay: bool,
    traced: Arc<AtomicBool>,
}

impl ResponsesAttempt {
    #[must_use]
    pub const fn with_host_recovery(mut self, enabled: bool) -> Self {
        self.host_recovery = enabled;
        self
    }

    #[must_use]
    pub const fn with_model_call_started_at(mut self, started_at: Instant) -> Self {
        self.model_call_started_at = Some(started_at);
        self
    }

    #[doc(hidden)]
    #[must_use]
    pub fn with_input_trace(mut self, span: Option<nanocode_trace::Span>) -> Self {
        self.input_trace = span.map(|span| InputTrace {
            span,
            full_replay: self.is_full_replay(),
            traced: Arc::default(),
        });
        self
    }

    fn with_history(
        mut self,
        call_index: u32,
        history: &RequestHistory,
        tail: Option<ResponseItem>,
        max_attempts: u32,
    ) -> Self {
        self.call_index = Some(call_index);
        self.full_history = history.full.clone();
        self.incremental_start = history.incremental_start;
        self.tail = tail;
        self.max_attempts = max_attempts;
        self.replay = match history.previous_response_id.as_deref() {
            Some(prev) => Replay::Incremental(Some(prev.to_owned())),
            None => Replay::Full,
        };
        self
    }

    pub(crate) fn trace_encoded_input(&self, request: &str) {
        self.trace_input(encoded_input(request));
    }

    pub(crate) fn traces_input(&self) -> bool {
        self.input_trace
            .as_ref()
            .is_some_and(|t| !t.traced.load(Ordering::Relaxed))
    }

    pub(crate) fn trace_input(&self, encoded: Option<&str>) {
        let Some(trace) = &self.input_trace else {
            return;
        };
        if trace.traced.swap(true, Ordering::Relaxed) {
            return;
        }
        let input = if trace.full_replay == self.is_full_replay() {
            encoded.map(Cow::Borrowed)
        } else {
            let sent = self.profile.prefix().len() + self.incremental_start;
            serde_json::to_string(&self.canonical_input().after(sent))
                .ok()
                .map(Cow::Owned)
        };
        if let Some(input) = input {
            trace.span.record("model.input.bytes", input.len());
            trace.span.in_scope(|| {
                nanocode_trace::info!(
                    target: "nanocode",
                    content_kind = "model.input",
                    content = &*input,
                    "trace content"
                );
            });
        }
    }

    pub(crate) fn canonical_input(&self) -> ResponsesInput<'_> {
        if matches!(
            self.kind,
            ResponsesAttemptKind::Warmup | ResponsesAttemptKind::Connect
        ) {
            return ResponsesInput::new(self.profile.prefix(), &[], None);
        }
        ResponsesInput::history(
            self.profile.prefix(),
            &self.full_history,
            self.tail.as_ref(),
        )
    }

    pub(crate) fn continuation(&self) -> Option<Continuation<'_>> {
        self.previous_response_id()
            .map(|previous_response_id| Continuation {
                previous_response_id,
                sent: self.profile.prefix().len() + self.incremental_start,
            })
    }

    pub(crate) fn input(&self) -> ResponsesInput<'_> {
        let canonical = self.canonical_input();
        self.continuation()
            .map_or(canonical, |c| canonical.after(c.sent))
    }

    pub(crate) fn freeform_calls(&self, config: &ModelConfig) -> Option<FreeformCalls> {
        config
            .sends_custom_tools_as_functions(self.model)
            .then(|| FreeformCalls::new(self.canonical_input().iter()))
    }

    #[must_use]
    pub const fn kind(&self) -> ResponsesAttemptKind {
        self.kind
    }

    #[must_use]
    pub const fn is_local_compaction(&self) -> bool {
        matches!(self.kind, ResponsesAttemptKind::Compaction)
            && !matches!(self.tail, Some(ResponseItem::CompactionTrigger {}))
    }

    #[must_use]
    pub const fn model_call_index(&self) -> Option<u32> {
        self.call_index
    }

    #[must_use]
    pub const fn thinking(&self) -> Thinking {
        self.thinking
    }

    #[must_use]
    pub const fn model(&self) -> Model {
        self.model
    }

    #[must_use]
    pub const fn service_tier(&self) -> ServiceTier {
        self.service_tier.effective_for_model(self.model)
    }

    #[must_use]
    pub const fn fast_mode(&self) -> bool {
        !matches!(self.service_tier, ServiceTier::Standard)
    }

    #[must_use]
    pub const fn attempt(&self) -> u32 {
        self.attempt
    }

    pub fn input_items(&self) -> impl Iterator<Item = &ResponseItem> {
        self.input().iter()
    }

    pub async fn emit(&self, event: ResponseEvent) {
        self.observer.emit_response(event).await;
    }

    #[must_use]
    pub fn input_item_count(&self) -> usize {
        self.input().len()
    }

    #[must_use]
    pub fn previous_response_id(&self) -> Option<&str> {
        match &self.replay {
            Replay::Incremental(previous) => previous.as_deref(),
            Replay::Full => None,
        }
    }

    #[must_use]
    pub const fn is_full_replay(&self) -> bool {
        matches!(self.replay, Replay::Full)
    }

    pub(crate) const fn replay_mode(&self) -> &'static str {
        if self.is_full_replay() {
            "full_history"
        } else {
            "incremental"
        }
    }

    pub(crate) fn may_retry(&self, patient: bool, delay: Duration) -> bool {
        self.attempt < self.max_attempts
            && (!patient || self.first_attempt_at.elapsed() + delay <= retry::PATIENCE)
    }

    pub(crate) fn patient_delay(&self, delay: Duration) -> Duration {
        if self.attempt == 1 && !mutated(Mutation::FirstRetryPatientFloor) {
            return delay;
        }
        retry::patient_delay(
            delay,
            self.first_attempt_at.elapsed(),
            self.max_attempts.saturating_sub(self.attempt),
        )
    }

    pub(crate) fn prepare_retry(&mut self, patient: bool, delay: Duration) -> bool {
        if !self.may_retry(patient, delay) {
            return false;
        }
        self.attempt += 1;
        self.replay = Replay::Full;
        true
    }

    pub(crate) fn prepare_reconnect(&mut self) {
        self.reconnects += 1;
        self.attempt = 1;
        self.replay = Replay::Full;
    }

    pub(crate) fn prepare_transport_fallback(&mut self, store_responses: bool) {
        self.attempt = 1;
        if !store_responses || mutated(Mutation::StoredWsRenewalDropsContinuation) {
            self.force_full_replay();
        }
    }

    pub(crate) fn effective_transport(&self, preferred: ResponsesTransport) -> ResponsesTransport {
        self.session_transport.effective(preferred)
    }

    pub(crate) fn activate_https_fallback(&self) -> bool {
        self.session_transport.activate_https_fallback()
    }

    pub(crate) fn limit_attempts(&mut self, max_attempts: NonZeroU32) {
        self.max_attempts = self.max_attempts.min(max_attempts.get());
    }

    pub(crate) fn force_full_replay(&mut self) {
        self.replay = Replay::Full;
    }

    pub fn prepare_transport_fallback_for_sim(&mut self, store_responses: bool) -> bool {
        self.prepare_transport_fallback(store_responses);
        self.is_full_replay()
    }
}

pub(crate) fn encoded_input(request: &str) -> Option<&str> {
    const INPUT_KEY: &str = "\"input\":";
    let start = request.find(INPUT_KEY)? + INPUT_KEY.len();
    let mut de = serde_json::Deserializer::from_str(&request[start..]);
    <&serde_json::value::RawValue as serde::Deserialize>::deserialize(&mut de)
        .ok()
        .map(serde_json::value::RawValue::get)
}

pub enum ResponsesOutput {
    Warmup(WarmupResponse),
    Generation(GenerationOutput),
    Compaction(CompactionOutput),
    Connected,
}

pub struct ResponsesServiceResponse {
    pub(crate) output: ResponsesOutput,
    pub(crate) attempt: u32,
    pub(crate) connection_generation: u32,
    pub(crate) server_reasoning_included: bool,
}

impl ResponsesServiceResponse {
    #[must_use]
    pub const fn new(output: ResponsesOutput) -> Self {
        Self {
            output,
            attempt: 1,
            connection_generation: 0,
            server_reasoning_included: false,
        }
    }

    #[must_use]
    pub const fn with_attempt(mut self, attempt: u32) -> Self {
        self.attempt = attempt;
        self
    }

    #[must_use]
    pub const fn with_connection_generation(mut self, connection_generation: u32) -> Self {
        self.connection_generation = connection_generation;
        self
    }

    #[must_use]
    pub const fn with_server_reasoning_included(mut self, included: bool) -> Self {
        self.server_reasoning_included = included;
        self
    }

    #[must_use]
    pub const fn attempt(&self) -> u32 {
        self.attempt
    }

    #[must_use]
    pub const fn connection_generation(&self) -> u32 {
        self.connection_generation
    }

    #[must_use]
    pub const fn server_reasoning_included(&self) -> bool {
        self.server_reasoning_included
    }

    #[must_use]
    pub fn into_output(self) -> ResponsesOutput {
        self.output
    }
}

#[derive(Clone, Default)]
pub struct TransportFallback(Arc<SessionTransport>);

#[must_use]
pub struct ResponsesAttemptFactory {
    profile: Arc<RequestProfile>,
    observer: ResponsesObserver,
    logical_turn: u64,
    session_transport: Arc<SessionTransport>,
}

impl ResponsesAttemptFactory {
    pub fn with_transport_fallback(mut self, fallback: &TransportFallback) -> Self {
        self.session_transport = Arc::clone(&fallback.0);
        self
    }

    pub fn new(profile: RequestProfile, events: EventSink, stats: Arc<TransportStats>) -> Self {
        Self {
            profile: Arc::new(profile),
            observer: ResponsesObserver {
                events,
                raw_api_events: true,
                tool_input_deltas: false,
                stats,
                response_events: None,
            },
            logical_turn: 0,
            session_transport: Arc::default(),
        }
    }

    pub fn set_events(&mut self, events: EventSink) {
        self.observer.events = events;
    }

    pub(crate) fn with_response_events(mut self, tx: mpsc::Sender<ResponseEvent>) -> Self {
        self.observer.response_events = Some(tx);
        self
    }

    fn with_profile(&self, profile: RequestProfile, logical_turn: u64) -> Self {
        Self {
            profile: Arc::new(profile),
            observer: self.observer.clone(),
            logical_turn,
            session_transport: Arc::clone(&self.session_transport),
        }
    }

    pub fn for_logical_turn(&self, logical_turn: u64) -> Self {
        self.with_profile(
            (*self.profile).clone().with_logical_turn(logical_turn),
            logical_turn,
        )
    }

    #[must_use]
    pub fn profile(&self) -> &RequestProfile {
        &self.profile
    }

    #[doc(hidden)]
    pub fn with_request_content(
        &self,
        prompt_cache_key: String,
        prefix: Arc<[ResponseItem]>,
        model_id_prefix: Option<String>,
        reasoning_mode: ReasoningMode,
        store_responses: bool,
    ) -> Self {
        let profile = (*self.profile).clone().with_request_content(
            prompt_cache_key,
            prefix,
            model_id_prefix,
            reasoning_mode,
            store_responses,
        );
        self.with_profile(profile, self.logical_turn)
    }

    fn build(
        &self,
        kind: ResponsesAttemptKind,
        model: Model,
        thinking: Thinking,
        service_tier: impl Into<ServiceTier>,
    ) -> ResponsesAttempt {
        ResponsesAttempt {
            kind,
            call_index: None,
            full_history: ResponseHistory::default(),
            incremental_start: 0,
            tail: None,
            replay: Replay::Incremental(None),
            model,
            thinking,
            service_tier: service_tier.into(),
            profile: Arc::clone(&self.profile),
            observer: self.observer.clone(),
            attempt: 1,
            max_attempts: 1,
            reconnects: 0,
            stalled: false,
            logical_turn: self.logical_turn,
            session_transport: Arc::clone(&self.session_transport),
            host_recovery: false,
            model_call_started_at: None,
            first_attempt_at: Instant::now(),
            input_trace: None,
            origin: nanocode_http::layer::origin::captured(),
        }
    }

    #[must_use]
    pub fn warmup(
        &self,
        model: Model,
        thinking: Thinking,
        service_tier: impl Into<ServiceTier>,
    ) -> ResponsesAttempt {
        self.build(ResponsesAttemptKind::Warmup, model, thinking, service_tier)
    }

    #[must_use]
    pub fn connect(
        &self,
        model: Model,
        thinking: Thinking,
        service_tier: impl Into<ServiceTier>,
    ) -> ResponsesAttempt {
        self.build(ResponsesAttemptKind::Connect, model, thinking, service_tier)
    }

    #[must_use]
    pub fn generation(
        &self,
        call_index: u32,
        history: &RequestHistory,
        model: Model,
        thinking: Thinking,
        service_tier: impl Into<ServiceTier>,
    ) -> ResponsesAttempt {
        self.build(
            ResponsesAttemptKind::Generation,
            model,
            thinking,
            service_tier,
        )
        .with_history(call_index, history, None, RESPONSE_MAX_ATTEMPTS.get())
    }

    #[must_use]
    pub fn compaction(
        &self,
        call_index: u32,
        history: &RequestHistory,
        trigger: ResponseItem,
        model: Model,
        thinking: Thinking,
        service_tier: impl Into<ServiceTier>,
    ) -> ResponsesAttempt {
        self.build(
            ResponsesAttemptKind::Compaction,
            model,
            thinking,
            service_tier,
        )
        .with_history(call_index, history, Some(trigger), COMPACTION_MAX_ATTEMPTS)
    }
}
