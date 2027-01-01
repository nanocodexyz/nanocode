use std::{fmt, time::Duration};

use serde::Serialize;

use crate::client::{EventError, ResponsesAttempt, ResponsesError, RetryAdvice, RetryAfter};
use ResponsesServiceErrorSource as Src;

#[derive(Debug)]
pub struct ResponsesServiceError {
    pub(crate) source: ResponsesServiceErrorSource,
    pub(crate) phase: FailurePhase,
    class: &'static str,
    pub(crate) retry_advice: Option<RetryAdvice>,
    pub(crate) connection_generation: u32,
    connection_renewal: bool,
    first_event: bool,
}

impl ResponsesServiceError {
    const fn new(
        source: Src,
        phase: FailurePhase,
        class: &'static str,
        retry_advice: Option<RetryAdvice>,
        connection_generation: u32,
    ) -> Self {
        Self {
            source,
            phase,
            class,
            retry_advice,
            connection_generation,
            connection_renewal: false,
            first_event: false,
        }
    }

    pub(crate) fn with_connection_renewal(mut self, first_event: bool) -> Self {
        self.first_event = first_event;
        self.connection_renewal = first_event
            && self
                .responses_error()
                .is_some_and(ResponsesError::is_connection_expired);
        self
    }

    pub(crate) const fn can_renew_connection(&self) -> bool {
        self.connection_renewal
    }

    pub(crate) fn throttled_on_first_event(&self) -> Option<Option<Duration>> {
        match self.responses_error() {
            Some(err @ ResponsesError::Api { .. }) if self.first_event => err.throttled_for(),
            _ => None,
        }
    }

    pub(crate) fn responses(source: ResponsesError, phase: FailurePhase, g: u32) -> Self {
        let (class, advice) = (source.class(), source.retry_advice());
        Self::new(Src::Responses(source), phase, class, advice, g)
    }

    pub(crate) const fn event(source: EventError, phase: FailurePhase, g: u32) -> Self {
        Self::new(Src::Event(source), phase, "output", None, g)
    }

    pub(crate) const fn invalid_attempt_state(
        detail: &'static str,
        phase: FailurePhase,
        g: u32,
    ) -> Self {
        Self::new(
            Src::InvalidAttemptState { detail },
            phase,
            "protocol",
            None,
            g,
        )
    }

    pub(crate) const fn invalid_compaction(count: usize) -> Self {
        Self::new(
            Src::InvalidCompactionOutput { count },
            FailurePhase::Completion,
            "protocol",
            None,
            0,
        )
    }

    pub(crate) const fn with_connection_generation(mut self, connection_generation: u32) -> Self {
        self.connection_generation = connection_generation;
        self
    }

    pub(crate) fn with_request_input(self, request: &ResponsesAttempt) -> Self {
        let Src::Responses(source) = self.source else {
            return self;
        };
        let source = source.with_request_input(request.input_items());
        let class = source.class();
        let advice = (!matches!(source, ResponsesError::InvalidToolSchema { .. }))
            .then_some(self.retry_advice)
            .flatten();
        Self::new(
            Src::Responses(source),
            self.phase,
            class,
            advice,
            self.connection_generation,
        )
    }

    pub(crate) fn stalled_again(&mut self) {
        if let Src::Responses(source) = &mut self.source {
            source.stalled_again();
            self.class = source.class();
            self.retry_advice = source.retry_advice();
        }
    }

    pub(crate) fn redact(&mut self, credentials: &crate::client::transport::error::Credentials) {
        if let Src::Responses(source) = &mut self.source {
            source.redact(credentials);
        }
    }

    #[must_use]
    pub const fn error_class(&self) -> &'static str {
        self.class
    }

    #[must_use]
    pub const fn is_retryable(&self) -> bool {
        self.retry_advice.is_some()
    }

    #[must_use]
    pub fn is_checkpoint_missing(&self) -> bool {
        self.responses_error()
            .is_some_and(ResponsesError::is_checkpoint_missing)
    }

    #[must_use]
    pub fn is_context_window_exceeded(&self) -> bool {
        self.responses_error()
            .is_some_and(ResponsesError::is_context_window_exceeded)
    }

    #[must_use]
    pub fn server_retry_after(&self) -> Option<Duration> {
        self.retry_advice?
            .server_delay
            .map(RetryAfter::remaining_delay)
    }

    #[must_use]
    pub const fn responses_error(&self) -> Option<&ResponsesError> {
        match &self.source {
            Src::Responses(error) => Some(error),
            _ => None,
        }
    }
}

impl fmt::Display for ResponsesServiceError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.source.fmt(f)
    }
}

impl std::error::Error for ResponsesServiceError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(&self.source)
    }
}

impl From<ResponsesError> for ResponsesServiceError {
    fn from(error: ResponsesError) -> Self {
        let phase = match error {
            ResponsesError::UnexpectedEnd
            | ResponsesError::Closed { .. }
            | ResponsesError::Receive { .. }
            | ResponsesError::ReceiveTimeout { .. }
            | ResponsesError::HttpRequest { .. }
            | ResponsesError::InvalidSseUtf8 { .. } => FailurePhase::Receive,
            ResponsesError::Api { .. }
            | ResponsesError::ContextWindowExceeded { .. }
            | ResponsesError::InvalidToolSchema { .. }
            | ResponsesError::HttpRejected { .. } => FailurePhase::Api,
            ResponsesError::HostUnavailable
            | ResponsesError::HandshakeTimeout { .. }
            | ResponsesError::Handshake { .. }
            | ResponsesError::HandshakeRejected { .. } => FailurePhase::Connect,
            ResponsesError::Send { .. } | ResponsesError::SendTimeout { .. } => FailurePhase::Send,
            _ => FailurePhase::Protocol,
        };
        Self::responses(error, phase, 0)
    }
}

impl From<EventError> for ResponsesServiceError {
    fn from(error: EventError) -> Self {
        Self::event(error, FailurePhase::Output, 0)
    }
}

#[derive(Debug)]
pub(crate) enum ResponsesServiceErrorSource {
    Responses(ResponsesError),
    Event(EventError),
    InvalidAttemptState { detail: &'static str },
    InvalidCompactionOutput { count: usize },
}

impl fmt::Display for ResponsesServiceErrorSource {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Responses(v) => fmt::Display::fmt(v, f),
            Self::Event(v) => fmt::Display::fmt(v, f),
            Self::InvalidAttemptState { detail } => {
                write!(f, "invalid Responses attempt state: {detail}")
            }
            Self::InvalidCompactionOutput { count } => write!(
                f,
                "remote compaction returned {count} compaction items; expected exactly one"
            ),
        }
    }
}

impl std::error::Error for ResponsesServiceErrorSource {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Responses(v) => std::error::Error::source(v),
            Self::Event(v) => std::error::Error::source(v),
            _ => None,
        }
    }
}

#[derive(Clone, Copy, Debug, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum FailurePhase {
    Connect,
    Encode,
    Send,
    Receive,
    Api,
    Protocol,
    Completion,
    Output,
}
