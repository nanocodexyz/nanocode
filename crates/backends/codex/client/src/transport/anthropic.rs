use std::{
    collections::{BTreeMap, HashMap, HashSet, VecDeque},
    sync::OnceLock,
};

#[cfg(not(target_family = "wasm"))]
use nanocode_http::{layer, types::header};
use serde_json::{Map, Value, json};

#[cfg(not(target_family = "wasm"))]
use super::http::execute_native;
#[cfg(not(target_family = "wasm"))]
use super::http::map_http_error;
use super::{
    GatewayHeader, OutgoingRequest, RetryAfter, freeform,
    host::{HostConnectRequest, HostError, HostTransport},
    http::{
        HttpMetadata, ResponsesHttpStream, SseDecoder, StreamBody, map_host_error, wrap_received,
    },
    idle::{IdleTimer, STREAM_IDLE_TIMEOUT},
    wire::{
        CHAT_COMPACTION_PREFIX, COMPACTION_INSTRUCTIONS, agent_envelope, declared_tools,
        extract_message_text, non_empty_str, parse_data_image, parse_input_history, reject_request,
        response_json, str_of, str_or, usage_json,
    },
};
use crate::client::{OpenAiAuthMode, OpenAiAuthSnapshot, ResponsesError, socket::ReceivedText};

const ANTHROPIC_API_URL: &str = "https://api.anthropic.com/v1/messages";
const ANTHROPIC_VERSION: &str = "2023-06-01";
const ANTHROPIC_API_KEY_BETAS: &str = "interleaved-thinking-2025-05-14,context-management-2025-06-27,thinking-token-count-2026-05-13,effort-2025-11-24,prompt-caching-scope-2026-01-05";
const CLAUDE_CODE_SYSTEM_PREAMBLE: &str =
    "You are Claude Code, Anthropic's official CLI for Claude.";
const THINKING_PREFIX: &str = "nc_anthropic_thinking:";
const COMPACTION_PREFIX: &str = "nc_anthropic_compaction:";
const CACHE_LIFETIME_MS: u64 = 5 * 60 * 1000;
const SESSION_CACHE_TRACKER_CAP: usize = 512;

fn cache_control_value(one_hour: bool) -> Value {
    if one_hour {
        json!({ "type": "ephemeral", "ttl": "1h" })
    } else {
        json!({ "type": "ephemeral" })
    }
}

fn session_cache_ttl_state(session_id: &str, now_ms: u64) -> bool {
    static SESSIONS: OnceLock<nanocode_sync::Atom<BTreeMap<String, (u64, bool)>>> = OnceLock::new();
    if session_id.is_empty() {
        return false;
    }
    SESSIONS
        .get_or_init(|| nanocode_sync::Atom::new(BTreeMap::new()))
        .update(|map| {
            if let Some((last_ms, one_hour)) = map.get_mut(session_id) {
                if *last_ms > 0 && now_ms.saturating_sub(*last_ms) > CACHE_LIFETIME_MS {
                    *one_hour = true;
                }
                let upgraded = *one_hour;
                *last_ms = now_ms;
                return upgraded;
            }
            if map.len() >= SESSION_CACHE_TRACKER_CAP
                && let Some(oldest) = map
                    .iter()
                    .min_by_key(|(_, (ts, _))| *ts)
                    .map(|(k, _)| k.clone())
            {
                map.remove(&oldest);
            }
            map.insert(session_id.to_owned(), (now_ms, false));
            false
        })
}

fn is_local_compaction_item(item: Option<&Value>) -> bool {
    let Some(item) = item.filter(|item| str_of(item, "role") == Some("user")) else {
        return false;
    };
    let prompt = crate::session::compaction::SUMMARIZATION_PROMPT;
    match item.get("content") {
        Some(Value::String(text)) => text == prompt,
        Some(Value::Array(parts)) => parts.iter().any(|p| str_of(p, "text") == Some(prompt)),
        _ => false,
    }
}

#[must_use]
pub fn is_anthropic_model(model: &str) -> bool {
    let lower = model.trim().to_ascii_lowercase();
    let name = lower.strip_prefix("anthropic/").unwrap_or(&lower);
    ["claude", "opus", "sonnet", "haiku", "fable", "mythos"]
        .iter()
        .any(|p| name.starts_with(p))
}

pub(crate) fn normalize_model(model: &str) -> String {
    let trimmed = model.trim();
    let stripped = trimmed
        .get(..10)
        .filter(|p| p.eq_ignore_ascii_case("anthropic/"))
        .map_or(trimmed, |_| &trimmed[10..]);
    match stripped.to_ascii_lowercase().as_str() {
        "opus" => "claude-opus-5-6".to_owned(),
        "sonnet" => "claude-sonnet-5-6".to_owned(),
        "fable" => "claude-fable-5-2".to_owned(),
        "haiku" => "claude-haiku-5-5".to_owned(),
        _ => stripped.to_owned(),
    }
}

pub(crate) fn is_claude_5_model(model: &str) -> bool {
    let norm = normalize_model(model).to_ascii_lowercase();
    [
        "claude-opus-5",
        "claude-sonnet-5",
        "claude-fable-5",
        "claude-haiku-5",
        "claude-mythos-5",
    ]
    .iter()
    .any(|p| norm.starts_with(p))
}

pub(crate) fn default_context_window_tokens(model: &str) -> Option<u64> {
    if !is_anthropic_model(model) {
        return None;
    }
    let norm = normalize_model(model).to_ascii_lowercase();
    let big = is_claude_5_model(&norm)
        || norm.starts_with("claude-opus-4-8")
        || norm.starts_with("claude-opus-4-7");
    Some(if big { 1_000_000 } else { 200_000 })
}

fn default_max_tokens(model: &str) -> u64 {
    let norm = normalize_model(model).to_ascii_lowercase();
    if is_claude_5_model(&norm)
        || [
            "claude-opus-4-8",
            "claude-opus-4-7",
            "claude-opus-4-6",
            "claude-sonnet-4-6",
        ]
        .iter()
        .any(|p| norm.starts_with(p))
    {
        128_000
    } else if ["claude-opus-4-5", "claude-sonnet-4-5", "claude-haiku-4-5"]
        .iter()
        .any(|p| norm.starts_with(p))
    {
        64_000
    } else {
        32_000
    }
}

pub(crate) fn is_anthropic_request(request: &OutgoingRequest) -> bool {
    if let Some(model) = request.head_str().and_then(extract_model_from_prefix) {
        return is_anthropic_model(&model);
    }
    let Ok(text) = request.text() else {
        return false;
    };
    if let Some(model) = extract_model_from_prefix(&text) {
        return is_anthropic_model(&model);
    }
    serde_json::from_str::<Value>(&text)
        .ok()
        .and_then(|v| str_of(&v, "model").map(is_anthropic_model))
        .unwrap_or(false)
}

fn extract_model_from_prefix(json: &str) -> Option<String> {
    let search = match json.find("\"input\"") {
        Some(at) => &json[..at],
        None => json.get(..json.floor_char_boundary(512.min(json.len())))?,
    };
    let key = search.find("\"model\"")? + "\"model\"".len();
    let rest = search[key..].trim_start().strip_prefix(':')?.trim_start();
    let after = rest.strip_prefix('"')?;
    let (mut escaped, mut has_escape) = (false, false);
    for (i, b) in after.bytes().enumerate() {
        if escaped {
            escaped = false;
        } else if b == b'\\' {
            escaped = true;
            has_escape = true;
        } else if b == b'"' {
            return if has_escape {
                serde_json::from_str::<String>(&rest[..i + 2]).ok()
            } else {
                Some(after[..i].to_owned())
            };
        }
    }
    None
}

#[must_use]
pub fn endpoint_url(api_base_url: &str, subscription: bool) -> String {
    let trimmed = api_base_url.trim().trim_end_matches('/');
    let mut url = if trimmed.is_empty() {
        ANTHROPIC_API_URL.to_owned()
    } else if trimmed.contains("/messages") {
        trimmed.to_owned()
    } else if trimmed.ends_with("/v1") {
        format!("{trimmed}/messages")
    } else {
        format!("{trimmed}/v1/messages")
    };
    if subscription && !url.contains('?') {
        url.push_str("?beta=true");
    }
    url
}

fn refuse_cross_vendor(
    api_base_url: &str,
    auth: &OpenAiAuthSnapshot,
    model: &str,
) -> Result<(), ResponsesError> {
    if crate::sim::mutated(crate::sim::Mutation::AnthropicFirstPartyRetarget) {
        return Ok(());
    }
    let trimmed = api_base_url.trim().trim_end_matches('/');
    if auth.mode() != OpenAiAuthMode::ChatGpt && !is_openai_default_url(trimmed) {
        return Ok(());
    }
    let host = trimmed
        .parse::<nanocode_http::types::Uri>()
        .ok()
        .and_then(|uri| uri.host().map(str::to_owned))
        .unwrap_or_else(|| trimmed.to_owned());
    Err(ResponsesError::CrossVendorModel {
        model: model.to_owned(),
        host,
        auth: auth.mode(),
    })
}

pub(super) fn is_openai_default_url(url: &str) -> bool {
    if let Ok(uri) = url.parse::<nanocode_http::types::Uri>()
        && let Some(host) = uri.host()
    {
        return host.eq_ignore_ascii_case("api.openai.com")
            || host.eq_ignore_ascii_case("chatgpt.com");
    }
    let lower = url.to_ascii_lowercase();
    lower.contains("api.openai.com") || lower.contains("chatgpt.com")
}

pub type TranslatedAnthropicRequest = (String, HashSet<String>, HashMap<String, String>);

struct TranslatedRequest {
    body: String,
    model: String,
    freeform_names: HashSet<String>,
    call_id_map: HashMap<String, String>,
    compact: bool,
}

pub fn translate_request(
    responses_json: &str,
    subscription: bool,
) -> Result<TranslatedAnthropicRequest, ResponsesError> {
    translate_request_with_cache_ttl(responses_json, subscription, false)
}

pub fn translate_request_with_cache_ttl(
    responses_json: &str,
    subscription: bool,
    cache_one_hour: bool,
) -> Result<TranslatedAnthropicRequest, ResponsesError> {
    let t = translate_request_internal(responses_json, subscription, cache_one_hour)?;
    Ok((t.body, t.freeform_names, t.call_id_map))
}

fn translate_request_internal(
    responses_json: &str,
    subscription: bool,
    cache_one_hour: bool,
) -> Result<TranslatedRequest, ResponsesError> {
    let root: Value =
        serde_json::from_str(responses_json).map_err(ResponsesError::EncodeRequest)?;
    let body = root.as_object().ok_or_else(|| {
        reject_request(
            "invalid_request",
            "expected a Responses request JSON object",
        )
    })?;
    let model = normalize_model(str_of(&root, "model").unwrap_or("claude-opus-5-5"));
    let (input_items, compact) = parse_input_history(body, "expected array or string for input")?;
    let summarizing = compact || is_local_compaction_item(input_items.last());
    let extended_retention =
        !crate::sim::mutated(crate::sim::Mutation::PromptCacheRetentionDropped)
            && str_of(&root, "prompt_cache_retention")
                == Some(crate::client::PromptCacheRetention::Extended24h.as_str());
    let cache_control = cache_control_value(cache_one_hour || extended_retention);

    let mut system_blocks = Vec::new();
    if subscription {
        system_blocks.push(json!({
            "type": "text",
            "text": CLAUDE_CODE_SYSTEM_PREAMBLE,
            "cache_control": cache_control,
        }));
    }
    if let Some(instructions) = str_of(&root, "instructions").filter(|s| !s.trim().is_empty()) {
        system_blocks.push(json!({ "type": "text", "text": instructions }));
    }

    let mut freeform_names = HashSet::new();
    let mut tools = Vec::new();
    collect_tools(
        &declared_tools(body, &input_items),
        &mut tools,
        &mut freeform_names,
    );

    let mut effort = extract_effort(root.pointer("/reasoning/effort"));
    let mut ids = CallIdMapper::default();
    let mut messages: Vec<(&'static str, Vec<Value>)> = Vec::new();

    for item in &input_items {
        match str_of(item, "type").unwrap_or("message") {
            "additional_tools" | "compaction_trigger" => {}
            "configuration_update" => {
                if let Some(updated) = extract_effort(item.pointer("/reasoning/effort")) {
                    effort = Some(updated);
                }
            }
            "message" => {
                let content = item.get("content").unwrap_or(&Value::Null);
                match str_of(item, "role").unwrap_or("user") {
                    "developer" | "system" => {
                        let text = extract_plain_text(content);
                        if !text.trim().is_empty() {
                            let block = json!({ "type": "text", "text": text });
                            if messages.is_empty() {
                                system_blocks.push(block);
                            } else {
                                push_blocks(&mut messages, "user", vec![block]);
                            }
                        }
                    }
                    "assistant" => {
                        push_blocks(
                            &mut messages,
                            "assistant",
                            convert_content(content, false, true),
                        );
                    }
                    _ => push_blocks(&mut messages, "user", convert_content(content, true, false)),
                }
            }
            "agent_message" => {
                let text = extract_plain_text(item.get("content").unwrap_or(&Value::Null));
                push_blocks(
                    &mut messages,
                    "user",
                    vec![json!({ "type": "text", "text": agent_envelope(item, text) })],
                );
            }
            "reasoning" => {
                if let Some(raw) =
                    str_of(item, "encrypted_content").and_then(|s| s.strip_prefix(THINKING_PREFIX))
                {
                    push_blocks(&mut messages, "assistant", parse_thinking_blocks(raw));
                }
            }
            kind @ ("function_call" | "custom_tool_call") => {
                let name = str_or(item, "name");
                if name.is_empty() {
                    continue;
                }
                let safe_id = ids.map_id(str_or(item, "call_id"));
                let input = if kind == "custom_tool_call" {
                    json!({ "input": str_or(item, "input") })
                } else {
                    parse_tool_arguments(item.get("arguments").unwrap_or(&Value::Null))
                };
                push_blocks(
                    &mut messages,
                    "assistant",
                    vec![
                        json!({ "type": "tool_use", "id": safe_id, "name": name, "input": input }),
                    ],
                );
            }
            "function_call_output" | "custom_tool_call_output" => {
                let safe_id = ids.map_id(str_or(item, "call_id"));
                let content =
                    convert_tool_result_content(item.get("output").unwrap_or(&Value::Null));
                push_blocks(
                    &mut messages,
                    "user",
                    vec![
                        json!({ "type": "tool_result", "tool_use_id": safe_id, "content": content }),
                    ],
                );
            }
            "compaction" => {
                if let Some(summary) = decode_compaction_summary(item) {
                    push_blocks(
                        &mut messages,
                        "user",
                        vec![
                            json!({ "type": "text", "text": format!("Summary of the earlier conversation:\n{summary}") }),
                        ],
                    );
                }
            }
            _ => {}
        }
    }

    if compact {
        push_blocks(
            &mut messages,
            "user",
            vec![
                json!({ "type": "text", "text": format!("{COMPACTION_INSTRUCTIONS}\n\nProduce the continuation summary now.") }),
            ],
        );
    }

    finalize_messages(&mut messages);
    if system_blocks.len() >= if subscription { 2 } else { 1 }
        && let Some(last) = system_blocks.last_mut().and_then(Value::as_object_mut)
    {
        last.insert("cache_control".to_owned(), cache_control.clone());
    }
    if let Some(last_tool) = tools.last_mut().and_then(Value::as_object_mut) {
        last_tool.insert("cache_control".to_owned(), cache_control.clone());
    }
    apply_message_cache_control(&mut messages, subscription, &cache_control);

    let max_tokens = body
        .get("max_output_tokens")
        .and_then(Value::as_u64)
        .filter(|&v| v > 0)
        .unwrap_or_else(|| default_max_tokens(&model));

    let mut out = Map::new();
    out.insert("model".to_owned(), Value::String(model.clone()));
    out.insert("max_tokens".to_owned(), json!(max_tokens));
    out.insert("stream".to_owned(), Value::Bool(true));
    if !system_blocks.is_empty() {
        out.insert("system".to_owned(), Value::Array(system_blocks));
    }
    out.insert(
        "messages".to_owned(),
        Value::Array(
            messages
                .into_iter()
                .map(|(role, content)| json!({ "role": role, "content": content }))
                .collect(),
        ),
    );
    let thinking_enabled = effort.as_deref().is_some_and(|v| v != "none");
    if thinking_enabled && let Some(effort_value) = effort {
        out.insert(
            "thinking".to_owned(),
            json!({ "type": "adaptive", "display": "omitted" }),
        );
        out.insert(
            "output_config".to_owned(),
            json!({ "effort": effort_value }),
        );
        out.insert(
            "context_management".to_owned(),
            json!({ "edits": [{ "type": "clear_thinking_20251015", "keep": "all" }] }),
        );
    }
    if !tools.is_empty() {
        out.insert("tools".to_owned(), Value::Array(tools));
        if summarizing {
            out.insert("tool_choice".to_owned(), json!({ "type": "none" }));
        } else if let Some(choice) = body
            .get("tool_choice")
            .filter(|v| !v.is_null())
            .and_then(|c| translate_tool_choice(c, thinking_enabled))
        {
            out.insert("tool_choice".to_owned(), choice);
        }
    }

    Ok(TranslatedRequest {
        body: Value::Object(out).to_string(),
        model,
        freeform_names,
        call_id_map: ids.safe_to_original,
        compact,
    })
}

fn push_blocks(
    messages: &mut Vec<(&'static str, Vec<Value>)>,
    role: &'static str,
    blocks: Vec<Value>,
) {
    if blocks.is_empty() {
        return;
    }
    if let Some((prev_role, prev_blocks)) = messages.last_mut()
        && *prev_role == role
    {
        prev_blocks.extend(blocks);
        return;
    }
    messages.push((role, blocks));
}

fn finalize_messages(messages: &mut Vec<(&'static str, Vec<Value>)>) {
    for (role, content) in messages.iter_mut() {
        if *role == "user"
            && content
                .iter()
                .any(|b| str_of(b, "type") == Some("tool_result"))
        {
            let (mut results, others): (Vec<_>, Vec<_>) = std::mem::take(content)
                .into_iter()
                .partition(|b| str_of(b, "type") == Some("tool_result"));
            results.extend(others);
            *content = results;
        }
    }
    messages.retain(|(_, content)| !content.is_empty());
    if messages.first().is_none_or(|(role, _)| *role != "user") {
        messages.insert(
            0,
            ("user", vec![json!({ "type": "text", "text": "Continue." })]),
        );
    }
}

fn apply_message_cache_control(
    messages: &mut [(&'static str, Vec<Value>)],
    subscription: bool,
    cache_control: &Value,
) {
    let mark = |content: &mut [Value]| {
        for block in content.iter_mut().rev() {
            let eligible = match str_of(block, "type") {
                Some("thinking" | "redacted_thinking") | None => false,
                Some("text") => non_empty_str(block, "text").is_some(),
                Some(_) => true,
            };
            if eligible && let Some(obj) = block.as_object_mut() {
                obj.insert("cache_control".to_owned(), cache_control.clone());
                return true;
            }
        }
        false
    };
    let Some(last) = messages
        .iter_mut()
        .enumerate()
        .rev()
        .find_map(|(i, (_, c))| mark(c).then_some(i))
    else {
        return;
    };
    if !subscription && !crate::sim::mutated(crate::sim::Mutation::AnthropicSingleMessageBreakpoint)
    {
        let _ = messages[..last].iter_mut().rev().any(|(_, c)| mark(c));
    }
}

fn collect_tools(sources: &[&Value], tools: &mut Vec<Value>, freeform_names: &mut HashSet<String>) {
    let mut stack: Vec<&Value> = sources.iter().rev().copied().collect();
    let mut positions: HashMap<String, usize> = HashMap::new();
    while let Some(tool) = stack.pop() {
        match str_or(tool, "type") {
            "namespace" => {
                if let Some(children) = tool.get("tools").and_then(Value::as_array) {
                    stack.extend(children.iter().rev());
                }
            }
            kind @ ("function" | "custom") => {
                let Some(name) = non_empty_str(tool, "name") else {
                    continue;
                };
                let (description, input_schema) = if kind == "custom" {
                    freeform_names.insert(name.to_owned());
                    let fmt = tool.get("format").and_then(|f| {
                        non_empty_str(f, "definition")
                            .map(|d| (str_of(f, "syntax").unwrap_or("grammar"), d))
                    });
                    (
                        freeform::custom_description(str_of(tool, "description"), fmt),
                        freeform::input_parameters(),
                    )
                } else {
                    (
                        str_or(tool, "description").to_owned(),
                        normalize_input_schema(tool.get("parameters")),
                    )
                };
                let def = json!({ "name": name, "description": description, "input_schema": input_schema });
                if let Some(&existing) = positions.get(name) {
                    tools[existing] = def;
                } else {
                    positions.insert(name.to_owned(), tools.len());
                    tools.push(def);
                }
            }
            _ => {}
        }
    }
}

fn normalize_input_schema(parameters: Option<&Value>) -> Value {
    let Value::Object(mut schema) = parameters
        .cloned()
        .filter(Value::is_object)
        .unwrap_or_else(|| json!({ "type": "object", "properties": {} }))
    else {
        unreachable!()
    };
    if schema.get("type").and_then(Value::as_str) != Some("object") {
        schema.insert("type".to_owned(), json!("object"));
    }
    schema
        .entry("properties".to_owned())
        .or_insert_with(|| json!({}));
    crate::client::responses::canonicalize_json_value(Value::Object(schema))
}

fn translate_tool_choice(choice: &Value, thinking: bool) -> Option<Value> {
    match choice {
        Value::String(v) => match v.as_str() {
            "auto" => Some(json!({ "type": "auto" })),
            "none" => Some(json!({ "type": "none" })),
            "required" => Some(json!({ "type": if thinking { "auto" } else { "any" } })),
            _ => None,
        },
        Value::Object(map) => {
            let name = map.get("name").and_then(Value::as_str)?;
            Some(if thinking {
                json!({ "type": "auto" })
            } else {
                json!({ "type": "tool", "name": name })
            })
        }
        _ => None,
    }
}

fn extract_effort(value: Option<&Value>) -> Option<String> {
    let raw = value.and_then(Value::as_str)?.trim().to_ascii_lowercase();
    matches!(
        raw.as_str(),
        "none" | "low" | "medium" | "high" | "xhigh" | "max"
    )
    .then_some(raw)
}

fn extract_plain_text(content: &Value) -> String {
    match content {
        Value::String(text) => text.clone(),
        Value::Array(parts) => parts
            .iter()
            .filter_map(|p| match str_or(p, "type") {
                "input_text" | "output_text" | "text" => str_of(p, "text"),
                "refusal" => str_of(p, "refusal"),
                _ => None,
            })
            .collect::<Vec<_>>()
            .join("\n"),
        _ => String::new(),
    }
}

fn convert_content(content: &Value, allow_media: bool, allow_refusal: bool) -> Vec<Value> {
    match content {
        Value::String(text) if !text.is_empty() => vec![json!({ "type": "text", "text": text })],
        Value::Array(parts) => parts
            .iter()
            .filter_map(|part| match str_or(part, "type") {
                "input_text" | "text" | "output_text" => {
                    non_empty_str(part, "text").map(|t| json!({ "type": "text", "text": t }))
                }
                "refusal" if allow_refusal => {
                    non_empty_str(part, "refusal").map(|t| json!({ "type": "text", "text": t }))
                }
                "input_image" if allow_media => {
                    str_of(part, "image_url").and_then(convert_image_block)
                }
                "input_file" if allow_media => Some(convert_file_block(part)),
                _ => None,
            })
            .collect(),
        _ => Vec::new(),
    }
}

fn convert_tool_result_content(output: &Value) -> Value {
    match output {
        Value::String(text) => Value::String(text.clone()),
        Value::Null => Value::String(String::new()),
        Value::Array(_) => {
            let blocks = convert_content(output, true, false);
            if blocks.is_empty() {
                Value::String(String::new())
            } else {
                Value::Array(blocks)
            }
        }
        other => Value::String(other.to_string()),
    }
}

fn convert_file_block(part: &Value) -> Value {
    let file_data = str_or(part, "file_data");
    let filename = str_of(part, "filename");
    let source = match file_data
        .strip_prefix("data:")
        .and_then(|rest| rest.split_once(";base64,"))
    {
        Some(_) if crate::sim::mutated(crate::sim::Mutation::AnthropicFileDropped) => None,
        Some(("application/pdf", data)) => {
            Some(json!({ "type": "base64", "media_type": "application/pdf", "data": data }))
        }
        Some(_) => None,
        None if file_data.starts_with("https://") || file_data.starts_with("http://") => {
            Some(json!({ "type": "url", "url": file_data }))
        }
        None => None,
    };
    match (source, filename) {
        (Some(source), Some(title)) => {
            json!({ "type": "document", "source": source, "title": title })
        }
        (Some(source), None) => json!({ "type": "document", "source": source }),
        (None, _) => json!({
            "type": "text",
            "text": format!("[File omitted: Anthropic documents carry PDFs; {} is not one.]", filename.unwrap_or("attachment")),
        }),
    }
}

fn convert_image_block(url: &str) -> Option<Value> {
    if let Some((mime, data)) = parse_data_image(url) {
        let media_type = if mime == "image/jpg" {
            "image/jpeg"
        } else {
            mime.as_str()
        };
        return Some(json!({
            "type": "image",
            "source": { "type": "base64", "media_type": media_type, "data": data }
        }));
    }
    let http = url
        .get(..8)
        .is_some_and(|p| p.eq_ignore_ascii_case("https://"))
        || url
            .get(..7)
            .is_some_and(|p| p.eq_ignore_ascii_case("http://"));
    http.then(|| json!({ "type": "image", "source": { "type": "url", "url": url } }))
}

fn parse_thinking_blocks(raw_json: &str) -> Vec<Value> {
    let valid = |b: &Value| matches!(str_of(b, "type"), Some("thinking" | "redacted_thinking"));
    match serde_json::from_str::<Value>(raw_json) {
        Ok(Value::Array(items)) => items.into_iter().filter(valid).collect(),
        Ok(obj @ Value::Object(_)) if valid(&obj) => vec![obj],
        _ => Vec::new(),
    }
}

fn parse_tool_arguments(value: &Value) -> Value {
    match value {
        Value::Object(_) => value.clone(),
        Value::String(text) => match text.trim() {
            "" => json!({}),
            trimmed => match serde_json::from_str::<Value>(trimmed) {
                Ok(obj @ Value::Object(_)) => obj,
                _ => json!({ "unparsed_arguments": text }),
            },
        },
        _ => json!({}),
    }
}

fn decode_compaction_summary(item: &Value) -> Option<String> {
    if let Some(s) = str_of(item, "summary").filter(|s| !s.trim().is_empty()) {
        return Some(s.to_owned());
    }
    let encrypted = str_of(item, "encrypted_content")?;
    if let Some(rest) = encrypted
        .strip_prefix(COMPACTION_PREFIX)
        .or_else(|| encrypted.strip_prefix(CHAT_COMPACTION_PREFIX))
    {
        if let Ok(parsed) = serde_json::from_str::<Value>(rest)
            && let Some(s) = str_of(&parsed, "summary").filter(|s| !s.trim().is_empty())
        {
            return Some(s.to_owned());
        }
        if !rest.trim().is_empty() {
            return Some(rest.to_owned());
        }
    }
    (!encrypted.trim().is_empty()).then(|| encrypted.to_owned())
}

#[derive(Default)]
struct CallIdMapper {
    original_to_safe: HashMap<String, String>,
    safe_to_original: HashMap<String, String>,
    used: HashSet<String>,
    counter: u64,
}

impl CallIdMapper {
    fn map_id(&mut self, original: &str) -> String {
        if let Some(existing) = self.original_to_safe.get(original) {
            return existing.clone();
        }
        let valid_char = |b: u8| b.is_ascii_alphanumeric() || b == b'_' || b == b'-';
        let mut candidate =
            if !original.is_empty() && original.len() <= 64 && original.bytes().all(valid_char) {
                original.to_owned()
            } else {
                let mut s: String = original
                    .bytes()
                    .take(56)
                    .map(|b| if valid_char(b) { char::from(b) } else { '_' })
                    .collect();
                if s.is_empty() {
                    s.push_str("toolu_0");
                }
                s
            };
        while self.used.contains(&candidate) {
            self.counter += 1;
            let suffix = format!("_{}", self.counter);
            let limit = 64usize.saturating_sub(suffix.len()).min(candidate.len());
            candidate = format!("{}{suffix}", candidate.get(..limit).unwrap_or("toolu"));
        }
        self.used.insert(candidate.clone());
        self.original_to_safe
            .insert(original.to_owned(), candidate.clone());
        self.safe_to_original
            .insert(candidate.clone(), original.to_owned());
        candidate
    }
}

fn prepare_request(
    api_base_url: &str,
    auth: &OpenAiAuthSnapshot,
    session_id: &str,
    request: &OutgoingRequest,
    prompt_cache_retention: Option<crate::client::PromptCacheRetention>,
) -> Result<(TranslatedRequest, String, Vec<GatewayHeader>), ResponsesError> {
    let raw = request.text()?;
    let cache_one_hour = session_cache_ttl_state(session_id, nanocode_platform::unix_millis())
        || prompt_cache_retention == Some(crate::client::PromptCacheRetention::Extended24h);
    let translated = translate_request_internal(&raw, false, cache_one_hour)?;
    refuse_cross_vendor(api_base_url, auth, &translated.model)?;
    let mut headers = Vec::with_capacity(4);
    headers.push(GatewayHeader::plain("anthropic-version", ANTHROPIC_VERSION));
    if !session_id.is_empty() && nanocode_http::types::HeaderValue::from_str(session_id).is_ok() {
        headers.push(GatewayHeader::plain("x-claude-code-session-id", session_id));
    }
    headers.push(GatewayHeader::plain(
        "anthropic-beta",
        ANTHROPIC_API_KEY_BETAS,
    ));
    if auth.sends_bearer() {
        headers.push(GatewayHeader::secret("x-api-key", auth.bearer()));
    }
    Ok((translated, endpoint_url(api_base_url, false), headers))
}

#[cfg(not(target_family = "wasm"))]
pub(crate) async fn send(
    client: &nanocode_http::Client,
    layer: Option<&dyn layer::Layer>,
    api_base_url: &str,
    auth: &OpenAiAuthSnapshot,
    session_id: &str,
    request: &OutgoingRequest,
    prompt_cache_retention: Option<crate::client::PromptCacheRetention>,
) -> Result<(ResponsesHttpStream, HttpMetadata), ResponsesError> {
    let (mut translated, endpoint, headers) = prepare_request(
        api_base_url,
        auth,
        session_id,
        request,
        prompt_cache_retention,
    )?;
    let mut builder = client
        .post(endpoint)
        .header(header::CONTENT_TYPE, "application/json")
        .header(header::ACCEPT, "text/event-stream");
    for h in &headers {
        builder = builder.header(h.name(), h.value());
    }
    let http_req = builder
        .body(std::mem::take(&mut translated.body))
        .build()
        .map_err(map_http_error)?;
    let (body, _, _) =
        execute_native(client, layer, http_req, false, anthropic_http_rejected).await?;
    Ok((
        ResponsesHttpStream::anthropic(AnthropicStream::new(body, translated)),
        HttpMetadata::EMPTY,
    ))
}

pub(crate) async fn send_host(
    host: &dyn HostTransport,
    api_base_url: &str,
    auth: &OpenAiAuthSnapshot,
    session_id: &str,
    thread_id: &str,
    request: &OutgoingRequest,
    prompt_cache_retention: Option<crate::client::PromptCacheRetention>,
) -> Result<(ResponsesHttpStream, HttpMetadata), ResponsesError> {
    let (translated, endpoint, headers) = prepare_request(
        api_base_url,
        auth,
        session_id,
        request,
        prompt_cache_retention,
    )?;
    let connect = HostConnectRequest::new_with_thread_id(
        &endpoint,
        auth.bearer(),
        None,
        false,
        session_id,
        thread_id,
        None,
    )
    .with_plain_headers()
    .with_headers(&headers);
    let response = host
        .http(connect, &translated.body)
        .await
        .map_err(|e| match e {
            HostError::HandshakeRejected {
                status,
                body,
                retry_after,
                should_retry,
            } => anthropic_http_rejected(status, body, retry_after, should_retry),
            other => map_host_error(other),
        })?;
    Ok((
        ResponsesHttpStream::anthropic(AnthropicStream::new(
            StreamBody::Host(response.body),
            translated,
        )),
        HttpMetadata::EMPTY,
    ))
}

fn is_context_window_error_body(body: &str) -> bool {
    let lower = body.to_ascii_lowercase();
    [
        "prompt is too long",
        "exceed context limit",
        "context_length_exceeded",
        "input length and max_tokens exceed",
    ]
    .iter()
    .any(|needle| lower.contains(needle))
}

fn anthropic_http_rejected(
    status: u16,
    body: String,
    retry_after: Option<RetryAfter>,
    should_retry: Option<bool>,
) -> ResponsesError {
    if status == 400 && is_context_window_error_body(&body) {
        return ResponsesError::ContextWindowExceeded { event: body };
    }
    ResponsesError::http_rejected(status, body, retry_after, should_retry)
}

enum ActiveBlock {
    Thinking {
        output_index: u64,
        item_id: String,
        thinking: String,
        signature: String,
    },
    RedactedThinking {
        output_index: u64,
        item_id: String,
        data: String,
    },
    Text {
        output_index: u64,
        item_id: String,
        text: String,
    },
    ToolUse {
        output_index: u64,
        item_id: String,
        call_id: String,
        name: String,
        freeform: bool,
        arguments: String,
        initial_input: Option<Value>,
    },
}

pub(crate) struct AnthropicStream {
    body: Option<StreamBody>,
    decoder: SseDecoder,
    idle: IdleTimer,
    queue: VecDeque<String>,
    response_id: String,
    model: String,
    freeform_names: HashSet<String>,
    call_id_map: HashMap<String, String>,
    compact: bool,
    created_emitted: bool,
    next_output_index: u64,
    active: BTreeMap<u64, ActiveBlock>,
    completed_output: Vec<Value>,
    uncached_input_tokens: u64,
    cache_creation_input_tokens: u64,
    cache_read_input_tokens: u64,
    output_tokens: u64,
    stop_reason: Option<String>,
    done: bool,
}

impl AnthropicStream {
    fn new(body: StreamBody, translated: TranslatedRequest) -> Self {
        Self {
            body: Some(body),
            decoder: SseDecoder::default(),
            idle: IdleTimer::default(),
            queue: VecDeque::new(),
            response_id: new_id("resp"),
            model: translated.model,
            freeform_names: translated.freeform_names,
            call_id_map: translated.call_id_map,
            compact: translated.compact,
            created_emitted: false,
            next_output_index: 0,
            active: BTreeMap::new(),
            completed_output: Vec::new(),
            uncached_input_tokens: 0,
            cache_creation_input_tokens: 0,
            cache_read_input_tokens: 0,
            output_tokens: 0,
            stop_reason: None,
            done: false,
        }
    }

    pub(crate) fn try_next_text(&mut self) -> Option<ReceivedText> {
        self.queue.pop_front().map(wrap_received)
    }

    pub(crate) async fn next_text(&mut self) -> Result<ReceivedText, ResponsesError> {
        loop {
            if let Some(text) = self.queue.pop_front() {
                return Ok(wrap_received(text));
            }
            if let Some(frame) = self.decoder.next()? {
                self.handle_sse_frame(&frame)?;
                continue;
            }
            if self.done {
                return Err(ResponsesError::UnexpectedEnd);
            }
            let Some(body) = self.body.as_mut() else {
                if self.stop_reason.is_some() {
                    self.finish_message();
                    continue;
                }
                return Err(ResponsesError::UnexpectedEnd);
            };
            let on_timeout = || ResponsesError::HttpRequest {
                detail: format!(
                    "the Responses stream sent no data for {} s; {}",
                    STREAM_IDLE_TIMEOUT.as_secs(),
                    super::idle::STALLED
                ),
                retryable: true,
                timeout: true,
            };
            if !body
                .push_next(
                    &mut self.decoder,
                    &mut self.idle,
                    STREAM_IDLE_TIMEOUT,
                    on_timeout,
                )
                .await?
            {
                self.body = None;
                self.decoder.finish();
            }
        }
    }

    fn emit(&mut self, event: Value) {
        self.queue.push_back(event.to_string());
    }

    fn emit_item(&mut self, kind: &str, output_index: u64, item: &Value) {
        self.emit(json!({ "type": kind, "output_index": output_index, "item": item }));
    }

    fn ensure_created(&mut self) {
        if self.created_emitted {
            return;
        }
        self.created_emitted = true;
        let resp = response_json(
            &self.response_id,
            &self.model,
            "in_progress",
            Vec::new(),
            Value::Null,
            None,
            None,
        );
        self.emit(json!({ "type": "response.created", "response": resp }));
    }

    fn handle_sse_frame(&mut self, frame: &str) -> Result<(), ResponsesError> {
        let event: Value = serde_json::from_str(frame).map_err(ResponsesError::InvalidJson)?;
        match str_or(&event, "type") {
            "message_start" => self.on_message_start(&event),
            "content_block_start" => self.on_content_block_start(&event),
            "content_block_delta" => self.on_content_block_delta(&event),
            "content_block_stop" => {
                if let Some(block) = event
                    .get("index")
                    .and_then(Value::as_u64)
                    .and_then(|i| self.active.remove(&i))
                {
                    self.finalize_block(block);
                }
            }
            "message_delta" => self.on_message_delta(&event),
            "message_stop" => self.finish_message(),
            "error" => return Err(map_sse_error(&event)),
            _ => {}
        }
        Ok(())
    }

    fn on_message_start(&mut self, event: &Value) {
        if let Some(msg) = event.get("message") {
            if let Some(id) = str_of(msg, "id").filter(|s| !s.trim().is_empty()) {
                self.response_id = id.to_owned();
            }
            if let Some(model) = str_of(msg, "model").filter(|s| !s.trim().is_empty()) {
                self.model = model.to_owned();
            }
            if let Some(usage) = msg.get("usage") {
                self.record_usage(usage);
            }
        }
        self.ensure_created();
    }

    fn on_content_block_start(&mut self, event: &Value) {
        self.ensure_created();
        let (Some(index), Some(block)) = (
            event.get("index").and_then(Value::as_u64),
            event.get("content_block"),
        ) else {
            return;
        };
        let active = match str_or(block, "type") {
            "thinking" => {
                let output_index = self.alloc_output_index();
                let item_id = new_id("rs");
                let thinking = str_or(block, "thinking").to_owned();
                let signature = str_or(block, "signature").to_owned();
                if !self.compact {
                    self.emit_item(
                        "response.output_item.added",
                        output_index,
                        &json!({ "type": "reasoning", "id": item_id, "status": "in_progress", "summary": [] }),
                    );
                    self.emit(json!({
                        "type": "response.reasoning_summary_part.added",
                        "output_index": output_index,
                        "item_id": item_id,
                        "summary_index": 0,
                        "part": { "type": "summary_text", "text": "" },
                    }));
                    if !thinking.is_empty() {
                        self.emit(json!({
                            "type": "response.reasoning_summary_text.delta",
                            "output_index": output_index,
                            "item_id": item_id,
                            "summary_index": 0,
                            "delta": thinking,
                        }));
                    }
                }
                ActiveBlock::Thinking {
                    output_index,
                    item_id,
                    thinking,
                    signature,
                }
            }
            "redacted_thinking" => {
                let output_index = self.alloc_output_index();
                let item_id = new_id("rs");
                if !self.compact {
                    self.emit_item(
                        "response.output_item.added",
                        output_index,
                        &json!({ "type": "reasoning", "id": item_id, "status": "in_progress", "summary": [] }),
                    );
                }
                ActiveBlock::RedactedThinking {
                    output_index,
                    item_id,
                    data: str_or(block, "data").to_owned(),
                }
            }
            "text" => {
                let output_index = self.alloc_output_index();
                let item_id = new_id("msg");
                let text = str_or(block, "text").to_owned();
                if !self.compact {
                    self.emit_item(
                        "response.output_item.added",
                        output_index,
                        &json!({ "type": "message", "id": item_id, "role": "assistant", "status": "in_progress", "content": [] }),
                    );
                    self.emit(json!({
                        "type": "response.content_part.added",
                        "output_index": output_index,
                        "item_id": item_id,
                        "content_index": 0,
                        "part": { "type": "output_text", "text": "", "annotations": [] },
                    }));
                    if !text.is_empty() {
                        self.emit(json!({
                            "type": "response.output_text.delta",
                            "output_index": output_index,
                            "item_id": item_id,
                            "content_index": 0,
                            "delta": text,
                        }));
                    }
                }
                ActiveBlock::Text {
                    output_index,
                    item_id,
                    text,
                }
            }
            "tool_use" => {
                let output_index = self.alloc_output_index();
                let raw_id =
                    non_empty_str(block, "id").map_or_else(|| new_id("call"), str::to_owned);
                let call_id = self.call_id_map.get(&raw_id).cloned().unwrap_or(raw_id);
                let name = str_or(block, "name").to_owned();
                let freeform = self.freeform_names.contains(&name);
                let item_id = new_id(if freeform { "ctc" } else { "fc" });
                let initial_input = block
                    .get("input")
                    .filter(|v| v.as_object().is_some_and(|m| !m.is_empty()))
                    .cloned();
                if !self.compact {
                    let item = if freeform {
                        json!({ "type": "custom_tool_call", "id": item_id, "status": "in_progress", "call_id": call_id, "name": name, "input": "" })
                    } else {
                        json!({ "type": "function_call", "id": item_id, "status": "in_progress", "call_id": call_id, "name": name, "arguments": "" })
                    };
                    self.emit_item("response.output_item.added", output_index, &item);
                }
                ActiveBlock::ToolUse {
                    output_index,
                    item_id,
                    call_id,
                    name,
                    freeform,
                    arguments: String::new(),
                    initial_input,
                }
            }
            _ => return,
        };
        self.active.insert(index, active);
    }

    fn on_content_block_delta(&mut self, event: &Value) {
        let (Some(index), Some(delta)) = (
            event.get("index").and_then(Value::as_u64),
            event.get("delta"),
        ) else {
            return;
        };
        let compact = self.compact;
        let emitted =
            self.active
                .get_mut(&index)
                .and_then(|block| match (block, str_or(delta, "type")) {
                    (
                        ActiveBlock::Thinking {
                            output_index,
                            item_id,
                            thinking,
                            ..
                        },
                        "thinking_delta",
                    ) => {
                        let chunk = non_empty_str(delta, "thinking")?;
                        thinking.push_str(chunk);
                        (!compact).then(|| {
                            json!({
                                "type": "response.reasoning_summary_text.delta",
                                "output_index": *output_index,
                                "item_id": item_id.as_str(),
                                "summary_index": 0,
                                "delta": chunk,
                            })
                        })
                    }
                    (ActiveBlock::Thinking { signature, .. }, "signature_delta") => {
                        if let Some(chunk) = str_of(delta, "signature") {
                            signature.push_str(chunk);
                        }
                        None
                    }
                    (
                        ActiveBlock::Text {
                            output_index,
                            item_id,
                            text,
                        },
                        "text_delta",
                    ) => {
                        let chunk = non_empty_str(delta, "text")?;
                        text.push_str(chunk);
                        (!compact).then(|| {
                            json!({
                                "type": "response.output_text.delta",
                                "output_index": *output_index,
                                "item_id": item_id.as_str(),
                                "content_index": 0,
                                "delta": chunk,
                            })
                        })
                    }
                    (
                        ActiveBlock::ToolUse {
                            output_index,
                            item_id,
                            call_id,
                            freeform,
                            arguments,
                            ..
                        },
                        "input_json_delta",
                    ) => {
                        let partial = non_empty_str(delta, "partial_json")?;
                        arguments.push_str(partial);
                        (!*freeform && !compact).then(|| {
                            json!({
                                "type": "response.function_call_arguments.delta",
                                "output_index": *output_index,
                                "item_id": item_id.as_str(),
                                "call_id": call_id.as_str(),
                                "delta": partial,
                            })
                        })
                    }
                    _ => None,
                });
        if let Some(out) = emitted {
            self.emit(out);
        }
    }

    fn finalize_block(&mut self, block: ActiveBlock) {
        let (output_index, item) = match block {
            ActiveBlock::Thinking {
                output_index,
                item_id,
                thinking,
                signature,
            } => {
                let raw =
                    json!({ "type": "thinking", "thinking": thinking, "signature": signature });
                let summary = if thinking.is_empty() {
                    json!([])
                } else {
                    json!([{ "type": "summary_text", "text": thinking }])
                };
                if !self.compact && !thinking.is_empty() {
                    self.emit(json!({
                        "type": "response.reasoning_summary_text.done",
                        "output_index": output_index,
                        "item_id": item_id,
                        "summary_index": 0,
                        "text": thinking,
                    }));
                }
                (
                    output_index,
                    json!({
                        "type": "reasoning",
                        "id": item_id,
                        "status": "completed",
                        "summary": summary,
                        "encrypted_content": format!("{THINKING_PREFIX}{raw}"),
                    }),
                )
            }
            ActiveBlock::RedactedThinking {
                output_index,
                item_id,
                data,
            } => {
                let raw = json!({ "type": "redacted_thinking", "data": data });
                (
                    output_index,
                    json!({
                        "type": "reasoning",
                        "id": item_id,
                        "status": "completed",
                        "summary": [],
                        "encrypted_content": format!("{THINKING_PREFIX}{raw}"),
                    }),
                )
            }
            ActiveBlock::Text {
                output_index,
                item_id,
                text,
            } => {
                let part = json!({ "type": "output_text", "text": text, "annotations": [] });
                if !self.compact {
                    self.emit(json!({
                        "type": "response.output_text.done",
                        "output_index": output_index,
                        "item_id": item_id,
                        "content_index": 0,
                        "text": text,
                    }));
                    self.emit(json!({
                        "type": "response.content_part.done",
                        "output_index": output_index,
                        "item_id": item_id,
                        "content_index": 0,
                        "part": part,
                    }));
                }
                (
                    output_index,
                    json!({ "type": "message", "id": item_id, "role": "assistant", "status": "completed", "content": [part] }),
                )
            }
            ActiveBlock::ToolUse {
                output_index,
                item_id,
                call_id,
                name,
                freeform,
                arguments,
                initial_input,
            } => {
                let raw_args = if arguments.trim().is_empty() {
                    initial_input.map_or_else(|| "{}".to_owned(), |v| v.to_string())
                } else {
                    arguments
                };
                if freeform {
                    let input = unwrap_freeform_input(&raw_args);
                    if !self.compact {
                        if !input.is_empty() {
                            self.emit(json!({
                                "type": "response.custom_tool_call_input.delta",
                                "output_index": output_index,
                                "item_id": item_id,
                                "call_id": call_id,
                                "delta": input,
                            }));
                        }
                        self.emit(json!({
                            "type": "response.custom_tool_call_input.done",
                            "output_index": output_index,
                            "item_id": item_id,
                            "call_id": call_id,
                            "input": input,
                        }));
                    }
                    (
                        output_index,
                        json!({ "type": "custom_tool_call", "id": item_id, "status": "completed", "call_id": call_id, "name": name, "input": input }),
                    )
                } else {
                    if !self.compact {
                        self.emit(json!({
                            "type": "response.function_call_arguments.done",
                            "output_index": output_index,
                            "item_id": item_id,
                            "call_id": call_id,
                            "arguments": raw_args,
                        }));
                    }
                    (
                        output_index,
                        json!({ "type": "function_call", "id": item_id, "status": "completed", "call_id": call_id, "name": name, "arguments": raw_args }),
                    )
                }
            }
        };
        if !self.compact {
            self.emit_item("response.output_item.done", output_index, &item);
        }
        self.completed_output.push(item);
    }

    fn on_message_delta(&mut self, event: &Value) {
        if let Some(reason) = event.pointer("/delta/stop_reason").and_then(Value::as_str) {
            self.stop_reason = Some(reason.to_owned());
        }
        if let Some(usage) = event.get("usage") {
            self.record_usage(usage);
        }
    }

    fn record_usage(&mut self, usage: &Value) {
        if let Some(v) = usage.get("input_tokens").and_then(Value::as_u64) {
            self.uncached_input_tokens = v;
        }
        if let Some(v) = usage
            .get("cache_creation_input_tokens")
            .and_then(Value::as_u64)
        {
            self.cache_creation_input_tokens = v;
        }
        if let Some(v) = usage.get("cache_read_input_tokens").and_then(Value::as_u64) {
            self.cache_read_input_tokens = v;
        }
        if let Some(v) = usage.get("output_tokens").and_then(Value::as_u64) {
            self.output_tokens = v;
        }
    }

    fn finish_message(&mut self) {
        if self.done {
            return;
        }
        self.ensure_created();
        for block in std::mem::take(&mut self.active).into_values() {
            self.finalize_block(block);
        }
        self.done = true;

        let input = self
            .uncached_input_tokens
            .saturating_add(self.cache_read_input_tokens)
            .saturating_add(self.cache_creation_input_tokens);
        let usage = usage_json(
            input,
            self.output_tokens,
            input.saturating_add(self.output_tokens),
            self.cache_read_input_tokens,
            self.cache_creation_input_tokens,
            0,
        );
        let output = if self.compact {
            let summary = extract_message_text(&self.completed_output);
            let item = json!({
                "type": "compaction",
                "id": new_id("cmp"),
                "encrypted_content": format!("{COMPACTION_PREFIX}{}", json!({ "summary": summary })),
            });
            self.emit_item("response.output_item.done", 0, &item);
            vec![item]
        } else {
            std::mem::take(&mut self.completed_output)
        };
        let has_tool = output.iter().any(|i| {
            matches!(
                str_of(i, "type"),
                Some("function_call" | "custom_tool_call")
            )
        });
        let (event_type, status, reason, end_turn) = match self.stop_reason.as_deref() {
            Some("max_tokens") => (
                "response.incomplete",
                "incomplete",
                Some("max_output_tokens"),
                false,
            ),
            Some("refusal") => (
                "response.incomplete",
                "incomplete",
                Some("content_filter"),
                false,
            ),
            Some("pause_turn") => ("response.completed", "completed", None, false),
            _ => ("response.completed", "completed", None, !has_tool),
        };
        let resp = response_json(
            &self.response_id,
            &self.model,
            status,
            output,
            usage,
            Some(end_turn),
            reason,
        );
        self.emit(json!({ "type": event_type, "response": resp }));
    }

    const fn alloc_output_index(&mut self) -> u64 {
        let index = self.next_output_index;
        self.next_output_index += 1;
        index
    }
}

fn unwrap_freeform_input(arguments: &str) -> String {
    if let Some(unwrapped) = freeform::final_input(arguments) {
        return unwrapped;
    }
    match serde_json::from_str::<Value>(arguments) {
        Ok(Value::String(text)) => text,
        Ok(Value::Object(map)) if map.is_empty() => String::new(),
        Ok(Value::Object(map)) if map.len() == 1 => match map.values().next() {
            Some(Value::String(text)) => text.clone(),
            _ => arguments.to_owned(),
        },
        _ => arguments.to_owned(),
    }
}

fn map_sse_error(event: &Value) -> ResponsesError {
    let error = event.get("error").unwrap_or(event);
    let kind = str_of(error, "type").unwrap_or("api_error");
    let message = str_of(error, "message").unwrap_or("Anthropic stream error");
    if kind == "invalid_request_error" && is_context_window_error_body(message) {
        return ResponsesError::ContextWindowExceeded {
            event: event.to_string(),
        };
    }
    let (status, code) = match kind {
        "overloaded_error" => (Some(529u16), "server_is_overloaded"),
        "rate_limit_error" => (Some(429u16), "rate_limit_exceeded"),
        "api_error" => (Some(500u16), "server_error"),
        _ => (None, kind),
    };
    let mut mapped = json!({
        "type": "error",
        "error": { "type": kind, "code": code, "message": message },
    });
    if let Some(status) = status {
        mapped["status"] = json!(status);
    }
    ResponsesError::api_event(mapped.to_string())
}

fn new_id(prefix: &str) -> String {
    format!("{prefix}_{}", nanocode_platform::uuid_v4())
}

#[cfg(test)]
mod pareto_anthropic_tests {
    use super::*;

    #[test]
    fn thinking_omits_display_and_cache_upgrades_to_1h_and_local_compact_strips_tools() {
        let req = json!({
            "model": "claude-opus-5-5",
            "instructions": "sys",
            "reasoning": { "effort": "max" },
            "tools": [{ "type": "function", "name": "exec_command", "description": "run", "parameters": { "type": "object" } }],
            "input": [{ "type": "message", "role": "user", "content": "hi" }]
        })
        .to_string();
        let (body_5m, _, _) = translate_request_with_cache_ttl(&req, false, false).unwrap();
        let v5: Value = serde_json::from_str(&body_5m).unwrap();
        assert_eq!(
            v5["thinking"],
            json!({ "type": "adaptive", "display": "omitted" })
        );
        assert_eq!(
            v5["system"][0]["cache_control"],
            json!({ "type": "ephemeral" })
        );
        assert_eq!(
            v5["tools"][0]["cache_control"],
            json!({ "type": "ephemeral" })
        );

        let (body_1h, _, _) = translate_request_with_cache_ttl(&req, false, true).unwrap();
        let v1: Value = serde_json::from_str(&body_1h).unwrap();
        let cc1h = json!({ "type": "ephemeral", "ttl": "1h" });
        assert_eq!(v1["system"][0]["cache_control"], cc1h);
        assert_eq!(v1["tools"][0]["cache_control"], cc1h);
        assert_eq!(v1["messages"][0]["content"][0]["cache_control"], cc1h);

        assert!(!session_cache_ttl_state("pareto_sess_gap_test", 1_000));
        assert!(!session_cache_ttl_state("pareto_sess_gap_test", 100_000));
        assert!(session_cache_ttl_state(
            "pareto_sess_gap_test",
            100_000 + CACHE_LIFETIME_MS + 1
        ));
        assert!(session_cache_ttl_state(
            "pareto_sess_gap_test",
            100_000 + CACHE_LIFETIME_MS + 5_000
        ));

        let compact_req = json!({
            "model": "claude-opus-5-5",
            "instructions": "sys",
            "reasoning": { "effort": "max" },
            "tools": [{ "type": "function", "name": "exec_command", "description": "run", "parameters": { "type": "object" } }],
            "input": [
                { "type": "message", "role": "user", "content": "long history" },
                { "type": "message", "role": "user", "content": [{ "type": "input_text", "text": crate::session::compaction::SUMMARIZATION_PROMPT }] }
            ]
        })
        .to_string();
        let translated = translate_request_internal(&compact_req, false, false).unwrap();
        assert!(
            !translated.compact,
            "local compaction must return normal assistant message"
        );
        let vc: Value = serde_json::from_str(&translated.body).unwrap();
        assert_eq!(
            vc["system"], v5["system"],
            "local compaction must preserve system prefix"
        );
        assert_eq!(
            vc["tools"], v5["tools"],
            "local compaction must preserve tools prefix"
        );
        assert_eq!(
            vc["thinking"], v5["thinking"],
            "local compaction must preserve thinking config"
        );
        assert_eq!(
            vc["tool_choice"],
            json!({ "type": "none" }),
            "local compaction must set tool_choice=none"
        );
    }

    #[cfg(not(target_family = "wasm"))]
    #[test]
    fn pause_turn_stop_reason_emits_non_terminal_completed_event() {
        let mut stream = AnthropicStream::new(
            StreamBody::Layered(Box::pin(nanocode_sync::stream::empty())),
            TranslatedRequest {
                body: String::new(),
                model: "claude-opus-5-5".to_owned(),
                freeform_names: HashSet::new(),
                call_id_map: HashMap::new(),
                compact: false,
            },
        );
        stream.on_message_start(
            &json!({ "message": { "id": "msg_1", "usage": { "input_tokens": 100 } } }),
        );
        stream.on_message_delta(
            &json!({ "delta": { "stop_reason": "pause_turn" }, "usage": { "output_tokens": 50 } }),
        );
        stream.finish_message();
        let mut found_pause = false;
        while let Some(item) = stream.try_next_text() {
            let v: Value = serde_json::from_str(&item.text).unwrap();
            if v["type"] == "response.completed" {
                assert_eq!(
                    v["response"]["end_turn"], false,
                    "pause_turn must keep turn active"
                );
                found_pause = true;
            }
        }
        assert!(
            found_pause,
            "expected response.completed event for pause_turn"
        );
    }
}
