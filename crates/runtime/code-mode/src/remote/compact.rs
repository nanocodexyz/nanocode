use std::{
    borrow::Cow,
    collections::{HashMap, HashSet},
    sync::Arc,
};

use nanocode_sync::Atom;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json, value::RawValue};

use crate::{
    ToolOutput, ToolOutputBody,
    contract::{ToolOutputWire, ToolProcessTraceWire},
    embedded::{
        CodeModeExecution, CodeModeHostError, CodeModeNotification, CodeModeObserver,
        CodeModeUpdate, NestedToolCall,
    },
};

fn error(value: impl std::fmt::Display) -> CodeModeHostError {
    CodeModeHostError::new(value.to_string())
}

fn has_float(value: &Value) -> bool {
    match value {
        Value::Number(n) => n.is_f64(),
        Value::Array(items) => items.iter().any(has_float),
        Value::Object(fields) => fields.values().any(has_float),
        _ => false,
    }
}

fn encodes(text: &str, value: &Value) -> bool {
    let first = text.as_bytes().first().copied();
    let plausible = match value {
        Value::Null => return text == "null",
        Value::Bool(true) => return text == "true",
        Value::Bool(false) => return text == "false",
        Value::Number(_) => matches!(first, Some(b'-' | b'0'..=b'9')),
        Value::String(_) => first == Some(b'"') && text.ends_with('"'),
        Value::Array(_) => first == Some(b'[') && text.ends_with(']'),
        Value::Object(_) => first == Some(b'{') && text.ends_with('}'),
    };
    plausible
        && serde_json::to_string(value).is_ok_and(|e| e == text)
        && (!has_float(value)
            || serde_json::from_str::<Value>(text)
                .and_then(|p| serde_json::to_string(&p))
                .is_ok_and(|e| e == text))
}

#[derive(Deserialize)]
struct OutputField<'a> {
    #[serde(borrow, default)]
    output: Option<Cow<'a, str>>,
}

fn extract_raw_output(raw: &str) -> Option<Cow<'_, str>> {
    raw.starts_with('{')
        .then(|| serde_json::from_str::<OutputField<'_>>(raw).ok()?.output)
        .flatten()
        .filter(|o| !o.is_empty())
}

#[derive(Serialize)]
struct DirectReplyFrame<'a> {
    #[serde(rename = "type")]
    kind: &'static str,
    id: u64,
    result: DirectReplyResult<'a>,
}

#[derive(Serialize)]
enum DirectReplyResult<'a> {
    Ok(DirectOutputPayload<'a>),
}

#[derive(Serialize)]
struct DirectOutputPayload<'a> {
    #[serde(skip_serializing_if = "Option::is_none")]
    output: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    output_prefix: Option<&'a str>,
    success: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    structured_result: Option<DirectRawOrNull<'a>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    metadata: Option<&'a RawValue>,
    #[serde(skip_serializing_if = "Option::is_none")]
    process_trace: Option<&'a ToolProcessTraceWire>,
}

enum DirectRawOrNull<'a> {
    Raw(&'a RawValue),
    Null,
}

impl Serialize for DirectRawOrNull<'_> {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match self {
            Self::Raw(raw) => raw.serialize(serializer),
            Self::Null => serializer.serialize_unit(),
        }
    }
}

pub(crate) enum FastCallEncode {
    Direct(String),
    Fallback(Box<ToolOutput>),
}

pub(crate) fn encode_call_reply_fast(
    id: u64,
    output: ToolOutput,
    max_frame_bytes: usize,
) -> Result<FastCallEncode, CodeModeHostError> {
    if !matches!(output.output, ToolOutputBody::Text(_)) {
        return Ok(FastCallEncode::Fallback(Box::new(output)));
    }
    let wire = output.into_wire().map_err(error)?;
    if let ToolOutputBody::Text(ref text) = wire.output {
        let raw_opt = wire.structured_result.as_deref();
        let null_result = raw_opt
            .is_some_and(|r| r.get() == "null" || serde_json::from_str::<()>(r.get()).is_ok());
        let (mut out_text, mut out_prefix, mut structured) =
            (Some(text.as_str()), None, raw_opt.map(DirectRawOrNull::Raw));
        if null_result && text == "null" {
            out_text = None;
            structured = Some(DirectRawOrNull::Null);
        } else if raw_opt.is_some_and(|r| {
            r.get().starts_with('"')
                && serde_json::from_str::<Cow<'_, str>>(r.get()).is_ok_and(|d| d == text.as_str())
        }) {
            structured = Some(DirectRawOrNull::Null);
        } else if let Some(raw) = raw_opt
            && !null_result
        {
            let raw_str = raw.get();
            if text.as_str() == raw_str
                && (!raw_str.bytes().any(|b| matches!(b, b'.' | b'e' | b'E'))
                    || serde_json::from_str::<Value>(raw_str).is_ok_and(|p| encodes(text, &p)))
            {
                out_text = None;
            } else if let Some(inner) = extract_raw_output(raw_str)
                && let Some(head) = text.strip_suffix(inner.as_ref())
            {
                out_text = None;
                out_prefix = Some(head);
            } else if text.as_bytes().first() == raw_str.as_bytes().first()
                && serde_json::from_str::<Value>(raw_str).is_ok_and(|p| encodes(text, &p))
            {
                out_text = None;
            }
        }
        let encoded = serde_json::to_string(&DirectReplyFrame {
            kind: "reply",
            id,
            result: DirectReplyResult::Ok(DirectOutputPayload {
                output: out_text,
                output_prefix: out_prefix,
                success: wire.success,
                structured_result: structured,
                metadata: wire.metadata.as_deref(),
                process_trace: wire.process_trace.as_ref(),
            }),
        })
        .map_err(error)?;
        if encoded.len() <= max_frame_bytes {
            return Ok(FastCallEncode::Direct(encoded));
        }
    }
    Ok(FastCallEncode::Fallback(Box::new(
        ToolOutput::from_wire(wire).map_err(error)?,
    )))
}

#[derive(Deserialize)]
struct RawOutputWire {
    #[serde(default)]
    output: Option<ToolOutputBody>,
    #[serde(default)]
    output_prefix: Option<String>,
    #[serde(default)]
    output_images: Option<Box<RawValue>>,
    #[serde(default = "default_true")]
    success: bool,
    #[serde(default)]
    structured_result: Option<Box<RawValue>>,
    #[serde(default)]
    metadata: Option<Box<RawValue>>,
    #[serde(default)]
    process_trace: Option<ToolProcessTraceWire>,
}

const fn default_true() -> bool {
    true
}

fn finish_wire(wire: ToolOutputWire, null_result: bool) -> Result<ToolOutput, CodeModeHostError> {
    let out = ToolOutput::from_wire(wire).map_err(error)?;
    Ok(if null_result {
        out.with_structured_result(Value::Null)
    } else {
        out
    })
}

pub fn output_from_raw(raw: &str) -> Result<ToolOutput, CodeModeHostError> {
    let parsed: RawOutputWire = serde_json::from_str(raw).map_err(error)?;
    if parsed.output_images.is_some() {
        return output_from_wire(serde_json::from_str(raw).map_err(error)?);
    }
    let null_result = parsed.output.is_none()
        && parsed.output_prefix.is_none()
        && parsed
            .structured_result
            .as_deref()
            .is_some_and(|r| r.get() == "null");
    let output = match parsed.output {
        Some(body) => body,
        None => {
            if let Some(mut head) = parsed.output_prefix {
                let inner = parsed
                    .structured_result
                    .as_deref()
                    .and_then(|r| extract_raw_output(r.get()))
                    .ok_or_else(|| {
                        error("output_prefix needs a string prefix and a structured result with a string output")
                    })?;
                head.push_str(&inner);
                ToolOutputBody::Text(head)
            } else if let Some(ref structured) = parsed.structured_result {
                ToolOutputBody::Text(structured.get().to_owned())
            } else {
                return Err(error("missing field output"));
            }
        }
    };
    finish_wire(
        ToolOutputWire {
            output,
            success: parsed.success,
            structured_result: parsed.structured_result,
            metadata: parsed.metadata,
            process_trace: parsed.process_trace,
        },
        null_result,
    )
}

fn prefix<'a>(text: &'a str, structured: &Value) -> Option<&'a str> {
    let output = structured
        .get("output")?
        .as_str()
        .filter(|o| !o.is_empty())?;
    text.strip_suffix(output)
}

fn joined(prefix: Value, structured: Option<&Value>) -> Result<String, CodeModeHostError> {
    match (prefix, structured.and_then(|s| s.get("output")?.as_str())) {
        (Value::String(mut text), Some(output)) => {
            text.push_str(output);
            Ok(text)
        }
        _ => Err(error(
            "output_prefix needs a string prefix and a structured result with a string output",
        )),
    }
}

pub fn encode_output(output: ToolOutput) -> Result<Value, CodeModeHostError> {
    let wire = output.into_wire().map_err(error)?;
    let null_result = wire
        .structured_result
        .as_deref()
        .is_some_and(|r| serde_json::from_str::<()>(r.get()).is_ok());
    let mut value = serde_json::to_value(wire).map_err(error)?;
    if let Some(fields) = value.as_object_mut() {
        if null_result
            && fields
                .get("output")
                .and_then(Value::as_str)
                .is_some_and(|t| encodes(t, &Value::Null))
        {
            fields.remove("output");
        } else if fields.get("structured_result") == fields.get("output") {
            fields.insert("structured_result".into(), Value::Null);
        } else if fields.get("output").is_some_and(Value::is_array) {
            share_images(fields);
        } else if let (Some(Value::String(text)), Some(structured)) =
            (fields.get("output"), fields.get("structured_result"))
            && !structured.is_null()
        {
            if encodes(text, structured) {
                fields.remove("output");
            } else if let Some(head) = prefix(text, structured).map(str::to_owned) {
                fields.remove("output");
                fields.insert("output_prefix".into(), Value::String(head));
            }
        }
    }
    Ok(value)
}

fn image_urls(output: Option<&Value>) -> Vec<&str> {
    output
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .map(|item| {
            item.get("image_url")
                .and_then(Value::as_str)
                .unwrap_or_default()
        })
        .collect()
}

fn shared_paths(value: &mut Value, urls: &[&str], path: &str, shared: &mut Map<String, Value>) {
    match value {
        Value::String(text) => {
            if let Some(index) = urls.iter().position(|u| !u.is_empty() && u == text) {
                shared.insert(path.to_owned(), json!(index));
                *value = Value::Null;
            }
        }
        Value::Array(items) => {
            for (i, item) in items.iter_mut().enumerate() {
                shared_paths(item, urls, &format!("{path}/{i}"), shared);
            }
        }
        Value::Object(fields) => {
            for (key, item) in fields.iter_mut() {
                let token = key.replace('~', "~0").replace('/', "~1");
                shared_paths(item, urls, &format!("{path}/{token}"), shared);
            }
        }
        _ => {}
    }
}

fn share_images(fields: &mut Map<String, Value>) {
    let Some(mut structured) = fields.remove("structured_result") else {
        return;
    };
    let mut shared = Map::new();
    shared_paths(
        &mut structured,
        &image_urls(fields.get("output")),
        "",
        &mut shared,
    );
    fields.insert("structured_result".into(), structured);
    if !shared.is_empty() {
        fields.insert("output_images".into(), Value::Object(shared));
    }
}

fn restore_images(fields: &mut Map<String, Value>) -> Result<(), CodeModeHostError> {
    let Some(shared) = fields.remove("output_images") else {
        return Ok(());
    };
    let Value::Object(shared) = shared else {
        return Err(error(
            "output_images must map JSON pointers to output indexes",
        ));
    };
    let urls: Vec<String> = image_urls(fields.get("output"))
        .into_iter()
        .map(str::to_owned)
        .collect();
    let structured = fields
        .get_mut("structured_result")
        .ok_or_else(|| error("output_images needs a structured result"))?;
    for (pointer, index) in shared {
        let url = index
            .as_u64()
            .and_then(|i| urls.get(usize::try_from(i).ok()?))
            .filter(|u| !u.is_empty())
            .ok_or_else(|| error(format!("output_images names no output image for {pointer}")))?;
        let slot = if pointer.is_empty() {
            Some(&mut *structured)
        } else {
            structured.pointer_mut(&pointer)
        };
        *slot.ok_or_else(|| error(format!("output_images names a missing path {pointer}")))? =
            Value::String(url.clone());
    }
    Ok(())
}

pub fn output_from_wire(mut value: Value) -> Result<ToolOutput, CodeModeHostError> {
    let Some(fields) = value.as_object_mut() else {
        return ToolOutput::from_wire(serde_json::from_value(value).map_err(error)?).map_err(error);
    };
    let null_result = !fields.contains_key("output")
        && !fields.contains_key("output_prefix")
        && fields.get("structured_result").is_some_and(Value::is_null);
    restore_images(fields)?;
    let structured_val = fields.remove("structured_result");
    let to_raw = |v: &Value| serde_json::value::to_raw_value(v).map_err(error);
    let (output, structured_raw) = if let Some(out_val) = fields.remove("output") {
        let body = match out_val {
            Value::String(text) => ToolOutputBody::Text(text),
            other => serde_json::from_value(other).map_err(error)?,
        };
        let raw = structured_val
            .filter(|v| !v.is_null())
            .as_ref()
            .map(to_raw)
            .transpose()?;
        (body, raw)
    } else if let Some(head) = fields.remove("output_prefix") {
        let text = joined(head, structured_val.as_ref())?;
        let raw = structured_val.as_ref().map(to_raw).transpose()?;
        (ToolOutputBody::Text(text), raw)
    } else if let Some(val) = structured_val {
        let text = serde_json::to_string(&val).map_err(error)?;
        let raw = RawValue::from_string(text.clone()).map_err(error)?;
        (ToolOutputBody::Text(text), Some(raw))
    } else {
        return Err(error("missing field output"));
    };
    let success = match fields.remove("success") {
        Some(Value::Bool(flag)) => flag,
        Some(other) => serde_json::from_value(other).map_err(error)?,
        None => true,
    };
    let metadata = fields.remove("metadata").as_ref().map(to_raw).transpose()?;
    let process_trace = fields
        .remove("process_trace")
        .filter(|v| !v.is_null())
        .map(|v| serde_json::from_value(v).map_err(error))
        .transpose()?;
    finish_wire(
        ToolOutputWire {
            output,
            success,
            structured_result: structured_raw,
            metadata,
            process_trace,
        },
        null_result,
    )
}

#[must_use]
pub fn answer_key(session_id: &str, call_id: &str) -> String {
    format!("{session_id}\u{0}{call_id}")
}

#[must_use]
pub fn asked_key(call_id: &str) -> String {
    format!("{call_id}\u{0}input")
}

#[derive(Default)]
pub struct Answers(Atom<nanocode_sync::Map<String, Arc<Value>>>);

impl Answers {
    pub fn record(&self, key: String, output: &ToolOutput) {
        self.keep(
            key,
            json!({
                "output": output.output,
                "structured_result": output.structured_result(),
                "metadata": output.metadata,
            }),
        );
    }

    pub fn keep(&self, key: String, value: Value) {
        let value = Arc::new(value);
        self.0.update(|answers| {
            answers.insert(key.clone(), Arc::clone(&value));
        });
    }

    fn take(&self, key: &str) -> Option<Arc<Value>> {
        self.0.try_update(|answers| answers.remove(key))
    }

    pub fn forget(&self, prefix: &str) {
        self.0.try_update(|answers| {
            let before = answers.len();
            answers.retain(|key, _| !key.starts_with(prefix));
            (answers.len() != before).then_some(())
        });
    }
}

#[derive(Default)]
pub struct SentCalls {
    answers: Option<Arc<Answers>>,
    asks: Option<Arc<Answers>>,
    started: HashSet<String>,
    completed: HashSet<String>,
    epoch: u64,
}

fn body_value(body: &ToolOutputBody) -> Value {
    match body {
        ToolOutputBody::Text(text) => Value::String(text.clone()),
        other => serde_json::to_value(other).unwrap_or(Value::Null),
    }
}

impl SentCalls {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    #[must_use]
    pub fn answers(mut self, answers: Option<Arc<Answers>>) -> Self {
        self.answers = answers;
        self
    }

    #[must_use]
    pub fn asks(mut self, asks: Option<Arc<Answers>>) -> Self {
        self.asks = asks;
        self
    }

    #[must_use]
    pub fn update(&self, update: &CodeModeUpdate<'_>) -> Value {
        match update {
            CodeModeUpdate::NestedCallStarted {
                call_id,
                name,
                input,
            } => {
                if self
                    .asks
                    .as_ref()
                    .and_then(|asks| asks.take(&asked_key(call_id)))
                    .is_some_and(|asked| *asked == **input)
                {
                    json!({"call_id": call_id, "name": name, "asked": true})
                } else {
                    json!({"call_id": call_id, "name": name, "input": input})
                }
            }
            CodeModeUpdate::NestedCallCompleted(call) => json!({"completed": self.call(call)}),
            CodeModeUpdate::Notification(n) => json!({"notification": n}),
        }
    }

    pub fn rebase(&mut self, epoch: u64) {
        if self.epoch != epoch {
            self.epoch = epoch;
            self.started.clear();
            self.completed.clear();
        }
    }

    pub fn sent(&mut self, update: &CodeModeUpdate<'_>) {
        match update {
            CodeModeUpdate::NestedCallStarted { call_id, .. } => {
                self.started.insert((*call_id).to_owned());
            }
            CodeModeUpdate::NestedCallCompleted(call) => {
                self.completed.insert(call.call_id.clone());
            }
            CodeModeUpdate::Notification(_) => {}
        }
    }

    #[must_use]
    pub fn execution(&self, execution: CodeModeExecution) -> Value {
        self.encode(&execution)
    }

    #[must_use]
    pub fn encode(&self, execution: &CodeModeExecution) -> Value {
        let calls: Vec<_> = execution
            .nested_calls
            .iter()
            .map(|call| {
                if self.completed.contains(&call.call_id) {
                    json!({"call_id": call.call_id, "delivered": true})
                } else {
                    self.call(call)
                }
            })
            .collect();
        json!({
            "cell": execution.cell,
            "output": execution.output,
            "success": execution.success,
            "nested_calls": calls,
            "notifications": execution.notifications,
        })
    }

    fn call(&self, call: &NestedToolCall) -> Value {
        if let Some(asks) = &self.asks {
            asks.take(&asked_key(&call.call_id));
        }
        let mut fields = Map::new();
        fields.insert("call_id".into(), Value::String(call.call_id.clone()));
        fields.insert("name".into(), Value::String(call.name.clone()));
        fields.insert("success".into(), Value::Bool(call.success));
        fields.insert("started_after_ns".into(), json!(call.started_after_ns));
        fields.insert("duration_ns".into(), json!(call.duration_ns));
        if !self.started.contains(&call.call_id) {
            fields.insert("input".into(), call.input.clone());
        }
        let metadata = call
            .metadata
            .as_ref()
            .and_then(|m| serde_json::to_value(m).ok())
            .unwrap_or(Value::Null);
        let output_eq = |body: &ToolOutputBody, val: &Value| match (body, val) {
            (ToolOutputBody::Text(t), Value::String(s)) => t == s,
            (ToolOutputBody::Text(_), _) => false,
            _ => body_value(body) == *val,
        };
        if let Some(answer) = self.answers.as_ref().and_then(|a| a.take(&call.call_id))
            && answer
                .get("output")
                .is_some_and(|o| output_eq(&call.output, o))
            && answer.get("structured_result") == Some(&call.structured_result)
            && answer.get("metadata") == Some(&metadata)
        {
            fields.insert("answered".into(), Value::Bool(true));
            return Value::Object(fields);
        }
        if output_eq(&call.output, &call.structured_result) {
            fields.insert("output".into(), body_value(&call.output));
        } else if matches!(&call.output, ToolOutputBody::Text(t) if encodes(t, &call.structured_result))
        {
            fields.insert("structured_result".into(), call.structured_result.clone());
        } else if let ToolOutputBody::Text(t) = &call.output
            && let Some(head) = prefix(t, &call.structured_result)
        {
            fields.insert("output_prefix".into(), Value::String(head.to_owned()));
            fields.insert("structured_result".into(), call.structured_result.clone());
        } else {
            fields.insert("output".into(), body_value(&call.output));
            fields.insert("structured_result".into(), call.structured_result.clone());
            share_images(&mut fields);
        }
        fields.insert("metadata".into(), metadata);
        Value::Object(fields)
    }
}

#[derive(Default)]
pub struct ReceivedCalls {
    started: HashMap<String, Value>,
    completed: HashMap<String, Value>,
    answers: Option<(Arc<Answers>, String)>,
}

fn call_id(fields: &Map<String, Value>) -> String {
    fields
        .get("call_id")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned()
}

fn expand_result(fields: &mut Map<String, Value>) -> Result<(), CodeModeHostError> {
    restore_images(fields)?;
    if let Some(head) = fields.remove("output_prefix") {
        let text = joined(head, fields.get("structured_result"))?;
        fields.insert("output".into(), Value::String(text));
        return Ok(());
    }
    match (fields.get("output"), fields.get("structured_result")) {
        (Some(_), Some(_)) => {}
        (Some(output), None) => {
            fields.insert("structured_result".into(), output.clone());
        }
        (None, Some(structured)) => {
            fields.insert(
                "output".into(),
                Value::String(serde_json::to_string(structured).map_err(error)?),
            );
        }
        (None, None) => {
            return Err(error(
                "nested call omits both its output and its structured result",
            ));
        }
    }
    Ok(())
}

impl ReceivedCalls {
    #[must_use]
    pub fn answered(mut self, answers: Arc<Answers>, session_id: impl Into<String>) -> Self {
        self.answers = Some((answers, session_id.into()));
        self
    }

    fn asked(&self, call_id: &str) -> Option<Arc<Value>> {
        self.answers
            .as_ref()
            .and_then(|(a, sid)| a.take(&answer_key(sid, &asked_key(call_id))))
    }

    fn expand(&mut self, call: &mut Value) -> Result<(), CodeModeHostError> {
        let Some(fields) = call.as_object_mut() else {
            return Ok(());
        };
        let id = call_id(fields);
        self.asked(&id);
        if fields.remove("answered").is_some() {
            let answer = self
                .answers
                .as_ref()
                .and_then(|(a, sid)| a.take(&answer_key(sid, &id)))
                .ok_or_else(|| {
                    error(format!(
                        "nested call {id} omits a callback result that this brain did not record"
                    ))
                })?;
            if let Value::Object(answer) = Arc::unwrap_or_clone(answer) {
                fields.extend(answer);
            }
        }
        if !fields.contains_key("input") {
            let input = self.started.remove(&id).ok_or_else(|| {
                error(format!(
                    "nested call {id} omits an input that no start update carried"
                ))
            })?;
            fields.insert("input".into(), input);
        }
        expand_result(fields)
    }

    pub fn deliver<'o>(
        &mut self,
        observer: Option<&mut (dyn CodeModeObserver + 'o)>,
        mut update: Value,
    ) -> Result<(), CodeModeHostError> {
        if update.get("await_ms").is_some() {
            return Ok(());
        }
        if let Some(call) = update.get_mut("completed") {
            self.expand(call)?;
            if let Some(observer) = observer {
                let parsed: NestedToolCall =
                    serde_json::from_value(update["completed"].clone()).map_err(error)?;
                observer.update(CodeModeUpdate::NestedCallCompleted(&parsed));
            }
            if let Some(Value::Object(fields)) =
                update.as_object_mut().and_then(|u| u.remove("completed"))
            {
                self.completed
                    .insert(call_id(&fields), Value::Object(fields));
            }
            return Ok(());
        }
        if let Some(notification) = update.get("notification") {
            if let Some(observer) = observer {
                let n: CodeModeNotification =
                    serde_json::from_value(notification.clone()).map_err(error)?;
                observer.update(CodeModeUpdate::Notification(&n));
            }
            return Ok(());
        }
        let cid = update["call_id"]
            .as_str()
            .ok_or_else(|| error("missing update call_id"))?
            .to_owned();
        let asked = self.asked(&cid);
        if let Some(fields) = update.as_object_mut()
            && fields.remove("asked").is_some()
        {
            let input = asked.ok_or_else(|| {
                error(format!(
                    "nested call {cid} omits an input that no callback carried"
                ))
            })?;
            fields.insert("input".into(), Arc::unwrap_or_clone(input));
        }
        let name = update["name"]
            .as_str()
            .ok_or_else(|| error("missing update name"))?;
        if let Some(observer) = observer {
            observer.update(CodeModeUpdate::NestedCallStarted {
                call_id: &cid,
                name,
                input: &update["input"],
            });
        }
        if let Some(input) = update.get_mut("input") {
            self.started.insert(cid, input.take());
        }
        Ok(())
    }

    pub fn execution(&mut self, execution: &mut Value) -> Result<(), CodeModeHostError> {
        let Some(Value::Array(calls)) = execution.get_mut("nested_calls") else {
            return Ok(());
        };
        for call in calls {
            if call.get("delivered").and_then(Value::as_bool) == Some(true) {
                let id = call.as_object().map(call_id).unwrap_or_default();
                *call = self.completed.remove(&id).ok_or_else(|| {
                    error(format!(
                        "remote reply references nested call {id}, which no update carried"
                    ))
                })?;
            } else {
                self.expand(call)?;
            }
        }
        Ok(())
    }
}
