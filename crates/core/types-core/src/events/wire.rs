use std::{fmt, sync::Arc, time::Duration};

use serde::{Deserialize, Serialize};

use crate::pricing::{CostStatus, ServiceTier};

pub const AGENT_EVENT_PROTOCOL_VERSION: u32 = 1;

#[derive(Debug)]
pub enum EventError {
    Encode(serde_json::Error),
    Write(std::io::Error),
    ClosedBeforeTerminal,
    ProtocolVersionMismatch {
        expected: u32,
        actual: u32,
    },
    RequestIdMismatch {
        expected: Arc<str>,
        actual: Arc<str>,
    },
    SequenceMismatch {
        expected: u64,
        actual: u64,
    },
    SequenceExhausted,
    TurnAlreadyTerminal,
}

impl fmt::Display for EventError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Encode(..) => formatter.write_str("failed to encode agent event"),
            Self::Write(..) => formatter.write_str("failed to write agent event"),
            Self::ClosedBeforeTerminal => formatter
                .write_str("agent event stream closed before the turn emitted a terminal event"),
            Self::ProtocolVersionMismatch { expected, actual } => write!(
                formatter,
                "agent event protocol version mismatch: expected {expected}, received {actual}"
            ),
            Self::RequestIdMismatch { expected, actual } => write!(
                formatter,
                "agent event request identity mismatch: expected {expected}, received {actual}"
            ),
            Self::SequenceMismatch { expected, actual } => write!(
                formatter,
                "agent event sequence did not advance: minimum {expected}, received {actual}"
            ),
            Self::SequenceExhausted => formatter.write_str("agent event sequence is exhausted"),
            Self::TurnAlreadyTerminal => {
                formatter.write_str("agent turn event was published after its terminal event")
            }
        }
    }
}

impl std::error::Error for EventError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Encode(v) => Some(v),
            Self::Write(v) => Some(v),
            _ => None,
        }
    }
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct ModelCallBilling {
    pub service_tier: ServiceTier,
    #[serde(flatten)]
    pub cost: ModelCallCost,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(
    try_from = "CostFields",
    tag = "cost_status",
    content = "cost_nano_usd",
    rename_all = "snake_case"
)]
#[non_exhaustive]
pub enum ModelCallCost {
    EstimatedFromUsage(u64),
    ReportedByProvider(u64),
    Unpriced,
    UsageNotReported,
    Other,
}

#[derive(Deserialize)]
struct CostFields {
    cost_status: CostStatus,
    cost_nano_usd: Option<u64>,
}

impl TryFrom<CostFields> for ModelCallCost {
    type Error = &'static str;

    fn try_from(fields: CostFields) -> Result<Self, Self::Error> {
        match (fields.cost_status, fields.cost_nano_usd) {
            (CostStatus::EstimatedFromUsage, Some(amount)) => Ok(Self::EstimatedFromUsage(amount)),
            (CostStatus::ReportedByProvider, Some(amount)) => Ok(Self::ReportedByProvider(amount)),
            (CostStatus::Unpriced, None) => Ok(Self::Unpriced),
            (CostStatus::UsageNotReported, None) => Ok(Self::UsageNotReported),
            (CostStatus::Other, _) => {
                if crate::sim::mutated(crate::sim::Mutation::UnknownCostStatusRefused) {
                    return Err("unknown cost status");
                }
                Ok(Self::Other)
            }
            (CostStatus::EstimatedFromUsage | CostStatus::ReportedByProvider, None) => {
                Err("a priced call has no cost_nano_usd")
            }
            (CostStatus::Unpriced | CostStatus::UsageNotReported, Some(_)) => {
                Err("a call without a price has a cost_nano_usd")
            }
        }
    }
}

impl ModelCallCost {
    #[must_use]
    pub const fn status(self) -> CostStatus {
        match self {
            Self::EstimatedFromUsage(_) => CostStatus::EstimatedFromUsage,
            Self::ReportedByProvider(_) => CostStatus::ReportedByProvider,
            Self::Unpriced => CostStatus::Unpriced,
            Self::UsageNotReported => CostStatus::UsageNotReported,
            Self::Other => CostStatus::Other,
        }
    }

    #[must_use]
    pub const fn nano_usd(self) -> Option<u64> {
        match self {
            Self::EstimatedFromUsage(amount) | Self::ReportedByProvider(amount) => Some(amount),
            Self::Unpriced | Self::UsageNotReported | Self::Other => None,
        }
    }
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum RunFailureKind {
    Cancelled,
    Interrupted,
    Auth,
    RateLimit,
    UsageLimit,
    ServiceUnavailable,
    RequestRejected,
    Timeout,
    Transport,
    Provider,
    ContextWindowExceeded,
    ExecutionPolicy,
    Uncertain,
    #[serde(other)]
    Unknown,
}

impl RunFailureKind {
    #[must_use]
    pub const fn from_http_status(status: u16) -> Self {
        match status {
            401 | 403 => Self::Auth,
            408 | 504 => Self::Timeout,
            429 => Self::RateLimit,
            500 | 502 | 503 | 529 => Self::ServiceUnavailable,
            400..=499 => Self::RequestRejected,
            _ => Self::Provider,
        }
    }
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[non_exhaustive]
pub struct RunFailure {
    pub kind: RunFailureKind,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub provider_retryable: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub retry_after_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limit_resets_after_ms: Option<u64>,
}

impl RunFailure {
    #[must_use]
    pub const fn new(kind: RunFailureKind) -> Self {
        Self {
            kind,
            provider_retryable: None,
            retry_after_ms: None,
            limit_resets_after_ms: None,
        }
    }

    #[must_use]
    pub fn provider(kind: RunFailureKind, retryable: bool, delay: Option<Duration>) -> Self {
        let retryable =
            retryable || crate::sim::mutated(crate::sim::Mutation::ProviderRetryVetoLost);
        Self {
            kind,
            provider_retryable: Some(retryable),
            retry_after_ms: delay.filter(|_| retryable).and_then(millis),
            limit_resets_after_ms: None,
        }
    }

    #[must_use]
    pub fn limit_resets_after(mut self, reset: Option<Duration>) -> Self {
        self.limit_resets_after_ms = reset.and_then(millis);
        self
    }
}

fn millis(duration: Duration) -> Option<u64> {
    u64::try_from(duration.as_nanos().div_ceil(1_000_000)).ok()
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct AgentEvent {
    pub protocol_version: u32,
    pub request_id: Arc<str>,
    pub seq: u64,
    #[serde(rename = "type")]
    pub kind: AgentEventKind,
    pub payload: super::EventPayload,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub enum AgentEventKind {
    #[serde(rename = "input.accepted")]
    InputAccepted,
    #[serde(rename = "api.event")]
    ApiEvent,
    #[serde(rename = "assistant.delta")]
    AssistantDelta,
    #[serde(rename = "assistant.message")]
    AssistantMessage,
    #[serde(rename = "reasoning.summary.delta")]
    ReasoningSummaryDelta,
    #[serde(rename = "run.started")]
    RunStarted,
    #[serde(rename = "run.steered")]
    RunSteered,
    #[serde(rename = "run.error")]
    RunError,
    #[serde(rename = "run.completed")]
    RunCompleted,
    #[serde(rename = "run.failed")]
    RunFailed,
    #[serde(rename = "tool.call")]
    ToolCall,
    #[serde(rename = "tool.result")]
    ToolResult,
    #[serde(rename = "tool.notification")]
    ToolNotification,
    #[serde(rename = "tool.input.delta")]
    ToolInputDelta,
    #[serde(rename = "model.warmup.started")]
    ModelWarmupStarted,
    #[serde(rename = "model.warmup.completed")]
    ModelWarmupCompleted,
    #[serde(rename = "model.warmup.failed")]
    ModelWarmupFailed,
    #[serde(rename = "model.call.started")]
    ModelCallStarted,
    #[serde(rename = "model.call.completed")]
    ModelCallCompleted,
    #[serde(rename = "model.call.failed")]
    ModelCallFailed,
    #[serde(rename = "model.compaction.started")]
    ModelCompactionStarted,
    #[serde(rename = "model.compaction.completed")]
    ModelCompactionCompleted,
    #[serde(rename = "model.compaction.failed")]
    ModelCompactionFailed,
    #[serde(rename = "context.notice")]
    ContextNotice,
    #[serde(rename = "model.attempt.started")]
    ModelAttemptStarted,
    #[serde(rename = "model.attempt.failed")]
    ModelAttemptFailed,
    #[serde(rename = "model.attempt.retrying")]
    ModelAttemptRetrying,
    #[serde(rename = "model.connection.started")]
    ModelConnectionStarted,
    #[serde(rename = "model.connection.completed")]
    ModelConnectionCompleted,
    #[serde(rename = "model.connection.failed")]
    ModelConnectionFailed,
}

impl AgentEventKind {
    #[must_use]
    pub const fn is_terminal(self) -> bool {
        matches!(self, Self::RunCompleted | Self::RunFailed)
    }
}

struct FieldVisitor<T>(&'static str, std::marker::PhantomData<T>);

impl<'de, T: serde::de::DeserializeOwned> serde::de::Visitor<'de> for FieldVisitor<T> {
    type Value = Option<T>;

    fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("a JSON object")
    }

    fn visit_map<A: serde::de::MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
        let mut found = None;
        while let Some(key) = map.next_key::<std::borrow::Cow<'de, str>>()? {
            if key == self.0 {
                if found.is_some() {
                    return Err(serde::de::Error::duplicate_field(self.0));
                }
                found = Some(map.next_value::<Option<T>>()?);
            } else {
                map.next_value::<serde::de::IgnoredAny>()?;
            }
        }
        Ok(found.flatten())
    }
}

impl AgentEvent {
    fn field<T: serde::de::DeserializeOwned>(
        &self,
        name: &'static str,
    ) -> Result<Option<T>, serde_json::Error> {
        use serde::Deserializer as _;
        let mut de = serde_json::Deserializer::from_str(self.payload.get());
        let value = de.deserialize_map(FieldVisitor(name, std::marker::PhantomData))?;
        de.end()?;
        Ok(value)
    }

    pub fn model_call_billing(&self) -> Result<Option<ModelCallBilling>, serde_json::Error> {
        if self.kind != AgentEventKind::ModelCallCompleted {
            return Ok(None);
        }
        self.field("billing")
    }

    pub fn run_failure(&self) -> Result<Option<RunFailure>, serde_json::Error> {
        if self.kind != AgentEventKind::RunFailed
            || crate::sim::mutated(crate::sim::Mutation::RunFailureKindLost)
        {
            return Ok(None);
        }
        self.field("failure")
    }

    pub fn model_call_context_window(
        &self,
    ) -> Result<Option<super::ModelCallContextWindow>, serde_json::Error> {
        if self.kind != AgentEventKind::ModelCallStarted
            || crate::sim::mutated(crate::sim::Mutation::ModelCallContextWindowDropped)
        {
            return Ok(None);
        }
        self.field("context_window")
    }

    pub fn model_call_timing(&self) -> Result<Option<super::ModelCallTiming>, serde_json::Error> {
        self.field("timing")
    }

    pub fn model_elapsed_ns(&self) -> Result<Option<u64>, serde_json::Error> {
        self.field("model_elapsed_ns")
    }

    pub fn model_call_reported_model(&self) -> Result<Option<String>, serde_json::Error> {
        if self.kind != AgentEventKind::ModelCallCompleted {
            return Ok(None);
        }
        self.field("reported_model")
    }

    fn decode_run_error(&self) -> Result<super::RunEvent, serde_json::Error> {
        #[derive(Deserialize)]
        struct Flag {
            #[serde(default)]
            observational: bool,
        }
        if !crate::sim::mutated(crate::sim::Mutation::RunNoticeAsError)
            && self.decode_payload::<Flag>()?.observational
        {
            Ok(super::RunEvent::Notice(self.decode_payload()?))
        } else {
            Ok(super::RunEvent::Error(self.decode_payload()?))
        }
    }

    pub fn data(&self) -> Result<super::AgentEventData, serde_json::Error> {
        use super::{
            AgentEventData as D, AssistantEvent as A, ContextEvent as C, ModelEvent as M,
            ReasoningEvent as R, RunEvent as Run, ToolEvent as T, TransportEvent,
        };
        use AgentEventKind as K;

        Ok(match self.kind {
            K::InputAccepted => D::InputAccepted(self.decode_payload()?),
            K::ApiEvent => D::OpenAi(self.decode_payload()?),
            K::AssistantDelta => D::Assistant(A::Delta(self.decode_payload()?)),
            K::AssistantMessage => D::Assistant(A::Message(self.decode_payload()?)),
            K::ReasoningSummaryDelta => D::Reasoning(R::SummaryDelta(self.decode_payload()?)),
            K::RunStarted => D::Run(Run::Started(self.decode_payload()?)),
            K::RunSteered => D::Run(Run::Steered(self.decode_payload()?)),
            K::RunError => D::Run(self.decode_run_error()?),
            K::RunCompleted => D::Run(Run::Completed(Box::new(self.decode_payload()?))),
            K::RunFailed => D::Run(Run::Failed(Box::new(self.decode_payload()?))),
            K::ToolCall => D::Tool(T::Call(self.decode_payload()?)),
            K::ToolResult => D::Tool(T::Result(self.decode_payload()?)),
            K::ToolNotification => D::Tool(T::Notification(self.decode_payload()?)),
            K::ToolInputDelta => D::Tool(T::InputDelta(self.decode_payload()?)),
            K::ModelWarmupStarted => D::Model(M::WarmupStarted(self.decode_payload()?)),
            K::ModelWarmupCompleted => D::Model(M::WarmupCompleted(self.decode_payload()?)),
            K::ModelWarmupFailed => D::Model(M::WarmupFailed(self.decode_payload()?)),
            K::ModelCallStarted => D::Model(M::CallStarted(self.decode_payload()?)),
            K::ModelCallCompleted => D::Model(M::CallCompleted(self.decode_payload()?)),
            K::ModelCallFailed => D::Model(M::CallFailed(self.decode_payload()?)),
            K::ModelCompactionStarted => D::Context(C::CompactionStarted(self.decode_payload()?)),
            K::ModelCompactionCompleted => {
                D::Context(C::CompactionCompleted(self.decode_payload()?))
            }
            K::ModelCompactionFailed => D::Context(C::CompactionFailed(self.decode_payload()?)),
            K::ContextNotice => D::Context(C::Notice(self.decode_payload()?)),
            K::ModelAttemptStarted
            | K::ModelAttemptFailed
            | K::ModelAttemptRetrying
            | K::ModelConnectionStarted
            | K::ModelConnectionCompleted
            | K::ModelConnectionFailed => {
                D::Transport(TransportEvent::new(self.kind, self.payload.clone()))
            }
        })
    }

    pub fn text_delta(&self) -> Option<Result<super::TextDeltaRef<'_>, serde_json::Error>> {
        matches!(
            self.kind,
            AgentEventKind::AssistantDelta | AgentEventKind::ReasoningSummaryDelta
        )
        .then(|| serde_json::from_str(self.payload.get()))
    }

    pub fn decode_payload<T: serde::de::DeserializeOwned>(&self) -> Result<T, serde_json::Error> {
        serde_json::from_str(self.payload.get())
    }
}
