use std::{borrow::Cow, collections::BTreeMap};

use nanocode_gatelog::{Block, Status};
use nanocode_gates::{Decided, Extract, Extracted, Intended, Messages, Summarized, Used};
use nanocode_tool_host::{ToolOutput, contract::ToolOutputWire};
use serde::{Deserialize, de::IgnoredAny};
use serde_json::{Value, json, value::RawValue};

use crate::ToolResultContent;

const SESSION: [&str; 2] = ["template", "rendering"];
const COMPACTION: [&str; 2] = ["compacting", "compacted"];

pub struct ClaudeExtract {
    messages: Messages,
}

impl ClaudeExtract {
    #[must_use]
    pub const fn new(tools: Vec<String>) -> Self {
        Self {
            messages: Messages::new(tools),
        }
    }
}

#[derive(Deserialize)]
#[serde(untagged)]
enum Tagged {
    Unit(String),
    Variant(BTreeMap<String, IgnoredAny>),
}

#[derive(Deserialize)]
struct StatusOnly {
    success: bool,
}

#[derive(Deserialize)]
struct CompactingBody {
    retained: u32,
}

#[derive(Deserialize)]
struct CompactingDecision {
    compacting: CompactingBody,
}

fn decided_tag(tag: &str, raw: &str) -> Decided {
    if SESSION.contains(&tag) {
        Decided::Template
    } else if tag == "compacted"
        || (tag == "compacting"
            && serde_json::from_str::<CompactingDecision>(raw)
                .is_ok_and(|d| d.compacting.retained == 0))
    {
        Decided::Compaction
    } else {
        Decided::Turn
    }
}

fn status_of(success: bool) -> Status {
    if success { Status::Ok } else { Status::Error }
}

fn result_status(raw: &str) -> Result<Status, String> {
    if raw.ends_with(r#","success":true}"#) || raw == r#"{"success":true}"# {
        return Ok(Status::Ok);
    }
    if raw.ends_with(r#","success":false}"#) || raw == r#"{"success":false}"# {
        return Ok(Status::Error);
    }
    serde_json::from_str::<StatusOnly>(raw)
        .map(|w| status_of(w.success))
        .map_err(|e| e.to_string())
}

fn to_raw_output(
    content: &ToolResultContent,
    is_error: bool,
    metadata: Option<&Value>,
) -> Result<Box<RawValue>, String> {
    let wire = super::tool_output(content, is_error, metadata).map_err(|e| e.to_string())?;
    serde_json::value::to_raw_value(&wire).map_err(|e| e.to_string())
}

fn written(output: ToolOutput) -> Result<Box<RawValue>, String> {
    let reply = crate::claude_tools::tool_reply(output)?;
    to_raw_output(&reply.content, reply.is_error, reply.metadata.as_ref())
}

fn viewed(status: Status, file: &str) -> Result<Box<RawValue>, String> {
    let numbered = file
        .split('\n')
        .enumerate()
        .map(|(i, line)| format!("{}\t{line}", i + 1))
        .collect::<Vec<_>>()
        .join("\n");
    to_raw_output(
        &ToolResultContent::Text(numbered),
        status == Status::Error,
        None,
    )
}

fn unnumbered(text: &str) -> Option<String> {
    text.split('\n')
        .enumerate()
        .map(|(i, line)| {
            let (n, rest) = line.split_once('\t')?;
            (n.parse::<usize>().ok()? == i + 1).then_some(rest)
        })
        .collect::<Option<Vec<_>>>()
        .map(|lines| lines.join("\n"))
}

impl Extract for ClaudeExtract {
    fn blocks(&self, response: &RawValue) -> Result<Extracted, String> {
        self.messages.blocks(response)
    }

    fn response(&self, blocks: &[Block]) -> Result<Box<RawValue>, String> {
        self.messages.response(blocks)
    }

    fn intended(&self, blocks: &[Block], block: usize) -> Option<Intended> {
        self.messages.intended(blocks, block)
    }

    fn native(&self, blocks: &[Block], block: usize) -> Option<Used> {
        self.messages.native(blocks, block)
    }

    fn tools(&self) -> Option<&[String]> {
        self.messages.tools()
    }

    fn unlisted(&self, id: &str, tool: &str, input: &[u8]) -> Result<Block, String> {
        self.messages.unlisted(id, tool, input)
    }

    fn unlisted_arguments(&self, native: &[u8]) -> Result<Vec<u8>, String> {
        self.messages.unlisted_arguments(native)
    }

    fn result(&self, output: &RawValue) -> Result<(Status, Vec<u8>), String> {
        Ok((
            result_status(output.get())?,
            output.get().as_bytes().to_vec(),
        ))
    }

    fn result_bytes<'a>(&self, output: &'a RawValue) -> Result<(Status, Cow<'a, [u8]>), String> {
        Ok((
            result_status(output.get())?,
            Cow::Borrowed(output.get().as_bytes()),
        ))
    }

    fn content(&self, output: &RawValue) -> Option<(Status, Vec<u8>)> {
        let raw = output.get();
        if raw.starts_with(r#"{"output":""#) {
            if !raw.starts_with(r#"{"output":"1\t"#) {
                return None;
            }
        } else if !raw.contains(r#""output":"1\t"#) {
            return None;
        }
        let wire: ToolOutputWire = serde_json::from_str(raw).ok()?;
        let status = status_of(wire.success);
        let reply = crate::claude_tools::tool_reply(ToolOutput::from_wire(wire).ok()?).ok()?;
        let ToolResultContent::Text(text) = &reply.content else {
            return None;
        };
        let file = unnumbered(text)?;
        (viewed(status, &file).ok()?.get() == raw).then(|| (status, file.into_bytes()))
    }

    fn contained(&self, status: Status, bytes: &[u8]) -> Result<Box<RawValue>, String> {
        viewed(
            status,
            std::str::from_utf8(bytes).map_err(|e| e.to_string())?,
        )
    }

    fn recovered(&self, output: &ToolOutput) -> Option<Box<RawValue>> {
        let structured = serde_json::value::to_raw_value(&output.structured_result()).ok()?;
        let owned = ToolOutput::from_wire(ToolOutputWire {
            output: output.output.clone(),
            success: output.success,
            structured_result: Some(structured),
            metadata: output.metadata.clone(),
            process_trace: output.process_trace().copied().map(Into::into),
        })
        .ok()?;
        written(owned).ok()
    }

    fn failed(&self, text: &str) -> Result<Box<RawValue>, String> {
        written(ToolOutput::error(text))
    }

    fn decided(&self, decision: &RawValue) -> Decided {
        let raw = decision.get().trim_start();
        if let Some(rest) = raw.strip_prefix('"')
            && let Some(end) = rest.find('"')
            && !rest.as_bytes()[..end].contains(&b'\\')
            && rest[end + 1..].trim().is_empty()
        {
            return decided_tag(&rest[..end], raw);
        }
        if let Some(rest) = raw.strip_prefix('{').map(str::trim_start)
            && let Some(key_rest) = rest.strip_prefix('"')
            && let Some(end) = key_rest.find('"')
            && !key_rest.as_bytes()[..end].contains(&b'\\')
            && key_rest[end + 1..].trim_start().starts_with(':')
        {
            let tag = &key_rest[..end];
            if SESSION.contains(&tag) || COMPACTION.contains(&tag) {
                return match serde_json::from_str::<Tagged>(raw) {
                    Ok(Tagged::Variant(v)) if v.len() == 1 => decided_tag(tag, raw),
                    _ => Decided::Template,
                };
            }
        }
        match serde_json::from_str::<Tagged>(raw) {
            Ok(Tagged::Unit(tag)) => decided_tag(&tag, raw),
            Ok(Tagged::Variant(v)) if v.len() == 1 => {
                decided_tag(&v.into_keys().next().unwrap_or_default(), raw)
            }
            _ => Decided::Template,
        }
    }

    fn settled_call(&self, decision: &RawValue) -> Option<String> {
        self.messages.settled_call(decision)
    }

    fn clears_round(&self, decision: &RawValue) -> bool {
        self.messages.clears_round(decision)
    }

    fn compaction(&self, decision: &RawValue, response: &RawValue) -> Result<Vec<u8>, String> {
        self.messages.compaction(decision, response)
    }

    fn summary(&self, bytes: &[u8]) -> Result<Summarized, String> {
        self.messages.summary(bytes)
    }

    fn spliced(&self, decision: &RawValue) -> Vec<Value> {
        #[derive(Deserialize)]
        struct Splice {
            from: u32,
            to: u32,
            messages: Vec<Value>,
        }
        #[derive(Deserialize)]
        #[serde(rename_all = "snake_case")]
        enum Decision {
            Splice(Splice),
            #[serde(other)]
            Other,
        }
        let Ok(Decision::Splice(splice)) = serde_json::from_str::<Decision>(decision.get()) else {
            return Vec::new();
        };
        if splice.from != 0 || splice.to != 0 {
            return Vec::new();
        }
        fn field<'a>(v: &'a Value, k: &str) -> Option<&'a str> {
            v.get(k).and_then(Value::as_str)
        }
        let mut items = Vec::new();
        for message in &splice.messages {
            let Some(kind @ ("user" | "assistant")) = field(message, "role") else {
                continue;
            };
            match message.get("content") {
                Some(Value::String(s)) => items.push(json!({"kind": kind, "text": s})),
                Some(Value::Array(blocks)) => {
                    for block in blocks {
                        match field(block, "type") {
                            Some("text") => {
                                if let Some(text) = field(block, "text") {
                                    items.push(json!({"kind": kind, "text": text}));
                                }
                            }
                            Some("thinking") => {
                                if let Some(text) = field(block, "thinking").filter(|t| !t.is_empty()) {
                                    items.push(json!({"kind": "reasoning", "text": text}));
                                }
                            }
                            Some("tool_use") => items.push(json!({
                                "kind": "tool",
                                "call_id": field(block, "id").unwrap_or(""),
                                "name": field(block, "name").unwrap_or(""),
                                "arguments": block.get("input").map(Value::to_string).unwrap_or_default(),
                            })),
                            Some("tool_result") => {
                                let output = match block.get("content") {
                                    Some(Value::String(s)) => s.clone(),
                                    Some(other) => other.to_string(),
                                    None => String::new(),
                                };
                                let is_error = block.get("is_error").and_then(Value::as_bool).unwrap_or(false);
                                items.push(json!({
                                    "kind": "tool_result",
                                    "call_id": field(block, "tool_use_id").unwrap_or(""),
                                    "output": output,
                                    "outcome": if is_error { "failed" } else { "completed" },
                                }));
                            }
                            _ => {}
                        }
                    }
                }
                _ => {}
            }
        }
        items
    }
}
