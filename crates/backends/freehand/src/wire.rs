use nanocode_agent_core::events::AgentEventPublisher;
use nanocode_agent_core::{NanocodeError, Result, Thinking};
use nanocode_http::layer::Sender;
use nanocode_model_wire::anthropic::{self, AnthropicEndpoint, AnthropicRequestOptions};
use nanocode_model_wire::google::{self, GoogleEndpoint, GoogleRequestOptions};
use nanocode_model_wire::openai::{self, OpenAiEndpoint, OpenAiRequestOptions};
use nanocode_model_wire::types::{
    CacheRetention, PiContent, PiMessage, PiModelResponse, PiToolSpec,
    ProviderKind::{self, Anthropic, Google, OpenAi},
    default_max_output_tokens,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::sync::Arc;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Wire {
    pub protocol: ProviderKind,
    pub model: String,
    #[serde(default)]
    pub subscription: bool,
}

#[derive(Clone, Default)]
pub struct Endpoints {
    pub anthropic: Option<AnthropicEndpoint>,
    pub anthropic_sender: Option<Arc<dyn Sender>>,
    pub openai: Option<OpenAiEndpoint>,
    pub google: Option<GoogleEndpoint>,
    pub google_sender: Option<Arc<dyn Sender>>,
    pub sender: Option<Arc<dyn Sender>>,
}

pub struct StepRequest<'a> {
    pub session_id: &'a str,
    pub system_prompt: &'a str,
    pub items: &'a [Value],
    pub tools: &'a [PiToolSpec],
    pub thinking: Thinking,
    pub max_output_tokens: Option<u32>,
    pub cache_retention: CacheRetention,
    pub headless: bool,
    pub model_call_index: u32,
}

fn missing(what: &str, model: &str) -> NanocodeError {
    NanocodeError::InvalidRequest(format!("the freehand harness needs {what} for {model}"))
}

fn missing_ep(p: ProviderKind, model: &str) -> NanocodeError {
    missing(
        match p {
            Anthropic => "an Anthropic Messages endpoint",
            OpenAi => "an OpenAI Responses endpoint",
            Google => "a Google endpoint",
        },
        model,
    )
}

impl Endpoints {
    fn sender_for(&self, p: ProviderKind, model: &str) -> Result<&dyn Sender> {
        let specific = match p {
            Anthropic => self.anthropic_sender.as_ref(),
            Google => self.google_sender.as_ref(),
            OpenAi => None,
        };
        specific
            .or(self.sender.as_ref())
            .map(Arc::as_ref)
            .ok_or_else(|| missing("an HTTP sender", model))
    }
}

fn extended(body: &mut Value, key: &str, items: Vec<Value>) {
    let Some(obj) = body.as_object_mut() else {
        return;
    };
    match obj.get_mut(key) {
        Some(Value::Array(existing)) => existing.extend(items),
        _ => {
            obj.insert(key.to_owned(), Value::Array(items));
        }
    }
}

impl Wire {
    pub fn choose(model: &str, eps: &Endpoints) -> Result<Self> {
        let protocol = match ProviderKind::for_model(model) {
            Anthropic if eps.anthropic.is_some() => Anthropic,
            Google if eps.google.is_some() => Google,
            _ if eps.openai.is_some() => OpenAi,
            native => native,
        };
        let subscription = match protocol {
            Anthropic => eps.anthropic.as_ref().map(|e| e.subscription),
            OpenAi => eps.openai.as_ref().map(|e| e.subscription),
            Google => eps.google.as_ref().map(|_| false),
        }
        .ok_or_else(|| missing_ep(protocol, model))?;
        Ok(Self {
            protocol,
            model: model.to_owned(),
            subscription,
        })
    }

    #[must_use]
    pub const fn image_part(&self) -> &'static str {
        match self.protocol {
            Anthropic => "an image block",
            OpenAi => "an input_image part",
            Google => "an inlineData part",
        }
    }

    const fn items_key(&self) -> &'static str {
        match self.protocol {
            Anthropic => "messages",
            OpenAi => "input",
            Google => "contents",
        }
    }

    #[must_use]
    pub fn native(&self, messages: &[PiMessage]) -> Vec<Value> {
        let mut body = match self.protocol {
            Anthropic => anthropic::build_request_uncached(
                &self.model,
                "",
                messages,
                &[],
                Thinking::None,
                0,
                self.subscription,
                AnthropicRequestOptions::default(),
            ),
            OpenAi => openai::build_request_body(
                &OpenAiEndpoint {
                    subscription: self.subscription,
                    ..OpenAiEndpoint::default()
                },
                OpenAiRequestOptions {
                    model: &self.model,
                    session_id: "",
                    thinking: Thinking::None,
                    max_output_tokens: None,
                },
                "",
                messages,
                &[],
            ),
            Google => google::build_request_body(
                GoogleRequestOptions {
                    model: &self.model,
                    thinking: Thinking::None,
                    max_output_tokens: 0,
                },
                "",
                messages,
                &[],
            ),
        };
        match body.get_mut(self.items_key()).map(Value::take) {
            Some(Value::Array(items)) => items,
            _ => Vec::new(),
        }
    }

    #[must_use]
    pub fn user(&self, content: Vec<PiContent>) -> Vec<Value> {
        self.native(&[PiMessage::User { content }])
    }

    #[must_use]
    pub fn note(&self, text: &str) -> Value {
        match self.protocol {
            Anthropic => json!({ "role": "user", "content": [{ "type": "text", "text": text }] }),
            OpenAi => {
                json!({ "type": "message", "role": "developer", "content": [{ "type": "input_text", "text": text }] })
            }
            Google => json!({ "role": "user", "parts": [{ "text": text }] }),
        }
    }

    pub async fn call(
        &self,
        eps: &Endpoints,
        req: &StepRequest<'_>,
        events: &AgentEventPublisher,
    ) -> Result<PiModelResponse> {
        let max_tokens = req
            .max_output_tokens
            .unwrap_or_else(|| default_max_output_tokens(&self.model));
        let key = self.items_key();
        let miss = || missing_ep(self.protocol, &self.model);
        let http = eps.sender_for(self.protocol, &self.model)?;
        match self.protocol {
            Anthropic => {
                let ep = eps.anthropic.as_ref().ok_or_else(miss)?;
                let opts = AnthropicRequestOptions {
                    headless: req.headless,
                    cache_retention: req.cache_retention,
                };
                let mut body = anthropic::build_request_with_options(
                    &self.model,
                    req.system_prompt,
                    &[],
                    req.tools,
                    req.thinking,
                    max_tokens,
                    ep.subscription,
                    opts,
                );
                let mut msgs = joined(req.items);
                if let Some(ctrl) = anthropic::cache_control_value(req.cache_retention)
                    && let Some(c) = msgs
                        .last_mut()
                        .filter(|m| is_user(m))
                        .and_then(|m| m.get_mut("content"))
                {
                    let mut bs = blocks(c.take());
                    if let Some(obj) = bs.last_mut().and_then(Value::as_object_mut) {
                        obj.insert("cache_control".into(), ctrl);
                    }
                    *c = Value::Array(bs);
                }
                extended(&mut body, key, msgs);
                anthropic::run_stream_call(http, ep, &body, req.tools, req.model_call_index, events)
                    .await
            }
            OpenAi => {
                let ep = eps.openai.as_ref().ok_or_else(miss)?;
                let opts = OpenAiRequestOptions {
                    model: &self.model,
                    session_id: req.session_id,
                    thinking: req.thinking,
                    max_output_tokens: req.max_output_tokens,
                };
                let mut body = openai::build_request_body_with_retention(
                    ep,
                    opts,
                    req.system_prompt,
                    &[],
                    req.tools,
                    req.cache_retention,
                );
                if let Some(obj) = body.as_object_mut() {
                    obj.remove("text");
                }
                extended(&mut body, key, req.items.to_vec());
                openai::run_stream_call(
                    http,
                    ep,
                    req.session_id,
                    &body,
                    req.model_call_index,
                    events,
                )
                .await
            }
            Google => {
                let ep = eps.google.as_ref().ok_or_else(miss)?;
                let opts = GoogleRequestOptions {
                    model: &self.model,
                    thinking: req.thinking,
                    max_output_tokens: max_tokens,
                };
                let mut body = google::build_request_body(opts, req.system_prompt, &[], req.tools);
                extended(&mut body, key, req.items.to_vec());
                google::attach_session_id(&mut body, ep, req.session_id);
                google::run_stream_round_call(
                    http,
                    ep,
                    &self.model,
                    &body,
                    req.items.len() + 1,
                    req.model_call_index,
                    events,
                )
                .await
            }
        }
    }
}

fn is_user(item: &Value) -> bool {
    item.get("role").and_then(Value::as_str) == Some("user")
}

fn blocks(content: Value) -> Vec<Value> {
    match content {
        Value::Array(bs) => bs,
        Value::String(text) => vec![json!({ "type": "text", "text": text })],
        other => vec![other],
    }
}

fn joined(items: &[Value]) -> Vec<Value> {
    let mut msgs: Vec<Value> = Vec::with_capacity(items.len());
    for item in items {
        if is_user(item)
            && msgs.last().is_some_and(is_user)
            && let Some(last) = msgs.last_mut().and_then(|m| m.get_mut("content"))
        {
            let mut merged = blocks(last.take());
            merged.extend(blocks(item.get("content").cloned().unwrap_or_default()));
            let (mut results, rest): (Vec<_>, Vec<_>) = merged
                .into_iter()
                .partition(|b| b.get("type").and_then(Value::as_str) == Some("tool_result"));
            results.extend(rest);
            *last = Value::Array(results);
            continue;
        }
        msgs.push(item.clone());
    }
    msgs
}
