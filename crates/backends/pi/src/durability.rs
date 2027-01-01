use crate::types::{CacheRetention, PiContent, PiMessage};
use nanocode_agent_core::{
    HarnessFamily, ModelSelection, SessionCheckpoint, Thinking, input::PromptMessage,
};
use nanocode_durability::{
    AdmittedTurn, CheckpointFormat, EncodedPayload, Result as DurableResult, SessionRecord,
    TranscriptItem,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

pub const FAMILY: &str = "pi";
pub const FORMAT: &str = "pi.v1";

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct PiCheckpointPayload {
    pub format: String,
    pub model: String,
    pub thinking: String,
    pub messages: Vec<PiMessage>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub template: Option<crate::fold::PiPinnedTemplate>,
    #[serde(default)]
    pub cache_one_hour: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_retention: Option<CacheRetention>,
    #[serde(default)]
    pub last_request_unix_ms: u64,
    #[serde(default)]
    pub last_input_tokens: u64,
    #[serde(default)]
    pub last_est_tokens: u64,
}

pub(crate) fn resolve_cache_retention(
    one_hour: bool,
    retention: Option<CacheRetention>,
) -> Option<CacheRetention> {
    retention.or_else(|| one_hour.then_some(CacheRetention::Long))
}

impl PiCheckpointPayload {
    pub fn new(model: String, thinking: Thinking, messages: Vec<PiMessage>) -> Self {
        Self {
            format: FORMAT.to_owned(),
            model,
            thinking: thinking_str(thinking).to_owned(),
            messages,
            template: None,
            cache_one_hour: false,
            cache_retention: None,
            last_request_unix_ms: 0,
            last_input_tokens: 0,
            last_est_tokens: 0,
        }
    }

    pub fn resolved_cache_retention(&self) -> Option<CacheRetention> {
        resolve_cache_retention(self.cache_one_hour, self.cache_retention)
    }

    pub fn to_value(&self) -> Value {
        serde_json::to_value(self).unwrap_or_else(|_| json!({ "format": FORMAT }))
    }
}

pub const fn thinking_str(thinking: Thinking) -> &'static str {
    match thinking {
        Thinking::None => "none",
        Thinking::Low => "low",
        Thinking::Medium => "medium",
        Thinking::High => "high",
        Thinking::Xhigh => "xhigh",
        Thinking::Max | Thinking::Ultra => "max",
        Thinking::Persistent => "persistent",
    }
}

pub fn parse_thinking(raw: &str) -> Option<Thinking> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "none" | "off" => Some(Thinking::None),
        "low" | "minimal" => Some(Thinking::Low),
        "medium" => Some(Thinking::Medium),
        "high" => Some(Thinking::High),
        "xhigh" => Some(Thinking::Xhigh),
        "max" => Some(Thinking::Max),
        "ultra" => Some(Thinking::Ultra),
        "persistent" => Some(Thinking::Persistent),
        _ => None,
    }
}

pub fn decode_messages(checkpoint: &Value) -> Vec<PiMessage> {
    checkpoint
        .get("messages")
        .and_then(|v| serde_json::from_value(v.clone()).ok())
        .unwrap_or_default()
}

pub(crate) fn join_text(content: &[PiContent], sep: &str) -> String {
    content
        .iter()
        .filter_map(|b| match b {
            PiContent::Text { text } => Some(text.as_str()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join(sep)
}

fn map_text_messages<T>(
    messages: &[PiMessage],
    user: fn(String) -> T,
    asst: fn(String) -> T,
) -> Vec<T> {
    messages
        .iter()
        .filter_map(|m| {
            let (is_user, c) = match m {
                PiMessage::User { content } => (true, content),
                PiMessage::Assistant { content, .. } => (false, content),
                PiMessage::ToolResult { .. } => return None,
            };
            let text = join_text(c, "\n");
            (!text.is_empty()).then(|| if is_user { user(text) } else { asst(text) })
        })
        .collect()
}

pub fn prompt_messages(messages: &[PiMessage]) -> Vec<PromptMessage> {
    map_text_messages(messages, PromptMessage::user, PromptMessage::assistant)
}

fn resolve_thinking(cp: &Value, model: &str) -> Thinking {
    cp.get("thinking")
        .and_then(Value::as_str)
        .and_then(parse_thinking)
        .unwrap_or_else(|| crate::types::default_thinking_for_model(model))
}

pub struct PiCheckpointFormat;

impl CheckpointFormat for PiCheckpointFormat {
    fn family(&self) -> HarnessFamily {
        HarnessFamily::new(FAMILY)
    }

    fn owns(&self, cp: &Value) -> bool {
        cp.get("format").and_then(Value::as_str) == Some(FORMAT)
    }

    fn encode(&self, cp: Value) -> DurableResult<EncodedPayload> {
        EncodedPayload::encode(&cp)
    }

    fn session_checkpoint(
        &self,
        rec: &SessionRecord,
        cp: Value,
    ) -> DurableResult<SessionCheckpoint> {
        let model = cp
            .get("model")
            .and_then(Value::as_str)
            .map(|n| ModelSelection::new(HarnessFamily::new(FAMILY), n))
            .unwrap_or_else(|| rec.model.clone());
        let thinking = resolve_thinking(&cp, &model.model);
        Ok(SessionCheckpoint::native(
            rec.session_id.clone(),
            model,
            thinking,
            rec.lineage.clone(),
            rec.session_id.clone(),
            None,
            true,
            cp,
        ))
    }

    fn thinking(&self, rec: &SessionRecord, cp: &Value) -> DurableResult<Thinking> {
        let model = cp
            .get("model")
            .and_then(Value::as_str)
            .unwrap_or(rec.model.model.as_str());
        Ok(resolve_thinking(cp, model))
    }

    fn transcript(&self, cp: &Value, _turns: &[AdmittedTurn<'_>]) -> Vec<TranscriptItem> {
        map_text_messages(
            &decode_messages(cp),
            TranscriptItem::User,
            TranscriptItem::Assistant,
        )
    }
}
