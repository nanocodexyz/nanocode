use super::telemetry::CallTiming;
use crate::{CacheTtl, StopReason, ToolResultContent};
use nanocode_agent_core::events::{ModelCallContextWindow, RunFailure};
use nanocode_agent_core::{
    CostStatus, EstimatedUsdCost, TurnUsage, hedge::HedgeOutcome, input::PromptInput,
};
use nanocode_types::{events::ModelCallBilling, preview};
use serde::Serialize;
use serde_json::{Map, Value, json};
use std::borrow::Cow;

#[derive(Serialize)]
pub(super) struct InTurn<'a, T> {
    #[serde(flatten)]
    pub(super) payload: T,
    pub(super) turn_id: &'a str,
}
#[derive(Serialize)]
pub(super) struct InputAccepted<'a> {
    pub(super) session_id: &'a str,
    pub(super) turn_id: &'a str,
    pub(super) item_id: String,
    pub(super) kind: &'static str,
    pub(super) request_id: Option<&'a str>,
    pub(super) input: &'a PromptInput,
}
#[derive(Serialize)]
pub(super) struct RunStarted<'a> {
    pub(super) mode: &'static str,
    pub(super) model: &'a str,
    pub(super) reasoning_mode: &'a str,
    pub(super) effort: &'a str,
    pub(super) transport: &'static str,
    pub(super) orchestration: &'static str,
    pub(super) websocket_url: &'static str,
    pub(super) workspace: &'a str,
    pub(super) instruction_bytes: usize,
}
#[derive(Serialize)]
pub(super) struct RunFinished<'a> {
    pub(super) status: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) failure: Option<RunFailure>,
    pub(super) model: &'a str,
    pub(super) reasoning_mode: &'a str,
    pub(super) effort: &'a str,
    pub(super) transport: &'static str,
    pub(super) orchestration: &'static str,
    pub(super) duration_ms: u64,
    pub(super) duration_ns: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) usage: Option<&'a TurnUsage>,
    pub(super) estimated_cost: Option<&'a EstimatedUsdCost>,
    pub(super) cost_usd: Option<f64>,
    pub(super) cost_status: CostStatus,
}
#[derive(Serialize)]
pub(super) struct ModelCallStarted<'a> {
    pub(super) call_index: u32,
    pub(super) model: &'a str,
    pub(super) context_window: ModelCallContextWindow,
    pub(super) reasoning_mode: &'a str,
    pub(super) effort: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) cache_ttl: Option<CacheTtl>,
}
#[derive(Serialize)]
pub(super) struct ModelCallCompleted<'a> {
    pub(super) call_index: u32,
    pub(super) model: &'a str,
    pub(super) response_id: &'a str,
    pub(super) attempt: u32,
    pub(super) connection_generation: u32,
    pub(super) status: StopReason,
    pub(super) duration_ns: u64,
    pub(super) time_to_first_event_ns: u64,
    pub(super) time_to_first_output_ns: Option<u64>,
    pub(super) time_to_dispatch_ns: Option<u64>,
    pub(super) tool_calls: usize,
    pub(super) usage: ModelCallUsage,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) billing: Option<ModelCallBilling>,
    pub(super) speed: &'static str,
    pub(super) timing: CallTiming,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) message_thread: Option<MessageThread>,
    #[serde(skip_serializing_if = "HedgeOutcome::unneeded")]
    pub(super) hedge: HedgeOutcome,
    #[serde(skip_serializing_if = "<[_]>::is_empty")]
    pub(super) tool_results: &'a [String],
}
#[derive(Serialize)]
pub(super) struct ModelCallUsage {
    pub(super) input_tokens: u64,
    pub(super) input_tokens_details: InputTokensDetails,
    pub(super) output_tokens: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) output_tokens_details: Option<OutputTokensDetails>,
    pub(super) total_tokens: u64,
}
#[derive(Serialize)]
pub(super) struct OutputTokensDetails {
    pub(super) reasoning_tokens: u64,
}
#[derive(Serialize)]
pub(super) struct InputTokensDetails {
    pub(super) cached_tokens: u64,
    pub(super) cache_write_tokens: u64,
}
#[derive(Serialize)]
pub(super) struct MessageThread {
    pub(super) mode: &'static str,
    pub(super) create_reason: Option<&'static str>,
}
#[derive(Serialize)]
pub(super) struct AssistantMessage<'a> {
    pub(super) model_call_index: u32,
    pub(super) item_id: &'a str,
    pub(super) phase: Option<&'a str>,
    pub(super) text: &'a str,
    pub(super) citations: &'a [Value],
}
#[derive(Serialize)]
pub(super) struct Call<'a> {
    pub(super) call_id: &'a str,
    pub(super) tool: &'a str,
    pub(super) status: &'static str,
    pub(super) duration_ns: u64,
}
#[derive(Serialize)]
pub(super) struct ToolCall<'a> {
    pub(super) call_id: &'a str,
    pub(super) tool: &'a str,
    pub(super) arguments: Cow<'a, Value>,
    pub(super) model_call_index: u32,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) parent_call_id: Option<&'a Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) truncated: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) original_bytes: Option<usize>,
}
impl<'a> ToolCall<'a> {
    pub(super) fn nested(
        call_id: &'a str,
        tool: &'a str,
        input: Option<&'a Value>,
        model_call_index: u32,
        parent: &'a Value,
    ) -> Self {
        let (arguments, original_bytes) = match input.map(|v| (v, preview::shortened(v))) {
            Some((_, Some((s, n)))) => (Cow::Owned(s), Some(n)),
            Some((v, None)) => (Cow::Borrowed(v), None),
            None => (Cow::Owned(Value::Null), None),
        };
        let (parent_call_id, truncated) = (Some(parent), original_bytes.map(|_| true));
        Self {
            call_id,
            tool,
            arguments,
            model_call_index,
            parent_call_id,
            truncated,
            original_bytes,
        }
    }
}

pub(super) fn spliced_arguments() -> Value {
    Value::String("\0nanocode:spliced\0".into())
}
pub(super) const fn spliced_placeholder() -> &'static str {
    r#""\u0000nanocode:spliced\u0000""#
}
fn sf<'a>(m: &'a Map<String, Value>, k: &str) -> Option<&'a str> {
    m.get(k).and_then(Value::as_str)
}
fn redact_url(url: &str) -> Option<(String, usize)> {
    let (h, r) = url.split_at_checked(5)?;
    let w = h
        .eq_ignore_ascii_case("data:")
        .then(|| r.as_bytes().windows(8))?;
    let at = w
        .into_iter()
        .position(|x| x.eq_ignore_ascii_case(b";base64,"))?;
    let (m, n) = (&r[..at], r.len() - at - 8);
    (n > 256).then(|| (format!("data:{m};base64,[omitted base64: {n} bytes]"), n))
}
fn san<'a>(value: &'a Value) -> Cow<'a, Value> {
    match value {
        Value::Array(items) => {
            let mut out: Option<Vec<Value>> = None;
            for (i, item) in items.iter().enumerate() {
                if let Cow::Owned(v) = san(item) {
                    out.get_or_insert_with(|| items.clone())[i] = v;
                }
            }
            out.map_or(Cow::Borrowed(value), |v| Cow::Owned(Value::Array(v)))
        }
        Value::Object(obj) => {
            let mut out: Option<Map<String, Value>> = None;
            for (k, v) in obj {
                if k != "image_url"
                    && let Cow::Owned(v) = san(v)
                {
                    out.get_or_insert_with(|| obj.clone()).insert(k.clone(), v);
                }
            }
            if sf(obj, "type") == Some("image")
                && let Some(src) = obj.get("source").and_then(Value::as_object)
                && sf(src, "type") == Some("base64")
                && let Some(n) = sf(src, "data").map(str::len).filter(|&n| n > 256)
                && let Some(s) = out.get_or_insert_with(|| obj.clone())["source"].as_object_mut()
            {
                s.insert("data".into(), format!("[omitted base64: {n} bytes]").into());
                s.insert("encoded_bytes".into(), n.into());
            }
            if let Some((u, n)) = sf(obj, "image_url").and_then(redact_url) {
                let m = out.get_or_insert_with(|| obj.clone());
                m.insert("image_url".into(), u.into());
                m.insert("encoded_bytes".into(), n.into());
            }
            out.map_or(Cow::Borrowed(value), |m| Cow::Owned(Value::Object(m)))
        }
        _ => Cow::Borrowed(value),
    }
}
pub(super) fn sanitize_event_blocks(blocks: &[Value]) -> Vec<Value> {
    blocks.iter().map(|b| san(b).into_owned()).collect()
}
fn event_metadata<'a>(value: Option<&'a Value>) -> Cow<'a, Value> {
    if let Some(val @ Value::Object(obj)) = value
        && let Some(code) = obj.get("_nanocode_code")
    {
        let Some(calls) = code.get("calls").and_then(Value::as_array) else {
            return Cow::Borrowed(val);
        };
        let mut out = obj.clone();
        let (o, r) = (code.get("origin_call_id"), code.get("running"));
        let s = json!({"origin_call_id": o, "nested_call_count": calls.len(), "running": r});
        out.insert("_nanocode_code".into(), s);
        return Cow::Owned(Value::Object(out));
    }
    match value {
        Some(v) if preview::encoded_len(v) <= preview::RESULT_BYTES => san(v),
        _ => Cow::Owned(Value::Null),
    }
}
fn elen(v: Option<&Value>) -> usize {
    v.map_or(0, preview::encoded_len)
}
fn image_ref(v: Option<&Value>) -> Value {
    san(&v.map_or(Value::Null, preview::image_reference)).into_owned()
}
fn or_null<'a>(v: Option<Cow<'a, Value>>) -> Cow<'a, Value> {
    v.unwrap_or(Cow::Owned(Value::Null))
}

#[derive(Serialize)]
#[serde(rename_all = "snake_case")]
enum Shown<'a> {
    Text(&'a str),
    ContentBlocks(Vec<Value>),
}
#[derive(Serialize)]
pub(super) struct ToolResult<'a> {
    #[serde(skip_serializing_if = "Option::is_none")]
    truncated: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    original_bytes: Option<usize>,
    result: Shown<'a>,
    structured_result: Cow<'a, Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    structured_result_truncated: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    structured_result_bytes: Option<usize>,
    metadata: Cow<'a, Value>,
    #[serde(flatten)]
    call: Call<'a>,
    started_after_ns: Option<u64>,
}
impl<'a> ToolResult<'a> {
    pub(super) fn new(
        call: Call<'a>,
        content: &'a ToolResultContent,
        original_bytes: Option<usize>,
        code_truncated: bool,
        sr: Option<&'a Value>,
        meta: Option<&'a Value>,
    ) -> Self {
        let s = sr.map(san);
        let len = elen(s.as_deref());
        let large = len > preview::RESULT_BYTES;
        let result = match content {
            ToolResultContent::Text(t) => Shown::Text(t),
            ToolResultContent::Blocks(b) => Shown::ContentBlocks(sanitize_event_blocks(b)),
        };
        Self {
            truncated: (original_bytes.is_some() || code_truncated).then_some(true),
            original_bytes,
            result,
            structured_result: if large {
                Cow::Owned(image_ref(sr))
            } else {
                or_null(s)
            },
            structured_result_truncated: large.then_some(true),
            structured_result_bytes: large.then_some(len),
            metadata: event_metadata(meta),
            call,
            started_after_ns: None,
        }
    }
}

#[derive(Serialize)]
#[serde(transparent)]
pub(super) struct NestedToolResult<'a>(Value, #[serde(skip)] std::marker::PhantomData<&'a ()>);
impl<'a> NestedToolResult<'a> {
    pub(super) fn new(call_id: &'a str, tool: &'a str, call: &'a Value, parent: &'a Value) -> Self {
        let (sr, out) = (call.get("structured_result"), call.get("output"));
        let (referenced, host_trunc) = (
            call["output_from_structured"] == true,
            call["event_truncated"] == true,
        );
        let dup = referenced
            || sr.is_some_and(|v| {
                out.and_then(Value::as_str).is_some_and(|t| {
                    t.len() == elen(Some(v))
                        && serde_json::from_str::<Value>(t).ok().as_ref() == Some(v)
                })
            });
        let s_sr = sr.map(san);
        let s_out = match &s_sr {
            Some(v) if referenced || (dup && matches!(v, Cow::Owned(_))) => {
                Some(Cow::Owned(v.to_string().into()))
            }
            _ => out.map(san),
        };
        let s_meta = call.get("metadata").map(san);
        let size = elen(s_out.as_deref())
            + usize::from(!dup) * elen(s_sr.as_deref())
            + elen(s_meta.as_deref());
        let whole = host_trunc || size <= preview::RESULT_BYTES;
        let text = if whole {
            or_null(s_out)
        } else {
            let raw = match s_out.as_deref() {
                Some(Value::String(t)) => Cow::Borrowed(t.as_str()),
                Some(v) if !v.is_null() => Cow::Owned(v.to_string()),
                _ => Cow::Owned(s_sr.as_deref().map_or_else(String::new, Value::to_string)),
            };
            Cow::Owned(preview::utf8_prefix(&raw, preview::PREVIEW_BYTES).into())
        };
        let meta = s_meta.filter(|m| whole || elen(Some(m)) <= preview::METADATA_BYTES);
        let status = ["failed", "completed"][usize::from(call["success"] == true)];
        let sr_val = if whole {
            or_null(s_sr)
        } else {
            Cow::Owned(image_ref(sr))
        };
        let mut obj = json!({
            "result": {"text": text}, "structured_result": sr_val, "metadata": meta,
            "call_id": call_id, "tool": tool, "status": status,
            "duration_ns": call.get("duration_ns"), "started_after_ns": call.get("started_after_ns"),
            "parent_call_id": parent,
        });
        if host_trunc || !whole {
            let orig = call
                .get("event_original_bytes")
                .cloned()
                .unwrap_or(Value::Null);
            obj["truncated"] = Value::Bool(true);
            obj["original_bytes"] = if host_trunc { orig } else { Value::from(size) };
        }
        Self(obj, std::marker::PhantomData)
    }
}
