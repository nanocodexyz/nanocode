use crate::fold::AntigravityDecision;
use nanocode_backend_antigravity_client::Part;
use nanocode_gatelog::{Block, Status};
use nanocode_gates::{Decided, Extract, Extracted, Intended, Summarized, Used};
use nanocode_tool_host::{
    ToolOutput,
    contract::{ToolOutputBody, ToolOutputWire},
};
use serde::{Deserialize, Serialize};
use serde_json::value::RawValue;

pub struct AntigravityExtract {
    tools: Vec<String>,
}

impl AntigravityExtract {
    #[must_use]
    pub const fn new(tools: Vec<String>) -> Self {
        Self { tools }
    }

    fn tool(&self, name: &str) -> Option<u64> {
        self.tools
            .iter()
            .position(|known| known == name)
            .and_then(|index| u64::try_from(index).ok())
    }
}

#[derive(Deserialize)]
struct Read {
    call: u32,
    parts: Vec<Box<RawValue>>,
    ids: Vec<String>,
    #[serde(default)]
    counters: Option<Box<RawValue>>,
    #[serde(default)]
    output_tokens: Option<u64>,
}

#[derive(Deserialize, Serialize)]
struct Envelope<'a> {
    call: u32,
    ids: Vec<String>,
    #[serde(borrow, default, skip_serializing_if = "Option::is_none")]
    counters: Option<&'a RawValue>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    output_tokens: Option<u64>,
}

#[derive(Serialize)]
struct Written<'a> {
    call: u32,
    parts: Vec<&'a RawValue>,
    ids: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    counters: Option<&'a RawValue>,
    #[serde(skip_serializing_if = "Option::is_none")]
    output_tokens: Option<u64>,
}

fn wire(
    output: ToolOutputBody,
    success: bool,
    metadata: Option<Box<RawValue>>,
) -> Result<Box<RawValue>, String> {
    serde_json::value::to_raw_value(&ToolOutputWire {
        output,
        success,
        structured_result: None,
        metadata,
        process_trace: None,
    })
    .map_err(|error| error.to_string())
}

const fn status(success: bool) -> Status {
    if success { Status::Ok } else { Status::Error }
}

impl Extract for AntigravityExtract {
    fn text(&self, block: &Block) -> Option<String> {
        match block {
            Block::Text(text) => Some(text.clone()),
            Block::Native(bytes) => {
                let part: Part = serde_json::from_slice(bytes).ok()?;
                (!part.thought.unwrap_or(false))
                    .then_some(part.text)
                    .flatten()
                    .filter(|text| !text.is_empty())
            }
            _ => None,
        }
    }

    fn blocks(&self, response: &RawValue) -> Result<Extracted, String> {
        let read: Read = serde_json::from_str(response.get())
            .map_err(|error| format!("an antigravity reply does not decode: {error}"))?;
        let envelope = serde_json::to_vec(&Envelope {
            call: read.call,
            ids: read.ids.clone(),
            counters: read.counters.as_deref(),
            output_tokens: read.output_tokens,
        })
        .map_err(|error| error.to_string())?;
        let mut blocks = Vec::with_capacity(read.parts.len() + 1);
        blocks.push(Block::Native(envelope));
        let mut ids = read.ids.iter();
        for part in &read.parts {
            let bytes = part.get().as_bytes().to_vec();
            let decoded: Part = serde_json::from_str(part.get())
                .map_err(|error| format!("an antigravity part does not decode: {error}"))?;
            let block = match decoded.function_call {
                Some(call) => {
                    let id = ids
                        .next()
                        .ok_or("an antigravity reply names fewer call ids than it has calls")?;
                    match self.tool(&call.name) {
                        Some(tool) => Block::ToolUse {
                            id: id.clone(),
                            tool,
                            input: bytes,
                        },
                        None => Block::Native(bytes),
                    }
                }
                None => Block::Native(bytes),
            };
            blocks.push(block);
        }
        Ok(Extracted {
            blocks,
            cost: read.output_tokens.unwrap_or_default(),
            retrievable: false,
        })
    }

    fn response(&self, blocks: &[Block]) -> Result<Box<RawValue>, String> {
        let Some((Block::Native(envelope), parts)) = blocks.split_first() else {
            return Err("an antigravity reply starts with its envelope".to_owned());
        };
        let envelope: Envelope<'_> =
            serde_json::from_slice(envelope).map_err(|error| error.to_string())?;
        let parts = parts
            .iter()
            .map(|block| match block {
                Block::Native(bytes) | Block::ToolUse { input: bytes, .. } => {
                    std::str::from_utf8(bytes)
                        .map_err(|error| error.to_string())
                        .and_then(|text| {
                            serde_json::from_str::<&RawValue>(text)
                                .map_err(|error| error.to_string())
                        })
                }
                _ => Err("an antigravity reply holds only parts".to_owned()),
            })
            .collect::<Result<Vec<_>, _>>()?;
        serde_json::value::to_raw_value(&Written {
            call: envelope.call,
            parts,
            ids: envelope.ids,
            counters: envelope.counters,
            output_tokens: envelope.output_tokens,
        })
        .map_err(|error| error.to_string())
    }

    fn intended(&self, blocks: &[Block], block: usize) -> Option<Intended> {
        let Block::ToolUse { tool, .. } = blocks.get(block)? else {
            return None;
        };
        Some(Intended {
            tool: self.tools.get(usize::try_from(*tool).ok()?)?.clone(),
            block: u32::try_from(block.checked_sub(1)?).ok()?,
        })
    }

    fn tools(&self) -> Option<&[String]> {
        Some(&self.tools)
    }

    fn unlisted(&self, _id: &str, _tool: &str, input: &[u8]) -> Result<Block, String> {
        Ok(Block::Native(input.to_vec()))
    }

    fn arguments(&self, input: &[u8]) -> Result<Vec<u8>, String> {
        let part: serde_json::Value = serde_json::from_slice(input)
            .map_err(|error| format!("a Gemini function call does not decode: {error}"))?;
        serde_json::to_vec(&part["functionCall"]["args"]).map_err(|error| error.to_string())
    }

    fn native(&self, blocks: &[Block], block: usize) -> Option<Used> {
        let (Block::Native(envelope), Block::Native(bytes)) = (blocks.first()?, blocks.get(block)?)
        else {
            return None;
        };
        let call = serde_json::from_slice::<Part>(bytes).ok()?.function_call?;
        let envelope: Envelope<'_> = serde_json::from_slice(envelope).ok()?;
        let earlier = blocks
            .get(1..block)?
            .iter()
            .filter(|earlier| match earlier {
                Block::Native(bytes) | Block::ToolUse { input: bytes, .. } => {
                    serde_json::from_slice::<Part>(bytes)
                        .is_ok_and(|part| part.function_call.is_some())
                }
                _ => false,
            })
            .count();
        Some(Used {
            id: envelope.ids.get(earlier)?.clone(),
            tool: call.name,
            block: u32::try_from(block.checked_sub(1)?).ok()?,
        })
    }

    fn result(&self, output: &RawValue) -> Result<(Status, Vec<u8>), String> {
        let read: ToolOutputWire =
            serde_json::from_str(output.get()).map_err(|error| error.to_string())?;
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
        let text = std::str::from_utf8(bytes).map_err(|error| error.to_string())?;
        wire(
            ToolOutputBody::Text(text.to_owned()),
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
        match serde_json::from_str::<AntigravityDecision>(decision.get()) {
            Ok(AntigravityDecision::Compacting(_)) => Decided::Compaction,
            _ => Decided::Template,
        }
    }

    fn compaction(&self, decision: &RawValue, response: &RawValue) -> Result<Vec<u8>, String> {
        serde_json::to_vec(&(decision, response)).map_err(|error| error.to_string())
    }

    fn summary(&self, bytes: &[u8]) -> Result<Summarized, String> {
        let (decision, response) =
            serde_json::from_slice(bytes).map_err(|error| error.to_string())?;
        Ok(Summarized { decision, response })
    }
}
