use std::collections::{BTreeMap, BTreeSet, VecDeque};

use nanocode_http::types::header::{
    ACCEPT, AUTHORIZATION, CONTENT_TYPE, HeaderMap, HeaderValue, USER_AGENT,
};
use nanocode_sync::stream::{self, StreamExt};
use serde_json::{Value, json};

use crate::{
    ClaudeError, ClaudeStream, ContentBlock, ContentDelta, FIRST_PARTY_HOST, HEDGE_HEADER,
    MessageChange, MessageResponse, RawInput, Role, SseState, StopReason, StreamEvent, Usage,
    UsageDelta, redact_error, sim, transport::HttpResponse,
};

const BILLING_HEADER_PREFIX: &str = "x-anthropic-billing-header:";
const REASONING_SIGNATURE_PREFIX: &str = "nc_openai_reasoning:";
const PROMPT_CACHE_KEY_MAX: usize = 64;
const SERVER_TOOL_PREFIXES: [&str; 6] = [
    "web_search_",
    "web_fetch_",
    "tool_search_",
    "code_execution_",
    "bash_",
    "text_editor_",
];

fn proto(msg: impl Into<String>) -> ClaudeError {
    ClaudeError::Protocol(msg.into())
}
fn str_of<'a>(v: &'a Value, k: &str) -> Option<&'a str> {
    v.get(k).and_then(Value::as_str)
}
fn non_empty<'a>(v: &'a Value, k: &str) -> Option<&'a str> {
    str_of(v, k).filter(|s| !s.is_empty())
}
fn u64_of(v: &Value, k: &str) -> Option<u64> {
    v.get(k).and_then(Value::as_u64)
}
fn model_tail(model: &str) -> String {
    let l = model.trim().to_ascii_lowercase();
    l.rsplit('/').next().unwrap_or(&l).to_owned()
}
fn is_gpt6(model: &str) -> bool {
    let t = model_tail(model);
    t.starts_with("gpt-6") || t.starts_with("gpt-daybreak")
}
fn clamp_cache_key(s: &str) -> &str {
    if s.len() <= PROMPT_CACHE_KEY_MAX {
        return s;
    }
    let mut end = PROMPT_CACHE_KEY_MAX;
    while !s.is_char_boundary(end) {
        end -= 1;
    }
    &s[..end]
}
fn empty_stream_err() -> ClaudeError {
    ClaudeError::StreamError {
        kind: "empty_response".to_owned(),
        message: "OpenAI Responses returned an empty 200 stream".to_owned(),
    }
}
fn short_hash(s: &str) -> String {
    let h = nanocode_digest::blake3(s.as_bytes()).to_hex();
    h.as_str().get(..32).unwrap_or(h.as_str()).to_owned()
}

#[must_use]
pub fn is_openai_model(model: &str) -> bool {
    let lower = model.trim().to_ascii_lowercase();
    let name = lower.strip_prefix("openai/").unwrap_or(&lower);
    let deny = [
        "claude", "opus", "sonnet", "haiku", "fable", "mythos", "@cf/",
    ];
    let allow = ["gpt-", "o1", "o3", "o4", "codex"];
    !deny.iter().any(|p| name.starts_with(p)) && allow.iter().any(|p| name.starts_with(p))
}

#[must_use]
pub fn endpoint_url(
    configured: &str,
    model: &str,
    subscription: bool,
) -> Result<String, ClaudeError> {
    let trimmed = configured.trim();
    let host = if trimmed.is_empty() {
        Some(FIRST_PARTY_HOST.to_owned())
    } else {
        nanocode_url::Url::parse(trimmed)
            .ok()
            .and_then(|u| u.host_str().map(str::to_owned))
    };
    let first_party = host
        .as_deref()
        .is_some_and(|h| h.eq_ignore_ascii_case(FIRST_PARTY_HOST));
    if (first_party || subscription) && !sim::mutated(sim::Mutation::OpenAiFirstPartyRetarget) {
        let h = host.as_deref().unwrap_or(trimmed);
        return Err(proto(format!(
            "{model} is an OpenAI model, which this Claude client for {h} does not serve: set OPENAI_API_KEY (or OPENAI_BASE_URL) or switch to the Codex harness"
        )));
    }
    let base = trimmed
        .strip_suffix("?beta=true")
        .unwrap_or(trimmed)
        .trim_end_matches('/');
    Ok(if base.ends_with("/responses") {
        base.to_owned()
    } else {
        format!(
            "{}/responses",
            base.strip_suffix("/messages").unwrap_or(base)
        )
    })
}

pub fn build_request_body(
    messages_json: &[u8],
    session_id: &str,
    streaming: bool,
) -> Result<Vec<u8>, ClaudeError> {
    let Value::Object(mut req) = serde_json::from_slice::<Value>(messages_json)? else {
        return Err(proto(
            "OpenAI Responses request source must be a JSON object",
        ));
    };
    let model = match req.remove("model") {
        Some(Value::String(m)) if !m.trim().is_empty() => m,
        _ => return Err(proto("OpenAI Responses request missing model")),
    };
    let instructions = extract_instructions(req.remove("system").as_ref());
    let raw_msgs = req.remove("messages");
    let msgs = raw_msgs
        .as_ref()
        .and_then(Value::as_array)
        .map_or(&[][..], Vec::as_slice);
    let input = translate_messages(msgs, &model)?;
    drop(raw_msgs);
    let tools = translate_tools(req.remove("tools").as_ref());
    let tool_choice = translate_tool_choice(req.remove("tool_choice").as_ref());
    let thinking_off = req.get("thinking").and_then(|v| str_of(v, "type")) == Some("disabled");
    let tail = model_tail(&model);
    let gpt6 = tail.starts_with("gpt-6") || tail.starts_with("gpt-daybreak");
    let verb = gpt6 || tail.starts_with("gpt-5");
    let ext_cache = req.get("cache_control").and_then(|v| str_of(v, "ttl")) == Some("1h")
        && [
            "gpt-4.1",
            "gpt-5.1",
            "gpt-5.2",
            "gpt-5.3",
            "gpt-5.4",
            "gpt-6",
            "gpt-daybreak",
        ]
        .iter()
        .any(|p| tail.starts_with(p));
    let effort = (!thinking_off)
        .then(|| req.get("output_config").and_then(|c| str_of(c, "effort")))
        .flatten()
        .filter(|e| matches!(*e, "low" | "medium" | "high" | "xhigh" | "max"))
        .map(str::to_owned);
    let max_tokens = req
        .get("max_tokens")
        .and_then(Value::as_u64)
        .filter(|&n| n > 0);
    drop(req);
    let mut body = json!({ "model": model, "input": input, "store": false, "stream": streaming });
    if !thinking_off {
        if let Some(e) = effort {
            body["reasoning"] = if gpt6 {
                json!({ "effort": e, "context": "all_turns" })
            } else {
                json!({ "effort": e, "summary": "auto" })
            };
        }
        body["include"] = json!(["reasoning.encrypted_content"]);
    }
    if let Some(n) = max_tokens {
        body["max_output_tokens"] = n.into();
    }
    if !instructions.is_empty() {
        body["instructions"] = instructions.into();
    }
    let has_tools = !tools.is_empty();
    if has_tools {
        body["tools"] = Value::Array(tools);
        body["parallel_tool_calls"] = true.into();
    }
    if let Some(c) = tool_choice
        && (has_tools || c.as_str() == Some("none"))
    {
        body["tool_choice"] = c;
    } else if has_tools {
        body["tool_choice"] = "auto".into();
    }
    if !session_id.is_empty() {
        body["prompt_cache_key"] = clamp_cache_key(session_id).into();
    }
    if ext_cache {
        body["prompt_cache_retention"] = "24h".into();
    }
    if verb {
        body["text"] = json!({ "verbosity": "low" });
    }
    let mut out = Vec::with_capacity(messages_json.len());
    serde_json::to_writer(&mut out, &body)?;
    Ok(out)
}

pub fn wire_headers(mut headers: HeaderMap, hedge: bool) -> Result<HeaderMap, ClaudeError> {
    if !headers.contains_key(AUTHORIZATION)
        && let Some(api_key) = headers.remove("x-api-key")
    {
        let key = api_key
            .to_str()
            .map_err(|_| proto("invalid x-api-key header value"))?
            .trim();
        if !key.is_empty() {
            let mut v = HeaderValue::from_str(&format!("Bearer {key}"))
                .map_err(|_| proto("invalid OpenAI authorization header"))?;
            v.set_sensitive(true);
            headers.insert(AUTHORIZATION, v);
        }
    } else {
        headers.remove("x-api-key");
    }
    let drop_keys: Vec<_> = headers
        .keys()
        .filter(|n| n.as_str().starts_with("anthropic-"))
        .cloned()
        .collect();
    for name in drop_keys {
        headers.remove(&name);
    }
    headers.insert(ACCEPT, HeaderValue::from_static("text/event-stream"));
    headers.insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
    headers
        .entry(USER_AGENT)
        .or_insert(HeaderValue::from_static(concat!(
            "nanocode/",
            env!("CARGO_PKG_VERSION")
        )));
    if hedge {
        headers.insert(HEDGE_HEADER, HeaderValue::from_static("1"));
    }
    Ok(headers)
}

pub fn stream_response(
    mut response: HttpResponse,
    credentials: Vec<String>,
    fallback_model: String,
) -> Result<ClaudeStream, ClaudeError> {
    let events = response.take_events();
    let sse = SseState::new(response.bytes_stream(), credentials, events);
    Ok(Box::pin(stream::unfold(
        Some(OpenAiStream::new(sse, fallback_model)),
        poll_openai_stream,
    )))
}

async fn poll_openai_stream(
    state: Option<OpenAiStream>,
) -> Option<(Result<StreamEvent, ClaudeError>, Option<OpenAiStream>)> {
    let mut s = state?;
    loop {
        if let Some(item) = s.st.pending.pop_front() {
            return match item {
                Ok(StreamEvent::MessageStop) => {
                    let mut resp = s.sse.response;
                    nanocode_platform::spawn(async move {
                        while let Some(Ok(_)) = resp.next().await {}
                    });
                    Some((Ok(StreamEvent::MessageStop), None))
                }
                Err(e) => Some((Err(redact_error(e, &s.sse.credentials)), None)),
                Ok(ev) => Some((Ok(ev), Some(s))),
            };
        }
        if s.st.finished {
            return None;
        }
        match s.step_frame().await {
            Ok(true) => continue,
            Ok(false) => {}
            Err(e) => return Some((Err(redact_error(e, &s.sse.credentials)), None)),
        }
        if s.st.eof_flushed {
            let e = if s.st.saw_any_bytes {
                ClaudeError::IncompleteStream
            } else {
                empty_stream_err()
            };
            return Some((Err(e), None));
        }
        match s.sse.response.next().await {
            Some(Ok(chunk)) => {
                if !chunk.is_empty() {
                    s.st.saw_any_bytes = true;
                }
                s.sse.push(&chunk);
            }
            None => {
                s.st.eof_flushed = true;
                if s.st.saw_any_bytes {
                    s.sse.push(b"\n\n");
                    continue;
                }
                return Some((Err(empty_stream_err()), None));
            }
            Some(Err(e)) => return Some((Err(ClaudeError::Transport(e)), None)),
        }
    }
}

fn extract_instructions(system: Option<&Value>) -> String {
    let mut parts = Vec::new();
    let mut add = |t: &str| {
        if !t.starts_with(BILLING_HEADER_PREFIX) && !t.is_empty() {
            parts.push(t.to_owned());
        }
    };
    match system {
        Some(Value::String(t)) => add(t),
        Some(Value::Array(bs)) => {
            for b in bs {
                if let Some(t) = str_of(b, "text") {
                    add(t);
                }
            }
        }
        _ => {}
    }
    parts.join("\n\n")
}

fn translate_messages(messages: &[Value], model: &str) -> Result<Vec<Value>, ClaudeError> {
    let detail = if is_gpt6(model) { "original" } else { "auto" };
    let mut input = Vec::with_capacity(messages.len());
    for (idx, msg) in messages.iter().enumerate() {
        let content = msg.get("content");
        match str_of(msg, "role").unwrap_or_default() {
            "user" => push_user_message(&mut input, content, detail),
            "assistant" => push_assistant_message(&mut input, idx, content)?,
            "system" => push_system_message(&mut input, content),
            _ => {}
        }
    }
    Ok(reconcile_input_items(input))
}

fn push_system_message(input: &mut Vec<Value>, content: Option<&Value>) {
    let mut items = Vec::new();
    match content {
        Some(Value::String(t)) if !t.is_empty() => {
            items.push(json!({ "type": "input_text", "text": t }))
        }
        Some(Value::Array(bs)) => {
            for b in bs {
                if str_of(b, "type") == Some("text")
                    && let Some(t) = non_empty(b, "text")
                {
                    items.push(json!({ "type": "input_text", "text": t }));
                }
            }
        }
        _ => {}
    }
    if !items.is_empty() {
        input.push(json!({ "role": "developer", "content": items }));
    }
}

fn push_user_message(input: &mut Vec<Value>, content: Option<&Value>, detail: &str) {
    match content {
        Some(Value::String(t)) if !t.is_empty() => {
            input.push(json!({ "role": "user", "content": [{ "type": "input_text", "text": t }] }));
        }
        Some(Value::Array(bs)) => {
            let mut pending = Vec::new();
            for b in bs {
                match str_of(b, "type").unwrap_or_default() {
                    "text" => {
                        if let Some(t) = non_empty(b, "text") {
                            pending.push(json!({ "type": "input_text", "text": t }));
                        }
                    }
                    "image" => {
                        if let Some(img) = translate_image(b, detail) {
                            pending.push(img);
                        }
                    }
                    "document" => {
                        if let Some(src) = b.get("source")
                            && str_of(src, "type") == Some("text")
                            && let Some(d) = non_empty(src, "data")
                        {
                            pending.push(json!({ "type": "input_text", "text": d }));
                        }
                    }
                    "tool_result" => {
                        if !pending.is_empty() {
                            input.push(
                                json!({ "role": "user", "content": std::mem::take(&mut pending) }),
                            );
                        }
                        let out = translate_tool_result(b.get("content"), detail);
                        let call_id = str_of(b, "tool_use_id").unwrap_or_default();
                        input.push(json!({ "type": "function_call_output", "call_id": call_id, "output": out }));
                    }
                    _ => {}
                }
            }
            if !pending.is_empty() {
                input.push(json!({ "role": "user", "content": pending }));
            }
        }
        _ => {}
    }
}

fn push_assistant_message(
    input: &mut Vec<Value>,
    mi: usize,
    content: Option<&Value>,
) -> Result<(), ClaudeError> {
    match content {
        Some(Value::String(t)) if !t.is_empty() => input.push(assistant_text(mi, 0, t)),
        Some(Value::Array(bs)) => {
            for (bi, b) in bs.iter().enumerate() {
                match str_of(b, "type").unwrap_or_default() {
                    "thinking" => {
                        if let Some(raw) = str_of(b, "signature")
                            .and_then(|s| s.strip_prefix(REASONING_SIGNATURE_PREFIX))
                            && let Some(item) = sanitize_reasoning(raw)
                        {
                            input.push(item);
                        }
                    }
                    "text" => {
                        if let Some(t) = non_empty(b, "text") {
                            input.push(assistant_text(mi, bi, t));
                        }
                    }
                    "compaction" => {
                        if let Some(t) = non_empty(b, "content") {
                            input.push(assistant_text(mi, bi, t));
                        }
                    }
                    "tool_use" => {
                        let cid = str_of(b, "id").unwrap_or_default();
                        let args = match b.get("input") {
                            Some(v) if !v.is_null() => serde_json::to_string(v)?,
                            _ => "{}".to_owned(),
                        };
                        input.push(json!({
                            "type": "function_call",
                            "id": fc_id(cid, mi, bi),
                            "call_id": cid,
                            "name": str_of(b, "name").unwrap_or_default(),
                            "arguments": args,
                        }));
                    }
                    _ => {}
                }
            }
        }
        _ => {}
    }
    Ok(())
}

fn assistant_text(mi: usize, bi: usize, text: &str) -> Value {
    let id = if sim::mutated(sim::Mutation::OpenAiIndexShiftedMessageId) {
        format!("msg_{mi}_{bi}")
    } else {
        format!("msg_{}", short_hash(text))
    };
    json!({
        "type": "message",
        "role": "assistant",
        "status": "completed",
        "id": id,
        "content": [{ "type": "output_text", "text": text, "annotations": [] }],
    })
}

fn fc_id(cid: &str, mi: usize, bi: usize) -> String {
    let id = if cid.starts_with("fc_") && cid.len() <= 64 {
        cid.to_owned()
    } else if !cid.is_empty() && cid.len() <= 61 {
        format!("fc_{cid}")
    } else if !cid.is_empty() {
        format!("fc_{}", short_hash(cid))
    } else {
        format!("fc_{mi}_{bi}")
    };
    assert!(id.starts_with("fc_") && id.len() <= 64);
    id
}

fn sanitize_reasoning(raw: &str) -> Option<Value> {
    let mut item = serde_json::from_str::<Value>(raw).ok()?;
    let obj = item.as_object_mut()?;
    if obj.get("type").and_then(Value::as_str) != Some("reasoning") {
        return None;
    }
    obj.remove("status");
    if matches!(obj.get("content"), Some(Value::Null)) {
        obj.remove("content");
    }
    if !matches!(obj.get("summary"), Some(Value::Array(_))) {
        obj.insert("summary".into(), Value::Array(Vec::new()));
    }
    if obj
        .get("encrypted_content")
        .and_then(Value::as_str)
        .is_some_and(|s| !s.is_empty())
    {
        if obj
            .get("id")
            .and_then(Value::as_str)
            .is_none_or(str::is_empty)
        {
            obj.remove("id");
        }
        return Some(item);
    }
    obj.remove("encrypted_content");
    obj.remove("id");
    let has = |k: &str| {
        obj.get(k)
            .and_then(Value::as_array)
            .is_some_and(|a| !a.is_empty())
    };
    (has("summary") || has("content")).then_some(item)
}

fn uniquify_id(item: &mut Value, seen: &mut BTreeSet<String>, counter: &mut usize) {
    let Some(obj) = item.as_object_mut() else {
        return;
    };
    let Some(id) = obj
        .get("id")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
    else {
        return;
    };
    if seen.insert(id.clone()) {
        return;
    }
    loop {
        *counter += 1;
        let suffix = format!("_{}", *counter);
        let mut p: String = id
            .chars()
            .take(64usize.saturating_sub(suffix.len()))
            .collect();
        while p.ends_with('_') {
            p.pop();
        }
        let cand = if p.is_empty() {
            format!("item{}", *counter)
        } else {
            format!("{p}{suffix}")
        };
        if seen.insert(cand.clone()) {
            obj.insert("id".into(), Value::String(cand));
            return;
        }
    }
}

fn flush_synth(pending: &mut Vec<String>, out: &mut Vec<Value>) {
    for cid in pending.drain(..) {
        out.push(
            json!({ "type": "function_call_output", "call_id": cid, "output": "(no output)" }),
        );
    }
}

fn reconcile_input_items(input: Vec<Value>) -> Vec<Value> {
    let mut open: BTreeMap<String, Vec<usize>> = BTreeMap::new();
    let (mut matched_c, mut matched_o) = (BTreeSet::new(), BTreeSet::new());
    for (idx, item) in input.iter().enumerate() {
        match str_of(item, "type") {
            Some("function_call") => {
                if let Some(id) = non_empty(item, "call_id") {
                    open.entry(id.to_owned()).or_default().push(idx);
                }
            }
            Some("function_call_output") => {
                if let Some(id) = str_of(item, "call_id")
                    && let Some(v) = open.get_mut(id)
                    && !v.is_empty()
                {
                    matched_c.insert(v.remove(0));
                    matched_o.insert(idx);
                }
            }
            _ => {}
        }
    }
    let (mut out, mut seen_ids, mut seen_c) = (
        Vec::with_capacity(input.len()),
        BTreeSet::new(),
        BTreeSet::new(),
    );
    let (mut ctr, mut synth) = (0, Vec::new());
    for (idx, mut item) in input.into_iter().enumerate() {
        let kind = str_of(&item, "type").unwrap_or("").to_owned();
        if kind != "function_call" && !synth.is_empty() {
            flush_synth(&mut synth, &mut out);
        }
        match kind.as_str() {
            "reasoning" => {
                if non_empty(&item, "id").is_none_or(|id| seen_ids.insert(id.to_owned())) {
                    out.push(item);
                }
            }
            "function_call" => {
                let cid = str_of(&item, "call_id").unwrap_or("").to_owned();
                if cid.is_empty() || !seen_c.insert(cid.clone()) {
                    continue;
                }
                uniquify_id(&mut item, &mut seen_ids, &mut ctr);
                out.push(item);
                if !matched_c.contains(&idx) {
                    synth.push(cid);
                }
            }
            "function_call_output" => {
                if matched_o.contains(&idx) {
                    out.push(item);
                }
            }
            _ => {
                uniquify_id(&mut item, &mut seen_ids, &mut ctr);
                out.push(item);
            }
        }
    }
    flush_synth(&mut synth, &mut out);
    out
}

fn translate_image(block: &Value, detail: &str) -> Option<Value> {
    let src = block.get("source")?;
    let url = match str_of(src, "type")? {
        "base64" => format!(
            "data:{};base64,{}",
            non_empty(src, "media_type").unwrap_or("image/png"),
            non_empty(src, "data")?
        ),
        "url" => non_empty(src, "url")?.to_owned(),
        _ => return None,
    };
    Some(json!({ "type": "input_image", "image_url": url, "detail": detail }))
}

fn translate_tool_result(content: Option<&Value>, detail: &str) -> Value {
    match content {
        None | Some(Value::Null) => Value::String(String::new()),
        Some(Value::String(t)) => Value::String(t.clone()),
        Some(Value::Array(bs)) => {
            if bs.iter().any(|b| str_of(b, "type") == Some("image")) {
                let mut items = Vec::with_capacity(bs.len());
                for b in bs {
                    match str_of(b, "type") {
                        Some("text") => {
                            if let Some(t) = non_empty(b, "text") {
                                items.push(json!({ "type": "input_text", "text": t }));
                            }
                        }
                        Some("image") => {
                            if let Some(i) = translate_image(b, detail) {
                                items.push(i);
                            }
                        }
                        _ => {
                            if let Ok(t) = serde_json::to_string(b) {
                                items.push(json!({ "type": "input_text", "text": t }));
                            }
                        }
                    }
                }
                return Value::Array(items);
            }
            let parts: Vec<String> = bs
                .iter()
                .filter_map(|b| {
                    if str_of(b, "type") == Some("text") {
                        str_of(b, "text").map(str::to_owned)
                    } else {
                        serde_json::to_string(b).ok()
                    }
                })
                .collect();
            Value::String(parts.join("\n"))
        }
        Some(other) => Value::String(other.to_string()),
    }
}

fn translate_tools(tools: Option<&Value>) -> Vec<Value> {
    let Some(items) = tools.and_then(Value::as_array) else {
        return Vec::new();
    };
    items
        .iter()
        .filter_map(|item| {
            let obj = item.as_object()?;
            if obj
                .get("type")
                .and_then(Value::as_str)
                .is_some_and(|k| SERVER_TOOL_PREFIXES.iter().any(|p| k.starts_with(p)))
            {
                return None;
            }
            Some(json!({
                "type": "function",
                "name": obj.get("name")?.as_str()?,
                "description": obj.get("description").and_then(Value::as_str).unwrap_or_default(),
                "parameters": obj.get("input_schema")?,
                "strict": false,
            }))
        })
        .collect()
}

fn translate_tool_choice(choice: Option<&Value>) -> Option<Value> {
    let obj = choice?.as_object()?;
    match obj.get("type")?.as_str()? {
        "auto" => Some("auto".into()),
        "any" => Some("required".into()),
        "none" => Some("none".into()),
        "tool" => Some(json!({ "type": "function", "name": obj.get("name")?.as_str()? })),
        _ => None,
    }
}

#[derive(Default)]
struct StreamState {
    fallback_model: String,
    response_id: String,
    response_model: String,
    started: bool,
    finished: bool,
    saw_any_bytes: bool,
    eof_flushed: bool,
    next_block: usize,
    active_text: Option<usize>,
    active_thinking: Option<usize>,
    active_tool: Option<usize>,
    tool_by_output: BTreeMap<u64, usize>,
    tool_by_item: BTreeMap<String, usize>,
    tool_emitted_args: BTreeSet<usize>,
    open_blocks: BTreeSet<usize>,
    seen_reasoning: BTreeSet<String>,
    saw_tool_use: bool,
    saw_refusal: bool,
    saw_refusal_delta: bool,
    saw_text_delta: bool,
    pending: VecDeque<Result<StreamEvent, ClaudeError>>,
}

struct OpenAiStream {
    sse: SseState,
    st: StreamState,
}
impl OpenAiStream {
    fn new(sse: SseState, fallback_model: String) -> Self {
        let st = StreamState {
            response_model: fallback_model.clone(),
            fallback_model,
            ..StreamState::default()
        };
        Self { sse, st }
    }
    async fn step_frame(&mut self) -> Result<bool, ClaudeError> {
        let Some(frame) = self.sse.pop_frame()? else {
            return Ok(false);
        };
        if let Some(h) = self.sse.handled_event(&frame)? {
            h.await.map_err(|e| ClaudeError::Transport(e.into()))?;
            return Ok(true);
        }
        let raw = self.sse.frame_data(&frame)?.trim().to_owned();
        if !raw.is_empty() && raw != "[DONE]" {
            self.handle_event(&raw)?;
        }
        Ok(true)
    }
    fn update_meta(&mut self, resp: Option<&Value>) {
        let Some(r) = resp else { return };
        if let Some(id) = non_empty(r, "id") {
            id.clone_into(&mut self.st.response_id);
        }
        if let Some(m) = non_empty(r, "model") {
            m.clone_into(&mut self.st.response_model);
        }
    }
    fn ensure_started(&mut self) {
        if self.st.started {
            return;
        }
        self.st.started = true;
        let model = if self.st.response_model.is_empty() {
            &self.st.fallback_model
        } else {
            &self.st.response_model
        }
        .clone();
        let message = MessageResponse {
            id: self.st.response_id.clone(),
            role: Role::Assistant,
            model,
            content: Vec::new(),
            stop_reason: None,
            stop_details: None,
            usage: Usage::default(),
            container: None,
        };
        self.st
            .pending
            .push_back(Ok(StreamEvent::MessageStart { message }));
    }
    fn alloc(&mut self, content_block: ContentBlock) -> usize {
        self.ensure_started();
        let index = self.st.next_block;
        self.st.next_block = index.saturating_add(1);
        self.st.open_blocks.insert(index);
        self.st
            .pending
            .push_back(Ok(StreamEvent::ContentBlockStart {
                index,
                content_block,
            }));
        index
    }
    fn emit_delta(&mut self, index: usize, delta: ContentDelta) {
        self.st
            .pending
            .push_back(Ok(StreamEvent::ContentBlockDelta { index, delta }));
    }
    fn emit_text(&mut self, text: &str) {
        if text.is_empty() {
            return;
        }
        let idx = self.st.active_text.unwrap_or_else(|| {
            let i = self.alloc(ContentBlock::text(""));
            self.st.active_text = Some(i);
            i
        });
        self.emit_delta(
            idx,
            ContentDelta::TextDelta {
                text: text.to_owned(),
            },
        );
    }
    fn ensure_thinking(&mut self) -> usize {
        self.st.active_thinking.unwrap_or_else(|| {
            let blk = ContentBlock::Thinking {
                thinking: String::new(),
                signature: String::new(),
                extra: BTreeMap::new(),
            };
            let i = self.alloc(blk);
            self.st.active_thinking = Some(i);
            i
        })
    }
    fn open_tool(&mut self, oi: Option<u64>, item: &Value) -> usize {
        let iid = str_of(item, "id");
        let id = str_of(item, "call_id")
            .or(iid)
            .filter(|s| !s.is_empty())
            .map_or_else(|| format!("call_{}", self.st.next_block), str::to_owned);
        let name = str_of(item, "name").unwrap_or_default().to_owned();
        let blk = ContentBlock::ToolUse {
            id,
            name,
            input: RawInput::empty_object(),
            extra: BTreeMap::new(),
        };
        let idx = self.alloc(blk);
        self.st.saw_tool_use = true;
        self.st.active_tool = Some(idx);
        if let Some(o) = oi {
            self.st.tool_by_output.insert(o, idx);
        }
        if let Some(s) = iid.filter(|s| !s.is_empty()) {
            self.st.tool_by_item.insert(s.to_owned(), idx);
        }
        idx
    }
    fn close_block(&mut self, idx: usize) {
        if !self.st.open_blocks.remove(&idx) {
            return;
        }
        for s in [
            &mut self.st.active_text,
            &mut self.st.active_thinking,
            &mut self.st.active_tool,
        ] {
            if *s == Some(idx) {
                *s = None;
            }
        }
        self.st.tool_by_output.retain(|_, b| *b != idx);
        self.st.tool_by_item.retain(|_, b| *b != idx);
        self.st
            .pending
            .push_back(Ok(StreamEvent::ContentBlockStop { index: idx }));
    }
    fn find_tool(&self, oi: Option<u64>, iid: Option<&str>) -> Option<usize> {
        oi.and_then(|i| self.st.tool_by_output.get(&i).copied())
            .or_else(|| iid.and_then(|id| self.st.tool_by_item.get(id).copied()))
            .or(self.st.active_tool)
            .filter(|i| self.st.open_blocks.contains(i))
    }
    fn handle_event(&mut self, raw: &str) -> Result<(), ClaudeError> {
        let ev: Value = serde_json::from_str(raw)?;
        match str_of(&ev, "type").unwrap_or_default() {
            "response.created" => {
                self.update_meta(ev.get("response"));
                self.ensure_started();
            }
            "response.reasoning_summary_text.delta"
            | "response.reasoning_summary.delta"
            | "response.reasoning_text.delta" => {
                if let Some(t) = non_empty(&ev, "delta") {
                    let i = self.ensure_thinking();
                    self.emit_delta(
                        i,
                        ContentDelta::ThinkingDelta {
                            thinking: t.to_owned(),
                        },
                    );
                }
            }
            "response.output_text.delta" => {
                if let Some(d) = non_empty(&ev, "delta") {
                    self.st.saw_text_delta = true;
                    self.emit_text(d);
                }
            }
            "response.output_text.done" => {
                if !self.st.saw_text_delta
                    && let Some(t) = non_empty(&ev, "text")
                {
                    self.st.saw_text_delta = true;
                    self.emit_text(t);
                }
            }
            "response.content_part.added" => {
                if let Some(p) = ev.get("part")
                    && str_of(p, "type") == Some("refusal")
                {
                    self.st.saw_refusal = true;
                    if let Some(t) = non_empty(p, "refusal") {
                        self.st.saw_refusal_delta = true;
                        self.emit_text(t);
                    }
                }
            }
            "response.refusal.delta" => {
                self.st.saw_refusal = true;
                if let Some(d) = non_empty(&ev, "delta") {
                    self.st.saw_refusal_delta = true;
                    self.emit_text(d);
                }
            }
            "response.refusal.done" => {
                self.st.saw_refusal = true;
                if !self.st.saw_refusal_delta
                    && let Some(t) = non_empty(&ev, "refusal")
                {
                    self.st.saw_refusal_delta = true;
                    self.emit_text(t);
                }
            }
            "response.output_item.added" => {
                if let Some(item) = ev.get("item")
                    && str_of(item, "type") == Some("function_call")
                {
                    self.open_tool(u64_of(&ev, "output_index"), item);
                }
            }
            "response.function_call_arguments.delta" => {
                if let Some(d) = non_empty(&ev, "delta")
                    && let Some(i) =
                        self.find_tool(u64_of(&ev, "output_index"), str_of(&ev, "item_id"))
                {
                    self.st.tool_emitted_args.insert(i);
                    self.emit_delta(
                        i,
                        ContentDelta::InputJsonDelta {
                            partial_json: d.to_owned(),
                        },
                    );
                }
            }
            "response.output_item.done" => {
                if let Some(item) = ev.get("item") {
                    self.emit_done_item(u64_of(&ev, "output_index"), item)?;
                }
            }
            "response.completed" | "response.done" | "response.incomplete" => {
                self.handle_completed(&ev)?
            }
            "response.failed" | "error" => return Err(extract_stream_error(&ev)),
            _ => {}
        }
        Ok(())
    }
    fn emit_done_item(&mut self, oi: Option<u64>, item: &Value) -> Result<(), ClaudeError> {
        match str_of(item, "type") {
            Some("reasoning") => {
                if let Some(id) = non_empty(item, "id")
                    && !self.st.seen_reasoning.insert(id.to_owned())
                {
                    return Ok(());
                }
                let sig = format!(
                    "{REASONING_SIGNATURE_PREFIX}{}",
                    serde_json::to_string(item)?
                );
                let i = self.ensure_thinking();
                self.emit_delta(i, ContentDelta::SignatureDelta { signature: sig });
                self.close_block(i);
            }
            Some("function_call") => {
                let i = self
                    .find_tool(oi, str_of(item, "id"))
                    .unwrap_or_else(|| self.open_tool(oi, item));
                if !self.st.tool_emitted_args.contains(&i)
                    && let Some(a) = non_empty(item, "arguments")
                {
                    self.st.tool_emitted_args.insert(i);
                    self.emit_delta(
                        i,
                        ContentDelta::InputJsonDelta {
                            partial_json: a.to_owned(),
                        },
                    );
                }
                self.close_block(i);
            }
            Some("message") => {
                if let Some(parts) = item.get("content").and_then(Value::as_array) {
                    if parts.iter().any(|p| str_of(p, "type") == Some("refusal")) {
                        self.st.saw_refusal = true;
                    }
                    if !self.st.saw_text_delta && !self.st.saw_refusal_delta {
                        for p in parts {
                            let t = match str_of(p, "type") {
                                Some("output_text") => str_of(p, "text"),
                                Some("refusal") => str_of(p, "refusal"),
                                _ => None,
                            };
                            if let Some(t) = t {
                                self.emit_text(t);
                            }
                        }
                    }
                }
                if let Some(i) = self.st.active_text {
                    self.close_block(i);
                }
                self.st.saw_text_delta = false;
                self.st.saw_refusal_delta = false;
            }
            _ => {}
        }
        Ok(())
    }
    fn handle_completed(&mut self, ev: &Value) -> Result<(), ClaudeError> {
        let resp = ev.get("response");
        self.update_meta(resp);
        self.ensure_started();
        if let Some(output) = resp.and_then(|v| v.get("output")).and_then(Value::as_array) {
            if self.st.next_block == 0 {
                for (i, item) in output.iter().enumerate() {
                    self.emit_done_item(u64::try_from(i).ok(), item)?;
                }
            } else if output.iter().any(|item| {
                item.get("content")
                    .and_then(Value::as_array)
                    .is_some_and(|ps| ps.iter().any(|p| str_of(p, "type") == Some("refusal")))
            }) {
                self.st.saw_refusal = true;
            }
        }
        for i in self.st.open_blocks.iter().copied().collect::<Vec<_>>() {
            self.close_block(i);
        }
        let reason = resp
            .and_then(|v| v.get("incomplete_details"))
            .and_then(|d| str_of(d, "reason"));
        let stop = if self.st.saw_refusal || reason == Some("content_filter") {
            StopReason::Refusal
        } else if reason == Some("max_output_tokens") {
            StopReason::MaxTokens
        } else if self.st.saw_tool_use {
            StopReason::ToolUse
        } else {
            StopReason::EndTurn
        };
        let delta = MessageChange {
            stop_reason: Some(stop),
            stop_details: None,
            container: None,
        };
        self.st.pending.push_back(Ok(StreamEvent::MessageDelta {
            delta,
            usage: extract_usage(resp),
        }));
        self.st.pending.push_back(Ok(StreamEvent::MessageStop));
        self.st.finished = true;
        Ok(())
    }
}

fn extract_usage(resp: Option<&Value>) -> UsageDelta {
    let u = resp.and_then(|v| v.get("usage"));
    let total_in = u.and_then(|v| u64_of(v, "input_tokens")).unwrap_or(0);
    let cached = u
        .and_then(|v| v.get("input_tokens_details"))
        .and_then(|d| u64_of(d, "cached_tokens"))
        .unwrap_or(0);
    let out = u.and_then(|v| u64_of(v, "output_tokens")).unwrap_or(0);
    let reasoning = u
        .and_then(|v| v.get("output_tokens_details"))
        .and_then(|d| u64_of(d, "reasoning_tokens"))
        .unwrap_or(0);
    UsageDelta {
        input_tokens: Some(total_in.saturating_sub(cached)),
        cache_read_input_tokens: Some(cached),
        cache_creation_input_tokens: Some(0),
        output_tokens: Some(out),
        reasoning_output_tokens: Some(reasoning),
        ..UsageDelta::default()
    }
}

fn extract_stream_error(event: &Value) -> ClaudeError {
    let err = event
        .get("response")
        .and_then(|r| r.get("error"))
        .or_else(|| event.get("error"))
        .unwrap_or(event);
    let kind = match str_of(err, "code")
        .or_else(|| str_of(err, "type"))
        .unwrap_or("api_error")
    {
        "rate_limit_exceeded" => "rate_limit_error",
        "server_error" => "api_error",
        other => other,
    }
    .to_owned();
    let message = non_empty(err, "message").map_or_else(|| err.to_string(), str::to_owned);
    ClaudeError::StreamError { kind, message }
}
