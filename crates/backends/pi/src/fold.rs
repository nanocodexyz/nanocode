use crate::durability::{
    FAMILY, PiCheckpointPayload, decode_messages, join_text, parse_thinking,
    resolve_cache_retention,
};
use crate::types::{
    CacheRetention, PiContent, PiMessage, PiModelResponse, PiToolCall, PiToolSpec, ProviderKind,
    estimate_messages_tokens, estimate_model_messages_tokens, has_preservable_reasoning,
};
use nanocode_agent_core::Thinking;
use nanocode_durability::facts::{Decision, DurableFold, Fact, FoldError, Seen};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use serde_json::Value;
use std::collections::BTreeSet;

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PiPinnedTemplate {
    #[serde(default)]
    pub system_prompt: String,
    #[serde(default)]
    pub tools: Vec<PiToolSpec>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider: Option<ProviderKind>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prompt_cache_key: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub date: Option<String>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum PiDecision {
    Template(PiPinnedTemplate),
    TurnStarted {
        request_id: String,
        prompt: Vec<PiContent>,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        steers: Vec<Vec<PiContent>>,
    },
    UserMessage {
        content: Vec<PiContent>,
    },
    Compacted {
        messages: Vec<PiMessage>,
    },
    Compacting {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        active_turn: Option<String>,
    },
    TurnFinished {
        request_id: String,
    },
    CacheState {
        #[serde(default)]
        cache_one_hour: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        cache_retention: Option<CacheRetention>,
        #[serde(default)]
        last_request_unix_ms: u64,
    },
    Settings {
        thinking: Thinking,
    },
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct PiCompacted {
    pub messages: Vec<PiMessage>,
}

#[derive(Clone, Debug, Default, Deserialize, Serialize)]
pub struct PiFold {
    pub messages: Vec<PiMessage>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub active_turn: Option<String>,
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    pub answered_calls: BTreeSet<String>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    has_template: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    compacting: Option<Option<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub template: Option<PiPinnedTemplate>,
    #[serde(default)]
    pub cache_one_hour: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_retention: Option<CacheRetention>,
    #[serde(default)]
    pub last_request_unix_ms: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thinking: Option<Thinking>,
    #[serde(default)]
    pub last_input_tokens: u64,
    #[serde(default)]
    pub last_est_tokens: u64,
}

fn decode<T: DeserializeOwned>(seq: u64, raw: &str, label: &str) -> Result<T, FoldError> {
    serde_json::from_str(raw).map_err(|e| FoldError::Decode {
        seq,
        reason: format!("{label} does not decode: {e}"),
    })
}

impl PiFold {
    pub const fn has_template(&self) -> bool {
        self.has_template
    }

    pub fn resolved_cache_retention(&self) -> Option<CacheRetention> {
        resolve_cache_retention(self.cache_one_hour, self.cache_retention)
    }

    pub fn pending_tool_calls(&self) -> Vec<PiToolCall> {
        let mut answered = BTreeSet::new();
        let mut idx = self.messages.len();
        while let Some(PiMessage::ToolResult { tool_call_id, .. }) =
            idx.checked_sub(1).and_then(|i| self.messages.get(i))
        {
            answered.insert(tool_call_id.as_str());
            idx -= 1;
        }
        let Some(PiMessage::Assistant { content, .. }) =
            idx.checked_sub(1).and_then(|i| self.messages.get(i))
        else {
            return Vec::new();
        };
        content
            .iter()
            .filter_map(|b| match b {
                PiContent::ToolCall {
                    id,
                    name,
                    arguments,
                } if !answered.contains(id.as_str()) && !self.answered_calls.contains(id) => {
                    Some(PiToolCall {
                        id: id.clone(),
                        name: name.clone(),
                        arguments: arguments.clone(),
                    })
                }
                _ => None,
            })
            .collect()
    }

    pub fn completed_tail_text(&self) -> Option<String> {
        let PiMessage::Assistant { content, .. } = self.messages.last()? else {
            return None;
        };
        if content
            .iter()
            .any(|b| matches!(b, PiContent::ToolCall { .. }))
        {
            return None;
        }
        let text = join_text(content, "");
        (!text.trim().is_empty()).then_some(text)
    }
}

impl DurableFold for PiFold {
    const FAMILY: &'static str = FAMILY;
    const FORMAT: u32 = 1;
    type Decision = PiDecision;

    fn apply(&mut self, seq: u64, fact: Seen<'_, Self::Decision>) -> Result<(), FoldError> {
        use PiDecision::*;
        match fact {
            Fact::Base(base) => {
                let val: Value = decode(seq, base.checkpoint.get(), "pi base checkpoint")?;
                self.messages = decode_messages(&val);
                self.active_turn = None;
                self.answered_calls.clear();
                if let Ok(p) = serde_json::from_value::<PiCheckpointPayload>(val) {
                    self.template = p.template;
                    self.cache_one_hour = p.cache_one_hour;
                    self.cache_retention =
                        resolve_cache_retention(p.cache_one_hour, p.cache_retention);
                    self.last_request_unix_ms = p.last_request_unix_ms;
                    self.thinking = parse_thinking(&p.thinking);
                    self.last_input_tokens = p.last_input_tokens;
                    self.last_est_tokens = p.last_est_tokens;
                }
            }
            Fact::Decision(Decision::Backend(d)) => match d {
                Template(pinned) => {
                    self.has_template = true;
                    if !pinned.system_prompt.is_empty() || !pinned.tools.is_empty() {
                        self.template = Some(pinned.clone());
                    }
                }
                TurnStarted {
                    request_id,
                    prompt,
                    steers,
                } => {
                    self.active_turn = Some(request_id.clone());
                    self.answered_calls.clear();
                    self.messages.push(PiMessage::User {
                        content: prompt.clone(),
                    });
                    for steer in steers {
                        self.messages.push(PiMessage::User {
                            content: steer.clone(),
                        });
                    }
                }
                UserMessage { content } => {
                    self.messages.push(PiMessage::User {
                        content: content.clone(),
                    });
                }
                Compacted { messages } => {
                    self.messages.clone_from(messages);
                    (self.last_input_tokens, self.last_est_tokens) = (0, 0);
                }
                Compacting { active_turn } => {
                    if self.compacting.is_some() {
                        return Err(FoldError::Rejected {
                            seq,
                            reason: "a Pi compaction opened twice".to_owned(),
                        });
                    }
                    self.compacting = Some(active_turn.clone());
                }
                TurnFinished { .. } => {
                    self.active_turn = None;
                    self.answered_calls.clear();
                }
                CacheState {
                    cache_one_hour,
                    cache_retention,
                    last_request_unix_ms,
                } => {
                    let resolved = resolve_cache_retention(*cache_one_hour, *cache_retention);
                    self.cache_retention = resolved;
                    self.cache_one_hour = resolved == Some(CacheRetention::Long);
                    self.last_request_unix_ms = *last_request_unix_ms;
                }
                Settings { thinking } => self.thinking = Some(*thinking),
            },
            Fact::ModelOut(out) => {
                if let Some(active_turn) = self.compacting.take() {
                    let c: PiCompacted = decode(seq, out.response.get(), "pi compacted history")?;
                    self.messages = c.messages;
                    self.active_turn = active_turn;
                    self.answered_calls.clear();
                    (self.last_input_tokens, self.last_est_tokens) = (0, 0);
                    return Ok(());
                }
                let r: PiModelResponse = decode(seq, out.response.get(), "pi model output")?;
                let provider = r
                    .provider
                    .or_else(|| self.template.as_ref().and_then(|t| t.provider))
                    .or_else(|| r.reported_model.as_deref().map(ProviderKind::for_model));
                let reported_ctx = r.usage.context_tokens();
                let visible = !r.text().trim().is_empty() || !r.tool_calls().is_empty();
                let reasoning = [
                    ProviderKind::Anthropic,
                    ProviderKind::OpenAi,
                    ProviderKind::Google,
                ]
                .into_iter()
                .any(|p| has_preservable_reasoning(&r.content, p));
                let est_model = r.reported_model.clone();
                if !r.content.is_empty() && (visible || reasoning) {
                    self.messages.push(PiMessage::Assistant {
                        content: r.content,
                        model: r.reported_model,
                        provider,
                    });
                    self.answered_calls.clear();
                }
                if reported_ctx > 0 {
                    self.last_input_tokens = reported_ctx;
                    self.last_est_tokens = match est_model.as_deref() {
                        Some(m) => estimate_model_messages_tokens(m, &self.messages),
                        None => estimate_messages_tokens(&self.messages),
                    };
                }
            }
            Fact::EffectResult(r) => {
                let v: Value = serde_json::from_str(r.output.get())
                    .unwrap_or_else(|_| Value::String(r.output.get().to_owned()));
                let tool_name = v
                    .get("tool_name")
                    .and_then(Value::as_str)
                    .or(r.tool.as_deref())
                    .unwrap_or_default()
                    .to_owned();
                let content = v
                    .get("content")
                    .and_then(|c| serde_json::from_value(c.clone()).ok())
                    .unwrap_or_else(|| {
                        vec![PiContent::Text {
                            text: v.to_string(),
                        }]
                    });
                let is_error = v
                    .get("is_error")
                    .and_then(Value::as_bool)
                    .unwrap_or_else(|| r.status.as_deref() == Some("failed"));
                if self.answered_calls.insert(r.call_id.clone()) {
                    self.messages.push(PiMessage::ToolResult {
                        tool_call_id: r.call_id,
                        tool_name,
                        content,
                        is_error,
                    });
                }
            }
            Fact::Input(_) | Fact::Intent(_) | Fact::Decision(_) | Fact::Marker(_) => {}
        }
        Ok(())
    }

    fn request(&self) -> Result<Vec<u8>, FoldError> {
        serde_json::to_vec(&self.messages).map_err(|e| FoldError::Encode(e.to_string()))
    }
}
