use crate::fold::{FreehandDecision, ToolOut};
use crate::prompts::BASH;
use nanocode_gatelog::{Block, Status};
use nanocode_gates::{Decided, Extract, Extracted, Intended, Used};
use nanocode_model_wire::types::{PiContent, PiModelResponse};
use serde_json::{Value, value::RawValue};

pub struct FreehandExtract {
    tools: Vec<String>,
}

fn err(e: impl std::fmt::Display) -> String {
    e.to_string()
}

impl FreehandExtract {
    #[must_use]
    pub fn new(mut tools: Vec<String>) -> Self {
        for name in crate::tools::HAND_TOOLS {
            if !tools.iter().any(|t| t == name) {
                tools.push(name.to_owned());
            }
        }
        Self { tools }
    }
}

impl Extract for FreehandExtract {
    fn decided(&self, decision: &RawValue) -> Decided {
        match serde_json::from_str::<FreehandDecision>(decision.get()) {
            Ok(FreehandDecision::Template(_)) | Err(_) => Decided::Template,
            Ok(_) => Decided::Turn,
        }
    }

    fn blocks(&self, response: &RawValue) -> Result<Extracted, String> {
        let dec: PiModelResponse = serde_json::from_str(response.get())
            .map_err(|e| format!("a freehand reply does not decode: {e}"))?;
        let mut blocks = Vec::with_capacity(dec.content.len() + 1);
        blocks.push(Block::Native(response.get().as_bytes().to_vec()));
        for item in &dec.content {
            let PiContent::ToolCall {
                id,
                name,
                arguments,
            } = item
            else {
                continue;
            };
            let idx = self
                .tools
                .iter()
                .position(|t| t == name)
                .and_then(|p| u16::try_from(p).ok());
            blocks.push(match idx {
                Some(tool) => Block::ToolUse {
                    id: id.clone(),
                    tool: u64::from(tool),
                    input: serde_json::to_vec(arguments).map_err(err)?,
                },
                None => Block::Native(serde_json::to_vec(item).map_err(err)?),
            });
        }
        Ok(Extracted {
            blocks,
            cost: dec.usage.output_tokens,
            retrievable: false,
        })
    }

    fn response(&self, blocks: &[Block]) -> Result<Box<RawValue>, String> {
        let Some(Block::Native(raw)) = blocks.first() else {
            return Err("a freehand reply starts with its raw payload".into());
        };
        RawValue::from_string(std::str::from_utf8(raw).map_err(err)?.to_owned()).map_err(err)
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
        let idx = u32::try_from(block.checked_sub(1)?).ok()?;
        let PiContent::ToolCall { id, name, .. } = serde_json::from_slice(bytes).ok()? else {
            return None;
        };
        Some(Used {
            id,
            tool: name,
            block: idx,
        })
    }

    fn tools(&self) -> Option<&[String]> {
        Some(&self.tools)
    }

    fn unlisted(&self, id: &str, tool: &str, input: &[u8]) -> Result<Block, String> {
        let call = PiContent::ToolCall {
            id: id.to_owned(),
            name: tool.to_owned(),
            arguments: serde_json::from_slice(input).map_err(err)?,
        };
        Ok(Block::Native(serde_json::to_vec(&call).map_err(err)?))
    }

    fn unlisted_arguments(&self, native: &[u8]) -> Result<Vec<u8>, String> {
        let PiContent::ToolCall { arguments, .. } = serde_json::from_slice(native)
            .map_err(|e| format!("a freehand tool call does not decode: {e}"))?
        else {
            return Err("a freehand unlisted tool use is not a tool call".into());
        };
        serde_json::to_vec(&arguments).map_err(err)
    }

    fn failed(&self, text: &str) -> Result<Box<RawValue>, String> {
        serde_json::value::to_raw_value(&ToolOut::failed(BASH, text.to_owned())).map_err(err)
    }

    fn result(&self, output: &RawValue) -> Result<(Status, Vec<u8>), String> {
        let val: Value = serde_json::from_str(output.get()).map_err(err)?;
        let err_flag = val
            .get("is_error")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        Ok((
            if err_flag { Status::Error } else { Status::Ok },
            output.get().as_bytes().to_vec(),
        ))
    }
}
