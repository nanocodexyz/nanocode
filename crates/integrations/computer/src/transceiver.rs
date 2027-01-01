use crate::Button;
use crate::stream::sim;
use nanocode_sync::Atom;
use serde_json::{Map, Value, json};
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::fmt;

pub const DEFAULT_SIGNALING_URL: &str = "https://chatgpt.com/realtime/sd";
pub const USER_AGENT: &str = "Skydive/1.0 (macOS)";
pub const CODEX_OAUTH_CLIENT_ID: &str = "app_EMoamEEZ73f0CkXaXp7hrann";
pub const CODEX_OAUTH_TOKEN_URL: &str = "https://auth.openai.com/oauth/token";
pub const CODEX_OAUTH_AUTHORIZE_URL: &str = "https://auth.openai.com/oauth/authorize";
pub const CODEX_OAUTH_REDIRECT_URI: &str = "http://127.0.0.1:1455/auth/callback";
pub const DATA_CHANNEL_LABEL: &str = "";
pub const DATA_CHANNEL_ID: u16 = 0;
pub const DATA_CHANNEL_NEGOTIATED: bool = true;
pub const ANSWER_MAX_BYTES: usize = 131_072;
pub const INPUT_TEXT_MAX_BYTES: usize = 8_192;
pub const EVENT_MAX_BYTES: usize = 65_536;
pub const MAX_UPDATES_PER_BATCH: usize = 64;
pub const MAX_INK_POINTS: usize = 512;
pub const MAX_PICTURES: usize = 256;
pub const HANDSHAKE_TIMEOUT_MS: u64 = 15_000;
pub const CALL_LIFETIME_MS: u64 = 600_000;
pub const HOLD_WATCHDOG_MS: u64 = 10_000;
pub const ICE_RECONNECT_WINDOW_MS: u64 = 20_000;
pub const ACCESS_DENIED_MESSAGE: &str =
    "This ChatGPT account does not have Skydive access enabled for /realtime/sd.";
pub const STIME_HEADER: [u8; 18] = [
    0x05, 0x28, 0x76, 0x8b, 0xb5, 0x8b, 0x6d, 0x65, 0x47, 0x3f, 0xa6, 0x8d, 0x53, 0x54, 0x49, 0x4d,
    0x45, 0x03,
];
pub const STIME_HEADROOM: usize = 72;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TransceiverError {
    InvalidSignalingUrl(String),
    InvalidCredential(String),
    Oversized {
        kind: &'static str,
        bytes: usize,
        limit: usize,
    },
    InvalidJson(String),
    InvalidEvent(String),
    InvalidCommand(String),
    InvalidBootstrap(String),
    SessionMismatch(String),
    SequenceError(String),
    AccessDenied(String),
    SignalingRejected {
        status: u16,
        category: String,
    },
    Disconnected(String),
}

impl fmt::Display for TransceiverError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidSignalingUrl(m) => write!(f, "Invalid Skydive signaling URL: {m}"),
            Self::Oversized { kind, bytes, limit } => {
                write!(
                    f,
                    "Skydive {kind} exceeds the {limit}-byte limit ({bytes} bytes)."
                )
            }
            Self::InvalidJson(m) => write!(f, "Skydive event contains invalid JSON: {m}"),
            Self::InvalidEvent(m) => write!(f, "Invalid Skydive event: {m}"),
            Self::InvalidCommand(m) => write!(f, "Invalid Skydive command: {m}"),
            Self::InvalidBootstrap(m) => write!(f, "Invalid Skydive answer: {m}"),
            Self::SignalingRejected { status, category } if category.is_empty() => {
                write!(f, "Skydive HTTP {status}")
            }
            Self::SignalingRejected { status, category } => {
                write!(f, "Skydive HTTP {status} ({category})")
            }
            Self::InvalidCredential(m)
            | Self::SessionMismatch(m)
            | Self::SequenceError(m)
            | Self::AccessDenied(m)
            | Self::Disconnected(m) => write!(f, "{m}"),
        }
    }
}

impl std::error::Error for TransceiverError {}

fn check_limit(kind: &'static str, bytes: usize, limit: usize) -> Result<(), TransceiverError> {
    if bytes > limit && !sim::mutated(sim::Mutation::IgnoreTransceiverLimits) {
        return Err(TransceiverError::Oversized { kind, bytes, limit });
    }
    Ok(())
}

fn json_opt<'a>(obj: &'a Map<String, Value>, key: &str) -> Option<&'a Value> {
    obj.get(key).filter(|v| !v.is_null())
}

fn json_str<'a>(obj: &'a Map<String, Value>, key: &str) -> Option<&'a str> {
    obj.get(key).and_then(Value::as_str)
}

fn json_id(obj: &Map<String, Value>, key: &str, err: &str) -> Result<String, TransceiverError> {
    json_str(obj, key)
        .filter(|s| is_valid_identifier(s))
        .map(str::to_owned)
        .ok_or_else(|| TransceiverError::InvalidEvent(err.into()))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Platform {
    Macos,
    Android,
}

impl Platform {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Macos => "macos",
            Self::Android => "android",
        }
    }

    pub fn capture_size(self, w: u32, h: u32) -> Result<(u32, u32), TransceiverError> {
        if self == Self::Macos {
            return capture_size(w, h);
        }
        let long = (270_u64 * u64::from(w.max(h)))
            .checked_div(u64::from(w.min(h)))
            .and_then(|v| u32::try_from(2 * v).ok())
            .ok_or_else(invalid_geometry)?;
        Ok(if w > h { (long, 540) } else { (540, long) })
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ReasoningEffort {
    Low,
    Medium,
    High,
}

impl ReasoningEffort {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Low => "low",
            Self::Medium => "medium",
            Self::High => "high",
        }
    }

    #[must_use]
    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "low" => Some(Self::Low),
            "medium" => Some(Self::Medium),
            "high" => Some(Self::High),
            _ => None,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CloseReason {
    ClientClosed,
    Hangup,
    Expired,
    ProtocolError,
    ServerClosed,
}

impl CloseReason {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::ClientClosed => "client_closed",
            Self::Hangup => "hangup",
            Self::Expired => "expired",
            Self::ProtocolError => "protocol_error",
            Self::ServerClosed => "server_closed",
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct OfferConfig {
    pub platform: Platform,
    pub reasoning_effort: ReasoningEffort,
    pub drawing_supported: bool,
    pub command_extensions: Vec<String>,
    pub input: Vec<Value>,
}

impl Default for OfferConfig {
    fn default() -> Self {
        Self {
            platform: Platform::Macos,
            reasoning_effort: ReasoningEffort::Low,
            drawing_supported: true,
            command_extensions: vec!["hangup".to_owned()],
            input: Vec::new(),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AnswerPayload {
    pub session_id: String,
    pub transport_type: String,
    pub sdp: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SignalingErrorCategory {
    pub category: &'static str,
    pub access_denied: bool,
}

pub fn resolve_signaling_url(raw: &str) -> Result<String, TransceiverError> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.chars().any(char::is_whitespace) {
        return Err(TransceiverError::InvalidSignalingUrl(
            "empty or contains whitespace".into(),
        ));
    }
    let rest = trimmed.strip_prefix("https://").ok_or_else(|| {
        TransceiverError::InvalidSignalingUrl(format!("unsupported scheme in {trimmed}"))
    })?;
    let without_query = rest.split(['?', '#']).next().unwrap_or_default();
    let host = without_query.split('/').next().unwrap_or_default();
    if host.is_empty() || host.starts_with(':') {
        return Err(TransceiverError::InvalidSignalingUrl("missing host".into()));
    }
    Ok(format!("https://{without_query}"))
}

pub fn validate_bearer_token(token: &str) -> Result<&str, TransceiverError> {
    if token.is_empty()
        || !token.bytes().all(|b| b.is_ascii_graphic())
        || token.to_ascii_lowercase().starts_with("bearer")
    {
        return Err(TransceiverError::InvalidCredential(
            "Use the credential by itself, without spaces or the 'Bearer' prefix.".into(),
        ));
    }
    Ok(token)
}

pub fn build_offer_headers(token: &str) -> Result<Vec<(String, String)>, TransceiverError> {
    let clean = validate_bearer_token(token)?;
    Ok(vec![
        ("Authorization".to_owned(), format!("Bearer {clean}")),
        ("Content-Type".to_owned(), "application/json".to_owned()),
        ("User-Agent".to_owned(), USER_AGENT.to_owned()),
    ])
}

#[must_use]
pub fn build_oauth_refresh_body(refresh_token: &str) -> String {
    format!(
        "grant_type=refresh_token&refresh_token={}&client_id={}",
        percent_encode(refresh_token),
        percent_encode(CODEX_OAUTH_CLIENT_ID)
    )
}

fn percent_encode(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for byte in input.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'.' | b'_' | b'~') {
            out.push(char::from(byte));
        } else {
            let _ = fmt::write(&mut out, format_args!("%{byte:02X}"));
        }
    }
    out
}

pub fn encode_offer_payload(sdp: &str, config: &OfferConfig) -> Result<String, TransceiverError> {
    if !sdp.starts_with("v=0") {
        return Err(TransceiverError::InvalidBootstrap(
            "Offer SDP must start with v=0".into(),
        ));
    }
    let payload = json!({
        "session": {
            "type": "skydive",
            "computer": {
                "platform": config.platform.as_str(),
                "reasoning_effort": config.reasoning_effort.as_str(),
                "command_extensions": config.command_extensions,
                "timing": {
                    "sleep_mode": "relative",
                    "client_monotonic": true,
                    "client_action_freshness": true,
                },
                "keyboard": {"keys": [], "symbolic_hotkeys": []},
                "drawing": {"supported": config.drawing_supported},
                "previews": [],
            },
            "input": config.input,
        },
        "transport": {"type": "webrtc", "dcid": DATA_CHANNEL_ID, "sdp": sdp},
    });
    serde_json::to_string(&payload).map_err(|e| TransceiverError::InvalidJson(e.to_string()))
}

pub fn decode_answer_payload(raw: &str) -> Result<AnswerPayload, TransceiverError> {
    check_limit("signaling answer", raw.len(), ANSWER_MAX_BYTES)?;
    let val: Value =
        serde_json::from_str(raw).map_err(|e| TransceiverError::InvalidJson(e.to_string()))?;
    let boot = |m: &str| TransceiverError::InvalidBootstrap(m.into());
    let obj = val.as_object().ok_or_else(|| boot("Expected object"))?;
    let session = obj
        .get("session")
        .and_then(Value::as_object)
        .ok_or_else(|| boot("Missing session"))?;
    let transport = obj
        .get("transport")
        .and_then(Value::as_object)
        .ok_or_else(|| boot("Missing transport"))?;
    let transport_type =
        json_str(transport, "type").ok_or_else(|| boot("Missing transport.type"))?;
    if transport_type != "webrtc" {
        return Err(boot("Unsupported transport.type"));
    }
    if transport
        .get("dcid")
        .is_some_and(|v| v.as_u64() != Some(u64::from(DATA_CHANNEL_ID)))
    {
        return Err(boot("Invalid dcid"));
    }
    let session_id = json_str(session, "id").ok_or_else(|| boot("Missing session.id"))?;
    if !is_valid_identifier(session_id) {
        return Err(boot("Invalid session.id"));
    }
    let sdp = json_str(transport, "sdp").ok_or_else(|| boot("Missing sdp"))?;
    if !sdp.starts_with("v=0") {
        return Err(boot("Answer SDP must start with v=0"));
    }
    Ok(AnswerPayload {
        session_id: session_id.to_owned(),
        transport_type: transport_type.to_owned(),
        sdp: sdp.to_owned(),
    })
}

const fn sig_cat(category: &'static str, access_denied: bool) -> SignalingErrorCategory {
    SignalingErrorCategory {
        category,
        access_denied,
    }
}

#[must_use]
pub fn categorize_signaling_error(status: u16, body: Option<&[u8]>) -> SignalingErrorCategory {
    match status {
        401 => return sig_cat("access", false),
        403 => return sig_cat("access", true),
        400 => {}
        _ => return sig_cat("", false),
    }
    let Some(bytes) = body.filter(|b| !b.is_empty()) else {
        return sig_cat("empty", false);
    };
    let message = String::from_utf8_lossy(&bytes[..bytes.len().min(8_192)]).to_ascii_lowercase();
    let trimmed = message.trim();
    if trimmed.is_empty() {
        return sig_cat("empty", false);
    }
    if message.contains("<html") {
        return sig_cat("html", false);
    }
    if ["platform", "macos", "android"]
        .iter()
        .any(|m| message.contains(m))
    {
        return sig_cat("platform", false);
    }
    let words = message.replace(['_', '-'], " ");
    const ENTITLEMENT: &str = "entitlement|access denied|no access|not have access|n’t have access|n't have access|skydive access required|forbidden|not entitled|permission denied|skydive not enabled|skydive is not enabled";
    if ENTITLEMENT.split('|').any(|m| words.contains(m)) {
        return sig_cat("entitlement", true);
    }
    const ACCESS: &str = "permission|access|unauthorized|not allowed|unsupported client|entitlement|forbidden|not enabled|authorization";
    if ACCESS.split('|').any(|m| message.contains(m)) {
        return sig_cat("access", false);
    }
    if message.contains("sdp") || message.contains("webrtc") {
        return sig_cat("transport", false);
    }
    const FIELDS: &str = "keyboard|command_extensions|timing|reasoning_effort|drawing|previews|model|audio|video|transport|computer|input|session";
    if let Some(field) = FIELDS.split('|').find(|&f| message.contains(f)) {
        return sig_cat(field, false);
    }
    if ["missing", "required", "validation"]
        .iter()
        .any(|m| message.contains(m))
    {
        return sig_cat("schema", false);
    }
    sig_cat(
        if trimmed.starts_with('{') {
            "json"
        } else {
            "other"
        },
        false,
    )
}

const KNOWN_ERROR_TERMS: &str = "access denied forbidden unauthorized entitlement authentication quota limit platform macos android keyboard keys drawing previews reasoning extensions timing monotonic freshness model context input audio video transport computer session unsupported invalid missing required unknown expected allowed unavailable command status result results interrupted cancelled failed code timestamp error value";

#[must_use]
pub fn classify_service_error(
    code: Option<&str>,
    message: Option<&str>,
    before_creation: bool,
) -> TransceiverError {
    let joined = format!(
        "{} {}",
        code.unwrap_or_default(),
        message.unwrap_or_default()
    )
    .to_ascii_lowercase();
    let terms: Vec<&str> = joined
        .split(|ch: char| !ch.is_ascii_alphabetic())
        .filter(|s| !s.is_empty())
        .collect();
    let phrase = terms.join(" ");
    const ENTITLEMENT_PHRASES: &str = "entitlement|forbidden|not entitled|access denied|permission denied|no access|not have access|don t have access|doesn t have access|skydive access required|skydive not enabled|skydive is not enabled";
    if before_creation && ENTITLEMENT_PHRASES.split('|').any(|p| phrase.contains(p)) {
        return TransceiverError::AccessDenied(ACCESS_DENIED_MESSAGE.to_owned());
    }
    let mut seen = BTreeSet::new();
    let categories: Vec<&str> = terms
        .into_iter()
        .filter(|t| KNOWN_ERROR_TERMS.split(' ').any(|k| k == *t) && seen.insert(*t))
        .collect();
    if categories.is_empty() {
        TransceiverError::Disconnected("Skydive service error".into())
    } else {
        TransceiverError::Disconnected(format!("Skydive service error ({})", categories.join(",")))
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AxisValue {
    pub absolute: Option<i32>,
    pub relative: Option<i32>,
}

impl AxisValue {
    pub fn resolve(self, origin: Option<i32>) -> Result<i32, TransceiverError> {
        match (self.absolute, self.relative, origin) {
            (Some(abs), None, _) if abs >= 0 => Ok(abs),
            (None, Some(rel), Some(orig)) => {
                orig.checked_add(rel).filter(|&p| p >= 0).ok_or_else(|| {
                    TransceiverError::InvalidCommand("Invalid or unanchored move axis".into())
                })
            }
            _ => Err(TransceiverError::InvalidCommand(
                "Invalid or unanchored move axis".into(),
            )),
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct InkStroke {
    pub points: Vec<(u32, u32)>,
    pub color: String,
    pub size: f64,
    pub text: Option<String>,
}

#[derive(Clone, Debug, PartialEq)]
pub enum SkydiveCommand {
    Move {
        x: AxisValue,
        y: AxisValue,
    },
    Click {
        button: String,
        x: Option<f64>,
        y: Option<f64>,
        click_count: u8,
    },
    DragStart {
        button: String,
    },
    Release {
        key: Option<String>,
        button: Option<String>,
    },
    Scroll {
        dx: i32,
        dy: i32,
    },
    Hold {
        key: String,
    },
    Press {
        key: Option<String>,
        character: Option<String>,
    },
    Hotkey {
        name: String,
    },
    Text(String),
    Sleep {
        ms: u64,
    },
    Ink {
        tool: String,
        points: Vec<String>,
        text: Option<String>,
        color: Option<String>,
        gesture: Option<String>,
        size: Option<f64>,
    },
    AnnotationsClear,
    Label(String),
    Stop,
    Hangup,
    Unknown(String),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CommandOp {
    Begin,
    Delta,
    Ready,
    Cancelled,
}

impl CommandOp {
    #[must_use]
    pub fn parse(raw: &str) -> Option<Self> {
        match raw {
            "begin" => Some(Self::Begin),
            "delta" => Some(Self::Delta),
            "ready" => Some(Self::Ready),
            "cancelled" => Some(Self::Cancelled),
            _ => None,
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct CommandUpdate {
    pub op: CommandOp,
    pub command_id: String,
    pub command_type: Option<String>,
    pub field: Option<String>,
    pub append_text: Option<String>,
    pub append_points: Option<Vec<String>>,
    pub capture_ntp_ms: Option<u64>,
    pub command: Option<SkydiveCommand>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CommandResultItem {
    pub command_id: String,
    pub status: String,
    pub code: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ClientEvent {
    InputTextAppend {
        event_id: String,
        submission_id: String,
        text: String,
    },
    CommandResults {
        event_id: String,
        results: Vec<CommandResultItem>,
        held_modifiers: Vec<String>,
    },
    ToolResultSubmit {
        event_id: String,
        call_id: String,
        status: String,
        output: String,
    },
    SessionClose {
        event_id: String,
    },
}

#[derive(Clone, Debug, PartialEq)]
pub enum ServerEvent {
    SessionCreated {
        session_id: String,
    },
    InputAccepted {
        client_event_id: String,
        submission_id: Option<String>,
        delivery: String,
    },
    TelemetryFrame,
    LabelUpdated {
        text: String,
        capture_ntp_ms: Option<u64>,
    },
    ToolCall {
        call_id: String,
    },
    SafetyStarted {
        check_id: String,
    },
    SafetyFinished {
        check_id: String,
        outcome: String,
    },
    Commands {
        batch_seq: u64,
        updates: Vec<CommandUpdate>,
    },
    Closed {
        reason: String,
    },
    Error {
        code: Option<String>,
        message: Option<String>,
    },
}

pub fn encode_client_event(event: &ClientEvent) -> Result<String, TransceiverError> {
    let payload = match event {
        ClientEvent::InputTextAppend {
            event_id,
            submission_id,
            text,
        } => {
            if text.trim().is_empty()
                || (text.len() > INPUT_TEXT_MAX_BYTES
                    && !sim::mutated(sim::Mutation::IgnoreTransceiverLimits))
            {
                return Err(TransceiverError::InvalidEvent(
                    "A typed Skydive instruction is required.".into(),
                ));
            }
            json!({
                "type": "input.text.append", "source": "typed", "text": text,
                "event_id": event_id, "submission_id": submission_id,
            })
        }
        ClientEvent::CommandResults {
            event_id,
            results,
            held_modifiers,
        } => {
            let items: Vec<Value> = results
                .iter()
                .map(|r| {
                    let mut m = Map::new();
                    if let Some(code) = &r.code {
                        m.insert("code".into(), json!(code));
                    }
                    m.insert("command_id".into(), json!(r.command_id));
                    m.insert("status".into(), json!(r.status));
                    Value::Object(m)
                })
                .collect();
            json!({
                "event_id": event_id, "held_modifiers": held_modifiers,
                "results": items, "type": "computer.command.results",
            })
        }
        ClientEvent::ToolResultSubmit {
            event_id,
            call_id,
            status,
            output,
        } => json!({
            "type": "tool.result.submit", "call_id": call_id,
            "status": status, "output": output, "event_id": event_id,
        }),
        ClientEvent::SessionClose { event_id } => json!({
            "type": "session.close", "event_id": event_id,
        }),
    };
    let encoded = serde_json::to_string(&payload)
        .map_err(|e| TransceiverError::InvalidJson(e.to_string()))?;
    check_limit("client event", encoded.len(), EVENT_MAX_BYTES)?;
    Ok(encoded)
}

pub fn decode_server_event(raw: &str) -> Result<ServerEvent, TransceiverError> {
    check_limit("server event", raw.len(), EVENT_MAX_BYTES)?;
    let val: Value =
        serde_json::from_str(raw).map_err(|e| TransceiverError::InvalidJson(e.to_string()))?;
    let obj = val
        .as_object()
        .ok_or_else(|| TransceiverError::InvalidJson("Malformed Skydive server event.".into()))?;
    let kind = json_str(obj, "type")
        .ok_or_else(|| TransceiverError::InvalidJson("Missing event type.".into()))?;
    match kind {
        "error" => {
            let err_obj = obj.get("error").and_then(Value::as_object);
            let code = err_obj
                .and_then(|e| e.get("code"))
                .or_else(|| obj.get("code"))
                .and_then(Value::as_str)
                .map(str::to_owned);
            let message = err_obj
                .and_then(|e| e.get("message"))
                .or_else(|| obj.get("message"))
                .or_else(|| obj.get("error"))
                .and_then(Value::as_str)
                .map(str::to_owned);
            Ok(ServerEvent::Error { code, message })
        }
        "closed" => Ok(ServerEvent::Closed {
            reason: json_str(obj, "reason").unwrap_or_default().to_owned(),
        }),
        "session.created" => {
            let session = obj
                .get("session")
                .and_then(Value::as_object)
                .ok_or_else(|| TransceiverError::InvalidEvent("Missing session.id".into()))?;
            Ok(ServerEvent::SessionCreated {
                session_id: json_id(session, "id", "Missing session.id")?,
            })
        }
        "input.accepted" => Ok(ServerEvent::InputAccepted {
            client_event_id: json_str(obj, "client_event_id")
                .unwrap_or_default()
                .to_owned(),
            submission_id: json_str(obj, "submission_id").map(str::to_owned),
            delivery: json_str(obj, "delivery").unwrap_or_default().to_owned(),
        }),
        "telemetry.frame" => Ok(ServerEvent::TelemetryFrame),
        "computer.label.updated" => Ok(ServerEvent::LabelUpdated {
            text: obj
                .get("label")
                .and_then(Value::as_object)
                .and_then(|l| l.get("text"))
                .or_else(|| obj.get("label"))
                .or_else(|| obj.get("text"))
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_owned(),
            capture_ntp_ms: obj
                .get("input_video_capture_ntp_ms")
                .and_then(Value::as_u64),
        }),
        "tool.call" => Ok(ServerEvent::ToolCall {
            call_id: json_id(obj, "call_id", "Invalid tool call ID")?,
        }),
        "computer.safety.started" => Ok(ServerEvent::SafetyStarted {
            check_id: json_id(obj, "check_id", "Invalid safety check ID")?,
        }),
        "computer.safety.finished" => Ok(ServerEvent::SafetyFinished {
            check_id: json_id(obj, "check_id", "Invalid safety check ID")?,
            outcome: json_str(obj, "outcome").unwrap_or_default().to_owned(),
        }),
        "computer.commands" => {
            let batch_seq = obj
                .get("batch_seq")
                .and_then(Value::as_u64)
                .ok_or_else(|| TransceiverError::InvalidEvent("Invalid batch_seq".into()))?;
            let raw_updates = obj
                .get("updates")
                .and_then(Value::as_array)
                .ok_or_else(|| TransceiverError::InvalidEvent("Missing updates".into()))?;
            check_limit("command batch", raw_updates.len(), MAX_UPDATES_PER_BATCH)?;
            let updates = raw_updates
                .iter()
                .map(decode_command_update)
                .collect::<Result<_, _>>()?;
            Ok(ServerEvent::Commands { batch_seq, updates })
        }
        other => Err(TransceiverError::InvalidEvent(format!(
            "Unsupported Skydive event: {other}"
        ))),
    }
}

fn decode_command_update(raw: &Value) -> Result<CommandUpdate, TransceiverError> {
    let obj = raw
        .as_object()
        .ok_or_else(|| TransceiverError::InvalidEvent("Invalid command update".into()))?;
    let op = json_str(obj, "op")
        .and_then(CommandOp::parse)
        .ok_or_else(|| TransceiverError::InvalidEvent("Invalid command op".into()))?;
    let command_id = json_id(obj, "command_id", "Invalid command_id")?;
    let append_points = obj
        .get("append")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .map(|v| {
                    v.as_str()
                        .map(str::to_owned)
                        .ok_or_else(|| TransceiverError::InvalidEvent("Invalid ink preview".into()))
                })
                .collect::<Result<Vec<_>, _>>()
        })
        .transpose()?;
    let capture_ntp_ms = json_opt(obj, "input_video_capture_ntp_ms")
        .map(|v| {
            v.as_u64().ok_or_else(|| {
                TransceiverError::InvalidEvent("Invalid input_video_capture_ntp_ms".into())
            })
        })
        .transpose()?;
    let command = json_opt(obj, "command").map(decode_command).transpose()?;
    Ok(CommandUpdate {
        op,
        command_id,
        command_type: json_str(obj, "command_type").map(str::to_owned),
        field: json_str(obj, "field").map(str::to_owned),
        append_text: json_str(obj, "append").map(str::to_owned),
        append_points,
        capture_ntp_ms,
        command,
    })
}

pub fn decode_command(val: &Value) -> Result<SkydiveCommand, TransceiverError> {
    let obj = val
        .as_object()
        .ok_or_else(|| TransceiverError::InvalidCommand("Command must be an object".into()))?;
    let kind = json_str(obj, "type")
        .ok_or_else(|| TransceiverError::InvalidCommand("Missing command type".into()))?;
    let invalid = || TransceiverError::InvalidCommand(format!("Invalid {kind} fields"));
    let string = |k: &str| {
        json_opt(obj, k)
            .map(|v| v.as_str().ok_or_else(invalid))
            .transpose()
    };
    let number = |k: &str| {
        json_opt(obj, k)
            .map(|v| v.as_f64().ok_or_else(invalid))
            .transpose()
    };
    let has_any = |keys: &[&str]| keys.iter().any(|k| obj.contains_key(*k));
    match kind {
        "computer.move" => Ok(SkydiveCommand::Move {
            x: decode_axis(obj.get("x"))?,
            y: decode_axis(obj.get("y"))?,
        }),
        "computer.click" | "computer.double_click" => {
            let (x, y) = (number("x")?, number("y")?);
            if x.is_some() != y.is_some() {
                return Err(invalid());
            }
            let click_count = match (kind, json_opt(obj, "click_count").map(Value::as_u64)) {
                ("computer.double_click", None | Some(Some(2))) => 2,
                ("computer.click", None) => 1,
                ("computer.click", Some(Some(n))) if n > 0 => {
                    u8::try_from(n).map_err(|e| TransceiverError::InvalidCommand(e.to_string()))?
                }
                _ => return Err(invalid()),
            };
            Ok(SkydiveCommand::Click {
                button: string("button")?.unwrap_or("left").to_owned(),
                x,
                y,
                click_count,
            })
        }
        "computer.drag" => {
            if has_any(&["x", "y"]) {
                return Err(invalid());
            }
            Ok(SkydiveCommand::DragStart {
                button: string("button")?.unwrap_or("left").to_owned(),
            })
        }
        "computer.release" => {
            if has_any(&["character", "x", "y"]) {
                return Err(invalid());
            }
            Ok(SkydiveCommand::Release {
                key: string("key")?.map(str::to_owned),
                button: string("button")?.map(str::to_owned),
            })
        }
        "computer.scroll" => {
            let delta = |k: &str| {
                obj.get(k)
                    .and_then(Value::as_i64)
                    .and_then(|v| i32::try_from(v).ok())
                    .ok_or_else(|| TransceiverError::InvalidCommand("Invalid scroll deltas".into()))
            };
            Ok(SkydiveCommand::Scroll {
                dx: delta("dx")?,
                dy: delta("dy")?,
            })
        }
        "computer.hold" => {
            if has_any(&["button", "character"]) {
                return Err(TransceiverError::InvalidCommand(
                    "Invalid modifier hold".into(),
                ));
            }
            let key = json_str(obj, "key")
                .ok_or_else(|| TransceiverError::InvalidCommand("Invalid modifier hold".into()))?;
            Ok(SkydiveCommand::Hold {
                key: key.to_owned(),
            })
        }
        "computer.press" => {
            if has_any(&["button", "name"]) {
                return Err(TransceiverError::InvalidCommand(
                    "Ambiguous key command".into(),
                ));
            }
            let (key, character) = (string("key")?, string("character")?);
            if key.is_some() == character.is_some() {
                return Err(invalid());
            }
            Ok(SkydiveCommand::Press {
                key: key.map(str::to_owned),
                character: character.map(str::to_owned),
            })
        }
        "computer.hotkey" => {
            if has_any(&["button", "key", "character"]) {
                return Err(TransceiverError::InvalidCommand(
                    "Ambiguous hotkey command".into(),
                ));
            }
            let name = json_str(obj, "name").ok_or_else(|| {
                TransceiverError::InvalidCommand("Ambiguous hotkey command".into())
            })?;
            Ok(SkydiveCommand::Hotkey {
                name: name.to_owned(),
            })
        }
        "computer.text" => {
            let text = json_str(obj, "text")
                .filter(|t| !t.is_empty() && t.len() <= INPUT_TEXT_MAX_BYTES)
                .ok_or_else(|| TransceiverError::InvalidCommand("Invalid text".into()))?;
            Ok(SkydiveCommand::Text(text.to_owned()))
        }
        "computer.sleep" => {
            let ms = obj
                .get("ms")
                .or_else(|| obj.get("duration_ms"))
                .and_then(Value::as_u64)
                .ok_or_else(invalid)?;
            Ok(SkydiveCommand::Sleep { ms })
        }
        "computer.ink" => {
            let tool = string("tool")?.ok_or_else(invalid)?.to_owned();
            let points = obj
                .get("points")
                .and_then(Value::as_array)
                .filter(|v| (1..=MAX_INK_POINTS).contains(&v.len()))
                .ok_or_else(invalid)?
                .iter()
                .map(|v| v.as_str().map(str::to_owned).ok_or_else(invalid))
                .collect::<Result<_, _>>()?;
            Ok(SkydiveCommand::Ink {
                tool,
                points,
                text: string("text")?.map(str::to_owned),
                color: string("color")?.map(str::to_owned),
                gesture: string("gesture")?.map(str::to_owned),
                size: number("size")?,
            })
        }
        "computer.annotations.clear" => Ok(SkydiveCommand::AnnotationsClear),
        "computer.label" => Ok(SkydiveCommand::Label(
            json_str(obj, "text").unwrap_or_default().to_owned(),
        )),
        "computer.stop" => Ok(SkydiveCommand::Stop),
        "computer.hangup" => Ok(SkydiveCommand::Hangup),
        other => Ok(SkydiveCommand::Unknown(other.to_owned())),
    }
}

fn decode_axis(raw: Option<&Value>) -> Result<AxisValue, TransceiverError> {
    let invalid = || TransceiverError::InvalidCommand("Invalid move axis".into());
    let val = raw.ok_or_else(invalid)?;
    let (absolute, relative) = match val.as_object() {
        Some(obj) => (obj.get("absolute"), obj.get("relative")),
        None => (Some(val), None),
    };
    let int = |v: &Value| {
        v.as_i64()
            .and_then(|n| i32::try_from(n).ok())
            .ok_or_else(invalid)
    };
    match (absolute, relative) {
        (Some(v), None) => {
            let v = int(v)?;
            (v >= 0)
                .then_some(AxisValue {
                    absolute: Some(v),
                    relative: None,
                })
                .ok_or_else(invalid)
        }
        (None, Some(v)) => Ok(AxisValue {
            absolute: None,
            relative: Some(int(v)?),
        }),
        _ => Err(invalid()),
    }
}

#[derive(Clone, Copy, Debug)]
pub struct InkStrokeRequest<'a> {
    pub tool: &'a str,
    pub points: &'a [String],
    pub text: Option<&'a str>,
    pub color: Option<&'a str>,
    pub gesture: Option<&'a str>,
    pub size: Option<f64>,
    pub frame_width: u32,
    pub frame_height: u32,
}

pub fn parse_ink_stroke(req: &InkStrokeRequest<'_>) -> Result<InkStroke, TransceiverError> {
    let writing = req.tool == "text1";
    let valid_pen = matches!(
        req.tool,
        "pen" | "pen2" | "pen3" | "pen4" | "pen5" | "pen6" | "pen7"
    );
    if !(writing || valid_pen)
        || req.gesture.is_some_and(|g| g != "stroke")
        || req.points.is_empty()
        || req.points.len() > MAX_INK_POINTS
        || req.size.is_some_and(|s| !s.is_finite() || s <= 0.0)
    {
        return Err(TransceiverError::InvalidCommand("Unsupported ink".into()));
    }
    if writing
        && (req.points.len() != 1
            || !req
                .text
                .is_some_and(|t| !t.trim().is_empty() && t.len() <= INPUT_TEXT_MAX_BYTES))
    {
        return Err(TransceiverError::InvalidCommand("Invalid ink text".into()));
    }
    let bad_pt = || TransceiverError::InvalidCommand("Invalid ink point".into());
    let coord = |s: &str, max: u32| -> Result<u32, TransceiverError> {
        if s.is_empty() || s.len() > 5 || !s.bytes().all(|b| b.is_ascii_digit()) {
            return Err(bad_pt());
        }
        s.parse::<u32>()
            .ok()
            .filter(|&v| v < max)
            .ok_or_else(bad_pt)
    };
    let points = req
        .points
        .iter()
        .map(|raw| {
            let (xs, ys) = raw.split_once(',').ok_or_else(bad_pt)?;
            Ok((coord(xs, req.frame_width)?, coord(ys, req.frame_height)?))
        })
        .collect::<Result<Vec<_>, _>>()?;
    let color = req
        .color
        .filter(|c| is_valid_ink_color(c))
        .unwrap_or(if writing { "white" } else { "blue" })
        .to_owned();
    Ok(InkStroke {
        points,
        color,
        size: req.size.unwrap_or(if writing { 24.0 } else { 4.0 }),
        text: writing.then(|| req.text.map(str::to_owned)).flatten(),
    })
}

fn is_valid_ink_color(color: &str) -> bool {
    matches!(
        color,
        "red" | "orange" | "yellow" | "green" | "blue" | "purple" | "white" | "black"
    ) || (color.len() == 7
        && color.starts_with('#')
        && color.bytes().skip(1).all(|b| b.is_ascii_hexdigit()))
}

fn is_valid_identifier(raw: &str) -> bool {
    let trimmed = raw.trim();
    !trimmed.is_empty() && trimmed.len() <= 256 && !trimmed.chars().any(char::is_whitespace)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct EncodedFrame {
    pub input_window: u64,
    pub capture_ntp_ms: u64,
    pub width: u32,
    pub height: u32,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum SessionLifecycle {
    #[default]
    Idle,
    AwaitingSessionCreated,
    Active,
    Closed,
}

#[derive(Clone, Debug, PartialEq)]
pub enum SessionEffect {
    ActivateMedia,
    SendClientEvent(ClientEvent),
    ExecuteCommand {
        command_id: String,
        command: SkydiveCommand,
        capture_ntp_ms: Option<u64>,
    },
    ShowLabel(String),
    ClearAnnotations,
    TurnReset,
    ReleaseAllHolds,
    Closed(CloseReason),
}

#[derive(Clone, Debug)]
struct SessionState {
    lifecycle: SessionLifecycle,
    expected_session_id: Option<String>,
    active_session_id: Option<String>,
    started_at_ms: u64,
    connected_at_ms: Option<u64>,
    last_batch_seq: Option<u64>,
    next_event_seq: u64,
    input_window: u64,
    pictures: BTreeMap<u64, EncodedFrame>,
    picture_order: VecDeque<u64>,
    held_modifiers: BTreeSet<String>,
    hold_started_ms: Option<u64>,
    active_drag: Option<String>,
    active_safety_checks: BTreeSet<String>,
    staged_commands: BTreeSet<String>,
}

impl Default for SessionState {
    fn default() -> Self {
        Self {
            lifecycle: SessionLifecycle::Idle,
            expected_session_id: None,
            active_session_id: None,
            started_at_ms: 0,
            connected_at_ms: None,
            last_batch_seq: None,
            next_event_seq: 1,
            input_window: 1,
            pictures: BTreeMap::new(),
            picture_order: VecDeque::new(),
            held_modifiers: BTreeSet::new(),
            hold_started_ms: None,
            active_drag: None,
            active_safety_checks: BTreeSet::new(),
            staged_commands: BTreeSet::new(),
        }
    }
}

pub struct TransceiverSession {
    state: Atom<SessionState>,
}

impl Default for TransceiverSession {
    fn default() -> Self {
        Self::new()
    }
}

impl TransceiverSession {
    #[must_use]
    pub fn new() -> Self {
        Self {
            state: Atom::new(SessionState::default()),
        }
    }

    #[must_use]
    pub fn lifecycle(&self) -> SessionLifecycle {
        self.state.read(|s| s.lifecycle)
    }

    #[must_use]
    pub fn active_session_id(&self) -> Option<String> {
        self.state.read(|s| s.active_session_id.clone())
    }

    #[must_use]
    pub fn current_input_window(&self) -> u64 {
        self.state.read(|s| s.input_window)
    }

    pub fn begin_handshake(&self, answer: &AnswerPayload, now_ms: u64) {
        self.state.update(|s| {
            let (next_event_seq, input_window) = (s.next_event_seq, s.input_window);
            *s = SessionState {
                lifecycle: SessionLifecycle::AwaitingSessionCreated,
                expected_session_id: Some(answer.session_id.clone()),
                started_at_ms: now_ms,
                next_event_seq,
                input_window,
                ..SessionState::default()
            };
        });
    }

    pub fn advance_input_window(&self) -> u64 {
        self.state.update(|s| {
            s.input_window = s.input_window.saturating_add(1);
            s.input_window
        })
    }

    pub fn record_encoded_frame(&self, frame: EncodedFrame) {
        self.state.update(|s| {
            if !s.pictures.contains_key(&frame.capture_ntp_ms) {
                s.picture_order.push_back(frame.capture_ntp_ms);
            }
            s.pictures.insert(frame.capture_ntp_ms, frame);
            while s.picture_order.len() > MAX_PICTURES {
                if let Some(oldest) = s.picture_order.pop_front() {
                    s.pictures.remove(&oldest);
                }
            }
        });
    }

    #[must_use]
    pub fn is_frame_fresh(&self, capture_ntp_ms: u64) -> bool {
        self.state.read(|s| s.fresh(capture_ntp_ms))
    }

    pub fn on_server_event(
        &self,
        event: ServerEvent,
        now_ms: u64,
    ) -> Result<Vec<SessionEffect>, TransceiverError> {
        self.state.update(|s| {
            let mut effects = Vec::new();
            match &event {
                ServerEvent::SessionCreated { session_id } => {
                    if s.lifecycle != SessionLifecycle::AwaitingSessionCreated {
                        return Err(TransceiverError::SessionMismatch(
                            "Unexpected session.created".into(),
                        ));
                    }
                    if let Some(expected) = &s.expected_session_id
                        && expected != session_id
                        && !sim::mutated(sim::Mutation::SkipSessionCreatedMatch)
                    {
                        return Err(TransceiverError::SessionMismatch(format!(
                            "session.created id {session_id} != answer id {expected}"
                        )));
                    }
                    s.lifecycle = SessionLifecycle::Active;
                    s.active_session_id = Some(session_id.clone());
                    s.connected_at_ms = Some(now_ms);
                    effects.push(SessionEffect::ActivateMedia);
                }
                ServerEvent::InputAccepted { .. } | ServerEvent::TelemetryFrame => {}
                ServerEvent::LabelUpdated { text, .. } => {
                    if s.lifecycle == SessionLifecycle::Active {
                        effects.push(SessionEffect::ShowLabel(text.clone()));
                    }
                }
                ServerEvent::ToolCall { call_id } => {
                    effects.push(SessionEffect::SendClientEvent(
                        ClientEvent::ToolResultSubmit {
                            event_id: s.next_id(),
                            call_id: call_id.clone(),
                            status: "error".to_owned(),
                            output: "Tools are not supported.".to_owned(),
                        },
                    ));
                }
                ServerEvent::SafetyStarted { check_id } => {
                    s.active_safety_checks.insert(check_id.clone());
                }
                ServerEvent::SafetyFinished { check_id, .. } => {
                    s.active_safety_checks.remove(check_id);
                }
                ServerEvent::Commands { batch_seq, updates } => {
                    s.admit_batch(*batch_seq, updates)?;
                    process_command_batch(s, updates.clone(), now_ms, |_, effect| {
                        effects.push(effect);
                        Outcome::Succeeded
                    });
                }
                ServerEvent::Closed { .. } => {
                    s.close();
                    effects.push(SessionEffect::ReleaseAllHolds);
                    effects.push(SessionEffect::Closed(CloseReason::ServerClosed));
                }
                ServerEvent::Error { code, message } => {
                    let before_creation = s.lifecycle != SessionLifecycle::Active;
                    s.close();
                    return Err(classify_service_error(
                        code.as_deref(),
                        message.as_deref(),
                        before_creation,
                    ));
                }
            }
            Ok(effects)
        })
    }

    #[must_use]
    pub fn tick_watchdogs(&self, now_ms: u64) -> Vec<SessionEffect> {
        let mut effects = Vec::new();
        self.state.update(|s| {
            if s.lifecycle == SessionLifecycle::AwaitingSessionCreated
                && now_ms.saturating_sub(s.started_at_ms) >= HANDSHAKE_TIMEOUT_MS
            {
                s.lifecycle = SessionLifecycle::Closed;
                effects.push(SessionEffect::Closed(CloseReason::Expired));
                return;
            }
            if s.lifecycle != SessionLifecycle::Active {
                return;
            }
            if s.connected_at_ms
                .is_some_and(|ms| now_ms.saturating_sub(ms) >= CALL_LIFETIME_MS)
            {
                s.close();
                effects.push(SessionEffect::ReleaseAllHolds);
                effects.push(SessionEffect::SendClientEvent(ClientEvent::SessionClose {
                    event_id: s.next_id(),
                }));
                effects.push(SessionEffect::Closed(CloseReason::Expired));
                return;
            }
            if s.hold_started_ms
                .is_some_and(|ms| now_ms.saturating_sub(ms) >= HOLD_WATCHDOG_MS)
            {
                s.release_holds();
                effects.push(SessionEffect::ReleaseAllHolds);
            }
        });
        effects
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Outcome {
    Succeeded,
    Stale,
    Invalid,
    Unsupported,
    Failed,
}

impl Outcome {
    fn result(self, command_id: String) -> CommandResultItem {
        let (status, code) = match self {
            Self::Succeeded => ("succeeded", None),
            Self::Stale => ("skipped", Some("stale_context")),
            Self::Invalid => ("failed", Some("invalid_command")),
            Self::Unsupported => ("failed", Some("unsupported_command")),
            Self::Failed => ("failed", Some("execution_failed")),
        };
        CommandResultItem {
            command_id,
            status: status.into(),
            code: code.map(str::to_owned),
        }
    }
}

impl SessionState {
    fn next_id(&mut self) -> String {
        let id = self.next_event_seq;
        self.next_event_seq = self.next_event_seq.saturating_add(1);
        format!("evt_{id}")
    }

    fn close(&mut self) {
        self.lifecycle = SessionLifecycle::Closed;
        self.release_holds();
    }

    fn admit_batch(&mut self, seq: u64, updates: &[CommandUpdate]) -> Result<(), TransceiverError> {
        if self.lifecycle != SessionLifecycle::Active {
            return Err(TransceiverError::InvalidEvent(
                "Received commands before session.created".into(),
            ));
        }
        if let Some(prev) = self.last_batch_seq
            && seq <= prev
            && !sim::mutated(sim::Mutation::IgnoreBatchSeqOrder)
        {
            return Err(TransceiverError::SequenceError(format!(
                "Non-monotonic batch_seq {seq} after {prev}"
            )));
        }
        if updates.len() > MAX_UPDATES_PER_BATCH
            || updates.iter().any(|u| !is_valid_identifier(&u.command_id))
        {
            return Err(TransceiverError::InvalidEvent(
                "Invalid command batch".into(),
            ));
        }
        self.last_batch_seq = Some(seq);
        Ok(())
    }

    fn release_holds(&mut self) {
        self.active_drag = None;
        self.held_modifiers.clear();
        self.hold_started_ms = None;
    }

    fn record_holds(&mut self, command: &SkydiveCommand, now_ms: u64) {
        match command {
            SkydiveCommand::Hold { key } => {
                self.held_modifiers.insert(key.clone());
            }
            SkydiveCommand::DragStart { button } => self.active_drag = Some(button.clone()),
            SkydiveCommand::Release { key, button } => {
                if let Some(k) = key {
                    self.held_modifiers.remove(k);
                }
                if button.is_some() {
                    self.active_drag = None;
                }
                if key.is_none() && button.is_none() {
                    self.release_holds();
                }
            }
            SkydiveCommand::Stop | SkydiveCommand::Hangup => self.release_holds(),
            _ => return,
        }
        if self.held_modifiers.is_empty() && self.active_drag.is_none() {
            self.hold_started_ms = None;
        } else {
            self.hold_started_ms.get_or_insert(now_ms);
        }
    }

    fn fresh(&self, stamp: u64) -> bool {
        sim::mutated(sim::Mutation::IgnoreStaleContext)
            || self
                .pictures
                .get(&stamp)
                .is_some_and(|frame| frame.input_window == self.input_window)
    }
}

fn command_effect(
    update: &CommandUpdate,
    command: &SkydiveCommand,
    send: &mut impl FnMut(SessionEffect) -> Outcome,
) -> Outcome {
    match command {
        SkydiveCommand::Unknown(_) => Outcome::Unsupported,
        SkydiveCommand::Stop => match send(SessionEffect::ReleaseAllHolds) {
            Outcome::Succeeded => send(SessionEffect::TurnReset),
            other => other,
        },
        SkydiveCommand::Hangup => send(SessionEffect::ReleaseAllHolds),
        SkydiveCommand::Label(text) => send(SessionEffect::ShowLabel(text.clone())),
        SkydiveCommand::AnnotationsClear => send(SessionEffect::ClearAnnotations),
        _ => send(SessionEffect::ExecuteCommand {
            command_id: update.command_id.clone(),
            command: command.clone(),
            capture_ntp_ms: update.capture_ntp_ms,
        }),
    }
}

fn process_command_batch(
    s: &mut SessionState,
    updates: Vec<CommandUpdate>,
    now_ms: u64,
    mut send: impl FnMut(&SessionState, SessionEffect) -> Outcome,
) {
    let mut results = Vec::with_capacity(updates.len());
    let (mut terminal, mut hangup) = (false, false);
    for update in updates {
        match update.op {
            CommandOp::Begin => {
                s.staged_commands.insert(update.command_id);
            }
            CommandOp::Delta => {}
            CommandOp::Cancelled => {
                s.staged_commands.remove(&update.command_id);
            }
            CommandOp::Ready => {
                s.staged_commands.remove(&update.command_id);
                let Some(cmd) = &update.command else {
                    results.push(Outcome::Invalid.result(update.command_id));
                    continue;
                };
                if hangup
                    || (terminal && !matches!(cmd, SkydiveCommand::Hangup))
                    || update.capture_ntp_ms.is_some_and(|stamp| !s.fresh(stamp))
                {
                    results.push(Outcome::Stale.result(update.command_id));
                    continue;
                }
                hangup = matches!(cmd, SkydiveCommand::Hangup);
                terminal = hangup || matches!(cmd, SkydiveCommand::Stop);
                let outcome = command_effect(&update, cmd, &mut |effect| send(s, effect));
                if outcome == Outcome::Succeeded {
                    s.record_holds(cmd, now_ms);
                }
                results.push(outcome.result(update.command_id));
            }
        }
    }
    if !results.is_empty() {
        let event_id = s.next_id();
        send(
            s,
            SessionEffect::SendClientEvent(ClientEvent::CommandResults {
                event_id,
                results,
                held_modifiers: s.held_modifiers.iter().cloned().collect(),
            }),
        );
    }
    if hangup {
        s.lifecycle = SessionLifecycle::Closed;
        let event_id = s.next_id();
        send(
            s,
            SessionEffect::SendClientEvent(ClientEvent::SessionClose { event_id }),
        );
        send(s, SessionEffect::Closed(CloseReason::Hangup));
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ScreenGeometry {
    logical_width: f64,
    logical_height: f64,
    backing_scale: f64,
    frame_width: u32,
    frame_height: u32,
}

fn invalid_geometry() -> TransceiverError {
    TransceiverError::InvalidEvent("Invalid screen geometry".into())
}

pub fn capture_size(display_w: u32, display_h: u32) -> Result<(u32, u32), TransceiverError> {
    if display_w == 0 || display_h == 0 {
        return Err(invalid_geometry());
    }
    let (w, h) = (f64::from(display_w), f64::from(display_h));
    let scale = 1.0_f64.min(1920.0 / w).min(1080.0 / h);
    let even = |d: f64| ((d * scale).round() as u32 & !1).max(2);
    Ok((even(w), even(h)))
}

impl ScreenGeometry {
    pub fn capture_size(w: u32, h: u32) -> Result<(u32, u32), TransceiverError> {
        capture_size(w, h)
    }

    pub fn new(
        logical_width: f64,
        logical_height: f64,
        backing_scale: f64,
        frame_width: u32,
        frame_height: u32,
    ) -> Result<Self, TransceiverError> {
        if frame_width == 0
            || frame_height == 0
            || [
                logical_width,
                logical_height,
                backing_scale,
                logical_width * backing_scale,
                logical_height * backing_scale,
            ]
            .iter()
            .any(|d| !d.is_finite() || *d <= 0.0)
        {
            return Err(invalid_geometry());
        }
        Ok(Self {
            logical_width,
            logical_height,
            backing_scale,
            frame_width,
            frame_height,
        })
    }

    pub const fn frame_size(self) -> (u32, u32) {
        (self.frame_width, self.frame_height)
    }

    pub const fn backing_scale(self) -> f64 {
        self.backing_scale
    }

    pub const fn logical_size(self) -> (f64, f64) {
        (self.logical_width, self.logical_height)
    }

    pub fn map_frame_point(self, x: f64, y: f64) -> Result<(f64, f64), TransceiverError> {
        let (w, h) = (f64::from(self.frame_width), f64::from(self.frame_height));
        if (!(0.0..w).contains(&x) || !(0.0..h).contains(&y))
            && !sim::mutated(sim::Mutation::IgnoreGeometryBounds)
        {
            return Err(TransceiverError::InvalidCommand(
                "Point outside capture".into(),
            ));
        }
        Ok((x / w * self.logical_width, y / h * self.logical_height))
    }
}

pub struct Offer {
    headers: Vec<(String, String)>,
    body: String,
}

impl Offer {
    pub const fn url(&self) -> &'static str {
        DEFAULT_SIGNALING_URL
    }

    pub fn headers(&self) -> &[(String, String)] {
        &self.headers
    }

    pub fn body(&self) -> &str {
        &self.body
    }
}

#[must_use]
pub struct OfferBuilder<'a> {
    token: &'a str,
    sdp: &'a str,
    config: OfferConfig,
    instruction: Option<&'a str>,
}

impl<'a> OfferBuilder<'a> {
    pub fn new(token: &'a str, sdp: &'a str) -> Self {
        Self {
            token,
            sdp,
            config: OfferConfig::default(),
            instruction: None,
        }
    }

    pub const fn platform(mut self, platform: Platform) -> Self {
        self.config.platform = platform;
        self
    }

    pub const fn reasoning_effort(mut self, effort: ReasoningEffort) -> Self {
        self.config.reasoning_effort = effort;
        self
    }

    pub const fn drawing_supported(mut self, supported: bool) -> Self {
        self.config.drawing_supported = supported;
        self
    }

    pub const fn instruction(mut self, text: &'a str) -> Self {
        self.instruction = Some(text);
        self
    }

    pub fn build(mut self) -> Result<Offer, TransceiverError> {
        let headers = build_offer_headers(self.token)?;
        if !sim::mutated(sim::Mutation::SkipOfferVideoCheck) {
            validate_h264_only_sdp(self.sdp)?;
        }
        if let Some(text) = self.instruction {
            if text.trim().is_empty() || text.len() > INPUT_TEXT_MAX_BYTES {
                return Err(TransceiverError::InvalidEvent(
                    "Invalid offer instruction".into(),
                ));
            }
            self.config.input.push(json!({
                "type": "message", "role": "user", "content": [{"type": "input_text", "text": text}]
            }));
        }
        Ok(Offer {
            headers,
            body: encode_offer_payload(self.sdp, &self.config)?,
        })
    }
}

fn invalid_video() -> TransceiverError {
    TransceiverError::InvalidBootstrap("Expected only H.264 video in offer SDP".into())
}

pub fn validate_h264_only_sdp(sdp: &str) -> Result<(), TransceiverError> {
    let mut lines = sdp.lines().peekable();
    if lines.next() != Some("v=0") {
        return Err(TransceiverError::InvalidBootstrap(
            "Expected SDP version 0".into(),
        ));
    }
    let mut video = false;
    while let Some(line) = lines.next() {
        let mut fields = line.split_ascii_whitespace();
        if fields.next() != Some("m=video") {
            continue;
        }
        let mut pending: BTreeSet<_> = fields.skip(2).collect();
        let mut h264 = false;
        while let Some(attr) = lines.next_if(|l| !l.starts_with("m=")) {
            let Some(mapping) = attr.strip_prefix("a=rtpmap:") else {
                continue;
            };
            let mut parts = mapping.split_ascii_whitespace();
            let (id, codec) = (
                parts.next().ok_or_else(invalid_video)?,
                parts.next().ok_or_else(invalid_video)?,
            );
            if !pending.remove(id) || id.parse::<u8>().is_err() {
                return Err(invalid_video());
            }
            if codec.eq_ignore_ascii_case("H264/90000") {
                h264 = true;
            } else if !["rtx/90000", "red/90000", "ulpfec/90000", "flexfec-03/90000"]
                .iter()
                .any(|n| codec.eq_ignore_ascii_case(n))
            {
                return Err(invalid_video());
            }
        }
        if !h264 || !pending.is_empty() {
            return Err(invalid_video());
        }
        video = true;
    }
    video.then_some(()).ok_or_else(invalid_video)
}

fn schema_obj(properties: Map<String, Value>) -> Value {
    let required: Vec<_> = properties.keys().collect();
    json!({"type": "object", "properties": properties, "required": required, "additionalProperties": false})
}

fn schema_cmd(kind: &str, fields: &[(&str, &Value)]) -> Value {
    let mut properties = Map::new();
    properties.insert("type".into(), json!({"type": "string", "enum": [kind]}));
    for &(k, v) in fields {
        properties.insert(k.to_owned(), v.clone());
    }
    schema_obj(properties)
}

#[must_use]
pub fn skydive_command_batch_json_schema() -> Value {
    let integer = json!({"type": "integer", "minimum": i32::MIN, "maximum": i32::MAX});
    let absolute = json!({"type": "integer", "minimum": 0, "maximum": i32::MAX});
    let axis = json!({"anyOf": [
        absolute,
        schema_obj(Map::from_iter([("absolute".into(), absolute.clone())])),
        schema_obj(Map::from_iter([("relative".into(), integer.clone())])),
    ]});
    let coordinate = json!({"type": ["number", "null"], "minimum": 0});
    let button = json!({"type": "string", "enum": ["left", "right", "middle"]});
    let release = json!({"type": ["string", "null"], "enum": ["left", "right", "middle", null]});
    let click = [("button", &button), ("x", &coordinate), ("y", &coordinate)];
    let string = json!({"type": "string"});
    let optional = json!({"type": ["string", "null"]});
    let modifier = json!({"type": "string", "enum": ["shift", "ctrl", "cmd", "option"]});
    let duration = json!({"type": "integer", "minimum": 0, "maximum": u64::MAX});
    let ink_tool = json!({"type": "string", "enum": ["pen", "pen2", "pen3", "pen4", "pen5", "pen6", "pen7", "text1"]});
    let ink_points = json!({"type": "array", "minItems": 1, "maxItems": MAX_INK_POINTS, "items": {"type": "string", "pattern": "^[0-9]{1,5},[0-9]{1,5}$"}});
    let ink_gesture = json!({"type": ["string", "null"], "enum": ["stroke", null]});
    let ink_size = json!({"type": ["number", "null"], "exclusiveMinimum": 0});
    let commands = [
        schema_cmd("computer.move", &[("x", &axis), ("y", &axis)]),
        schema_cmd("computer.click", &click),
        schema_cmd("computer.double_click", &click),
        schema_cmd("computer.drag", &[("button", &button)]),
        schema_cmd(
            "computer.release",
            &[("key", &optional), ("button", &release)],
        ),
        schema_cmd("computer.scroll", &[("dx", &integer), ("dy", &integer)]),
        schema_cmd("computer.hold", &[("key", &modifier)]),
        schema_cmd(
            "computer.press",
            &[("key", &optional), ("character", &optional)],
        ),
        schema_cmd("computer.hotkey", &[("name", &string)]),
        schema_cmd("computer.text", &[("text", &string)]),
        schema_cmd("computer.sleep", &[("ms", &duration)]),
        schema_cmd(
            "computer.ink",
            &[
                ("tool", &ink_tool),
                ("points", &ink_points),
                ("text", &optional),
                ("color", &optional),
                ("gesture", &ink_gesture),
                ("size", &ink_size),
            ],
        ),
        schema_cmd("computer.annotations.clear", &[]),
        schema_cmd("computer.label", &[("text", &string)]),
        schema_cmd("computer.stop", &[]),
        schema_cmd("computer.hangup", &[]),
    ];
    schema_obj(Map::from_iter([(
        "commands".into(),
        json!({"type": "array", "maxItems": MAX_UPDATES_PER_BATCH, "items": {"anyOf": commands}}),
    )]))
}

fn find_nal(input: &[u8], matches: impl Fn(u8) -> bool) -> Option<usize> {
    input
        .windows(4)
        .position(|w| matches!(w, [0, 0, 1, byte] if matches(byte & 0x1f)))
}

pub fn inject_stime_sei(
    input: &[u8],
    ntp_ms: u64,
    elapsed_us: i64,
) -> Result<Vec<u8>, TransceiverError> {
    let index = find_nal(input, |k| (1..=5).contains(&k))
        .ok_or_else(|| TransceiverError::InvalidEvent("Missing H.264 slice".into()))?;
    let at = index
        .checked_sub(1)
        .filter(|&prev| input.get(prev) == Some(&0))
        .unwrap_or(index);
    let (prefix, suffix) = input.split_at(at);
    let mut out = Vec::with_capacity(input.len() + STIME_HEADROOM);
    out.extend_from_slice(prefix);
    out.extend_from_slice(&[0, 0, 0, 1, 6]);
    out.extend_from_slice(&STIME_HEADER);
    if sim::mutated(sim::Mutation::CorruptStimeSei)
        && let Some(last) = out.last_mut()
    {
        *last = 2;
    }
    let seconds = (ntp_ms / 1_000) as u32;
    let fraction = ((ntp_ms % 1_000) << 32).div_ceil(1_000) as u32;
    let ntp = (u64::from(seconds) << 32) | u64::from(fraction);
    let mut zeros = 0;
    for byte in ntp
        .to_be_bytes()
        .into_iter()
        .chain(elapsed_us.to_be_bytes())
    {
        if zeros == 2 && byte <= 3 {
            out.push(3);
            zeros = 0;
        }
        out.push(byte);
        zeros = if byte == 0 { zeros + 1 } else { 0 };
    }
    out.extend_from_slice(&[0x80, 0, 0, 3, 0, 0, 3, 0, 0, 3, 0, 0x80]);
    out.extend_from_slice(suffix);
    Ok(out)
}

#[must_use]
pub fn extract_stime_sei(mut input: &[u8]) -> Option<(u64, i64)> {
    while let Some(start) = find_nal(input, |k| k == 6) {
        input = input.get(start + 4..)?;
        if let Some(body) = input.strip_prefix(&STIME_HEADER)
            && let Some(stamp) = decode_stamp(body)
        {
            return Some(stamp);
        }
    }
    None
}

fn decode_stamp(ebsp: &[u8]) -> Option<(u64, i64)> {
    let mut bytes = ebsp.iter().copied();
    let mut payload = [0_u8; 24];
    let mut zeros = 0;
    for value in &mut payload {
        let mut byte = bytes.next()?;
        if zeros == 2 {
            match byte {
                0..=2 => return None,
                3 => {
                    byte = bytes.next().filter(|&b| b <= 3)?;
                    zeros = 0;
                }
                _ => {}
            }
        }
        *value = byte;
        zeros = if byte == 0 { zeros + 1 } else { 0 };
    }
    if bytes.next()? != 0x80 || !payload.ends_with(&i64::MIN.to_be_bytes()) {
        return None;
    }
    let seconds = u32::from_be_bytes(payload[0..4].try_into().ok()?);
    let fraction = u32::from_be_bytes(payload[4..8].try_into().ok()?);
    let elapsed_us = i64::from_be_bytes(payload[8..16].try_into().ok()?);
    Some((
        u64::from(seconds) * 1_000 + ((u64::from(fraction) * 1_000) >> 32),
        elapsed_us,
    ))
}

#[derive(Default, Clone, Copy, PartialEq, Eq)]
enum DecoderPhase {
    #[default]
    Start,
    First,
    Next,
    Object,
    Separator,
    Newline,
    Line,
    WrapperEnd,
    Done,
    Failed,
}

#[derive(Default)]
pub struct StreamingCommandDecoder {
    phase: DecoderPhase,
    partial: Vec<u8>,
    depth: u32,
    quoted: bool,
    escaped: bool,
    array: bool,
    wrapped: bool,
    count: usize,
}

fn malformed_stream() -> TransceiverError {
    TransceiverError::InvalidJson("Malformed or incomplete command stream".into())
}

fn is_wrapper(bytes: &[u8]) -> bool {
    bytes
        .strip_prefix(b"{")
        .and_then(|r| r.trim_ascii_start().strip_prefix(br#""commands""#))
        .and_then(|r| r.trim_ascii_start().strip_prefix(b":"))
        .is_some_and(|end| end.trim_ascii().is_empty())
}

impl StreamingCommandDecoder {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    pub fn push(
        &mut self,
        delta: &[u8],
        mut emit: impl FnMut(SkydiveCommand) -> Result<(), TransceiverError>,
    ) -> Result<(), TransceiverError> {
        let result = self.scan(delta, &mut emit);
        if result.is_err() {
            self.phase = DecoderPhase::Failed;
        }
        result
    }

    pub fn finish(self) -> Result<(), TransceiverError> {
        match self.phase {
            DecoderPhase::Done | DecoderPhase::Newline | DecoderPhase::Line => Ok(()),
            _ => Err(malformed_stream()),
        }
    }

    fn scan(
        &mut self,
        delta: &[u8],
        emit: &mut impl FnMut(SkydiveCommand) -> Result<(), TransceiverError>,
    ) -> Result<(), TransceiverError> {
        let mut start = 0;
        for (index, &byte) in delta.iter().enumerate() {
            if self.phase != DecoderPhase::Object {
                self.boundary(byte)?;
                start = index;
                continue;
            }
            let bytes = self.partial.len() + index + 1 - start;
            if bytes > EVENT_MAX_BYTES && !sim::mutated(sim::Mutation::IgnoreStreamLimit) {
                return Err(TransceiverError::Oversized {
                    kind: "stream command",
                    bytes,
                    limit: EVENT_MAX_BYTES,
                });
            }
            if self.quoted {
                if self.escaped {
                    self.escaped = false;
                } else if byte == b'\\' {
                    self.escaped = true;
                } else if byte == b'"' {
                    self.quoted = false;
                }
                continue;
            }
            match byte {
                b'"' => self.quoted = true,
                b'{' => self.depth += 1,
                b'[' if !self.array && self.count == 0 && self.depth == 1 => {
                    let prefix = delta.get(start..index).ok_or_else(malformed_stream)?;
                    if self.start_wrapper(prefix) {
                        continue;
                    }
                }
                b'}' => {
                    self.depth -= 1;
                    if self.depth == 0 {
                        let last = delta.get(start..=index).ok_or_else(malformed_stream)?;
                        emit(self.complete(last)?)?;
                    }
                }
                _ => {}
            }
        }
        if self.phase == DecoderPhase::Object {
            self.partial
                .extend_from_slice(delta.get(start..).ok_or_else(malformed_stream)?);
        }
        Ok(())
    }

    fn start_wrapper(&mut self, prefix: &[u8]) -> bool {
        let wrapped = if self.partial.is_empty() {
            is_wrapper(prefix)
        } else {
            let len = self.partial.len();
            self.partial.extend_from_slice(prefix);
            let m = is_wrapper(&self.partial);
            self.partial.truncate(len);
            m
        };
        if wrapped {
            self.array = true;
            self.wrapped = true;
            self.phase = DecoderPhase::First;
            self.partial.clear();
        }
        wrapped
    }

    fn boundary(&mut self, byte: u8) -> Result<(), TransceiverError> {
        self.phase = match (self.phase, byte) {
            (DecoderPhase::Failed, _) => return Err(malformed_stream()),
            (DecoderPhase::Newline, b'\n') => DecoderPhase::Line,
            (phase, b' ' | b'\n' | b'\r' | b'\t') => phase,
            (DecoderPhase::Start, b'[') => {
                self.array = true;
                DecoderPhase::First
            }
            (DecoderPhase::First | DecoderPhase::Separator, b']') => {
                if self.wrapped {
                    DecoderPhase::WrapperEnd
                } else {
                    DecoderPhase::Done
                }
            }
            (DecoderPhase::WrapperEnd, b'}') => DecoderPhase::Done,
            (DecoderPhase::Separator, b',') => DecoderPhase::Next,
            (
                DecoderPhase::Start | DecoderPhase::First | DecoderPhase::Next | DecoderPhase::Line,
                b'{',
            ) => {
                if self.array && self.count >= MAX_UPDATES_PER_BATCH {
                    return Err(TransceiverError::InvalidEvent("Too many commands".into()));
                }
                self.depth = 1;
                DecoderPhase::Object
            }
            _ => return Err(malformed_stream()),
        };
        Ok(())
    }

    fn complete(&mut self, last: &[u8]) -> Result<SkydiveCommand, TransceiverError> {
        let raw = if self.partial.is_empty() {
            last
        } else {
            self.partial.extend_from_slice(last);
            &self.partial
        };
        let value = serde_json::from_slice(raw)
            .map_err(|e| TransceiverError::InvalidJson(e.to_string()))?;
        let command = decode_command(&value)?;
        if matches!(command, SkydiveCommand::Unknown(_)) {
            return Err(TransceiverError::InvalidCommand(
                "Unsupported command".into(),
            ));
        }
        self.partial.clear();
        self.phase = if self.array {
            DecoderPhase::Separator
        } else {
            DecoderPhase::Newline
        };
        self.count += 1;
        Ok(command)
    }
}

type Point = (f64, f64);
const DOUBLE_TAP_LIMIT_MS: u64 = 220;

#[derive(Clone, Debug, PartialEq)]
pub enum DesktopAction<'a> {
    ActivateMedia,
    Move {
        point: Point,
        drag: Option<Button>,
    },
    Click {
        point: Point,
        button: Button,
        count: u8,
        second_tap: bool,
    },
    DragStart {
        point: Point,
        button: Button,
    },
    Release {
        key: Option<&'a str>,
        button: Option<Button>,
    },
    Scroll {
        point: Point,
        dx: i32,
        dy: i32,
    },
    Hold(&'a str),
    PressKey(&'a str),
    PressCharacter(&'a str),
    Hotkey(&'a str),
    Text(&'a str),
    Sleep {
        ms: u64,
    },
    Ink {
        points: Vec<Point>,
        color: String,
        size: f64,
        text: Option<String>,
    },
    ClearAnnotations,
    Label(&'a str),
    ReleaseAllHolds,
    TurnReset,
    Closed(CloseReason),
}

pub trait DesktopActuator {
    fn perform(&mut self, action: DesktopAction<'_>) -> Result<(), TransceiverError>;
}

#[derive(Default)]
struct Gestures {
    scrolls: BTreeSet<u64>,
    tap: Option<(u64, Point)>,
    tapped_at_ms: u64,
}

pub struct SkydiveDriver<A: DesktopActuator> {
    session: TransceiverSession,
    actuator: A,
    geometry: ScreenGeometry,
    cursor: Option<Point>,
    gestures: Gestures,
}

impl<A: DesktopActuator> SkydiveDriver<A> {
    pub fn new(actuator: A, geometry: ScreenGeometry) -> Self {
        Self {
            session: TransceiverSession::new(),
            actuator,
            geometry,
            cursor: None,
            gestures: Gestures::default(),
        }
    }

    pub const fn actuator(&self) -> &A {
        &self.actuator
    }

    pub fn lifecycle(&self) -> SessionLifecycle {
        self.session.lifecycle()
    }

    pub fn begin_handshake(
        &mut self,
        answer: &AnswerPayload,
        now_ms: u64,
    ) -> Result<(), TransceiverError> {
        if self.lifecycle() == SessionLifecycle::Active {
            self.actuator.perform(DesktopAction::ReleaseAllHolds)?;
        }
        self.cursor = None;
        self.gestures = Gestures::default();
        self.session.begin_handshake(answer, now_ms);
        Ok(())
    }

    pub fn resize(&mut self, geometry: ScreenGeometry) -> Result<(), TransceiverError> {
        if self.geometry != geometry {
            self.invalidate_context()?;
            self.geometry = geometry;
        }
        Ok(())
    }

    pub fn invalidate_context(&mut self) -> Result<(), TransceiverError> {
        self.session.advance_input_window();
        self.cursor = None;
        self.gestures = Gestures::default();
        self.actuator.perform(DesktopAction::ReleaseAllHolds)?;
        self.session.state.update(SessionState::release_holds);
        Ok(())
    }

    pub fn record_frame(&mut self, capture_ntp_ms: u64) {
        let (width, height) = self.geometry.frame_size();
        self.session.record_encoded_frame(EncodedFrame {
            input_window: self.session.current_input_window(),
            capture_ntp_ms,
            width,
            height,
        });
    }

    pub fn tick_watchdogs(&mut self, now_ms: u64) -> Result<Vec<ClientEvent>, TransceiverError> {
        self.apply_effects(self.session.tick_watchdogs(now_ms))
    }

    pub fn on_server_event(
        &mut self,
        event: ServerEvent,
        now_ms: u64,
    ) -> Result<Vec<ClientEvent>, TransceiverError> {
        if let ServerEvent::Commands { batch_seq, updates } = event {
            self.gestures = Gestures::default();
            return self.run_batch(batch_seq, updates, now_ms);
        }
        match self.session.on_server_event(event, now_ms) {
            Ok(effects) => self.apply_effects(effects),
            Err(error) => {
                if self.lifecycle() == SessionLifecycle::Closed {
                    self.actuator.perform(DesktopAction::ReleaseAllHolds)?;
                    self.actuator
                        .perform(DesktopAction::Closed(CloseReason::ProtocolError))?;
                }
                Err(error)
            }
        }
    }

    pub fn dispatch(
        &mut self,
        command: SkydiveCommand,
        capture_ntp_ms: Option<u64>,
        now_ms: u64,
    ) -> Result<Vec<ClientEvent>, TransceiverError> {
        let batch_seq = self
            .session
            .state
            .read(|s| s.last_batch_seq.unwrap_or(0))
            .checked_add(1)
            .ok_or_else(|| TransceiverError::SequenceError("Batch overflow".into()))?;
        let update = CommandUpdate {
            op: CommandOp::Ready,
            command_id: format!("cmd_{batch_seq}"),
            command_type: None,
            field: None,
            append_text: None,
            append_points: None,
            capture_ntp_ms,
            command: Some(command),
        };
        self.run_batch(batch_seq, vec![update], now_ms)
    }

    fn run_batch(
        &mut self,
        seq: u64,
        updates: Vec<CommandUpdate>,
        now_ms: u64,
    ) -> Result<Vec<ClientEvent>, TransceiverError> {
        let mut state = (*self.session.state.get()).clone();
        state.admit_batch(seq, &updates)?;
        let (mut events, mut err) = (Vec::new(), None);
        process_command_batch(&mut state, updates, now_ms, |state, effect| {
            self.apply_one(state, effect, Some(now_ms), &mut events, &mut err)
        });
        self.session.state.set(state);
        err.map_or(Ok(events), Err)
    }

    fn apply_effects(
        &mut self,
        effects: Vec<SessionEffect>,
    ) -> Result<Vec<ClientEvent>, TransceiverError> {
        let state = self.session.state.get();
        let (mut events, mut err) = (Vec::new(), None);
        for effect in effects {
            self.apply_one(&state, effect, None, &mut events, &mut err);
        }
        err.map_or(Ok(events), Err)
    }

    fn apply_one(
        &mut self,
        state: &SessionState,
        effect: SessionEffect,
        command_time: Option<u64>,
        events: &mut Vec<ClientEvent>,
        err: &mut Option<TransceiverError>,
    ) -> Outcome {
        let control = command_time.is_none() || matches!(effect, SessionEffect::Closed(_));
        let action = match effect {
            SessionEffect::SendClientEvent(event) => {
                events.push(event);
                return Outcome::Succeeded;
            }
            SessionEffect::ExecuteCommand {
                command,
                capture_ntp_ms,
                ..
            } => {
                let Some(now_ms) = command_time else {
                    return Outcome::Invalid;
                };
                let prev = self.gestures.tap.take().filter(|_| {
                    now_ms
                        .checked_sub(self.gestures.tapped_at_ms)
                        .is_some_and(|age| age <= DOUBLE_TAP_LIMIT_MS)
                });
                return self.gesture(state, &command, capture_ntp_ms, prev, now_ms);
            }
            SessionEffect::ShowLabel(ref text) => DesktopAction::Label(text),
            SessionEffect::ClearAnnotations => DesktopAction::ClearAnnotations,
            SessionEffect::ActivateMedia => DesktopAction::ActivateMedia,
            SessionEffect::ReleaseAllHolds => DesktopAction::ReleaseAllHolds,
            SessionEffect::TurnReset => DesktopAction::TurnReset,
            SessionEffect::Closed(reason) => DesktopAction::Closed(reason),
        };
        self.gestures.tap = None;
        let result = self.actuator.perform(action);
        if control && let Err(e) = result {
            *err = Some(e);
            return Outcome::Failed;
        }
        driver_outcome(result)
    }

    fn gesture(
        &mut self,
        state: &SessionState,
        command: &SkydiveCommand,
        stamp: Option<u64>,
        previous: Option<(u64, Point)>,
        now_ms: u64,
    ) -> Outcome {
        let scroll = matches!(command, SkydiveCommand::Scroll { .. });
        if scroll
            && stamp.is_some_and(|s| self.gestures.scrolls.contains(&s))
            && !sim::mutated(sim::Mutation::ReplayScroll)
        {
            return Outcome::Stale;
        }
        let result = self.execute(state, command, stamp, previous);
        if result.is_ok()
            && let Some(stamp) = stamp
        {
            if scroll {
                self.gestures.scrolls.retain(|s| state.fresh(*s));
                self.gestures.scrolls.insert(stamp);
            }
            if let SkydiveCommand::Click {
                button,
                click_count: 1,
                ..
            } = command
                && button == "left"
                && let Some(point) = self.cursor
                && previous != Some((stamp, point))
            {
                self.gestures.tap = Some((stamp, point));
                self.gestures.tapped_at_ms = now_ms;
            }
        }
        driver_outcome(result)
    }

    fn pointer(&self) -> Result<Point, TransceiverError> {
        let (x, y) = self.cursor.ok_or_else(invalid_action)?;
        self.geometry.map_frame_point(x, y)
    }

    fn execute(
        &mut self,
        state: &SessionState,
        command: &SkydiveCommand,
        stamp: Option<u64>,
        previous: Option<(u64, Point)>,
    ) -> Result<(), TransceiverError> {
        let drag = state.active_drag.as_deref().map(parse_button).transpose()?;
        let action = match command {
            SkydiveCommand::Move { x, y } => {
                let x = f64::from(x.resolve(self.cursor.map(|p| p.0.round() as i32))?);
                let y = f64::from(y.resolve(self.cursor.map(|p| p.1.round() as i32))?);
                let point = self.geometry.map_frame_point(x, y)?;
                self.actuator.perform(DesktopAction::Move { point, drag })?;
                self.cursor = Some((x, y));
                return Ok(());
            }
            SkydiveCommand::Click {
                button: raw,
                x,
                y,
                click_count,
            } if drag.is_none() => {
                let at = match (x, y) {
                    (Some(x), Some(y)) => (*x, *y),
                    (None, None) => self.cursor.ok_or_else(invalid_action)?,
                    _ => return Err(invalid_action()),
                };
                let button = parse_button(raw)?;
                let point = self.geometry.map_frame_point(at.0, at.1)?;
                if *click_count == 0 {
                    return Err(invalid_action());
                }
                let second_tap = *click_count == 1
                    && button == Button::Left
                    && stamp.is_some_and(|s| previous == Some((s, at)));
                self.actuator.perform(DesktopAction::Click {
                    point,
                    button,
                    count: *click_count,
                    second_tap,
                })?;
                self.cursor = Some(at);
                return Ok(());
            }
            SkydiveCommand::DragStart { button: raw } if drag.is_none() => {
                DesktopAction::DragStart {
                    point: self.pointer()?,
                    button: parse_button(raw)?,
                }
            }
            SkydiveCommand::Scroll { dx, dy } if drag.is_none() => DesktopAction::Scroll {
                point: self.pointer()?,
                dx: *dx,
                dy: *dy,
            },
            SkydiveCommand::Release { key, button: raw } => {
                let release = raw.as_deref().map(parse_button).transpose()?;
                if release.is_some() && release != drag
                    || key
                        .as_ref()
                        .is_some_and(|k| !state.held_modifiers.contains(k))
                {
                    return Err(invalid_action());
                }
                DesktopAction::Release {
                    key: key.as_deref(),
                    button: release,
                }
            }
            SkydiveCommand::Hold { key }
                if matches!(
                    key.as_str(),
                    "shift"
                        | "ctrl"
                        | "control"
                        | "cmd"
                        | "command"
                        | "alt"
                        | "option"
                        | "meta"
                        | "super"
                ) && !state.held_modifiers.contains(key) =>
            {
                DesktopAction::Hold(key)
            }
            SkydiveCommand::Press {
                key: Some(k),
                character: None,
            } if !k.is_empty() => DesktopAction::PressKey(k),
            SkydiveCommand::Press {
                key: None,
                character: Some(c),
            } if c.chars().count() == 1 => DesktopAction::PressCharacter(c),
            SkydiveCommand::Hotkey { name } if !name.is_empty() => DesktopAction::Hotkey(name),
            SkydiveCommand::Text(t) if !t.is_empty() && t.len() <= INPUT_TEXT_MAX_BYTES => {
                DesktopAction::Text(t)
            }
            SkydiveCommand::Sleep { ms } => DesktopAction::Sleep { ms: *ms },
            SkydiveCommand::Ink {
                tool,
                points,
                text,
                color,
                gesture,
                size,
            } => {
                let (frame_width, frame_height) = self.geometry.frame_size();
                let stroke = parse_ink_stroke(&InkStrokeRequest {
                    tool,
                    points,
                    text: text.as_deref(),
                    color: color.as_deref(),
                    gesture: gesture.as_deref(),
                    size: *size,
                    frame_width,
                    frame_height,
                })?;
                let points = stroke
                    .points
                    .into_iter()
                    .map(|(x, y)| self.geometry.map_frame_point(f64::from(x), f64::from(y)))
                    .collect::<Result<_, _>>()?;
                DesktopAction::Ink {
                    points,
                    color: stroke.color,
                    size: stroke.size,
                    text: stroke.text,
                }
            }
            _ => return Err(invalid_action()),
        };
        self.actuator.perform(action)
    }
}

fn driver_outcome(result: Result<(), TransceiverError>) -> Outcome {
    match result {
        Ok(()) => Outcome::Succeeded,
        Err(_) if sim::mutated(sim::Mutation::AssumeDispatchSuccess) => Outcome::Succeeded,
        Err(TransceiverError::InvalidCommand(_)) => Outcome::Invalid,
        Err(_) => Outcome::Failed,
    }
}

fn invalid_action() -> TransceiverError {
    TransceiverError::InvalidCommand("Invalid desktop action".into())
}

fn parse_button(raw: &str) -> Result<Button, TransceiverError> {
    match raw {
        "left" => Ok(Button::Left),
        "right" => Ok(Button::Right),
        "middle" => Ok(Button::Middle),
        _ => Err(invalid_action()),
    }
}
