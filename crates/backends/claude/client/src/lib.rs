#[cfg(all(target_family = "wasm", not(target_os = "unknown")))]
compile_error!(
    "nanocode-backend-claude-client supports native targets and hosted wasm*-unknown-unknown targets; WASI is not yet supported"
);

use nanocode_agent_types::{ClaudeTokens, EstimatedUsdCost, ServiceTier, UsdAmount};
use nanocode_bytes::Bytes;
use nanocode_digest::{Blake3, Hash};
use nanocode_http::types::{
    HeaderMap, HeaderValue, StatusCode,
    header::{AUTHORIZATION, CONTENT_TYPE, RETRY_AFTER},
};
use nanocode_sync::{SharedStr, Stream, StreamExt, stream};
use nanocode_types_core::events::{RunFailure, RunFailureKind};
use serde::{Deserialize, Serialize};
use serde_json::{self as json, Value, value::RawValue};
use std::{
    borrow::Cow,
    collections::BTreeMap,
    fmt,
    future::Future,
    ops::Range,
    pin::Pin,
    sync::{
        Arc, OnceLock,
        atomic::{AtomicBool, Ordering},
    },
    task::{Context, Poll, Waker},
    time::Duration,
};
mod admission;
mod auth;
#[cfg(not(target_family = "wasm"))]
mod claude_code;
#[cfg(not(target_family = "wasm"))]
mod federation;
#[cfg(not(target_family = "wasm"))]
mod home;
pub mod openai_responses;
mod root_region;
pub mod sim;
pub mod subscription;
#[doc(hidden)]
pub mod subscription_wire;
pub mod thread;
pub mod transport;
mod wire_cache;
mod wire_plan;
pub use auth::{
    ClaudeAccessToken, ClaudeAuthOrKey, ClaudeAuthPool, ClaudeFall, ClaudeTokenSource,
    RefreshingClaudeAuth,
};
#[cfg(not(target_family = "wasm"))]
pub use federation::{ClaudeIdentityTokenSource, ClaudeTokenCache, ClaudeWorkloadIdentity};
#[cfg(not(target_family = "wasm"))]
pub use home::ClaudeHomeLogin;
pub use openai_responses::is_openai_model;
pub use root_region::{RegionError, RootRegion, checksum as root_region_checksum};
pub use subscription_wire::{SessionDigest, SubscriptionIdentity};
pub use thread::{
    CreateReason, MESSAGE_THREADS_BETA, MessageThread, THREAD_IDLE_EXPIRY, ThreadErrorCode,
    ThreadMode, ThreadParam, ThreadRecovery, ThreadTurn,
};
use transport::{
    HttpClient, HttpError, HttpResponse,
    layer::{self, BodyChunks, BodyPart, BodyParts, BodySource, RequestBody, retry},
};
pub use wire_cache::{ExternalChunk, WireBodySection, WireCache, WireChunkStore, WireStamp};
pub use wire_plan::{Hold, PlannedMessage, RecordBatch, RecordSource, Splice, spliced};
pub const ANTHROPIC_MESSAGES_URL: &str = "https://api.anthropic.com/v1/messages";
pub const ANTHROPIC_SUBSCRIPTION_MESSAGES_URL: &str =
    "https://api.anthropic.com/v1/messages?beta=true";
pub const ANTHROPIC_VERSION: &str = "2023-06-01";
pub const HEDGE_HEADER: &str = "x-nanocode-hedge";
#[cfg(not(target_family = "wasm"))]
pub const MESSAGES_CONNECT_TIMEOUT: Duration = Duration::from_secs(30);
pub const MESSAGES_STREAM_IDLE_TIMEOUT: Duration = Duration::from_secs(300);
pub const MESSAGES_HEAD_TIMEOUT: Duration = Duration::from_secs(600);
pub const ASYNC_WAIT_TOOL_TYPE: &str = "wait_20261101";
pub const ASYNC_WAIT_TOOL_NAME: &str = "wait";
pub const LAYOUT_BYTES: usize = 6;
const FAST_MODE_BETA: &str = "fast-mode-2026-02-01";
const THINKING_BINDING_BETA: &str = "thinking-binding-controls-2026-08-01";
const EFFORT_UPDATES_BETA: &str = "per-turn-control-2026-07-01";
const COMPACTION_BETA: &str = "compact-2026-09-04";
const INLINE_TOOLS_BETA: &str = "inline-tools-2026-09-15";
const STRUCTURED_OUTPUTS_BETA: &str = "structured-outputs-2025-12-15";
const TOOL_RESULT_STATUS: &str = "status";
const FIRST_PARTY_HOST: &str = "api.anthropic.com";
const GZIP_MIN_BODY_BYTES: usize = 4096;
const MAX_SSE_FRAME_BYTES: usize = 32 * 1024 * 1024;
const BODY_PIECE: usize = 16 * 1024;
const RAW_VALUE_TOKEN: &str = "$serde_json::private::RawValue";
const INVALID_JSON_MESSAGES: [&str; 2] = [
    "The request body is not valid JSON",
    "Failed to parse request: could not parse request body as JSON",
];
const TRANSIENT_PAYMENT_PROBLEMS: [&str; 3] = [
    "/reference#description/payment-failed",
    "https://paymentauth.org/problems/verification-failed",
    "https://paymentauth.org/problems/session/delta-too-small",
];
type Res<T> = Result<T, ClaudeError>;
fn proto(msg: impl Into<String>) -> ClaudeError {
    ClaudeError::Protocol(msg.into())
}

#[derive(Debug)]
pub enum ClaudeError {
    Http {
        status: u16,
        body: String,
        retry_after: Option<Duration>,
        should_retry: Option<bool>,
    },
    Transport(HttpError),
    Json(serde_json::Error),
    StreamError {
        kind: String,
        message: String,
    },
    Protocol(String),
    IncompleteStream,
    AuthUnavailable(ClaudeAuthUnavailable),
}

impl fmt::Display for ClaudeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Http { status, body, .. } => write!(f, "Messages HTTP {status}: {body}"),
            Self::Transport(v) => write!(f, "Messages transport: {v}"),
            Self::Json(v) => write!(f, "Messages JSON: {v}"),
            Self::StreamError { kind, message } => {
                write!(f, "Messages stream error {kind}: {message}")
            }
            Self::Protocol(v) => write!(f, "Messages protocol: {v}"),
            Self::IncompleteStream => f.write_str("Messages stream ended before message_stop"),
            Self::AuthUnavailable(v) => fmt::Display::fmt(v, f),
        }
    }
}
impl std::error::Error for ClaudeError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Transport(v) => Some(v),
            Self::Json(v) => Some(v),
            Self::AuthUnavailable(v) => std::error::Error::source(v),
            _ => None,
        }
    }
}
impl From<HttpError> for ClaudeError {
    fn from(s: HttpError) -> Self {
        Self::Transport(s)
    }
}
impl From<serde_json::Error> for ClaudeError {
    fn from(s: serde_json::Error) -> Self {
        Self::Json(s)
    }
}
impl From<ClaudeAuthUnavailable> for ClaudeError {
    fn from(s: ClaudeAuthUnavailable) -> Self {
        Self::AuthUnavailable(s)
    }
}

impl ClaudeError {
    #[doc(hidden)]
    pub fn is_throttled(&self) -> bool {
        match self {
            Self::Http { status, .. } => matches!(status, 429 | 529),
            Self::StreamError { kind, .. } => {
                matches!(kind.as_str(), "rate_limit_error" | "overloaded_error")
            }
            _ => false,
        }
    }
    #[doc(hidden)]
    pub fn is_transient(&self) -> bool {
        match self {
            Self::Http {
                status,
                body,
                should_retry,
                ..
            } => should_retry.unwrap_or_else(|| {
                (retry::retryable_status_with_body(*status, body)
                    || (*status == 402 && transient_payment(body)))
                    && !upstream_rejected(body)
            }),
            Self::Transport(e) => transport::is_transient(e),
            Self::StreamError { kind, message } => {
                matches!(
                    kind.as_str(),
                    "overloaded_error" | "api_error" | "rate_limit_error" | "timeout_error"
                ) && !upstream_client_error(message)
            }
            Self::IncompleteStream => true,
            _ => false,
        }
    }
}
impl nanocode_agent_types::BackendFailure for ClaudeError {
    fn run_failure(&self) -> RunFailure {
        use RunFailureKind as K;
        let ctx_err = |body: &str| {
            json::from_str::<Value>(body).is_ok_and(|j| {
                let e = &j["error"];
                e["code"] == "context_length_exceeded"
                    || e["type"] == "context_length_exceeded"
                    || e["message"]
                        .as_str()
                        .is_some_and(|s| s.starts_with("prompt is too long"))
            })
        };
        let kind = match self {
            Self::Http {
                status: 400 | 413,
                body,
                ..
            } if ctx_err(body) => K::ContextWindowExceeded,
            Self::Http { status, .. } => K::from_http_status(*status),
            Self::AuthUnavailable(_) => K::Auth,
            Self::Transport(HttpError::Transport { timeout: true, .. }) => K::Timeout,
            Self::Transport(HttpError::Interrupted { .. }) => K::Interrupted,
            Self::Transport(_) | Self::IncompleteStream => K::Transport,
            Self::StreamError { kind, message } => match kind.as_str() {
                "context_length_exceeded" => K::ContextWindowExceeded,
                "invalid_request_error" if message.starts_with("prompt is too long") => {
                    K::ContextWindowExceeded
                }
                "rate_limit_error" => K::RateLimit,
                "overloaded_error" => K::ServiceUnavailable,
                "authentication_error" | "permission_error" => K::Auth,
                "timeout_error" => K::Timeout,
                "invalid_request_error" => K::RequestRejected,
                _ => K::Provider,
            },
            Self::Json(_) | Self::Protocol(_) => K::Provider,
        };
        let delay = match self {
            Self::Http { retry_after, .. } => *retry_after,
            _ => None,
        };
        RunFailure::provider(kind, self.retryable(), delay)
    }
    fn retryable(&self) -> bool {
        self.is_transient()
            && !matches!(
                self,
                Self::Http {
                    status: 402,
                    should_retry: None,
                    ..
                }
            )
    }
    fn rejected(&self) -> bool {
        !self.retryable()
            && match self {
                Self::Http { status, .. } => {
                    (400..500).contains(status) && !matches!(status, 408 | 409 | 425 | 429)
                }
                Self::StreamError { kind, .. } => kind == "invalid_request_error",
                _ => false,
            }
    }
    fn as_any(&self) -> &dyn std::any::Any {
        self
    }
}
pub(crate) fn retry_after(headers: &HeaderMap) -> Option<Duration> {
    if let Some(delay) = retry::retry_after_ms(headers) {
        return Some(delay);
    }
    let val = headers.get(RETRY_AFTER)?.to_str().ok()?.trim();
    if !val.is_empty() && val.bytes().all(|b| b.is_ascii_digit()) {
        return Some(Duration::from_secs(val.parse().unwrap_or(u64::MAX)));
    }
    let deadline = nanocode_platform::parse_http_date(val)
        .ok()?
        .duration_since(std::time::UNIX_EPOCH)
        .ok()?;
    let now = nanocode_platform::system_time()
        .duration_since(nanocode_platform::UNIX_EPOCH)
        .ok()?;
    Some(deadline.saturating_sub(now))
}
fn transient_payment(body: &str) -> bool {
    json::from_str::<Value>(body).is_ok_and(|v| {
        v["type"]
            .as_str()
            .is_some_and(|k| TRANSIENT_PAYMENT_PROBLEMS.contains(&k))
    })
}
fn upstream_rejected(body: &str) -> bool {
    json::from_str::<Value>(body).is_ok_and(|v| {
        [&v["detail"], &v["error"]["message"]]
            .into_iter()
            .filter_map(Value::as_str)
            .any(upstream_client_error)
    })
}
fn upstream_client_error(detail: &str) -> bool {
    detail
        .split_once(": ")
        .filter(|(c, _)| !c.is_empty() && c.bytes().all(|b| b.is_ascii_digit()))
        .and_then(|(_, u)| json::from_str::<Value>(u).ok())
        .and_then(|u| u16::try_from(u["code"].as_u64()?).ok())
        .is_some_and(|c| (400..=499).contains(&c) && !retry::retryable_status(c))
}
fn rejects_gzip(status: u16, from_anthropic: bool, body: &str) -> bool {
    matches!(status, 400 | 403 | 415)
        && !retry::is_cloudflare_waf_html(body)
        && (!from_anthropic || (status == 400 && invalid_json(body)))
}
fn invalid_json(body: &str) -> bool {
    let Ok(v) = json::from_str::<Value>(body) else {
        return bad_json(body.trim_end());
    };
    if v["type"] == "error"
        && let Some(msg) = v["error"]["message"].as_str()
    {
        return INVALID_JSON_MESSAGES.iter().any(|p| msg.starts_with(p));
    }
    v["reason"] == "bad_json" && v["error"].as_str().is_some_and(bad_json)
}
fn bad_json(text: &str) -> bool {
    text.strip_prefix("bad json: ").is_some_and(|d| {
        d.starts_with("invalid character ")
            || matches!(d, "unexpected EOF" | "unexpected end of JSON input" | "EOF")
    })
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Role {
    User,
    Assistant,
    System,
}

#[derive(Clone)]
pub struct RawInput(Repr);
#[derive(Clone)]
enum Repr {
    Owned(Arc<Box<RawValue>>),
    Shared(SharedStr),
}
impl RawInput {
    fn owned(raw: Box<RawValue>) -> Self {
        Self(Repr::Owned(Arc::new(raw)))
    }
    pub fn get(&self) -> &str {
        match &self.0 {
            Repr::Owned(r) => r.get(),
            Repr::Shared(s) => s.as_str(),
        }
    }
    pub fn to_value(&self) -> Value {
        json::from_str(self.get()).unwrap_or(Value::Null)
    }
    pub fn from_value(v: &Value) -> Self {
        let s = json::to_string(v).expect("a Value serializes to JSON");
        Self::owned(RawValue::from_string(s).expect("valid JSON"))
    }
    pub fn from_string(s: String) -> Result<Self, json::Error> {
        RawValue::from_string(s).map(Self::owned)
    }
    pub fn shared(shared: SharedStr) -> Result<Self, json::Error> {
        json::from_str::<&RawValue>(shared.as_str())?;
        Ok(Self(Repr::Shared(shared)))
    }
    pub fn empty_object() -> Self {
        Self::owned(RawValue::from_string("{}".to_owned()).expect("valid JSON"))
    }
    pub fn is_object(&self) -> bool {
        self.get().as_bytes().first() == Some(&b'{')
    }
}
impl fmt::Debug for RawInput {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_tuple("RawInput").field(&self.get()).finish()
    }
}
impl PartialEq for RawInput {
    fn eq(&self, other: &Self) -> bool {
        self.get() == other.get()
    }
}
impl Default for RawInput {
    fn default() -> Self {
        Self::empty_object()
    }
}
impl fmt::Display for RawInput {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.get())
    }
}
impl Serialize for RawInput {
    fn serialize<S: serde::Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        use serde::ser::SerializeStruct;
        let mut st = s.serialize_struct(RAW_VALUE_TOKEN, 1)?;
        st.serialize_field(RAW_VALUE_TOKEN, self.get())?;
        st.end()
    }
}
impl<'de> Deserialize<'de> for RawInput {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        use serde::de::{self, MapAccess, SeqAccess, Visitor};
        struct V;
        impl<'de> Visitor<'de> for V {
            type Value = RawInput;
            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("any valid JSON value")
            }
            fn visit_bool<E: de::Error>(self, v: bool) -> Result<RawInput, E> {
                Ok(RawInput::from_value(&Value::Bool(v)))
            }
            fn visit_i64<E: de::Error>(self, v: i64) -> Result<RawInput, E> {
                Ok(RawInput::from_value(&Value::Number(v.into())))
            }
            fn visit_u64<E: de::Error>(self, v: u64) -> Result<RawInput, E> {
                Ok(RawInput::from_value(&Value::Number(v.into())))
            }
            fn visit_f64<E: de::Error>(self, v: f64) -> Result<RawInput, E> {
                let n = json::Number::from_f64(v).map_or(Value::Null, Value::Number);
                Ok(RawInput::from_value(&n))
            }
            fn visit_str<E: de::Error>(self, v: &str) -> Result<RawInput, E> {
                Ok(RawInput::from_value(&Value::String(v.to_owned())))
            }
            fn visit_string<E: de::Error>(self, v: String) -> Result<RawInput, E> {
                Ok(RawInput::from_value(&Value::String(v)))
            }
            fn visit_none<E: de::Error>(self) -> Result<RawInput, E> {
                Ok(RawInput::from_value(&Value::Null))
            }
            fn visit_unit<E: de::Error>(self) -> Result<RawInput, E> {
                Ok(RawInput::from_value(&Value::Null))
            }
            fn visit_newtype_struct<D: de::Deserializer<'de>>(
                self,
                d: D,
            ) -> Result<RawInput, D::Error> {
                Value::deserialize(d).map(|v| RawInput::from_value(&v))
            }
            fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<RawInput, A::Error> {
                let mut items = Vec::new();
                while let Some(item) = seq.next_element()? {
                    items.push(item);
                }
                Ok(RawInput::from_value(&Value::Array(items)))
            }
            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<RawInput, A::Error> {
                let Some(first) = map.next_key::<String>()? else {
                    return Ok(RawInput::empty_object());
                };
                if first == RAW_VALUE_TOKEN {
                    return RawInput::from_string(map.next_value()?).map_err(de::Error::custom);
                }
                let mut obj = json::Map::new();
                obj.insert(first, map.next_value()?);
                while let Some((k, v)) = map.next_entry()? {
                    obj.insert(k, v);
                }
                Ok(RawInput::from_value(&Value::Object(obj)))
            }
        }
        d.deserialize_newtype_struct(RAW_VALUE_TOKEN, V)
    }
}
impl From<Value> for RawInput {
    fn from(v: Value) -> Self {
        Self::from_value(&v)
    }
}
impl From<Box<RawValue>> for RawInput {
    fn from(raw: Box<RawValue>) -> Self {
        Self(Repr::Owned(Arc::new(raw)))
    }
}

fn empty_raw_input() -> RawInput {
    RawInput::empty_object()
}
fn is_false(v: &bool) -> bool {
    !v
}
const fn no_tokens(v: &u64) -> bool {
    *v == 0
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ContentBlock {
    Image {
        source: Value,
        #[serde(flatten)]
        extra: BTreeMap<String, Value>,
    },
    Document {
        source: Value,
        #[serde(flatten)]
        extra: BTreeMap<String, Value>,
    },
    Text {
        text: String,
        #[serde(flatten)]
        extra: BTreeMap<String, Value>,
    },
    ToolUse {
        id: String,
        name: String,
        input: RawInput,
        #[serde(flatten)]
        extra: BTreeMap<String, Value>,
    },
    ServerToolUse {
        id: String,
        name: String,
        #[serde(default = "empty_raw_input")]
        input: RawInput,
        #[serde(flatten)]
        extra: BTreeMap<String, Value>,
    },
    WebSearchToolResult {
        tool_use_id: String,
        content: Value,
        #[serde(flatten)]
        extra: BTreeMap<String, Value>,
    },
    WebFetchToolResult {
        tool_use_id: String,
        content: Value,
        #[serde(flatten)]
        extra: BTreeMap<String, Value>,
    },
    ToolSearchToolResult {
        tool_use_id: String,
        content: Value,
        #[serde(flatten)]
        extra: BTreeMap<String, Value>,
    },
    CodeExecutionToolResult {
        tool_use_id: String,
        content: Value,
        #[serde(flatten)]
        extra: BTreeMap<String, Value>,
    },
    BashCodeExecutionToolResult {
        tool_use_id: String,
        content: Value,
        #[serde(flatten)]
        extra: BTreeMap<String, Value>,
    },
    TextEditorCodeExecutionToolResult {
        tool_use_id: String,
        content: Value,
        #[serde(flatten)]
        extra: BTreeMap<String, Value>,
    },
    McpToolUse {
        id: String,
        name: String,
        server_name: String,
        #[serde(default = "empty_raw_input")]
        input: RawInput,
        #[serde(flatten)]
        extra: BTreeMap<String, Value>,
    },
    McpToolResult {
        tool_use_id: String,
        content: Value,
        #[serde(flatten)]
        extra: BTreeMap<String, Value>,
    },
    McpToolListing {
        mcp_server_name: String,
        tools: Value,
        #[serde(flatten)]
        extra: BTreeMap<String, Value>,
    },
    ToolResult {
        tool_use_id: String,
        content: ToolResultContent,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        is_error: Option<bool>,
        #[serde(flatten)]
        extra: BTreeMap<String, Value>,
    },
    Thinking {
        thinking: String,
        #[serde(default)]
        signature: String,
        #[serde(flatten)]
        extra: BTreeMap<String, Value>,
    },
    RedactedThinking {
        data: String,
        #[serde(flatten)]
        extra: BTreeMap<String, Value>,
    },
    Compaction {
        content: String,
        signature: String,
        #[serde(flatten)]
        extra: BTreeMap<String, Value>,
    },
    ToolAddition {
        tool: Value,
        #[serde(flatten)]
        extra: BTreeMap<String, Value>,
    },
    ToolRemoval {
        tool: Value,
        #[serde(flatten)]
        extra: BTreeMap<String, Value>,
    },
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum ToolResultContent {
    Text(String),
    Blocks(Vec<Value>),
}

impl ContentBlock {
    pub fn text(text: impl Into<String>) -> Self {
        Self::Text {
            text: text.into(),
            extra: BTreeMap::new(),
        }
    }
    pub fn tool_use(id: impl Into<String>, name: impl Into<String>, input: Value) -> Self {
        Self::ToolUse {
            id: id.into(),
            name: name.into(),
            input: RawInput::from_value(&input),
            extra: BTreeMap::new(),
        }
    }
    pub fn tool_result(id: impl Into<String>, content: impl Into<String>, is_error: bool) -> Self {
        Self::tool_result_content(id, ToolResultContent::Text(content.into()), is_error)
    }
    pub fn tool_result_content(
        id: impl Into<String>,
        content: ToolResultContent,
        is_error: bool,
    ) -> Self {
        Self::ToolResult {
            tool_use_id: id.into(),
            content,
            is_error: is_error.then_some(true),
            extra: BTreeMap::new(),
        }
    }
    pub fn tool_result_blocks(id: impl Into<String>, blocks: Vec<Value>, is_error: bool) -> Self {
        Self::tool_result_content(id, ToolResultContent::Blocks(blocks), is_error)
    }
    pub fn tool_result_with_status(
        id: impl Into<String>,
        content: ToolResultContent,
        status: ToolResultStatus,
    ) -> Self {
        Self::ToolResult {
            tool_use_id: id.into(),
            content,
            is_error: None,
            extra: BTreeMap::from([(TOOL_RESULT_STATUS.into(), Value::from(status.as_str()))]),
        }
    }
    pub fn tool_result_status(&self) -> Option<ToolResultStatus> {
        match self {
            Self::ToolResult { extra, .. } => extra
                .get(TOOL_RESULT_STATUS)
                .and_then(Value::as_str)
                .and_then(ToolResultStatus::parse),
            _ => None,
        }
    }
    #[doc(hidden)]
    pub fn set_cache_control(&mut self, control: &CacheControl) -> Result<(), ClaudeError> {
        self.extra_mut()
            .insert("cache_control".to_owned(), serde_json::to_value(control)?);
        Ok(())
    }
    #[doc(hidden)]
    pub fn clear_cache_control(&mut self) -> bool {
        self.extra_mut().remove("cache_control").is_some()
    }
    #[doc(hidden)]
    #[must_use]
    pub fn has_cache_control(&self) -> bool {
        self.cache_slot().0.is_some()
    }
    fn cache_slot(&self) -> (Option<&Value>, bool) {
        let eligible = match self {
            Self::Text { text, .. } => !text.is_empty(),
            Self::Thinking { .. } | Self::RedactedThinking { .. } => false,
            _ => true,
        };
        (self.extra().get("cache_control"), eligible)
    }
    const fn extra(&self) -> &BTreeMap<String, Value> {
        match self {
            Self::Image { extra, .. }
            | Self::Document { extra, .. }
            | Self::Text { extra, .. }
            | Self::ToolUse { extra, .. }
            | Self::ServerToolUse { extra, .. }
            | Self::WebSearchToolResult { extra, .. }
            | Self::WebFetchToolResult { extra, .. }
            | Self::ToolSearchToolResult { extra, .. }
            | Self::CodeExecutionToolResult { extra, .. }
            | Self::BashCodeExecutionToolResult { extra, .. }
            | Self::TextEditorCodeExecutionToolResult { extra, .. }
            | Self::McpToolUse { extra, .. }
            | Self::McpToolResult { extra, .. }
            | Self::McpToolListing { extra, .. }
            | Self::ToolResult { extra, .. }
            | Self::Thinking { extra, .. }
            | Self::RedactedThinking { extra, .. }
            | Self::Compaction { extra, .. }
            | Self::ToolAddition { extra, .. }
            | Self::ToolRemoval { extra, .. } => extra,
        }
    }
    const fn extra_mut(&mut self) -> &mut BTreeMap<String, Value> {
        match self {
            Self::Image { extra, .. }
            | Self::Document { extra, .. }
            | Self::Text { extra, .. }
            | Self::ToolUse { extra, .. }
            | Self::ServerToolUse { extra, .. }
            | Self::WebSearchToolResult { extra, .. }
            | Self::WebFetchToolResult { extra, .. }
            | Self::ToolSearchToolResult { extra, .. }
            | Self::CodeExecutionToolResult { extra, .. }
            | Self::BashCodeExecutionToolResult { extra, .. }
            | Self::TextEditorCodeExecutionToolResult { extra, .. }
            | Self::McpToolUse { extra, .. }
            | Self::McpToolResult { extra, .. }
            | Self::McpToolListing { extra, .. }
            | Self::ToolResult { extra, .. }
            | Self::Thinking { extra, .. }
            | Self::RedactedThinking { extra, .. }
            | Self::Compaction { extra, .. }
            | Self::ToolAddition { extra, .. }
            | Self::ToolRemoval { extra, .. } => extra,
        }
    }
    const fn kind_str(&self) -> &'static str {
        match self {
            Self::Image { .. } => "image",
            Self::Document { .. } => "document",
            Self::Text { .. } => "text",
            Self::ToolUse { .. } => "tool_use",
            Self::ServerToolUse { .. } => "server_tool_use",
            Self::WebSearchToolResult { .. } => "web_search_tool_result",
            Self::WebFetchToolResult { .. } => "web_fetch_tool_result",
            Self::ToolSearchToolResult { .. } => "tool_search_tool_result",
            Self::CodeExecutionToolResult { .. } => "code_execution_tool_result",
            Self::BashCodeExecutionToolResult { .. } => "bash_code_execution_tool_result",
            Self::TextEditorCodeExecutionToolResult { .. } => {
                "text_editor_code_execution_tool_result"
            }
            Self::McpToolUse { .. } => "mcp_tool_use",
            Self::McpToolResult { .. } => "mcp_tool_result",
            Self::McpToolListing { .. } => "mcp_tool_listing",
            Self::ToolResult { .. } => "tool_result",
            Self::Thinking { .. } => "thinking",
            Self::RedactedThinking { .. } => "redacted_thinking",
            Self::Compaction { .. } => "compaction",
            Self::ToolAddition { .. } => "tool_addition",
            Self::ToolRemoval { .. } => "tool_removal",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ToolResultStatus {
    Running,
    Completed,
    Failed,
}
impl ToolResultStatus {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Running => "running",
            Self::Completed => "completed",
            Self::Failed => "failed",
        }
    }
    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "running" => Some(Self::Running),
            "completed" => Some(Self::Completed),
            "failed" => Some(Self::Failed),
            _ => None,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Message {
    pub role: Role,
    pub content: Vec<ContentBlock>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output_config: Option<OutputConfig>,
}
impl Message {
    pub fn text(role: Role, text: impl Into<String>) -> Self {
        Self {
            role,
            content: vec![ContentBlock::text(text)],
            output_config: None,
        }
    }
    pub const fn tool_results(content: Vec<ContentBlock>) -> Self {
        Self {
            role: Role::User,
            content,
            output_config: None,
        }
    }
    pub const fn effort(effort: Effort) -> Self {
        Self {
            role: Role::System,
            content: Vec::new(),
            output_config: Some(OutputConfig {
                effort: Some(effort),
                format: None,
            }),
        }
    }
    pub const fn is_effort_update(&self) -> bool {
        matches!(self.role, Role::System) && self.output_config.is_some()
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ToolDefinition {
    pub name: String,
    pub description: Arc<str>,
    pub input_schema: nanocode_types_core::responses::JsonSchema,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub strict: Option<bool>,
    #[serde(default, skip_serializing_if = "is_false")]
    pub defer_loading: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_control: Option<CacheControl>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ServerToolDefinition {
    #[serde(rename = "type")]
    pub kind: String,
    pub name: String,
    #[serde(flatten)]
    pub options: BTreeMap<String, Value>,
}
impl ServerToolDefinition {
    fn simple(kind: &str, name: &str) -> Self {
        Self {
            kind: kind.into(),
            name: name.into(),
            options: BTreeMap::new(),
        }
    }
    fn capped(kind: &str, name: &str, max_uses: u32) -> Self {
        Self {
            kind: kind.into(),
            name: name.into(),
            options: BTreeMap::from([("max_uses".into(), Value::from(max_uses))]),
        }
    }
    pub fn tool_search_bm25() -> Self {
        Self::simple("tool_search_tool_bm25_20251119", "tool_search_tool_bm25")
    }
    pub fn tool_search_regex() -> Self {
        Self::simple("tool_search_tool_regex_20251119", "tool_search_tool_regex")
    }
    pub fn web_search_basic(max_uses: u32) -> Self {
        Self::capped("web_search_20250305", "web_search", max_uses)
    }
    pub fn web_search_current(max_uses: u32) -> Self {
        Self::capped("web_search_20260318", "web_search", max_uses)
    }
    pub fn web_fetch_current(max_uses: u32) -> Self {
        Self::capped("web_fetch_20260318", "web_fetch", max_uses)
    }
    pub fn web_fetch_basic(max_uses: u32) -> Self {
        Self::capped("web_fetch_20250910", "web_fetch", max_uses)
    }
    pub fn code_execution_current() -> Self {
        Self::simple("code_execution_20260521", "code_execution")
    }
    pub fn async_wait(max_wait_seconds: Option<u32>) -> Self {
        Self {
            kind: ASYNC_WAIT_TOOL_TYPE.into(),
            name: ASYNC_WAIT_TOOL_NAME.into(),
            options: max_wait_seconds
                .map(|s| BTreeMap::from([("max_wait_seconds".into(), Value::from(s))]))
                .unwrap_or_default(),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum ClaudeToolSpec {
    Client(ToolDefinition),
    Server(ServerToolDefinition),
}
impl From<ToolDefinition> for ClaudeToolSpec {
    fn from(v: ToolDefinition) -> Self {
        Self::Client(v)
    }
}
impl From<ServerToolDefinition> for ClaudeToolSpec {
    fn from(v: ServerToolDefinition) -> Self {
        Self::Server(v)
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CacheControl {
    #[serde(rename = "type")]
    pub kind: CacheType,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ttl: Option<CacheTtl>,
}
impl CacheControl {
    pub const fn ephemeral() -> Self {
        Self {
            kind: CacheType::Ephemeral,
            ttl: None,
        }
    }
    const fn effective_ttl(&self) -> CacheTtl {
        match self.ttl {
            Some(ttl) => ttl,
            None => CacheTtl::FiveMinutes,
        }
    }
}
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CacheType {
    Ephemeral,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum CacheTtl {
    #[serde(rename = "5m")]
    FiveMinutes,
    #[serde(rename = "1h")]
    OneHour,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Effort {
    Low,
    Medium,
    High,
    Xhigh,
    Max,
}
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct OutputConfig {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub effort: Option<Effort>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub format: Option<Value>,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Speed {
    Standard,
    Fast,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct MessagesRequest {
    pub model: String,
    pub max_tokens: u32,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cache_control: Option<CacheControl>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub output_config: Option<OutputConfig>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub speed: Option<Speed>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tool_choice: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub thinking: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub context_management: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub compaction: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub diagnostics: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub system: Option<Arc<Value>>,
    pub messages: Vec<Message>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub container: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tools: Vec<ClaudeToolSpec>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub effort_updates: bool,
}

const CACHE_BREAKPOINTS: usize = 4;
const CACHE_SHORT_TTL: u8 = 1 << 0;
const CACHE_LONG_TTL: u8 = 1 << 1;
const CACHE_LONG_AFTER_SHORT: u8 = 1 << 2;
const CACHE_LAST_SHIFT: u8 = 3;
const CACHE_LAST_MASK: u8 = 0b11 << CACHE_LAST_SHIFT;
const CACHE_LAST_UNMARKED: u8 = 1 << CACHE_LAST_SHIFT;
const CACHE_INVALID_SHIFT: u8 = 5;
const CACHE_INVALID_MASK: u8 = 0b11 << CACHE_INVALID_SHIFT;
const CACHE_INVALID_INELIGIBLE: u8 = 1 << CACHE_INVALID_SHIFT;
const CACHE_INVALID_CONTROL: u8 = 2 << CACHE_INVALID_SHIFT;
const CACHE_TOOL_CHANGES: u8 = 1 << 7;

#[derive(Clone, Copy, Default, PartialEq, Eq)]
struct CacheLayout {
    breakpoints: u16,
    bits: u8,
}
impl CacheLayout {
    const fn encode_last(ttl: Option<CacheTtl>) -> u8 {
        match ttl {
            None => 1 << CACHE_LAST_SHIFT,
            Some(CacheTtl::FiveMinutes) => 2 << CACHE_LAST_SHIFT,
            Some(CacheTtl::OneHour) => 3 << CACHE_LAST_SHIFT,
        }
    }
    const fn last_eligible(self) -> Option<Option<CacheTtl>> {
        match (self.bits & CACHE_LAST_MASK) >> CACHE_LAST_SHIFT {
            1 => Some(None),
            2 => Some(Some(CacheTtl::FiveMinutes)),
            3 => Some(Some(CacheTtl::OneHour)),
            _ => None,
        }
    }
    const fn invalid_message(self) -> Option<&'static str> {
        match self.bits & CACHE_INVALID_MASK {
            CACHE_INVALID_INELIGIBLE => {
                Some("cache_control cannot target thinking or empty text blocks")
            }
            CACHE_INVALID_CONTROL => Some("invalid cache_control type or TTL"),
            _ => None,
        }
    }
    const fn push(&mut self, ttl: CacheTtl) {
        self.breakpoints = self.breakpoints.saturating_add(1);
        match ttl {
            CacheTtl::FiveMinutes => self.bits |= CACHE_SHORT_TTL,
            CacheTtl::OneHour => {
                if self.bits & CACHE_SHORT_TTL != 0 {
                    self.bits |= CACHE_LONG_AFTER_SHORT;
                }
                self.bits |= CACHE_LONG_TTL;
            }
        }
    }
    const fn marked(&mut self, ttl: Option<CacheTtl>) {
        if let Some(ttl) = ttl {
            self.push(ttl);
        }
        self.bits = (self.bits & !CACHE_LAST_MASK) | Self::encode_last(ttl);
    }
    fn block(&mut self, control: Option<&Value>, eligible: bool) {
        if self.bits & CACHE_INVALID_MASK != 0 {
            return;
        }
        let ttl = match control {
            None => None,
            Some(_) if !eligible => {
                self.bits |= CACHE_INVALID_INELIGIBLE;
                return;
            }
            Some(v) => match CacheControl::deserialize(v) {
                Ok(c) => Some(c.effective_ttl()),
                Err(_) => {
                    self.bits |= CACHE_INVALID_CONTROL;
                    return;
                }
            },
        };
        if let Some(ttl) = ttl {
            self.push(ttl);
        }
        if eligible {
            self.bits = (self.bits & !CACHE_LAST_MASK) | Self::encode_last(ttl);
        }
    }
    const fn then(self, next: Self) -> Self {
        if self.bits & CACHE_INVALID_MASK != 0 {
            return self;
        }
        let mut bits = (self.bits | next.bits) & 0b111;
        if (self.bits & CACHE_SHORT_TTL != 0) && (next.bits & CACHE_LONG_TTL != 0) {
            bits |= CACHE_LONG_AFTER_SHORT;
        }
        let last = if next.bits & CACHE_LAST_MASK != 0 {
            next.bits
        } else {
            self.bits
        } & CACHE_LAST_MASK;
        bits |= last | (next.bits & CACHE_INVALID_MASK);
        Self {
            breakpoints: self.breakpoints.saturating_add(next.breakpoints),
            bits,
        }
    }
    fn validate(mut self, automatic: Option<&CacheControl>) -> Res<usize> {
        if let Some(msg) = self.invalid_message() {
            return Err(proto(msg));
        }
        if let (Some(auto), Some(last)) = (automatic, self.last_eligible()) {
            let ttl = auto.effective_ttl();
            match last {
                Some(exp) if exp != ttl => {
                    return Err(proto(
                        "automatic cache TTL conflicts with the final cache breakpoint",
                    ));
                }
                None => self.push(ttl),
                Some(_) => {}
            }
        }
        if usize::from(self.breakpoints) > CACHE_BREAKPOINTS {
            return Err(proto("at most four cache breakpoints are allowed"));
        }
        if self.bits & CACHE_LONG_AFTER_SHORT != 0 {
            return Err(proto(
                "1h cache breakpoints must precede 5m cache breakpoints",
            ));
        }
        Ok(usize::from(self.breakpoints))
    }
}

#[doc(hidden)]
#[derive(Clone, Copy, Default, PartialEq, Eq)]
pub struct MessageLayout {
    cache: CacheLayout,
    system_message: bool,
}
impl MessageLayout {
    #[must_use]
    pub const fn plain_eligible() -> Self {
        Self {
            cache: CacheLayout {
                breakpoints: 0,
                bits: CACHE_LAST_UNMARKED,
            },
            system_message: false,
        }
    }
    const fn tool_changes(self) -> bool {
        self.cache.bits & CACHE_TOOL_CHANGES != 0
    }
    #[must_use]
    pub fn from_json(role: Role, json: &str) -> Option<Self> {
        const MARKERS: [&[u8]; 5] = [
            b"\"cache_control\"",
            b"\"thinking\"",
            b"\"redacted_thinking\"",
            b"\"text\":\"\"",
            b"\"text\": ",
        ];
        let prefix = match role {
            Role::User => "{\"role\":\"user\",\"content\":[{",
            Role::Assistant => "{\"role\":\"assistant\",\"content\":[{",
            Role::System => return None,
        };
        let bytes = json.as_bytes();
        let has_marker = memchr::memchr_iter(b'"', bytes)
            .any(|at| MARKERS.iter().any(|m| bytes[at..].starts_with(m)));
        (json.starts_with(prefix) && !has_marker).then_some(Self::plain_eligible())
    }
    pub(crate) fn message(msg: &Message) -> Self {
        let mut cache = CacheLayout::default();
        for blk in &msg.content {
            let (ctrl, elig) = blk.cache_slot();
            cache.block(ctrl, elig);
        }
        if msg.role == Role::System
            && msg.content.iter().any(|b| {
                matches!(
                    b,
                    ContentBlock::ToolAddition { .. } | ContentBlock::ToolRemoval { .. }
                )
            })
        {
            cache.bits |= CACHE_TOOL_CHANGES;
        }
        Self {
            cache,
            system_message: msg.role == Role::System,
        }
    }
    pub(crate) const fn then(self, next: Self) -> Self {
        let mut cache = self.cache.then(next.cache);
        cache.bits |= (self.cache.bits | next.cache.bits) & CACHE_TOOL_CHANGES;
        Self {
            cache,
            system_message: self.system_message || next.system_message,
        }
    }
    #[must_use]
    pub fn packed(&self) -> Option<[u8; LAYOUT_BYTES]> {
        if self.cache.invalid_message().is_some() {
            return None;
        }
        let mut out = [0; LAYOUT_BYTES];
        out[..4].copy_from_slice(&u32::from(self.cache.breakpoints).to_le_bytes());
        out[4] = (self.cache.bits & CACHE_LAST_MASK) >> CACHE_LAST_SHIFT;
        out[5] = (self.cache.bits & 0b111)
            | (u8::from(self.tool_changes()) << 3)
            | (u8::from(self.system_message) << 4);
        Some(out)
    }
    #[must_use]
    pub fn unpacked(packed: [u8; LAYOUT_BYTES]) -> Option<Self> {
        let [b0, b1, b2, b3, last, flags] = packed;
        if last > 3 || flags >> 5 != 0 {
            return None;
        }
        let breakpoints = u16::try_from(u32::from_le_bytes([b0, b1, b2, b3])).ok()?;
        let bits = (last << CACHE_LAST_SHIFT)
            | (flags & 0b111)
            | if flags & 8 != 0 {
                CACHE_TOOL_CHANGES
            } else {
                0
            };
        Some(Self {
            cache: CacheLayout { breakpoints, bits },
            system_message: flags & 16 != 0,
        })
    }
    #[must_use]
    pub fn of<M: WireMessage>(messages: &[M]) -> Self {
        messages
            .iter()
            .fold(Self::default(), |acc, m| acc.then(m.layout()))
    }
}

#[doc(hidden)]
pub enum Encoded<'a> {
    Borrowed(&'a str),
    Shared(Arc<str>),
    Slice(SharedStr),
    Owned(String),
}
impl std::ops::Deref for Encoded<'_> {
    type Target = str;
    fn deref(&self) -> &str {
        match self {
            Self::Borrowed(j) => j,
            Self::Shared(j) => j,
            Self::Slice(j) => j.as_str(),
            Self::Owned(j) => j,
        }
    }
}

#[doc(hidden)]
pub enum MessageView<'a> {
    Borrowed(&'a Message),
    Shared(Arc<Message>),
}
impl std::ops::Deref for MessageView<'_> {
    type Target = Message;
    fn deref(&self) -> &Message {
        match self {
            Self::Borrowed(m) => m,
            Self::Shared(m) => m,
        }
    }
}

#[doc(hidden)]
pub trait WireMessage {
    fn message(&self) -> MessageView<'_>;
    fn wire_id(&self) -> Option<u64> {
        None
    }
    fn append_cold_run(
        _messages: &[Self],
        _at: usize,
        _out: &mut String,
        _ranges: &mut Vec<Range<usize>>,
    ) -> usize
    where
        Self: Sized,
    {
        0
    }
    fn layout(&self) -> MessageLayout {
        MessageLayout::message(&self.message())
    }
    fn encoded<'a>(
        &'a self,
        _subscription: bool,
        encode: &dyn Fn(&Message) -> Result<String, ClaudeError>,
    ) -> Result<Encoded<'a>, ClaudeError> {
        encode(&self.message()).map(Encoded::Owned)
    }
    fn digests(
        &self,
        encode: &dyn Fn(&Message) -> Result<String, ClaudeError>,
    ) -> Result<MessageDigests, ClaudeError> {
        Ok(MessageDigests::of(&self.encoded(false, encode)?))
    }
    fn wire_check(
        &self,
        encode: &dyn Fn(&Message) -> Result<String, ClaudeError>,
    ) -> Result<u64, ClaudeError> {
        self.encoded(false, encode).map(|j| message_check(&j))
    }
    fn planned(&self) -> Option<PlannedMessage> {
        None
    }
    fn compacted(&self) -> bool {
        self.message()
            .content
            .iter()
            .any(|b| matches!(b, ContentBlock::Compaction { .. }))
    }
    fn shared_wire(&self) -> Option<SharedStr> {
        None
    }
    fn external_wire(&self) -> Option<(Arc<ExternalChunk>, Range<usize>)> {
        None
    }
    fn adopt_wire(&self, _slice: SharedStr) {}
    fn adopt_wire_external(&self, _chunk: Arc<ExternalChunk>, _range: Range<usize>, _json: &str) {}
}

#[doc(hidden)]
#[derive(Clone, Copy, Debug)]
pub struct MessageDigests {
    sent: Hash,
    read: Hash,
    check: u64,
}
impl MessageDigests {
    #[must_use]
    pub const fn sent(&self) -> Hash {
        self.sent
    }
    pub(crate) fn marked(&self) -> bool {
        self.read != self.sent
    }
    #[must_use]
    pub fn of(json: &str) -> Self {
        let sent = nanocode_digest::blake3(json.as_bytes());
        let (mut read, mut rest, mut marked) = (Blake3::new(), json, false);
        while let Some((kept, after)) = cache_marker(rest) {
            read.update(kept.as_bytes());
            rest = after;
            marked = true;
        }
        let read = if marked {
            read.update(rest.as_bytes());
            read.finalize()
        } else {
            sent
        };
        Self {
            sent,
            read,
            check: message_check(json),
        }
    }
}

impl WireMessage for Message {
    fn message(&self) -> MessageView<'_> {
        MessageView::Borrowed(self)
    }
}
impl WireMessage for Cow<'_, Message> {
    fn message(&self) -> MessageView<'_> {
        MessageView::Borrowed(self)
    }
}
impl<T: WireMessage + ?Sized> WireMessage for &T {
    fn message(&self) -> MessageView<'_> {
        (**self).message()
    }
    #[inline]
    fn wire_id(&self) -> Option<u64> {
        (**self).wire_id()
    }
    fn layout(&self) -> MessageLayout {
        (**self).layout()
    }
    fn encoded<'a>(
        &'a self,
        s: bool,
        e: &dyn Fn(&Message) -> Result<String, ClaudeError>,
    ) -> Result<Encoded<'a>, ClaudeError> {
        (**self).encoded(s, e)
    }
    fn digests(
        &self,
        e: &dyn Fn(&Message) -> Result<String, ClaudeError>,
    ) -> Result<MessageDigests, ClaudeError> {
        (**self).digests(e)
    }
    fn wire_check(
        &self,
        e: &dyn Fn(&Message) -> Result<String, ClaudeError>,
    ) -> Result<u64, ClaudeError> {
        (**self).wire_check(e)
    }
    fn planned(&self) -> Option<PlannedMessage> {
        (**self).planned()
    }
    fn compacted(&self) -> bool {
        (**self).compacted()
    }
    fn shared_wire(&self) -> Option<SharedStr> {
        (**self).shared_wire()
    }
    fn external_wire(&self) -> Option<(Arc<ExternalChunk>, Range<usize>)> {
        (**self).external_wire()
    }
    fn adopt_wire(&self, s: SharedStr) {
        (**self).adopt_wire(s)
    }
    fn adopt_wire_external(&self, c: Arc<ExternalChunk>, r: Range<usize>, j: &str) {
        (**self).adopt_wire_external(c, r, j)
    }
}

fn validate_cache_layout(
    tools: &[ClaudeToolSpec],
    system: Option<&Value>,
    messages: MessageLayout,
    automatic: Option<&CacheControl>,
) -> Result<usize, ClaudeError> {
    let mut layout = CacheLayout::default();
    for tool in tools {
        match tool {
            ClaudeToolSpec::Client(t) => {
                layout.marked(t.cache_control.as_ref().map(CacheControl::effective_ttl))
            }
            ClaudeToolSpec::Server(t) => layout.block(t.options.get("cache_control"), true),
        }
    }
    match system {
        Some(Value::String(t)) => layout.block(None, !t.is_empty()),
        Some(Value::Array(blocks)) => {
            for b in blocks {
                layout.block(b.get("cache_control"), cacheable_json_block(b));
            }
        }
        _ => {}
    }
    layout.then(messages.cache).validate(automatic)
}
pub fn fingerprint(value: &impl Serialize) -> String {
    fingerprint_bytes(&serde_json::to_vec(value).unwrap_or_default())
}
#[doc(hidden)]
pub fn fingerprint_bytes(bytes: &[u8]) -> String {
    format!("{:016x}", nanocode_digest::xxh64(bytes, 0))
}
#[doc(hidden)]
pub fn cache_tail<M: WireMessage>(messages: &[M]) -> Option<(usize, usize)> {
    messages.iter().enumerate().rev().find_map(|(i, m)| {
        m.message()
            .content
            .iter()
            .rposition(|b| b.cache_slot().1)
            .map(|blk| (i, blk))
    })
}
fn mark_system_tail(system: Option<&mut Value>, marker: Value) {
    if let Some(Value::Array(blocks)) = system
        && let Some(blk) = blocks
            .iter_mut()
            .rev()
            .find(|b| cacheable_json_block(b))
            .and_then(Value::as_object_mut)
    {
        blk.entry("cache_control").or_insert(marker);
    }
}
fn cacheable_json_block(block: &Value) -> bool {
    match block.get("type").and_then(Value::as_str) {
        Some("thinking" | "redacted_thinking") => false,
        Some("text") => block
            .get("text")
            .and_then(Value::as_str)
            .is_some_and(|t| !t.is_empty()),
        _ => true,
    }
}

impl MessagesRequest {
    fn head(&self) -> Self {
        Self {
            model: self.model.clone(),
            max_tokens: self.max_tokens,
            cache_control: self.cache_control.clone(),
            output_config: self.output_config.clone(),
            speed: self.speed,
            tool_choice: self.tool_choice.clone(),
            thinking: self.thinking.clone(),
            context_management: self.context_management.clone(),
            compaction: self.compaction.clone(),
            diagnostics: self.diagnostics.clone(),
            system: self.system.clone(),
            messages: Vec::new(),
            container: self.container.clone(),
            tools: self.tools.clone(),
            effort_updates: self.effort_updates,
        }
    }
    pub fn apply_cache_ttl(&mut self) {
        let ttl = self.cache_control.as_ref().and_then(|c| c.ttl);
        let ttl_val = ttl.map(|t| json::to_value(t).expect("cache TTL serializes"));
        let set_ttl = |c: &mut json::Map<String, Value>| {
            if let Some(v) = &ttl_val {
                c.insert("ttl".to_owned(), v.clone());
            } else {
                c.remove("ttl");
            }
        };
        if let Some(Value::Array(blocks)) = self.system.as_deref()
            && blocks
                .iter()
                .filter_map(|b| b.get("cache_control")?.as_object())
                .any(|c| c.get("ttl") != ttl_val.as_ref())
            && let Some(Value::Array(blocks)) = self.system.as_mut().map(Arc::make_mut)
        {
            blocks
                .iter_mut()
                .filter_map(|b| b.get_mut("cache_control")?.as_object_mut())
                .for_each(set_ttl);
        }
        for tool in &mut self.tools {
            match tool {
                ClaudeToolSpec::Client(t) => {
                    if let Some(c) = t.cache_control.as_mut() {
                        c.ttl = ttl;
                    }
                }
                ClaudeToolSpec::Server(t) => {
                    if let Some(c) = t
                        .options
                        .get_mut("cache_control")
                        .and_then(Value::as_object_mut)
                    {
                        set_ttl(c);
                    }
                }
            }
        }
    }
    pub fn validate_cache_control(&self) -> Result<(), ClaudeError> {
        self.validate_cache_with(MessageLayout::of(&self.messages))
    }
    fn validate_cache_with(&self, m: MessageLayout) -> Res<()> {
        self.cache_breakpoints_with(m).map(drop)
    }
    fn cache_breakpoints_with(&self, m: MessageLayout) -> Res<usize> {
        validate_cache_layout(
            &self.tools,
            self.system.as_deref(),
            m,
            self.cache_control.as_ref(),
        )
    }
    pub fn cache_system_prefix(&mut self) -> Result<(), ClaudeError> {
        let layout = MessageLayout::of(&self.messages);
        self.cache_system_tail_with(layout, false)?;
        self.cache_tools_tail_with(layout, false, CACHE_BREAKPOINTS - 1)
    }
    #[doc(hidden)]
    pub fn cache_system_prefix_with<M: WireMessage>(
        &mut self,
        messages: &[M],
    ) -> Result<(), ClaudeError> {
        self.cache_system_prefix_for(messages, false)
    }
    #[doc(hidden)]
    pub fn cache_system_prefix_for<M: WireMessage>(
        &mut self,
        messages: &[M],
        subscription: bool,
    ) -> Result<(), ClaudeError> {
        let layout = MessageLayout::of(messages);
        self.cache_system_tail_with(layout, subscription)?;
        self.cache_tools_tail_with(layout, subscription, CACHE_BREAKPOINTS - 1)
    }
    #[doc(hidden)]
    pub fn cache_prefix_with(
        &mut self,
        messages: MessageLayout,
        subscription: bool,
    ) -> Result<(), ClaudeError> {
        self.cache_system_tail_with(messages, subscription)?;
        self.cache_tools_tail_with(messages, subscription, CACHE_BREAKPOINTS)
    }
    fn wire_cache_breakpoints_with(&self, m: MessageLayout, sub: bool) -> Res<usize> {
        let extra = if sub {
            subscription_wire::added_breakpoints(self.system.as_deref())
        } else {
            0
        };
        self.cache_breakpoints_with(m).map(|used| used + extra)
    }
    fn cache_tools_tail_with(&mut self, m: MessageLayout, sub: bool, limit: usize) -> Res<()> {
        let Some(control) = self.cache_control.clone() else {
            return Ok(());
        };
        let has_marker = |t: &ClaudeToolSpec| match t {
            ClaudeToolSpec::Client(t) => t.cache_control.is_some(),
            ClaudeToolSpec::Server(t) => t.options.contains_key("cache_control"),
        };
        if self.tools.iter().any(has_marker) {
            return Ok(());
        }
        let Some(at) = self
            .tools
            .iter()
            .rposition(|t| !matches!(t, ClaudeToolSpec::Client(c) if c.defer_loading))
        else {
            return Ok(());
        };
        let marker = json::to_value(&control)?;
        match &mut self.tools[at] {
            ClaudeToolSpec::Client(t) => t.cache_control = Some(control),
            ClaudeToolSpec::Server(t) => {
                t.options.insert("cache_control".to_owned(), marker);
            }
        }
        if !self
            .wire_cache_breakpoints_with(m, sub)
            .is_ok_and(|n| n <= limit)
        {
            match &mut self.tools[at] {
                ClaudeToolSpec::Client(t) => t.cache_control = None,
                ClaudeToolSpec::Server(t) => {
                    t.options.remove("cache_control");
                }
            }
        }
        Ok(())
    }
    fn cache_system_tail_with(&mut self, m: MessageLayout, sub: bool) -> Res<()> {
        self.validate_cache_with(m)?;
        let Some(control) = self.cache_control.as_ref() else {
            return Ok(());
        };
        let mut blocks = match self.system.as_deref() {
            Some(Value::String(t)) if !t.is_empty() => vec![json::json!({"type":"text","text":t})],
            Some(Value::Array(b)) if b.iter().any(|x| x.get("cache_control").is_some()) => {
                return Ok(());
            }
            Some(Value::Array(b)) => b.clone(),
            _ => return Ok(()),
        };
        let Some(blk) = blocks.iter_mut().rev().find(|b| {
            b.get("type").and_then(Value::as_str) == Some("text")
                && b.get("text")
                    .and_then(Value::as_str)
                    .is_some_and(|t| !t.is_empty())
        }) else {
            return Ok(());
        };
        blk["cache_control"] = json::to_value(control)?;
        let prev = self.system.replace(Arc::new(Value::Array(blocks)));
        if !self
            .wire_cache_breakpoints_with(m, sub)
            .is_ok_and(|n| n <= CACHE_BREAKPOINTS)
        {
            self.system = prev;
        }
        Ok(())
    }
    #[doc(hidden)]
    pub fn cache_floors_with<M: WireMessage>(
        &mut self,
        layout: MessageLayout,
        messages: &mut [M],
        floors: [Option<usize>; 2],
        subscription: bool,
        owned: impl Fn(&mut M) -> &mut Message,
    ) -> Result<(), ClaudeError> {
        self.cache_floors_editing(layout, messages, floors, subscription, |m, edit| {
            edit(owned(m))
        })
    }
    #[doc(hidden)]
    pub fn cache_floors_editing<M: WireMessage>(
        &mut self,
        layout: MessageLayout,
        messages: &mut [M],
        floors: [Option<usize>; 2],
        sub: bool,
        edit: impl Fn(
            &mut M,
            &mut dyn FnMut(&mut Message) -> Result<(), ClaudeError>,
        ) -> Result<(), ClaudeError>,
    ) -> Result<(), ClaudeError> {
        let Some(control) = self.cache_control.clone() else {
            return Ok(());
        };
        let mut blocks = Vec::new();
        for floor in floors.into_iter().flatten() {
            if let Some(at) = cache_tail(&messages[..floor])
                && !blocks.contains(&at)
                && messages[at.0].message().content[at.1]
                    .cache_slot()
                    .0
                    .is_none()
            {
                blocks.push(at);
            }
        }
        let room = |r: &Self| {
            let used = r.wire_cache_breakpoints_with(layout, sub)?;
            CACHE_BREAKPOINTS
                .checked_sub(used)
                .ok_or_else(|| proto("at most four cache breakpoints are allowed"))
        };
        let mut spare = match room(self) {
            Ok(s) => s,
            Err(err) => {
                if self.release_tools_marker()
                    && let Ok(s) = room(self)
                {
                    s
                } else {
                    let prev = self.system.clone();
                    if self.release_system_marker_for(sub) {
                        room(self)?
                    } else {
                        self.system = prev;
                        return Err(err);
                    }
                }
            }
        };
        while blocks.len() > spare && self.release_tools_marker() {
            let next = room(self)?;
            if next > spare {
                spare = next;
            } else {
                break;
            }
        }
        if blocks.len() > spare {
            let prev = self.system.clone();
            if self.release_system_marker_for(sub) && room(self)? > spare {
                spare += 1;
            } else {
                self.system = prev;
            }
        }
        for (msg, blk) in blocks.into_iter().take(spare) {
            edit(&mut messages[msg], &mut |m| {
                m.content[blk].set_cache_control(&control)
            })?;
        }
        Ok(())
    }
    #[doc(hidden)]
    pub fn release_tools_marker(&mut self) -> bool {
        self.tools.iter_mut().rev().any(|t| match t {
            ClaudeToolSpec::Client(t) => t.cache_control.take().is_some(),
            ClaudeToolSpec::Server(t) => t.options.remove("cache_control").is_some(),
        })
    }
    #[doc(hidden)]
    pub fn release_system_marker(&mut self) -> bool {
        self.release_system_marker_for(true)
    }
    #[doc(hidden)]
    pub fn release_system_marker_for(&mut self, subscription: bool) -> bool {
        let marked = match self.system.as_deref() {
            Some(Value::Array(b)) => b
                .iter()
                .filter(|x| x.get("cache_control").is_some())
                .count(),
            _ => 0,
        };
        if marked == 0 {
            return false;
        }
        if let Some(Value::Array(blocks)) = self.system.as_mut().map(Arc::make_mut) {
            let mut it = blocks.iter_mut().filter_map(Value::as_object_mut);
            let blk = if !subscription && marked >= 2 {
                it.find(|b| b.contains_key("cache_control"))
            } else {
                it.rev().find(|b| b.contains_key("cache_control"))
            };
            if let Some(b) = blk {
                b.remove("cache_control");
            }
        }
        true
    }
    pub fn explicit_cache_tail(&mut self) -> Result<(), ClaudeError> {
        self.validate_cache_control()?;
        let Some(control) = self.cache_control.take() else {
            return Ok(());
        };
        let marker = serde_json::to_value(&control)?;
        match cache_tail(&self.messages) {
            Some((i, blk)) => {
                self.messages[i].content[blk]
                    .extra_mut()
                    .entry("cache_control".to_owned())
                    .or_insert(marker);
            }
            None => mark_system_tail(self.system.as_mut().map(Arc::make_mut), marker),
        }
        Ok(())
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StopReason {
    EndTurn,
    MaxTokens,
    StopSequence,
    ToolUse,
    PauseTurn,
    Refusal,
    ModelContextWindowExceeded,
    Compaction,
    #[serde(other)]
    Unknown,
}
impl StopReason {
    const fn as_str(self) -> &'static str {
        match self {
            Self::EndTurn => "end_turn",
            Self::MaxTokens => "max_tokens",
            Self::StopSequence => "stop_sequence",
            Self::ToolUse => "tool_use",
            Self::PauseTurn => "pause_turn",
            Self::Refusal => "refusal",
            Self::ModelContextWindowExceeded => "model_context_window_exceeded",
            Self::Compaction => "compaction",
            Self::Unknown => "unknown",
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Usage {
    #[serde(default)]
    pub input_tokens: u64,
    #[serde(default)]
    pub cache_read_input_tokens: u64,
    #[serde(default)]
    pub cache_creation_input_tokens: u64,
    #[serde(default)]
    pub output_tokens: u64,
    #[serde(default, skip_serializing_if = "no_tokens")]
    pub reasoning_output_tokens: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_creation: Option<CacheCreation>,
    #[serde(
        default,
        with = "nanocode_agent_types::usage::usd_number",
        skip_serializing_if = "Option::is_none"
    )]
    pub cost: Option<UsdAmount>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub estimated_cost: Option<EstimatedUsdCost>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub iterations: Vec<UsageIteration>,
    #[serde(default, skip_serializing_if = "no_tokens")]
    pub hedge_input_tokens: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub speed: Option<Speed>,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CacheCreation {
    #[serde(default)]
    pub ephemeral_5m_input_tokens: u64,
    #[serde(default)]
    pub ephemeral_1h_input_tokens: u64,
}

impl Usage {
    fn count_iterations(&mut self) {
        let iterations = std::mem::take(&mut self.iterations);
        if self.input_tokens
            + self.cache_read_input_tokens
            + self.cache_creation_input_tokens
            + self.output_tokens
            > 0
        {
            return;
        }
        for it in iterations {
            self.input_tokens += it.input_tokens;
            self.cache_read_input_tokens += it.cache_read_input_tokens;
            self.cache_creation_input_tokens += it.cache_creation_input_tokens;
            self.output_tokens += it.output_tokens;
            if let Some(c) = it.cache_creation {
                let t = self.cache_creation.get_or_insert_default();
                t.ephemeral_5m_input_tokens += c.ephemeral_5m_input_tokens;
                t.ephemeral_1h_input_tokens += c.ephemeral_1h_input_tokens;
            }
        }
    }
    #[must_use]
    pub fn served_fast(&self, requested: Option<Speed>) -> bool {
        if sim::mutated(sim::Mutation::ServedSpeedIgnored) {
            return requested == Some(Speed::Fast);
        }
        let tier = |s| match s {
            Speed::Fast => ServiceTier::Fast,
            Speed::Standard => ServiceTier::Standard,
        };
        requested
            .map_or(ServiceTier::Standard, tier)
            .served(self.speed.map(tier))
            != ServiceTier::Standard
    }
    #[must_use]
    pub const fn tokens(&self, requested_ttl: Option<CacheTtl>) -> ClaudeTokens {
        let (w5, w1) = match (self.cache_creation, requested_ttl) {
            (Some(c), _) => (c.ephemeral_5m_input_tokens, c.ephemeral_1h_input_tokens),
            (None, Some(CacheTtl::OneHour)) => (0, self.cache_creation_input_tokens),
            (None, _) => (self.cache_creation_input_tokens, 0),
        };
        ClaudeTokens {
            input_tokens: self.input_tokens,
            cache_read_input_tokens: self.cache_read_input_tokens,
            cache_write_5m_input_tokens: w5,
            cache_write_1h_input_tokens: w1,
            output_tokens: self.output_tokens,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct MessageResponse {
    pub id: String,
    pub role: Role,
    pub model: String,
    pub content: Vec<ContentBlock>,
    #[serde(default)]
    pub stop_reason: Option<StopReason>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stop_details: Option<Value>,
    pub usage: Usage,
    #[serde(default)]
    pub container: Option<Value>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Deserialize)]
pub struct UsageDelta {
    pub input_tokens: Option<u64>,
    pub cache_read_input_tokens: Option<u64>,
    pub cache_creation_input_tokens: Option<u64>,
    pub output_tokens: Option<u64>,
    #[serde(default)]
    pub reasoning_output_tokens: Option<u64>,
    #[serde(default, with = "nanocode_agent_types::usage::usd_number")]
    pub cost: Option<UsdAmount>,
    #[serde(default)]
    pub iterations: Vec<UsageIteration>,
    #[serde(default)]
    pub speed: Option<Speed>,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct UsageIteration {
    #[serde(default)]
    pub input_tokens: u64,
    #[serde(default)]
    pub cache_read_input_tokens: u64,
    #[serde(default)]
    pub cache_creation_input_tokens: u64,
    #[serde(default)]
    pub output_tokens: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_creation: Option<CacheCreation>,
}

#[derive(Clone, Debug, PartialEq, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ContentDelta {
    TextDelta {
        text: String,
    },
    InputJsonDelta {
        partial_json: String,
    },
    ThinkingDelta {
        thinking: String,
    },
    SignatureDelta {
        signature: String,
    },
    CitationsDelta {
        citation: Value,
    },
    #[serde(other)]
    Other,
}

#[derive(Clone, Debug, PartialEq, Deserialize)]
pub struct ApiError {
    #[serde(rename = "type")]
    pub kind: String,
    pub message: String,
}

#[derive(Clone, Debug, PartialEq, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum StreamEvent {
    MessageStart {
        message: MessageResponse,
    },
    ContentBlockStart {
        index: usize,
        content_block: ContentBlock,
    },
    ContentBlockDelta {
        index: usize,
        delta: ContentDelta,
    },
    ContentBlockStop {
        index: usize,
    },
    MessageDelta {
        delta: MessageChange,
        usage: UsageDelta,
    },
    MessageStop,
    Ping,
    Error {
        error: ApiError,
    },
    #[serde(other)]
    Other,
}

fn decode_stream_event(data: &str, event_name: Option<&str>) -> Result<StreamEvent, ClaudeError> {
    if let Ok(ev) = serde_json::from_str::<StreamEvent>(data) {
        let kind = match &ev {
            StreamEvent::MessageStart { .. } => Some("message_start"),
            StreamEvent::ContentBlockStart { .. } => Some("content_block_start"),
            StreamEvent::ContentBlockDelta { .. } => Some("content_block_delta"),
            StreamEvent::ContentBlockStop { .. } => Some("content_block_stop"),
            StreamEvent::MessageDelta { .. } => Some("message_delta"),
            StreamEvent::MessageStop => Some("message_stop"),
            StreamEvent::Ping => Some("ping"),
            StreamEvent::Error { .. } => Some("error"),
            StreamEvent::Other => None,
        };
        if let Some(kind) = kind {
            if event_name.is_some_and(|n| n != kind) {
                return Err(proto("SSE event name disagrees with data type"));
            }
            return Ok(ev);
        }
    }
    let val = serde_json::from_str::<Value>(data)?;
    if event_name.is_some_and(|n| val.get("type").and_then(Value::as_str) != Some(n)) {
        return Err(proto("SSE event name disagrees with data type"));
    }
    serde_json::from_value(val).map_err(ClaudeError::from)
}

#[derive(Clone, Debug, Default, PartialEq, Deserialize)]
pub struct MessageChange {
    #[serde(default)]
    pub stop_reason: Option<StopReason>,
    #[serde(default)]
    pub stop_details: Option<Value>,
    #[serde(default)]
    pub container: Option<Value>,
}

#[cfg(not(target_family = "wasm"))]
pub type ClaudeAuthFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;
#[cfg(target_family = "wasm")]
pub type ClaudeAuthFuture<'a, T> = Pin<Box<dyn Future<Output = T> + 'a>>;

pub trait ClaudeAuthProvider: Send + Sync {
    fn headers(&self) -> ClaudeAuthFuture<'_, Result<HeaderMap, ClaudeAuthUnavailable>>;
    fn recover_unauthorized<'a>(
        &'a self,
        _rejected: &'a HeaderMap,
    ) -> ClaudeAuthFuture<'a, Result<bool, ClaudeAuthUnavailable>> {
        Box::pin(async { Ok(false) })
    }
    fn recover_throttled<'a>(
        &'a self,
        _rejected: &'a HeaderMap,
        _response: &'a HeaderMap,
    ) -> ClaudeAuthFuture<'a, Result<bool, ClaudeAuthUnavailable>> {
        Box::pin(async { Ok(false) })
    }
}

#[derive(Debug)]
pub struct ClaudeAuthUnavailable {
    reason: Cow<'static, str>,
}
impl fmt::Display for ClaudeAuthUnavailable {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Claude authentication unavailable: {}", self.reason)
    }
}
impl std::error::Error for ClaudeAuthUnavailable {}
impl ClaudeAuthUnavailable {
    pub fn new(reason: impl Into<Cow<'static, str>>) -> Self {
        Self {
            reason: reason.into(),
        }
    }
    pub fn reason(&self) -> &str {
        &self.reason
    }
}

#[derive(Clone)]
enum ClientAuth {
    ApiKey(Arc<str>),
    Headers(HeaderMap),
    Provider(Arc<dyn ClaudeAuthProvider>),
}

#[derive(Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
#[doc(hidden)]
pub struct FrozenWireProfile {
    #[doc(hidden)]
    pub enabled: bool,
    identity: SubscriptionIdentity,
    session: String,
    #[serde(default, skip_serializing_if = "is_false")]
    cache_tail: bool,
}
impl fmt::Debug for FrozenWireProfile {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("FrozenWireProfile")
            .field("enabled", &self.enabled)
            .finish_non_exhaustive()
    }
}
impl FrozenWireProfile {
    #[doc(hidden)]
    #[must_use]
    pub fn for_sim(enabled: bool, session: String) -> Self {
        Self {
            enabled,
            identity: SubscriptionIdentity::default(),
            session,
            cache_tail: true,
        }
    }
    #[doc(hidden)]
    #[must_use]
    pub fn view(&self) -> WireProfile<'_> {
        WireProfile {
            subscription: self.enabled,
            identity: &self.identity,
            session: &self.session,
            cache_tail: self.cache_tail,
        }
    }
}

#[doc(hidden)]
#[derive(Clone, Copy)]
pub struct WireProfile<'a> {
    subscription: bool,
    identity: &'a SubscriptionIdentity,
    session: &'a str,
    cache_tail: bool,
}
impl WireProfile<'_> {
    #[must_use]
    pub const fn uses_subscription(self) -> bool {
        self.subscription
    }
    #[doc(hidden)]
    pub fn prepare_cached_wire<M: WireMessage>(
        self,
        head: &MessagesRequest,
        messages: &[M],
        streaming: bool,
        cache: Option<&WireCache>,
    ) -> Result<PreparedWire, ClaudeError> {
        self.prepare_cached_wire_stamped(head, messages, streaming, cache, None)
    }
    #[doc(hidden)]
    pub fn prepare_cached_wire_stamped<M: WireMessage>(
        self,
        head: &MessagesRequest,
        messages: &[M],
        streaming: bool,
        cache: Option<&WireCache>,
        stamp: Option<WireStamp>,
    ) -> Result<PreparedWire, ClaudeError> {
        let layout = cache.map_or_else(
            || MessageLayout::of(messages),
            |c| c.layout_stamped(messages, stamp),
        );
        let openai = openai_responses::is_openai_model(&head.model);
        let subscription = self.subscription && !openai;
        if !subscription && !openai {
            head.validate_cache_with(layout)?;
        }
        let wire = self.wire_body(head, messages, streaming, cache, stamp)?;
        Ok(PreparedWire {
            body: wire.body,
            messages: wire.messages,
            system: wire.system,
            tools: wire.tools,
            digests: wire.digests,
            thread: None,
            model: head.model.clone(),
            flags: WireFlags {
                openai,
                subscription,
                streaming,
                spliced: SplicedWire {
                    agent: !head.tools.is_empty() || head.thinking.is_some(),
                    compaction: head.compaction.is_some()
                        || messages.first().is_some_and(WireMessage::compacted),
                    context_management: head.context_management.is_some(),
                    effort_updates: head.effort_updates,
                    mid_conversation_system: layout.system_message,
                    structured_outputs: head
                        .output_config
                        .as_ref()
                        .is_some_and(|c| c.format.is_some()),
                    thinking: head.thinking.is_some(),
                    thinking_binding: head
                        .thinking
                        .as_ref()
                        .is_some_and(|t| t.get("block_binding").is_some()),
                    thinking_updates: head
                        .thinking
                        .as_ref()
                        .and_then(|t| t.get("display"))
                        .and_then(Value::as_str)
                        == Some("updates"),
                },
                tool_changes: layout.tool_changes(),
                speed: head.speed.is_some(),
                cache_keepalive: head.max_tokens == 0,
            },
        })
    }
    fn wire_body<M: WireMessage>(
        self,
        head: &MessagesRequest,
        messages: &[M],
        streaming: bool,
        cache: Option<&WireCache>,
        stamp: Option<WireStamp>,
    ) -> Result<WireBody, ClaudeError> {
        if self.subscription && !openai_responses::is_openai_model(&head.model) {
            let (body, messages) = subscription_wire::wire(
                head,
                messages,
                streaming,
                self.identity,
                self.session,
                self.cache_tail,
            )?;
            Ok(WireBody {
                body: WireBytes::Whole(Arc::new(body)),
                messages,
                system: None,
                tools: None,
                digests: None,
            })
        } else {
            let metadata = self.identity.api_metadata(self.session)?;
            api_body(head, messages, streaming, None, cache, stamp, &metadata)
        }
    }
}

#[derive(Clone)]
enum HttpConnection {
    Client(HttpClient),
    Transport(Arc<dyn transport::HttpTransport>),
}

#[derive(Clone)]
pub struct ClaudeClient {
    admission: Arc<admission::Admission>,
    http: HttpConnection,
    endpoint: Arc<str>,
    auth: ClientAuth,
    subscription_compatibility: bool,
    subscription_identity: Arc<SubscriptionIdentity>,
    subscription_session: Arc<str>,
    prompt_cache_key: Option<Arc<str>>,
    subscription_cache_tail: bool,
    request_gzip: bool,
    gzip_rejected: Arc<AtomicBool>,
    http_layer: Option<Arc<dyn transport::Layer>>,
    root: Option<Arc<Root>>,
    responses_api: bool,
    custom_endpoint: bool,
}

struct Root {
    prefetch: nanocode_sync::Slot<Prefetch>,
    session: String,
    sink: Arc<dyn RootRegion>,
}
type Buffered = Result<(StatusCode, HeaderMap, Result<Vec<u8>, HttpError>), HttpError>;
struct Prefetch {
    #[expect(dead_code, reason = "dropping the handle aborts the prefetch")]
    abort: Abort,
    body: u64,
    claim: nanocode_sync::oneshot::Sender<()>,
    response: nanocode_sync::oneshot::Receiver<Buffered>,
}
pub struct ArmedRoot {
    body: u64,
    checksum: u64,
    client: ClaudeClient,
    headers: HeaderMap,
    region: root_region::Region,
    root: Arc<Root>,
}
struct Abort(nanocode_sync::future::AbortHandle);
impl Drop for Abort {
    fn drop(&mut self) {
        self.0.abort();
    }
}

impl ClaudeClient {
    fn with_auth(http: HttpClient, endpoint: impl Into<String>, auth: ClientAuth) -> Self {
        Self {
            admission: Arc::default(),
            http: HttpConnection::Client(http),
            endpoint: Arc::from(endpoint.into()),
            auth,
            subscription_compatibility: false,
            subscription_identity: Arc::default(),
            subscription_session: Arc::from(nanocode_platform::uuid_v4().to_string()),
            prompt_cache_key: None,
            subscription_cache_tail: true,
            request_gzip: false,
            gzip_rejected: Arc::default(),
            http_layer: None,
            root: None,
            responses_api: false,
            custom_endpoint: false,
        }
    }
    pub fn new(http: HttpClient, endpoint: impl Into<String>, api_key: impl Into<String>) -> Self {
        Self::with_auth(
            http,
            endpoint,
            ClientAuth::ApiKey(Arc::from(api_key.into())),
        )
    }
    pub fn with_auth_headers(
        http: HttpClient,
        endpoint: impl Into<String>,
        headers: HeaderMap,
    ) -> Self {
        Self::with_auth(http, endpoint, ClientAuth::Headers(headers))
    }
    pub fn with_auth_provider(
        http: HttpClient,
        endpoint: impl Into<String>,
        provider: Arc<dyn ClaudeAuthProvider>,
    ) -> Self {
        Self::with_auth(http, endpoint, ClientAuth::Provider(provider))
    }
    #[cfg(not(target_family = "wasm"))]
    fn http_client_builder() -> nanocode_http::ClientBuilder {
        nanocode_tls::install_default_rustls_crypto_provider();
        nanocode_http::Client::builder()
            .http1_header_order(transport::HTTP1_HEADER_ORDER)
            .connect_timeout(MESSAGES_CONNECT_TIMEOUT)
            .read_timeout(MESSAGES_STREAM_IDLE_TIMEOUT)
            .head_timeout(MESSAGES_HEAD_TIMEOUT)
            .default_headers(nanocode_http::accept_encoding(
                nanocode_http::header::HeaderMap::new(),
            ))
    }
    #[cfg(not(target_family = "wasm"))]
    pub(crate) fn build_http_client(
        connect_timeout: Duration,
        idle_timeout: Duration,
    ) -> Result<HttpClient, nanocode_http::Error> {
        nanocode_tls::install_default_rustls_crypto_provider();
        nanocode_http::Client::builder()
            .http1_header_order(transport::HTTP1_HEADER_ORDER)
            .connect_timeout(connect_timeout)
            .read_timeout(idle_timeout)
            .default_headers(nanocode_http::accept_encoding(
                nanocode_http::header::HeaderMap::new(),
            ))
            .build()
    }
    #[cfg(not(target_family = "wasm"))]
    #[must_use]
    pub fn http_client() -> HttpClient {
        Self::http_client_builder()
            .build()
            .expect("the Claude HTTP client builds")
    }
    #[cfg(not(target_family = "wasm"))]
    #[must_use]
    pub fn custom_endpoint_http_client() -> HttpClient {
        Self::http_client_builder()
            .redirect(nanocode_http::redirect::Policy::none())
            .build()
            .expect("the custom endpoint HTTP client builds")
    }
    #[cfg(not(target_family = "wasm"))]
    pub fn messages_api(
        base_url: &str,
        api_key: impl Into<String>,
        connect_timeout: Duration,
        idle_timeout: Duration,
    ) -> Result<Self, nanocode_http::Error> {
        let http = Self::build_http_client(connect_timeout, idle_timeout)?;
        Ok(Self::new(
            http,
            format!("{}/messages", base_url.trim_end_matches('/')),
            api_key,
        ))
    }
    #[must_use]
    pub const fn with_responses_api(mut self) -> Self {
        self.responses_api = true;
        self
    }
    #[must_use]
    pub const fn with_custom_endpoint(mut self) -> Self {
        self.custom_endpoint = true;
        self
    }
    const fn speaks_responses(&self, wire: &PreparedWire) -> bool {
        self.responses_api || (!self.custom_endpoint && wire.flags.openai)
    }
    #[must_use]
    pub const fn with_request_gzip(mut self, enabled: bool) -> Self {
        self.request_gzip = enabled;
        self
    }
    #[must_use]
    pub fn with_transport(mut self, transport: impl transport::HttpTransport) -> Self {
        self.http = HttpConnection::Transport(Arc::new(transport));
        self
    }
    #[doc(hidden)]
    #[must_use]
    pub fn with_prompt_cache_key(mut self, key: &str) -> Self {
        self.prompt_cache_key = (!key.trim().is_empty()).then(|| Arc::from(key));
        self
    }
    #[must_use]
    pub fn with_http_layer(mut self, layer: impl transport::Layer) -> Self {
        self.http_layer = Some(Arc::new(layer));
        self
    }
    #[must_use]
    pub fn with_root_region(mut self, session: impl Into<String>, sink: impl RootRegion) -> Self {
        self.root = Some(Arc::new(Root {
            prefetch: nanocode_sync::Slot::default(),
            session: session.into(),
            sink: Arc::new(sink),
        }));
        self
    }
    #[must_use]
    pub fn for_session(mut self, session: &str) -> Self {
        if self.root.as_ref().is_some_and(|r| r.session != session) {
            self.root = None;
        }
        self
    }
    pub fn clear_root_region(&self) {
        if let Some(root) = &self.root {
            root.sink.store(None);
        }
    }
    pub async fn prefetch_root_region(&self, region: &[u8]) -> Result<(), ClaudeError> {
        if let Some(armed) = self.arm_root_region(region).await? {
            armed.fire();
        }
        Ok(())
    }
    pub async fn arm_root_region(&self, region: &[u8]) -> Result<Option<ArmedRoot>, ClaudeError> {
        let Some(root) = self.root.clone() else {
            return Ok(None);
        };
        let checksum = root_region::checksum(region).map_err(|e| proto(e.to_string()))?;
        let region = root_region::decode(region).map_err(|e| proto(e.to_string()))?;
        let mut headers = self.auth_headers().await?.0;
        for name in region.headers.keys() {
            headers.remove(name);
        }
        for (name, val) in &region.headers {
            headers.append(name, val.clone());
        }
        let mut client = self.clone();
        client.root = None;
        Ok(Some(ArmedRoot {
            body: nanocode_digest::xxh64(region.body.as_bytes(), 0),
            checksum,
            client,
            headers,
            region,
            root,
        }))
    }
    async fn adopt_root_region(
        &self,
        body: &RequestBody,
    ) -> Option<Result<HttpResponse, HttpError>> {
        let root = self.root.as_ref()?;
        let prefetch = root.prefetch.take()?;
        let Some(bytes) = body.as_bytes() else {
            root.sink.adopted(false);
            nanocode_trace::warn!("mapped root request skipped for a streamed body");
            return None;
        };
        let fresh = prefetch.body == nanocode_digest::xxh64(bytes, 0);
        root.sink.adopted(fresh);
        if !fresh {
            nanocode_trace::warn!("mapped root request stale");
            return None;
        }
        let _ = prefetch.claim.send(());
        match prefetch.response.await {
            Ok(buf) => {
                Some(buf.map(|(st, h, b)| HttpResponse::new(st, h, Box::pin(stream::iter([b])))))
            }
            Err(_) => {
                nanocode_trace::warn!("mapped root request dropped before its response");
                None
            }
        }
    }
    async fn auth_headers(&self) -> Result<(HeaderMap, Option<HeaderMap>), ClaudeError> {
        Ok(match &self.auth {
            ClientAuth::ApiKey(key) => (auth::api_key_headers(key)?, None),
            ClientAuth::Headers(h) => (h.clone(), None),
            ClientAuth::Provider(p) => {
                let h = p.headers().await?;
                (h.clone(), Some(h))
            }
        })
    }
    async fn send_http(
        &self,
        endpoint: &str,
        headers: HeaderMap,
        body: RequestBody,
        gzip: bool,
        anthropic_version: bool,
    ) -> Result<HttpResponse, HttpError> {
        let layer = self.http_layer.as_deref();
        match &self.http {
            HttpConnection::Client(c) => {
                transport::post(c, endpoint, headers, body, gzip, anthropic_version, layer).await
            }
            HttpConnection::Transport(t) => {
                transport::post_with(
                    t.as_ref(),
                    endpoint,
                    headers,
                    body,
                    anthropic_version,
                    layer,
                )
                .await
            }
        }
    }
    pub fn official(http: HttpClient, api_key: impl Into<String>) -> Self {
        Self::new(http, ANTHROPIC_MESSAGES_URL, api_key)
    }
    pub fn subscription(http: HttpClient, provider: Arc<dyn ClaudeAuthProvider>) -> Self {
        Self::with_auth_provider(http, ANTHROPIC_SUBSCRIPTION_MESSAGES_URL, provider)
            .subscription_compatibility()
    }
    #[must_use]
    pub const fn uses_subscription(&self) -> bool {
        self.subscription_compatibility
    }
    #[cfg_attr(target_family = "wasm", allow(clippy::missing_const_for_fn))]
    pub fn subscription_compatibility(mut self) -> Self {
        self.subscription_compatibility = true;
        #[cfg(not(target_family = "wasm"))]
        if let Ok(v) = std::env::var("PI_AI_CLAUDE_CODE_VERSION")
            && !v.is_empty()
        {
            Arc::make_mut(&mut self.subscription_identity).version = Some(v);
        }
        self
    }
    pub fn with_subscription_identity(mut self, identity: SubscriptionIdentity) -> Self {
        self.subscription_identity = Arc::new(identity);
        self
    }
    #[must_use]
    pub fn with_install_id(mut self, install: impl Into<String>) -> Self {
        Arc::make_mut(&mut self.subscription_identity).install_id = Some(install.into());
        self
    }
    pub fn session_digest(&self) -> Option<SessionDigest> {
        self.subscription_identity.session_digest()
    }
    #[doc(hidden)]
    pub fn bind_subscription_session(mut self, session: &str) -> Self {
        self.subscription_session = Arc::from(session);
        self
    }
    #[doc(hidden)]
    pub fn freeze_wire_profile(&self, automatic_cache: bool) -> FrozenWireProfile {
        let mut id = SubscriptionIdentity::clone(&self.subscription_identity);
        id.version = Some(id.version().to_owned());
        id.install_id
            .get_or_insert_with(|| self.subscription_session.to_string());
        id.platform.get_or_insert_with(|| {
            if cfg!(target_os = "macos") {
                "darwin"
            } else if cfg!(target_os = "windows") {
                "win32"
            } else {
                "linux"
            }
            .into()
        });
        id.arch.get_or_insert_with(|| {
            if cfg!(target_arch = "aarch64") {
                "arm64"
            } else if cfg!(target_arch = "x86") {
                "ia32"
            } else {
                "x64"
            }
            .into()
        });
        FrozenWireProfile {
            enabled: self.subscription_compatibility,
            identity: id,
            session: self.subscription_session.to_string(),
            cache_tail: self.subscription_compatibility
                && self.subscription_cache_tail
                && automatic_cache,
        }
    }
    #[doc(hidden)]
    pub fn restore_wire_profile(&self, profile: Option<&FrozenWireProfile>) -> Self {
        let mut c = self.clone();
        c.subscription_compatibility = profile.is_some_and(|p| p.enabled);
        c.subscription_cache_tail = profile.is_some_and(|p| p.cache_tail);
        if let Some(p) = profile {
            c.subscription_identity = Arc::new(p.identity.clone());
            c.subscription_session = Arc::from(p.session.as_str());
        }
        c
    }
    pub fn prepare_request(&self, request: &mut MessagesRequest) {
        if self.subscription_compatibility && !openai_responses::is_openai_model(&request.model) {
            subscription_wire::prepare(request, &self.subscription_identity);
        }
    }
    pub fn request_body(
        &self,
        request: &MessagesRequest,
        streaming: bool,
    ) -> Result<String, ClaudeError> {
        self.wire_profile()
            .wire_body(request, &request.messages, streaming, None, None)
            .map(|w| w.body.whole().to_owned())
    }
    #[doc(hidden)]
    pub fn encode_record(&self, record: &str) -> Result<String, ClaudeError> {
        if self.subscription_compatibility {
            subscription_wire::encode_record(record)
        } else {
            Ok(record.to_owned())
        }
    }
    #[doc(hidden)]
    pub fn encode_message(&self, message: &Message) -> Result<String, ClaudeError> {
        if self.subscription_compatibility {
            subscription_wire::encode_message(message)
        } else {
            Ok(serde_json::to_string(message)?)
        }
    }
    #[doc(hidden)]
    pub fn prepare_wire<M: WireMessage>(
        &self,
        head: &MessagesRequest,
        messages: &[M],
        streaming: bool,
    ) -> Result<PreparedWire, ClaudeError> {
        self.prepare_cached_wire(head, messages, streaming, None)
    }
    #[doc(hidden)]
    pub fn prepare_cached_wire<M: WireMessage>(
        &self,
        head: &MessagesRequest,
        messages: &[M],
        streaming: bool,
        cache: Option<&WireCache>,
    ) -> Result<PreparedWire, ClaudeError> {
        self.wire_profile()
            .prepare_cached_wire(head, messages, streaming, cache)
    }
    #[doc(hidden)]
    #[must_use]
    pub fn wire_profile(&self) -> WireProfile<'_> {
        WireProfile {
            subscription: self.subscription_compatibility,
            identity: &self.subscription_identity,
            session: &self.subscription_session,
            cache_tail: self.subscription_cache_tail,
        }
    }
    pub fn attach_thread<M: WireMessage>(
        &self,
        wire: &mut PreparedWire,
        head: &MessagesRequest,
        messages: &[M],
        turn: &ThreadTurn,
        cache: Option<&WireCache>,
    ) -> Result<(), ClaudeError> {
        let Some(param) = turn.param() else {
            wire.thread = None;
            return Ok(());
        };
        if self.subscription_compatibility {
            return Err(proto(
                "message threads need the Messages API wire, not the subscription wire",
            ));
        }
        let metadata = self
            .subscription_identity
            .api_metadata(&self.subscription_session)?;
        let cache = cache.filter(|_| matches!(param, ThreadParam::Create));
        wire.thread = Some(
            api_body(
                head,
                turn.new_messages(messages),
                wire.flags.streaming,
                Some(param),
                cache,
                None,
                &metadata,
            )?
            .body,
        );
        Ok(())
    }
    const fn decode_block(&self, block: &mut ContentBlock) {
        if self.subscription_compatibility
            && let ContentBlock::ToolUse { name, .. } = block
        {
            subscription_wire::strip(name);
        }
    }
    async fn post(&self, wire: &PreparedWire) -> Result<(HttpResponse, Vec<String>), ClaudeError> {
        let permit = self.admission.admit().await;
        self.post_with_permit(wire, permit, false).await
    }
    async fn post_with_permit(
        &self,
        wire: &PreparedWire,
        permit: admission::Permit,
        hedge: bool,
    ) -> Result<(HttpResponse, Vec<String>), ClaudeError> {
        let posted = self.post_admitted(wire, hedge).await;
        match &posted {
            Ok(_) => permit.accepted(),
            Err(e @ ClaudeError::Http { retry_after, .. }) if e.is_throttled() => {
                permit.throttled(*retry_after)
            }
            Err(_) => drop(permit),
        }
        posted
    }
    #[doc(hidden)]
    pub async fn admit(&self) -> AdmissionPermit {
        AdmissionPermit(self.admission.admit().await)
    }
    #[doc(hidden)]
    #[must_use]
    pub fn try_admit(&self) -> Option<AdmissionPermit> {
        self.admission.try_admit().map(AdmissionPermit)
    }
    #[doc(hidden)]
    pub async fn stream_admitted(
        &self,
        wire: &PreparedWire,
        permit: AdmissionPermit,
    ) -> Result<ClaudeStream, ClaudeError> {
        let (resp, creds) = self.post_with_permit(wire, permit.0, false).await?;
        self.stream_response_for(wire, resp, creds)
    }
    #[doc(hidden)]
    pub async fn stream_hedge(
        &self,
        wire: &PreparedWire,
        permit: AdmissionPermit,
    ) -> Result<ClaudeStream, ClaudeError> {
        let (resp, creds) = self.post_with_permit(wire, permit.0, true).await?;
        self.stream_response_for(wire, resp, creds)
    }
    pub fn wire_headers(
        &self,
        headers: HeaderMap,
        wire: &PreparedWire,
        hedge: bool,
    ) -> Result<HeaderMap, ClaudeError> {
        if self.speaks_responses(wire) {
            return openai_responses::wire_headers(headers, hedge);
        }
        let mut h = messages_headers(
            headers,
            wire,
            self.subscription_compatibility
                .then_some(&*self.subscription_identity),
            &self.subscription_session,
            hedge,
        )?;
        if self.custom_endpoint {
            h.entry("anthropic-version")
                .or_insert(HeaderValue::from_static(ANTHROPIC_VERSION));
            h.entry(CONTENT_TYPE)
                .or_insert(HeaderValue::from_static("application/json"));
        }
        Ok(h)
    }
    async fn post_admitted(
        &self,
        wire: &PreparedWire,
        hedge: bool,
    ) -> Result<(HttpResponse, Vec<String>), ClaudeError> {
        let (mut retried, mut throttled, mut credentials) =
            (false, Vec::new(), Vec::<String>::new());
        let speaks_oai = self.speaks_responses(wire);
        let endpoint: Cow<'_, str> = if speaks_oai {
            Cow::Owned(openai_responses::endpoint_url(
                &self.endpoint,
                &wire.model,
                self.subscription_compatibility,
            )?)
        } else {
            Cow::Borrowed(&self.endpoint)
        };
        let openai_body = if speaks_oai {
            let resolved = if wire.planned() {
                Some(wire.resolved().await?)
            } else {
                None
            };
            let active = resolved.as_ref().unwrap_or(wire);
            let cache_key = self
                .prompt_cache_key
                .as_deref()
                .unwrap_or(&self.subscription_session);
            Some(openai_responses::build_request_body(
                active.sent_body().as_bytes(),
                cache_key,
                true,
            )?)
        } else {
            None
        };
        loop {
            let (raw_headers, provider_headers) = self.auth_headers().await?;
            let headers = self.wire_headers(raw_headers, wire, hedge)?;
            collect_credentials(&headers, &mut credentials);
            let body = if let Some(bytes) = &openai_body {
                RequestBody::from(bytes.clone())
            } else if self.root.is_some() || self.gzip_request_body(wire.sent_len()) {
                wire.contiguous_request_body()
            } else {
                wire.request_body()
            };
            let adopted = if speaks_oai || hedge || retried || !wire.flags.streaming {
                None
            } else {
                self.adopt_root_region(&body).await
            };
            if let Some(root) = self.root.as_ref().filter(|_| {
                !speaks_oai
                    && wire.flags.spliced.agent
                    && wire.flags.streaming
                    && !hedge
                    && adopted.is_none()
            }) && let Some(bytes) = body.as_bytes()
            {
                let mut kept = headers.clone();
                let drop_keys: Vec<_> = kept
                    .iter()
                    .filter(|(n, v)| *n == AUTHORIZATION || *n == "x-api-key" || v.is_sensitive())
                    .map(|(n, _)| n.clone())
                    .collect();
                for name in drop_keys {
                    kept.remove(name);
                }
                root.sink
                    .store(Some(root_region::encode(&self.endpoint, &kept, bytes)));
            }
            let gzip = !speaks_oai
                && body
                    .as_bytes()
                    .is_some_and(|b| self.gzip_request_body(b.len()));
            let resp = match adopted {
                Some(r) => r?,
                None => {
                    self.send_http(&endpoint, headers, body, gzip, !speaks_oai)
                        .await?
                }
            };
            if resp.status() == StatusCode::UNAUTHORIZED
                && !retried
                && let (ClientAuth::Provider(p), Some(ph)) = (&self.auth, provider_headers.as_ref())
                && p.recover_unauthorized(ph).await?
            {
                retried = true;
                continue;
            }
            if resp.status() == StatusCode::TOO_MANY_REQUESTS
                && let (ClientAuth::Provider(p), Some(ph)) = (&self.auth, provider_headers.as_ref())
                && let Some(cred) = auth::credential(ph)
                && (!throttled.contains(cred) || sim::mutated(sim::Mutation::RetriesThrottled))
                && p.recover_throttled(ph, resp.headers()).await?
            {
                throttled.push(cred.clone());
                continue;
            }
            if !resp.status().is_success() {
                let status = resp.status().as_u16();
                let retry_after = retry_after(resp.headers());
                let should_retry = retry::should_retry(resp.headers());
                let from_anthropic = resp
                    .headers()
                    .get("request-id")
                    .and_then(|v| v.to_str().ok())
                    .is_some_and(|id| id.starts_with("req_"))
                    || resp.headers().contains_key("cf-ray");
                let mut body = resp.text().await?;
                if gzip && rejects_gzip(status, from_anthropic, &body) {
                    self.gzip_rejected.store(true, Ordering::Relaxed);
                    nanocode_trace::warn!(
                        target: "nanocode_claude",
                        status,
                        from_anthropic,
                        "Claude Messages rejected a gzip request body; resending it and later requests uncompressed"
                    );
                    continue;
                }
                nanocode_sync::sort::insertion_by(&mut credentials, |a, b| b.len().cmp(&a.len()));
                for cred in &credentials {
                    body = body.replace(cred, "[redacted]");
                }
                return Err(ClaudeError::Http {
                    status,
                    body,
                    retry_after,
                    should_retry,
                });
            }
            nanocode_sync::sort::insertion_by(&mut credentials, |a, b| b.len().cmp(&a.len()));
            return Ok((resp, credentials));
        }
    }
    fn gzip_request_body(&self, bytes: usize) -> bool {
        cfg!(not(target_family = "wasm"))
            && self.request_gzip
            && matches!(self.http, HttpConnection::Client(_))
            && bytes >= GZIP_MIN_BODY_BYTES
            && !self.gzip_rejected.load(Ordering::Relaxed)
            && nanocode_url::Url::parse(&self.endpoint)
                .is_ok_and(|u| u.host_str() == Some(FIRST_PARTY_HOST))
    }
    pub fn can_preconnect(&self) -> bool {
        matches!(
            (&self.http, &self.http_layer),
            (HttpConnection::Client(_), None)
        )
    }
    pub async fn preconnect(&self) -> Result<(), ClaudeError> {
        match (&self.http, &self.http_layer) {
            (HttpConnection::Client(c), None) => transport::preconnect(c, &self.endpoint)
                .await
                .map_err(ClaudeError::Transport),
            _ => Ok(()),
        }
    }
    pub async fn create(&self, request: &MessagesRequest) -> Result<MessageResponse, ClaudeError> {
        let wire = self.prepare_wire(request, &request.messages, false)?;
        self.create_prepared(&wire).await
    }
    #[doc(hidden)]
    pub async fn create_prepared(
        &self,
        wire: &PreparedWire,
    ) -> Result<MessageResponse, ClaudeError> {
        if self.speaks_responses(wire) {
            let (resp, creds) = self.post(wire).await?;
            let mut stream = openai_responses::stream_response(resp, creds, wire.model.clone())?;
            let first = stream
                .next()
                .await
                .transpose()?
                .ok_or(ClaudeError::IncompleteStream)?;
            let mut msg = collect_stream(first, stream).await?;
            msg.usage.count_iterations();
            return Ok(msg);
        }
        let mut resp: MessageResponse = self.post(wire).await?.0.json().await?;
        for blk in &mut resp.content {
            self.decode_block(blk);
        }
        resp.usage.count_iterations();
        Ok(resp)
    }
    pub async fn stream(&self, request: &MessagesRequest) -> Result<ClaudeStream, ClaudeError> {
        let wire = self.prepare_wire(request, &request.messages, true)?;
        self.stream_prepared(&wire).await
    }
    #[doc(hidden)]
    pub async fn stream_prepared(&self, wire: &PreparedWire) -> Result<ClaudeStream, ClaudeError> {
        let (resp, creds) = self.post(wire).await?;
        self.stream_response_for(wire, resp, creds)
    }
    fn stream_response_for(
        &self,
        wire: &PreparedWire,
        resp: HttpResponse,
        creds: Vec<String>,
    ) -> Result<ClaudeStream, ClaudeError> {
        if self.speaks_responses(wire) {
            return openai_responses::stream_response(resp, creds, wire.model.clone());
        }
        self.stream_response(resp, creds)
    }
    fn stream_response(
        &self,
        mut resp: HttpResponse,
        creds: Vec<String>,
    ) -> Result<ClaudeStream, ClaudeError> {
        let events = resp.take_events();
        let is_sse = resp
            .headers()
            .get(CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.split(';').next())
            .is_some_and(|v| v.trim().eq_ignore_ascii_case("text/event-stream"));
        if !is_sse {
            return Err(proto("expected text/event-stream response"));
        }
        let decode_sub = self.subscription_compatibility;
        let sse = SseState::new(resp.bytes_stream(), creds, events);
        Ok(Box::pin(stream::unfold(Some(sse), move |st| async move {
            let mut st = st?;
            loop {
                let frame = match st.pop_frame() {
                    Ok(f) => f,
                    Err(e) => return Some((Err(redact_error(e, &st.credentials)), None)),
                };
                if let Some(frame) = frame {
                    match st.handled_event(&frame) {
                        Ok(Some(fut)) => {
                            if let Err(e) = fut.await {
                                return Some((Err(ClaudeError::Transport(e.into())), None));
                            }
                            continue;
                        }
                        Ok(None) => {}
                        Err(e) => return Some((Err(redact_error(e, &st.credentials)), None)),
                    }
                    let ev = match st.decode(&frame) {
                        Ok(StreamEvent::Error { error }) => Err(ClaudeError::StreamError {
                            kind: error.kind,
                            message: error.message,
                        }),
                        other => other,
                    };
                    match ev {
                        Ok(StreamEvent::Other | StreamEvent::Ping) => continue,
                        Ok(StreamEvent::MessageStop) => {
                            let mut r = st.response;
                            nanocode_platform::spawn(async move {
                                while let Some(Ok(_)) = r.next().await {}
                            });
                            return Some((Ok(StreamEvent::MessageStop), None));
                        }
                        Err(e) => return Some((Err(redact_error(e, &st.credentials)), None)),
                        Ok(mut ev) => {
                            if decode_sub {
                                match &mut ev {
                                    StreamEvent::ContentBlockStart {
                                        content_block: ContentBlock::ToolUse { name, .. },
                                        ..
                                    } => {
                                        subscription_wire::strip(name);
                                    }
                                    StreamEvent::MessageStart { message } => {
                                        for blk in &mut message.content {
                                            if let ContentBlock::ToolUse { name, .. } = blk {
                                                subscription_wire::strip(name);
                                            }
                                        }
                                    }
                                    _ => {}
                                }
                            }
                            return Some((Ok(ev), Some(st)));
                        }
                    }
                }
                match st.response.next().await {
                    Some(Ok(chunk)) => st.push(&chunk),
                    None => return Some((Err(ClaudeError::IncompleteStream), None)),
                    Some(Err(e)) => return Some((Err(ClaudeError::Transport(e)), None)),
                }
            }
        })))
    }
}

fn collect_credentials(headers: &HeaderMap, creds: &mut Vec<String>) {
    let mut add = |s: &str| {
        if !s.is_empty() && !creds.iter().any(|c| c == s) {
            creds.push(s.to_owned());
        }
    };
    for (name, val) in headers {
        if name == AUTHORIZATION || name == "x-api-key" || val.is_sensitive() {
            let text = String::from_utf8_lossy(val.as_bytes());
            add(&text);
            if name == AUTHORIZATION
                && let Some((_, tok)) = text.split_once(' ')
            {
                add(tok.trim());
            }
        }
    }
}

impl ArmedRoot {
    #[must_use]
    pub const fn checksum(&self) -> u64 {
        self.checksum
    }
    pub fn fire(self) {
        let Self {
            body,
            client,
            headers,
            region,
            root,
            ..
        } = self;
        let (sender, response) = nanocode_sync::oneshot::channel();
        let (claim, claimed) = nanocode_sync::oneshot::channel::<()>();
        let (posting, abort) = nanocode_sync::future::abortable(async move {
            let posted = client
                .send_http(&region.endpoint, headers, region.body.into(), false, true)
                .await;
            let buffered = match posted {
                Ok(resp) => {
                    let (st, h) = (resp.status(), resp.headers().clone());
                    Ok((st, h, resp.bytes().await))
                }
                Err(e) => Err(e),
            };
            if claimed.await.is_ok() {
                drop(sender.send(buffered));
            }
        });
        root.prefetch.put(Prefetch {
            abort: Abort(abort),
            body,
            claim,
            response,
        });
        let mut posting = Box::pin(posting);
        if posting
            .as_mut()
            .poll(&mut Context::from_waker(Waker::noop()))
            .is_pending()
        {
            nanocode_platform::spawn(async move {
                let _ = posting.await;
            });
        }
    }
}

#[doc(hidden)]
pub struct AdmissionPermit(admission::Permit);

#[doc(hidden)]
pub fn messages_headers(
    mut headers: HeaderMap,
    wire: &PreparedWire,
    subscription: Option<&SubscriptionIdentity>,
    session: &str,
    hedge: bool,
) -> Result<HeaderMap, ClaudeError> {
    let mut betas = Vec::new();
    let add_beta = |betas: &mut Vec<&str>, b: &'static str| {
        if !betas.contains(&b) {
            betas.push(b);
        }
    };
    for value in headers.get_all("anthropic-beta") {
        let text = value.to_str().map_err(|_| {
            ClaudeAuthUnavailable::new(
                "the Claude authentication anthropic-beta header is not visible ASCII",
            )
        })?;
        for b in text.split(',').map(str::trim).filter(|b| !b.is_empty()) {
            if !betas.contains(&b) {
                betas.push(b);
            }
        }
    }
    let f = &wire.flags;
    let s = &f.spliced;
    if subscription.is_some() {
        let defaults: &[&str] = if s.agent {
            &[
                "claude-code-20250219",
                "oauth-2025-04-20",
                "interleaved-thinking-2025-05-14",
                "thinking-token-count-2026-05-13",
                "context-management-2025-06-27",
                "prompt-caching-scope-2026-01-05",
                "mid-conversation-system-2026-04-07",
            ]
        } else {
            &[
                "oauth-2025-04-20",
                "interleaved-thinking-2025-05-14",
                "thinking-token-count-2026-05-13",
                "context-management-2025-06-27",
                "prompt-caching-scope-2026-01-05",
                STRUCTURED_OUTPUTS_BETA,
            ]
        };
        let extras = std::mem::take(&mut betas);
        betas.extend_from_slice(defaults);
        if s.agent && s.thinking {
            add_beta(&mut betas, "effort-2025-11-24");
        }
        if s.agent {
            add_beta(&mut betas, "fallback-credit-2026-06-01");
        }
        for b in extras {
            if !betas.contains(&b) {
                betas.push(b);
            }
        }
    }
    if s.thinking {
        for b in [
            "interleaved-thinking-2025-05-14",
            "thinking-token-count-2026-05-13",
            "effort-2025-11-24",
        ] {
            add_beta(&mut betas, b);
        }
    }
    for (on, b) in [
        (s.context_management, "context-management-2025-06-27"),
        (s.thinking_updates, "thinking-display-updates-2026-08-18"),
        (s.thinking_binding, THINKING_BINDING_BETA),
        (f.speed, FAST_MODE_BETA),
        (s.effort_updates, EFFORT_UPDATES_BETA),
        (s.compaction, COMPACTION_BETA),
        (f.tool_changes, INLINE_TOOLS_BETA),
        (
            s.mid_conversation_system,
            "mid-conversation-system-2026-04-07",
        ),
        (s.structured_outputs, STRUCTURED_OUTPUTS_BETA),
        (f.cache_keepalive, "cache-keepalive-2026-09-03"),
        (wire.thread.is_some(), MESSAGE_THREADS_BETA),
    ] {
        if on {
            add_beta(&mut betas, b);
        }
    }
    if !betas.is_empty() {
        let val = HeaderValue::from_str(&betas.join(",")).map_err(|_| {
            ClaudeAuthUnavailable::new("the combined anthropic-beta header is invalid")
        })?;
        headers.insert("anthropic-beta", val);
    }
    if let Some(id) = subscription {
        for (name, val) in [
            ("x-app", "cli"),
            ("x-stainless-lang", "js"),
            ("x-stainless-runtime", "node"),
            ("x-stainless-runtime-version", "v26.12.1"),
            (
                "x-stainless-package-version",
                subscription_wire::CLAUDE_CODE_SDK_VERSION,
            ),
            ("x-stainless-retry-count", "0"),
            ("accept", "application/json"),
            ("accept-encoding", "gzip, deflate, br, zstd"),
            ("connection", "keep-alive"),
            ("anthropic-dangerous-direct-browser-access", "true"),
        ] {
            headers.insert(name, HeaderValue::from_static(val));
        }
        for (name, val) in [
            (
                "user-agent",
                format!("claude-cli/{} (external, cli)", id.version()),
            ),
            (
                "x-stainless-timeout",
                MESSAGES_HEAD_TIMEOUT.as_secs().to_string(),
            ),
            ("x-stainless-os", id.os()),
            ("x-stainless-arch", id.arch()),
            ("x-claude-code-session-id", session.to_owned()),
        ] {
            headers.insert(
                name,
                HeaderValue::from_str(&val)
                    .map_err(|_| proto("invalid subscription wire header"))?,
            );
        }
        headers.remove("x-claude-code-request-class");
    } else {
        headers.insert(
            "x-claude-code-session-id",
            HeaderValue::from_str(session)
                .map_err(|_| proto("invalid Claude Code session header"))?,
        );
    }
    if hedge {
        headers.insert(HEDGE_HEADER, HeaderValue::from_static("1"));
    }
    Ok(headers)
}

#[doc(hidden)]
#[derive(Clone, Copy, Debug, Default)]
pub struct SplicedWire {
    pub agent: bool,
    pub compaction: bool,
    pub context_management: bool,
    pub effort_updates: bool,
    pub mid_conversation_system: bool,
    pub structured_outputs: bool,
    pub thinking: bool,
    pub thinking_binding: bool,
    pub thinking_updates: bool,
}

#[derive(Clone, Copy, Debug, Default)]
struct WireFlags {
    openai: bool,
    subscription: bool,
    streaming: bool,
    spliced: SplicedWire,
    tool_changes: bool,
    speed: bool,
    cache_keepalive: bool,
}

#[derive(Clone, Debug)]
pub struct PreparedWire {
    body: WireBytes,
    messages: Range<usize>,
    system: Option<Encoding>,
    tools: Option<Encoding>,
    digests: Option<(Hash, Hash)>,
    thread: Option<WireBytes>,
    model: String,
    flags: WireFlags,
}

#[derive(Clone, Debug)]
enum WireBytes {
    Whole(Arc<String>),
    Joined(Arc<Joined>),
    Plan(Arc<wire_plan::Plan>),
}

#[derive(Debug)]
struct Joined {
    head: String,
    sealed: Arc<[wire_cache::SealedChunk]>,
    messages_tail: Arc<String>,
    messages_len: usize,
    tail: String,
    whole: OnceLock<String>,
}
impl Joined {
    fn len(&self) -> usize {
        self.head.len() + self.messages_len + self.tail.len()
    }
    fn concat(&self) -> String {
        let mut out = String::with_capacity(self.len());
        out.push_str(&self.head);
        for (i, chunk) in self.sealed.iter().enumerate() {
            if i > 0 {
                out.push(',');
            }
            match chunk {
                wire_cache::SealedChunk::Plain(_, t) => out.push_str(t),
                wire_cache::SealedChunk::External(e) => {
                    out.push_str(&e.read().expect("external wire chunk"))
                }
            }
        }
        if !self.messages_tail.is_empty() {
            if !self.sealed.is_empty() {
                out.push(',');
            }
            out.push_str(&self.messages_tail);
        }
        out.push_str(&self.tail);
        assert_eq!(out.len(), self.len());
        out
    }
    fn push_message_pieces<'a>(&'a self, pieces: &mut Vec<(&'a str, wire_plan::Kind)>) {
        if self
            .sealed
            .iter()
            .any(|c| matches!(c, wire_cache::SealedChunk::External(_)))
        {
            let m = self.head.len();
            pieces.push((
                &WireBytes::joined_whole(self)[m..m + self.messages_len],
                wire_plan::Kind::Message,
            ));
            return;
        }
        for (i, chunk) in self.sealed.iter().enumerate() {
            if i > 0 {
                pieces.push((",", wire_plan::Kind::Message));
            }
            if let wire_cache::SealedChunk::Plain(_, t) = chunk {
                pieces.push((t, wire_plan::Kind::Message));
            }
        }
        if !self.messages_tail.is_empty() {
            if !self.sealed.is_empty() {
                pieces.push((",", wire_plan::Kind::Message));
            }
            pieces.push((&self.messages_tail, wire_plan::Kind::Message));
        }
    }
    fn slice(&self, range: Range<usize>) -> &str {
        let (m, t) = (self.head.len(), self.head.len() + self.messages_len);
        if range.end <= m {
            return &self.head[range];
        }
        if range.start >= m && range.end <= t {
            return if self.sealed.is_empty() {
                &self.messages_tail[range.start - m..range.end - m]
            } else {
                &WireBytes::joined_whole(self)[range]
            };
        }
        assert!(range.start >= t);
        &self.tail[range.start - t..range.end - t]
    }
}

enum JoinedChunk {
    Head(Arc<Joined>),
    Sealed(Arc<str>),
    MessagesTail(Arc<String>),
    Tail(Arc<Joined>),
    Whole(Arc<Joined>),
    Scratch(Arc<Vec<u8>>),
}
impl AsRef<[u8]> for JoinedChunk {
    fn as_ref(&self) -> &[u8] {
        match self {
            Self::Head(j) => j.head.as_bytes(),
            Self::Sealed(c) => c.as_bytes(),
            Self::MessagesTail(t) => t.as_bytes(),
            Self::Tail(j) => j.tail.as_bytes(),
            Self::Whole(j) => WireBytes::joined_whole(j).as_bytes(),
            Self::Scratch(b) => b.as_slice(),
        }
    }
}

struct JoinedSource(Arc<Joined>);
struct JoinedParts {
    joined: Arc<Joined>,
    step: usize,
    at: usize,
    by_ref: bool,
    scratch: Arc<Vec<u8>>,
    decoder: nanocode_zstd::StreamingDecoder,
}
type PartPoll = Poll<Option<Result<BodyPart, layer::Error>>>;
fn ready_part(bytes: Bytes, cache_id: Option<u64>) -> PartPoll {
    Poll::Ready(Some(Ok(BodyPart { bytes, cache_id })))
}
impl JoinedParts {
    fn new(joined: Arc<Joined>, by_ref: bool) -> Self {
        Self {
            joined,
            step: 0,
            at: 0,
            by_ref,
            scratch: Arc::new(Vec::new()),
            decoder: nanocode_zstd::StreamingDecoder::default(),
        }
    }
    fn read_external(&mut self, ext: &ExternalChunk) -> Bytes {
        if Arc::get_mut(&mut self.scratch).is_none() {
            self.scratch = Arc::new(Vec::new());
        }
        let buf = Arc::make_mut(&mut self.scratch);
        if let Some(blob) = ext.spilled_blob() {
            let end = blob.len().min(self.at + BODY_PIECE);
            wire_cache::sized(buf, end - self.at);
            assert!(blob.read_at(self.at, buf));
            if end < blob.len() {
                self.at = end;
                self.step -= 1;
            } else {
                self.at = 0;
            }
        } else {
            assert!(ext.read_bytes_into_with(buf, &mut self.decoder));
        }
        Bytes::from_owner(JoinedChunk::Scratch(Arc::clone(&self.scratch)))
    }
}
impl Stream for JoinedParts {
    type Item = Result<BodyPart, layer::Error>;
    fn poll_next(self: Pin<&mut Self>, _: &mut Context<'_>) -> PartPoll {
        let this = self.get_mut();
        let j = Arc::clone(&this.joined);
        let sealed_steps = j.sealed.len() * 2;
        loop {
            let step = this.step;
            this.step += 1;
            if step == 0 {
                if !j.head.is_empty() {
                    return ready_part(Bytes::from_owner(JoinedChunk::Head(j)), None);
                }
                continue;
            }
            let rel = step - 1;
            if rel < sealed_steps {
                let idx = rel / 2;
                if rel.is_multiple_of(2) {
                    if idx > 0 {
                        return ready_part(Bytes::from_static(b","), None);
                    }
                    continue;
                }
                return match &j.sealed[idx] {
                    wire_cache::SealedChunk::Plain(id, t) => ready_part(
                        Bytes::from_owner(JoinedChunk::Sealed(Arc::clone(t))),
                        Some(*id),
                    ),
                    wire_cache::SealedChunk::External(e) if this.by_ref && e.is_wire_store() => {
                        ready_part(Bytes::new(), Some(e.id()))
                    }
                    wire_cache::SealedChunk::External(e) => ready_part(this.read_external(e), None),
                };
            }
            match rel - sealed_steps {
                0 if !j.messages_tail.is_empty() && !j.sealed.is_empty() => {
                    return ready_part(Bytes::from_static(b","), None);
                }
                1 if !j.messages_tail.is_empty() => {
                    return ready_part(
                        Bytes::from_owner(JoinedChunk::MessagesTail(Arc::clone(&j.messages_tail))),
                        None,
                    );
                }
                2 if !j.tail.is_empty() => {
                    return ready_part(Bytes::from_owner(JoinedChunk::Tail(j)), None);
                }
                0..=2 => {}
                _ => return Poll::Ready(None),
            }
        }
    }
}
impl BodySource for JoinedSource {
    fn length(&self) -> u64 {
        self.0.len() as u64
    }
    fn open(&self) -> BodyChunks {
        Box::pin(JoinedParts::new(Arc::clone(&self.0), false).map(|p| p.map(|p| p.bytes)))
    }
    fn open_parts(&self) -> BodyParts {
        Box::pin(JoinedParts::new(Arc::clone(&self.0), true))
    }
}

impl WireBytes {
    fn len(&self) -> usize {
        match self {
            Self::Whole(b) => b.len(),
            Self::Joined(j) => j.len(),
            Self::Plan(p) => p.length(),
        }
    }
    fn joined_whole(j: &Joined) -> &str {
        j.whole.get_or_init(|| j.concat())
    }
    fn whole(&self) -> &str {
        match self {
            Self::Whole(b) => b,
            Self::Joined(j) => Self::joined_whole(j),
            Self::Plan(p) => p.whole(),
        }
    }
    fn slice(&self, range: Range<usize>) -> &str {
        match self {
            Self::Whole(b) => &b[range],
            Self::Joined(j) => j.slice(range),
            Self::Plan(p) => &p.whole()[range],
        }
    }
}

struct SharedBody(Arc<String>);
impl AsRef<[u8]> for SharedBody {
    fn as_ref(&self) -> &[u8] {
        self.0.as_bytes()
    }
}

impl PreparedWire {
    #[doc(hidden)]
    #[must_use]
    pub fn planned(&self) -> bool {
        matches!(&self.body, WireBytes::Plan(p) if !p.resolved())
    }
    #[doc(hidden)]
    pub async fn resolved(&self) -> Result<Self, ClaudeError> {
        let WireBytes::Plan(plan) = &self.body else {
            return Ok(self.clone());
        };
        let body = plan.collected().await?;
        assert_eq!(body.len(), plan.length());
        Ok(Self {
            body: WireBytes::Whole(Arc::new(body)),
            ..self.clone()
        })
    }
    #[doc(hidden)]
    #[must_use]
    pub fn spliced(body: String, flags: SplicedWire) -> Self {
        let model = (!body.is_empty())
            .then(|| {
                serde_json::from_str::<Value>(&body)
                    .ok()?
                    .get("model")?
                    .as_str()
                    .map(str::to_owned)
            })
            .flatten()
            .unwrap_or_default();
        let openai = openai_responses::is_openai_model(&model);
        Self {
            body: WireBytes::Whole(Arc::new(body)),
            messages: 0..0,
            system: None,
            tools: None,
            digests: None,
            thread: None,
            model,
            flags: WireFlags {
                openai,
                streaming: true,
                spliced: flags,
                ..WireFlags::default()
            },
        }
    }
    pub fn body(&self) -> &str {
        self.body.whole()
    }
    pub const fn wire_digests(&self) -> Option<(Hash, Hash)> {
        self.digests
    }
    pub fn sent_body(&self) -> &str {
        self.thread.as_ref().unwrap_or(&self.body).whole()
    }
    fn sent_len(&self) -> usize {
        self.thread.as_ref().unwrap_or(&self.body).len()
    }
    #[must_use]
    pub fn request_body(&self) -> RequestBody {
        match self.thread.as_ref().unwrap_or(&self.body) {
            WireBytes::Whole(b) => Bytes::from_owner(SharedBody(Arc::clone(b))).into(),
            WireBytes::Joined(j) => RequestBody::shared(Arc::new(JoinedSource(Arc::clone(j)))),
            WireBytes::Plan(p) => {
                RequestBody::shared(Arc::new(wire_plan::Source::from(Arc::clone(p))))
            }
        }
    }
    fn contiguous_request_body(&self) -> RequestBody {
        match self.thread.as_ref().unwrap_or(&self.body) {
            WireBytes::Joined(j) if j.whole.get().is_some() => {
                Bytes::from_owner(JoinedChunk::Whole(Arc::clone(j))).into()
            }
            WireBytes::Joined(j) => Bytes::from(j.concat()).into(),
            _ => self.request_body(),
        }
    }
    fn pieces(&self) -> Box<dyn Iterator<Item = (&str, wire_plan::Kind)> + '_> {
        if let WireBytes::Plan(p) = &self.body {
            return Box::new(p.pieces());
        }
        let mut cuts = vec![(self.messages.clone(), wire_plan::Kind::Message)];
        cuts.extend(
            self.system
                .iter()
                .map(|s| (s.range.clone(), wire_plan::Kind::System)),
        );
        cuts.extend(
            self.tools
                .iter()
                .map(|s| (s.range.clone(), wire_plan::Kind::Tools)),
        );
        nanocode_sync::sort::insertion_by(&mut cuts, |a, b| a.0.start.cmp(&b.0.start));
        let (mut pieces, mut from) = (Vec::with_capacity(cuts.len() * 2 + 1), 0);
        for (range, kind) in cuts {
            assert!(from <= range.start);
            pieces.push((self.body.slice(from..range.start), wire_plan::Kind::Literal));
            from = range.end;
            if kind == wire_plan::Kind::Message
                && let WireBytes::Joined(j) = &self.body
                && range == (j.head.len()..j.head.len() + j.messages_len)
            {
                j.push_message_pieces(&mut pieces);
            } else {
                pieces.push((self.body.slice(range), kind));
            }
        }
        pieces.push((
            self.body.slice(from..self.body.len()),
            wire_plan::Kind::Literal,
        ));
        assert_eq!(
            pieces.iter().map(|(p, _)| p.len()).sum::<usize>(),
            self.body.len()
        );
        Box::new(pieces.into_iter())
    }
    pub fn durable_input(&self) -> Result<Box<RawValue>, ClaudeError> {
        #[derive(Serialize)]
        struct Digest<'a> {
            wire: &'a str,
            digest: String,
            bytes: usize,
            conversation: String,
            prefix: String,
        }
        let (conversation, sent) = self.digests.unwrap_or_else(|| self.stream_digests());
        let prefix = self.prefix_digest();
        let mut whole = Blake3::new();
        whole
            .update(prefix.as_bytes())
            .update(conversation.as_bytes())
            .update(sent.as_bytes());
        Ok(serde_json::value::to_raw_value(&Digest {
            wire: self.wire_name(),
            digest: whole.finalize().to_hex().to_string(),
            bytes: self.body.len(),
            conversation: conversation.to_hex().to_string(),
            prefix: prefix.to_hex().to_string(),
        })?)
    }
    fn prefix_digest(&self) -> Hash {
        let (mut literal, mut parts, mut at) = (Blake3::new(), Blake3::new(), 0_u64);
        let items: Box<dyn Iterator<Item = (&str, wire_plan::Kind)> + '_> = match &self.body {
            WireBytes::Plan(p) => Box::new(p.literal_pieces()),
            _ => self.pieces(),
        };
        for (piece, kind) in items {
            let span = match kind {
                wire_plan::Kind::Literal => {
                    literal.update(piece.as_bytes());
                    at += piece.len() as u64;
                    continue;
                }
                wire_plan::Kind::Message => continue,
                wire_plan::Kind::System => self.system.as_ref(),
                wire_plan::Kind::Tools => self.tools.as_ref(),
            };
            let d = span
                .and_then(|s| s.digest)
                .unwrap_or_else(|| nanocode_digest::blake3(piece.as_bytes()));
            parts.update(&at.to_le_bytes()).update(d.as_bytes());
        }
        let mut prefix = Blake3::new();
        prefix
            .update(literal.finalize().as_bytes())
            .update(parts.finalize().as_bytes());
        prefix.finalize()
    }
    #[must_use]
    pub fn same_conversation(&self, recorded: &str) -> bool {
        #[derive(Deserialize)]
        struct Digest {
            wire: String,
            conversation: Option<String>,
        }
        serde_json::from_str::<Digest>(recorded).is_ok_and(|d| {
            d.wire == self.wire_name()
                && d.conversation.is_some_and(|rec| {
                    self.digests
                        .is_some_and(|(c, _)| rec == c.to_hex().as_str())
                        || rec == self.stream_digests().0.to_hex().as_str()
                })
        })
    }
    fn stream_digests(&self) -> (Hash, Hash) {
        assert!(!self.planned());
        let (mut hasher, mut markers, mut kept_bytes) = (Blake3::new(), Blake3::new(), 0_u64);
        for (mut rest, _) in self
            .pieces()
            .filter(|(_, k)| *k == wire_plan::Kind::Message)
        {
            while let Some((kept, after)) = cache_marker(rest) {
                hasher.update(kept.as_bytes());
                kept_bytes += kept.len() as u64;
                let marker = &rest[kept.len()..rest.len() - after.len()];
                markers
                    .update(&kept_bytes.to_le_bytes())
                    .update(&(marker.len() as u64).to_le_bytes())
                    .update(marker.as_bytes());
                rest = after;
            }
            hasher.update(rest.as_bytes());
            kept_bytes += rest.len() as u64;
        }
        (hasher.finalize(), markers.finalize())
    }
    const fn wire_name(&self) -> &'static str {
        if self.flags.openai {
            "openai_responses_v1"
        } else if self.flags.subscription {
            "subscription_wire_v1"
        } else {
            "messages_v1"
        }
    }
}

struct WireBody {
    body: WireBytes,
    messages: Range<usize>,
    system: Option<Encoding>,
    tools: Option<Encoding>,
    digests: Option<(Hash, Hash)>,
}
#[derive(Clone, Debug)]
struct Encoding {
    range: Range<usize>,
    digest: Option<Hash>,
}

fn api_body<M: WireMessage>(
    head: &MessagesRequest,
    messages: &[M],
    streaming: bool,
    thread: Option<&ThreadParam>,
    cache: Option<&WireCache>,
    stamp: Option<WireStamp>,
    metadata: &Value,
) -> Result<WireBody, ClaudeError> {
    let continuing = matches!(thread, Some(ThreadParam::Continue { .. }));
    #[derive(Serialize)]
    struct Head<'a> {
        model: &'a str,
        max_tokens: u32,
        #[serde(skip_serializing_if = "Option::is_none")]
        cache_control: Option<&'a CacheControl>,
        #[serde(skip_serializing_if = "Option::is_none")]
        output_config: Option<&'a OutputConfig>,
        #[serde(skip_serializing_if = "Option::is_none")]
        speed: Option<Speed>,
        #[serde(skip_serializing_if = "Option::is_none")]
        tool_choice: Option<&'a Value>,
        #[serde(skip_serializing_if = "Option::is_none")]
        thinking: Option<&'a Value>,
        #[serde(skip_serializing_if = "Option::is_none")]
        context_management: Option<&'a Value>,
        #[serde(skip_serializing_if = "Option::is_none")]
        compaction: Option<&'a Value>,
        #[serde(skip_serializing_if = "Option::is_none")]
        diagnostics: Option<&'a Value>,
    }
    #[derive(Serialize)]
    struct Tail<'a> {
        metadata: &'a Value,
        #[serde(skip_serializing_if = "Option::is_none")]
        thread: Option<&'a ThreadParam>,
        stream: bool,
    }
    let system = head.system.as_ref().filter(|_| !continuing);
    let tools: &[ClaudeToolSpec] = if continuing { &[] } else { &head.tools };
    let cached_system = match (cache, system) {
        (Some(c), Some(s)) => Some(c.system(s)?),
        _ => None,
    };
    let cached_tools = match cache {
        Some(c) if !tools.is_empty() => Some(c.tools(tools)?),
        _ => None,
    };
    let owned_system = match (&cached_system, system) {
        (None, Some(s)) => Some(serde_json::value::to_raw_value(&**s)?),
        _ => None,
    };
    let owned_tools = (cached_tools.is_none() && !tools.is_empty())
        .then(|| serde_json::value::to_raw_value(tools))
        .transpose()?;
    let system_raw = cached_system
        .as_ref()
        .map(|e| &*e.raw)
        .or(owned_system.as_deref());
    let tools_raw = cached_tools
        .as_ref()
        .map(|e| &*e.raw)
        .or(owned_tools.as_deref());
    let encode = |m: &Message| serde_json::to_string(m).map_err(ClaudeError::from);
    let fields = serde_json::to_string(&Head {
        model: &head.model,
        max_tokens: head.max_tokens,
        cache_control: head.cache_control.as_ref(),
        output_config: head.output_config.as_ref(),
        speed: head.speed,
        tool_choice: head.tool_choice.as_ref(),
        thinking: head.thinking.as_ref(),
        context_management: head.context_management.as_ref(),
        compaction: head.compaction.as_ref(),
        diagnostics: head.diagnostics.as_ref(),
    })?;
    let rest = serde_json::to_string(&Tail {
        metadata,
        thread,
        stream: streaming,
    })?;
    let container = head
        .container
        .as_deref()
        .map(serde_json::to_string)
        .transpose()?;
    const SYSTEM: &str = ",\"system\":";
    const OPEN: &str = ",\"messages\":[";
    let fields = &fields[..fields.len() - 1];
    let opening = [
        fields,
        system_raw.map_or("", |_| SYSTEM),
        system_raw.map_or("", RawValue::get),
    ];
    let start = opening.iter().map(|p| p.len()).sum::<usize>() + OPEN.len();
    let tail = [
        container.as_ref().map_or("", |_| "\"container\":"),
        container.as_deref().unwrap_or(""),
        container.as_ref().map_or("", |_| ","),
        tools_raw.map_or("", |_| "\"tools\":"),
        tools_raw.map_or("", RawValue::get),
        tools_raw.map_or("", |_| ","),
        &rest[1..],
    ];
    let cache = cache.filter(|_| streaming && !continuing);
    if let Some(cache) = cache.filter(|c| c.plans()) {
        let mut middle = String::from("],");
        tail[..4].iter().for_each(|p| middle.push_str(p));
        let head_str = [fields, system_raw.map_or("", |_| SYSTEM)].concat();
        let tail_str = tail[5..].concat();
        let parts = wire_plan::Parts {
            head: head_str,
            system: match (cached_system, owned_system) {
                (Some(e), _) => Some(wire_plan::Raw::System(e)),
                (None, Some(r)) => Some(wire_plan::Raw::Owned(r)),
                (None, None) => None,
            },
            messages: Vec::new(),
            middle,
            tools: match (cached_tools, owned_tools) {
                (Some(e), _) => Some(wire_plan::Raw::Tools(e)),
                (None, Some(r)) => Some(wire_plan::Raw::Owned(r)),
                (None, None) => None,
            },
            tail: tail_str,
            source: None,
        };
        return planned_body(parts, messages, cache, stamp, &encode);
    }
    let tail_len = tail.iter().map(|p| p.len()).sum::<usize>() + 2;
    let tools_prefix: usize = tail[..4].iter().map(|p| p.len()).sum();
    let sys_enc = system_raw.map(|r| Encoding {
        range: fields.len() + SYSTEM.len()..fields.len() + SYSTEM.len() + r.get().len(),
        digest: cached_system.as_ref().map(|e| e.digest),
    });
    let mk_tools = |end: usize| {
        tools_raw.map(|r| {
            let at = end + 2 + tools_prefix;
            Encoding {
                range: at..at + r.get().len(),
                digest: cached_tools.as_ref().map(|e| e.digest),
            }
        })
    };
    let Some(cache) = cache else {
        let mut whole =
            String::with_capacity(start + tail_len + messages.len().saturating_mul(256));
        opening.iter().for_each(|p| whole.push_str(p));
        whole.push_str(OPEN);
        let (mut rh, mut sh) = (Blake3::new(), Blake3::new());
        for (i, m) in messages.iter().enumerate() {
            if i > 0 {
                whole.push(',');
            }
            whole.push_str(&m.encoded(false, &encode)?);
            let d = m.digests(&encode)?;
            rh.update(d.read.as_bytes());
            sh.update(d.sent.as_bytes());
        }
        let end = whole.len();
        whole.push_str("],");
        tail.iter().for_each(|p| whole.push_str(p));
        let body = WireBytes::Whole(Arc::new(whole));
        assert_eq!(body.len(), end + tail_len);
        return Ok(WireBody {
            body,
            messages: start..end,
            system: sys_enc,
            tools: mk_tools(end),
            digests: Some((rh.finalize(), sh.finalize())),
        });
    };
    let mut cached = cache
        .body()
        .or_else(|| cache.planted_body_for_seed(messages))
        .unwrap_or_default();
    let store = cache.chunk_store();
    let mut at = cached.truncate(cached.known_stamped(messages, stamp));
    while at < messages.len() {
        let n = cached.try_adopt_chunk(messages, at, store);
        if n > 0 {
            at += n;
            continue;
        }
        let n = cached.try_adopt_cold_run(messages, at, store);
        if n > 0 {
            at += n;
            continue;
        }
        let json = messages[at].encoded(false, &encode)?;
        cached.append(&json, messages[at].wire_id(), messages, store);
        at += 1;
    }
    let prev = cache.seeded_hashed_with_body(messages, Some(&cached), &encode)?;
    let hashed = resumed_hashed(prev, messages, stamp, &encode)?;
    cached.set_stamp(stamp);
    let mut head_str = String::with_capacity(start);
    opening.iter().for_each(|p| head_str.push_str(p));
    head_str.push_str(OPEN);
    let end = start + cached.len();
    let mut closing = String::with_capacity(tail_len);
    closing.push_str("],");
    tail.iter().for_each(|p| closing.push_str(p));
    let conv = (hashed.read.finalize(), hashed.sent.finalize());
    let (sealed, messages_tail, messages_len) = cached.snapshot();
    let body = WireBytes::Joined(Arc::new(Joined {
        head: head_str,
        sealed,
        messages_tail,
        messages_len,
        tail: closing,
        whole: OnceLock::new(),
    }));
    cache.keep_hashed(hashed);
    cache.keep_body(cached);
    assert_eq!(body.len(), end + tail_len);
    Ok(WireBody {
        body,
        messages: start..end,
        system: sys_enc,
        tools: mk_tools(end),
        digests: Some(conv),
    })
}

fn resumed_hashed<M: WireMessage>(
    prev: wire_cache::Hashed,
    messages: &[M],
    stamp: Option<WireStamp>,
    encode: &dyn Fn(&Message) -> Result<String, ClaudeError>,
) -> Result<wire_cache::Hashed, ClaudeError> {
    let known = prev.known_stamped(messages, stamp);
    let fresh = messages[known..]
        .iter()
        .map(|m| m.digests(encode))
        .collect::<Result<Vec<_>, _>>()?;
    let shared = prev.shared(known, &fresh);
    let filled = messages[prev.missing(shared, known)]
        .iter()
        .map(|m| m.digests(encode))
        .collect::<Result<Vec<_>, _>>()?;
    Ok(prev.resume(
        shared,
        known,
        messages[known..].iter().map(WireMessage::wire_id),
        filled,
        fresh,
        stamp,
    ))
}

fn planned_body<M: WireMessage>(
    mut parts: wire_plan::Parts,
    messages: &[M],
    cache: &WireCache,
    stamp: Option<WireStamp>,
    encode: &dyn Fn(&Message) -> Result<String, ClaudeError>,
) -> Result<WireBody, ClaudeError> {
    assert!(parts.messages.is_empty());
    let hashed = resumed_hashed(
        cache.seeded_hashed(messages, encode)?,
        messages,
        stamp,
        encode,
    )?;
    parts.messages = messages
        .iter()
        .map(|m| match m.planned() {
            Some(p) => Ok(wire_plan::Item::Planned(p)),
            None => m.encoded(false, encode).map(|j| match j {
                Encoded::Shared(j) => wire_plan::Item::Bytes(j),
                Encoded::Slice(j) => wire_plan::Item::Slice(j),
                Encoded::Borrowed(j) => wire_plan::Item::Bytes(Arc::from(j)),
                Encoded::Owned(j) => wire_plan::Item::Bytes(Arc::from(j)),
            }),
        })
        .collect::<Result<Vec<_>, _>>()?;
    parts.source = cache.record_source();
    let (sd, td) = (
        parts.system.as_ref().and_then(wire_plan::Raw::digest),
        parts.tools.as_ref().and_then(wire_plan::Raw::digest),
    );
    let plan = wire_plan::Plan::new(parts);
    let conv = (hashed.read.finalize(), hashed.sent.finalize());
    cache.keep_hashed(hashed);
    let range = plan.messages_start()..plan.messages_end();
    assert!(range.end <= plan.length());
    Ok(WireBody {
        system: plan.system_range().map(|r| Encoding {
            range: r,
            digest: sd,
        }),
        tools: plan.tools_range().map(|r| Encoding {
            range: r,
            digest: td,
        }),
        body: WireBytes::Plan(Arc::new(plan)),
        messages: range,
        digests: Some(conv),
    })
}

#[must_use]
pub fn message_check(json: &str) -> u64 {
    message_check_bytes(json.as_bytes())
}
#[must_use]
pub fn message_check_bytes(bytes: &[u8]) -> u64 {
    nanocode_digest::xxh64(bytes, 0)
}

fn cache_marker(json: &str) -> Option<(&str, &str)> {
    const KEY: &str = "\"cache_control\":{";
    let mut from = 0;
    loop {
        let at = from + memchr::memmem::find(&json.as_bytes()[from..], KEY.as_bytes())?;
        let val = at + KEY.len();
        let end = val + json[val..].find('}')? + 1;
        match json.as_bytes()[..at].last() {
            Some(b',') => return Some((&json[..at - 1], &json[end..])),
            Some(b'{') => {
                let after = &json[end..];
                return Some((&json[..at], after.strip_prefix(',').unwrap_or(after)));
            }
            _ => from = val,
        }
    }
}

#[cfg(not(target_family = "wasm"))]
pub type ClaudeStream = Pin<Box<dyn Stream<Item = Result<StreamEvent, ClaudeError>> + Send>>;
#[cfg(target_family = "wasm")]
pub type ClaudeStream = Pin<Box<dyn Stream<Item = Result<StreamEvent, ClaudeError>>>>;

#[doc(hidden)]
pub trait ToolFuture: Future + nanocode_platform::MaybeSend {}
impl<T: Future + nanocode_platform::MaybeSend> ToolFuture for T {}

pub(crate) fn redact_error(error: ClaudeError, credentials: &[String]) -> ClaudeError {
    let scrub = |mut t: String| {
        for c in credentials {
            t = t.replace(c, "[redacted]");
        }
        t
    };
    match error {
        ClaudeError::StreamError { kind, message } => ClaudeError::StreamError {
            kind: scrub(kind),
            message: scrub(message),
        },
        ClaudeError::Protocol(m) => proto(scrub(m)),
        ClaudeError::Json(e) => {
            let orig = e.to_string();
            let red = scrub(orig.clone());
            if red == orig {
                ClaudeError::Json(e)
            } else {
                proto(format!("invalid Messages JSON: {red}"))
            }
        }
        other => other,
    }
}

pub(crate) enum FrameData {
    Line(Range<usize>),
    Joined(String),
}
pub(crate) struct Frame {
    event_name: Option<Range<usize>>,
    data: FrameData,
}
#[derive(Default)]
struct SseBuf {
    bytes: Vec<u8>,
    data: Option<FrameData>,
    frame_bytes: usize,
    frame_start: usize,
    event_name: Option<Range<usize>>,
    first_line: bool,
    skip_lf: bool,
    scan_start: usize,
    cursor: usize,
}
pub(crate) struct SseState {
    pub(crate) credentials: Vec<String>,
    pub(crate) response: transport::HttpBody,
    events: Option<Box<dyn layer::EventHook>>,
    buf: SseBuf,
}
fn sse_utf8(bytes: &[u8], range: Range<usize>) -> Result<&str, ClaudeError> {
    std::str::from_utf8(&bytes[range]).map_err(|_| proto("invalid UTF-8 SSE line"))
}
impl SseState {
    pub(crate) fn new(
        response: transport::HttpBody,
        credentials: Vec<String>,
        events: Option<Box<dyn layer::EventHook>>,
    ) -> Self {
        Self {
            credentials,
            response,
            events,
            buf: SseBuf {
                first_line: true,
                ..SseBuf::default()
            },
        }
    }
    pub(crate) fn frame_data<'a>(&'a self, frame: &'a Frame) -> Result<&'a str, ClaudeError> {
        match &frame.data {
            FrameData::Line(r) => sse_utf8(&self.buf.bytes, r.clone()),
            FrameData::Joined(s) => Ok(s),
        }
    }
    pub(crate) fn handled_event(
        &mut self,
        frame: &Frame,
    ) -> Result<Option<layer::BoxFuture<'static, Result<(), layer::Error>>>, ClaudeError> {
        let Some(events) = self.events.as_mut() else {
            return Ok(None);
        };
        let name = frame
            .event_name
            .clone()
            .map(|r| sse_utf8(&self.buf.bytes, r))
            .transpose()?;
        let data = match &frame.data {
            FrameData::Line(r) => sse_utf8(&self.buf.bytes, r.clone())?,
            FrameData::Joined(s) => s,
        };
        Ok(events.event(layer::Event { name, data }))
    }
    fn decode(&self, frame: &Frame) -> Result<StreamEvent, ClaudeError> {
        let name = frame
            .event_name
            .clone()
            .map(|r| sse_utf8(&self.buf.bytes, r))
            .transpose()?
            .filter(|n| *n != "message");
        decode_stream_event(self.frame_data(frame)?, name)
    }
    pub(crate) fn pop_frame(&mut self) -> Result<Option<Frame>, ClaudeError> {
        let b = &mut self.buf;
        loop {
            if b.skip_lf {
                if b.cursor == b.bytes.len() {
                    return Ok(None);
                }
                if b.bytes[b.cursor] == b'\n' {
                    b.cursor += 1;
                    b.scan_start = b.cursor;
                }
                b.skip_lf = false;
            }
            let delim =
                memchr::memchr2(b'\n', b'\r', &b.bytes[b.scan_start..]).map(|o| b.scan_start + o);
            let pending = delim.map_or(b.bytes.len(), |i| i + 1) - b.cursor;
            if pending + b.frame_bytes > MAX_SSE_FRAME_BYTES {
                return Err(proto("SSE frame exceeds 32 MiB"));
            }
            let Some(idx) = delim else {
                b.scan_start = b.bytes.len();
                return Ok(None);
            };
            b.frame_bytes += idx + 1 - b.cursor;
            b.skip_lf = b.bytes[idx] == b'\r';
            let mut line_start = b.cursor;
            b.cursor = idx + 1;
            b.scan_start = b.cursor;
            let text = sse_utf8(&b.bytes, line_start..idx)?;
            if b.first_line {
                b.first_line = false;
                if text.starts_with('\u{feff}') {
                    line_start += '\u{feff}'.len_utf8();
                }
            }
            let line = &b.bytes[line_start..idx];
            if line.is_empty() {
                b.frame_bytes = 0;
                b.frame_start = b.cursor;
                let event_name = b.event_name.take();
                let Some(data) = b.data.take() else { continue };
                return Ok(Some(Frame { event_name, data }));
            }
            let (field, val) = match memchr::memchr(b':', line) {
                Some(col) => {
                    let v = line_start + col + 1;
                    let v = v + usize::from(b.bytes.get(v) == Some(&b' ') && v < idx);
                    (&line[..col], v..idx)
                }
                None => (line, idx..idx),
            };
            match field {
                b"event" => b.event_name = (!val.is_empty()).then_some(val),
                b"data" => match &mut b.data {
                    None => b.data = Some(FrameData::Line(val)),
                    Some(FrameData::Line(first)) => {
                        let joined = format!(
                            "{}\n{}",
                            sse_utf8(&b.bytes, first.clone())?,
                            sse_utf8(&b.bytes, val)?
                        );
                        b.data = Some(FrameData::Joined(joined));
                    }
                    Some(FrameData::Joined(joined)) => {
                        joined.push('\n');
                        joined.push_str(sse_utf8(&b.bytes, val)?);
                    }
                },
                _ => {}
            }
        }
    }
    pub(crate) fn push(&mut self, chunk: &[u8]) {
        let b = &mut self.buf;
        let shift = b.frame_start;
        if shift > 0 {
            b.bytes.copy_within(shift.., 0);
            b.bytes.truncate(b.bytes.len() - shift);
            b.scan_start -= shift;
            b.cursor -= shift;
            b.frame_start = 0;
            let line = match &mut b.data {
                Some(FrameData::Line(r)) => Some(r),
                _ => None,
            };
            for r in [line, b.event_name.as_mut()].into_iter().flatten() {
                *r = r.start - shift..r.end - shift;
            }
        }
        b.bytes.extend_from_slice(chunk);
    }
}

#[derive(Debug)]
enum ToolKind {
    Client,
    Server,
    Mcp(String),
}
impl ToolKind {
    const fn kind_str(&self) -> &'static str {
        match self {
            Self::Client => "tool_use",
            Self::Server => "server_tool_use",
            Self::Mcp(_) => "mcp_tool_use",
        }
    }
    fn into_block(
        self,
        id: String,
        name: String,
        input: RawInput,
        extra: BTreeMap<String, Value>,
    ) -> ContentBlock {
        match self {
            Self::Client => ContentBlock::ToolUse {
                id,
                name,
                input,
                extra,
            },
            Self::Server => ContentBlock::ServerToolUse {
                id,
                name,
                input,
                extra,
            },
            Self::Mcp(server_name) => ContentBlock::McpToolUse {
                id,
                name,
                server_name,
                input,
                extra,
            },
        }
    }
}

#[derive(Debug)]
enum BlockAccumulator {
    Text {
        text: String,
        extra: BTreeMap<String, Value>,
    },
    Thinking {
        thinking: String,
        signature: String,
        extra: BTreeMap<String, Value>,
    },
    Tool {
        kind: ToolKind,
        id: String,
        name: String,
        initial: RawInput,
        fragments: String,
        extra: BTreeMap<String, Value>,
    },
    Other(ContentBlock),
}
impl BlockAccumulator {
    const fn diagnostic_kind(&self) -> &'static str {
        match self {
            Self::Text { .. } => "text",
            Self::Thinking { .. } => "thinking",
            Self::Tool { kind, .. } => kind.kind_str(),
            Self::Other(b) => b.kind_str(),
        }
    }
    fn canonical_object(
        fragments: String,
    ) -> Result<RawInput, (String, Option<serde_json::Error>)> {
        match serde_json::from_str::<Value>(&fragments) {
            Ok(v) if v.is_object() => {
                drop(fragments);
                let input = RawInput::from_value(&v);
                assert!(input.is_object());
                Ok(input)
            }
            Ok(_) => Err((fragments, None)),
            Err(e) => Err((fragments, Some(e))),
        }
    }
    fn sealed(self) -> Self {
        match self {
            Self::Text { mut text, extra } => {
                text.shrink_to_fit();
                Self::Text { text, extra }
            }
            Self::Thinking {
                mut thinking,
                mut signature,
                extra,
            } => {
                thinking.shrink_to_fit();
                signature.shrink_to_fit();
                Self::Thinking {
                    thinking,
                    signature,
                    extra,
                }
            }
            Self::Tool {
                kind,
                id,
                name,
                initial,
                mut fragments,
                extra,
            } => {
                fragments.shrink_to_fit();
                assert_eq!(fragments.capacity(), fragments.len());
                if fragments.is_empty() {
                    return Self::Tool {
                        kind,
                        id,
                        name,
                        initial,
                        fragments,
                        extra,
                    };
                }
                match Self::canonical_object(fragments) {
                    Ok(input) => Self::Other(kind.into_block(id, name, input, extra)),
                    Err((fragments, _)) => Self::Tool {
                        kind,
                        id,
                        name,
                        initial,
                        fragments,
                        extra,
                    },
                }
            }
            other => other,
        }
    }
    fn finish(self) -> Result<ContentBlock, ClaudeError> {
        Ok(match self {
            Self::Text { text, extra } => ContentBlock::Text { text, extra },
            Self::Thinking {
                thinking,
                signature,
                extra,
            } => ContentBlock::Thinking {
                thinking,
                signature,
                extra,
            },
            Self::Tool {
                kind,
                id,
                name,
                initial,
                fragments,
                extra,
            } => {
                let input = if fragments.is_empty() {
                    initial
                } else {
                    match (Self::canonical_object(fragments), &kind) {
                        (Ok(input), _) => input,
                        (Err((frags, _)), ToolKind::Client) => {
                            let mut units = 0;
                            let raw: String = frags
                                .chars()
                                .take_while(|c| {
                                    units += c.len_utf16();
                                    units <= 2048
                                })
                                .collect();
                            RawInput::from_value(&serde_json::json!({
                                "__unparsedToolInput": { "raw": raw, "len": frags.encode_utf16().count() }
                            }))
                        }
                        (Err((_, Some(e))), _) => return Err(e.into()),
                        (Err((_, None)), ToolKind::Server) => {
                            return Err(proto("server tool input must be a JSON object"));
                        }
                        (Err((_, None)), ToolKind::Mcp(_)) => {
                            return Err(proto("MCP tool input must be a JSON object"));
                        }
                    }
                };
                kind.into_block(id, name, input, extra)
            }
            Self::Other(b) => b,
        })
    }
}

pub async fn collect_stream<S>(
    first: StreamEvent,
    mut events: S,
) -> Result<MessageResponse, ClaudeError>
where
    S: Stream<Item = Result<StreamEvent, ClaudeError>> + Unpin,
{
    let mut acc = MessageAccumulator::new(first)?;
    while let Some(ev) = events.next().await {
        if acc.push(ev?)? {
            return acc.finish();
        }
    }
    Err(ClaudeError::IncompleteStream)
}

pub struct MessageAccumulator {
    message: MessageResponse,
    active: BTreeMap<usize, BlockAccumulator>,
    completed: BTreeMap<usize, BlockAccumulator>,
    stopped: bool,
}
impl MessageAccumulator {
    pub fn new(first: StreamEvent) -> Result<Self, ClaudeError> {
        let StreamEvent::MessageStart { message } = first else {
            return Err(proto("expected message_start"));
        };
        Ok(Self {
            message,
            active: BTreeMap::new(),
            completed: BTreeMap::new(),
            stopped: false,
        })
    }
    pub fn push(&mut self, event: StreamEvent) -> Result<bool, ClaudeError> {
        match event {
            StreamEvent::ContentBlockStart {
                index,
                content_block,
            } => {
                if self.active.contains_key(&index) || self.completed.contains_key(&index) {
                    return Err(proto(format!("duplicate content block {index}")));
                }
                let blk = match content_block {
                    ContentBlock::Text { text, extra } => BlockAccumulator::Text { text, extra },
                    ContentBlock::Thinking {
                        thinking,
                        signature,
                        extra,
                    } => BlockAccumulator::Thinking {
                        thinking,
                        signature,
                        extra,
                    },
                    ContentBlock::ToolUse {
                        id,
                        name,
                        input,
                        extra,
                    } => BlockAccumulator::Tool {
                        kind: ToolKind::Client,
                        id,
                        name,
                        initial: input,
                        fragments: String::new(),
                        extra,
                    },
                    ContentBlock::ServerToolUse {
                        id,
                        name,
                        input,
                        extra,
                    } => BlockAccumulator::Tool {
                        kind: ToolKind::Server,
                        id,
                        name,
                        initial: input,
                        fragments: String::new(),
                        extra,
                    },
                    ContentBlock::McpToolUse {
                        id,
                        name,
                        server_name,
                        input,
                        extra,
                    } => BlockAccumulator::Tool {
                        kind: ToolKind::Mcp(server_name),
                        id,
                        name,
                        initial: input,
                        fragments: String::new(),
                        extra,
                    },
                    other => BlockAccumulator::Other(other),
                };
                self.active.insert(index, blk);
            }
            StreamEvent::ContentBlockDelta { index, delta } => {
                match (self.active.get_mut(&index), delta) {
                    (
                        Some(BlockAccumulator::Text { text, .. }),
                        ContentDelta::TextDelta { text: c },
                    ) => text.push_str(&c),
                    (
                        Some(BlockAccumulator::Text { extra, .. }),
                        ContentDelta::CitationsDelta { citation },
                    ) => {
                        match extra
                            .entry("citations".to_owned())
                            .or_insert_with(|| Value::Array(Vec::new()))
                        {
                            Value::Array(cs) => cs.push(citation),
                            _ => return Err(proto("text citations must be an array")),
                        }
                    }
                    (
                        Some(BlockAccumulator::Tool { fragments, .. }),
                        ContentDelta::InputJsonDelta { partial_json },
                    ) => {
                        fragments.push_str(&partial_json);
                    }
                    (
                        Some(BlockAccumulator::Thinking { thinking, .. }),
                        ContentDelta::ThinkingDelta { thinking: c },
                    ) => {
                        thinking.push_str(&c);
                    }
                    (
                        Some(BlockAccumulator::Thinking { signature, .. }),
                        ContentDelta::SignatureDelta { signature: c },
                    ) => {
                        signature.push_str(&c);
                    }
                    (Some(_), ContentDelta::Other) => {
                        return Err(proto(format!(
                            "unsupported delta for content block {index}"
                        )));
                    }
                    _ => return Err(proto(format!("unexpected delta for content block {index}"))),
                }
            }
            StreamEvent::ContentBlockStop { index } => {
                let blk = self
                    .active
                    .remove(&index)
                    .ok_or_else(|| proto(format!("unknown content block {index}")))?;
                self.completed.insert(index, blk.sealed());
            }
            StreamEvent::MessageDelta { delta, usage } => {
                self.message.container = delta.container.or(self.message.container.take());
                self.message.stop_reason = delta.stop_reason.or(self.message.stop_reason);
                self.message.stop_details = delta.stop_details.or(self.message.stop_details.take());
                let u = &mut self.message.usage;
                u.input_tokens = usage.input_tokens.unwrap_or(u.input_tokens);
                u.cache_read_input_tokens = usage
                    .cache_read_input_tokens
                    .unwrap_or(u.cache_read_input_tokens);
                u.cache_creation_input_tokens = usage
                    .cache_creation_input_tokens
                    .unwrap_or(u.cache_creation_input_tokens);
                u.output_tokens = usage.output_tokens.unwrap_or(u.output_tokens);
                u.reasoning_output_tokens = usage
                    .reasoning_output_tokens
                    .unwrap_or(u.reasoning_output_tokens);
                u.cost = usage.cost.or(u.cost);
                u.speed = usage.speed.or(u.speed);
                u.iterations = usage.iterations;
                u.count_iterations();
            }
            StreamEvent::MessageStop => {
                self.stopped = true;
                return Ok(true);
            }
            StreamEvent::Error { error } => {
                return Err(ClaudeError::StreamError {
                    kind: error.kind,
                    message: error.message,
                });
            }
            StreamEvent::MessageStart { .. } => return Err(proto("duplicate message_start")),
            StreamEvent::Ping | StreamEvent::Other => {}
        }
        Ok(false)
    }
    pub fn finish(self) -> Result<MessageResponse, ClaudeError> {
        if !self.stopped {
            return Err(ClaudeError::IncompleteStream);
        }
        let Self {
            mut message,
            active,
            mut completed,
            ..
        } = self;
        let Some(stop_reason) = message.stop_reason else {
            return Err(if active.is_empty() && completed.is_empty() {
                ClaudeError::IncompleteStream
            } else {
                proto("missing final stop_reason")
            });
        };
        let truncated = matches!(
            stop_reason,
            StopReason::MaxTokens | StopReason::ModelContextWindowExceeded
        );
        for (index, blk) in active {
            if stop_reason == StopReason::Refusal {
                continue;
            }
            let ok = truncated
                && matches!(
                    blk,
                    BlockAccumulator::Text { .. }
                        | BlockAccumulator::Thinking { .. }
                        | BlockAccumulator::Tool {
                            kind: ToolKind::Client,
                            ..
                        }
                );
            if !ok {
                return Err(proto(format!(
                    "message_stop before content_block_stop: stop_reason={}, block_kind={}, block_index={index}",
                    stop_reason.as_str(),
                    blk.diagnostic_kind(),
                )));
            }
            completed.insert(index, blk);
        }
        if completed.keys().copied().ne(0..completed.len()) {
            return Err(proto("non-contiguous content block indices"));
        }
        message.content = completed
            .into_values()
            .map(BlockAccumulator::finish)
            .collect::<Result<Vec<_>, _>>()?;
        Ok(message)
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct CompactedHistory {
    pub messages: Vec<Message>,
    pub summary: String,
    pub dropped_messages: usize,
}
impl CompactedHistory {
    pub fn system_context(&self, system: &str) -> String {
        if self.summary.is_empty() {
            system.to_owned()
        } else if system.is_empty() {
            format!("Conversation summary:\n{}", self.summary)
        } else {
            format!("{system}\n\nConversation summary:\n{}", self.summary)
        }
    }
}
pub fn compact_history(
    history: &[Message],
    keep_recent: usize,
    summary: impl Into<String>,
) -> CompactedHistory {
    let mut start = history.len().saturating_sub(keep_recent);
    if start < history.len() {
        while start > 0 && !is_user_turn_start(&history[start]) {
            start -= 1;
        }
    }
    let summary = summary.into();
    let mut messages = history[start..].to_vec();
    if start > 0 || !summary.is_empty() {
        strip_thinking(&mut messages);
    }
    CompactedHistory {
        dropped_messages: history.len() - messages.len(),
        messages,
        summary,
    }
}
#[doc(hidden)]
pub fn strip_thinking(messages: &mut Vec<Message>) {
    messages.retain_mut(|m| {
        m.content.retain(|b| {
            !matches!(
                b,
                ContentBlock::Thinking { .. } | ContentBlock::RedactedThinking { .. }
            )
        });
        !m.content.is_empty()
    });
}
#[doc(hidden)]
pub fn is_user_turn_start(message: &Message) -> bool {
    message.role == Role::User
        && !message
            .content
            .iter()
            .any(|b| matches!(b, ContentBlock::ToolResult { .. }))
}
