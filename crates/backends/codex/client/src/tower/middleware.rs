use std::{
    future::Future,
    hash::{DefaultHasher, Hash, Hasher},
    num::NonZeroU32,
    pin::Pin,
    sync::{Arc, atomic::Ordering},
    time::Duration,
};

use nanocode_platform::Instant;

use crate::client::{
    AgentEventKind, ModelConfig, ResponsesError, ResponsesTransport, RetryAfter,
    attempt::{ResponsesAttempt, ResponsesAttemptKind as Kind, ResponsesServiceResponse},
    call::{Policy, Retry},
    service::ResponsesService,
    service_error::{FailurePhase, ResponsesServiceError as SvcErr},
    telemetry::{AttemptRetrying, duration_ns, elapsed_ns},
};
use crate::sim::{Mutation, mutated};

#[cfg(target_family = "wasm")]
type RetryFuture = Pin<Box<dyn Future<Output = ()>>>;
#[cfg(not(target_family = "wasm"))]
type RetryFuture = Pin<Box<dyn Future<Output = ()> + Send>>;

#[cfg(target_family = "wasm")]
#[derive(Clone, Default)]
struct RetryDelay(Option<Arc<dyn crate::client::transport::host::HostTransport>>);

#[cfg(target_family = "wasm")]
impl RetryDelay {
    const fn unconfigured() -> Self {
        Self(None)
    }

    fn from_config(config: &ModelConfig) -> Self {
        Self(config.host_transport.clone())
    }

    fn wait(&self, session_id: String, duration: Duration) -> RetryFuture {
        let host = self.0.clone();
        Box::pin(async move {
            if let Some(host) = host {
                host.sleep(&session_id, duration).await;
            }
        })
    }
}

#[cfg(target_family = "wasm")]
impl std::fmt::Debug for RetryDelay {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RetryDelay")
            .field("host_configured", &self.0.is_some())
            .finish()
    }
}

#[cfg(not(target_family = "wasm"))]
#[derive(Clone, Copy, Debug, Default)]
struct RetryDelay;

#[cfg(not(target_family = "wasm"))]
impl RetryDelay {
    const fn unconfigured() -> Self {
        Self
    }

    const fn from_config(_: &ModelConfig) -> Self {
        Self
    }

    fn wait(&self, _: String, duration: Duration) -> RetryFuture {
        Box::pin(nanocode_platform::sleep(duration))
    }
}

pub const STREAM_MAX_RETRIES: u32 = 5;

pub type DefaultResponsesService = Retry<ResponsesRetryPolicy, ResponsesService>;

#[derive(Clone, Debug)]
pub struct ResponsesRetryPolicy {
    max_attempts: NonZeroU32,
    delay: RetryDelay,
    standard_transport: Option<ResponsesTransport>,
    store_responses: bool,
}

impl ResponsesRetryPolicy {
    pub const DEFAULT_MAX_ATTEMPTS: NonZeroU32 = NonZeroU32::new(5).unwrap();

    #[must_use]
    pub const fn new(max_attempts: NonZeroU32) -> Self {
        Self {
            max_attempts,
            delay: RetryDelay::unconfigured(),
            standard_transport: None,
            store_responses: false,
        }
    }

    #[allow(clippy::missing_const_for_fn)]
    pub(crate) fn for_config(max_attempts: NonZeroU32, config: &ModelConfig) -> Self {
        Self {
            max_attempts,
            delay: RetryDelay::from_config(config),
            standard_transport: None,
            store_responses: config.store_responses,
        }
    }

    pub(crate) const fn with_standard_transport_fallback(
        mut self,
        transport: ResponsesTransport,
    ) -> Self {
        self.standard_transport = Some(transport);
        self
    }

    #[allow(clippy::too_many_arguments)]
    fn emit_retry(
        request: &ResponsesAttempt,
        result: &mut Result<ResponsesServiceResponse, SvcErr>,
        next_attempt: u32,
        error_class: &'static str,
        delay: Duration,
        server_requested_delay: bool,
        opens_new_socket: bool,
        replay_mode: &'static str,
    ) -> bool {
        let Err(failure) = result.as_ref() else {
            return false;
        };
        let (phase, g, message) = (
            failure.phase,
            failure.connection_generation,
            failure.source.to_string(),
        );
        let payload = AttemptRetrying {
            phase: request.kind,
            model_call_index: request.call_index,
            attempt: request.attempt,
            next_attempt,
            max_attempts: request.max_attempts,
            failure_phase: phase,
            error_class,
            delay_ns: duration_ns(delay),
            server_requested_delay,
            opens_new_socket,
            replay_mode,
            connection_generation: g,
            error: &message,
        };
        if let Err(err) = request
            .observer
            .emit(AgentEventKind::ModelAttemptRetrying, payload)
        {
            *result = Err(SvcErr::event(err, FailurePhase::Output, g));
            return false;
        }
        true
    }

    fn wait_future(
        &self,
        request: &ResponsesAttempt,
        deadline: Option<RetryAfter>,
        local_delay: Duration,
    ) -> RetryFuture {
        request
            .observer
            .stats
            .response_retries
            .fetch_add(1, Ordering::Relaxed);
        let runtime = self.delay.clone();
        let thread_id = request.profile.thread_id().to_owned();
        let stats = Arc::clone(&request.observer.stats);
        Box::pin(async move {
            let started = Instant::now();
            runtime
                .wait(
                    thread_id,
                    deadline.map_or(local_delay, RetryAfter::remaining_delay),
                )
                .await;
            stats
                .retry_backoff_duration_ns
                .fetch_add(elapsed_ns(started), Ordering::Relaxed);
        })
    }

    fn retry_attempt(
        &mut self,
        request: &mut ResponsesAttempt,
        result: &mut Result<ResponsesServiceResponse, SvcErr>,
    ) -> Option<RetryFuture> {
        request.limit_attempts(self.max_attempts);
        let failure = result.as_ref().err()?;
        let checkpoint_missing = failure.is_checkpoint_missing()
            && request.previous_response_id().is_some()
            && !mutated(Mutation::CheckpointMissingNoFallback);
        let advice = failure.retry_advice;
        let err = failure.responses_error();
        if err.is_some_and(|e| {
            e.retry_refused()
                || e.is_terminal_provider_error()
                || e.is_empty_incomplete()
                || e.cut_output().is_some()
        }) {
            return None;
        }
        let deadline = err.and_then(ResponsesError::retry_after);
        let warmup_or_connect = matches!(request.kind, Kind::Warmup | Kind::Connect);
        let fallback_reason = match err {
            Some(ResponsesError::HandshakeRejected { status: 426, .. }) => Some("upgrade_required"),
            Some(ResponsesError::MessageTooLarge { .. }) => Some("message_too_large"),
            _ if !warmup_or_connect
                && advice.is_some()
                && request.attempt >= request.max_attempts =>
            {
                Some("retry_exhausted")
            }
            _ => None,
        };
        if let Some(reason) = fallback_reason
            && matches!(self.standard_transport, Some(ResponsesTransport::WebSocket))
            && request.activate_https_fallback()
        {
            nanocode_trace::warn!(
                target: "nanocode_codex",
                previous_transport = "responses_websocket_v2",
                next_transport = "responses_https_sse",
                reason,
                phase = request.kind.phase(),
                model.call_index = request.call_index,
                attempt = request.attempt,
                "falling back from WebSocket to HTTPS Responses transport"
            );
            if warmup_or_connect {
                return None;
            }
            let replay = if !self.store_responses
                || mutated(Mutation::StoredWsRenewalDropsContinuation)
                || request.previous_response_id().is_none()
            {
                "full_history"
            } else {
                "incremental"
            };
            let delay = deadline.map_or(Duration::ZERO, RetryAfter::remaining_delay);
            if !Self::emit_retry(
                request,
                result,
                1,
                "websocket_fallback",
                delay,
                deadline.is_some(),
                false,
                replay,
            ) {
                return None;
            }
            request.prepare_transport_fallback(self.store_responses);
            return Some(self.wait_future(request, deadline, Duration::ZERO));
        }
        if matches!(request.kind, Kind::Connect) || (!checkpoint_missing && advice.is_none()) {
            return None;
        }
        let patient = !checkpoint_missing && err.is_some_and(ResponsesError::is_patient);
        let server_delay = advice
            .and_then(|a| a.server_delay)
            .map(RetryAfter::remaining_delay);
        let backoff = || {
            retry_delay(
                request.attempt,
                request.call_index,
                request.profile.thread_id(),
            )
        };
        let delay = if checkpoint_missing {
            Duration::ZERO
        } else if patient {
            request.patient_delay(server_delay.map_or_else(backoff, |d| d.max(backoff())))
        } else {
            server_delay.unwrap_or_else(backoff)
        };
        if !request.may_retry(patient, delay) {
            return None;
        }
        let class = if checkpoint_missing {
            "checkpoint_missing"
        } else {
            advice.map_or("unknown", |a| a.class)
        };
        let server_req = advice.is_some_and(|a| a.server_delay.is_some());
        let new_socket = self.standard_transport.is_some_and(|t| {
            matches!(
                request.effective_transport(t),
                ResponsesTransport::WebSocket
            )
        });
        if !Self::emit_retry(
            request,
            result,
            request.attempt + 1,
            class,
            delay,
            server_req,
            new_socket,
            "full_history",
        ) {
            return None;
        }
        nanocode_trace::warn!(
            target: "nanocode_codex",
            phase = request.kind.phase(),
            model.call_index = request.call_index,
            attempt = request.attempt,
            next_attempt = request.attempt + 1,
            error.class = class,
            delay_ms = u64::try_from(delay.as_millis()).unwrap_or(u64::MAX),
            server_requested_delay = server_req,
            "retrying Responses attempt"
        );
        if !request.prepare_retry(patient, delay) {
            return None;
        }
        Some(
            self.wait_future(
                request,
                (!(checkpoint_missing || patient))
                    .then_some(deadline)
                    .flatten(),
                delay,
            ),
        )
    }
}

impl Default for ResponsesRetryPolicy {
    fn default() -> Self {
        Self::new(Self::DEFAULT_MAX_ATTEMPTS)
    }
}

impl Policy<ResponsesAttempt, ResponsesServiceResponse, SvcErr> for ResponsesRetryPolicy {
    type Future = RetryFuture;

    fn retry(
        &mut self,
        request: &mut ResponsesAttempt,
        result: &mut Result<ResponsesServiceResponse, SvcErr>,
    ) -> Option<Self::Future> {
        let stall = result
            .as_ref()
            .err()
            .and_then(SvcErr::responses_error)
            .is_some_and(ResponsesError::is_stall);
        if stall && std::mem::replace(&mut request.stalled, true) {
            if let Err(failure) = result {
                failure.stalled_again();
            }
            return None;
        }
        if let Some(future) = self.retry_attempt(request, result) {
            return Some(future);
        }
        let failure = result.as_ref().err()?;
        if !matches!(request.kind, Kind::Generation)
            || request.reconnects >= STREAM_MAX_RETRIES
            || !failure.responses_error().is_some_and(|e| {
                !e.is_terminal_provider_error()
                    && !e.is_empty_incomplete()
                    && e.cut_output().is_none()
                    && e.retry_advice().is_some()
            })
        {
            return None;
        }
        let delay = Duration::from_millis(200 * 2_u64.pow(request.reconnects));
        if !Self::emit_retry(
            request,
            result,
            1,
            "reconnect",
            delay,
            false,
            true,
            "full_history",
        ) {
            return None;
        }
        request.prepare_reconnect();
        nanocode_trace::warn!(
            target: "nanocode_codex",
            phase = request.kind.phase(),
            model.call_index = request.call_index,
            reconnect = request.reconnects,
            delay_ms = u64::try_from(delay.as_millis()).unwrap_or(u64::MAX),
            "reconnecting Responses stream"
        );
        Some(self.wait_future(request, None, delay))
    }

    fn clone_request(&mut self, request: &ResponsesAttempt) -> Option<ResponsesAttempt> {
        let mut request = request.clone();
        request.limit_attempts(self.max_attempts);
        Some(request)
    }
}

fn retry_delay(attempt: u32, call_index: Option<u32>, thread_id: &str) -> Duration {
    let raw_ms = 1_000 * 2_u64.pow(attempt.saturating_sub(1).min(4));
    let mut hasher = DefaultHasher::new();
    (thread_id, call_index, attempt).hash(&mut hasher);
    Duration::from_millis(raw_ms * (90 + hasher.finish() % 21) / 100)
}
