use std::{borrow::Cow, fmt, sync::Arc, time::Duration};

use nanocode_http::{
    layer::retry,
    types::{HeaderMap, header},
};
use nanocode_platform::{Instant, SystemTime, UNIX_EPOCH};
use nanocode_types::events::RunFailureKind;
use serde_json::Value;

const INVALID_IMAGE_ERROR: &str = "The image data you provided does not represent a valid image";
const MAX_SAFE_UNIX_MS: u64 = 9_007_199_254_740_991;
const RECOGNIZED_EVENTS: &[&str] = &[
    "response.created",
    "response.in_progress",
    "response.output_item.added",
    "response.output_item.done",
    "response.output_text.delta",
    "response.output_text.done",
    "response.refusal.delta",
    "response.refusal.done",
    "response.content_part.added",
    "response.function_call_arguments.delta",
    "response.custom_tool_call_input.delta",
    "response.reasoning_summary_text.delta",
    "response.reasoning_summary.delta",
    "response.reasoning_summary_text.done",
    "response.reasoning_text.delta",
    "response.reasoning_summary_part.added",
    "response.completed",
    "response.failed",
    "response.incomplete",
    "error",
];
const TRANSIENT_DETAILS: &[&str] = &[
    "network connection lost",
    "connection closed: this durable object instance is no longer active",
    "container port connection closed unexpectedly",
    "connection reset by peer",
    "broken pipe",
    "unexpected eof",
];

#[derive(Clone, Copy, Debug)]
pub(crate) struct RetryReceipt {
    wall: SystemTime,
    monotonic: Instant,
}

impl RetryReceipt {
    pub(crate) fn now() -> Self {
        Self {
            wall: nanocode_platform::system_time(),
            monotonic: nanocode_platform::now(),
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct RetryAfter {
    deadline: Instant,
    deadline_unix_ms: u64,
}

impl RetryAfter {
    #[must_use]
    pub fn from_delay(delay: Duration) -> Option<Self> {
        Self::from_delay_received(delay, RetryReceipt::now())
    }

    #[must_use]
    pub fn from_header(value: &str) -> Option<Self> {
        Self::from_header_received(value, RetryReceipt::now())
    }

    #[must_use]
    pub fn from_headers(headers: &HeaderMap) -> Option<Self> {
        retry::retry_after_ms(headers)
            .and_then(Self::from_delay)
            .or_else(|| Self::from_header(headers.get(header::RETRY_AFTER)?.to_str().ok()?))
    }

    #[must_use]
    pub fn from_unix_ms(deadline_unix_ms: u64) -> Option<Self> {
        if deadline_unix_ms > MAX_SAFE_UNIX_MS {
            return None;
        }
        let wall = nanocode_platform::system_time();
        let target = UNIX_EPOCH.checked_add(Duration::from_millis(deadline_unix_ms))?;
        Some(Self {
            deadline: nanocode_platform::now()
                .checked_add(target.duration_since(wall).unwrap_or_default())?,
            deadline_unix_ms,
        })
    }

    #[must_use]
    pub const fn deadline_unix_ms(self) -> u64 {
        self.deadline_unix_ms
    }

    #[must_use]
    pub fn remaining_delay(self) -> Duration {
        self.deadline
            .saturating_duration_since(nanocode_platform::now())
    }

    pub(crate) fn from_delay_received(delay: Duration, received: RetryReceipt) -> Option<Self> {
        let wall_ns = received.wall.duration_since(UNIX_EPOCH).ok()?.as_nanos();
        let deadline_ms = wall_ns
            .checked_add(delay.as_nanos())?
            .checked_add(999_999)?
            / 1_000_000;
        let deadline_unix_ms = u64::try_from(deadline_ms).ok()?;
        (deadline_unix_ms <= MAX_SAFE_UNIX_MS).then_some(Self {
            deadline: received.monotonic.checked_add(delay)?,
            deadline_unix_ms,
        })
    }

    pub(crate) fn from_header_received(value: &str, received: RetryReceipt) -> Option<Self> {
        let value = value.trim_matches([' ', '\t']);
        let digits = |s: &str| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit());
        let numeric = value.split_once('.').map_or_else(
            || digits(value),
            |(whole, frac)| (whole.is_empty() || digits(whole)) && digits(frac),
        );
        let delay = if numeric {
            Duration::try_from_secs_f64(value.parse().ok()?).ok()?
        } else {
            let since_epoch = nanocode_platform::parse_http_date(value)
                .ok()?
                .duration_since(std::time::UNIX_EPOCH)
                .ok()?;
            UNIX_EPOCH
                .checked_add(since_epoch)?
                .duration_since(received.wall)
                .unwrap_or_default()
        };
        Self::from_delay_received(delay, received)
    }
}

#[derive(Clone, Copy, Debug)]
pub struct RetryAdvice {
    pub class: &'static str,
    pub server_delay: Option<RetryAfter>,
}

#[derive(Debug)]
pub enum ResponsesError {
    Authorization {
        detail: String,
    },
    HostUnavailable,
    InvalidUrl {
        detail: String,
    },
    InvalidAuthorization {
        detail: String,
    },
    InvalidSessionId {
        detail: String,
    },
    HandshakeTimeout {
        seconds: u64,
    },
    Handshake {
        detail: String,
        reconnectable: bool,
    },
    HandshakeRejected {
        status: u16,
        body: String,
        retry_after: Option<RetryAfter>,
        should_retry: Option<bool>,
    },
    Send {
        detail: String,
        reconnectable: bool,
    },
    SendTimeout {
        seconds: u64,
    },
    UnexpectedEnd,
    Receive {
        detail: String,
        reconnectable: bool,
    },
    ReceiveTimeout {
        seconds: u64,
    },
    InvalidJson(serde_json::Error),
    UnexpectedBinary,
    EncodeRequest(serde_json::Error),
    InvalidPayload {
        source: serde_json::Error,
        event: String,
    },
    Closed {
        detail: String,
    },
    MessageTooLarge {
        detail: String,
    },
    Api {
        event: String,
        retry_after: Option<RetryAfter>,
    },
    ContextWindowExceeded {
        event: String,
    },
    InvalidImageRequest {
        event: String,
    },
    InvalidToolSchema {
        source: Box<Self>,
        definition: Box<Value>,
    },
    HttpRequest {
        detail: String,
        retryable: bool,
        timeout: bool,
    },
    HttpRejected {
        status: u16,
        body: String,
        retry_after: Option<RetryAfter>,
        should_retry: Option<bool>,
    },
    Interrupted {
        detail: String,
    },
    InvalidSseUtf8 {
        detail: String,
    },
    GatewayUnsupported {
        gateway: &'static str,
        operation: &'static str,
    },
    CrossVendorModel {
        model: String,
        host: String,
        auth: crate::client::OpenAiAuthMode,
    },
}

impl fmt::Display for ResponsesError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Authorization { detail } => {
                write!(f, "failed to resolve OpenAI authorization: {detail}")
            }
            Self::HostUnavailable => f.write_str("the Responses host transport is not configured"),
            Self::InvalidUrl { detail } => write!(f, "invalid Responses WebSocket URL: {detail}"),
            Self::InvalidAuthorization { detail } => {
                write!(f, "invalid OpenAI authorization header: {detail}")
            }
            Self::InvalidSessionId { detail } => {
                write!(f, "invalid Responses session identifier header: {detail}")
            }
            Self::HandshakeTimeout { seconds } => {
                write!(
                    f,
                    "Responses WebSocket handshake exceeded {seconds} seconds"
                )
            }
            Self::Handshake { detail, .. } => {
                write!(f, "Responses WebSocket handshake failed: {detail}")
            }
            Self::HandshakeRejected { status, body, .. } => {
                if let Some((code, msg)) = ApiJson::parse(body).and_then(|e| e.code_message()) {
                    write!(
                        f,
                        "Responses WebSocket handshake rejected (HTTP {status}, {code}): {msg}"
                    )
                } else {
                    write!(
                        f,
                        "Responses WebSocket handshake was rejected with HTTP {status}: {body}"
                    )
                }
            }
            Self::Send { detail, .. } => {
                write!(f, "failed to send a Responses WebSocket frame: {detail}")
            }
            Self::SendTimeout { seconds } => {
                write!(
                    f,
                    "sending a Responses WebSocket frame exceeded {seconds} seconds"
                )
            }
            Self::UnexpectedEnd => f.write_str("Responses WebSocket closed without a close frame"),
            Self::Receive { detail, .. } => {
                write!(f, "failed to receive a Responses WebSocket frame: {detail}")
            }
            Self::ReceiveTimeout { seconds } => write!(
                f,
                "the Responses WebSocket sent no frame for {seconds} seconds; the stream stalled"
            ),
            Self::InvalidJson(..) => f.write_str("Responses WebSocket event was not valid JSON"),
            Self::UnexpectedBinary => {
                f.write_str("Responses WebSocket returned a binary data frame; expected JSON text")
            }
            Self::EncodeRequest(..) => {
                f.write_str("failed to encode a Responses WebSocket request")
            }
            Self::InvalidPayload { source, event } => {
                if crate::sim::mutated(crate::sim::Mutation::InvalidPayloadEchoesRawEvent) {
                    return write!(
                        f,
                        "Responses API event did not match its declared type: {source}: {event}"
                    );
                }
                let category = match source.classify() {
                    serde_json::error::Category::Io => "io",
                    serde_json::error::Category::Syntax => "syntax",
                    serde_json::error::Category::Data => "data",
                    serde_json::error::Category::Eof => "eof",
                };
                let (line, column) = (source.line(), source.column());
                if let Some(kind) = recognized_event_type(event) {
                    write!(
                        f,
                        "Responses API event '{kind}' did not match its declared type ({category} error at line {line} column {column})"
                    )
                } else {
                    write!(
                        f,
                        "Responses API event did not match its declared type ({category} error at line {line} column {column})"
                    )
                }
            }
            Self::Closed { detail } => write!(f, "Responses WebSocket closed {detail}"),
            Self::MessageTooLarge { detail } => write!(
                f,
                "Responses WebSocket request exceeds the server's message size limit: {detail}"
            ),
            Self::Api { event, .. } => {
                if let Some((code, msg)) = ApiJson::parse(event).and_then(|e| e.code_message()) {
                    write!(f, "Responses API returned {code}: {msg}")
                } else {
                    write!(f, "Responses API returned an error event: {event}")
                }
            }
            Self::ContextWindowExceeded { .. } => {
                f.write_str("Responses input exceeded the model context window")
            }
            Self::InvalidImageRequest { event } => {
                write!(f, "Responses API rejected invalid image data: {event}")
            }
            Self::InvalidToolSchema { source, .. } => write!(f, "{source}"),
            Self::HttpRequest { detail, .. } => {
                write!(f, "Responses HTTPS request failed: {detail}")
            }
            Self::HttpRejected { status, body, .. } => {
                if let Some((code, msg)) = ApiJson::parse(body).and_then(|e| e.code_message()) {
                    write!(
                        f,
                        "Responses HTTPS request was rejected with HTTP {status}: {code}: {msg}"
                    )
                } else {
                    write!(
                        f,
                        "Responses HTTPS request was rejected with HTTP {status}: {body}"
                    )
                }
            }
            Self::Interrupted { detail } => {
                write!(f, "the host stopped the Responses request: {detail}")
            }
            Self::InvalidSseUtf8 { detail } => {
                write!(
                    f,
                    "Responses HTTPS stream contained invalid UTF-8: {detail}"
                )
            }
            Self::GatewayUnsupported { gateway, operation } => write!(
                f,
                "the {gateway} Responses gateway does not document {operation}"
            ),
            Self::CrossVendorModel { model, host, auth } => write!(
                f,
                "{model} is an Anthropic model, and this OpenAI client for {host} holds {}, so the request was not sent: set ANTHROPIC_API_KEY (or ANTHROPIC_BASE_URL) or switch to the Claude harness",
                match auth {
                    crate::client::OpenAiAuthMode::ApiKey => "an OpenAI API key",
                    crate::client::OpenAiAuthMode::ChatGpt => "ChatGPT credentials",
                }
            ),
        }
    }
}

impl std::error::Error for ResponsesError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::InvalidJson(e) | Self::EncodeRequest(e) => Some(e),
            Self::InvalidPayload { source, .. } => Some(source),
            Self::InvalidToolSchema { source, .. } => Some(source),
            _ => None,
        }
    }
}

impl ResponsesError {
    fn event_body(&self) -> Option<&str> {
        match self {
            Self::Api { event, .. } => Some(event),
            Self::HttpRejected { body, .. } => Some(body),
            _ => None,
        }
    }

    #[must_use]
    pub fn retry_advice(&self) -> Option<RetryAdvice> {
        let (class, server_delay) = match self {
            Self::Handshake {
                reconnectable: true,
                ..
            } => ("handshake_transport", None),
            Self::HandshakeTimeout { .. } => ("handshake_timeout", None),
            Self::HandshakeRejected {
                status,
                body,
                retry_after,
                should_retry,
            } if should_retry.unwrap_or_else(|| {
                retry_after.is_some()
                    || (*status == 403 || retry::retryable_status(*status)) && !is_terminal(body)
            }) =>
            {
                (
                    match status {
                        403 => "handshake_forbidden",
                        429 => "handshake_rate_limit",
                        500..=599 => "handshake_server",
                        _ => "handshake_rejected",
                    },
                    *retry_after,
                )
            }
            Self::SendTimeout { .. } => ("send_timeout", None),
            Self::Send {
                reconnectable,
                detail,
            } if *reconnectable || is_transient_transport_detail(detail) => {
                ("send_transport", None)
            }
            Self::UnexpectedEnd | Self::Closed { .. } => ("premature_close", None),
            Self::Receive {
                reconnectable,
                detail,
            } if *reconnectable || is_transient_transport_detail(detail) => {
                ("receive_transport", None)
            }
            Self::ReceiveTimeout { .. } => ("receive_timeout", None),
            Self::Api { event, retry_after } => (
                retryable_api_error(event, RetryReceipt::now())?.0,
                *retry_after,
            ),
            Self::HttpRequest { detail, .. } if invalid_provider_stream(detail) => return None,
            Self::HttpRequest { timeout: true, .. } => ("https_timeout", None),
            Self::HttpRequest {
                retryable, detail, ..
            } if *retryable || is_transient_transport_detail(detail) => ("https_transport", None),
            Self::HttpRejected {
                status,
                body,
                retry_after,
                should_retry,
            } if should_retry.unwrap_or_else(|| {
                retry_after.is_some()
                    || retry::retryable_status_with_body(*status, body) && !is_terminal(body)
            }) =>
            {
                (
                    match status {
                        429 => "https_rate_limit",
                        500..=599 => "https_server",
                        _ => "https_rejected",
                    },
                    *retry_after,
                )
            }
            _ => return None,
        };
        Some(RetryAdvice {
            class,
            server_delay,
        })
    }

    pub(crate) fn failure(&self) -> (RunFailureKind, Option<Duration>) {
        let kind = match self {
            Self::Authorization { .. } | Self::InvalidAuthorization { .. } => RunFailureKind::Auth,
            Self::HandshakeRejected { status, body, .. }
            | Self::HttpRejected { status, body, .. } => {
                return api_failure(body, Some(*status));
            }
            Self::ContextWindowExceeded { .. } => RunFailureKind::ContextWindowExceeded,
            Self::InvalidImageRequest { .. } | Self::InvalidToolSchema { .. } => {
                RunFailureKind::RequestRejected
            }
            Self::HandshakeTimeout { .. }
            | Self::SendTimeout { .. }
            | Self::ReceiveTimeout { .. }
            | Self::HttpRequest { timeout: true, .. } => RunFailureKind::Timeout,
            Self::Send { .. }
            | Self::Receive { .. }
            | Self::Handshake { .. }
            | Self::Closed { .. }
            | Self::UnexpectedEnd
            | Self::HttpRequest { .. } => RunFailureKind::Transport,
            Self::Interrupted { .. } => RunFailureKind::Interrupted,
            Self::Api { event, .. } => return api_failure(event, None),
            _ => RunFailureKind::Provider,
        };
        (kind, None)
    }

    pub(crate) fn is_stall(&self) -> bool {
        match self {
            Self::ReceiveTimeout { .. } => true,
            Self::HttpRequest {
                detail,
                timeout: true,
                ..
            } => detail.ends_with(super::idle::STALLED),
            _ => false,
        }
    }

    pub(crate) fn stalled_again(&mut self) {
        *self = match std::mem::replace(self, Self::UnexpectedEnd) {
            Self::ReceiveTimeout { seconds } => Self::Receive {
                detail: format!(
                    "the Responses WebSocket sent no frame for {seconds} seconds, twice in a row; the stream stalled"
                ),
                reconnectable: false,
            },
            Self::HttpRequest {
                detail,
                timeout: true,
                ..
            } => Self::HttpRequest {
                detail: format!("{detail}, twice in a row"),
                retryable: false,
                timeout: false,
            },
            error => error,
        };
    }

    pub(crate) fn throttled_for(&self) -> Option<Option<Duration>> {
        let hinted = self.retry_after().map(RetryAfter::remaining_delay);
        match self {
            Self::HttpRejected {
                status: 429, body, ..
            }
            | Self::HandshakeRejected {
                status: 429, body, ..
            } => {
                if crate::sim::mutated(crate::sim::Mutation::LimitResetCoolsCredential) {
                    return Some(self.failure().1.max(hinted));
                }
                Some(
                    ApiJson::parse(body)
                        .and_then(|e| e.throttle())
                        .flatten()
                        .max(hinted),
                )
            }
            Self::Api { event, .. } => ApiJson::parse(event)
                .and_then(|e| e.throttle())
                .map(|reset| reset.max(hinted)),
            _ => None,
        }
    }

    #[must_use]
    pub const fn retry_after(&self) -> Option<RetryAfter> {
        match self {
            Self::Api { retry_after, .. }
            | Self::HttpRejected { retry_after, .. }
            | Self::HandshakeRejected { retry_after, .. } => *retry_after,
            _ => None,
        }
    }

    pub(crate) const fn retry_refused(&self) -> bool {
        matches!(
            self,
            Self::HttpRejected {
                should_retry: Some(false),
                ..
            } | Self::HandshakeRejected {
                should_retry: Some(false),
                ..
            }
        )
    }

    pub(crate) fn is_terminal_provider_error(&self) -> bool {
        match self {
            Self::Api { event, .. } => is_terminal(event),
            Self::HttpRejected {
                body,
                should_retry,
                retry_after,
                ..
            }
            | Self::HandshakeRejected {
                body,
                should_retry,
                retry_after,
                ..
            } => *should_retry != Some(true) && retry_after.is_none() && is_terminal(body),
            _ => false,
        }
    }

    #[must_use]
    pub fn rejected(&self) -> bool {
        if self.retry_advice().is_some() || self.is_checkpoint_missing() {
            return false;
        }
        match self {
            Self::HttpRejected { status, .. } | Self::HandshakeRejected { status, .. } => {
                *status >= 400
            }
            Self::ContextWindowExceeded { .. } => true,
            Self::Api { event, .. } => ApiJson::parse(event).is_some_and(|e| {
                e.is_terminal()
                    || e.status().is_some_and(|s| {
                        matches!(s, 400..=499) && !matches!(s, 408 | 409 | 425 | 429)
                    })
                    || matches!(e.event_type(), Some("response.failed" | "error"))
            }),
            _ => false,
        }
    }

    pub(crate) fn is_patient(&self) -> bool {
        match self {
            Self::HttpRejected { status, .. } | Self::HandshakeRejected { status, .. } => {
                retry::patient_status(*status)
            }
            Self::Api { event, .. } => retryable_api_error(event, RetryReceipt::now())
                .is_some_and(|(class, _)| matches!(class, "api_rate_limit" | "api_overload")),
            _ => false,
        }
    }

    #[must_use]
    pub fn class(&self) -> &'static str {
        match self {
            Self::Authorization { .. } => "authorization",
            Self::HostUnavailable => "host_unavailable",
            Self::InvalidUrl { .. } => "invalid_url",
            Self::InvalidAuthorization { .. } => "invalid_authorization",
            Self::InvalidSessionId { .. } => "invalid_session_id",
            Self::HandshakeTimeout { .. } => "handshake_timeout",
            Self::Handshake { .. } => "handshake",
            Self::HandshakeRejected { .. } => "handshake_rejected",
            Self::Send { .. } => "send",
            Self::SendTimeout { .. } => "send_timeout",
            Self::UnexpectedEnd => "premature_close",
            Self::Receive { .. } => "receive",
            Self::ReceiveTimeout { .. } => "receive_timeout",
            Self::InvalidJson(_) => "invalid_json",
            Self::UnexpectedBinary => "unexpected_binary",
            Self::EncodeRequest(_) => "encode_request",
            Self::InvalidPayload { .. } => "invalid_payload",
            Self::Closed { .. } => "closed",
            Self::MessageTooLarge { .. } => "message_too_large",
            Self::Api { event, .. } => match ApiJson::parse(event) {
                Some(e) if e.is_checkpoint_missing() => "checkpoint_missing",
                Some(e) if e.code() == Some("misalignment_policy_violation") => {
                    "misalignment_policy_violation"
                }
                Some(e) if e.is_content_filter() => "content_filter",
                _ => "api",
            },
            Self::ContextWindowExceeded { .. } => "context_window_exceeded",
            Self::InvalidImageRequest { .. } => "invalid_image_request",
            Self::InvalidToolSchema { .. } => "invalid_tool_schema",
            Self::HttpRequest { detail, .. } if invalid_provider_stream(detail) => {
                "invalid_provider_stream"
            }
            Self::HttpRequest { timeout: true, .. } => "https_timeout",
            Self::HttpRequest { .. } => "https_transport",
            Self::HttpRejected { status, body, .. } => match ApiJson::parse(body) {
                Some(e) if e.is_checkpoint_missing() => "checkpoint_missing",
                Some(e) if e.code() == Some("misalignment_policy_violation") => {
                    "misalignment_policy_violation"
                }
                _ if *status == 429 => "https_rate_limit",
                _ if (500..=599).contains(status) => "https_server",
                _ => "https_rejected",
            },
            Self::Interrupted { .. } => "interrupted",
            Self::InvalidSseUtf8 { .. } => "invalid_sse_utf8",
            Self::GatewayUnsupported { .. } => "gateway_unsupported",
            Self::CrossVendorModel { .. } => "cross_vendor_model",
        }
    }

    #[must_use]
    pub const fn is_interrupted(&self) -> bool {
        matches!(self, Self::Interrupted { .. })
    }

    #[must_use]
    pub fn is_checkpoint_missing(&self) -> bool {
        self.event_body()
            .and_then(ApiJson::parse)
            .is_some_and(|e| e.is_checkpoint_missing())
    }

    #[must_use]
    pub fn is_content_filter(&self) -> bool {
        matches!(self, Self::Api { event, .. } if ApiJson::parse(event).is_some_and(|e| e.is_content_filter()))
    }

    pub(crate) fn is_connection_expired(&self) -> bool {
        matches!(self, Self::Api { event, .. } if ApiJson::parse(event).is_some_and(|e| {
            e.event_type() == Some("error")
                && !e.is_terminal()
                && e.code() == Some("websocket_connection_limit_reached")
        }))
    }

    #[must_use]
    pub const fn is_context_window_exceeded(&self) -> bool {
        matches!(self, Self::ContextWindowExceeded { .. })
    }

    #[must_use]
    pub fn is_empty_incomplete(&self) -> bool {
        matches!(self, Self::Api { event, .. } if is_empty_incomplete_event(event))
    }

    #[must_use]
    pub fn cut_output(&self) -> Option<Vec<crate::client::ResponseItem>> {
        let Self::Api { event, .. } = self else {
            return None;
        };
        cut_output_event(event)
    }

    #[must_use]
    pub fn invalid_tool_schema(&self) -> Option<&Value> {
        match self {
            Self::InvalidToolSchema { definition, .. } => Some(definition),
            _ => None,
        }
    }

    pub(crate) fn with_request_input<'a>(
        self,
        mut input: impl Iterator<Item = &'a crate::client::ResponseItem>,
    ) -> Self {
        let event = match &self {
            Self::Api { event, .. } => event,
            Self::HttpRejected {
                status: 400, body, ..
            } => body,
            _ => return self,
        };
        let Some(indices) = ApiJson::parse(event).and_then(|e| e.invalid_tool_schema_path()) else {
            return self;
        };
        let Some(crate::client::ResponseItem::ToolSearchOutput { tools, .. }) =
            input.nth(indices[0])
        else {
            return self;
        };
        let Some(mut definition) = tools.get(indices[1]).map(|t| t.as_value()) else {
            return self;
        };
        for &index in &indices[2..] {
            if definition["type"] != "namespace" {
                return self;
            }
            let Some(child) = definition
                .get("tools")
                .and_then(Value::as_array)
                .and_then(|tools| tools.get(index))
            else {
                return self;
            };
            definition = child;
        }
        if definition["type"] != "function" || !definition["parameters"].is_object() {
            return self;
        }
        Self::InvalidToolSchema {
            source: Box::new(self),
            definition: Box::new(definition.clone()),
        }
    }

    #[must_use]
    pub fn is_misalignment_policy_violation(&self) -> bool {
        self.event_body()
            .and_then(ApiJson::parse)
            .is_some_and(|e| e.code() == Some("misalignment_policy_violation"))
    }

    pub(crate) fn http_rejected(
        status: u16,
        body: String,
        retry_after: Option<RetryAfter>,
        should_retry: Option<bool>,
    ) -> Self {
        if status == 400 {
            let classified = Self::api_event(body.clone());
            if matches!(
                classified,
                Self::InvalidImageRequest { .. } | Self::ContextWindowExceeded { .. }
            ) {
                return classified;
            }
        }
        Self::HttpRejected {
            status,
            body,
            retry_after,
            should_retry,
        }
    }

    #[must_use]
    pub fn api_event(event: String) -> Self {
        Self::api_event_received(event, RetryReceipt::now())
    }

    pub(crate) fn api_event_received(event: String, received: RetryReceipt) -> Self {
        let parsed = ApiJson::parse(&event);
        let code = parsed.as_ref().and_then(ApiJson::code);
        if matches!(
            code,
            Some("misalignment_policy_violation" | "cyber_policy" | "bio_policy")
        ) {
            return Self::Api {
                event,
                retry_after: None,
            };
        }
        let invalid_image_url = parsed.as_ref().and_then(ApiJson::error).is_some_and(|err| {
            str_field(err, "type") == Some("invalid_request_error")
                && str_field(err, "code") == Some("invalid_value")
                && str_field(err, "param")
                    .is_some_and(|p| p.starts_with("input[") && p.ends_with(".image_url"))
        });
        if invalid_image_url || code == Some("invalid_image") || event.contains(INVALID_IMAGE_ERROR)
        {
            Self::InvalidImageRequest { event }
        } else if code == Some("context_length_exceeded") {
            Self::ContextWindowExceeded { event }
        } else {
            let retry_after = retryable_api_error(&event, received).and_then(|(_, advice)| advice);
            Self::Api { event, retry_after }
        }
    }

    pub(crate) fn redact(&mut self, credentials: &Credentials) {
        match self {
            Self::Authorization { detail }
            | Self::InvalidUrl { detail }
            | Self::InvalidAuthorization { detail }
            | Self::InvalidSessionId { detail }
            | Self::Handshake { detail, .. }
            | Self::Send { detail, .. }
            | Self::Receive { detail, .. }
            | Self::Closed { detail }
            | Self::MessageTooLarge { detail }
            | Self::HttpRequest { detail, .. }
            | Self::Interrupted { detail }
            | Self::InvalidSseUtf8 { detail } => credentials.redact_in_place(detail),
            Self::HandshakeRejected { body, .. } | Self::HttpRejected { body, .. } => {
                credentials.redact_in_place(body);
            }
            Self::InvalidPayload { event, .. }
            | Self::Api { event, .. }
            | Self::ContextWindowExceeded { event }
            | Self::InvalidImageRequest { event } => credentials.redact_in_place(event),
            Self::InvalidToolSchema { source, .. } => source.redact(credentials),
            _ => {}
        }
    }
}

#[derive(Clone, Default)]
pub(crate) struct Credentials(Vec<Arc<str>>);

impl Credentials {
    pub(crate) const fn new() -> Self {
        Self(Vec::new())
    }

    pub(crate) fn insert(&mut self, secret: &Arc<str>) {
        if secret.is_empty() || self.0.iter().any(|known| known == secret) {
            return;
        }
        self.0.push(Arc::clone(secret));
        self.0
            .sort_unstable_by_key(|known| std::cmp::Reverse(known.len()));
    }

    pub(crate) fn extend(&mut self, other: &Self) {
        for secret in &other.0 {
            self.insert(secret);
        }
    }

    pub(crate) fn redact<'a>(&self, text: &'a str) -> Cow<'a, str> {
        let mut text = Cow::Borrowed(text);
        for secret in &self.0 {
            if text.contains(&**secret) {
                text = Cow::Owned(text.replace(&**secret, "[redacted]"));
            }
        }
        text
    }

    fn redact_in_place(&self, text: &mut String) {
        if let Cow::Owned(redacted) = self.redact(text) {
            *text = redacted;
        }
    }
}

struct ApiJson(Value);

fn str_field<'a>(value: &'a Value, key: &str) -> Option<&'a str> {
    value.get(key).and_then(Value::as_str)
}

impl ApiJson {
    fn parse(raw: &str) -> Option<Self> {
        let value: Value = serde_json::from_str(raw).ok()?;
        value.is_object().then_some(Self(value))
    }

    fn event_type(&self) -> Option<&str> {
        str_field(&self.0, "type")
    }

    fn status(&self) -> Option<u16> {
        ["status", "status_code"]
            .into_iter()
            .find_map(|k| self.0.get(k).and_then(Value::as_u64))
            .and_then(|s| u16::try_from(s).ok())
    }

    fn error(&self) -> Option<&Value> {
        [self.0.get("error"), self.0.pointer("/response/error")]
            .into_iter()
            .flatten()
            .find(|v| v.is_object())
    }

    fn errors(&self) -> impl Iterator<Item = &Value> {
        [self.0.get("error"), self.0.pointer("/response/error")]
            .into_iter()
            .flatten()
            .filter(|v| v.is_object())
    }

    fn code(&self) -> Option<&str> {
        str_field(&self.0, "code").or_else(|| self.error().and_then(|e| str_field(e, "code")))
    }

    fn incomplete_reason(&self) -> Option<&str> {
        self.0
            .pointer("/response/incomplete_details/reason")
            .and_then(Value::as_str)
    }

    fn is_content_filter(&self) -> bool {
        self.event_type() == Some("response.incomplete")
            && self.incomplete_reason() == Some("content_filter")
    }

    fn code_message(&self) -> Option<(String, String)> {
        let err = self.error();
        let code = err
            .and_then(|e| str_field(e, "code"))
            .or_else(|| str_field(&self.0, "code"))?;
        let msg = err
            .and_then(|e| str_field(e, "message"))
            .or_else(|| str_field(&self.0, "detail"))?;
        Some((code.to_owned(), msg.to_owned()))
    }

    fn header(&self, name: &str) -> Option<&Value> {
        self.0
            .get("headers")
            .and_then(Value::as_object)?
            .iter()
            .find_map(|(k, v)| k.eq_ignore_ascii_case(name).then_some(v))
    }

    fn should_retry(&self) -> Option<bool> {
        let value = self.header("x-should-retry")?.as_str()?;
        if value.eq_ignore_ascii_case("true") {
            Some(true)
        } else if value.eq_ignore_ascii_case("false") {
            Some(false)
        } else {
            None
        }
    }

    fn is_terminal(&self) -> bool {
        self.is_content_filter()
            || [str_field(&self.0, "code"), self.event_type()]
                .into_iter()
                .flatten()
                .any(is_terminal_code)
            || self.errors().any(|e| {
                [str_field(e, "code"), str_field(e, "type")]
                    .into_iter()
                    .flatten()
                    .any(is_terminal_code)
            })
            || str_field(&self.0, "detail").is_some_and(upstream_client_error)
            || self
                .errors()
                .filter_map(|e| str_field(e, "message"))
                .any(upstream_client_error)
    }

    fn is_checkpoint_missing(&self) -> bool {
        self.error().is_some_and(|e| {
            str_field(e, "code") == Some("previous_response_not_found")
                || str_field(e, "type") == Some("invalid_request_error")
                    && str_field(e, "message")
                        .is_some_and(|m| m.eq_ignore_ascii_case("Invalid `previous_response_id`."))
        })
    }

    fn throttle(&self) -> Option<Option<Duration>> {
        let err = self.error();
        let throttled = [self.code(), err.and_then(|e| str_field(e, "type"))]
            .into_iter()
            .flatten()
            .any(|c| {
                matches!(
                    c,
                    "usage_limit_reached" | "rate_limit_exceeded" | "insufficient_quota"
                )
            });
        throttled.then(|| {
            err.and_then(|e| e.get("resets_in_seconds")?.as_u64())
                .map(Duration::from_secs)
        })
    }

    fn invalid_tool_schema_path(&self) -> Option<Vec<usize>> {
        let (code, param) = if self.0.get("code").is_some_and(Value::is_string) {
            (str_field(&self.0, "code"), str_field(&self.0, "param"))
        } else {
            let err = self.error()?;
            (str_field(err, "code"), str_field(err, "param"))
        };
        if code != Some("invalid_function_parameters") {
            return None;
        }
        let (input, mut rest) = path_index(param?.strip_prefix("input[")?)?;
        let mut indices = vec![input];
        while let Some(suffix) = rest.strip_prefix(".tools[") {
            let (index, suffix) = path_index(suffix)?;
            indices.push(index);
            rest = suffix;
        }
        let suffix = rest.strip_prefix(".parameters")?;
        (indices.len() >= 2
            && (suffix.is_empty() || suffix.starts_with('.') || suffix.starts_with('[')))
        .then_some(indices)
    }
}

fn is_terminal(raw: &str) -> bool {
    ApiJson::parse(raw).is_some_and(|e| e.is_terminal())
}

fn retryable_api_error(
    raw: &str,
    received: RetryReceipt,
) -> Option<(&'static str, Option<RetryAfter>)> {
    let event = ApiJson::parse(raw)?;
    if event.is_terminal() || event.should_retry() == Some(false) {
        return None;
    }
    if event.event_type() == Some("response.incomplete")
        && event.incomplete_reason() == Some("max_output_tokens")
    {
        return (!(is_empty_incomplete_event(raw) || cut_output_event(raw).is_some()))
            .then_some(("incomplete_max_output_tokens", None));
    }
    let err = event.error();
    let discriminator = event
        .code()
        .or_else(|| err.and_then(|e| str_field(e, "type")));
    let server_delay = err
        .and_then(|e| e.get("retry_after")?.as_f64())
        .and_then(|s| Duration::try_from_secs_f64(s).ok())
        .and_then(|d| RetryAfter::from_delay_received(d, received))
        .or_else(|| match event.header("retry-after")? {
            Value::Number(n) => Duration::try_from_secs_f64(n.as_f64()?)
                .ok()
                .and_then(|d| RetryAfter::from_delay_received(d, received)),
            Value::String(s) => RetryAfter::from_header_received(s, received),
            _ => None,
        })
        .or_else(|| {
            err.and_then(|e| str_field(e, "message"))
                .and_then(parse_try_again_delay)
                .and_then(|d| RetryAfter::from_delay_received(d, received))
        });
    let status = event.status();
    let class = match (event.event_type(), discriminator) {
        (Some("response.incomplete"), _) => "api_incomplete",
        (_, Some("server_is_overloaded" | "slow_down" | "policy_capacity_unavailable")) => {
            "api_overload"
        }
        (_, Some("rate_limit_exceeded")) => "api_rate_limit",
        (_, Some("turn_rate_limit_exceeded"))
            if !crate::sim::mutated(crate::sim::Mutation::TurnRateLimitUnclassified) =>
        {
            "api_rate_limit"
        }
        (_, Some("server_error" | "websocket_connection_limit_reached")) => "api_server",
        (Some("error" | "response.failed"), _) if status.is_some_and(retry::retryable_status) => {
            match status {
                Some(429) => "api_rate_limit",
                Some(500..=599) => "api_server",
                _ => "api_error",
            }
        }
        (Some("response.failed" | "error"), _)
            if event.should_retry() == Some(true) || server_delay.is_some() =>
        {
            "api_failed"
        }
        _ => return None,
    };
    Some((class, server_delay))
}

fn api_failure(raw: &str, status: Option<u16>) -> (RunFailureKind, Option<Duration>) {
    let fallback = status.map_or(RunFailureKind::Provider, RunFailureKind::from_http_status);
    let Ok(event) = serde_json::from_str::<Value>(raw) else {
        return (fallback, None);
    };
    let details = [&event["error"], &event["response"]["error"]];
    let limit = details.into_iter().chain([&event]).find(|detail| {
        ["code", "type"]
            .into_iter()
            .any(|k| detail[k].as_str().is_some_and(is_usage_limit))
    });
    if let Some(detail) = limit
        && !crate::sim::mutated(crate::sim::Mutation::UsageLimitUnclassified)
    {
        return (
            RunFailureKind::UsageLimit,
            limit_reset(detail).or_else(|| limit_reset(&event)),
        );
    }
    if status.is_some() {
        return (fallback, None);
    }
    let error = details
        .into_iter()
        .find(|d| d.is_object())
        .unwrap_or(&Value::Null);
    let code = [&event["code"], &error["code"], &error["type"]]
        .into_iter()
        .find_map(Value::as_str);
    let kind = match code {
        Some("rate_limit_exceeded" | "turn_rate_limit_exceeded") => RunFailureKind::RateLimit,
        Some(
            "server_is_overloaded"
            | "slow_down"
            | "policy_capacity_unavailable"
            | "server_error"
            | "websocket_connection_limit_reached",
        ) => RunFailureKind::ServiceUnavailable,
        Some("context_length_exceeded") => RunFailureKind::ContextWindowExceeded,
        Some("invalid_api_key" | "authentication_error") => RunFailureKind::Auth,
        Some("invalid_request_error") => RunFailureKind::RequestRejected,
        _ => [&event["status"], &event["status_code"]]
            .into_iter()
            .find_map(Value::as_u64)
            .and_then(|s| u16::try_from(s).ok())
            .map_or(RunFailureKind::Provider, RunFailureKind::from_http_status),
    };
    (kind, None)
}

fn limit_reset(detail: &Value) -> Option<Duration> {
    let millis = |field: &str| detail[field].as_u64()?.checked_mul(1_000);
    let now = nanocode_platform::unix_millis();
    millis("resets_in_seconds")
        .filter(|delay| now.checked_add(*delay).is_some())
        .or_else(|| millis("resets_at")?.checked_sub(now))
        .map(Duration::from_millis)
}

fn is_usage_limit(code: &str) -> bool {
    matches!(
        code,
        "usage_limit_reached"
            | "insufficient_quota"
            | "credit_balance_exhausted"
            | "api_key_spend_limit_exceeded"
            | "project_spend_limit_exceeded"
            | "organization_spend_limit_exceeded"
    )
}

fn is_terminal_code(code: &str) -> bool {
    matches!(
        code,
        "context_length_exceeded"
            | "usage_not_included"
            | "flex_unavailable"
            | "content_policy_violation"
            | "inference_hook_denied"
            | "budget_reached"
            | "model_not_found"
            | "invalid_access_program"
            | "unsupported_access_program"
            | "access_program_not_enabled"
            | "cyber_policy"
            | "misalignment_policy_violation"
            | "invalid_prompt"
            | "bio_policy"
    ) || is_usage_limit(code)
}

fn upstream_client_error(detail: &str) -> bool {
    detail
        .split_once(": ")
        .filter(|(code, _)| !code.is_empty() && code.bytes().all(|b| b.is_ascii_digit()))
        .and_then(|(_, upstream)| serde_json::from_str::<Value>(upstream).ok())
        .and_then(|v| v.get("code")?.as_u64())
        .and_then(|c| u16::try_from(c).ok())
        .is_some_and(|code| matches!(code, 400..=499) && !retry::retryable_status(code))
}

fn parse_try_again_delay(message: &str) -> Option<Duration> {
    let lower = message.to_ascii_lowercase();
    let rest = lower.split_once("try again in ")?.1.trim_start();
    let end = rest
        .find(|c: char| !(c.is_ascii_digit() || c == '.'))
        .unwrap_or(rest.len());
    let amount: f64 = rest.get(..end)?.parse().ok()?;
    if end == 0 || !amount.is_finite() || amount < 0.0 {
        return None;
    }
    let unit = rest[end..].trim_start();
    let secs = if unit.starts_with("ms") || unit.starts_with("millisecond") {
        amount / 1000.0
    } else if unit.starts_with("min") {
        amount * 60.0
    } else if unit.starts_with('s') {
        amount
    } else {
        return None;
    };
    Duration::try_from_secs_f64(secs).ok()
}

fn path_index(path: &str) -> Option<(usize, &str)> {
    let (index, rest) = path.split_once(']')?;
    (!index.is_empty() && index.bytes().all(|b| b.is_ascii_digit()))
        .then(|| Some((index.parse().ok()?, rest)))
        .flatten()
}

fn is_empty_incomplete_event(raw: &str) -> bool {
    serde_json::from_str::<Value>(raw).is_ok_and(|event| {
        let response = &event["response"];
        event["type"] == "response.incomplete"
            && response["incomplete_details"]["reason"] == "max_output_tokens"
            && match response["usage"]["output_tokens"].as_u64() {
                Some(1) => true,
                Some(0) | None => !response["output"]
                    .as_array()
                    .is_some_and(|items| items.iter().any(produced_output)),
                Some(_) => false,
            }
    })
}

fn cut_output_event(raw: &str) -> Option<Vec<crate::client::ResponseItem>> {
    if is_empty_incomplete_event(raw) {
        return None;
    }
    let event = serde_json::from_str::<Value>(raw).ok()?;
    let response = &event["response"];
    if event["type"] != "response.incomplete"
        || response["incomplete_details"]["reason"] != "max_output_tokens"
    {
        return None;
    }
    let items = response["output"].as_array()?;
    if items
        .iter()
        .any(|item| !matches!(item["type"].as_str(), Some("reasoning" | "message")))
    {
        return None;
    }
    items
        .iter()
        .filter(|item| produced_output(item))
        .map(|item| serde_json::from_value(item.clone()).ok())
        .collect::<Option<Vec<_>>>()
        .filter(|items| !items.is_empty())
}

fn has_non_empty_parts(item: &Value) -> bool {
    ["content", "summary"].iter().any(|key| {
        item[*key].as_array().is_some_and(|parts| {
            parts.iter().any(|part| {
                ["text", "refusal"]
                    .iter()
                    .any(|f| part[*f].as_str().is_some_and(|t| !t.trim().is_empty()))
            })
        })
    })
}

fn produced_output(item: &Value) -> bool {
    match item["type"].as_str() {
        Some("reasoning") => {
            item["encrypted_content"]
                .as_str()
                .is_some_and(|t| !t.trim().is_empty())
                || has_non_empty_parts(item)
        }
        Some("message") => has_non_empty_parts(item),
        _ => true,
    }
}

fn invalid_provider_stream(detail: &str) -> bool {
    detail.lines().next().is_some_and(|line| {
        matches!(
            line.trim(),
            "Responses: invalid provider stream" | "Error: Responses: invalid provider stream"
        )
    })
}

fn recognized_event_type(raw: &str) -> Option<&'static str> {
    let parsed = ApiJson::parse(raw)?;
    let kind = parsed.event_type()?;
    RECOGNIZED_EVENTS.iter().copied().find(|&k| k == kind)
}

fn is_transient_transport_detail(detail: &str) -> bool {
    let lower = detail.to_ascii_lowercase();
    TRANSIENT_DETAILS
        .iter()
        .any(|needle| lower.contains(needle))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn content_filter_incomplete_is_classified_and_non_retryable() {
        let error = ResponsesError::api_event(r#"{"type":"response.incomplete","response":{"status":"incomplete","incomplete_details":{"reason":"content_filter"},"output":[]}}"#.to_owned());
        assert!(error.is_content_filter() && error.is_terminal_provider_error());
        assert_eq!(error.class(), "content_filter");
        assert!(
            error.retry_advice().is_none()
                && !error.is_empty_incomplete()
                && error.cut_output().is_none()
        );
    }

    #[test]
    fn truncated_tool_call_max_output_tokens_is_retryable() {
        for event in [
            r#"{"type":"response.incomplete","response":{"status":"incomplete","incomplete_details":{"reason":"max_output_tokens"},"usage":{"output_tokens":42},"output":[{"type":"function_call","call_id":"call_1","name":"exec_command","arguments":"{\"cmd\":\"echo"}]}}"#,
            r#"{"type":"response.incomplete","response":{"status":"incomplete","incomplete_details":{"reason":"max_output_tokens"},"usage":{"output_tokens":64},"output":[{"type":"custom_tool_call","call_id":"call_2","name":"exec","input":"const x ="}]}}"#,
        ] {
            let error = ResponsesError::api_event(event.to_owned());
            assert!(
                !error.is_content_filter()
                    && !error.is_empty_incomplete()
                    && error.cut_output().is_none()
            );
            let advice = error
                .retry_advice()
                .expect("truncated tool call should be retryable");
            assert_eq!(advice.class, "incomplete_max_output_tokens");
            assert!(advice.server_delay.is_none());
        }
    }

    #[test]
    fn resumable_and_empty_max_output_tokens_are_not_retried_by_middleware() {
        let resumable = ResponsesError::api_event(r#"{"type":"response.incomplete","response":{"status":"incomplete","incomplete_details":{"reason":"max_output_tokens"},"output":[{"type":"message","role":"assistant","content":[{"type":"output_text","text":"partial"}]}]}}"#.to_owned());
        assert!(
            resumable.cut_output().is_some()
                && !resumable.is_empty_incomplete()
                && resumable.retry_advice().is_none()
        );
        let empty = ResponsesError::api_event(r#"{"type":"response.incomplete","response":{"status":"incomplete","incomplete_details":{"reason":"max_output_tokens"},"usage":{"output_tokens":0},"output":[]}}"#.to_owned());
        assert!(
            empty.is_empty_incomplete()
                && empty.cut_output().is_none()
                && empty.retry_advice().is_none()
        );
    }

    #[test]
    fn encrypted_only_reasoning_incomplete_is_resumable_cut_output() {
        let error = ResponsesError::api_event(r#"{"type":"response.incomplete","response":{"status":"incomplete","incomplete_details":{"reason":"max_output_tokens"},"usage":{"output_tokens":128000},"output":[{"type":"reasoning","id":"rs_1","summary":[],"encrypted_content":"gAAAA_encrypted_reasoning_blob"}]}}"#.to_owned());
        assert!(!error.is_empty_incomplete() && error.retry_advice().is_none());
        let items = error
            .cut_output()
            .expect("encrypted-only reasoning item must be preserved as cut output");
        assert_eq!(items.len(), 1);
        assert!(
            matches!(&items[0], crate::client::ResponseItem::Reasoning { encrypted_content: Some(blob), .. } if blob.as_ref() == "gAAAA_encrypted_reasoning_blob")
        );
    }
}
