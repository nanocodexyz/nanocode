use std::{
    collections::{BTreeMap, HashMap, HashSet, VecDeque},
    sync::Arc,
    time::Duration,
};

#[cfg(not(target_family = "wasm"))]
use nanocode_http::{layer::retry, types::header};
use serde_json::{Map, Value, json};

use super::{
    GatewayHeader,
    endpoint::ApiFormat,
    freeform,
    host::{HostConnectRequest, HostTransport},
    http::{
        HttpMetadata, ResponsesHttpStream, SseDecoder, StreamBody, map_host_error, wrap_received,
    },
    idle::IdleTimer,
    wire::{
        CHAT_COMPACTION_PREFIX, COMPACTION_INSTRUCTIONS, agent_envelope, declared_tools,
        extract_message_text, fields, non_empty_str, parse_data_image, parse_input_history,
        reject_request, response_json, str_of, str_or, usage_json,
    },
};
#[cfg(not(target_family = "wasm"))]
use super::{RetryAfter, http::map_http_error, wire::USER_AGENT};
use crate::client::{
    Model, OpenAiAuthSnapshot, ResponsesError, pricing::UsdAmount, socket::ReceivedText,
};

pub const OPENROUTER_API_BASE_URL: &str = "https://openrouter.ai/api/v1";
pub const OPENCODE_GO_API_BASE_URL: &str = "https://opencode.ai/inference/go/openai/v1";
pub const OPENCODE_SESSION: &str = "x-opencode-session";
pub const DEFAULT_STALL_TIMEOUT: Duration = Duration::from_secs(120);

const REASONING_PREFIX: &str = "nanocode-chat-reasoning-v1:";
const MAX_SUMMARY_LENGTH: usize = 128 * 1024;
const MAX_REASONING_LENGTH: usize = 4 * 1024 * 1024;
const MAX_RETAINED_BYTES: usize = 8 * 1024 * 1024;
const MAX_TOOL_FRAGMENTS: usize = 1024;

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ChatGateway {
    provider: Provider,
    api_base_url: Arc<str>,
    stall_timeout: Duration,
    wire_model: Option<Arc<str>>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Provider {
    OpenRouter,
    WorkersAi,
    OpenCodeGo,
    Custom,
}

impl ChatGateway {
    fn new(provider: Provider, url: impl Into<Arc<str>>) -> Self {
        Self {
            provider,
            api_base_url: url.into(),
            wire_model: None,
            stall_timeout: DEFAULT_STALL_TIMEOUT,
        }
    }

    #[must_use]
    pub fn openrouter() -> Self {
        Self::new(Provider::OpenRouter, OPENROUTER_API_BASE_URL)
    }

    #[must_use]
    pub fn opencode_go() -> Self {
        Self::new(Provider::OpenCodeGo, OPENCODE_GO_API_BASE_URL)
    }

    #[must_use]
    pub fn workers_ai(account_id: impl Into<String>) -> Self {
        Self::new(
            Provider::WorkersAi,
            format!(
                "https://api.cloudflare.com/client/v4/accounts/{}/ai/v1",
                account_id.into().trim()
            ),
        )
    }

    #[must_use]
    pub fn custom(base_url: impl Into<String>) -> Self {
        Self::new(
            Provider::Custom,
            base_url.into().trim().trim_end_matches('/'),
        )
    }

    #[must_use]
    pub const fn stall_timeout(mut self, timeout: Duration) -> Self {
        self.stall_timeout = timeout;
        self
    }

    pub(crate) const fn stall_timeout_is_valid(&self) -> bool {
        !self.stall_timeout.is_zero()
    }

    #[must_use]
    pub fn wire_model(mut self, model: impl Into<String>) -> Self {
        self.wire_model = Some(Arc::from(model.into().trim()));
        self
    }

    pub(crate) fn wire_model_is_valid(&self) -> bool {
        self.wire_model
            .as_deref()
            .is_none_or(|model| match self.provider {
                Provider::OpenRouter => Self::is_valid_wire_model(model),
                Provider::OpenCodeGo => valid_slug_part(model, false) && model.len() <= 128,
                Provider::WorkersAi => model
                    .strip_prefix("@cf/")
                    .is_some_and(Self::is_valid_wire_model),
                Provider::Custom => Self::is_valid_custom_model(model),
            })
    }

    pub(crate) const fn wire_model_rule(&self) -> &'static str {
        match self.provider {
            Provider::OpenRouter => "the gateway model ID must be an OpenRouter vendor/model slug",
            Provider::WorkersAi => "the gateway model ID must be a Workers AI @cf/vendor/model ID",
            Provider::OpenCodeGo => "the gateway model ID must be an OpenCode Go model ID",
            Provider::Custom => {
                "the custom endpoint model ID must be 1 to 256 bytes without whitespace or control characters"
            }
        }
    }

    fn is_valid_custom_model(model: &str) -> bool {
        !model.is_empty()
            && model.len() <= 256
            && !model
                .chars()
                .any(|c| c.is_whitespace() || c.is_ascii_control())
    }

    pub(crate) const fn allows_keyless_auth(&self) -> bool {
        matches!(self.provider, Provider::Custom)
    }

    #[must_use]
    pub fn is_valid_wire_model(model: &str) -> bool {
        model.len() <= 128
            && model.split_once('/').is_some_and(|(vendor, name)| {
                valid_slug_part(vendor, false) && valid_slug_part(name, true)
            })
    }

    pub(crate) fn api_base_url_rule(&self, url: &str) -> &'static str {
        match (self.provider, ApiFormat::OpenAiChat.endpoint(url)) {
            (Provider::Custom, Err(error)) => error.detail(),
            _ => "the gateway endpoint is fixed; only a loopback test base URL may replace it",
        }
    }

    pub(crate) fn api_base_url_is_allowed(&self, url: &str) -> bool {
        if self.provider == Provider::Custom {
            return ApiFormat::OpenAiChat.endpoint(url).is_ok();
        }
        if url.trim_end_matches('/') == self.default_api_base_url() {
            return true;
        }
        url.parse::<nanocode_http::types::Uri>().is_ok_and(|uri| {
            matches!(uri.scheme_str(), Some("http" | "https"))
                && uri.host().is_some_and(|host| {
                    host.eq_ignore_ascii_case("localhost")
                        || host
                            .trim_start_matches('[')
                            .trim_end_matches(']')
                            .parse::<std::net::IpAddr>()
                            .is_ok_and(|ip| ip.is_loopback())
                })
        })
    }

    #[cfg(not(target_family = "wasm"))]
    pub(crate) fn http_client() -> nanocode_http::Client {
        nanocode_http::Client::builder()
            .redirect(nanocode_http::redirect::Policy::none())
            .default_headers(nanocode_http::accept_encoding(
                nanocode_http::header::HeaderMap::new(),
            ))
            .build()
            .unwrap_or_else(|_| nanocode_http::client())
    }

    #[must_use]
    pub const fn name(&self) -> &'static str {
        match self.provider {
            Provider::OpenRouter => "openrouter",
            Provider::WorkersAi => "workers-ai",
            Provider::OpenCodeGo => "opencode-go",
            Provider::Custom => "custom",
        }
    }

    #[doc(hidden)]
    #[must_use]
    pub fn default_api_base_url(&self) -> &str {
        &self.api_base_url
    }

    #[must_use]
    pub const fn serves(model: Model) -> bool {
        matches!(
            model,
            Model::Glm53
                | Model::Astra63
                | Model::Astra62
                | Model::Astra
                | Model::Kimi
                | Model::Mimo
                | Model::Custom(_)
        )
    }

    #[must_use]
    pub const fn serves_model(&self, model: Model) -> bool {
        match self.provider {
            Provider::OpenRouter => Self::serves(model),
            Provider::WorkersAi => matches!(model, Model::Glm53 | Model::Custom(_)),
            Provider::OpenCodeGo => matches!(
                model,
                Model::Glm53 | Model::Kimi | Model::Mimo | Model::Custom(_)
            ),
            Provider::Custom => true,
        }
    }

    const fn served_models(&self) -> &'static str {
        match self.provider {
            Provider::OpenRouter => {
                "this gateway serves GLM-5.3, GPT-6.3 Astra, GPT-6.2 Astra, GPT-6 Astra, Kimi K3 and MiMo only"
            }
            Provider::WorkersAi => "Workers AI serves GLM-5.3 only",
            Provider::OpenCodeGo => {
                "OpenCode Go's Chat Completions route serves GLM-5.3, Kimi K3, MiMo and the open models it lists"
            }
            Provider::Custom => "the custom endpoint needs a model ID",
        }
    }

    fn wire_model_for(&self, model: Model) -> &str {
        if let Some(m) = self.wire_model.as_deref() {
            return m;
        }
        match (self.provider, model) {
            (_, Model::Custom(m)) => m.as_str(),
            (Provider::Custom, m) => m.as_str(),
            (Provider::OpenCodeGo, Model::Kimi) => "kimi-k3",
            (Provider::OpenCodeGo, Model::Mimo) => "mimo-v2.6-pro",
            (Provider::OpenCodeGo, _) => "glm-5.3",
            (Provider::OpenRouter, Model::Kimi) => "moonshotai/kimi-k3",
            (Provider::OpenRouter, Model::Mimo) => "xiaomi/mimo-v2.6-pro",
            (Provider::OpenRouter, Model::Astra63) => "openai/gpt-6.3-astra",
            (Provider::OpenRouter, Model::Astra62) => "openai/gpt-6.2-astra",
            (Provider::OpenRouter, Model::Astra) => "openai/gpt-6-astra",
            (Provider::OpenRouter, _) => "z-ai/glm-5.3",
            (Provider::WorkersAi, _) => "@cf/zai-org/glm-5.3",
        }
    }

    fn endpoint(&self, api_base_url: &str) -> Result<String, ResponsesError> {
        match self.provider {
            Provider::Custom => ApiFormat::OpenAiChat
                .endpoint(api_base_url)
                .map_err(|e| reject_request("invalid_endpoint", e.detail())),
            _ => Ok(format!(
                "{}/chat/completions",
                api_base_url.trim_end_matches('/')
            )),
        }
    }

    fn prepare(
        &self,
        request: &str,
    ) -> Result<(String, ChatStream, bool, Option<GatewayHeader>), ResponsesError> {
        let body: Value = serde_json::from_str(request).map_err(ResponsesError::EncodeRequest)?;
        let affinity_name = match self.provider {
            Provider::WorkersAi => Some("x-session-affinity"),
            Provider::OpenCodeGo => Some(OPENCODE_SESSION),
            Provider::OpenRouter | Provider::Custom => None,
        };
        let affinity = affinity_name.and_then(|name| {
            let key = non_empty_str(&body, "prompt_cache_key")?;
            nanocode_http::types::HeaderValue::from_str(key)
                .ok()
                .map(|_| GatewayHeader::plain(name, key))
        });
        let model = str_of(&body, "model")
            .and_then(|m| m.parse::<Model>().ok())
            .filter(|m| self.serves_model(*m))
            .ok_or_else(|| reject_request("unsupported_model", self.served_models()))?;
        let wire_model = self.wire_model_for(model);
        if self.provider == Provider::Custom && !Self::is_valid_custom_model(wire_model) {
            return Err(reject_request("invalid_model", self.wire_model_rule()));
        }
        let (mut chat, registry, tool_choice, compact) = translate(&body, model)?;
        chat.insert("model".to_owned(), Value::String(wire_model.to_owned()));
        self.apply_provider_fields(&mut chat, model);
        if compact {
            prepare_compaction(&mut chat);
        } else {
            chat.insert("stream".to_owned(), Value::Bool(true));
        }
        let mut stream = ChatStream::new(model, registry, tool_choice);
        stream.stall_timeout = self.stall_timeout;
        Ok((Value::Object(chat).to_string(), stream, compact, affinity))
    }

    #[cfg(not(target_family = "wasm"))]
    pub(crate) async fn send(
        &self,
        client: &nanocode_http::Client,
        api_base_url: &str,
        auth: &OpenAiAuthSnapshot,
        request: &str,
    ) -> Result<(ResponsesHttpStream, HttpMetadata), ResponsesError> {
        let (body, mut stream, compact, affinity) = self.prepare(request)?;
        let mut pending = client
            .post(self.endpoint(api_base_url)?)
            .header(header::CONTENT_TYPE, "application/json")
            .header(header::USER_AGENT, USER_AGENT);
        if let Some(a) = &affinity {
            pending = pending.header(a.name(), a.value());
        }
        if auth.sends_bearer() {
            pending = pending.bearer_auth(auth.bearer());
        }
        if self.provider != Provider::Custom {
            pending = pending.header("X-Title", "Nanocode");
        }
        let response = stall(self.stall_timeout, pending.body(body).send())
            .await?
            .map(nanocode_http::decode_flate_response)
            .map_err(map_http_error)?;
        let status = response.status();
        if !status.is_success() {
            let headers = response.headers().clone();
            let said = if status.is_client_error() {
                stall(self.stall_timeout, response.json::<Value>())
                    .await
                    .ok()
                    .and_then(Result::ok)
                    .and_then(|b| b["error"]["message"].as_str().map(str::to_owned))
            } else {
                None
            };
            let code_u16 = status.as_u16();
            let (code, message) = if (300..400).contains(&code_u16) {
                (
                    "provider_redirect",
                    "the gateway answered with a redirect, which is refused",
                )
            } else {
                (
                    "provider_rejected",
                    said.as_deref()
                        .unwrap_or("the gateway rejected the request"),
                )
            };
            return Err(ResponsesError::HttpRejected {
                status: code_u16,
                body: json!({ "error": { "type": "provider_error", "code": code, "message": message } }).to_string(),
                retry_after: RetryAfter::from_headers(&headers),
                should_retry: retry::should_retry(&headers),
            });
        }
        if compact {
            let completion: Value = stall(self.stall_timeout, response.json())
                .await?
                .map_err(map_http_error)?;
            stream.compaction(&completion)?;
            return Ok((ResponsesHttpStream::chat(stream), HttpMetadata::EMPTY));
        }
        stream.phase = ChatPhase::Reading(StreamBody::Reqwest(response));
        stream.created();
        Ok((ResponsesHttpStream::chat(stream), HttpMetadata::EMPTY))
    }

    pub(crate) async fn send_host(
        &self,
        host: &dyn HostTransport,
        api_base_url: &str,
        auth: &OpenAiAuthSnapshot,
        session_id: &str,
        thread_id: &str,
        request: &str,
    ) -> Result<(ResponsesHttpStream, HttpMetadata), ResponsesError> {
        let (body, mut stream, compact, affinity) = self.prepare(request)?;
        let endpoint = self.endpoint(api_base_url)?;
        let headers = if self.provider == Provider::Custom {
            auth.sends_bearer().then(|| {
                GatewayHeader::secret("authorization", &format!("Bearer {}", auth.bearer()))
            })
        } else {
            affinity
        };
        let mut connect = HostConnectRequest::new_with_thread_id(
            &endpoint,
            auth.bearer(),
            auth.account_id(),
            auth.is_fedramp(),
            session_id,
            thread_id,
            None,
        );
        if self.provider == Provider::Custom {
            connect = connect.with_plain_headers();
        }
        let mut resp_body = stall(
            self.stall_timeout,
            host.http(connect.with_headers(headers.as_slice()), &body),
        )
        .await?
        .map_err(map_host_error)?
        .body;
        if compact {
            let mut bytes = Vec::new();
            while let Some(chunk) = stall(self.stall_timeout, resp_body.next())
                .await?
                .map_err(map_host_error)?
            {
                bytes.extend(chunk);
            }
            let completion: Value =
                serde_json::from_slice(&bytes).map_err(|_| invalid("completion_json"))?;
            stream.compaction(&completion)?;
            return Ok((ResponsesHttpStream::chat(stream), HttpMetadata::EMPTY));
        }
        stream.phase = ChatPhase::Reading(StreamBody::Host(resp_body));
        stream.created();
        Ok((ResponsesHttpStream::chat(stream), HttpMetadata::EMPTY))
    }

    pub(crate) const fn supports_prompt_cache_retention(&self) -> bool {
        matches!(self.provider, Provider::OpenRouter)
    }

    fn apply_provider_fields(&self, chat: &mut Map<String, Value>, model: Model) {
        if self.provider != Provider::OpenRouter {
            chat.remove("prompt_cache_key");
            chat.remove("prompt_cache_retention");
            return;
        }
        if matches!(model, Model::Kimi | Model::Mimo)
            && let Some(tokens) = chat.remove("max_completion_tokens")
        {
            chat.insert("max_tokens".to_owned(), tokens);
        }
        if model == Model::Mimo {
            match chat.get("tool_choice").cloned() {
                Some(Value::String(c)) if c == "none" => {
                    chat.remove("tools");
                    chat.remove("tool_choice");
                }
                Some(choice) if choice == "required" || choice.is_object() => {
                    if let Some(name) = choice.pointer("/function/name").and_then(Value::as_str)
                        && let Some(Value::Array(tools)) = chat.get_mut("tools")
                    {
                        tools.retain(|tool| tool["function"]["name"] == name);
                    }
                    chat.insert("tool_choice".to_owned(), json!("auto"));
                }
                _ => {}
            }
        }
        if let Some(effort) = chat.remove("reasoning_effort") {
            chat.insert("reasoning".to_owned(), json!({ "effort": effort }));
        }
        chat.insert("provider".to_owned(), json!({ "require_parameters": true }));
        if !(chat.get("parallel_tool_calls") == Some(&Value::Bool(false))
            && chat.contains_key("tools"))
        {
            chat.remove("parallel_tool_calls");
        }
    }
}

fn valid_slug_part(part: &str, colon: bool) -> bool {
    !part.is_empty()
        && !part.starts_with(['.', ':', '-'])
        && part.bytes().all(|b| {
            b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.') || (colon && b == b':')
        })
}

fn prepare_compaction(chat: &mut Map<String, Value>) {
    let rewrites_system = crate::sim::mutated(crate::sim::Mutation::ChatCompactionRewritesSystem);
    if let Some(Value::Array(messages)) = chat.get_mut("messages") {
        if rewrites_system {
            messages.insert(
                0,
                json!({ "role": "system", "content": COMPACTION_INSTRUCTIONS }),
            );
            messages.push(
                json!({ "role": "user", "content": "Produce the continuation summary now." }),
            );
        } else {
            messages.push(json!({
                "role": "user",
                "content": format!("{COMPACTION_INSTRUCTIONS}\n\nProduce the continuation summary now."),
            }));
        }
    }
    chat.insert("stream".to_owned(), Value::Bool(false));
    chat.insert("max_completion_tokens".to_owned(), json!(16_384));
    if rewrites_system {
        for field in ["tools", "tool_choice", "parallel_tool_calls"] {
            chat.remove(field);
        }
        return;
    }
    chat.remove("response_format");
    if chat
        .get("tools")
        .and_then(Value::as_array)
        .is_some_and(|t| !t.is_empty())
    {
        chat.insert("tool_choice".to_owned(), json!("none"));
    }
}

async fn stall<T>(
    timeout: Duration,
    read: impl std::future::Future<Output = T>,
) -> Result<T, ResponsesError> {
    nanocode_platform::timeout(timeout, read)
        .await
        .map_err(|_| stalled(timeout))
}

fn stalled(timeout: Duration) -> ResponsesError {
    ResponsesError::HttpRequest {
        detail: format!(
            "the Chat Completions gateway sent no data for {} s; {}",
            timeout.as_secs_f64(),
            super::idle::STALLED
        ),
        retryable: true,
        timeout: true,
    }
}

fn invalid(code: &'static str) -> ResponsesError {
    ResponsesError::HttpRequest {
        detail: format!("invalid Chat Completions stream: {code}"),
        retryable: true,
        timeout: false,
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum ToolKind {
    Function,
    Custom,
    ToolSearch,
}

#[derive(Debug)]
struct ToolEntry {
    alias: String,
    name: String,
    namespace: Option<String>,
    kind: ToolKind,
    declared: bool,
}

#[derive(Debug, Default)]
struct Registry {
    entries: Vec<ToolEntry>,
    by_identity: HashMap<(Option<String>, String), usize>,
    definitions: Vec<Value>,
}

impl Registry {
    fn register(
        &mut self,
        tool: &Value,
        namespace: Option<&str>,
        description: &str,
    ) -> Result<(), ResponsesError> {
        let raw_kind = str_or(tool, "type");
        if raw_kind == "namespace" {
            if namespace.is_some() {
                return Err(reject_request(
                    "unsupported_tool",
                    "nested tool namespaces are unsupported",
                ));
            }
            let name = str_of(tool, "name")
                .filter(|n| *n != crate::client::responses::DEFAULT_FUNCTION_NAMESPACE);
            let desc = str_or(tool, "description");
            for child in tool
                .get("tools")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
            {
                self.register(child, name, desc)?;
            }
            return Ok(());
        }
        let kind = match raw_kind {
            "function" => ToolKind::Function,
            "custom" => ToolKind::Custom,
            "tool_search" => ToolKind::ToolSearch,
            other => {
                return Err(reject_request(
                    "unsupported_tool",
                    format!("unsupported tool type {other}"),
                ));
            }
        };
        if kind == ToolKind::ToolSearch && str_of(tool, "execution") != Some("client") {
            return Err(reject_request(
                "unsupported_tool",
                "tool search must use client execution",
            ));
        }
        let name = if kind == ToolKind::ToolSearch {
            "tool_search"
        } else {
            str_of(tool, "name").ok_or_else(|| {
                reject_request("unsupported_tool", "tool definitions require a name")
            })?
        };
        let identity = (namespace.map(str::to_owned), name.to_owned());
        let index = *self.by_identity.entry(identity).or_insert_with(|| {
            let idx = self.entries.len();
            self.entries.push(ToolEntry {
                alias: format!("tool_{idx}"),
                name: name.to_owned(),
                namespace: namespace.map(str::to_owned),
                kind,
                declared: false,
            });
            idx
        });
        let mut lines =
            vec![namespace.map_or_else(|| name.to_owned(), |ns| format!("{ns}.{name}"))];
        for text in [description, str_or(tool, "description")] {
            if !text.is_empty() {
                lines.push(text.to_owned());
            }
        }
        if kind == ToolKind::Custom {
            lines.push(freeform::CUSTOM_TOOL_HINT.to_owned());
        }
        if let Some(format) = tool.get("format")
            && let Some(def) = str_of(format, "definition")
        {
            lines.push(freeform::grammar_hint(
                str_of(format, "syntax").unwrap_or("grammar"),
                def,
            ));
        }
        let parameters = if kind == ToolKind::Custom {
            freeform::input_parameters()
        } else {
            tool.get("parameters")
                .cloned()
                .unwrap_or_else(|| json!({ "type": "object", "properties": {} }))
        };
        let mut function = fields([
            ("name", Value::String(self.entries[index].alias.clone())),
            ("description", Value::String(lines.join("\n"))),
            (
                "parameters",
                crate::client::responses::canonicalize_json_value(parameters),
            ),
        ]);
        if kind == ToolKind::Function && tool.get("strict") == Some(&Value::Bool(true)) {
            function.insert("strict".to_owned(), Value::Bool(true));
        }
        let definition = json!({ "type": "function", "function": function });
        let entry = &mut self.entries[index];
        if entry.declared {
            if let Some(slot) = self
                .definitions
                .iter_mut()
                .find(|v| v["function"]["name"] == entry.alias.as_str())
            {
                *slot = definition;
            }
        } else {
            entry.declared = true;
            self.definitions.push(definition);
        }
        Ok(())
    }

    fn history_alias(&mut self, namespace: Option<&str>, name: &str) -> String {
        let identity = (namespace.map(str::to_owned), name.to_owned());
        if let Some(&index) = self.by_identity.get(&identity) {
            return self.entries[index].alias.clone();
        }
        let index = self.entries.len();
        let alias = format!("history_{index}");
        self.entries.push(ToolEntry {
            alias: alias.clone(),
            name: name.to_owned(),
            namespace: namespace.map(str::to_owned),
            kind: ToolKind::Function,
            declared: false,
        });
        self.by_identity.insert(identity, index);
        alias
    }

    fn resolve(&self, returned: &str) -> Option<&ToolEntry> {
        if let Some(entry) = self
            .entries
            .iter()
            .find(|e| e.declared && e.alias == returned)
        {
            return Some(entry);
        }
        let mut matches = self.entries.iter().filter(|e| {
            e.declared
                && (returned == e.name
                    || e.namespace
                        .as_deref()
                        .is_some_and(|ns| returned == format!("{ns}.{}", e.name)))
        });
        let first = matches.next()?;
        matches.next().is_none().then_some(first)
    }

    fn repair(&self, returned: &str) -> Option<&ToolEntry> {
        let name = repair_name(returned);
        if let Some(entry) = self.resolve(name) {
            return Some(entry);
        }
        let unique = |pred: &dyn Fn(&str) -> bool| {
            let mut found = self.entries.iter().filter(|e| {
                if !e.declared {
                    return false;
                }
                let mut spellings = vec![e.alias.clone(), e.name.clone()];
                if let Some(ns) = &e.namespace {
                    spellings.extend([
                        format!("{ns}.{}", e.name),
                        format!("{ns}.{}", e.alias),
                        format!("{ns}_{}", e.name),
                        format!("{ns}__{}", e.name),
                    ]);
                }
                spellings.iter().any(|s| pred(s))
            });
            let first = found.next()?;
            found.next().is_none().then_some(first)
        };
        unique(&|s| name.eq_ignore_ascii_case(s)).or_else(|| {
            unique(&|s| {
                !s.is_empty()
                    && name.len() > s.len()
                    && name.len().is_multiple_of(s.len())
                    && name.eq_ignore_ascii_case(&s.repeat(name.len() / s.len()))
            })
        })
    }

    fn parameters(&self, alias: &str) -> Option<&Value> {
        self.definitions
            .iter()
            .find(|d| d["function"]["name"] == alias)
            .map(|d| &d["function"]["parameters"])
    }

    fn by_identity(&self, namespace: Option<&str>, name: &str) -> Option<&ToolEntry> {
        self.by_identity
            .get(&(namespace.map(str::to_owned), name.to_owned()))
            .map(|&i| &self.entries[i])
            .filter(|e| e.declared)
    }
}

const fn vision(model: Model) -> bool {
    !matches!(model, Model::Glm53)
}

fn effort(model: Model, value: Option<&Value>) -> Result<Option<String>, ResponsesError> {
    let Some(value) = value else {
        return Ok(None);
    };
    let s = value.as_str().ok_or_else(|| {
        reject_request("unsupported_reasoning", "reasoning effort must be a string")
    })?;
    let ok = match model {
        Model::Kimi => matches!(s, "low" | "high"),
        Model::Custom(_) => matches!(s, "none" | "low" | "medium" | "high"),
        _ => matches!(s, "low" | "medium" | "high"),
    };
    if !ok {
        return Err(reject_request(
            "unsupported_reasoning",
            "unsupported reasoning effort for the selected model",
        ));
    }
    Ok(Some(s.to_owned()))
}

#[doc(hidden)]
pub fn translate_for_sim(body: &Value, model: Model) -> Result<Value, ResponsesError> {
    translate(body, model).map(|(chat, _, _, _)| Value::Object(chat))
}

fn translate(
    root: &Value,
    model: Model,
) -> Result<(Map<String, Value>, Registry, Option<Value>, bool), ResponsesError> {
    let body = root
        .as_object()
        .ok_or_else(|| reject_request("invalid_request", "expected a Responses request object"))?;
    if body
        .get("previous_response_id")
        .is_some_and(|v| !v.is_null())
    {
        return Err(reject_request(
            "unsupported_continuation",
            "previous_response_id is unsupported; send the complete Responses history",
        ));
    }
    if body
        .get("context_management")
        .and_then(Value::as_array)
        .is_some_and(|v| !v.is_empty())
    {
        return Err(reject_request(
            "unsupported_compaction",
            "provider compaction is unsupported; supply portable text history",
        ));
    }
    let (history, compact) = parse_input_history(body, "expected complete Responses history")?;
    let mut registry = Registry::default();
    for tool in declared_tools(body, &history) {
        registry.register(tool, None, "")?;
    }
    let mut messages: Vec<Value> = Vec::new();
    if let Some(instructions) = non_empty_str(root, "instructions") {
        messages.push(json!({ "role": "system", "content": instructions }));
    }
    let supports_vision = vision(model);
    let mut pending_images: Vec<Value> = Vec::new();
    let (mut pending, mut seen_call_ids, mut answered) = (
        HashSet::<String>::new(),
        HashSet::<String>::new(),
        HashSet::<String>::new(),
    );
    let mut reasoning_effort = effort(model, root.pointer("/reasoning/effort"))?;

    for item in &history {
        let kind = str_of(item, "type").unwrap_or("message");
        match kind {
            "additional_tools" => {}
            "configuration_update" => {
                if let Some(v) = effort(model, item.pointer("/reasoning/effort"))? {
                    reasoning_effort = Some(v);
                }
            }
            "message" => {
                if !pending.is_empty() {
                    return Err(reject_request(
                        "invalid_history",
                        "tool calls require their outputs before the next message",
                    ));
                }
                let role = str_or(item, "role");
                if !matches!(role, "user" | "assistant" | "system" | "developer") {
                    return Err(reject_request(
                        "invalid_history",
                        format!("unsupported message role {role}"),
                    ));
                }
                let raw = item.get("content").unwrap_or(&Value::Null);
                let content = if supports_vision && role == "user" {
                    vision_content(raw, false, model)?
                } else {
                    Value::String(text_content(raw, false, model)?)
                };
                if role == "assistant"
                    && let Some(prev) = messages.last_mut().filter(|p| {
                        p["role"] == "assistant"
                            && p["content"].is_null()
                            && p.get("tool_calls").is_none()
                    })
                {
                    prev["content"] = content;
                } else {
                    let wire_role = if role == "developer" { "system" } else { role };
                    messages.push(json!({ "role": wire_role, "content": content }));
                }
            }
            "agent_message" => {
                if !pending.is_empty() {
                    return Err(reject_request(
                        "invalid_history",
                        "tool calls require their outputs before an agent message",
                    ));
                }
                let msg = text_content(item.get("content").unwrap_or(&Value::Null), false, model)?;
                messages.push(json!({ "role": "user", "content": agent_envelope(item, msg) }));
            }
            "reasoning" => {
                let text = ["summary", "content"]
                    .into_iter()
                    .filter_map(|f| item.get(f).and_then(Value::as_array))
                    .flatten()
                    .map(|p| str_or(p, "text"))
                    .collect::<Vec<_>>()
                    .join("\n");
                let details = decode_reasoning(item.get("encrypted_content"), model)?;
                if !text.is_empty() || details.is_some() {
                    merge_reasoning_message(&mut messages, text, details);
                }
            }
            "function_call" | "custom_tool_call" | "tool_search_call" => {
                if non_empty_str(item, "encrypted_function_args").is_some() {
                    return Err(reject_request(
                        "invalid_history",
                        "encrypted function arguments cannot be replayed",
                    ));
                }
                let name = if kind == "tool_search_call" {
                    "tool_search"
                } else {
                    str_or(item, "name")
                };
                let alias = registry.history_alias(str_of(item, "namespace"), name);
                let call_id = non_empty_str(item, "call_id")
                    .filter(|id| !seen_call_ids.contains(*id))
                    .ok_or_else(|| {
                        reject_request("invalid_history", "missing or duplicate tool call ID")
                    })?
                    .to_owned();
                if !pending.is_empty() && messages.last().is_none_or(|p| p["role"] != "assistant") {
                    return Err(reject_request(
                        "invalid_history",
                        "tool calls require all outputs before another tool call",
                    ));
                }
                seen_call_ids.insert(call_id.clone());
                pending.insert(call_id.clone());
                let arguments = if kind == "custom_tool_call" {
                    json!({ "input": str_or(item, "input") }).to_string()
                } else {
                    replayable(json_text(item.get("arguments").unwrap_or(&Value::Null)))
                };
                let call = json!({
                    "id": call_id,
                    "type": "function",
                    "function": { "name": alias, "arguments": arguments },
                });
                match messages.last_mut() {
                    Some(prev) if prev["role"] == "assistant" => {
                        match prev.get_mut("tool_calls").and_then(Value::as_array_mut) {
                            Some(calls) => calls.push(call),
                            None => prev["tool_calls"] = json!([call]),
                        }
                    }
                    _ => messages.push(
                        json!({ "role": "assistant", "content": null, "tool_calls": [call] }),
                    ),
                }
            }
            "function_call_output" | "custom_tool_call_output" | "tool_search_output" => {
                let call_id = str_or(item, "call_id");
                let output = item.get("output").unwrap_or(&Value::Null);
                if !pending.remove(call_id) {
                    let earlier = answered
                        .contains(call_id)
                        .then(|| {
                            messages
                                .iter_mut()
                                .rev()
                                .find(|m| m["role"] == "tool" && m["tool_call_id"] == call_id)
                        })
                        .flatten()
                        .ok_or_else(|| {
                            reject_request(
                                "invalid_history",
                                "tool output has no matching call in full history",
                            )
                        })?;
                    let more = text_content(output, true, model)?;
                    earlier["content"] = Value::String(match earlier["content"].as_str() {
                        Some(t) if !t.is_empty() => format!("{t}\n{more}"),
                        _ => more,
                    });
                    continue;
                }
                answered.insert(call_id.to_owned());
                if kind == "tool_search_output" {
                    let content = json!({ "tools": item.get("tools") }).to_string();
                    messages.push(
                        json!({ "role": "tool", "tool_call_id": call_id, "content": content }),
                    );
                } else if supports_vision && output.is_array() {
                    let parts = vision_content(output, true, model)?;
                    let slice = parts.as_array().map_or(&[][..], Vec::as_slice);
                    let text = slice
                        .iter()
                        .filter(|p| p["type"] == "text")
                        .filter_map(|p| p["text"].as_str())
                        .collect::<Vec<_>>()
                        .join("\n");
                    messages
                        .push(json!({ "role": "tool", "tool_call_id": call_id, "content": text }));
                    let images: Vec<Value> = slice
                        .iter()
                        .filter(|p| p["type"] == "image_url")
                        .cloned()
                        .collect();
                    if !images.is_empty() {
                        let mut content = vec![json!({
                            "type": "text",
                            "text": format!("Image observations returned by tool call {call_id}:"),
                        })];
                        content.extend(images);
                        pending_images.push(json!({ "role": "user", "content": content }));
                    }
                } else {
                    let content = text_content(output, true, model)?;
                    messages.push(
                        json!({ "role": "tool", "tool_call_id": call_id, "content": content }),
                    );
                }
                if pending.is_empty() {
                    messages.append(&mut pending_images);
                }
            }
            "compaction" => {
                if !pending.is_empty() {
                    return Err(reject_request(
                        "invalid_history",
                        "tool calls require their outputs before a compaction summary",
                    ));
                }
                let summary = decode_summary(item.get("encrypted_content"))?;
                messages.push(json!({
                    "role": "assistant",
                    "content": format!("Summary of the earlier conversation:\n{summary}"),
                }));
            }
            "compaction_summary" | "context_compaction" | "compaction_trigger" => {
                return Err(reject_request(
                    "unsupported_compaction",
                    "provider compaction is unsupported; restore portable text history",
                ));
            }
            other => {
                return Err(reject_request(
                    "invalid_history",
                    format!("unsupported history item {other}"),
                ));
            }
        }
    }
    if !pending.is_empty() {
        return Err(reject_request(
            "invalid_history",
            "full history contains tool calls without outputs",
        ));
    }

    let mut chat = Map::new();
    chat.insert("messages".to_owned(), Value::Array(messages));
    if !registry.definitions.is_empty() {
        chat.insert(
            "tools".to_owned(),
            Value::Array(registry.definitions.clone()),
        );
    }
    for field in ["temperature", "top_p", "parallel_tool_calls"] {
        if let Some(v) = body.get(field).filter(|v| !v.is_null()) {
            chat.insert(field.to_owned(), v.clone());
        }
    }
    if let Some(v) = body.get("max_output_tokens").filter(|v| !v.is_null()) {
        chat.insert("max_completion_tokens".to_owned(), v.clone());
    }
    if let Some(e) = reasoning_effort {
        chat.insert("reasoning_effort".to_owned(), Value::String(e));
    }
    if !crate::sim::mutated(crate::sim::Mutation::ChatDropsPromptCacheKey) {
        for field in ["prompt_cache_key", "prompt_cache_retention"] {
            if let Some(v) = non_empty_str(root, field) {
                chat.insert(field.to_owned(), Value::String(v.to_owned()));
            }
        }
    }
    if let Some(format) = root.pointer("/text/format").filter(|v| !v.is_null()) {
        match str_of(format, "type") {
            Some("text") => {}
            Some("json_schema") => {
                let mut schema = format.as_object().cloned().unwrap_or_default();
                schema.remove("type");
                if let Some(inner) = schema.get_mut("schema") {
                    *inner = crate::client::responses::canonicalize_json_value(inner.take());
                }
                chat.insert(
                    "response_format".to_owned(),
                    json!({ "type": "json_schema", "json_schema": schema }),
                );
            }
            _ => {
                return Err(reject_request(
                    "unsupported_format",
                    "structured output formats other than json_schema are unsupported",
                ));
            }
        }
    }
    let tool_choice = body.get("tool_choice").filter(|v| !v.is_null()).cloned();
    if let Some(choice) = &tool_choice {
        let wire = match choice {
            Value::String(c) if matches!(c.as_str(), "auto" | "none" | "required") => {
                Value::String(c.clone())
            }
            Value::Object(c) => {
                let name = c.get("name").and_then(Value::as_str).or_else(|| {
                    (c.get("type").and_then(Value::as_str) == Some("tool_search"))
                        .then_some("tool_search")
                });
                let entry = name
                    .and_then(|n| {
                        registry.by_identity(c.get("namespace").and_then(Value::as_str), n)
                    })
                    .ok_or_else(|| {
                        reject_request(
                            "unsupported_tool_choice",
                            "tool_choice refers to an unavailable tool",
                        )
                    })?;
                json!({ "type": "function", "function": { "name": entry.alias } })
            }
            _ => {
                return Err(reject_request(
                    "unsupported_tool_choice",
                    "unsupported tool_choice",
                ));
            }
        };
        chat.insert("tool_choice".to_owned(), wire);
    }
    Ok((chat, registry, tool_choice, compact))
}

fn merge_reasoning_message(messages: &mut Vec<Value>, text: String, details: Option<Value>) {
    if let Some(prev) = messages.last_mut().filter(|p| {
        p["role"] == "assistant" && p["content"].is_null() && p.get("tool_calls").is_none()
    }) && let Some(prev) = prev.as_object_mut()
    {
        if !text.is_empty() {
            match prev.get_mut("reasoning_content") {
                Some(Value::String(existing)) => {
                    existing.push('\n');
                    existing.push_str(&text);
                }
                _ => {
                    prev.insert("reasoning_content".to_owned(), Value::String(text));
                }
            }
        }
        if let Some(next_details) = details {
            match (prev.get_mut("reasoning_details"), next_details) {
                (Some(Value::Array(existing)), Value::Array(mut next)) => {
                    existing.append(&mut next)
                }
                (_, next_details) => {
                    prev.insert("reasoning_details".to_owned(), next_details);
                }
            }
        }
        return;
    }
    let mut msg = fields([("role", json!("assistant")), ("content", Value::Null)]);
    if !text.is_empty() {
        msg.insert("reasoning_content".to_owned(), Value::String(text));
    }
    if let Some(details) = details {
        msg.insert("reasoning_details".to_owned(), details);
    }
    messages.push(Value::Object(msg));
}

fn replayable(arguments: String) -> String {
    if serde_json::from_str::<Value>(&arguments).is_ok_and(|v| v.is_object()) {
        return arguments;
    }
    match repair_arguments(&arguments).map(repair_decoded) {
        Some(obj @ Value::Object(_)) => obj.to_string(),
        _ => json!({ "unparsed_arguments": arguments }).to_string(),
    }
}

fn custom_input(text: &str) -> String {
    let trimmed = text.trim_start();
    if trimmed.is_empty() || !trimmed.starts_with(['{', '[', '"']) {
        return text.to_owned();
    }
    match repair_arguments(text) {
        Some(Value::String(input)) => input,
        Some(Value::Object(map)) => match map.get("input") {
            Some(Value::String(input)) => input.clone(),
            _ if map.len() == 1 => match map.values().next() {
                Some(Value::String(input)) => input.clone(),
                _ => text.to_owned(),
            },
            _ => text.to_owned(),
        },
        _ => text.to_owned(),
    }
}

fn json_text(value: &Value) -> String {
    match value {
        Value::String(text) => text.clone(),
        other => other.to_string(),
    }
}

fn omitted_tool_content(kind: &str, part: &Value, model: Model, supports_vision: bool) -> String {
    let name = model.as_str();
    match kind {
        "input_image" if !supports_vision => format!(
            "[Image omitted: {name} cannot view images. The image remains in the session.              For visual inspection, delegate to an available vision-capable subagent and ask it to return text.              Do not infer image contents or repeat the same screenshot call to view it.]"
        ),
        "input_image" if part.get("file_id").is_some() && part.get("image_url").is_none() => {
            format!(
                "[Image omitted: {name} chat transport does not support image file references.]"
            )
        }
        "input_image" => {
            format!(
                "[Image omitted: {name} chat transport does not support this image format or URL.]"
            )
        }
        "encrypted_content" => {
            format!("[Encrypted content omitted: {name} does not support encrypted tool output.]")
        }
        "input_audio" => format!("[Audio omitted: {name} does not support audio tool output.]"),
        "input_file" => format!("[File omitted: {name} does not support file input.]"),
        _ => {
            format!("[Unsupported content omitted: {name} does not support {kind:?} tool output.]")
        }
    }
}

fn normalize_image_url(url: &str) -> Option<String> {
    if url
        .get(..8)
        .is_some_and(|p| p.eq_ignore_ascii_case("https://"))
    {
        return Some(url.to_owned());
    }
    let (mime, data) = parse_data_image(url)?;
    Some(format!("data:{mime};base64,{data}"))
}

fn text_content(
    content: &Value,
    tool_output: bool,
    model: Model,
) -> Result<String, ResponsesError> {
    match content {
        Value::String(text) => Ok(text.clone()),
        Value::Array(parts) => {
            let mut texts = Vec::with_capacity(parts.len());
            for part in parts {
                let kind = str_or(part, "type");
                match (kind, str_of(part, "text")) {
                    ("input_text" | "output_text" | "text", Some(text)) => {
                        texts.push(text.to_owned())
                    }
                    _ if tool_output || kind == "input_file" => {
                        texts.push(omitted_tool_content(kind, part, model, false));
                    }
                    _ => return Err(unsupported_content(model)),
                }
            }
            Ok(texts.join("\n"))
        }
        _ => Err(unsupported_content(model)),
    }
}

fn unsupported_content(model: Model) -> ResponsesError {
    reject_request(
        "unsupported_content",
        if !vision(model) {
            format!(
                "{} accepts text only. Use a vision-capable model for image input, or have a vision-capable subagent return text.",
                model.as_str()
            )
        } else {
            "This message requires text content; the supplied content type is unsupported."
                .to_owned()
        },
    )
}

fn vision_content(
    content: &Value,
    tool_output: bool,
    model: Model,
) -> Result<Value, ResponsesError> {
    let parts = match content {
        Value::String(_) => return Ok(content.clone()),
        Value::Array(parts) => parts,
        _ => {
            return Err(reject_request(
                "unsupported_content",
                "expected text or image content",
            ));
        }
    };
    let mut out = Vec::with_capacity(parts.len());
    for part in parts {
        let kind = str_or(part, "type");
        if matches!(kind, "input_text" | "output_text" | "text")
            && let Some(text) = str_of(part, "text")
        {
            out.push(json!({ "type": "text", "text": text }));
            continue;
        }
        let detail = str_of(part, "detail");
        let valid_detail = detail.is_none_or(|d| matches!(d, "auto" | "low" | "high" | "original"));
        let normalized = (kind == "input_image" && valid_detail)
            .then(|| normalize_image_url(str_or(part, "image_url")))
            .flatten();
        let Some(url) = normalized else {
            if tool_output || kind == "input_file" {
                out.push(json!({ "type": "text", "text": omitted_tool_content(kind, part, model, true) }));
                continue;
            }
            return Err(reject_request(
                "unsupported_content",
                "unsupported image content",
            ));
        };
        let mut image = json!({ "url": url });
        if let Some(d) = detail {
            image["detail"] = json!(if d == "original" { "high" } else { d });
        }
        out.push(json!({ "type": "image_url", "image_url": image }));
    }
    Ok(Value::Array(out))
}

fn decode_reasoning(value: Option<&Value>, model: Model) -> Result<Option<Value>, ResponsesError> {
    let Some(encoded) = value
        .and_then(Value::as_str)
        .and_then(|v| v.strip_prefix(REASONING_PREFIX))
    else {
        return Ok(None);
    };
    let refused = || reject_request("invalid_history", "invalid reasoning replay");
    if encoded.len() > MAX_REASONING_LENGTH {
        return Err(refused());
    }
    let parsed: Value = serde_json::from_str(encoded).map_err(|_| refused())?;
    let details = parsed.get("details").and_then(Value::as_array);
    if str_of(&parsed, "model") != Some(model.as_str())
        || details.is_none_or(|d| d.iter().any(|x| !x.is_object()))
    {
        return Err(refused());
    }
    Ok(parsed.get("details").cloned())
}

fn decode_summary(value: Option<&Value>) -> Result<String, ResponsesError> {
    let encoded = value
        .and_then(Value::as_str)
        .and_then(|v| v.strip_prefix(CHAT_COMPACTION_PREFIX))
        .ok_or_else(|| {
            reject_request(
                "unsupported_compaction",
                "compaction is unsupported; restore portable text history before using this gateway",
            )
        })?;
    let bad = || reject_request("invalid_history", "invalid compaction summary");
    if encoded.len() > MAX_SUMMARY_LENGTH * 6 + 64 {
        return Err(bad());
    }
    let decoded: Value = serde_json::from_str(encoded).map_err(|_| bad())?;
    match str_of(&decoded, "summary") {
        Some(s) if !s.trim().is_empty() && s.len() <= MAX_SUMMARY_LENGTH => Ok(s.to_owned()),
        _ => Err(bad()),
    }
}

fn reasoning_text(message: &Value) -> Result<String, ResponsesError> {
    if let Some(text) = message
        .get("reasoning_content")
        .filter(|v| !v.is_null())
        .or_else(|| message.get("reasoning").filter(|v| !v.is_null()))
    {
        let text = text.as_str().ok_or_else(|| invalid("reasoning_text"))?;
        if !text.is_empty() {
            return Ok(text.to_owned());
        }
    }
    let mut visible = String::new();
    if let Some(details) = message.get("reasoning_details").filter(|v| !v.is_null()) {
        for detail in details
            .as_array()
            .ok_or_else(|| invalid("reasoning_details"))?
        {
            if !detail.is_object() {
                return Err(invalid("reasoning_details"));
            }
            let field = match str_of(detail, "type") {
                Some("reasoning.text") => "text",
                Some("reasoning.summary") => "summary",
                _ => continue,
            };
            match detail.get(field) {
                None | Some(Value::Null) => {}
                Some(Value::String(t)) => visible.push_str(t),
                Some(_) => return Err(invalid("reasoning_detail_text")),
            }
        }
    }
    Ok(visible)
}

fn new_id(prefix: &str) -> String {
    format!("{prefix}_{}", nanocode_platform::uuid_v4().simple())
}

#[derive(Default)]
struct ToolFragment {
    id: Option<String>,
    name: String,
    arguments: String,
}

struct LiveItem {
    kind: &'static str,
    id: String,
    index: usize,
    text: String,
}

enum ChatPhase {
    Reading(StreamBody),
    Drained,
    Done,
}

pub(crate) struct ChatStream {
    phase: ChatPhase,
    decoder: SseDecoder,
    queue: VecDeque<String>,
    model: Model,
    registry: Registry,
    tool_choice: Option<Value>,
    id: String,
    sequence: u64,
    live: Vec<LiveItem>,
    calls: BTreeMap<usize, ToolFragment>,
    reasoning_details: Vec<Value>,
    usage: Option<Value>,
    finish_reason: Option<String>,
    retained: usize,
    stall_timeout: Duration,
    idle: IdleTimer,
}

impl ChatStream {
    fn new(model: Model, registry: Registry, tool_choice: Option<Value>) -> Self {
        Self {
            phase: ChatPhase::Done,
            decoder: SseDecoder::default(),
            queue: VecDeque::new(),
            model,
            registry,
            tool_choice,
            id: new_id("resp"),
            sequence: 0,
            live: Vec::new(),
            calls: BTreeMap::new(),
            reasoning_details: Vec::new(),
            usage: None,
            finish_reason: None,
            retained: 0,
            stall_timeout: DEFAULT_STALL_TIMEOUT,
            idle: IdleTimer::default(),
        }
    }

    fn emit(&mut self, kind: &str, mut body: Map<String, Value>) {
        let mut event = fields([
            ("type", json!(kind)),
            ("sequence_number", json!(self.sequence)),
        ]);
        self.sequence += 1;
        event.append(&mut body);
        self.queue.push_back(Value::Object(event).to_string());
    }

    fn created(&mut self) {
        let resp = response_json(
            &self.id,
            self.model.as_str(),
            "in_progress",
            Vec::new(),
            Value::Null,
            Some(false),
            None,
        );
        self.emit("response.created", fields([("response", resp)]));
    }

    fn retain(&mut self, n: usize) -> Result<(), ResponsesError> {
        self.retained += n;
        if self.retained > MAX_RETAINED_BYTES {
            return Err(invalid("retained_size"));
        }
        Ok(())
    }

    fn delta(&mut self, kind: &'static str, text: &str) -> Result<(), ResponsesError> {
        if text.is_empty() {
            return Ok(());
        }
        self.retain(text.len())?;
        let pos = if let Some(pos) = self.live.iter().position(|item| item.kind == kind) {
            pos
        } else {
            let index = self.live.len();
            let (id, item, part) = if kind == "message" {
                let id = new_id("msg");
                (
                    id.clone(),
                    json!({ "type": "message", "id": id, "role": "assistant", "status": "in_progress", "content": [] }),
                    json!({ "type": "output_text", "text": "", "annotations": [] }),
                )
            } else {
                let id = new_id("rs");
                (
                    id.clone(),
                    json!({ "type": "reasoning", "id": id, "status": "in_progress", "summary": [], "content": [] }),
                    json!({ "type": "reasoning_text", "text": "" }),
                )
            };
            self.emit(
                "response.output_item.added",
                fields([("output_index", json!(index)), ("item", item)]),
            );
            self.emit(
                "response.content_part.added",
                fields([
                    ("output_index", json!(index)),
                    ("item_id", json!(id)),
                    ("content_index", json!(0)),
                    ("part", part),
                ]),
            );
            self.live.push(LiveItem {
                kind,
                id,
                index,
                text: String::new(),
            });
            index
        };
        let item = &mut self.live[pos];
        item.text.push_str(text);
        let (index, id) = (item.index, item.id.clone());
        self.emit(
            if kind == "message" {
                "response.output_text.delta"
            } else {
                "response.reasoning_text.delta"
            },
            fields([
                ("output_index", json!(index)),
                ("item_id", json!(id)),
                ("content_index", json!(0)),
                ("delta", json!(text)),
            ]),
        );
        Ok(())
    }

    fn chunk(&mut self, value: &Value) -> Result<(), ResponsesError> {
        if value.get("error").is_some_and(|e| !e.is_null()) {
            return Err(invalid("chat_provider_error"));
        }
        let Some(choices) = value.get("choices") else {
            return match (
                &self.finish_reason,
                value.get("response"),
                value.get("usage").filter(|u| u.is_object()),
            ) {
                (Some(_), Some(r), Some(usage)) if r == "" => {
                    self.usage = Some(usage.clone());
                    Ok(())
                }
                _ => Err(invalid("chat_envelope")),
            };
        };
        let choices = choices
            .as_array()
            .filter(|c| c.len() <= 1)
            .ok_or_else(|| invalid("chat_envelope"))?;
        if let Some(usage) = value.get("usage").filter(|u| !u.is_null()) {
            self.usage = Some(usage.clone());
        }
        let Some(choice) = choices.first() else {
            if self.finish_reason.is_none() || self.usage.is_none() {
                return Err(invalid("chat_empty_choice"));
            }
            return Ok(());
        };
        if choice.get("index").is_some_and(|i| i != 0) {
            return Err(invalid("chat_choice_index"));
        }
        let part = choice
            .get("delta")
            .filter(|p| p.is_object())
            .ok_or_else(|| invalid("chat_delta"))?;
        if part.get("refusal").is_some_and(|v| !v.is_null() && v != "")
            || part
                .get("role")
                .is_some_and(|r| !r.is_null() && r != "assistant")
        {
            return Err(invalid("chat_delta"));
        }
        if let Some(finish) = &self.finish_reason {
            let empty = part.as_object().is_some_and(|p| {
                p.iter().all(|(f, v)| match f.as_str() {
                    "role" => v.is_null() || v == "assistant",
                    "content" | "reasoning_content" | "reasoning" => v.is_null() || v == "",
                    "reasoning_details" | "tool_calls" => {
                        v.is_null() || v.as_array().is_some_and(Vec::is_empty)
                    }
                    _ => false,
                })
            });
            if !empty || str_of(choice, "finish_reason").is_some_and(|r| r != finish) {
                return Err(invalid("chat_usage_trailer"));
            }
            return Ok(());
        }
        if let Some(content) = part.get("content").filter(|v| !v.is_null()) {
            let text = content
                .as_str()
                .ok_or_else(|| invalid("text_type"))?
                .to_owned();
            self.delta("message", &text)?;
        }
        let reasoning = reasoning_text(part)?;
        self.delta("reasoning", &reasoning)?;
        if let Some(details) = part.get("reasoning_details").filter(|v| !v.is_null()) {
            let details = details
                .as_array()
                .filter(|d| d.iter().all(Value::is_object))
                .ok_or_else(|| invalid("chat_reasoning_details"))?;
            self.retain(Value::Array(details.clone()).to_string().len())?;
            self.reasoning_details.extend(details.iter().cloned());
        }
        if let Some(fragments) = part.get("tool_calls").filter(|v| !v.is_null()) {
            for fragment in fragments
                .as_array()
                .ok_or_else(|| invalid("tool_calls_type"))?
            {
                self.tool_fragment(fragment)?;
            }
        }
        if let Some(reason) = choice.get("finish_reason").filter(|v| !v.is_null()) {
            let reason = reason
                .as_str()
                .filter(|r| matches!(*r, "stop" | "tool_calls" | "length" | "content_filter"))
                .ok_or_else(|| invalid("chat_finish_reason"))?;
            self.finish_reason = Some(reason.to_owned());
        }
        Ok(())
    }

    fn tool_fragment(&mut self, fragment: &Value) -> Result<(), ResponsesError> {
        let index = fragment
            .get("index")
            .and_then(Value::as_u64)
            .and_then(|i| usize::try_from(i).ok())
            .filter(|&i| i < MAX_TOOL_FRAGMENTS)
            .ok_or_else(|| invalid("tool_fragment_index"))?;
        if fragment
            .get("type")
            .is_some_and(|k| !k.is_null() && k != "function")
        {
            return Err(invalid("tool_fragment_type"));
        }
        let mut added = 0;
        let call = self.calls.entry(index).or_default();
        if let Some(id) = fragment.get("id").filter(|id| !id.is_null()) {
            let id = id
                .as_str()
                .filter(|id| !id.is_empty())
                .ok_or_else(|| invalid("tool_fragment_id"))?;
            if call.id.as_deref().is_some_and(|cur| cur != id) {
                return Err(invalid("tool_fragment_id_changed"));
            }
            call.id = Some(id.to_owned());
        }
        for (field, is_name) in [("name", true), ("arguments", false)] {
            if let Some(val) = fragment
                .get("function")
                .and_then(|f| f.get(field))
                .filter(|v| !v.is_null())
            {
                let s = val
                    .as_str()
                    .ok_or_else(|| invalid("tool_fragment_field_type"))?;
                let target = if is_name {
                    &mut call.name
                } else {
                    &mut call.arguments
                };
                target.push_str(s);
                added += s.len();
                if target.len() > MAX_REASONING_LENGTH {
                    return Err(invalid("tool_fragment_size"));
                }
            }
        }
        self.retain(added)
    }

    fn complete(&mut self) -> Result<(), ResponsesError> {
        let finish = self
            .finish_reason
            .clone()
            .ok_or_else(|| invalid("terminal_missing"))?;
        let tool_calls: Vec<Value> = std::mem::take(&mut self.calls)
            .into_values()
            .map(|c| json!({ "id": c.id, "type": "function", "function": { "name": c.name, "arguments": c.arguments } }))
            .collect();
        let live_text = |kind: &str| {
            self.live
                .iter()
                .find(|item| item.kind == kind)
                .map_or_else(String::new, |item| item.text.clone())
        };
        let mut message = json!({
            "content": live_text("message"),
            "reasoning_content": live_text("reasoning"),
            "tool_calls": tool_calls,
        });
        if !self.reasoning_details.is_empty() {
            message["reasoning_details"] =
                Value::Array(std::mem::take(&mut self.reasoning_details));
        }
        let completion = json!({
            "choices": [{ "message": message, "finish_reason": finish }],
            "usage": self.usage.take(),
        });
        let mut response = normalize(
            &completion,
            &self.registry,
            self.model,
            self.tool_choice.as_ref(),
        )?;
        response["id"] = json!(self.id);
        let produced = response["output"].as_array().cloned().unwrap_or_default();
        let mut output = Vec::new();
        for live in &self.live {
            let mut item = produced
                .iter()
                .find(|item| item["type"] == live.kind)
                .cloned()
                .ok_or_else(|| invalid("output_text_mismatch"))?;
            item["id"] = json!(live.id);
            output.push(item);
        }
        output.extend(
            produced
                .into_iter()
                .filter(|item| !self.live.iter().any(|l| item["type"] == l.kind)),
        );
        response["output"] = Value::Array(output);
        let live_indices: Vec<usize> = self.live.iter().map(|i| i.index).collect();
        for (kind, event) in response_events(&response) {
            if kind == "response.created" {
                continue;
            }
            let idx = event
                .get("output_index")
                .and_then(Value::as_u64)
                .and_then(|i| usize::try_from(i).ok());
            if idx.is_some_and(|i| live_indices.contains(&i))
                && (kind.ends_with(".added") || kind.ends_with(".delta"))
            {
                continue;
            }
            self.emit(&kind, event);
        }
        self.phase = ChatPhase::Done;
        Ok(())
    }

    fn compaction(&mut self, completion: &Value) -> Result<(), ResponsesError> {
        let mut response = normalize(
            completion,
            &Registry::default(),
            self.model,
            Some(&json!("none")),
        )?;
        let summary = response["output"]
            .as_array()
            .map_or_else(String::new, |items| extract_message_text(items));
        if response["status"] != "completed"
            || summary.trim().is_empty()
            || summary.len() > MAX_SUMMARY_LENGTH
        {
            return Err(invalid("compaction_summary"));
        }
        response["id"] = json!(self.id);
        response["output"] = json!([{
            "type": "compaction",
            "id": new_id("cmp"),
            "encrypted_content": format!("{CHAT_COMPACTION_PREFIX}{}", json!({ "summary": summary })),
        }]);
        for (kind, event) in response_events(&response) {
            self.emit(&kind, event);
        }
        self.phase = ChatPhase::Done;
        Ok(())
    }

    pub(crate) fn try_next_text(&mut self) -> Option<ReceivedText> {
        self.queue.pop_front().map(wrap_received)
    }

    pub(crate) async fn next_text(&mut self) -> Result<ReceivedText, ResponsesError> {
        loop {
            if let Some(text) = self.queue.pop_front() {
                return Ok(wrap_received(text));
            }
            if matches!(self.phase, ChatPhase::Done) {
                return Err(ResponsesError::UnexpectedEnd);
            }
            if let Some(data) = self.decoder.next()? {
                let value: Value =
                    serde_json::from_str(&data).map_err(|_| invalid("frame_json"))?;
                self.chunk(&value)?;
                continue;
            }
            let timeout = self.stall_timeout;
            let pushed = match &mut self.phase {
                ChatPhase::Done => return Err(ResponsesError::UnexpectedEnd),
                ChatPhase::Drained => {
                    self.complete()?;
                    continue;
                }
                ChatPhase::Reading(body) => {
                    body.push_next(&mut self.decoder, &mut self.idle, timeout, || {
                        stalled(timeout)
                    })
                    .await?
                }
            };
            if !pushed {
                self.phase = ChatPhase::Drained;
                self.decoder.finish();
            }
        }
    }
}

fn normalize(
    result: &Value,
    registry: &Registry,
    model: Model,
    tool_choice: Option<&Value>,
) -> Result<Value, ResponsesError> {
    let choice = result
        .get("choices")
        .and_then(Value::as_array)
        .and_then(|c| c.first());
    let finish = choice
        .and_then(|c| str_of(c, "finish_reason"))
        .filter(|r| matches!(*r, "stop" | "tool_calls" | "length" | "content_filter"));
    let message = choice
        .and_then(|c| c.get("message"))
        .filter(|m| m.is_object());
    let (Some(finish), Some(message)) = (finish, message) else {
        return Err(invalid("normalize_completion"));
    };
    if result.get("error").is_some_and(|e| !e.is_null()) {
        return Err(invalid("normalize_completion"));
    }
    let content = match message.get("content") {
        None | Some(Value::Null) => None,
        Some(Value::String(t)) => Some(t.as_str()),
        Some(_) => return Err(invalid("normalize_content")),
    };
    let empty = Vec::new();
    let calls = match message.get("tool_calls") {
        None | Some(Value::Null) => &empty,
        Some(Value::Array(c)) => c,
        Some(_) => return Err(invalid("normalize_tool_calls")),
    };
    if message
        .get("refusal")
        .is_some_and(|r| !r.is_null() && r != "")
    {
        return Err(invalid("normalize_refusal"));
    }
    let incomplete = matches!(finish, "length" | "content_filter");
    if incomplete && !calls.is_empty() {
        return Err(invalid("normalize_incomplete_tools"));
    }
    let mut output = Vec::new();
    let reasoning = reasoning_text(message)?;
    let details = match message.get("reasoning_details") {
        None | Some(Value::Null) => None,
        Some(Value::Array(d)) if d.iter().all(Value::is_object) => Some(d),
        Some(_) => return Err(invalid("normalize_reasoning_details")),
    };
    if !reasoning.is_empty() || details.is_some_and(|d| !d.is_empty()) {
        let mut item = json!({
            "type": "reasoning",
            "id": new_id("rs"),
            "status": "completed",
            "summary": [],
            "content": if reasoning.is_empty() { json!([]) } else { json!([{ "type": "reasoning_text", "text": reasoning }]) },
        });
        if let Some(d) = details.filter(|d| !d.is_empty()) {
            let encoded = json!({ "model": model.as_str(), "details": d }).to_string();
            if encoded.len() > MAX_REASONING_LENGTH {
                return Err(invalid("reasoning_size"));
            }
            item["encrypted_content"] = json!(format!("{REASONING_PREFIX}{encoded}"));
        }
        output.push(item);
    }
    if let Some(text) = content.filter(|t| !t.is_empty()) {
        output.push(json!({
            "type": "message",
            "id": new_id("msg"),
            "role": "assistant",
            "status": "completed",
            "content": [{ "type": "output_text", "text": text, "annotations": [] }],
        }));
    }

    let forced = tool_choice.filter(|c| c.is_object());
    if tool_choice.is_some_and(|c| c == "none") && !calls.is_empty() {
        return Err(invalid("normalize_tool_forbidden"));
    }
    if finish == "stop"
        && (tool_choice.is_some_and(|c| c == "required") || forced.is_some())
        && calls.is_empty()
    {
        return Err(invalid("normalize_tool_required"));
    }
    let mut call_ids = HashSet::new();
    for call in calls {
        if call
            .get("type")
            .is_some_and(|k| !k.is_null() && k != "function")
        {
            return Err(invalid("normalize_tool_type"));
        }
        let returned = call
            .pointer("/function/name")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let entry = registry
            .resolve(returned)
            .or_else(|| registry.repair(returned));
        if let Some(forced) = forced {
            let name = str_of(forced, "name").unwrap_or("tool_search");
            if entry.is_none_or(|e| {
                e.name != name || e.namespace.as_deref() != str_of(forced, "namespace")
            }) {
                return Err(invalid("normalize_forced_tool"));
            }
        }
        let args_text = json_text(call.pointer("/function/arguments").unwrap_or(&Value::Null));
        let call_id = match call.get("id") {
            None | Some(Value::Null) => new_id("call"),
            Some(Value::String(id)) if !id.is_empty() => id.clone(),
            Some(_) => return Err(invalid("normalize_tool_id")),
        };
        if !call_ids.insert(call_id.clone()) {
            return Err(invalid("normalize_tool_duplicate_id"));
        }
        let mut item = json!({ "id": new_id("tool"), "call_id": call_id, "status": "completed" });
        let Some(entry) = entry else {
            item["type"] = json!("function_call");
            item["name"] = json!(returned);
            item["arguments"] = json!(args_text);
            output.push(item);
            continue;
        };
        if entry.kind != ToolKind::ToolSearch
            && let Some(ns) = &entry.namespace
        {
            item["namespace"] = json!(ns);
        }
        match entry.kind {
            ToolKind::ToolSearch => {
                item["type"] = json!("tool_search_call");
                item["execution"] = json!("client");
                item["arguments"] = repair_arguments(&args_text)
                    .map(repair_decoded)
                    .filter(Value::is_object)
                    .ok_or_else(|| invalid("normalize_tool_json"))?;
            }
            ToolKind::Custom => {
                item["type"] = json!("custom_tool_call");
                item["name"] = json!(entry.name);
                item["input"] = json!(custom_input(&args_text));
            }
            ToolKind::Function => {
                let exact = serde_json::from_str::<Value>(&args_text)
                    .ok()
                    .filter(Value::is_object);
                let unchanged = exact.is_some();
                let args = match exact.or_else(|| repair_arguments(&args_text).map(repair_decoded))
                {
                    Some(Value::Object(mut map)) => {
                        let conformed = registry
                            .parameters(&entry.alias)
                            .is_some_and(|p| repair_conform(&mut map, p));
                        if unchanged && !conformed {
                            args_text
                        } else {
                            Value::Object(map).to_string()
                        }
                    }
                    _ => args_text,
                };
                item["type"] = json!("function_call");
                item["name"] = json!(entry.name);
                item["arguments"] = json!(args);
            }
        }
        output.push(item);
    }
    if finish == "tool_calls" && call_ids.is_empty() {
        return Err(invalid("normalize_missing_tools"));
    }
    let usage = result
        .get("usage")
        .filter(|u| u.is_object())
        .map(|u| {
            let num = |p: &str| u.pointer(p).and_then(Value::as_u64).unwrap_or(0);
            let (input, output) = (num("/prompt_tokens"), num("/completion_tokens"));
            let total = u
                .get("total_tokens")
                .and_then(Value::as_u64)
                .unwrap_or(input + output);
            let mut mapped = usage_json(
                input,
                output,
                total,
                num("/prompt_tokens_details/cached_tokens"),
                num("/prompt_tokens_details/cache_write_tokens"),
                num("/completion_tokens_details/reasoning_tokens"),
            );
            if let Some(cost) = reported_cost(u) {
                mapped["reported_cost"] = cost;
            }
            mapped
        })
        .unwrap_or(Value::Null);
    Ok(response_json(
        &new_id("resp"),
        model.as_str(),
        if incomplete {
            "incomplete"
        } else {
            "completed"
        },
        output,
        usage,
        Some(!incomplete && call_ids.is_empty()),
        incomplete.then_some(if finish == "length" {
            "max_output_tokens"
        } else {
            "content_filter"
        }),
    ))
}

fn reported_cost(usage: &Value) -> Option<Value> {
    let usd = |v: &Value| -> Option<u64> {
        let f = v.as_f64().filter(|f| f.is_finite() && *f >= 0.0)?;
        #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
        Some((f * 1e9).round() as u64)
    };
    let charged = usd(usage.get("cost")?)?;
    let upstream = usage
        .pointer("/cost_details/upstream_inference_cost")
        .and_then(usd)
        .unwrap_or(0);
    let total = if usage.get("is_byok") == Some(&Value::Bool(true)) {
        charged.saturating_add(upstream)
    } else {
        charged
    };
    let mut cost = json!({ "usd": UsdAmount::from_nano_usd(total).decimal() });
    if let Some(prompt) = usage
        .pointer("/cost_details/upstream_inference_prompt_cost")
        .and_then(usd)
    {
        let input = if upstream == 0 {
            prompt.min(total)
        } else {
            u64::try_from(u128::from(prompt) * u128::from(total) / u128::from(upstream))
                .unwrap_or(total)
                .min(total)
        };
        cost["input_usd"] = json!(UsdAmount::from_nano_usd(input).decimal());
    }
    Some(cost)
}

fn response_events(response: &Value) -> Vec<(String, Map<String, Value>)> {
    let mut events = Vec::new();
    let mut created = response.clone();
    created["status"] = json!("in_progress");
    created["output"] = json!([]);
    created["usage"] = Value::Null;
    events.push((
        "response.created".to_owned(),
        fields([("response", created)]),
    ));
    for (index, item) in response["output"]
        .as_array()
        .into_iter()
        .flatten()
        .enumerate()
    {
        let kind = str_or(item, "type");
        let id = item["id"].clone();
        let mut initial = item.clone();
        initial["status"] = json!("in_progress");
        match kind {
            "message" | "reasoning" => initial["content"] = json!([]),
            "function_call" => initial["arguments"] = json!(""),
            "custom_tool_call" => initial["input"] = json!(""),
            _ => {}
        }
        events.push((
            "response.output_item.added".to_owned(),
            fields([("output_index", json!(index)), ("item", initial)]),
        ));
        let base = |extra: &[(&str, Value)]| {
            let mut m = fields([("output_index", json!(index)), ("item_id", id.clone())]);
            for (k, v) in extra {
                m.insert((*k).to_owned(), v.clone());
            }
            m
        };
        match kind {
            "message" | "reasoning"
                if item["content"].as_array().is_some_and(|p| !p.is_empty()) =>
            {
                let part = item["content"][0].clone();
                let text = part["text"].clone();
                let (stem, empty_part) = if kind == "message" {
                    (
                        "output_text",
                        json!({ "type": "output_text", "text": "", "annotations": [] }),
                    )
                } else {
                    (
                        "reasoning_text",
                        json!({ "type": "reasoning_text", "text": "" }),
                    )
                };
                events.push((
                    "response.content_part.added".to_owned(),
                    base(&[("content_index", json!(0)), ("part", empty_part)]),
                ));
                events.push((
                    format!("response.{stem}.delta"),
                    base(&[("content_index", json!(0)), ("delta", text.clone())]),
                ));
                events.push((
                    format!("response.{stem}.done"),
                    base(&[("content_index", json!(0)), ("text", text)]),
                ));
                events.push((
                    "response.content_part.done".to_owned(),
                    base(&[("content_index", json!(0)), ("part", part)]),
                ));
            }
            "function_call" | "custom_tool_call" => {
                let (stem, field) = if kind == "custom_tool_call" {
                    ("custom_tool_call_input", "input")
                } else {
                    ("function_call_arguments", "arguments")
                };
                let val = item[field].clone();
                events.push((
                    format!("response.{stem}.delta"),
                    base(&[("call_id", item["call_id"].clone()), ("delta", val.clone())]),
                ));
                events.push((
                    format!("response.{stem}.done"),
                    base(&[("call_id", item["call_id"].clone()), (field, val)]),
                ));
            }
            _ => {}
        }
        events.push((
            "response.output_item.done".to_owned(),
            fields([("output_index", json!(index)), ("item", item.clone())]),
        ));
    }
    let terminal = if response["status"] == "incomplete" {
        "response.incomplete"
    } else {
        "response.completed"
    };
    events.push((
        terminal.to_owned(),
        fields([("response", response.clone())]),
    ));
    events
}

fn repair_arguments(text: &str) -> Option<Value> {
    let trimmed = text.trim();
    let trimmed = match trimmed
        .strip_prefix("```")
        .and_then(|r| r.strip_suffix("```"))
    {
        Some(body) => match body.split_once('\n') {
            Some((tag, inner)) if !tag.trim_start().starts_with(['{', '[']) => inner.trim(),
            _ => body.trim(),
        },
        None => trimmed,
    };
    if trimmed.is_empty() {
        return Some(Value::Object(Map::new()));
    }
    first_json_value(trimmed).or_else(|| first_json_value(&relax_json(trimmed)))
}

fn repair_decoded(value: Value) -> Value {
    if let Value::String(inner) = &value
        && let Ok(obj @ Value::Object(_)) = serde_json::from_str::<Value>(inner.trim())
    {
        return obj;
    }
    value
}

fn repair_conform(arguments: &mut Map<String, Value>, parameters: &Value) -> bool {
    let Some(properties) = parameters.get("properties").and_then(Value::as_object) else {
        return false;
    };
    let mut repaired = false;
    for (key, schema) in properties {
        match arguments.get_mut(key) {
            None => {
                if let Some(default) = schema.get("default") {
                    arguments.insert(key.clone(), default.clone());
                    repaired = true;
                }
            }
            Some(value) => {
                if let Some(coerced) = coerce_value(value, schema) {
                    *value = coerced;
                    repaired = true;
                }
            }
        }
    }
    repaired
}

fn coerce_value(value: &Value, schema: &Value) -> Option<Value> {
    let Value::String(text) = value else {
        return None;
    };
    let types: Vec<&str> = match schema.get("type")? {
        Value::String(k) => vec![k.as_str()],
        Value::Array(ks) => ks.iter().filter_map(Value::as_str).collect(),
        _ => return None,
    };
    if types.contains(&"string") {
        return None;
    }
    let parsed: Value = serde_json::from_str(text.trim()).ok()?;
    let fits = types.iter().any(|&k| match k {
        "integer" => parsed.is_i64() || parsed.is_u64(),
        "number" => parsed.is_number(),
        "boolean" => parsed.is_boolean(),
        "array" => parsed.is_array(),
        "object" => parsed.is_object(),
        _ => false,
    });
    fits.then_some(parsed)
}

fn repair_name(returned: &str) -> &str {
    let t = returned.trim();
    let t = t.strip_prefix("functions.").unwrap_or(t);
    match t.rsplit_once(':') {
        Some((name, idx))
            if !name.is_empty() && !idx.is_empty() && idx.bytes().all(|b| b.is_ascii_digit()) =>
        {
            name
        }
        _ => t,
    }
}

fn first_json_value(text: &str) -> Option<Value> {
    let mut values = serde_json::Deserializer::from_str(text).into_iter::<Value>();
    let value = values.next()?.ok()?;
    text[values.byte_offset()..]
        .chars()
        .all(|c| c.is_whitespace() || matches!(c, '}' | ']'))
        .then_some(value)
}

fn relax_json(text: &str) -> String {
    let chars: Vec<char> = text.chars().collect();
    let mut out = String::with_capacity(text.len());
    let mut i = 0;
    while i < chars.len() {
        let c = chars[i];
        if c == '"' || c == '\'' {
            let quote = c;
            out.push('"');
            i += 1;
            while i < chars.len() {
                let ch = chars[i];
                if ch == quote {
                    out.push('"');
                    i += 1;
                    break;
                }
                match ch {
                    '\\' => {
                        match chars.get(i + 1) {
                            Some(&n @ ('"' | '\\' | '/' | 'b' | 'f' | 'n' | 'r' | 't' | 'u')) => {
                                out.push('\\');
                                out.push(n);
                            }
                            Some('\'') => out.push('\''),
                            Some(&n) => {
                                out.push_str("\\\\");
                                out.push(n);
                            }
                            None => out.push_str("\\\\"),
                        }
                        i += 2;
                        continue;
                    }
                    '"' => out.push_str("\\\""),
                    '\n' => out.push_str("\\n"),
                    '\r' => out.push_str("\\r"),
                    '\t' => out.push_str("\\t"),
                    ch if u32::from(ch) < 0x20 => {
                        out.push_str(&format!("\\u{:04x}", u32::from(ch)))
                    }
                    ch => out.push(ch),
                }
                i += 1;
            }
        } else if c == ',' {
            if !matches!(
                chars[i + 1..].iter().find(|c| !c.is_whitespace()),
                None | Some('}' | ']')
            ) {
                out.push(',');
            }
            i += 1;
        } else if c.is_ascii_alphabetic() || c == '_' {
            let start = i;
            while i < chars.len() && (chars[i].is_ascii_alphanumeric() || chars[i] == '_') {
                i += 1;
            }
            let word: String = chars[start..i].iter().collect();
            if chars[i..].iter().find(|c| !c.is_whitespace()) == Some(&':') {
                out.push('"');
                out.push_str(&word);
                out.push('"');
            } else {
                out.push_str(match word.as_str() {
                    "True" => "true",
                    "False" => "false",
                    "None" => "null",
                    other => other,
                });
            }
        } else {
            out.push(c);
            i += 1;
        }
    }
    out
}
