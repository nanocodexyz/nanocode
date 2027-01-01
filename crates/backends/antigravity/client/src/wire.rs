use nanocode_bytes::Bytes;
use nanocode_http::layer::{self, BodyChunks, BodySource, RequestBody};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::io::{self, Write};
use std::sync::Arc;

#[derive(Clone, Debug, PartialEq)]
pub enum Json {
    Null,
    Bool(bool),
    Number(serde_json::Number),
    Str(String),
    Raw(String),
    Array(Vec<Self>),
    Object(Vec<(String, Self)>),
}

impl Json {
    pub fn object<K: Into<String>>(fields: impl IntoIterator<Item = (K, Self)>) -> Self {
        Self::Object(fields.into_iter().map(|(k, v)| (k.into(), v)).collect())
    }

    pub fn str(text: impl Into<String>) -> Self {
        Self::Str(text.into())
    }

    pub fn int(number: i64) -> Self {
        Self::Number(number.into())
    }

    pub fn sorted(value: &Value) -> Self {
        match value {
            Value::Null => Self::Null,
            Value::Bool(b) => Self::Bool(*b),
            Value::Number(n) => Self::Number(n.clone()),
            Value::String(s) => Self::Str(s.clone()),
            Value::Array(items) => Self::Array(items.iter().map(Self::sorted).collect()),
            Value::Object(map) => {
                let mut fields: Vec<_> = map
                    .iter()
                    .map(|(k, v)| (k.clone(), Self::sorted(v)))
                    .collect();
                fields.sort_by(|a, b| a.0.cmp(&b.0));
                Self::Object(fields)
            }
        }
    }

    pub fn encode(&self) -> String {
        let mut out = String::new();
        self.write(&mut out);
        out
    }

    pub fn write(&self, out: &mut String) {
        let mut buf = Vec::new();
        let _ = self.write_to(&mut buf);
        if let Ok(s) = String::from_utf8(buf) {
            out.push_str(&s);
        }
    }

    fn write_to<W: Write>(&self, out: &mut W) -> io::Result<()> {
        match self {
            Self::Null => out.write_all(b"null"),
            Self::Bool(b) => out.write_all(if *b { b"true" } else { b"false" }),
            Self::Number(n) => write!(out, "{n}"),
            Self::Str(s) => serde_json::to_writer(out, s).map_err(io::Error::from),
            Self::Raw(raw) => out.write_all(raw.as_bytes()),
            Self::Array(items) => {
                out.write_all(b"[")?;
                for (i, v) in items.iter().enumerate() {
                    if i > 0 {
                        out.write_all(b", ")?;
                    }
                    v.write_to(out)?;
                }
                out.write_all(b"]")
            }
            Self::Object(fields) => {
                out.write_all(b"{")?;
                for (i, (k, v)) in fields.iter().enumerate() {
                    if i > 0 {
                        out.write_all(b", ")?;
                    }
                    serde_json::to_writer(&mut *out, k).map_err(io::Error::from)?;
                    out.write_all(b":")?;
                    v.write_to(out)?;
                }
                out.write_all(b"}")
            }
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Content {
    pub role: String,
    pub parts: Arc<Vec<Part>>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct InlineData {
    pub mime_type: String,
    pub data: String,
}

impl InlineData {
    pub fn from_data_url(url: &str) -> Option<Self> {
        let rest = url
            .get(..5)
            .filter(|s| s.eq_ignore_ascii_case("data:"))
            .map(|_| &url[5..])?;
        let (header, data) = rest.split_once(',')?;
        let mut params = header.split(';');
        let mime = params.next()?.trim();
        if mime.is_empty()
            || !params.any(|p| p.trim().eq_ignore_ascii_case("base64"))
            || data.is_empty()
        {
            return None;
        }
        Some(Self {
            mime_type: mime.to_ascii_lowercase(),
            data: data.to_owned(),
        })
    }
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct Part {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub text: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub inline_data: Option<InlineData>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub thought: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub function_call: Option<FunctionCall>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub function_response: Option<FunctionResponse>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub thought_signature: Option<String>,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct FunctionCall {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
    pub name: String,
    #[serde(default)]
    pub args: Value,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct FunctionResponse {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
    pub name: String,
    pub response: Value,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub parts: Vec<Part>,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct Usage {
    pub prompt_token_count: u64,
    pub candidates_token_count: u64,
    pub cached_content_token_count: u64,
    pub thoughts_token_count: u64,
    pub total_token_count: u64,
}

#[derive(Clone, Debug, Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct GenerateResponse {
    pub candidates: Vec<Candidate>,
    pub usage_metadata: Option<Usage>,
    pub model_version: Option<String>,
    pub prompt_feedback: Option<Value>,
}

#[derive(Clone, Debug, Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct Candidate {
    pub content: Option<Content>,
    pub finish_reason: Option<String>,
    pub grounding_metadata: Option<Value>,
}

#[derive(Clone, Debug, Default)]
pub struct Reply {
    pub parts: Vec<Part>,
    pub usage: Usage,
    pub finish_reason: Option<String>,
    pub model_version: Option<String>,
    pub grounding: Option<Value>,
}

fn named_json(id: Option<&str>, name: &str, key: &str, val: &Value, parts: &[Part]) -> Json {
    let mut f = Vec::new();
    if let Some(id) = id {
        f.push(("id".to_owned(), Json::str(id)));
    }
    f.push(("name".to_owned(), Json::str(name)));
    f.push((key.to_owned(), Json::sorted(val)));
    if !parts.is_empty() {
        f.push((
            "parts".to_owned(),
            Json::Array(parts.iter().map(Part::to_json).collect()),
        ));
    }
    Json::Object(f)
}

impl Part {
    pub fn text(text: impl Into<String>) -> Self {
        Self {
            text: Some(text.into()),
            ..Self::default()
        }
    }

    pub fn inline_data(mime_type: impl Into<String>, data: impl Into<String>) -> Self {
        let inline_data = Some(InlineData {
            mime_type: mime_type.into(),
            data: data.into(),
        });
        Self {
            inline_data,
            ..Self::default()
        }
    }

    pub fn response(name: impl Into<String>, key: &str, body: impl Into<String>) -> Self {
        Self::response_with_parts(name, key, body, Vec::new())
    }

    pub fn response_with_parts(
        name: impl Into<String>,
        key: &str,
        body: impl Into<String>,
        parts: Vec<Self>,
    ) -> Self {
        let response = serde_json::json!({ key: body.into() });
        let fr = FunctionResponse {
            id: None,
            name: name.into(),
            response,
            parts,
        };
        Self {
            function_response: Some(fr),
            ..Self::default()
        }
    }

    pub fn is_thought(&self) -> bool {
        self.thought == Some(true)
    }

    pub fn to_json(&self) -> Json {
        let mut f = Vec::new();
        if let Some(t) = &self.text {
            f.push(("text".into(), Json::str(t)));
        }
        if let Some(d) = &self.inline_data {
            let obj = Json::object([
                ("mimeType", Json::str(&d.mime_type)),
                ("data", Json::str(&d.data)),
            ]);
            f.push(("inlineData".into(), obj));
        }
        if let Some(c) = &self.function_call {
            f.push((
                "functionCall".into(),
                named_json(c.id.as_deref(), &c.name, "args", &c.args, &[]),
            ));
        }
        if let Some(r) = &self.function_response {
            f.push((
                "functionResponse".into(),
                named_json(r.id.as_deref(), &r.name, "response", &r.response, &r.parts),
            ));
        }
        if let Some(t) = self.thought {
            f.push(("thought".into(), Json::Bool(t)));
        }
        if let Some(s) = &self.thought_signature {
            f.push(("thoughtSignature".into(), Json::str(s)));
        }
        Json::Object(f)
    }

    pub fn write_json<W: Write>(&self, out: &mut W) -> io::Result<()> {
        self.to_json().write_to(out)
    }
}

impl Content {
    pub fn user(parts: Vec<Part>) -> Self {
        Self {
            role: "user".to_owned(),
            parts: Arc::new(parts),
        }
    }

    pub fn model(parts: Vec<Part>) -> Self {
        Self {
            role: "model".to_owned(),
            parts: Arc::new(parts),
        }
    }

    pub fn to_json(&self) -> Json {
        let parts = Json::Array(self.parts.iter().map(Part::to_json).collect());
        Json::object([("role", Json::str(&self.role)), ("parts", parts)])
    }

    pub fn write_json<W: Write>(&self, out: &mut W) -> io::Result<()> {
        self.to_json().write_to(out)
    }

    pub fn into_parts(self) -> Vec<Part> {
        Arc::unwrap_or_clone(self.parts)
    }

    pub fn parts_mut(&mut self) -> &mut Vec<Part> {
        Arc::make_mut(&mut self.parts)
    }

    pub fn calls(&self) -> impl Iterator<Item = &FunctionCall> {
        self.parts.iter().filter_map(|p| p.function_call.as_ref())
    }
}

pub fn merge_parts(chunks: Vec<Part>) -> Vec<Part> {
    let plain = |p: &Part| {
        p.function_call.is_none()
            && p.function_response.is_none()
            && p.inline_data.is_none()
            && p.text.is_some()
    };
    let mut out: Vec<Part> = Vec::new();
    for c in chunks {
        if let Some(last) = out.last_mut()
            && last.thought_signature.is_none()
        {
            if plain(&c) && plain(last) && last.is_thought() == c.is_thought() {
                if let (Some(t), Some(m)) = (last.text.as_mut(), c.text.as_ref()) {
                    t.push_str(m);
                }
                if c.thought_signature.is_some() {
                    last.thought_signature = c.thought_signature;
                }
                continue;
            }
            if c.text.as_deref().is_none_or(str::is_empty)
                && c.function_call.is_none()
                && c.inline_data.is_none()
                && c.thought_signature.is_some()
            {
                last.thought_signature = c.thought_signature;
                continue;
            }
        }
        out.push(c);
    }
    out
}

const CONTENTS_OPEN: &str = "{\"contents\":[";
const SEP: &[u8] = b", ";

#[derive(Clone)]
pub struct ContentsBody {
    head: String,
    contents: Arc<Vec<Content>>,
    extra: Option<Content>,
    tail: String,
}

impl ContentsBody {
    pub fn new(contents: Arc<Vec<Content>>, extra: Option<Content>, tail: String) -> Self {
        assert!(tail.starts_with(']') && tail.ends_with('}'));
        Self {
            head: CONTENTS_OPEN.to_owned(),
            contents,
            extra,
            tail,
        }
    }

    pub(crate) fn settings(&self) -> Result<Value, serde_json::Error> {
        serde_json::from_str(&format!("{CONTENTS_OPEN}{}", self.tail))
    }

    pub(crate) fn wrapped(mut self, prefix: &str, field: &str, suffix: &str) -> Self {
        assert!(self.tail.ends_with('}'));
        self.head.insert_str(0, prefix);
        self.tail.pop();
        self.tail.push_str(field);
        self.tail.push('}');
        self.tail.push_str(suffix);
        self
    }

    fn chunk_count(&self) -> usize {
        (self.contents.len() + usize::from(self.extra.is_some())).max(1)
    }

    fn write_chunk<W: Write>(&self, index: usize, count: usize, out: &mut W) -> io::Result<()> {
        out.write_all(if index == 0 {
            self.head.as_bytes()
        } else {
            SEP
        })?;
        let item = self.contents.get(index).or_else(|| {
            (index == self.contents.len())
                .then_some(self.extra.as_ref())
                .flatten()
        });
        if let Some(c) = item {
            c.write_json(out)?;
        }
        if index + 1 == count {
            out.write_all(self.tail.as_bytes())?;
        }
        Ok(())
    }

    fn write<W: Write>(&self, out: &mut W) -> io::Result<()> {
        let count = self.chunk_count();
        for i in 0..count {
            self.write_chunk(i, count, out)?;
        }
        Ok(())
    }

    pub fn length(&self) -> io::Result<u64> {
        struct Measure(u64);
        impl Write for Measure {
            fn write(&mut self, b: &[u8]) -> io::Result<usize> {
                self.0 += b.len() as u64;
                Ok(b.len())
            }
            fn flush(&mut self) -> io::Result<()> {
                Ok(())
            }
        }
        let mut m = Measure(0);
        self.write(&mut m)?;
        Ok(m.0)
    }

    pub fn encode(&self) -> io::Result<String> {
        let mut out = Vec::new();
        self.write(&mut out)?;
        assert!(out.starts_with(self.head.as_bytes()) && out.ends_with(self.tail.as_bytes()));
        String::from_utf8(out).map_err(io::Error::other)
    }

    pub fn into_request_body(self, stream: bool) -> io::Result<RequestBody> {
        if !stream {
            return self.encode().map(RequestBody::from);
        }
        let len = self.length()?;
        Ok(RequestBody::source(Source(Arc::new(self), len)))
    }
}

struct Source(Arc<ContentsBody>, u64);

impl BodySource for Source {
    fn length(&self) -> u64 {
        self.1
    }

    fn open(&self) -> BodyChunks {
        let (body, length) = (Arc::clone(&self.0), self.1);
        let (mut next, mut written) = (Some(0usize), 0u64);
        let count = body.chunk_count();
        Box::pin(nanocode_sync::stream::iter(std::iter::from_fn(move || {
            let index = next?;
            if index >= count {
                next = None;
                assert_eq!(written, length);
                return None;
            }
            let mut out = Vec::new();
            if let Err(e) = body.write_chunk(index, count, &mut out) {
                next = None;
                return Some(Err(layer::Error::new(format!(
                    "encode a Gemini request: {e}"
                ))));
            }
            next = Some(index + 1);
            written += out.len() as u64;
            assert!(written <= length);
            Some(Ok(Bytes::from(out)))
        })))
    }
}

#[derive(Default)]
pub struct SseDecoder {
    pending: Vec<u8>,
    data: String,
    has_data: bool,
}

impl SseDecoder {
    pub fn push(&mut self, bytes: &[u8]) -> Vec<String> {
        self.pending.extend_from_slice(bytes);
        let mut events = Vec::new();
        while let Some(end) = self.pending.iter().position(|b| *b == b'\n') {
            let mut line: Vec<u8> = self.pending.drain(..=end).collect();
            line.pop();
            if line.last() == Some(&b'\r') {
                line.pop();
            }
            self.line(&String::from_utf8_lossy(&line), &mut events);
        }
        events
    }

    pub fn finish(&mut self) -> Vec<String> {
        let mut events = Vec::new();
        if !self.pending.is_empty() {
            let line = String::from_utf8_lossy(&std::mem::take(&mut self.pending)).into_owned();
            self.line(line.trim_end_matches('\r'), &mut events);
        }
        self.line("", &mut events);
        events
    }

    fn line(&mut self, line: &str, events: &mut Vec<String>) {
        if line.is_empty() {
            if std::mem::take(&mut self.has_data) {
                events.push(std::mem::take(&mut self.data));
            }
        } else if let Some(rest) = line.strip_prefix("data:") {
            if self.has_data {
                self.data.push('\n');
            }
            self.data.push_str(rest.strip_prefix(' ').unwrap_or(rest));
            self.has_data = true;
        }
    }
}
