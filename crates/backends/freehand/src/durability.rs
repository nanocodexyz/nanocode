use crate::fold::FreehandFold;
use nanocode_agent_core::{
    HarnessFamily, ModelSelection, SessionCheckpoint, Thinking, input::PromptMessage,
};
use nanocode_durability::{
    AdmittedTurn, CheckpointFormat, EncodedPayload, Error, Result as DurableResult, SessionRecord,
    TranscriptItem,
};
use nanocode_model_wire::types::default_thinking_for_model;
use serde::{Deserialize, Serialize};
use serde_json::Value;

pub const FAMILY: &str = "freehand";
pub const FORMAT: &str = "freehand.v1";

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct FreehandCheckpoint {
    pub format: String,
    pub model: String,
    pub thinking: Thinking,
    pub state: FreehandFold,
}

fn collect_said<T>(fold: &FreehandFold, f: impl Fn(bool, String) -> T) -> Vec<T> {
    fold.items
        .iter()
        .filter_map(|item| {
            let user = match item.get("role")?.as_str()? {
                "user" => true,
                "assistant" | "model" => false,
                _ => return None,
            };
            let text = match item.get("content").or_else(|| item.get("parts"))? {
                Value::String(s) => s.clone(),
                Value::Array(bs) => bs
                    .iter()
                    .filter(|b| b.get("thought").is_none())
                    .filter_map(|b| b.get("text").and_then(Value::as_str))
                    .collect::<Vec<_>>()
                    .join("\n"),
                _ => return None,
            };
            (!text.is_empty() && !text.starts_with("[harness]")).then(|| f(user, text))
        })
        .collect()
}

pub(crate) fn prompt_messages(fold: &FreehandFold) -> Vec<PromptMessage> {
    collect_said(fold, |u, t| {
        if u {
            PromptMessage::user(t)
        } else {
            PromptMessage::assistant(t)
        }
    })
}

pub struct FreehandCheckpointFormat;

impl CheckpointFormat for FreehandCheckpointFormat {
    fn family(&self) -> HarnessFamily {
        HarnessFamily::new(FAMILY)
    }

    fn owns(&self, cp: &Value) -> bool {
        cp.get("format").and_then(Value::as_str) == Some(FORMAT)
    }

    fn encode(&self, cp: Value) -> DurableResult<EncodedPayload> {
        EncodedPayload::encode(&cp)
    }

    fn session_checkpoint(
        &self,
        rec: &SessionRecord,
        cp: Value,
    ) -> DurableResult<SessionCheckpoint> {
        let dec = FreehandCheckpoint::deserialize(&cp)
            .map_err(|_| Error::InvalidState("a freehand checkpoint does not decode".into()))?;
        Ok(SessionCheckpoint::native(
            rec.session_id.clone(),
            ModelSelection::new(HarnessFamily::new(FAMILY), dec.model),
            dec.thinking,
            rec.lineage.clone(),
            rec.session_id.clone(),
            None,
            true,
            cp,
        ))
    }

    fn thinking(&self, rec: &SessionRecord, cp: &Value) -> DurableResult<Thinking> {
        Ok(FreehandCheckpoint::deserialize(cp).map_or_else(
            |_| default_thinking_for_model(rec.model.model.as_str()),
            |d| d.thinking,
        ))
    }

    fn transcript(&self, cp: &Value, _turns: &[AdmittedTurn<'_>]) -> Vec<TranscriptItem> {
        FreehandCheckpoint::deserialize(cp).map_or_else(
            |_| Vec::new(),
            |d| {
                collect_said(&d.state, |u, t| {
                    if u {
                        TranscriptItem::User(t)
                    } else {
                        TranscriptItem::Assistant(t)
                    }
                })
            },
        )
    }
}
