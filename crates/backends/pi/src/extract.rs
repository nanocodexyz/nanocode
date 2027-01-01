use crate::fold::PiDecision;
use crate::types::{PiContent, PiModelResponse};
use nanocode_gatelog::{Block, Status};
use nanocode_gates::{Decided, Extract, Extracted, Intended, Summarized, Used};
use serde_json::{Value, value::RawValue};

pub struct PiExtract {
    tools: Vec<String>,
}

fn s(e: impl ToString) -> String {
    e.to_string()
}

impl PiExtract {
    pub fn new(mut tools: Vec<String>) -> Self {
        for &name in &crate::tools::HAND_TOOLS {
            if !tools.iter().any(|t| t == name) {
                tools.push(name.to_owned());
            }
        }
        Self { tools }
    }
}

impl Extract for PiExtract {
    fn decided(&self, decision: &RawValue) -> Decided {
        match serde_json::from_str::<PiDecision>(decision.get()) {
            Ok(PiDecision::Compacting { .. }) => Decided::Compaction,
            Ok(PiDecision::Template(_)) | Err(_) => Decided::Template,
            Ok(_) => Decided::Turn,
        }
    }

    fn compaction(&self, decision: &RawValue, response: &RawValue) -> Result<Vec<u8>, String> {
        serde_json::to_vec(&(decision, response))
            .map_err(|e| format!("a Pi compaction cannot be encoded: {e}"))
    }

    fn summary(&self, bytes: &[u8]) -> Result<Summarized, String> {
        let (decision, response) = serde_json::from_slice(bytes)
            .map_err(|e| format!("a Pi compaction cannot be read: {e}"))?;
        Ok(Summarized { decision, response })
    }

    fn blocks(&self, response: &RawValue) -> Result<Extracted, String> {
        let dec: PiModelResponse = serde_json::from_str(response.get())
            .map_err(|e| format!("a pi reply does not decode: {e}"))?;
        let mut blocks = Vec::with_capacity(dec.content.len() + 1);
        blocks.push(Block::Native(response.get().as_bytes().to_vec()));
        for item in &dec.content {
            if let PiContent::ToolCall {
                id,
                name,
                arguments,
            } = item
            {
                let idx = self
                    .tools
                    .iter()
                    .position(|t| t == name)
                    .and_then(|p| u16::try_from(p).ok());
                blocks.push(match idx {
                    Some(tool) => Block::ToolUse {
                        id: id.clone(),
                        tool: u64::from(tool),
                        input: serde_json::to_vec(arguments).map_err(s)?,
                    },
                    None => Block::Native(serde_json::to_vec(item).map_err(s)?),
                });
            }
        }
        Ok(Extracted {
            blocks,
            cost: dec.usage.output_tokens,
            retrievable: false,
        })
    }

    fn response(&self, blocks: &[Block]) -> Result<Box<RawValue>, String> {
        let Some(Block::Native(raw)) = blocks.first() else {
            return Err("a pi reply starts with its raw payload".to_owned());
        };
        RawValue::from_string(std::str::from_utf8(raw).map_err(s)?.to_owned()).map_err(s)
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

    fn native(&self, blocks: &[Block], block: usize) -> Option<Used> {
        let Block::Native(bytes) = blocks.get(block)? else {
            return None;
        };
        let index = u32::try_from(block.checked_sub(1)?).ok()?;
        let PiContent::ToolCall { id, name, .. } = serde_json::from_slice(bytes).ok()? else {
            return None;
        };
        Some(Used {
            id,
            tool: name,
            block: index,
        })
    }

    fn tools(&self) -> Option<&[String]> {
        Some(&self.tools)
    }

    fn unlisted(&self, id: &str, tool: &str, input: &[u8]) -> Result<Block, String> {
        let arguments: Value = serde_json::from_slice(input).map_err(s)?;
        let item = PiContent::ToolCall {
            id: id.to_owned(),
            name: tool.to_owned(),
            arguments,
        };
        Ok(Block::Native(serde_json::to_vec(&item).map_err(s)?))
    }

    fn unlisted_arguments(&self, native: &[u8]) -> Result<Vec<u8>, String> {
        let PiContent::ToolCall { arguments, .. } = serde_json::from_slice(native)
            .map_err(|e| format!("a pi tool call does not decode: {e}"))?
        else {
            return Err("a pi unlisted tool use is not a tool call".to_owned());
        };
        serde_json::to_vec(&arguments).map_err(s)
    }

    fn result(&self, output: &RawValue) -> Result<(Status, Vec<u8>), String> {
        let v: Value = serde_json::from_str(output.get()).map_err(s)?;
        let status = if v.get("is_error").and_then(Value::as_bool).unwrap_or(false) {
            Status::Error
        } else {
            Status::Ok
        };
        Ok((status, output.get().as_bytes().to_vec()))
    }
}
