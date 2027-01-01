use std::{
    collections::{BTreeMap, HashSet},
    fmt,
};

use nanocode_digest::{Sha256, blake3};
use nanocode_sys::base64::STANDARD;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::{jsonrpc::RpcError, oauth::constant_time_equal, protocol::JsonObject};

pub const WEBHOOK_SECRET_PREFIX: &str = "whsec_";
pub const WEBHOOK_SECRET_MIN_BYTES: usize = 24;
pub const WEBHOOK_SECRET_MAX_BYTES: usize = 64;
pub const WEBHOOK_TIMESTAMP_TOLERANCE_SECS: u64 = 300;
pub const WEBHOOK_MAX_BODY_BYTES: usize = 256 * 1024;
pub const DEFAULT_MIN_POLL_MS: u64 = 1_000;
pub const DEFAULT_HEARTBEAT_MS: u64 = 30_000;
pub const HEARTBEAT_LIVENESS_MULTIPLIER: u64 = 3;
pub const HEADER_SUBSCRIPTION_ID: &str = "x-mcp-subscription-id";
pub const HEADER_WEBHOOK_ID: &str = "webhook-id";
pub const HEADER_WEBHOOK_TIMESTAMP: &str = "webhook-timestamp";
pub const HEADER_WEBHOOK_SIGNATURE: &str = "webhook-signature";
pub const HEADER_PARAM_PREFIX: &str = "mcp-param-";

const SHA256_BLOCK_BYTES: usize = 64;
const SIGNATURE_V1_PREFIX: &str = "v1,";
const HEADER_ANNOTATION_KEY: &str = "x-mcp-header";

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DeliveryMode {
    Poll,
    Push,
    Webhook,
}

impl DeliveryMode {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Poll => "poll",
            Self::Push => "push",
            Self::Webhook => "webhook",
        }
    }
}

impl fmt::Display for DeliveryMode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct EventDescriptor {
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    pub delivery: Vec<DeliveryMode>,
    #[serde(default)]
    pub input_schema: JsonObject,
    #[serde(default)]
    pub payload_schema: JsonObject,
    #[serde(rename = "_meta", default, skip_serializing_if = "Option::is_none")]
    pub meta: Option<JsonObject>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum HeaderParamError {
    InvalidHeaderName { property: String, header: String },
    DuplicateHeaderName { header: String },
}

impl fmt::Display for HeaderParamError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidHeaderName { property, header } => {
                write!(f, "invalid x-mcp-header {header:?} on property {property}")
            }
            Self::DuplicateHeaderName { header } => write!(f, "duplicate x-mcp-header {header:?}"),
        }
    }
}

impl std::error::Error for HeaderParamError {}

impl EventDescriptor {
    #[must_use]
    pub fn supports(&self, mode: DeliveryMode) -> bool {
        self.delivery.contains(&mode)
    }

    pub fn header_params(&self) -> Result<BTreeMap<String, String>, HeaderParamError> {
        let mut mapped = BTreeMap::new();
        let mut seen = HashSet::new();
        let Some(properties) = self
            .input_schema
            .get("properties")
            .and_then(Value::as_object)
        else {
            return Ok(mapped);
        };
        for (property, schema) in properties {
            let Some(header) = schema.get(HEADER_ANNOTATION_KEY).and_then(Value::as_str) else {
                continue;
            };
            if header.is_empty()
                || !header
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'-')
            {
                return Err(HeaderParamError::InvalidHeaderName {
                    property: property.clone(),
                    header: header.to_owned(),
                });
            }
            let normalized = header.to_ascii_lowercase();
            if !seen.insert(normalized.clone()) {
                return Err(HeaderParamError::DuplicateHeaderName {
                    header: header.to_owned(),
                });
            }
            mapped.insert(
                property.clone(),
                format!("{HEADER_PARAM_PREFIX}{normalized}"),
            );
        }
        Ok(mapped)
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ListEventsResult {
    pub events: Vec<EventDescriptor>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next_cursor: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct EventOccurrence {
    pub event_id: String,
    pub name: String,
    pub timestamp: String,
    pub data: Value,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cursor: Option<String>,
    #[serde(rename = "_meta", default, skip_serializing_if = "Option::is_none")]
    pub meta: Option<JsonObject>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PollEventsParams {
    pub name: String,
    #[serde(default)]
    pub arguments: JsonObject,
    #[serde(default)]
    pub cursor: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_age_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_events: Option<u32>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PollEventsResult {
    #[serde(default)]
    pub events: Vec<EventOccurrence>,
    #[serde(default)]
    pub cursor: Option<String>,
    #[serde(default)]
    pub truncated: bool,
    #[serde(default)]
    pub has_more: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next_poll_ms: Option<u64>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct StreamEventsParams {
    pub name: String,
    #[serde(default)]
    pub arguments: JsonObject,
    #[serde(default)]
    pub cursor: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_age_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub heartbeat_ms: Option<u64>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct EventsActiveParams {
    #[serde(default)]
    pub cursor: Option<String>,
    #[serde(default)]
    pub truncated: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub heartbeat_ms: Option<u64>,
    #[serde(rename = "_meta", default, skip_serializing_if = "Option::is_none")]
    pub meta: Option<JsonObject>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct EventsHeartbeatParams {
    #[serde(default)]
    pub cursor: Option<String>,
    #[serde(rename = "_meta", default, skip_serializing_if = "Option::is_none")]
    pub meta: Option<JsonObject>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct EventsErrorParams {
    pub error: RpcError,
    #[serde(rename = "_meta", default, skip_serializing_if = "Option::is_none")]
    pub meta: Option<JsonObject>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct EventsTerminatedParams {
    pub error: RpcError,
    #[serde(rename = "_meta", default, skip_serializing_if = "Option::is_none")]
    pub meta: Option<JsonObject>,
}

#[derive(Clone, Debug, PartialEq)]
pub enum EventStreamMessage {
    Active(EventsActiveParams),
    Event(EventOccurrence),
    Heartbeat(EventsHeartbeatParams),
    Error(EventsErrorParams),
    Terminated(EventsTerminatedParams),
    Closed,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WebhookDeliveryConfig {
    pub mode: String,
    pub url: String,
    pub secret: String,
}

impl WebhookDeliveryConfig {
    #[must_use]
    pub fn new(url: impl Into<String>, secret: impl Into<String>) -> Self {
        Self {
            mode: DeliveryMode::Webhook.as_str().to_owned(),
            url: url.into(),
            secret: secret.into(),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SubscribeEventsParams {
    pub name: String,
    #[serde(default)]
    pub arguments: JsonObject,
    pub delivery: WebhookDeliveryConfig,
    #[serde(default)]
    pub cursor: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_age_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ttl_ms: Option<Option<u64>>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DeliveryStatus {
    pub active: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_delivery_at: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_error: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub failed_since: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub throttled: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub retry_after_ms: Option<u64>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SubscribeEventsResult {
    pub id: String,
    #[serde(default)]
    pub refresh_before: Option<String>,
    #[serde(default)]
    pub cursor: Option<String>,
    #[serde(default)]
    pub truncated: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub delivery_status: Option<DeliveryStatus>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UnsubscribeDeliveryTarget {
    pub url: String,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UnsubscribeEventsParams {
    pub name: String,
    #[serde(default)]
    pub arguments: JsonObject,
    pub delivery: UnsubscribeDeliveryTarget,
}

#[derive(Clone, Debug, PartialEq)]
pub enum WebhookBody {
    Event(EventOccurrence),
    Gap { cursor: Option<String> },
    Terminated { error: RpcError },
    Verification { challenge: String },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct WebhookHeaders<'a> {
    pub webhook_id: &'a str,
    pub webhook_timestamp: &'a str,
    pub webhook_signature: &'a str,
    pub subscription_id: &'a str,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum WebhookError {
    InvalidSecret(&'static str),
    BodyTooLarge { bytes: usize, max: usize },
    MissingHeader(&'static str),
    InvalidTimestamp(String),
    StaleTimestamp { timestamp: i64, now: i64 },
    InvalidSignature,
    InvalidBody(String),
}

impl fmt::Display for WebhookError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidSecret(reason) => write!(f, "invalid webhook secret: {reason}"),
            Self::BodyTooLarge { bytes, max } => {
                write!(f, "webhook body {bytes} bytes exceeds maximum {max} bytes")
            }
            Self::MissingHeader(name) => write!(f, "missing webhook header {name}"),
            Self::InvalidTimestamp(value) => write!(f, "invalid webhook timestamp {value:?}"),
            Self::StaleTimestamp { timestamp, now } => {
                write!(f, "webhook timestamp {timestamp} outside window for {now}")
            }
            Self::InvalidSignature => f.write_str("webhook signature verification failed"),
            Self::InvalidBody(reason) => write!(f, "invalid webhook body: {reason}"),
        }
    }
}

impl std::error::Error for WebhookError {}

pub fn validate_webhook_secret(secret: &str) -> Result<Vec<u8>, WebhookError> {
    let encoded = secret
        .strip_prefix(WEBHOOK_SECRET_PREFIX)
        .ok_or(WebhookError::InvalidSecret("missing whsec_ prefix"))?;
    let decoded = STANDARD
        .decode(encoded)
        .map_err(|_| WebhookError::InvalidSecret("invalid base64"))?;
    if !(WEBHOOK_SECRET_MIN_BYTES..=WEBHOOK_SECRET_MAX_BYTES).contains(&decoded.len()) {
        return Err(WebhookError::InvalidSecret(
            "decoded key must be 24 to 64 bytes",
        ));
    }
    Ok(decoded)
}

pub fn format_webhook_secret(raw: &[u8]) -> Result<String, WebhookError> {
    if !(WEBHOOK_SECRET_MIN_BYTES..=WEBHOOK_SECRET_MAX_BYTES).contains(&raw.len()) {
        return Err(WebhookError::InvalidSecret(
            "raw key must be 24 to 64 bytes",
        ));
    }
    let mut out = String::with_capacity(WEBHOOK_SECRET_PREFIX.len() + raw.len() * 2);
    out.push_str(WEBHOOK_SECRET_PREFIX);
    STANDARD.encode_string(raw, &mut out);
    Ok(out)
}

pub fn sign_webhook(
    secret: &str,
    webhook_id: &str,
    timestamp_secs: i64,
    body: &[u8],
) -> Result<String, WebhookError> {
    let key = validate_webhook_secret(secret)?;
    let mac = hmac_sha256_webhook(&key, webhook_id, &timestamp_secs.to_string(), body);
    let mut out = String::from(SIGNATURE_V1_PREFIX);
    STANDARD.encode_string(mac, &mut out);
    Ok(out)
}

pub fn verify_webhook(
    secrets: &[&str],
    headers: &WebhookHeaders<'_>,
    body: &[u8],
    now_secs: i64,
    max_skew_secs: u64,
) -> Result<WebhookBody, WebhookError> {
    if body.len() > WEBHOOK_MAX_BODY_BYTES {
        return Err(WebhookError::BodyTooLarge {
            bytes: body.len(),
            max: WEBHOOK_MAX_BODY_BYTES,
        });
    }
    for (value, name) in [
        (headers.webhook_id, HEADER_WEBHOOK_ID),
        (headers.webhook_timestamp, HEADER_WEBHOOK_TIMESTAMP),
        (headers.webhook_signature, HEADER_WEBHOOK_SIGNATURE),
        (headers.subscription_id, HEADER_SUBSCRIPTION_ID),
    ] {
        if value.is_empty() {
            return Err(WebhookError::MissingHeader(name));
        }
    }
    let timestamp = headers
        .webhook_timestamp
        .parse::<i64>()
        .map_err(|_| WebhookError::InvalidTimestamp(headers.webhook_timestamp.to_owned()))?;
    if timestamp.abs_diff(now_secs) > max_skew_secs {
        return Err(WebhookError::StaleTimestamp {
            timestamp,
            now: now_secs,
        });
    }
    let decoded_keys: Vec<_> = secrets
        .iter()
        .map(|s| validate_webhook_secret(s))
        .collect::<Result<_, _>>()?;
    let verified = headers.webhook_signature.split_whitespace().any(|token| {
        token
            .strip_prefix(SIGNATURE_V1_PREFIX)
            .and_then(|enc| STANDARD.decode(enc).ok())
            .is_some_and(|candidate| {
                decoded_keys.iter().any(|key| {
                    let expected = hmac_sha256_webhook(
                        key,
                        headers.webhook_id,
                        headers.webhook_timestamp,
                        body,
                    );
                    constant_time_equal(&expected, &candidate)
                })
            })
    });
    if !verified {
        return Err(WebhookError::InvalidSignature);
    }
    parse_webhook_body(body)
}

fn parse_webhook_body(body: &[u8]) -> Result<WebhookBody, WebhookError> {
    let invalid = |error: &dyn fmt::Display| WebhookError::InvalidBody(error.to_string());
    let value: Value = serde_json::from_slice(body).map_err(|e| invalid(&e))?;
    let object = value
        .as_object()
        .ok_or_else(|| invalid(&"expected JSON object"))?;
    match object.get("type").and_then(Value::as_str) {
        None => serde_json::from_value(value)
            .map(WebhookBody::Event)
            .map_err(|e| invalid(&e)),
        Some("gap") => Ok(WebhookBody::Gap {
            cursor: object
                .get("cursor")
                .and_then(Value::as_str)
                .map(str::to_owned),
        }),
        Some("terminated") => {
            let error = object
                .get("error")
                .cloned()
                .ok_or_else(|| invalid(&"terminated missing error"))?;
            Ok(WebhookBody::Terminated {
                error: serde_json::from_value(error).map_err(|e| invalid(&e))?,
            })
        }
        Some("verification") => {
            let challenge = object
                .get("challenge")
                .and_then(Value::as_str)
                .filter(|v| !v.is_empty())
                .ok_or_else(|| invalid(&"verification missing challenge"))?;
            Ok(WebhookBody::Verification {
                challenge: challenge.to_owned(),
            })
        }
        Some(other) => Err(WebhookError::InvalidBody(format!(
            "unknown control envelope type {other:?}"
        ))),
    }
}

fn hmac_sha256_webhook(key: &[u8], webhook_id: &str, timestamp: &str, body: &[u8]) -> [u8; 32] {
    let mut block = [0_u8; SHA256_BLOCK_BYTES];
    if key.len() > SHA256_BLOCK_BYTES {
        block[..32].copy_from_slice(&Sha256::digest(key));
    } else {
        block[..key.len()].copy_from_slice(key);
    }
    let mut inner_pad = [0x36_u8; SHA256_BLOCK_BYTES];
    let mut outer_pad = [0x5c_u8; SHA256_BLOCK_BYTES];
    for i in 0..SHA256_BLOCK_BYTES {
        inner_pad[i] ^= block[i];
        outer_pad[i] ^= block[i];
    }
    let mut inner = Sha256::new();
    for part in [
        &inner_pad[..],
        webhook_id.as_bytes(),
        b".",
        timestamp.as_bytes(),
        b".",
        body,
    ] {
        inner.update(part);
    }
    let mut outer = Sha256::new();
    outer.update(&outer_pad);
    outer.update(&inner.finalize());
    outer.finalize()
}

#[must_use]
pub fn canonical_json(value: &Value) -> String {
    let mut out = String::new();
    write_canonical(value, &mut out);
    out
}

fn write_canonical(value: &Value, out: &mut String) {
    match value {
        Value::Array(items) => {
            out.push('[');
            for (i, item) in items.iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                write_canonical(item, out);
            }
            out.push(']');
        }
        Value::Object(map) => {
            out.push('{');
            let mut entries: Vec<_> = map.iter().collect();
            entries.sort_by_key(|(k, _)| k.as_str());
            for (i, (key, val)) in entries.into_iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                if let Ok(encoded) = serde_json::to_string(key) {
                    out.push_str(&encoded);
                }
                out.push(':');
                write_canonical(val, out);
            }
            out.push('}');
        }
        scalar => {
            if let Ok(encoded) = serde_json::to_string(scalar) {
                out.push_str(&encoded);
            }
        }
    }
}

#[must_use]
pub fn subscription_key(
    server: &str,
    principal: &str,
    name: &str,
    arguments: &JsonObject,
) -> String {
    let canonical_args = canonical_json(&Value::Object(arguments.clone()));
    let material = [server, principal, name, &canonical_args].join("\0");
    format!(
        "sub_{}",
        &blake3(material.as_bytes()).to_hex().as_str()[..24]
    )
}
