use std::sync::Arc;

use serde::{Deserialize, Serialize};
use serde_json::{
    Value,
    value::{RawValue, to_raw_value},
};

pub use crate::{json_schema, lazy_json_schema, responses::ToolDefinition};

use crate::{
    ImageDetail,
    responses::image_reference::{ImageReference, decode_image, valid_image_file_id},
};

pub const DEFAULT_TOOL_OUTPUT_TOKENS: usize = usize::MAX;

#[must_use]
pub fn valid_tool_image_data_url(url: &str) -> bool {
    let Some((header, encoded)) = url.split_once(',') else {
        return false;
    };
    let header = header.to_ascii_lowercase();
    let Some(subtype) = header
        .strip_prefix("data:image/")
        .and_then(|v| v.strip_suffix(";base64"))
    else {
        return false;
    };
    if subtype.is_empty()
        || !subtype
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || b"!#$&^_.+%-".contains(&c))
    {
        return false;
    }
    let bytes = encoded.as_bytes();
    if bytes.is_empty() || bytes.len() % 4 != 0 {
        return false;
    }
    let padding = if encoded.ends_with("==") {
        2
    } else {
        usize::from(encoded.ends_with('='))
    };
    let payload = &bytes[..bytes.len() - padding];
    if !payload
        .iter()
        .all(|c| c.is_ascii_alphanumeric() || matches!(*c, b'+' | b'/'))
    {
        return false;
    }
    let last = payload[payload.len() - 1];
    let sextet = match last {
        b'A'..=b'Z' => last - b'A',
        b'a'..=b'z' => last - b'a' + 26,
        b'0'..=b'9' => last - b'0' + 52,
        b'+' => 62,
        b'/' => 63,
        _ => return false,
    };
    match padding {
        2 => sextet & 15 == 0,
        1 => sextet & 3 == 0,
        _ => true,
    }
}

#[derive(Clone, Debug, Serialize)]
#[serde(untagged)]
pub enum ToolOutputBody {
    Text(String),
    Content(Vec<ToolOutputContent>),
}

impl<'de> Deserialize<'de> for ToolOutputBody {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct Body;

        impl<'de> serde::de::Visitor<'de> for Body {
            type Value = ToolOutputBody;

            fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                formatter.write_str("tool output text or content items")
            }

            fn visit_str<E: serde::de::Error>(self, text: &str) -> Result<Self::Value, E> {
                Ok(ToolOutputBody::Text(text.to_owned()))
            }

            fn visit_string<E: serde::de::Error>(self, text: String) -> Result<Self::Value, E> {
                Ok(ToolOutputBody::Text(text))
            }

            fn visit_seq<A: serde::de::SeqAccess<'de>>(
                self,
                mut items: A,
            ) -> Result<Self::Value, A::Error> {
                let mut content = Vec::with_capacity(items.size_hint().unwrap_or(0).min(64));
                while let Some(item) = items.next_element()? {
                    content.push(item);
                }
                Ok(ToolOutputBody::Content(content))
            }
        }

        deserializer.deserialize_any(Body)
    }
}

impl ToolOutputBody {
    pub fn replace_invalid_image_envelopes(&mut self) {
        let Self::Content(content) = self else {
            return;
        };
        for item in content {
            let omitted = match item {
                ToolOutputContent::InputImage { image_url, .. }
                    if !valid_tool_image_data_url(image_url) =>
                {
                    "image content omitted because its data URL was malformed"
                }
                ToolOutputContent::InputImageFile { file_id, .. }
                    if !valid_image_file_id(file_id) =>
                {
                    "image content omitted because its file ID was malformed"
                }
                _ => continue,
            };
            *item = ToolOutputContent::InputText {
                text: omitted.to_owned(),
            };
        }
    }

    #[must_use]
    pub fn structured_result(&self) -> Value {
        match self {
            Self::Text(text) => Value::String(text.clone()),
            Self::Content(content) => serde_json::to_value(content).unwrap_or(Value::Null),
        }
    }
}

#[derive(Clone, Debug, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ToolOutputContent {
    InputText {
        text: String,
    },
    InputImage {
        image_url: String,
        detail: ImageDetail,
    },
    #[serde(rename = "input_image")]
    InputImageFile {
        #[serde(serialize_with = "crate::responses::image_reference::serialize_file_id")]
        file_id: String,
        detail: ImageDetail,
    },
    InputAudio {
        audio_url: String,
    },
    InputFile {
        file_data: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        filename: Option<String>,
    },
    EncryptedContent {
        encrypted_content: String,
    },
}

pub struct ToolOutput {
    pub output: ToolOutputBody,
    pub success: bool,
    pub metadata: Option<Box<RawValue>>,
    structured_result: Option<Value>,
    process_trace: Option<ToolProcessTrace>,
    receipts: Vec<Arc<dyn ToolReceipt>>,
    json_text: Option<(usize, usize)>,
}

pub trait ToolReceipt: Send + Sync {
    fn carried_by(&self, call_id: Option<&str>);

    fn carried_by_in_turn(&self, call_id: &str, _turn_id: Option<&str>) {
        self.carried_by(Some(call_id));
    }
}

#[doc(hidden)]
#[derive(Deserialize, Serialize)]
pub struct ToolOutputWire {
    pub output: ToolOutputBody,
    pub success: bool,
    pub structured_result: Option<Box<RawValue>>,
    pub metadata: Option<Box<RawValue>>,
    pub process_trace: Option<ToolProcessTraceWire>,
}

#[doc(hidden)]
#[derive(Clone, Copy, Debug, Deserialize, Serialize)]
pub struct ToolProcessTrace {
    pub exit_code: Option<i32>,
    pub session_id: Option<i64>,
    pub original_token_count: Option<usize>,
    pub output_bytes: usize,
    pub wall_time_seconds: f64,
}

#[doc(hidden)]
pub type ToolProcessTraceWire = ToolProcessTrace;

pub type ToolError = Box<dyn std::error::Error + Send + Sync + 'static>;
pub type ToolResult = std::result::Result<ToolOutput, ToolError>;

impl ToolOutput {
    const fn new(output: ToolOutputBody, success: bool) -> Self {
        Self {
            output,
            success,
            metadata: None,
            structured_result: None,
            process_trace: None,
            receipts: Vec::new(),
            json_text: None,
        }
    }

    #[must_use]
    pub fn text(output: impl Into<String>) -> Self {
        Self::new(ToolOutputBody::Text(output.into()), true)
    }

    #[must_use]
    pub fn error(error: impl Into<String>) -> Self {
        Self::new(ToolOutputBody::Text(error.into()), false)
    }

    #[must_use]
    pub fn json(output: &impl Serialize) -> Self {
        match serde_json::to_value(output) {
            Ok(output) => Self::from_json(output, true),
            Err(error) => Self::error(format!("failed to encode tool result: {error}")),
        }
    }

    #[must_use]
    pub fn from_json(output: Value, success: bool) -> Self {
        match serde_json::to_string(&output) {
            Ok(encoded) => Self {
                json_text: Some((encoded.as_ptr() as usize, encoded.len())),
                structured_result: Some(output),
                ..Self::new(ToolOutputBody::Text(encoded), success)
            },
            Err(error) => Self::error(format!("failed to encode tool result: {error}")),
        }
    }

    #[must_use]
    pub const fn content(output: Vec<ToolOutputContent>) -> Self {
        Self::new(ToolOutputBody::Content(output), true)
    }

    #[must_use]
    pub fn with_metadata(mut self, metadata: impl Serialize) -> Self {
        match to_raw_value(&metadata) {
            Ok(metadata) => self.metadata = Some(metadata),
            Err(error) => {
                self.output =
                    ToolOutputBody::Text(format!("failed to encode tool result metadata: {error}"));
                self.success = false;
            }
        }
        self
    }

    #[must_use]
    pub fn structured_result(&self) -> Value {
        self.structured_result
            .clone()
            .unwrap_or_else(|| self.output.structured_result())
    }

    #[doc(hidden)]
    #[must_use]
    pub fn take_structured_result(&mut self) -> Value {
        self.structured_result
            .take()
            .unwrap_or_else(|| self.output.structured_result())
    }

    #[must_use]
    pub fn with_structured_result(mut self, value: Value) -> Self {
        self.structured_result = Some(value);
        self.json_text = None;
        self
    }

    #[doc(hidden)]
    #[must_use]
    pub fn structured_json(&self) -> Option<&str> {
        match (&self.output, self.json_text) {
            (ToolOutputBody::Text(text), Some((at, len)))
                if text.as_ptr() as usize == at && text.len() == len =>
            {
                Some(text)
            }
            _ => None,
        }
    }

    #[doc(hidden)]
    #[must_use]
    pub const fn with_process_trace(
        mut self,
        exit_code: Option<i32>,
        session_id: Option<i64>,
        original_token_count: Option<usize>,
        output_bytes: usize,
        wall_time_seconds: f64,
    ) -> Self {
        self.process_trace = Some(ToolProcessTrace {
            exit_code,
            session_id,
            original_token_count,
            output_bytes,
            wall_time_seconds,
        });
        self
    }

    #[must_use]
    pub fn with_receipt(mut self, receipt: Arc<dyn ToolReceipt>) -> Self {
        self.receipts.push(receipt);
        self
    }

    pub fn take_receipts(&mut self) -> Vec<Arc<dyn ToolReceipt>> {
        std::mem::take(&mut self.receipts)
    }

    #[doc(hidden)]
    #[must_use]
    pub const fn process_trace(&self) -> Option<&ToolProcessTrace> {
        self.process_trace.as_ref()
    }

    #[doc(hidden)]
    pub fn into_wire(self) -> Result<ToolOutputWire, serde_json::Error> {
        Ok(ToolOutputWire {
            output: self.output,
            success: self.success,
            structured_result: self
                .structured_result
                .map(|value| to_raw_value(&value))
                .transpose()?,
            metadata: self.metadata,
            process_trace: self.process_trace,
        })
    }

    #[doc(hidden)]
    pub fn from_wire(wire: ToolOutputWire) -> Result<Self, serde_json::Error> {
        Ok(Self {
            metadata: wire.metadata,
            structured_result: wire
                .structured_result
                .map(|value| serde_json::from_str(value.get()))
                .transpose()?,
            process_trace: wire.process_trace,
            ..Self::new(wire.output, wire.success)
        })
    }
}

#[derive(Deserialize)]
#[serde(remote = "ToolOutputContent", tag = "type", rename_all = "snake_case")]
enum ToolOutputContentFields {
    InputText {
        text: String,
    },
    InputImage {
        image_url: String,
        detail: ImageDetail,
    },
    InputAudio {
        audio_url: String,
    },
    InputFile {
        file_data: String,
        #[serde(default)]
        filename: Option<String>,
    },
    EncryptedContent {
        encrypted_content: String,
    },
}

impl<'de> Deserialize<'de> for ToolOutputContent {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let value = Value::deserialize(deserializer)?;
        if value.get("type").and_then(Value::as_str) == Some("input_image") {
            let (reference, detail) =
                decode_image(value, true).map_err(serde::de::Error::custom)?;
            return Ok(match reference {
                ImageReference::Inline { image_url } => Self::InputImage { image_url, detail },
                ImageReference::File { file_id } => Self::InputImageFile { file_id, detail },
            });
        }
        ToolOutputContentFields::deserialize(value).map_err(serde::de::Error::custom)
    }
}
