use nanocode_gatelog::{Block, Status};
use nanocode_gates::{Decided, Extract, Extracted, Intended, Summarized, Used};
use nanocode_tool_host::{
    ToolOutput,
    contract::{ToolOutputBody, ToolOutputWire},
};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, value::RawValue};

use crate::{
    client::{
        responses::{ContentItem, MessageRole, ResponseItem},
        tower::qualified_tool_name,
    },
    sim::{Mutation, mutated},
};

const TOOL_SEARCH: &str = "tool_search";
const COMPACTING: &str = "compacting";
const ENVELOPE_AT: u8 = 0;

pub struct CodexExtract {
    stored: bool,
    tools: Vec<String>,
}

impl CodexExtract {
    #[must_use]
    pub const fn new(stored: bool, tools: Vec<String>) -> Self {
        Self { stored, tools }
    }

    fn tool(&self, name: &str) -> Option<u64> {
        self.tools
            .iter()
            .position(|k| k == name)
            .and_then(|i| u64::try_from(i).ok())
    }
}

#[derive(Deserialize)]
struct Read {
    id: String,
    #[serde(default)]
    model: Option<Box<RawValue>>,
    #[serde(default)]
    status: Option<Box<RawValue>>,
    output: Vec<Box<RawValue>>,
    #[serde(default)]
    usage: Option<Box<RawValue>>,
}

#[derive(Deserialize, Serialize)]
struct Canonical {
    input_tokens: u64,
    input_tokens_details: Option<InputDetails>,
    output_tokens: u64,
    output_tokens_details: Option<OutputDetails>,
    total_tokens: u64,
}

#[derive(Deserialize, Serialize)]
struct InputDetails {
    cached_tokens: u64,
    cache_write_tokens: u64,
}

#[derive(Deserialize, Serialize)]
struct OutputDetails {
    reasoning_tokens: u64,
}

type Packed = (u64, Option<u64>, Option<u64>, u64, Option<u64>, u64);
type Envelope<'a> = (
    Option<&'a RawValue>,
    Option<&'a RawValue>,
    Option<&'a RawValue>,
);

#[derive(Serialize)]
struct Written<'a> {
    id: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    model: Option<&'a RawValue>,
    #[serde(skip_serializing_if = "Option::is_none")]
    status: Option<&'a RawValue>,
    output: Vec<&'a RawValue>,
    #[serde(skip_serializing_if = "Option::is_none")]
    usage: Option<&'a RawValue>,
}

fn err_str(e: impl std::fmt::Display) -> String {
    e.to_string()
}

fn to_raw<T: Serialize + ?Sized>(v: &T) -> Result<Box<RawValue>, String> {
    serde_json::value::to_raw_value(v).map_err(err_str)
}

fn raw(bytes: &[u8]) -> Result<&RawValue, String> {
    serde_json::from_str::<&RawValue>(std::str::from_utf8(bytes).map_err(err_str)?).map_err(err_str)
}

fn output_raw(output: &[Block]) -> Result<Vec<&RawValue>, String> {
    output
        .iter()
        .map(|b| match b {
            Block::Native(bytes) | Block::ToolUse { input: bytes, .. } => raw(bytes),
            _ => Err("a Codex response holds only output items".to_owned()),
        })
        .collect()
}

fn item(raw: &[u8]) -> Result<ResponseItem, String> {
    serde_json::from_slice(raw).map_err(|e| format!("a Codex output item does not decode: {e}"))
}

fn called(item: &ResponseItem) -> Option<(&str, String)> {
    match item {
        ResponseItem::FunctionCall {
            name,
            namespace,
            call_id,
            ..
        }
        | ResponseItem::CustomToolCall {
            name,
            namespace,
            call_id,
            ..
        } => Some((call_id, qualified_tool_name(name, namespace.as_deref()))),
        ResponseItem::ToolSearchCall {
            call_id: Some(call_id),
            execution,
            ..
        } if &**execution == "client" => Some((call_id, qualified_tool_name(TOOL_SEARCH, None))),
        _ => None,
    }
}

fn wire(
    output: ToolOutputBody,
    success: bool,
    metadata: Option<Box<RawValue>>,
) -> Result<Box<RawValue>, String> {
    to_raw(&ToolOutputWire {
        output,
        success,
        structured_result: None,
        metadata,
        process_trace: None,
    })
}

const fn status(success: bool) -> Status {
    if success { Status::Ok } else { Status::Error }
}

impl Canonical {
    fn packed(usage: &RawValue) -> Option<Packed> {
        let c: Self = serde_json::from_str(usage.get()).ok()?;
        (serde_json::to_string(&c).ok()? == usage.get()).then(|| {
            let d = c.input_tokens_details.as_ref();
            (
                c.input_tokens,
                d.map(|d| d.cached_tokens),
                d.map(|d| d.cache_write_tokens),
                c.output_tokens,
                c.output_tokens_details.as_ref().map(|d| d.reasoning_tokens),
                c.total_tokens,
            )
        })
    }

    fn unpacked(p: Packed) -> Result<Box<RawValue>, String> {
        let (input_tokens, cached, written, output_tokens, reasoning, total_tokens) = p;
        let input_tokens_details = match (cached, written) {
            (Some(cached_tokens), Some(cache_write_tokens)) => Some(InputDetails {
                cached_tokens,
                cache_write_tokens,
            }),
            (None, None) => None,
            _ => return Err("a Codex turn envelope's input token details are half written".into()),
        };
        let output_tokens_details =
            reasoning.map(|reasoning_tokens| OutputDetails { reasoning_tokens });
        to_raw(&Self {
            input_tokens,
            input_tokens_details,
            output_tokens,
            output_tokens_details,
            total_tokens,
        })
    }
}

fn keyed(head: &[u8], output: &[Block]) -> Result<Box<RawValue>, String> {
    let head = std::str::from_utf8(head).map_err(err_str)?;
    let fields: Map<String, Value> = serde_json::from_str(head)
        .map_err(|e| format!("a keyed Codex response head does not decode: {e}"))?;
    let output = serde_json::to_string(&output_raw(output)?).map_err(err_str)?;
    let open = head
        .strip_suffix('}')
        .ok_or("a keyed Codex response head is not an object")?;
    let joined = if fields.is_empty() {
        format!("{{\"output\":{output}}}")
    } else {
        format!("{open},\"output\":{output}}}")
    };
    RawValue::from_string(joined).map_err(err_str)
}

fn retrieved(read: &Read) -> Result<Vec<u8>, String> {
    let mut bytes = read.id.clone().into_bytes();
    if !nanocode_gatelog::formats::codex_turns_written() || mutated(Mutation::TurnEnvelopeDropped) {
        return Ok(bytes);
    }
    let packed = read
        .usage
        .as_deref()
        .map(|u| Canonical::packed(u).map_or_else(|| Ok(u.to_owned()), |p| to_raw(&p)))
        .transpose()?;
    let env: Envelope<'_> = (
        read.model.as_deref(),
        read.status.as_deref(),
        packed.as_deref(),
    );
    if env.0.is_none() && env.1.is_none() && env.2.is_none() {
        return Ok(bytes);
    }
    bytes.push(ENVELOPE_AT);
    serde_json::to_writer(&mut bytes, &env).map_err(err_str)?;
    Ok(bytes)
}

impl Extract for CodexExtract {
    fn text(&self, block: &Block) -> Option<String> {
        let bytes = match block {
            Block::Native(b) => b,
            Block::Text(t) => return Some(t.clone()),
            _ => return None,
        };
        let ResponseItem::Message {
            role: MessageRole::Assistant,
            content,
            ..
        } = item(bytes).ok()?
        else {
            return None;
        };
        let text: String = content
            .into_iter()
            .filter_map(|p| match p {
                ContentItem::OutputText { text, .. } if !text.is_empty() => Some(text),
                _ => None,
            })
            .collect();
        (!text.is_empty()).then_some(text)
    }

    fn blocks(&self, response: &RawValue) -> Result<Extracted, String> {
        let read: Read = serde_json::from_str(response.get())
            .map_err(|e| format!("a Codex response does not decode: {e}"))?;
        let mut cost = 0_u64;
        let mut blocks = Vec::with_capacity(read.output.len() + 1);
        blocks.push(Block::Retrieve(retrieved(&read)?));
        for out in read.output {
            let bytes = out.get().as_bytes();
            let decoded = item(bytes)?;
            cost = cost.saturating_add(crate::client::session::estimate_item_tokens(&decoded));
            blocks.push(
                match called(&decoded).and_then(|(id, n)| Some((id, self.tool(&n)?))) {
                    Some((id, tool)) => Block::ToolUse {
                        id: id.to_owned(),
                        tool,
                        input: bytes.to_vec(),
                    },
                    None => Block::Native(bytes.to_vec()),
                },
            );
        }
        Ok(Extracted {
            blocks,
            cost,
            retrievable: self.stored,
        })
    }

    fn response(&self, blocks: &[Block]) -> Result<Box<RawValue>, String> {
        let Some((Block::Retrieve(id), output)) = blocks.split_first() else {
            return Err("a Codex response starts with its response id".to_owned());
        };
        if id.first() == Some(&b'{') {
            return keyed(id, output);
        }
        let (id, env) = match id.iter().position(|&b| b == ENVELOPE_AT) {
            Some(at) => (&id[..at], Some(&id[at + 1..])),
            None => (&id[..], None),
        };
        let id = std::str::from_utf8(id).map_err(err_str)?;
        let (model, status, usage): Envelope<'_> = match env {
            Some(b) => serde_json::from_str(std::str::from_utf8(b).map_err(err_str)?)
                .map_err(|e| format!("a Codex turn envelope does not decode: {e}"))?,
            None => (None, None, None),
        };
        let usage = match usage {
            Some(u) if u.get().starts_with('[') => {
                let p = serde_json::from_str(u.get())
                    .map_err(|e| format!("a Codex turn envelope's usage does not decode: {e}"))?;
                Some(Canonical::unpacked(p)?)
            }
            Some(u) => Some(u.to_owned()),
            None => None,
        };
        to_raw(&Written {
            id,
            model,
            status,
            output: output_raw(output)?,
            usage: usage.as_deref(),
        })
    }

    fn intended(&self, blocks: &[Block], block: usize) -> Option<Intended> {
        let Block::ToolUse { tool, .. } = blocks.get(block)? else {
            return None;
        };
        let provider = if mutated(Mutation::ExtractUnshifted) {
            block
        } else {
            block.checked_sub(1)?
        };
        Some(Intended {
            tool: self.tools.get(usize::try_from(*tool).ok()?)?.clone(),
            block: u32::try_from(provider).ok()?,
        })
    }

    fn tools(&self) -> Option<&[String]> {
        Some(&self.tools)
    }

    fn unlisted(&self, _id: &str, _tool: &str, input: &[u8]) -> Result<Block, String> {
        Ok(Block::Native(input.to_vec()))
    }

    fn arguments(&self, input: &[u8]) -> Result<Vec<u8>, String> {
        let called: Value = serde_json::from_slice(input)
            .map_err(|e| format!("a Codex function call does not decode: {e}"))?;
        called["arguments"]
            .as_str()
            .or_else(|| called["input"].as_str())
            .map(|a| a.as_bytes().to_vec())
            .ok_or_else(|| "a Codex tool call holds neither arguments nor input".to_owned())
    }

    fn native(&self, blocks: &[Block], block: usize) -> Option<Used> {
        let Block::Native(bytes) = blocks.get(block)? else {
            return None;
        };
        let decoded = item(bytes).ok()?;
        let (id, tool) = called(&decoded)?;
        Some(Used {
            id: id.to_owned(),
            tool,
            block: u32::try_from(block.checked_sub(1)?).ok()?,
        })
    }

    fn result(&self, output: &RawValue) -> Result<(Status, Vec<u8>), String> {
        let read: ToolOutputWire = serde_json::from_str(output.get()).map_err(err_str)?;
        Ok((status(read.success), output.get().as_bytes().to_vec()))
    }

    fn content(&self, output: &RawValue) -> Option<(Status, Vec<u8>)> {
        let read: ToolOutputWire = serde_json::from_str(output.get()).ok()?;
        let ToolOutputBody::Text(text) = read.output else {
            return None;
        };
        let held = status(read.success);
        (self.contained(held, text.as_bytes()).ok()?.get() == output.get())
            .then(|| (held, text.into_bytes()))
    }

    fn contained(&self, status: Status, bytes: &[u8]) -> Result<Box<RawValue>, String> {
        wire(
            ToolOutputBody::Text(std::str::from_utf8(bytes).map_err(err_str)?.to_owned()),
            status != Status::Error,
            None,
        )
    }

    fn recovered(&self, output: &ToolOutput) -> Option<Box<RawValue>> {
        wire(
            output.output.clone(),
            output.success,
            output.metadata.clone(),
        )
        .ok()
    }

    fn failed(&self, text: &str) -> Result<Box<RawValue>, String> {
        wire(ToolOutputBody::Text(text.to_owned()), false, None)
    }

    fn decided(&self, decision: &RawValue) -> Decided {
        match serde_json::from_str::<Map<String, Value>>(decision.get()) {
            Ok(m)
                if m.len() == 1
                    && m.contains_key(COMPACTING)
                    && !mutated(Mutation::CompactionUnclassified) =>
            {
                Decided::Compaction
            }
            _ => Decided::Template,
        }
    }

    fn compaction(&self, decision: &RawValue, response: &RawValue) -> Result<Vec<u8>, String> {
        serde_json::to_vec(&(decision, response)).map_err(err_str)
    }

    fn summary(&self, bytes: &[u8]) -> Result<Summarized, String> {
        let (decision, response) = serde_json::from_slice(bytes).map_err(err_str)?;
        Ok(Summarized { decision, response })
    }
}
