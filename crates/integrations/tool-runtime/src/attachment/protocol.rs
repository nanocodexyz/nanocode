use std::borrow::Cow;

use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::{AttachmentMachine, valid_safe_identifier};

pub(crate) const JSON_SAFE_INTEGER_MAX: u64 = 9_007_199_254_740_991;
pub(crate) const HEARTBEAT_INTERVAL: std::time::Duration = std::time::Duration::from_secs(20);

#[derive(Debug, Default, Clone, PartialEq, Serialize, Deserialize)]
pub struct ReceiptTiming {
    pub scheduler_ms: f64,
    pub execution_gate_ms: f64,
    pub execution_ms: f64,
    pub result_encode_ms: f64,
    pub result_queue_ms: f64,
    pub host_elapsed_ms: f64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DiagnosticStage {
    Received,
    ExecutionStarted,
    ExecutionFinished,
    ResultPrepared,
}

impl DiagnosticStage {
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::Received => "received",
            Self::ExecutionStarted => "execution_started",
            Self::ExecutionFinished => "execution_finished",
            Self::ResultPrepared => "result_prepared",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CommandStatus {
    Running,
    Missing,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum RunnerFrame<'a> {
    Catalog {
        capabilities: Vec<Cow<'a, str>>,
        runtime_id: Cow<'a, str>,
        command_recovery: bool,
        turn_lifecycle: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        diagnostics: Option<bool>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        connection_id: Option<Cow<'a, str>>,
        tools: Cow<'a, Value>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        machines: Option<Cow<'a, [AttachmentMachine]>>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        attachment_id: Option<Cow<'a, str>>,
    },
    Diagnostic {
        call_id: Cow<'a, str>,
        stage: DiagnosticStage,
        elapsed_ms: f64,
    },
    Result {
        call_id: Cow<'a, str>,
        outcome: Cow<'a, Value>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        timing: Option<ReceiptTiming>,
    },
    Status {
        call_id: Cow<'a, str>,
        state: CommandStatus,
    },
    Drain {},
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AttachmentCall {
    pub session_id: String,
    #[serde(
        default,
        deserialize_with = "deserialize_turn_id",
        skip_serializing_if = "Option::is_none"
    )]
    pub turn_id: Option<String>,
    pub call_id: String,
    pub model: String,
    pub name: String,
    pub input: Value,
    pub output_token_budget: u64,
    pub output_byte_budget: u64,
    pub deadline_at: u64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub enum EndpointFrame {
    Ready {},
    Call(AttachmentCall),
    TurnEnded {
        session_id: String,
        turn_id: String,
        hook_event_name: String,
    },
    Cancel {
        call_id: String,
    },
    Ack {
        call_id: String,
    },
    Recover {
        call_ids: Vec<String>,
    },
    Draining {},
}

impl EndpointFrame {
    #[must_use]
    pub const fn kind(&self) -> &'static str {
        match self {
            Self::Ready {} => "ready",
            Self::Call { .. } => "call",
            Self::Cancel { .. } => "cancel",
            Self::TurnEnded { .. } => "turn_ended",
            Self::Ack { .. } => "ack",
            Self::Recover { .. } => "recover",
            Self::Draining {} => "draining",
        }
    }

    pub fn parse(text: &str) -> Result<Self, &'static str> {
        let frame: Self = serde_json::from_str(text).map_err(|_| "invalid attachment frame")?;
        frame.validate()?;
        Ok(frame)
    }

    fn validate(&self) -> Result<(), &'static str> {
        let id_ok = |v: &str| valid_safe_identifier(v, 128);
        let pos = |v: u64| v > 0 && v <= JSON_SAFE_INTEGER_MAX;
        let ok = match self {
            Self::Ready {} | Self::Draining {} => return Ok(()),
            Self::Call(c) => (
                id_ok(&c.session_id)
                    && c.turn_id
                        .as_ref()
                        .is_none_or(|t| !t.is_empty() && t.len() <= 256)
                    && id_ok(&c.call_id)
                    && id_ok(&c.name)
                    && !matches!(c.name.as_str(), "exec" | "tool_search" | "wait")
                    && (c.input.is_object() || c.input.is_string())
                    && c.output_token_budget <= JSON_SAFE_INTEGER_MAX
                    && pos(c.output_byte_budget)
                    && pos(c.deadline_at),
                "invalid call",
            ),
            Self::TurnEnded {
                session_id,
                turn_id,
                hook_event_name,
            } => (
                id_ok(session_id)
                    && !turn_id.is_empty()
                    && turn_id.len() <= 256
                    && matches!(
                        hook_event_name.as_str(),
                        "Stop" | "Interrupt" | "SubagentStop"
                    ),
                "invalid turn identity",
            ),
            Self::Cancel { call_id } | Self::Ack { call_id } => {
                (id_ok(call_id), "invalid call identity")
            }
            Self::Recover { call_ids } => (
                !call_ids.is_empty()
                    && call_ids.len() <= 100
                    && call_ids.iter().all(|id| id_ok(id)),
                "invalid recovery batch",
            ),
        };
        ok.0.then_some(()).ok_or(ok.1)
    }
}

fn deserialize_turn_id<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Option<String>, D::Error> {
    String::deserialize(d).map(Some)
}
