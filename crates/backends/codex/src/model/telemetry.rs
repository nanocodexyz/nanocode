use std::time::Duration;

use crate::client::{
    __private::ModelConfig,
    Model, Thinking,
    pricing::{EstimatedUsdCost, ServiceTier, estimate_for_model, try_estimate_for_model},
    responses::Usage,
    tower::{ResponsePipelineStats, ResponseTiming},
    transport::TransportStatsDelta,
};
use crate::sim::{Mutation, mutated};
use crate::usage::{CostStatus, TurnUsage};
use nanocode_agent_core::events::RunFailure;
use nanocode_code_mode::contract::{ToolOutputBody, ToolOutputContent};
use nanocode_platform::Instant;
use nanocode_types::events::{ModelCallBilling, ModelCallCost};
use serde::{Deserialize, Serialize, Serializer, ser::SerializeSeq as _};
use serde_json::{Value, json, value::RawValue};

pub(super) fn set_opt<T: Serialize>(obj: &mut Value, key: &str, value: Option<T>) {
    if let Some(value) = value {
        obj[key] = json!(value);
    }
}

pub(super) fn model_call_timing(
    replayed: bool,
    preparation_ns: Option<u64>,
    total_ns: u64,
    t: &ResponseTiming,
    s: &ResponsePipelineStats,
) -> Value {
    json!({
        "replayed": replayed,
        "preparation_ns": preparation_ns,
        "queue_ns": t.queue_ns,
        "attempt_started_ns": t.attempt_started_ns,
        "connect_ns": t.connect_ns,
        "encode_ns": t.encode_ns,
        "send_ns": t.send_ns,
        "request_sent_ns": t.request_sent_ns,
        "response_headers_ns": t.response_headers_ns,
        "first_event_ns": t.first_event_ns,
        "first_output_ns": t.first_output_ns,
        "response_completed_ns": t.response_completed_ns,
        "total_ns": total_ns,
        "pipeline": {
            "event_count": s.event_count,
            "event_bytes": s.event_bytes,
            "receive_wait_ns": s.receive_wait_duration_ns,
            "decode_ns": s.decode_duration_ns,
            "api_event_emit_ns": s.emit_duration_ns,
            "response_forward_ns": s.response_forward_duration_ns,
            "display_delta_emit_ns": s.display_delta_emit_duration_ns,
            "socket_queue_ns": s.socket_queue_duration_ns,
            "display_delta_count": s.display_delta_count,
            "display_delta_bytes": s.display_delta_bytes,
            "inter_delta_gap_max_ns": s.inter_delta_gap_max_ns,
            "inter_delta_stall_50ms_count": s.inter_delta_stall_50ms_count,
            "inter_delta_stall_100ms_count": s.inter_delta_stall_100ms_count,
            "inter_delta_stall_250ms_count": s.inter_delta_stall_250ms_count,
        }
    })
}

#[derive(Serialize)]
pub(super) struct ToolCallEvent<'a, T> {
    pub(super) call_id: &'a str,
    pub(super) tool: &'a str,
    pub(super) arguments: T,
    pub(super) model_call_index: u32,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) parent_call_id: Option<&'a str>,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub(super) truncated: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) original_bytes: Option<usize>,
}

#[derive(Serialize)]
#[serde(untagged)]
pub(super) enum ToolCallArguments<'a> {
    Raw(&'a RawValue),
    Text(&'a str),
}

#[derive(Serialize)]
pub(super) struct ToolResultEvent<'a> {
    pub(super) call_id: &'a str,
    pub(super) tool: &'a str,
    pub(super) status: &'static str,
    pub(super) duration_ns: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) started_after_ns: Option<u64>,
    #[serde(serialize_with = "serialize_event_tool_output")]
    pub(super) result: &'a ToolOutputBody,
    #[serde(serialize_with = "serialize_event_value")]
    pub(super) structured_result: &'a Value,
    #[serde(
        skip_serializing_if = "Option::is_none",
        serialize_with = "serialize_event_metadata"
    )]
    pub(super) metadata: Option<&'a RawValue>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) cell: Option<&'a nanocode_code_mode::code_mode::CodeModeCell>,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub(super) truncated: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) original_bytes: Option<usize>,
}

#[allow(clippy::struct_field_names)]
#[derive(Clone, Default, Deserialize, Serialize)]
pub(super) struct UsageTotals {
    pub(super) input_tokens: u64,
    pub(super) cached_input_tokens: u64,
    pub(super) cache_write_input_tokens: u64,
    pub(super) output_tokens: u64,
    pub(super) reasoning_output_tokens: u64,
    pub(super) total_tokens: u64,
    #[serde(skip)]
    pub(super) cost: UsageCost,
}

#[derive(Clone, Default)]
pub(super) enum UsageCost {
    #[default]
    Unreported,
    Unpriced,
    Priced {
        rate_estimated: bool,
        estimated: EstimatedUsdCost,
    },
}

impl UsageCost {
    pub(super) const fn restored(reported: bool, estimated: Option<EstimatedUsdCost>) -> Self {
        match (reported, estimated) {
            (false, _) => Self::Unreported,
            (true, None) => Self::Unpriced,
            (true, Some(estimated)) => Self::Priced {
                rate_estimated: false,
                estimated,
            },
        }
    }

    pub(super) const fn reported(&self) -> bool {
        !matches!(self, Self::Unreported)
    }

    pub(super) const fn estimated(&self) -> Option<&EstimatedUsdCost> {
        match self {
            Self::Priced { estimated, .. } => Some(estimated),
            _ => None,
        }
    }

    pub(super) fn merge(self, other: Self) -> Self {
        match (self, other) {
            (Self::Unpriced, _) | (_, Self::Unpriced) => Self::Unpriced,
            (Self::Unreported, c) | (c, Self::Unreported) => c,
            (
                Self::Priced {
                    rate_estimated: l,
                    estimated: a,
                },
                Self::Priced {
                    rate_estimated: r,
                    estimated: b,
                },
            ) => Self::Priced {
                rate_estimated: l || r,
                estimated: a.saturating_add(b),
            },
        }
    }

    pub(super) fn billing(self, service_tier: ServiceTier) -> ModelCallBilling {
        let cost = match self {
            _ if mutated(Mutation::CallBillingLost) => ModelCallCost::UsageNotReported,
            Self::Unreported => ModelCallCost::UsageNotReported,
            Self::Unpriced => ModelCallCost::Unpriced,
            Self::Priced {
                rate_estimated: true,
                estimated,
            } => ModelCallCost::EstimatedFromUsage(estimated.amount().nano_usd()),
            Self::Priced {
                rate_estimated: false,
                estimated,
            } => ModelCallCost::ReportedByProvider(estimated.amount().nano_usd()),
        };
        ModelCallBilling { service_tier, cost }
    }

    fn into_parts(self) -> (Option<EstimatedUsdCost>, CostStatus) {
        match self {
            Self::Unreported => (None, CostStatus::UsageNotReported),
            Self::Unpriced => (None, CostStatus::Unpriced),
            Self::Priced {
                rate_estimated,
                estimated,
            } => (
                Some(estimated),
                if rate_estimated {
                    CostStatus::EstimatedFromUsage
                } else {
                    CostStatus::ReportedByProvider
                },
            ),
        }
    }
}

impl UsageTotals {
    pub(super) fn add(&mut self, usage: &Usage, model: Model, tier: ServiceTier) -> UsageCost {
        self.input_tokens += usage.input_tokens;
        if let Some(d) = &usage.input_tokens_details {
            self.cached_input_tokens += d.cached_tokens;
            self.cache_write_input_tokens += d.cache_write_tokens;
        }
        self.output_tokens += usage.output_tokens;
        if let Some(d) = &usage.output_tokens_details {
            self.reasoning_output_tokens += d.reasoning_tokens;
        }
        self.total_tokens += usage.total_tokens;
        let estimate = try_estimate_for_model(usage, model, tier).or_else(|| {
            mutated(Mutation::UnpricedAsZero).then(|| estimate_for_model(usage, model, tier))
        });
        let additional = estimate.map_or(UsageCost::Unpriced, |estimated| UsageCost::Priced {
            rate_estimated: usage.provider_cost().is_none(),
            estimated,
        });
        self.cost = std::mem::take(&mut self.cost).merge(additional.clone());
        additional
    }
}

#[derive(Clone, Default, Deserialize, Serialize)]
pub(super) struct RunStats {
    pub(super) model_calls: u32,
    pub(super) steers: u32,
    pub(super) compactions: u32,
    pub(super) tool_calls: u32,
    pub(super) connection_attempts: u32,
    pub(super) websocket_reconnects: u32,
    pub(super) response_attempts: u32,
    pub(super) response_retries: u32,
    pub(super) connection_duration_ns: u64,
    pub(super) retry_backoff_duration_ns: u64,
    pub(super) model_duration_ns: u64,
    pub(super) compaction_duration_ns: u64,
    pub(super) warmup_duration_ns: u64,
    pub(super) tool_work_duration_ns: u64,
    pub(super) tool_wall_duration_ns: u64,
    pub(super) usage: UsageTotals,
    pub(super) warmup_usage: UsageTotals,
    pub(super) last_response_id: Option<String>,
    #[serde(default)]
    pub(super) hedge_input_tokens: u64,
}

impl RunStats {
    pub(super) const fn apply_transport(&mut self, d: TransportStatsDelta) {
        self.connection_attempts += d.connection_attempts;
        self.websocket_reconnects += d.websocket_reconnects;
        self.response_attempts += d.response_attempts;
        self.response_retries += d.response_retries;
        self.connection_duration_ns += d.connection_duration_ns;
        self.retry_backoff_duration_ns += d.retry_backoff_duration_ns;
    }

    pub(super) fn turn_usage(&self) -> TurnUsage {
        let (estimated_cost, cost_status) = self
            .usage
            .cost
            .clone()
            .merge(self.warmup_usage.cost.clone())
            .into_parts();
        let (u, w) = (&self.usage, &self.warmup_usage);
        TurnUsage::from_reported(crate::usage::ReportedTurnUsage {
            input_tokens: u.input_tokens + w.input_tokens,
            cached_input_tokens: u.cached_input_tokens + w.cached_input_tokens,
            cache_write_input_tokens: u.cache_write_input_tokens + w.cache_write_input_tokens,
            output_tokens: u.output_tokens + w.output_tokens,
            reasoning_output_tokens: u.reasoning_output_tokens + w.reasoning_output_tokens,
            total_tokens: u.total_tokens + w.total_tokens,
            estimated_cost,
            cost_status,
        })
        .with_hedge_input_tokens(self.hedge_input_tokens)
    }
}

pub(super) fn terminal_payload<'a>(
    (status, failure): (&'static str, Option<RunFailure>),
    elapsed: Duration,
    config: &'a ModelConfig,
    model: Model,
    thinking: Thinking,
    stats: &'a RunStats,
    usage: &'a TurnUsage,
) -> TerminalPayload<'a> {
    TerminalPayload {
        status,
        failure,
        model: model.as_str(),
        reasoning_mode: config.reasoning_mode.as_str(),
        effort: thinking.as_str(),
        transport: config.responses_transport.as_str(),
        orchestration: ModelConfig::orchestration(),
        duration_ms: u64::try_from(elapsed.as_millis()).unwrap_or(u64::MAX),
        duration_ns: duration_ns(elapsed),
        stats,
        estimated_cost: usage.estimated_cost(),
        cost_usd: usage.estimated_cost().map(|c| c.amount().as_f64()),
        cost_status: usage.cost_status(),
    }
}

#[derive(Serialize)]
pub(super) struct TerminalPayload<'a> {
    status: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    failure: Option<RunFailure>,
    model: &'a str,
    reasoning_mode: &'static str,
    effort: &'static str,
    transport: &'static str,
    orchestration: &'static str,
    duration_ms: u64,
    duration_ns: u64,
    #[serde(flatten)]
    stats: &'a RunStats,
    #[serde(skip_serializing_if = "Option::is_none")]
    estimated_cost: Option<&'a EstimatedUsdCost>,
    cost_usd: Option<f64>,
    cost_status: CostStatus,
}

pub(super) fn elapsed_ns(started_at: Instant) -> u64 {
    duration_ns(started_at.elapsed())
}

fn duration_ns(d: Duration) -> u64 {
    u64::try_from(d.as_nanos()).unwrap_or(u64::MAX)
}

pub(super) fn display_endpoint(endpoint: &str) -> &str {
    endpoint.split_once('?').map_or(endpoint, |(base, _)| base)
}

fn redact_base64_data_url(url: &str) -> Option<(String, usize)> {
    let rest = url
        .get(..5)
        .filter(|p| p.eq_ignore_ascii_case("data:"))
        .map(|_| &url[5..])?;
    let marker = rest
        .as_bytes()
        .windows(8)
        .position(|w| w.eq_ignore_ascii_case(b";base64,"))?;
    let len = rest.len() - marker - 8;
    (len > 256).then(|| {
        (
            format!(
                "data:{};base64,[omitted base64: {len} bytes]",
                &rest[..marker]
            ),
            len,
        )
    })
}

fn base64_source_len(obj: &serde_json::Map<String, Value>) -> Option<usize> {
    (obj.get("type").and_then(Value::as_str) == Some("image"))
        .then(|| obj.get("source").and_then(Value::as_object))
        .flatten()
        .filter(|s| s.get("type").and_then(Value::as_str) == Some("base64"))
        .and_then(|s| s.get("data").and_then(Value::as_str).map(str::len))
        .filter(|len| *len > 256)
}

fn needs_sanitization(value: &Value) -> bool {
    match value {
        Value::Array(items) => items.iter().any(needs_sanitization),
        Value::Object(obj) => {
            base64_source_len(obj).is_some()
                || obj
                    .get("image_url")
                    .and_then(Value::as_str)
                    .and_then(redact_base64_data_url)
                    .is_some()
                || obj.values().any(needs_sanitization)
        }
        _ => false,
    }
}

fn sanitize_in_place(value: &mut Value) -> bool {
    match value {
        Value::Array(items) => items
            .iter_mut()
            .fold(false, |acc, i| acc | sanitize_in_place(i)),
        Value::Object(obj) => {
            let mut changed = false;
            if let Some(len) = base64_source_len(obj)
                && let Some(src) = obj.get_mut("source").and_then(Value::as_object_mut)
            {
                src.insert(
                    "data".into(),
                    Value::String(format!("[omitted base64: {len} bytes]")),
                );
                src.insert("encoded_bytes".into(), Value::from(len));
                changed = true;
            }
            if let Some((redacted, len)) = obj
                .get("image_url")
                .and_then(Value::as_str)
                .and_then(redact_base64_data_url)
            {
                obj.insert("image_url".into(), Value::String(redacted));
                obj.insert("encoded_bytes".into(), Value::from(len));
                changed = true;
            }
            for (k, child) in obj.iter_mut() {
                if k != "image_url" {
                    changed |= sanitize_in_place(child);
                }
            }
            changed
        }
        _ => false,
    }
}

fn serialize_event_tool_output<S: Serializer>(
    output: &&ToolOutputBody,
    serializer: S,
) -> Result<S::Ok, S::Error> {
    match *output {
        ToolOutputBody::Text(text) => text.serialize(serializer),
        ToolOutputBody::Content(items) => {
            let mut seq = serializer.serialize_seq(Some(items.len()))?;
            for item in items {
                if let ToolOutputContent::InputImage { image_url, detail } = item
                    && let Some((redacted, encoded_bytes)) = redact_base64_data_url(image_url)
                {
                    seq.serialize_element(&json!({
                        "type": "input_image",
                        "image_url": redacted,
                        "detail": detail,
                        "encoded_bytes": encoded_bytes,
                    }))?;
                } else {
                    seq.serialize_element(item)?;
                }
            }
            seq.end()
        }
    }
}

fn serialize_event_value<S: Serializer>(value: &&Value, serializer: S) -> Result<S::Ok, S::Error> {
    if needs_sanitization(value) {
        let mut sanitized = (*value).clone();
        sanitize_in_place(&mut sanitized);
        sanitized.serialize(serializer)
    } else {
        value.serialize(serializer)
    }
}

fn serialize_event_metadata<S: Serializer>(
    metadata: &Option<&RawValue>,
    serializer: S,
) -> Result<S::Ok, S::Error> {
    match metadata {
        None => serializer.serialize_none(),
        Some(raw) => {
            if raw.get().len() > 256
                && raw
                    .get()
                    .as_bytes()
                    .windows(8)
                    .any(|w| w.eq_ignore_ascii_case(b";base64,"))
                && let Ok(mut value) = serde_json::from_str::<Value>(raw.get())
                && sanitize_in_place(&mut value)
            {
                return value.serialize(serializer);
            }
            raw.serialize(serializer)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use nanocode_agent_core::input::ImageDetail;
    use serde_json::value::to_raw_value;

    #[test]
    fn tool_result_event_redacts_large_input_image_in_top_level_and_nested_results() {
        let large_url = format!("data:image/png;base64,{}", "C".repeat(765_000));
        let small_url = "data:image/png;base64,iVBORw0KGgo=".to_owned();
        let remote_url = "https://example.com/screen.png".to_owned();
        let output = ToolOutputBody::Content(vec![
            ToolOutputContent::InputText {
                text: "screenshot".into(),
            },
            ToolOutputContent::InputImage {
                image_url: large_url.clone(),
                detail: ImageDetail::Auto,
            },
            ToolOutputContent::InputImage {
                image_url: small_url.clone(),
                detail: ImageDetail::Low,
            },
            ToolOutputContent::InputImage {
                image_url: remote_url.clone(),
                detail: ImageDetail::High,
            },
        ]);
        let structured = json!({
            "image_url": large_url,
            "content": [{"type": "input_image", "image_url": large_url, "detail": "auto"}],
        });
        let raw_meta = to_raw_value(&json!({
            "_nanocode_code": {"calls": [{"output": [{"type": "input_image", "image_url": large_url, "detail": "auto"}]}]}
        }))
        .unwrap();
        let expected = "data:image/png;base64,[omitted base64: 765000 bytes]";

        let top_val = serde_json::to_value(&ToolResultEvent {
            call_id: "call_1",
            tool: "exec",
            status: "completed",
            duration_ns: 42,
            started_after_ns: None,
            result: &output,
            structured_result: &structured,
            metadata: Some(raw_meta.as_ref()),
            cell: None,
            truncated: false,
            original_bytes: None,
        })
        .unwrap();
        let top_str = serde_json::to_string(&top_val).unwrap();
        assert!(top_str.len() < 2048, "got {} bytes", top_str.len());
        assert!(!top_str.contains("CCCCCCCCCCCC"));
        assert_eq!(top_val["result"][1]["image_url"], expected);
        assert_eq!(top_val["result"][1]["encoded_bytes"], 765_000);
        assert_eq!(top_val["result"][2]["image_url"], small_url);
        assert!(top_val["result"][2].get("encoded_bytes").is_none());
        assert_eq!(top_val["result"][3]["image_url"], remote_url);
        assert!(top_val["result"][3].get("encoded_bytes").is_none());
        assert_eq!(top_val["structured_result"]["image_url"], expected);
        assert_eq!(top_val["structured_result"]["encoded_bytes"], 765_000);
        assert_eq!(
            top_val["structured_result"]["content"][0]["image_url"],
            expected
        );
        assert_eq!(
            top_val["metadata"]["_nanocode_code"]["calls"][0]["output"][0]["image_url"],
            expected
        );

        let nested_val = serde_json::to_value(&ToolResultEvent {
            call_id: "call_1/nested_1",
            tool: "Read",
            status: "completed",
            duration_ns: 10,
            started_after_ns: Some(2),
            result: &output,
            structured_result: &structured,
            metadata: None,
            cell: None,
            truncated: true,
            original_bytes: Some(765_100),
        })
        .unwrap();
        let nested_str = serde_json::to_string(&nested_val).unwrap();
        assert!(nested_str.len() < 2048, "got {} bytes", nested_str.len());
        assert!(!nested_str.contains("CCCCCCCCCCCC"));
        assert_eq!(nested_val["result"][1]["image_url"], expected);
        assert_eq!(nested_val["result"][1]["encoded_bytes"], 765_000);
        let ToolOutputBody::Content(items) = &output else {
            unreachable!()
        };
        let ToolOutputContent::InputImage { image_url, .. } = &items[1] else {
            unreachable!()
        };
        assert_eq!(*image_url, large_url);
    }
}
